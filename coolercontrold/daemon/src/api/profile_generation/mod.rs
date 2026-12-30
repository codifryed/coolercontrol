// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The wire contract for the auto-create-profiles wizard. Nothing here is persisted: the UI
//! previews the proposal, the user confirms, and the existing create endpoints persist it.

use crate::api::devices::{apply_effective_speed_options, build_calibration_map, DeviceDto};
use crate::api::Json;
use crate::api::{AppState, CCError};
use crate::device::{ChannelName, DeviceType, DeviceUID, Duty, Temp, TempName};
use crate::setting::{
    CustomSensor, CustomSensorKind, CustomSensorMetric, CustomSensorMixFunctionType, Function,
    FunctionKind, FunctionUID, Offset, Profile, ProfileKind, ProfileMixFunctionType, ProfileUID,
    SensorSource, TempSource, DEFAULT_FUNCTION_UID,
};
use axum::extract::State;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ops::Not;
use strum::{Display, EnumString};
use uuid::Uuid;

mod tuning;

use tuning::{SetupEntry, SmoothingSpec, MIN_CURVE_POINTS, MIN_CURVE_TEMP_SPREAD, TUNING};

/// The cooling role a fan plays. Assigned explicitly by the user: fan roles cannot be
/// reliably auto-detected (an AIO pump can be wired to an ordinary motherboard fan header),
/// so a wrong guess is worse than none.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Display, EnumString, Serialize, Deserialize, JsonSchema,
)]
pub enum FanKind {
    CpuCooler,
    GpuFan,
    AioRadiator,
    AioPump,
    CaseIntake,
    CaseExhaust,
    LaptopFan,
}

/// The noise/performance tradeoff applied to a generated profile.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Display, EnumString, Serialize, Deserialize, JsonSchema,
)]
pub enum Preset {
    Silent,
    Balanced,
    Performance,
}

/// A case-fan mounting position. Label only: it affects generated profile names, never the
/// generated curve.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Display, EnumString, Serialize, Deserialize, JsonSchema,
)]
pub enum FanPosition {
    Top,
    Front,
    Back,
    Bottom,
}

/// Which way the case fans are biased against each other. Both roles share one thermal demand;
/// the slowed role runs a fixed step below it.
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Display,
    EnumString,
    Serialize,
    Deserialize,
    JsonSchema,
)]
pub enum CasePressure {
    /// Exhaust runs below intake, so more air is pushed in than pulled out. Keeps dust out.
    #[default]
    Positive,
    /// Intake runs below exhaust, so more air is pulled out than pushed in.
    Negative,
    /// Intake and exhaust run alike.
    Neutral,
}

/// Which temperature a laptop fan should follow. Honored only when the fan's kind is
/// `LaptopFan`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Display, EnumString, Serialize, Deserialize, JsonSchema,
)]
pub enum LaptopTempStrategy {
    /// An EMA custom sensor wrapping the real CPU temp. Sensible default for most laptops.
    EmaCpu,
    /// The `ThinkPad` CPU temp sensor read directly.
    ThinkpadSensor,
    /// A Mix(CPU, GPU) using the Max function, so a disabled dGPU reading 0C is ignored.
    MixCpuGpu,
}

/// One fan the user has assigned a cooling role to. Fans the user skips are omitted from
/// the request entirely.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FanAssignment {
    pub device_uid: DeviceUID,
    pub channel_name: ChannelName,
    pub kind: FanKind,

    /// Case-fan mounting position, used only to name the generated profile.
    pub position: Option<FanPosition>,

    /// Laptop temp strategy, honored only when `kind` is `LaptopFan`.
    pub laptop_temp_strategy: Option<LaptopTempStrategy>,
}

/// The canonical system temps the user has identified, pre-filled by the UI but verified by
/// the user. Each is optional because not every system exposes all of them (no dGPU,
/// air-cooled, no ambient probe). A CPU temp is the minimum needed to generate anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct KeyTemps {
    pub cpu: Option<TempSource>,
    pub gpu: Option<TempSource>,
    pub liquid: Option<TempSource>,
    pub ambient: Option<TempSource>,
}

/// A per-kind preset that overrides the global preset for one kind. Case intake and exhaust
/// are coupled (they share one base Mix profile), so both must carry the same preset; that
/// is enforced at the generation boundary, not by the type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PresetOverride {
    pub kind: FanKind,
    pub preset: Preset,
}

/// The full input to one profile-generation run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct GenerateProfilesRequest {
    pub assignments: Vec<FanAssignment>,
    pub key_temps: KeyTemps,
    pub global_preset: Preset,

    #[serde(default)]
    pub preset_overrides: Vec<PresetOverride>,

    /// The case-fan pressure bias. Omitted means `Positive`.
    #[serde(default)]
    pub case_pressure: CasePressure,
}

impl GenerateProfilesRequest {
    fn effective_preset(&self, kind: FanKind) -> Preset {
        self.preset_overrides
            .iter()
            .find(|override_entry| override_entry.kind == kind)
            .map_or(self.global_preset, |override_entry| override_entry.preset)
    }
}

/// A fan-to-profile assignment the run proposes. `replaces_profile_name` is set when the
/// channel already has a non-default profile that Create & Apply would replace, so the UI
/// can warn the user before overwriting it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ChannelAssignment {
    pub device_uid: DeviceUID,
    pub channel_name: ChannelName,
    pub profile_uid: ProfileUID,
    pub replaces_profile_name: Option<String>,
}

/// The proposed result of a generation run. Nothing here is persisted; the UI previews it
/// and the user confirms before the existing create endpoints persist it.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GenerateProfilesResponse {
    pub custom_sensors: Vec<CustomSensor>,
    pub functions: Vec<Function>,
    pub profiles: Vec<Profile>,
    pub assignments: Vec<ChannelAssignment>,
}

/// Persists nothing: the UI previews the result and the user confirms before it is saved.
pub async fn generate(
    State(AppState {
        device_handle,
        calibration_handle,
        profile_handle,
        function_handle,
        custom_sensor_handle,
        ..
    }): State<AppState>,
    Json(request): Json<GenerateProfilesRequest>,
) -> Result<Json<GenerateProfilesResponse>, CCError> {
    let mut devices = device_handle.devices_get().await?;
    verify_key_temps(&request.key_temps, |source| {
        devices.iter().any(|device| {
            device.uid == source.device_uid && device.info.temps.contains_key(&source.temp_name)
        })
    })?;
    let calibration_map = build_calibration_map(&calibration_handle).await;
    apply_effective_speed_options(&mut devices, &calibration_map);
    let calibrated_channels = calibration_map
        .iter()
        .filter(|(_, calibration)| calibration.true_to_device(100).is_some())
        .map(|(key, _)| key.clone())
        .collect();
    let context = DeviceContext::from_devices(&devices, calibrated_channels);
    let profiles = profile_handle.get_all().await?;
    let functions = function_handle.get_all().await?;
    let custom_sensors = custom_sensor_handle.get_all().await?;
    let existing = Existing::from_entities(&profiles, &functions, &custom_sensors);
    generate_proposal(&request, &context, &existing).map(Json)
}

/// The proposal writes the key temps' names into the names and ids it proposes, so each must
/// be a temp a device reports now, not any text a client sends. `reports` says whether one is.
fn verify_key_temps(
    key_temps: &KeyTemps,
    reports: impl Fn(&TempSource) -> bool,
) -> Result<(), CCError> {
    let sources = [
        &key_temps.cpu,
        &key_temps.gpu,
        &key_temps.liquid,
        &key_temps.ambient,
    ];
    for source in sources.into_iter().flatten() {
        if reports(source).not() {
            // Debug form: the name is client text, and may hold control characters.
            return Err(CCError::UserError {
                msg: format!(
                    "Temp {:?} not found on device {:?}",
                    source.temp_name, source.device_uid
                ),
            });
        }
    }
    Ok(())
}

/// Pure and synchronous, so it is unit-testable without the daemon's live state.
fn generate_proposal(
    request: &GenerateProfilesRequest,
    context: &DeviceContext,
    existing: &Existing,
) -> Result<GenerateProfilesResponse, CCError> {
    validate_case_preset_coupling(request)?;
    let mut proposal = Proposal::with_capacity(request.assignments.len(), existing);
    for assignment in &request.assignments {
        let preset = request.effective_preset(assignment.kind);
        add_assignment(&mut proposal, context, request, assignment, preset)?;
    }
    Ok(proposal.into_response())
}

/// Case intake and exhaust share one base profile, so they must use the same preset.
fn validate_case_preset_coupling(request: &GenerateProfilesRequest) -> Result<(), CCError> {
    let has_case_fan = request
        .assignments
        .iter()
        .any(|assignment| matches!(assignment.kind, FanKind::CaseIntake | FanKind::CaseExhaust));
    if has_case_fan.not() {
        return Ok(());
    }
    if request.effective_preset(FanKind::CaseIntake)
        != request.effective_preset(FanKind::CaseExhaust)
    {
        return Err(CCError::UserError {
            msg: "Case intake and exhaust must use the same preset".to_string(),
        });
    }
    Ok(())
}

/// The Calibrated marker keeps reuse-by-name on a later run from handing a calibrated fan a
/// raw-scale profile.
fn profile_name(label: &str, preset: Preset, duty: ChannelDuty) -> String {
    if duty.calibrated {
        format!("{label} ({preset}, Calibrated)")
    } else {
        format!("{label} ({preset})")
    }
}

/// The match is exhaustive, so adding a kind is a compile error until it is handled here.
fn add_assignment(
    proposal: &mut Proposal,
    context: &DeviceContext,
    request: &GenerateProfilesRequest,
    assignment: &FanAssignment,
    preset: Preset,
) -> Result<(), CCError> {
    let key_temps = &request.key_temps;
    match assignment.kind {
        FanKind::CpuCooler => {
            let cpu_temp = key_temps.cpu.as_ref().ok_or_else(|| CCError::UserError {
                msg: "A CPU air cooler was assigned but no CPU temp was selected".to_string(),
            })?;
            add_cpu_cooler(proposal, context, assignment, cpu_temp, preset)?;
        }
        FanKind::GpuFan => {
            let gpu_temp = key_temps.gpu.as_ref().ok_or_else(|| CCError::UserError {
                msg: "A GPU fan was assigned but no GPU temp was selected".to_string(),
            })?;
            add_gpu_fan(proposal, context, assignment, gpu_temp, preset)?;
        }
        FanKind::CaseIntake => {
            add_case_fan(
                proposal,
                context,
                key_temps,
                assignment,
                preset,
                CaseRole::Intake.airflow(request.case_pressure),
            )?;
        }
        FanKind::CaseExhaust => {
            add_case_fan(
                proposal,
                context,
                key_temps,
                assignment,
                preset,
                CaseRole::Exhaust.airflow(request.case_pressure),
            )?;
        }
        FanKind::AioPump => add_aio_pump(proposal, context, key_temps, assignment, preset)?,
        FanKind::AioRadiator => add_aio_radiator(proposal, context, key_temps, assignment, preset)?,
        FanKind::LaptopFan => add_laptop_fan(proposal, context, key_temps, assignment, preset)?,
    }
    Ok(())
}

/// The curve floor is raised to the channel's minimum duty so a low Silent floor never stalls
/// the fan.
fn add_cpu_cooler(
    proposal: &mut Proposal,
    context: &DeviceContext,
    assignment: &FanAssignment,
    cpu_temp: &TempSource,
    preset: Preset,
) -> Result<(), CCError> {
    let entry = TUNING.cpu_cooler.get(preset);
    let duty = context.duty_for(assignment, true);
    let profile_uid = build_from_entry(
        proposal,
        context,
        entry,
        cpu_temp,
        &profile_name("CPU Cooler", preset, duty),
        duty,
    )?;
    proposal.assign(assignment, profile_uid);
    Ok(())
}

/// The curve may idle at 0% to preserve the card's zero-RPM behavior, so its floor is NOT
/// raised to the channel minimum.
fn add_gpu_fan(
    proposal: &mut Proposal,
    context: &DeviceContext,
    assignment: &FanAssignment,
    gpu_temp: &TempSource,
    preset: Preset,
) -> Result<(), CCError> {
    let entry = TUNING.gpu_fan.get(preset);
    let duty = context.duty_for(assignment, false);
    let profile_uid = build_from_entry(
        proposal,
        context,
        entry,
        gpu_temp,
        &profile_name("GPU Fan", preset, duty),
        duty,
    )?;
    proposal.assign(assignment, profile_uid);
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum CaseRole {
    Intake,
    Exhaust,
}

impl CaseRole {
    fn airflow(self, pressure: CasePressure) -> CaseAirflow {
        match (pressure, self) {
            (CasePressure::Positive, CaseRole::Exhaust) => CaseAirflow::Slowed {
                label: EXHAUST_LABEL,
                rival_label: INTAKE_LABEL,
            },
            (CasePressure::Negative, CaseRole::Intake) => CaseAirflow::Slowed {
                label: INTAKE_LABEL,
                rival_label: EXHAUST_LABEL,
            },
            (CasePressure::Positive, CaseRole::Intake)
            | (CasePressure::Negative, CaseRole::Exhaust)
            | (CasePressure::Neutral, CaseRole::Intake | CaseRole::Exhaust) => CaseAirflow::Demand,
        }
    }
}

const INTAKE_LABEL: &str = "Case Intake";
const EXHAUST_LABEL: &str = "Case Exhaust";

#[derive(Debug, Clone, Copy)]
enum CaseAirflow {
    /// The base as it stands: this fan is the airflow demand.
    Demand,
    /// An Overlay running the `[case.pressure]` bias below the base, named by `label`. The other
    /// role's overlay, named by `rival_label`, has the same definition and must not stand in.
    Slowed {
        label: &'static str,
        rival_label: &'static str,
    },
}

/// Intake and exhaust resolve to the same base via de-duplication.
fn add_case_fan(
    proposal: &mut Proposal,
    context: &DeviceContext,
    key_temps: &KeyTemps,
    assignment: &FanAssignment,
    preset: Preset,
    airflow: CaseAirflow,
) -> Result<(), CCError> {
    // Case members idle near stop, so the floor is the overlay's, not the channel's.
    let duty = context.duty_for(assignment, false);
    let base_uid = build_case_base(proposal, context, key_temps, preset, duty)?;
    let profile_uid = match airflow {
        // Wrapping the demand in an overlay that only lifted a 0% base would add an entity the
        // user has to look through to reach the curve, for a floor the member curves already sit
        // well above.
        CaseAirflow::Demand => base_uid,
        CaseAirflow::Slowed { label, rival_label } => {
            let overlay = build_overlay_profile(
                &profile_name(label, preset, duty),
                base_uid,
                bias_offset_profile(TUNING.case.pressure.bias_percent),
            );
            proposal.intern_profile_apart_from(overlay, &profile_name(rival_label, preset, duty))
        }
    };
    proposal.assign(assignment, profile_uid);
    Ok(())
}

fn build_case_base(
    proposal: &mut Proposal,
    context: &DeviceContext,
    key_temps: &KeyTemps,
    preset: Preset,
    duty: ChannelDuty,
) -> Result<ProfileUID, CCError> {
    let cpu_temp = key_temps.cpu.as_ref().ok_or_else(|| CCError::UserError {
        msg: "Case fans were assigned but no CPU temp was selected".to_string(),
    })?;
    let cpu_member_uid = build_case_member(proposal, context, cpu_temp, preset, "CPU", duty)?;
    let Some(gpu_temp) = key_temps.gpu.as_ref() else {
        return Ok(cpu_member_uid);
    };
    let gpu_member_uid = build_case_member(proposal, context, gpu_temp, preset, "GPU", duty)?;
    Ok(intern_max_mix(
        proposal,
        &profile_name("Case Airflow", preset, duty),
        [cpu_member_uid, gpu_member_uid],
    ))
}

fn build_case_member(
    proposal: &mut Proposal,
    context: &DeviceContext,
    temp: &TempSource,
    preset: Preset,
    label: &str,
    duty: ChannelDuty,
) -> Result<ProfileUID, CCError> {
    let entry = TUNING.case.member.get(preset);
    build_from_entry(
        proposal,
        context,
        entry,
        temp,
        &profile_name(&format!("Case {label}"), preset, duty),
        duty,
    )
}

/// Slowed-role overlay offset: output = base - bias%, and never below `SLOWED_DUTY_MIN` while
/// the base is running. Running one role `bias` below the shared thermal demand tilts the case
/// pressure toward the other role.
///
/// A graph offset, since a static one stops the slowed fan whenever the base is at or below the
/// bias, which a calibrated fan's low idle is. The offset grows with the base, one for one, until
/// it reaches the bias at the knee, so the output holds the minimum up to there and follows the
/// base from then on:
///
/// ```text
/// base    0   1   1 + bias   100
/// offset  0   0    -bias    -bias
/// ```
fn bias_offset_profile(bias: Duty) -> Vec<(Duty, Offset)> {
    assert!(bias <= 100, "bias_percent is validated");
    let knee = (SLOWED_DUTY_MIN + bias).min(100);
    let knee_offset = -Offset::try_from(knee - SLOWED_DUTY_MIN).expect("at most 99, fits i8");
    let mut profile = vec![
        (0, 0),
        (SLOWED_DUTY_MIN, 0),
        (knee, knee_offset),
        (100, knee_offset),
    ];
    // A bias of 0 or of 99 and more puts two points on one duty.
    profile.dedup_by_key(|(duty, _)| *duty);
    profile
}

const SLOWED_DUTY_MIN: Duty = 1;

/// Identical members intern to one UID, as when one temp is picked for both CPU and GPU. The
/// engine cannot apply a Mix that lists a profile twice, and the Max of a profile with itself is
/// that profile, so the member stands in for the Mix.
///
/// The Mix's own function is the default identity: the members already carry their curves and
/// smoothing.
fn intern_max_mix(proposal: &mut Proposal, name: &str, member_uids: [ProfileUID; 2]) -> ProfileUID {
    let [first_uid, second_uid] = member_uids;
    if first_uid == second_uid {
        return first_uid;
    }
    proposal.intern_profile(Profile {
        uid: Uuid::new_v4().to_string(),
        name: name.to_string(),
        function_uid: DEFAULT_FUNCTION_UID.to_string(),
        kind: ProfileKind::Mix {
            member_profile_uids: vec![first_uid, second_uid],
            mix_function_type: Some(ProfileMixFunctionType::Max),
        },
    })
}

/// Its own function is the default identity: the offset is the transform.
fn build_overlay_profile(
    name: &str,
    base_uid: ProfileUID,
    offset_profile: Vec<(Duty, Offset)>,
) -> Profile {
    Profile {
        uid: Uuid::new_v4().to_string(),
        name: name.to_string(),
        function_uid: DEFAULT_FUNCTION_UID.to_string(),
        kind: ProfileKind::Overlay {
            member_profile_uids: vec![base_uid],
            offset_profile: Some(offset_profile),
        },
    }
}

/// The pump pulls heat off the CPU die, so it tracks the CPU temp, with liquid as the fallback.
fn add_aio_pump(
    proposal: &mut Proposal,
    context: &DeviceContext,
    key_temps: &KeyTemps,
    assignment: &FanAssignment,
    preset: Preset,
) -> Result<(), CCError> {
    let entry = TUNING.aio_pump.get(preset);
    let duty = context.duty_for(assignment, true);
    let name = profile_name("AIO Pump", preset, duty);
    let profile_uid = match entry {
        SetupEntry::Fixed { duty: fixed } => {
            proposal.intern_profile(build_fixed_profile(&name, duty.apply_to_duty(*fixed)))
        }
        SetupEntry::Graph { .. } => {
            let base = key_temps
                .cpu
                .as_ref()
                .or(key_temps.liquid.as_ref())
                .ok_or_else(|| CCError::UserError {
                    msg: "An AIO pump was assigned but no CPU or liquid temp was selected"
                        .to_string(),
                })?;
            build_from_entry(proposal, context, entry, base, &name, duty)?
        }
    };
    proposal.assign(assignment, profile_uid);
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum RadiatorBand {
    Delta,
    Liquid,
    Cpu,
}

impl RadiatorBand {
    /// Names the signal in a Mix member's profile name, so the entity list says what it follows.
    fn label(self) -> &'static str {
        match self {
            Self::Delta => "Delta",
            Self::Liquid => "Liquid",
            Self::Cpu => "CPU",
        }
    }
}

/// Selecting a GPU temp makes the result a Mix(loop, GPU) Max: the loop never carries GPU
/// heat, but radiator fans move the case air that does. The choice is the user's, made by picking
/// (or leaving out) a GPU temp, so no system state is consulted to decide it.
fn add_aio_radiator(
    proposal: &mut Proposal,
    context: &DeviceContext,
    key_temps: &KeyTemps,
    assignment: &FanAssignment,
    preset: Preset,
) -> Result<(), CCError> {
    let duty = context.duty_for(assignment, true);
    let gpu_temp = key_temps.gpu.as_ref();
    let loop_uid = build_radiator_loop(
        proposal,
        context,
        key_temps,
        preset,
        duty,
        gpu_temp.is_some(),
    )?;
    let profile_uid = match gpu_temp {
        Some(gpu_temp) => build_radiator_mix(proposal, context, gpu_temp, preset, duty, loop_uid)?,
        None => loop_uid,
    };
    proposal.assign(assignment, profile_uid);
    Ok(())
}

/// Carries the channel's minimum-duty floor, so the Mix's Max output can never fall below it
/// whatever the GPU member contributes. `mixes_gpu` only picks the name: standing alone it is the
/// profile the fan is assigned, mixed it is a member and says which signal it follows.
fn build_radiator_loop(
    proposal: &mut Proposal,
    context: &DeviceContext,
    key_temps: &KeyTemps,
    preset: Preset,
    duty: ChannelDuty,
    mixes_gpu: bool,
) -> Result<ProfileUID, CCError> {
    let (source, band) = resolve_radiator_source(proposal, context, key_temps)?;
    let entry = match band {
        RadiatorBand::Delta => TUNING.aio_radiator.delta.get(preset),
        RadiatorBand::Liquid => TUNING.aio_radiator.liquid.get(preset),
        RadiatorBand::Cpu => TUNING.cpu_cooler.get(preset),
    };
    let label = if mixes_gpu {
        format!("AIO Radiator {}", band.label())
    } else {
        "AIO Radiator".to_string()
    };
    let name = profile_name(&label, preset, duty);
    // Radiator follows a raw source (liquid and Delta are already slow-moving), so the cpu_cooler
    // fallback's smoothing is intentionally bypassed via build_entry_with_source.
    Ok(build_entry_with_source(
        proposal, entry, source, &name, duty,
    ))
}

/// The member reuses the `gpu_fan` curve, which is the one shaped to contribute nothing until the
/// card is genuinely hot: it opens at 0%, so an idle card leaves the loop curve in charge of the
/// fan.
fn build_radiator_mix(
    proposal: &mut Proposal,
    context: &DeviceContext,
    gpu_temp: &TempSource,
    preset: Preset,
    duty: ChannelDuty,
    loop_uid: ProfileUID,
) -> Result<ProfileUID, CCError> {
    // The member must be able to idle below the loop curve, so it does not take the channel floor.
    let member_duty = ChannelDuty {
        floor: None,
        calibrated: duty.calibrated,
    };
    let gpu_uid = build_from_entry(
        proposal,
        context,
        TUNING.gpu_fan.get(preset),
        gpu_temp,
        &profile_name("AIO Radiator GPU", preset, member_duty),
        member_duty,
    )?;
    Ok(intern_max_mix(
        proposal,
        &profile_name("AIO Radiator", preset, duty),
        [loop_uid, gpu_uid],
    ))
}

fn resolve_radiator_source(
    proposal: &mut Proposal,
    context: &DeviceContext,
    key_temps: &KeyTemps,
) -> Result<(TempSource, RadiatorBand), CCError> {
    if let (Some(liquid), Some(ambient), Some(custom_sensors_device_uid)) = (
        key_temps.liquid.as_ref(),
        key_temps.ambient.as_ref(),
        context.custom_sensors_device_uid.as_ref(),
    ) {
        let sensor_id =
            proposal.intern_custom_sensor(build_delta_sensor(liquid.clone(), ambient.clone()))?;
        let source = TempSource {
            temp_name: sensor_id,
            device_uid: custom_sensors_device_uid.clone(),
        };
        return Ok((source, RadiatorBand::Delta));
    }
    if let Some(liquid) = key_temps.liquid.as_ref() {
        return Ok((liquid.clone(), RadiatorBand::Liquid));
    }
    if let Some(cpu) = key_temps.cpu.as_ref() {
        return Ok((cpu.clone(), RadiatorBand::Cpu));
    }
    Err(CCError::UserError {
        msg: "An AIO radiator was assigned but no liquid or CPU temp was selected".to_string(),
    })
}

/// Liquid minus ambient is the loop's thermal load, independent of room temperature. The
/// engine's Delta is the absolute spread between sources, so order does not matter.
fn build_delta_sensor(liquid: TempSource, ambient: TempSource) -> CustomSensor {
    CustomSensor {
        id: format!("Auto Delta {} {}", liquid.temp_name, ambient.temp_name),
        metric: CustomSensorMetric::Temp,
        kind: CustomSensorKind::Mix {
            mix_function: CustomSensorMixFunctionType::Delta,
            sources: vec![
                SensorSource::from_temp(liquid, 1),
                SensorSource::from_temp(ambient, 1),
            ],
        },
        children: Vec::new(),
        parents: Vec::new(),
    }
}

fn build_fixed_profile(name: &str, duty: Duty) -> Profile {
    Profile {
        uid: Uuid::new_v4().to_string(),
        name: name.to_string(),
        function_uid: DEFAULT_FUNCTION_UID.to_string(),
        kind: ProfileKind::Fixed {
            speed_fixed: Some(duty),
        },
    }
}

/// Laptops run hot and hold heat, so every preset uses downward-only hysteresis and the quieter
/// ones sustain via a short EMA window and a high knee.
fn add_laptop_fan(
    proposal: &mut Proposal,
    context: &DeviceContext,
    key_temps: &KeyTemps,
    assignment: &FanAssignment,
    preset: Preset,
) -> Result<(), CCError> {
    let strategy = assignment
        .laptop_temp_strategy
        .unwrap_or(LaptopTempStrategy::EmaCpu);
    let duty = context.duty_for(assignment, laptop_holds_floor(preset));
    let profile_uid = match strategy {
        LaptopTempStrategy::MixCpuGpu if key_temps.gpu.is_some() => {
            build_laptop_mix(proposal, context, key_temps, preset, duty)?
        }
        LaptopTempStrategy::ThinkpadSensor => {
            build_laptop_graph(proposal, context, key_temps, preset, false, duty)?
        }
        // EmaCpu, or MixCpuGpu with no GPU temp (degrade to the EMA-CPU default).
        _ => build_laptop_graph(proposal, context, key_temps, preset, true, duty)?,
    };
    proposal.assign(assignment, profile_uid);
    Ok(())
}

/// Silent and Balanced idle the fan off below their first knee, so their floor is NOT raised to
/// the channel minimum. Performance has no 0% entry and keeps the clamp so it stays spinning.
fn laptop_holds_floor(preset: Preset) -> bool {
    match preset {
        Preset::Silent | Preset::Balanced => false,
        Preset::Performance => true,
    }
}

fn build_laptop_graph(
    proposal: &mut Proposal,
    context: &DeviceContext,
    key_temps: &KeyTemps,
    preset: Preset,
    smooth: bool,
    duty: ChannelDuty,
) -> Result<ProfileUID, CCError> {
    let cpu = key_temps.cpu.as_ref().ok_or_else(|| CCError::UserError {
        msg: "A laptop fan was assigned but no CPU temp was selected".to_string(),
    })?;
    let entry = TUNING.laptop.get(preset);
    let name = profile_name("Laptop Fan", preset, duty);
    let profile_uid = if smooth {
        build_from_entry(proposal, context, entry, cpu, &name, duty)?
    } else {
        build_entry_with_source(proposal, entry, cpu.clone(), &name, duty)
    };
    Ok(profile_uid)
}

fn build_laptop_mix(
    proposal: &mut Proposal,
    context: &DeviceContext,
    key_temps: &KeyTemps,
    preset: Preset,
    duty: ChannelDuty,
) -> Result<ProfileUID, CCError> {
    let cpu = key_temps.cpu.as_ref().ok_or_else(|| CCError::UserError {
        msg: "A laptop fan was assigned but no CPU temp was selected".to_string(),
    })?;
    let gpu = key_temps.gpu.as_ref().ok_or_else(|| CCError::UserError {
        msg: "A laptop Mix source needs a GPU temp".to_string(),
    })?;
    let cpu_member = build_laptop_member(proposal, context, cpu, preset, duty)?;
    let gpu_member = build_laptop_member(proposal, context, gpu, preset, duty)?;
    Ok(intern_max_mix(
        proposal,
        &profile_name("Laptop Mix", preset, duty),
        [cpu_member, gpu_member],
    ))
}

fn build_laptop_member(
    proposal: &mut Proposal,
    context: &DeviceContext,
    temp: &TempSource,
    preset: Preset,
    duty: ChannelDuty,
) -> Result<ProfileUID, CCError> {
    let entry = TUNING.laptop.get(preset);
    build_from_entry(
        proposal,
        context,
        entry,
        temp,
        &profile_name(&format!("Laptop {}", temp.temp_name), preset, duty),
        duty,
    )
}

/// The entry's smoothing is NOT applied here: the caller resolves the source, so kinds that
/// follow a raw signal (radiator, laptop `ThinkPad` sensor) can bypass smoothing.
fn build_entry_with_source(
    proposal: &mut Proposal,
    entry: &SetupEntry,
    source: TempSource,
    name: &str,
    duty: ChannelDuty,
) -> ProfileUID {
    match entry {
        SetupEntry::Fixed { duty: fixed } => {
            proposal.intern_profile(build_fixed_profile(name, duty.apply_to_duty(*fixed)))
        }
        SetupEntry::Graph {
            curve, function, ..
        } => {
            let function_uid = proposal.intern_function(build_function(function));
            let curve = duty.apply_to_curve(curve.clone());
            assert_valid_curve(&curve);
            proposal.intern_profile(build_graph_profile(name, source, function_uid, curve))
        }
    }
}

fn build_from_entry(
    proposal: &mut Proposal,
    context: &DeviceContext,
    entry: &SetupEntry,
    base_temp: &TempSource,
    name: &str,
    duty: ChannelDuty,
) -> Result<ProfileUID, CCError> {
    let source = match entry {
        SetupEntry::Graph { smoothing, .. } => {
            resolve_entry_source(proposal, context, base_temp, smoothing.as_ref())?
        }
        SetupEntry::Fixed { .. } => base_temp.clone(),
    };
    Ok(build_entry_with_source(proposal, entry, source, name, duty))
}

fn resolve_entry_source(
    proposal: &mut Proposal,
    context: &DeviceContext,
    base: &TempSource,
    smoothing: Option<&SmoothingSpec>,
) -> Result<TempSource, CCError> {
    let Some(smoothing) = smoothing else {
        return Ok(base.clone());
    };
    let Some(custom_sensors_device_uid) = context.custom_sensors_device_uid.clone() else {
        return Ok(base.clone());
    };
    let sensor_id = proposal
        .intern_custom_sensor(build_ema_sensor(base.clone(), smoothing.ema_window_seconds))?;
    Ok(TempSource {
        temp_name: sensor_id,
        device_uid: custom_sensors_device_uid,
    })
}

fn build_function(name: &str) -> Function {
    let spec = TUNING
        .functions
        .get(name)
        .expect("tuning function name is validated at load");
    let has_standard_fields =
        spec.deviance.is_some() || spec.only_downward.is_some() || spec.response_delay.is_some();
    let kind = if has_standard_fields {
        FunctionKind::Standard {
            deviance: spec.deviance,
            only_downward: spec.only_downward,
            response_delay: spec.response_delay,
            stabilization_window_up: 0,
            stabilization_window_down: 0,
        }
    } else {
        FunctionKind::Identity
    };
    let defaults = Function::default();
    Function {
        uid: Uuid::new_v4().to_string(),
        name: spec.name.clone(),
        step_size_min: spec.step_size_min.unwrap_or(defaults.step_size_min),
        step_size_max: spec.step_size_max.unwrap_or(defaults.step_size_max),
        step_size_min_decreasing: spec
            .step_size_min_decreasing
            .unwrap_or(defaults.step_size_min_decreasing),
        step_size_max_decreasing: spec
            .step_size_max_decreasing
            .unwrap_or(defaults.step_size_max_decreasing),
        threshold_hopping: defaults.threshold_hopping,
        bypass_min_at_extremes: defaults.bypass_min_at_extremes,
        kind,
    }
}

/// The id encodes both the source temp name and the window, so fans smoothing the same temp with
/// the same window share one sensor, while differing windows (e.g. the laptop's longer Silent
/// window) stay distinct.
fn build_ema_sensor(source: TempSource, window_seconds: u16) -> CustomSensor {
    CustomSensor {
        id: format!("Auto EMA {} {window_seconds}s", source.temp_name),
        metric: CustomSensorMetric::Temp,
        kind: CustomSensorKind::ExponentialMovingAvg {
            time_window_seconds: window_seconds,
            sources: vec![SensorSource::from_temp(source, 1)],
        },
        children: Vec::new(),
        parents: Vec::new(),
    }
}

/// Every generated curve descends from a validated tuning curve and clamping only raises duties,
/// so these cannot fire in a shipped build; they catch a builder that reshapes a curve on its way
/// through.
fn assert_valid_curve(curve: &[(Temp, Duty)]) {
    debug_assert!(
        curve.len() >= MIN_CURVE_POINTS,
        "curve must have at least {MIN_CURVE_POINTS} points"
    );
    debug_assert!(
        curve.last().map(|point| point.0).unwrap_or_default()
            - curve.first().map(|point| point.0).unwrap_or_default()
            >= MIN_CURVE_TEMP_SPREAD,
        "curve must span at least {MIN_CURVE_TEMP_SPREAD}C"
    );
    debug_assert!(
        curve.windows(2).all(|w| w[0].0 < w[1].0),
        "curve temps must strictly increase"
    );
    debug_assert!(
        curve.windows(2).all(|w| w[0].1 <= w[1].1),
        "curve duties must not decrease"
    );
}

/// The axis range is pinned to the curve's own end points so the UI opens on the curve rather
/// than on a fraction of the device's full temperature range.
fn build_graph_profile(
    name: &str,
    temp_source: TempSource,
    function_uid: FunctionUID,
    speed_profile: Vec<(Temp, Duty)>,
) -> Profile {
    let temp_min = speed_profile.first().map(|point| point.0);
    let temp_max = speed_profile.last().map(|point| point.0);
    debug_assert!(temp_min < temp_max, "axis range must be non-empty");
    Profile {
        uid: Uuid::new_v4().to_string(),
        name: name.to_string(),
        function_uid,
        kind: ProfileKind::Graph {
            speed_profile: Some(speed_profile),
            temp_source: Some(temp_source),
            temp_min,
            temp_max,
        },
    }
}

/// A calibrated channel reads them as true duty (the fraction of the fan's usable RPM span), so the
/// authored PWM curve is converted before it is written into a profile. Everything else takes them
/// as raw PWM. The two scales never share a profile name, or reuse-by-name across runs would hand
/// a calibrated fan a curve written for a raw one.
#[derive(Debug, Clone, Copy)]
struct ChannelDuty {
    /// Raise every duty to at least this, so a low curve cannot stall a fan that needs more to
    /// spin. None for channels that may idle at 0% (a zero-RPM GPU fan, a quiet laptop preset).
    floor: Option<Duty>,
    calibrated: bool,
}

impl ChannelDuty {
    /// Converts to the channel's scale first, then holds the floor. A calibrated channel has no
    /// dead zone left to clear, so its floor is already 0.
    fn apply_to_curve(self, curve: Vec<(Temp, Duty)>) -> Vec<(Temp, Duty)> {
        curve
            .into_iter()
            .map(|(temp, duty)| (temp, self.apply_to_duty(duty)))
            .collect()
    }

    fn apply_to_duty(self, duty: Duty) -> Duty {
        let scaled = if self.calibrated {
            TUNING.scale.pwm_to_true_duty(duty)
        } else {
            duty
        };
        self.floor.map_or(scaled, |floor| scaled.max(floor))
    }
}

struct DeviceContext {
    min_duty_by_channel: HashMap<ChannelKey, Duty>,
    calibrated_channels: HashSet<ChannelKey>,
    custom_sensors_device_uid: Option<DeviceUID>,
}

type ChannelKey = (DeviceUID, ChannelName);

impl DeviceContext {
    /// `calibrated_channels` holds the channels that remap duties, which is the Smooth-calibrated
    /// ones: a Stepped or absent calibration is a passthrough and reads duty as raw PWM.
    fn from_devices(devices: &[DeviceDto], calibrated_channels: HashSet<ChannelKey>) -> Self {
        let mut min_duty_by_channel = HashMap::new();
        let mut custom_sensors_device_uid = None;
        for device in devices {
            if device.d_type == DeviceType::CustomSensors {
                custom_sensors_device_uid = Some(device.uid.clone());
            }
            for (channel_name, channel_info) in &device.info.channels {
                if let Some(speed_options) = channel_info.speed_options() {
                    let key = (device.uid.clone(), channel_name.clone());
                    min_duty_by_channel.insert(key, speed_options.min_duty);
                }
            }
        }
        Self {
            min_duty_by_channel,
            calibrated_channels,
            custom_sensors_device_uid,
        }
    }

    fn duty_for(&self, assignment: &FanAssignment, floored: bool) -> ChannelDuty {
        let key = (
            assignment.device_uid.clone(),
            assignment.channel_name.clone(),
        );
        // A floor of 0 for an unknown channel is fine: a later step fails on that channel.
        ChannelDuty {
            floor: floored.then(|| self.min_duty_by_channel.get(&key).copied().unwrap_or(0)),
            calibrated: self.calibrated_channels.contains(&key),
        }
    }
}

/// What the system already has, indexed by the names this generator produces. Every generated name
/// is deterministic and encodes its kind and preset ("AIO Radiator (Balanced)", "Auto Fan (Silent)",
/// "Auto EMA Tctl 8s"), so a name match is the same entity from an earlier run and the run reuses
/// it instead of minting a suffixed copy. Matching on the definition instead would miss any entity
/// the user has since edited and duplicate it again.
///
/// Reuse is read-only: an existing entity is never rewritten, so edits survive a re-run. The cost
/// is that new tuning does not reach a profile whose name is already taken until the user deletes
/// it.
struct Existing<'a> {
    profile_uid_by_name: HashMap<&'a str, &'a ProfileUID>,
    profile_uid_by_signature: HashMap<String, &'a ProfileUID>,
    function_uid_by_name: HashMap<&'a str, &'a FunctionUID>,
    function_uid_by_signature: HashMap<String, &'a FunctionUID>,
    custom_sensor_by_id: HashMap<&'a str, &'a CustomSensor>,
}

impl<'a> Existing<'a> {
    fn from_entities(
        profiles: &'a [Profile],
        functions: &'a [Function],
        custom_sensors: &'a [CustomSensor],
    ) -> Self {
        Self {
            profile_uid_by_name: profiles
                .iter()
                .map(|profile| (profile.name.as_str(), &profile.uid))
                .collect(),
            profile_uid_by_signature: profiles
                .iter()
                .map(|profile| (profile_signature(profile), &profile.uid))
                .collect(),
            function_uid_by_name: functions
                .iter()
                .map(|function| (function.name.as_str(), &function.uid))
                .collect(),
            function_uid_by_signature: functions
                .iter()
                .map(|function| (function_signature(function), &function.uid))
                .collect(),
            custom_sensor_by_id: custom_sensors
                .iter()
                .map(|sensor| (sensor.id.as_str(), sensor))
                .collect(),
        }
    }

    #[cfg(test)]
    fn empty() -> Self {
        Self {
            profile_uid_by_name: HashMap::new(),
            profile_uid_by_signature: HashMap::new(),
            function_uid_by_name: HashMap::new(),
            function_uid_by_signature: HashMap::new(),
            custom_sensor_by_id: HashMap::new(),
        }
    }
}

/// Custom sensors, functions, and profiles sharing a definition are de-duplicated, so the user's
/// lists are not cluttered with copies.
struct Proposal<'a> {
    custom_sensors: Vec<CustomSensor>,
    functions: Vec<Function>,
    profiles: Vec<Profile>,
    assignments: Vec<ChannelAssignment>,
    custom_sensor_id_by_signature: HashMap<String, TempName>,
    function_uid_by_signature: HashMap<String, FunctionUID>,
    profile_uid_by_signature: HashMap<String, ProfileUID>,
    existing: &'a Existing<'a>,
}

impl<'a> Proposal<'a> {
    fn with_capacity(fan_count: usize, existing: &'a Existing<'a>) -> Self {
        Self {
            custom_sensors: Vec::new(),
            functions: Vec::with_capacity(fan_count),
            profiles: Vec::with_capacity(fan_count),
            assignments: Vec::with_capacity(fan_count),
            custom_sensor_id_by_signature: HashMap::new(),
            function_uid_by_signature: HashMap::with_capacity(fan_count),
            profile_uid_by_signature: HashMap::with_capacity(fan_count),
            existing,
        }
    }

    /// A sensor's id is its name, so an existing id is a reuse.
    ///
    /// The generated id names only the temp, and two devices can each have a `temp1`. An id held
    /// by a sensor that reads something else is therefore a different sensor: this one then
    /// takes an id that also names its device.
    ///
    /// That id can be taken too: the sources of a saved sensor are the user's to edit, and
    /// device uids can share their first characters. The request is then refused.
    fn intern_custom_sensor(&mut self, mut sensor: CustomSensor) -> Result<TempName, CCError> {
        if self.id_reads_other_sources(&sensor) {
            sensor.id = id_with_device(&sensor);
            if self.id_reads_other_sources(&sensor) {
                return Err(CCError::UserError {
                    msg: format!(
                        "The custom sensor '{}' already exists and reads other sources",
                        sensor.id
                    ),
                });
            }
        }
        if self
            .existing
            .custom_sensor_by_id
            .contains_key(sensor.id.as_str())
        {
            return Ok(sensor.id);
        }
        let signature = custom_sensor_signature(&sensor);
        if let Some(existing_id) = self.custom_sensor_id_by_signature.get(&signature) {
            return Ok(existing_id.clone());
        }
        let id = sensor.id.clone();
        self.custom_sensor_id_by_signature
            .insert(signature, id.clone());
        self.custom_sensors.push(sensor);
        Ok(id)
    }

    /// Only the sources are compared: a sensor the user has since edited, say to another window,
    /// is still the same sensor.
    fn id_reads_other_sources(&self, sensor: &CustomSensor) -> bool {
        self.existing
            .custom_sensor_by_id
            .get(sensor.id.as_str())
            .copied()
            .into_iter()
            .chain(self.custom_sensors.iter())
            .any(|other| other.id == sensor.id && other.sources() != sensor.sources())
    }

    fn intern_function(&mut self, function: Function) -> FunctionUID {
        let signature = function_signature(&function);
        if let Some(existing_uid) = self
            .existing
            .function_uid_by_name
            .get(function.name.as_str())
            .or_else(|| self.existing.function_uid_by_signature.get(&signature))
        {
            let uid = (*existing_uid).clone();
            self.function_uid_by_signature
                .insert(signature, uid.clone());
            return uid;
        }
        if let Some(existing_uid) = self.function_uid_by_signature.get(&signature) {
            return existing_uid.clone();
        }
        let uid = function.uid.clone();
        self.function_uid_by_signature
            .insert(signature, uid.clone());
        self.functions.push(function);
        uid
    }

    /// Matching the name catches an earlier run's profile even if the user has since edited it;
    /// matching the definition catches one an earlier run stored under a different name, which
    /// happens because identical members collapse onto whichever kind was built first. Recording
    /// the signature of what would have been built lets the rest of this run collapse onto the
    /// reused entity too.
    fn intern_profile(&mut self, profile: Profile) -> ProfileUID {
        self.intern_profile_unless(profile, None)
    }

    /// As `intern_profile`, but the existing profile named `rival_name` never matches by
    /// definition. The intake and exhaust pressure overlays share one definition, and without
    /// this a run that slows intake would hand those fans the profile named for exhaust.
    fn intern_profile_apart_from(&mut self, profile: Profile, rival_name: &str) -> ProfileUID {
        let rival_uid = self.existing.profile_uid_by_name.get(rival_name).copied();
        self.intern_profile_unless(profile, rival_uid)
    }

    fn intern_profile_unless(
        &mut self,
        profile: Profile,
        rival_uid: Option<&ProfileUID>,
    ) -> ProfileUID {
        let signature = profile_signature(&profile);
        let same_definition = self
            .existing
            .profile_uid_by_signature
            .get(&signature)
            .filter(|existing_uid| Some(**existing_uid) != rival_uid);
        if let Some(existing_uid) = self
            .existing
            .profile_uid_by_name
            .get(profile.name.as_str())
            .or(same_definition)
        {
            let uid = (*existing_uid).clone();
            self.profile_uid_by_signature.insert(signature, uid.clone());
            return uid;
        }
        if let Some(existing_uid) = self.profile_uid_by_signature.get(&signature) {
            return existing_uid.clone();
        }
        let uid = profile.uid.clone();
        self.profile_uid_by_signature.insert(signature, uid.clone());
        self.profiles.push(profile);
        uid
    }

    fn assign(&mut self, assignment: &FanAssignment, profile_uid: ProfileUID) {
        self.assignments.push(ChannelAssignment {
            device_uid: assignment.device_uid.clone(),
            channel_name: assignment.channel_name.clone(),
            profile_uid,
            replaces_profile_name: None,
        });
    }

    fn into_response(self) -> GenerateProfilesResponse {
        GenerateProfilesResponse {
            custom_sensors: self.custom_sensors,
            functions: self.functions,
            profiles: self.profiles,
            assignments: self.assignments,
        }
    }
}

/// How much of a device uid goes into a sensor id: as much as the UI shows of one.
const DEVICE_TAG_LEN: usize = 8;

fn id_with_device(sensor: &CustomSensor) -> TempName {
    let devices: Vec<&str> = sensor
        .sources()
        .iter()
        .map(|source| {
            let uid = source.device_uid.as_str();
            uid.get(..DEVICE_TAG_LEN).unwrap_or(uid)
        })
        .collect();
    assert!(devices.is_empty().not(), "generated sensors read a source");
    format!("{} {}", sensor.id, devices.join(" "))
}

fn custom_sensor_signature(sensor: &CustomSensor) -> String {
    format!("{}|{:?}", sensor.id, sensor.kind)
}

/// Excludes UID and name, so two functions that differ only by those are duplicates.
fn function_signature(function: &Function) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{:?}",
        function.step_size_min,
        function.step_size_max,
        function.step_size_min_decreasing,
        function.step_size_max_decreasing,
        function.threshold_hopping,
        function.bypass_min_at_extremes,
        function.kind,
    )
}

/// Excludes UID and name. The `function_uid` is already de-duplicated, so profiles sharing a
/// function and curve collapse together.
fn profile_signature(profile: &Profile) -> String {
    format!("{}|{:?}", profile.function_uid, profile.kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setting::{ProfileType, TempSource};

    fn sample_request() -> GenerateProfilesRequest {
        GenerateProfilesRequest {
            assignments: vec![
                FanAssignment {
                    device_uid: "dev-hwmon-1".to_string(),
                    channel_name: "fan2".to_string(),
                    kind: FanKind::CaseIntake,
                    position: Some(FanPosition::Front),
                    laptop_temp_strategy: None,
                },
                FanAssignment {
                    device_uid: "dev-laptop-1".to_string(),
                    channel_name: "fan1".to_string(),
                    kind: FanKind::LaptopFan,
                    position: None,
                    laptop_temp_strategy: Some(LaptopTempStrategy::EmaCpu),
                },
            ],
            key_temps: KeyTemps {
                cpu: Some(TempSource {
                    temp_name: "Tctl".to_string(),
                    device_uid: "dev-cpu-1".to_string(),
                }),
                gpu: None,
                liquid: None,
                ambient: None,
            },
            global_preset: Preset::Balanced,
            preset_overrides: vec![PresetOverride {
                kind: FanKind::CpuCooler,
                preset: Preset::Performance,
            }],
            case_pressure: CasePressure::Negative,
        }
    }

    #[test]
    fn request_round_trips_through_json() {
        let request = sample_request();
        let json = serde_json::to_string(&request).expect("request serializes");
        let parsed: GenerateProfilesRequest =
            serde_json::from_str(&json).expect("request deserializes");
        assert_eq!(request, parsed);
    }

    #[test]
    fn request_preset_overrides_default_to_empty() {
        let json = r#"{
            "assignments": [],
            "key_temps": {"cpu": null, "gpu": null, "liquid": null, "ambient": null},
            "global_preset": "Silent"
        }"#;
        let parsed: GenerateProfilesRequest =
            serde_json::from_str(json).expect("request without overrides deserializes");
        assert!(parsed.preset_overrides.is_empty());
        assert_eq!(parsed.global_preset, Preset::Silent);
        assert_eq!(
            parsed.case_pressure,
            CasePressure::Positive,
            "an older client that omits the field keeps the positive bias"
        );
    }

    /// The UI sends and matches these exact values.
    #[test]
    fn enum_wire_strings_are_stable() {
        assert_eq!(
            serde_json::to_string(&FanKind::AioPump).unwrap(),
            "\"AioPump\""
        );
        assert_eq!(
            serde_json::to_string(&FanKind::CaseExhaust).unwrap(),
            "\"CaseExhaust\""
        );
        assert_eq!(
            serde_json::to_string(&Preset::Performance).unwrap(),
            "\"Performance\""
        );
        assert_eq!(
            serde_json::to_string(&LaptopTempStrategy::MixCpuGpu).unwrap(),
            "\"MixCpuGpu\""
        );
        assert_eq!(
            serde_json::to_string(&FanPosition::Bottom).unwrap(),
            "\"Bottom\""
        );
        assert_eq!(
            serde_json::to_string(&CasePressure::Negative).unwrap(),
            "\"Negative\""
        );
        assert_eq!(
            serde_json::to_string(&CasePressure::Neutral).unwrap(),
            "\"Neutral\""
        );
    }

    fn cpu_temp() -> TempSource {
        TempSource {
            temp_name: "Tctl".to_string(),
            device_uid: "dev-cpu-1".to_string(),
        }
    }

    fn cpu_cooler_request(channel_names: &[&str], preset: Preset) -> GenerateProfilesRequest {
        let assignments = channel_names
            .iter()
            .map(|channel_name| FanAssignment {
                device_uid: "dev-mb-1".to_string(),
                channel_name: (*channel_name).to_string(),
                kind: FanKind::CpuCooler,
                position: None,
                laptop_temp_strategy: None,
            })
            .collect();
        GenerateProfilesRequest {
            assignments,
            key_temps: KeyTemps {
                cpu: Some(cpu_temp()),
                gpu: None,
                liquid: None,
                ambient: None,
            },
            global_preset: preset,
            preset_overrides: Vec::new(),
            case_pressure: CasePressure::Positive,
        }
    }

    fn gpu_temp() -> TempSource {
        TempSource {
            temp_name: "GPU Temp".to_string(),
            device_uid: "dev-gpu-1".to_string(),
        }
    }

    fn gpu_request(channel_names: &[&str], preset: Preset) -> GenerateProfilesRequest {
        let assignments = channel_names
            .iter()
            .map(|channel_name| FanAssignment {
                device_uid: "dev-mb-1".to_string(),
                channel_name: (*channel_name).to_string(),
                kind: FanKind::GpuFan,
                position: None,
                laptop_temp_strategy: None,
            })
            .collect();
        GenerateProfilesRequest {
            assignments,
            key_temps: KeyTemps {
                cpu: None,
                gpu: Some(gpu_temp()),
                liquid: None,
                ambient: None,
            },
            global_preset: preset,
            preset_overrides: Vec::new(),
            case_pressure: CasePressure::Positive,
        }
    }

    #[test]
    fn key_temps_must_be_reported() {
        let source = |temp_name: &str| TempSource {
            temp_name: temp_name.to_string(),
            device_uid: "cpu".to_string(),
        };
        let key_temps = KeyTemps {
            cpu: Some(source("Tctl")),
            gpu: None,
            liquid: Some(source("bad\u{7}name")),
            ambient: None,
        };

        assert!(verify_key_temps(&key_temps, |_| true).is_ok());
        let refused = verify_key_temps(&key_temps, |s| s.temp_name == "Tctl").unwrap_err();
        assert!(matches!(refused, CCError::UserError { .. }));
        assert!(refused.to_string().contains(r"bad\u{7}name"), "{refused}");
    }

    /// No minimum duties and no calibrated channels, so curves reach profiles in the scale they
    /// were authored in.
    fn test_context() -> DeviceContext {
        DeviceContext {
            min_duty_by_channel: HashMap::new(),
            calibrated_channels: HashSet::new(),
            custom_sensors_device_uid: Some("dev-custom-sensors".to_string()),
        }
    }

    fn context_with_min_duty(
        device_uid: &str,
        channel_name: &str,
        min_duty: Duty,
    ) -> DeviceContext {
        let mut min_duty_by_channel = HashMap::new();
        min_duty_by_channel.insert((device_uid.to_string(), channel_name.to_string()), min_duty);
        DeviceContext {
            min_duty_by_channel,
            calibrated_channels: HashSet::new(),
            custom_sensors_device_uid: Some("dev-custom-sensors".to_string()),
        }
    }

    /// A calibrated channel's effective minimum duty is 0: the mapping absorbs the dead zone.
    fn context_with_calibrated(device_uid: &str, channel_name: &str) -> DeviceContext {
        let mut calibrated_channels = HashSet::new();
        calibrated_channels.insert((device_uid.to_string(), channel_name.to_string()));
        DeviceContext {
            min_duty_by_channel: HashMap::new(),
            calibrated_channels,
            custom_sensors_device_uid: Some("dev-custom-sensors".to_string()),
        }
    }

    #[test]
    fn generates_cpu_cooler_profile_and_function() {
        let response = propose(
            &cpu_cooler_request(&["fan1"], Preset::Balanced),
            &test_context(),
        )
        .expect("generates");
        assert_eq!(response.profiles.len(), 1);
        assert_eq!(response.functions.len(), 1);
        assert_eq!(response.assignments.len(), 1);

        let profile = &response.profiles[0];
        assert_eq!(profile.p_type(), ProfileType::Graph);
        assert_eq!(profile.temp_source(), Some(&cpu_temp()));
        assert!(profile.speed_profile().is_some_and(|c| c.is_empty().not()));

        let function = &response.functions[0];
        assert_eq!(function.only_downward(), Some(true));
        assert_eq!(profile.function_uid, function.uid);
        assert_eq!(response.assignments[0].profile_uid, profile.uid);
        assert!(response.assignments[0].replaces_profile_name.is_none());
    }

    #[test]
    fn dedups_identical_cpu_coolers() {
        let response = propose(
            &cpu_cooler_request(&["fan1", "fan2"], Preset::Balanced),
            &test_context(),
        )
        .expect("generates");
        assert_eq!(response.profiles.len(), 1, "identical profiles share one");
        assert_eq!(response.functions.len(), 1, "identical functions share one");
        assert_eq!(
            response.assignments.len(),
            2,
            "each fan still gets assigned"
        );
        assert_eq!(
            response.assignments[0].profile_uid,
            response.assignments[1].profile_uid
        );
    }

    #[test]
    fn cpu_cooler_without_cpu_temp_errors() {
        let mut request = cpu_cooler_request(&["fan1"], Preset::Balanced);
        request.key_temps.cpu = None;
        assert!(propose(&request, &test_context()).is_err());
    }

    #[test]
    fn effective_preset_uses_override_then_global() {
        let request = sample_request();
        assert_eq!(request.global_preset, Preset::Balanced);
        assert_eq!(
            request.effective_preset(FanKind::CpuCooler),
            Preset::Performance
        );
        assert_eq!(request.effective_preset(FanKind::GpuFan), Preset::Balanced);
    }

    #[test]
    fn empty_assignments_yield_empty_response() {
        let request = GenerateProfilesRequest {
            assignments: Vec::new(),
            key_temps: KeyTemps {
                cpu: None,
                gpu: None,
                liquid: None,
                ambient: None,
            },
            global_preset: Preset::Silent,
            preset_overrides: Vec::new(),
            case_pressure: CasePressure::Positive,
        };
        let response = propose(&request, &test_context()).expect("generates");
        assert!(response.profiles.is_empty());
        assert!(response.functions.is_empty());
        assert!(response.custom_sensors.is_empty());
        assert!(response.assignments.is_empty());
    }

    #[test]
    fn cpu_cooler_silent_wraps_source_in_ema_sensor() {
        let response = propose(
            &cpu_cooler_request(&["fan1"], Preset::Silent),
            &test_context(),
        )
        .expect("generates");
        assert_eq!(response.custom_sensors.len(), 1);
        let sensor = &response.custom_sensors[0];
        assert!(matches!(
            sensor.kind,
            CustomSensorKind::ExponentialMovingAvg { .. }
        ));
        let source = response.profiles[0]
            .temp_source()
            .expect("graph has a source");
        assert_eq!(source.device_uid, "dev-custom-sensors");
        assert_eq!(source.temp_name, sensor.id);
    }

    #[test]
    fn cpu_cooler_balanced_uses_raw_temp() {
        let response = propose(
            &cpu_cooler_request(&["fan1"], Preset::Balanced),
            &test_context(),
        )
        .expect("generates");
        assert!(response.custom_sensors.is_empty());
        assert_eq!(response.profiles[0].temp_source(), Some(&cpu_temp()));
    }

    #[test]
    fn cpu_cooler_curve_floor_clamped_to_min_duty() {
        let context = context_with_min_duty("dev-mb-1", "fan1", 40);
        let response =
            propose(&cpu_cooler_request(&["fan1"], Preset::Silent), &context).expect("generates");
        let curve = response.profiles[0].speed_profile().expect("has curve");
        assert!(curve.iter().all(|(_, duty)| *duty >= 40));
    }

    #[test]
    fn aio_pump_silent_floor_clamped_to_min_duty() {
        let context = context_with_min_duty("dev-aio-1", "fan1", 70);
        let response = propose(
            &aio_request(FanKind::AioPump, Preset::Silent, cpu_only()),
            &context,
        )
        .expect("generates");
        let curve = response.profiles[0].speed_profile().expect("has curve");
        assert!(curve.iter().all(|(_, duty)| *duty >= 70));
    }

    #[test]
    fn aio_radiator_floor_clamped_to_min_duty() {
        let key_temps = KeyTemps {
            cpu: Some(cpu_temp()),
            gpu: None,
            liquid: Some(liquid_temp()),
            ambient: None,
        };
        let context = context_with_min_duty("dev-aio-1", "fan1", 50);
        let response = propose(
            &aio_request(FanKind::AioRadiator, Preset::Silent, key_temps),
            &context,
        )
        .expect("generates");
        let curve = response.profiles[0].speed_profile().expect("has curve");
        assert!(curve.iter().all(|(_, duty)| *duty >= 50));
    }

    #[test]
    fn laptop_performance_uses_raw_temp() {
        let response = propose(
            &laptop_request(Preset::Performance, None, cpu_only()),
            &test_context(),
        )
        .expect("generates");
        assert!(response.custom_sensors.is_empty());
        assert_eq!(response.profiles[0].temp_source(), Some(&cpu_temp()));
    }

    #[test]
    fn laptop_performance_floor_clamped_to_min_duty() {
        let context = context_with_min_duty("dev-laptop-1", "fan1", 50);
        let response = propose(
            &laptop_request(Preset::Performance, None, cpu_only()),
            &context,
        )
        .expect("generates");
        let curve = response.profiles[0].speed_profile().expect("has curve");
        assert!(curve.iter().all(|(_, duty)| *duty >= 50));
    }

    #[test]
    fn laptop_quiet_presets_keep_zero_idle() {
        for preset in [Preset::Silent, Preset::Balanced] {
            let context = context_with_min_duty("dev-laptop-1", "fan1", 50);
            let response =
                propose(&laptop_request(preset, None, cpu_only()), &context).expect("generates");
            let curve = response.profiles[0].speed_profile().expect("has curve");
            assert!(
                curve.iter().any(|(_, duty)| *duty == 0),
                "{preset} idles the fan off"
            );
        }
    }

    #[test]
    fn laptop_mix_members_follow_preset_floor() {
        let key_temps = || KeyTemps {
            cpu: Some(cpu_temp()),
            gpu: Some(gpu_temp()),
            liquid: None,
            ambient: None,
        };
        let member_curves = |preset| {
            let context = context_with_min_duty("dev-laptop-1", "fan1", 50);
            let response = propose(
                &laptop_request(preset, Some(LaptopTempStrategy::MixCpuGpu), key_temps()),
                &context,
            )
            .expect("generates");
            response
                .profiles
                .iter()
                .filter_map(|p| p.speed_profile().cloned())
                .collect::<Vec<_>>()
        };

        let balanced = member_curves(Preset::Balanced);
        assert_eq!(balanced.len(), 2, "two mix members");
        for curve in balanced {
            assert!(curve.iter().any(|(_, duty)| *duty == 0));
        }

        let performance = member_curves(Preset::Performance);
        assert_eq!(performance.len(), 2, "two mix members");
        for curve in performance {
            assert!(curve.iter().all(|(_, duty)| *duty >= 50));
        }
    }

    #[test]
    fn gpu_fan_preserves_zero_rpm_idle() {
        let context = context_with_min_duty("dev-mb-1", "fan1", 30);
        let response =
            propose(&gpu_request(&["fan1"], Preset::Silent), &context).expect("generates");
        let curve = response.profiles[0].speed_profile().expect("has curve");
        assert!(
            curve.iter().any(|(_, duty)| *duty == 0),
            "zero-RPM idle preserved"
        );
    }

    #[test]
    fn gpu_fan_without_gpu_temp_errors() {
        let mut request = gpu_request(&["fan1"], Preset::Balanced);
        request.key_temps.gpu = None;
        assert!(propose(&request, &test_context()).is_err());
    }

    fn case_request(preset: Preset, with_gpu: bool) -> GenerateProfilesRequest {
        GenerateProfilesRequest {
            assignments: vec![
                FanAssignment {
                    device_uid: "dev-mb-1".to_string(),
                    channel_name: "fan2".to_string(),
                    kind: FanKind::CaseIntake,
                    position: Some(FanPosition::Front),
                    laptop_temp_strategy: None,
                },
                FanAssignment {
                    device_uid: "dev-mb-1".to_string(),
                    channel_name: "fan3".to_string(),
                    kind: FanKind::CaseExhaust,
                    position: Some(FanPosition::Back),
                    laptop_temp_strategy: None,
                },
            ],
            key_temps: KeyTemps {
                cpu: Some(cpu_temp()),
                gpu: with_gpu.then(gpu_temp),
                liquid: None,
                ambient: None,
            },
            global_preset: preset,
            preset_overrides: Vec::new(),
            case_pressure: CasePressure::Positive,
        }
    }

    fn propose(
        request: &GenerateProfilesRequest,
        context: &DeviceContext,
    ) -> Result<GenerateProfilesResponse, CCError> {
        generate_proposal(request, context, &Existing::empty())
    }

    fn count_p_type(profiles: &[Profile], p_type: &ProfileType) -> usize {
        profiles.iter().filter(|p| &p.p_type() == p_type).count()
    }

    fn find_profile<'a>(profiles: &'a [Profile], uid: &str) -> &'a Profile {
        profiles
            .iter()
            .find(|profile| profile.uid == uid)
            .expect("proposed profile exists")
    }

    fn entry_curve(entry: &SetupEntry) -> &[(Temp, Duty)] {
        match entry {
            SetupEntry::Graph { curve, .. } => curve,
            SetupEntry::Fixed { .. } => panic!("expected a graph entry"),
        }
    }

    #[test]
    fn case_fans_build_mix_base_and_one_exhaust_overlay() {
        let response =
            propose(&case_request(Preset::Balanced, true), &test_context()).expect("generates");
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Graph), 2);
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Mix), 1);
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Overlay), 1);
        assert_eq!(response.assignments.len(), 2);
    }

    #[test]
    fn case_intake_takes_the_base_and_exhaust_overlays_it() {
        let response =
            propose(&case_request(Preset::Balanced, true), &test_context()).expect("generates");
        let mix = response
            .profiles
            .iter()
            .find(|p| p.p_type() == ProfileType::Mix)
            .expect("has a mix base");
        for overlay in response
            .profiles
            .iter()
            .filter(|p| p.p_type() == ProfileType::Overlay)
        {
            assert_eq!(overlay.member_profile_uids(), [mix.uid.clone()].as_slice());
        }
        let exhaust = response
            .profiles
            .iter()
            .find(|p| p.name.contains("Exhaust"))
            .expect("has exhaust");
        let bias = TUNING.case.pressure.bias_percent;
        let offsets = exhaust.offset_profile().expect("has an offset");
        assert_eq!(offsets, bias_offset_profile(bias).as_slice());
        assert_eq!(
            offsets.last().expect("has points").1,
            -Offset::try_from(bias).expect("fits"),
            "exhaust runs the configured bias below the base for positive pressure"
        );
        let intake = response
            .assignments
            .iter()
            .find(|assignment| assignment.channel_name == "fan2")
            .expect("the intake fan is assigned");
        assert_eq!(
            intake.profile_uid, mix.uid,
            "intake follows the airflow demand itself, with nothing wrapped around it"
        );
    }

    fn assigned_uid<'a>(response: &'a GenerateProfilesResponse, channel_name: &str) -> &'a str {
        response
            .assignments
            .iter()
            .find(|assignment| assignment.channel_name == channel_name)
            .map(|assignment| assignment.profile_uid.as_str())
            .expect("the channel is assigned")
    }

    #[test]
    fn slowed_case_fan_never_stops_while_the_base_runs() {
        let bias = TUNING.case.pressure.bias_percent;
        let profile = crate::engine::utils::normalize_offset_profile(&bias_offset_profile(bias));
        let slowed = |base: Duty| {
            let offset = crate::engine::utils::interpolate_offset_profile(&profile, base);
            Duty::try_from((i16::from(base) + i16::from(offset)).clamp(0, 100)).unwrap()
        };
        assert_eq!(slowed(0), 0, "a stopped base stays stopped");
        let mut previous = 0;
        for base in 1..=100 {
            let duty = slowed(base);
            assert_eq!(
                duty,
                base.saturating_sub(bias).max(SLOWED_DUTY_MIN),
                "base {base}"
            );
            assert!(duty >= previous, "output never falls as the base rises");
            previous = duty;
        }
    }

    #[test]
    fn bias_offset_profile_has_distinct_duties_at_the_edges() {
        for bias in [0, 99, 100] {
            let profile = bias_offset_profile(bias);
            assert!(
                profile.windows(2).all(|pair| pair[0].0 < pair[1].0),
                "{profile:?}"
            );
        }
    }

    #[test]
    fn negative_pressure_slows_intake_instead_of_exhaust() {
        let mut request = case_request(Preset::Balanced, true);
        request.case_pressure = CasePressure::Negative;
        let response = propose(&request, &test_context()).expect("generates");
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Overlay), 1);
        let mix = response
            .profiles
            .iter()
            .find(|p| p.p_type() == ProfileType::Mix)
            .expect("has a mix base");
        assert_eq!(
            assigned_uid(&response, "fan3"),
            mix.uid,
            "exhaust is the demand"
        );
        let intake = find_profile(&response.profiles, assigned_uid(&response, "fan2"));
        assert_eq!(intake.p_type(), ProfileType::Overlay);
        assert!(intake.name.contains("Intake"));
        assert!(
            response
                .profiles
                .iter()
                .all(|p| p.name.contains("Exhaust").not()),
            "exhaust gets no profile of its own"
        );
        assert_eq!(intake.member_profile_uids(), [mix.uid.clone()].as_slice());
        let bias = TUNING.case.pressure.bias_percent;
        let offsets = intake.offset_profile().expect("has an offset");
        assert_eq!(offsets, bias_offset_profile(bias).as_slice());
        assert_eq!(
            offsets.last().expect("has points").1,
            -Offset::try_from(bias).expect("fits")
        );
    }

    #[test]
    fn neutral_pressure_gives_both_roles_the_base() {
        let mut request = case_request(Preset::Balanced, true);
        request.case_pressure = CasePressure::Neutral;
        let response = propose(&request, &test_context()).expect("generates");
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Overlay), 0);
        let mix = response
            .profiles
            .iter()
            .find(|p| p.p_type() == ProfileType::Mix)
            .expect("has a mix base");
        assert_eq!(assigned_uid(&response, "fan2"), mix.uid);
        assert_eq!(assigned_uid(&response, "fan3"), mix.uid);
    }

    /// The positive and negative variants can sit side by side, so both can be kept as Modes and
    /// compared.
    #[test]
    fn a_negative_run_after_a_positive_one_reuses_the_base() {
        let context = test_context();
        let positive = propose(&case_request(Preset::Balanced, true), &context).expect("generates");
        let existing = Existing::from_entities(
            &positive.profiles,
            &positive.functions,
            &positive.custom_sensors,
        );
        let mut request = case_request(Preset::Balanced, true);
        request.case_pressure = CasePressure::Negative;
        let negative = generate_proposal(&request, &context, &existing).expect("generates");
        assert_eq!(negative.profiles.len(), 1, "only the intake overlay is new");
        assert!(negative.profiles[0].name.contains("Intake"));
        assert_eq!(
            assigned_uid(&negative, "fan3"),
            assigned_uid(&positive, "fan2"),
            "exhaust now takes the base that intake had"
        );
    }

    #[test]
    fn a_renamed_pressure_overlay_is_reused() {
        let context = test_context();
        let request = case_request(Preset::Balanced, true);
        let mut first = propose(&request, &context).expect("generates");
        let renamed_uid = assigned_uid(&first, "fan3").to_string();
        first
            .profiles
            .iter_mut()
            .find(|profile| profile.uid == renamed_uid)
            .expect("the exhaust overlay was proposed")
            .name = "Rear fans".to_string();
        let existing =
            Existing::from_entities(&first.profiles, &first.functions, &first.custom_sensors);
        let second = generate_proposal(&request, &context, &existing).expect("generates");
        assert!(second.profiles.is_empty(), "nothing new is proposed");
        assert_eq!(assigned_uid(&second, "fan3"), renamed_uid);
    }

    #[test]
    fn case_fans_degrade_to_cpu_graph_without_gpu() {
        let response =
            propose(&case_request(Preset::Balanced, false), &test_context()).expect("generates");
        assert_eq!(
            count_p_type(&response.profiles, &ProfileType::Mix),
            0,
            "no GPU temp means no Mix"
        );
        assert_eq!(
            count_p_type(&response.profiles, &ProfileType::Graph),
            1,
            "single CPU base graph"
        );
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Overlay), 1);
        let graph = response
            .profiles
            .iter()
            .find(|p| p.p_type() == ProfileType::Graph)
            .expect("has the base graph");
        let exhaust = response
            .profiles
            .iter()
            .find(|p| p.p_type() == ProfileType::Overlay)
            .expect("has the exhaust overlay");
        assert_eq!(
            exhaust.member_profile_uids(),
            [graph.uid.clone()].as_slice()
        );
        for assignment in &response.assignments {
            let uid = &assignment.profile_uid;
            assert!(
                *uid == graph.uid || *uid == exhaust.uid,
                "both fans resolve to the one base"
            );
        }
    }

    #[test]
    fn case_fans_without_cpu_temp_errors() {
        let mut request = case_request(Preset::Balanced, true);
        request.key_temps.cpu = None;
        assert!(propose(&request, &test_context()).is_err());
    }

    #[test]
    fn case_preset_coupling_conflict_errors() {
        let mut request = case_request(Preset::Balanced, true);
        request.preset_overrides = vec![
            PresetOverride {
                kind: FanKind::CaseIntake,
                preset: Preset::Silent,
            },
            PresetOverride {
                kind: FanKind::CaseExhaust,
                preset: Preset::Performance,
            },
        ];
        assert!(propose(&request, &test_context()).is_err());
    }

    #[test]
    fn case_fans_silent_create_ema_per_member() {
        let response =
            propose(&case_request(Preset::Silent, true), &test_context()).expect("generates");
        assert_eq!(
            response.custom_sensors.len(),
            2,
            "one EMA sensor for CPU, one for GPU"
        );
        assert!(response
            .custom_sensors
            .iter()
            .all(|s| matches!(s.kind, CustomSensorKind::ExponentialMovingAvg { .. })));
    }

    /// Sharing one id, one of the two sensors would be lost on saving and its profiles would
    /// follow the other device's temp.
    #[test]
    fn same_named_temps_on_two_devices_get_distinct_ema_sensors() {
        let mut request = case_request(Preset::Silent, true);
        request.key_temps.cpu.as_mut().unwrap().temp_name = "temp1".to_string();
        request.key_temps.gpu.as_mut().unwrap().temp_name = "temp1".to_string();
        let response = propose(&request, &test_context()).expect("generates");
        let ids: HashSet<&str> = response
            .custom_sensors
            .iter()
            .map(|sensor| sensor.id.as_str())
            .collect();
        assert_eq!(response.custom_sensors.len(), 2);
        assert_eq!(ids.len(), 2, "ids collide: {ids:?}");
        let devices: HashSet<&str> = response
            .custom_sensors
            .iter()
            .map(|sensor| sensor.sources()[0].device_uid.as_str())
            .collect();
        assert_eq!(devices.len(), 2, "each sensor reads its own device");
        let mix = response
            .profiles
            .iter()
            .find(|p| p.p_type() == ProfileType::Mix)
            .expect("has the case mix");
        let [cpu_member_uid, gpu_member_uid] = mix.member_profile_uids() else {
            panic!("the case mix has two members");
        };
        assert_ne!(cpu_member_uid, gpu_member_uid);
    }

    #[test]
    fn one_temp_picked_for_cpu_and_gpu_gives_the_case_fans_its_member() {
        for preset in [Preset::Silent, Preset::Balanced] {
            let mut request = case_request(preset, true);
            request.key_temps.gpu = request.key_temps.cpu.clone();
            let response = propose(&request, &test_context()).expect("generates");
            assert_eq!(count_p_type(&response.profiles, &ProfileType::Mix), 0);
            let intake = find_profile(&response.profiles, assigned_uid(&response, "fan2"));
            assert_eq!(intake.p_type(), ProfileType::Graph, "{preset}");
            let exhaust = find_profile(&response.profiles, assigned_uid(&response, "fan3"));
            assert_eq!(exhaust.p_type(), ProfileType::Overlay, "{preset}");
            assert_eq!(
                exhaust.member_profile_uids(),
                [intake.uid.clone()].as_slice()
            );
        }
    }

    #[test]
    fn a_saved_sensor_of_another_device_is_not_reused() {
        let mut cpu_only = case_request(Preset::Silent, false);
        cpu_only.key_temps.cpu.as_mut().unwrap().temp_name = "temp1".to_string();
        let first = propose(&cpu_only, &test_context()).expect("generates");
        assert_eq!(first.custom_sensors.len(), 1);

        let mut both = case_request(Preset::Silent, true);
        both.key_temps.cpu.as_mut().unwrap().temp_name = "temp1".to_string();
        both.key_temps.gpu.as_mut().unwrap().temp_name = "temp1".to_string();
        let existing =
            Existing::from_entities(&first.profiles, &first.functions, &first.custom_sensors);
        let second = generate_proposal(&both, &test_context(), &existing).expect("generates");
        assert_eq!(second.custom_sensors.len(), 1, "only the GPU's is new");
        assert_ne!(second.custom_sensors[0].id, first.custom_sensors[0].id);
        assert_eq!(
            second.custom_sensors[0].sources()[0].device_uid,
            "dev-gpu-1"
        );

        let saved: Vec<CustomSensor> = first
            .custom_sensors
            .iter()
            .chain(second.custom_sensors.iter())
            .cloned()
            .collect();
        let existing = Existing::from_entities(&first.profiles, &first.functions, &saved);
        let third = generate_proposal(&both, &test_context(), &existing).expect("generates");
        assert!(third.custom_sensors.is_empty(), "both are reused");
    }

    /// The sources of a saved sensor are editable, so this is user data and must not panic.
    #[test]
    fn a_qualified_sensor_with_edited_sources_is_refused() {
        let mut both = case_request(Preset::Silent, true);
        both.key_temps.cpu.as_mut().unwrap().temp_name = "temp1".to_string();
        both.key_temps.gpu.as_mut().unwrap().temp_name = "temp1".to_string();
        let first = propose(&both, &test_context()).expect("generates");
        let mut saved = first.custom_sensors.clone();
        assert_eq!(saved.len(), 2);
        let qualified = saved
            .iter_mut()
            .max_by_key(|sensor| sensor.id.len())
            .expect("has sensors");
        let qualified_id = qualified.id.clone();
        qualified.sources_mut().expect("reads sources")[0].name = "temp2".to_string();

        let existing = Existing::from_entities(&first.profiles, &first.functions, &saved);
        let Err(CCError::UserError { msg }) = generate_proposal(&both, &test_context(), &existing)
        else {
            panic!("the taken id is refused as a user error");
        };
        assert!(msg.contains(&qualified_id), "{msg}");
    }

    fn liquid_temp() -> TempSource {
        TempSource {
            temp_name: "Liquid".to_string(),
            device_uid: "dev-aio-1".to_string(),
        }
    }

    fn ambient_temp() -> TempSource {
        TempSource {
            temp_name: "Ambient".to_string(),
            device_uid: "dev-mb-1".to_string(),
        }
    }

    fn aio_request(kind: FanKind, preset: Preset, key_temps: KeyTemps) -> GenerateProfilesRequest {
        GenerateProfilesRequest {
            assignments: vec![FanAssignment {
                device_uid: "dev-aio-1".to_string(),
                channel_name: "fan1".to_string(),
                kind,
                position: None,
                laptop_temp_strategy: None,
            }],
            key_temps,
            global_preset: preset,
            preset_overrides: Vec::new(),
            case_pressure: CasePressure::Positive,
        }
    }

    fn cpu_only() -> KeyTemps {
        KeyTemps {
            cpu: Some(cpu_temp()),
            gpu: None,
            liquid: None,
            ambient: None,
        }
    }

    #[test]
    fn aio_pump_balanced_and_performance_are_fixed_full() {
        for preset in [Preset::Balanced, Preset::Performance] {
            let response = propose(
                &aio_request(FanKind::AioPump, preset, cpu_only()),
                &test_context(),
            )
            .expect("generates");
            assert_eq!(response.profiles.len(), 1);
            let pump = &response.profiles[0];
            assert_eq!(pump.p_type(), ProfileType::Fixed);
            assert_eq!(pump.speed_fixed(), Some(100));
            assert!(response.custom_sensors.is_empty());
        }
    }

    #[test]
    fn aio_pump_silent_is_a_smoothed_graph() {
        let response = propose(
            &aio_request(FanKind::AioPump, Preset::Silent, cpu_only()),
            &test_context(),
        )
        .expect("generates");
        let pump = &response.profiles[0];
        assert_eq!(pump.p_type(), ProfileType::Graph);
        assert_eq!(
            pump.speed_profile().expect("has curve").as_slice(),
            entry_curve(TUNING.aio_pump.get(Preset::Silent))
        );
        assert_eq!(
            response.custom_sensors.len(),
            1,
            "Silent smooths the CPU temp"
        );
    }

    #[test]
    fn aio_pump_falls_back_to_liquid() {
        let key_temps = KeyTemps {
            cpu: None,
            gpu: None,
            liquid: Some(liquid_temp()),
            ambient: None,
        };
        let response = propose(
            &aio_request(FanKind::AioPump, Preset::Silent, key_temps),
            &test_context(),
        )
        .expect("generates");
        assert_eq!(response.custom_sensors.len(), 1);
        assert!(response.custom_sensors[0]
            .sources()
            .iter()
            .any(|s| s.temp_source() == liquid_temp()));
    }

    #[test]
    fn aio_pump_without_temp_errors() {
        let empty = KeyTemps {
            cpu: None,
            gpu: None,
            liquid: None,
            ambient: None,
        };
        assert!(propose(
            &aio_request(FanKind::AioPump, Preset::Silent, empty),
            &test_context()
        )
        .is_err());
    }

    #[test]
    fn aio_radiator_off_liquid_band() {
        let key_temps = KeyTemps {
            cpu: Some(cpu_temp()),
            gpu: None,
            liquid: Some(liquid_temp()),
            ambient: None,
        };
        let response = propose(
            &aio_request(FanKind::AioRadiator, Preset::Balanced, key_temps),
            &test_context(),
        )
        .expect("generates");
        let radiator = &response.profiles[0];
        assert_eq!(radiator.temp_source(), Some(&liquid_temp()));
        assert_eq!(
            radiator.speed_profile().expect("has curve").as_slice(),
            entry_curve(TUNING.aio_radiator.liquid.get(Preset::Balanced))
        );
        assert!(response.custom_sensors.is_empty());
    }

    #[test]
    fn aio_radiator_off_delta_creates_sensor() {
        let key_temps = KeyTemps {
            cpu: Some(cpu_temp()),
            gpu: None,
            liquid: Some(liquid_temp()),
            ambient: Some(ambient_temp()),
        };
        let response = propose(
            &aio_request(FanKind::AioRadiator, Preset::Balanced, key_temps),
            &test_context(),
        )
        .expect("generates");
        assert_eq!(response.custom_sensors.len(), 1);
        let sensor = &response.custom_sensors[0];
        assert!(matches!(
            sensor.kind,
            CustomSensorKind::Mix {
                mix_function: CustomSensorMixFunctionType::Delta,
                ..
            }
        ));
        let radiator = &response.profiles[0];
        let source = radiator.temp_source().expect("has source");
        assert_eq!(source.device_uid, "dev-custom-sensors");
        assert_eq!(source.temp_name, sensor.id);
        assert_eq!(
            radiator.speed_profile().expect("has curve").as_slice(),
            entry_curve(TUNING.aio_radiator.delta.get(Preset::Balanced))
        );
    }

    #[test]
    fn aio_radiator_falls_back_to_cpu() {
        let response = propose(
            &aio_request(FanKind::AioRadiator, Preset::Balanced, cpu_only()),
            &test_context(),
        )
        .expect("generates");
        let radiator = &response.profiles[0];
        assert_eq!(radiator.temp_source(), Some(&cpu_temp()));
        let SetupEntry::Graph { curve, .. } = TUNING.cpu_cooler.get(Preset::Balanced) else {
            panic!("cpu_cooler entry should be a graph");
        };
        assert_eq!(radiator.speed_profile().unwrap(), curve);
    }

    #[test]
    fn aio_radiator_mixes_gpu_when_present() {
        let key_temps = KeyTemps {
            cpu: None,
            gpu: Some(gpu_temp()),
            liquid: Some(liquid_temp()),
            ambient: None,
        };
        let response = propose(
            &aio_request(FanKind::AioRadiator, Preset::Balanced, key_temps),
            &test_context(),
        )
        .expect("generates");
        let assigned_uid = &response.assignments[0].profile_uid;
        let mix = find_profile(&response.profiles, assigned_uid);
        assert_eq!(mix.p_type(), ProfileType::Mix);
        assert_eq!(mix.mix_function_type(), Some(ProfileMixFunctionType::Max));
        assert_eq!(mix.member_profile_uids().len(), 2);
        let loop_member = find_profile(&response.profiles, &mix.member_profile_uids()[0]);
        assert_eq!(loop_member.name, "AIO Radiator Liquid (Balanced)");
        assert_eq!(loop_member.temp_source(), Some(&liquid_temp()));
        let gpu_member = find_profile(&response.profiles, &mix.member_profile_uids()[1]);
        assert_eq!(gpu_member.name, "AIO Radiator GPU (Balanced)");
        assert_eq!(gpu_member.temp_source(), Some(&gpu_temp()));
        assert_eq!(
            gpu_member.speed_profile().expect("has curve").as_slice(),
            entry_curve(TUNING.gpu_fan.get(Preset::Balanced)),
            "the GPU member reuses the GPU fan curve"
        );
    }

    #[test]
    fn aio_radiator_mix_clamps_loop_member_only() {
        let key_temps = KeyTemps {
            cpu: None,
            gpu: Some(gpu_temp()),
            liquid: Some(liquid_temp()),
            ambient: None,
        };
        let response = propose(
            &aio_request(FanKind::AioRadiator, Preset::Balanced, key_temps),
            &context_with_min_duty("dev-aio-1", "fan1", 50),
        )
        .expect("generates");
        let mix = find_profile(&response.profiles, &response.assignments[0].profile_uid);
        let loop_member = find_profile(&response.profiles, &mix.member_profile_uids()[0]);
        assert!(
            loop_member
                .speed_profile()
                .expect("has curve")
                .iter()
                .all(|(_, duty)| *duty >= 50),
            "the loop member holds the floor for the Max"
        );
        let gpu_member = find_profile(&response.profiles, &mix.member_profile_uids()[1]);
        assert!(
            gpu_member.speed_profile().expect("has curve")[0].1
                <= loop_member.speed_profile().expect("has curve")[0].1,
            "an idle GPU must not lift the fan"
        );
    }

    #[test]
    fn aio_radiator_without_temp_errors() {
        let empty = KeyTemps {
            cpu: None,
            gpu: None,
            liquid: None,
            ambient: None,
        };
        assert!(propose(
            &aio_request(FanKind::AioRadiator, Preset::Balanced, empty),
            &test_context()
        )
        .is_err());
    }

    fn laptop_request(
        preset: Preset,
        strategy: Option<LaptopTempStrategy>,
        key_temps: KeyTemps,
    ) -> GenerateProfilesRequest {
        GenerateProfilesRequest {
            assignments: vec![FanAssignment {
                device_uid: "dev-laptop-1".to_string(),
                channel_name: "fan1".to_string(),
                kind: FanKind::LaptopFan,
                position: None,
                laptop_temp_strategy: strategy,
            }],
            key_temps,
            global_preset: preset,
            preset_overrides: Vec::new(),
            case_pressure: CasePressure::Positive,
        }
    }

    #[test]
    fn laptop_default_uses_ema_cpu() {
        let response = propose(
            &laptop_request(Preset::Balanced, None, cpu_only()),
            &test_context(),
        )
        .expect("generates");
        assert_eq!(response.custom_sensors.len(), 1);
        assert!(matches!(
            response.custom_sensors[0].kind,
            CustomSensorKind::ExponentialMovingAvg { .. }
        ));
        let laptop = &response.profiles[0];
        assert_eq!(laptop.p_type(), ProfileType::Graph);
        assert_eq!(
            laptop.temp_source().unwrap().device_uid,
            "dev-custom-sensors"
        );
        assert_eq!(response.functions[0].only_downward(), Some(true));
    }

    #[test]
    fn laptop_thinkpad_sensor_uses_raw_cpu() {
        let response = propose(
            &laptop_request(
                Preset::Balanced,
                Some(LaptopTempStrategy::ThinkpadSensor),
                cpu_only(),
            ),
            &test_context(),
        )
        .expect("generates");
        assert!(response.custom_sensors.is_empty());
        assert_eq!(response.profiles[0].temp_source(), Some(&cpu_temp()));
    }

    #[test]
    fn laptop_silent_uses_long_ema_window() {
        let response = propose(
            &laptop_request(Preset::Silent, None, cpu_only()),
            &test_context(),
        )
        .expect("generates");
        let CustomSensorKind::ExponentialMovingAvg {
            time_window_seconds,
            ..
        } = response.custom_sensors[0].kind
        else {
            panic!("expected an EMA sensor");
        };
        let SetupEntry::Graph {
            smoothing: Some(desktop_silent),
            ..
        } = TUNING.cpu_cooler.get(Preset::Silent)
        else {
            panic!("cpu_cooler Silent should smooth");
        };
        assert!(
            time_window_seconds > desktop_silent.ema_window_seconds,
            "laptop Silent sustains with a longer window"
        );
    }

    #[test]
    fn laptop_mix_strategy_builds_mix_when_gpu_present() {
        let key_temps = KeyTemps {
            cpu: Some(cpu_temp()),
            gpu: Some(gpu_temp()),
            liquid: None,
            ambient: None,
        };
        let response = propose(
            &laptop_request(
                Preset::Balanced,
                Some(LaptopTempStrategy::MixCpuGpu),
                key_temps,
            ),
            &test_context(),
        )
        .expect("generates");
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Mix), 1);
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Graph), 2);
        assert_eq!(response.custom_sensors.len(), 2);
    }

    #[test]
    fn laptop_mix_strategy_with_one_temp_for_cpu_and_gpu_assigns_its_member() {
        let key_temps = KeyTemps {
            cpu: Some(cpu_temp()),
            gpu: Some(cpu_temp()),
            liquid: None,
            ambient: None,
        };
        let response = propose(
            &laptop_request(
                Preset::Balanced,
                Some(LaptopTempStrategy::MixCpuGpu),
                key_temps,
            ),
            &test_context(),
        )
        .expect("generates");
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Mix), 0);
        let assigned = find_profile(&response.profiles, assigned_uid(&response, "fan1"));
        assert_eq!(assigned.p_type(), ProfileType::Graph);
    }

    #[test]
    fn laptop_mix_strategy_degrades_without_gpu() {
        let response = propose(
            &laptop_request(
                Preset::Balanced,
                Some(LaptopTempStrategy::MixCpuGpu),
                cpu_only(),
            ),
            &test_context(),
        )
        .expect("generates");
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Mix), 0);
        assert_eq!(count_p_type(&response.profiles, &ProfileType::Graph), 1);
    }

    #[test]
    fn laptop_without_cpu_temp_errors() {
        let empty = KeyTemps {
            cpu: None,
            gpu: None,
            liquid: None,
            ambient: None,
        };
        assert!(propose(
            &laptop_request(Preset::Balanced, None, empty),
            &test_context()
        )
        .is_err());
    }

    /// The same preset must mean the same fan speed, calibrated or not.
    #[test]
    fn a_calibrated_channel_gets_the_curve_converted() {
        let response = propose(
            &cpu_cooler_request(&["fan1"], Preset::Balanced),
            &context_with_calibrated("dev-mb-1", "fan1"),
        )
        .expect("generates");
        let authored = entry_curve(TUNING.cpu_cooler.get(Preset::Balanced));
        let curve = response.profiles[0].speed_profile().expect("has curve");
        assert_eq!(curve.len(), authored.len());
        for (converted, (temp, duty)) in curve.iter().zip(authored) {
            assert_eq!(converted.0, *temp, "temps are not rescaled");
            assert_eq!(converted.1, TUNING.scale.pwm_to_true_duty(*duty));
            assert!(converted.1 <= *duty, "the true scale never asks for more");
        }
        assert!(
            curve[0].1 < authored[0].1,
            "the true scale drops the dead zone below full speed"
        );
        assert_eq!(
            curve[curve.len() - 1].1,
            authored[authored.len() - 1].1,
            "full speed is full speed on either scale"
        );
    }

    #[test]
    fn the_calibrated_scale_gets_its_own_profile() {
        let raw = propose(
            &cpu_cooler_request(&["fan1"], Preset::Balanced),
            &test_context(),
        )
        .expect("generates");
        let calibrated = propose(
            &cpu_cooler_request(&["fan1"], Preset::Balanced),
            &context_with_calibrated("dev-mb-1", "fan1"),
        )
        .expect("generates");
        assert_eq!(raw.profiles[0].name, "CPU Cooler (Balanced)");
        assert_eq!(
            calibrated.profiles[0].name,
            "CPU Cooler (Balanced, Calibrated)"
        );
        assert_ne!(
            raw.profiles[0].speed_profile(),
            calibrated.profiles[0].speed_profile()
        );
    }

    #[test]
    fn converting_keeps_curves_well_formed() {
        let request = full_request();
        let mut calibrated_channels = HashSet::new();
        for assignment in &request.assignments {
            calibrated_channels.insert((
                assignment.device_uid.clone(),
                assignment.channel_name.clone(),
            ));
        }
        let context = DeviceContext {
            min_duty_by_channel: HashMap::new(),
            calibrated_channels,
            custom_sensors_device_uid: Some("dev-custom-sensors".to_string()),
        };
        let response = propose(&request, &context).expect("generates");
        let mut checked = 0_usize;
        for profile in &response.profiles {
            let Some(curve) = profile.speed_profile() else {
                continue;
            };
            assert!(
                curve.windows(2).all(|w| w[0].1 <= w[1].1),
                "{} duties still climb",
                profile.name
            );
            assert!(
                curve.iter().all(|(_, duty)| *duty <= 100),
                "{} stays within range",
                profile.name
            );
            checked += 1;
        }
        assert!(checked > 0, "the full config proposes graphs");
        assert!(
            response
                .profiles
                .iter()
                .any(|profile| profile.name.starts_with("Laptop")
                    && profile.speed_profile().is_some()),
            "the laptop fan's curve is among those checked"
        );
    }

    #[test]
    fn converting_keeps_a_zero_idle_at_zero() {
        let response = propose(
            &gpu_request(&["fan1"], Preset::Balanced),
            &context_with_calibrated("dev-mb-1", "fan1"),
        )
        .expect("generates");
        let curve = response.profiles[0].speed_profile().expect("has curve");
        assert_eq!(curve[0].1, 0, "zero-RPM idle survives the conversion");
    }

    #[test]
    fn rerunning_reuses_the_first_runs_entities() {
        let request = full_request();
        let first = propose(&request, &test_context()).expect("generates");
        let existing =
            Existing::from_entities(&first.profiles, &first.functions, &first.custom_sensors);
        let second =
            generate_proposal(&request, &test_context(), &existing).expect("generates again");

        assert!(
            second.profiles.is_empty(),
            "no duplicate profiles, got {:?}",
            second
                .profiles
                .iter()
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>()
        );
        assert!(second.functions.is_empty(), "no duplicate functions");
        assert!(second.custom_sensors.is_empty(), "no duplicate sensors");
        assert_eq!(second.assignments.len(), first.assignments.len());
        for (before, after) in first.assignments.iter().zip(&second.assignments) {
            assert_eq!(
                before.profile_uid, after.profile_uid,
                "{} keeps its profile",
                after.channel_name
            );
        }
    }

    #[test]
    fn reuse_keeps_a_user_edited_profile() {
        let request = cpu_cooler_request(&["fan1"], Preset::Balanced);
        let mut first = propose(&request, &test_context()).expect("generates");
        let edited_uid = first.profiles[0].uid.clone();
        let ProfileKind::Graph { speed_profile, .. } = &mut first.profiles[0].kind else {
            panic!("a CPU cooler is a graph");
        };
        *speed_profile = Some(vec![(20.0, 10), (50.0, 50), (80.0, 90)]);

        let existing =
            Existing::from_entities(&first.profiles, &first.functions, &first.custom_sensors);
        let second = generate_proposal(&request, &test_context(), &existing).expect("generates");

        assert!(second.profiles.is_empty(), "the edited profile is reused");
        assert_eq!(second.assignments[0].profile_uid, edited_uid);
    }

    #[test]
    fn a_later_fan_joins_the_existing_profile() {
        let first = propose(
            &cpu_cooler_request(&["fan1"], Preset::Balanced),
            &test_context(),
        )
        .expect("generates");
        let existing =
            Existing::from_entities(&first.profiles, &first.functions, &first.custom_sensors);
        let second = generate_proposal(
            &cpu_cooler_request(&["fan2"], Preset::Balanced),
            &test_context(),
            &existing,
        )
        .expect("generates");

        assert!(second.profiles.is_empty());
        assert_eq!(
            second.assignments[0].profile_uid, first.assignments[0].profile_uid,
            "both fans share one profile"
        );
    }

    /// This is why reuse matches definitions and not only names: the full run stored the
    /// radiator's GPU member under the case fan's name, because identical members collapse onto
    /// whichever kind was built first.
    #[test]
    fn a_single_fan_rerun_after_a_full_run_creates_nothing() {
        let full = propose(&full_request(), &test_context()).expect("generates");
        let existing =
            Existing::from_entities(&full.profiles, &full.functions, &full.custom_sensors);
        let key_temps = KeyTemps {
            cpu: Some(cpu_temp()),
            gpu: Some(gpu_temp()),
            liquid: Some(liquid_temp()),
            ambient: Some(ambient_temp()),
        };
        let single = generate_proposal(
            &aio_request(FanKind::AioRadiator, Preset::Balanced, key_temps),
            &test_context(),
            &existing,
        )
        .expect("generates");

        assert!(
            single.profiles.is_empty(),
            "no duplicate profiles, got {:?}",
            single
                .profiles
                .iter()
                .map(|profile| profile.name.as_str())
                .collect::<Vec<_>>()
        );
        assert!(single.functions.is_empty(), "no duplicate functions");
        assert!(single.custom_sensors.is_empty(), "no duplicate sensors");
        assert_eq!(single.assignments.len(), 1, "the fan is still assigned");
    }

    #[test]
    fn graph_profiles_pin_axis_to_their_curve() {
        let response = propose(&full_request(), &test_context()).expect("generates");
        let graphs = response
            .profiles
            .iter()
            .filter(|profile| profile.p_type() == ProfileType::Graph);
        let mut checked = 0_usize;
        for profile in graphs {
            let ProfileKind::Graph {
                temp_min, temp_max, ..
            } = &profile.kind
            else {
                panic!("filtered to graphs");
            };
            let curve = profile.speed_profile().expect("a graph has a curve");
            assert_eq!(*temp_min, Some(curve[0].0), "{} axis min", profile.name);
            assert_eq!(
                *temp_max,
                Some(curve[curve.len() - 1].0),
                "{} axis max",
                profile.name
            );
            assert!(curve.len() >= MIN_CURVE_POINTS, "{} points", profile.name);
            assert!(
                curve[curve.len() - 1].0 - curve[0].0 >= MIN_CURVE_TEMP_SPREAD,
                "{} spread",
                profile.name
            );
            checked += 1;
        }
        assert!(checked > 0, "the full config proposes graphs");
    }

    /// Neither the minimum duty floor nor the calibration conversion may lower a curve's end.
    #[test]
    fn graph_profiles_end_at_full_speed() {
        for preset in [Preset::Silent, Preset::Balanced, Preset::Performance] {
            let mut request = full_request();
            request.global_preset = preset;
            let channels: Vec<ChannelKey> = request
                .assignments
                .iter()
                .map(|fan| (fan.device_uid.clone(), fan.channel_name.clone()))
                .collect();
            let floored = DeviceContext {
                min_duty_by_channel: channels.iter().cloned().map(|key| (key, 50)).collect(),
                ..test_context()
            };
            let calibrated = DeviceContext {
                calibrated_channels: channels.into_iter().collect(),
                ..test_context()
            };
            for context in [test_context(), floored, calibrated] {
                let response = propose(&request, &context).expect("generates");
                let mut checked = 0_usize;
                for profile in &response.profiles {
                    let Some(curve) = profile.speed_profile() else {
                        continue;
                    };
                    assert_eq!(curve[curve.len() - 1].1, 100, "{}", profile.name);
                    checked += 1;
                }
                assert!(checked > 0, "the full config proposes graphs");
            }
        }
    }

    fn full_request() -> GenerateProfilesRequest {
        let all_kinds = [
            ("dev-mb-1", "fan1", FanKind::CpuCooler),
            ("dev-mb-1", "fan2", FanKind::GpuFan),
            ("dev-mb-1", "fan3", FanKind::CaseIntake),
            ("dev-mb-1", "fan4", FanKind::CaseExhaust),
            ("dev-aio-1", "pump", FanKind::AioPump),
            ("dev-aio-1", "rad", FanKind::AioRadiator),
            ("dev-laptop-1", "fan1", FanKind::LaptopFan),
        ];
        GenerateProfilesRequest {
            assignments: all_kinds
                .iter()
                .map(|(device_uid, channel_name, kind)| FanAssignment {
                    device_uid: (*device_uid).to_string(),
                    channel_name: (*channel_name).to_string(),
                    kind: *kind,
                    position: None,
                    laptop_temp_strategy: None,
                })
                .collect(),
            key_temps: KeyTemps {
                cpu: Some(cpu_temp()),
                gpu: Some(gpu_temp()),
                liquid: Some(liquid_temp()),
                ambient: Some(ambient_temp()),
            },
            global_preset: Preset::Balanced,
            preset_overrides: Vec::new(),
            case_pressure: CasePressure::Positive,
        }
    }

    #[test]
    fn full_config_generates_and_dedups_shared_function() {
        let request = full_request();
        let fan_count = request.assignments.len();
        let response = propose(&request, &test_context()).expect("generates");

        assert_eq!(
            response.assignments.len(),
            fan_count,
            "every fan is assigned"
        );
        let profile_uids: HashMap<ProfileUID, ()> = response
            .profiles
            .iter()
            .map(|p| (p.uid.clone(), ()))
            .collect();
        for assignment in &response.assignments {
            assert!(
                profile_uids.contains_key(&assignment.profile_uid),
                "assignment references an existing profile"
            );
        }
        assert!(
            response.profiles.iter().all(|p| p.name.is_empty().not()),
            "every profile is named"
        );
        let shared_fan_functions = response
            .functions
            .iter()
            .filter(|f| f.name == "Auto Fan (Balanced)")
            .count();
        assert_eq!(
            shared_fan_functions, 1,
            "the Balanced fan function is shared across kinds, not duplicated"
        );
    }
}

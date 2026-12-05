// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Not;
use std::path::Path;
use std::rc::Rc;
use std::time::Duration as StdDuration;

use crate::api::actor::{CalibrationBatchEntry, CalibrationBatchStatus, CalibrationStatus};
use crate::api::CCError;
use crate::calibration::{
    self, others_over_limit_note, BatchBeginError, BatchEntry, BatchEntryPhase, Calibration,
    CalibrationAlertGate, CalibrationBatchState, CalibrationEntry, CalibrationStore, ChannelKey,
    ChannelRef, DiagnosisFailure, DiagnosisHost, DiagnosisProgress, DiagnosisRegistry,
    DiagnosisSettings, FanStateMap, HottestTemp, RepoWriter, SettingsSnapshot, SnapshotKind,
    CALIBRATION_TEMP_HINT,
};
use crate::config::Config;
use crate::config_health::is_changed_on_disk;
use crate::device::{
    ChannelAttribute, ChannelExtensionNames, ChannelInfo, ChannelName, DeviceType, DeviceUID, Duty,
    MAX_CHANNEL_ATTRIBUTES, RPM, UID,
};
use crate::engine::commanders::graph::GraphProfileCommander;
use crate::engine::commanders::lcd::{LcdCommander, DEFAULT_LCD_SHUTDOWN_IMAGE};
use crate::engine::commanders::mix::MixProfileCommander;
use crate::engine::commanders::overlay::OverlayProfileCommander;
use crate::engine::{processors, DeviceChannelProfileSetting};
use crate::events::notifier::{self, NotificationHandle, NotificationIcon};
use crate::overrides::OverridesController;
use crate::paths;
use crate::repositories::custom_sensor_attributes::{attribute_forward, forward_attributes};
use crate::repositories::repository::{DeviceLock, Repository};
use crate::rt;
use crate::setting::{
    ChannelExtensions, FunctionUID, LcdModeKind, LcdModeName, LcdSettings, LightingSettings,
    Profile, ProfileType, ProfileUID, Setting, SettingKind, TempSource, DEFAULT_FUNCTION_UID,
};
use crate::{cc_fs, repositories, AllDevices, Repos};
use anyhow::{anyhow, Context, Result};
use log::{debug, error, info, log, trace, warn, Level};
use mime::Mime;
use moro_local::Scope;
use std::time::Instant;

const LCD_SHUTDOWN_IMAGE_DIR: &str = "lcd_shutdown";
const SYNC_CHANNEL_NAME: &str = "sync";

pub type ReposByType = HashMap<DeviceType, Rc<dyn Repository>>;

/// Per-device-type cache of the calibration dispatch writer. Built
/// once at engine construction and reused on every fan-write so the
/// hot path is a single `HashMap` lookup with no allocation or cloning.
pub type DutyWritersByType = HashMap<DeviceType, Rc<RepoWriter>>;

pub struct Engine {
    all_devices: AllDevices,
    repos: ReposByType,
    duty_writers_by_type: DutyWritersByType,
    config: Rc<Config>,
    graph_commander: Rc<GraphProfileCommander>,
    mix_commander: Rc<MixProfileCommander>,
    overlay_commander: Rc<OverlayProfileCommander>,
    pub lcd_commander: Rc<LcdCommander>,
    calibration_store: Rc<CalibrationStore>,
    fan_state_map: Rc<FanStateMap>,
    diagnosis_registry: Rc<DiagnosisRegistry>,
    /// The single active calibration batch (at most one). The actor
    /// spawns a driver that sequences per-channel diagnoses through it,
    /// so the daemon owns the queue and a UI reload never strands work.
    calibration_batch: Rc<CalibrationBatchState>,
    /// Per-channel snapshot of the most recent calibration progress
    /// or terminal outcome. The diagnoser updates this on every sweep
    /// step and once more on completion / failure. The UI polls via
    /// `GET /calibrations/.../status`. Sticky until the next diagnosis
    /// starts on the same channel.
    calibration_statuses: RefCell<HashMap<ChannelKey, CalibrationStatus>>,
    /// Optional handle for broadcasting `DesktopNotification`s via the
    /// `/sse/notifications` channel. Wired by `main.rs` after the
    /// notification system is created. None in tests; the broadcast is
    /// then a no-op.
    notification_handle: RefCell<Option<NotificationHandle>>,
    alert_gate: RefCell<Option<Rc<dyn CalibrationAlertGate>>>,
    overrides: Rc<OverridesController>,
}

impl Engine {
    pub fn new(
        all_devices: AllDevices,
        repos: &Repos,
        config: Rc<Config>,
        calibration_store: Rc<CalibrationStore>,
        fan_state_map: Rc<FanStateMap>,
        overrides: Rc<OverridesController>,
    ) -> Self {
        let mut repos_by_type = HashMap::new();
        for repo in repos.iter() {
            match repo.device_type() {
                DeviceType::CPU => repos_by_type.insert(DeviceType::CPU, Rc::clone(repo)),
                DeviceType::GPU => repos_by_type.insert(DeviceType::GPU, Rc::clone(repo)),
                DeviceType::Liquidctl => {
                    repos_by_type.insert(DeviceType::Liquidctl, Rc::clone(repo))
                }
                DeviceType::Hwmon => repos_by_type.insert(DeviceType::Hwmon, Rc::clone(repo)),
                DeviceType::ServicePlugin => {
                    repos_by_type.insert(DeviceType::ServicePlugin, Rc::clone(repo))
                }
                DeviceType::CustomSensors => {
                    repos_by_type.insert(DeviceType::CustomSensors, Rc::clone(repo))
                }
            };
        }
        let duty_writers_by_type = build_duty_writers_by_type(&repos_by_type);
        let graph_commander = Rc::new(GraphProfileCommander::new(
            all_devices.clone(),
            duty_writers_by_type.clone(),
            config.clone(),
            Rc::clone(&calibration_store),
            Rc::clone(&fan_state_map),
        ));
        let mix_commander = Rc::new(MixProfileCommander::new(Rc::clone(&graph_commander)));
        let overlay_commander = Rc::new(OverlayProfileCommander::new(
            Rc::clone(&graph_commander),
            Rc::clone(&mix_commander),
        ));
        let lcd_commander = Rc::new(LcdCommander::new(
            all_devices.clone(),
            repos_by_type.clone(),
        ));
        // Install the true-duty augmenter on every known device. The
        // augmenter fires inside each `set_status`'s `Arc::make_mut`,
        // so a calibrated channel's mapping piggybacks on the existing
        // mutation instead of a second hot-path pass that would
        // deep-clone the history whenever an API reader holds a clone.
        let augmenter: Rc<dyn crate::device::StatusAugmenter> =
            Rc::new(calibration::CalibrationStatusAugmenter::new(
                Rc::clone(&calibration_store),
                Rc::clone(&fan_state_map),
            ));
        calibration::install_augmenter_on_all_devices(&all_devices, &augmenter);
        Engine {
            all_devices,
            repos: repos_by_type,
            duty_writers_by_type,
            config,
            graph_commander,
            mix_commander,
            overlay_commander,
            lcd_commander,
            calibration_store,
            fan_state_map,
            diagnosis_registry: Rc::new(DiagnosisRegistry::new()),
            calibration_batch: Rc::new(CalibrationBatchState::new()),
            calibration_statuses: RefCell::new(HashMap::new()),
            notification_handle: RefCell::new(None),
            alert_gate: RefCell::new(None),
            overrides,
        }
    }

    /// Log form of a device and channel pair, resolved through the name chain:
    /// `Device (raw) | Channel (raw)`, plain raw parts when nothing overrides them.
    pub fn log_device_channel(&self, device_uid: &DeviceUID, channel_name: &str) -> String {
        self.overrides.log_device_channel(device_uid, channel_name)
    }

    /// This is used to set the config Setting model configuration.
    /// Currently used at startup to apply saved settings and by Modes.
    pub async fn set_config_setting(&self, device_uid: &String, setting: &Setting) -> Result<()> {
        match &setting.kind {
            SettingKind::Reset {
                reset_to_default: true,
            } => self.set_reset(device_uid, &setting.channel_name).await,
            SettingKind::Reset {
                reset_to_default: false,
            } => Ok(()),
            SettingKind::SpeedFixed { speed_fixed } => {
                self.set_fixed_speed(device_uid, &setting.channel_name, *speed_fixed)
                    .await
            }
            SettingKind::Lighting { lighting } => {
                self.set_lighting(device_uid, &setting.channel_name, lighting)
                    .await
            }
            SettingKind::Lcd { lcd } => {
                self.set_lcd(device_uid, &setting.channel_name, lcd, true)
                    .await
            }
            SettingKind::Profile { profile_uid } => {
                self.set_profile(device_uid, &setting.channel_name, profile_uid)
                    .await
            }
        }
    }

    fn get_device_repo(&self, device_uid: &UID) -> Result<(&DeviceLock, &Rc<dyn Repository>)> {
        if let Some(device_lock) = self.all_devices.get(device_uid) {
            let device_type = device_lock.borrow().d_type;
            if let Some(repo) = self.repos.get(&device_type) {
                Ok((device_lock, repo))
            } else {
                Err(anyhow!(
                    "Repository: {device_type:?} for device is currently not running!"
                ))
            }
        } else {
            Err(anyhow!("Device Not Found: {device_uid}"))
        }
    }

    pub async fn set_fixed_speed(
        &self,
        device_uid: &DeviceUID,
        channel_name: &str,
        speed_fixed: Duty,
    ) -> Result<()> {
        match self.get_device_repo(device_uid) {
            Ok((device_lock, repo)) => {
                self.overlay_commander
                    .clear_channel_setting_all_commanders(device_uid, channel_name);
                repo.apply_setting_manual_control(device_uid, channel_name)
                    .await
                    .map_err(CCError::external)?;
                let device_type = device_lock.borrow().d_type;
                let writer = self
                    .duty_writers_by_type
                    .get(&device_type)
                    .with_context(|| {
                        format!("No calibration writer for device type {device_type:?}")
                    })?;
                calibration::dispatch(
                    &self.fan_state_map,
                    &self.calibration_store,
                    writer,
                    device_uid,
                    channel_name,
                    speed_fixed,
                )
                .await
                .map(|applied| {
                    let outcome = if applied.was_skipped() {
                        "Not applied"
                    } else {
                        "Successfully applied"
                    };
                    info!(
                        "{outcome}:: {} | Fixed Speed: {}",
                        self.log_device_channel(device_uid, channel_name),
                        applied.describe(speed_fixed)
                    );
                })
            }
            Err(err) => Err(err),
        }
    }

    pub async fn set_profile(
        &self,
        device_uid: &DeviceUID,
        channel_name: &str,
        profile_uid: &ProfileUID,
    ) -> Result<()> {
        let profile = self
            .config
            .get_profiles()
            .await?
            .iter()
            .find(|p| &p.uid == profile_uid)
            // The request names the Profile, so an unknown one is the client's mistake.
            .ok_or_else(|| CCError::UserError {
                msg: format!("Profile not found: {profile_uid}"),
            })?
            .clone();
        match profile.p_type() {
            ProfileType::Default => self.set_reset(device_uid, channel_name).await,
            ProfileType::Fixed => {
                self.set_fixed_speed(
                    device_uid,
                    channel_name,
                    profile
                        .speed_fixed()
                        .with_context(|| "Speed Fixed should be preset for Fixed Profiles")?,
                )
                .await
            }
            ProfileType::Graph => {
                self.set_graph_profile(device_uid, channel_name, &profile)
                    .await
            }
            ProfileType::Mix => {
                self.set_mix_profile(device_uid, channel_name, &profile)
                    .await
            }
            ProfileType::Overlay => {
                self.set_overlay_profile(device_uid, channel_name, &profile)
                    .await
            }
        }
        .inspect(|()| {
            info!(
                "Successfully applied:: {} | Profile: {}",
                self.log_device_channel(device_uid, channel_name),
                profile.name
            );
        })
    }

    async fn set_graph_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profile: &Profile,
    ) -> Result<()> {
        if profile.speed_profile().is_none() || profile.temp_source().is_none() {
            return Err(CCError::UserError {
                msg: "Speed Profile and Temp Source must be present for a Graph Profile"
                    .to_string(),
            }
            .into());
        }
        let (device_lock, repo) = self.get_device_repo(device_uid)?;
        let speed_options = device_lock
            .borrow()
            .info
            .channels
            .get(channel_name)
            .with_context(|| "Looking for Channel Info")?
            .speed_options()
            .cloned()
            .with_context(|| "Looking for Channel Speed Options")?;
        let temp_source = profile.temp_source().unwrap();
        let channel_supports_hw_curve = speed_options.extension.is_some_and(|s| {
            s == ChannelExtensionNames::AutoHWCurve || s == ChannelExtensionNames::AmdRdnaGpu
        });
        let hw_curve_enabled = self.is_hw_curve_enabled(device_uid, channel_name)?;
        // clear any profile setting for this channel first:
        self.overlay_commander
            .clear_channel_setting_all_commanders(device_uid, channel_name);
        // Note: this logic only applies to Graph Profiles.
        if channel_supports_hw_curve
            // specific internal temp channels are verified by the device repos
            && &temp_source.device_uid == device_uid
            && hw_curve_enabled
        {
            self.apply_hw_curve_profile(device_uid, channel_name, profile, temp_source, repo)
                .await
        } else if speed_options.fixed_enabled {
            repo.apply_setting_manual_control(device_uid, channel_name)
                .await
                .map_err(CCError::external)?;
            self.graph_commander.schedule_setting(
                DeviceChannelProfileSetting::Graph {
                    device_uid: device_uid.clone(),
                    channel_name: channel_name.to_string(),
                },
                profile,
            )
        } else {
            Err(CCError::UserError {
                msg: format!("Speed Profiles not enabled for this device: {device_uid}"),
            }
            .into())
        }
    }

    /// Hands a Graph Profile to the channel's own firmware curve. Split from
    /// `set_graph_profile` so that function stays inside the line budget.
    async fn apply_hw_curve_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profile: &Profile,
        temp_source: &TempSource,
        repo: &Rc<dyn Repository>,
    ) -> Result<()> {
        let key: ChannelKey = (device_uid.clone(), channel_name.to_string());
        // The firmware owns the channel now, so the dispatcher's
        // kick/sustain state for it is stale.
        self.fan_state_map.forget(&key);
        // Present: `set_graph_profile` rejects a profile without one before reaching here.
        let speed_profile = profile.speed_profile().unwrap();
        // A calibrated channel's curve is drawn in true-duty, which the
        // firmware cannot interpret. Functions are time-domain and can't
        // be baked into a static curve, but this mapping is point-wise.
        let mapped_profile = self.calibration_store.map_curve_points(&key, speed_profile);
        info!(
            "Applying | hardware internal profile:: {} | calibration mapped: {}",
            self.log_device_channel(device_uid, channel_name),
            mapped_profile.is_some()
        );
        if let Some(device_profile) = &mapped_profile {
            debug!(
                "Calibration mapped hardware internal profile:: {} | true duty: \
                 {speed_profile:?} | device duty: {device_profile:?}",
                self.log_device_channel(device_uid, channel_name)
            );
        }
        repo.apply_setting_speed_profile(
            device_uid,
            channel_name,
            temp_source,
            mapped_profile.as_deref().unwrap_or(speed_profile),
        )
        .await
        .map_err(CCError::external)
    }

    async fn set_mix_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profile: &Profile,
    ) -> Result<()> {
        if profile.member_profile_uids().is_empty() {
            return Err(anyhow!("Mix Profile should have member profiles"));
        }
        if profile.mix_function_type().is_none() {
            return Err(anyhow!("Mix Profile should have a mix function type"));
        }
        let (device_lock, repo) = self.get_device_repo(device_uid)?;
        let speed_options = device_lock
            .borrow()
            .info
            .channels
            .get(channel_name)
            .with_context(|| "Looking for Channel Info")?
            .speed_options()
            .cloned()
            .with_context(|| "Looking for Channel Speed Options")?;
        let member_profiles = self
            .get_ordered_member_profiles(profile.member_profile_uids())
            .await?;
        let all_function_uids = self
            .config
            .get_functions()
            .await?
            .into_iter()
            .map(|f| f.uid)
            .collect::<Vec<FunctionUID>>();
        // Resolve sub-members for Mix-type members and validate hierarchy
        let mut member_sub_profiles: HashMap<ProfileUID, Vec<Profile>> =
            HashMap::with_capacity(member_profiles.len());
        for member in &member_profiles {
            if member.p_type() == ProfileType::Mix {
                let sub_members = self
                    .get_ordered_member_profiles(member.member_profile_uids())
                    .await?;
                // Single-level enforcement: sub-members must all be Graph or Fixed
                if sub_members
                    .iter()
                    .any(|p| p.p_type() != ProfileType::Graph && p.p_type() != ProfileType::Fixed)
                {
                    return Err(anyhow!(
                        "Mix member '{}' contains non-Graph/Fixed sub-members \
                         (multi-level nesting not allowed)",
                        member.name
                    ));
                }
                // Validate sub-member functions exist (Graph profiles only)
                if sub_members
                    .iter()
                    .filter(|p| p.p_type() == ProfileType::Graph)
                    .any(|p| all_function_uids.contains(&p.function_uid).not())
                {
                    return Err(anyhow!(
                        "All sub-member Profile Functions should be present"
                    ));
                }
                member_sub_profiles.insert(member.uid.clone(), sub_members);
            }
        }
        let member_profile_functions_all_present = member_profiles
            .iter()
            .filter(|p| p.p_type() == ProfileType::Graph)
            .all(|p| all_function_uids.contains(&p.function_uid));
        if member_profile_functions_all_present.not() {
            return Err(anyhow!("All Member Profile Functions should be present"));
        }
        if speed_options.fixed_enabled {
            // clear any profile setting for this channel first:
            self.overlay_commander
                .clear_channel_setting_all_commanders(device_uid, channel_name);
            // This could potentially take significant time for slow devices:
            repo.apply_setting_manual_control(device_uid, channel_name)
                .await
                .map_err(CCError::external)
                .inspect_err(|err| {
                    error!(
                        "Failed to enable manual control for Mix Profile: {}. \
                        Profile scheduling has been disabled for {} | {err}",
                        profile.name,
                        self.overrides.log_channel_name(device_uid, channel_name)
                    );
                })?;
            self.mix_commander.schedule_setting(
                DeviceChannelProfileSetting::Mix {
                    device_uid: device_uid.clone(),
                    channel_name: channel_name.to_string(),
                },
                profile,
                member_profiles,
                &member_sub_profiles,
            )
        } else {
            Err(CCError::UserError {
                msg: format!("Device Control not enabled for this device: {device_uid}"),
            }
            .into())
        }
    }

    async fn set_overlay_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profile: &Profile,
    ) -> Result<()> {
        if profile.member_profile_uids().len() != 1 {
            return Err(anyhow!("Overlay Profile should one member profile"));
        }
        let Some(offset_profile) = profile.offset_profile() else {
            return Err(anyhow!("Overlay Profile should have an offset profile"));
        };
        if offset_profile.is_empty() {
            return Err(anyhow!(
                "Overlay Profile offset profiles should have at least one duty/offset pair"
            ));
        }
        let (device_lock, repo) = self.get_device_repo(device_uid)?;
        let speed_options = device_lock
            .borrow()
            .info
            .channels
            .get(channel_name)
            .with_context(|| "Looking for Channel Info")?
            .speed_options()
            .cloned()
            .with_context(|| "Looking for Channel Speed Options")?;
        let member_profile = self
            .config
            .get_profiles()
            .await?
            .into_iter()
            .find(|p| profile.member_profile_uids().contains(&p.uid))
            .ok_or(anyhow!("Overlay Member Profile should be present"))?;
        let member_profile_members = self
            .get_ordered_member_profiles(member_profile.member_profile_uids())
            .await?;
        // Resolve sub-members if the overlay's member Mix has Mix sub-members
        let mut member_sub_profiles: HashMap<ProfileUID, Vec<Profile>> =
            HashMap::with_capacity(member_profile_members.len());
        if member_profile.p_type() == ProfileType::Mix {
            for sub_member in &member_profile_members {
                if sub_member.p_type() == ProfileType::Mix {
                    let sub_sub_members = self
                        .get_ordered_member_profiles(sub_member.member_profile_uids())
                        .await?;
                    member_sub_profiles.insert(sub_member.uid.clone(), sub_sub_members);
                }
            }
        }
        if speed_options.fixed_enabled {
            // clear any profile setting for this channel first:
            self.overlay_commander
                .clear_channel_setting_all_commanders(device_uid, channel_name);
            // This could potentially take significant time for slow devices:
            repo.apply_setting_manual_control(device_uid, channel_name)
                .await
                .map_err(CCError::external)
                .inspect_err(|err| {
                    error!(
                        "Failed to enable manual control for Overlay Profile: {}. \
                        Profile scheduling has been disabled for {} | {err}",
                        profile.name,
                        self.overrides.log_channel_name(device_uid, channel_name)
                    );
                })?;
            self.overlay_commander.schedule_setting(
                DeviceChannelProfileSetting::Overlay {
                    device_uid: device_uid.clone(),
                    channel_name: channel_name.to_string(),
                },
                profile,
                &member_profile,
                member_profile_members,
                &member_sub_profiles,
            )
        } else {
            Err(CCError::UserError {
                msg: format!("Device Control not enabled for this device: {device_uid}"),
            }
            .into())
        }
    }
    /// Handles applying LCD Settings for all `LcdModes`.
    pub async fn set_lcd(
        &self,
        device_uid: &UID,
        channel_name: &str,
        lcd_settings: &LcdSettings,
        log_success: bool,
    ) -> Result<()> {
        let (device_lock, repo) = self.get_device_repo(device_uid)?;
        let lcd_not_enabled = device_lock
            .borrow()
            .info
            .channels
            .get(channel_name)
            .with_context(|| "Looking for Channel Info")?
            .lcd_modes()
            .is_empty();
        if lcd_not_enabled {
            return Err(CCError::UserError {
                msg: format!("LCD Screen modes not enabled for this device: {device_uid}"),
            }
            .into());
        }
        let result = if lcd_settings.mode_name() == LcdModeName::Temp {
            if lcd_settings.temp_source().is_none() {
                return Err(CCError::UserError {
                    msg: format!(
                        "A Temp Source must be set when scheduling a LCD Temperature display \
                         for this device: {device_uid}"
                    ),
                }
                .into());
            }
            self.lcd_commander
                .schedule_single_temp(device_uid, channel_name, lcd_settings)
        } else if lcd_settings.mode_name() == LcdModeName::Carousel {
            self.lcd_commander
                .schedule_carousel(device_uid, channel_name, lcd_settings)
                .await
        } else {
            self.lcd_commander
                .clear_channel_setting(device_uid, channel_name);
            repo.apply_setting_lcd(device_uid, channel_name, lcd_settings)
                .await
                .map_err(CCError::external)
        };
        result.inspect(|()| {
            let log_level = if log_success {
                Level::Info
            } else {
                Level::Debug
            };
            log!(
                log_level,
                "Successfully applied:: {} | LCD Mode: {}",
                self.log_device_channel(device_uid, channel_name),
                lcd_settings.mode
            );
        })
    }

    /// This function processes the image file for the specified device channel.
    pub async fn process_lcd_image(
        &self,
        device_uid: &String,
        channel_name: &str,
        files: &mut Vec<(Mime, Vec<u8>)>,
    ) -> Result<(Mime, Vec<u8>)> {
        let lcd_info = self
            .all_devices
            .get(device_uid)
            .ok_or_else(|| CCError::NotFound {
                msg: format!("Device with UID:{device_uid}"),
            })?
            .borrow()
            .info
            .channels
            .get(channel_name)
            .ok_or_else(|| CCError::NotFound {
                msg: format!("Channel info; UID:{device_uid}; Channel Name: {channel_name}"),
            })?
            .lcd_info()
            .cloned()
            .ok_or_else(|| CCError::NotFound {
                msg: format!("LCD INFO; UID:{device_uid}; Channel Name: {channel_name}"),
            })?;
        let (content_type, file_data) = files.pop().unwrap();
        processors::image::process_image(
            content_type,
            file_data,
            lcd_info.screen_width,
            lcd_info.screen_height,
        )
        .await
        .and_then(|(content_type, image_data)| {
            if content_type == mime::IMAGE_GIF && lcd_info.gif_supported.not() {
                return Err(CCError::UserError {
                    msg: "This screen's firmware cannot display gifs. Choose a static image."
                        .to_string(),
                }
                .into());
            }
            if image_data.len() > lcd_info.max_image_size_bytes as usize {
                Err(CCError::UserError {
                    msg: format!(
                        "Image file after processing still too large. Max Size: {}MBs",
                        lcd_info.max_image_size_bytes / 1_000_000
                    ),
                }
                .into())
            } else {
                Ok((content_type, image_data))
            }
        })
    }

    /// Saves the image a channel currently displays. One file per channel: a single shared
    /// file let a second screen overwrite the first screen's image.
    pub async fn save_lcd_image(
        &self,
        device_uid: &str,
        channel_name: &str,
        content_type: &Mime,
        file_data: Vec<u8>,
    ) -> Result<String> {
        Self::save_channel_image(
            paths::lcd_image_dir(),
            device_uid,
            channel_name,
            content_type,
            file_data,
        )
        .await
    }

    /// Writes a per-channel image into `dir` and returns its absolute path for the config.
    async fn save_channel_image(
        dir: &Path,
        device_uid: &str,
        channel_name: &str,
        content_type: &Mime,
        file_data: Vec<u8>,
    ) -> Result<String> {
        cc_fs::create_dir_all(dir).await?;
        let extension = if content_type == &mime::IMAGE_GIF {
            "gif"
        } else {
            "png"
        };
        let image_path = dir.join(format!("{device_uid}-{channel_name}.{extension}"));
        cc_fs::write(&image_path, file_data).await?;
        image_path.to_str().map(ToString::to_string).ok_or_else(|| {
            CCError::InternalError {
                msg: "Path to str conversion".to_string(),
            }
            .into()
        })
    }

    /// Saves an LCD shutdown image to the dedicated subdirectory.
    /// Returns the absolute path string for storage in config.
    pub async fn save_lcd_shutdown_image(
        &self,
        device_uid: &str,
        channel_name: &str,
        content_type: &Mime,
        file_data: Vec<u8>,
    ) -> Result<String> {
        Self::save_channel_image(
            &paths::config_dir().join(LCD_SHUTDOWN_IMAGE_DIR),
            device_uid,
            channel_name,
            content_type,
            file_data,
        )
        .await
    }

    /// Applies all persisted LCD shutdown images to their respective devices.
    /// Called during daemon shutdown before hardware is reset.
    pub async fn apply_lcd_shutdown_images(&self) {
        // No device is written to in safe mode, and no screen was taken to hand back.
        if self.config.health().safe_mode() {
            return;
        }
        let shutdown_settings = match self.config.get_all_lcd_shutdown_settings() {
            Ok(settings) => settings,
            Err(err) => {
                warn!("Failed to read LCD shutdown settings: {err}");
                return;
            }
        };
        let mut channels_with_settings = HashSet::with_capacity(shutdown_settings.len());
        let mut dropped_stale = false;
        for (device_uid, channel_name, lcd_settings) in shutdown_settings {
            if Self::shutdown_setting_is_stale(&lcd_settings) {
                warn!(
                    "LCD shutdown image for {} is gone; dropping the stale setting and using \
                     the stock image",
                    self.log_device_channel(&device_uid, &channel_name)
                );
                self.config
                    .remove_lcd_shutdown_setting(&device_uid, &channel_name);
                dropped_stale = true;
                continue;
            }
            channels_with_settings.insert((device_uid.clone(), channel_name.clone()));
            self.apply_explicit_lcd_shutdown(&device_uid, &channel_name, lcd_settings)
                .await;
        }
        if dropped_stale {
            if let Err(err) = self.config.save_config_file().await {
                log_save_failure(
                    "Stale LCD shutdown settings not dropped",
                    "Failed to save config after dropping stale LCD shutdown settings",
                    &err,
                );
            }
        }
        self.apply_default_lcd_shutdown_images(&channels_with_settings)
            .await;
    }

    /// Applies a user-configured LCD shutdown image to a device channel.
    async fn apply_explicit_lcd_shutdown(
        &self,
        device_uid: &UID,
        channel_name: &str,
        lcd_settings: LcdSettings,
    ) {
        let Ok(settings_current) = self
            .config
            .get_device_channel_settings(device_uid, channel_name)
        else {
            return; // If there are currently no settings applied, leave the device alone.
        };
        let SettingKind::Lcd {
            lcd: ref settings_lcd_current,
        } = settings_current.kind
        else {
            return; // If there are currently no LCD settings applied, leave the device alone.
        };
        if settings_lcd_current.mode_name() == LcdModeName::None
            || settings_lcd_current.mode_name() == LcdModeName::Liquid
        {
            return; // These settings mean we should also leave the device alone.
        }
        match self.get_device_repo(device_uid) {
            Ok((_device_lock, repo)) => {
                if let Err(err) = repo
                    .apply_setting_lcd(device_uid, channel_name, &lcd_settings)
                    .await
                {
                    warn!(
                        "Failed to apply LCD shutdown image for {}: {err}",
                        self.log_device_channel(device_uid, channel_name)
                    );
                } else {
                    if Self::current_setting_is_externally_applied(&settings_current) {
                        let _ = async {
                            let config_setting = Setting {
                                channel_name: channel_name.to_string(),
                                kind: SettingKind::Lcd { lcd: lcd_settings },
                            };
                            self.config.set_device_setting(device_uid, &config_setting);
                            self.config.save_config_file().await
                        }
                        .await
                        .inspect_err(|err| {
                            log_save_failure(
                                "LCD shutdown setting not saved as current",
                                "Failed to save LCD shutdown setting as current",
                                err,
                            );
                        });
                    }
                    debug!(
                        "Successfully applied LCD shutdown image for {}",
                        self.log_device_channel(device_uid, channel_name)
                    );
                }
            }
            Err(err) => {
                warn!(
                    "Device not found for LCD shutdown image {}: {err}",
                    self.log_device_channel(device_uid, channel_name)
                );
            }
        }
    }

    /// Applies the default shutdown image for LCD channels currently in Temp or Carousel
    /// mode that do not have an explicit shutdown setting configured.
    async fn apply_default_lcd_shutdown_images(
        &self,
        channels_with_settings: &HashSet<(String, String)>,
    ) {
        let channels = self.find_lcd_channels_needing_default_shutdown(channels_with_settings);
        for (device_uid, channel_name) in channels {
            self.apply_default_shutdown_image(&device_uid, &channel_name)
                .await;
        }
    }

    /// Finds LCD device channels that need a default shutdown image applied.
    /// These are channels currently in Temp or Carousel mode without an explicit
    /// shutdown setting.
    fn find_lcd_channels_needing_default_shutdown(
        &self,
        channels_with_settings: &HashSet<(String, String)>,
    ) -> Vec<(String, String)> {
        let mut result = Vec::new();
        for (device_uid, device_lock) in self.all_devices.as_ref() {
            let device = device_lock.borrow();
            for (channel_name, channel_info) in &device.info.channels {
                if channel_info.lcd_info().is_none() {
                    continue;
                }
                if channels_with_settings.contains(&(device_uid.clone(), channel_name.clone())) {
                    continue;
                }
                let Ok(settings) = self
                    .config
                    .get_device_channel_settings(device_uid, channel_name)
                else {
                    continue;
                };
                let SettingKind::Lcd { ref lcd } = settings.kind else {
                    continue;
                };
                if Self::needs_default_shutdown_image(lcd) {
                    result.push((device_uid.clone(), channel_name.clone()));
                }
            }
        }
        result
    }

    /// Whether a channel's live LCD setting should hand over to the stock shutdown image.
    ///
    /// Temp and Carousel are live readings that would otherwise freeze on screen. An Image
    /// whose file is gone is included too: for an externally driven screen the engine
    /// persists its own shutdown image as the current setting, so removing that image leaves
    /// a dangling reference here, and a missing file cannot be shown at shutdown anyway.
    fn needs_default_shutdown_image(lcd: &LcdSettings) -> bool {
        match lcd.mode_name() {
            LcdModeName::Temp | LcdModeName::Carousel => true,
            LcdModeName::Image => Self::lcd_image_is_missing(lcd),
            LcdModeName::None | LcdModeName::Liquid => false,
        }
    }

    /// Whether an `Image` setting's file is gone. Only meaningful for `Image`: every other
    /// mode carries no file at all and would read here as missing.
    fn lcd_image_is_missing(lcd: &LcdSettings) -> bool {
        lcd.image_file_processed()
            .is_none_or(|path| cc_fs::exists(path).not())
    }

    /// A stored shutdown setting that can no longer be shown, because its image was removed
    /// by hand or with the clear endpoint. The setting no longer describes anything, so it is
    /// dropped and the channel falls back to the stock image.
    fn shutdown_setting_is_stale(lcd: &LcdSettings) -> bool {
        lcd.mode_name() == LcdModeName::Image && Self::lcd_image_is_missing(lcd)
    }

    /// Processes and applies the embedded default shutdown image to a single LCD channel.
    async fn apply_default_shutdown_image(&self, device_uid: &UID, channel_name: &str) {
        let lcd_info = {
            let Some(device_lock) = self.all_devices.get(device_uid) else {
                return;
            };
            let device = device_lock.borrow();
            let Some(info) = device.info.channels.get(channel_name) else {
                return;
            };
            let Some(lcd_info) = info.lcd_info().cloned() else {
                return;
            };
            lcd_info
        };
        let processed = match processors::image::process_image(
            mime::IMAGE_PNG,
            DEFAULT_LCD_SHUTDOWN_IMAGE.to_vec(),
            lcd_info.screen_width,
            lcd_info.screen_height,
        )
        .await
        {
            Ok((_, data)) => data,
            Err(err) => {
                warn!(
                    "Failed to process default shutdown image for {}: {err}",
                    self.log_device_channel(device_uid, channel_name)
                );
                return;
            }
        };
        let image_path = match self
            .save_lcd_shutdown_image(device_uid, channel_name, &mime::IMAGE_PNG, processed)
            .await
        {
            Ok(path) => path,
            Err(err) => {
                warn!(
                    "Failed to save default shutdown image for {}: {err}",
                    self.log_device_channel(device_uid, channel_name)
                );
                return;
            }
        };
        let lcd_settings = LcdSettings {
            brightness: None,
            orientation: None,
            colors: Vec::new(),
            mode: LcdModeKind::Image {
                image_file_processed: Some(image_path),
            },
        };
        match self.get_device_repo(device_uid) {
            Ok((_device_lock, repo)) => {
                if let Err(err) = repo
                    .apply_setting_lcd(device_uid, channel_name, &lcd_settings)
                    .await
                {
                    warn!(
                        "Failed to apply default shutdown image for {}: {err}",
                        self.log_device_channel(device_uid, channel_name)
                    );
                } else {
                    debug!(
                        "Applied default shutdown image for {}",
                        self.log_device_channel(device_uid, channel_name)
                    );
                }
            }
            Err(err) => {
                warn!(
                    "Device not found for default shutdown image {}: {err}",
                    self.log_device_channel(device_uid, channel_name)
                );
            }
        }
    }

    /// An external applied LCD setting is one that was set by an external service where the
    /// image may not be persisted.
    ///
    /// This is used to determine if a setting should be saved to the config file and thereby
    /// used again on startup, since the currently applied image may not exist on restart.
    fn current_setting_is_externally_applied(settings_current: &Setting) -> bool {
        let SettingKind::Lcd { ref lcd } = settings_current.kind else {
            return false;
        };
        lcd.image_file_processed().is_some_and(|path_image| {
            std::path::Path::new(path_image)
                .starts_with(paths::config_dir())
                .not()
        })
    }

    /// Reads the driver-reported attributes of one channel on demand. An unknown device or a
    /// channel it does not have is `NotFound`, so a stale or mistyped path reads as such rather
    /// than as a server fault.
    pub async fn channel_attributes(
        &self,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<Vec<ChannelAttribute>> {
        let Some(device_lock) = self.all_devices.get(device_uid) else {
            return Err(CCError::NotFound {
                msg: format!("Device: {device_uid}"),
            }
            .into());
        };
        let channel_known = {
            let device = device_lock.borrow();
            device.info.temps.contains_key(channel_name)
                || device.info.channels.contains_key(channel_name)
        };
        if channel_known.not() {
            return Err(CCError::NotFound {
                msg: format!("Channel: {channel_name}"),
            }
            .into());
        }
        let is_custom_sensor = device_lock.borrow().d_type == DeviceType::CustomSensors;
        let attributes = if is_custom_sensor {
            self.custom_sensor_attributes(device_uid, channel_name)
                .await?
        } else {
            let (_, repo) = self.get_device_repo(device_uid)?;
            repo.channel_attributes(device_uid, channel_name).await?
        };
        debug_assert!(attributes.len() <= MAX_CHANNEL_ATTRIBUTES);
        debug_assert!(attributes
            .iter()
            .all(|attribute| attribute.value.is_finite()));
        Ok(attributes)
    }

    /// A Custom Sensor with a single source carries that source's driver limits, read now
    /// through the source's repository and passed through the sensor's scale and offset. A
    /// source that is gone or unreadable leaves the sensor without limits, not in error.
    async fn custom_sensor_attributes(
        &self,
        custom_sensors_device_uid: &UID,
        sensor_id: &str,
    ) -> Result<Vec<ChannelAttribute>> {
        let sensors = self.config.get_custom_sensors()?;
        let Some(forward) = attribute_forward(&sensors, custom_sensors_device_uid, sensor_id)
        else {
            return Ok(Vec::new());
        };
        let Ok((_, repo)) = self.get_device_repo(&forward.source_device_uid) else {
            return Ok(Vec::new());
        };
        let source_attributes = repo
            .channel_attributes(&forward.source_device_uid, &forward.source_name)
            .await
            .unwrap_or_default();
        Ok(forward_attributes(&forward, source_attributes))
    }

    /// Retrieves the saved image file
    pub async fn get_lcd_image(
        &self,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<(Mime, Vec<u8>)> {
        let setting = self
            .config
            .get_device_channel_settings(device_uid, channel_name)?;
        let SettingKind::Lcd { lcd: lcd_setting } = setting.kind else {
            return Err(CCError::NotFound {
                msg: "LCD Settings".to_string(),
            }
            .into());
        };
        let image_path =
            lcd_setting
                .image_file_processed()
                .cloned()
                .ok_or_else(|| CCError::NotFound {
                    msg: "LCD Image File Path".to_string(),
                })?;
        let image_data = cc_fs::read_image(std::path::Path::new(&image_path))
            .await
            .map_err(|err| CCError::InternalError {
                msg: err.to_string(),
            })?;
        let content_type = if Path::new(&image_path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
        {
            mime::IMAGE_GIF
        } else {
            mime::IMAGE_PNG
        };
        Ok((content_type, image_data))
    }

    pub async fn set_lighting(
        &self,
        device_uid: &UID,
        channel_name: &str,
        lighting_settings: &LightingSettings,
    ) -> Result<()> {
        let (device_lock, repo) = self.get_device_repo(device_uid)?;
        let lighting_channels = device_lock
            .borrow()
            .info
            .channels
            .iter()
            .filter(|&(_ch_name, ch_info)| ch_info.lighting_modes().is_empty().not())
            .map(|(ch_name, _ch_info)| ch_name.clone())
            .collect::<Vec<String>>();
        if lighting_channels.contains(&SYNC_CHANNEL_NAME.to_string()) {
            if channel_name == SYNC_CHANNEL_NAME {
                for ch in &lighting_channels {
                    if ch == SYNC_CHANNEL_NAME {
                        continue;
                    }
                    let reset_setting = Setting {
                        channel_name: ch.clone(),
                        kind: SettingKind::Reset {
                            reset_to_default: true,
                        },
                    };
                    self.config.set_device_setting(device_uid, &reset_setting);
                }
            } else {
                let reset_setting = Setting {
                    channel_name: SYNC_CHANNEL_NAME.to_string(),
                    kind: SettingKind::Reset {
                        reset_to_default: true,
                    },
                };
                self.config.set_device_setting(device_uid, &reset_setting);
            }
        }
        repo.apply_setting_lighting(device_uid, channel_name, lighting_settings)
            .await
            .map_err(CCError::external)
            .inspect(|()| {
                info!(
                    "Successfully applied:: {} | Lighting Mode: {}",
                    self.log_device_channel(device_uid, channel_name),
                    lighting_settings.mode
                );
            })
    }

    /// This hasn't been supported for some time, but may be in the future with Extensions.
    #[allow(unused)]
    pub async fn set_pwm_mode(
        &self,
        device_uid: &UID,
        channel_name: &str,
        pwm_mode: u8,
    ) -> Result<()> {
        match self.get_device_repo(device_uid) {
            Ok((_device_lock, repo)) => repo
                .apply_setting_pwm_mode(device_uid, channel_name, pwm_mode)
                .await
                .map_err(CCError::external),
            Err(err) => Err(err),
        }
    }

    pub async fn set_reset(&self, device_uid: &UID, channel_name: &str) -> Result<()> {
        match self.get_device_repo(device_uid) {
            Ok((_device_lock, repo)) => {
                self.overlay_commander
                    .clear_channel_setting_all_commanders(device_uid, channel_name);
                self.lcd_commander
                    .clear_channel_setting(device_uid, channel_name);
                // The daemon no longer drives the channel: a kick in flight must not
                // write its walk-down or sustain duty over the reset, and the next
                // start from rest must kick again.
                self.fan_state_map
                    .stop_driving(&ChannelRef::new(device_uid, channel_name));
                repo.apply_setting_reset(device_uid, channel_name)
                    .await
                    .map_err(CCError::external)
            }
            Err(err) => Err(err),
        }
    }

    /// Processes and applies the speed of all devices that have a scheduled setting.
    /// Normally triggered by a loop/timer.
    pub fn process_scheduled_speeds<'s>(&'s self, scope: &'s Scope<'s, 's, Result<()>>) {
        let start = Instant::now();
        self.graph_commander.process_all_profiles();
        self.mix_commander.process_all_profiles();
        self.overlay_commander.process_all_profiles();
        trace!(
            "Processing time taken for all profiles: {:?}",
            start.elapsed()
        );
        self.graph_commander.update_speeds(scope);
        self.mix_commander.update_speeds(scope);
        self.overlay_commander.update_speeds(scope);
        trace!("Update and Processing time taken: {:?}", start.elapsed());
    }

    /// This is used to reinitialize liquidctl devices after waking from sleep
    pub async fn reinitialize_devices(&self) {
        if let Some(liquidctl_repo) = self.repos.get(&DeviceType::Liquidctl) {
            liquidctl_repo.reinitialize_devices().await;
        }
    }

    /// Lets every repository restore device state the system's sleep may have lost.
    pub async fn restore_devices_after_sleep(&self) {
        for repo in self.repos.values() {
            repo.restore_after_sleep().await;
        }
    }

    /// This reinitialized the status history for all devices. This is helpful for example when
    /// waking from sleep, as the status history is no longer sequential.
    pub async fn reinitialize_all_status_histories(&self) -> Result<()> {
        let poll_rate = self.config.get_settings()?.poll_rate;
        for repo in self.repos.values() {
            repo.zero_status_histories(poll_rate).await;
        }
        Ok(())
    }

    pub async fn thinkpad_fan_control(&self, enable: &bool) -> Result<()> {
        repositories::utils::thinkpad_fan_control(enable)
            .await
            .map(|()| {
                let state = if *enable { "enabled" } else { "disabled" };
                info!("Successfully {state} ThinkPad Fan Control");
                Self::set_thinkpad_fan_control_info(&self.all_devices, *enable);
            })
            .inspect_err(|err| error!("Error attempting to set ThinkPad Fan Control: {err}"))
    }

    /// Keeps the cached device info in sync with the applied `fan_control` option,
    /// so clients see the new state without a daemon restart.
    fn set_thinkpad_fan_control_info(all_devices: &AllDevices, enable: bool) {
        for device in all_devices.values() {
            let mut device = device.borrow_mut();
            if device.info.thinkpad_fan_control.is_some() {
                device.info.thinkpad_fan_control = Some(enable);
            }
        }
    }

    /// This function finds out if the give Profile UID is in use, and if so, updates
    /// the settings for those devices.
    pub async fn profile_updated(&self, profile_uid: &ProfileUID) {
        let mut affected_mix_profiles = self
            .get_profiles_affected_by(profile_uid, ProfileType::Mix)
            .await;
        // Also find parent Mix profiles that contain an affected child Mix.
        // Single-level nesting means one extra pass suffices.
        if affected_mix_profiles.is_empty().not() {
            let child_mix_uids: Vec<ProfileUID> = affected_mix_profiles
                .iter()
                .map(|p| p.uid.clone())
                .collect();
            let parent_mixes: Vec<Profile> = self
                .config
                .get_profiles()
                .await
                .unwrap_or_default()
                .into_iter()
                .filter(|p| {
                    p.p_type() == ProfileType::Mix
                        && p.member_profile_uids()
                            .iter()
                            .any(|uid| child_mix_uids.contains(uid))
                })
                .collect();
            affected_mix_profiles.extend(parent_mixes);
        }
        let affected_overlay_profiles = self
            .get_profiles_affected_by(profile_uid, ProfileType::Overlay)
            .await;
        for device_uid in self.all_devices.keys() {
            if let Ok(config_settings) = self.config.get_device_settings(device_uid) {
                for setting in config_settings {
                    let SettingKind::Profile {
                        profile_uid: ref setting_profile_uid,
                    } = setting.kind
                    else {
                        continue;
                    };
                    if setting_profile_uid == profile_uid {
                        // If this device channel setting contains the updated Profile:
                        self.set_profile(device_uid, &setting.channel_name, profile_uid)
                            .await
                            .ok();
                    } else if affected_mix_profiles
                        .iter()
                        .any(|p| &p.uid == setting_profile_uid)
                    {
                        // otherwise, IF the device channel setting contains an affected Mix Profile
                        self.set_profile(device_uid, &setting.channel_name, setting_profile_uid)
                            .await
                            .ok();
                    } else if affected_overlay_profiles
                        .iter()
                        .any(|p| &p.uid == setting_profile_uid)
                    {
                        // otherwise, IF the device channel setting contains an affected Overlay Profile
                        self.set_profile(device_uid, &setting.channel_name, setting_profile_uid)
                            .await
                            .ok();
                    }
                }
            }
        }
    }

    /// This function finds out if the give Profile UID is in use, and if so resets
    /// the settings for those devices to the default profile.
    pub async fn profile_deleted(&self, profile_uid: &UID) -> Result<()> {
        let mut affected_mix_profiles = self
            .config
            .get_profiles()
            .await?
            .into_iter()
            .filter(|profile| {
                profile.p_type() == ProfileType::Mix
                    && profile.member_profile_uids().contains(profile_uid)
            })
            .collect::<Vec<_>>();
        if self
            .config
            .get_profiles()
            .await?
            .into_iter()
            .any(|profile| {
                profile.p_type() == ProfileType::Overlay
                    && profile.member_profile_uids().contains(profile_uid)
            })
        {
            return Err(CCError::UserError {
                msg: "In use by an Overlay Profile. Please remove from the overlay profile first"
                    .to_string(),
            }
            .into());
        }
        if affected_mix_profiles
            .iter()
            .any(|p| p.member_profile_uids().len() < 2)
        {
            return Err(CCError::UserError {
                msg: "Mix Profiles must have at least 1 member profiles".to_string(),
            }
            .into());
        }
        for mix_profile in &mut affected_mix_profiles {
            if let Some(member_profile_uids) = mix_profile.member_profile_uids_mut() {
                member_profile_uids.retain(|p_uid| p_uid != profile_uid);
            }
            self.config.update_profile(mix_profile.clone())?;
        }
        for device_uid in self.all_devices.keys() {
            if let Ok(config_settings) = self.config.get_device_settings(device_uid) {
                for setting in config_settings {
                    let SettingKind::Profile {
                        profile_uid: ref setting_profile_uid,
                    } = setting.kind
                    else {
                        continue;
                    };
                    if setting_profile_uid == profile_uid {
                        let default_setting = Setting {
                            channel_name: setting.channel_name,
                            kind: SettingKind::Reset {
                                reset_to_default: true,
                            },
                        };
                        self.config.set_device_setting(device_uid, &default_setting);
                        self.set_reset(device_uid, &default_setting.channel_name)
                            .await
                            .ok();
                    } else if affected_mix_profiles
                        .iter()
                        .any(|p| &p.uid == setting_profile_uid)
                    {
                        self.set_profile(device_uid, &setting.channel_name, setting_profile_uid)
                            .await?;
                    }
                }
            }
        }
        Ok(())
    }

    /// This function finds out if the given Function UID is in use, and if so updates
    /// the settings for those devices with the associated profile.
    pub async fn function_updated(&self, function_uid: &UID) {
        let affected_profiles = self
            .config
            .get_profiles()
            .await
            .unwrap_or(Vec::new())
            .into_iter()
            .filter(|profile| &profile.function_uid == function_uid)
            .collect::<Vec<Profile>>();
        if affected_profiles.is_empty() {
            return;
        }
        let affected_mix_profiles = self
            .config
            .get_profiles()
            .await
            .unwrap_or_else(|_| Vec::new())
            .into_iter()
            .filter(|profile| {
                profile.p_type() == ProfileType::Mix
                    && profile
                        .member_profile_uids()
                        .iter()
                        .any(|p_uid| affected_profiles.iter().any(|p| &p.uid == p_uid))
            })
            .collect::<Vec<_>>();
        for device_uid in self.all_devices.keys() {
            if let Ok(config_settings) = self.config.get_device_settings(device_uid) {
                for setting in config_settings {
                    let SettingKind::Profile {
                        profile_uid: setting_profile_uid,
                    } = setting.kind
                    else {
                        continue;
                    };

                    if affected_profiles
                        .iter()
                        .chain(affected_mix_profiles.iter())
                        .any(|p| p.uid == setting_profile_uid)
                    {
                        self.set_profile(device_uid, &setting.channel_name, &setting_profile_uid)
                            .await
                            .ok();
                    }
                }
            }
        }
    }

    /// This function finds out if the given Function UID is in use, and if so resets
    /// the Function for those Profiles to the default Function (Identity).
    pub async fn function_deleted(&self, function_uid: &UID) {
        let mut affected_profiles = self
            .config
            .get_profiles()
            .await
            .unwrap_or_else(|_| Vec::new())
            .into_iter()
            .filter(|profile| &profile.function_uid == function_uid)
            .collect::<Vec<Profile>>();
        for profile in &mut affected_profiles {
            profile.function_uid = DEFAULT_FUNCTION_UID.to_string(); // the default function
            if let Err(err) = self.config.update_profile(profile.clone()) {
                error!("Error updating Profile: {profile:?} {err}");
                continue;
            }
            // This handles affected Mix Profiles:
            self.profile_updated(&profile.uid).await;
        }
    }

    /// The Profiles and LCD settings that read the Custom Sensor, each named for the user.
    /// Empty when none does.
    pub async fn custom_sensor_users(
        &self,
        cs_device_uid: &str,
        custom_sensor_id: &str,
    ) -> Result<Vec<String>> {
        debug_assert!(cs_device_uid.is_empty().not());
        debug_assert!(custom_sensor_id.is_empty().not());
        // The device is part of the match: other devices name temps like Custom Sensors do.
        let is_sensor = |source: &TempSource| {
            source.device_uid == cs_device_uid && source.temp_name == custom_sensor_id
        };
        let mut users = Vec::new();
        for profile in self.config.get_profiles().await? {
            if profile.temp_source().is_some_and(is_sensor) {
                users.push(format!("Profile \"{}\"", profile.name));
            }
        }
        // Every device with saved settings, connected or not: an LCD setting is applied
        // again when its device returns.
        let mut lcd_users = Vec::new();
        for (device_uid, settings) in self.config.get_all_devices_settings()? {
            let shows_sensor = settings.iter().any(|setting| {
                matches!(&setting.kind, SettingKind::Lcd { lcd }
                    if lcd.shows_temp(cs_device_uid, custom_sensor_id))
            });
            if shows_sensor {
                lcd_users.push(format!("LCD of {}", self.device_display_name(&device_uid)));
            }
        }
        // The settings map has no order of its own.
        lcd_users.sort_unstable();
        users.append(&mut lcd_users);
        Ok(users)
    }

    /// The name the user knows a device by, also for one that is not connected.
    fn device_display_name(&self, device_uid: &str) -> String {
        let device_uid = device_uid.to_string();
        let raw_name = self.all_devices.get(&device_uid).map_or_else(
            || "a disconnected device".to_string(),
            |device| device.borrow().name.clone(),
        );
        // Sanitized: the name lands in a refusal, which is logged.
        self.overrides.resolve_device_label(&device_uid, &raw_name)
    }

    async fn get_ordered_member_profiles(
        &self,
        member_profile_uids: &[UID],
    ) -> Result<Vec<Profile>> {
        let mut all_profiles = self.config.get_profiles().await?;
        let mut member_profiles = Vec::with_capacity(member_profile_uids.len());
        for member_profile_uid in member_profile_uids {
            let Some(index) = all_profiles
                .iter()
                .position(|m| &m.uid == member_profile_uid)
            else {
                return Err(anyhow!(
                    "Member Profile UID: {member_profile_uid} could not be found!"
                ));
            };
            member_profiles.push(all_profiles.swap_remove(index));
        }
        Ok(member_profiles)
    }

    async fn get_profiles_affected_by(
        &self,
        changed_profile_uid: &UID,
        profile_type: ProfileType,
    ) -> Vec<Profile> {
        self.config
            .get_profiles()
            .await
            .unwrap_or_else(|_| Vec::new())
            .into_iter()
            .filter(|profile| {
                profile.p_type() == profile_type
                    && profile.member_profile_uids().contains(changed_profile_uid)
            })
            .collect::<Vec<_>>()
    }

    fn is_hw_curve_enabled(&self, device_uid: &UID, channel_name: &str) -> Result<bool> {
        let cc_settings = self.config.get_cc_settings_for_device(device_uid)?;
        let enabled = cc_settings.is_some_and(|device_settings| {
            device_settings
                .channel_settings
                .get(channel_name)
                .is_some_and(|channel_settings| {
                    channel_settings
                        .extension
                        .as_ref()
                        .is_some_and(|extension| match extension {
                            ChannelExtensions::AutoHWCurve {
                                auto_hw_curve_enabled: hw_curve_enabled,
                            }
                            | ChannelExtensions::AmdRdnaGpu {
                                hw_fan_curve_enabled: hw_curve_enabled,
                                ..
                            } => *hw_curve_enabled,
                        })
                })
        });
        Ok(enabled)
    }

    /// Resolves to the in-memory snapshot, else a `Completed`
    /// synthesized from the persisted calibration, else `NotStarted`.
    /// Never 404s.
    pub fn calibration_status(&self, key: &ChannelKey) -> CalibrationStatus {
        if let Some(in_memory) = self.calibration_statuses.borrow().get(key).cloned() {
            return in_memory;
        }
        if let Some(persisted) = self.calibration_store.get(key) {
            let completed_at = persisted.timestamp;
            return CalibrationStatus::Completed {
                device_uid: key.0.clone(),
                channel_name: key.1.clone(),
                completed_at,
                calibration: persisted.into(),
            };
        }
        CalibrationStatus::not_started(key.0.clone(), key.1.clone())
    }

    fn store_calibration_status(&self, key: ChannelKey, status: CalibrationStatus) {
        self.calibration_statuses.borrow_mut().insert(key, status);
    }

    /// Wire the notification broadcaster. Called by `main.rs` after the
    /// notification system is constructed (the engine is built earlier,
    /// during repo initialization).
    pub fn set_notification_handle(&self, handle: NotificationHandle) {
        self.notification_handle.borrow_mut().replace(handle);
    }

    /// Wire the calibration preflight alert gate. Called by `main.rs` after
    /// the alert controller is constructed (the engine is built earlier).
    pub fn set_alert_gate(&self, gate: Rc<dyn CalibrationAlertGate>) {
        self.alert_gate.borrow_mut().replace(gate);
    }

    /// The name of an alert already Active on the channel, if any. A sweep
    /// must not run on a fan whose alert fired before the sweep began: the
    /// alert was not caused by calibration, so the fan itself is suspect.
    /// No-op (None) if no gate is wired (tests, early startup).
    pub fn active_alert_blocking(&self, key: &ChannelKey) -> Option<String> {
        self.alert_gate
            .borrow()
            .as_ref()
            .and_then(|gate| gate.active_alert_for_channel(&key.0, &key.1))
    }

    /// No-op if no handle is wired (tests, early startup).
    fn notify_calibration(&self, title: &str, body: &str, icon: NotificationIcon, urgency: u8) {
        let Some(handle) = self.notification_handle.borrow().clone() else {
            return;
        };
        notifier::notify_all_sessions(title, body, icon, false, Some(urgency), Some(&handle));
    }

    pub fn calibration_store_get(&self, key: &ChannelKey) -> Option<Calibration> {
        self.calibration_store.get(key)
    }

    /// Batch endpoint so the UI can render per-channel "calibrated"
    /// cues without one request per channel.
    pub fn calibration_store_all(&self) -> Vec<CalibrationEntry> {
        let pairs = self.calibration_store.all();
        let mut entries = Vec::with_capacity(pairs.len());
        for ((device_uid, channel_name), calibration) in pairs {
            entries.push(CalibrationEntry {
                device_uid,
                channel_name,
                calibration,
            });
        }
        entries
    }

    /// Replace the override fields on the stored calibration. Returns
    /// `None` when the channel has no calibration (handler maps to
    /// 404). Dispatch picks up the new values on its next call since
    /// the kick helpers are pure functions of the calibration.
    pub async fn set_calibration_overrides(
        &self,
        key: &ChannelKey,
        kick_boost_override: Option<bool>,
        kick_duration_override_ms: Option<u32>,
        walk_after_kick_override: Option<bool>,
    ) -> Result<Option<Calibration>> {
        let Some(mut cal) = self.calibration_store.get(key) else {
            return Ok(None);
        };
        cal.kick_boost_override = kick_boost_override;
        cal.kick_duration_override_ms = kick_duration_override_ms;
        cal.walk_after_kick_override = walk_after_kick_override;
        self.calibration_store
            .insert_unsaved(key.clone(), cal.clone());
        self.calibration_store.save_to_disk().await?;
        // Refresh the cached status snapshot so the next status poll
        // sees the new resolved kick-boost decision. Only `Completed`
        // entries carry a calibration; other phases are left alone.
        let mut statuses = self.calibration_statuses.borrow_mut();
        if matches!(statuses.get(key), Some(CalibrationStatus::Completed { .. })) {
            statuses.insert(
                key.clone(),
                CalibrationStatus::from_completion(key.0.clone(), key.1.clone(), cal.clone()),
            );
        }
        drop(statuses);
        info!(
            "Calibration overrides set for {} (boost={:?} duration_ms={:?} walk={:?})",
            self.log_device_channel(&key.0, &key.1),
            cal.kick_boost_override,
            cal.kick_duration_override_ms,
            cal.walk_after_kick_override
        );
        Ok(Some(cal))
    }

    /// Remove the calibration and persist. `Ok(true)` if an entry
    /// existed. Also drops the in-memory status and `FanStateMap`
    /// entry so the popover stops rendering the cached `Completed`
    /// view and any in-flight `complete_kick` is defused. For
    /// `was_rpm_only` channels, also clears `status_history` duties
    /// so the chart no longer shows calibration-derived values.
    pub async fn delete_calibration(&self, key: &ChannelKey) -> Result<bool> {
        let existed = self.calibration_store.has(key);
        if existed {
            let was_rpm_only = self
                .calibration_store
                .get(key)
                .is_some_and(|cal| cal.was_rpm_only);
            if was_rpm_only {
                self.clear_history_duties_for_channel(key);
            }
            self.calibration_store.remove(key).await?;
        }
        self.calibration_statuses.borrow_mut().remove(key);
        self.fan_state_map.forget(key);
        info!(
            "Calibration cleared for {} (had_data={existed})",
            self.log_device_channel(&key.0, &key.1)
        );
        // Re-dispatch the saved setting so the fan picks up the
        // uncalibrated duty without waiting for the next user action.
        // Errors are non-fatal; the periodic loop retries.
        if let Ok(setting) = self.config.get_device_channel_settings(&key.0, &key.1) {
            let _ = self.set_config_setting(&key.0, &setting).await;
        }
        Ok(existed)
    }

    /// Fill `status_history` entries whose `duty` is `None` with
    /// `rpm_to_true_duty(rpm)` from the just-completed calibration.
    /// Returns `true` if any entry was filled; that result drives
    /// `Calibration::was_rpm_only`. Stepped calibrations short-circuit
    /// since the mapping is a no-op for them.
    pub fn backfill_history_duties_from_calibration(
        &self,
        key: &ChannelKey,
        calibration: &Calibration,
    ) -> bool {
        debug_assert!(key.0.is_empty().not(), "device_uid must be non-empty");
        debug_assert!(key.1.is_empty().not(), "channel_name must be non-empty");
        if calibration.curve_kind == calibration::CurveKind::Stepped {
            return false;
        }
        let Some(device_lock) = self.all_devices.get(&key.0) else {
            return false;
        };
        device_lock
            .borrow_mut()
            .backfill_channel_duty(&key.1, |rpm| {
                calibration.rpm_to_true_duty(rpm).map(f64::from)
            })
    }

    /// Used on delete for `was_rpm_only` channels so the chart no
    /// longer shows calibration-derived duties after reload.
    pub fn clear_history_duties_for_channel(&self, key: &ChannelKey) {
        debug_assert!(key.0.is_empty().not(), "device_uid must be non-empty");
        debug_assert!(key.1.is_empty().not(), "channel_name must be non-empty");
        let Some(device_lock) = self.all_devices.get(&key.0) else {
            return;
        };
        device_lock.borrow_mut().clear_channel_duty(&key.1);
    }

    /// Drive a per-channel calibration diagnosis end-to-end. Registers
    /// in the `DiagnosisRegistry` so the cancel endpoint can interrupt,
    /// runs `calibration::run_diagnosis` with `self` as the host, and
    /// flushes the store on success. A disk-write failure becomes
    /// `PersistFailed`; the in-memory calibration stays usable. Returns
    /// `WriteFailed` if a diagnosis is already in flight on the channel.
    pub async fn start_calibration_diagnosis(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
    ) -> std::result::Result<Calibration, DiagnosisFailure> {
        let key: ChannelKey = (device_uid.clone(), channel_name.clone());
        if self.diagnosis_registry.is_in_flight(&key) {
            return Err(DiagnosisFailure::WriteFailed(format!(
                "calibration already in progress for {}",
                self.log_device_channel(&device_uid, &channel_name)
            )));
        }
        if let Some(alert_name) = self.active_alert_blocking(&key) {
            return Err(DiagnosisFailure::BlockedByAlert { alert_name });
        }
        let cancellation = self.diagnosis_registry.register(key.clone());
        let settings = DiagnosisSettings::default();
        info!(
            "Calibration started for {}",
            self.log_device_channel(&key.0, &key.1)
        );
        let mut outcome = calibration::run_diagnosis(
            &self.fan_state_map,
            &self.calibration_store,
            self,
            &settings,
            key.0.clone(),
            key.1.clone(),
            cancellation,
        )
        .await;
        self.diagnosis_registry.clear(&key);
        // Backfill before save_to_disk so was_rpm_only is captured in
        // a single write.
        let backfill_filled_any = match &outcome {
            Ok(calibration) => self.backfill_history_duties_from_calibration(&key, calibration),
            Err(_) => false,
        };
        if backfill_filled_any {
            if let Ok(calibration) = &mut outcome {
                calibration.was_rpm_only = true;
                // Re-seat the in-memory store entry with the flag set; the
                // diagnoser's insert_unsaved put a was_rpm_only=false copy
                // there before the backfill ran.
                self.calibration_store
                    .insert_unsaved(key.clone(), calibration.clone());
            }
        }
        if outcome.is_ok() {
            if let Err(err) = self.calibration_store.save_to_disk().await {
                outcome = Err(DiagnosisFailure::PersistFailed(err.to_string()));
            }
        }
        let status = self.log_calibration_outcome(&key, &outcome);
        self.broadcast_calibration_outcome(&key, &outcome);
        self.store_calibration_status(key, status);
        outcome
    }

    /// Logs a terminal diagnosis outcome and renders it as the status event.
    fn log_calibration_outcome(
        &self,
        key: &ChannelKey,
        outcome: &std::result::Result<Calibration, DiagnosisFailure>,
    ) -> CalibrationStatus {
        let (device_uid, channel_name) = (key.0.clone(), key.1.clone());
        match outcome {
            Ok(calibration) => {
                let warning_detail = if calibration.warnings.is_empty() {
                    String::new()
                } else {
                    format!(
                        ": {}",
                        calibration
                            .warnings
                            .iter()
                            .map(describe_warning)
                            .collect::<Vec<_>>()
                            .join("; ")
                    )
                };
                info!(
                    "Calibration completed for {} (curve_kind={:?}, rpm_max={}, warnings={}{})",
                    self.log_device_channel(&key.0, &key.1),
                    calibration.curve_kind,
                    calibration.rpm_max,
                    calibration.warnings.len(),
                    warning_detail
                );
                CalibrationStatus::from_completion(device_uid, channel_name, calibration.clone())
            }
            Err(DiagnosisFailure::Cancelled) => {
                info!(
                    "Calibration cancelled for {}",
                    self.log_device_channel(&key.0, &key.1)
                );
                CalibrationStatus::from_failure(
                    device_uid,
                    channel_name,
                    &DiagnosisFailure::Cancelled,
                )
            }
            Err(failure) => {
                info!(
                    "Calibration failed for {}: {}",
                    self.log_device_channel(&key.0, &key.1),
                    describe_failure(failure)
                );
                CalibrationStatus::from_failure(device_uid, channel_name, failure)
            }
        }
    }

    /// Send a desktop notification describing the terminal outcome of a
    /// calibration sweep. Cancellations are suppressed (user-initiated;
    /// they already know).
    fn broadcast_calibration_outcome(
        &self,
        key: &ChannelKey,
        outcome: &std::result::Result<Calibration, DiagnosisFailure>,
    ) {
        let channel_name = self.overrides.log_channel_name(&key.0, &key.1);
        match outcome {
            Ok(calibration) if calibration.warnings.is_empty().not() => {
                let summary: String = calibration
                    .warnings
                    .iter()
                    .map(describe_warning)
                    .collect::<Vec<_>>()
                    .join("; ");
                self.notify_calibration(
                    "Calibration completed with warnings",
                    &format!(
                        "Channel {channel_name}: {summary}. Open the channel popover for details."
                    ),
                    NotificationIcon::Error,
                    1,
                );
            }
            Ok(calibration) => match calibration.curve_kind {
                calibration::CurveKind::Smooth => self.notify_calibration(
                    "Calibration complete",
                    &format!(
                        "Channel {channel_name} is calibrated. Manual duties and fan curves on \
                         this channel now control RPM-normalized true-duty. Open the channel \
                         popover to review or re-calibrate."
                    ),
                    NotificationIcon::Info,
                    1,
                ),
                calibration::CurveKind::Stepped => self.notify_calibration(
                    "Calibration complete (step curve)",
                    &format!(
                        "Channel {channel_name} produces a step-curve response. Mapping is \
                         disabled; duties pass through unchanged."
                    ),
                    NotificationIcon::Info,
                    1,
                ),
            },
            Err(DiagnosisFailure::Cancelled) => {}
            Err(failure) => self.notify_calibration(
                "Calibration failed",
                &format!("Channel {channel_name}: {}", describe_failure(failure)),
                NotificationIcon::Error,
                1,
            ),
        }
    }

    /// `true` if a diagnosis was cancelled, `false` if none was
    /// running.
    pub fn cancel_calibration_diagnosis(&self, key: &ChannelKey) -> bool {
        self.diagnosis_registry.cancel(key)
    }

    /// Used as a REST guard on manual/profile setters and by the UI
    /// to render the in-progress state.
    pub fn is_calibration_in_progress(&self, key: &ChannelKey) -> bool {
        self.diagnosis_registry.is_in_flight(key)
    }

    /// Whether the device is detected and has the channel, so a request naming it can act.
    pub fn has_channel(&self, key: &ChannelKey) -> bool {
        crate::modes::channel_is_available(&self.all_devices, &key.0, &key.1)
    }

    /// Shared handle for calibration-aware callers (alert suppression).
    pub fn diagnosis_registry(&self) -> Rc<DiagnosisRegistry> {
        Rc::clone(&self.diagnosis_registry)
    }

    /// Validate and install a calibration batch without running it; the
    /// actor spawns `drive_calibration_batch` next. Maps the state
    /// machine's typed rejection onto a daemon error for the boundary.
    pub fn begin_calibration_batch(
        &self,
        channels: Vec<ChannelKey>,
        concurrency: usize,
    ) -> Result<()> {
        if let Some(missing) = channels.iter().find(|key| self.has_channel(key).not()) {
            return Err(CCError::NotFound {
                msg: format!("No channel {} on device {}", missing.1, missing.0),
            }
            .into());
        }
        let blocked: Vec<String> = channels
            .iter()
            .filter_map(|key| {
                self.active_alert_blocking(key).map(|alert_name| {
                    format!(
                        "{} (alert '{alert_name}')",
                        self.log_device_channel(&key.0, &key.1)
                    )
                })
            })
            .collect();
        if blocked.is_empty().not() {
            return Err(anyhow!(
                "cannot calibrate, alerts are active on: {}",
                blocked.join(", ")
            ));
        }
        self.calibration_batch
            .try_begin(channels, concurrency)
            .map(|_token| ())
            .map_err(|err| match err {
                BatchBeginError::Empty => CCError::UserError {
                    msg: "calibration batch has no channels".to_string(),
                }
                .into(),
                BatchBeginError::TooManyChannels { requested, max } => CCError::UserError {
                    msg: format!("calibration batch has {requested} channels, max is {max}"),
                }
                .into(),
                BatchBeginError::AlreadyActive => {
                    anyhow!("a calibration batch is already in progress")
                }
            })
    }

    /// Calibrate every channel in the active batch, `concurrency` at a
    /// time: process the queue in groups, awaiting each group before the
    /// next. Spawned by the actor so the daemon owns the queue (a UI
    /// reload never strands the remaining fans). A borrow is never held
    /// across `await`.
    pub async fn drive_calibration_batch(&self) {
        let Some(keys) = self.calibration_batch.entry_keys() else {
            return;
        };
        let concurrency = self.calibration_batch.concurrency().max(1);
        let mut index = 0;
        while index < keys.len() {
            if self.calibration_batch.is_cancelled() {
                self.calibration_batch.mark_remaining_cancelled(index);
                break;
            }
            let end = (index + concurrency).min(keys.len());
            self.drive_calibration_group(&keys[index..end], index).await;
            index = end;
        }
        self.calibration_batch.set_inactive();
    }

    /// Run one group of channels concurrently, recording each entry's
    /// terminal phase as its sweep finishes. The `moro_local` scope lets
    /// the spawned sweeps borrow `&self` without a `'static` bound and
    /// joins them all before returning.
    async fn drive_calibration_group(&self, keys: &[ChannelKey], base_index: usize) {
        moro_local::async_scope!(|scope| {
            for (offset, key) in keys.iter().enumerate() {
                let index = base_index + offset;
                let device_uid = key.0.clone();
                let channel_name = key.1.clone();
                self.calibration_batch.mark_running(index);
                scope.spawn(async move {
                    let outcome = self
                        .start_calibration_diagnosis(device_uid, channel_name)
                        .await;
                    let (phase, message) = batch_phase_for_outcome(&outcome);
                    self.calibration_batch.mark_terminal(index, phase, message);
                });
            }
        })
        .await;
    }

    /// Cancel the active batch: trip its queue and interrupt every
    /// in-flight sweep (a concurrent group can have several). `false`
    /// when no batch is active.
    pub fn cancel_calibration_batch(&self) -> bool {
        if self.calibration_batch.is_active().not() {
            return false;
        }
        for running_key in self.calibration_batch.cancel() {
            self.cancel_calibration_diagnosis(&running_key);
        }
        true
    }

    /// Assemble the batch status view: the driver's phase per channel plus
    /// live percent/stage for the running one. `None` when no batch has
    /// run this session.
    pub fn calibration_batch_status(&self) -> Option<CalibrationBatchStatus> {
        let snapshot = self.calibration_batch.snapshot()?;
        let entries = snapshot
            .entries
            .iter()
            .map(|entry| self.batch_entry_view(entry))
            .collect();
        Some(CalibrationBatchStatus {
            active: snapshot.active,
            started_at: snapshot.started_at,
            entries,
        })
    }

    fn batch_entry_view(&self, entry: &BatchEntry) -> CalibrationBatchEntry {
        let (percent, stage) = self.batch_entry_progress(entry);
        CalibrationBatchEntry {
            device_uid: entry.device_uid.clone(),
            channel_name: entry.channel_name.clone(),
            phase: entry.phase.as_str().to_string(),
            percent,
            stage,
            message: entry.message.clone(),
        }
    }

    /// Live percent/stage for a `Running` entry, lifted from its
    /// per-channel status. `(None, None)` for any other phase.
    fn batch_entry_progress(&self, entry: &BatchEntry) -> (Option<u8>, Option<String>) {
        if entry.phase != BatchEntryPhase::Running {
            return (None, None);
        }
        let key = (entry.device_uid.clone(), entry.channel_name.clone());
        match self.calibration_status(&key) {
            CalibrationStatus::InProgress { percent, stage, .. } => (Some(percent), Some(stage)),
            _ => (None, None),
        }
    }
}

/// Logs a failed config save: at DEBUG when refused because the file changed on
/// disk, which the user did on purpose, else at WARN.
fn log_save_failure(not_saved: &str, failed: &str, err: &anyhow::Error) {
    if is_changed_on_disk(err) {
        debug!("{not_saved}: {err}");
    } else {
        warn!("{failed}: {err}");
    }
}

/// Classify a diagnosis outcome into a batch entry phase, preserving the
/// failure detail for the UI. Cancellation is distinct from failure so
/// the user sees "skipped" rather than an error.
fn batch_phase_for_outcome(
    outcome: &std::result::Result<Calibration, DiagnosisFailure>,
) -> (BatchEntryPhase, Option<String>) {
    match outcome {
        Ok(_) => (BatchEntryPhase::Done, None),
        Err(DiagnosisFailure::Cancelled) => (BatchEntryPhase::Cancelled, None),
        Err(failure) => (BatchEntryPhase::Failed, Some(describe_failure(failure))),
    }
}

/// Render a `CalibrationWarning` into a short, user-facing sentence.
/// Used by the SSE notification body so the desktop alert tells the
/// user what was off about their fan. The popover renders its own
/// localized version of the same information.
fn describe_warning(warning: &calibration::CalibrationWarning) -> String {
    match warning {
        calibration::CalibrationWarning::NoTachometer => {
            "no RPM detected (sensor or wiring may be disconnected)".to_string()
        }
        calibration::CalibrationWarning::NotControllable => {
            "fan does not respond to duty changes (likely BIOS-controlled)".to_string()
        }
        calibration::CalibrationWarning::LimitedRange { rpm_span, .. } => {
            format!("limited RPM range ({rpm_span} RPM); mapping resolution is coarse")
        }
        calibration::CalibrationWarning::Oscillating {
            lower_duty,
            upper_duty,
        } => {
            format!(
                "fan oscillates between {lower_duty}% and {upper_duty}% duty (firmware-controlled \
                 kick-in); mapping disabled at low duty"
            )
        }
        calibration::CalibrationWarning::ImplausibleCurve => {
            "measured curve is flat, inverted, or its floor leaves no usable duty range (RPM \
             readings look unreliable); mapping disabled, please re-calibrate"
                .to_string()
        }
    }
}

/// Render a `DiagnosisFailure` into a short, user-facing reason.
/// Used by the notification body, so kept compact (no nested types).
fn describe_failure(failure: &DiagnosisFailure) -> String {
    match failure {
        DiagnosisFailure::PreflightTempTooHigh {
            observed,
            limit,
            sensor,
            others_over_limit,
        } => format!(
            "pre-flight blocked ({sensor} at {observed:.1} C >= {limit:.1} C limit){}. {}",
            others_over_limit_note(*others_over_limit),
            CALIBRATION_TEMP_HINT,
        ),
        DiagnosisFailure::TempAbortedAt {
            observed,
            limit,
            sensor,
            others_over_limit,
        } => format!(
            "aborted: {sensor} reached {observed:.1} C (limit {limit:.1} C){}. {}",
            others_over_limit_note(*others_over_limit),
            CALIBRATION_TEMP_HINT,
        ),
        DiagnosisFailure::Cancelled => "cancelled".to_string(),
        DiagnosisFailure::BlockedByAlert { alert_name } => {
            format!("alert '{alert_name}' is active on this channel")
        }
        DiagnosisFailure::WriteFailed(msg) => format!("write failed: {msg}"),
        DiagnosisFailure::RestoreFailed(msg) => format!("restore failed: {msg}"),
        DiagnosisFailure::PersistFailed(msg) => format!("could not save calibration: {msg}"),
    }
}

/// Build the per-device-type writer cache from an existing repos map.
/// One `Rc<RepoWriter>` per device type, reused for every write.
fn build_duty_writers_by_type(repos_by_type: &ReposByType) -> DutyWritersByType {
    let mut writers = HashMap::with_capacity(repos_by_type.len());
    for (device_type, repo) in repos_by_type {
        writers.insert(*device_type, RepoWriter::rc(Rc::clone(repo)));
    }
    writers
}

#[async_trait::async_trait(?Send)]
impl DiagnosisHost for Engine {
    async fn current_rpm(&self, device_uid: &UID, channel_name: &str) -> Option<RPM> {
        let device_lock = self.all_devices.get(device_uid)?;
        let device = device_lock.borrow();
        device.latest_channel(channel_name)?.rpm
    }

    async fn latest_status_timestamp_ms(&self, device_uid: &UID) -> Option<i64> {
        let device_lock = self.all_devices.get(device_uid)?;
        let device = device_lock.borrow();
        Some(device.latest_timestamp()?.timestamp_millis())
    }

    fn step_settle_cap_ms(&self, _device_uid: &UID) -> u32 {
        // Matches hwmon's worst case: device_write_permit_timeout
        // (poll_rate * MISSING_STATUS_THRESHOLD = poll_rate * 8) plus
        // device_read_permit_timeout (also poll_rate * 8). For other
        // device types this is overgenerous but harmless; the
        // stability window will return earlier on a healthy fan. Falls
        // back to 16 s on a config read failure.
        const TIMEOUT_FACTOR: f64 = 16.0;
        const FALLBACK_MS: u32 = 16_000;
        let Ok(settings) = self.config.get_settings() else {
            return FALLBACK_MS;
        };
        let cap_ms = settings.poll_rate * TIMEOUT_FACTOR * 1000.0;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let cap_ms_u32 = cap_ms.max(0.0).min(f64::from(u32::MAX)) as u32;
        cap_ms_u32
    }

    fn poll_period_ms(&self, _device_uid: &UID) -> u32 {
        // Falls back to 1 s (the default poll rate) on config read failure.
        const FALLBACK_MS: u32 = 1000;
        let Ok(settings) = self.config.get_settings() else {
            return FALLBACK_MS;
        };
        let period_ms = settings.poll_rate * 1000.0;
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let period_u32 = period_ms.max(1.0).min(f64::from(u32::MAX)) as u32;
        period_u32
    }

    async fn enter_manual_control(&self, device_uid: &UID, channel_name: &str) -> Result<()> {
        let device_type = self
            .all_devices
            .get(device_uid)
            .ok_or_else(|| anyhow!("device not found: {device_uid}"))?
            .borrow()
            .d_type;
        let repo = self
            .repos
            .get(&device_type)
            .ok_or_else(|| anyhow!("no repository for device type {device_type:?}"))?;
        repo.apply_setting_manual_control(device_uid, channel_name)
            .await
    }

    async fn write_raw_duty(&self, device_uid: &UID, channel_name: &str, duty: Duty) -> Result<()> {
        let device_type = self
            .all_devices
            .get(device_uid)
            .ok_or_else(|| anyhow!("device not found: {device_uid}"))?
            .borrow()
            .d_type;
        let repo = self
            .repos
            .get(&device_type)
            .ok_or_else(|| anyhow!("no repository for device type {device_type:?}"))?;
        repo.apply_setting_speed_fixed(device_uid, channel_name, duty)
            .await
    }

    fn duty_floor(&self, device_uid: &UID, channel_name: &str) -> Duty {
        let Some(device_lock) = self.all_devices.get(device_uid) else {
            return 0;
        };
        let (device_type, info_floor) = {
            let device = device_lock.borrow();
            // The raw `min_duty`, not the calibration-widened effective
            // one: a Smooth calibration reports 0 there by design.
            let info_floor = device
                .info
                .channels
                .get(channel_name)
                .and_then(ChannelInfo::speed_options)
                .map_or(0, |options| options.min_duty);
            (device.d_type, info_floor)
        };
        let repo_floor = self
            .repos
            .get(&device_type)
            .map_or(0, |repo| repo.duty_floor(device_uid, channel_name));
        info_floor.max(repo_floor).min(100)
    }

    async fn hottest_temp(&self, limit_celsius: f64) -> HottestTemp {
        let mut hottest = HottestTemp {
            celsius: 0.0,
            sensor: String::new(),
            over_limit_count: 0,
        };
        for (device_uid, device_lock) in self.all_devices.iter() {
            let device = device_lock.borrow();
            for (name, temp) in device.latest_temps() {
                if temp >= limit_celsius {
                    hottest.over_limit_count += 1;
                }
                if temp > hottest.celsius {
                    hottest.celsius = temp;
                    // Resolve only on a new max: the sensor label is the
                    // one whose reading blocked the sweep, so the user
                    // sees which device to cool. `log_device_channel`
                    // re-borrows this device's RefCell immutably, which
                    // coexists with the `device` borrow held here.
                    hottest.sensor = self.log_device_channel(device_uid, name);
                }
            }
        }
        hottest
    }

    fn snapshot_setting(&self, device_uid: &UID, channel_name: &str) -> SettingsSnapshot {
        let kind = match self
            .config
            .get_device_channel_settings(device_uid, channel_name)
        {
            Ok(setting) => match setting.kind {
                SettingKind::Profile { profile_uid } => SnapshotKind::Profile(profile_uid),
                SettingKind::SpeedFixed { speed_fixed } => SnapshotKind::Manual(speed_fixed),
                SettingKind::Lighting { .. }
                | SettingKind::Lcd { .. }
                | SettingKind::Reset { .. } => SnapshotKind::None,
            },
            Err(_) => SnapshotKind::None,
        };
        SettingsSnapshot {
            device_uid: device_uid.clone(),
            channel_name: channel_name.to_string(),
            kind,
        }
    }

    async fn restore_setting(&self, snapshot: &SettingsSnapshot) -> Result<()> {
        match &snapshot.kind {
            SnapshotKind::None => {
                self.set_reset(&snapshot.device_uid, &snapshot.channel_name)
                    .await
            }
            SnapshotKind::Manual(duty) => {
                self.set_fixed_speed(&snapshot.device_uid, &snapshot.channel_name, *duty)
                    .await
            }
            SnapshotKind::Profile(profile_uid) => {
                self.set_profile(&snapshot.device_uid, &snapshot.channel_name, profile_uid)
                    .await
            }
        }
    }

    async fn sleep_millis(&self, millis: u32) {
        rt::sleep(StdDuration::from_millis(u64::from(millis))).await;
    }

    fn emit_progress(&self, progress: DiagnosisProgress) {
        debug!(
            "Calibration progress for {}:{} phase={:?} percent={}% device_duty={:?} rpm={:?}",
            progress.device_uid,
            progress.channel_name,
            progress.phase,
            progress.percent,
            progress.current_duty,
            progress.current_rpm
        );
        let key: ChannelKey = (progress.device_uid.clone(), progress.channel_name.clone());
        let status = CalibrationStatus::from_progress(progress);
        self.store_calibration_status(key, status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Device, DeviceInfo};
    use crate::setting::{LcdModeKind, LcdSettings, Setting, SettingKind};
    use std::cell::RefCell;

    fn device_with_thinkpad_info(name: &str, thinkpad_fan_control: Option<bool>) -> Device {
        Device::new(
            name.to_string(),
            DeviceType::Hwmon,
            0,
            None,
            DeviceInfo {
                thinkpad_fan_control,
                ..Default::default()
            },
            Some(name.to_string()),
            1.0,
        )
    }

    // Only ThinkPad devices get their cached fan control state updated.
    #[test]
    fn thinkpad_fan_control_info_updated() {
        let thinkpad = device_with_thinkpad_info("thinkpad", Some(false));
        let other = device_with_thinkpad_info("other", None);
        let all_devices: AllDevices = Rc::new(HashMap::from([
            (thinkpad.uid.clone(), Rc::new(RefCell::new(thinkpad))),
            (other.uid.clone(), Rc::new(RefCell::new(other))),
        ]));

        Engine::set_thinkpad_fan_control_info(&all_devices, true);
        for device in all_devices.values() {
            let device = device.borrow();
            if device.name == "thinkpad" {
                assert_eq!(device.info.thinkpad_fan_control, Some(true));
            } else {
                assert_eq!(device.info.thinkpad_fan_control, None);
            }
        }

        Engine::set_thinkpad_fan_control_info(&all_devices, false);
        for device in all_devices.values() {
            let device = device.borrow();
            if device.name == "thinkpad" {
                assert_eq!(device.info.thinkpad_fan_control, Some(false));
            } else {
                assert_eq!(device.info.thinkpad_fan_control, None);
            }
        }
    }

    fn lcd_settings_with_image(image_path: Option<String>) -> LcdSettings {
        LcdSettings {
            brightness: None,
            orientation: None,
            colors: Vec::new(),
            mode: LcdModeKind::Image {
                image_file_processed: image_path,
            },
        }
    }

    // Returns false when the setting is not an LCD variant.
    #[test]
    fn externally_applied_no_lcd() {
        let setting = Setting {
            channel_name: "fan1".to_string(),
            kind: SettingKind::SpeedFixed { speed_fixed: 50 },
        };
        assert!(!Engine::current_setting_is_externally_applied(&setting));
    }

    // Returns false when LCD settings exist but no image path is set.
    #[test]
    fn externally_applied_lcd_no_image_path() {
        let setting = Setting {
            channel_name: "lcd1".to_string(),
            kind: SettingKind::Lcd {
                lcd: lcd_settings_with_image(None),
            },
        };
        assert!(!Engine::current_setting_is_externally_applied(&setting));
    }

    // Returns false when the image path starts with config_dir
    // (i.e. the image was saved internally by the daemon).
    #[test]
    fn externally_applied_internal_image_path() {
        let internal_path = paths::config_dir()
            .join("lcd_image.png")
            .to_string_lossy()
            .into_owned();
        let setting = Setting {
            channel_name: "lcd1".to_string(),
            kind: SettingKind::Lcd {
                lcd: lcd_settings_with_image(Some(internal_path)),
            },
        };
        assert!(!Engine::current_setting_is_externally_applied(&setting));
    }

    // Returns true when the image path does NOT start with config_dir
    // (i.e. the image was set by an external service).
    #[test]
    fn externally_applied_external_image_path() {
        let external_path = "/tmp/external_lcd_image.png".to_string();
        let setting = Setting {
            channel_name: "lcd1".to_string(),
            kind: SettingKind::Lcd {
                lcd: lcd_settings_with_image(Some(external_path)),
            },
        };
        assert!(Engine::current_setting_is_externally_applied(&setting));
    }

    #[test]
    fn describe_failure_temp_gates_name_the_offending_sensor() {
        // Goal: the desktop notification body (built from
        // describe_failure) names the hot sensor for both temp gates,
        // reports how many other sensors are over the limit, and appends
        // the disable/cool hint, so the user sees which reading to
        // address rather than a bare number.
        let preflight = describe_failure(&DiagnosisFailure::PreflightTempTooHigh {
            observed: 86.0,
            limit: 75.0,
            sensor: "CPU | Tctl".to_string(),
            others_over_limit: 2,
        });
        assert!(preflight.contains("CPU | Tctl"), "body: {preflight}");
        assert!(preflight.contains("86.0"), "body: {preflight}");
        assert!(
            preflight.contains("2 other sensors are also over the limit"),
            "body: {preflight}"
        );
        assert!(
            preflight.contains(CALIBRATION_TEMP_HINT),
            "body: {preflight}"
        );

        // A lone hot sensor gets no "other sensors" clause.
        let abort = describe_failure(&DiagnosisFailure::TempAbortedAt {
            observed: 90.0,
            limit: 85.0,
            sensor: "GPU | edge".to_string(),
            others_over_limit: 0,
        });
        assert!(abort.contains("GPU | edge"), "body: {abort}");
        assert!(abort.contains("90.0"), "body: {abort}");
        assert!(abort.contains("other sensor").not(), "body: {abort}");
        assert!(abort.contains(CALIBRATION_TEMP_HINT), "body: {abort}");
    }
}

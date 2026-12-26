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
    ChannelRef, ChannelSnapshot, DiagnosisFailure, DiagnosisHost, DiagnosisProgress,
    DiagnosisRegistry, DiagnosisSettings, FanStateMap, HottestTemp, RepoWriter,
    CALIBRATION_TEMP_HINT,
};
use crate::config::Config;
use crate::config_health::is_changed_on_disk;
use crate::device::{
    ChannelAttribute, ChannelExtensionNames, ChannelInfo, ChannelName, DeviceType, DeviceUID, Duty,
    FanControlToggle, SpeedOptions, MAX_CHANNEL_ATTRIBUTES, RPM, UID,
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
use crate::repositories::repository::{
    DeviceLock, FanControlToggleChange, Repository, VoidedWrite,
};
use crate::rt;
use crate::setting::{
    ChannelExtensions, LcdModeKind, LcdModeName, LcdSettings, LightingSettings, Profile,
    ProfileType, ProfileUID, Setting, SettingKind, TempSource, DEFAULT_FUNCTION_UID,
};
use crate::{cc_fs, AllDevices, Repos};
use anyhow::{anyhow, Context, Result};
use log::{debug, error, info, log, trace, warn, Level};
use mime::Mime;
use moro_local::Scope;
use std::time::Instant;
use tokio::sync::{Mutex, MutexGuard};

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
    /// Wired by `main.rs` after the notification system is created. None in
    /// tests; the broadcast is then a no-op.
    notification_handle: RefCell<Option<NotificationHandle>>,
    alert_gate: RefCell<Option<Rc<dyn CalibrationAlertGate>>>,
    overrides: Rc<OverridesController>,
    /// One per device. See `lock_settings`.
    settings_locks: HashMap<DeviceUID, Mutex<()>>,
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
        let repos_by_type: ReposByType = repos
            .iter()
            .map(|repo| (repo.device_type(), Rc::clone(repo)))
            .collect();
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
        let settings_locks = settings_locks_for(&all_devices);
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
            settings_locks,
        }
    }

    /// Whoever changes or re-applies a device's settings holds this from reading the saved ones
    /// until the config has the new ones, so the saved setting is always the one that drives the
    /// channel. `None` for a device that is not connected, which has nothing to drive.
    ///
    /// Two LCD writes do without: the frames of an external tool, which are never saved, and the
    /// image shown at shutdown, which must not wait for a change in progress.
    ///
    /// The `set_*` methods run under it and never take it, a tick never waits for it, and no
    /// holder may wait for a second one.
    #[must_use]
    pub async fn lock_settings(&self, device_uid: &DeviceUID) -> Option<MutexGuard<'_, ()>> {
        let settings_lock = self.settings_locks.get(device_uid)?;
        Some(settings_lock.lock().await)
    }

    /// Log form of a device and channel pair, resolved through the name chain:
    /// `Device (raw) | Channel (raw)`, plain raw parts when nothing overrides them.
    pub fn log_device_channel(&self, device_uid: &DeviceUID, channel_name: &str) -> String {
        self.overrides.log_device_channel(device_uid, channel_name)
    }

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
                let device_type = device_lock.borrow().d_type;
                let writer = self
                    .duty_writers_by_type
                    .get(&device_type)
                    .with_context(|| {
                        format!("No calibration writer for device type {device_type:?}")
                    })?;
                self.hand_over(device_uid, channel_name, async {
                    self.take_manual_control(repo, device_uid, channel_name)
                        .await?;
                    let written = calibration::dispatch(
                        &self.fan_state_map,
                        &self.calibration_store,
                        writer,
                        device_uid,
                        channel_name,
                        speed_fixed,
                    )
                    .await;
                    if let Err(refusal) = &written {
                        self.restore_firmware_control(device_uid, channel_name, None, refusal)
                            .await;
                    }
                    written
                })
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

    /// A calibration sweep owns the fan until its restore applies the setting saved by then. Taking
    /// the fan over meanwhile would void the sweep's write, and a reset would have the firmware
    /// drive the fan while it is measured.
    fn is_swept(&self, device_uid: &UID, channel_name: &str) -> bool {
        self.fan_state_map
            .is_under_diagnosis(&ChannelRef::new(device_uid, channel_name))
    }

    async fn take_manual_control(
        &self,
        repo: &Rc<dyn Repository>,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<()> {
        if self.is_swept(device_uid, channel_name) {
            return Ok(());
        }
        repo.apply_setting_manual_control(device_uid, channel_name)
            .await
            .map_err(CCError::external)?;
        // The takeover may have voided it, so the new setting's first duty must not wait on it.
        // After a failed one no new duty follows, so a kick that reached the fan must settle.
        self.fan_state_map
            .end_queued_kick(&ChannelRef::new(device_uid, channel_name));
        Ok(())
    }

    /// Pauses the channel's Profile for `writes`, and ends it only once the device accepted them.
    /// Ended by a refused change, it would leave the fan at its last duty, whatever its temps do.
    async fn hand_over<T>(
        &self,
        device_uid: &UID,
        channel_name: &str,
        writes: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let channel = DeviceChannelProfileSetting::key(device_uid, channel_name);
        self.graph_commander.pause(channel.clone());
        let written = writes.await;
        self.graph_commander.unpause(&channel);
        if written.is_ok() {
            self.overlay_commander
                .clear_channel_setting_all_commanders(device_uid, channel_name);
        } else {
            self.overlay_commander
                .rewrite_next_tick_all_commanders(&channel);
        }
        written
    }

    /// Refused writes may have ended the firmware's control of the fan already, and with no Profile
    /// scheduled nothing would drive it. The saved setting is the one from before the change, as
    /// `lock_settings` describes, unless that very setting was refused: then a retry is no help.
    async fn restore_firmware_control(
        &self,
        device_uid: &UID,
        channel_name: &str,
        refused_profile_uid: Option<&ProfileUID>,
        refusal: &anyhow::Error,
    ) {
        // A void write means that a newer change drives the fan.
        if refusal.is::<VoidedWrite>() {
            return;
        }
        let channel = DeviceChannelProfileSetting::key(device_uid, channel_name);
        if self
            .overlay_commander
            .is_scheduled_by_any_commander(&channel)
        {
            return;
        }
        let restored = match self.saved_fan_setting(device_uid, channel_name) {
            None => self.set_reset(device_uid, channel_name).await,
            Some(Setting {
                kind: SettingKind::Profile { profile_uid },
                ..
            }) if Some(&profile_uid) != refused_profile_uid => {
                self.restore_firmware_profile(device_uid, channel_name, &profile_uid)
                    .await
            }
            Some(_) => return,
        };
        if let Err(err) = restored {
            warn!(
                "{} may stay at its last speed, as the setting from before a refused change could \
                 not be restored. Apply the setting again. - {err}",
                self.log_device_channel(device_uid, channel_name)
            );
        }
    }

    /// Does nothing for a Profile that the firmware does not run.
    async fn restore_firmware_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profile_uid: &ProfileUID,
    ) -> Result<()> {
        let profiles = self.config.get_profiles().await?;
        let Some(profile) = profiles.iter().find(|p| &p.uid == profile_uid) else {
            return Ok(());
        };
        if profile.p_type() == ProfileType::Default {
            return self.set_reset(device_uid, channel_name).await;
        }
        let Some(temp_source) = self.hw_curve_source(device_uid, channel_name, profile)? else {
            return Ok(());
        };
        let (_, repo) = self.get_device_repo(device_uid)?;
        self.apply_hw_curve_profile(device_uid, channel_name, profile, temp_source, repo)
            .await
    }

    /// A refused edit of the running Profile is scheduled all the same: it is saved already, and
    /// the fan was taken over before.
    async fn drive_by_profile(
        &self,
        repo: &Rc<dyn Repository>,
        device_uid: &UID,
        channel_name: &str,
        profile: &Profile,
        schedule: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        // This could potentially take significant time for slow devices:
        let takeover = self.take_manual_control(repo, device_uid, channel_name);
        let taken = self.hand_over(device_uid, channel_name, takeover).await;
        if taken.is_err() {
            if self
                .runs_saved_profile(device_uid, channel_name, &profile.uid)
                .not()
            {
                return taken;
            }
            self.overlay_commander
                .clear_channel_setting_all_commanders(device_uid, channel_name);
        }
        schedule()?;
        taken
    }

    fn runs_saved_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profile_uid: &ProfileUID,
    ) -> bool {
        let is_saved = self
            .saved_fan_setting(device_uid, channel_name)
            .is_some_and(|saved| {
                matches!(saved.kind, SettingKind::Profile { profile_uid: uid } if &uid == profile_uid)
            });
        let channel = DeviceChannelProfileSetting::key(device_uid, channel_name);
        is_saved
            && self
                .overlay_commander
                .is_scheduled_by_any_commander(&channel)
    }

    /// Checked before the fan is taken, as an unusable Profile must not end the running one.
    fn verify_schedulable<'p>(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profiles: impl IntoIterator<Item = &'p Profile>,
    ) -> Result<()> {
        profiles
            .into_iter()
            .filter(|profile| profile.p_type() == ProfileType::Graph)
            .try_for_each(|graph| {
                self.graph_commander
                    .verify_schedulable(device_uid, channel_name, graph)
            })
    }

    /// The API lets a member be edited to a kind that its Mix cannot schedule.
    fn verify_mix_schedulable(
        &self,
        device_uid: &UID,
        channel_name: &str,
        mix: &Profile,
        members: &[Profile],
        sub_members: &HashMap<ProfileUID, Vec<Profile>>,
    ) -> Result<()> {
        let member_kinds = [ProfileType::Graph, ProfileType::Fixed, ProfileType::Mix];
        verify_mix_members(mix, members, &member_kinds)?;
        for member in members {
            if member.p_type() == ProfileType::Mix {
                let sub_members = sub_members.get(&member.uid).map_or(&[][..], Vec::as_slice);
                // Mixes nest one level deep.
                let sub_member_kinds = [ProfileType::Graph, ProfileType::Fixed];
                verify_mix_members(member, sub_members, &sub_member_kinds)?;
            }
        }
        let sub_members = sub_members.values().flatten();
        self.verify_schedulable(device_uid, channel_name, members.iter().chain(sub_members))
    }

    fn verify_overlay_schedulable(
        &self,
        device_uid: &UID,
        channel_name: &str,
        overlay: &Profile,
        member: &Profile,
        member_members: &[Profile],
        sub_members: &HashMap<ProfileUID, Vec<Profile>>,
    ) -> Result<()> {
        match member.p_type() {
            ProfileType::Graph => self.verify_schedulable(device_uid, channel_name, [member]),
            ProfileType::Mix => self.verify_mix_schedulable(
                device_uid,
                channel_name,
                member,
                member_members,
                sub_members,
            ),
            ProfileType::Default | ProfileType::Fixed | ProfileType::Overlay => Err(anyhow!(
                "The member '{}' of Overlay Profile '{}' must be a Graph or Mix Profile",
                member.name,
                overlay.name
            )),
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
        let speed_options = speed_options_of(device_lock, channel_name)?;
        if let Some(temp_source) = self.hw_curve_source(device_uid, channel_name, profile)? {
            self.hand_over(device_uid, channel_name, async {
                let written = self
                    .apply_hw_curve_profile(device_uid, channel_name, profile, temp_source, repo)
                    .await;
                if let Err(refusal) = &written {
                    let refused_uid = Some(&profile.uid);
                    self.restore_firmware_control(device_uid, channel_name, refused_uid, refusal)
                        .await;
                }
                written
            })
            .await
        } else if speed_options.fixed_enabled {
            self.verify_schedulable(device_uid, channel_name, [profile])?;
            self.drive_by_profile(repo, device_uid, channel_name, profile, || {
                self.graph_commander.schedule_setting(
                    DeviceChannelProfileSetting::Graph {
                        device_uid: device_uid.clone(),
                        channel_name: channel_name.to_string(),
                    },
                    profile,
                )
            })
            .await
        } else {
            Err(CCError::UserError {
                msg: format!("Speed Profiles not enabled for this device: {device_uid}"),
            }
            .into())
        }
    }

    /// The temp source of a Graph Profile that the channel's firmware runs, `None` for any other.
    fn hw_curve_source<'p>(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profile: &'p Profile,
    ) -> Result<Option<&'p TempSource>> {
        if self.is_hw_curve_enabled(device_uid, channel_name)?.not() {
            return Ok(None);
        }
        let (device_lock, _) = self.get_device_repo(device_uid)?;
        let supports_hw_curve = device_lock
            .borrow()
            .info
            .channels
            .get(channel_name)
            .and_then(ChannelInfo::speed_options)
            .and_then(|options| options.extension.as_ref())
            .is_some_and(|name| {
                matches!(
                    name,
                    ChannelExtensionNames::AutoHWCurve | ChannelExtensionNames::AmdRdnaGpu
                )
            });
        if supports_hw_curve.not() || profile.speed_profile().is_none() {
            return Ok(None);
        }
        // Specific internal temp channels are verified by the device repos.
        Ok(profile
            .temp_source()
            .filter(|source| &source.device_uid == device_uid))
    }

    async fn apply_hw_curve_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profile: &Profile,
        temp_source: &TempSource,
        repo: &Rc<dyn Repository>,
    ) -> Result<()> {
        if self.is_swept(device_uid, channel_name) {
            return Ok(());
        }
        let key: ChannelKey = (device_uid.clone(), channel_name.to_string());
        // The firmware owns the channel now, so the dispatcher's
        // kick/sustain state for it is stale.
        self.fan_state_map.forget(&key);
        // Present: `hw_curve_source` returns no source for a Profile without one.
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
        let (device_lock, repo) = self.get_device_repo(device_uid)?;
        let speed_options = speed_options_of(device_lock, channel_name)?;
        let member_profiles = self
            .get_ordered_member_profiles(profile.member_profile_uids())
            .await?;
        let member_sub_profiles = self.sub_members_of(&member_profiles).await?;
        self.verify_functions_present(&member_profiles, &member_sub_profiles)
            .await?;
        if speed_options.fixed_enabled {
            self.verify_mix_schedulable(
                device_uid,
                channel_name,
                profile,
                &member_profiles,
                &member_sub_profiles,
            )?;
            self.drive_by_profile(repo, device_uid, channel_name, profile, || {
                self.mix_commander.schedule_setting(
                    DeviceChannelProfileSetting::Mix {
                        device_uid: device_uid.clone(),
                        channel_name: channel_name.to_string(),
                    },
                    profile,
                    member_profiles,
                    &member_sub_profiles,
                )
            })
            .await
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
        verify_overlay_complete(profile)?;
        let (device_lock, repo) = self.get_device_repo(device_uid)?;
        let speed_options = speed_options_of(device_lock, channel_name)?;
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
        let member_sub_profiles = self.sub_members_of(&member_profile_members).await?;
        if speed_options.fixed_enabled {
            self.verify_overlay_schedulable(
                device_uid,
                channel_name,
                profile,
                &member_profile,
                &member_profile_members,
                &member_sub_profiles,
            )?;
            self.drive_by_profile(repo, device_uid, channel_name, profile, || {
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
            })
            .await
        } else {
            Err(CCError::UserError {
                msg: format!("Device Control not enabled for this device: {device_uid}"),
            }
            .into())
        }
    }

    /// The members of each Mix among `members`, by its uid.
    async fn sub_members_of(
        &self,
        members: &[Profile],
    ) -> Result<HashMap<ProfileUID, Vec<Profile>>> {
        let mut sub_members = HashMap::with_capacity(members.len());
        for member in members {
            if member.p_type() == ProfileType::Mix {
                let members = self
                    .get_ordered_member_profiles(member.member_profile_uids())
                    .await?;
                sub_members.insert(member.uid.clone(), members);
            }
        }
        Ok(sub_members)
    }

    async fn verify_functions_present(
        &self,
        members: &[Profile],
        sub_members: &HashMap<ProfileUID, Vec<Profile>>,
    ) -> Result<()> {
        let functions = self.config.get_functions().await?;
        let lacks_function = |profile: &Profile| {
            profile.p_type() == ProfileType::Graph
                && functions
                    .iter()
                    .all(|function| function.uid != profile.function_uid)
        };
        if sub_members.values().flatten().any(lacks_function) {
            return Err(anyhow!(
                "All sub-member Profile Functions should be present"
            ));
        }
        if members.iter().any(lacks_function) {
            return Err(anyhow!("All Member Profile Functions should be present"));
        }
        Ok(())
    }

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

    /// One file per channel: a single shared file let a second screen overwrite the first
    /// screen's image.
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
            if let Err(err) = self.config.save_config_file_at_shutdown().await {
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
                            self.config.save_config_file_at_shutdown().await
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

    /// An unknown device or a channel it does not have is `NotFound`, so a stale or mistyped path
    /// reads as such rather than as a server fault.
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

    /// Ends every scheduled write to the channel, and leaves the hardware as it is.
    pub fn stop_driving(&self, device_uid: &UID, channel_name: &str) {
        self.overlay_commander
            .clear_channel_setting_all_commanders(device_uid, channel_name);
        self.lcd_commander
            .clear_channel_setting(device_uid, channel_name);
        self.graph_commander
            .forget_write_failures(device_uid, channel_name);
        // The daemon no longer drives the channel: a kick in flight must not
        // write its walk-down or sustain duty over the reset, and the next
        // start from rest must kick again.
        self.fan_state_map
            .stop_driving(&ChannelRef::new(device_uid, channel_name));
    }

    /// For a fan that may have gone back to the firmware while a Profile kept running on it: the
    /// next tick writes to it again. The driver behind a fan control toggle takes a fan with any
    /// duty write, so nothing here can fail. Returns whether a Profile runs.
    pub fn resume_profile(&self, device_uid: &UID, channel_name: &str) -> bool {
        let channel = DeviceChannelProfileSetting::key(device_uid, channel_name);
        let is_scheduled = self
            .overlay_commander
            .rewrite_next_tick_all_commanders(&channel);
        if is_scheduled {
            // The firmware may have stopped the fan, so it needs a kick again.
            self.fan_state_map
                .stop_driving(&ChannelRef::new(device_uid, channel_name));
        }
        is_scheduled
    }

    pub async fn set_reset(&self, device_uid: &UID, channel_name: &str) -> Result<()> {
        match self.get_device_repo(device_uid) {
            Ok((_device_lock, repo)) => {
                self.stop_driving(device_uid, channel_name);
                if self.is_swept(device_uid, channel_name) {
                    return Ok(());
                }
                repo.apply_setting_reset(device_uid, channel_name)
                    .await
                    .map_err(CCError::external)
            }
            Err(err) => Err(err),
        }
    }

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

    pub async fn reinitialize_devices(&self) {
        if let Some(liquidctl_repo) = self.repos.get(&DeviceType::Liquidctl) {
            liquidctl_repo.reinitialize_devices().await;
        }
    }

    pub async fn restore_devices_after_sleep(&self) {
        for repo in self.repos.values() {
            repo.restore_after_sleep().await;
        }
    }

    /// Needed for example after waking from sleep, as the status history is no longer
    /// sequential.
    pub async fn reinitialize_all_status_histories(&self) -> Result<()> {
        let poll_rate = self.config.get_settings()?.poll_rate;
        for repo in self.repos.values() {
            repo.zero_status_histories(poll_rate).await;
        }
        Ok(())
    }

    /// As last known. A device without one is refused.
    pub fn fan_control_toggle(&self, device_uid: &UID) -> Result<FanControlToggle> {
        let Some(device_lock) = self.all_devices.get(device_uid) else {
            let msg = format!("Device: {device_uid}");
            return Err(CCError::NotFound { msg }.into());
        };
        let toggle = device_lock.borrow().info.fan_control_toggle.clone();
        toggle.ok_or_else(|| {
            let msg = format!("Device {device_uid} has no fan control toggle");
            CCError::UserError { msg }.into()
        })
    }

    pub async fn set_fan_control_toggle(
        &self,
        device_uid: &UID,
        enable: bool,
    ) -> Result<FanControlToggleChange> {
        let (_, repo) = self.get_device_repo(device_uid)?;
        repo.set_fan_control_toggle(device_uid, enable).await
    }

    pub async fn profile_updated(&self, profile_uid: &ProfileUID) {
        self.reapply_profiles(HashSet::from([profile_uid.clone()]))
            .await;
    }

    /// Applies the Profiles, and every Profile built on them, where a channel is set to one.
    async fn reapply_profiles(&self, changed: HashSet<ProfileUID>) {
        if changed.is_empty() {
            return;
        }
        let affected = self.with_dependents(changed).await;
        for device_uid in self.all_devices.keys() {
            let _settings_lock = self.lock_settings(device_uid).await;
            let Ok(config_settings) = self.config.get_device_settings(device_uid) else {
                continue;
            };
            for setting in config_settings {
                let SettingKind::Profile { profile_uid } = &setting.kind else {
                    continue;
                };
                if affected.contains(profile_uid).not() {
                    continue;
                }
                let channel_name = &setting.channel_name;
                let applied = self.set_profile(device_uid, channel_name, profile_uid);
                if let Err(err) = applied.await {
                    error!(
                        "Error applying the changed Profile: {} to {} | {err}",
                        self.log_profile_name(profile_uid).await,
                        self.log_device_channel(device_uid, channel_name)
                    );
                }
            }
        }
    }

    async fn log_profile_name(&self, profile_uid: &ProfileUID) -> String {
        let mut profiles = self
            .config
            .get_profiles()
            .await
            .unwrap_or_default()
            .into_iter();
        profiles
            .find(|profile| &profile.uid == profile_uid)
            .map_or_else(|| profile_uid.clone(), |profile| profile.name)
    }

    /// The Profiles and every Profile built on them, however many layers up.
    async fn with_dependents(&self, mut affected: HashSet<ProfileUID>) -> HashSet<ProfileUID> {
        let profiles = self.config.get_profiles().await.unwrap_or_default();
        // Each pass climbs at least one layer, and there are fewer layers than Profiles.
        for _ in 0..profiles.len() {
            let count_before = affected.len();
            for profile in &profiles {
                let mut members = profile.member_profile_uids().iter();
                if members.any(|uid| affected.contains(uid)) {
                    affected.insert(profile.uid.clone());
                }
            }
            if affected.len() == count_before {
                break;
            }
        }
        affected
    }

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
        self.reset_channels_set_to(profile_uid).await;
        let changed_mix_uids = affected_mix_profiles.into_iter().map(|p| p.uid).collect();
        self.reapply_profiles(changed_mix_uids).await;
        Ok(())
    }

    async fn reset_channels_set_to(&self, profile_uid: &ProfileUID) {
        for device_uid in self.all_devices.keys() {
            let _settings_lock = self.lock_settings(device_uid).await;
            let Ok(config_settings) = self.config.get_device_settings(device_uid) else {
                continue;
            };
            for setting in config_settings {
                let is_set_to_profile = matches!(
                    &setting.kind,
                    SettingKind::Profile { profile_uid: uid } if uid == profile_uid
                );
                if is_set_to_profile.not() {
                    continue;
                }
                let default_setting = Setting {
                    channel_name: setting.channel_name,
                    kind: SettingKind::Reset {
                        reset_to_default: true,
                    },
                };
                self.config.set_device_setting(device_uid, &default_setting);
                let channel_name = &default_setting.channel_name;
                if let Err(err) = self.set_reset(device_uid, channel_name).await {
                    error!(
                        "Error resetting {} after its Profile was deleted | {err}",
                        self.log_device_channel(device_uid, channel_name)
                    );
                }
            }
        }
    }

    pub async fn function_updated(&self, function_uid: &UID) {
        let changed = self
            .config
            .get_profiles()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|profile| &profile.function_uid == function_uid)
            .map(|profile| profile.uid)
            .collect();
        self.reapply_profiles(changed).await;
    }

    pub async fn function_deleted(&self, function_uid: &UID) {
        let mut affected_profiles = self.config.get_profiles().await.unwrap_or_default();
        affected_profiles.retain(|profile| &profile.function_uid == function_uid);
        let mut changed = HashSet::with_capacity(affected_profiles.len());
        for mut profile in affected_profiles {
            profile.function_uid = DEFAULT_FUNCTION_UID.to_string();
            if let Err(err) = self.config.update_profile(profile.clone()) {
                error!("Error updating Profile: {profile:?} {err}");
                continue;
            }
            changed.insert(profile.uid);
        }
        self.reapply_profiles(changed).await;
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

    pub fn channel_display_name(&self, device_uid: &DeviceUID, channel_name: &str) -> String {
        let raw_name = self.raw_device_name(device_uid);
        self.overrides
            .resolve_device_channel(device_uid, &raw_name, channel_name)
    }

    fn device_display_name(&self, device_uid: &DeviceUID) -> String {
        let raw_name = self.raw_device_name(device_uid);
        // Sanitized: the name lands in a refusal, which is logged.
        self.overrides.resolve_device_label(device_uid, &raw_name)
    }

    fn raw_device_name(&self, device_uid: &DeviceUID) -> String {
        self.all_devices.get(device_uid).map_or_else(
            || "a disconnected device".to_string(),
            |device| device.borrow().name.clone(),
        )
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

    /// Never 404s: falls back to the persisted calibration, then `NotStarted`.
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

    /// `Ok(true)` if an entry existed. Drops the in-memory status and
    /// `FanStateMap` entry so the popover stops rendering the cached
    /// `Completed` view and any in-flight `complete_kick` is defused.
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
        self.fan_state_map.stop_driving(key);
        info!(
            "Calibration cleared for {} (had_data={existed})",
            self.log_device_channel(&key.0, &key.1)
        );
        // Re-dispatch the saved setting so the fan picks up the
        // uncalibrated duty without waiting for the next user action.
        let _settings_lock = self.lock_settings(&key.0).await;
        if let Ok(setting) = self.config.get_device_channel_settings(&key.0, &key.1) {
            if let Err(err) = self.set_config_setting(&key.0, &setting).await {
                error!(
                    "Error applying the saved setting of {} without its calibration | {err}",
                    self.log_device_channel(&key.0, &key.1)
                );
            }
        }
        Ok(existed)
    }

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

    /// Registers in the `DiagnosisRegistry` so the cancel endpoint can
    /// interrupt. A disk-write failure becomes `PersistFailed`; the
    /// in-memory calibration stays usable. Returns `WriteFailed` if a
    /// diagnosis is already in flight on the channel.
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

    /// Cancellations are suppressed: the user asked for it, or the system slept.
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

    /// Readings from before and after a sleep do not belong to one sweep, and the firmware may have
    /// taken the fan back meanwhile. A batch ends too, as its next sweep would start on a device
    /// that is still waking.
    ///
    /// Waits for no sweep: each notices on its own and then applies the saved setting. That takes
    /// the fan over again, so the setting drives it whether the wake re-applies before or after.
    pub fn cancel_calibrations_after_sleep(&self) {
        self.cancel_calibration_batch();
        let cancelled_count = self.diagnosis_registry.cancel_all();
        if cancelled_count > 0 {
            info!("Cancelled {cancelled_count} calibration(s): the system went to sleep");
        }
    }

    pub fn is_calibration_in_progress(&self, key: &ChannelKey) -> bool {
        self.diagnosis_registry.is_in_flight(key)
    }

    pub fn has_channel(&self, key: &ChannelKey) -> bool {
        crate::modes::channel_is_available(&self.all_devices, &key.0, &key.1)
    }

    pub fn diagnosis_registry(&self) -> Rc<DiagnosisRegistry> {
        Rc::clone(&self.diagnosis_registry)
    }

    /// Validates and installs the batch without running it; the actor
    /// spawns `drive_calibration_batch` next.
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

    /// Spawned by the actor so the daemon owns the queue (a UI reload
    /// never strands the remaining fans). A borrow is never held across
    /// `await`.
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

    /// The `moro_local` scope lets the spawned sweeps borrow `&self`
    /// without a `'static` bound and joins them all before returning.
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

    /// Interrupts every in-flight sweep: a concurrent group can have
    /// several. `false` when no batch is active.
    pub fn cancel_calibration_batch(&self) -> bool {
        if self.calibration_batch.is_active().not() {
            return false;
        }
        for running_key in self.calibration_batch.cancel() {
            self.cancel_calibration_diagnosis(&running_key);
        }
        true
    }

    /// `None` when no batch has run this session.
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

/// Logs a failed save at shutdown: at DEBUG when refused because the file changed on
/// disk, which the next start loads, else at WARN.
fn log_save_failure(not_saved: &str, failed: &str, err: &anyhow::Error) {
    if is_changed_on_disk(err) {
        debug!("{not_saved}: {err}");
    } else {
        warn!("{failed}: {err}");
    }
}

/// Cancellation is distinct from failure so the user sees "skipped"
/// rather than an error.
fn batch_phase_for_outcome(
    outcome: &std::result::Result<Calibration, DiagnosisFailure>,
) -> (BatchEntryPhase, Option<String>) {
    match outcome {
        Ok(_) => (BatchEntryPhase::Done, None),
        Err(DiagnosisFailure::Cancelled) => (BatchEntryPhase::Cancelled, None),
        Err(failure) => (BatchEntryPhase::Failed, Some(describe_failure(failure))),
    }
}

/// Feeds the desktop notification body; the popover renders its own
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

fn speed_options_of(device_lock: &DeviceLock, channel_name: &str) -> Result<SpeedOptions> {
    device_lock
        .borrow()
        .info
        .channels
        .get(channel_name)
        .with_context(|| "Looking for Channel Info")?
        .speed_options()
        .cloned()
        .with_context(|| "Looking for Channel Speed Options")
}

fn verify_overlay_complete(overlay: &Profile) -> Result<()> {
    if overlay.member_profile_uids().len() != 1 {
        return Err(anyhow!("Overlay Profile should one member profile"));
    }
    let Some(offset_profile) = overlay.offset_profile() else {
        return Err(anyhow!("Overlay Profile should have an offset profile"));
    };
    if offset_profile.is_empty() {
        return Err(anyhow!(
            "Overlay Profile offset profiles should have at least one duty/offset pair"
        ));
    }
    Ok(())
}

fn verify_mix_members(
    mix: &Profile,
    members: &[Profile],
    member_kinds: &[ProfileType],
) -> Result<()> {
    if members.is_empty() {
        return Err(anyhow!("Mix Profile should have member profiles"));
    }
    if mix.mix_function_type().is_none() {
        return Err(anyhow!("Mix Profile should have a mix function type"));
    }
    let unusable = members
        .iter()
        .find(|member| member_kinds.contains(&member.p_type()).not());
    if let Some(member) = unusable {
        return Err(anyhow!(
            "Mix Profile '{}' cannot use its member '{}': it is of type {:?}",
            mix.name,
            member.name,
            member.p_type()
        ));
    }
    Ok(())
}

fn settings_locks_for(all_devices: &AllDevices) -> HashMap<DeviceUID, Mutex<()>> {
    all_devices
        .keys()
        .map(|device_uid| (device_uid.clone(), Mutex::new(())))
        .collect()
}

fn build_duty_writers_by_type(repos_by_type: &ReposByType) -> DutyWritersByType {
    let mut writers = HashMap::with_capacity(repos_by_type.len());
    for (device_type, repo) in repos_by_type {
        writers.insert(*device_type, RepoWriter::rc(Rc::clone(repo)));
    }
    writers
}

impl Engine {
    /// The status holds true-duty on a channel with a smooth calibration,
    /// so that is mapped back to device duty.
    fn device_duty_now(&self, device_uid: &UID, channel_name: &str) -> Option<Duty> {
        let reported = self
            .all_devices
            .get(device_uid)?
            .borrow()
            .latest_channel(channel_name)?
            .duty?;
        if reported.is_finite().not() {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let duty = reported.round().clamp(0.0, 100.0) as Duty;
        let mapped = self
            .calibration_store
            .dispatch_plan(&ChannelRef::new(device_uid, channel_name), duty)
            .map_or(duty, |plan| plan.mapped.sustain);
        debug_assert!(mapped <= 100);
        Some(mapped)
    }

    /// The setting that drives the channel's fan. `None` when it is Unmanaged.
    fn saved_fan_setting(&self, device_uid: &UID, channel_name: &str) -> Option<Setting> {
        self.config
            .get_device_channel_settings(device_uid, channel_name)
            .ok()
            .filter(|setting| {
                matches!(
                    setting.kind,
                    SettingKind::Profile { .. } | SettingKind::SpeedFixed { .. }
                )
            })
    }

    /// Decided by profile type, as `set_profile` does: a Default-type
    /// profile can have any uid.
    async fn restores_by_reset(&self, fan_setting: Option<&Setting>) -> bool {
        let Some(setting) = fan_setting else {
            return true;
        };
        let SettingKind::Profile { profile_uid } = &setting.kind else {
            return false;
        };
        self.config.get_profiles().await.is_ok_and(|profiles| {
            profiles
                .iter()
                .find(|profile| &profile.uid == profile_uid)
                .is_some_and(|profile| profile.p_type() == ProfileType::Default)
        })
    }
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

    fn snapshot_channel(&self, device_uid: &UID, channel_name: &str) -> ChannelSnapshot {
        ChannelSnapshot {
            device_uid: device_uid.clone(),
            channel_name: channel_name.to_string(),
            prior_device_duty: self.device_duty_now(device_uid, channel_name),
        }
    }

    async fn restore_setting(&self, snapshot: &ChannelSnapshot) -> Result<()> {
        let ChannelSnapshot {
            device_uid,
            channel_name,
            prior_device_duty,
        } = snapshot;
        let _settings_lock = self.lock_settings(device_uid).await;
        let fan_setting = self.saved_fan_setting(device_uid, channel_name);
        if let Some(duty) = *prior_device_duty {
            // Before the reset below, which hands control back. A failure
            // here must not skip that reset.
            if self.restores_by_reset(fan_setting.as_ref()).await {
                if let Err(err) = self.write_raw_duty(device_uid, channel_name, duty).await {
                    debug!(
                        "Restoring the duty from before calibration failed:: {} | {err}",
                        self.log_device_channel(device_uid, channel_name)
                    );
                }
            }
        }
        let restored = match &fan_setting {
            Some(setting) => self.set_config_setting(device_uid, setting).await,
            None => self.set_reset(device_uid, channel_name).await,
        };
        restored.inspect_err(|err| {
            // A void write means that a newer change drives the fan.
            if err.is::<VoidedWrite>().not() {
                warn!(
                    "{} may stay at its last calibration speed, as its setting could not be \
                     restored. Apply the setting again. - {err}",
                    self.log_device_channel(device_uid, channel_name)
                );
            }
        })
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
    use crate::repositories::repository::{RepositoriesBuilder, StubRepo};
    use crate::setting::{LcdModeKind, LcdSettings, Setting, SettingKind};

    #[test]
    fn a_channel_no_longer_driven_has_no_failing_writes() {
        crate::rt::test_runtime(async {
            let stub = StubRepo::new(DeviceType::Hwmon);
            stub.failing_writes.set(true);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let info = DeviceInfo::default();
            let device = Device::new("dev".into(), DeviceType::Hwmon, 1, None, info, None, 1.0);
            let device_uid = device.uid.clone();
            let device_lock = Rc::new(RefCell::new(device));
            let engine = Engine::new(
                Rc::new(HashMap::from([(device_uid.clone(), device_lock)])),
                &Rc::new(repos.build()),
                Rc::new(Config::init_default_config().unwrap()),
                Rc::new(CalibrationStore::empty()),
                Rc::new(FanStateMap::new()),
                Rc::new(OverridesController::empty()),
            );
            let commander = &engine.graph_commander;
            commander.set_device_speed(&device_uid, "fan1", 40).await;
            assert!(commander.is_failing(&device_uid, "fan1"));

            engine.stop_driving(&device_uid, "fan1");

            assert!(commander.is_failing(&device_uid, "fan1").not());
        });
    }

    fn lcd_settings_with_image(image_path: Option<String>) -> LcdSettings {
        LcdSettings {
            brightness: None,
            orientation: None,
            mode: LcdModeKind::Image {
                image_file_processed: image_path,
            },
        }
    }

    #[test]
    fn externally_applied_no_lcd() {
        let setting = Setting {
            channel_name: "fan1".to_string(),
            kind: SettingKind::SpeedFixed { speed_fixed: 50 },
        };
        assert!(!Engine::current_setting_is_externally_applied(&setting));
    }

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

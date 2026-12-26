// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Not;
use std::rc::Rc;

use anyhow::{Context, Result};
use futures_util::future::{join, join_all};
use log::{debug, error, info, trace, warn};
use moro_local::Scope;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api::actor::ModeHandle;
use crate::api::modes::ActiveModesDto;
use crate::api::CCError;
use crate::config::Config;
use crate::config_health::{is_changed_on_disk, StoreFile};
use crate::device::{ChannelName, DeviceUID, UID};
use crate::engine::main::Engine;
use crate::listeners::power_profile::PowerProfiles;
use crate::paths;
use crate::setting::{ProfileUID, Setting, SettingKind};
use crate::{cc_fs, AllDevices};

pub struct ModeController {
    config: Rc<Config>,
    all_devices: AllDevices,
    engine: Rc<Engine>,
    modes: RefCell<HashMap<UID, Mode>>,
    mode_order: RefCell<Vec<UID>>,
    active_modes: RefCell<ActiveModes>,
    /// Whose last change by a Mode was refused. The saved setting may not drive them, so only this
    /// tells a Mode to send its own again.
    refused_channels: RefCell<HashMap<DeviceUID, HashSet<ChannelName>>>,
    mode_handle: RefCell<Option<ModeHandle>>,
    power_profiles: PowerProfiles,
    /// When startup found the Modes file invalid: no Modes, and no saves.
    config_file: StoreFile,
}

impl ModeController {
    pub async fn init(
        config: Rc<Config>,
        all_devices: AllDevices,
        engine: Rc<Engine>,
        power_profiles: PowerProfiles,
    ) -> Result<Self> {
        let config_file = StoreFile::new(paths::mode_config_file(), config.health())
            .with_backups(config.auto_backups());
        let mode_controller = Self {
            config_file,
            config,
            all_devices,
            engine,
            modes: RefCell::new(HashMap::new()),
            mode_order: RefCell::new(Vec::new()),
            active_modes: RefCell::new(ActiveModes::new()),
            refused_channels: RefCell::new(HashMap::new()),
            mode_handle: RefCell::new(None),
            power_profiles,
        };
        mode_controller.fill_data_from_mode_config_file().await?;
        Ok(mode_controller)
    }

    pub fn set_mode_handle(&self, mode_handle: ModeHandle) {
        self.mode_handle.replace(Some(mode_handle));
    }

    /// `None` before `start_server` has run. The handle is `Send` while the controller is not, so
    /// off-thread callers such as the power profile listener activate a Mode through it.
    pub fn mode_handle(&self) -> Option<ModeHandle> {
        self.mode_handle.borrow().clone()
    }

    pub async fn handle_settings_at_boot(&self) {
        if self
            .config
            .get_settings()
            .expect("config settings should be verified by this point")
            .apply_on_boot
            .not()
        {
            return;
        }
        let all_successful =
            moro_local::async_scope!(|scope| self.apply_all_saved_device_settings(scope)).await;
        if all_successful.get().not() {
            self.clear_active_modes().await;
        }
    }

    /// One task per device: settings on the same device serialize at the device's permit, so
    /// spawning per channel would not gain throughput.
    pub fn apply_all_saved_device_settings<'s>(
        &'s self,
        scope: &'s Scope<'s, 's, Rc<Cell<bool>>>,
    ) -> Rc<Cell<bool>> {
        let all_successful = Rc::new(Cell::new(true));
        // Boot and wake both come through here, so this one check covers them.
        if self.config.health().safe_mode() {
            info!("Safe mode: saved device settings are not applied.");
            return all_successful;
        }
        info!("Applying all saved device settings");
        // Only present devices, so settings are not applied to devices that are no longer there.
        for uid in self.all_devices.keys() {
            let successful = Rc::clone(&all_successful);
            scope.spawn(async move {
                if self.apply_saved_device_settings(uid).await.not() {
                    successful.set(false);
                }
            });
        }
        all_successful
    }

    /// For fans that went back to the firmware while the daemon kept running. Not bound to
    /// `apply_on_boot`, since this follows a user's request and not a start.
    ///
    /// The caller read `settings` under `Engine::lock_settings` and still holds it.
    pub async fn reapply_saved_settings(&self, device_uid: &DeviceUID, settings: &[Setting]) {
        if self.config.health().safe_mode() {
            info!("Safe mode: saved device settings are not applied.");
            return;
        }
        if self.apply_settings(device_uid, settings).await.not() {
            self.clear_active_modes().await;
        }
    }

    /// Logs each failure, and returns whether there was none.
    async fn apply_saved_device_settings(&self, device_uid: &DeviceUID) -> bool {
        let _settings_lock = self.engine.lock_settings(device_uid).await;
        let settings = match self.config.get_device_settings(device_uid) {
            Ok(settings) => settings,
            Err(err) => {
                error!("Error trying to read device settings from config file: {err}");
                return false;
            }
        };
        trace!("Settings for device: {device_uid} loaded from config file: {settings:?}");
        self.apply_settings(device_uid, &settings).await
    }

    /// Logs each failure, and returns whether there was none.
    async fn apply_settings(&self, device_uid: &DeviceUID, settings: &[Setting]) -> bool {
        let mut all_successful = true;
        for setting in settings {
            if channel_is_available(&self.all_devices, device_uid, &setting.channel_name).not() {
                info!(
                    "Skipping the saved setting for a channel the device no longer offers: {}",
                    self.engine
                        .log_device_channel(device_uid, &setting.channel_name)
                );
                continue;
            }
            if let Err(err) = self.engine.set_config_setting(device_uid, setting).await {
                error!(
                    "Error setting device setting for {}: {err}",
                    self.engine
                        .log_device_channel(device_uid, &setting.channel_name)
                );
                all_successful = false;
            }
        }
        all_successful
    }

    async fn fill_data_from_mode_config_file(&self) -> Result<()> {
        if self.config_file.is_usable().not() {
            warn!("Modes are off: the Modes configuration file is invalid.");
            return Ok(());
        }
        let config_dir = paths::config_dir();
        if !config_dir.exists() {
            info!(
                "config directory doesn't exist. Attempting to create it: {}",
                config_dir.display()
            );
            cc_fs::create_dir_all(config_dir).await?;
        }
        let path = self.config_file.path();
        let config_contents = read_or_init_mode_config(path).await?;
        self.config_file.record_read(&config_contents);
        let mode_config: ModeConfigFile = serde_json::from_str(&config_contents)
            .with_context(|| format!("Parsing Mode configuration file {}", path.display()))?;
        {
            let mut modes_lock = self.modes.borrow_mut();
            modes_lock.clear();
            for mode in mode_config.modes {
                modes_lock.insert(mode.uid.clone(), mode);
            }
        }
        {
            let mut mode_order_lock = self.mode_order.borrow_mut();
            mode_order_lock.clear();
            mode_order_lock.extend(mode_config.order);
        }
        {
            let mut active_modes_lock = self.active_modes.borrow_mut();
            active_modes_lock.current = mode_config.current_active_mode;
            active_modes_lock.previous = mode_config.previous_active_mode;
        }
        Ok(())
    }

    pub fn get_modes(&self) -> Vec<Mode> {
        let modes_lock = self.modes.borrow();
        self.mode_order
            .borrow()
            .iter()
            .filter_map(|uid| modes_lock.get(uid).cloned())
            .collect()
    }

    pub fn get_mode(&self, mode_uid: &UID) -> Option<Mode> {
        self.modes.borrow().get(mode_uid).cloned()
    }

    pub fn get_active_modes(&self) -> ActiveModesDto {
        ActiveModesDto {
            current_mode_uid: self.active_modes.borrow().current.clone(),
            previous_mode_uid: self.active_modes.borrow().previous.clone(),
        }
    }

    /// Nothing is saved or broadcast when none was active: every setting write lands here and
    /// each broadcast makes all UIs reload their device settings.
    pub async fn clear_active_modes(&self) {
        let active_modes_changed = self.active_modes.borrow_mut().clear();
        if active_modes_changed.not() {
            return;
        }
        // Before the save, during which a Mode may become active.
        self.broadcast_active_mode(None, None, None);
        if let Err(err) = self.save_modes_data().await {
            // The store has already warned of a change on disk.
            if is_changed_on_disk(&err).not() {
                error!("Error saving mode data: {err}");
            }
        }
    }

    fn update_active_modes(&self, mode_uid: UID) {
        self.active_modes.borrow_mut().mode_activated(mode_uid);
    }

    /// A Mode with a refused setting keeps what was applied, but is not active: activating an
    /// active Mode does nothing, which would leave no way to retry.
    pub async fn activate_mode(&self, mode_uid: &UID) -> Result<()> {
        let Some(mode) = self.modes.borrow().get(mode_uid).cloned() else {
            return Err(CCError::NotFound {
                msg: "Mode not found".to_string(),
            }
            .into());
        };
        {
            let active_modes_lock = self.active_modes.borrow();
            if active_modes_lock.current.as_ref() == Some(mode_uid) {
                debug!("Mode already active: {} ID:{mode_uid}", mode.name);
                self.broadcast_active_mode(
                    Some(&mode.uid),
                    Some(&mode.name),
                    self.active_modes.borrow().previous.as_ref(),
                );
                return Ok(());
            }
        }
        debug!("Activating mode: {} ID:{mode_uid}", mode.name);
        // Only present devices: disabled ones are simply skipped.
        let device_uids = self.all_devices.keys();
        let applied_devices =
            join_all(device_uids.map(|device_uid| self.apply_mode_to_device(&mode, device_uid)))
                .await
                .into_iter()
                .collect::<Result<Vec<_>>>()?;
        self.config.save_config_file().await?;
        let mut refused_channels = applied_devices
            .iter()
            .flat_map(|device| &device.refused_channels)
            .map(String::as_str)
            .collect::<Vec<_>>();
        // The settings map has no order of its own.
        refused_channels.sort_unstable();
        // A setting changed since then ends the Mode, as it does at any other time.
        let is_still_applied = applied_devices.iter().all(|device| {
            self.config
                .get_device_settings(device.device_uid)
                .is_ok_and(|current_settings| current_settings == device.settings)
        });
        // Broadcast before the save, during which the Mode may end.
        if is_still_applied && refused_channels.is_empty() {
            self.update_active_modes(mode_uid.clone());
            self.broadcast_active_mode(
                Some(&mode.uid),
                Some(&mode.name),
                self.active_modes.borrow().previous.as_ref(),
            );
        } else {
            self.active_modes.borrow_mut().clear();
            self.broadcast_active_mode(None, None, None);
        }
        self.save_modes_data().await?;
        if refused_channels.is_empty().not() {
            return Err(CCError::ExternalError {
                msg: format!(
                    "Mode \"{}\" was only partly applied. Not applied to: {}. \
                    Activate it again to retry.",
                    mode.name,
                    refused_channels.join(", ")
                ),
            }
            .into());
        }
        info!("Successfully applied:: Mode: {}", mode.name);
        Ok(())
    }

    async fn apply_mode_to_device<'d>(
        &self,
        mode: &Mode,
        device_uid: &'d DeviceUID,
    ) -> Result<AppliedDevice<'d>> {
        let _settings_lock = self.engine.lock_settings(device_uid).await;
        let saved_settings = self.config.get_device_settings(device_uid)?;
        let mode_settings = mode.all_device_settings.get(device_uid);
        let refused_channels = self.refused_channels_of(device_uid);
        // No setting in a Mode means defaults, so a channel the Mode lacks is reset.
        let channels_to_reset = saved_settings
            .iter()
            .map(|setting| &setting.channel_name)
            .chain(&refused_channels)
            .filter(|channel_name| {
                mode_settings.is_none_or(|settings| settings.contains_key(*channel_name).not())
            })
            .collect::<HashSet<_>>();
        let resets = channels_to_reset
            .into_iter()
            .map(|channel_name| self.reset_mode_channel(device_uid, channel_name));
        let changes = mode_settings
            .into_iter()
            .flat_map(HashMap::values)
            .filter(|setting| {
                saved_settings.contains(setting).not()
                    || refused_channels.contains(&setting.channel_name)
            })
            .map(|setting| self.apply_mode_setting(device_uid, setting));
        let (mut results, change_results) = join(join_all(resets), join_all(changes)).await;
        results.extend(change_results);
        let refused_channels = results
            .into_iter()
            .filter_map(Result::err)
            .map(|Refused(channel_name)| self.engine.channel_display_name(device_uid, channel_name))
            .collect();
        Ok(AppliedDevice {
            device_uid,
            settings: self.config.get_device_settings(device_uid)?,
            refused_channels,
        })
    }

    fn refused_channels_of(&self, device_uid: &DeviceUID) -> HashSet<ChannelName> {
        self.refused_channels
            .borrow()
            .get(device_uid)
            .cloned()
            .unwrap_or_default()
    }

    fn remember_refused(&self, device_uid: &DeviceUID, channel_name: &ChannelName) {
        self.refused_channels
            .borrow_mut()
            .entry(device_uid.clone())
            .or_default()
            .insert(channel_name.clone());
    }

    fn forget_refused(&self, device_uid: &DeviceUID, channel_name: &ChannelName) {
        if let Some(refused) = self.refused_channels.borrow_mut().get_mut(device_uid) {
            refused.remove(channel_name);
        }
    }

    async fn reset_mode_channel<'c>(
        &self,
        device_uid: &DeviceUID,
        channel_name: &'c ChannelName,
    ) -> Result<(), Refused<'c>> {
        let reset_setting = Setting {
            channel_name: channel_name.clone(),
            kind: SettingKind::Reset {
                reset_to_default: true,
            },
        };
        debug!("Applying RESET Mode Setting: {reset_setting:?} to device: {device_uid}");
        let reset = self.engine.set_reset(device_uid, channel_name).await;
        self.config.set_device_setting(device_uid, &reset_setting);
        let Err(err) = reset else {
            self.forget_refused(device_uid, channel_name);
            return Ok(());
        };
        error!("Error resetting device setting for Mode: {err}");
        if channel_is_available(&self.all_devices, device_uid, channel_name).not() {
            self.forget_refused(device_uid, channel_name);
            return Ok(());
        }
        self.remember_refused(device_uid, channel_name);
        Err(Refused(channel_name))
    }

    async fn apply_mode_setting<'c>(
        &self,
        device_uid: &DeviceUID,
        setting: &'c Setting,
    ) -> Result<(), Refused<'c>> {
        let channel_name = &setting.channel_name;
        if channel_is_available(&self.all_devices, device_uid, channel_name).not() {
            warn!(
                "This Mode contains a Channel: {channel_name} that the device no longer \
                offers. Please update your Mode to remove this channel."
            );
            return Ok(());
        }
        debug!("Applying Mode Setting: {setting:?} to device: {device_uid}");
        if let Err(err) = self.engine.set_config_setting(device_uid, setting).await {
            error!(
                "Error applying device setting for Mode to {}: {err}",
                self.engine.log_device_channel(device_uid, channel_name)
            );
            self.remember_refused(device_uid, channel_name);
            if let SettingKind::Profile { profile_uid } = &setting.kind {
                if self.config.is_default_profile(profile_uid).await {
                    // As for a refused reset, a start must not bring the old Profile back.
                    self.config.set_device_setting(device_uid, setting);
                }
            }
            return Err(Refused(channel_name));
        }
        debug!("Device Setting Applied: {setting:?}");
        self.forget_refused(device_uid, channel_name);
        self.config.set_device_setting(device_uid, setting);
        Ok(())
    }

    fn broadcast_active_mode(
        &self,
        mode_uid: Option<&UID>,
        mode_name: Option<&String>,
        previous_mode_uid: Option<&UID>,
    ) {
        if let Some(mode_handle) = self.mode_handle.borrow().as_ref() {
            mode_handle.broadcast_active_mode(mode_uid, mode_name, previous_mode_uid);
        }
    }

    pub async fn create_mode(&self, name: String) -> Result<Mode> {
        let all_device_settings = self.get_all_device_settings()?;
        let mode_uid = Uuid::new_v4().to_string();
        let mode = Mode {
            uid: mode_uid.clone(),
            name,
            all_device_settings,
        };
        {
            self.modes
                .borrow_mut()
                .insert(mode_uid.clone(), mode.clone());
            self.mode_order.borrow_mut().push(mode_uid.clone());
        }
        self.update_active_modes(mode_uid);
        self.save_modes_data().await?;
        self.broadcast_active_mode(
            Some(&mode.uid),
            Some(&mode.name),
            self.active_modes.borrow().previous.as_ref(),
        );
        Ok(mode)
    }

    pub async fn duplicate_mode(&self, mode_uid_to_dup: &UID) -> Result<Mode> {
        let new_mode = {
            let modes_lock = self.modes.borrow();
            let mode_to_dup = modes_lock
                .get(mode_uid_to_dup)
                .ok_or_else(|| CCError::NotFound {
                    msg: "Mode not found.".to_string(),
                })?;
            Mode {
                uid: Uuid::new_v4().to_string(),
                name: format!("{} (copy)", mode_to_dup.name),
                all_device_settings: mode_to_dup.all_device_settings.clone(),
            }
        };
        {
            self.modes
                .borrow_mut()
                .insert(new_mode.uid.clone(), new_mode.clone());
            self.mode_order.borrow_mut().push(new_mode.uid.clone());
        }
        self.save_modes_data().await?;
        Ok(new_mode)
    }

    fn get_all_device_settings(&self) -> Result<HashMap<UID, HashMap<ChannelName, Setting>>> {
        let mut all_device_settings = HashMap::new();
        let all_current_device_settings = self.config.get_all_devices_settings()?;
        for (device_uid, channel_settings) in all_current_device_settings {
            let mut channel_settings_map = HashMap::new();
            for setting in channel_settings {
                channel_settings_map.insert(setting.channel_name.clone(), setting);
            }
            all_device_settings.insert(device_uid.clone(), channel_settings_map);
        }
        Ok(all_device_settings)
    }

    pub async fn update_mode(&self, mode_uid: &UID, name: String) -> Result<()> {
        {
            let mut modes_lock = self.modes.borrow_mut();
            let mode = modes_lock
                .get_mut(mode_uid)
                .ok_or_else(|| CCError::NotFound {
                    msg: "Mode not found".to_string(),
                })?;
            mode.name = name;
        }
        self.save_modes_data().await?;
        Ok(())
    }

    pub async fn update_mode_with_current_settings(&self, mode_uid: &UID) -> Result<Mode> {
        let mode = {
            let mut modes_lock = self.modes.borrow_mut();
            let mode = modes_lock
                .get_mut(mode_uid)
                .ok_or_else(|| CCError::NotFound {
                    msg: "Mode not found".to_string(),
                })?;
            mode.all_device_settings = self.get_all_device_settings()?;
            mode.clone()
        };
        self.update_active_modes(mode_uid.clone());
        self.save_modes_data().await?;
        self.broadcast_active_mode(
            Some(&mode.uid),
            Some(&mode.name),
            self.active_modes.borrow().previous.as_ref(),
        );
        Ok(mode)
    }

    pub async fn update_mode_order(&self, mode_uids: Vec<UID>) -> Result<()> {
        {
            let mut mode_order_lock = self.mode_order.borrow_mut();
            if mode_order_lock.len() != mode_uids.len() {
                return Err(CCError::UserError {
                    msg: "Mode order list length doesn't match the number of modes".to_string(),
                }
                .into());
            }
            let modes_lock = self.modes.borrow();
            let mut seen = HashSet::with_capacity(mode_uids.len());
            for mode_uid in &mode_uids {
                if modes_lock.contains_key(mode_uid).not() {
                    return Err(CCError::UserError {
                        msg: format!("Mode order holds an unknown Mode UID: {mode_uid}"),
                    }
                    .into());
                }
                if seen.insert(mode_uid).not() {
                    return Err(CCError::UserError {
                        msg: format!("Mode order holds a Mode UID twice: {mode_uid}"),
                    }
                    .into());
                }
            }
            mode_order_lock.clear();
            mode_order_lock.extend(mode_uids);
        }
        self.save_modes_data().await?;
        Ok(())
    }

    pub async fn delete_mode(&self, mode_uid: &UID) -> Result<()> {
        if self.modes.borrow().contains_key(mode_uid).not() {
            return Err(CCError::NotFound {
                msg: "Mode not found".to_string(),
            }
            .into());
        }
        let active_mode_name = {
            if self.active_modes.borrow().current.as_ref() == Some(mode_uid) {
                self.modes.borrow().get(mode_uid).map(|m| m.name.clone())
            } else {
                None
            }
        };
        let active_mode_changed = {
            self.modes.borrow_mut().remove(mode_uid);
            self.mode_order.borrow_mut().retain(|uid| uid != mode_uid);
            self.active_modes.borrow_mut().mode_deleted(mode_uid)
        };
        if active_mode_changed {
            let active_modes_lock = self.active_modes.borrow();
            self.broadcast_active_mode(
                active_modes_lock.current.as_ref(),
                active_mode_name.as_ref(),
                active_modes_lock.previous.as_ref(),
            );
        }
        self.prune_power_profile_modes(mode_uid).await?;
        self.save_modes_data().await?;
        Ok(())
    }

    /// The API rejects a mapping to a Mode that does not exist, but that only holds at write
    /// time. Without this, deleting a mapped Mode leaves an entry that silently does nothing the
    /// next time the system switches to that profile.
    async fn prune_power_profile_modes(&self, mode_uid: &UID) -> Result<()> {
        let mut modes = self.config.get_power_profile_modes();
        let before = modes.len();
        modes.retain(|_, mapped_uid| mapped_uid != mode_uid);
        if modes.len() == before {
            return Ok(());
        }
        debug_assert!(
            modes.values().all(|mapped_uid| mapped_uid != mode_uid),
            "Every mapping to the deleted Mode must be gone"
        );
        debug_assert!(modes.len() < before, "Pruning must only remove entries");
        self.config.set_power_profile_modes(&modes);
        self.config.save_config_file().await?;
        // Only after the write succeeds, so a failed save cannot leave the listener acting on a
        // mapping that is still persisted.
        self.power_profiles.set_modes(modes);
        Ok(())
    }

    async fn save_modes_data(&self) -> Result<()> {
        self.config_file.ensure_usable()?;
        let mode_config = ModeConfigFile {
            modes: self.modes.borrow().values().cloned().collect(),
            order: self.mode_order.borrow().clone(),
            current_active_mode: self.active_modes.borrow().current.clone(),
            previous_active_mode: self.active_modes.borrow().previous.clone(),
        };
        let mode_config_json = serde_json::to_string(&mode_config)?;
        self.config_file.write(mode_config_json).await
    }

    pub async fn profile_deleted(&self, profile_uid: &ProfileUID) -> Result<()> {
        let settings_to_delete = self.search_for_deleted_profile(profile_uid);
        self.remove_affected_settings(settings_to_delete);
        self.save_modes_data().await?;
        Ok(())
    }

    fn remove_affected_settings(&self, settings_to_delete: Vec<(String, String, String)>) {
        let mut modes = self.modes.borrow_mut();
        for (mode_uid, device_uid, channel_name) in settings_to_delete {
            let Some(mode) = modes.get_mut(&mode_uid) else {
                continue;
            };
            let Some(device_settings) = mode.all_device_settings.get_mut(&device_uid) else {
                continue;
            };
            device_settings.remove(&channel_name);
            if device_settings.is_empty() {
                mode.all_device_settings.remove(&device_uid);
            }
        }
    }

    /// The mode UID, device UID and channel name of every setting that references the profile.
    fn search_for_deleted_profile(
        &self,
        profile_uid: &ProfileUID,
    ) -> Vec<(String, String, String)> {
        let mut settings_to_delete = Vec::new();
        let modes = self.modes.borrow();
        for mode in modes.values() {
            for (device_uid, device_settings) in &mode.all_device_settings {
                for (channel_name, setting) in device_settings {
                    if let SettingKind::Profile { profile_uid: p_uid } = &setting.kind {
                        if p_uid == profile_uid {
                            settings_to_delete.push((
                                mode.uid.clone(),
                                device_uid.clone(),
                                channel_name.clone(),
                            ));
                        }
                    }
                }
            }
        }
        settings_to_delete
    }

    /// A channel whose setting is dropped resets when its Mode is next applied, where the kept
    /// setting would bring the dead source back into the config.
    pub async fn custom_sensor_deleted(
        &self,
        cs_device_uid: &str,
        custom_sensor_id: &str,
    ) -> Result<()> {
        let settings_to_delete = self.search_for_lcd_showing(cs_device_uid, custom_sensor_id);
        if settings_to_delete.is_empty() {
            return Ok(());
        }
        self.remove_affected_settings(settings_to_delete);
        self.save_modes_data().await
    }

    /// The mode UID, device UID and channel name of every LCD setting that shows the temp.
    fn search_for_lcd_showing(
        &self,
        temp_device_uid: &str,
        temp_name: &str,
    ) -> Vec<(String, String, String)> {
        debug_assert!(temp_device_uid.is_empty().not());
        debug_assert!(temp_name.is_empty().not());
        let mut settings_to_delete = Vec::new();
        let modes = self.modes.borrow();
        for mode in modes.values() {
            for (device_uid, device_settings) in &mode.all_device_settings {
                for (channel_name, setting) in device_settings {
                    let SettingKind::Lcd { lcd } = &setting.kind else {
                        continue;
                    };
                    if lcd.shows_temp(temp_device_uid, temp_name) {
                        settings_to_delete.push((
                            mode.uid.clone(),
                            device_uid.clone(),
                            channel_name.clone(),
                        ));
                    }
                }
            }
        }
        settings_to_delete
    }
}

/// A saved setting can name a channel that is not there: the user disabled it, their lm-sensors
/// configuration ignores it, or the driver stopped reporting it. Such settings are kept in the
/// config, since the channel can come back, but they cannot be applied while it is gone.
pub fn channel_is_available(
    all_devices: &AllDevices,
    device_uid: &DeviceUID,
    channel_name: &str,
) -> bool {
    all_devices
        .get(device_uid)
        .is_some_and(|device| device.borrow().info.channels.contains_key(channel_name))
}

struct AppliedDevice<'d> {
    device_uid: &'d DeviceUID,
    settings: Vec<Setting>,
    /// In the user's names.
    refused_channels: Vec<String>,
}

struct Refused<'c>(&'c ChannelName);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mode {
    pub uid: UID,
    pub name: String,
    pub all_device_settings: HashMap<UID, HashMap<ChannelName, Setting>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModeConfigFile {
    modes: Vec<Mode>,
    order: Vec<UID>,
    current_active_mode: Option<UID>,
    previous_active_mode: Option<UID>,
}

/// An unreadable file fails the load and is left as it is.
async fn read_or_init_mode_config(path: &std::path::Path) -> Result<String> {
    let default_json = serde_json::to_string(&ModeConfigFile {
        modes: Vec::new(),
        order: Vec::new(),
        current_active_mode: None,
        previous_active_mode: None,
    })?;
    crate::config_health::read_or_init(path, default_json.as_bytes()).await
}

pub fn validate(contents: &str) -> anyhow::Result<()> {
    use anyhow::Context;
    serde_json::from_str::<ModeConfigFile>(contents)
        .context("Parsing modes configuration")
        .map(|_| ())
}

#[derive(Debug, Clone)]
struct ActiveModes {
    current: Option<UID>,
    previous: Option<UID>,
}

impl ActiveModes {
    fn new() -> Self {
        ActiveModes {
            current: None,
            previous: None,
        }
    }

    fn mode_deleted(&mut self, mode_uid: &UID) -> bool {
        let mut active_mode_changed = false;
        if self.current.as_ref() == Some(mode_uid) {
            self.current = None;
            active_mode_changed = true;
        }
        if self.previous.as_ref() == Some(mode_uid) {
            self.previous = None;
            active_mode_changed = true;
        }
        active_mode_changed
    }

    fn mode_activated(&mut self, mode_uid: UID) {
        self.previous = self.current.replace(mode_uid);
    }

    /// Returns whether an active Mode was cleared.
    fn clear(&mut self) -> bool {
        let active_mode_changed = self.current.take().is_some();
        let previous_mode_changed = self.previous.take().is_some();
        debug_assert!(self.current.is_none());
        debug_assert!(self.previous.is_none());
        active_mode_changed || previous_mode_changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::modes::ActiveMode;
    use crate::calibration::{CalibrationStore, FanStateMap};
    use crate::device::{ChannelInfo, ChannelKind, Device, DeviceInfo, DeviceType, SpeedOptions};
    use crate::overrides::OverridesController;
    use crate::repositories::repository::{
        DeviceLock, Repositories, RepositoriesBuilder, StubRepo,
    };
    use crate::setting::{LcdModeKind, LcdSettings, Setting, TempSource, DEFAULT_PROFILE_UID};
    use serial_test::serial;
    use tokio_util::sync::CancellationToken;

    fn devices_offering(channel_name: &str) -> (AllDevices, DeviceUID) {
        let device = device_offering(channel_name, 0);
        let device_uid = device.borrow().uid.clone();
        let devices = HashMap::from([(device_uid.clone(), device)]);
        (Rc::new(devices), device_uid)
    }

    fn device_offering(channel_name: &str, type_index: u8) -> DeviceLock {
        let mut info = DeviceInfo::default();
        info.channels.insert(
            channel_name.to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    fixed_enabled: true,
                    ..Default::default()
                }),
            },
        );
        Rc::new(RefCell::new(Device::new(
            "Test Device".to_string(),
            DeviceType::Hwmon,
            type_index,
            None,
            info,
            None,
            1.0,
        )))
    }

    fn insert_mode(controller: &ModeController) -> UID {
        insert_mode_with(controller, "fast", &fixed_speed("fan1"))
    }

    /// The setting on its channel of each device.
    fn insert_mode_with(controller: &ModeController, uid: &str, setting: &Setting) -> UID {
        let settings = HashMap::from([(setting.channel_name.clone(), setting.clone())]);
        let device_uids = controller.all_devices.keys();
        let mode = Mode {
            uid: uid.to_string(),
            name: uid.to_string(),
            all_device_settings: device_uids
                .map(|uid| (uid.clone(), settings.clone()))
                .collect(),
        };
        controller.modes.borrow_mut().insert(uid.to_string(), mode);
        uid.to_string()
    }

    fn unmanaged(channel_name: &str) -> Setting {
        Setting {
            channel_name: channel_name.to_string(),
            kind: SettingKind::Reset {
                reset_to_default: true,
            },
        }
    }

    /// A controller with no repositories: every setting that is actually applied fails, which
    /// is what makes a skipped setting distinguishable from an applied one.
    fn mode_controller(all_devices: &AllDevices, config: &Rc<Config>) -> ModeController {
        mode_controller_over(Repositories::default(), all_devices, config)
    }

    fn mode_controller_over(
        repos: Repositories,
        all_devices: &AllDevices,
        config: &Rc<Config>,
    ) -> ModeController {
        let engine = Rc::new(Engine::new(
            Rc::clone(all_devices),
            &Rc::new(repos),
            Rc::clone(config),
            Rc::new(CalibrationStore::empty()),
            Rc::new(FanStateMap::new()),
            Rc::new(OverridesController::empty()),
        ));
        ModeController {
            config: Rc::clone(config),
            all_devices: Rc::clone(all_devices),
            engine,
            modes: RefCell::new(HashMap::new()),
            mode_order: RefCell::new(Vec::new()),
            active_modes: RefCell::new(ActiveModes::new()),
            refused_channels: RefCell::new(HashMap::new()),
            mode_handle: RefCell::new(None),
            power_profiles: PowerProfiles::default(),
            config_file: StoreFile::new(paths::mode_config_file(), config.health()),
        }
    }

    /// For tests of other modules, which cannot reach the fields.
    impl ModeController {
        pub fn for_test_showing_on_lcd(
            config: &Rc<Config>,
            temp_device_uid: &str,
            temp_name: &str,
        ) -> Self {
            let (all_devices, device_uid) = devices_offering("fan1");
            let controller = mode_controller(&all_devices, config);
            let setting = lcd_showing(temp_device_uid, temp_name);
            let mode = Mode {
                uid: "lcd-mode".to_string(),
                name: "lcd-mode".to_string(),
                all_device_settings: HashMap::from([(
                    device_uid,
                    HashMap::from([(setting.channel_name.clone(), setting)]),
                )]),
            };
            controller.mode_order.borrow_mut().push(mode.uid.clone());
            controller.modes.borrow_mut().insert(mode.uid.clone(), mode);
            controller
        }
    }

    async fn clear_and_receive_broadcast(controller: &Rc<ModeController>) -> Option<ActiveMode> {
        let cancel_token = CancellationToken::new();
        let mut received = None;
        moro_local::async_scope!(|scope| -> Result<()> {
            let mode_handle = ModeHandle::new(Rc::clone(controller), cancel_token.clone(), scope);
            // Subscribe first: the handle skips broadcasts that have no receivers.
            let mut receiver = mode_handle.broadcaster().subscribe();
            controller.clear_active_modes().await;
            received = receiver.try_recv().ok();
            // Stops the actor so the scope can finish.
            cancel_token.cancel();
            Ok(())
        })
        .await
        .unwrap();
        received
    }

    fn fixed_speed(channel_name: &str) -> Setting {
        Setting {
            channel_name: channel_name.to_string(),
            kind: SettingKind::SpeedFixed { speed_fixed: 50 },
        }
    }

    fn lcd_showing(temp_device_uid: &str, temp_name: &str) -> Setting {
        Setting {
            channel_name: "lcd".to_string(),
            kind: SettingKind::Lcd {
                lcd: LcdSettings {
                    brightness: None,
                    orientation: None,
                    mode: LcdModeKind::Temp {
                        temp_source: Some(TempSource {
                            device_uid: temp_device_uid.to_string(),
                            temp_name: temp_name.to_string(),
                        }),
                    },
                },
            },
        }
    }

    #[test]
    fn missing_or_empty_mode_config_gets_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        let contents = cc_fs::test_runtime(read_or_init_mode_config(&path)).unwrap();
        assert!(validate(&contents).is_ok());
        std::fs::write(&path, "").unwrap();
        let contents = cc_fs::test_runtime(read_or_init_mode_config(&path)).unwrap();
        assert!(validate(&contents).is_ok());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }

    #[test]
    fn invalid_mode_config_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        std::fs::write(&path, [0xff, 0xfe, b'{']).unwrap();
        assert!(cc_fs::test_runtime(read_or_init_mode_config(&path)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xfe, b'{']);

        std::fs::write(&path, "{ not json").unwrap();
        let contents = cc_fs::test_runtime(read_or_init_mode_config(&path)).unwrap();
        assert!(validate(&contents).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    }

    #[test]
    fn a_mode_saves_no_fixed_speed_whose_write_is_void() {
        cc_fs::test_runtime(async {
            for is_void in [true, false] {
                let (all_devices, device_uid) = devices_offering("fan1");
                let config = Rc::new(Config::init_default_config().unwrap());
                let stub = StubRepo::new(DeviceType::Hwmon);
                stub.voiding_writes.set(is_void);
                let repos = RepositoriesBuilder {
                    hwmon: Some(Rc::new(stub)),
                    ..Default::default()
                };
                let controller = mode_controller_over(repos.build(), &all_devices, &config);
                let setting = fixed_speed("fan1");
                let applied = controller.engine.set_config_setting(&device_uid, &setting);
                assert_eq!(applied.await.is_err(), is_void);

                let mode_uid = insert_mode(&controller);
                let mode = controller.get_mode(&mode_uid).unwrap();
                let applied = controller
                    .apply_mode_to_device(&mode, &device_uid)
                    .await
                    .unwrap();

                let saved = config.get_device_settings(&device_uid).unwrap();
                assert_eq!(saved.is_empty(), is_void);
                assert_eq!(applied.settings, saved);
            }
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_mode_is_active_unless_a_channel_changed_since_it_was_applied() {
        cc_fs::test_runtime(async {
            for is_changed in [false, true] {
                let devices = [0, 1].map(|index| device_offering("fan1", index));
                let [first_uid, second_uid] = [0, 1].map(|i| devices[i].borrow().uid.clone());
                let all_devices: AllDevices = Rc::new(
                    devices
                        .into_iter()
                        .map(|device| {
                            let uid = device.borrow().uid.clone();
                            (uid, device)
                        })
                        .collect(),
                );
                let config = Rc::new(Config::init_default_config().unwrap());
                let repos = RepositoriesBuilder {
                    hwmon: Some(Rc::new(StubRepo::new(DeviceType::Hwmon))),
                    ..Default::default()
                };
                let controller = mode_controller_over(repos.build(), &all_devices, &config);
                let mode_uid = insert_mode(&controller);
                // Keeps the Mode from its second device.
                let change_in_progress = controller.engine.lock_settings(&second_uid).await;
                let change_first_device = async {
                    crate::rt::sleep(std::time::Duration::from_millis(5)).await;
                    let applied = config.get_device_settings(&first_uid).unwrap();
                    assert_eq!(applied, vec![fixed_speed("fan1")]);
                    if is_changed {
                        config.set_device_setting(&first_uid, &unmanaged("fan1"));
                    }
                    drop(change_in_progress);
                };

                let (activated, ()) =
                    futures_util::join!(controller.activate_mode(&mode_uid), change_first_device);

                assert!(activated.is_ok(), "{activated:?}");
                let active_mode = controller.get_active_modes().current_mode_uid;
                assert_eq!(active_mode, is_changed.not().then_some(mode_uid));
                let first = config.get_device_settings(&first_uid).unwrap();
                assert_eq!(first.is_empty(), is_changed);
            }
        });
    }

    fn is_external_error(result: &Result<()>) -> bool {
        let err = result.as_ref().err();
        err.and_then(|err| err.downcast_ref::<CCError>())
            .is_some_and(|err| matches!(err, CCError::ExternalError { .. }))
    }

    #[test]
    #[serial(modes_file)]
    fn a_mode_with_a_refused_speed_is_active_only_after_a_retry() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            let stub = StubRepo::new(DeviceType::Hwmon);
            let is_failing = Rc::clone(&stub.failing_writes);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let controller = mode_controller_over(repos.build(), &all_devices, &config);
            let mode_uid = insert_mode(&controller);
            controller.update_active_modes("mode-before".to_string());

            is_failing.set(true);
            let refused = controller.activate_mode(&mode_uid).await;
            assert!(is_external_error(&refused), "{refused:?}");
            assert_eq!(controller.get_active_modes().current_mode_uid, None);
            let saved = config.get_device_settings(&device_uid).unwrap();
            assert!(saved.is_empty(), "{saved:?}");

            is_failing.set(false);
            let retried = controller.activate_mode(&mode_uid).await;
            assert!(retried.is_ok(), "{retried:?}");
            let active_mode = controller.get_active_modes().current_mode_uid;
            assert_eq!(active_mode, Some(mode_uid));
            let saved = config.get_device_settings(&device_uid).unwrap();
            assert_eq!(saved, vec![fixed_speed("fan1")]);
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_partly_refused_mode_names_only_the_refused_channel() {
        cc_fs::test_runtime(async {
            let accepting = device_offering("fan1", 0);
            accepting.borrow_mut().name = "Accepting".to_string();
            let refusing = device_offering("fan1", 1);
            refusing.borrow_mut().name = "Refusing".to_string();
            refusing.borrow_mut().d_type = DeviceType::GPU;
            let [accepting_uid, refusing_uid] =
                [&accepting, &refusing].map(|device| device.borrow().uid.clone());
            let all_devices: AllDevices = Rc::new(HashMap::from([
                (accepting_uid.clone(), accepting),
                (refusing_uid.clone(), refusing),
            ]));
            let config = Rc::new(Config::init_default_config().unwrap());
            let accepting_stub = StubRepo::new(DeviceType::Hwmon);
            let accepted_writes = Rc::clone(&accepting_stub.written);
            let refusing_stub = StubRepo::new(DeviceType::GPU);
            let is_failing = Rc::clone(&refusing_stub.failing_writes);
            is_failing.set(true);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(accepting_stub)),
                gpu: Some(Rc::new(refusing_stub)),
                ..Default::default()
            };
            let controller = mode_controller_over(repos.build(), &all_devices, &config);
            let mode_uid = insert_mode(&controller);

            let refused = controller.activate_mode(&mode_uid).await;

            assert!(is_external_error(&refused), "{refused:?}");
            let message = refused.unwrap_err().to_string();
            assert!(message.contains("Refusing | fan1"), "{message}");
            assert!(message.contains("Accepting").not(), "{message}");
            let saved = config.get_device_settings(&accepting_uid).unwrap();
            assert_eq!(saved, vec![fixed_speed("fan1")]);
            let saved = config.get_device_settings(&refusing_uid).unwrap();
            assert!(saved.is_empty(), "{saved:?}");
            assert_eq!(accepted_writes.get(), 1);

            is_failing.set(false);
            controller.activate_mode(&mode_uid).await.unwrap();
            assert_eq!(accepted_writes.get(), 1, "Only what is missing is sent");
            let saved = config.get_device_settings(&refusing_uid).unwrap();
            assert_eq!(saved, vec![fixed_speed("fan1")]);
        });
    }

    #[test]
    #[serial(modes_file)]
    fn the_mode_before_a_refused_one_sends_its_setting_again() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            let stub = StubRepo::new(DeviceType::Hwmon);
            let is_failing = Rc::clone(&stub.failing_writes);
            let written = Rc::clone(&stub.written);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let controller = mode_controller_over(repos.build(), &all_devices, &config);
            let before = insert_mode(&controller);
            let faster = Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::SpeedFixed { speed_fixed: 80 },
            };
            let refused = insert_mode_with(&controller, "faster", &faster);
            controller.activate_mode(&before).await.unwrap();
            assert_eq!(written.get(), 1);

            is_failing.set(true);
            assert!(is_external_error(&controller.activate_mode(&refused).await));
            let saved = config.get_device_settings(&device_uid).unwrap();
            assert_eq!(saved, vec![fixed_speed("fan1")]);

            is_failing.set(false);
            controller.activate_mode(&before).await.unwrap();
            assert_eq!(written.get(), 2, "The refused change stopped the saved one");

            controller.active_modes.borrow_mut().clear();
            controller.activate_mode(&before).await.unwrap();
            assert_eq!(written.get(), 2, "An accepted setting is not sent again");
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_mode_with_a_refused_reset_sends_it_again_on_a_retry() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            config.set_device_setting(&device_uid, &fixed_speed("fan1"));
            let stub = StubRepo::new(DeviceType::Hwmon);
            let is_failing = Rc::clone(&stub.failing_resets);
            let resets = Rc::clone(&stub.resets);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let controller = mode_controller_over(repos.build(), &all_devices, &config);
            let mode_uid = insert_mode(&controller);
            let mode = controller.get_mode(&mode_uid).unwrap();
            let all_unmanaged = Mode {
                all_device_settings: HashMap::new(),
                ..mode
            };
            controller
                .modes
                .borrow_mut()
                .insert(mode_uid.clone(), all_unmanaged);

            is_failing.set(true);
            let refused = controller.activate_mode(&mode_uid).await;
            assert!(is_external_error(&refused), "{refused:?}");
            assert_eq!(controller.get_active_modes().current_mode_uid, None);
            // A start must not bring the old speed back.
            assert!(config.get_device_settings(&device_uid).unwrap().is_empty());

            is_failing.set(false);
            let retried = controller.activate_mode(&mode_uid).await;
            assert!(retried.is_ok(), "{retried:?}");
            assert_eq!(resets.get(), 1);
            let active_mode = controller.get_active_modes().current_mode_uid;
            assert_eq!(active_mode, Some(mode_uid.clone()));

            controller.active_modes.borrow_mut().clear();
            controller.activate_mode(&mode_uid).await.unwrap();
            assert_eq!(resets.get(), 1, "An accepted reset is not sent again");
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_refused_default_profile_is_saved_and_sent_again_on_a_retry() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            config.set_device_setting(&device_uid, &fixed_speed("fan1"));
            let stub = StubRepo::new(DeviceType::Hwmon);
            let is_failing = Rc::clone(&stub.failing_resets);
            let resets = Rc::clone(&stub.resets);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let controller = mode_controller_over(repos.build(), &all_devices, &config);
            let default_profile = Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::Profile {
                    profile_uid: DEFAULT_PROFILE_UID.to_string(),
                },
            };
            let mode_uid = insert_mode_with(&controller, "default", &default_profile);

            is_failing.set(true);
            assert!(is_external_error(
                &controller.activate_mode(&mode_uid).await
            ));
            assert_eq!(controller.get_active_modes().current_mode_uid, None);
            // A start must not bring the old speed back.
            let saved = config.get_device_settings(&device_uid).unwrap();
            assert_eq!(saved, vec![default_profile]);

            is_failing.set(false);
            controller.activate_mode(&mode_uid).await.unwrap();
            assert_eq!(resets.get(), 1);
            let active_mode = controller.get_active_modes().current_mode_uid;
            assert_eq!(active_mode, Some(mode_uid));
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_refused_channel_the_device_lost_is_not_reset_again() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            config.set_device_setting(&device_uid, &fixed_speed("fan1"));
            let stub = StubRepo::new(DeviceType::Hwmon);
            stub.failing_resets.set(true);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let controller = mode_controller_over(repos.build(), &all_devices, &config);
            let mode_uid = "all-unmanaged".to_string();
            let mode = Mode {
                uid: mode_uid.clone(),
                name: mode_uid.clone(),
                all_device_settings: HashMap::new(),
            };
            controller.modes.borrow_mut().insert(mode_uid.clone(), mode);
            let refused = controller.activate_mode(&mode_uid).await;
            assert!(is_external_error(&refused), "{refused:?}");
            assert!(controller.refused_channels_of(&device_uid).contains("fan1"));

            all_devices[&device_uid]
                .borrow_mut()
                .info
                .channels
                .remove("fan1");
            let activated = controller.activate_mode(&mode_uid).await;

            assert!(activated.is_ok(), "{activated:?}");
            assert!(controller.refused_channels_of(&device_uid).is_empty());
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_channel_the_device_lacks_keeps_no_mode_from_being_active() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan2");
            let config = Rc::new(Config::init_default_config().unwrap());
            config.set_device_setting(&device_uid, &fixed_speed("gone"));
            let stub = StubRepo::new(DeviceType::Hwmon);
            stub.failing_writes.set(true);
            stub.failing_resets.set(true);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let controller = mode_controller_over(repos.build(), &all_devices, &config);
            let mode_uid = insert_mode(&controller);

            let activated = controller.activate_mode(&mode_uid).await;

            assert!(activated.is_ok(), "{activated:?}");
            let active_mode = controller.get_active_modes().current_mode_uid;
            assert_eq!(active_mode, Some(mode_uid));
        });
    }

    #[test]
    fn a_start_applies_the_settings_saved_by_the_change_before_it() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            config.set_device_setting(&device_uid, &fixed_speed("fan1"));
            let stub = StubRepo::new(DeviceType::Hwmon);
            let written = Rc::clone(&stub.written);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let controller = mode_controller_over(repos.build(), &all_devices, &config);
            let change_in_progress = controller.engine.lock_settings(&device_uid).await;
            let end_change = async {
                crate::rt::sleep(std::time::Duration::from_millis(5)).await;
                config.set_device_setting(&device_uid, &unmanaged("fan1"));
                drop(change_in_progress);
            };

            let (is_successful, ()) = futures_util::join!(
                controller.apply_saved_device_settings(&device_uid),
                end_change
            );

            assert!(is_successful);
            assert_eq!(written.get(), 0);
        });
    }

    #[test]
    #[serial(modes_file)]
    fn deleting_a_custom_sensor_strips_its_lcd_settings_from_modes() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            let controller = mode_controller(&all_devices, &config);
            let insert_mode = |uid: &str, settings: Vec<Setting>| {
                let channel_settings = settings
                    .into_iter()
                    .map(|setting| (setting.channel_name.clone(), setting))
                    .collect();
                controller.modes.borrow_mut().insert(
                    uid.to_string(),
                    Mode {
                        uid: uid.to_string(),
                        name: uid.to_string(),
                        all_device_settings: HashMap::from([(
                            device_uid.clone(),
                            channel_settings,
                        )]),
                    },
                );
            };
            insert_mode(
                "with-fan",
                vec![fixed_speed("fan1"), lcd_showing("cs", "sensor1")],
            );
            insert_mode("lcd-only", vec![lcd_showing("cs", "sensor1")]);
            insert_mode("other-device", vec![lcd_showing(&device_uid, "sensor1")]);

            controller
                .custom_sensor_deleted("cs", "sensor1")
                .await
                .unwrap();

            let modes = controller.modes.borrow();
            let with_fan = &modes["with-fan"].all_device_settings[&device_uid];
            assert!(with_fan.contains_key("fan1"), "Other settings are kept");
            assert!(with_fan.contains_key("lcd").not());
            assert!(
                modes["lcd-only"].all_device_settings.is_empty(),
                "A device left without settings is dropped from the Mode"
            );
            let other_device = &modes["other-device"].all_device_settings[&device_uid];
            assert!(other_device.contains_key("lcd"));
        });
    }

    #[test]
    #[serial(modes_file)]
    fn deleting_a_mode_prunes_its_power_profile_mapping() {
        cc_fs::test_runtime(async {
            let (all_devices, _) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            let controller = mode_controller(&all_devices, &config);
            let deleted = "mode-to-delete".to_string();
            let kept = "mode-to-keep".to_string();
            for mode_uid in [&deleted, &kept] {
                controller.modes.borrow_mut().insert(
                    mode_uid.clone(),
                    Mode {
                        uid: mode_uid.clone(),
                        name: mode_uid.clone(),
                        all_device_settings: HashMap::new(),
                    },
                );
                controller.mode_order.borrow_mut().push(mode_uid.clone());
            }
            let mapping = HashMap::from([
                ("performance".to_string(), deleted.clone()),
                ("balanced".to_string(), kept.clone()),
            ]);
            config.set_power_profile_modes(&mapping);
            controller.power_profiles.set_modes(mapping);

            controller.delete_mode(&deleted).await.unwrap();

            let persisted = config.get_power_profile_modes();
            assert_eq!(
                persisted.get("performance"),
                None,
                "The mapping to the deleted Mode is gone"
            );
            assert_eq!(
                persisted.get("balanced"),
                Some(&kept),
                "Mappings to surviving Modes are untouched"
            );
            assert_eq!(
                controller.power_profiles.mode_for("performance"),
                None,
                "The listener must not act on the pruned mapping"
            );
            assert_eq!(controller.power_profiles.mode_for("balanced"), Some(kept));
        });
    }

    #[test]
    #[serial(modes_file)]
    fn deleting_an_unmapped_mode_leaves_the_mapping_alone() {
        cc_fs::test_runtime(async {
            let (all_devices, _) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            let controller = mode_controller(&all_devices, &config);
            let unmapped = "unmapped-mode".to_string();
            controller.modes.borrow_mut().insert(
                unmapped.clone(),
                Mode {
                    uid: unmapped.clone(),
                    name: unmapped.clone(),
                    all_device_settings: HashMap::new(),
                },
            );
            controller.mode_order.borrow_mut().push(unmapped.clone());
            let mapping = HashMap::from([("balanced".to_string(), "another-mode".to_string())]);
            config.set_power_profile_modes(&mapping);

            controller.delete_mode(&unmapped).await.unwrap();

            assert_eq!(config.get_power_profile_modes(), mapping);
        });
    }

    /// A saved order hides every Mode it leaves out, so it must be a permutation.
    #[test]
    #[serial(modes_file)]
    fn update_mode_order_rejects_duplicates_and_unknown_uids() {
        cc_fs::test_runtime(async {
            let (all_devices, _) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            let controller = mode_controller(&all_devices, &config);
            for mode_uid in ["a", "b", "c"] {
                controller.modes.borrow_mut().insert(
                    mode_uid.to_string(),
                    Mode {
                        uid: mode_uid.to_string(),
                        name: mode_uid.to_string(),
                        all_device_settings: HashMap::new(),
                    },
                );
                controller
                    .mode_order
                    .borrow_mut()
                    .push(mode_uid.to_string());
            }
            let order = |uids: [&str; 3]| uids.map(str::to_string).to_vec();

            let duplicate = controller.update_mode_order(order(["a", "a", "b"])).await;
            let unknown = controller.update_mode_order(order(["a", "b", "d"])).await;

            assert!(duplicate.is_err());
            assert!(unknown.is_err());
            assert_eq!(*controller.mode_order.borrow(), order(["a", "b", "c"]));
            controller
                .update_mode_order(order(["c", "a", "b"]))
                .await
                .unwrap();
            assert_eq!(*controller.mode_order.borrow(), order(["c", "a", "b"]));
        });
    }

    #[test]
    fn active_modes_clear_reports_whether_anything_changed() {
        let mut active_modes = ActiveModes::new();
        assert!(active_modes.clear().not(), "An empty state is unchanged");
        assert!(active_modes.current.is_none());
        assert!(active_modes.previous.is_none());

        let cases = [
            (Some("current".to_string()), None),
            (None, Some("previous".to_string())),
            (Some("current".to_string()), Some("previous".to_string())),
        ];
        for (current, previous) in cases {
            let mut active_modes = ActiveModes { current, previous };
            assert!(active_modes.clear(), "A set Mode is a change");
            assert!(active_modes.current.is_none());
            assert!(active_modes.previous.is_none());
            assert!(active_modes.clear().not(), "A second clear is a no-op");
        }
    }

    #[test]
    #[serial(modes_file)]
    fn clearing_without_an_active_mode_is_silent() {
        cc_fs::test_runtime(async {
            let (all_devices, _) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            let controller = Rc::new(mode_controller(&all_devices, &config));
            let sentinel = "sentinel: not written by the daemon";
            std::fs::write(paths::mode_config_file(), sentinel).unwrap();

            let received = clear_and_receive_broadcast(&controller).await;

            assert!(received.is_none(), "No broadcast for a no-op clear");
            let contents = std::fs::read_to_string(paths::mode_config_file()).unwrap();
            // The next test loads this file.
            std::fs::remove_file(paths::mode_config_file()).unwrap();
            assert_eq!(contents, sentinel, "The Modes file is not rewritten");
        });
    }

    #[test]
    fn invalid_mode_config_starts_empty_and_is_never_saved_over() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("modes.json");
            std::fs::write(&path, "{ not json").unwrap();
            let health = crate::config_validate::check_health(dir.path()).await;
            let (all_devices, _) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            let mut controller = mode_controller(&all_devices, &config);
            controller.config_file = StoreFile::new(&path, &health);

            controller.fill_data_from_mode_config_file().await.unwrap();

            assert!(controller.modes.borrow().is_empty());
            let err = controller.save_modes_data().await.unwrap_err();
            assert!(matches!(
                err.downcast_ref::<CCError>(),
                Some(CCError::ConfigFileInvalid { .. })
            ));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
        });
    }

    #[test]
    #[serial(modes_file)]
    fn clearing_an_active_mode_saves_and_broadcasts() {
        cc_fs::test_runtime(async {
            let (all_devices, _) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            let controller = Rc::new(mode_controller(&all_devices, &config));
            controller.update_active_modes("active-mode".to_string());
            std::fs::write(paths::mode_config_file(), "sentinel").unwrap();

            let received = clear_and_receive_broadcast(&controller).await;

            let active_mode = received.expect("Clearing an active Mode is broadcast");
            assert!(active_mode.uid.is_none());
            assert!(active_mode.name.is_none());
            assert!(active_mode.previous_uid.is_none());
            let contents = std::fs::read_to_string(paths::mode_config_file()).unwrap();
            let saved: ModeConfigFile = serde_json::from_str(&contents).unwrap();
            assert!(saved.current_active_mode.is_none());
            assert!(saved.previous_active_mode.is_none());
        });
    }

    #[test]
    fn channel_availability_follows_the_device_info() {
        let (all_devices, device_uid) = devices_offering("fan1");
        assert!(channel_is_available(&all_devices, &device_uid, "fan1"));
        assert!(channel_is_available(&all_devices, &device_uid, "fan8").not());
        assert!(channel_is_available(&all_devices, &"unknown".to_string(), "fan1").not());
    }

    #[test]
    /// Skipped instead of failing, so that boot does not log an error and does not clear the
    /// active modes.
    fn saved_setting_for_a_missing_channel_is_skipped() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            config.set_device_setting(&device_uid, &fixed_speed("fan8"));
            let controller = mode_controller(&all_devices, &config);

            let all_successful =
                moro_local::async_scope!(|scope| controller.apply_all_saved_device_settings(scope))
                    .await;

            assert!(all_successful.get());
        });
    }

    #[test]
    #[serial(modes_file)]
    /// The saved setting would fail to apply without a repository, so success means nothing was
    /// applied. A failure would also end the active Mode.
    fn safe_mode_applies_no_saved_settings() {
        use crate::config_health::{ConfigHealth, FileClass, FileProblem};
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let health = ConfigHealth::new(vec![FileProblem {
                name: "calibrations.json".to_string(),
                path: paths::config_dir().join("unused-calibrations.json"),
                class: FileClass::Control,
                error: "broken".to_string(),
            }]);
            assert!(health.safe_mode());
            let config = Rc::new(Config::init_default_config().unwrap().with_health(health));
            config.set_device_setting(&device_uid, &fixed_speed("fan1"));
            let controller = mode_controller(&all_devices, &config);

            let all_successful =
                moro_local::async_scope!(|scope| controller.apply_all_saved_device_settings(scope))
                    .await;
            controller.update_active_modes("active-mode".to_string());
            controller
                .reapply_saved_settings(&device_uid, &[fixed_speed("fan1")])
                .await;

            assert!(all_successful.get());
            let active_modes = controller.get_active_modes();
            assert_eq!(
                active_modes.current_mode_uid.as_deref(),
                Some("active-mode")
            );
        });
    }

    #[test]
    fn saved_setting_for_an_offered_channel_is_still_applied() {
        cc_fs::test_runtime(async {
            let (all_devices, device_uid) = devices_offering("fan1");
            let config = Rc::new(Config::init_default_config().unwrap());
            config.set_device_setting(&device_uid, &fixed_speed("fan1"));
            let controller = mode_controller(&all_devices, &config);

            let all_successful =
                moro_local::async_scope!(|scope| controller.apply_all_saved_device_settings(scope))
                    .await;

            // No repository is registered, so applying it fails.
            assert!(all_successful.get().not());
        });
    }
}

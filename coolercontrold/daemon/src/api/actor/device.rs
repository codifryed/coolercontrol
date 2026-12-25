// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later
use crate::api::actor::{run_api_actor, ApiActor};
use crate::api::devices::DeviceDto;
use crate::api::CCError;
use crate::cc_fs;
use crate::config::Config;
use crate::device::{ChannelAttribute, ChannelName, DeviceUID, Duty};
use crate::engine::main::Engine;
use crate::events::amd_gpu_overdrive::{
    AmdGpuOverdriveHandle, AmdGpuOverdrivePlan, AmdGpuOverdriveStatus, OverdriveAction,
};
use crate::events::notifier::NotificationHandle;
use crate::modes::{channel_is_available, ModeController};
use crate::overrides::OverridesController;
use crate::repositories::gpu::amd_overdrive::OverdriveSetup;
use crate::setting::{
    LcdModeKind, LcdModeName, LcdSettings, LightingSettings, ProfileUID, Setting, SettingKind,
};
use crate::AllDevices;
use anyhow::Result;
use log::{debug, error, info};
use mime::Mime;
use moro_local::Scope;
use std::ops::{Deref, Not};
use std::rc::Rc;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

struct DeviceActor {
    receiver: mpsc::Receiver<DeviceMessage>,
    all_devices: AllDevices,
    engine: Rc<Engine>,
    modes_controller: Rc<ModeController>,
    config: Rc<Config>,
    overrides: Rc<OverridesController>,
    overdrive: OverdriveSetup,
}

enum DeviceMessage {
    FanControlToggleSet {
        device_uid: DeviceUID,
        enable: bool,
        respond_to: oneshot::Sender<Result<()>>,
    },
    AmdGpuOverdriveEnable {
        rebuild: bool,
        respond_to: oneshot::Sender<Result<AmdGpuOverdriveStatus>>,
    },
    AmdGpuOverdriveDisable {
        respond_to: oneshot::Sender<Result<AmdGpuOverdriveStatus>>,
    },
    AmdGpuOverdrivePlan {
        action: OverdriveAction,
        respond_to: oneshot::Sender<Result<AmdGpuOverdrivePlan>>,
    },
    AmdGpuOverdriveGet {
        respond_to: oneshot::Sender<AmdGpuOverdriveStatus>,
    },
    DevicesGet {
        respond_to: oneshot::Sender<Result<Vec<DeviceDto>>>,
    },
    DeviceImageGet {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        respond_to: oneshot::Sender<Result<(Mime, Vec<u8>)>>,
    },
    DeviceChannelAttributesGet {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        respond_to: oneshot::Sender<Result<Vec<ChannelAttribute>>>,
    },
    DeviceImageProcess {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        files: Vec<(Mime, Vec<u8>)>,
        respond_to: oneshot::Sender<Result<(Mime, Vec<u8>)>>,
    },
    DeviceImageUpdate {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        mode: LcdModeName,
        brightness: Option<u8>,
        orientation: Option<u16>,
        files: Vec<(Mime, Vec<u8>)>,
        log_success: bool,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeviceSettingsGet {
        device_uid: DeviceUID,
        respond_to: oneshot::Sender<Result<Vec<Setting>>>,
    },
    DeviceSettingManual {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        duty: Duty,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeviceSettingProfile {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        profile_uid: ProfileUID,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeviceSettingLCD {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        lcd_settings: LcdSettings,
        log_success: bool,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeviceSettingLighting {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        lighting_settings: LightingSettings,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeviceSettingPWMMode {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        pwm_mode: u8,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeviceSettingReset {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeviceAseTekType {
        device_uid: DeviceUID,
        is_legacy690: bool,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeviceSetLCDShutdownImage {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        mode: LcdModeName,
        brightness: Option<u8>,
        orientation: Option<u16>,
        files: Vec<(Mime, Vec<u8>)>,
        respond_to: oneshot::Sender<Result<()>>,
    },
    DeviceClearLCDShutdownImage {
        device_uid: DeviceUID,
        channel_name: ChannelName,
        respond_to: oneshot::Sender<Result<()>>,
    },
}

impl DeviceActor {
    pub fn new(
        receiver: mpsc::Receiver<DeviceMessage>,
        all_devices: AllDevices,
        engine: Rc<Engine>,
        modes_controller: Rc<ModeController>,
        config: Rc<Config>,
        overrides: Rc<OverridesController>,
        overdrive: OverdriveSetup,
    ) -> Self {
        Self {
            receiver,
            all_devices,
            engine,
            modes_controller,
            config,
            overrides,
            overdrive,
        }
    }

    /// Fan control that is off leaves every fan of the device Unmanaged, as its driver would refuse
    /// the saved speeds. While it is on they are applied again: a `ThinkPad` fan runs on automatic
    /// after its driver loads, and a failed switch-off may have handed fans back. Where turning it
    /// on needs a daemon restart, the restart applies them.
    ///
    /// Profiles run on until the option is known to be off, so that no failure leaves a fan at its
    /// last duty with nothing to drive it.
    async fn set_fan_control_toggle(&self, device_uid: &DeviceUID, enable: bool) -> Result<()> {
        let last_known = self.engine.fan_control_toggle(device_uid)?;
        let _settings_lock = self.engine.lock_settings(device_uid).await;
        let mut driven_fans = self.config.get_device_settings(device_uid)?;
        driven_fans.retain(|setting| {
            matches!(
                setting.kind,
                SettingKind::SpeedFixed { .. } | SettingKind::Profile { .. }
            )
        });
        let (is_on, is_untouched, result) =
            match self.engine.set_fan_control_toggle(device_uid, enable).await {
                Ok(change) => (change.toggle.is_on, false, change.result),
                Err(err) => (last_known.is_on, true, Err(err)),
            };
        if is_on {
            let waits_for_restart = enable && last_known.needs_daemon_restart;
            if is_untouched || waits_for_restart {
                return result;
            }
            // A running Profile needs no takeover, which could fail and clear the Mode.
            driven_fans.retain(|fan| {
                let is_running = self.engine.resume_profile(device_uid, &fan.channel_name);
                is_running.not()
            });
            self.modes_controller
                .reapply_saved_settings(device_uid, &driven_fans)
                .await;
            return result;
        }
        if enable {
            return result;
        }
        for fan in &driven_fans {
            self.engine.stop_driving(device_uid, &fan.channel_name);
        }
        let saved = self.save_as_unmanaged(device_uid, driven_fans).await;
        result.and(saved)
    }

    /// Saved once for all fans, so a failed save leaves none of them with a speed its driver
    /// refuses.
    async fn save_as_unmanaged(&self, device_uid: &DeviceUID, fans: Vec<Setting>) -> Result<()> {
        let mut is_changed = false;
        for fan in fans {
            let unmanaged = Setting {
                channel_name: fan.channel_name,
                kind: SettingKind::Reset {
                    reset_to_default: true,
                },
            };
            if self
                .config
                .is_device_setting_changed(device_uid, &unmanaged)
            {
                self.config.set_device_setting(device_uid, &unmanaged);
                is_changed = true;
            }
        }
        if is_changed.not() {
            return Ok(());
        }
        self.modes_controller.clear_active_modes().await;
        self.config.save_config_file().await
    }

    /// Re-applying the saved setting keeps the Mode active.
    async fn save_setting_if_changed(
        &self,
        device_uid: &DeviceUID,
        setting: &Setting,
    ) -> Result<()> {
        if self
            .config
            .is_device_setting_changed(device_uid, setting)
            .not()
        {
            return Ok(());
        }
        self.config.set_device_setting(device_uid, setting);
        self.modes_controller.clear_active_modes().await;
        self.config.save_config_file().await
    }

    /// Saves an Unmanaged choice even when its hand-back write failed, as Modes do. The channel
    /// stays taken, so shutdown tries the hand-back again, and the next start does not bring back
    /// the old Profile. The error is still returned. A channel the device lacks is not saved.
    async fn save_after_hand_back(
        &self,
        device_uid: &DeviceUID,
        setting: &Setting,
        hand_back: Result<()>,
    ) -> Result<()> {
        let Err(hand_back_err) = hand_back else {
            return self.save_setting_if_changed(device_uid, setting).await;
        };
        if channel_is_available(&self.all_devices, device_uid, &setting.channel_name).not() {
            return Err(hand_back_err);
        }
        if let Err(save_err) = self.save_setting_if_changed(device_uid, setting).await {
            error!("Unable to save the Unmanaged setting after a failed hand-back: {save_err}");
        }
        Err(hand_back_err)
    }

    /// The answer alone would leave a device's refusal out of the log.
    fn log_profile_failure(&self, device_uid: &DeviceUID, channel_name: &str, err: &anyhow::Error) {
        if is_expected_refusal(err).not() {
            error!(
                "Error applying a Profile to {}: {err}",
                self.engine.log_device_channel(device_uid, channel_name)
            );
        }
    }

    /// A setting names its device and channel in the request path, so one that is not there
    /// is the client's mistake. Checked before the engine runs, which would answer a 500.
    fn verify_channel_available(&self, device_uid: &DeviceUID, channel_name: &str) -> Result<()> {
        if channel_is_available(&self.all_devices, device_uid, channel_name) {
            return Ok(());
        }
        Err(CCError::NotFound {
            msg: format!("No channel {channel_name} on device {device_uid}"),
        }
        .into())
    }

    /// A `log=false` LCD write comes from an external tool pushing frames. It owns the screen
    /// but is never saved, so the user's own setting survives and their Mode stays active.
    async fn save_lcd_setting(
        &self,
        device_uid: &DeviceUID,
        setting: &Setting,
        log_success: bool,
    ) -> Result<()> {
        if log_success.not() {
            return Ok(());
        }
        self.save_setting_if_changed(device_uid, setting).await
    }
}

/// A refusal is an expected answer, which the UI shows and `CCError` logs at debug.
fn is_expected_refusal(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<CCError>(),
        Some(CCError::Conflict { .. } | CCError::UserError { .. })
    )
}

fn log_overdrive_failure(doing: &str, err: &anyhow::Error) {
    if is_expected_refusal(err) {
        debug!("Refused {doing} AMD GPU overdrive: {err}");
    } else {
        error!("Error {doing} AMD GPU overdrive: {err}");
    }
}

impl ApiActor<DeviceMessage> for DeviceActor {
    fn name(&self) -> &'static str {
        "DeviceActor"
    }

    fn receiver(&mut self) -> &mut mpsc::Receiver<DeviceMessage> {
        &mut self.receiver
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_message(&mut self, msg: DeviceMessage) {
        match msg {
            DeviceMessage::FanControlToggleSet {
                device_uid,
                enable,
                respond_to,
            } => {
                let response = self.set_fan_control_toggle(&device_uid, enable).await;
                let _ = respond_to.send(response);
            }
            DeviceMessage::AmdGpuOverdriveEnable {
                rebuild,
                respond_to,
            } => {
                let response = self
                    .overdrive
                    .enable(rebuild)
                    .await
                    .inspect(|status| info!("AMD GPU overdrive enable: {:?}", status.state))
                    .inspect_err(|err| log_overdrive_failure("enabling", err));
                let _ = respond_to.send(response);
            }
            DeviceMessage::AmdGpuOverdriveDisable { respond_to } => {
                let response = self
                    .overdrive
                    .disable()
                    .await
                    .inspect(|status| info!("AMD GPU overdrive disable: {:?}", status.state))
                    .inspect_err(|err| log_overdrive_failure("disabling", err));
                let _ = respond_to.send(response);
            }
            DeviceMessage::AmdGpuOverdrivePlan { action, respond_to } => {
                let _ = respond_to.send(self.overdrive.plan(action).await);
            }
            DeviceMessage::AmdGpuOverdriveGet { respond_to } => {
                let _ = respond_to.send(self.overdrive.status().await);
            }
            DeviceMessage::DevicesGet { respond_to } => {
                let mut all_devices = Vec::new();
                for device in self.all_devices.values() {
                    all_devices.push(device.borrow().deref().into());
                }
                apply_name_overrides(&self.overrides, &mut all_devices);
                let _ = respond_to.send(Ok(all_devices));
            }
            DeviceMessage::DeviceImageGet {
                device_uid,
                channel_name,
                respond_to,
            } => {
                let response = self.engine.get_lcd_image(&device_uid, &channel_name).await;
                let _ = respond_to.send(response);
            }
            DeviceMessage::DeviceChannelAttributesGet {
                device_uid,
                channel_name,
                respond_to,
            } => {
                let response = self
                    .engine
                    .channel_attributes(&device_uid, &channel_name)
                    .await;
                let _ = respond_to.send(response);
            }
            DeviceMessage::DeviceImageProcess {
                device_uid,
                channel_name,
                mut files,
                respond_to,
            } => {
                let response = self
                    .engine
                    .process_lcd_image(&device_uid, &channel_name, &mut files)
                    .await;
                let _ = respond_to.send(response);
            }
            DeviceMessage::DeviceImageUpdate {
                device_uid,
                channel_name,
                mode,
                brightness,
                orientation,
                mut files,
                log_success,
                respond_to,
            } => {
                let result = async {
                    let processed_image_data = self
                        .engine
                        .process_lcd_image(&device_uid, &channel_name, &mut files)
                        .await?;
                    let image_path = self
                        .engine
                        .save_lcd_image(
                            &device_uid,
                            &channel_name,
                            &processed_image_data.0,
                            processed_image_data.1,
                        )
                        .await?;
                    let lcd_settings = LcdSettings {
                        brightness,
                        orientation,
                        mode: LcdModeKind::from_name(mode, Some(image_path), None, None),
                    };
                    let _settings_lock = self.engine.lock_settings(&device_uid).await;
                    self.engine
                        .set_lcd(
                            &device_uid,
                            channel_name.as_str(),
                            &lcd_settings,
                            log_success,
                        )
                        .await?;
                    let config_setting = Setting {
                        channel_name,
                        kind: SettingKind::Lcd { lcd: lcd_settings },
                    };
                    self.save_setting_if_changed(&device_uid, &config_setting)
                        .await
                }
                .await;
                let _ = respond_to.send(result);
            }
            DeviceMessage::DeviceSettingsGet {
                device_uid,
                respond_to,
            } => {
                let response = self.config.get_device_settings(&device_uid);
                let _ = respond_to.send(response);
            }
            DeviceMessage::DeviceSettingManual {
                device_uid,
                channel_name,
                duty,
                respond_to,
            } => {
                let result = async {
                    self.verify_channel_available(&device_uid, &channel_name)?;
                    let _settings_lock = self.engine.lock_settings(&device_uid).await;
                    self.engine
                        .set_fixed_speed(&device_uid, &channel_name, duty)
                        .await?;
                    let config_settings = Setting {
                        channel_name,
                        kind: SettingKind::SpeedFixed { speed_fixed: duty },
                    };
                    self.save_setting_if_changed(&device_uid, &config_settings)
                        .await
                }
                .await;
                let _ = respond_to.send(result);
            }
            DeviceMessage::DeviceSettingProfile {
                device_uid,
                channel_name,
                profile_uid,
                respond_to,
            } => {
                let result = async {
                    self.verify_channel_available(&device_uid, &channel_name)?;
                    let _settings_lock = self.engine.lock_settings(&device_uid).await;
                    let applied = self
                        .engine
                        .set_profile(&device_uid, &channel_name, &profile_uid)
                        .await;
                    if let Err(err) = &applied {
                        self.log_profile_failure(&device_uid, &channel_name, err);
                    }
                    if applied.is_err() && self.config.is_default_profile(&profile_uid).await.not()
                    {
                        return applied;
                    }
                    let config_setting = Setting {
                        channel_name,
                        kind: SettingKind::Profile { profile_uid },
                    };
                    self.save_after_hand_back(&device_uid, &config_setting, applied)
                        .await
                }
                .await;
                let _ = respond_to.send(result);
            }
            DeviceMessage::DeviceSettingLCD {
                device_uid,
                channel_name,
                lcd_settings,
                log_success,
                respond_to,
            } => {
                let result = async {
                    self.verify_channel_available(&device_uid, &channel_name)?;
                    // An external tool's frame is not saved, so it needs no lock. It can still wait
                    // for one, behind an earlier message to this actor.
                    let _settings_lock = if log_success {
                        self.engine.lock_settings(&device_uid).await
                    } else {
                        None
                    };
                    self.engine
                        .set_lcd(&device_uid, &channel_name, &lcd_settings, log_success)
                        .await?;
                    let config_setting = Setting {
                        channel_name,
                        kind: SettingKind::Lcd { lcd: lcd_settings },
                    };
                    self.save_lcd_setting(&device_uid, &config_setting, log_success)
                        .await
                }
                .await;
                let _ = respond_to.send(result);
            }
            DeviceMessage::DeviceSettingLighting {
                device_uid,
                channel_name,
                lighting_settings,
                respond_to,
            } => {
                let result = async {
                    self.verify_channel_available(&device_uid, &channel_name)?;
                    let _settings_lock = self.engine.lock_settings(&device_uid).await;
                    self.engine
                        .set_lighting(&device_uid, &channel_name, &lighting_settings)
                        .await?;
                    let config_setting = Setting {
                        channel_name,
                        kind: SettingKind::Lighting {
                            lighting: lighting_settings,
                        },
                    };
                    self.save_setting_if_changed(&device_uid, &config_setting)
                        .await
                }
                .await;
                let _ = respond_to.send(result);
            }
            #[allow(unused)]
            DeviceMessage::DeviceSettingPWMMode {
                device_uid,
                channel_name,
                pwm_mode,
                respond_to,
            } => {
                let result = Err(CCError::UserError {
                    msg: "This feature is not currently supported".to_string(),
                }
                .into());
                let _ = respond_to.send(result);
            }
            DeviceMessage::DeviceSettingReset {
                device_uid,
                channel_name,
                respond_to,
            } => {
                let result = async {
                    self.verify_channel_available(&device_uid, &channel_name)?;
                    let _settings_lock = self.engine.lock_settings(&device_uid).await;
                    let applied = self.engine.set_reset(&device_uid, &channel_name).await;
                    let config_setting = Setting {
                        channel_name,
                        kind: SettingKind::Reset {
                            reset_to_default: true,
                        },
                    };
                    self.save_after_hand_back(&device_uid, &config_setting, applied)
                        .await
                }
                .await;
                let _ = respond_to.send(result);
            }
            DeviceMessage::DeviceAseTekType {
                device_uid,
                is_legacy690,
                respond_to,
            } => {
                let result = async {
                    self.config.set_legacy690_id(&device_uid, is_legacy690);
                    self.config.save_config_file().await?;
                    // Legacy690Lc devices still require a restart of the daemon.
                    if let Some(device) = self.all_devices.get(&device_uid) {
                        if device.borrow().lc_info.is_some() {
                            device.borrow_mut().lc_info.as_mut().unwrap().unknown_asetek = false;
                        }
                    }
                    Ok(())
                }
                .await;
                let _ = respond_to.send(result);
            }
            DeviceMessage::DeviceSetLCDShutdownImage {
                device_uid,
                channel_name,
                mode,
                brightness,
                orientation,
                mut files,
                respond_to,
            } => {
                let result = async {
                    let (content_type, file_data) = self
                        .engine
                        .process_lcd_image(&device_uid, &channel_name, &mut files)
                        .await?;
                    let image_path = self
                        .engine
                        .save_lcd_shutdown_image(
                            &device_uid,
                            &channel_name,
                            &content_type,
                            file_data,
                        )
                        .await?;
                    let lcd_settings = LcdSettings {
                        brightness,
                        orientation,
                        mode: LcdModeKind::from_name(mode, Some(image_path), None, None),
                    };
                    self.config
                        .set_lcd_shutdown_setting(&device_uid, &channel_name, &lcd_settings);
                    self.config.save_config_file().await
                }
                .await;
                let _ = respond_to.send(result);
            }
            DeviceMessage::DeviceClearLCDShutdownImage {
                device_uid,
                channel_name,
                respond_to,
            } => {
                let result = async {
                    if let Ok(settings) = self.config.get_all_lcd_shutdown_settings() {
                        for (uid, ch, lcd) in settings {
                            if uid == device_uid && ch == channel_name {
                                if let Some(path) = lcd.image_file_processed() {
                                    let _ = cc_fs::remove_file(std::path::Path::new(path)).await;
                                }
                                break;
                            }
                        }
                    }
                    self.config
                        .remove_lcd_shutdown_setting(&device_uid, &channel_name);
                    self.config.save_config_file().await
                }
                .await;
                let _ = respond_to.send(result);
            }
        }
    }
}

#[derive(Clone)]
pub struct DeviceHandle {
    sender: mpsc::Sender<DeviceMessage>,
}

impl DeviceHandle {
    pub fn new<'s>(
        all_devices: AllDevices,
        engine: Rc<Engine>,
        modes_controller: Rc<ModeController>,
        config: Rc<Config>,
        overrides: Rc<OverridesController>,
        overdrive_handle: AmdGpuOverdriveHandle,
        notification_handle: NotificationHandle,
        cancel_token: CancellationToken,
        main_scope: &'s Scope<'s, 's, Result<()>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(10);
        let overdrive = OverdriveSetup::new(overdrive_handle, notification_handle);
        let actor = DeviceActor::new(
            receiver,
            all_devices,
            engine,
            modes_controller,
            config,
            overrides,
            overdrive,
        );
        main_scope.spawn(run_api_actor(actor, cancel_token));
        Self { sender }
    }

    pub async fn set_fan_control_toggle(&self, device_uid: DeviceUID, enable: bool) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::FanControlToggleSet {
            device_uid,
            enable,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn amd_gpu_overdrive_enable(&self, rebuild: bool) -> Result<AmdGpuOverdriveStatus> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::AmdGpuOverdriveEnable {
            rebuild,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn amd_gpu_overdrive_disable(&self) -> Result<AmdGpuOverdriveStatus> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::AmdGpuOverdriveDisable { respond_to: tx };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn amd_gpu_overdrive_plan(
        &self,
        action: OverdriveAction,
    ) -> Result<AmdGpuOverdrivePlan> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::AmdGpuOverdrivePlan {
            action,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn amd_gpu_overdrive_get(&self) -> Result<AmdGpuOverdriveStatus> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::AmdGpuOverdriveGet { respond_to: tx };
        let _ = self.sender.send(msg).await;
        Ok(rx.await?)
    }

    pub async fn devices_get(&self) -> Result<Vec<DeviceDto>> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DevicesGet { respond_to: tx };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_image_get(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
    ) -> Result<(Mime, Vec<u8>)> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceImageGet {
            device_uid,
            channel_name,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_channel_attributes_get(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
    ) -> Result<Vec<ChannelAttribute>> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceChannelAttributesGet {
            device_uid,
            channel_name,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_image_process(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
        files: Vec<(Mime, Vec<u8>)>,
    ) -> Result<(Mime, Vec<u8>)> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceImageProcess {
            device_uid,
            channel_name,
            files,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_image_update(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
        mode: LcdModeName,
        brightness: Option<u8>,
        orientation: Option<u16>,
        files: Vec<(Mime, Vec<u8>)>,
        log_success: bool,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceImageUpdate {
            device_uid,
            channel_name,
            mode,
            brightness,
            orientation,
            files,
            log_success,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_settings_get(&self, device_uid: DeviceUID) -> Result<Vec<Setting>> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceSettingsGet {
            device_uid,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_setting_manual(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
        duty: Duty,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceSettingManual {
            device_uid,
            channel_name,
            duty,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_setting_profile(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
        profile_uid: ProfileUID,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceSettingProfile {
            device_uid,
            channel_name,
            profile_uid,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_setting_lcd(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
        lcd_settings: LcdSettings,
        log_success: bool,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceSettingLCD {
            device_uid,
            channel_name,
            lcd_settings,
            log_success,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_setting_lighting(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
        lighting_settings: LightingSettings,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceSettingLighting {
            device_uid,
            channel_name,
            lighting_settings,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_setting_pwm_mode(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
        pwm_mode: u8,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceSettingPWMMode {
            device_uid,
            channel_name,
            pwm_mode,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_setting_reset(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceSettingReset {
            device_uid,
            channel_name,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_asetek_type(
        &self,
        device_uid: DeviceUID,
        is_legacy690: bool,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceAseTekType {
            device_uid,
            is_legacy690,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_set_lcd_shutdown_image(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
        mode: LcdModeName,
        brightness: Option<u8>,
        orientation: Option<u16>,
        files: Vec<(Mime, Vec<u8>)>,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceSetLCDShutdownImage {
            device_uid,
            channel_name,
            mode,
            brightness,
            orientation,
            files,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }

    pub async fn device_clear_lcd_shutdown_image(
        &self,
        device_uid: DeviceUID,
        channel_name: ChannelName,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::DeviceClearLCDShutdownImage {
            device_uid,
            channel_name,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }
}

/// Shared by REST and gRPC, which both consume these DTOs. Raw names remain
/// available via `system_name` (REST only) and the raw channel keys.
fn apply_name_overrides(overrides: &OverridesController, devices: &mut [DeviceDto]) {
    for device in devices {
        debug_assert!(device.name.is_empty().not());
        device.name = overrides.resolve_device_name(&device.uid, None, &device.name);
        debug_assert!(device.name.is_empty().not());
        for (temp_name, temp_info) in &mut device.info.temps {
            if let Some(label) = overrides.channel_label_override(&device.uid, temp_name) {
                temp_info.label = label;
            }
        }
        for (channel_name, channel_info) in &mut device.info.channels {
            if let Some(label) = overrides.channel_label_override(&device.uid, channel_name) {
                channel_info.label = Some(label);
            }
        }
    }
}

#[cfg(test)]
impl DeviceHandle {
    /// A handle whose actor is gone, so every request fails as if the actor had stopped.
    /// For router tests whose requests never reach a handler.
    pub fn detached() -> Self {
        let (sender, _) = mpsc::channel(1);
        Self { sender }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::devices;
    use crate::calibration::{CalibrationStore, FanStateMap};
    use crate::device::{
        ChannelInfo, ChannelKind, DeviceInfo, DeviceType, LcdMode, LcdModeType, SpeedOptions,
        Status, TempInfo, TempStatus,
    };
    use crate::events::amd_gpu_overdrive::OverdriveState;
    use crate::listeners::power_profile::PowerProfiles;
    use crate::repositories::hwmon::fan_control_toggle::FanControlToggleDriver;
    use crate::repositories::repository::{
        DeviceLock, Repositories, RepositoriesBuilder, Repository, StubRepo,
    };
    use crate::setting::{
        Profile, ProfileKind, ProfileMixFunctionType, TempSource, DEFAULT_PROFILE_UID,
    };
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::routing::post;
    use axum::Router;
    use serial_test::serial;
    use std::collections::HashMap;
    use tower::ServiceExt;

    const DEVICE_UID: &str = "dev-lcd";

    #[test]
    fn only_refusals_stay_off_error() {
        let msg = "refused".to_owned();
        let conflict = anyhow::Error::from(CCError::Conflict { msg: msg.clone() });
        assert!(is_expected_refusal(&conflict));
        let user = anyhow::Error::from(CCError::UserError { msg: msg.clone() });
        assert!(is_expected_refusal(&user));
        let internal = anyhow::Error::from(CCError::InternalError { msg });
        assert!(is_expected_refusal(&internal).not());
        assert!(is_expected_refusal(&anyhow::anyhow!("no space left")).not());
    }

    /// A device actor with no devices and a freshly created, active Mode. Nothing reaches
    /// hardware, so only the save path is exercised.
    async fn actor_with_active_mode() -> (DeviceActor, Rc<Config>, Rc<ModeController>) {
        let config = Rc::new(Config::init_default_config().unwrap());
        let all_devices: AllDevices = Rc::new(HashMap::new());
        let engine = Rc::new(Engine::new(
            Rc::clone(&all_devices),
            &Rc::new(Repositories::default()),
            Rc::clone(&config),
            Rc::new(CalibrationStore::empty()),
            Rc::new(FanStateMap::new()),
            Rc::new(OverridesController::empty()),
        ));
        let modes_controller = Rc::new(
            ModeController::init(
                Rc::clone(&config),
                Rc::clone(&all_devices),
                Rc::clone(&engine),
                PowerProfiles::default(),
            )
            .await
            .unwrap(),
        );
        modes_controller
            .create_mode("Test Mode".to_string())
            .await
            .unwrap();
        assert!(is_mode_active(&modes_controller));
        let (_sender, receiver) = mpsc::channel(1);
        let actor = DeviceActor::new(
            receiver,
            all_devices,
            engine,
            Rc::clone(&modes_controller),
            Rc::clone(&config),
            Rc::new(OverridesController::empty()),
            OverdriveSetup::with_root(
                AmdGpuOverdriveHandle::new(CancellationToken::new()),
                NotificationHandle::new(CancellationToken::new()),
                std::path::Path::new("/nonexistent/coolercontrold-test-root"),
            ),
        );
        (actor, config, modes_controller)
    }

    fn is_mode_active(modes_controller: &ModeController) -> bool {
        modes_controller
            .get_active_modes()
            .current_mode_uid
            .is_some()
    }

    fn lcd_image_setting() -> Setting {
        Setting {
            channel_name: "lcd".to_string(),
            kind: SettingKind::Lcd {
                lcd: LcdSettings {
                    brightness: Some(80),
                    orientation: Some(0),
                    mode: LcdModeKind::Image {
                        image_file_processed: Some("/tmp/external.png".to_string()),
                    },
                },
            },
        }
    }

    #[test]
    #[serial(modes_file)]
    fn temporary_lcd_write_keeps_mode_and_saved_settings() {
        crate::rt::test_runtime(async {
            let (actor, config, modes_controller) = actor_with_active_mode().await;

            actor
                .save_lcd_setting(&DEVICE_UID.to_string(), &lcd_image_setting(), false)
                .await
                .unwrap();

            assert!(is_mode_active(&modes_controller));
            assert!(config.get_device_settings(DEVICE_UID).unwrap().is_empty());
        });
    }

    #[test]
    #[serial(modes_file)]
    fn user_lcd_write_saves_and_clears_mode() {
        crate::rt::test_runtime(async {
            let (actor, config, modes_controller) = actor_with_active_mode().await;
            let setting = lcd_image_setting();

            actor
                .save_lcd_setting(&DEVICE_UID.to_string(), &setting, true)
                .await
                .unwrap();

            assert!(is_mode_active(&modes_controller).not());
            assert_eq!(
                config.get_device_settings(DEVICE_UID).unwrap(),
                vec![setting]
            );
        });
    }

    #[test]
    #[serial(modes_file)]
    fn identical_setting_write_keeps_mode() {
        crate::rt::test_runtime(async {
            let (actor, config, modes_controller) = actor_with_active_mode().await;
            let setting = lcd_image_setting();
            config.set_device_setting(DEVICE_UID, &setting);

            actor
                .save_setting_if_changed(&DEVICE_UID.to_string(), &setting)
                .await
                .unwrap();

            assert!(is_mode_active(&modes_controller));
            assert_eq!(
                config.get_device_settings(DEVICE_UID).unwrap(),
                vec![setting]
            );
        });
    }

    /// A device actor with one fan and an active Mode. No repository runs, so every reset fails
    /// the way a refused hand-back write does.
    async fn actor_with_unreachable_fan() -> (DeviceActor, Rc<Config>, Rc<ModeController>, DeviceUID)
    {
        actor_with_fan(Repositories::default()).await
    }

    fn fan_device() -> crate::device::Device {
        let mut info = DeviceInfo::default();
        info.channels.insert(
            "fan1".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    fixed_enabled: true,
                    ..Default::default()
                }),
            },
        );
        let mut device = crate::device::Device::new(
            "fan device".to_string(),
            DeviceType::Hwmon,
            0,
            None,
            info,
            None,
            1.0,
        );
        let mut status = Status::default();
        status.temps.push(TempStatus {
            name: "temp1".to_string(),
            temp: 20.0,
        });
        device.initialize_status_history_with(status, 1.0);
        device
    }

    async fn actor_with_fan(
        repos: Repositories,
    ) -> (DeviceActor, Rc<Config>, Rc<ModeController>, DeviceUID) {
        actor_with_fan_and_config(repos, Config::init_default_config().unwrap()).await
    }

    async fn actor_with_fan_and_config(
        repos: Repositories,
        config: Config,
    ) -> (DeviceActor, Rc<Config>, Rc<ModeController>, DeviceUID) {
        let device = fan_device();
        let device_uid = device.uid.clone();
        let all_devices: AllDevices = Rc::new(HashMap::from([(
            device_uid.clone(),
            Rc::new(std::cell::RefCell::new(device)),
        )]));
        let config = Rc::new(config);
        config.create_device_list(&all_devices);
        let engine = Rc::new(Engine::new(
            Rc::clone(&all_devices),
            &Rc::new(repos),
            Rc::clone(&config),
            Rc::new(CalibrationStore::empty()),
            Rc::new(FanStateMap::new()),
            Rc::new(OverridesController::empty()),
        ));
        let modes_controller = Rc::new(
            ModeController::init(
                Rc::clone(&config),
                Rc::clone(&all_devices),
                Rc::clone(&engine),
                PowerProfiles::default(),
            )
            .await
            .unwrap(),
        );
        modes_controller
            .create_mode("Test Mode".to_string())
            .await
            .unwrap();
        let (_sender, receiver) = mpsc::channel(1);
        let actor = DeviceActor::new(
            receiver,
            all_devices,
            engine,
            Rc::clone(&modes_controller),
            Rc::clone(&config),
            Rc::new(OverridesController::empty()),
            OverdriveSetup::with_root(
                AmdGpuOverdriveHandle::new(CancellationToken::new()),
                NotificationHandle::new(CancellationToken::new()),
                std::path::Path::new("/nonexistent/coolercontrold-test-root"),
            ),
        );
        (actor, config, modes_controller, device_uid)
    }

    fn graph_profile_setting() -> Setting {
        Setting {
            channel_name: "fan1".to_string(),
            kind: SettingKind::Profile {
                profile_uid: "graph-profile".to_string(),
            },
        }
    }

    async fn send_profile(
        actor: &mut DeviceActor,
        device_uid: &DeviceUID,
        profile_uid: &str,
    ) -> Result<()> {
        let (respond_to, rx) = oneshot::channel();
        actor
            .handle_message(DeviceMessage::DeviceSettingProfile {
                device_uid: device_uid.clone(),
                channel_name: "fan1".to_string(),
                profile_uid: profile_uid.to_string(),
                respond_to,
            })
            .await;
        rx.await.unwrap()
    }

    async fn send_manual(
        actor: &mut DeviceActor,
        device_uid: &DeviceUID,
        duty: Duty,
    ) -> Result<()> {
        let (respond_to, rx) = oneshot::channel();
        actor
            .handle_message(DeviceMessage::DeviceSettingManual {
                device_uid: device_uid.clone(),
                channel_name: "fan1".to_string(),
                duty,
                respond_to,
            })
            .await;
        rx.await.unwrap()
    }

    async fn send_reset(
        actor: &mut DeviceActor,
        device_uid: &DeviceUID,
        channel_name: &str,
    ) -> Result<()> {
        let (respond_to, rx) = oneshot::channel();
        actor
            .handle_message(DeviceMessage::DeviceSettingReset {
                device_uid: device_uid.clone(),
                channel_name: channel_name.to_string(),
                respond_to,
            })
            .await;
        rx.await.unwrap()
    }

    #[test]
    #[serial(modes_file)]
    fn unmanaged_is_saved_when_its_hand_back_fails() {
        crate::rt::test_runtime(async {
            let (mut actor, config, modes_controller, device_uid) =
                actor_with_unreachable_fan().await;
            config.set_device_setting(&device_uid, &graph_profile_setting());

            let result = send_profile(&mut actor, &device_uid, DEFAULT_PROFILE_UID).await;

            assert!(result.is_err());
            let saved = config.get_device_settings(&device_uid).unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(
                saved[0].kind,
                SettingKind::Profile {
                    profile_uid: DEFAULT_PROFILE_UID.to_string()
                }
            );
            assert!(is_mode_active(&modes_controller).not());
        });
    }

    #[test]
    #[serial(modes_file)]
    fn reset_is_saved_when_its_hand_back_fails() {
        crate::rt::test_runtime(async {
            let (mut actor, config, _modes_controller, device_uid) =
                actor_with_unreachable_fan().await;
            config.set_device_setting(&device_uid, &graph_profile_setting());

            let result = send_reset(&mut actor, &device_uid, "fan1").await;

            assert!(result.is_err());
            // A saved reset removes the channel's entry, so the old Profile is gone.
            assert!(config.get_device_settings(&device_uid).unwrap().is_empty());
        });
    }

    #[test]
    #[serial(modes_file)]
    fn other_failures_are_not_saved() {
        crate::rt::test_runtime(async {
            let (mut actor, config, modes_controller, device_uid) =
                actor_with_unreachable_fan().await;
            config.set_device_setting(&device_uid, &graph_profile_setting());

            let profile_result = send_profile(&mut actor, &device_uid, "missing-profile").await;
            let reset_result = send_reset(&mut actor, &device_uid, "fan9").await;

            assert!(profile_result.is_err());
            assert!(reset_result.is_err());
            assert_eq!(
                config.get_device_settings(&device_uid).unwrap(),
                vec![graph_profile_setting()]
            );
            assert!(is_mode_active(&modes_controller));
        });
    }

    /// What is left of a saved fan speed after a change of fan control.
    #[derive(Debug, PartialEq)]
    enum Saved {
        Kept { written: u8 },
        Unmanaged,
    }

    /// Switches fan control with a fan speed saved. Returns the answer, what became of the speed,
    /// and whether the Mode is still active.
    async fn switch_fan_control(
        driver: FanControlToggleDriver,
        enable: bool,
        stub: StubRepo,
    ) -> (Result<()>, Saved, bool) {
        let written = Rc::clone(&stub.written);
        let repos = RepositoriesBuilder {
            hwmon: Some(Rc::new(stub)),
            ..Default::default()
        };
        let (mut actor, config, modes_controller, device_uid) = actor_with_fan(repos.build()).await;
        let was_on = enable.not();
        driver.set_info(
            &mut actor.all_devices[&device_uid].borrow_mut().info,
            Some(was_on),
        );
        let saved = Setting {
            channel_name: "fan1".to_string(),
            kind: SettingKind::SpeedFixed { speed_fixed: 40 },
        };
        config.set_device_setting(&device_uid, &saved);
        let (respond_to, rx) = oneshot::channel();
        actor
            .handle_message(DeviceMessage::FanControlToggleSet {
                device_uid: device_uid.clone(),
                enable,
                respond_to,
            })
            .await;
        let result = rx.await.unwrap();
        let settings = config.get_device_settings(&device_uid).unwrap();
        let outcome = if settings.is_empty() {
            assert_eq!(written.get(), 0);
            Saved::Unmanaged
        } else {
            assert_eq!(settings, vec![saved]);
            Saved::Kept {
                written: written.get(),
            }
        };
        (result, outcome, is_mode_active(&modes_controller))
    }

    fn switchable_fan(driver: FanControlToggleDriver, was_on: bool) -> StubRepo {
        StubRepo {
            fan_control_toggle: Some(driver.toggle(was_on)),
            ..StubRepo::new(DeviceType::Hwmon)
        }
    }

    #[test]
    #[serial(modes_file)]
    fn turning_fan_control_off_sets_the_fans_to_unmanaged() {
        crate::rt::test_runtime(async {
            for (driver, enable, expected) in [
                (
                    FanControlToggleDriver::ThinkPad,
                    true,
                    Saved::Kept { written: 1 },
                ),
                (
                    FanControlToggleDriver::MacSmc,
                    true,
                    Saved::Kept { written: 0 },
                ),
                (FanControlToggleDriver::ThinkPad, false, Saved::Unmanaged),
                (FanControlToggleDriver::MacSmc, false, Saved::Unmanaged),
            ] {
                let (result, saved, is_mode_active) =
                    switch_fan_control(driver, enable, switchable_fan(driver, enable.not())).await;

                assert!(result.is_ok(), "{result:?}");
                assert_eq!(saved, expected, "{driver:?} {enable}");
                assert_eq!(is_mode_active, enable, "{driver:?} {enable}");
            }
        });
    }

    /// The Mode's write to the fan waits while fan control is turned off.
    #[test]
    #[serial(modes_file)]
    fn fan_control_turned_off_during_a_mode_leaves_the_fan_unmanaged() {
        crate::rt::test_runtime(async {
            let driver = FanControlToggleDriver::ThinkPad;
            let barrier = Rc::new(tokio::sync::Barrier::new(2));
            let stub = StubRepo {
                write_meeting: Some(Rc::clone(&barrier)),
                ..switchable_fan(driver, true)
            };
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let (actor, config, modes_controller, device_uid) = actor_with_fan(repos.build()).await;
            driver.set_info(
                &mut actor.all_devices[&device_uid].borrow_mut().info,
                Some(true),
            );
            let fixed_speed = |speed_fixed| Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::SpeedFixed { speed_fixed },
            };
            config.set_device_setting(&device_uid, &fixed_speed(50));
            let mode = modes_controller.create_mode("Fast".to_string()).await;
            config.set_device_setting(&device_uid, &fixed_speed(40));
            modes_controller.clear_active_modes().await;
            let mode_uid = mode.unwrap().uid;
            let let_write_go = async {
                crate::rt::sleep(std::time::Duration::from_millis(5)).await;
                barrier.wait().await;
            };

            let (activated, turned_off, ()) = futures_util::join!(
                modes_controller.activate_mode(&mode_uid),
                actor.set_fan_control_toggle(&device_uid, false),
                let_write_go,
            );

            assert!(activated.is_ok(), "{activated:?}");
            assert!(turned_off.is_ok(), "{turned_off:?}");
            assert!(config.get_device_settings(&device_uid).unwrap().is_empty());
            assert!(is_mode_active(&modes_controller).not());
        });
    }

    fn add_lcd_and_lighting(device: &DeviceLock) {
        let lcd_mode = LcdMode {
            name: "liquid".to_string(),
            frontend_name: "Liquid".to_string(),
            brightness: false,
            orientation: false,
            image: false,
            colors_min: 0,
            colors_max: 0,
            type_: LcdModeType::Liquidctl,
        };
        let lcd = ChannelKind::Lcd {
            modes: vec![lcd_mode],
            info: None,
        };
        let lighting = ChannelKind::Lighting(Vec::new());
        for (channel_name, kind) in [("lcd", lcd), ("ring", lighting)] {
            let channel = ChannelInfo { label: None, kind };
            let channels = &mut device.borrow_mut().info.channels;
            channels.insert(channel_name.to_string(), channel);
        }
    }

    fn lcd_settings(mode: LcdModeKind) -> LcdSettings {
        LcdSettings {
            brightness: None,
            orientation: None,
            mode,
        }
    }

    fn lighting_settings(mode: &str) -> LightingSettings {
        LightingSettings {
            mode: mode.to_string(),
            speed: None,
            backward: None,
            colors: Vec::new(),
        }
    }

    fn change_message(
        change: &str,
        device_uid: DeviceUID,
        channel_name: String,
        profile_uid: ProfileUID,
    ) -> (DeviceMessage, oneshot::Receiver<Result<()>>) {
        let (respond_to, answer) = oneshot::channel();
        let message = match change {
            "Manual" => DeviceMessage::DeviceSettingManual {
                device_uid,
                channel_name,
                duty: 60,
                respond_to,
            },
            "Profile" => DeviceMessage::DeviceSettingProfile {
                device_uid,
                channel_name,
                profile_uid,
                respond_to,
            },
            "LCD" => DeviceMessage::DeviceSettingLCD {
                device_uid,
                channel_name,
                lcd_settings: lcd_settings(LcdModeKind::Liquid),
                log_success: true,
                respond_to,
            },
            "Lighting" => DeviceMessage::DeviceSettingLighting {
                device_uid,
                channel_name,
                lighting_settings: lighting_settings("fixed"),
                respond_to,
            },
            _ => DeviceMessage::DeviceSettingReset {
                device_uid,
                channel_name,
                respond_to,
            },
        };
        (message, answer)
    }

    #[test]
    #[serial(modes_file)]
    fn a_setting_waits_for_the_change_before_it() {
        crate::rt::test_runtime(async {
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(StubRepo::new(DeviceType::Hwmon))),
                ..Default::default()
            };
            let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
            let [profile_uid, ..] = save_profiles(&config, &device_uid);
            add_lcd_and_lighting(&actor.all_devices[&device_uid]);
            let fixed = SettingKind::SpeedFixed { speed_fixed: 40 };
            let lcd = lcd_settings(LcdModeKind::None);
            let lighting = lighting_settings("off");
            for (change, channel_name, saved_kind) in [
                ("Manual", "fan1", fixed.clone()),
                ("Profile", "fan1", fixed.clone()),
                ("Reset", "fan1", fixed),
                ("LCD", "lcd", SettingKind::Lcd { lcd }),
                ("Lighting", "ring", SettingKind::Lighting { lighting }),
            ] {
                let saved = Setting {
                    channel_name: channel_name.to_string(),
                    kind: saved_kind,
                };
                let (message, answer) = change_message(
                    change,
                    device_uid.clone(),
                    channel_name.to_string(),
                    profile_uid.clone(),
                );
                let engine = Rc::clone(&actor.engine);
                let change_in_progress = engine.lock_settings(&device_uid).await;
                let end_change = async {
                    crate::rt::sleep(std::time::Duration::from_millis(5)).await;
                    config.set_device_setting(&device_uid, &saved);
                    drop(change_in_progress);
                };

                futures_util::join!(actor.handle_message(message), end_change);

                assert!(answer.await.unwrap().is_ok(), "{change}");
                let settings = config.get_device_settings(&device_uid).unwrap();
                assert!(settings.contains(&saved).not(), "{change}");
            }
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_failed_save_still_leaves_every_fan_unmanaged() {
        crate::rt::test_runtime(async {
            let driver = FanControlToggleDriver::MacSmc;
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(switchable_fan(driver, true))),
                ..Default::default()
            };
            let config = Config::init_default_config().unwrap();
            let config_file = config.file_path().to_path_buf();
            let unsaveable = safe_mode_config(config, &config_file);
            let (actor, config, modes_controller, device_uid) =
                actor_with_fan_and_config(repos.build(), unsaveable).await;
            driver.set_info(
                &mut actor.all_devices[&device_uid].borrow_mut().info,
                Some(true),
            );
            for channel_name in ["fan1", "fan2"] {
                let saved = Setting {
                    channel_name: channel_name.to_string(),
                    kind: SettingKind::SpeedFixed { speed_fixed: 40 },
                };
                config.set_device_setting(&device_uid, &saved);
            }

            let result = actor.set_fan_control_toggle(&device_uid, false).await;

            assert!(matches!(
                error_kind(result),
                Some(CCError::ConfigFileInvalid { .. })
            ));
            assert!(config.get_device_settings(&device_uid).unwrap().is_empty());
            assert!(is_mode_active(&modes_controller).not());
        });
    }

    /// The hand-back may have released fans before the switch failed.
    #[test]
    #[serial(modes_file)]
    fn a_failed_switch_applies_the_saved_speed_while_fan_control_is_on() {
        crate::rt::test_runtime(async {
            for (driver, enable, written) in [
                (FanControlToggleDriver::ThinkPad, false, 1),
                (FanControlToggleDriver::MacSmc, false, 1),
                (FanControlToggleDriver::ThinkPad, true, 0),
            ] {
                let stuck = StubRepo {
                    is_fan_control_toggle_stuck: true,
                    ..switchable_fan(driver, enable.not())
                };

                let (result, saved, is_mode_active) =
                    switch_fan_control(driver, enable, stuck).await;

                assert!(result.is_err());
                assert_eq!(saved, Saved::Kept { written }, "{driver:?} {enable}");
                assert!(is_mode_active);
            }
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_refused_fan_control_toggle_keeps_the_saved_speed() {
        crate::rt::test_runtime(async {
            for enable in [true, false] {
                let refusing = StubRepo::new(DeviceType::Hwmon);

                let (result, saved, is_mode_active) =
                    switch_fan_control(FanControlToggleDriver::ThinkPad, enable, refusing).await;

                assert!(result.is_err());
                assert_eq!(saved, Saved::Kept { written: 0 }, "{enable}");
                assert!(is_mode_active);
            }
        });
    }

    fn flat_graph(temp_device_uid: &DeviceUID, duty: Duty) -> Profile {
        Profile {
            uid: "graph".to_string(),
            name: "graph".to_string(),
            kind: ProfileKind::Graph {
                speed_profile: Some(vec![(0.0, duty), (100.0, duty)]),
                temp_source: Some(TempSource {
                    device_uid: temp_device_uid.clone(),
                    temp_name: "temp1".to_string(),
                }),
                temp_min: None,
                temp_max: None,
            },
            ..Default::default()
        }
    }

    /// Flat curves, so the duty does not depend on the temp. The Mix has the Graph as its member,
    /// and the Overlay offsets the Mix by nothing.
    fn save_profiles(config: &Config, device_uid: &DeviceUID) -> [ProfileUID; 3] {
        let graph = flat_graph(device_uid, 40).kind;
        let mix = ProfileKind::Mix {
            member_profile_uids: vec!["graph".to_string()],
            mix_function_type: Some(ProfileMixFunctionType::Max),
        };
        let overlay = ProfileKind::Overlay {
            member_profile_uids: vec!["mix".to_string()],
            offset_profile: Some(vec![(0, 0), (100, 0)]),
        };
        [("graph", graph), ("mix", mix), ("overlay", overlay)].map(|(uid, kind)| {
            let profile = Profile {
                uid: uid.to_string(),
                name: uid.to_string(),
                kind,
                ..Default::default()
            };
            config.set_profile(profile).unwrap();
            uid.to_string()
        })
    }

    async fn tick(actor: &DeviceActor) {
        let ticked: Result<()> = moro_local::async_scope!(|scope| {
            actor.engine.process_scheduled_speeds(scope);
            Ok(())
        })
        .await;
        ticked.unwrap();
    }

    fn safe_mode_config(config: Config, broken_file: &std::path::Path) -> Config {
        use crate::config_health::{ConfigHealth, FileClass, FileProblem};
        let health = ConfigHealth::new(vec![FileProblem {
            name: "broken file".to_string(),
            path: broken_file.to_path_buf(),
            class: FileClass::Control,
            error: "broken".to_string(),
        }]);
        assert!(health.safe_mode());
        config.with_health(health)
    }

    /// The device refuses every write while fan control is switched, so applying the Profile anew
    /// would fail.
    #[test]
    #[serial(modes_file)]
    fn a_running_profile_outlives_a_failed_switch() {
        crate::rt::test_runtime(async {
            for (enable, is_safe_mode) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                for (is_refused, writes_after) in [(true, 0), (false, 1)] {
                    for profile_index in 0..3 {
                        let case = format!("{enable} {is_safe_mode} {is_refused} {profile_index}");
                        let driver = FanControlToggleDriver::ThinkPad;
                        let stub = StubRepo {
                            is_fan_control_toggle_stuck: true,
                            fan_control_toggle: is_refused.not().then(|| driver.toggle(true)),
                            ..StubRepo::new(DeviceType::Hwmon)
                        };
                        let (failing, written) =
                            (Rc::clone(&stub.failing_writes), Rc::clone(&stub.written));
                        let repos = RepositoriesBuilder {
                            hwmon: Some(Rc::new(stub)),
                            ..Default::default()
                        };
                        let config = if is_safe_mode {
                            safe_mode_config(
                                Config::init_default_config().unwrap(),
                                std::path::Path::new("unused.json"),
                            )
                        } else {
                            Config::init_default_config().unwrap()
                        };
                        let (mut actor, config, _, device_uid) =
                            actor_with_fan_and_config(repos.build(), config).await;
                        driver.set_info(
                            &mut actor.all_devices[&device_uid].borrow_mut().info,
                            Some(true),
                        );
                        let profiles = save_profiles(&config, &device_uid);
                        send_profile(&mut actor, &device_uid, &profiles[profile_index])
                            .await
                            .unwrap();
                        tick(&actor).await;
                        tick(&actor).await;
                        assert_eq!(
                            written.get(),
                            1,
                            "an unchanged duty is not repeated: {case}"
                        );
                        failing.set(true);

                        let result = actor.set_fan_control_toggle(&device_uid, enable).await;
                        failing.set(false);
                        tick(&actor).await;

                        assert!(result.is_err());
                        assert_eq!(written.get(), 1 + writes_after, "{case}");
                        assert!(
                            actor.engine.resume_profile(&device_uid, "fan1"),
                            "still scheduled: {case}"
                        );
                        assert_eq!(config.get_device_settings(&device_uid).unwrap().len(), 1);
                    }
                }
            }
        });
    }

    /// Some devices refuse the takeover, others take it and refuse the duty.
    #[test]
    #[serial(modes_file)]
    fn a_running_profile_outlives_a_refused_speed() {
        crate::rt::test_runtime(async {
            for profile_index in 0..3 {
                for refuses_takeover in [true, false] {
                    let case = format!("{profile_index} {refuses_takeover}");
                    let stub = StubRepo::new(DeviceType::Hwmon);
                    let failing = if refuses_takeover {
                        Rc::clone(&stub.failing_manual_controls)
                    } else {
                        Rc::clone(&stub.failing_duties)
                    };
                    let (last_duty, written) =
                        (Rc::clone(&stub.last_duty), Rc::clone(&stub.written));
                    let repos = RepositoriesBuilder {
                        hwmon: Some(Rc::new(stub)),
                        ..Default::default()
                    };
                    let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
                    let profiles = save_profiles(&config, &device_uid);
                    send_profile(&mut actor, &device_uid, &profiles[profile_index])
                        .await
                        .unwrap();
                    tick(&actor).await;
                    assert_eq!(written.get(), 1, "{case}");
                    failing.set(true);

                    let refused = send_manual(&mut actor, &device_uid, 80).await;
                    failing.set(false);
                    tick(&actor).await;

                    assert!(refused.is_err(), "{case}");
                    assert_eq!(written.get(), 2, "{case}");
                    assert_eq!(last_duty.get(), Some(40), "{case}");

                    send_manual(&mut actor, &device_uid, 80).await.unwrap();
                    tick(&actor).await;
                    assert_eq!(
                        last_duty.get(),
                        Some(80),
                        "an accepted speed ends it: {case}"
                    );
                }
            }
        });
    }

    /// Has the firmware of `fan1` run the Graph Profiles applied to it.
    fn enable_hw_curve(actor: &DeviceActor, config: &Config, device_uid: &DeviceUID) {
        use crate::device::ChannelExtensionNames;
        use crate::setting::{CCChannelSettings, CCDeviceSettings, ChannelExtensions};
        let mut device = actor.all_devices[device_uid].borrow_mut();
        let fan = device.info.channels.get_mut("fan1").unwrap();
        fan.kind = ChannelKind::Speed(SpeedOptions {
            extension: Some(ChannelExtensionNames::AutoHWCurve),
            ..fan.speed_options().unwrap().clone()
        });
        let fan_settings = CCChannelSettings {
            extension: Some(ChannelExtensions::AutoHWCurve {
                auto_hw_curve_enabled: true,
            }),
            ..Default::default()
        };
        let mut settings = CCDeviceSettings::default();
        settings
            .channel_settings
            .insert("fan1".to_string(), fan_settings);
        config.set_cc_settings_for_device(device_uid, &settings);
    }

    enum Refusal {
        Duty,
        VoidDuty,
        Takeover,
        Curve,
        CurveAndItsRestore,
        Edit,
    }

    async fn assert_fan_given_back(
        case: usize,
        running: Option<&str>,
        refusal: &Refusal,
        curves: &[Duty],
        resets: u8,
    ) {
        let stub = Rc::new(StubRepo::new(DeviceType::Hwmon));
        let repos = RepositoriesBuilder {
            hwmon: Some(Rc::clone(&stub) as Rc<dyn Repository>),
            ..Default::default()
        };
        let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
        enable_hw_curve(&actor, &config, &device_uid);
        save_profiles(&config, &device_uid);
        let other = Profile {
            uid: "other".to_string(),
            ..flat_graph(&device_uid, 70)
        };
        config.set_profile(other).unwrap();
        if let Some(profile_uid) = running {
            send_profile(&mut actor, &device_uid, profile_uid)
                .await
                .unwrap();
        }
        let saved_before = config.get_device_settings(&device_uid).unwrap();

        match refusal {
            Refusal::Duty => stub.failing_duties.set(true),
            Refusal::VoidDuty => stub.voiding_writes.set(true),
            Refusal::Takeover => stub.failing_manual_controls.set(true),
            Refusal::Curve | Refusal::Edit => stub.failing_curves.set(1),
            Refusal::CurveAndItsRestore => stub.failing_curves.set(2),
        }
        match refusal {
            Refusal::Duty | Refusal::VoidDuty | Refusal::Takeover => {
                let result = send_manual(&mut actor, &device_uid, 80).await;
                assert!(result.is_err(), "{case}");
            }
            Refusal::Curve | Refusal::CurveAndItsRestore => {
                let result = send_profile(&mut actor, &device_uid, "other").await;
                assert!(result.is_err(), "{case}");
            }
            Refusal::Edit => {
                config.update_profile(flat_graph(&device_uid, 60)).unwrap();
                actor.engine.profile_updated(&"graph".to_string()).await;
            }
        }

        let given: Vec<Duty> = stub.curves.borrow().iter().map(|c| c[0].1).collect();
        assert_eq!(given, curves, "{case}");
        assert_eq!(stub.resets.get(), resets, "{case}");
        let saved_after = config.get_device_settings(&device_uid).unwrap();
        assert_eq!(saved_after, saved_before, "{case}");
    }

    /// The firmware runs the fan, and its takeover succeeds before the write is refused.
    #[test]
    #[serial(modes_file)]
    fn a_refused_change_gives_the_fan_back_to_the_firmware() {
        let (unmanaged, default) = (None, Some(DEFAULT_PROFILE_UID));
        let firmware = Some("graph");
        crate::rt::test_runtime(async {
            // The curves the device was given, by their flat duty, and its resets.
            for (case, (running, refusal, curves, resets)) in [
                (unmanaged, Refusal::Duty, vec![], 1),
                (unmanaged, Refusal::VoidDuty, vec![], 0),
                (unmanaged, Refusal::Takeover, vec![], 0),
                (unmanaged, Refusal::Curve, vec![70], 1),
                // Applying it is the first reset.
                (default, Refusal::Duty, vec![], 2),
                (firmware, Refusal::Duty, vec![40, 40], 0),
                (firmware, Refusal::VoidDuty, vec![40], 0),
                (firmware, Refusal::Takeover, vec![40], 0),
                (firmware, Refusal::Curve, vec![40, 70, 40], 0),
                (firmware, Refusal::CurveAndItsRestore, vec![40, 70, 40], 0),
                // The curve from before the edit is gone.
                (firmware, Refusal::Edit, vec![40, 60], 0),
            ]
            .into_iter()
            .enumerate()
            {
                assert_fan_given_back(case, running, &refusal, &curves, resets).await;
            }
        });
    }

    /// The fan's firmware curves are turned on only once the Profile runs, so the daemon runs it.
    #[test]
    #[serial(modes_file)]
    fn a_running_profile_outlives_a_refused_firmware_curve() {
        crate::rt::test_runtime(async {
            for running in ["graph", "mix", "overlay"] {
                let stub = Rc::new(StubRepo::new(DeviceType::Hwmon));
                let repos = RepositoriesBuilder {
                    hwmon: Some(Rc::clone(&stub) as Rc<dyn Repository>),
                    ..Default::default()
                };
                let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
                save_profiles(&config, &device_uid);
                send_profile(&mut actor, &device_uid, running)
                    .await
                    .unwrap();
                enable_hw_curve(&actor, &config, &device_uid);
                let curve = Profile {
                    uid: "curve".to_string(),
                    ..flat_graph(&device_uid, 70)
                };
                config.set_profile(curve).unwrap();
                tick(&actor).await;
                assert_eq!(stub.written.get(), 1, "{running}");
                stub.failing_curves.set(1);

                let refused = send_profile(&mut actor, &device_uid, "curve").await;
                tick(&actor).await;

                assert!(refused.is_err(), "{running}");
                assert_eq!(stub.curves.borrow().len(), 1, "{running}");
                assert_eq!(stub.resets.get(), 0, "{running}");
                assert_eq!(stub.written.get(), 2, "{running}");
                assert_eq!(stub.last_duty.get(), Some(40), "{running}");

                send_profile(&mut actor, &device_uid, "curve")
                    .await
                    .unwrap();
                tick(&actor).await;
                assert!(
                    actor.engine.resume_profile(&device_uid, "fan1").not(),
                    "an accepted curve ends it: {running}"
                );
                assert_eq!(stub.written.get(), 2, "{running}");
            }
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_refused_speed_leaves_the_saved_speed_alone() {
        crate::rt::test_runtime(async {
            let stub = StubRepo::new(DeviceType::Hwmon);
            let (failing, resets) = (Rc::clone(&stub.failing_duties), Rc::clone(&stub.resets));
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let (mut actor, _, _, device_uid) = actor_with_fan(repos.build()).await;
            send_manual(&mut actor, &device_uid, 50).await.unwrap();
            failing.set(true);

            let refused = send_manual(&mut actor, &device_uid, 80).await;

            assert!(refused.is_err());
            assert_eq!(resets.get(), 0, "the firmware did not drive it before");
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_running_profile_writes_nothing_during_a_change() {
        crate::rt::test_runtime(async {
            for profile_index in 0..3 {
                let write_meeting = Rc::new(tokio::sync::Barrier::new(2));
                let stub = StubRepo {
                    write_meeting: Some(Rc::clone(&write_meeting)),
                    ..StubRepo::new(DeviceType::Hwmon)
                };
                let (last_duty, written) = (Rc::clone(&stub.last_duty), Rc::clone(&stub.written));
                let repos = RepositoriesBuilder {
                    hwmon: Some(Rc::new(stub)),
                    ..Default::default()
                };
                let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
                let profiles = save_profiles(&config, &device_uid);
                send_profile(&mut actor, &device_uid, &profiles[profile_index])
                    .await
                    .unwrap();

                let change = actor.engine.set_fixed_speed(&device_uid, "fan1", 80);
                let tick_during_change = async {
                    tick(&actor).await;
                    assert_eq!(written.get(), 0, "{profile_index}");
                    write_meeting.wait().await;
                };
                let (changed, ()) = tokio::join!(change, tick_during_change);

                changed.unwrap();
                assert_eq!(written.get(), 1);
                assert_eq!(last_duty.get(), Some(80));
            }
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_running_profile_outlives_a_refused_profile() {
        crate::rt::test_runtime(async {
            for (running, refused) in [(0, 1), (1, 2), (2, 0)] {
                let stub = StubRepo::new(DeviceType::Hwmon);
                let failing = Rc::clone(&stub.failing_manual_controls);
                let written = Rc::clone(&stub.written);
                let repos = RepositoriesBuilder {
                    hwmon: Some(Rc::new(stub)),
                    ..Default::default()
                };
                let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
                let profiles = save_profiles(&config, &device_uid);
                failing.set(true);
                let first = send_profile(&mut actor, &device_uid, &profiles[running]).await;
                assert!(first.is_err());
                assert!(
                    actor.engine.resume_profile(&device_uid, "fan1").not(),
                    "a fan that was not taken over is left to the firmware"
                );
                failing.set(false);
                send_profile(&mut actor, &device_uid, &profiles[running])
                    .await
                    .unwrap();
                tick(&actor).await;
                assert_eq!(written.get(), 1);
                failing.set(true);

                let result = send_profile(&mut actor, &device_uid, &profiles[refused]).await;
                tick(&actor).await;

                assert!(result.is_err());
                assert_eq!(written.get(), 2, "{running} runs on after {refused}");
                let saved = config.get_device_settings(&device_uid).unwrap();
                assert!(matches!(
                    &saved[..],
                    [Setting { kind: SettingKind::Profile { profile_uid }, .. }]
                        if *profile_uid == profiles[running]
                ));
            }
        });
    }

    /// The edit is saved whatever the device answers.
    #[test]
    #[serial(modes_file)]
    fn a_refused_edit_of_the_running_profile_still_drives_the_fan() {
        crate::rt::test_runtime(async {
            for (profile_index, edited_index) in [(0, 0), (1, 0), (2, 1)] {
                let stub = StubRepo::new(DeviceType::Hwmon);
                let failing = Rc::clone(&stub.failing_manual_controls);
                let last_duty = Rc::clone(&stub.last_duty);
                let repos = RepositoriesBuilder {
                    hwmon: Some(Rc::new(stub)),
                    ..Default::default()
                };
                let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
                let profiles = save_profiles(&config, &device_uid);
                send_profile(&mut actor, &device_uid, &profiles[profile_index])
                    .await
                    .unwrap();
                tick(&actor).await;
                assert_eq!(last_duty.get(), Some(40));
                failing.set(true);

                let edited = flat_graph(&device_uid, 60);
                config.update_profile(edited).unwrap();
                actor.engine.profile_updated(&profiles[edited_index]).await;
                tick(&actor).await;

                assert_eq!(last_duty.get(), Some(60), "{profile_index}");
            }
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_refusing_fan_does_not_stop_a_profile_from_being_deleted() {
        crate::rt::test_runtime(async {
            let stub = StubRepo::new(DeviceType::Hwmon);
            let failing = Rc::clone(&stub.failing_manual_controls);
            let last_duty = Rc::clone(&stub.last_duty);
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
            let [graph, mix, _] = save_profiles(&config, &device_uid);
            let deleted = Profile {
                uid: "deleted".to_string(),
                ..flat_graph(&device_uid, 80)
            };
            config.set_profile(deleted.clone()).unwrap();
            let both = ProfileKind::Mix {
                member_profile_uids: vec![graph, deleted.uid.clone()],
                mix_function_type: Some(ProfileMixFunctionType::Max),
            };
            config
                .update_profile(Profile {
                    uid: mix.clone(),
                    name: mix.clone(),
                    kind: both,
                    ..Default::default()
                })
                .unwrap();
            send_profile(&mut actor, &device_uid, &mix).await.unwrap();
            tick(&actor).await;
            assert_eq!(last_duty.get(), Some(80));

            failing.set(true);
            let result = actor.engine.profile_deleted(&deleted.uid).await;
            tick(&actor).await;

            assert!(result.is_ok());
            assert_eq!(last_duty.get(), Some(40));
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_running_profile_outlives_one_without_its_temp_source() {
        crate::rt::test_runtime(async {
            let stub = StubRepo::new(DeviceType::Hwmon);
            let (manual_controls, written) =
                (Rc::clone(&stub.manual_controls), Rc::clone(&stub.written));
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            };
            let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
            for profile_uid in save_profiles(&config, &device_uid) {
                config.update_profile(flat_graph(&device_uid, 40)).unwrap();
                send_manual(&mut actor, &device_uid, 80).await.unwrap();
                send_profile(&mut actor, &device_uid, &profile_uid)
                    .await
                    .unwrap();
                tick(&actor).await;
                let (taken_before, written_before) = (manual_controls.get(), written.get());

                let lost = flat_graph(&"lost device".to_string(), 60);
                config.update_profile(lost).unwrap();
                let result = send_profile(&mut actor, &device_uid, &profile_uid).await;

                assert!(result.is_err(), "{profile_uid}");
                assert_eq!(manual_controls.get(), taken_before, "{profile_uid}");
                assert!(
                    actor.engine.resume_profile(&device_uid, "fan1"),
                    "{profile_uid}"
                );
                tick(&actor).await;
                assert_eq!(written.get(), written_before + 1, "{profile_uid}");
            }
        });
    }

    async fn assert_profile_outlives_member_edit(
        case: usize,
        parent: ProfileKind,
        edited: ProfileKind,
    ) {
        let stub = StubRepo::new(DeviceType::Hwmon);
        let manual_controls = Rc::clone(&stub.manual_controls);
        let (last_duty, written) = (Rc::clone(&stub.last_duty), Rc::clone(&stub.written));
        let repos = RepositoriesBuilder {
            hwmon: Some(Rc::new(stub)),
            ..Default::default()
        };
        let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
        save_profiles(&config, &device_uid);
        let other = Profile {
            uid: "other".to_string(),
            ..flat_graph(&device_uid, 60)
        };
        let parent = Profile {
            uid: "parent".to_string(),
            name: "parent".to_string(),
            kind: parent,
            ..Default::default()
        };
        for profile in [other, parent] {
            config.set_profile(profile).unwrap();
        }
        send_profile(&mut actor, &device_uid, "parent")
            .await
            .unwrap();
        tick(&actor).await;
        assert_eq!(written.get(), 1, "{case}");
        let taken_before = manual_controls.get();

        let edited = Profile {
            kind: edited,
            ..flat_graph(&device_uid, 40)
        };
        config.update_profile(edited).unwrap();
        actor.engine.profile_updated(&"graph".to_string()).await;
        let applied_again = send_profile(&mut actor, &device_uid, "parent").await;

        assert!(applied_again.is_err(), "{case}");
        assert_eq!(manual_controls.get(), taken_before, "{case}");
        assert!(actor.engine.resume_profile(&device_uid, "fan1"), "{case}");
        tick(&actor).await;
        assert_eq!(written.get(), 2, "{case}");
        assert_eq!(last_duty.get(), Some(40), "{case}");
    }

    /// The API lets a member be edited to a kind that the Profiles built on it cannot schedule.
    #[test]
    #[serial(modes_file)]
    fn a_running_profile_outlives_a_member_of_an_unusable_kind() {
        let fixed = || ProfileKind::Fixed {
            speed_fixed: Some(60),
        };
        let overlay = || ProfileKind::Overlay {
            member_profile_uids: vec!["other".to_string()],
            offset_profile: Some(vec![(0, 0), (100, 0)]),
        };
        let mix = || ProfileKind::Mix {
            member_profile_uids: vec!["graph".to_string()],
            mix_function_type: Some(ProfileMixFunctionType::Max),
        };
        let overlay_on_graph = || ProfileKind::Overlay {
            member_profile_uids: vec!["graph".to_string()],
            offset_profile: Some(vec![(0, 0), (100, 0)]),
        };
        let overlay_on_mix = || ProfileKind::Overlay {
            member_profile_uids: vec!["mix".to_string()],
            offset_profile: Some(vec![(0, 0), (100, 0)]),
        };
        crate::rt::test_runtime(async {
            for (case, (parent, edited)) in [
                (overlay_on_graph(), fixed()),
                (overlay_on_graph(), ProfileKind::Default),
                (overlay_on_graph(), overlay()),
                (mix(), ProfileKind::Default),
                (mix(), overlay()),
                (overlay_on_mix(), ProfileKind::Default),
                (overlay_on_mix(), overlay()),
            ]
            .into_iter()
            .enumerate()
            {
                assert_profile_outlives_member_edit(case, parent, edited).await;
            }
        });
    }

    #[test]
    #[serial(modes_file)]
    fn a_profile_ends_once_fan_control_is_off() {
        crate::rt::test_runtime(async {
            let driver = FanControlToggleDriver::ThinkPad;
            let repos = RepositoriesBuilder {
                hwmon: Some(Rc::new(switchable_fan(driver, true))),
                ..Default::default()
            };
            let (mut actor, config, _, device_uid) = actor_with_fan(repos.build()).await;
            driver.set_info(
                &mut actor.all_devices[&device_uid].borrow_mut().info,
                Some(true),
            );
            for profile_uid in save_profiles(&config, &device_uid) {
                send_profile(&mut actor, &device_uid, &profile_uid)
                    .await
                    .unwrap();

                actor
                    .set_fan_control_toggle(&device_uid, false)
                    .await
                    .unwrap();

                assert!(actor.engine.resume_profile(&device_uid, "fan1").not());
                assert!(config.get_device_settings(&device_uid).unwrap().is_empty());
            }
        });
    }

    #[test]
    #[serial(modes_file)]
    fn fan_control_stays_on_when_the_saved_speed_fails() {
        crate::rt::test_runtime(async {
            let stub = switchable_fan(FanControlToggleDriver::ThinkPad, false);
            stub.failing_writes.set(true);

            let (result, saved, is_mode_active) =
                switch_fan_control(FanControlToggleDriver::ThinkPad, true, stub).await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(saved, Saved::Kept { written: 0 });
            assert!(is_mode_active.not());
        });
    }

    #[test]
    #[serial(modes_file)]
    fn only_a_known_device_with_a_toggle_can_be_switched() {
        crate::rt::test_runtime(async {
            let (actor, _, _, device_uid) = actor_with_fan(Repositories::default()).await;

            let without_toggle = actor.set_fan_control_toggle(&device_uid, true).await;
            let unknown = actor
                .set_fan_control_toggle(&"unknown".to_string(), true)
                .await;

            assert!(matches!(
                error_kind(without_toggle),
                Some(CCError::UserError { .. })
            ));
            assert!(matches!(
                error_kind(unknown),
                Some(CCError::NotFound { .. })
            ));
        });
    }

    fn error_kind(result: Result<()>) -> Option<CCError> {
        result.unwrap_err().downcast::<CCError>().ok()
    }

    #[test]
    #[serial(modes_file)]
    fn unknown_targets_are_the_clients_mistake() {
        crate::rt::test_runtime(async {
            let (mut actor, _config, _modes_controller, device_uid) =
                actor_with_unreachable_fan().await;

            let unknown_device = "no-such-device".to_string();
            assert!(matches!(
                error_kind(send_reset(&mut actor, &unknown_device, "fan1").await),
                Some(CCError::NotFound { .. })
            ));
            assert!(matches!(
                error_kind(send_reset(&mut actor, &device_uid, "fan9").await),
                Some(CCError::NotFound { .. })
            ));
            assert!(matches!(
                error_kind(send_profile(&mut actor, &device_uid, "missing-profile").await),
                Some(CCError::UserError { .. })
            ));
        });
    }

    #[test]
    fn overrides_replace_device_name_and_labels_in_dtos() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let overrides = OverridesController::init_from(tmp.path().join("overrides.toml")).await;
            let uid = "uid_a".to_string();
            overrides
                .set_device_name(&uid, "hint", Some("Motherboard"))
                .await
                .unwrap();
            overrides
                .set_channel_label(&uid, "hint", &"temp1".to_string(), None, Some("Coolant"))
                .await
                .unwrap();

            let mut info = DeviceInfo::default();
            info.temps.insert(
                "temp1".to_string(),
                TempInfo {
                    label: "Raw Temp".to_string(),
                    number: 1,
                },
            );
            info.channels.insert(
                "fan1".to_string(),
                ChannelInfo {
                    label: Some("Raw Fan".to_string()),
                    kind: ChannelKind::default(),
                },
            );
            let mut devices = vec![DeviceDto {
                name: "raw-device".to_string(),
                system_name: "raw-device".to_string(),
                d_type: DeviceType::Hwmon,
                type_index: 1,
                uid: uid.clone(),
                lc_info: None,
                info,
            }];

            apply_name_overrides(&overrides, &mut devices);

            let device = &devices[0];
            assert_eq!(device.name, "Motherboard");
            assert_eq!(device.system_name, "raw-device");
            assert_eq!(device.info.temps.get("temp1").unwrap().label, "Coolant");
            assert_eq!(
                device.info.channels.get("fan1").unwrap().label,
                Some("Raw Fan".to_string())
            );
        });
    }

    /// POSTs through the real handler, with a stand-in actor that accepts any enable. Returns
    /// the answer and the `rebuild` of the run it started, if any.
    async fn post_overdrive(request: Request<Body>) -> (StatusCode, Option<bool>) {
        let (sender, mut receiver) = mpsc::channel(1);
        let app = Router::new()
            .route(
                "/amd-gpu-overdrive",
                post(devices::amd_gpu_overdrive_enable),
            )
            .with_state(DeviceHandle { sender });
        let actor = async {
            let Some(DeviceMessage::AmdGpuOverdriveEnable {
                rebuild,
                respond_to,
            }) = receiver.recv().await
            else {
                return None;
            };
            let status = AmdGpuOverdriveStatus {
                state: OverdriveState::Applying,
                tool: None,
                manual_command: None,
                error: None,
                rebuild_skipped: rebuild.not(),
                action: None,
                removable: false,
            };
            let _ = respond_to.send(Ok(status));
            Some(rebuild)
        };
        let (response, started) = tokio::join!(app.oneshot(request), actor);
        (response.unwrap().status(), started)
    }

    fn overdrive_request(
        uri: &str,
        content_type: Option<&str>,
        body: &'static str,
    ) -> Request<Body> {
        let mut request = Request::builder().method("POST").uri(uri);
        if let Some(content_type) = content_type {
            request = request.header(header::CONTENT_TYPE, content_type);
        }
        request.body(Body::from(body)).unwrap()
    }

    // A CSRF page can only send what needs no preflight: no body, or a CORS-simple content type.
    #[tokio::test]
    async fn overdrive_enable_refuses_preflight_free_requests() {
        const URI: &str = "/amd-gpu-overdrive";
        let body = r#"{"rebuild":true}"#;
        let requests = [
            overdrive_request(URI, None, ""),
            overdrive_request("/amd-gpu-overdrive?rebuild=true", None, ""),
            overdrive_request(URI, None, body),
            overdrive_request(URI, Some("text/plain"), body),
            overdrive_request(URI, Some("application/x-www-form-urlencoded"), body),
        ];
        for request in requests {
            let (status, started) = post_overdrive(request).await;
            assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
            assert_eq!(started, None);
        }
    }

    #[tokio::test]
    async fn overdrive_enable_requires_a_rebuild_bool() {
        let json = Some("application/json");
        let (status, started) =
            post_overdrive(overdrive_request("/amd-gpu-overdrive", json, "")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(started, None);
        for body in ["{}", r#"{"rebuild":null}"#, r#"{"rebuild":"true"}"#] {
            let (status, started) =
                post_overdrive(overdrive_request("/amd-gpu-overdrive", json, body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(started, None);
        }
    }

    #[tokio::test]
    async fn overdrive_enable_passes_rebuild_through() {
        let json = Some("application/json");
        for (body, rebuild) in [
            (r#"{"rebuild":true}"#, true),
            (r#"{"rebuild":false}"#, false),
        ] {
            let (status, started) =
                post_overdrive(overdrive_request("/amd-gpu-overdrive", json, body)).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(started, Some(rebuild));
        }
    }
}

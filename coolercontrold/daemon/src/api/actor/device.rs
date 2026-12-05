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
    LcdModeKind, LcdModeName, LcdSettings, LightingSettings, ProfileType, ProfileUID, Setting,
    SettingKind,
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
    ThinkPadFanControl {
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

    /// Saves an applied setting and deactivates the current Mode, but only when it differs
    /// from the saved setting. Re-applying the same setting keeps the Mode active.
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

    /// Whether applying this Profile hands the channel back, as Unmanaged does.
    async fn is_default_profile(&self, profile_uid: &ProfileUID) -> bool {
        self.config.get_profiles().await.is_ok_and(|profiles| {
            profiles
                .iter()
                .any(|p| &p.uid == profile_uid && p.p_type() == ProfileType::Default)
        })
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
            DeviceMessage::ThinkPadFanControl { enable, respond_to } => {
                let response = self.engine.thinkpad_fan_control(&enable).await;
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
                        colors: Vec::new(),
                        mode: LcdModeKind::from_name(mode, Some(image_path), None, None),
                    };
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
                    let applied = self
                        .engine
                        .set_profile(&device_uid, &channel_name, &profile_uid)
                        .await;
                    if applied.is_err() && self.is_default_profile(&profile_uid).await.not() {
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
            /// This hasn't been supported for some time, but may be in the future with Extensions.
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
                // let result = async {
                //     self.engine
                //         .set_pwm_mode(&device_uid, &channel_name, pwm_mode)
                //         .await?;
                //     let config_setting = Setting {
                //         channel_name,
                //         pwm_mode: Some(pwm_mode),
                //         ..Default::default()
                //     };
                //     self.config.set_device_setting(&device_uid, &config_setting);
                //     self.modes_controller.clear_active_modes().await;
                //     self.config.save_config_file().await
                // }
                // .await;
                let _ = respond_to.send(result);
            }
            DeviceMessage::DeviceSettingReset {
                device_uid,
                channel_name,
                respond_to,
            } => {
                let result = async {
                    self.verify_channel_available(&device_uid, &channel_name)?;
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
                    // Device is now known. Legacy690Lc devices still require a restart of the daemon.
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
                        colors: Vec::new(),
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

    pub async fn thinkpad_fan_control(&self, enable: bool) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let msg = DeviceMessage::ThinkPadFanControl {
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

/// Boundary resolution shared by REST and gRPC (both consume these DTOs):
/// user overrides replace the device name and channel/temp labels. Raw
/// names remain available via `system_name` (REST only) and the raw channel keys.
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
    use crate::device::{ChannelInfo, ChannelKind, DeviceInfo, DeviceType, TempInfo};
    use crate::events::amd_gpu_overdrive::OverdriveState;
    use crate::listeners::power_profile::PowerProfiles;
    use crate::repositories::repository::Repositories;
    use crate::setting::DEFAULT_PROFILE_UID;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use axum::routing::post;
    use axum::Router;
    use serial_test::serial;
    use std::collections::HashMap;
    use tower::ServiceExt;

    const DEVICE_UID: &str = "dev-lcd";

    // Verify a conflict and a user error count as expected refusals, and anything else, such
    // as an IO failure, as a real failure that keeps its ERROR line.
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
                    colors: Vec::new(),
                    mode: LcdModeKind::Image {
                        image_file_processed: Some("/tmp/external.png".to_string()),
                    },
                },
            },
        }
    }

    /// Goal: an external tool's `log=false` LCD write must neither replace the user's saved
    /// setting nor deactivate their Mode.
    /// Methodology: save a temporary write with an active Mode, then check both are untouched.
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

    /// Goal: the same LCD write from a user is a real settings change: saved, Mode cleared.
    /// Methodology: the counterpart of the temporary write test with `log_success` set.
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

    /// Goal: re-applying the saved setting is not a deviation, so the Mode stays active.
    /// Methodology: pre-save the setting, then apply it again as a user write.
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
        let mut info = DeviceInfo::default();
        info.channels
            .insert("fan1".to_string(), ChannelInfo::default());
        let device = crate::device::Device::new(
            "fan device".to_string(),
            DeviceType::Hwmon,
            0,
            None,
            info,
            None,
            1.0,
        );
        let device_uid = device.uid.clone();
        let all_devices: AllDevices = Rc::new(HashMap::from([(
            device_uid.clone(),
            Rc::new(std::cell::RefCell::new(device)),
        )]));
        let config = Rc::new(Config::init_default_config().unwrap());
        config.create_device_list(&all_devices);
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

    /// Goal: choosing Unmanaged is saved even when the hand-back write fails, so the next start
    /// does not bring back the old Profile, and the error still reaches the UI. Method: apply
    /// the Default Profile to a fan whose reset fails, over a saved Graph Profile.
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

    /// Goal: the reset endpoint, used for LCD and lighting, saves its choice the same way.
    /// Method: reset a fan whose reset fails, over a saved Graph Profile.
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

    /// Goal: only a hand-back is saved on failure. A Profile that did not apply, or a channel the
    /// device lacks, leaves the config as it was. Method: apply an unknown Profile, then reset an
    /// unknown channel, and compare the saved settings.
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

    fn error_kind(result: Result<()>) -> Option<CCError> {
        result.unwrap_err().downcast::<CCError>().ok()
    }

    /// Goal: a setting naming a device, channel or Profile that is not there is the client's
    /// mistake, answered 404 or 400 rather than 500. Method: send each to a fan device.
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
        // Goal: GET /devices (and gRPC list_devices) DTOs carry resolved
        // names: overridden entries change, everything else stays raw.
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
            // No override for fan1: the raw detected label stays.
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

    // `rebuild` has no default: a JSON body without a bool in it starts nothing.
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

    // Verify the body's bool reaches the actor unchanged, through the real handler.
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

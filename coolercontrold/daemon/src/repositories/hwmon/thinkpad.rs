// SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::config::Config;
use crate::repositories::hwmon::device_io::DeviceIo;
use crate::repositories::hwmon::fans::{
    set_pwm_duty, set_pwm_enable_if_not_already, PWM_ENABLE_MANUAL_VALUE,
};
use crate::repositories::hwmon::hwmon_repo::{HwmonChannelInfo, HwmonDriverInfo};
use anyhow::{anyhow, Result};
use std::path::Path;
use std::rc::Rc;

const PWM_ENABLE_THINKPAD_FULL_SPEED: u8 = 0;

/// The `thinkpad_acpi` module rejects every pwm write while its `fan_control`
/// option is off, which is the usual reason an apply fails on a `ThinkPad`.
/// Appended to those errors so the log says what to do about it.
pub const FAN_CONTROL_HINT: &str =
    " If fan control is disabled for this ThinkPad, enable it on the device's page.";

pub async fn apply_speed_fixed(
    config: &Rc<Config>,
    hwmon_driver: &Rc<HwmonDriverInfo>,
    channel_info: &HwmonChannelInfo,
    speed_fixed: u8,
) -> Result<()> {
    let result = if speed_fixed == 100 && config.get_settings()?.thinkpad_full_speed {
        set_to_full_speed(&hwmon_driver.path, channel_info, &hwmon_driver.io).await
    } else {
        set_manual_duty(hwmon_driver, channel_info, speed_fixed).await
    };
    result.map_err(|err| anyhow!("{err}{FAN_CONTROL_HINT}"))
}

async fn set_manual_duty(
    hwmon_driver: &Rc<HwmonDriverInfo>,
    channel_info: &HwmonChannelInfo,
    speed_fixed: u8,
) -> Result<()> {
    set_pwm_enable_if_not_already(
        PWM_ENABLE_MANUAL_VALUE,
        &hwmon_driver.path,
        channel_info,
        &hwmon_driver.io,
    )
    .await?;
    set_pwm_duty(
        &hwmon_driver.path,
        channel_info,
        speed_fixed,
        &hwmon_driver.io,
    )
    .await
    .map_err(|err| {
        anyhow!(
            "Error on {}:{} for device duty {speed_fixed}% - {err}",
            hwmon_driver.name,
            channel_info.name
        )
    })
}

/// `pwm_enable` 0 means "full-speed" on `ThinkPads`; on other devices the effect differs. See:
/// [Kernel Doc](https://www.kernel.org/doc/html/latest/admin-guide/laptops/thinkpad-acpi.html#fan-control-and-monitoring-fan-speed-fan-enable-disable)
pub async fn set_to_full_speed(
    base_path: &Path,
    channel_info: &HwmonChannelInfo,
    io: &DeviceIo,
) -> Result<()> {
    // set to 100% first for consistent pwm duty-reporting behavior
    // (the driver doesn't automatically set the duty to 100% in full-speed mode)
    set_pwm_duty(base_path, channel_info, 100, io).await?;
    set_pwm_enable_if_not_already(PWM_ENABLE_THINKPAD_FULL_SPEED, base_path, channel_info, io).await
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;
    use crate::cc_fs;
    use crate::config::Config;
    use crate::repositories::hwmon::fans::{check_parsing_8, pwm_value_to_duty};
    use crate::repositories::hwmon::hwmon_repo::{
        AutoCurveInfo, ChannelReadSlots, HwmonChannelCapabilities, HwmonChannelType,
    };
    use crate::setting::CoolerControlSettings;
    use serial_test::serial;
    use std::path::PathBuf;
    use std::rc::Rc;

    struct HwmonFileContext {
        /// Owns the fixture directory, which is removed when the context drops.
        _dir: tempfile::TempDir,
        test_base_path: PathBuf,
    }

    fn setup() -> HwmonFileContext {
        let dir = tempfile::tempdir().unwrap();
        let test_base_path = dir.path().to_path_buf();
        HwmonFileContext {
            _dir: dir,
            test_base_path,
        }
    }

    #[test]
    #[serial]
    fn thinkpad_apply_speed() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(
                test_base_path.join("pwm1_enable"),
                PWM_ENABLE_MANUAL_VALUE.to_string().into_bytes(),
            )
            .await
            .unwrap();
            cc_fs::write(test_base_path.join("pwm1"), b"0".to_vec())
                .await
                .unwrap();
            let channel_info = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                pwm_enable_default: Some(2),
                name: String::new(),
                label: None,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                auto_curve: AutoCurveInfo::None,
                pwm_path: Some(test_base_path.join("pwm1")),
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };
            let config = Rc::new(Config::init_default_config().unwrap());
            let cc_settings = CoolerControlSettings {
                thinkpad_full_speed: true,
                ..Default::default()
            };
            config.set_settings(&cc_settings);
            let hwmon_info = Rc::new(HwmonDriverInfo {
                path: test_base_path.clone(),
                ..Default::default()
            });

            let result = apply_speed_fixed(&config, &hwmon_info, &channel_info, 50).await;

            let current_pwm_enable = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .unwrap();
            let current_duty = cc_fs::read_sysfs_value(&test_base_path.join("pwm1"))
                .await
                .and_then(check_parsing_8)
                .map(pwm_value_to_duty)
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(current_pwm_enable, PWM_ENABLE_MANUAL_VALUE.to_string());
            assert_eq!(current_duty, 50.);
        });
    }

    #[test]
    #[serial]
    fn thinkpad_apply_speed_error_carries_hint() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            // No pwm files, so every write fails like a locked ThinkPad.
            let channel_info = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                pwm_enable_default: Some(2),
                name: String::new(),
                label: None,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                auto_curve: AutoCurveInfo::None,
                pwm_path: Some(ctx.test_base_path.join("pwm1")),
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };
            let config = Rc::new(Config::init_default_config().unwrap());
            let hwmon_info = Rc::new(HwmonDriverInfo {
                path: ctx.test_base_path.clone(),
                ..Default::default()
            });

            let result = apply_speed_fixed(&config, &hwmon_info, &channel_info, 50).await;

            let err = result.unwrap_err().to_string();
            assert!(err.contains(FAN_CONTROL_HINT), "error: {err}");
        });
    }

    #[test]
    #[serial]
    fn thinkpad_apply_speed_full_speed() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(
                test_base_path.join("pwm1_enable"),
                PWM_ENABLE_MANUAL_VALUE.to_string().into_bytes(),
            )
            .await
            .unwrap();
            cc_fs::write(test_base_path.join("pwm1"), b"0".to_vec())
                .await
                .unwrap();
            let channel_info = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                pwm_enable_default: Some(2),
                name: String::new(),
                label: None,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                auto_curve: AutoCurveInfo::None,
                pwm_path: Some(test_base_path.join("pwm1")),
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };
            let config = Rc::new(Config::init_default_config().unwrap());
            let cc_settings = CoolerControlSettings {
                thinkpad_full_speed: true,
                ..Default::default()
            };
            config.set_settings(&cc_settings);
            let hwmon_info = Rc::new(HwmonDriverInfo {
                path: test_base_path.clone(),
                ..Default::default()
            });

            let result = apply_speed_fixed(&config, &hwmon_info, &channel_info, 100).await;

            let current_pwm_enable = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .unwrap();
            let current_duty = cc_fs::read_sysfs_value(&test_base_path.join("pwm1"))
                .await
                .and_then(check_parsing_8)
                .map(pwm_value_to_duty)
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(
                current_pwm_enable,
                PWM_ENABLE_THINKPAD_FULL_SPEED.to_string()
            );
            assert_eq!(current_duty, 100.);
        });
    }

    #[test]
    #[serial]
    fn thinkpad_apply_speed_after_full_speed() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(
                test_base_path.join("pwm1_enable"),
                PWM_ENABLE_THINKPAD_FULL_SPEED.to_string().into_bytes(),
            )
            .await
            .unwrap();
            cc_fs::write(test_base_path.join("pwm1"), b"255".to_vec())
                .await
                .unwrap();
            let channel_info = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                pwm_enable_default: Some(2),
                name: String::new(),
                label: None,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                auto_curve: AutoCurveInfo::None,
                pwm_path: Some(test_base_path.join("pwm1")),
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };
            let config = Rc::new(Config::init_default_config().unwrap());
            let cc_settings = CoolerControlSettings {
                thinkpad_full_speed: true,
                ..Default::default()
            };
            config.set_settings(&cc_settings);
            let hwmon_info = Rc::new(HwmonDriverInfo {
                path: test_base_path.clone(),
                ..Default::default()
            });

            let result = apply_speed_fixed(&config, &hwmon_info, &channel_info, 50).await;

            let current_pwm_enable = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .unwrap();
            let current_duty = cc_fs::read_sysfs_value(&test_base_path.join("pwm1"))
                .await
                .and_then(check_parsing_8)
                .map(pwm_value_to_duty)
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(current_pwm_enable, PWM_ENABLE_MANUAL_VALUE.to_string(),);
            assert_eq!(current_duty, 50.);
        });
    }

    #[test]
    #[serial]
    fn thinkpad_set_full_speed() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(
                test_base_path.join("pwm1_enable"),
                PWM_ENABLE_MANUAL_VALUE.to_string().into_bytes(),
            )
            .await
            .unwrap();
            cc_fs::write(test_base_path.join("pwm1"), b"0".to_vec())
                .await
                .unwrap();
            let channel_info = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                pwm_enable_default: Some(2),
                name: String::new(),
                label: None,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                auto_curve: AutoCurveInfo::None,
                pwm_path: Some(test_base_path.join("pwm1")),
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };

            let result =
                set_to_full_speed(test_base_path, &channel_info, &DeviceIo::default()).await;

            let current_pwm_enable = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .unwrap();
            let current_duty = cc_fs::read_sysfs_value(&test_base_path.join("pwm1"))
                .await
                .and_then(check_parsing_8)
                .map(pwm_value_to_duty)
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(
                current_pwm_enable,
                PWM_ENABLE_THINKPAD_FULL_SPEED.to_string()
            );
            assert_eq!(current_duty, 100.);
        });
    }

    #[test]
    fn full_speed_refused_by_a_conflict_is_written_again() {
        crate::rt::test_runtime(async {
            tokio::time::pause();
            let ctx = setup();
            std::fs::write(ctx.test_base_path.join("pwm1_enable"), "1").unwrap();
            let channel_info = HwmonChannelInfo {
                pwm_enable_default: Some(2),
                ..Default::default()
            };
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let mut refusals = 0;

            let result = recorder
                .serve_driver(
                    set_to_full_speed(&ctx.test_base_path, &channel_info, &io),
                    |path, _| {
                        if path.ends_with("pwm1_enable") && refusals == 0 {
                            refusals += 1;
                            return Err(std::io::Error::from_raw_os_error(nix::libc::EBUSY).into());
                        }
                        Ok(())
                    },
                )
                .await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(recorder.values(), ["255", "0", "0"]);
        });
    }
}

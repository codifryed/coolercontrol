// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Fan control on Apple Silicon, through the `macsmc_hwmon` driver.
//!
//! The driver has no manual switch. Writing a speed between `fanN_min` and `fanN_max` to
//! `fanN_target` takes the fan over, and writing `0` returns it to the firmware. Anything else
//! is rejected, so the daemon cannot stop a fan itself: a 0% duty hands the fan back, and 1 to
//! 100% spans the fan's own minimum to maximum.
//!
//! The driver refuses every write, the hand-back included, while its `fan_control` option is off.
//! Up to Linux 7.4 it also registers `fanN_target` read-only then. Later kernels and the t2linux
//! patches leave the file writable, so its mode alone does not say whether a fan can be driven.
//! See: `https://github.com/torvalds/linux/blob/master/drivers/hwmon/macsmc-hwmon.c`

use crate::device::{ChannelStatus, Duty, RPM};
use crate::repositories::hwmon::apple;
use crate::repositories::hwmon::device_io::DeviceIo;
use crate::repositories::hwmon::devices;
use crate::repositories::hwmon::hwmon_repo::{HwmonChannelInfo, HwmonChannelType, HwmonDriverInfo};
use anyhow::{Context, Result};
use log::{error, info};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::Not;
use std::path::{Path, PathBuf};

const FIRMWARE_TARGET: RPM = 0;
/// How far inside the limits a refused target is tried again. The driver reads them on every
/// write, and on some Macs they move by a few RPM between reads (omacom/omarchy issue 19619).
const LIMIT_JITTER_RPM: RPM = 20;
/// From the device's directory, through links the driver core also makes for a built-in driver.
const FAN_CONTROL_PARAM: &str = "driver/module/parameters/fan_control";
macro_rules! format_fan_target { ($($arg:tt)*) => {{ format!("fan{}_target", $($arg)*) }}; }
macro_rules! format_fan_min { ($($arg:tt)*) => {{ format!("fan{}_min", $($arg)*) }}; }
macro_rules! format_fan_max { ($($arg:tt)*) => {{ format!("fan{}_max", $($arg)*) }}; }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FanLimits {
    min_rpm: RPM,
    max_rpm: RPM,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MacSmcHwmon {
    path: PathBuf,
    fans: RefCell<HashMap<u8, FanLimits>>,
    #[serde(skip)]
    hand_back_logged: Cell<bool>,
    /// Fans given an in-range target this session. From then on the driver knows what the SMC
    /// is doing with the fan, so a bare `0` lands.
    #[serde(skip)]
    synced_fans: RefCell<HashSet<u8>>,
}

impl MacSmcHwmon {
    pub async fn new(path: &Path, channels: &[HwmonChannelInfo], io: &DeviceIo) -> Self {
        let mut fans = HashMap::with_capacity(channels.len());
        for channel in channels {
            if channel.hwmon_type != HwmonChannelType::Fan {
                continue;
            }
            if channel.caps.is_apple_smc().not() {
                continue;
            }
            match read_limits(path, channel.number, io).await {
                Some(limits) => {
                    fans.insert(channel.number, limits);
                }
                // Detection read these moments ago, so this is a driver fault. Writes to the
                // fan are refused from here on, which names it again.
                None => error!(
                    "The speed limits of {} at {} can no longer be read.",
                    channel.name,
                    path.display()
                ),
            }
        }
        Self {
            path: path.to_path_buf(),
            fans: RefCell::new(fans),
            hand_back_logged: Cell::new(false),
            synced_fans: RefCell::new(HashSet::with_capacity(channels.len())),
        }
    }

    pub async fn read_one_fan_status(
        &self,
        driver: &HwmonDriverInfo,
        channel: &HwmonChannelInfo,
    ) -> Option<ChannelStatus> {
        apple::read_fan_status(driver, channel, |rpm| {
            self.duty_from_rpm(channel.number, rpm)
        })
        .await
    }

    pub async fn set_fan_duty(&self, channel_number: u8, duty: Duty, io: &DeviceIo) -> Result<()> {
        let limits = self.limits(channel_number).with_context(|| {
            format!(
                "No speed limits are known for fan{channel_number} at {}",
                self.path.display()
            )
        })?;
        let targets = duty_targets(limits, duty, self.is_synced(channel_number));
        if targets[1] == Some(FIRMWARE_TARGET) {
            self.log_first_hand_back(channel_number);
        }
        self.write_targets(channel_number, targets, io).await
    }

    /// The driver acts on `0` only while it believes the fan is manual. It forgets that when it
    /// is reloaded, and the SMC does not. A target at the minimum first makes the two agree, so
    /// the `0` that follows always lands.
    pub async fn set_to_auto_control(&self, channel_number: u8, io: &DeviceIo) -> Result<()> {
        let targets = hand_back_targets(self.limits(channel_number));
        self.write_targets(channel_number, targets, io).await
    }

    /// Every fan the driver exposes, including ones the user has disabled. A fan's files allow
    /// control when the driver would accept a target for it, and reports the limits a duty is
    /// mapped onto.
    ///
    /// Says nothing about a fan it cannot control, and leaves an error to the caller: the
    /// hardware report calls this too.
    pub async fn init_fans(
        base_path: &Path,
        fan_control_is_off: bool,
        io: &DeviceIo,
    ) -> Result<Vec<HwmonChannelInfo>> {
        apple::detect_target_fans(base_path, io, async |channel_number| {
            if fan_control_is_off {
                return false;
            }
            apple::is_writable(&base_path.join(format_fan_target!(channel_number)))
                && read_limits(base_path, channel_number, io).await.is_some()
        })
        .await
    }

    /// Repository init only, so it is logged once per start and never by a hardware report.
    pub fn log_fan_control_off(base_path: &Path, channels: &[HwmonChannelInfo]) {
        let is_locked = channels
            .iter()
            .any(|channel| channel.caps.is_apple_smc_read_only());
        if is_locked {
            info!(
                "The macsmc_hwmon fans at {} cannot be controlled: fan control needs the module \
                 loaded with fan_control=1.",
                base_path.display()
            );
        }
    }

    fn duty_from_rpm(&self, channel_number: u8, rpm: RPM) -> f64 {
        self.limits(channel_number)
            .map_or(0., |limits| duty_from_rpm(limits, rpm))
    }

    fn limits(&self, channel_number: u8) -> Option<FanLimits> {
        self.fans.borrow().get(&channel_number).copied()
    }

    /// 0% reads as "off" but means "the firmware decides" here, so say it once.
    fn log_first_hand_back(&self, channel_number: u8) {
        if self.hand_back_logged.replace(true) {
            return;
        }
        info!(
            "fan{channel_number} at {} is set to 0%. The driver cannot stop a fan, so it is \
             handed back to the firmware, which may keep it spinning.",
            self.path.display()
        );
    }

    fn is_synced(&self, channel_number: u8) -> bool {
        self.synced_fans.borrow().contains(&channel_number)
    }

    /// Every write is attempted, so the hand-back to firmware is tried even after a failed minimum
    /// write. The first failure is the one reported.
    async fn write_targets(
        &self,
        channel_number: u8,
        targets: [Option<RPM>; 2],
        io: &DeviceIo,
    ) -> Result<()> {
        let mut result = Ok(());
        for rpm in targets.into_iter().flatten() {
            result = result.and(self.write_target(channel_number, rpm, io).await);
        }
        result
    }

    async fn write_target(&self, channel_number: u8, rpm: RPM, io: &DeviceIo) -> Result<()> {
        debug_assert!(
            rpm == FIRMWARE_TARGET
                || self
                    .limits(channel_number)
                    .is_some_and(|limits| (limits.min_rpm..=limits.max_rpm).contains(&rpm)),
            "the driver rejects a target outside the fan's limits"
        );
        let target_path = self.path.join(format_fan_target!(channel_number));
        let mut result = apple::write_number(&target_path, rpm, io).await;
        // Never for a `0`: moved inside the limits it would take the fan instead of releasing it.
        let may_retry = rpm != FIRMWARE_TARGET;
        if may_retry && result.as_ref().is_err_and(is_out_of_range) {
            if let Some(limits) = read_limits(&self.path, channel_number, io).await {
                self.fans.borrow_mut().insert(channel_number, limits);
                result = apple::write_number(&target_path, well_inside(limits, rpm), io).await;
            }
        }
        result?;
        if rpm != FIRMWARE_TARGET {
            self.synced_fans.borrow_mut().insert(channel_number);
        }
        Ok(())
    }
}

pub fn fan_control_param(base_path: &Path) -> PathBuf {
    devices::device_path(base_path).join(FAN_CONTROL_PARAM)
}

/// False when the option cannot be read, which leaves the file modes to decide: Asahi kernels
/// 6.12 to 6.16 name it `melt_my_mac`, and their file modes tell the truth.
pub async fn fan_control_is_off(base_path: &Path, io: &DeviceIo) -> bool {
    io.read_text(&fan_control_param(base_path))
        .await
        .is_ok_and(|value| value.trim() == "N")
}

/// `None` when the limits do not form a range: hardware lies, and a duty can only be mapped
/// onto a real range.
async fn read_limits(base_path: &Path, channel_number: u8, io: &DeviceIo) -> Option<FanLimits> {
    let min_rpm = apple::read_rpm(&base_path.join(format_fan_min!(channel_number)), io).await?;
    let max_rpm = apple::read_rpm(&base_path.join(format_fan_max!(channel_number)), io).await?;
    (min_rpm < max_rpm).then_some(FanLimits { min_rpm, max_rpm })
}

fn is_out_of_range(err: &anyhow::Error) -> bool {
    err.downcast_ref::<io::Error>()
        .is_some_and(|io_err| io_err.kind() == io::ErrorKind::InvalidInput)
}

fn well_inside(limits: FanLimits, rpm: RPM) -> RPM {
    debug_assert!(limits.min_rpm < limits.max_rpm);
    // Half the span at most, so the two margins cannot cross on a narrow range.
    let margin = LIMIT_JITTER_RPM.min((limits.max_rpm - limits.min_rpm) / 2);
    rpm.clamp(limits.min_rpm + margin, limits.max_rpm - margin)
}

/// Without known limits there is no in-range target to write first, so only the `0` is left.
fn hand_back_targets(limits: Option<FanLimits>) -> [Option<RPM>; 2] {
    [limits.map(|limits| limits.min_rpm), Some(FIRMWARE_TARGET)]
}

/// The driver ignores a bare `0`, and still reports success, unless it believes the fan is
/// manual. After a reload or an unclean stop it does not, while the SMC may still hold the fan.
/// So the first 0% of a session is the whole hand-back, and a plain `0` serves once synced.
fn duty_targets(limits: FanLimits, duty: Duty, is_synced: bool) -> [Option<RPM>; 2] {
    let rpm = rpm_from_duty(limits, duty);
    if rpm == FIRMWARE_TARGET {
        if is_synced.not() {
            return hand_back_targets(Some(limits));
        }
    }
    [None, Some(rpm)]
}

/// 0% is the firmware target: the driver takes no speed below the minimum, so the fan cannot
/// be stopped from here.
#[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
fn rpm_from_duty(limits: FanLimits, duty: Duty) -> RPM {
    debug_assert!(limits.min_rpm < limits.max_rpm);
    if duty == 0 {
        return FIRMWARE_TARGET;
    }
    let span = f64::from(limits.max_rpm - limits.min_rpm);
    let rpm = f64::from(limits.min_rpm) + span * f64::from(duty.min(100)) / 100.;
    (rpm.round() as RPM).clamp(limits.min_rpm, limits.max_rpm)
}

/// A fan the firmware runs below the minimum, or has stopped, reads as 0%.
fn duty_from_rpm(limits: FanLimits, rpm: RPM) -> f64 {
    debug_assert!(limits.min_rpm < limits.max_rpm);
    if rpm <= limits.min_rpm {
        return 0.;
    }
    if rpm >= limits.max_rpm {
        return 100.;
    }
    let span = f64::from(limits.max_rpm - limits.min_rpm);
    (f64::from(rpm - limits.min_rpm) * 100. / span).round()
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;
    use crate::cc_fs;
    use crate::repositories::hwmon::hwmon_repo::HwmonChannelCapabilities;
    use serial_test::serial;
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    /// The M1 Max's limits, from the reporter of issue 622.
    const M1_MAX: FanLimits = FanLimits {
        min_rpm: 1499,
        max_rpm: 5348,
    };

    async fn seed_fan(fan: u8, target: &str) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        for (file, value) in [
            (format_fan_target!(fan), target),
            (format!("fan{fan}_input"), "1520"),
            (format_fan_min!(fan), "1499"),
            (format_fan_max!(fan), "5348"),
        ] {
            cc_fs::write(dir.join(file), value.as_bytes().to_vec())
                .await
                .unwrap();
        }
        tmp
    }

    async fn read_target(dir: &Path, fan: u8) -> String {
        cc_fs::read_sysfs(dir.join(format_fan_target!(fan)))
            .await
            .unwrap()
            .trim()
            .to_owned()
    }

    async fn handler_for(dir: &Path, io: &DeviceIo) -> (MacSmcHwmon, Vec<HwmonChannelInfo>) {
        let channels = MacSmcHwmon::init_fans(dir, false, io).await.unwrap();
        (MacSmcHwmon::new(dir, &channels, io).await, channels)
    }

    #[test]
    fn a_duty_spans_min_to_max_and_zero_is_the_firmware() {
        assert_eq!(rpm_from_duty(M1_MAX, 0), 0);
        assert_eq!(rpm_from_duty(M1_MAX, 1), 1537);
        assert_eq!(rpm_from_duty(M1_MAX, 25), 2461);
        assert_eq!(rpm_from_duty(M1_MAX, 50), 3424);
        assert_eq!(rpm_from_duty(M1_MAX, 100), 5348);
        assert_eq!(rpm_from_duty(M1_MAX, 255), 5348);
    }

    #[test]
    fn a_speed_reads_back_as_the_duty_that_set_it() {
        assert_eq!(duty_from_rpm(M1_MAX, 0), 0.);
        assert_eq!(duty_from_rpm(M1_MAX, 1499), 0.);
        assert_eq!(duty_from_rpm(M1_MAX, 1537), 1.);
        assert_eq!(duty_from_rpm(M1_MAX, 3424), 50.);
        assert_eq!(duty_from_rpm(M1_MAX, 5348), 100.);
        assert_eq!(duty_from_rpm(M1_MAX, 6000), 100.);
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_duty_read_back_allocates_nothing() {
        let handler = MacSmcHwmon {
            path: PathBuf::new(),
            fans: RefCell::new(HashMap::from([(1, M1_MAX)])),
            hand_back_logged: Cell::new(false),
            synced_fans: RefCell::default(),
        };

        let (duty, allocations) =
            crate::alloc_count::count_allocations(|| handler.duty_from_rpm(1, 3424));

        assert!((duty - 50.).abs() < f64::EPSILON);
        assert_eq!(allocations, 0);
    }

    /// Asserts the planned write order, since a plain file only keeps the last value.
    #[test]
    fn a_hand_back_writes_the_minimum_then_zero() {
        assert_eq!(hand_back_targets(Some(M1_MAX)), [Some(1499), Some(0)]);
        assert_eq!(hand_back_targets(None), [None, Some(0)]);
    }

    /// No `fanN_manual` file: this driver never has one.
    #[test]
    #[serial]
    fn a_fan_with_a_writable_target_is_controllable() {
        cc_fs::test_runtime(async {
            let tmp = seed_fan(1, "0").await;
            let dir = tmp.path().to_path_buf();
            let io = DeviceIo::default();

            let (handler, channels) = handler_for(&dir, &io).await;

            assert_eq!(channels.len(), 1);
            assert_eq!(channels[0].name, "fan1");
            assert!(channels[0].caps.is_apple_smc());
            assert!(channels[0].caps.is_fan_controllable());
            assert!(channels[0].caps.has_rpm());
            assert!(channels[0].caps.has_pwm().not());
            assert_eq!(handler.limits(1), Some(M1_MAX));
        });
    }

    #[test]
    #[serial]
    fn a_fan_with_a_read_only_target_is_shown_but_not_controllable() {
        cc_fs::test_runtime(async {
            let tmp = seed_fan(1, "0").await;
            let dir = tmp.path().to_path_buf();
            cc_fs::set_permissions(dir.join("fan1_target"), Permissions::from_mode(0o444))
                .await
                .unwrap();
            let io = DeviceIo::default();

            let (handler, channels) = handler_for(&dir, &io).await;

            assert_eq!(channels.len(), 1);
            assert!(channels[0].caps.has_rpm());
            assert!(channels[0].caps.is_apple_smc().not());
            assert!(channels[0].caps.is_fan_controllable().not());
            assert!(handler.fans.borrow().is_empty());
        });
    }

    #[test]
    #[serial]
    fn a_fan_without_a_real_range_is_not_controllable() {
        cc_fs::test_runtime(async {
            let inverted_tmp = seed_fan(1, "0").await;
            let inverted = inverted_tmp.path().to_path_buf();
            cc_fs::write(inverted.join("fan1_max"), b"1000".to_vec())
                .await
                .unwrap();
            let unbounded_tmp = seed_fan(1, "0").await;
            let unbounded = unbounded_tmp.path().to_path_buf();
            cc_fs::remove_file(unbounded.join("fan1_max"))
                .await
                .unwrap();
            let io = DeviceIo::default();

            let inverted_fans = MacSmcHwmon::init_fans(&inverted, false, &io).await.unwrap();
            let unbounded_fans = MacSmcHwmon::init_fans(&unbounded, false, &io)
                .await
                .unwrap();

            assert_eq!(inverted_fans.len(), 1);
            assert!(inverted_fans[0].caps.is_fan_controllable().not());
            assert_eq!(unbounded_fans.len(), 1);
            assert!(unbounded_fans[0].caps.is_fan_controllable().not());
        });
    }

    #[test]
    #[serial]
    fn a_duty_is_written_as_a_target_and_zero_hands_the_fan_back() {
        cc_fs::test_runtime(async {
            let tmp = seed_fan(1, "0").await;
            let dir = tmp.path().to_path_buf();
            let io = DeviceIo::default();
            let (handler, _) = handler_for(&dir, &io).await;

            let half = handler.set_fan_duty(1, 50, &io).await;
            let half_target = read_target(&dir, 1).await;
            let zero = handler.set_fan_duty(1, 0, &io).await;
            let zero_target = read_target(&dir, 1).await;
            let unknown_fan = handler.set_fan_duty(2, 50, &io).await;

            assert!(half.is_ok());
            assert_eq!(half_target, "3424");
            assert!(zero.is_ok());
            assert_eq!(zero_target, "0");
            assert!(handler.hand_back_logged.get());
            assert!(unknown_fan.is_err());
        });
    }

    /// The driver may have forgotten a fan the SMC still holds, so a hand-back that failed is
    /// written in full again. Asserts the planned targets, since a plain file only keeps the
    /// last value. The broken fan's target is a directory, which no write can land on.
    #[test]
    #[serial]
    fn the_first_zero_of_a_session_is_a_whole_hand_back() {
        cc_fs::test_runtime(async {
            let io = DeviceIo::default();
            let planned = |handler: &MacSmcHwmon| duty_targets(M1_MAX, 0, handler.is_synced(1));
            let idle_dir_tmp = seed_fan(1, "3000").await;
            let idle_dir = idle_dir_tmp.path().to_path_buf();
            let (idle, _) = handler_for(&idle_dir, &io).await;
            let driven_dir_tmp = seed_fan(1, "0").await;
            let driven_dir = driven_dir_tmp.path().to_path_buf();
            let (driven, _) = handler_for(&driven_dir, &io).await;
            let broken_dir_tmp = seed_fan(1, "3000").await;
            let broken_dir = broken_dir_tmp.path().to_path_buf();
            let (broken, _) = handler_for(&broken_dir, &io).await;
            cc_fs::remove_file(broken_dir.join("fan1_target"))
                .await
                .unwrap();
            cc_fs::create_dir_all(broken_dir.join("fan1_target"))
                .await
                .unwrap();

            let first_zero = planned(&idle);
            let first_result = idle.set_fan_duty(1, 0, &io).await;
            let repeated_zero = planned(&idle);
            let repeated_result = idle.set_fan_duty(1, 0, &io).await;
            let idle_target = read_target(&idle_dir, 1).await;

            driven.set_fan_duty(1, 50, &io).await.unwrap();
            let zero_after_duty = planned(&driven);

            let failed_result = broken.set_fan_duty(1, 0, &io).await;
            let zero_after_failure = planned(&broken);

            assert_eq!(first_zero, [Some(1499), Some(0)]);
            assert!(first_result.is_ok());
            assert_eq!(repeated_zero, [None, Some(0)]);
            assert!(repeated_result.is_ok());
            assert_eq!(idle_target, "0");
            assert_eq!(zero_after_duty, [None, Some(0)]);
            assert!(failed_result.is_err());
            assert_eq!(zero_after_failure, [Some(1499), Some(0)]);
            assert_eq!(duty_targets(M1_MAX, 50, false), [None, Some(3424)]);
            assert_eq!(duty_targets(M1_MAX, 50, true), [None, Some(3424)]);
        });
    }

    #[test]
    fn a_retried_target_keeps_clear_of_both_limits() {
        let narrow = FanLimits {
            min_rpm: 1500,
            max_rpm: 1501,
        };
        assert_eq!(well_inside(M1_MAX, 1499), 1519);
        assert_eq!(well_inside(M1_MAX, 5348), 5328);
        assert_eq!(well_inside(M1_MAX, 3424), 3424);
        assert_eq!(well_inside(narrow, 1500), 1500);
        assert_eq!(well_inside(narrow, 9000), 1501);
    }

    /// The driver as it answers a target: `0` or one inside the limits it reads itself.
    fn driver_answer(limits: FanLimits, target: &str) -> Result<()> {
        let rpm: RPM = target.parse()?;
        if rpm == FIRMWARE_TARGET || (limits.min_rpm..=limits.max_rpm).contains(&rpm) {
            return Ok(());
        }
        Err(io::Error::from(io::ErrorKind::InvalidInput).into())
    }

    /// The driver's limits have closed in by a few RPM since the daemon read them.
    #[test]
    #[serial]
    fn a_target_refused_at_a_moved_limit_is_written_inside_it() {
        cc_fs::test_runtime(async {
            let tmp = seed_fan(1, "0").await;
            let dir = tmp.path().to_path_buf();
            let (handler, _) = handler_for(&dir, &DeviceIo::default()).await;
            let moved = FanLimits {
                min_rpm: 1503,
                max_rpm: 5344,
            };
            for (file, rpm) in [("fan1_min", "1503"), ("fan1_max", "5344")] {
                cc_fs::write(dir.join(file), rpm.as_bytes().to_vec())
                    .await
                    .unwrap();
            }
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let accept = |_: &Path, target: &str| driver_answer(moved, target);

            let full = recorder
                .serve_driver(handler.set_fan_duty(1, 100, &io), accept)
                .await;
            let limits_after = handler.limits(1);
            handler.fans.borrow_mut().insert(1, M1_MAX);
            let hand_back = recorder
                .serve_driver(handler.set_to_auto_control(1, &io), accept)
                .await;

            let targets: Vec<&str> = recorder
                .writes()
                .iter()
                .map(|(_, target)| target.as_str())
                .collect();
            assert!(full.is_ok(), "{full:?}");
            assert_eq!(limits_after, Some(moved));
            assert!(hand_back.is_ok(), "{hand_back:?}");
            assert_eq!(targets, ["5348", "5324", "1499", "1523", "0"]);
        });
    }

    #[test]
    #[serial]
    fn a_refused_hand_back_is_an_error_and_sets_no_speed() {
        cc_fs::test_runtime(async {
            let tmp = seed_fan(1, "0").await;
            let (handler, _) = handler_for(tmp.path(), &DeviceIo::default()).await;
            let (io, mut recorder) = DeviceIo::recording_for_test();

            let result = recorder
                .serve_driver(
                    handler.set_to_auto_control(1, &io),
                    |_, target| match target {
                        "0" => Err(io::Error::from(io::ErrorKind::InvalidInput).into()),
                        _ => Ok(()),
                    },
                )
                .await;

            let targets: Vec<&str> = recorder
                .writes()
                .iter()
                .map(|(_, target)| target.as_str())
                .collect();
            assert!(result.is_err());
            assert_eq!(targets, ["1499", "0"]);
        });
    }

    /// With the option off every write fails the same way, so trying again would only double them.
    #[test]
    #[serial]
    fn any_other_refusal_is_not_retried() {
        cc_fs::test_runtime(async {
            let tmp = seed_fan(1, "0").await;
            let (handler, _) = handler_for(tmp.path(), &DeviceIo::default()).await;
            let (io, mut recorder) = DeviceIo::recording_for_test();

            let result = recorder
                .serve_driver(handler.set_fan_duty(1, 50, &io), |_, _| {
                    Err(io::Error::from(io::ErrorKind::Unsupported).into())
                })
                .await;

            assert!(result.is_err());
            assert_eq!(recorder.writes().len(), 1);
        });
    }

    #[test]
    #[serial]
    fn a_hand_back_leaves_the_firmware_in_control() {
        cc_fs::test_runtime(async {
            let tmp = seed_fan(1, "3000").await;
            let dir = tmp.path().to_path_buf();
            let io = DeviceIo::default();
            let (handler, _) = handler_for(&dir, &io).await;

            let result = handler.set_to_auto_control(1, &io).await;

            let target = read_target(&dir, 1).await;
            let fan_min = cc_fs::read_sysfs(dir.join("fan1_min")).await.unwrap();
            let file_count = cc_fs::read_dir(&dir).unwrap().count();
            assert!(result.is_ok());
            assert_eq!(target, "0");
            assert_eq!(fan_min.trim(), "1499");
            assert_eq!(file_count, 4);
        });
    }

    #[test]
    #[serial]
    fn a_status_carries_the_speed_and_its_duty() {
        cc_fs::test_runtime(async {
            let tmp = seed_fan(1, "3424").await;
            let dir = tmp.path().to_path_buf();
            cc_fs::write(dir.join("fan1_input"), b"3424".to_vec())
                .await
                .unwrap();
            let io = DeviceIo::default();
            let (handler, channels) = handler_for(&dir, &io).await;
            let driver = HwmonDriverInfo {
                path: dir.clone(),
                channels: channels.clone(),
                ..Default::default()
            };
            let read_only_channel = HwmonChannelInfo {
                caps: HwmonChannelCapabilities::RPM,
                ..channels[0].clone()
            };

            let controllable = handler.read_one_fan_status(&driver, &channels[0]).await;
            let read_only = handler
                .read_one_fan_status(&driver, &read_only_channel)
                .await;
            cc_fs::remove_file(dir.join("fan1_input")).await.unwrap();
            let unreadable = handler.read_one_fan_status(&driver, &channels[0]).await;

            let controllable = controllable.unwrap();
            assert_eq!(controllable.rpm, Some(3424));
            assert_eq!(controllable.duty, Some(50.));
            let read_only = read_only.unwrap();
            assert_eq!(read_only.rpm, Some(3424));
            assert_eq!(read_only.duty, None);
            assert!(unreadable.is_none());
        });
    }
}

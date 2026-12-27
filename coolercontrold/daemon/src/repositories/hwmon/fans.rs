// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later
use crate::cc_fs;
use crate::cc_fs::{ReadIndex, SysfsValue};
use crate::device::{ChannelStatus, Duty};
use crate::diagnostics::support::{self, ChannelDiagnosis, ChannelEvidence};
use crate::repositories::hwmon::device_io::{DeviceIo, READ_BATCH_MAX};
use crate::repositories::hwmon::hwmon_repo::{
    AutoCurveInfo, ChannelReadSlots, HwmonChannelCapabilities, HwmonChannelInfo, HwmonChannelType,
    HwmonDriverInfo, SHUTDOWN_RESET_TIMEOUT,
};
use crate::repositories::hwmon::{apple, auto_curve, devices, probe};
use crate::rt;
use anyhow::{anyhow, Context, Result};
use futures_util::future::{join3, join_all};
use log::{debug, error, info, log, log_enabled, trace, warn, Level};
use regex::Regex;
use std::collections::HashMap;
use std::io::{Error, ErrorKind};
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

const PATTERN_PWM_FILE_NUMBER: &str = r"^pwm(?P<number>\d+)$";
const PATTERN_FAN_INPUT_FILE_NUMBER: &str = r"^fan(?P<number>\d+)_input$";
pub const PWM_ENABLE_MANUAL_VALUE: u8 = 1;
pub const PWM_ENABLE_AUTO_VALUE: u8 = 2;
pub const PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE: u8 = 5;
/// Kernel drivers, not hwmon names, which differ per chip. Each has the driver's firmware mode
/// and the one to try if the driver refuses it. The kernel cannot list them, and writing to find
/// out is not safe: a driver can accept 2 and mean a curve nothing has set, as `nzxt-kraken3`
/// does.
///
/// `nct6775` refuses `SmartFan` IV when the trip points are inconsistent; its auto value is
/// Thermal Cruise.
const BOARD_FIRMWARE_MODES: [(&str, u8, Option<u8>); 3] = [
    (
        "nct6775",
        PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE,
        Some(PWM_ENABLE_AUTO_VALUE),
    ),
    (
        "nct6775-i2c",
        PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE,
        Some(PWM_ENABLE_AUTO_VALUE),
    ),
    ("it87", PWM_ENABLE_AUTO_VALUE, None),
];
/// Fan channels one batched pass can decide for. Channel numbers are `u8` and unique per device.
const FAN_CHANNELS_MAX: usize = u8::MAX as usize + 1;
const _: () = assert!(FAN_CHANNELS_MAX * 2 <= READ_BATCH_MAX);

/// The wait before each retry of a refused write, so the length is the most retries one can get.
const WRITE_RETRY_BACKOFFS: [Duration; 2] = [Duration::from_millis(25), Duration::from_millis(75)];
/// Every backoff once, so a write with a budget of its own gets all its retries.
const WRITE_RETRY_BUDGET: Duration = {
    let mut backoff_total = Duration::ZERO;
    let mut index = 0;
    while index < WRITE_RETRY_BACKOFFS.len() {
        backoff_total = backoff_total.saturating_add(WRITE_RETRY_BACKOFFS[index]);
        index += 1;
    }
    backoff_total
};
/// Fans of one device that can use every backoff in one shutdown reset.
const BUSY_FANS_PER_RESET: u128 = 6;
/// Retry budgets of a change that still holds the permit when the reset starts: a firmware curve
/// has the most, one for its points and one for each of the two modes around them.
const HOLDER_BUDGETS: u128 = 3;
// The reset hands fans back one after another, so the waits of the busy ones add up, and past the
// timeout the healthy fans behind them would keep their last duty. This bounds the waits only, not
// the writes themselves, nor the second set of waits of a restore that falls back.
const _: () = {
    // Every budget is spent in full at worst.
    let waits_ms_max = (BUSY_FANS_PER_RESET + HOLDER_BUDGETS) * WRITE_RETRY_BUDGET.as_millis();
    assert!(waits_ms_max < SHUTDOWN_RESET_TIMEOUT.as_millis());
};

macro_rules! format_fan_input { ($($arg:tt)*) => {{ format!("fan{}_input", $($arg)*) }}; }
macro_rules! format_fan_label { ($($arg:tt)*) => {{ format!("fan{}_label", $($arg)*) }}; }
macro_rules! format_pwm { ($($arg:tt)*) => {{ format!("pwm{}", $($arg)*) }}; }
macro_rules! format_pwm_mode { ($($arg:tt)*) => {{ format!("pwm{}_mode", $($arg)*) }}; }
macro_rules! format_pwm_enable { ($($arg:tt)*) => {{ format!("pwm{}_enable", $($arg)*) }}; }

pub async fn init_fans(
    base_path: &Path,
    device_name: &str,
    kernel_driver: Option<&str>,
    io: &DeviceIo,
) -> Result<Vec<HwmonChannelInfo>> {
    let dir_entries = cc_fs::read_dir(base_path)?;
    let mut fan_caps = HashMap::new();
    for entry in dir_entries {
        let os_file_name = entry?.file_name();
        let file_name = os_file_name.to_str().context("File Name should be a str")?;
        detect_pwm(base_path, file_name, &mut fan_caps, io).await?;
        detect_rpm(base_path, file_name, &mut fan_caps, io).await?;
    }
    let mut fans = caps_to_hwmon_fans(base_path, device_name, kernel_driver, fan_caps, io).await?;
    fans.sort_by_key(|c| c.number);
    auto_curve::init_auto_curve_fans(base_path, &mut fans, device_name, io).await?;
    trace!(
        "Hwmon pwm fans detected: {fans:?} for {}",
        base_path.display()
    );
    Ok(fans)
}

/// `firmware_override_observed` is reserved for the duty-response probe, which
/// is the only thing that can establish it without adding reads to the write
/// path. Passive callers pass `false`.
pub fn diagnose_fan_channel(
    hwmon_name: &str,
    channel: &HwmonChannelInfo,
    firmware_override_observed: bool,
) -> ChannelDiagnosis {
    debug_assert_eq!(channel.hwmon_type, HwmonChannelType::Fan);
    if let Some(diagnosis) = apple::diagnose_fan(hwmon_name, channel) {
        // Apple fans are driven through `fanN_output` or `fanN_target`, not `pwmN`, so the
        // pwm-shaped evidence below would condemn a channel we are writing to, and would blame
        // a read-only one on a file its driver never has.
        return diagnosis;
    }
    let evidence = ChannelEvidence {
        has_pwm: channel.caps.has_pwm(),
        pwm_writable: channel.caps.is_fan_controllable(),
        has_rpm: channel.caps.has_rpm(),
        // `pwm_enable_default` is `Some` exactly when the driver exposed a
        // `pwmN_enable` file for this channel.
        has_pwm_enable: channel.pwm_enable_default.is_some(),
    };
    support::diagnose_channel(evidence, hwmon_name, firmware_override_observed)
}

/// Controllable channels stay silent: no noise for working hardware.
///
/// Called from repository init only. The hardware report calls `init_fans` too, so logging there
/// would repeat the same lines on every report request.
pub fn log_uncontrollable_channel(
    base_path: &Path,
    channel: &HwmonChannelInfo,
    diagnosis: &ChannelDiagnosis,
) {
    if diagnosis.verdict.is_controllable() {
        return;
    }
    let Some(evidence) = diagnosis.evidence.as_ref() else {
        // A driver-level verdict has no pwm facts to print.
        info!(
            "Fan channel {} at {} is not controllable: {:?}",
            channel.name,
            base_path.display(),
            diagnosis.verdict,
        );
        return;
    };
    info!(
        "Fan channel {} at {} is not controllable: {:?} (pwm: {}, writable: {}, rpm: {})",
        channel.name,
        base_path.display(),
        diagnosis.verdict,
        evidence.has_pwm,
        evidence.pwm_writable,
        evidence.has_rpm,
    );
}

/// Says why a fan's speed is missing. Repository init only, for the same reason as
/// `log_uncontrollable_channel`: detection stays quiet because the hardware report runs it too.
pub async fn log_unreadable_fan_speeds(base_path: &Path, fans: &[HwmonChannelInfo], io: &DeviceIo) {
    let caps = HwmonChannelCapabilities::empty();
    for channel_number in unread_fan_inputs(base_path, fans) {
        // Detection could not read this one. Reading it again, aloud, gives the reason.
        let _ = get_fan_rpm(io, base_path, &channel_number, &caps, None, None, true).await;
    }
}

/// The fans whose speed file is there and was not readable at detection, in fan order. Detection
/// gives a fan its speed whenever the file reads, so a file without one is a file that did not.
fn unread_fan_inputs(base_path: &Path, fans: &[HwmonChannelInfo]) -> Vec<u8> {
    let Ok(regex_fan_input_file) = Regex::new(PATTERN_FAN_INPUT_FILE_NUMBER) else {
        return Vec::new();
    };
    let Ok(dir_entries) = cc_fs::read_dir(base_path) else {
        return Vec::new();
    };
    let mut channel_numbers: Vec<u8> = dir_entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let os_file_name = entry.file_name();
            let captures = regex_fan_input_file.captures(os_file_name.to_str()?)?;
            captures.name("number")?.as_str().parse().ok()
        })
        .filter(|channel_number| {
            fans.iter()
                .any(|fan| fan.number == *channel_number && fan.caps.has_rpm())
                .not()
        })
        .collect();
    channel_numbers.sort_unstable();
    channel_numbers
}

/// Whether a directory entry names an attribute fan detection reads, `pwmN` or `fanN_input`, so a
/// chip with neither can be ruled out from its listing alone.
pub fn is_fan_attribute(file_name: &str) -> bool {
    // Compiled once. The patterns are constants, so only a typo fails, and the tests catch that.
    static PATTERNS: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        [PATTERN_PWM_FILE_NUMBER, PATTERN_FAN_INPUT_FILE_NUMBER]
            .map(|pattern| Regex::new(pattern).expect("fan attribute patterns are valid"))
    });
    PATTERNS.iter().any(|regex| regex.is_match(file_name))
}

async fn detect_pwm(
    base_path: &Path,
    file_name: &str,
    fan_caps: &mut HashMap<u8, HwmonChannelCapabilities>,
    io: &DeviceIo,
) -> Result<()> {
    let regex_pwm_file = Regex::new(PATTERN_PWM_FILE_NUMBER)?;
    if regex_pwm_file.is_match(file_name).not() {
        return Ok(());
    }
    let channel_number: u8 = regex_pwm_file
        .captures(file_name)
        .context("PWM Number should exist")?
        .name("number")
        .context("Number Group should exist")?
        .as_str()
        .parse()?;
    let pwm_path = base_path.join(format_pwm!(channel_number));
    if probe::read_until_ok(&pwm_path, async || try_read_pwm_duty(io, &pwm_path).await)
        .await
        .is_err()
        // Retries exhausted, or the failure was never transient. `get_pwm_duty` has the final
        // say: it owns the auto-mode refusal fallback and the warning.
        && get_pwm_duty(io, base_path, &channel_number, Some(&pwm_path), None, true)
            .await
            .is_none()
    {
        return Ok(());
    }
    let pwm_writable = determine_pwm_writable(base_path, channel_number);
    let caps = fan_caps
        .entry(channel_number)
        .or_insert(HwmonChannelCapabilities::empty());
    caps.insert(HwmonChannelCapabilities::PWM);
    caps.set(HwmonChannelCapabilities::FAN_WRITABLE, pwm_writable);
    Ok(())
}

pub async fn detect_rpm(
    base_path: &Path,
    file_name: &str,
    fan_caps: &mut HashMap<u8, HwmonChannelCapabilities>,
    io: &DeviceIo,
) -> Result<()> {
    let regex_fan_input_file = Regex::new(PATTERN_FAN_INPUT_FILE_NUMBER)?;
    if regex_fan_input_file.is_match(file_name).not() {
        return Ok(());
    }
    let channel_number: u8 = regex_fan_input_file
        .captures(file_name)
        .context("Fan Number should exist")?
        .name("number")
        .context("Number Group should exist")?
        .as_str()
        .parse()?;
    let rpm_path = base_path.join(format_fan_input!(channel_number));
    // Only readability matters here, so the guard's outcome does not.
    let caps = HwmonChannelCapabilities::empty();
    if probe::read_until_ok(&rpm_path, async || {
        try_read_fan_rpm(io, None, &rpm_path, &caps).await
    })
    .await
    .is_err()
        // Retries exhausted, or the failure was never transient. `get_fan_rpm` has the final say.
        // Quiet: the hardware report detects too. `log_unreadable_fan_speeds` warns at start.
        && get_fan_rpm(io, base_path, &channel_number, &caps, Some(&rpm_path), None, false)
            .await
            .is_none()
    {
        return Ok(());
    }
    fan_caps
        .entry(channel_number)
        .or_insert(HwmonChannelCapabilities::empty())
        .insert(HwmonChannelCapabilities::RPM);
    Ok(())
}

async fn caps_to_hwmon_fans(
    base_path: &Path,
    device_name: &str,
    kernel_driver: Option<&str>,
    fan_caps: HashMap<u8, HwmonChannelCapabilities>,
    io: &DeviceIo,
) -> Result<Vec<HwmonChannelInfo>> {
    let mut fans = vec![];
    for (channel_number, mut fan_cap) in fan_caps {
        let pwm_enable_at_init = current_pwm_enable(io, base_path, channel_number, None).await;
        let pwm_enable_default =
            restored_pwm_enable(pwm_enable_at_init, device_name, kernel_driver);
        let channel_name = get_fan_channel_name(channel_number);
        let label = get_fan_channel_label(base_path, &channel_number, io).await;
        // The raw driver label, so neither sensors.conf nor a user label can lift the rpm guard.
        if label.as_deref().is_some_and(label_names_non_rpm_unit) {
            fan_cap.insert(HwmonChannelCapabilities::NON_RPM_UNIT);
        }
        let pwm_path = fan_cap
            .has_pwm()
            .then(|| base_path.join(format_pwm!(channel_number)));
        let rpm_path = fan_cap
            .has_rpm()
            .then(|| base_path.join(format_fan_input!(channel_number)));
        fans.push(HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: channel_number,
            pwm_enable_default,
            name: channel_name,
            label,
            caps: fan_cap,
            auto_curve: AutoCurveInfo::None,
            pwm_path,
            rpm_path,
            temp_path: None,
            read_slot: ChannelReadSlots::default(),
        });
    }
    Ok(fans)
}

/// What one fan channel needs read this tick.
///
/// The caller decides, because it depends on the duty cache, which lives with the repository.
/// Reading every channel's pwm every tick is exactly what that cache exists to avoid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanRead {
    /// Real pwm duty and rpm.
    Full,
    /// Rpm only, reporting this duty, which the caller took from its cache.
    RpmOnly(Duty),
}

/// One channel's outcome from a batched fan read.
#[derive(Debug)]
pub enum FanReading {
    /// A full read that produced everything expected of the channel.
    Full { rpm: Option<u32>, duty: Option<f64> },
    /// An rpm-only read, with the duty decided for it. `rpm` is `None` when the channel has no rpm
    /// capability, which is not a failure.
    Rpm { rpm: Option<u32>, duty: Duty },
    /// Something the channel was expected to report did not read, so the caller should treat this
    /// tick as a miss and let staleness accumulate.
    Failed,
}

/// Reads a set of fan channels in one hop, honouring each channel's own decision.
///
/// Only the attributes the caller asked for are read, so a device whose duty cache is fresh still
/// pays rpm reads alone. The saving is round trips, not attributes: the pass reads exactly what it
/// would have read one channel at a time.
///
/// `want` is asked once per channel, before any read, and the answers are kept on the stack, so the
/// reply is walked exactly as the batch was laid out even if the caller's state changes while the
/// read is in flight. `on_reading` is called once per channel, in order.
///
/// # Panics
///
/// If `channels` holds more than `FAN_CHANNELS_MAX` channels.
pub async fn read_fan_statuses<'a>(
    driver: &'a HwmonDriverInfo,
    channels: impl Iterator<Item = &'a HwmonChannelInfo> + Clone,
    mut want: impl FnMut(&HwmonChannelInfo) -> FanRead,
    mut on_reading: impl FnMut(&'a HwmonChannelInfo, FanReading),
) {
    let mut decided = [FanRead::Full; FAN_CHANNELS_MAX];
    let mut decided_len: usize = 0;
    for channel in channels.clone() {
        assert!(decided_len < FAN_CHANNELS_MAX, "too many fan channels");
        decided[decided_len] = want(channel);
        decided_len += 1;
    }
    let decided = &decided[..decided_len];
    let slots = channels
        .clone()
        .zip(decided)
        .flat_map(|(channel, &read)| fan_slots(channel, read).into_iter().flatten());
    let mut batch = driver.io.read_many(slots).await;
    let mut taken: usize = 0;

    let log_error = log_enabled!(log::Level::Debug);
    for (channel, &channel_want) in channels.zip(decided) {
        // A channel's slots sit together in the batch, pwm first, as `fan_slots` laid them out.
        let [pwm_slot, rpm_slot] = fan_slots(channel, channel_want);
        let mut take_next = || {
            taken += 1;
            batch.take(taken - 1)
        };
        let pwm_raw = pwm_slot.map(|_| take_next());
        let rpm_raw = rpm_slot.map(|_| take_next());
        let reading =
            fan_reading_from(driver, channel, channel_want, pwm_raw, rpm_raw, log_error).await;
        on_reading(channel, reading);
    }
    debug_assert_eq!(
        taken,
        batch.len(),
        "every batched result belongs to a channel"
    );
}

async fn fan_reading_from(
    driver: &HwmonDriverInfo,
    channel: &HwmonChannelInfo,
    want: FanRead,
    pwm_raw: Option<Result<SysfsValue>>,
    rpm_raw: Option<Result<SysfsValue>>,
    log_error: bool,
) -> FanReading {
    let fan_rpm = rpm_raw.and_then(|raw| {
        let raw = raw
            .and_then(check_parsing_32)
            .map(|rpm| guard_fan_rpm(rpm, &channel.caps));
        interpret_fan_rpm(|| rpm_path_for(driver, channel), raw, log_error)
    });
    if let FanRead::RpmOnly(duty) = want {
        debug_assert!(pwm_raw.is_none());
        // An expected rpm that did not read is a miss; a channel with no rpm at all is not.
        return if channel.caps.has_rpm() && fan_rpm.is_none() {
            FanReading::Failed
        } else {
            FanReading::Rpm { rpm: fan_rpm, duty }
        };
    }
    let fan_duty = match pwm_raw {
        Some(raw) => {
            let raw = raw.and_then(check_parsing_8).map(pwm_value_to_duty);
            interpret_pwm_duty(
                &driver.io,
                &driver.path,
                &channel.number,
                || pwm_path_for(driver, channel),
                channel.read_slot.pwm_enable,
                raw,
                log_error,
            )
            .await
        }
        None => None,
    };
    let expected_pwm_failed = channel.caps.has_pwm() && fan_duty.is_none();
    let expected_rpm_failed = channel.caps.has_rpm() && fan_rpm.is_none();
    if expected_pwm_failed || expected_rpm_failed {
        FanReading::Failed
    } else {
        FanReading::Full {
            rpm: fan_rpm,
            duty: fan_duty,
        }
    }
}

/// The (pwm, rpm) slots one channel adds to a batch, in batch order. The pwm is left out when the
/// caller wants rpm only.
fn fan_slots(channel: &HwmonChannelInfo, want: FanRead) -> [Option<ReadIndex>; 2] {
    let pwm = (want == FanRead::Full)
        .then_some(channel.read_slot.pwm)
        .flatten();
    debug_assert!(want == FanRead::Full || pwm.is_none());
    [pwm, channel.read_slot.rpm]
}

fn pwm_path_for(driver: &HwmonDriverInfo, channel: &HwmonChannelInfo) -> PathBuf {
    channel
        .pwm_path
        .clone()
        .unwrap_or_else(|| driver.path.join(format_pwm!(channel.number)))
}

fn rpm_path_for(driver: &HwmonDriverInfo, channel: &HwmonChannelInfo) -> PathBuf {
    channel
        .rpm_path
        .clone()
        .unwrap_or_else(|| driver.path.join(format_fan_input!(channel.number)))
}

/// Per channel, so the preload loop on a slow device can hold the device permit for one read
/// instead of across the device's whole channel set.
pub async fn read_one_fan_status(
    driver: &HwmonDriverInfo,
    channel: &HwmonChannelInfo,
) -> Option<ChannelStatus> {
    debug_assert_eq!(channel.hwmon_type, HwmonChannelType::Fan);
    let fan_duty = if channel.caps.has_pwm() {
        get_pwm_duty(
            &driver.io,
            &driver.path,
            &channel.number,
            channel.pwm_path.as_deref(),
            channel.read_slot.pwm_enable,
            log_enabled!(log::Level::Debug),
        )
        .await
    } else {
        None
    };
    let fan_rpm = if channel.caps.has_rpm() {
        get_fan_rpm(
            &driver.io,
            &driver.path,
            &channel.number,
            &channel.caps,
            channel.rpm_path.as_deref(),
            channel.read_slot.rpm,
            log_enabled!(log::Level::Debug),
        )
        .await
    } else {
        None
    };
    let expected_pwm_failed = channel.caps.has_pwm() && fan_duty.is_none();
    let expected_rpm_failed = channel.caps.has_rpm() && fan_rpm.is_none();
    if expected_pwm_failed || expected_rpm_failed {
        return None;
    }
    Some(ChannelStatus {
        name: channel.name.clone(),
        rpm: fan_rpm,
        duty: fan_duty,
        ..Default::default()
    })
}

/// For the slow-device preload: with a fresh duty cache the slow pwm read is skipped, but rpm is
/// device feedback and cannot be cached. `None` if an expected rpm did not read; `Some(None)` when
/// the channel has no rpm, so the caller can build a status from the cached duty alone.
pub async fn read_one_fan_rpm_only(
    driver: &HwmonDriverInfo,
    channel: &HwmonChannelInfo,
) -> Option<Option<u32>> {
    debug_assert_eq!(channel.hwmon_type, HwmonChannelType::Fan);
    if channel.caps.has_rpm().not() {
        return Some(None);
    }
    let fan_rpm = get_fan_rpm(
        &driver.io,
        &driver.path,
        &channel.number,
        &channel.caps,
        channel.rpm_path.as_deref(),
        channel.read_slot.rpm,
        log_enabled!(log::Level::Debug),
    )
    .await?;
    Some(Some(fan_rpm))
}

/// Every fan channel in one hop, for callers that want an owned `Vec` (the reinit path).
pub async fn extract_fan_statuses(driver: &HwmonDriverInfo) -> (Vec<ChannelStatus>, bool) {
    let channels = driver
        .channels
        .iter()
        .filter(|channel| channel.hwmon_type == HwmonChannelType::Fan);
    let mut fans = Vec::with_capacity(channels.clone().count());
    let mut any_failure = false;
    let full = |_: &HwmonChannelInfo| FanRead::Full;
    read_fan_statuses(driver, channels, full, |channel, reading| {
        if let FanReading::Full { rpm, duty } = reading {
            fans.push(ChannelStatus {
                name: channel.name.clone(),
                rpm,
                duty,
                ..Default::default()
            });
        } else {
            debug_assert!(matches!(reading, FanReading::Failed));
            any_failure = true;
        }
    })
    .await;
    (fans, any_failure)
}

/// Unused: kept as the reference for a concurrent extract design that may return.
#[allow(dead_code)]
pub async fn extract_fan_statuses_concurrently(driver: &HwmonDriverInfo) -> Vec<ChannelStatus> {
    let mut fan_tasks = vec![];
    moro_local::async_scope!(|scope| {
        for channel in &driver.channels {
            if channel.hwmon_type != HwmonChannelType::Fan {
                continue;
            }
            let fan_task = scope.spawn(async {
                moro_local::async_scope!(|channel_scope| {
                    let fan_rpm_task = channel_scope.spawn(async {
                        if channel.caps.has_rpm() {
                            get_fan_rpm(
                                &driver.io,
                                &driver.path,
                                &channel.number,
                                &channel.caps,
                                channel.rpm_path.as_deref(),
                                channel.read_slot.rpm,
                                false,
                            )
                            .await
                        } else {
                            None
                        }
                    });
                    let fan_duty_task = channel_scope.spawn(async {
                        if channel.caps.has_pwm() {
                            get_pwm_duty(
                                &driver.io,
                                &driver.path,
                                &channel.number,
                                channel.pwm_path.as_deref(),
                                channel.read_slot.pwm_enable,
                                false,
                            )
                            .await
                        } else {
                            None
                        }
                    });
                    let fan_pwm_mode_task = channel_scope.spawn(async {
                        if channel.caps.has_pwm_mode() {
                            driver
                                .io
                                .read_value(&driver.path.join(format_pwm_mode!(channel.number)))
                                .await
                                .and_then(check_parsing_8)
                                .ok()
                        } else {
                            None
                        }
                    });
                    let (fan_rpm, fan_duty, fan_pwm_mode) =
                        join3(fan_rpm_task, fan_duty_task, fan_pwm_mode_task).await;
                    ChannelStatus {
                        name: channel.name.clone(),
                        rpm: fan_rpm,
                        duty: fan_duty,
                        pwm_mode: fan_pwm_mode,
                        ..Default::default()
                    }
                })
                .await
            });
            fan_tasks.push(fan_task);
        }
        join_all(fan_tasks).await
    })
    .await
}

/// One pwm read with the error intact.
///
/// `get_pwm_duty` adds the auto-mode refusal fallback and the logging on top; detection needs the
/// errno itself, to tell a transient failure from an attribute that is simply not readable.
async fn try_read_pwm_duty(io: &DeviceIo, pwm_path: &Path) -> Result<f64> {
    io.read_value(pwm_path)
        .await
        .and_then(check_parsing_8)
        .map(pwm_value_to_duty)
}

/// One rpm read with the error intact. See `try_read_pwm_duty`.
async fn try_read_fan_rpm(
    io: &DeviceIo,
    slot: Option<ReadIndex>,
    fan_input_path: &Path,
    caps: &HwmonChannelCapabilities,
) -> Result<u32> {
    io.read_one(slot, || fan_input_path.to_path_buf())
        .await
        .and_then(check_parsing_32)
        .map(|rpm| guard_fan_rpm(rpm, caps))
}

/// Whether a failed pwmX read looks like a driver refusing the read in auto mode rather than a
/// read that did not happen. `gpd_fan` returns EOPNOTSUPP and `dell_smm` ENODATA.
///
/// Subtractive, not an allowlist: there is no standard here, so an unfamiliar errno keeps the
/// fallback. Only errnos that provably mean "the read did not happen" are ruled out, or an
/// `EINTR` would be answered with a fabricated 100% duty.
fn is_kernel_refusal(err: &anyhow::Error) -> bool {
    cc_fs::is_transient(err).not()
        && err.downcast_ref::<Error>().is_some_and(|io_err| {
            io_err.raw_os_error().is_some() && io_err.kind() != ErrorKind::NotFound
        })
}

async fn get_pwm_duty(
    io: &DeviceIo,
    base_path: &Path,
    channel_number: &u8,
    pwm_path: Option<&Path>,
    enable_slot: Option<ReadIndex>,
    log_error: bool,
) -> Option<f64> {
    let pwm_path = match pwm_path {
        Some(path) => path,
        None => &base_path.join(format_pwm!(channel_number)),
    };
    let result = try_read_pwm_duty(io, pwm_path).await;
    interpret_pwm_duty(
        io,
        base_path,
        channel_number,
        || pwm_path.to_path_buf(),
        enable_slot,
        result,
        log_error,
    )
    .await
}

/// Turns one raw pwm read into a duty, including the auto-mode carve-out. Shared by the batched
/// pass and the single-channel path. `pwm_path` is built only for a log line.
///
/// The refusal fallback costs a second read, but only on a channel that already failed, so it
/// stays off the batched happy path.
async fn interpret_pwm_duty(
    io: &DeviceIo,
    base_path: &Path,
    channel_number: &u8,
    pwm_path: impl Fn() -> PathBuf,
    enable_slot: Option<ReadIndex>,
    result: Result<f64>,
    log_error: bool,
) -> Option<f64> {
    match result {
        Ok(duty) => {
            debug!("hwmon read {}: {duty}% duty", pwm_path().display());
            Some(duty)
        }
        Err(err) => {
            if is_kernel_refusal(&err) {
                if let Some(pwm_enable) =
                    current_pwm_enable(io, base_path, *channel_number, enable_slot).await
                {
                    if pwm_enable >= PWM_ENABLE_AUTO_VALUE {
                        debug!(
                            "pwmX read refused by kernel driver in auto mode \
                             (pwm_enable={pwm_enable}) at {}; returning 100% duty",
                            pwm_path().display()
                        );
                        return Some(100.0);
                    }
                }
            }
            if log_error {
                warn!(
                    "Could not read fan pwm value at {} ; {err}",
                    pwm_path().display()
                );
            }
            None
        }
    }
}

pub async fn get_fan_rpm(
    io: &DeviceIo,
    base_path: &Path,
    channel_number: &u8,
    caps: &HwmonChannelCapabilities,
    rpm_path: Option<&Path>,
    slot: Option<ReadIndex>,
    log_error: bool,
) -> Option<u32> {
    let fan_input_path = match rpm_path {
        Some(path) => path,
        None => &base_path.join(format_fan_input!(channel_number)),
    };
    let result = try_read_fan_rpm(io, slot, fan_input_path, caps).await;
    interpret_fan_rpm(|| fan_input_path.to_path_buf(), result, log_error)
}

/// Turns one raw fan-input read into an rpm. Shared by the batched pass and the single-channel
/// path so both log and discard failures identically. `fan_input_path` is built only for a log
/// line.
fn interpret_fan_rpm(
    fan_input_path: impl Fn() -> PathBuf,
    result: Result<u32>,
    log_error: bool,
) -> Option<u32> {
    result
        .inspect(|rpm| debug!("hwmon read {}: {rpm} RPM", fan_input_path().display()))
        .inspect_err(|err| {
            if log_error {
                warn!(
                    "Could not read fan rpm value at {}: {err}",
                    fan_input_path().display()
                );
            }
        })
        .ok()
}

/// `None` when the driver exposes no `pwmN_enable`, which means there is no auto mode to hand
/// control back to. Values, per the kernel hwmon sysfs interface and nct6775 docs:
///  - 0: no control, full speed
///  - 1: manual control through `pwmN`
///  - 2 and up: automatic; on nct6775, 2 is Thermal Cruise
///  - 3: Fan Speed Cruise (nct6775)
///  - 4: Smart Fan III (NCT6775F only)
///  - 5: Smart Fan IV (nct6775)
async fn current_pwm_enable(
    io: &DeviceIo,
    base_path: &Path,
    channel_number: u8,
    slot: Option<ReadIndex>,
) -> Option<u8> {
    let pwm_enable_path = base_path.join(format_pwm_enable!(channel_number));
    let current_pwm_enable = io
        .read_one(slot, || pwm_enable_path.clone())
        .await
        .and_then(check_parsing_8)
        .ok();
    if current_pwm_enable.is_none() {
        debug!(
            "No pwm_enable found for fan#{channel_number} at location:{}",
            pwm_enable_path.display()
        );
    }
    current_pwm_enable
}

#[allow(clippy::needless_pass_by_value)]
pub fn check_parsing_8(value: cc_fs::SysfsValue) -> Result<u8> {
    value.parse()
}

#[allow(clippy::needless_pass_by_value)]
pub fn check_parsing_32(value: cc_fs::SysfsValue) -> Result<u32> {
    value.parse()
}

/// A fan input at or above `u16::MAX` is not a speed. 16-bit drivers report `u16::MAX` while a
/// fan spins up, and period-counting drivers overflow far past it on a near-zero count. An input
/// whose driver label names another unit, such as a pressure, passes through.
fn guard_fan_rpm(rpm: u32, caps: &HwmonChannelCapabilities) -> u32 {
    if caps.has_non_rpm_unit() {
        return rpm;
    }
    if rpm < u32::from(u16::MAX) {
        rpm
    } else {
        0
    }
}

/// `nS/cm` and `dL/h` fit with room to spare; longer bracket text is a description, not a unit.
const LABEL_UNIT_CHARS_MAX: usize = 10;

/// The unit a label names in its trailing brackets, e.g. `ubar` in `Pressure [ubar]`.
pub fn label_unit(label: &str) -> Option<&str> {
    let inner = label.trim_end().strip_suffix(']')?;
    let unit = &inner[inner.rfind('[')? + 1..];
    let unit_char_count = unit.chars().count();
    let length_ok = (1..=LABEL_UNIT_CHARS_MAX).contains(&unit_char_count);
    let chars_ok = unit.chars().all(|c| c.is_whitespace().not() && c != ']');
    debug_assert!(unit.contains('[').not());
    (length_ok && chars_ok).then_some(unit)
}

/// Whether a driver label says its fan input is not a speed, as aquacomputer's flow and pressure
/// channels do.
fn label_names_non_rpm_unit(label: &str) -> bool {
    label_unit(label).is_some_and(|unit| unit.eq_ignore_ascii_case("rpm").not())
}

/// If a `HWMon` driver has not set the writable bit on the sysfs file, then that
/// indicates that the pwm value is read-only and not configurable.
fn determine_pwm_writable(base_path: &Path, channel_number: u8) -> bool {
    let pwm_path = base_path.join(format_pwm!(channel_number));
    let pwm_writable = cc_fs::metadata(&pwm_path)
        .inspect_err(|_| error!("PWM file metadata is not readable: {}", pwm_path.display()))
        // This check should be sufficient, as we're running as root:
        .is_ok_and(|att| att.permissions().readonly().not());
    if pwm_writable.not() {
        info!(
            "PWM fan at {} is NOT writable - \
            Fan control is not currently supported by the installed driver.",
            pwm_path.display()
        );
    }
    pwm_writable
}

fn board_firmware_modes(driver_name: &str) -> Option<(u8, Option<u8>)> {
    BOARD_FIRMWARE_MODES
        .iter()
        .find(|(name, _, _)| *name == driver_name)
        .map(|(_, mode, fallback)| (*mode, *fallback))
}

/// Only a firmware mode has a fallback, whether it was found at startup or stands in for manual.
pub fn pwm_enable_fallback(
    kernel_driver: Option<&str>,
    channel_info: &HwmonChannelInfo,
) -> Option<u8> {
    let (mode, fallback) = kernel_driver.and_then(board_firmware_modes)?;
    (channel_info.pwm_enable_default == Some(mode))
        .then_some(fallback)
        .flatten()
}

/// The value found at startup is usually the BIOS's auto mode, but not always, and not every
/// driver has one, so auto cannot be applied indiscriminately.
///
/// A board driver found in manual restores its firmware mode: manual at startup is a leftover,
/// of a killed daemon for one, and nothing drives the fan once it is restored.
fn restored_pwm_enable(
    pwm_enable_at_startup: Option<u8>,
    device_name: &str,
    driver_name: Option<&str>,
) -> Option<u8> {
    let at_startup = pwm_enable_at_startup?;
    if devices::device_always_restores_auto(device_name) {
        return Some(PWM_ENABLE_AUTO_VALUE);
    }
    if at_startup != PWM_ENABLE_MANUAL_VALUE {
        return Some(at_startup);
    }
    match driver_name.and_then(board_firmware_modes) {
        Some((mode, _)) => Some(mode),
        None => Some(at_startup),
    }
}

pub async fn get_fan_channel_label(
    base_path: &Path,
    channel_number: &u8,
    io: &DeviceIo,
) -> Option<String> {
    // On the device's thread: the label comes from the driver, which may have to ask the hardware.
    io.read_text(&base_path.join(format_fan_label!(channel_number)))
        .await
        .ok()
        .and_then(|label| {
            let fan_label = label.trim();
            if fan_label.is_empty() {
                warn!(
                    "Fan label is empty for {}/fan{channel_number}_label",
                    base_path.display()
                );
                None
            } else {
                Some(fan_label.to_string())
            }
        })
}

pub fn get_fan_channel_name(channel_number: u8) -> String {
    format!("fan{channel_number}")
}

/// A channel already in an auto mode (>1) is left there, so an applied firmware profile keeps
/// running after shutdown.
pub async fn set_pwm_enable_to_default_or_auto(
    base_path: &Path,
    channel_info: &HwmonChannelInfo,
    fallback: Option<u8>,
    io: &DeviceIo,
) -> Result<()> {
    let Some(default_value) = channel_info.pwm_enable_default else {
        // not all devices have pwm_enable available
        return Ok(());
    };
    let path_pwm_enable = base_path.join(format_pwm_enable!(channel_info.number));
    let current_pwm_enable = io
        .read_value(&path_pwm_enable)
        .await
        .and_then(check_parsing_8)?;
    if current_pwm_enable < PWM_ENABLE_AUTO_VALUE && current_pwm_enable != default_value {
        write_with_refusal_fallback(default_value, fallback, async |value| {
            write_pwm_enable(&path_pwm_enable, value, io).await
        })
        .await?;
    }
    debug!(
        "Reset Hwmon value at {}/pwm{}_enable to default/auto value",
        base_path.display(),
        channel_info.number
    );
    Ok(())
}

/// `nct6775` refuses a mode with `EINVAL` alone. Its other errnos come from the register write,
/// after it has stored the mode, and a write that got no answer can still land: a fallback
/// behind either would override a mode the driver never refused.
async fn write_with_refusal_fallback(
    default_value: u8,
    fallback: Option<u8>,
    mut write: impl AsyncFnMut(u8) -> Result<()>,
) -> Result<()> {
    let Err(refused) = write(default_value).await else {
        return Ok(());
    };
    let Some(fallback) = fallback else {
        return Err(refused);
    };
    if cc_fs::raw_errno(&refused) != Some(nix::libc::EINVAL) {
        return Err(refused);
    }
    write(fallback).await.map_err(|err| {
        let message = format!("{err}; tried after: {refused}");
        err.context(message)
    })
}

/// Always writes, unlike `set_pwm_enable_if_not_already`: firmware curves need the enable
/// rewritten to take effect, and on manual control it reclaims the channel from other software
/// that changed it.
pub async fn set_pwm_enable(
    pwm_enable_value: u8,
    base_path: &Path,
    channel_info: &HwmonChannelInfo,
    io: &DeviceIo,
) -> Result<()> {
    if channel_info.pwm_enable_default.is_none() {
        // not all devices have pwm_enable available
        return Ok(());
    }
    // 5 is nct6775's top mode (Smart Fan IV).
    if pwm_enable_value > 5 {
        return Err(anyhow!(
            "pwm_enable value must be between 0 and 5 (inclusive)"
        ));
    }
    let path_pwm_enable = base_path.join(format_pwm_enable!(channel_info.number));
    write_pwm_enable(&path_pwm_enable, pwm_enable_value, io).await
}

pub async fn set_pwm_enable_if_not_already(
    pwm_enable_value: u8,
    base_path: &Path,
    channel_info: &HwmonChannelInfo,
    io: &DeviceIo,
) -> Result<()> {
    if channel_info.pwm_enable_default.is_none() {
        // not all devices have pwm_enable available
        return Ok(());
    }
    let path_pwm_enable = base_path.join(format_pwm_enable!(channel_info.number));
    let current_pwm_enable = io
        .read_value(&path_pwm_enable)
        .await
        .and_then(check_parsing_8)?;
    if current_pwm_enable == pwm_enable_value {
        Ok(())
    } else {
        write_pwm_enable(&path_pwm_enable, pwm_enable_value, io).await
    }
}

async fn write_pwm_enable(
    path_pwm_enable: &Path,
    pwm_enable_value: u8,
    io: &DeviceIo,
) -> Result<()> {
    let write = async || {
        io.write_value(path_pwm_enable, pwm_enable_value.to_string().into_bytes())
            .await
    };
    let budget = &mut WriteRetryBudget::full();
    write_with_retries(io, budget, || path_pwm_enable.to_path_buf(), write)
        .await
        .inspect(|()| {
            debug!(
                "Applied pwm_enable for {} of {pwm_enable_value}",
                path_pwm_enable.display()
            );
        })
        .map_err(|err| {
            let message = format!(
                "Unable to set pwm_enable for {} to {pwm_enable_value}. \
                    Most likely because of a limitation set by the driver or a BIOS setting; \
                    Error: {err}",
                path_pwm_enable.display()
            );
            // The errno stays in the chain: the restore falls back only on a driver's refusal.
            err.context(message)
        })
}

pub async fn set_pwm_duty(
    base_path: &Path,
    channel_info: &HwmonChannelInfo,
    speed_duty: u8,
    io: &DeviceIo,
) -> Result<()> {
    let pwm_value = duty_to_pwm_value(speed_duty);
    let pwm_path = || {
        channel_info
            .pwm_path
            .clone()
            .unwrap_or_else(|| base_path.join(format_pwm!(channel_info.number)))
    };
    let write = async || {
        io.write_one(channel_info.read_slot.pwm, pwm_value, pwm_path)
            .await
    };
    write_with_retries(io, &mut WriteRetryBudget::full(), pwm_path, write)
        .await
        .map_err(|err| {
            anyhow!(
                "Unable to set PWM value {pwm_value} for {} Reason: {err}",
                pwm_path().display()
            )
        })
}

/// The backoff waits left to a group of writes. The points of a firmware curve share one: 40 or more
/// writes under one device permit, which the shutdown reset waits for, must not each add their own.
pub struct WriteRetryBudget {
    remaining: Duration,
}

impl WriteRetryBudget {
    #[must_use]
    pub fn full() -> Self {
        Self {
            remaining: WRITE_RETRY_BUDGET,
        }
    }

    /// False, and nothing is spent, if `backoff` no longer fits.
    fn spend(&mut self, backoff: Duration) -> bool {
        let Some(remaining) = self.remaining.checked_sub(backoff) else {
            return false;
        };
        self.remaining = remaining;
        true
    }
}

/// Retried here and not by the callers, so the device permit they hold spans every try. The sleep
/// hand-back takes no permit, so it cancels the waiting retries: one landing later would undo it.
/// `path` is built only if the line is logged.
pub async fn write_with_retries(
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
    path: impl FnOnce() -> PathBuf,
    mut write: impl AsyncFnMut() -> Result<()>,
) -> Result<()> {
    let retry_epoch = io.write_retry_epoch();
    let Err(mut refused) = write().await else {
        return Ok(());
    };
    let mut tries = 1;
    for backoff in WRITE_RETRY_BACKOFFS {
        if cc_fs::is_retryable_write(&refused).not() {
            break;
        }
        if budget.spend(backoff).not() {
            break;
        }
        rt::sleep(backoff).await;
        if io.write_retry_epoch() != retry_epoch {
            break;
        }
        tries += 1;
        match write().await {
            Ok(()) => {
                log_retried_write(io, path, tries, &refused);
                return Ok(());
            }
            Err(err) => refused = err,
        }
    }
    if tries == 1 {
        return Err(refused);
    }
    let message = format!("{refused} after {tries} tries");
    // The errno stays in the chain, as in `write_pwm_enable`.
    Err(refused.context(message))
}

fn log_retried_write(
    io: &DeviceIo,
    path: impl FnOnce() -> PathBuf,
    tries: usize,
    refused: &anyhow::Error,
) {
    let level = if io.note_write_conflict() {
        Level::Info
    } else {
        Level::Debug
    };
    log!(
        level,
        "Writing {} worked on try {tries}, after: {refused}. Another driver, the BIOS/ACPI or \
         another tool is probably using the same chip.",
        path().display()
    );
}

pub fn pwm_value_to_duty(pwm_value: u8) -> f64 {
    ((f64::from(pwm_value) / 0.255).round() / 10.0).round()
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn duty_to_pwm_value(speed_duty: u8) -> u8 {
    let clamped_duty = f64::from(speed_duty.clamp(0, 100));
    // round only takes the first decimal digit into consideration, so we adjust to have it take the first two digits into consideration.
    ((clamped_duty * 25.5).round() / 10.0).round() as u8
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;
    use crate::diagnostics::support::ChannelVerdict;
    use crate::repositories::hwmon::drivetemp;
    use serial_test::serial;
    use std::path::{Path, PathBuf};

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
    #[cfg(feature = "gated-tests")]
    fn find_fan_dir_not_exist() {
        cc_fs::test_runtime(async {
            let test_base_path = Path::new("/tmp/does_not_exist").to_path_buf();
            let device_name = "Test Driver".to_string();

            let fans_result =
                init_fans(&test_base_path, &device_name, None, &DeviceIo::default()).await;

            assert!(fans_result.is_err());
            assert!(fans_result
                .map_err(|err| err.to_string().contains("No such file or directory"))
                .unwrap_err());
        });
    }

    #[test]
    #[serial]
    fn find_fan() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1"), b"127".to_vec())
                .await
                .unwrap();
            cc_fs::write(test_base_path.join("fan1_input"), b"3000".to_vec())
                .await
                .unwrap();
            let device_name = "Test Driver".to_string();

            let fans_result =
                init_fans(test_base_path, &device_name, None, &DeviceIo::default()).await;

            assert!(fans_result.is_ok());
            let fans = fans_result.unwrap();
            assert_eq!(fans.len(), 1);
            assert_eq!(fans[0].hwmon_type, HwmonChannelType::Fan);
            assert_eq!(fans[0].name, "fan1");
            assert!(fans[0].caps.has_pwm_mode().not());
            assert_eq!(fans[0].pwm_enable_default, None);
            assert_eq!(fans[0].number, 1);
            assert!(fans[0].caps.is_fan_controllable());
        });
    }

    #[test]
    #[serial]
    fn find_fan_pwm_only() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1"), b"127".to_vec())
                .await
                .unwrap();
            let device_name = "Test Driver".to_string();

            let fans_result =
                init_fans(test_base_path, &device_name, None, &DeviceIo::default()).await;

            assert!(fans_result.is_ok());
            let fans = fans_result.unwrap();
            assert_eq!(fans.len(), 1);
            assert_eq!(fans[0].hwmon_type, HwmonChannelType::Fan);
            assert_eq!(fans[0].name, "fan1");
            assert!(fans[0].caps.has_pwm_mode().not());
            assert_eq!(fans[0].pwm_enable_default, None);
            assert_eq!(fans[0].number, 1);
            assert!(fans[0].caps.is_fan_controllable());
        });
    }

    /// Detection is quiet, so the start-up warning has to find by itself the speeds detection
    /// could not read.
    #[test]
    #[serial]
    fn only_a_speed_detection_could_not_read_is_unread() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let dir = &ctx.test_base_path;
            for (name, value) in [
                ("fan1_input", "1200"),
                ("fan2_input", "not a number"),
                ("pwm3", "128"),
                ("fan3_input", "not a number"),
                ("fan10_input", ""),
                ("fan4_label", "no speed file"),
                ("temp1_input", "not a number"),
            ] {
                cc_fs::write(dir.join(name), value.as_bytes().to_vec())
                    .await
                    .unwrap();
            }

            let fans = init_fans(dir, "Test Driver", None, &DeviceIo::default())
                .await
                .unwrap();
            let unread = unread_fan_inputs(dir, &fans);
            let unread_with_no_fans = unread_fan_inputs(dir, &[]);

            let detected: Vec<(u8, bool)> = fans
                .iter()
                .map(|fan| (fan.number, fan.caps.has_rpm()))
                .collect();
            assert_eq!(detected, [(1, true), (3, false)]);
            assert_eq!(unread, [2, 3, 10]);
            assert_eq!(unread_with_no_fans, [1, 2, 3, 10]);
        });
    }

    /// A device that is gone has nothing to warn about, and must not fail the start-up that
    /// asks.
    #[test]
    #[serial]
    fn a_missing_device_has_no_unread_speeds() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let missing = ctx.test_base_path.join("missing");

            let unread = unread_fan_inputs(&missing, &[]);
            log_unreadable_fan_speeds(&missing, &[], &DeviceIo::default()).await;

            assert!(unread.is_empty());
        });
    }

    #[test]
    #[serial]
    fn find_fan_rpm_only() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("fan1_input"), b"3000".to_vec())
                .await
                .unwrap();
            let device_name = "Test Driver".to_string();

            let fans_result =
                init_fans(test_base_path, &device_name, None, &DeviceIo::default()).await;

            assert!(fans_result.is_ok());
            let fans = fans_result.unwrap();
            assert_eq!(fans.len(), 1);
            assert_eq!(fans[0].hwmon_type, HwmonChannelType::Fan);
            assert_eq!(fans[0].name, "fan1");
            assert!(fans[0].caps.has_pwm_mode().not());
            assert_eq!(fans[0].pwm_enable_default, None);
            assert_eq!(fans[0].number, 1);
            assert!(fans[0].caps.is_fan_controllable().not());
        });
    }

    #[test]
    #[serial]
    fn test_set_pwm_enable_to_default() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_enable"), b"1".to_vec())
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
                pwm_path: None,
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };

            let result = set_pwm_enable_to_default_or_auto(
                test_base_path,
                &channel_info,
                None,
                &DeviceIo::default(),
            )
            .await;

            let current_pwm_enable = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(current_pwm_enable, "2");
        });
    }

    #[test]
    #[serial]
    fn test_set_pwm_enable_to_default_doesnt_exist() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            let channel_info = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                pwm_enable_default: None,
                name: String::new(),
                label: None,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                auto_curve: AutoCurveInfo::None,
                pwm_path: None,
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };

            let result = set_pwm_enable_to_default_or_auto(
                test_base_path,
                &channel_info,
                None,
                &DeviceIo::default(),
            )
            .await;

            let pwm_enable_doesnt_exist = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .is_err();
            assert!(result.is_ok());
            assert!(pwm_enable_doesnt_exist);
        });
    }

    #[test]
    #[serial]
    fn test_set_pwm_enable_to_default_auto() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_enable"), b"2".to_vec())
                .await
                .unwrap();
            let channel_info = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                pwm_enable_default: Some(1),
                name: String::new(),
                label: None,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                auto_curve: AutoCurveInfo::None,
                pwm_path: None,
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };

            let result = set_pwm_enable_to_default_or_auto(
                test_base_path,
                &channel_info,
                None,
                &DeviceIo::default(),
            )
            .await;

            let current_pwm_enable = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(current_pwm_enable, "2");
        });
    }

    #[test]
    #[serial]
    fn test_set_pwm_enable() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_enable"), b"2".to_vec())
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
                pwm_path: None,
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };

            let result = set_pwm_enable(
                PWM_ENABLE_MANUAL_VALUE,
                test_base_path,
                &channel_info,
                &DeviceIo::default(),
            )
            .await;

            let current_pwm_enable = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(current_pwm_enable, "1");
        });
    }

    #[test]
    #[serial]
    fn test_set_pwm_enable_doesnt_exist() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            let channel_info = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                pwm_enable_default: None,
                name: String::new(),
                label: None,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                auto_curve: AutoCurveInfo::None,
                pwm_path: None,
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };

            let result = set_pwm_enable(
                PWM_ENABLE_MANUAL_VALUE,
                test_base_path,
                &channel_info,
                &DeviceIo::default(),
            )
            .await;

            let pwm_enable_doesnt_exist = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .is_err();
            assert!(result.is_ok());
            assert!(pwm_enable_doesnt_exist);
        });
    }

    #[test]
    #[serial]
    fn test_set_pwm_enable_if_not_already_set() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_enable"), b"0".to_vec())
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
                pwm_path: None,
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };

            let result = set_pwm_enable_if_not_already(
                PWM_ENABLE_MANUAL_VALUE,
                test_base_path,
                &channel_info,
                &DeviceIo::default(),
            )
            .await;

            let current_pwm_enable = cc_fs::read_sysfs(&test_base_path.join("pwm1_enable"))
                .await
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(current_pwm_enable, "1");
        });
    }

    #[test]
    #[serial]
    fn test_set_pwm_duty() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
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
                pwm_path: None,
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };

            let result =
                set_pwm_duty(test_base_path, &channel_info, 50, &DeviceIo::default()).await;

            let current_duty = cc_fs::read_sysfs_value(&test_base_path.join("pwm1"))
                .await
                .and_then(check_parsing_8)
                .map(pwm_value_to_duty)
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(format!("{current_duty:.1}"), "50.0");
        });
    }

    #[test]
    #[serial]
    fn test_set_pwm_duty_using_path() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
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

            let result =
                set_pwm_duty(test_base_path, &channel_info, 50, &DeviceIo::default()).await;

            let current_duty = cc_fs::read_sysfs_value(&test_base_path.join("pwm1"))
                .await
                .and_then(check_parsing_8)
                .map(pwm_value_to_duty)
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(format!("{current_duty:.1}"), "50.0");
        });
    }

    #[test]
    #[serial]
    fn test_set_pwm_duty_no_pwm_enable() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1"), b"255".to_vec())
                .await
                .unwrap();
            let channel_info = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                pwm_enable_default: None,
                name: String::new(),
                label: None,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                auto_curve: AutoCurveInfo::None,
                pwm_path: None,
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };

            let result =
                set_pwm_duty(test_base_path, &channel_info, 50, &DeviceIo::default()).await;

            let current_duty = cc_fs::read_sysfs_value(&test_base_path.join("pwm1"))
                .await
                .and_then(check_parsing_8)
                .map(pwm_value_to_duty)
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(current_duty.to_string(), "50");
        });
    }

    #[test]
    #[serial]
    fn get_pwm_duty_returns_duty_when_file_valid() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("pwm1"), b"255".to_vec())
                .await
                .unwrap();

            let result = get_pwm_duty(
                &DeviceIo::default(),
                &ctx.test_base_path,
                &1,
                None,
                None,
                true,
            )
            .await;

            assert_eq!(result, Some(100.0));
        });
    }

    #[test]
    #[serial]
    fn get_pwm_duty_returns_none_when_file_missing() {
        cc_fs::test_runtime(async {
            let ctx = setup();

            let result = get_pwm_duty(
                &DeviceIo::default(),
                &ctx.test_base_path,
                &1,
                None,
                None,
                false,
            )
            .await;

            assert_eq!(result, None);
        });
    }

    #[test]
    #[serial]
    fn get_pwm_duty_returns_none_when_file_has_invalid_content() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("pwm1"), b"not_a_number".to_vec())
                .await
                .unwrap();

            let result = get_pwm_duty(
                &DeviceIo::default(),
                &ctx.test_base_path,
                &1,
                None,
                None,
                false,
            )
            .await;

            assert_eq!(result, None);
        });
    }

    /// An `EINTR` from an interrupted sysfs read on a driver with `pwmN_enable >= 2` must not
    /// report a full-speed fan that was never read. A real EINTR cannot be produced from a regular
    /// file, so the predicate is exercised directly.
    #[test]
    fn transient_errnos_are_not_kernel_refusals() {
        for errno in [
            nix::libc::EINTR,
            nix::libc::ETIMEDOUT,
            nix::libc::EAGAIN,
            nix::libc::EBUSY,
        ] {
            let err: anyhow::Error = Error::from_raw_os_error(errno).into();
            assert!(
                is_kernel_refusal(&err).not(),
                "errno {errno} must not fabricate a duty"
            );
        }
    }

    /// Drivers agree on no standard here, so an errno we have never seen keeps the fallback the
    /// gpd_fan and dell_smm channels depend on. ENOENT stays excluded: a missing pwm file means no
    /// channel, not a refusal.
    #[test]
    fn refusal_errnos_still_reach_the_auto_mode_fallback() {
        for errno in [
            nix::libc::EOPNOTSUPP,
            nix::libc::ENODATA,
            nix::libc::EACCES,
            nix::libc::EIO,
        ] {
            let err: anyhow::Error = Error::from_raw_os_error(errno).into();
            assert!(is_kernel_refusal(&err), "errno {errno} lost the fallback");
        }
        let missing: anyhow::Error = Error::from_raw_os_error(nix::libc::ENOENT).into();
        assert!(is_kernel_refusal(&missing).not());
        let parse_err: anyhow::Error = anyhow::anyhow!("invalid digit found in string");
        assert!(is_kernel_refusal(&parse_err).not());
    }

    #[test]
    #[serial]
    fn get_pwm_duty_pwm_readable_in_auto_mode() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(ctx.test_base_path.join("pwm1_enable"), b"2".to_vec())
                .await
                .unwrap();

            let result = get_pwm_duty(
                &DeviceIo::default(),
                &ctx.test_base_path,
                &1,
                None,
                None,
                false,
            )
            .await;

            assert_eq!(result, Some(pwm_value_to_duty(128)));
        });
    }

    #[test]
    #[serial]
    fn get_pwm_duty_none_when_file_missing_with_auto_mode() {
        // A missing pwm file means the channel doesn't exist, not a driver refusal.
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("pwm1_enable"), b"2".to_vec())
                .await
                .unwrap();

            let result = get_pwm_duty(
                &DeviceIo::default(),
                &ctx.test_base_path,
                &1,
                None,
                None,
                false,
            )
            .await;

            assert_eq!(result, None);
        });
    }

    #[test]
    #[serial]
    fn get_pwm_duty_none_when_parse_error_and_auto_mode() {
        // A garbled file is not a kernel driver refusal.
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("pwm1"), b"bad".to_vec())
                .await
                .unwrap();
            cc_fs::write(ctx.test_base_path.join("pwm1_enable"), b"2".to_vec())
                .await
                .unwrap();

            let result = get_pwm_duty(
                &DeviceIo::default(),
                &ctx.test_base_path,
                &1,
                None,
                None,
                false,
            )
            .await;

            assert_eq!(result, None);
        });
    }

    #[test]
    #[serial]
    fn get_pwm_duty_none_when_parse_error_and_manual_mode() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("pwm1"), b"bad".to_vec())
                .await
                .unwrap();
            cc_fs::write(ctx.test_base_path.join("pwm1_enable"), b"1".to_vec())
                .await
                .unwrap();

            let result = get_pwm_duty(
                &DeviceIo::default(),
                &ctx.test_base_path,
                &1,
                None,
                None,
                false,
            )
            .await;

            assert_eq!(result, None);
        });
    }

    async fn make_driver(base_path: &Path, channels: Vec<HwmonChannelInfo>) -> HwmonDriverInfo {
        HwmonDriverInfo {
            name: "test_driver".to_string(),
            path: base_path.to_path_buf(),
            model: None,
            u_id: String::new(),
            channels,
            drivetemp: drivetemp::DrivetempState::default(),
            apple_fans: None,
            io: DeviceIo::default(),
            ..Default::default()
        }
        .with_read_registry()
        .await
    }

    fn fan_channel(number: u8, caps: HwmonChannelCapabilities) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number,
            pwm_enable_default: None,
            name: format!("fan{number}"),
            label: None,
            caps,
            auto_curve: AutoCurveInfo::None,
            pwm_path: None,
            rpm_path: None,
            temp_path: None,
            read_slot: ChannelReadSlots::default(),
        }
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_no_failure_when_all_reads_succeed() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;

            assert!(any_failure.not());
            assert_eq!(statuses.len(), 1);
            assert!(statuses[0].duty.is_some());
            assert!(statuses[0].rpm.is_some());
        });
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_failure_when_pwm_missing() {
        // Omitted so the upstream failsafe overlay can substitute safe values.
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;

            assert!(any_failure);
            assert!(statuses.is_empty());
        });
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_failure_when_rpm_missing() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;

            assert!(any_failure);
            assert!(statuses.is_empty());
        });
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_failure_when_both_pwm_and_rpm_missing() {
        // An all-`None` entry would block the failsafe overlay from substituting the configured
        // failsafe values.
        cc_fs::test_runtime(async {
            let ctx = setup();
            let caps = HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;

            assert!(any_failure);
            assert!(statuses.is_empty());
        });
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_no_failure_for_rpm_only_channel_without_pwm_cap() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"900".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::RPM;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;

            assert!(any_failure.not());
            assert_eq!(statuses.len(), 1);
            assert!(statuses[0].duty.is_none());
            assert!(statuses[0].rpm.is_some());
        });
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_preserves_channel_order() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            for number in 1u8..=3 {
                cc_fs::write(
                    ctx.test_base_path.join(format!("pwm{number}")),
                    b"128".to_vec(),
                )
                .await
                .unwrap();
                cc_fs::write(
                    ctx.test_base_path.join(format!("fan{number}_input")),
                    b"1200".to_vec(),
                )
                .await
                .unwrap();
            }
            let caps = HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM;
            let driver = make_driver(
                &ctx.test_base_path,
                vec![
                    fan_channel(1, caps.clone()),
                    fan_channel(2, caps.clone()),
                    fan_channel(3, caps),
                ],
            )
            .await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;
            let received: Vec<String> = statuses.into_iter().map(|s| s.name).collect();

            assert!(any_failure.not());
            assert_eq!(received, vec!["fan1", "fan2", "fan3"]);
        });
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_skips_failed_channels() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            cc_fs::write(ctx.test_base_path.join("fan2_input"), b"900".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM;
            let driver = make_driver(
                &ctx.test_base_path,
                vec![fan_channel(1, caps.clone()), fan_channel(2, caps)],
            )
            .await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;
            let received: Vec<String> = statuses.into_iter().map(|s| s.name).collect();

            assert!(any_failure);
            assert_eq!(received, vec!["fan1"]);
        });
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_empty_when_no_channels() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let driver = make_driver(&ctx.test_base_path, vec![]).await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;

            assert!(statuses.is_empty());
            assert!(any_failure.not());
        });
    }

    #[test]
    fn guard_fan_rpm_zeroes_values_at_or_above_u16_max() {
        let caps = HwmonChannelCapabilities::RPM;
        assert_eq!(guard_fan_rpm(0, &caps), 0);
        assert_eq!(guard_fan_rpm(1200, &caps), 1200);
        assert_eq!(guard_fan_rpm(65_534, &caps), 65_534);
        assert_eq!(guard_fan_rpm(65_535, &caps), 0);
        assert_eq!(guard_fan_rpm(1_350_000, &caps), 0);
    }

    #[test]
    fn guard_fan_rpm_passes_labelled_non_rpm_units() {
        // Leakshield-sized pressures.
        let caps = HwmonChannelCapabilities::RPM | HwmonChannelCapabilities::NON_RPM_UNIT;
        assert_eq!(guard_fan_rpm(438_300, &caps), 438_300);
        assert_eq!(guard_fan_rpm(3_276_700, &caps), 3_276_700);
        assert_eq!(guard_fan_rpm(65_535, &caps), 65_535);
        assert_eq!(guard_fan_rpm(0, &caps), 0);
    }

    #[test]
    fn label_unit_reads_short_trailing_brackets() {
        assert_eq!(label_unit("Pressure [ubar]"), Some("ubar"));
        assert_eq!(label_unit("Flow speed [dL/h]"), Some("dL/h"));
        assert_eq!(label_unit("Conductivity [nS/cm] "), Some("nS/cm"));
        assert_eq!(label_unit("Fan [RPM]"), Some("RPM"));
        assert_eq!(label_unit("CPU Fan"), None);
        assert_eq!(label_unit("Fan [Rear Exhaust]"), None);
        assert_eq!(label_unit("Fan [toolongunit1]"), None);
        assert_eq!(label_unit("Fan []"), None);
        assert_eq!(label_unit("Fan ]"), None);
        assert_eq!(label_unit("Fan [x]]"), None);

        assert!(label_names_non_rpm_unit("Pressure [ubar]"));
        assert!(label_names_non_rpm_unit("Water quality [%]"));
        assert!(label_names_non_rpm_unit("Fan [RPM]").not());
        assert!(label_names_non_rpm_unit("Fan [rpm]").not());
        assert!(label_names_non_rpm_unit("Pump speed").not());
    }

    #[test]
    #[serial]
    fn find_fan_flags_non_rpm_unit_from_driver_label() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("fan1_input"), b"438300".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_label"), b"Pressure [ubar]\n".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan2_input"), b"1200".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan2_label"), b"Pump speed\n".to_vec())
                .await
                .unwrap();

            let fans = init_fans(base, "leakshield", None, &DeviceIo::default()).await;

            let fans = fans.unwrap();
            assert_eq!(fans.len(), 2);
            assert!(fans[0].caps.has_rpm());
            assert!(fans[0].caps.has_non_rpm_unit());
            assert!(fans[1].caps.has_rpm());
            assert!(fans[1].caps.has_non_rpm_unit().not());
        });
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_passes_labelled_non_rpm_values() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"438300".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::RPM | HwmonChannelCapabilities::NON_RPM_UNIT;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;

            assert!(any_failure.not());
            assert_eq!(statuses.len(), 1);
            assert_eq!(statuses[0].rpm, Some(438_300));
        });
    }

    #[test]
    #[serial]
    fn read_one_fan_status_passes_labelled_non_rpm_values() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"438300".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::RPM | HwmonChannelCapabilities::NON_RPM_UNIT;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let status = read_one_fan_status(&driver, &driver.channels[0]).await;

            assert_eq!(status.and_then(|status| status.rpm), Some(438_300));
        });
    }

    #[test]
    #[serial]
    fn extract_fan_statuses_zeroes_rpm_at_or_above_u16_max() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"1350000".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::RPM;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let (statuses, any_failure) = extract_fan_statuses(&driver).await;

            assert!(any_failure.not());
            assert_eq!(statuses.len(), 1);
            assert_eq!(statuses[0].rpm, Some(0));
        });
    }

    #[test]
    #[serial]
    fn read_one_fan_status_zeroes_rpm_at_or_above_u16_max() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"65535".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::RPM;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let status = read_one_fan_status(&driver, &driver.channels[0]).await;

            assert_eq!(status.and_then(|status| status.rpm), Some(0));
        });
    }

    #[test]
    #[serial]
    fn read_one_fan_rpm_only_passes_labelled_non_rpm_values() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"438300".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::RPM | HwmonChannelCapabilities::NON_RPM_UNIT;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let rpm = read_one_fan_rpm_only(&driver, &driver.channels[0]).await;

            assert_eq!(rpm, Some(Some(438_300)));
        });
    }

    #[test]
    #[serial]
    fn read_one_fan_rpm_only_zeroes_rpm_at_or_above_u16_max() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            cc_fs::write(ctx.test_base_path.join("fan1_input"), b"65535".to_vec())
                .await
                .unwrap();
            let caps = HwmonChannelCapabilities::RPM;
            let driver = make_driver(&ctx.test_base_path, vec![fan_channel(1, caps)]).await;

            let rpm = read_one_fan_rpm_only(&driver, &driver.channels[0]).await;

            assert_eq!(rpm, Some(Some(0)));
        });
    }

    /// An Apple SMC fan is driven through `fanN_output` and never has a `pwmN`. In a debug build
    /// this also exercises the assertion that a writable pwm implies a pwm.
    #[test]
    fn apple_smc_fan_without_pwm_is_controllable() {
        let channel = HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: 1,
            name: "fan1".to_string(),
            caps: HwmonChannelCapabilities::APPLE_SMC
                | HwmonChannelCapabilities::FAN_WRITABLE
                | HwmonChannelCapabilities::RPM,
            ..Default::default()
        };

        let diagnosis = diagnose_fan_channel("macsmc_hwmon", &channel, false);

        assert_eq!(diagnosis.verdict, ChannelVerdict::Controllable);
        // No pwm file means no pwm facts to report, not four false ones.
        assert!(diagnosis.evidence.is_none());
    }

    /// `pwmN` is a file the Apple drivers never have, so a missing one is not the cause.
    #[test]
    fn an_uncontrollable_apple_fan_is_not_judged_by_pwm() {
        let read_only = HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: 1,
            name: "fan1".to_string(),
            caps: HwmonChannelCapabilities::RPM | HwmonChannelCapabilities::APPLE_SMC_READ_ONLY,
            ..Default::default()
        };
        let speed_only = HwmonChannelInfo {
            caps: HwmonChannelCapabilities::RPM,
            ..read_only.clone()
        };

        let read_only_diagnosis = diagnose_fan_channel("macsmc_hwmon", &read_only, false);
        let speed_only_diagnosis = diagnose_fan_channel("applesmc", &speed_only, false);

        assert_eq!(read_only_diagnosis.verdict, ChannelVerdict::PwmReadOnly);
        assert!(read_only_diagnosis.evidence.is_none());
        assert_eq!(
            speed_only_diagnosis.verdict,
            ChannelVerdict::NotSupportedByDriver
        );
        assert!(speed_only_diagnosis.evidence.is_none());
    }

    /// The Apple branch must not swallow a genuinely uncontrollable channel.
    #[test]
    fn rpm_only_fan_is_still_condemned() {
        let channel = HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: 9,
            name: "fan9".to_string(),
            caps: HwmonChannelCapabilities::RPM,
            ..Default::default()
        };

        let diagnosis = diagnose_fan_channel("aquacomputer_d5next", &channel, false);

        assert_eq!(diagnosis.verdict, ChannelVerdict::NoPwm);
        assert!(diagnosis.evidence.is_some());
    }

    /// Every tick reads every fan and the path is a heap allocation.
    #[test]
    #[serial]
    fn a_fan_read_builds_its_path_only_to_log() {
        let level = crate::logger::MaxLevelGuard::set(log::LevelFilter::Warn);
        let built = std::cell::Cell::new(0);
        let path = || {
            built.set(built.get() + 1);
            PathBuf::from("/sys/class/hwmon/hwmon1/fan1_input")
        };

        let failed = interpret_fan_rpm(path, Err(anyhow!("no such device")), false);
        let read = interpret_fan_rpm(path, Ok(1200), false);
        let built_unlogged = built.get();
        let logged = interpret_fan_rpm(path, Err(anyhow!("no such device")), true);
        drop(level);

        assert_eq!(failed, None);
        assert_eq!(read, Some(1200));
        assert_eq!(built_unlogged, 0);
        assert_eq!(logged, None);
        assert_eq!(built.get(), 1);
    }

    /// An rpm-only channel adds one slot to the batch, not two. A shifted reply would report a
    /// neighbour's speed under this channel's name.
    #[test]
    #[serial]
    fn mixed_fan_decisions_keep_each_channel_its_own_values() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            for (number, pwm, rpm) in [(1, "255", "1100"), (2, "128", "2200"), (3, "51", "3300")] {
                let pwm_path = ctx.test_base_path.join(format!("pwm{number}"));
                cc_fs::write(pwm_path, pwm.as_bytes().to_vec())
                    .await
                    .unwrap();
                let rpm_path = ctx.test_base_path.join(format!("fan{number}_input"));
                cc_fs::write(rpm_path, rpm.as_bytes().to_vec())
                    .await
                    .unwrap();
            }
            let caps = HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM;
            let driver = make_driver(
                &ctx.test_base_path,
                vec![
                    fan_channel(1, caps.clone()),
                    fan_channel(2, caps.clone()),
                    fan_channel(3, caps),
                ],
            )
            .await;
            let want = |channel: &HwmonChannelInfo| {
                if channel.number == 2 {
                    FanRead::RpmOnly(50)
                } else {
                    FanRead::Full
                }
            };
            let mut readings = Vec::new();

            read_fan_statuses(&driver, driver.channels.iter(), want, |channel, reading| {
                readings.push((channel.number, reading));
            })
            .await;

            assert_eq!(readings.len(), 3);
            assert!(
                matches!(
                    readings[0].1,
                    FanReading::Full {
                        rpm: Some(1100),
                        duty: Some(100.0)
                    }
                ),
                "fan1 must read in full, got {:?}",
                readings[0].1
            );
            assert!(
                matches!(
                    readings[1].1,
                    FanReading::Rpm {
                        rpm: Some(2200),
                        duty: 50
                    }
                ),
                "fan2 must read its rpm only, got {:?}",
                readings[1].1
            );
            assert!(
                matches!(
                    readings[2].1,
                    FanReading::Full {
                        rpm: Some(3300),
                        duty: Some(20.0)
                    }
                ),
                "fan3 must read in full, got {:?}",
                readings[2].1
            );
        });
    }

    async fn write_with_fallback_recorded(
        answer: impl Fn(u8) -> Result<()>,
    ) -> (Result<()>, Vec<u8>) {
        let mut written = Vec::new();
        let result = write_with_refusal_fallback(
            PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE,
            Some(PWM_ENABLE_AUTO_VALUE),
            async |value| {
                written.push(value);
                answer(value)
            },
        )
        .await;
        (result, written)
    }

    fn refusal(value: u8) -> anyhow::Error {
        anyhow::Error::new(Error::from_raw_os_error(nix::libc::EINVAL))
            .context(format!("refused {value}"))
    }

    #[test]
    fn a_refused_firmware_mode_is_followed_by_the_fallback() {
        cc_fs::test_runtime(async {
            let (result, written) = write_with_fallback_recorded(|value| {
                if value == PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE {
                    return Err(refusal(value));
                }
                Ok(())
            })
            .await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(
                written,
                [PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE, PWM_ENABLE_AUTO_VALUE]
            );
        });
    }

    #[test]
    fn an_accepted_firmware_mode_is_the_only_write() {
        cc_fs::test_runtime(async {
            let (result, written) = write_with_fallback_recorded(|_| Ok(())).await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(written, [PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE]);
        });
    }

    #[test]
    fn a_write_that_was_not_refused_is_not_followed_by_the_fallback() {
        cc_fs::test_runtime(async {
            let failures: [fn() -> anyhow::Error; 5] = [
                || Error::new(ErrorKind::TimedOut, "no answer").into(),
                || Error::from_raw_os_error(nix::libc::ENOENT).into(),
                || Error::from_raw_os_error(nix::libc::EBUSY).into(),
                || Error::from_raw_os_error(nix::libc::EIO).into(),
                || Error::from_raw_os_error(nix::libc::ENXIO).into(),
            ];
            for failure in failures {
                let (result, written) = write_with_fallback_recorded(|_| Err(failure())).await;

                assert!(result.is_err());
                assert_eq!(written, [PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE]);
            }
        });
    }

    #[test]
    fn a_refused_fallback_reports_both_refusals() {
        cc_fs::test_runtime(async {
            let (result, written) = write_with_fallback_recorded(|value| Err(refusal(value))).await;

            let message = result.unwrap_err().to_string();
            assert_eq!(
                written,
                [PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE, PWM_ENABLE_AUTO_VALUE]
            );
            assert!(message.contains("refused 5"), "{message}");
            assert!(message.contains("refused 2"), "{message}");
        });
    }

    #[test]
    fn a_refusal_without_a_fallback_is_returned() {
        cc_fs::test_runtime(async {
            let mut written = Vec::new();
            let result = write_with_refusal_fallback(PWM_ENABLE_AUTO_VALUE, None, async |value| {
                written.push(value);
                Err(refusal(value))
            })
            .await;

            assert!(result.is_err());
            assert_eq!(written, [PWM_ENABLE_AUTO_VALUE]);
        });
    }

    #[test]
    #[serial]
    fn a_failed_pwm_enable_write_keeps_its_errno() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let refusing = ctx.test_base_path.join("pwm1_enable");
            std::fs::create_dir(&refusing).unwrap();
            let io = DeviceIo::default();

            let refused = write_pwm_enable(&refusing, 5, &io).await.unwrap_err();

            let errno = refused
                .downcast_ref::<Error>()
                .and_then(Error::raw_os_error);
            assert_eq!(errno, Some(nix::libc::EISDIR), "{refused:#}");
            assert!(refused.to_string().contains("Unable to set pwm_enable"));
        });
    }

    /// Answers the first writes with `errnos`, one each, and accepts the rest.
    fn refusing_first(errnos: &[i32]) -> impl FnMut(&Path, &str) -> Result<()> + '_ {
        let mut errnos = errnos.iter();
        move |_, _| match errnos.next() {
            Some(errno) => Err(Error::from_raw_os_error(*errno).into()),
            None => Ok(()),
        }
    }

    #[test]
    fn a_duty_refused_by_a_conflict_is_written_again() {
        rt::test_runtime(async {
            tokio::time::pause();
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let fan = fan_restoring(Some(2));
            let base_path = Path::new("dev");

            let result = recorder
                .serve_driver(
                    set_pwm_duty(base_path, &fan, 100, &io),
                    refusing_first(&[nix::libc::EBUSY]),
                )
                .await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(recorder.values(), ["255", "255"]);
        });
    }

    #[test]
    fn a_pwm_enable_refused_by_a_conflict_is_written_again() {
        rt::test_runtime(async {
            tokio::time::pause();
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let fan = fan_restoring(Some(2));
            let base_path = Path::new("dev");

            let result = recorder
                .serve_driver(
                    set_pwm_enable(PWM_ENABLE_MANUAL_VALUE, base_path, &fan, &io),
                    refusing_first(&[nix::libc::EBUSY, nix::libc::ENXIO]),
                )
                .await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(recorder.values(), ["1", "1", "1"]);
        });
    }

    #[test]
    fn a_lasting_conflict_fails_after_three_tries() {
        rt::test_runtime(async {
            tokio::time::pause();
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let fan = fan_restoring(Some(2));
            let base_path = Path::new("dev");
            let busy = [nix::libc::EBUSY; 3];

            let enable = recorder
                .serve_driver(
                    set_pwm_enable(PWM_ENABLE_MANUAL_VALUE, base_path, &fan, &io),
                    refusing_first(&busy),
                )
                .await
                .unwrap_err();
            assert_eq!(recorder.values(), ["1", "1", "1"]);
            assert_eq!(cc_fs::raw_errno(&enable), Some(nix::libc::EBUSY));
            assert!(enable.to_string().contains("after 3 tries"), "{enable}");

            let duty = recorder
                .serve_driver(set_pwm_duty(base_path, &fan, 0, &io), refusing_first(&busy))
                .await
                .unwrap_err();
            assert_eq!(recorder.values()[3..], ["0", "0", "0"]);
            assert!(duty.to_string().contains("after 3 tries"), "{duty}");
        });
    }

    #[test]
    fn a_refusal_another_try_cannot_change_is_not_written_again() {
        rt::test_runtime(async {
            tokio::time::pause();
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let fan = fan_restoring(Some(2));

            let refused = recorder
                .serve_driver(
                    set_pwm_duty(Path::new("dev"), &fan, 0, &io),
                    refusing_first(&[nix::libc::EINVAL]),
                )
                .await
                .unwrap_err();

            assert_eq!(recorder.values(), ["0"]);
            assert!(refused.to_string().contains("tries").not(), "{refused}");
        });
    }

    #[test]
    fn a_write_the_device_never_answered_is_not_sent_again() {
        rt::test_runtime(async {
            tokio::time::pause();
            let (io, mut requests) = DeviceIo::wedged_for_test(Duration::from_millis(10));
            let fan = fan_restoring(Some(2));

            let result = set_pwm_duty(Path::new("dev"), &fan, 0, &io).await;

            assert!(result.is_err());
            assert!(requests.try_recv().is_ok());
            assert!(requests.try_recv().is_err(), "the write was sent twice");
        });
    }

    #[test]
    fn a_restore_refused_after_a_conflict_still_falls_back() {
        rt::test_runtime(async {
            tokio::time::pause();
            let dir = tempfile::tempdir().unwrap();
            // `serve_driver` reads the current mode from here, and manual asks for a restore.
            std::fs::write(dir.path().join("pwm1_enable"), "1").unwrap();
            let fan = fan_restoring(Some(PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE));

            let (io, mut recorder) = DeviceIo::recording_for_test();

            let result = recorder
                .serve_driver(
                    set_pwm_enable_to_default_or_auto(
                        dir.path(),
                        &fan,
                        Some(PWM_ENABLE_AUTO_VALUE),
                        &io,
                    ),
                    refusing_first(&[nix::libc::EBUSY, nix::libc::EINVAL]),
                )
                .await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(recorder.values(), ["5", "5", "2"]);
        });
    }

    #[test]
    fn a_laptop_fan_is_handed_back_to_auto_whatever_it_started_in() {
        for name in [
            "dell_smm",
            "thinkpad",
            "asus",
            "asus-nb-wmi",
            "asus_fan",
            "hp",
            "acer",
            "gpdfan",
            "oxp_ec",
            "cros_ec",
        ] {
            for at_startup in [0, 1, 2] {
                assert_eq!(
                    restored_pwm_enable(Some(at_startup), name, None),
                    Some(PWM_ENABLE_AUTO_VALUE),
                    "{name} started at {at_startup}"
                );
            }
        }
    }

    fn fan_restoring(pwm_enable_default: Option<u8>) -> HwmonChannelInfo {
        HwmonChannelInfo {
            pwm_enable_default,
            ..Default::default()
        }
    }

    #[test]
    fn a_board_fan_found_in_manual_restores_its_firmware_mode() {
        for driver in ["nct6775", "nct6775-i2c"] {
            let restored = restored_pwm_enable(Some(1), "nct6798", Some(driver));

            assert_eq!(restored, Some(5), "{driver}");
            assert_eq!(
                pwm_enable_fallback(Some(driver), &fan_restoring(restored)),
                Some(2),
                "{driver}"
            );
        }
        let restored = restored_pwm_enable(Some(1), "it8689", Some("it87"));

        assert_eq!(restored, Some(2));
        assert_eq!(
            pwm_enable_fallback(Some("it87"), &fan_restoring(restored)),
            None
        );
    }

    #[test]
    fn a_board_fan_not_found_in_manual_keeps_its_startup_mode() {
        for at_startup in [0, 2, 3, 4, 5] {
            assert_eq!(
                restored_pwm_enable(Some(at_startup), "nct6798", Some("nct6775")),
                Some(at_startup)
            );
        }
    }

    #[test]
    fn only_a_firmware_mode_has_a_fallback() {
        let nct = Some("nct6775");
        assert_eq!(pwm_enable_fallback(nct, &fan_restoring(Some(5))), Some(2));
        for restored in [None, Some(0), Some(1), Some(2), Some(3), Some(4)] {
            assert_eq!(pwm_enable_fallback(nct, &fan_restoring(restored)), None);
        }
        assert_eq!(pwm_enable_fallback(None, &fan_restoring(Some(5))), None);
        assert_eq!(
            pwm_enable_fallback(Some("nzxt-kraken3"), &fan_restoring(Some(5))),
            None
        );
    }

    #[test]
    fn an_unlisted_driver_keeps_the_pwm_enable_found_at_startup() {
        assert_eq!(
            restored_pwm_enable(Some(1), "z53", Some("nzxt-kraken3")),
            Some(1)
        );
        assert_eq!(restored_pwm_enable(Some(1), "nzxtsmart2", None), Some(1));
    }

    #[test]
    fn a_fan_without_pwm_enable_restores_nothing() {
        assert_eq!(restored_pwm_enable(None, "dell_smm", None), None);
        assert_eq!(restored_pwm_enable(None, "nct6798", Some("nct6775")), None);
    }
}

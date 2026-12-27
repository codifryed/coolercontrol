// SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! hwmon `auto_point` firmware curves.
//! See: `https://www.kernel.org/doc/Documentation/hwmon/sysfs-interface`
//!
//! Not all drivers follow the standard, so the access points are handled flexibly:
//!
//! `pwm[1-*]_enable`: `2` is auto-mode, as for normal pwm fans.
//!
//! `pwm[1-*]_auto_channels_temp`: assigns temperature-associated curve points to fan channels.
//! Its presence means multi-temperature auto curves are supported.
//!
//! `temp[1-*]_auto_point[1-*]_[pwm|temp]`: curve points assigned to temperature channels.
//! Some drivers expose only `*_pwm` here. The temperature of each point is then fixed and
//! documented only by the kernel module, so those devices are handled individually.
//!
//! `pwm[1-*]_auto_point[1-*]_[pwm|temp]`: curve points assigned to fan channels.

use crate::device::{Duty, Temp};
use crate::repositories::hwmon::device_io::DeviceIo;
use crate::repositories::hwmon::fans::{
    WriteRetryBudget, PWM_ENABLE_AUTO_VALUE, PWM_ENABLE_MANUAL_VALUE,
    PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE,
};
use crate::repositories::hwmon::hwmon_repo::{AutoCurveInfo, HwmonChannelInfo};
use crate::repositories::hwmon::{devices, fans, temps};
use crate::{cc_fs, engine};
use anyhow::{anyhow, Context, Result};
use log::{debug, error, warn};
use regex::Regex;
use std::collections::HashMap;
use std::fmt::Display;
use std::ops::{Not, RangeInclusive};
use std::path::Path;

type CurveTemp = u32; // millidegrees Celsius
type CurvePWM = u8;

const PATTERN_TEMP_AUTO_POINT: &str =
    r"^temp(?P<temp_number>\d+)_auto_point(?P<point_number>\d+)_(?P<type>pwm|temp)$";
macro_rules! format_pwm_auto_channels_temp { ($($arg:tt)*) => {{ format!("pwm{}_auto_channels_temp", $($arg)*) }}; }
macro_rules! format_pwm_temp_sel { ($($arg:tt)*) => {{ format!("pwm{}_temp_sel", $($arg)*) }}; }
macro_rules! format_pwm_auto_point_exists { ($($arg:tt)*) => {{ format!("pwm{}_auto_point1_pwm", $($arg)*) }}; }
macro_rules! format_pwm_auto_point_regex { ($($arg:tt)*) => {{ format!(r"^pwm{}_auto_point(?P<point_number>\d+)_(?P<type>pwm|temp)$", $($arg)*) }}; }
macro_rules! format_temp_auto_point_regex { ($($arg:tt)*) => {{ format!(r"^temp{}_auto_point(?P<point_number>\d+)_(?P<type>pwm|temp)$", $($arg)*) }}; }
macro_rules! format_pwm_auto_point_pwm { ($($arg:tt)*) => {{ format!("pwm{}_auto_point{}_pwm", $($arg)*) }}; }
macro_rules! format_pwm_auto_point_temp { ($($arg:tt)*) => {{ format!("pwm{}_auto_point{}_temp", $($arg)*) }}; }
macro_rules! format_temp_auto_point_pwm { ($($arg:tt)*) => {{ format!("temp{}_auto_point{}_pwm", $($arg)*) }}; }
macro_rules! format_temp_auto_point_temp { ($($arg:tt)*) => {{ format!("temp{}_auto_point{}_temp", $($arg)*) }}; }
const CURVE_RANGE_DUTY: RangeInclusive<CurvePWM> = 0..=100;
const CURVE_RANGE_TEMP: RangeInclusive<CurveTemp> = 0..=100_000;
const DEVICE_NAMES_NZXT_KRAKEN3: [&str; 3] = ["z53", "kraken2023", "kraken2023elite"];
const POINT_LENGTH_NZXT_KRAKEN3: u8 = 40;
const CURVE_RANGE_TEMP_NZXT_KRAKEN3: RangeInclusive<CurveTemp> = 20..=59;
// it87's auto point interface is non-standard, so firmware profiles there only log warnings.
const DISABLED_DRIVER_NAMES: [&str; 1] = ["it87"];

/// Only fans that also have pwmN controls (fixed speed) are supported, which looks to be the
/// vast majority of drivers.
pub async fn init_auto_curve_fans(
    base_path: &Path,
    fans: &mut Vec<HwmonChannelInfo>,
    device_name: &str,
    io: &DeviceIo,
) -> Result<()> {
    if let Some(driver_name) = devices::get_device_driver_name(base_path) {
        if DISABLED_DRIVER_NAMES.contains(&driver_name.as_str()) {
            return Ok(());
        }
    }
    for fan in fans {
        if fan.caps.is_fan_controllable().not() {
            continue;
        }
        if is_temp_sel(base_path, fan.number) {
            init_temp_sel_pwm_based_curve(base_path, fan, device_name, io).await?;
        } else if is_temp_based(base_path, fan.number) {
            init_temp_based_curve(base_path, fan)?;
        } else if DEVICE_NAMES_NZXT_KRAKEN3.contains(&device_name) {
            init_kraken3_auto_curve(base_path, fan)?;
        } else if is_pwm_based(base_path, fan.number) {
            init_pwm_based_curve(base_path, fan)?;
        }
    }
    Ok(())
}

fn is_temp_based(base_path: &Path, fan_number: u8) -> bool {
    cc_fs::exists(base_path.join(format_pwm_auto_channels_temp!(fan_number).as_str()))
}

fn is_pwm_based(base_path: &Path, fan_number: u8) -> bool {
    cc_fs::exists(base_path.join(format_pwm_auto_point_exists!(fan_number).as_str()))
}

/// `pwm[1-*]_temp_sel` marks temperature-based but PWM-associated auto curves, with a temperature
/// selector per PWM channel. Only the `nct6775` kernel driver is known to use it.
fn is_temp_sel(base_path: &Path, fan_number: u8) -> bool {
    cc_fs::exists(base_path.join(format_pwm_temp_sel!(fan_number).as_str()))
        && is_pwm_based(base_path, fan_number)
}

fn init_temp_based_curve(base_path: &Path, fan: &mut HwmonChannelInfo) -> Result<()> {
    let regex_temp_auto_points = Regex::new(PATTERN_TEMP_AUTO_POINT)?;
    let mut found_auto_points = false;
    let mut can_set_pwm_point_values = false;
    let mut can_set_temp_point_values = false;
    let mut temp_point_lengths = HashMap::new();
    let dir_entries = cc_fs::read_dir(base_path)?;
    for entry in dir_entries {
        let os_file_name = entry?.file_name();
        let file_name = os_file_name.to_str().context("File Name should be a str")?;
        if regex_temp_auto_points.is_match(file_name).not() {
            continue;
        }
        found_auto_points = true;
        let captures = regex_temp_auto_points
            .captures(file_name)
            .context("Can't match captured regex")?;
        let temp_number: u8 = captures
            .name("temp_number")
            .context("temp_number group should exist")?
            .as_str()
            .parse()?;
        let point_number: u8 = captures
            .name("point_number")
            .context("point_number group should exist")?
            .as_str()
            .parse()?;
        let point_value_type = captures
            .name("type")
            .context("type group should exist")?
            .as_str();
        if point_value_type == "pwm" {
            can_set_pwm_point_values = true;
        } else if point_value_type == "temp" {
            can_set_temp_point_values = true;
        }
        let curr_num_points = temp_point_lengths
            .entry(temp_number)
            .or_insert(point_number);
        if &point_number > curr_num_points {
            *curr_num_points = point_number;
        }
    }
    if found_auto_points.not() {
        warn!(
            "HWMon Auto Curve temperature-associated: Expected auto points, but found none. {}",
            base_path.display()
        );
        return Ok(());
    }
    if can_set_temp_point_values.not() {
        warn!(
            "HWMon Auto Curve temperature-associated points do not allow setting temperature values. This is not supported. {}",
            base_path.display()
        );
        return Ok(());
    }
    if can_set_pwm_point_values.not() {
        warn!(
            "HWMon Auto Curve temperature-associated points do not allow setting pwm values. This is not supported. {}",
            base_path.display()
        );
        return Ok(());
    }
    let temp_lengths = temp_point_lengths
        .into_iter()
        .map(|(temp_number, max_points)| (format!("temp{temp_number}"), max_points))
        .collect();
    fan.auto_curve = AutoCurveInfo::Temp { temp_lengths };
    Ok(())
}

fn init_pwm_based_curve(base_path: &Path, fan: &mut HwmonChannelInfo) -> Result<()> {
    let regex_pwm_auto_points = Regex::new(format_pwm_auto_point_regex!(fan.number).as_str())?;
    let mut can_set_pwm_point_values = false;
    let mut can_set_temp_point_values = false;
    let mut max_points = 0;
    let dir_entries = cc_fs::read_dir(base_path)?;
    for entry in dir_entries {
        let os_file_name = entry?.file_name();
        let file_name = os_file_name.to_str().context("File Name should be a str")?;
        if regex_pwm_auto_points.is_match(file_name).not() {
            continue;
        }
        let captures = regex_pwm_auto_points
            .captures(file_name)
            .context("Can't match captured regex")?;
        let point_number: u8 = captures
            .name("point_number")
            .context("point_number group should exist")?
            .as_str()
            .parse()?;
        let point_value_type = captures
            .name("type")
            .context("type group should exist")?
            .as_str();
        if point_value_type == "pwm" {
            can_set_pwm_point_values = true;
        } else if point_value_type == "temp" {
            can_set_temp_point_values = true;
        }
        if point_number > max_points {
            max_points = point_number;
        }
    }
    if can_set_temp_point_values.not() {
        warn!(
            "HWMon Auto Curve pwm-associated points do not allow setting temperature values. This is not supported. {}",
            base_path.display()
        );
        return Ok(());
    }
    if can_set_pwm_point_values.not() {
        warn!(
            "HWMon Auto Curve pwm-associated points do not allow setting pwm values. This is not supported. {}",
            base_path.display()
        );
        return Ok(());
    }
    if max_points < 2 {
        error!(
            "HWMon Auto Curve: <2 points detected. This shouldn't happen. {}",
            base_path.display()
        );
        return Ok(());
    }
    fan.auto_curve = AutoCurveInfo::PWM {
        point_length: max_points,
    };
    Ok(())
}

async fn init_temp_sel_pwm_based_curve(
    base_path: &Path,
    fan: &mut HwmonChannelInfo,
    device_name: &str,
    io: &DeviceIo,
) -> Result<()> {
    let regex_pwm_auto_points = Regex::new(format_pwm_auto_point_regex!(fan.number).as_str())?;
    let mut can_set_pwm_point_values = false;
    let mut can_set_temp_point_values = false;
    let mut max_points = 0;
    let dir_entries = cc_fs::read_dir(base_path)?;
    for entry in dir_entries {
        let os_file_name = entry?.file_name();
        let file_name = os_file_name.to_str().context("File Name should be a str")?;
        if regex_pwm_auto_points.is_match(file_name).not() {
            continue;
        }
        let captures = regex_pwm_auto_points
            .captures(file_name)
            .context("Can't match captured regex")?;
        let point_number: u8 = captures
            .name("point_number")
            .context("point_number group should exist")?
            .as_str()
            .parse()?;
        let point_value_type = captures
            .name("type")
            .context("type group should exist")?
            .as_str();
        if point_value_type == "pwm" {
            can_set_pwm_point_values = true;
        } else if point_value_type == "temp" {
            can_set_temp_point_values = true;
        }
        if point_number > max_points {
            max_points = point_number;
        }
    }
    if can_set_temp_point_values.not() {
        warn!(
            "HWMon Auto Curve Temperature Select points do not allow setting temperature values. This is not supported. {}",
            base_path.display()
        );
        return Ok(());
    }
    if can_set_pwm_point_values.not() {
        warn!(
            "HWMon Auto Curve Temperature Select points do not allow setting pwm values. This is not supported. {}",
            base_path.display()
        );
        return Ok(());
    }
    if max_points < 2 {
        error!(
            "HWMon Auto Curve: <2 points detected. This shouldn't happen. {}",
            base_path.display()
        );
        return Ok(());
    }
    let temp_lengths = temps::init_temps(base_path, device_name, io)
        .await?
        .into_iter()
        .map(|channel_info| (channel_info.name, max_points))
        .collect();
    fan.auto_curve = AutoCurveInfo::Temp { temp_lengths };
    Ok(())
}

pub async fn apply_curve(
    base_path: &Path,
    fan_channel_info: &HwmonChannelInfo,
    speed_profile: &[(Temp, Duty)],
    temp_channel_info: &HwmonChannelInfo,
    device_name: &str,
    io: &DeviceIo,
) -> Result<()> {
    let budget = &mut WriteRetryBudget::full();
    match &fan_channel_info.auto_curve {
        AutoCurveInfo::None => Ok(()),
        AutoCurveInfo::PWM { point_length } => {
            if DEVICE_NAMES_NZXT_KRAKEN3.contains(&device_name) {
                let interpolated_pwms = interpolate_kraken3_curve(speed_profile);
                fans::set_pwm_enable(PWM_ENABLE_MANUAL_VALUE, base_path, fan_channel_info, io)
                    .await?;
                apply_kraken3_curve(
                    base_path,
                    fan_channel_info.number,
                    interpolated_pwms,
                    io,
                    budget,
                )
                .await?;
            } else {
                let normalized_curve =
                    normalize_speed_profile(speed_profile, *point_length as usize);
                fans::set_pwm_enable(PWM_ENABLE_MANUAL_VALUE, base_path, fan_channel_info, io)
                    .await?;
                apply_pwm_curve(
                    base_path,
                    fan_channel_info.number,
                    normalized_curve,
                    io,
                    budget,
                )
                .await?;
            }
            fans::set_pwm_enable(PWM_ENABLE_AUTO_VALUE, base_path, fan_channel_info, io).await
        }
        AutoCurveInfo::Temp { temp_lengths } => {
            let point_length = temp_lengths
                .get(&temp_channel_info.name)
                .copied()
                .with_context(|| {
                    let available_temp_names = temp_lengths.keys().map(ToString::to_string).collect::<Vec<String>>().join(", ");
                    format!("Firmware Curves for temperature channel: {} are not supported. Please use one of: [{available_temp_names}]", temp_channel_info.name)
                })?;
            let normalized_curve = normalize_speed_profile(speed_profile, point_length as usize);
            if is_temp_sel(base_path, fan_channel_info.number) {
                fans::set_pwm_enable(PWM_ENABLE_MANUAL_VALUE, base_path, fan_channel_info, io)
                    .await?;
                apply_pwm_curve(
                    base_path,
                    fan_channel_info.number,
                    normalized_curve,
                    io,
                    budget,
                )
                .await?;
                fans::set_pwm_enable(
                    PWM_ENABLE_NCT6775_SMART_FAN_IV_VALUE,
                    base_path,
                    fan_channel_info,
                    io,
                )
                .await
            } else {
                fans::set_pwm_enable(PWM_ENABLE_MANUAL_VALUE, base_path, fan_channel_info, io)
                    .await?;
                apply_temp_curve(
                    base_path,
                    temp_channel_info.number,
                    normalized_curve,
                    io,
                    budget,
                )
                .await?;
                apply_temp_curve_to_pwm_channel(
                    base_path,
                    temp_channel_info.number,
                    fan_channel_info.number,
                    io,
                    budget,
                )
                .await?;
                fans::set_pwm_enable(PWM_ENABLE_AUTO_VALUE, base_path, fan_channel_info, io).await
            }
        }
    }
}

fn normalize_speed_profile(
    speed_profile: &[(Temp, Duty)],
    curve_length: usize,
) -> Vec<(CurveTemp, CurvePWM)> {
    let mut normalized_curve = Vec::with_capacity(curve_length);
    let capped_profile = cap_speed_profile(speed_profile, curve_length);
    let capped_profile_length = capped_profile.len();
    for (temp, duty) in capped_profile {
        let pwm: CurvePWM = fans::duty_to_pwm_value(duty);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let temp_millidegrees = (temp * 1000.0).round() as CurveTemp;
        let clamped_temp = if CURVE_RANGE_TEMP.contains(&temp_millidegrees) {
            temp_millidegrees
        } else {
            warn!(
                "HWMon Auto Curve - Only curve temps within range of {}C to {}C are allowed. \
                Clamping passed temp of {temp}C to nearest limit",
                CURVE_RANGE_TEMP.start() / 1000,
                CURVE_RANGE_TEMP.end() / 1000,
            );
            *CURVE_RANGE_TEMP
                .end()
                .min(CURVE_RANGE_TEMP.start().max(&temp_millidegrees))
        };
        normalized_curve.push((clamped_temp, pwm));
    }
    let last_point = *normalized_curve
        .last()
        .expect("Should be at least one point");
    for _ in capped_profile_length..curve_length {
        normalized_curve.push((last_point.0, last_point.1));
    }
    normalized_curve
}

/// A profile longer than the hwmon curve is truncated, keeping its last point for safety.
fn cap_speed_profile(speed_profile: &[(Temp, Duty)], fan_curve_length: usize) -> Vec<(Temp, Duty)> {
    let mut capped_profile = speed_profile.to_vec();
    if capped_profile.len() > fan_curve_length {
        warn!(
            "HWMon Auto Curve - Max {fan_curve_length} fan curve points are allowed. \
                Truncating speed profile with {} points. Please adjust the \
                Graph Profile to match the number of points allowed by the device fan curve.",
            capped_profile.len()
        );
        capped_profile.truncate(fan_curve_length - 1);
        capped_profile.push(speed_profile.last().copied().unwrap_or((100., 100_u8)));
    }
    capped_profile
}

async fn apply_pwm_curve(
    base_path: &Path,
    pwm_channel_number: u8,
    normalized_curve: Vec<(CurveTemp, CurvePWM)>,
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
) -> Result<()> {
    for (index, (temp, pwm)) in normalized_curve.into_iter().enumerate() {
        let point = index + 1;
        set_pwm_auto_point_pwm(base_path, pwm_channel_number, point, pwm, io, budget).await?;
        set_pwm_auto_point_temp(base_path, pwm_channel_number, point, temp, io, budget).await?;
    }
    Ok(())
}

async fn set_pwm_auto_point_pwm(
    base_path: &Path,
    pwm_channel_number: u8,
    point_number: usize,
    pwm: CurvePWM,
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
) -> Result<()> {
    let auto_point_pwm_path =
        base_path.join(format_pwm_auto_point_pwm!(pwm_channel_number, point_number));
    write_curve_value(
        &auto_point_pwm_path,
        "Auto Point PWM value",
        pwm,
        io,
        budget,
    )
    .await
}

async fn set_pwm_auto_point_temp(
    base_path: &Path,
    pwm_channel_number: u8,
    point_number: usize,
    temp: CurveTemp,
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
) -> Result<()> {
    let auto_point_temp_path = base_path.join(format_pwm_auto_point_temp!(
        pwm_channel_number,
        point_number
    ));
    write_curve_value(
        &auto_point_temp_path,
        "Auto Point Temperature value",
        temp,
        io,
        budget,
    )
    .await
}

async fn apply_temp_curve(
    base_path: &Path,
    temp_channel_number: u8,
    normalized_curve: Vec<(CurveTemp, CurvePWM)>,
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
) -> Result<()> {
    for (index, (temp, pwm)) in normalized_curve.into_iter().enumerate() {
        let point = index + 1;
        set_temp_auto_point_pwm(base_path, temp_channel_number, point, pwm, io, budget).await?;
        set_temp_auto_point_temp(base_path, temp_channel_number, point, temp, io, budget).await?;
    }
    Ok(())
}

async fn set_temp_auto_point_pwm(
    base_path: &Path,
    temp_channel_number: u8,
    point_number: usize,
    pwm: CurvePWM,
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
) -> Result<()> {
    let auto_point_pwm_path = base_path.join(format_temp_auto_point_pwm!(
        temp_channel_number,
        point_number
    ));
    write_curve_value(
        &auto_point_pwm_path,
        "Auto Point PWM value",
        pwm,
        io,
        budget,
    )
    .await
}

async fn set_temp_auto_point_temp(
    base_path: &Path,
    temp_channel_number: u8,
    point_number: usize,
    temp: CurveTemp,
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
) -> Result<()> {
    let auto_point_temp_path = base_path.join(format_temp_auto_point_temp!(
        temp_channel_number,
        point_number
    ));
    write_curve_value(
        &auto_point_temp_path,
        "Auto Point Temperature value",
        temp,
        io,
        budget,
    )
    .await
}

async fn apply_temp_curve_to_pwm_channel(
    base_path: &Path,
    temp_channel_number: u8,
    pwm_channel_number: u8,
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
) -> Result<()> {
    let pwm_auto_channel_path = base_path.join(format_pwm_auto_channels_temp!(pwm_channel_number));
    write_curve_value(
        &pwm_auto_channel_path,
        "PWM Auto Channel temperature source value",
        temp_channel_number,
        io,
        budget,
    )
    .await
}

async fn write_curve_value(
    path: &Path,
    value_name: &str,
    value: impl Display,
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
) -> Result<()> {
    let write = async || io.write_value(path, value.to_string().into_bytes()).await;
    fans::write_with_retries(io, budget, || path.to_path_buf(), write)
        .await
        .map_err(|err| {
            anyhow!(
                "Unable to set {value_name} {value} for {} Reason: {err}",
                path.display()
            )
        })
}

/// The `nzxt-kraken3` driver exposes a pwm-based curve under the `temp` prefix with no `temp`
/// suffixes: the temperature of each of its 40 points is fixed, one per degree in [20-59], so
/// only `pwm` values can be set.
///
/// See: `https://docs.kernel.org/hwmon/nzxt-kraken3.html`
fn init_kraken3_auto_curve(base_path: &Path, fan: &mut HwmonChannelInfo) -> Result<()> {
    let regex_temp_auto_points = Regex::new(format_temp_auto_point_regex!(fan.number).as_str())?;
    let mut found_auto_points = false;
    let mut can_set_pwm_point_values = false;
    let mut max_points = 0;
    let dir_entries = cc_fs::read_dir(base_path)?;
    for entry in dir_entries {
        let os_file_name = entry?.file_name();
        let file_name = os_file_name.to_str().context("File Name should be a str")?;
        if regex_temp_auto_points.is_match(file_name).not() {
            continue;
        }
        found_auto_points = true;
        let captures = regex_temp_auto_points
            .captures(file_name)
            .context("Can't match captured regex")?;
        let point_number: u8 = captures
            .name("point_number")
            .context("point_number group should exist")?
            .as_str()
            .parse()?;
        let point_value_type = captures
            .name("type")
            .context("type group should exist")?
            .as_str();
        if point_value_type == "pwm" {
            can_set_pwm_point_values = true;
        }
        if point_number > max_points {
            max_points = point_number;
        }
    }
    if found_auto_points.not() {
        warn!(
            "Kraken3 HWMon Auto Curve: Expected auto points, but found none. {}",
            base_path.display()
        );
        return Ok(());
    }
    if can_set_pwm_point_values.not() {
        warn!(
            "Kraken3 HWMon Auto Curve pwm-associated points do not allow setting pwm values. This is not supported. {}",
            base_path.display()
        );
        return Ok(());
    }
    if max_points != POINT_LENGTH_NZXT_KRAKEN3 {
        error!(
            "Kraken3 HWMon Auto Curve: detected {} points but {} is expected. This shouldn't happen. {}",
            max_points,
            POINT_LENGTH_NZXT_KRAKEN3,
            base_path.display()
        );
        return Ok(());
    }
    fan.auto_curve = AutoCurveInfo::PWM {
        point_length: max_points,
    };
    debug!("Auto curve for nzxt-krakens detected and enabled.");
    Ok(())
}

fn interpolate_kraken3_curve(speed_profile: &[(Temp, Duty)]) -> Vec<CurvePWM> {
    let mut interpolated_pwms = Vec::with_capacity(POINT_LENGTH_NZXT_KRAKEN3 as usize);
    let mut normalized_profile = Vec::with_capacity(speed_profile.len());
    for (temp, duty) in speed_profile {
        let clamped_duty = if CURVE_RANGE_DUTY.contains(duty) {
            *duty
        } else {
            warn!(
                "HWMon Kraken3 Auto Curve - Only fan duty values within range of {}% to {}% are allowed. \
                    Clamping passed duty of {duty}% to nearest limit",
                CURVE_RANGE_DUTY.start(),
                CURVE_RANGE_DUTY.end(),
            );
            *CURVE_RANGE_DUTY
                .end()
                .min(CURVE_RANGE_DUTY.start().max(duty))
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let temp_integer = temp.round() as CurveTemp;
        let clamped_temp = if CURVE_RANGE_TEMP_NZXT_KRAKEN3.contains(&temp_integer) {
            temp_integer
        } else {
            warn!(
                "HWMon Kraken3 Auto Curve - Only curve temps within range of {}C to {}C are allowed. \
                Clamping passed temp of {temp_integer}C to nearest limit",
                CURVE_RANGE_TEMP_NZXT_KRAKEN3.start(),
                CURVE_RANGE_TEMP_NZXT_KRAKEN3.end(),
            );
            *CURVE_RANGE_TEMP_NZXT_KRAKEN3
                .end()
                .min(CURVE_RANGE_TEMP_NZXT_KRAKEN3.start().max(&temp_integer))
        };
        normalized_profile.push((f64::from(clamped_temp), clamped_duty));
    }
    for temp in CURVE_RANGE_TEMP_NZXT_KRAKEN3 {
        // The temp of each kraken3 point is fixed, so the profile is interpolated onto all of them.
        let duty = engine::utils::interpolate_profile(&normalized_profile, f64::from(temp));
        let pwm_value = fans::duty_to_pwm_value(duty);
        interpolated_pwms.push(pwm_value);
    }
    interpolated_pwms
}

async fn apply_kraken3_curve(
    base_path: &Path,
    pwm_channel_number: u8,
    interpolated_pwms: Vec<CurvePWM>,
    io: &DeviceIo,
    budget: &mut WriteRetryBudget,
) -> Result<()> {
    if interpolated_pwms.len() != POINT_LENGTH_NZXT_KRAKEN3 as usize {
        return Err(anyhow!(
            "Kraken3 HWMon Auto Curve: detected {} points but {} is expected. This shouldn't happen. {}",
            interpolated_pwms.len(),
            POINT_LENGTH_NZXT_KRAKEN3,
            base_path.display()
        ));
    }
    for (index, pwm) in interpolated_pwms.into_iter().enumerate() {
        let point = index + 1;
        // kraken3 points use the temp prefix: see `init_kraken3_auto_curve`.
        set_temp_auto_point_pwm(base_path, pwm_channel_number, point, pwm, io, budget).await?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::float_cmp)]
mod tests {
    use super::*;
    use crate::repositories::hwmon::hwmon_repo::HwmonChannelCapabilities;
    use crate::rt;
    use nix::libc;
    use serial_test::serial;
    use std::path::PathBuf;
    use std::time::Duration;

    struct HwmonFileContext {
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
    fn is_temp_based_success() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(
                test_base_path.join("pwm1_auto_channels_temp"),
                b"1".to_vec(),
            )
            .await
            .unwrap();

            let result = is_temp_based(test_base_path, 1);

            assert!(result);
        });
    }

    #[test]
    #[serial]
    fn is_temp_based_missing() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(
                test_base_path.join("pwm8_auto_channels_temp"),
                b"1".to_vec(),
            )
            .await
            .unwrap();

            let result = is_temp_based(test_base_path, 1);

            assert!(
                result.not(),
                "pwm number is different and should return false"
            );
        });
    }

    #[test]
    #[serial]
    fn is_pwm_based_success() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_auto_point1_pwm"), b"1".to_vec())
                .await
                .unwrap();

            let result = is_pwm_based(test_base_path, 1);

            assert!(result);
        });
    }

    #[test]
    #[serial]
    fn is_pwm_based_missing() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm8_auto_point1_pwm"), b"1".to_vec())
                .await
                .unwrap();

            let result = is_pwm_based(test_base_path, 1);

            assert!(
                result.not(),
                "pwm number is different and should return false"
            );
        });
    }

    #[test]
    #[serial]
    fn cap_speed_profile_truncates_and_keeps_last() {
        let profile = vec![(20.0, 10u8), (40.0, 50u8), (60.0, 80u8), (80.0, 100u8)];
        let fan_curve_length = 3usize;

        let capped = cap_speed_profile(&profile, fan_curve_length);

        assert_eq!(capped.len(), fan_curve_length);
        assert_eq!(capped[0], (20.0, 10u8));
        assert_eq!(capped[1], (40.0, 50u8));
        assert_eq!(capped[2], (80.0, 100u8));
    }

    #[test]
    #[serial]
    fn normalize_speed_profile_clamps_and_fills() {
        let profile = vec![(
            -10.0,
            255u8, // above 100% duty, but treated as duty in percent by duty_to_pwm_value
        )];
        let curve_len = 3usize;

        let normalized = normalize_speed_profile(&profile, curve_len);

        assert_eq!(normalized.len(), curve_len);
        assert!(
            normalized[0].0 >= *CURVE_RANGE_TEMP.start()
                && normalized[0].0 <= *CURVE_RANGE_TEMP.end()
        );
        assert_eq!(normalized[0].0, 0);
        assert_eq!(normalized[0].1, 255);
        assert_eq!(normalized[1], normalized[0]);
        assert_eq!(normalized[2], normalized[0]);
    }

    #[test]
    #[serial]
    fn normalize_speed_profile_output() {
        let profile = vec![(40.3, 50u8)];
        let curve_len = 2usize;

        let normalized = normalize_speed_profile(&profile, curve_len);

        assert_eq!(normalized[0].0, 40_300);
        assert_eq!(normalized[0].1, 128);
    }

    #[test]
    #[serial]
    fn interpolate_kraken3_curve_basic() {
        let profile = vec![(20.0, 0u8), (59.0, 100u8)];

        let pwms = interpolate_kraken3_curve(&profile);

        assert_eq!(pwms.len(), POINT_LENGTH_NZXT_KRAKEN3 as usize);
        assert_eq!(pwms[0], 0);
        assert_eq!(pwms.last(), Some(&255));
    }

    #[test]
    #[serial]
    fn read_z53_auto_curve_detects_and_sets_pwm_curve() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            for i in 1..=POINT_LENGTH_NZXT_KRAKEN3 as usize {
                let name = format!("temp1_auto_point{i}_pwm");
                cc_fs::write(test_base_path.join(name), b"0".to_vec())
                    .await
                    .unwrap();
            }
            let mut fan = HwmonChannelInfo {
                number: 1,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                ..Default::default()
            };

            let res = init_kraken3_auto_curve(test_base_path, &mut fan);

            assert!(res.is_ok());
            match fan.auto_curve {
                AutoCurveInfo::PWM { point_length } => {
                    assert_eq!(point_length, POINT_LENGTH_NZXT_KRAKEN3);
                }
                _ => panic!("Expected PWM auto curve for kraken3"),
            }
        });
    }

    #[test]
    #[serial]
    fn init_temp_based_curve_detects_points_and_sets_map() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(
                test_base_path.join("temp1_auto_point1_temp"),
                b"20".to_vec(),
            )
            .await
            .unwrap();
            cc_fs::write(test_base_path.join("temp1_auto_point1_pwm"), b"10".to_vec())
                .await
                .unwrap();
            cc_fs::write(
                test_base_path.join("temp1_auto_point2_temp"),
                b"30".to_vec(),
            )
            .await
            .unwrap();
            cc_fs::write(test_base_path.join("temp1_auto_point2_pwm"), b"20".to_vec())
                .await
                .unwrap();
            cc_fs::write(
                test_base_path.join("temp2_auto_point1_temp"),
                b"25".to_vec(),
            )
            .await
            .unwrap();
            cc_fs::write(test_base_path.join("temp2_auto_point1_pwm"), b"15".to_vec())
                .await
                .unwrap();

            let mut fan = HwmonChannelInfo {
                number: 1,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                ..Default::default()
            };

            let res = init_temp_based_curve(test_base_path, &mut fan);

            assert!(res.is_ok());
            match fan.auto_curve {
                AutoCurveInfo::Temp { temp_lengths } => {
                    assert_eq!(temp_lengths.get("temp1"), Some(&2));
                    assert_eq!(temp_lengths.get("temp2"), Some(&1));
                }
                _ => panic!("Expected Temp auto curve"),
            }
        });
    }

    #[test]
    #[serial]
    fn init_temp_based_curve_without_points_leaves_curve_none() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(
                test_base_path.join("pwm1_auto_channels_temp"),
                b"1".to_vec(),
            )
            .await
            .unwrap();
            let mut fan = HwmonChannelInfo {
                number: 1,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                ..Default::default()
            };

            let res = init_temp_based_curve(test_base_path, &mut fan);

            assert!(res.is_ok());
            assert!(matches!(fan.auto_curve, AutoCurveInfo::None));
        });
    }

    #[test]
    #[serial]
    fn init_pwm_based_curve_detects_and_sets_length() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_auto_point1_temp"), b"20".to_vec())
                .await
                .unwrap();
            cc_fs::write(test_base_path.join("pwm1_auto_point1_pwm"), b"10".to_vec())
                .await
                .unwrap();
            cc_fs::write(test_base_path.join("pwm1_auto_point2_temp"), b"30".to_vec())
                .await
                .unwrap();
            cc_fs::write(test_base_path.join("pwm1_auto_point2_pwm"), b"20".to_vec())
                .await
                .unwrap();

            let mut fan = HwmonChannelInfo {
                number: 1,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                ..Default::default()
            };

            let res = init_pwm_based_curve(test_base_path, &mut fan);

            assert!(res.is_ok());
            match fan.auto_curve {
                AutoCurveInfo::PWM { point_length } => assert_eq!(point_length, 2),
                _ => panic!("Expected PWM auto curve"),
            }
        });
    }

    #[test]
    #[serial]
    fn apply_pwm_curve_writes_expected_files() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_auto_point1_pwm"), b"".to_vec())
                .await
                .unwrap();
            cc_fs::write(test_base_path.join("pwm1_auto_point1_temp"), b"".to_vec())
                .await
                .unwrap();
            cc_fs::write(test_base_path.join("pwm1_auto_point2_pwm"), b"".to_vec())
                .await
                .unwrap();
            cc_fs::write(test_base_path.join("pwm1_auto_point2_temp"), b"".to_vec())
                .await
                .unwrap();

            let channel = HwmonChannelInfo {
                number: 1,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                ..Default::default()
            };
            let curve = vec![(30_000u32, 100u8), (40_000u32, 120u8)];

            let res = apply_pwm_curve(
                test_base_path,
                channel.number,
                curve.clone(),
                &DeviceIo::default(),
                &mut WriteRetryBudget::full(),
            )
            .await;

            assert!(res.is_ok());
            let pwm1 = cc_fs::read_sysfs(test_base_path.join("pwm1_auto_point1_pwm"))
                .await
                .unwrap();
            let t1 = cc_fs::read_sysfs(test_base_path.join("pwm1_auto_point1_temp"))
                .await
                .unwrap();
            let pwm2 = cc_fs::read_sysfs(test_base_path.join("pwm1_auto_point2_pwm"))
                .await
                .unwrap();
            let t2 = cc_fs::read_sysfs(test_base_path.join("pwm1_auto_point2_temp"))
                .await
                .unwrap();
            assert_eq!(pwm1.trim(), curve[0].1.to_string());
            assert_eq!(t1.trim(), curve[0].0.to_string());
            assert_eq!(pwm2.trim(), curve[1].1.to_string());
            assert_eq!(t2.trim(), curve[1].0.to_string());
        });
    }

    #[test]
    #[serial]
    fn apply_temp_curve_writes_expected_files() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("temp1_auto_point1_pwm"), b"".to_vec())
                .await
                .unwrap();
            cc_fs::write(test_base_path.join("temp1_auto_point1_temp"), b"".to_vec())
                .await
                .unwrap();
            let temp_source_channel = HwmonChannelInfo {
                number: 1,
                name: "temp1".to_string(),
                ..Default::default()
            };
            let curve = vec![(25_000u32, 80u8)];

            let res = apply_temp_curve(
                test_base_path,
                temp_source_channel.number,
                curve.clone(),
                &DeviceIo::default(),
                &mut WriteRetryBudget::full(),
            )
            .await;

            assert!(res.is_ok());
            let pwm = cc_fs::read_sysfs(test_base_path.join("temp1_auto_point1_pwm"))
                .await
                .unwrap();
            let t = cc_fs::read_sysfs(test_base_path.join("temp1_auto_point1_temp"))
                .await
                .unwrap();
            assert_eq!(pwm.trim(), curve[0].1.to_string());
            assert_eq!(t.trim(), curve[0].0.to_string());
        });
    }

    #[test]
    #[serial]
    fn apply_temp_curve_to_pwm_channel_writes_expected_file() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_auto_channels_temp"), b"".to_vec())
                .await
                .unwrap();
            let temp_channel_number: u8 = 2;
            let pwm_channel_number: u8 = 1;

            let res = apply_temp_curve_to_pwm_channel(
                test_base_path,
                temp_channel_number,
                pwm_channel_number,
                &DeviceIo::default(),
                &mut WriteRetryBudget::full(),
            )
            .await;

            assert!(res.is_ok());
            let val = cc_fs::read_sysfs(test_base_path.join("pwm1_auto_channels_temp"))
                .await
                .unwrap();
            assert_eq!(val.trim(), temp_channel_number.to_string());
        });
    }

    #[test]
    #[serial]
    fn apply_kraken3_curve_writes_expected_pwm_points() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            for i in 1..=POINT_LENGTH_NZXT_KRAKEN3 as usize {
                let name = format!("temp1_auto_point{i}_pwm");
                cc_fs::write(test_base_path.join(name), b"".to_vec())
                    .await
                    .unwrap();
            }
            let channel = HwmonChannelInfo {
                number: 1,
                caps: HwmonChannelCapabilities::FAN_WRITABLE,
                ..Default::default()
            };
            let pwms = vec![128u8; POINT_LENGTH_NZXT_KRAKEN3 as usize];

            let res = apply_kraken3_curve(
                test_base_path,
                channel.number,
                pwms.clone(),
                &DeviceIo::default(),
                &mut WriteRetryBudget::full(),
            )
            .await;

            assert!(res.is_ok());
            let p1 = cc_fs::read_sysfs(test_base_path.join("temp1_auto_point1_pwm"))
                .await
                .unwrap();
            let p20 = cc_fs::read_sysfs(test_base_path.join("temp1_auto_point20_pwm"))
                .await
                .unwrap();
            let p40 = cc_fs::read_sysfs(test_base_path.join("temp1_auto_point40_pwm"))
                .await
                .unwrap();
            assert_eq!(p1.trim(), "128");
            assert_eq!(p20.trim(), "128");
            assert_eq!(p40.trim(), "128");
        });
    }

    #[test]
    #[serial]
    fn is_temp_sel_success() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_temp_sel"), b"1".to_vec())
                .await
                .unwrap();
            cc_fs::write(test_base_path.join("pwm1_auto_point1_pwm"), b"1".to_vec())
                .await
                .unwrap();

            let result = is_temp_sel(test_base_path, 1);

            assert!(result);
        });
    }

    #[test]
    #[serial]
    fn is_temp_sel_missing_temp_sel() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_auto_point1_pwm"), b"1".to_vec())
                .await
                .unwrap();

            let result = is_temp_sel(test_base_path, 1);

            assert!(
                result.not(),
                "should return false when pwm_temp_sel is missing"
            );
        });
    }

    #[test]
    #[serial]
    fn is_temp_sel_missing_pwm_based() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm1_temp_sel"), b"1".to_vec())
                .await
                .unwrap();

            let result = is_temp_sel(test_base_path, 1);

            assert!(
                result.not(),
                "should return false when pwm_auto_point1_pwm is missing"
            );
        });
    }

    #[test]
    #[serial]
    fn set_pwm_auto_point_pwm_writes_expected_value() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm2_auto_point3_pwm"), b"".to_vec())
                .await
                .unwrap();

            let res = set_pwm_auto_point_pwm(
                test_base_path,
                2,
                3,
                150,
                &DeviceIo::default(),
                &mut WriteRetryBudget::full(),
            )
            .await;

            assert!(res.is_ok());
            let val = cc_fs::read_sysfs(test_base_path.join("pwm2_auto_point3_pwm"))
                .await
                .unwrap();
            assert_eq!(val.trim(), "150");
        });
    }

    #[test]
    #[serial]
    fn set_pwm_auto_point_temp_writes_expected_value() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("pwm3_auto_point2_temp"), b"".to_vec())
                .await
                .unwrap();

            let res = set_pwm_auto_point_temp(
                test_base_path,
                3,
                2,
                45_000,
                &DeviceIo::default(),
                &mut WriteRetryBudget::full(),
            )
            .await;

            assert!(res.is_ok());
            let val = cc_fs::read_sysfs(test_base_path.join("pwm3_auto_point2_temp"))
                .await
                .unwrap();
            assert_eq!(val.trim(), "45000");
        });
    }

    #[test]
    #[serial]
    fn set_temp_auto_point_pwm_writes_expected_value() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("temp2_auto_point1_pwm"), b"".to_vec())
                .await
                .unwrap();

            let res = set_temp_auto_point_pwm(
                test_base_path,
                2,
                1,
                200,
                &DeviceIo::default(),
                &mut WriteRetryBudget::full(),
            )
            .await;

            assert!(res.is_ok());
            let val = cc_fs::read_sysfs(test_base_path.join("temp2_auto_point1_pwm"))
                .await
                .unwrap();
            assert_eq!(val.trim(), "200");
        });
    }

    #[test]
    #[serial]
    fn set_temp_auto_point_temp_writes_expected_value() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let test_base_path = &ctx.test_base_path;
            cc_fs::write(test_base_path.join("temp3_auto_point4_temp"), b"".to_vec())
                .await
                .unwrap();

            let res = set_temp_auto_point_temp(
                test_base_path,
                3,
                4,
                60_000,
                &DeviceIo::default(),
                &mut WriteRetryBudget::full(),
            )
            .await;

            assert!(res.is_ok());
            let val = cc_fs::read_sysfs(test_base_path.join("temp3_auto_point4_temp"))
                .await
                .unwrap();
            assert_eq!(val.trim(), "60000");
        });
    }

    const CURVE: [(Temp, Duty); 2] = [(30., 20), (60., 100)];

    /// What `CURVE` puts in the files of a fan with two points of its own, in order.
    const PWM_CURVE_WRITES: [(&str, &str); 6] = [
        ("pwm1_enable", "1"),
        ("pwm1_auto_point1_pwm", "51"),
        ("pwm1_auto_point1_temp", "30000"),
        ("pwm1_auto_point2_pwm", "255"),
        ("pwm1_auto_point2_temp", "60000"),
        ("pwm1_enable", "2"),
    ];

    struct Applied {
        result: Result<()>,
        writes: Vec<(String, String)>,
        waited: Duration,
    }

    impl Applied {
        fn writes(&self) -> Vec<(&str, &str)> {
            self.writes
                .iter()
                .map(|(file, value)| (file.as_str(), value.as_str()))
                .collect()
        }

        /// The paused clock moves only for a backoff, but its timers round up to a millisecond.
        fn assert_waited_ms(&self, expected_ms: u128) {
            let waited_ms = self.waited.as_millis();
            assert!(waited_ms >= expected_ms, "waited {waited_ms} ms");
            assert!(waited_ms < expected_ms + 10, "waited {waited_ms} ms");
        }
    }

    /// `errno` gets the file name and which try of that value this is, and returns the refusal.
    fn apply_refusing(
        auto_curve: AutoCurveInfo,
        errno: impl Fn(&str, usize) -> Option<i32>,
    ) -> Applied {
        apply_while(auto_curve, |_, file, tried| errno(file, tried))
    }

    fn apply_while(
        auto_curve: AutoCurveInfo,
        errno: impl Fn(&DeviceIo, &str, usize) -> Option<i32>,
    ) -> Applied {
        rt::test_runtime(async {
            tokio::time::pause();
            let dir = tempfile::tempdir().unwrap();
            let fan = HwmonChannelInfo {
                number: 1,
                pwm_enable_default: Some(2),
                auto_curve,
                ..Default::default()
            };
            let temp = HwmonChannelInfo {
                number: 1,
                name: "temp1".to_string(),
                ..Default::default()
            };
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let mut tries: HashMap<(String, String), usize> = HashMap::new();
            let started = tokio::time::Instant::now();

            let result = recorder
                .serve_driver(
                    apply_curve(dir.path(), &fan, &CURVE, &temp, "nct6798", &io),
                    |path, value| {
                        let file = path.file_name().unwrap().to_str().unwrap();
                        let tried = tries
                            .entry((file.to_string(), value.to_string()))
                            .or_default();
                        *tried += 1;
                        match errno(&io, file, *tried) {
                            Some(errno) => Err(std::io::Error::from_raw_os_error(errno).into()),
                            None => Ok(()),
                        }
                    },
                )
                .await;

            let writes = recorder
                .writes()
                .iter()
                .map(|(path, value)| {
                    let file = path.file_name().unwrap().to_str().unwrap();
                    (file.to_string(), value.clone())
                })
                .collect();
            Applied {
                result,
                writes,
                waited: started.elapsed(),
            }
        })
    }

    fn two_pwm_points() -> AutoCurveInfo {
        AutoCurveInfo::PWM { point_length: 2 }
    }

    #[test]
    fn a_curve_point_refused_once_is_written_again() {
        let applied = apply_refusing(two_pwm_points(), |file, tried| {
            (file == "pwm1_auto_point1_temp" && tried == 1).then_some(libc::EBUSY)
        });

        assert!(applied.result.is_ok(), "{:?}", applied.result);
        let mut expected = PWM_CURVE_WRITES.to_vec();
        expected.insert(2, PWM_CURVE_WRITES[2]);
        assert_eq!(applied.writes(), expected);
        applied.assert_waited_ms(25);
    }

    #[test]
    fn four_short_refusals_fit_one_curve() {
        let refused = [
            "temp1_auto_point1_pwm",
            "temp1_auto_point1_temp",
            "temp1_auto_point2_pwm",
            "pwm1_auto_channels_temp",
        ];
        let auto_curve = AutoCurveInfo::Temp {
            temp_lengths: HashMap::from([("temp1".to_string(), 2)]),
        };

        let applied = apply_refusing(auto_curve, |file, tried| {
            (refused.contains(&file) && tried == 1).then_some(libc::EBUSY)
        });

        assert!(applied.result.is_ok(), "{:?}", applied.result);
        assert_eq!(
            applied.writes(),
            [
                ("pwm1_enable", "1"),
                ("temp1_auto_point1_pwm", "51"),
                ("temp1_auto_point1_pwm", "51"),
                ("temp1_auto_point1_temp", "30000"),
                ("temp1_auto_point1_temp", "30000"),
                ("temp1_auto_point2_pwm", "255"),
                ("temp1_auto_point2_pwm", "255"),
                ("temp1_auto_point2_temp", "60000"),
                ("pwm1_auto_channels_temp", "1"),
                ("pwm1_auto_channels_temp", "1"),
                ("pwm1_enable", "2"),
            ]
        );
        applied.assert_waited_ms(100);
    }

    #[test]
    fn a_curve_refused_at_every_point_stops_once_its_budget_is_spent() {
        let applied = apply_refusing(AutoCurveInfo::PWM { point_length: 40 }, |file, tried| {
            (file.contains("auto_point") && tried == 1).then_some(libc::EBUSY)
        });

        assert!(applied.result.is_err());
        // The mode, four points that took two tries each, and the fifth, refused for good.
        assert_eq!(applied.writes.len(), 1 + 4 * 2 + 1);
        assert_eq!(applied.writes()[9], ("pwm1_auto_point3_pwm", "255"));
        applied.assert_waited_ms(100);
    }

    #[test]
    fn a_curve_point_that_stays_refused_stops_the_curve() {
        let applied = apply_refusing(two_pwm_points(), |file, _| {
            (file == "pwm1_auto_point1_pwm").then_some(libc::EBUSY)
        });

        let message = applied.result.as_ref().unwrap_err().to_string();
        assert!(message.contains("after 3 tries"), "{message}");
        let point = PWM_CURVE_WRITES[1];
        assert_eq!(applied.writes(), [PWM_CURVE_WRITES[0], point, point, point]);
        applied.assert_waited_ms(100);
    }

    #[test]
    fn a_backoff_that_no_longer_fits_the_budget_is_not_waited() {
        let applied = apply_refusing(two_pwm_points(), |file, tried| match file {
            "pwm1_auto_point1_pwm" => (tried == 1).then_some(libc::EBUSY),
            "pwm1_auto_point1_temp" => Some(libc::EBUSY),
            _ => None,
        });

        assert!(applied.result.is_err());
        let [mode, pwm, temp, ..] = PWM_CURVE_WRITES;
        assert_eq!(applied.writes(), [mode, pwm, pwm, temp, temp]);
        // 25 ms each: the second point's 75 ms does not fit the 50 ms left.
        applied.assert_waited_ms(50);
    }

    #[test]
    fn the_modes_around_a_curve_do_not_spend_its_budget() {
        let applied = apply_refusing(two_pwm_points(), |file, tried| {
            let refusals = if file == "pwm1_enable" { 2 } else { 1 };
            (tried <= refusals).then_some(libc::EBUSY)
        });

        assert!(applied.result.is_ok(), "{:?}", applied.result);
        applied.assert_waited_ms(300);
    }

    #[test]
    fn a_curve_point_refused_as_invalid_is_not_written_again() {
        let applied = apply_refusing(two_pwm_points(), |file, _| {
            (file == "pwm1_auto_point1_pwm").then_some(libc::EINVAL)
        });

        assert!(applied.result.is_err());
        assert_eq!(applied.writes(), PWM_CURVE_WRITES[..2]);
        applied.assert_waited_ms(0);
    }

    #[test]
    fn a_curve_point_waiting_to_retry_gives_up_at_the_sleep_hand_back() {
        let applied = apply_while(two_pwm_points(), |io, file, tried| {
            if file == "pwm1_auto_point1_pwm" && tried == 1 {
                io.cancel_write_retries();
                return Some(libc::EBUSY);
            }
            None
        });

        assert!(applied.result.is_err());
        assert_eq!(applied.writes(), PWM_CURVE_WRITES[..2]);
    }
}

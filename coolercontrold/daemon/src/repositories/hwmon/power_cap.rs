// SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::cc_fs;
use crate::device::Watts;
use crate::repositories::cpu::CPU_POWER_NAME;
use crate::repositories::hwmon::device_io::DeviceIo;
use crate::repositories::hwmon::hwmon_repo::{HwmonChannelInfo, HwmonChannelType};
use anyhow::{Context, Result};
use glob::glob;
use log::{debug, info, trace};
use regex::Regex;
use std::path::{Path, PathBuf};

const GLOB_RAPL_ENERGY_PATH: &str = "/sys/class/powercap/intel-rapl:?/energy_uj";
const PATTERN_RAPL_ZONE_NUMBER: &str = r"/(?P<rapl>intel-rapl):(?P<number>\d+)";
const PATTERN_RAPL_PACKAGE_NUMBER: &str = r"^package-(?P<number>\d+)$";

/// Only the main zone is read: `intel-rapl:0` already sums its sub zones, `intel-rapl:0:0` and
/// on. See the [kernel docs](https://www.kernel.org/doc/html/next/power/powercap/powercap.html).
///
/// The zone reads go through the CPU device's worker: `energy_uj` is an MSR read, which takes an
/// IPI to the package.
pub async fn find_power_cap_paths(io: &DeviceIo) -> Result<Vec<HwmonChannelInfo>> {
    let mut power_cap_devices = Vec::new();
    let base_paths = glob(GLOB_RAPL_ENERGY_PATH)?
        .filter_map(Result::ok)
        .filter(|path| path.is_absolute())
        .map(|path| path.parent().unwrap().to_path_buf())
        .collect::<Vec<PathBuf>>();
    let regex_package_number = Regex::new(PATTERN_RAPL_PACKAGE_NUMBER)?;
    for path in base_paths {
        let rapl_name = get_rapl_name(&path, io).await;
        let Some(captures) = regex_package_number.captures(&rapl_name) else {
            debug!(
                "PowerCap driver Name at location: {} is not a package, skipping",
                path.display()
            );
            continue;
        };
        let package_number: u8 = captures
            .name("number")
            .context("Number Group should exist")?
            .as_str()
            .parse()?;
        if energy_is_not_usable(&path, io).await {
            continue;
        }
        power_cap_devices.push(HwmonChannelInfo {
            hwmon_type: HwmonChannelType::PowerCap,
            number: package_number,
            name: format!("power{package_number}"),
            label: Some(CPU_POWER_NAME.to_string()),
            ..Default::default()
        });
    }
    trace!("PowerCap channels detected: {power_cap_devices:?}");
    Ok(power_cap_devices)
}

/// `None` on read or parse failure, so callers can tell a failed read from a legitimate 0-joule
/// counter.
pub async fn extract_power_joule_counter(io: &DeviceIo, channel: &HwmonChannelInfo) -> Option<f64> {
    // Through its slot, so the counter keeps its descriptor across ticks like every other per-tick
    // attribute. The path is only built if detection never registered one.
    io.read_one(channel.read_slot.value, || {
        PathBuf::from(format!(
            "/sys/class/powercap/intel-rapl:{}/energy_uj",
            channel.number
        ))
    })
    .await
    .and_then(check_parsing_f64)
    .map(microjoules_to_joules)
    .ok()
}

/// A counter reset clamps to 0.
pub fn calculate_power_watts(joule_count: f64, previous_joule_count: f64, poll_rate: f64) -> Watts {
    (joule_count - previous_joule_count).max(0.) / poll_rate
}

/// On multi-CPU systems the name, often `package-0`, says which CPU this belongs to better than
/// the `RAPL` zone number.
async fn get_rapl_name(base_path: &Path, io: &DeviceIo) -> String {
    if let Ok(contents) = io.read_text(&base_path.join("name")).await {
        contents.trim().to_string()
    } else {
        let captures = Regex::new(PATTERN_RAPL_ZONE_NUMBER)
            .unwrap()
            .captures(base_path.to_str().unwrap())
            .unwrap();
        let zone_number = captures.name("number").unwrap().as_str().to_string();
        // Real zone numbers don't always match the package number, but this is only a fallback:
        let rapl_name = format!("package-{zone_number}");
        info!(
            "PowerCap driver at location: {} has no name set, using default: {rapl_name}",
            base_path.display()
        );
        rapl_name
    }
}

async fn energy_is_not_usable(base_path: &Path, io: &DeviceIo) -> bool {
    io.read_value(&base_path.join("energy_uj"))
        .await
        .and_then(check_parsing_f64)
        .map(microjoules_to_joules)
        .inspect_err(|err| {
            info!(
                "Error reading energy value from: {}/energy_uj - {err}",
                base_path.display()
            );
        })
        .is_err()
}

fn microjoules_to_joules(microjoules: f64) -> f64 {
    microjoules / 1_000_000.
}

#[allow(clippy::needless_pass_by_value)]
fn check_parsing_f64(value: cc_fs::SysfsValue) -> Result<f64> {
    value.parse()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repositories::hwmon::hwmon_repo::ChannelReadSlots;

    async fn read_counter(contents: Option<&str>) -> Option<f64> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("energy_uj");
        if let Some(contents) = contents {
            std::fs::write(&path, contents).unwrap();
        }
        let io = DeviceIo::default();
        io.install_registry(vec![path]).await.unwrap();
        let channel = HwmonChannelInfo {
            hwmon_type: HwmonChannelType::PowerCap,
            read_slot: ChannelReadSlots {
                value: Some(0),
                ..ChannelReadSlots::default()
            },
            ..HwmonChannelInfo::default()
        };
        extract_power_joule_counter(&io, &channel).await
    }

    #[test]
    fn a_valid_counter_reads_as_joules() {
        let joules = crate::rt::test_runtime(read_counter(Some("2500000\n")));
        assert!((joules.unwrap() - 2.5).abs() < f64::EPSILON);
    }

    #[test]
    fn a_garbage_counter_reads_as_none() {
        let joules = crate::rt::test_runtime(read_counter(Some("not_a_number\n")));
        assert_eq!(joules, None);
    }

    #[test]
    fn a_missing_counter_reads_as_none() {
        let joules = crate::rt::test_runtime(read_counter(None));
        assert_eq!(joules, None);
    }

    #[test]
    fn microjoules_to_joules_converts_correctly() {
        let joules = microjoules_to_joules(1_000_000.0);
        assert!((joules - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn check_parsing_f64_accepts_valid_number() {
        let parsed = check_parsing_f64(cc_fs::SysfsValue::from_bytes(b"1234567.0\n")).unwrap();
        assert!((parsed - 1_234_567.0).abs() < f64::EPSILON);
    }

    #[test]
    fn check_parsing_f64_rejects_garbage() {
        let parsed = check_parsing_f64(cc_fs::SysfsValue::from_bytes(b"not_a_number"));
        assert!(parsed.is_err());
    }

    #[test]
    fn calculate_power_watts_delta_over_poll_rate() {
        let watts = calculate_power_watts(15.0, 10.0, 1.0);
        assert!((watts - 5.0).abs() < f64::EPSILON);
    }

    #[test]
    fn calculate_power_watts_counter_reset_yields_zero() {
        // Clamped so downstream never sees a negative power reading.
        let watts = calculate_power_watts(1.0, 100.0, 1.0);
        assert!(watts.abs() < f64::EPSILON);
    }
}

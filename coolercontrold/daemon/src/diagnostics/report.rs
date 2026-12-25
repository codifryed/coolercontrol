// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Paste-ready hardware report.
//!
//! Reuses `fans::init_fans` and `support::diagnose_channel` rather
//! than re-deriving anything, so the report and the running daemon can never
//! disagree about a verdict.
//!
//! Nothing here reads a serial number, a UUID, or a hostname. The output is
//! meant to be pasted into a public support channel, so the identifying fields
//! are limited to board and BIOS, which is what actually narrows a diagnosis.

use crate::device::{ChannelName, Device, DeviceInfo, DeviceType};
use crate::diagnostics::support::{
    ChannelExclusion, ChannelVerdict, HardwareSupportController, HiddenHardware, HwmonExclusion,
    SystemFinding, SystemInfo,
};
use crate::repositories::hwmon::device_io::DeviceIo;
use crate::repositories::hwmon::hwmon_repo::{HwmonChannelInfo, HwmonChannelType, HwmonDriverInfo};
use crate::repositories::hwmon::{apple, devices, fans};
use crate::{cc_fs, rt, VERSION};
use log::warn;
use std::collections::HashMap;
use std::fmt::Write;
use std::future::Future;
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

const HWMON_CLASS_PATH: &str = "/sys/class/hwmon";

const TRIM_NOTICE: &str = "\n[trimmed, the full report has the rest]\n";

/// Discord's message limit: the client truncates past it, so the compact report is trimmed with a
/// pointer to the full one.
pub const COMPACT_CHARACTER_BUDGET: usize = 2000;

/// Room held back for the ```` ``` ```` fences the UI wraps the text in when
/// copying. Without a code block the column alignment collapses in Discord and
/// in every markdown editor, and a report trimmed to exactly the limit would
/// then overflow it by the length of the fences themselves.
const CODE_FENCE_RESERVE: usize = "```\n\n```".len();

const COMPACT_TRIM_TARGET: usize = COMPACT_CHARACTER_BUDGET - CODE_FENCE_RESERVE;

const _: () = assert!(COMPACT_TRIM_TARGET < COMPACT_CHARACTER_BUDGET);

/// Sized off the worst honest case measured: an Aquacomputer Octo answers each
/// `pwmN` over its own HID round trip at 200-400ms, so its eight channels cost
/// a legitimate 1.5-3s. Past this a driver is not slow, it is not answering.
const DEVICE_READ_BUDGET: Duration = Duration::from_secs(5);

/// Kept under the actor's own `GENERATE_TIMEOUT` so a machine with several
/// slow devices still returns a report naming them. The actor's notice is the
/// last resort and tells the user nothing about which device is at fault.
const REPORT_READ_BUDGET: Duration = Duration::from_secs(15);

const _: () = assert!(DEVICE_READ_BUDGET.as_millis() < REPORT_READ_BUDGET.as_millis());

/// Naming the device is the whole point: this is the line a maintainer needs,
/// and it is the one thing an all-or-nothing timeout cannot produce.
const UNRESPONSIVE_NOTE: &str = "did not answer in time, the driver may be stuck";

/// No space, so each `name=value` in the raw state stays one word.
const READ_ONLY_MARK: &str = "(read-only)";

struct ReportDevice {
    path: PathBuf,
    name: String,
    /// Resolved from `device/driver`. `None` for hwmon entries with no such
    /// link, such as USB and HID devices.
    driver: Option<String>,
    fans: Vec<HwmonChannelInfo>,
    /// Set when the running daemon deliberately left this device out. `None`
    /// from the standalone CLI, which has no daemon to ask and therefore says
    /// nothing rather than guessing.
    excluded: Option<HwmonExclusion>,
    /// Channels of this device the daemon dropped individually, by name. Empty
    /// for a device that was dropped whole: its channels were never reached.
    excluded_channels: HashMap<ChannelName, ChannelExclusion>,
    /// Set when the device ran out of read budget, which leaves `fans` empty
    /// for a reason that has nothing to do with the device having no fans.
    unresponsive: bool,
    /// What this device's attributes are read through: the repository's own worker for a device
    /// the daemon kept, a report worker otherwise.
    io: DeviceIo,
}

/// A worker for a device the daemon keeps none for, one per device and report. A driver that
/// stops answering then parks that worker alone, and the budget's timeout can fire, as it cannot
/// while a read holds the runtime the timer lives on.
fn report_io() -> DeviceIo {
    DeviceIo::isolated_or_inline("report", DEVICE_READ_BUDGET)
}

/// One budget spans every stage, so a device that stalls the scan cannot then
/// spend the full tree's time as well. Copied rather than borrowed: it is two
/// words and every stage reads it independently.
#[derive(Clone, Copy)]
struct ReadBudget {
    deadline: Instant,
}

impl ReadBudget {
    fn starting_now() -> Self {
        Self {
            deadline: Instant::now() + REPORT_READ_BUDGET,
        }
    }

    fn for_device(self) -> Option<Duration> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        Some(remaining.min(DEVICE_READ_BUDGET))
    }
}

/// `None` means the device did not answer in time, which every caller turns
/// into a line naming it. A driver that stops answering must cost the report
/// that one device and nothing else.
///
/// Only the awaited value reads are bounded, and they run on device workers
/// so the timeout can fire. `read_dir`, `exists` and `canonicalize` are
/// synchronous and cannot be interrupted, but they are served by the VFS rather
/// than by the device, so they do not wait on a bus.
async fn within_budget<T>(
    budget: ReadBudget,
    name: &str,
    path: &Path,
    work: impl Future<Output = T>,
) -> Option<T> {
    let Some(allowed) = budget.for_device() else {
        warn!(
            "Hardware report read budget was spent before reaching {name} at {}",
            path.display()
        );
        return None;
    };
    let Ok(value) = rt::timeout(allowed, work).await else {
        warn!(
            "Hardware report gave up on {name} at {} after {allowed:?}",
            path.display()
        );
        return None;
    };
    Some(value)
}

/// `detection` is what the *startup* probe found, retained rather than re-run:
/// module loading only happens at startup, so that run is the one that explains
/// an unbound chip, and reading a report must never poke I/O ports as a side
/// effect.
pub async fn generate(
    full: bool,
    detection: Option<&cc_detect::DetectionResults>,
    devices_other: &[DeviceSummary],
    hidden: &HiddenHardware,
    retained: &[Rc<HwmonDriverInfo>],
) -> String {
    let budget = ReadBudget::starting_now();
    let system_info = SystemInfo::read().await;
    let devices = if full {
        scan_hwmon(hidden, retained, budget, report_io).await
    } else {
        collect_retained(retained, hidden, budget, report_io).await
    };
    let mut report = String::with_capacity(if full { 8192 } else { COMPACT_CHARACTER_BUDGET });
    write_header(&mut report, &system_info);
    write_probe_summary(&mut report, detection, full, cc_detect::DETECTION_SUPPORTED);
    write_fan_summary(&mut report, &devices, budget).await;
    write_device_sections(&mut report, devices_other);
    let findings =
        HardwareSupportController::compute_findings(detection, cc_detect::DETECTION_SUPPORTED)
            .await;
    write_findings(
        &mut report,
        detection,
        cc_detect::DETECTION_SUPPORTED,
        findings.as_deref(),
    );
    if full {
        write_full_tree(&mut report, &devices, budget).await;
        return report;
    }
    trim_to_budget(report)
}

fn write_header(report: &mut String, system_info: &SystemInfo) {
    let _ = writeln!(report, "CoolerControl {VERSION} hardware report");
    let _ = writeln!(
        report,
        "Board    {} {}",
        blank_as_unknown(&system_info.board_vendor),
        blank_as_unknown(&system_info.board_name)
    );
    let _ = writeln!(
        report,
        "BIOS     {} {}",
        blank_as_unknown(&system_info.bios_vendor),
        blank_as_unknown(&system_info.bios_release)
    );
    let _ = writeln!(
        report,
        "Kernel   {} ({})",
        sysinfo::System::kernel_version().unwrap_or_else(|_| "unknown".to_string()),
        sysinfo::System::cpu_arch()
    );
}

/// `detection_supported` is passed in rather than read from
/// `cc_detect::DETECTION_SUPPORTED` so both branches are reachable in tests on
/// any host architecture.
fn write_probe_summary(
    report: &mut String,
    detection: Option<&cc_detect::DetectionResults>,
    full: bool,
    detection_supported: bool,
) {
    if detection_supported.not() {
        let _ = writeln!(report, "Probe    not supported on this architecture");
        return;
    }
    let Some(detection) = detection else {
        let _ = writeln!(report, "Probe    skipped (detection disabled)");
        return;
    };
    let environment = &detection.environment;
    let _ = writeln!(
        report,
        "Probe    {} chip(s), Secure Boot {}, container {}, /dev/port {}",
        detection.detected_chips.len(),
        on_off(environment.is_secure_boot),
        yes_no(environment.is_container),
        available_or_not(environment.has_dev_port)
    );
    for chip in &detection.detected_chips {
        // Address and device id mirror the startup detection log, so a chip
        // line in a pasted report can be matched against a pasted log.
        let _ = writeln!(
            report,
            "         {} at {} id:{} -> {} ({})",
            chip.name, chip.address, chip.device_id, chip.driver, chip.module_status
        );
        if shows_sensor_device_state(chip, full) {
            let _ = writeln!(
                report,
                "           base address {}, {}",
                chip.base_address,
                active_or_inactive(chip.active)
            );
        }
    }
    for probed in &detection.kernel_probed {
        let _ = writeln!(
            report,
            "         no probe -> {} ({})",
            probed.driver, probed.module_status
        );
    }
}

/// Controllable channels are collapsed to a count. Anything we cannot drive is
/// listed individually with its verdict and its raw state, because that is the
/// whole reason someone is pasting this into a support channel.
///
/// The raw state is deliberately limited to channels we cannot drive. Emitting
/// it for every channel is what `--full` is for, and doing so here would push
/// the compact report past the paste budget on an ordinary desktop. Restricted
/// this way it costs nothing on a healthy machine and a couple of lines on a
/// broken one, which removes a round trip for the common support case.
async fn write_fan_summary(report: &mut String, devices: &[ReportDevice], budget: ReadBudget) {
    let _ = writeln!(report, "\nHWMon Fan Channels");
    let mut any = false;
    for device in devices {
        if device.unresponsive {
            // Its `fans` is empty because the scan gave up, not because the
            // device has none. Skipping it here would hide the one device the
            // reader most needs to see.
            any = true;
            let _ = writeln!(
                report,
                "  {} [{}]  {UNRESPONSIVE_NOTE}",
                device.name,
                device.driver.as_deref().unwrap_or("no driver link")
            );
            continue;
        }
        if scan_is_safe(device.excluded).not() {
            // Listed but not inspected. Saying so beats omitting it, which
            // would read as the report having missed the device entirely.
            any = true;
            let _ = writeln!(
                report,
                "  {} [{}]  not scanned{}, see the Liquidctl section for its fans",
                device.name,
                device.driver.as_deref().unwrap_or("no driver link"),
                exclusion_suffix(device)
            );
            continue;
        }
        if device.fans.is_empty() {
            continue;
        }
        any = true;
        let controllable = device
            .fans
            .iter()
            .filter(|fan| verdict_for(device, fan).is_controllable())
            .count();
        let hidden_fans = device
            .fans
            .iter()
            .filter(|fan| device.excluded_channels.contains_key(&fan.name))
            .count();
        let _ = writeln!(
            report,
            "  {} [{}]  {} fan(s), {controllable} controllable{}{}",
            device.name,
            device.driver.as_deref().unwrap_or("no driver link"),
            device.fans.len(),
            hidden_channel_suffix(hidden_fans),
            exclusion_suffix(device)
        );
        // Built into its own string under the budget, so a device that stops
        // answering partway through cannot leave half a line in the report.
        match within_budget(budget, &device.name, &device.path, summary_notes(device)).await {
            Some(notes) => report.push_str(&notes),
            None => {
                let _ = writeln!(report, "    {UNRESPONSIVE_NOTE}");
            }
        }
    }
    if any.not() {
        let _ = writeln!(report, "  none found");
    }
}

async fn summary_notes(device: &ReportDevice) -> String {
    let mut notes = String::new();
    for fan in &device.fans {
        let verdict = verdict_for(device, fan);
        let hidden = device.excluded_channels.get(&fan.name).copied();
        // A hidden channel earns a line even when it is perfectly drivable:
        // that it is missing from the app is the whole point.
        if verdict.is_controllable() && hidden.is_none() {
            continue;
        }
        let _ = writeln!(
            notes,
            "    {}: {}",
            channel_title(fan),
            channel_notes(device, fan, verdict, hidden).await
        );
    }
    notes
}

/// Built by each repository from the daemon's live device list. Deliberately
/// has no field for a serial number or a device id: this ends up in a pasted
/// report, and liqctld's own payload carries a serial that must not travel
/// with it.
#[derive(Clone)]
pub struct DeviceSummary {
    pub device_type: DeviceType,
    pub name: String,
    /// False when the user has disabled the device. Disabled devices are
    /// deliberately still listed: "the app cannot see my cooler" and "I turned
    /// that cooler off" look identical in a support thread otherwise.
    pub enabled: bool,
    /// Kernel driver name or liquidctl driver class, whichever the repository
    /// knows.
    pub driver: Option<String>,
    /// The driver's own version: liquidctl's for liquidctl devices, the
    /// proprietary driver's for Nvidia.
    pub driver_version: Option<String>,
    /// Counted from the same `speed_options` the channel verdicts come from, so
    /// counts and verdicts can never disagree. Informational: these
    /// repositories have no sysfs-level evidence to back a stronger claim.
    pub fan_count: usize,
    pub controllable_fan_count: usize,
    pub firmware_version: Option<String>,
    /// True when the device is also exposed through a kernel hwmon driver, in
    /// which case it appears under the hwmon section as well.
    pub hwmon_backed: bool,
}

impl DeviceSummary {
    /// The parts every repository can answer, counts included.
    pub fn from_device(device: &Device, enabled: bool) -> Self {
        let (fan_count, controllable_fan_count) = Self::count_fans(&device.info);
        Self {
            device_type: device.d_type,
            name: device.name.clone(),
            enabled,
            driver: device.info.driver_info.name.clone(),
            driver_version: device.info.driver_info.version.clone(),
            fan_count,
            controllable_fan_count,
            firmware_version: None,
            hwmon_backed: false,
        }
    }

    /// A speed channel is one the daemon would drive if the driver allowed it;
    /// `fixed_enabled` is whether it actually can.
    fn count_fans(info: &DeviceInfo) -> (usize, usize) {
        let mut fans = 0;
        let mut controllable = 0;
        for channel_info in info.channels.values() {
            let Some(speed_options) = channel_info.speed_options() else {
                continue;
            };
            fans += 1;
            if speed_options.fixed_enabled {
                controllable += 1;
            }
        }
        (fans, controllable)
    }
}

/// Writes one section per non-hwmon repository, so the report accounts for
/// every fan on the machine rather than only the ones the kernel exposes.
///
/// Empty sections still print: "no service plugin devices" is an answer, a
/// missing heading is a question.
fn write_device_sections(report: &mut String, devices: &[DeviceSummary]) {
    for (heading, device_type) in [
        ("Liquidctl", DeviceType::Liquidctl),
        ("GPU", DeviceType::GPU),
        ("Service Plugins", DeviceType::ServicePlugin),
    ] {
        write_device_section(report, heading, device_type, devices);
    }
}

/// Taken from what each repository retained at startup, so generating a report
/// never re-enumerates devices and disabled ones are still listed.
fn write_device_section(
    report: &mut String,
    heading: &str,
    device_type: DeviceType,
    devices: &[DeviceSummary],
) {
    let _ = writeln!(report, "\n{heading}");
    let matching = devices
        .iter()
        .filter(|device| device.device_type == device_type)
        .collect::<Vec<_>>();
    if matching.is_empty() {
        let _ = writeln!(report, "  no devices");
        return;
    }
    for device in &matching {
        let _ = writeln!(
            report,
            "  {} [{}]{}{}  {} fan(s), {} controllable",
            device.name,
            device.driver.as_deref().unwrap_or("unknown driver"),
            if device.hwmon_backed {
                ", hwmon-backed"
            } else {
                ""
            },
            if device.enabled { "" } else { ", disabled" },
            device.fan_count,
            device.controllable_fan_count
        );
        if let Some(firmware) = device.firmware_version.as_deref() {
            let _ = writeln!(report, "    firmware {firmware}");
        }
    }
    // One tool or driver version serves the whole section, so it goes at the
    // foot rather than being repeated on every line.
    if let Some(version) = matching
        .iter()
        .find_map(|device| device.driver_version.as_deref())
    {
        let label = if device_type == DeviceType::Liquidctl {
            "liquidctl"
        } else {
            "driver"
        };
        let _ = writeln!(report, "  {label} {version}");
    }
}

/// See `write_probe_summary` for why `detection_supported` is a parameter.
/// `findings` come from `HardwareSupportController::compute_findings` for the same `detection`.
fn write_findings(
    report: &mut String,
    detection: Option<&cc_detect::DetectionResults>,
    detection_supported: bool,
    findings: Option<&[SystemFinding]>,
) {
    let _ = writeln!(report, "\nSystem findings");
    if detection_supported.not() {
        let _ = writeln!(report, "  detection unsupported on this architecture");
        return;
    }
    if detection.is_none() {
        let _ = writeln!(report, "  not determined (detection disabled)");
        return;
    }
    let Some(findings) = findings else {
        let _ = writeln!(report, "  not determined (findings could not be derived)");
        return;
    };
    if findings.is_empty() {
        let _ = writeln!(report, "  none");
        return;
    }
    for finding in findings {
        let _ = writeln!(report, "  {}", finding_label(finding));
    }
}

async fn write_full_tree(report: &mut String, devices: &[ReportDevice], budget: ReadBudget) {
    let _ = writeln!(report, "\nFull HWMon Tree");
    for device in devices {
        let _ = writeln!(
            report,
            "  {} [{}] at {}{}",
            device.name,
            device.driver.as_deref().unwrap_or("no driver link"),
            device.path.display(),
            exclusion_suffix(device)
        );
        if device.unresponsive {
            let _ = writeln!(report, "    {UNRESPONSIVE_NOTE}");
            continue;
        }
        // Built into its own string under the budget, so a driver that stops
        // answering partway through cannot leave half a line in the report.
        match within_budget(budget, &device.name, &device.path, channel_lines(device)).await {
            Some(lines) => report.push_str(&lines),
            None => {
                let _ = writeln!(report, "    {UNRESPONSIVE_NOTE}");
            }
        }
    }
}

async fn channel_lines(device: &ReportDevice) -> String {
    let mut lines = String::new();
    for fan in &device.fans {
        let verdict = verdict_for(device, fan);
        let state = raw_state(device, fan.number).await;
        let hidden = device
            .excluded_channels
            .get(&fan.name)
            .map_or_else(String::new, |reason| format!(" {}", reason.label()));
        let _ = writeln!(
            lines,
            "    {}: verdict={} {state} writable={} label={}{hidden}",
            fan.name,
            verdict_text(fan, verdict),
            fan.caps.is_fan_controllable(),
            fan.label.as_deref().unwrap_or("-")
        );
    }
    lines
}

/// The raw pwm state behind a verdict. `pwm_enable` in particular is the field
/// that distinguishes a driver-defined mode from a documented one, and it is
/// what a maintainer asks for first.
///
/// An Apple device adds its driver's own fan files, which carry that state there. A control
/// file its driver registered read-only is marked, and the module option that turns fan control
/// on is printed, since either can be why the fan cannot be driven.
async fn raw_state(device: &ReportDevice, number: u8) -> String {
    let base_path = &device.path;
    let apple_driver = apple::detect(&device.name, base_path);
    let read_only = apple_driver.map_or_else(Vec::new, |apple_driver| {
        apple_driver.read_only_control_files(base_path, number)
    });
    let mut files = vec![
        ("pwm", format!("pwm{number}")),
        ("pwm_enable", format!("pwm{number}_enable")),
        ("rpm", format!("fan{number}_input")),
    ];
    if let Some(apple_driver) = apple_driver {
        for suffix in apple_driver.fan_attribute_suffixes() {
            files.push((suffix, format!("fan{number}_{suffix}")));
        }
    }
    let mut state = String::with_capacity(files.len() * 16);
    for (label, file_name) in &files {
        let value = read_file(&device.io, &base_path.join(file_name)).await;
        let mark = if read_only.contains(file_name) {
            READ_ONLY_MARK
        } else {
            ""
        };
        let separator = if state.is_empty() { "" } else { " " };
        let _ = write!(state, "{separator}{label}={value}{mark}");
    }
    if let Some(param) = apple_driver.and_then(|driver| driver.fan_control_param(base_path)) {
        let value = read_file(&device.io, &param).await;
        let _ = write!(state, " fan_control={value}");
    }
    state
}

/// A missing or unreadable file is reported as absent rather than failing the report.
async fn read_file(io: &DeviceIo, path: &Path) -> String {
    io.read_text(path)
        .await
        .map_or_else(|_| "-".to_string(), |value| value.trim().to_string())
}

/// Eight headers all called `fanN` are indistinguishable in a pasted report,
/// and the label is what tells the user which one is the front intake.
fn channel_title(fan: &HwmonChannelInfo) -> String {
    match fan.label.as_deref() {
        Some(label) if label.trim().is_empty().not() => {
            format!("{} \"{}\"", fan.name, label.trim())
        }
        _ => fan.name.clone(),
    }
}

/// A hidden channel that is also uncontrollable says both, because fixing the second does not bring
/// it back.
async fn channel_notes(
    device: &ReportDevice,
    fan: &HwmonChannelInfo,
    verdict: ChannelVerdict,
    hidden: Option<ChannelExclusion>,
) -> String {
    let mut notes = Vec::with_capacity(2);
    if let Some(reason) = hidden {
        notes.push(reason.label().to_string());
    }
    if verdict.is_controllable().not() {
        notes.push(format!(
            "{} ({})",
            verdict_text(fan, verdict),
            raw_state(device, fan.number).await
        ));
    }
    notes.join(", ")
}

fn hidden_channels(
    hidden: &HiddenHardware,
    canonical: &Path,
) -> HashMap<ChannelName, ChannelExclusion> {
    hidden
        .channels
        .iter()
        .filter(|((path, _), _)| path == canonical)
        .map(|((_, channel_name), reason)| (channel_name.clone(), *reason))
        .collect()
}

/// Silent at zero, which is every ordinary machine.
fn hidden_channel_suffix(count: usize) -> String {
    if count == 0 {
        return String::new();
    }
    format!(", {count} hidden")
}

/// Safe for everything except a liquidctl duplicate and a device that did not answer at
/// startup. The first is one piece of hardware with another process actively
/// talking to it, and a read here can break its transfers. The second may still
/// be stuck in its driver, and each read would park another thread beside it.
/// Every other exclusion is a device nothing else is using, so inspecting it is
/// free and often the whole point.
fn scan_is_safe(excluded: Option<HwmonExclusion>) -> bool {
    match excluded {
        Some(HwmonExclusion::DuplicateOfLiquidctl | HwmonExclusion::Unanswered) => false,
        Some(
            HwmonExclusion::ServedByGpuRepository
            | HwmonExclusion::UserDisabled
            | HwmonExclusion::AllChannelsIgnored,
        )
        | None => true,
    }
}

/// The recorded path of the hwmon entry at `hwmon_path` when the daemon left it out for not
/// answering. Checked before any read, on the entry and on the `device` directory an old-style
/// driver keeps its attributes in, matched canonically as the daemon recorded them.
fn unanswered_entry(hidden: &HiddenHardware, hwmon_path: &Path) -> Option<PathBuf> {
    [hwmon_path.to_path_buf(), hwmon_path.join("device")]
        .into_iter()
        .filter_map(|dir| cc_fs::canonicalize(dir).ok())
        .find(|canonical| hidden.devices.get(canonical) == Some(&HwmonExclusion::Unanswered))
}

/// A device that did not answer at startup, listed as not answering without a read: no worker
/// is started for it, as a driver still stuck would park that one too. Named by its sysfs entry,
/// since its `name` is one of the reads it did not answer.
fn unanswered_device(path: &Path, hidden: &HiddenHardware) -> ReportDevice {
    let entry = if path.ends_with("device") {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    let name = entry.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    ReportDevice {
        path: path.to_path_buf(),
        name,
        driver: resolve_driver(path),
        fans: Vec::new(),
        excluded: Some(HwmonExclusion::Unanswered),
        excluded_channels: hidden_channels(hidden, path),
        unresponsive: true,
        // Never read: every stage skips an unresponsive device.
        io: DeviceIo::default(),
    }
}

/// Silent when the daemon kept the device, which is the common case: a marker
/// on every line would bury the few that matter.
fn exclusion_suffix(device: &ReportDevice) -> String {
    device
        .excluded
        .map_or_else(String::new, |reason| format!(", {}", reason.label()))
}

fn verdict_for(device: &ReportDevice, fan: &HwmonChannelInfo) -> ChannelVerdict {
    fans::diagnose_fan_channel(&device.name, fan, false).verdict
}

/// The repository already read every one of these files at startup and kept
/// the result, so a report that walks the tree again is repeating work, and on
/// a device that talks over a bus it is repeating work that can fail. `--full`
/// still walks everything; that is what it is for.
///
/// Two things still need reading, and only these:
///
/// - devices the daemon excluded, which are absent from the retained set by
///   definition, and are the ones a reader most wants explained;
/// - devices with an individually hidden channel, because the repository
///   filtered those channels out before retaining them, so the retained copy
///   cannot show what went missing.
///
/// `new_io` starts the worker for a device the daemon left out: `report_io`.
async fn collect_retained(
    retained: &[Rc<HwmonDriverInfo>],
    hidden: &HiddenHardware,
    budget: ReadBudget,
    new_io: fn() -> DeviceIo,
) -> Vec<ReportDevice> {
    let mut devices = Vec::with_capacity(retained.len() + hidden.devices.len());
    for driver in retained {
        let canonical = cc_fs::canonicalize(&driver.path).ok();
        let excluded_channels = canonical
            .as_ref()
            .map_or_else(HashMap::new, |canonical| hidden_channels(hidden, canonical));
        let scanned = if excluded_channels.is_empty() {
            Some(
                driver
                    .channels
                    .iter()
                    .filter(|channel| channel.hwmon_type == HwmonChannelType::Fan)
                    .cloned()
                    .collect(),
            )
        } else if driver.io.is_unreachable() {
            // Its worker already gave up on it; asking again would only wait out the budget.
            None
        } else {
            within_budget(
                budget,
                &driver.name,
                &driver.path,
                read_fans(&driver.path, &driver.name, &driver.io),
            )
            .await
        };
        devices.push(ReportDevice {
            path: driver.path.clone(),
            name: driver.name.clone(),
            driver: resolve_driver(&driver.path),
            unresponsive: scanned.is_none(),
            fans: scanned.unwrap_or_default(),
            excluded: None,
            excluded_channels,
            io: driver.io.clone(),
        });
    }
    for (path, reason) in &hidden.devices {
        if *reason == HwmonExclusion::Unanswered {
            devices.push(unanswered_device(path, hidden));
            continue;
        }
        let io = new_io();
        let Ok(name) = io.read_text(&path.join("name")).await else {
            continue;
        };
        let name = name.trim().to_string();
        let scanned = if scan_is_safe(Some(*reason)) {
            within_budget(budget, &name, path, read_fans(path, &name, &io)).await
        } else {
            Some(Vec::new())
        };
        devices.push(ReportDevice {
            path: path.clone(),
            name,
            driver: resolve_driver(path),
            unresponsive: scanned.is_none(),
            fans: scanned.unwrap_or_default(),
            excluded: Some(*reason),
            excluded_channels: hidden_channels(hidden, path),
            io,
        });
    }
    devices.sort_by_key(|device| (hwmon_index(&device.path), device.path.clone()));
    devices
}

/// Reads a device's fan channels with the exact same detection the daemon
/// uses, an Apple driver's own included, so a scanned device and a retained
/// one describe themselves alike.
///
/// Through `io`, a device worker: inline, a stalled driver would hold the main thread, and with it
/// every tick, until it answered.
async fn read_fans(path: &Path, name: &str, io: &DeviceIo) -> Vec<HwmonChannelInfo> {
    let kernel_driver = devices::get_device_driver_name(path);
    let fans = match apple::detect(name, path) {
        Some(apple_driver) => apple_driver.init_fans(path, io).await,
        None => fans::init_fans(path, name, kernel_driver.as_deref(), io).await,
    };
    // Quiet on an error: the daemon logged it when it started.
    fans.unwrap_or_default()
        .into_iter()
        .filter(|channel| channel.hwmon_type == HwmonChannelType::Fan)
        .collect()
}

/// A device the daemon kept is read through its own worker; `new_io` starts one for the rest.
async fn scan_hwmon(
    hidden: &HiddenHardware,
    retained: &[Rc<HwmonDriverInfo>],
    budget: ReadBudget,
    new_io: fn() -> DeviceIo,
) -> Vec<ReportDevice> {
    let mut devices = Vec::new();
    let Ok(entries) = cc_fs::read_dir(Path::new(HWMON_CLASS_PATH)) else {
        return devices;
    };
    let mut paths = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect::<Vec<_>>();
    // Numeric, not lexicographic: plain sorting puts hwmon10 before hwmon2,
    // which reads as a mistake in a report a human is scanning.
    paths.sort_by_key(|path| (hwmon_index(path), path.clone()));
    for hwmon_path in paths {
        if let Some(path) = unanswered_entry(hidden, &hwmon_path) {
            devices.push(unanswered_device(&path, hidden));
            continue;
        }
        let io = retained_io(retained, &hwmon_path).unwrap_or_else(new_io);
        let Some((path, name)) = attribute_dir(&hwmon_path, &io).await else {
            continue;
        };
        let driver = resolve_driver(&path);
        // Matched on the canonical path: the entries here are symlinks into
        // the bus tree, while the daemon recorded its own walk of it.
        let canonical = cc_fs::canonicalize(&path).ok();
        let excluded = canonical
            .as_ref()
            .and_then(|canonical| hidden.devices.get(canonical).copied());
        let excluded_channels = canonical
            .as_ref()
            .map_or_else(HashMap::new, |canonical| hidden_channels(hidden, canonical));
        // Reading a device liquidctl owns means two programs on one piece of
        // hardware. `corsairpsu` reads go out over USB HID to the PSU, so this
        // was both slow and enough to make liqctld's own transfers fail with
        // "possible conflict with another program". The daemon excluded the
        // device precisely so it would not be touched; the report has no
        // business overriding that, and the Liquidctl section already carries
        // its fan counts from the repository that actually drives it.
        let scanned = if scan_is_safe(excluded) {
            if io.is_unreachable() {
                None
            } else {
                within_budget(budget, &name, &path, read_fans(&path, &name, &io)).await
            }
        } else {
            Some(Vec::new())
        };
        devices.push(ReportDevice {
            path,
            name,
            driver,
            unresponsive: scanned.is_none(),
            fans: scanned.unwrap_or_default(),
            excluded,
            excluded_channels,
            io,
        });
    }
    devices
}

/// The worker of the retained device at `hwmon_path`, matched on the canonical path, as the
/// entries here are symlinks into the bus tree. An old-style driver keeps its attributes on the
/// parent device, which is the path the daemon kept for it.
fn retained_io(retained: &[Rc<HwmonDriverInfo>], hwmon_path: &Path) -> Option<DeviceIo> {
    let entry = cc_fs::canonicalize(hwmon_path).ok()?;
    let parent = cc_fs::canonicalize(hwmon_path.join("device")).ok();
    retained
        .iter()
        .find(|driver| {
            cc_fs::canonicalize(&driver.path).is_ok_and(|kept| {
                kept == entry || parent.as_ref().is_some_and(|parent| &kept == parent)
            })
        })
        .map(|driver| driver.io.clone())
}

/// The directory holding a hwmon entry's attributes, with the device's name.
///
/// Normally the entry itself. A driver on the old registration API, `applesmc`
/// before Linux 7.3 among them, keeps its name and attributes on the parent
/// device, which is where the daemon reads them too. Reading only the entry
/// leaves such a device out of the full report.
async fn attribute_dir(hwmon_path: &Path, io: &DeviceIo) -> Option<(PathBuf, String)> {
    for dir in [hwmon_path.to_path_buf(), hwmon_path.join("device")] {
        let Ok(name) = io.read_text(&dir.join("name")).await else {
            continue;
        };
        let name = name.trim();
        if name.is_empty().not() {
            return Some((dir, name.to_string()));
        }
    }
    None
}

/// The trailing number of a `hwmonN` directory, also for the `hwmonN/device`
/// that an old-style driver's attributes live in. Entries that do not match
/// sort last rather than being dropped, since a report should show what is
/// there.
fn hwmon_index(path: &Path) -> u32 {
    let entry = if path.ends_with("device") {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    entry
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("hwmon"))
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(u32::MAX)
}

/// The kernel driver bound to a device, from either of the paths the daemon
/// knows a device by: the hwmon entry, or the `device` directory inside it.
fn resolve_driver(base_path: &Path) -> Option<String> {
    let target = cc_fs::read_link(devices::device_path(base_path).join("driver")).ok()?;
    let driver = target.file_name()?.to_str()?;
    if driver.is_empty() {
        return None;
    }
    Some(driver.to_string())
}

/// Keeps the compact report pasteable. Trimming on a line boundary avoids
/// cutting a verdict in half, and the pointer to `--full` means the dropped
/// detail is still reachable.
fn trim_to_budget(report: String) -> String {
    if report.chars().count() <= COMPACT_TRIM_TARGET {
        return report;
    }
    let keep = COMPACT_TRIM_TARGET.saturating_sub(TRIM_NOTICE.chars().count());
    let mut trimmed = String::with_capacity(COMPACT_TRIM_TARGET);
    for line in report.lines() {
        if trimmed.chars().count() + line.chars().count() + 1 > keep {
            break;
        }
        trimmed.push_str(line);
        trimmed.push('\n');
    }
    trimmed.push_str(TRIM_NOTICE);
    trimmed
}

/// The verdict in the report's words. An Apple fan has no `pwmN`, so its read-only verdict
/// names the fan control, and the raw state beside it marks the read-only file or shows the
/// module option.
fn verdict_text(fan: &HwmonChannelInfo, verdict: ChannelVerdict) -> &'static str {
    if verdict == ChannelVerdict::PwmReadOnly && fan.caps.is_apple_smc_read_only() {
        return "fan control is read-only";
    }
    verdict_label(verdict)
}

fn verdict_label(verdict: ChannelVerdict) -> &'static str {
    match verdict {
        ChannelVerdict::Controllable => "controllable",
        ChannelVerdict::FirmwareOverride => "firmware override",
        ChannelVerdict::FamilyMayNeedOutOfTree => "no control, family may need out-of-tree driver",
        ChannelVerdict::NotSupportedByDriver => "the driver in use exposes no control",
        ChannelVerdict::NoPwm => "no pwm control exposed",
        ChannelVerdict::PwmReadOnly => "pwm is read-only",
        ChannelVerdict::IgnoresDuty => "accepts duty writes but does not respond",
        ChannelVerdict::Unverifiable => "no usable tachometer",
    }
}

/// The compact report stays inside the paste budget, so it keeps the sensor
/// device state only where the driver turned the chip down. An inactive chip
/// alone is no fault: nct6775 switches it on itself.
fn shows_sensor_device_state(chip: &cc_detect::DetectedChipInfo, full: bool) -> bool {
    if full {
        return true;
    }
    chip.module_status == cc_detect::module_loader::NO_DEVICE_STATUS
}

fn finding_label(finding: &SystemFinding) -> String {
    match finding {
        SystemFinding::NoDriverBound {
            chip_name,
            expected_driver,
        } => format!(
            "{chip_name}: detected, but no loaded driver serves it (expected {expected_driver})"
        ),
        SystemFinding::DriverFoundNoDevice { chip_name, driver } => {
            format!(
                "{chip_name}: detected, but the firmware left its sensors disabled, so {driver} \
                 could not use it"
            )
        }
        SystemFinding::ChipUnsupportedByDriver { chip_name, driver } => format!(
            "{chip_name}: detected, but the installed {driver} does not appear to support it \
             (a newer kernel or an out-of-tree driver may)"
        ),
        SystemFinding::Blacklisted { driver } => format!("{driver}: blacklisted, not loaded"),
        SystemFinding::SignatureRejected { driver } => {
            format!("{driver}: installed, module signature rejected by the kernel")
        }
        SystemFinding::BlockedByEnvironment { reason } => {
            format!("Super-I/O probe blocked: {reason:?}")
        }
        SystemFinding::DetectionUnsupported => {
            "Super-I/O detection unsupported on this architecture".to_string()
        }
    }
}

fn blank_as_unknown(value: &str) -> &str {
    if value.is_empty() {
        "unknown"
    } else {
        value
    }
}

fn on_off(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn available_or_not(value: bool) -> &'static str {
    if value {
        "available"
    } else {
        "unavailable"
    }
}

fn active_or_inactive(value: bool) -> &'static str {
    if value {
        "active"
    } else {
        "inactive"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repositories::hwmon::device_io::UNREACHABLE_AFTER_TIMEOUTS;
    use serial_test::serial;
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    /// Checked fenced: a report trimmed to exactly the limit would overflow once the UI wraps it in
    /// a code fence.
    #[test]
    fn compact_report_is_trimmed_to_the_paste_budget() {
        let oversized = "a line of hwmon detail\n".repeat(400);
        let trimmed = trim_to_budget(oversized);
        let fenced = format!("```\n{}\n```", trimmed.trim_end());
        assert!(
            fenced.chars().count() <= COMPACT_CHARACTER_BUDGET,
            "fenced report was {} chars",
            fenced.chars().count()
        );
        assert!(trimmed.contains(TRIM_NOTICE.trim()));
    }

    #[test]
    fn short_report_is_left_alone() {
        let report = "CoolerControl hardware report\nBoard    ACME X\n".to_string();
        assert_eq!(trim_to_budget(report.clone()), report);
    }

    #[test]
    fn every_verdict_has_a_label() {
        for verdict in [
            ChannelVerdict::Controllable,
            ChannelVerdict::FirmwareOverride,
            ChannelVerdict::FamilyMayNeedOutOfTree,
            ChannelVerdict::NotSupportedByDriver,
            ChannelVerdict::NoPwm,
            ChannelVerdict::PwmReadOnly,
            ChannelVerdict::IgnoresDuty,
            ChannelVerdict::Unverifiable,
        ] {
            assert!(verdict_label(verdict).is_empty().not());
        }
    }

    #[test]
    fn only_an_unsupported_chip_label_suggests_another_driver() {
        let chip_name = "ITE IT8613E Super IO Sensors".to_string();
        let driver = "it87".to_string();
        let unsupported = finding_label(&SystemFinding::ChipUnsupportedByDriver {
            chip_name: chip_name.clone(),
            driver: driver.clone(),
        });
        assert!(unsupported.contains("installed it87"), "{unsupported}");
        assert!(unsupported.contains("out-of-tree"), "{unsupported}");

        let disabled = finding_label(&SystemFinding::DriverFoundNoDevice { chip_name, driver });
        assert!(disabled.contains("firmware"), "{disabled}");
        assert!(disabled.contains("it87"), "{disabled}");
        assert!(disabled.contains("out-of-tree").not(), "{disabled}");
    }

    fn report_device(name: &str, excluded: Option<HwmonExclusion>) -> ReportDevice {
        ReportDevice {
            path: PathBuf::from(format!("/sys/class/hwmon/{name}")),
            name: name.to_string(),
            driver: Some(name.to_string()),
            fans: Vec::new(),
            excluded,
            excluded_channels: HashMap::new(),
            unresponsive: false,
            io: DeviceIo::default(),
        }
    }

    fn fan(name: &str, label: Option<&str>) -> HwmonChannelInfo {
        HwmonChannelInfo {
            name: name.to_string(),
            label: label.map(ToString::to_string),
            ..HwmonChannelInfo::default()
        }
    }

    #[test]
    fn channel_titles_carry_the_driver_label() {
        assert_eq!(
            channel_title(&fan("fan1", Some("PSU Fan"))),
            "fan1 \"PSU Fan\""
        );
        assert_eq!(channel_title(&fan("fan1", None)), "fan1");
        // A label of pure whitespace is no label; quoting it would add noise
        // that reads like a missing value.
        assert_eq!(channel_title(&fan("fan2", Some("  "))), "fan2");
    }

    #[test]
    fn hidden_channels_are_counted_and_explained() {
        assert_eq!(hidden_channel_suffix(2), ", 2 hidden");
        assert_eq!(hidden_channel_suffix(0), "");
        assert_eq!(
            ChannelExclusion::UserDisabled.label(),
            "hidden: disabled in settings"
        );
        assert_eq!(
            ChannelExclusion::IgnoredBySensorsConf.label(),
            "hidden: ignored by sensors.conf"
        );
    }

    #[test]
    fn hidden_hwmon_devices_say_why() {
        let hidden = report_device("corsairpsu", Some(HwmonExclusion::DuplicateOfLiquidctl));
        assert_eq!(exclusion_suffix(&hidden), ", handled by liquidctl");
    }

    /// amdgpu is dropped by the hwmon name blacklist only because the GPU repository owns it, so
    /// calling it hidden or unused would be false.
    #[test]
    fn a_device_served_elsewhere_is_neither_hidden_nor_unused() {
        for reason in [
            HwmonExclusion::ServedByGpuRepository,
            HwmonExclusion::DuplicateOfLiquidctl,
        ] {
            let suffix = exclusion_suffix(&report_device("amdgpu", Some(reason)));
            assert!(suffix.contains("handled by"), "{suffix}");
            assert!(suffix.contains("hidden").not(), "{suffix}");
            assert!(suffix.contains("not used").not(), "{suffix}");
        }
    }

    #[test]
    fn shown_hwmon_devices_carry_no_marker() {
        assert_eq!(exclusion_suffix(&report_device("nct6687", None)), "");
    }

    #[test]
    fn every_exclusion_has_a_label() {
        for reason in [
            HwmonExclusion::DuplicateOfLiquidctl,
            HwmonExclusion::ServedByGpuRepository,
            HwmonExclusion::UserDisabled,
            HwmonExclusion::AllChannelsIgnored,
            HwmonExclusion::Unanswered,
        ] {
            assert!(reason.label().is_empty().not(), "{reason:?} has no label");
        }
    }

    fn summary(device_type: DeviceType, name: &str, enabled: bool, fans: usize) -> DeviceSummary {
        DeviceSummary {
            device_type,
            name: name.to_string(),
            enabled,
            driver: Some("kraken2".to_string()),
            driver_version: Some("1.15.0".to_string()),
            fan_count: fans,
            controllable_fan_count: fans,
            firmware_version: Some("1.2.3".to_string()),
            hwmon_backed: false,
        }
    }

    #[test]
    fn disabled_devices_are_listed_and_marked() {
        let mut report = String::new();
        write_device_sections(
            &mut report,
            &[
                summary(DeviceType::Liquidctl, "NZXT Kraken", true, 2),
                summary(DeviceType::Liquidctl, "Old Pump", false, 1),
            ],
        );
        assert!(report.contains("Old Pump [kraken2], disabled"), "{report}");
        assert!(
            report.contains("NZXT Kraken [kraken2]  2 fan(s)"),
            "{report}"
        );
    }

    #[test]
    fn every_repository_reports_its_fan_counts() {
        let mut report = String::new();
        write_device_sections(
            &mut report,
            &[
                summary(DeviceType::Liquidctl, "NZXT Kraken", true, 2),
                summary(DeviceType::GPU, "RTX 4090", true, 1),
                summary(DeviceType::ServicePlugin, "My Plugin", true, 3),
            ],
        );
        for heading in ["Liquidctl", "GPU", "Service Plugins"] {
            assert!(report.contains(heading), "missing {heading}: {report}");
        }
        assert!(
            report.contains("RTX 4090 [kraken2]  1 fan(s), 1 controllable"),
            "{report}"
        );
        assert!(
            report.contains("My Plugin [kraken2]  3 fan(s), 3 controllable"),
            "{report}"
        );
    }

    #[cfg(feature = "gated-tests")]
    fn driver_info(name: &str, fans: &[&str]) -> Rc<HwmonDriverInfo> {
        Rc::new(HwmonDriverInfo {
            name: name.to_string(),
            path: PathBuf::from(format!("/sys/class/hwmon/{name}")),
            channels: fans
                .iter()
                .map(|fan| HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Fan,
                    name: (*fan).to_string(),
                    ..HwmonChannelInfo::default()
                })
                .collect(),
            ..HwmonDriverInfo::default()
        })
    }

    /// The retained path does not exist, so channels coming through prove nothing was read.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn retained_devices_are_not_re_read() {
        let retained = [driver_info("nct6687", &["fan1", "fan2"])];
        let devices = crate::rt::test_runtime(async {
            collect_retained(
                &retained,
                &HiddenHardware::default(),
                ReadBudget::starting_now(),
                DeviceIo::default,
            )
            .await
        });
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "nct6687");
        assert_eq!(devices[0].fans.len(), 2, "retained channels must survive");
    }

    /// The kept channel list names only fan1, so fan2 can come only from reading the device.
    #[test]
    #[serial]
    fn a_device_with_a_hidden_channel_is_re_read() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            seed_files(dir.path(), &[("fan1_input", "900"), ("fan2_input", "1200")]).await;
            let canonical = cc_fs::canonicalize(dir.path()).unwrap();
            let retained = [Rc::new(HwmonDriverInfo {
                name: "nct6687".to_string(),
                path: dir.path().to_path_buf(),
                channels: vec![HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Fan,
                    name: "fan1".to_string(),
                    ..HwmonChannelInfo::default()
                }],
                ..HwmonDriverInfo::default()
            })];
            let mut hidden = HiddenHardware::default();
            hidden.channels.insert(
                (canonical, "fan2".to_string()),
                ChannelExclusion::UserDisabled,
            );

            let devices = collect_retained(
                &retained,
                &hidden,
                ReadBudget::starting_now(),
                DeviceIo::default,
            )
            .await;

            assert_eq!(devices.len(), 1);
            assert!(devices[0].unresponsive.not());
            let fans: Vec<&str> = devices[0]
                .fans
                .iter()
                .map(|fan| fan.name.as_str())
                .collect();
            assert_eq!(fans, ["fan1", "fan2"]);
        });
    }

    /// The hidden channel forces the re-read; the worker is timed out to the unreachable threshold.
    #[test]
    fn an_unreachable_kept_device_is_reported_as_not_answering() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let canonical = cc_fs::canonicalize(dir.path()).unwrap();
            let (io, _rx) = DeviceIo::wedged_for_test(Duration::from_millis(5));
            for _ in 0..UNREACHABLE_AFTER_TIMEOUTS {
                let _ = io.read_value(&dir.path().join("fan1_input")).await;
            }
            assert!(io.is_unreachable());
            let retained = [Rc::new(HwmonDriverInfo {
                name: "nct6687".to_string(),
                path: dir.path().to_path_buf(),
                io,
                ..HwmonDriverInfo::default()
            })];
            let mut hidden = HiddenHardware::default();
            hidden.channels.insert(
                (canonical, "fan7".to_string()),
                ChannelExclusion::UserDisabled,
            );

            let devices = collect_retained(
                &retained,
                &hidden,
                ReadBudget::starting_now(),
                DeviceIo::default,
            )
            .await;

            assert_eq!(devices.len(), 1);
            assert!(devices[0].unresponsive);
            assert!(devices[0].fans.is_empty());
        });
    }

    #[test]
    fn an_unanswered_device_is_listed_without_a_worker() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("hwmon3");
        std::fs::create_dir(&entry).unwrap();
        let canonical = cc_fs::canonicalize(&entry).unwrap();
        let mut hidden = HiddenHardware::default();
        hidden
            .devices
            .insert(canonical.clone(), HwmonExclusion::Unanswered);
        let devices = crate::rt::test_runtime(async {
            collect_retained(&[], &hidden, ReadBudget::starting_now(), || -> DeviceIo {
                panic!("no worker may start for an unanswered device")
            })
            .await
        });
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "hwmon3");
        assert_eq!(devices[0].path, canonical);
        assert!(devices[0].unresponsive);
        assert!(devices[0].fans.is_empty());
        assert_eq!(devices[0].excluded, Some(HwmonExclusion::Unanswered));
    }

    #[test]
    fn the_full_scan_finds_an_unanswered_entry_before_reading() {
        let dir = tempfile::tempdir().unwrap();
        let entry = dir.path().join("hwmon4");
        std::fs::create_dir_all(entry.join("device")).unwrap();
        for recorded in [entry.clone(), entry.join("device")] {
            let canonical = cc_fs::canonicalize(&recorded).unwrap();
            let mut hidden = HiddenHardware::default();
            hidden
                .devices
                .insert(canonical.clone(), HwmonExclusion::Unanswered);
            assert_eq!(unanswered_entry(&hidden, &entry), Some(canonical.clone()));
            hidden
                .devices
                .insert(canonical, HwmonExclusion::UserDisabled);
            assert_eq!(unanswered_entry(&hidden, &entry), None);
        }
        assert_eq!(unanswered_entry(&HiddenHardware::default(), &entry), None);
    }

    #[test]
    fn a_device_liquidctl_owns_is_never_read() {
        assert!(scan_is_safe(Some(HwmonExclusion::DuplicateOfLiquidctl)).not());
        assert!(scan_is_safe(Some(HwmonExclusion::Unanswered)).not());
        assert!(scan_is_safe(None));
        for reason in [
            HwmonExclusion::ServedByGpuRepository,
            HwmonExclusion::UserDisabled,
            HwmonExclusion::AllChannelsIgnored,
        ] {
            assert!(
                scan_is_safe(Some(reason)),
                "{reason:?} should stay scannable"
            );
        }
    }

    #[test]
    fn an_unscanned_device_is_still_listed() {
        let device = report_device("corsairpsu", Some(HwmonExclusion::DuplicateOfLiquidctl));
        let mut report = String::new();
        crate::rt::test_runtime(async {
            write_fan_summary(
                &mut report,
                std::slice::from_ref(&device),
                ReadBudget::starting_now(),
            )
            .await;
        });
        assert!(report.contains("corsairpsu"), "{report}");
        assert!(report.contains("not scanned"), "{report}");
        assert!(report.contains("Liquidctl section"), "{report}");
    }

    #[test]
    fn a_repository_with_no_devices_says_so() {
        let mut report = String::new();
        write_device_sections(&mut report, &[]);
        assert_eq!(report.matches("no devices").count(), 3, "{report}");
    }

    /// A driver loaded without a probe is listed with its outcome, so a locked-down report explains
    /// why a chip appeared or did not.
    #[test]
    fn kernel_probed_drivers_are_listed() {
        let mut detection = cc_detect::DetectionResults::empty(cc_detect::EnvironmentInfo {
            is_container: false,
            is_secure_boot: true,
            has_dev_port: true,
        });
        detection.kernel_probed.push(cc_detect::KernelProbedDriver {
            driver: "nct6687".to_string(),
            module_status: "signature_rejected".to_string(),
        });
        let mut report = String::new();
        write_probe_summary(&mut report, Some(&detection), false, true);
        assert!(report.contains("Secure Boot on"), "{report}");
        assert!(
            report.contains("no probe -> nct6687 (signature_rejected)"),
            "{report}"
        );
    }

    fn detection_of_chip(chip: cc_detect::DetectedChipInfo) -> cc_detect::DetectionResults {
        let mut detection = cc_detect::DetectionResults::empty(cc_detect::EnvironmentInfo {
            is_container: false,
            is_secure_boot: false,
            has_dev_port: true,
        });
        detection.detected_chips.push(chip);
        detection
    }

    fn it8613e_chip(module_status: &str, active: bool) -> cc_detect::DetectedChipInfo {
        cc_detect::DetectedChipInfo {
            name: "ITE IT8613E Super IO Sensors".to_string(),
            driver: "it87".to_string(),
            address: "0x2E".to_string(),
            base_address: "0x0000".to_string(),
            device_id: "0x8613".to_string(),
            features: vec!["fan".to_string()],
            module_status: module_status.to_string(),
            active,
            firmware_disabled: active.not(),
        }
    }

    #[test]
    fn chip_lines_carry_address_and_device_id() {
        let detection = detection_of_chip(cc_detect::DetectedChipInfo {
            name: "Nuvoton NCT6687D-R eSIO".to_string(),
            driver: "nct6687".to_string(),
            address: "0x4E".to_string(),
            base_address: "0x0A20".to_string(),
            device_id: "0xD592".to_string(),
            features: vec!["fan".to_string()],
            module_status: "already_loaded".to_string(),
            active: true,
            firmware_disabled: false,
        });
        let mut compact = String::new();
        write_probe_summary(&mut compact, Some(&detection), false, true);
        assert!(
            compact.contains("Nuvoton NCT6687D-R eSIO at 0x4E id:0xD592 -> nct6687"),
            "unexpected chip line:\n{compact}"
        );
        assert!(compact.contains("base address").not());

        let mut full = String::new();
        write_probe_summary(&mut full, Some(&detection), true, true);
        assert!(full.contains("base address 0x0A20, active"), "{full}");
    }

    /// Issue 662: the compact report showed `no_device` with nothing to say why.
    #[test]
    fn compact_chip_line_shows_state_when_driver_found_no_device() {
        let detection = detection_of_chip(it8613e_chip("no_device", false));
        let mut compact = String::new();
        write_probe_summary(&mut compact, Some(&detection), false, true);
        assert!(
            compact.contains("base address 0x0000, inactive"),
            "{compact}"
        );
    }

    #[test]
    fn compact_chip_line_omits_state_of_a_chip_its_driver_took() {
        let detection = detection_of_chip(it8613e_chip("loaded", false));
        let mut compact = String::new();
        write_probe_summary(&mut compact, Some(&detection), false, true);
        assert!(compact.contains("base address").not(), "{compact}");
    }

    #[test]
    fn hwmon_devices_sort_numerically() {
        let mut paths = [
            PathBuf::from("/sys/class/hwmon/hwmon10"),
            PathBuf::from("/sys/class/hwmon/hwmon2"),
            PathBuf::from("/sys/class/hwmon/hwmon1"),
        ];
        paths.sort_by_key(|path| (hwmon_index(path), path.clone()));
        let order = paths
            .iter()
            .map(|path| hwmon_index(path))
            .collect::<Vec<_>>();
        assert_eq!(order, vec![1, 2, 10]);
    }

    #[test]
    fn unparseable_hwmon_name_sorts_last() {
        assert_eq!(hwmon_index(Path::new("/sys/class/hwmon/oddball")), u32::MAX);
    }

    /// `applesmc` before Linux 7.3 is known by its `hwmonN/device` directory.
    #[test]
    fn a_device_directory_sorts_by_its_hwmon_entry() {
        assert_eq!(hwmon_index(Path::new("/sys/class/hwmon/hwmon4/device")), 4);
    }

    async fn seed_files(dir: &Path, files: &[(&str, &str)]) {
        cc_fs::create_dir_all(dir).await.unwrap();
        for (file, value) in files {
            cc_fs::write(dir.join(file), value.as_bytes().to_vec())
                .await
                .unwrap();
        }
    }

    #[test]
    #[serial]
    fn a_device_named_on_its_parent_is_still_found() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let modern = base.join("hwmon1");
            let old_style = base.join("hwmon2");
            let nameless = base.join("hwmon3");
            seed_files(&modern, &[("name", "nct6798\n")]).await;
            seed_files(&old_style.join("device"), &[("name", "applesmc\n")]).await;
            seed_files(&nameless.join("device"), &[("fan1_input", "1200")]).await;

            let found_modern = attribute_dir(&modern, &DeviceIo::default()).await;
            let found_old_style = attribute_dir(&old_style, &DeviceIo::default()).await;
            let found_nameless = attribute_dir(&nameless, &DeviceIo::default()).await;

            assert_eq!(found_modern, Some((modern, "nct6798".to_string())));
            assert_eq!(
                found_old_style,
                Some((old_style.join("device"), "applesmc".to_string()))
            );
            assert_eq!(found_nameless, None);
        });
    }

    /// A retained `applesmc` device carries its `device` directory.
    #[test]
    #[serial]
    fn the_driver_resolves_from_the_entry_and_from_its_device_directory() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let entry = base.join("hwmon2");
            let driver_dir = base.join("drivers").join("applesmc");
            cc_fs::create_dir_all(&entry.join("device")).await.unwrap();
            cc_fs::create_dir_all(&driver_dir).await.unwrap();
            std::os::unix::fs::symlink(&driver_dir, entry.join("device").join("driver")).unwrap();

            let from_entry = resolve_driver(&entry);
            let from_device_dir = resolve_driver(&entry.join("device"));

            assert_eq!(from_entry.as_deref(), Some("applesmc"));
            assert_eq!(from_device_dir.as_deref(), Some("applesmc"));
        });
    }

    #[test]
    fn an_unreadable_device_has_no_fans() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let missing = tmp.path().join("missing");

            let apple_fans = read_fans(&missing, "applesmc", &DeviceIo::default()).await;
            let apple_silicon_fans =
                read_fans(&missing, "macsmc_hwmon", &DeviceIo::default()).await;
            let plain_fans = read_fans(&missing, "nct6798", &DeviceIo::default()).await;

            assert!(apple_fans.is_empty());
            assert!(apple_silicon_fans.is_empty());
            assert!(plain_fans.is_empty());
        });
    }

    /// Per driver a fan with one control file read-only, a fan locked by the module option alone,
    /// and an Intel fan with no mode file at all.
    #[test]
    #[serial]
    fn a_locked_apple_fan_names_its_read_only_file() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let limits = [
                ("fan1_input", "1500"),
                ("fan1_min", "1499"),
                ("fan1_max", "5348"),
            ];
            let cases: [(&str, &str, &[(&str, &str)], Option<&str>); 5] = [
                (
                    "silicon",
                    "macsmc_hwmon",
                    &[("fan1_target", "0")],
                    Some("fan1_target"),
                ),
                (
                    "silicon_option",
                    "macsmc_hwmon",
                    &[("fan1_target", "0")],
                    None,
                ),
                (
                    "intel",
                    "applesmc",
                    &[("fan1_output", "1500"), ("fan1_manual", "0")],
                    Some("fan1_manual"),
                ),
                (
                    "intel_7_3",
                    "applesmc",
                    &[("fan1_target", "1500"), ("pwm1_enable", "2")],
                    Some("pwm1_enable"),
                ),
                (
                    "intel_no_mode",
                    "applesmc",
                    &[("fan1_output", "1500")],
                    None,
                ),
            ];

            let option_dir = base.join("silicon_option/device/driver/module/parameters");
            seed_files(&option_dir, &[("fan_control", "N\n")]).await;

            let mut notes = Vec::with_capacity(cases.len());
            for (dir_name, name, files, read_only) in cases {
                let dir = base.join(dir_name);
                seed_files(&dir, &limits).await;
                seed_files(&dir, files).await;
                if let Some(file) = read_only {
                    cc_fs::set_permissions(dir.join(file), Permissions::from_mode(0o444))
                        .await
                        .unwrap();
                }
                let device = ReportDevice {
                    path: dir.clone(),
                    fans: read_fans(&dir, name, &DeviceIo::default()).await,
                    ..report_device(name, None)
                };
                notes.push(summary_notes(&device).await);
            }

            let expected = [
                "    fan1: fan control is read-only (pwm=- pwm_enable=- rpm=1500 \
                 target=0(read-only) min=1499 max=5348 fan_control=-)\n",
                "    fan1: fan control is read-only (pwm=- pwm_enable=- rpm=1500 target=0 \
                 min=1499 max=5348 fan_control=N)\n",
                "    fan1: fan control is read-only (pwm=- pwm_enable=- rpm=1500 output=1500 \
                 manual=0(read-only) min=1499 max=5348)\n",
                "    fan1: fan control is read-only (pwm=- pwm_enable=2(read-only) rpm=1500 \
                 target=1500 min=1499 max=5348)\n",
                "    fan1: the driver in use exposes no control (pwm=- pwm_enable=- rpm=1500 \
                 output=1500 manual=- min=1499 max=5348)\n",
            ];
            assert_eq!(notes, expected);
        });
    }

    /// The generic reader only knows `pwmN`, so it would report a working Apple fan as having no
    /// pwm.
    #[test]
    #[serial]
    fn an_apple_device_is_read_through_its_own_driver() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let intel = base.join("applesmc");
            let intel_7_3 = base.join("applesmc_7_3");
            let silicon = base.join("macsmc_hwmon");
            let plain = base.join("nct6798");
            let fan_files = [
                ("fan1_input", "3100"),
                ("fan1_min", "2000"),
                ("fan1_max", "6200"),
            ];
            seed_files(&intel, &fan_files).await;
            seed_files(&intel, &[("fan1_output", "3100"), ("fan1_manual", "1")]).await;
            seed_files(&intel_7_3, &fan_files).await;
            seed_files(&intel_7_3, &[("fan1_target", "3100"), ("pwm1_enable", "1")]).await;
            seed_files(&silicon, &fan_files).await;
            seed_files(&silicon, &[("fan1_target", "0")]).await;
            seed_files(&plain, &[("fan1_input", "900")]).await;

            let mut lines = Vec::with_capacity(4);
            for (dir, name) in [
                (&intel, "applesmc"),
                (&intel_7_3, "applesmc"),
                (&silicon, "macsmc_hwmon"),
                (&plain, "nct6798"),
            ] {
                let device = ReportDevice {
                    path: dir.clone(),
                    fans: read_fans(dir, name, &DeviceIo::default()).await,
                    ..report_device(name, None)
                };
                lines.push(channel_lines(&device).await);
            }

            let expected = [
                "fan1: verdict=controllable pwm=- pwm_enable=- rpm=3100 output=3100 manual=1 \
                 min=2000 max=6200 writable=true",
                "fan1: verdict=controllable pwm=- pwm_enable=1 rpm=3100 target=3100 min=2000 \
                 max=6200 writable=true",
                "fan1: verdict=controllable pwm=- pwm_enable=- rpm=3100 target=0 min=2000 \
                 max=6200 fan_control=- writable=true",
                "pwm=- pwm_enable=- rpm=900 writable=false",
            ];
            for (line, expected) in lines.iter().zip(expected) {
                assert!(line.contains(expected), "expected `{expected}` in:\n{line}");
            }
        });
    }

    /// Reporting NoDevPort when no probe ran would be a claim we cannot back.
    #[test]
    fn absent_detection_asserts_nothing_about_the_environment() {
        let mut report = String::new();
        write_probe_summary(&mut report, None, false, true);
        assert!(report.contains("skipped"));
        let mut findings = String::new();
        write_findings(&mut findings, None, true, None);
        assert!(findings.contains("not determined"));
        assert!(findings.contains("Secure Boot").not());
    }

    #[test]
    fn unreadable_machine_facts_are_not_reported_as_none() {
        let detection = cc_detect::DetectionResults::empty(cc_detect::EnvironmentInfo {
            is_container: false,
            is_secure_boot: false,
            has_dev_port: true,
        });
        let mut unreadable = String::new();
        write_findings(&mut unreadable, Some(&detection), true, None);
        assert!(
            unreadable.contains("not determined (findings could not be derived)"),
            "{unreadable}"
        );
        assert!(unreadable.contains("  none").not(), "{unreadable}");

        let mut empty = String::new();
        write_findings(&mut empty, Some(&detection), true, Some(&[]));
        assert!(empty.contains("  none"), "{empty}");
        assert!(empty.contains("not determined").not(), "{empty}");
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_fresh_budget_caps_each_device_at_its_own_limit() {
        let allowed = ReadBudget::starting_now()
            .for_device()
            .expect("a fresh budget has time left");
        assert_eq!(allowed, DEVICE_READ_BUDGET);
    }

    /// Otherwise the last devices scanned could overrun the actor's own timeout between them and
    /// lose the whole report.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_nearly_spent_budget_hands_out_only_what_is_left() {
        let budget = ReadBudget {
            deadline: Instant::now() + Duration::from_millis(200),
        };
        let allowed = budget.for_device().expect("200ms is still time");
        assert!(allowed <= Duration::from_millis(200), "allowed {allowed:?}");
        assert!(allowed < DEVICE_READ_BUDGET);
    }

    #[test]
    fn a_spent_budget_hands_out_nothing() {
        let budget = ReadBudget {
            deadline: Instant::now() - Duration::from_secs(1),
        };
        assert!(budget.for_device().is_none());
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn work_inside_the_budget_returns_its_value() {
        cc_fs::test_runtime(async {
            let budget = ReadBudget::starting_now();
            let value = within_budget(
                budget,
                "nct6687",
                Path::new("/sys/class/hwmon/hwmon0"),
                async { 42_u8 },
            )
            .await;
            assert_eq!(value, Some(42));
        });
    }

    /// The suite runs alongside and a preempted timer only fires late, so the bound is judged on
    /// the fastest of several attempts. Abandonment is not a timing claim, so every attempt must
    /// show it.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn work_past_the_budget_is_abandoned() {
        const ATTEMPTS: u32 = 5;
        cc_fs::test_runtime(async {
            let mut best = Duration::MAX;
            for _ in 0..ATTEMPTS {
                let budget = ReadBudget {
                    deadline: Instant::now() + Duration::from_millis(100),
                };
                let started = Instant::now();
                let value = within_budget(
                    budget,
                    "stuck",
                    Path::new("/sys/class/hwmon/hwmon0"),
                    async {
                        rt::sleep(Duration::from_secs(5)).await;
                        42_u8
                    },
                )
                .await;
                assert!(value.is_none(), "expected the read to be abandoned");
                best = best.min(started.elapsed());
            }
            assert!(
                best < Duration::from_secs(1),
                "gave up after {best:?} at best, which is not bounded"
            );
        });
    }

    #[test]
    #[serial]
    fn the_full_tree_names_a_device_that_did_not_answer() {
        cc_fs::test_runtime(async {
            let mut stuck = report_device("octo", None);
            stuck.unresponsive = true;
            let mut report = String::new();
            write_full_tree(&mut report, &[stuck], ReadBudget::starting_now()).await;
            assert!(report.contains("octo"));
            assert!(report.contains(UNRESPONSIVE_NOTE));
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_device_that_answered_carries_no_note() {
        cc_fs::test_runtime(async {
            let healthy = report_device("nct6687", None);
            let mut report = String::new();
            write_full_tree(&mut report, &[healthy], ReadBudget::starting_now()).await;
            assert!(report.contains("nct6687"));
            assert!(report.contains(UNRESPONSIVE_NOTE).not());
        });
    }

    #[test]
    #[serial]
    fn the_fan_summary_keeps_a_device_that_did_not_answer() {
        cc_fs::test_runtime(async {
            let mut stuck = report_device("octo", None);
            stuck.unresponsive = true;
            let mut report = String::new();
            write_fan_summary(&mut report, &[stuck], ReadBudget::starting_now()).await;
            assert!(report.contains("octo"));
            assert!(report.contains(UNRESPONSIVE_NOTE));
            assert!(report.contains("none found").not());
        });
    }

    /// Runs on every host, so the non-x86 path stays covered on x86 CI too.
    #[test]
    fn unsupported_architecture_reports_no_environment_claim() {
        let mut report = String::new();
        write_probe_summary(&mut report, None, false, false);
        assert!(report.contains("not supported on this architecture"));
        assert!(report.contains("skipped").not());

        let mut findings = String::new();
        write_findings(&mut findings, None, false, None);
        assert!(findings.contains("detection unsupported on this architecture"));
        assert!(findings.contains("Secure Boot").not());
        assert!(findings.contains("not determined").not());
    }
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The daemon asserts observations, the docs assert remedies. A finding may say
//! that another kind of driver could help, but nothing in this module names that
//! driver, a module parameter, or a command, so the guidance can never go stale
//! against the docs site.
//!
//! Two scopes, deliberately separate. A `ChannelVerdict` explains one fan
//! channel that hwmon already exposes. A `SystemFinding` explains a chip that
//! produced no hwmon channel at all, which is why it cannot be a channel
//! verdict: there is nothing to attach it to.

use crate::cc_fs;
use crate::device::{ChannelName, DeviceInfo, DeviceUID};
use crate::rt;
use log::{info, warn};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::repositories::hwmon::hwmon_repo::HwmonDriverInfo;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Every hwmon device appears here as a symlink regardless of which bus it lives on.
const HWMON_CLASS_PATH: &str = "/sys/class/hwmon";

/// Super-I/O families whose in-tree driver frequently lacks fan control that
/// an out-of-tree variant provides.
///
/// Matched against the hwmon `name` attribute, which is the *chip*, not the
/// module: the `it87` module presents as `it8728`, `it8686` and friends, so a
/// literal `it87` match would miss most of the family.
const OUT_OF_TREE_CANDIDATE_PREFIXES: [&str; 2] = ["nct6", "it8"];

/// Why a fan channel can or cannot be driven, from local evidence only.
///
/// `IgnoresDuty` and `Unverifiable` need a duty-response probe, which the
/// daemon does not run, so nothing reports them. They are reserved in the wire
/// shape so a probe can add them without changing the API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChannelVerdict {
    /// `pwmN` is present and writable and nothing has reclaimed it.
    Controllable,
    /// Manual mode was set and later read back as something else.
    FirmwareOverride,
    /// No writable control, on a family where an out-of-tree driver may help.
    FamilyMayNeedOutOfTree,
    /// The driver in use exposes no control for this channel. Reported by
    /// repositories that know only whether a channel is drivable, with no
    /// sysfs-level facts to back a more specific verdict.
    NotSupportedByDriver,
    /// The driver exposes no `pwmN` for this channel.
    NoPwm,
    /// `pwmN` exists but the driver cleared its write bit. A fan an Apple driver has locked gets
    /// this verdict too, without evidence.
    PwmReadOnly,
    /// Probe proved writes are accepted and the fan never responded.
    IgnoresDuty,
    /// No usable tachometer, so no probe can settle the question.
    Unverifiable,
}

impl ChannelVerdict {
    pub fn is_controllable(self) -> bool {
        matches!(self, Self::Controllable)
    }

    /// Whether this is a fact about the hardware that cannot change while the
    /// machine is running, as opposed to a condition that can clear.
    ///
    /// `FirmwareOverride` is deliberately *not* permanent: it is only
    /// observable after control was attempted, and it stops being true if the
    /// firmware stops reclaiming the channel. Grouping it with the permanent
    /// capabilities would misrepresent both.
    pub fn is_permanent_capability(self) -> bool {
        matches!(
            self,
            Self::Controllable
                | Self::FamilyMayNeedOutOfTree
                | Self::NotSupportedByDriver
                | Self::NoPwm
                | Self::PwmReadOnly
                | Self::IgnoresDuty
                | Self::Unverifiable
        )
    }
}

/// The raw facts a `ChannelVerdict` was computed from.
///
/// Carried alongside the verdict so every surface can show what was measured
/// rather than asking the user to trust a label.
///
/// The bools are four genuinely independent sysfs observations, not a state
/// machine that wants an enum: any combination of them can occur on real
/// hardware, and collapsing them would discard the evidence this type exists
/// to carry.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChannelEvidence {
    pub has_pwm: bool,
    pub pwm_writable: bool,
    pub has_rpm: bool,
    /// A missing `pwmN_enable` is not a defect. Drivers implement different
    /// feature sets; its absence usually means only that fan control cannot be
    /// handed back to the BIOS. It is evidence *against* `FirmwareOverride`,
    /// because there is no auto mode to revert to.
    pub has_pwm_enable: bool,
}

/// One channel's diagnosis: the verdict and the evidence behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChannelDiagnosis {
    pub verdict: ChannelVerdict,
    /// `None` when the reporting repository has no sysfs-level facts. Absent
    /// beats all-false: four zeroed booleans read as measurements that were
    /// never taken.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<ChannelEvidence>,
}

/// A diagnosis bound to the channel it describes, for the health snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChannelVerdictRef {
    pub device_uid: DeviceUID,
    pub channel_name: ChannelName,
    pub verdict: ChannelVerdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<ChannelEvidence>,
}

/// Stable ordering so a client rendering the snapshot does not see rows
/// shuffle between polls of an unordered map.
fn sort_key(reference: &ChannelVerdictRef) -> (&str, &str) {
    (&reference.device_uid, &reference.channel_name)
}

/// `firmware_override_observed` comes from the `pwm_enable` read-back and is
/// ignored unless the channel actually has a `pwm_enable` file.
pub fn diagnose_channel(
    evidence: ChannelEvidence,
    hwmon_name: &str,
    firmware_override_observed: bool,
) -> ChannelDiagnosis {
    debug_assert!(
        evidence.pwm_writable.not() || evidence.has_pwm,
        "a channel cannot have a writable pwm without having a pwm"
    );
    // No such rule ties pwm_enable to pwm: `has_pwm` means the pwm read, and a driver can
    // refuse that read while its pwm_enable stays readable, as corsair-psu does.
    let verdict = if evidence.has_pwm.not() {
        family_fallback(hwmon_name, ChannelVerdict::NoPwm)
    } else if evidence.pwm_writable.not() {
        family_fallback(hwmon_name, ChannelVerdict::PwmReadOnly)
    } else if firmware_override_observed && evidence.has_pwm_enable {
        ChannelVerdict::FirmwareOverride
    } else {
        ChannelVerdict::Controllable
    };
    ChannelDiagnosis {
        verdict,
        evidence: Some(evidence),
    }
}

/// Carries no evidence: liquidctl, GPU and plugin repositories
/// have no pwm file to inspect, and reporting hwmon's fields as false would
/// assert measurements nobody took.
pub fn diagnose_driver_channel(controllable: bool) -> ChannelDiagnosis {
    ChannelDiagnosis {
        verdict: if controllable {
            ChannelVerdict::Controllable
        } else {
            ChannelVerdict::NotSupportedByDriver
        },
        evidence: None,
    }
}

/// The diagnosis for a fan its driver has locked, where the control file is not a `pwmN`: the file
/// is read-only, or the driver's module option for fan control is off.
///
/// Carries no evidence, for the reason `diagnose_driver_channel` gives.
pub fn diagnose_read_only_driver_channel() -> ChannelDiagnosis {
    ChannelDiagnosis {
        verdict: ChannelVerdict::PwmReadOnly,
        evidence: None,
    }
}

/// Family guidance is evidence-gated, not identity-gated: it only ever
/// replaces a verdict that already established there is no writable control.
/// A board with eleven working fans and one locked header must not send the
/// user module-hunting.
fn family_fallback(hwmon_name: &str, otherwise: ChannelVerdict) -> ChannelVerdict {
    debug_assert!(
        otherwise.is_controllable().not(),
        "family guidance must only replace a no-control verdict"
    );
    if is_out_of_tree_candidate_family(hwmon_name) {
        ChannelVerdict::FamilyMayNeedOutOfTree
    } else {
        otherwise
    }
}

pub fn is_out_of_tree_candidate_family(hwmon_name: &str) -> bool {
    let name_lower = hwmon_name.to_ascii_lowercase();
    OUT_OF_TREE_CANDIDATE_PREFIXES
        .iter()
        .any(|prefix| name_lower.starts_with(prefix))
}

/// The report enumerates hwmon itself, so it sees devices the repository
/// dropped. Without this, a device deliberately left out and one that failed to
/// come up look identical in a pasted report.
///
/// Two different things live here, and the wording keeps them apart. Some of
/// these devices are gone from the app entirely; others are very much present,
/// just read through a repository that offers more than hwmon does. For that
/// second kind the sysfs files are read either way, so neither "hidden" nor
/// "not used" is true: all that differs is that the hwmon entry is not a
/// separate device in the app.
///
/// Not on the wire: this shapes a line of the text report, nothing more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwmonExclusion {
    /// A liquidctl device already covers this chip and duplicates are hidden.
    /// The liquidctl entry offers more features, so it wins. Still in the app.
    DuplicateOfLiquidctl,
    /// Excluded by name because the GPU repository serves it. Still in the
    /// app, and the same sysfs files are still read, just through that
    /// repository. Named for the GPU one because that is the only thing the
    /// hwmon name blacklist holds; a compile-time assertion beside the list
    /// keeps this honest if it ever gains an entry.
    ServedByGpuRepository,
    /// The user disabled the device in settings. Absent from the app.
    UserDisabled,
    /// The lm-sensors configuration ignores every channel it has. Absent from
    /// the app.
    AllChannelsIgnored,
    /// Reading its identity got no answer at startup, so it is absent from the
    /// app until the next start.
    Unanswered,
}

impl HwmonExclusion {
    /// Phrased for a report a user pastes into a support channel, so it says
    /// what happened rather than naming the internal rule.
    ///
    /// The first two take no prefix at all. Both the device and its sysfs
    /// files are still in use; only the standalone hwmon entry is absent, so
    /// "hidden" and "not used" would each assert something false. "hidden"
    /// belongs only where the device really is gone from the app.
    pub fn label(self) -> &'static str {
        match self {
            Self::DuplicateOfLiquidctl => "handled by liquidctl",
            Self::ServedByGpuRepository => "handled by the GPU repository",
            Self::UserDisabled => "hidden: disabled in settings",
            Self::AllChannelsIgnored => "hidden: every channel ignored by sensors.conf",
            Self::Unanswered => "hidden: did not answer at startup",
        }
    }
}

/// Separate from `HwmonExclusion` because the device is present either way:
/// the user sees most of a chip and wonders where the rest of it went, which
/// reads as a detection failure rather than as their own configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelExclusion {
    UserDisabled,
    IgnoredBySensorsConf,
}

impl ChannelExclusion {
    pub fn label(self) -> &'static str {
        match self {
            Self::UserDisabled => "hidden: disabled in settings",
            Self::IgnoredBySensorsConf => "hidden: ignored by sensors.conf",
        }
    }
}

/// Absent from the standalone CLI, which has no daemon to ask and therefore
/// says nothing rather than implying nothing is hidden.
#[derive(Debug, Clone, Default)]
pub struct HiddenHardware {
    pub devices: HashMap<PathBuf, HwmonExclusion>,
    pub channels: HashMap<(PathBuf, ChannelName), ChannelExclusion>,
}

/// Why the Super-I/O probe could not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentBlocker {
    SecureBoot,
    Container,
    NoDevPort,
}

impl EnvironmentBlocker {
    /// What stopped the probe, as a clause for a log line. States the
    /// observation only: what to do about it is for the docs.
    pub fn cause(self) -> &'static str {
        match self {
            Self::SecureBoot => "kernel lockdown (usually from Secure Boot) blocks I/O port access",
            Self::Container => "the daemon runs in a container",
            Self::NoDevPort => "/dev/port is not available",
        }
    }
}

/// A fact about the machine rather than about one channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SystemFinding {
    /// A chip was detected but no loaded driver serves its family.
    NoDriverBound {
        chip_name: String,
        expected_driver: String,
    },
    /// A chip was detected, but its driver could not use it because the
    /// firmware left the chip's sensor device inactive or without a base
    /// address.
    DriverFoundNoDevice { chip_name: String, driver: String },
    /// A chip was detected and the firmware set it up, but its driver still
    /// found no device. The installed version most likely does not know the
    /// chip, which a newer kernel or an out-of-tree driver may.
    ChipUnsupportedByDriver { chip_name: String, driver: String },
    /// modprobe refused because the driver is blacklisted.
    Blacklisted { driver: String },
    /// The kernel refused the driver's module signature, as it does under
    /// Secure Boot for a module signed with no enrolled key.
    SignatureRejected { driver: String },
    /// The probe could not run at all.
    BlockedByEnvironment { reason: EnvironmentBlocker },
    /// Not an `x86_64` target, so no probe was ever attempted. Distinct from
    /// `BlockedByEnvironment` because the stub reports `has_dev_port: false`
    /// on platforms where `/dev/port` is simply irrelevant, and reporting that
    /// as a blocker would be a claim we cannot back with an observation.
    DetectionUnsupported,
}

/// In-tree and out-of-tree drivers for the same chip have different module
/// names (`nct6683` in-tree versus `nct6687` out-of-tree), and the chip
/// database records the *expected* in-tree driver. Comparing exact names would
/// report a fully working board as having no driver bound.
fn driver_family(name: &str) -> String {
    let name_lower = name.to_ascii_lowercase();
    for prefix in OUT_OF_TREE_CANDIDATE_PREFIXES {
        if name_lower.starts_with(prefix) {
            return prefix.to_string();
        }
    }
    name_lower
}

fn is_chip_served(expected_driver: &str, bound_drivers: &HashSet<String>) -> bool {
    let expected_family = driver_family(expected_driver);
    bound_drivers
        .iter()
        .any(|bound| driver_family(bound) == expected_family)
}

pub struct DetectedChipRef<'a> {
    pub name: &'a str,
    pub driver: &'a str,
    pub module_status: &'a str,
    pub firmware_disabled: bool,
}

#[allow(clippy::struct_excessive_bools)] // Independent observations, not a state machine.
pub struct ProbeEnvironment {
    pub is_container: bool,
    pub is_secure_boot: bool,
    pub has_dev_port: bool,
    pub is_portable_chassis: bool,
    pub probe_ran: bool,
}

/// SMBIOS chassis types for portable machines: Portable, Laptop, Notebook,
/// Hand Held, Sub Notebook, Tablet, Convertible and Detachable.
const PORTABLE_CHASSIS_TYPES: [u8; 8] = [8, 9, 10, 11, 14, 30, 31, 32];

/// An unreadable or unknown value counts as not portable, which keeps any
/// blocked-probe finding rather than hiding it.
pub fn is_portable_chassis(chassis_type: &str) -> bool {
    chassis_type
        .trim()
        .parse::<u8>()
        .is_ok_and(|value| PORTABLE_CHASSIS_TYPES.contains(&value))
}

/// Blocking DMI read, for the blocking pool.
pub fn read_is_portable_chassis() -> bool {
    is_portable_chassis(&crate::logger::read_dmi_system_info("chassis_type"))
}

/// Shared by the health snapshot and the report so the two cannot disagree.
pub fn findings_from_detection(
    detection_supported: bool,
    results: &cc_detect::DetectionResults,
    bound_drivers: &HashSet<String>,
    is_portable_chassis: bool,
) -> Vec<SystemFinding> {
    let chips = results
        .detected_chips
        .iter()
        .map(|chip| DetectedChipRef {
            name: &chip.name,
            driver: &chip.driver,
            module_status: &chip.module_status,
            firmware_disabled: chip.firmware_disabled,
        })
        .collect::<Vec<_>>();
    let environment = ProbeEnvironment {
        is_container: results.environment.is_container,
        is_secure_boot: results.environment.is_secure_boot,
        has_dev_port: results.environment.has_dev_port,
        is_portable_chassis,
        probe_ran: results.probe_ran,
    };
    let mut findings = derive_system_findings(
        detection_supported,
        &chips,
        &results.blacklisted,
        &environment,
        bound_drivers,
    );
    if detection_supported.not() {
        assert!(matches!(
            findings.as_slice(),
            [SystemFinding::DetectionUnsupported]
        ));
        return findings;
    }
    apply_signature_rejections(&mut findings, &results.signature_rejected);
    assert!(findings.len() >= results.signature_rejected.len());
    findings
}

/// A refusal is the precise reason a chip went missing, so it replaces the
/// blocked-probe finding, which would only point at the probe.
fn apply_signature_rejections(findings: &mut Vec<SystemFinding>, signature_rejected: &[String]) {
    if signature_rejected.is_empty() {
        return;
    }
    let is_blocked =
        |finding: &SystemFinding| matches!(finding, SystemFinding::BlockedByEnvironment { .. });
    findings.retain(|finding| is_blocked(finding).not());
    assert!(findings.iter().any(is_blocked).not());
    findings.extend(
        signature_rejected
            .iter()
            .map(|driver| SystemFinding::SignatureRejected {
                driver: driver.clone(),
            }),
    );
    assert!(findings.iter().any(is_blocked).not());
}

/// `bound_drivers` must come from resolving each hwmon device's `device/driver`
/// symlink, not from the hwmon `name` attribute: `name` is the chip, and for
/// several families it does not match any module name.
pub fn derive_system_findings(
    detection_supported: bool,
    chips: &[DetectedChipRef<'_>],
    blacklisted: &[String],
    environment: &ProbeEnvironment,
    bound_drivers: &HashSet<String>,
) -> Vec<SystemFinding> {
    if detection_supported.not() {
        return vec![SystemFinding::DetectionUnsupported];
    }
    let mut findings = Vec::with_capacity(chips.len() + blacklisted.len() + 1);
    if let Some(reason) = environment_blocker(environment) {
        if blocked_probe_matters(environment, bound_drivers) {
            findings.push(SystemFinding::BlockedByEnvironment { reason });
        }
    }
    for driver in blacklisted {
        findings.push(SystemFinding::Blacklisted {
            driver: driver.clone(),
        });
    }
    for chip in chips {
        if is_chip_served(chip.driver, bound_drivers) {
            continue;
        }
        findings.push(unserved_chip_finding(chip));
    }
    findings
}

/// Drivers answer `ENODEV` both for a chip they do not know and for one the
/// firmware left off. The chip's own state is what tells the two apart.
fn unserved_chip_finding(chip: &DetectedChipRef<'_>) -> SystemFinding {
    let chip_name = chip.name.to_string();
    let driver = chip.driver.to_string();
    if chip.module_status != cc_detect::module_loader::NO_DEVICE_STATUS {
        return SystemFinding::NoDriverBound {
            chip_name,
            expected_driver: driver,
        };
    }
    if chip.firmware_disabled {
        return SystemFinding::DriverFoundNoDevice { chip_name, driver };
    }
    SystemFinding::ChipUnsupportedByDriver { chip_name, driver }
}

/// Whether a probe could have found something the machine does not already show.
///
/// A bound Super-I/O driver means the chip is served, and its channels carry
/// their own verdicts, including the out-of-tree one. Laptops usually keep
/// their fans behind an embedded controller instead. In both cases a blocked
/// probe explains nothing and only sends the user the wrong way.
fn blocked_probe_matters(environment: &ProbeEnvironment, bound_drivers: &HashSet<String>) -> bool {
    if environment.is_portable_chassis {
        return false;
    }
    let superio_drivers = cc_detect::chip_db::compiled_drivers();
    assert!(superio_drivers.is_empty().not());
    let superio_driver_bound = superio_drivers
        .iter()
        .any(|driver| is_chip_served(driver, bound_drivers));
    if superio_driver_bound {
        assert!(bound_drivers.is_empty().not());
    }
    superio_driver_bound.not()
}

/// Secure Boot outranks the other blockers because it is the cause users are
/// least likely to suspect: its kernel lockdown blocks the I/O port probe.
fn environment_blocker(environment: &ProbeEnvironment) -> Option<EnvironmentBlocker> {
    if environment.probe_ran {
        return None;
    }
    if environment.is_secure_boot {
        return Some(EnvironmentBlocker::SecureBoot);
    }
    if environment.is_container {
        return Some(EnvironmentBlocker::Container);
    }
    if environment.has_dev_port.not() {
        return Some(EnvironmentBlocker::NoDevPort);
    }
    None
}

/// The `<hwmon>/device/driver` symlink target basename is the module serving
/// the device. The hwmon `name` attribute is not used: it is the chip, and for
/// several families it matches no module name at all.
///
/// Devices with no such link (USB and HID hwmon entries among them) simply
/// contribute nothing, which is correct: they are not Super-I/O chips and
/// cannot satisfy a detected-chip lookup.
pub fn resolve_bound_drivers(hwmon_class_path: &Path) -> HashSet<String> {
    let mut bound = HashSet::new();
    let Ok(entries) = cc_fs::read_dir(hwmon_class_path) else {
        warn!(
            "Could not enumerate {} for bound driver resolution",
            hwmon_class_path.display()
        );
        return bound;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let driver_link = entry.path().join("device").join("driver");
        let Ok(target) = cc_fs::read_link(&driver_link) else {
            continue;
        };
        let Some(driver_name) = target.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if driver_name.is_empty() {
            continue;
        }
        bound.insert(driver_name.to_ascii_lowercase());
    }
    bound
}

/// Machine identity, used to pick the right docs anchor and for the report.
///
/// Deliberately excludes serials and UUIDs: this is destined for a report the
/// user pastes into a support channel.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct SystemInfo {
    pub board_vendor: String,
    pub board_name: String,
    pub board_version: String,
    pub bios_vendor: String,
    pub bios_release: String,
}

impl SystemInfo {
    /// Read on the blocking pool, so no sysfs read runs on the runtime thread.
    pub async fn read() -> Self {
        rt::spawn_blocking(Self::read_blocking)
            .await
            .unwrap_or_default()
    }

    pub fn read_blocking() -> Self {
        Self {
            board_vendor: crate::logger::read_dmi_system_info("board_vendor"),
            board_name: crate::logger::read_dmi_system_info("board_name"),
            board_version: crate::logger::read_dmi_system_info("board_version"),
            bios_vendor: crate::logger::read_dmi_system_info("bios_vendor"),
            bios_release: crate::logger::read_dmi_system_info("bios_release"),
        }
    }
}

/// Detection runs before the device repositories are initialized, and module
/// loading only happens at that point, so re-probing on demand would answer a
/// different question than the one the user is asking.
pub struct HardwareSupportController {
    pub system_info: SystemInfo,
    /// What the last detection run found, seeded at startup and replaced by an
    /// explicit `POST /detect`. That request is the only other point where
    /// module loading can happen, so leaving this frozen would keep reporting a
    /// chip as unbound after the user just loaded its driver.
    detection: RefCell<Option<cc_detect::DetectionResults>>,
    /// Whether this architecture has a Super-I/O bus to probe at all. Retained
    /// rather than read from `cc_detect::DETECTION_SUPPORTED` at each use so a
    /// test can exercise both branches on any host.
    detection_supported: bool,
    /// Derived from `detection` and the bound drivers, so it is recomputed
    /// whenever `detection` is replaced.
    system_findings: RefCell<Vec<SystemFinding>>,
    /// Keyed by `(device_uid, channel_name)`. Seeded when a repository
    /// initializes its channels and updated when a runtime observation, such
    /// as a firmware reclaim, changes a verdict.
    channel_diagnoses: RefCell<HashMap<(DeviceUID, ChannelName), ChannelDiagnosis>>,
    /// Every non-hwmon device found at startup, including ones the user has
    /// disabled. Retained here so the report never has to re-enumerate devices
    /// just to be generated.
    ///
    /// Keyed by device rather than appended: a repository that publishes twice
    /// (a re-initialization after sleep, say) must not double every row in the
    /// report.
    device_summaries: RefCell<HashMap<DeviceUID, crate::diagnostics::report::DeviceSummary>>,
    /// The hwmon channel information the repository built at startup, kept so
    /// the report can describe a device it already knows without walking sysfs
    /// a second time.
    hwmon_drivers: RefCell<Vec<Rc<HwmonDriverInfo>>>,
    /// hwmon devices and channels the daemon deliberately dropped, keyed by
    /// canonical path. Recorded where each decision is actually made rather
    /// than re-derived, so the report cannot disagree with what the daemon did.
    hidden_hardware: RefCell<HiddenHardware>,
}

impl HardwareSupportController {
    pub async fn init(
        detection: Option<cc_detect::DetectionResults>,
        detection_supported: bool,
    ) -> Self {
        let system_info = SystemInfo::read().await;
        let system_findings = Self::compute_findings(detection.as_ref(), detection_supported)
            .await
            .unwrap_or_default();
        Self {
            system_info,
            detection: RefCell::new(detection),
            detection_supported,
            system_findings: RefCell::new(system_findings),
            channel_diagnoses: RefCell::new(HashMap::new()),
            device_summaries: RefCell::new(HashMap::new()),
            hwmon_drivers: RefCell::new(Vec::new()),
            hidden_hardware: RefCell::new(HiddenHardware::default()),
        }
    }

    /// `None` means no probe was made.
    pub fn detection(&self) -> Option<cc_detect::DetectionResults> {
        self.detection.borrow().clone()
    }

    pub fn system_findings(&self) -> Vec<SystemFinding> {
        self.system_findings.borrow().clone()
    }

    /// Replaces the retained results after an explicit re-scan, and recomputes
    /// the findings from them so the health snapshot cannot keep asserting a
    /// driver is unbound after the same request loaded it.
    pub async fn refresh_detection(&self, results: cc_detect::DetectionResults) {
        let findings = Self::compute_findings(Some(&results), self.detection_supported)
            .await
            .unwrap_or_default();
        *self.detection.borrow_mut() = Some(results);
        *self.system_findings.borrow_mut() = findings;
    }

    /// Canonicalized on the way in because the report enumerates
    /// `/sys/class/hwmon`, whose entries are symlinks into the bus tree, while
    /// the repository walks its own paths. Both resolve to the same real path.
    pub fn record_excluded_hwmon(&self, path: &Path, reason: HwmonExclusion) {
        let Ok(canonical) = cc_fs::canonicalize(path) else {
            return;
        };
        self.hidden_hardware
            .borrow_mut()
            .devices
            .insert(canonical, reason);
    }

    pub fn record_excluded_channel(
        &self,
        path: &Path,
        channel_name: &str,
        reason: ChannelExclusion,
    ) {
        let Ok(canonical) = cc_fs::canonicalize(path) else {
            return;
        };
        self.hidden_hardware
            .borrow_mut()
            .channels
            .insert((canonical, channel_name.to_string()), reason);
    }

    pub fn hidden_hardware(&self) -> HiddenHardware {
        self.hidden_hardware.borrow().clone()
    }

    /// For a channel whose repository has no sysfs-level facts.
    pub fn record_driver_channel(&self, device_uid: &str, channel_name: &str, controllable: bool) {
        self.record_channel_diagnosis(
            device_uid,
            channel_name,
            diagnose_driver_channel(controllable),
        );
    }

    /// For repositories whose only fact is `SpeedOptions::fixed_enabled`.
    /// hwmon does not use this: it has real sysfs evidence and publishes a
    /// specific verdict per channel instead.
    pub fn record_device_channels(&self, device_uid: &str, info: &DeviceInfo) {
        for (channel_name, channel_info) in &info.channels {
            let Some(speed_options) = channel_info.speed_options() else {
                continue;
            };
            self.record_driver_channel(device_uid, channel_name, speed_options.fixed_enabled);
        }
    }

    pub fn record_device_summary(
        &self,
        device_uid: &str,
        summary: crate::diagnostics::report::DeviceSummary,
    ) {
        self.device_summaries
            .borrow_mut()
            .insert(device_uid.to_string(), summary);
    }

    /// Sorted by name so a report generated twice reads the same way; an
    /// unordered map would shuffle the rows between runs.
    pub fn device_summaries(&self) -> Vec<crate::diagnostics::report::DeviceSummary> {
        let mut summaries = self
            .device_summaries
            .borrow()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        summaries.sort_by(|a, b| a.name.cmp(&b.name));
        summaries
    }

    /// The repository has already read every one of these files; re-reading
    /// them to print a report is work the daemon does not need to repeat, and
    /// on a device that talks over a bus it is work that can go wrong.
    pub fn record_hwmon_driver(&self, driver: Rc<HwmonDriverInfo>) {
        self.hwmon_drivers.borrow_mut().push(driver);
    }

    pub fn hwmon_drivers(&self) -> Vec<Rc<HwmonDriverInfo>> {
        self.hwmon_drivers.borrow().clone()
    }

    pub fn record_channel_diagnosis(
        &self,
        device_uid: &str,
        channel_name: &str,
        diagnosis: ChannelDiagnosis,
    ) {
        self.channel_diagnoses.borrow_mut().insert(
            (device_uid.to_string(), channel_name.to_string()),
            diagnosis,
        );
    }

    /// Kept separate because a verdict is a fact about hardware while a
    /// firmware reclaim is a current state, and presenting them together would
    /// misrepresent both. Channels we can drive are omitted from both lists:
    /// there is nothing to report about hardware that works.
    pub fn partitioned_verdicts(&self) -> (Vec<ChannelVerdictRef>, Vec<ChannelVerdictRef>) {
        let diagnoses = self.channel_diagnoses.borrow();
        let mut permanent = Vec::with_capacity(diagnoses.len());
        let mut current = Vec::new();
        for ((device_uid, channel_name), diagnosis) in diagnoses.iter() {
            if diagnosis.verdict.is_controllable() {
                continue;
            }
            let reference = ChannelVerdictRef {
                device_uid: device_uid.clone(),
                channel_name: channel_name.clone(),
                verdict: diagnosis.verdict,
                evidence: diagnosis.evidence.clone(),
            };
            if diagnosis.verdict.is_permanent_capability() {
                permanent.push(reference);
            } else {
                current.push(reference);
            }
        }
        permanent.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
        current.sort_by(|a, b| sort_key(a).cmp(&sort_key(b)));
        (permanent, current)
    }

    /// `None` detection means the probe was switched off by config or
    /// environment, which is not an observation and therefore yields no
    /// findings. `None` when the bound drivers could not be resolved, which
    /// the report tells apart from an empty list.
    pub(crate) async fn compute_findings(
        detection: Option<&cc_detect::DetectionResults>,
        detection_supported: bool,
    ) -> Option<Vec<SystemFinding>> {
        if detection_supported.not() {
            return Some(vec![SystemFinding::DetectionUnsupported]);
        }
        let Some(results) = detection else {
            return Some(Vec::new());
        };
        // Sysfs walks belong on the blocking pool.
        let resolved = rt::spawn_blocking(|| {
            (
                resolve_bound_drivers(Path::new(HWMON_CLASS_PATH)),
                read_is_portable_chassis(),
            )
        })
        .await;
        let Ok((bound_drivers, is_portable_chassis)) = resolved else {
            // An empty set would report every detected chip as unbound, so report nothing.
            warn!("Could not resolve the bound hwmon drivers; no hardware findings this time");
            return None;
        };
        Some(findings_from_detection(
            true,
            results,
            &bound_drivers,
            is_portable_chassis,
        ))
    }

    /// Secure Boot silently defeats module loading, so the findings are worth
    /// a startup log line.
    pub fn log_findings(&self) {
        if self.has_actionable_finding() {
            self.log_machine_context();
        }
        for finding in self.system_findings.borrow().iter() {
            match finding {
                SystemFinding::NoDriverBound {
                    chip_name,
                    expected_driver,
                } => warn!(
                    "Hardware support: {chip_name} was detected but no loaded driver serves it \
                     (expected something like {expected_driver})"
                ),
                SystemFinding::DriverFoundNoDevice { chip_name, driver } => warn!(
                    "Hardware support: {chip_name} was detected, but the firmware left its \
                     sensors disabled, so driver {driver} could not use it"
                ),
                SystemFinding::ChipUnsupportedByDriver { chip_name, driver } => warn!(
                    "Hardware support: {chip_name} was detected, but the installed {driver} \
                     driver does not appear to support it. A newer kernel or an out-of-tree \
                     driver may."
                ),
                SystemFinding::Blacklisted { driver } => {
                    warn!("Hardware support: driver {driver} is blacklisted and was not loaded");
                }
                SystemFinding::SignatureRejected { driver } => warn!(
                    "Hardware support: driver {driver} is installed, but the kernel rejected \
                     its module signature, so it was not loaded"
                ),
                SystemFinding::BlockedByEnvironment { reason } => warn!(
                    "Hardware support: Super-I/O chips could not be probed because {} and no \
                     Super-I/O driver is loaded, so a chip that needs one will not be found",
                    reason.cause()
                ),
                SystemFinding::DetectionUnsupported => {
                    info!("Hardware support: Super-I/O detection is x86_64 only");
                }
            }
        }
    }

    /// `DetectionUnsupported` is a statement about the build, not a problem
    /// with the machine, so it does not warrant dumping board context.
    fn has_actionable_finding(&self) -> bool {
        self.system_findings
            .borrow()
            .iter()
            .any(|finding| matches!(finding, SystemFinding::DetectionUnsupported).not())
    }

    /// The board and chip count are what a maintainer needs first when reading
    /// a log alongside a support question.
    fn log_machine_context(&self) {
        let SystemInfo {
            board_vendor,
            board_name,
            bios_vendor,
            bios_release,
            ..
        } = &self.system_info;
        info!(
            "Hardware support: board {board_vendor} {board_name}, BIOS {bios_vendor} \
             {bios_release}"
        );
        if let Some(detection) = self.detection.borrow().as_ref() {
            info!(
                "Hardware support: {} Super-I/O chip(s) detected",
                detection.detected_chips.len()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(feature = "gated-tests")]
    fn refreshed_detection_recomputes_the_findings() {
        crate::cc_fs::test_runtime(async {
            let controller = HardwareSupportController::init(None, true).await;
            assert!(controller.system_findings().is_empty());

            controller
                .refresh_detection(cc_detect::DetectionResults {
                    detected_chips: vec![cc_detect::DetectedChipInfo {
                        name: "CC-TEST-CHIP".to_string(),
                        driver: "cc_test_no_such_driver".to_string(),
                        address: "0x4e".to_string(),
                        base_address: "0x4e".to_string(),
                        device_id: "0xd592".to_string(),
                        features: Vec::new(),
                        module_status: "detection_only".to_string(),
                        active: true,
                        firmware_disabled: false,
                    }],
                    blacklisted: Vec::new(),
                    signature_rejected: Vec::new(),
                    kernel_probed: Vec::new(),
                    environment: cc_detect::EnvironmentInfo {
                        is_container: false,
                        is_secure_boot: false,
                        has_dev_port: true,
                    },
                    probe_ran: true,
                })
                .await;

            let findings = controller.system_findings();
            assert_eq!(findings.len(), 1, "expected exactly one finding");
            assert!(matches!(
                &findings[0],
                SystemFinding::NoDriverBound { chip_name, .. } if chip_name == "CC-TEST-CHIP"
            ));
            assert!(controller.detection().is_some());
        });
    }

    /// Runs on every host, so the non-x86 branch stays covered on x86 CI too.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn unsupported_architecture_yields_only_the_unsupported_finding() {
        crate::cc_fs::test_runtime(async {
            let controller = HardwareSupportController::init(None, false).await;
            assert_eq!(
                controller.system_findings(),
                vec![SystemFinding::DetectionUnsupported]
            );

            controller
                .refresh_detection(cc_detect::DetectionResults {
                    detected_chips: vec![cc_detect::DetectedChipInfo {
                        name: "CC-TEST-CHIP".to_string(),
                        driver: "cc_test_no_such_driver".to_string(),
                        address: "0x4e".to_string(),
                        base_address: "0x4e".to_string(),
                        device_id: "0xd592".to_string(),
                        features: Vec::new(),
                        module_status: "detection_only".to_string(),
                        active: true,
                        firmware_disabled: false,
                    }],
                    blacklisted: Vec::new(),
                    signature_rejected: Vec::new(),
                    kernel_probed: Vec::new(),
                    environment: cc_detect::EnvironmentInfo {
                        is_container: false,
                        is_secure_boot: false,
                        has_dev_port: true,
                    },
                    probe_ran: true,
                })
                .await;

            assert_eq!(
                controller.system_findings(),
                vec![SystemFinding::DetectionUnsupported],
                "an unsupported arch must not derive findings from a re-scan"
            );
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn recorded_driver_channels_become_verdicts() {
        crate::cc_fs::test_runtime(async {
            let controller = HardwareSupportController::init(None, true).await;
            let mut info = DeviceInfo::default();
            info.channels.insert(
                "fan1".to_string(),
                crate::device::ChannelInfo {
                    label: None,
                    kind: crate::device::ChannelKind::Speed(crate::device::SpeedOptions {
                        fixed_enabled: true,
                        ..Default::default()
                    }),
                },
            );
            info.channels.insert(
                "fan2".to_string(),
                crate::device::ChannelInfo {
                    label: None,
                    kind: crate::device::ChannelKind::Speed(crate::device::SpeedOptions {
                        fixed_enabled: false,
                        ..Default::default()
                    }),
                },
            );
            info.channels.insert(
                "led1".to_string(),
                crate::device::ChannelInfo {
                    label: None,
                    kind: crate::device::ChannelKind::Lighting(Vec::new()),
                },
            );

            controller.record_device_channels("gpu-uid", &info);

            let (permanent, current) = controller.partitioned_verdicts();
            assert!(current.is_empty(), "unexpected current-state verdicts");
            // Only the undrivable speed channel: the drivable one has nothing
            // to report and the lighting channel has no speed options at all.
            assert_eq!(permanent.len(), 1);
            assert_eq!(permanent[0].channel_name, "fan2");
            assert_eq!(permanent[0].verdict, ChannelVerdict::NotSupportedByDriver);
            // No sysfs was read, so no evidence may be claimed.
            assert!(permanent[0].evidence.is_none());
        });
    }

    #[test]
    fn drivable_driver_channel_is_controllable() {
        let diagnosis = diagnose_driver_channel(true);
        assert_eq!(diagnosis.verdict, ChannelVerdict::Controllable);
        assert!(diagnosis.verdict.is_controllable());
        assert!(diagnosis.evidence.is_none());
    }

    fn evidence(has_pwm: bool, pwm_writable: bool, has_pwm_enable: bool) -> ChannelEvidence {
        ChannelEvidence {
            has_pwm,
            pwm_writable,
            has_rpm: true,
            has_pwm_enable,
        }
    }

    #[test]
    fn writable_pwm_is_controllable() {
        let diagnosis = diagnose_channel(evidence(true, true, true), "nct6687", false);
        assert_eq!(diagnosis.verdict, ChannelVerdict::Controllable);
    }

    #[test]
    fn missing_pwm_enable_is_not_a_defect() {
        let diagnosis = diagnose_channel(evidence(true, true, false), "some_driver", false);
        assert_eq!(diagnosis.verdict, ChannelVerdict::Controllable);
    }

    #[test]
    fn override_requires_pwm_enable_to_exist() {
        let with_file = diagnose_channel(evidence(true, true, true), "some_driver", true);
        assert_eq!(with_file.verdict, ChannelVerdict::FirmwareOverride);
        let without_file = diagnose_channel(evidence(true, true, false), "some_driver", true);
        assert_eq!(without_file.verdict, ChannelVerdict::Controllable);
    }

    #[test]
    fn no_control_on_unknown_family_reports_mechanism() {
        let no_pwm = diagnose_channel(evidence(false, false, false), "some_driver", false);
        assert_eq!(no_pwm.verdict, ChannelVerdict::NoPwm);
        let read_only = diagnose_channel(evidence(true, false, false), "some_driver", false);
        assert_eq!(read_only.verdict, ChannelVerdict::PwmReadOnly);
    }

    /// A driver can refuse the pwm read while pwm_enable stays readable. That is hardware
    /// data, not a broken invariant, so it reports no pwm rather than panicking a debug build.
    #[test]
    fn refused_pwm_with_pwm_enable_reports_no_pwm() {
        let diagnosis = diagnose_channel(evidence(false, false, true), "corsairpsu", true);
        assert_eq!(diagnosis.verdict, ChannelVerdict::NoPwm);
    }

    #[test]
    fn family_guidance_is_evidence_gated() {
        let locked = diagnose_channel(evidence(true, false, false), "nct6798", false);
        assert_eq!(locked.verdict, ChannelVerdict::FamilyMayNeedOutOfTree);
        let working = diagnose_channel(evidence(true, true, true), "nct6798", false);
        assert_eq!(working.verdict, ChannelVerdict::Controllable);
    }

    #[test]
    fn it87_family_matches_chip_names() {
        assert!(is_out_of_tree_candidate_family("it8728"));
        assert!(is_out_of_tree_candidate_family("it8686"));
        assert!(is_out_of_tree_candidate_family("nct6683"));
        assert!(is_out_of_tree_candidate_family("NCT6687"));
        assert!(is_out_of_tree_candidate_family("k10temp").not());
        assert!(is_out_of_tree_candidate_family("amdgpu").not());
    }

    /// The chip database maps NCT6687D to the in-tree nct6683, but a working
    /// board may be served by the out-of-tree nct6687. Reporting NoDriverBound
    /// there would tell a user with working fans to go load kernel modules.
    #[test]
    fn out_of_tree_driver_counts_as_bound() {
        let chips = [DetectedChipRef {
            name: "Nuvoton NCT6687D eSIO",
            driver: "nct6683",
            module_status: "loaded",
            firmware_disabled: false,
        }];
        let bound = HashSet::from(["nct6687".to_string()]);
        let findings = derive_system_findings(true, &chips, &[], &clear_environment(), &bound);
        assert!(
            findings.is_empty(),
            "expected no findings, got {findings:?}"
        );
    }

    #[test]
    fn unserved_chip_reports_no_driver_bound() {
        let chips = [DetectedChipRef {
            name: "ITE IT8728F Super IO Sensors",
            driver: "it87",
            module_status: "loaded",
            firmware_disabled: false,
        }];
        let bound = HashSet::from(["k10temp".to_string()]);
        let findings = derive_system_findings(true, &chips, &[], &clear_environment(), &bound);
        assert_eq!(
            findings,
            vec![SystemFinding::NoDriverBound {
                chip_name: "ITE IT8728F Super IO Sensors".to_string(),
                expected_driver: "it87".to_string(),
            }]
        );
    }

    /// Issue 662: in-tree it87 before Linux 7.4 does not know the IT8613E and
    /// answers as if there were no chip, while the out-of-tree it87 serves it.
    #[test]
    fn no_device_on_an_enabled_chip_reports_an_unsupported_chip() {
        assert_eq!(
            findings_of_refused_it8613e(false),
            vec![SystemFinding::ChipUnsupportedByDriver {
                chip_name: "ITE IT8613E Super IO Sensors".to_string(),
                driver: "it87".to_string(),
            }]
        );
    }

    #[test]
    fn no_device_on_a_firmware_disabled_chip_reports_no_device() {
        assert_eq!(
            findings_of_refused_it8613e(true),
            vec![SystemFinding::DriverFoundNoDevice {
                chip_name: "ITE IT8613E Super IO Sensors".to_string(),
                driver: "it87".to_string(),
            }]
        );
    }

    fn findings_of_refused_it8613e(firmware_disabled: bool) -> Vec<SystemFinding> {
        let chips = [DetectedChipRef {
            name: "ITE IT8613E Super IO Sensors",
            driver: "it87",
            module_status: "no_device",
            firmware_disabled,
        }];
        let bound = HashSet::from(["k10temp".to_string()]);
        derive_system_findings(true, &chips, &[], &clear_environment(), &bound)
    }

    #[test]
    fn served_chip_reports_nothing_whatever_its_module_status() {
        let chips = [DetectedChipRef {
            name: "ITE IT8613E Super IO Sensors",
            driver: "it87",
            module_status: "no_device",
            firmware_disabled: false,
        }];
        let bound = HashSet::from(["it87".to_string()]);
        let findings = derive_system_findings(true, &chips, &[], &clear_environment(), &bound);
        assert!(
            findings.is_empty(),
            "expected no findings, got {findings:?}"
        );
    }

    /// On non-x86_64 the stub reports has_dev_port: false, which is not an
    /// observation. Reporting it as a blocker would fire on every ARM board.
    #[test]
    fn unsupported_detection_never_reports_blockers() {
        let environment = ProbeEnvironment {
            has_dev_port: false,
            ..clear_environment()
        };
        let findings = derive_system_findings(false, &[], &[], &environment, &HashSet::new());
        assert_eq!(findings, vec![SystemFinding::DetectionUnsupported]);
    }

    #[test]
    fn secure_boot_outranks_other_blockers() {
        let environment = ProbeEnvironment {
            is_container: true,
            is_secure_boot: true,
            has_dev_port: false,
            is_portable_chassis: false,
            probe_ran: false,
        };
        let findings = derive_system_findings(true, &[], &[], &environment, &HashSet::new());
        assert_eq!(
            findings,
            vec![SystemFinding::BlockedByEnvironment {
                reason: EnvironmentBlocker::SecureBoot
            }]
        );
    }

    #[test]
    fn container_blocks_only_a_probe_that_did_not_run() {
        let mut results = cc_detect::DetectionResults::empty(cc_detect::EnvironmentInfo {
            is_container: true,
            is_secure_boot: false,
            has_dev_port: true,
        });
        let bound = HashSet::new();
        assert_eq!(
            findings_from_detection(true, &results, &bound, false),
            vec![SystemFinding::BlockedByEnvironment {
                reason: EnvironmentBlocker::Container
            }]
        );

        results.probe_ran = true;
        assert!(findings_from_detection(true, &results, &bound, false).is_empty());
    }

    /// The bound in-tree case is the MSI and ASUS one: its channels already
    /// carry the out-of-tree verdict.
    #[test]
    fn bound_superio_driver_silences_a_blocked_probe() {
        let environment = secure_boot_environment();
        let unrelated = HashSet::from(["k10temp".to_string(), "amdgpu".to_string()]);
        assert_eq!(
            derive_system_findings(true, &[], &[], &environment, &unrelated),
            vec![SystemFinding::BlockedByEnvironment {
                reason: EnvironmentBlocker::SecureBoot
            }]
        );
        for superio_driver in ["nct6683", "nct6687", "nct6775", "it87", "f71882fg"] {
            let bound = HashSet::from(["k10temp".to_string(), superio_driver.to_string()]);
            let findings = derive_system_findings(true, &[], &[], &environment, &bound);
            assert!(findings.is_empty(), "{superio_driver}: {findings:?}");
        }
    }

    /// Blacklisted drivers are still reported on the laptop: the gate covers
    /// only the blocked probe.
    #[test]
    fn portable_chassis_silences_a_blocked_probe() {
        let desktop = secure_boot_environment();
        let laptop = ProbeEnvironment {
            is_portable_chassis: true,
            ..secure_boot_environment()
        };
        let bound = HashSet::new();
        assert_eq!(
            derive_system_findings(true, &[], &[], &desktop, &bound).len(),
            1
        );
        assert!(derive_system_findings(true, &[], &[], &laptop, &bound).is_empty());
        let blacklisted = vec!["it87".to_string()];
        assert_eq!(
            derive_system_findings(true, &[], &blacklisted, &laptop, &bound),
            vec![SystemFinding::Blacklisted {
                driver: "it87".to_string()
            }]
        );
    }

    #[test]
    fn signature_rejection_replaces_the_blocked_probe() {
        let mut results = cc_detect::DetectionResults::empty(cc_detect::EnvironmentInfo {
            is_container: false,
            is_secure_boot: true,
            has_dev_port: true,
        });
        let bound = HashSet::from(["k10temp".to_string()]);
        assert_eq!(
            findings_from_detection(true, &results, &bound, false),
            vec![SystemFinding::BlockedByEnvironment {
                reason: EnvironmentBlocker::SecureBoot
            }]
        );

        results.blacklisted.push("it87".to_string());
        results.signature_rejected.push("nct6687".to_string());
        assert_eq!(
            findings_from_detection(true, &results, &bound, false),
            vec![
                SystemFinding::Blacklisted {
                    driver: "it87".to_string()
                },
                SystemFinding::SignatureRejected {
                    driver: "nct6687".to_string()
                },
            ]
        );
    }

    #[test]
    fn unsupported_detection_ignores_signature_rejections() {
        let mut results = cc_detect::DetectionResults::empty(cc_detect::EnvironmentInfo {
            is_container: false,
            is_secure_boot: false,
            has_dev_port: false,
        });
        results.signature_rejected.push("nct6687".to_string());
        assert_eq!(
            findings_from_detection(false, &results, &HashSet::new(), false),
            vec![SystemFinding::DetectionUnsupported]
        );
    }

    /// The trailing newline is the one sysfs adds.
    #[test]
    fn portable_chassis_types_are_recognized() {
        for portable in ["8", "9", "10\n", "14", "31", "32"] {
            assert!(is_portable_chassis(portable), "{portable:?}");
        }
        for not_portable in ["3", "4", "35", "", "laptop", "-9", "900"] {
            assert!(is_portable_chassis(not_portable).not(), "{not_portable:?}");
        }
    }

    #[test]
    fn blacklisted_drivers_are_reported() {
        let blacklisted = vec!["it87".to_string()];
        let findings = derive_system_findings(
            true,
            &[],
            &blacklisted,
            &clear_environment(),
            &HashSet::new(),
        );
        assert_eq!(
            findings,
            vec![SystemFinding::Blacklisted {
                driver: "it87".to_string()
            }]
        );
    }

    /// FirmwareOverride must not count as drivable: the write does not stick.
    #[test]
    fn only_controllable_is_drivable() {
        assert!(ChannelVerdict::Controllable.is_controllable());
        assert!(ChannelVerdict::FirmwareOverride.is_controllable().not());
        assert!(ChannelVerdict::NoPwm.is_controllable().not());
    }

    fn clear_environment() -> ProbeEnvironment {
        ProbeEnvironment {
            is_container: false,
            is_secure_boot: false,
            has_dev_port: true,
            is_portable_chassis: false,
            probe_ran: true,
        }
    }

    fn secure_boot_environment() -> ProbeEnvironment {
        ProbeEnvironment {
            is_secure_boot: true,
            probe_ran: false,
            ..clear_environment()
        }
    }
}

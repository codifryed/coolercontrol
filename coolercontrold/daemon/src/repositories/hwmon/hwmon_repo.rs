// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `HWMon` repository: device discovery, status reads, and fan
//! writes for sysfs-exposed sensors.
//!
//! Per-device concurrency model:
//!
//! - **`device_permits`**: one `Semaphore(1)` per device serializes
//!   all sysfs reads and writes. `preload_device_statuses` holds it
//!   across the whole read pass; the writer task takes it per write.
//!   FIFO ordering is what gives queued reads/writes their turn.
//! - **`preload_in_flight`**: per-device flag that coalesces
//!   overlapping preload ticks (skip-the-tick) so the permit waiter
//!   list never accumulates more than one preload.
//! - **`writers` (`WriterMailbox`)**: fan-duty writes from the
//!   engine enqueue here instead of taking the permit directly. A
//!   per-device writer task drains and coalesces them so a burst of
//!   targets for the same channel collapses to one sysfs write.
//!   At most one in-flight (writer's local frame) and one waiting
//!   (mailbox) entry per channel: a new write supersedes any waiting
//!   one and resolves the older waiter Ok, since the new target is
//!   what the hardware will see. When a drain wave holds entries for
//!   multiple channels, the writer orders them by a per-channel
//!   `last_processed` counter so a never-serviced (or longest-ago
//!   serviced) channel goes first; this keeps an always-first-in-
//!   tick channel from running ahead of sparser ones under sustained
//!   pile-up on slow devices. Other apply paths (`reset`,
//!   `manual_control`, `speed_profile`) take the permit directly;
//!   FIFO preserves caller-visible order.
//! - **`duty_cache`**: only for devices flagged slow at init by
//!   `detect_slow_and_seed_duty_cache`. Caches `last_known` PWM duty
//!   so the preload can skip the slow PWM read between verifies, and
//!   the writer can early-return when the target already matches.
//!
//! Timing budgets:
//!
//! - Read and write permit timeouts are symmetric at `poll_rate *
//!   MISSING_STATUS_THRESHOLD` (8 s default). With read coalescing
//!   in place, asymmetry would just cause reads to drop FIFO
//!   position under sustained write contention.
//! - `slow_device_init_threshold` (`poll_rate * 0.7`) is unrelated:
//!   the wall-clock cutoff at init for "slow enough to want the duty
//!   cache".
//! - See `main_loop.rs` for how these compose with `poll_rate` and
//!   `SNAPSHOT_TIMEOUT_MS`.
//!
//! Failure handling: missed reads leave preloaded entries untouched
//! and tick a per-channel staleness counter (see `failsafe.rs`);
//! after `MISSING_STATUS_THRESHOLD` consecutive misses the failsafe
//! overlay substitutes safe values. Coalesced ticks do NOT tick
//! staleness: the wait is itself the read attempt.
//!
//! Shutdown: `shutdown_token.cancel()` unblocks writer tasks and the
//! preload entry guard; the per-channel reset-to-default loop then
//! runs synchronously taking the permit directly.
use crate::api::CCError;
use crate::cc_fs;
use crate::cc_fs::ReadIndex;
use crate::config::Config;
use crate::device::health::{FailsafeRef, UnreachableRef};
use crate::device::uid_migration::UidMigration;
use crate::device::{
    ChannelAttribute, ChannelExtensionNames, ChannelInfo, ChannelKind, ChannelName, ChannelSample,
    ChannelStatus, Device, DeviceDetail, DeviceInfo, DeviceType, DeviceUID, DriverInfo, DriverType,
    Duty, SpeedOptions, Status, Temp, TempInfo, TempName, TempStatus, TypeIndex, Watts,
    MAX_CHANNEL_ATTRIBUTES, UID,
};
use crate::diagnostics::support::{ChannelExclusion, HardwareSupportController, HwmonExclusion};
use crate::overrides::OverridesController;
use crate::repositories::device_summary;
use crate::repositories::failsafe::{self, FailsafeStatusData, MISSING_STATUS_THRESHOLD};
use crate::repositories::hwmon::apple::{self, AppleFans};
use crate::repositories::hwmon::chip_name::ChipName;
use crate::repositories::hwmon::device_io::{self, DeviceHealth, DeviceIo};
use crate::repositories::hwmon::devices::HWMON_DEVICE_NAME_BLACKLIST;
use crate::repositories::hwmon::drivetemp::DrivetempState;
use crate::repositories::hwmon::fan_control_toggle::{
    self, FanControlOption, FanControlToggleDriver,
};
use crate::repositories::hwmon::identity::{self, IdentityReader, Stalled};
use crate::repositories::hwmon::{
    attributes, auto_curve, chip_name, devices, drivetemp, fans, hardware_info, power, spd5118,
    temps, thinkpad,
};
use crate::repositories::repository::{
    DeviceList, DeviceLock, FanControlToggleChange, Repository, VoidedWrite,
};
use crate::repositories::taken_channels::TakenChannels;
use crate::repositories::utils::{apply_device_command_delay, with_cause};
use crate::rt;
use crate::rt::reply::{Reply, ReplyPool, ReplySender};
#[cfg(test)]
use crate::rt::sleep;
use crate::setting::{CCDeviceSettings, LcdSettings, LightingSettings, TempSource};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use bitflags::bitflags;
use chrono::{DateTime, Local};
use futures_util::future::join_all;
use heck::ToTitleCase;
use log::{debug, error, info, log, trace, warn};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::mem;
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;
use strum::{Display, EnumString};
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

/// 0.7 keeps the 350 ms cutoff at the minimum poll rate.
const SLOW_DEVICE_INIT_RATIO: f64 = 0.7;

fn slow_device_init_threshold_for(poll_rate: f64) -> Duration {
    debug_assert!(poll_rate >= 0.5);
    debug_assert!(poll_rate <= 5.0);
    Duration::from_secs_f64(poll_rate * SLOW_DEVICE_INIT_RATIO)
}

/// Symmetric with `device_write_permit_timeout_for`: read coalescing
/// makes a smaller read budget pointless, since the read just drops
/// FIFO position and re-queues at the back next tick.
#[allow(clippy::cast_precision_loss)]
fn device_read_permit_timeout_for(poll_rate: f64) -> Duration {
    debug_assert!(poll_rate >= 0.5);
    debug_assert!(poll_rate <= 5.0);
    Duration::from_secs_f64(poll_rate * MISSING_STATUS_THRESHOLD as f64)
}

/// Cap on resetting one device's channels to their firmware defaults at shutdown.
///
/// Per device, so the worst case scales predictably with device count instead of letting one slow
/// device starve the rest. Sized against `TimeoutStopSec=10`: healthy devices reset in
/// milliseconds, one in conflict adds its write backoffs, and only a wedged one should spend it.
pub const SHUTDOWN_RESET_TIMEOUT: Duration = Duration::from_secs(1);

#[allow(clippy::cast_precision_loss)]
fn device_write_permit_timeout_for(poll_rate: f64) -> Duration {
    debug_assert!(poll_rate >= 0.5);
    debug_assert!(poll_rate <= 5.0);
    Duration::from_secs_f64(poll_rate * MISSING_STATUS_THRESHOLD as f64)
}

/// Pre-acquire drivetemp ATA power-state ioctl budget, expressed
/// as a fraction of the read-permit timeout. A high fraction lets
/// HDD spin-up / spin-down complete the ioctl naturally so the
/// follow-up sysfs read can be skipped. The ratio must stay
/// strictly less than 1.0 so the ioctl wait alone cannot
/// accumulate `MISSING_STATUS_THRESHOLD` stale ticks via the
/// in-flight coalesce guard and trip the failsafe.
const DRIVETEMP_IOCTL_RATIO_OF_READ_PERMIT: f64 = 0.85;

fn drivetemp_ioctl_timeout_for(poll_rate: f64) -> Duration {
    debug_assert!(poll_rate >= 0.5);
    debug_assert!(poll_rate <= 5.0);
    device_read_permit_timeout_for(poll_rate).mul_f64(DRIVETEMP_IOCTL_RATIO_OF_READ_PERMIT)
}

/// Per-channel-group budget for init extracts. Bounds startup so a
/// wedged sysfs file cannot stall the daemon indefinitely.
const INIT_EXTRACT_TIMEOUT: Duration = Duration::from_secs(5);

/// Cap on the `pwm_enable` write during suspend preparation. Must
/// fit inside the systemd/logind 2-5 s sleep notification window.
const PREPARE_FOR_SLEEP_WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// Budget for the whole restore pass after waking. The watchdog goes unfed for its duration,
/// and one reply timeout alone can reach 40 s, so this stays well under the unit's 30 s
/// `WatchdogSec`.
const WAKE_RESTORE_BUDGET: Duration = Duration::from_secs(10);

const _: () = assert!(WAKE_RESTORE_BUDGET.as_secs() > 0);
const _: () = assert!(WAKE_RESTORE_BUDGET.as_secs() <= 15);

/// Stub statuses for every discovered channel so the failsafe seed
/// includes channels whose first read failed at init. Field presence
/// matches the streaming extractors so `create_failsafe_data` gates
/// the substituted fields correctly.
fn synthesize_initial_statuses(
    channels: &[HwmonChannelInfo],
) -> (Vec<ChannelStatus>, Vec<TempStatus>) {
    let mut channel_stubs = Vec::with_capacity(channels.len());
    let mut temp_stubs = Vec::with_capacity(channels.len());
    for channel in channels {
        match channel.hwmon_type {
            HwmonChannelType::Fan => {
                channel_stubs.push(ChannelStatus {
                    name: channel.name.clone(),
                    rpm: channel.caps.has_rpm().then_some(0),
                    duty: channel.caps.reports_duty().then_some(0.0),
                    ..Default::default()
                });
            }
            HwmonChannelType::Power => {
                channel_stubs.push(ChannelStatus {
                    name: channel.name.clone(),
                    watts: Some(0.0),
                    ..Default::default()
                });
            }
            HwmonChannelType::Temp => {
                temp_stubs.push(TempStatus {
                    name: channel.name.clone(),
                    temp: 0.0,
                });
            }
            HwmonChannelType::Load | HwmonChannelType::Freq | HwmonChannelType::PowerCap => {
                // These channel types are not preloaded by hwmon,
                // so they have no failsafe entry to seed.
            }
        }
    }
    (channel_stubs, temp_stubs)
}

/// HDD temp driver; blocks reads while drives spin up, so handled
/// separately from regular hwmon reads.
static DRIVETEMP: &str = "drivetemp";

#[derive(Debug, Clone, PartialEq, Eq, Hash, Display, EnumString, Serialize, Deserialize)]
pub enum HwmonChannelType {
    Fan,
    Temp,
    Load,
    Freq,
    Power,
    PowerCap, // RAPL
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HwmonChannelInfo {
    pub hwmon_type: HwmonChannelType,
    pub number: u8,
    pub pwm_enable_default: Option<u8>,
    pub name: String,
    pub label: Option<String>,
    pub auto_curve: AutoCurveInfo,
    pub caps: HwmonChannelCapabilities,
    // Cached at detection. The per-tick pass addresses the worker's table by slot instead, so
    // these are for writes and one-shot reads.
    pub pwm_path: Option<PathBuf>,
    pub rpm_path: Option<PathBuf>,
    pub temp_path: Option<PathBuf>,
    /// Slots in the device's read table. Assigned once, after detection settles the channel set.
    pub read_slot: ChannelReadSlots,
}

/// Where a channel's per-tick attributes live in its device's read table.
///
/// `None` means the attribute is not read per tick, or the table has not been installed yet.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelReadSlots {
    pub pwm: Option<ReadIndex>,
    /// Read only when a driver refuses its `pwmN` in auto mode, but every tick on the drivers
    /// that always do, so it is registered like any other per-tick attribute.
    pub pwm_enable: Option<ReadIndex>,
    pub rpm: Option<ReadIndex>,
    /// Temp, power, freq, powercap or load: the channel's single value file.
    pub value: Option<ReadIndex>,
}

impl HwmonDriverInfo {
    /// Installs this driver's read table, for tests that build one by hand.
    ///
    /// Production installs it in the detection pass, once the channel set has settled.
    #[cfg(test)]
    pub async fn with_read_registry(mut self) -> Self {
        let path = self.path.clone();
        install_read_registry(&path, None, &mut self.channels, &self.io)
            .await
            .expect("test read table installs");
        self
    }
}

impl Default for HwmonChannelInfo {
    fn default() -> Self {
        Self {
            hwmon_type: HwmonChannelType::Fan,
            number: 1,
            pwm_enable_default: None,
            name: String::new(),
            label: None,
            auto_curve: AutoCurveInfo::None,
            caps: HwmonChannelCapabilities::empty(),
            pwm_path: None,
            rpm_path: None,
            temp_path: None,
            read_slot: ChannelReadSlots::default(),
        }
    }
}

bitflags! {
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct HwmonChannelCapabilities: u32 {
        const FAN_WRITABLE = 1;
        const PWM = 1 << 1;
        const RPM = 1 << 2;
        const PWM_MODE = 1 << 3;
        /// The driver's label names a unit other than rpm, e.g. `Pressure [ubar]`.
        const NON_RPM_UNIT = 1 << 4;
        const APPLE_SMC = 1 << 15;
        /// An Apple driver has locked this fan: its control file is read-only, or the driver's
        /// module option for fan control is off.
        const APPLE_SMC_READ_ONLY = 1 << 16;
    }
}

/// Called once, after detection has settled the channel set. From here the per-tick pass addresses
/// the table by slot, so no path crosses to the worker again and nothing is hashed.
///
/// `load_path` is the AMD GPU's `gpu_busy_percent`, which lives outside the hwmon directory; every
/// other attribute hangs off `base_path`.
///
/// # Errors
///
/// When the device's worker is gone or does not answer.
pub async fn install_read_registry(
    base_path: &Path,
    load_path: Option<&Path>,
    channels: &mut [HwmonChannelInfo],
    io: &DeviceIo,
) -> Result<()> {
    install_read_registry_where(base_path, load_path, channels, io, |_| true).await
}

/// `install_read_registry` for only the channels `reads_sysfs` accepts. The others get no slot,
/// for a device whose values for them come from somewhere else, such as cpuinfo.
///
/// # Errors
///
/// When the device's worker is gone or does not answer.
pub async fn install_read_registry_where(
    base_path: &Path,
    load_path: Option<&Path>,
    channels: &mut [HwmonChannelInfo],
    io: &DeviceIo,
    reads_sysfs: impl Fn(&HwmonChannelInfo) -> bool,
) -> Result<()> {
    let mut paths: Vec<PathBuf> = Vec::with_capacity(channels.len() * 2);
    let slot = |paths: &mut Vec<PathBuf>, path: PathBuf| -> Option<ReadIndex> {
        let index = ReadIndex::try_from(paths.len()).ok()?;
        paths.push(path);
        Some(index)
    };
    for channel in channels.iter_mut() {
        channel.read_slot = ChannelReadSlots::default();
        if reads_sysfs(channel).not() {
            continue;
        }
        match channel.hwmon_type {
            HwmonChannelType::Fan => {
                if channel.caps.has_pwm() {
                    let path = channel
                        .pwm_path
                        .clone()
                        .unwrap_or_else(|| base_path.join(format!("pwm{}", channel.number)));
                    channel.read_slot.pwm = slot(&mut paths, path);
                    let enable_path = base_path.join(format!("pwm{}_enable", channel.number));
                    channel.read_slot.pwm_enable = slot(&mut paths, enable_path);
                }
                if channel.caps.has_rpm() {
                    let path = channel
                        .rpm_path
                        .clone()
                        .unwrap_or_else(|| base_path.join(format!("fan{}_input", channel.number)));
                    channel.read_slot.rpm = slot(&mut paths, path);
                }
            }
            HwmonChannelType::Temp => {
                let path = channel
                    .temp_path
                    .clone()
                    .unwrap_or_else(|| base_path.join(format!("temp{}_input", channel.number)));
                channel.read_slot.value = slot(&mut paths, path);
            }
            // In the Power case, `channel.name` is the sysfs file name.
            HwmonChannelType::Power => {
                let path = base_path.join(&channel.name);
                channel.read_slot.value = slot(&mut paths, path);
            }
            HwmonChannelType::Freq => {
                let path = base_path.join(format!("freq{}_input", channel.number));
                channel.read_slot.value = slot(&mut paths, path);
            }
            HwmonChannelType::PowerCap => {
                let path = PathBuf::from(format!(
                    "/sys/class/powercap/intel-rapl:{}/energy_uj",
                    channel.number
                ));
                channel.read_slot.value = slot(&mut paths, path);
            }
            HwmonChannelType::Load => {
                if let Some(load_path) = load_path {
                    channel.read_slot.value = slot(&mut paths, load_path.to_path_buf());
                }
            }
        }
    }
    debug_assert!(paths.len() <= device_io::READ_BATCH_MAX);
    io.install_registry(paths).await
}

impl HwmonChannelCapabilities {
    pub fn is_fan_controllable(&self) -> bool {
        self.contains(HwmonChannelCapabilities::FAN_WRITABLE)
    }

    pub fn has_pwm(&self) -> bool {
        self.contains(HwmonChannelCapabilities::PWM)
    }

    pub fn has_rpm(&self) -> bool {
        self.contains(HwmonChannelCapabilities::RPM)
    }

    pub fn has_pwm_mode(&self) -> bool {
        self.contains(HwmonChannelCapabilities::PWM_MODE)
    }

    pub fn has_non_rpm_unit(&self) -> bool {
        self.contains(HwmonChannelCapabilities::NON_RPM_UNIT)
    }

    pub fn is_apple_smc(&self) -> bool {
        self.contains(HwmonChannelCapabilities::APPLE_SMC)
    }

    pub fn is_apple_smc_read_only(&self) -> bool {
        self.contains(HwmonChannelCapabilities::APPLE_SMC_READ_ONLY)
    }

    /// A status carries a duty for this channel: read from `pwmN`, or derived from the fan's
    /// speed by an Apple driver.
    pub fn reports_duty(&self) -> bool {
        self.has_pwm() || self.is_apple_smc()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AutoCurveInfo {
    None,
    PWM { point_length: u8 },
    Temp { temp_lengths: HashMap<TempName, u8> },
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
pub struct HwmonDriverInfo {
    pub name: String,
    pub path: PathBuf,
    pub model: Option<String>,
    #[serde(skip)]
    pub details: Vec<DeviceDetail>,
    pub u_id: UID,
    pub channels: Vec<HwmonChannelInfo>,
    #[serde(flatten)]
    pub drivetemp: DrivetempState,
    /// Set when an Apple driver's own fan files stand in for the standard hwmon ones.
    pub apple_fans: Option<AppleFans>,
    /// Descriptors held open for this device's per-tick attributes. Lives here so it shares the
    /// driver's lifetime: dropping the driver info closes them, and the channel set detected with
    /// it bounds how many there can be.
    #[serde(skip)]
    pub io: DeviceIo,
    /// Fans the daemon has driven, so a reset leaves every other fan alone. Apple fans keep their
    /// own record in `apple_fans`.
    #[serde(skip)]
    pub taken_channels: TakenChannels,
    /// The name its hwmon `name` attribute gives, kept as detected. `name` can become a
    /// display name afterwards, so whatever depends on the kind of device asks this one.
    #[serde(skip)]
    pub hwmon_name: String,
    /// One kernel driver serves chips of many hwmon names.
    #[serde(skip)]
    pub kernel_driver: Option<String>,
}

/// One pending fan-duty write per channel. A newer write for the
/// same channel updates this slot in place: the latest target wins
/// and the old waiter resolves Ok (its target is replaced by the
/// latest, which is what will be applied), unless its write is void.
struct PendingWrite {
    target_duty: Duty,
    /// The fan's `handover_count` when it was enqueued.
    handover_count: u64,
    waiter: ReplySender<Result<()>>,
}

/// Per-device coalescing inbox. `pending` is borrowed sync (no
/// `.await` across the borrow); safe for `RefCell` on the single-
/// threaded runtime. It holds one slot per channel, by the channel's
/// position in the driver's channel list, so a write builds no key,
/// the cap-at-1 supersession is a slot replace, and the writer drains
/// the whole snapshot in one swap; the writer task then orders
/// multi-entry waves by a per-channel `last_processed` counter so
/// never-serviced channels jump the queue ahead of channels already
/// serviced in this run.
struct WriterMailbox {
    pending: RefCell<Vec<Option<PendingWrite>>>,
    notify: Notify,
    /// By the channel's position, as `pending` is.
    fans: Vec<FanSlot>,
    /// Kept for the next write, so a warm write allocates no reply channel.
    replies: ReplyPool<Result<()>>,
}

/// What the writer keeps about a channel from one write to the next.
#[derive(Default)]
struct FanSlot {
    /// Raised by every handover, which makes each earlier write void. A count and not a flag, so
    /// that no write of the new owner is taken for one.
    handover_count: Cell<u64>,
    /// The next write must reach the driver, also when its duty matches the one last read.
    force_next_write: Cell<bool>,
}

impl WriterMailbox {
    fn new(channel_count: usize) -> Self {
        Self {
            pending: RefCell::new(empty_pending(channel_count)),
            notify: Notify::new(),
            fans: std::iter::repeat_with(FanSlot::default)
                .take(channel_count)
                .collect(),
            replies: ReplyPool::default(),
        }
    }

    fn void_queued_writes(&self, channel_index: usize) {
        let handover_count = &self.fans[channel_index].handover_count;
        // One more handover of this fan.
        handover_count.set(handover_count.get() + 1);
    }

    /// A void write was decided before the newest change to the fan, which it would undo.
    fn check_not_void(&self, channel_index: usize, pending: &PendingWrite) -> Result<()> {
        if pending.handover_count == self.fans[channel_index].handover_count.get() {
            Ok(())
        } else {
            Err(VoidedWrite.into())
        }
    }
}

fn empty_pending(channel_count: usize) -> Vec<Option<PendingWrite>> {
    std::iter::repeat_with(|| None)
        .take(channel_count)
        .collect()
}

/// Duty-cache entry for slow-device fan channels. `last_known` is
/// authoritative until `next_verify_at` (every 30 s, or until a
/// firmware-control transition invalidates the entry).
struct DutyCacheEntry {
    last_known: Duty,
    next_verify_at: Instant,
}

/// Forced PWM re-read interval on slow devices. Verifications are
/// staggered across this window per channel.
const DUTY_CACHE_VERIFY_INTERVAL: Duration = Duration::from_secs(30);

pub struct HwmonRepo {
    config: Rc<Config>,
    /// Owns both the user's own name overrides and the lm-sensors labels under them.
    overrides: Rc<OverridesController>,
    devices: HashMap<DeviceUID, (DeviceLock, Rc<HwmonDriverInfo>)>,
    /// Per-tick channel + temp snapshot. Shared with the writer task
    /// for the write-skip path.
    preloaded_statuses: Rc<RefCell<HashMap<TypeIndex, (Vec<ChannelStatus>, Vec<TempStatus>)>>>,
    failsafe_statuses: RefCell<HashMap<TypeIndex, FailsafeStatusData>>,

    /// One `Semaphore(1)` per device serializes all sysfs ops. `Rc`
    /// so the post-preload command-delay holder can clone into a
    /// detached task.
    device_permits: HashMap<TypeIndex, Rc<Semaphore>>,

    /// Per-device write coalescer mailboxes; drained by one writer
    /// task per device.
    writers: HashMap<TypeIndex, Rc<WriterMailbox>>,

    /// Fired from `shutdown` so writer tasks exit before the reset
    /// loop runs.
    shutdown_token: CancellationToken,

    /// Monotonic per-`preload_statuses` counter; rotates the round-
    /// robin start index per channel type.
    tick_count: Cell<u64>,

    /// Devices flagged at init for the duty-cache path. Immutable
    /// for the repo's lifetime.
    slow_devices: HashSet<TypeIndex>,

    /// Budget for one `DeviceIo` operation before the device counts
    /// as not answering.
    device_io_reply_timeout: Duration,

    /// Per-slow-device PWM duty cache. `Rc<RefCell<...>>` so the
    /// writer task can also update `last_known` on successful writes.
    duty_cache: HashMap<TypeIndex, Rc<RefCell<HashMap<ChannelName, DutyCacheEntry>>>>,

    /// Trigger count for `log_slow_device`; first hit warms the
    /// counter, second emits the warn line, further hits are no-ops.
    delay_logged: HashMap<TypeIndex, Cell<u8>>,

    /// Skip-the-tick coalesce flag for `preload_device_statuses`. Set
    /// on entry, cleared via RAII on every exit (including panic).
    preload_in_flight: HashMap<TypeIndex, Rc<Cell<bool>>>,

    /// Liquidctl `HWMon` paths used to dedupe.
    lc_hwmon_paths: Vec<PathBuf>,

    /// Registry the channel verdicts are published to. `None` in tests, which
    /// simply skips publishing.
    hardware_support: Option<Rc<HardwareSupportController>>,

    device_delays: HashMap<DeviceUID, u16>,

    uid_migration: UidMigration,

    /// Permit timeouts and init threshold are derived from
    /// `poll_rate` and frozen in `new()`; `poll_rate` is restart-only.
    device_read_permit_timeout: Duration,
    device_write_permit_timeout: Duration,
    slow_device_init_threshold: Duration,
    drivetemp_ioctl_timeout: Duration,

    fan_control_option: FanControlOption,

    /// Device paths to initialize instead of the ones found in sysfs. A field so tests can
    /// fake them.
    device_paths_override: Option<Vec<PathBuf>>,
}

impl HwmonRepo {
    pub fn new(
        config: Rc<Config>,
        lc_locations: Vec<String>,
        overrides: Rc<OverridesController>,
    ) -> Self {
        let poll_rate = config.poll_rate_or_default();
        let device_read_permit_timeout = device_read_permit_timeout_for(poll_rate);
        let device_write_permit_timeout = device_write_permit_timeout_for(poll_rate);
        let slow_device_init_threshold = slow_device_init_threshold_for(poll_rate);
        let drivetemp_ioctl_timeout = drivetemp_ioctl_timeout_for(poll_rate);
        let device_io_reply_timeout = device_io::reply_timeout_for(poll_rate);
        let uid_migration = UidMigration::new(Rc::clone(&config), Rc::clone(&overrides));
        Self {
            config,
            overrides,
            devices: HashMap::new(),
            preloaded_statuses: Rc::new(RefCell::new(HashMap::new())),
            failsafe_statuses: RefCell::new(HashMap::new()),
            device_permits: HashMap::new(),
            writers: HashMap::new(),
            shutdown_token: CancellationToken::new(),
            tick_count: Cell::new(0),
            slow_devices: HashSet::new(),
            duty_cache: HashMap::new(),
            delay_logged: HashMap::new(),
            preload_in_flight: HashMap::new(),
            lc_hwmon_paths: lc_locations
                .into_iter()
                .filter(|loc| loc.contains("hwmon/hwmon"))
                // blocking is fine during initialization:
                .filter_map(|loc| cc_fs::canonicalize(loc).ok())
                .collect(),
            device_delays: HashMap::new(),
            uid_migration,
            hardware_support: None,
            device_read_permit_timeout,
            device_write_permit_timeout,
            slow_device_init_threshold,
            drivetemp_ioctl_timeout,
            device_io_reply_timeout,
            fan_control_option: FanControlOption::system(),
            device_paths_override: None,
        }
    }

    /// Follows the `OverridesController::with_sensors_conf` pattern so the
    /// constructor stays unchanged for the many test call sites.
    #[must_use]
    pub fn with_hardware_support(
        mut self,
        hardware_support: Rc<HardwareSupportController>,
    ) -> Self {
        self.hardware_support = Some(hardware_support);
        self
    }

    fn store_preloaded_statuses(&self, timestamp: DateTime<Local>) {
        let preloaded_statuses_map = self.preloaded_statuses.borrow();
        for (device, _) in self.devices.values() {
            let device_index = device.borrow().type_index;
            let Some((channels, temps)) = preloaded_statuses_map.get(&device_index) else {
                error!("There is no status preloaded for this device: {device_index}");
                continue;
            };
            let mut device = device.borrow_mut();
            trace!(
                "Hwmon device: {} status was updated with: {temps:?} {channels:?}",
                device.name
            );
            device.write_status(timestamp).write_all(temps, channels);
        }
    }

    fn load_device_delays(&mut self) {
        for uid in self.devices.keys() {
            let delay_millis = self
                .config
                .get_cc_settings_for_device(uid)
                .ok()
                .flatten()
                .map_or(0, |s| s.extensions.delay_millis);
            if delay_millis > 0 {
                self.device_delays.insert(uid.clone(), delay_millis);
            }
        }
    }

    fn device_delay(&self, device_uid: &UID) -> u16 {
        self.device_delays.get(device_uid).copied().unwrap_or(0)
    }

    /// Used to hide hwmon devices already covered by liquidctl (which
    /// offers more features). Both paths are canonicalized to the
    /// same "real" path, so the comparison is exact.
    fn path_matches_liquidctl_device(&self, base_path: &Path) -> bool {
        cc_fs::canonicalize(base_path).is_ok_and(|dev_path| self.lc_hwmon_paths.contains(&dev_path))
    }

    /// `ThinkPads` need special handling, see:
    /// [Kernel Docs](https://www.kernel.org/doc/html/latest/admin-guide/laptops/thinkpad-acpi.html#fan-control-and-monitoring-fan-speed-fan-enable-disable)
    ///
    /// `extract_timeout` bounds each initial status extraction so a
    /// wedged sysfs file cannot stall startup; timed-out devices are
    /// skipped.
    #[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
    async fn map_into_our_device_model(
        &mut self,
        hwmon_drivers: Vec<HwmonDriverInfo>,
        chip_names: &HashMap<PathBuf, ChipName>,
        extract_timeout: Duration,
        identity: &IdentityReader,
    ) -> Result<()> {
        debug_assert!(extract_timeout > Duration::ZERO);
        let poll_rate = self.config.get_settings()?.poll_rate;
        let overrides = Rc::clone(&self.overrides);
        for (index, driver) in hwmon_drivers.into_iter().enumerate() {
            let driver = Rc::new(driver);
            let chip = chip_names.get(&driver.path);
            let temps = driver
                .channels
                .iter()
                .filter(|channel| channel.hwmon_type == HwmonChannelType::Temp)
                .map(|channel| {
                    (
                        channel.name.clone(),
                        TempInfo {
                            label: resolve_temp_label(&overrides, chip, channel),
                            number: channel.number,
                        },
                    )
                })
                .collect();
            // One point per 5 C over 0 to 100, lowered to the shortest firmware curve below.
            let mut profile_max_length = 21;
            let mut channels = HashMap::new();
            for channel in &driver.channels {
                match channel.hwmon_type {
                    HwmonChannelType::Fan => {
                        let extension = match &channel.auto_curve {
                            AutoCurveInfo::None => None,
                            AutoCurveInfo::PWM { point_length } => {
                                if point_length < &profile_max_length {
                                    profile_max_length = *point_length;
                                }
                                Some(ChannelExtensionNames::AutoHWCurve)
                            }
                            AutoCurveInfo::Temp { temp_lengths } => {
                                for point_length in temp_lengths.values() {
                                    if point_length < &profile_max_length {
                                        profile_max_length = *point_length;
                                    }
                                }
                                Some(ChannelExtensionNames::AutoHWCurve)
                            }
                        };
                        let channel_info = ChannelInfo {
                            label: resolve_channel_label(&overrides, chip, channel),
                            kind: ChannelKind::Speed(SpeedOptions {
                                fixed_enabled: channel
                                    .caps
                                    .contains(HwmonChannelCapabilities::FAN_WRITABLE),
                                extension,
                                ..Default::default()
                            }),
                        };
                        channels.insert(channel.name.clone(), channel_info);
                    }
                    HwmonChannelType::Power => {
                        let channel_info = ChannelInfo {
                            label: resolve_channel_label(&overrides, chip, channel),
                            kind: ChannelKind::InfoOnly,
                        };
                        channels.insert(channel.name.clone(), channel_info);
                    }
                    _ => (), // other channel types are handled differently or don't have info
                }
            }
            let mut device_info = DeviceInfo {
                temps,
                channels,
                temp_min: 0,
                temp_max: 150,
                profile_max_length,
                model: driver.model.clone(),
                details: driver.details.clone(),
                driver_info: DriverInfo {
                    drv_type: DriverType::Kernel,
                    name: driver.kernel_driver.clone(),
                    version: sysinfo::System::kernel_version().ok(),
                    locations: Self::get_driver_locations(&driver.path, identity).await,
                },
                ..Default::default()
            };
            if let Some(fan_control) = FanControlToggleDriver::of(&driver.hwmon_name) {
                let is_on = self.fan_control_option.read(fan_control, &driver).await;
                fan_control.set_info(&mut device_info, is_on);
            }
            let type_index = (index + 1) as u8;
            // Wall-clock the init reads; over the slow-device
            // threshold flips this device onto the duty-cache path.
            let extract_start = Instant::now();
            let Ok(mut channel_statuses) =
                rt::timeout(extract_timeout, extract_initial_fan_statuses(&driver)).await
            else {
                error!(
                    "Timed out after {extract_timeout:?} extracting initial fan statuses \
                     for hwmon device: {} — skipping device at init. Check that the hwmon \
                     sysfs files are responsive.",
                    driver.name
                );
                continue;
            };
            let Ok((power_statuses, _)) =
                rt::timeout(extract_timeout, power::extract_power_status(&driver)).await
            else {
                error!(
                    "Timed out after {extract_timeout:?} extracting initial power statuses \
                     for hwmon device: {} — skipping device at init.",
                    driver.name
                );
                continue;
            };
            channel_statuses.extend(power_statuses);
            let Ok((temp_statuses, _)) =
                rt::timeout(extract_timeout, temps::extract_temp_statuses(&driver)).await
            else {
                error!(
                    "Timed out after {extract_timeout:?} extracting initial temp statuses \
                     for hwmon device: {} — skipping device at init.",
                    driver.name
                );
                continue;
            };
            self.detect_slow_and_seed_duty_cache(
                type_index,
                extract_start.elapsed(),
                &driver.name,
                &channel_statuses,
            );
            // Seed from the discovered channel list (not the extracted
            // statuses) so a channel whose first read failed still gets
            // a per-channel staleness entry.
            let (failsafe_seed_channels, failsafe_seed_temps) =
                synthesize_initial_statuses(&driver.channels);
            let (channel_failsafes, temp_failsafes) =
                failsafe::create_failsafe_data(&failsafe_seed_channels, &failsafe_seed_temps);
            if let Some(fsd) = FailsafeStatusData::new(channel_failsafes, temp_failsafes) {
                self.failsafe_statuses.borrow_mut().insert(type_index, fsd);
            }
            self.preloaded_statuses.borrow_mut().insert(
                type_index,
                (channel_statuses.clone(), temp_statuses.clone()),
            );
            let mut device = Device::new(
                driver.name.clone(),
                DeviceType::Hwmon,
                type_index,
                None,
                device_info,
                Some(driver.u_id.clone()),
                poll_rate,
            );
            if let Some(write_time) = driver.io.write_time() {
                device.write_time = write_time;
            }
            let status = Status {
                channels: channel_statuses,
                temps: temp_statuses,
                ..Default::default()
            };
            device.initialize_status_history_with(status, poll_rate);
            self.device_permits
                .insert(type_index, Rc::new(Semaphore::new(1)));
            self.writers.insert(
                type_index,
                Rc::new(WriterMailbox::new(driver.channels.len())),
            );
            self.delay_logged.insert(type_index, Cell::new(0));
            self.preload_in_flight
                .insert(type_index, Rc::new(Cell::new(false)));
            self.publish_channel_verdicts(&device.uid, &driver);
            // Retained so the hardware report can describe this device without
            // re-reading every file we just read.
            if let Some(hardware_support) = self.hardware_support.as_ref() {
                hardware_support.record_hwmon_driver(Rc::clone(&driver));
            }
            self.devices
                .insert(device.uid.clone(), (Rc::new(RefCell::new(device)), driver));
        }
        Ok(())
    }

    fn skip_unanswered(&self, path: &Path, device: &dyn std::fmt::Display) {
        identity::log_skipped(device, path);
        self.record_exclusion(path, HwmonExclusion::Unanswered);
    }

    async fn read_identity(
        path: &Path,
        device_name: &str,
        identity: &IdentityReader,
    ) -> Result<HwmonIdentity, Stalled> {
        let raw_id = devices::get_device_unique_id(path, device_name, identity).await?;
        // Tried before location on a collision. The wwid leads here even though the serial
        // is the preferred primary: the primary is about not re-keying what already works,
        // a tiebreak is about uniqueness, and only the wwid is vendor scoped.
        let wwid_id = devices::get_scsi_device_wwid(path, identity)
            .await?
            .unwrap_or_default();
        // The `serial` attribute is absent on many drives even when the data exists. Kept
        // out of `get_device_serial_number`: that feeds the legacy chain too, so shifting it
        // would make the migration below see no change and skip these drives.
        let serial_id = match devices::get_device_serial_number(path, identity).await? {
            Some(serial) => serial,
            None => devices::get_scsi_vpd_serial(path, identity)
                .await?
                .unwrap_or_default(),
        };
        Ok(HwmonIdentity {
            identifier: raw_id,
            wwid: wwid_id,
            serial: serial_id,
        })
    }

    /// The device's UID from its identity, unique among `assigned_uids`, with any settings kept
    /// under its legacy UID moved to it.
    async fn resolve_device_uid(
        &self,
        path: &Path,
        device_name: &str,
        assigned_uids: &mut HashSet<UID>,
        identity: &IdentityReader,
    ) -> Result<(String, UID), Stalled> {
        let HwmonIdentity {
            identifier: raw_id,
            wwid: wwid_id,
            serial: serial_id,
        } = Self::read_identity(path, device_name, identity).await?;
        // Distinct per-device sysfs path. Last resort only: see the note on `assigned_uids`.
        let path_id = devices::get_static_device_path_str(path)
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let (u_id, device_uid) = Device::assign_unique(
            assigned_uids,
            DeviceType::Hwmon,
            device_name,
            &raw_id,
            &[wwid_id.as_str(), serial_id.as_str(), path_id.as_str()],
        );
        debug!("Detected UID: {u_id}");
        self.migrate_legacy_device_uid(path, device_name, &device_uid, assigned_uids, identity)
            .await?;
        debug_assert!(assigned_uids.contains(&device_uid));
        Ok((u_id, device_uid))
    }

    /// Notes an hwmon device the daemon is dropping, so the report can say why
    /// it is absent from the app rather than leaving the user to guess.
    fn record_exclusion(&self, path: &Path, reason: HwmonExclusion) {
        let Some(hardware_support) = self.hardware_support.as_ref() else {
            return;
        };
        hardware_support.record_excluded_hwmon(path, reason);
    }

    fn record_excluded_channel(&self, path: &Path, channel_name: &str, reason: ChannelExclusion) {
        let Some(hardware_support) = self.hardware_support.as_ref() else {
            return;
        };
        hardware_support.record_excluded_channel(path, channel_name, reason);
    }

    /// Continue-on-error: leaving later fans stuck in manual mode is worse than logging each
    /// failure and reporting an aggregate.
    async fn reset_device_for_shutdown(
        &self,
        device_uid: &UID,
        type_index: TypeIndex,
        hwmon_driver: &Rc<HwmonDriverInfo>,
        failures: &mut Vec<String>,
    ) {
        for channel_info in &hwmon_driver.channels {
            if channel_info.hwmon_type != HwmonChannelType::Fan {
                continue;
            }
            if fan_is_taken(hwmon_driver, channel_info).not() {
                continue;
            }
            debug!(
                "Applying HWMON device: {device_uid} channel: {}; \
                Resetting to Original fan control mode",
                channel_info.name
            );
            let device_permit = match self
                .get_permit_with_write_timeout(type_index, &hwmon_driver.name, &channel_info.name)
                .await
            {
                Ok(permit) => permit,
                Err(err) => {
                    error!(
                        "Shutdown reset skipped for {}:{} - permit timeout: {err}",
                        hwmon_driver.name, channel_info.name
                    );
                    failures.push(format!("{}:{}", hwmon_driver.name, channel_info.name));
                    continue;
                }
            };
            let reset = match &hwmon_driver.apple_fans {
                Some(apple_fans) => {
                    apple_fans
                        .release_fan(channel_info.number, &hwmon_driver.io)
                        .await
                }
                None => hand_back_pwm_fan(hwmon_driver, channel_info).await,
            };
            if let Err(err) = reset {
                error!(
                    "Shutdown reset failed for {}:{}: {err}",
                    hwmon_driver.name, channel_info.name
                );
                failures.push(format!("{}:{}", hwmon_driver.name, channel_info.name));
            }
            drop(device_permit);
        }
    }

    /// Init only, so each uncontrollable channel is logged once per boot.
    ///
    /// `firmware_override_observed` is false here by construction: nothing has attempted control
    /// yet, so there has been nothing to reclaim.
    fn publish_channel_verdicts(&self, device_uid: &UID, driver: &HwmonDriverInfo) {
        for channel in &driver.channels {
            if channel.hwmon_type != HwmonChannelType::Fan {
                continue;
            }
            let diagnosis = fans::diagnose_fan_channel(&driver.name, channel, false);
            fans::log_uncontrollable_channel(&driver.path, channel, &diagnosis);
            if let Some(hardware_support) = self.hardware_support.as_ref() {
                hardware_support.record_channel_diagnosis(device_uid, &channel.name, diagnosis);
            }
        }
    }

    fn get_hwmon_info(
        &self,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<(&Rc<HwmonDriverInfo>, &HwmonChannelInfo, TypeIndex)> {
        let (device_lock, hwmon_driver) = self
            .devices
            .get(device_uid)
            .with_context(|| format!("Device UID not found! {device_uid}"))?;
        let channel_info = hwmon_driver
            .channels
            .iter()
            .find(|channel| {
                channel.hwmon_type == HwmonChannelType::Fan && channel.name == channel_name
            })
            .with_context(|| format!("Searching for channel name: {channel_name}"))?;
        Ok((hwmon_driver, channel_info, device_lock.borrow().type_index))
    }

    /// For display only, read once the device is accepted: a stalled read leaves out its entry.
    async fn get_driver_locations(base_path: &Path, identity: &IdentityReader) -> Vec<String> {
        let hwmon_path = base_path.to_str().unwrap_or_default().to_owned();
        let device_path = devices::get_static_device_path_str(base_path);
        let mut locations = vec![hwmon_path, device_path.unwrap_or_default()];
        if let Ok(Some(mod_alias)) = devices::get_device_mod_alias(base_path, identity).await {
            locations.push(mod_alias);
        }
        if let Ok(Some(hid_phys)) = devices::get_device_hid_phys(base_path, identity).await {
            locations.push(hid_phys);
        }
        locations
    }

    /// Reads + upserts one device's channel/temp statuses, holding
    /// the device permit across the whole pass. Coalesces overlapping
    /// invocations (skip-the-tick). Channel order power → temp → fan
    /// puts faster + more critical channels first.
    ///
    /// Returns how long the reads took once the permit was held, or `None` when none ran. After
    /// a pass that read, the caller owes the device its command delay.
    async fn preload_device_statuses(
        &self,
        type_index: TypeIndex,
        driver: &Rc<HwmonDriverInfo>,
    ) -> Option<Duration> {
        if self.shutdown_token.is_cancelled() {
            return None;
        }
        // Skip-the-tick coalesce. RAII guard clears the flag on every
        // exit so a panic / cancellation cannot wedge subsequent ticks.
        let flag = self.preload_in_flight.get(&type_index).expect(
            "invariant: preload_in_flight entry exists for every registered device type_index",
        );
        if flag.replace(true) {
            self.tick_staleness_and_log(type_index, &driver.name);
            return None;
        }
        let _coalesce_guard = PreloadInFlightGuard {
            flag: Rc::clone(flag),
        };
        // Left alone until its worker's probe is due: dispatching would spend a full reply budget
        // per tick to learn what the last one established. Staleness still ticks, so the failsafe
        // takes over on the usual schedule. Must stay below the coalesce guard, or
        // `preload_in_flight` is left set with nothing to clear it.
        if driver.io.is_unreachable() {
            self.tick_staleness_and_log(type_index, &driver.name);
            return None;
        }

        // `is_failsafed` and `stale_ticks` persist across preloads;
        // only the fresh-this-tick flags get cleared here.
        self.reset_fresh_this_tick(type_index);

        let drivetemp_suspended =
            drivetemp::is_suspended(&driver.drivetemp, self.drivetemp_ioctl_timeout).await;

        let semaphore = self.device_permits.get(&type_index).expect(
            "invariant: device_permits entry exists for every registered device type_index",
        );
        let permit_acquire = tokio::select! {
            () = self.shutdown_token.cancelled() => return None,
            () = rt::sleep(self.device_read_permit_timeout) => None,
            permit = semaphore.acquire() => permit.ok(),
        };
        let Some(permit) = permit_acquire else {
            // Permit-acquire timeout. Tick staleness so sustained
            // contention still trips the failsafe layer; no command-
            // delay holder since no reads ran.
            self.log_slow_device(type_index, &driver.name);
            self.tick_staleness_and_log(type_index, &driver.name);
            return None;
        };

        // Started with the permit in hand, so a write holding it does not count as poll time.
        let read_started = Instant::now();
        let tick = self.tick_count.get();
        for ch_type in [
            HwmonChannelType::Power,
            HwmonChannelType::Temp,
            HwmonChannelType::Fan,
        ] {
            let typed = || {
                driver
                    .channels
                    .iter()
                    .filter(|channel| channel.hwmon_type == ch_type)
            };
            let channel_count = typed().count();
            if channel_count == 0 {
                continue;
            }
            // Truncation harmless: both sides are reduced mod the
            // small channel count.
            #[allow(clippy::cast_possible_truncation)]
            let start = (tick as usize) % channel_count;
            // Rotated so slow channels cannot use up every poll's time allotment, and all channels
            // get updated.
            let typed_channels = typed().skip(start).chain(typed().take(start));
            if self.shutdown_token.is_cancelled() {
                return None;
            }
            // Apple SMC reads through its own driver quirks, so it stays one channel at a time.
            if driver.apple_fans.is_some() {
                for channel in typed_channels {
                    if self.shutdown_token.is_cancelled() {
                        return None;
                    }
                    self.read_one_channel(
                        type_index,
                        driver,
                        channel,
                        &ch_type,
                        drivetemp_suspended,
                    )
                    .await;
                }
                continue;
            }
            self.read_channels_batched(
                type_index,
                driver,
                typed_channels,
                &ch_type,
                drivetemp_suspended,
            )
            .await;
        }

        let read_elapsed = read_started.elapsed();
        // Dropped before the caller spawns the delay holder, so any queued waiter grabs the
        // permit first; the holder queues behind them.
        drop(permit);
        self.tick_staleness_and_log(type_index, &driver.name);
        Some(read_elapsed)
    }

    /// Caller holds the device permit.
    async fn read_one_channel(
        &self,
        type_index: TypeIndex,
        driver: &Rc<HwmonDriverInfo>,
        channel: &HwmonChannelInfo,
        ch_type: &HwmonChannelType,
        drivetemp_suspended: bool,
    ) {
        match ch_type {
            HwmonChannelType::Power => {
                let watts = power::read_one_watts(driver, channel).await;
                self.upsert_watts(type_index, channel, watts);
            }
            HwmonChannelType::Temp => {
                let temp = if drivetemp_suspended {
                    Some(drivetemp::default_suspended_temp_for(channel))
                } else {
                    temps::read_one_temp(driver, channel).await
                };
                self.upsert_temp(type_index, channel, temp);
            }
            HwmonChannelType::Fan => {
                let sample = self.read_fan_channel(type_index, driver, channel).await;
                if let Some(sample) = sample {
                    self.mark_channel_fresh(type_index, &channel.name);
                    self.upsert_single_channel(type_index, &channel.name, sample);
                }
            }
            _ => {}
        }
    }

    /// Reads one channel type's whole set for a device in a single hop.
    ///
    /// Same reads, order and decisions as the per-channel path; only the number of round trips to
    /// the worker changes. It cannot be abandoned part-way, which is what the round-robin start
    /// index exists to make fair.
    async fn read_channels_batched<'a>(
        &self,
        type_index: TypeIndex,
        driver: &'a Rc<HwmonDriverInfo>,
        channels: impl Iterator<Item = &'a HwmonChannelInfo> + Clone,
        ch_type: &HwmonChannelType,
        drivetemp_suspended: bool,
    ) {
        let upsert_watts = |channel, watts| self.upsert_watts(type_index, channel, watts);
        let upsert_temp = |channel, temp| self.upsert_temp(type_index, channel, temp);
        match ch_type {
            HwmonChannelType::Power => power::read_watts(driver, channels, upsert_watts).await,
            HwmonChannelType::Temp => {
                // A suspended drive must not be read at all, so it never enters the batch.
                if drivetemp_suspended {
                    for channel in channels {
                        upsert_temp(
                            channel,
                            Some(drivetemp::default_suspended_temp_for(channel)),
                        );
                    }
                } else {
                    temps::read_temps(driver, channels, upsert_temp).await;
                }
            }
            HwmonChannelType::Fan => self.read_fan_channels(type_index, driver, channels).await,
            _ => {}
        }
    }

    /// The decision is made first, for every channel, and only then are the chosen attributes
    /// read. A slow device with a fresh cache therefore still pays rpm reads alone, and at most
    /// one channel's pwm verify falls due per tick.
    async fn read_fan_channels<'a>(
        &self,
        type_index: TypeIndex,
        driver: &'a Rc<HwmonDriverInfo>,
        channels: impl Iterator<Item = &'a HwmonChannelInfo> + Clone,
    ) {
        // One instant for the whole pass, so every channel is decided against the same clock.
        let now = Instant::now();
        let want = |channel: &HwmonChannelInfo| {
            self.reusable_duty(type_index, &channel.name, now)
                .map_or(fans::FanRead::Full, fans::FanRead::RpmOnly)
        };
        let on_reading = |channel: &HwmonChannelInfo, reading| {
            let sample = match reading {
                fans::FanReading::Failed => return,
                fans::FanReading::Rpm { rpm, duty } => ChannelSample {
                    rpm,
                    duty: Some(f64::from(duty)),
                    ..Default::default()
                },
                fans::FanReading::Full { rpm, duty } => {
                    self.refresh_duty_cache(type_index, channel, duty);
                    ChannelSample {
                        rpm,
                        duty,
                        ..Default::default()
                    }
                }
            };
            self.mark_channel_fresh(type_index, &channel.name);
            self.upsert_single_channel(type_index, &channel.name, sample);
        };
        fans::read_fan_statuses(driver, channels, want, on_reading).await;
    }

    /// Fast device: real PWM + RPM read. Slow device: cached duty +
    /// RPM-only until `next_verify_at`, then a real read that refreshes
    /// the cache.
    async fn read_fan_channel(
        &self,
        type_index: TypeIndex,
        driver: &Rc<HwmonDriverInfo>,
        channel: &HwmonChannelInfo,
    ) -> Option<ChannelSample> {
        debug_assert_eq!(channel.hwmon_type, HwmonChannelType::Fan);
        if self.slow_devices.contains(&type_index).not() {
            let status = read_one_fan_status_for(driver, channel).await?;
            return Some(ChannelSample::from(&status));
        }
        if let Some(duty) = self.reusable_duty(type_index, &channel.name, Instant::now()) {
            // Outer None: RPM read failed (omit so failsafe engages).
            // Inner None: no RPM cap.
            let rpm = read_one_fan_rpm_only_for(driver, channel).await?;
            return Some(ChannelSample {
                rpm,
                duty: Some(f64::from(duty)),
                ..Default::default()
            });
        }
        let status = read_one_fan_status_for(driver, channel).await?;
        self.refresh_duty_cache(type_index, channel, status.duty);
        Some(ChannelSample::from(&status))
    }

    /// The duty a slow device's channel may reuse this tick, or `None` when a real read is due.
    fn reusable_duty(
        &self,
        type_index: TypeIndex,
        channel_name: &str,
        now: Instant,
    ) -> Option<Duty> {
        if self.slow_devices.contains(&type_index).not() {
            return None;
        }
        self.duty_cache.get(&type_index).and_then(|cache| {
            cache
                .borrow()
                .get(channel_name)
                .filter(|entry| now < entry.next_verify_at)
                .map(|entry| entry.last_known)
        })
    }

    /// Only devices flagged slow at init have a cache, so this is a no-op everywhere else. Each
    /// channel carries its own `next_verify_at`, which is what staggers the expensive pwm reads
    /// across ticks instead of bunching them into one long pass.
    fn refresh_duty_cache(
        &self,
        type_index: TypeIndex,
        channel: &HwmonChannelInfo,
        duty: Option<f64>,
    ) {
        let Some(duty_f64) = duty else { return };
        let Some(cache) = self.duty_cache.get(&type_index) else {
            return;
        };
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
        let duty_u8 = duty_f64.round().clamp(0.0, 100.0) as Duty;
        cache.borrow_mut().insert(
            channel.name.clone(),
            DutyCacheEntry {
                last_known: duty_u8,
                next_verify_at: Instant::now() + DUTY_CACHE_VERIFY_INTERVAL,
            },
        );
    }

    fn reset_fresh_this_tick(&self, type_index: TypeIndex) {
        let mut fsd_map = self.failsafe_statuses.borrow_mut();
        if let Some(fsd) = fsd_map.get_mut(&type_index) {
            fsd.reset_fresh_this_tick();
        }
    }

    fn mark_channel_fresh(&self, type_index: TypeIndex, name: &str) {
        let mut fsd_map = self.failsafe_statuses.borrow_mut();
        if let Some(fsd) = fsd_map.get_mut(&type_index) {
            fsd.mark_channel_fresh(name);
        }
    }

    fn mark_temp_fresh(&self, type_index: TypeIndex, name: &str) {
        let mut fsd_map = self.failsafe_statuses.borrow_mut();
        if let Some(fsd) = fsd_map.get_mut(&type_index) {
            fsd.mark_temp_fresh(name);
        }
    }

    fn upsert_watts(
        &self,
        type_index: TypeIndex,
        channel: &HwmonChannelInfo,
        watts: Option<Watts>,
    ) {
        let Some(watts) = watts else { return };
        self.mark_channel_fresh(type_index, &channel.name);
        let sample = ChannelSample {
            watts: Some(watts),
            ..Default::default()
        };
        self.upsert_single_channel(type_index, &channel.name, sample);
    }

    fn upsert_temp(&self, type_index: TypeIndex, channel: &HwmonChannelInfo, temp: Option<Temp>) {
        let Some(temp) = temp else { return };
        self.mark_temp_fresh(type_index, &channel.name);
        self.upsert_single_temp(type_index, &channel.name, temp);
    }

    /// Replace-or-append: short borrow released before the next extractor yield. A stored channel
    /// keeps its name, so only its first read allocates one.
    fn upsert_single_channel(&self, type_index: TypeIndex, name: &str, sample: ChannelSample) {
        let mut preloaded = self.preloaded_statuses.borrow_mut();
        let (channels, _) = preloaded
            .entry(type_index)
            .or_insert_with(|| (Vec::new(), Vec::new()));
        let len_before = channels.len();
        if let Some(entry) = channels.iter_mut().find(|c| c.name == name) {
            sample.apply_to(entry);
            debug_assert_eq!(channels.len(), len_before);
        } else {
            channels.push(sample.to_status(name));
            debug_assert_eq!(channels.len(), len_before + 1);
        }
    }

    fn upsert_single_temp(&self, type_index: TypeIndex, name: &str, temp: Temp) {
        let mut preloaded = self.preloaded_statuses.borrow_mut();
        let (_, temps) = preloaded
            .entry(type_index)
            .or_insert_with(|| (Vec::new(), Vec::new()));
        let len_before = temps.len();
        if let Some(entry) = temps.iter_mut().find(|t| t.name == name) {
            entry.temp = temp;
            debug_assert_eq!(temps.len(), len_before);
        } else {
            temps.push(TempStatus {
                name: name.to_owned(),
                temp,
            });
            debug_assert_eq!(temps.len(), len_before + 1);
        }
    }

    fn tick_staleness_and_log(&self, type_index: TypeIndex, driver_name: &str) {
        let mut fsd_map = self.failsafe_statuses.borrow_mut();
        let Some(fsd) = fsd_map.get_mut(&type_index) else {
            return;
        };
        let mut preloaded = self.preloaded_statuses.borrow_mut();
        let (channels, temps) = preloaded
            .entry(type_index)
            .or_insert_with(|| (Vec::new(), Vec::new()));
        let (newly_failsafing, just_recovered) = fsd.tick_per_channel_staleness(channels, temps);
        if newly_failsafing {
            let device_name = self.log_device_name(type_index, driver_name);
            error!(
                "Significant issue retrieving status for hwmon \
                 device: {device_name}. Substituting failsafe \
                 values for stale channels."
            );
        }
        if just_recovered {
            let device_name = self.log_device_name(type_index, driver_name);
            info!(
                "Recovered from failsafe for hwmon device: {device_name}. \
                 Resuming normal status reads."
            );
        }
    }

    /// Failsafe call sites address devices by type index, so this maps back to the UID that the
    /// user's override is keyed by.
    fn log_device_name(&self, type_index: TypeIndex, driver_name: &str) -> String {
        let device_uid = self
            .devices
            .iter()
            .find(|(_, (device, _))| device.borrow().type_index == type_index)
            .map(|(uid, _)| uid.clone());
        match device_uid {
            Some(uid) => self.overrides.log_device_name(&uid, driver_name),
            None => driver_name.to_string(),
        }
    }

    /// Moves settings written under the legacy, path-derived UID onto `device_uid`.
    ///
    /// Runs before this device's first settings lookup, so the very first boot after the
    /// change already resolves them. A no-op for every device whose identifier chain is
    /// unchanged, which is everything that is not an `sd` disk or an i2c client.
    ///
    /// The document is persisted on the normal save path rather than here. Re-running is
    /// harmless: once the legacy entry is gone there is nothing left to move.
    async fn migrate_legacy_device_uid(
        &self,
        path: &Path,
        device_name: &str,
        device_uid: &DeviceUID,
        assigned_uids: &HashSet<UID>,
        identity: &IdentityReader,
    ) -> Result<(), Stalled> {
        let legacy_identifier =
            devices::get_legacy_device_unique_id(path, device_name, identity).await?;
        let legacy_uid =
            Device::create_uid_from(device_name, DeviceType::Hwmon, 0, Some(&legacy_identifier));
        if legacy_uid == *device_uid {
            return Ok(());
        }
        // Another device in this batch answers to the legacy UID, so those settings are its
        // own. Reachable when two drives share a serial: the first keeps the serial-derived
        // UID while this one falls back to its wwid.
        if assigned_uids.contains(&legacy_uid) {
            return Ok(());
        }
        let rewrites = self.uid_migration.migrate(&legacy_uid, device_uid).await;
        if rewrites == 0 {
            return Ok(());
        }
        info!(
            "Migrated {rewrites} saved setting(s) for {device_name} onto a stable identifier, \
             so they no longer depend on a sysfs path that can change between boots"
        );
        Ok(())
    }

    /// Logs only on the 2nd occurrence: the first can be initialization, where some devices are
    /// under extra load.
    fn log_slow_device(&self, type_index: TypeIndex, driver_name: &str) {
        let slot = self
            .delay_logged
            .get(&type_index)
            .expect("invariant: delay_logged entry exists for every registered device type_index");
        let slow_device_trigger_count = slot.get();
        if slow_device_trigger_count > 1 {
            return;
        }
        if slow_device_trigger_count == 1 {
            let log_level = if driver_name == DRIVETEMP {
                log::Level::Debug
            } else {
                log::Level::Warn
            };
            log!(
                log_level,
                "Slow HWMon Device detected for: {driver_name}. \
                This device may be slow to update and respond."
            );
        }
        slot.replace(slow_device_trigger_count + 1);
    }

    async fn get_permit_with_write_timeout(
        &self,
        type_index: TypeIndex,
        driver_name: &str,
        channel_name: &str,
    ) -> Result<SemaphorePermit<'_>> {
        tokio::select! {
            () = rt::sleep(self.device_write_permit_timeout) => Err(anyhow!(
                "TIMEOUT HWMon device: {driver_name} channel: {channel_name}; waiting to apply \
                fan speed. There will be significant issues handling this device due to extreme lag."
            )),
            device_permit = self.device_permits
                .get(&type_index)
                .expect("invariant: device_permits entry exists for every registered device type_index")
                .acquire() => device_permit.map_err(|e| anyhow!(e)),
        }
    }

    /// Drop one channel's cache entry on every firmware-control
    /// transition (`manual_control`, `reset`, `speed_profile`); the
    /// next preload reseeds. No-op for fast devices.
    fn invalidate_duty_cache_entry(&self, type_index: TypeIndex, channel_name: &str) {
        let Some(cache) = self.duty_cache.get(&type_index) else {
            return;
        };
        cache.borrow_mut().remove(channel_name);
    }

    /// If init extract exceeded the slow-device threshold, flag the
    /// device and seed the duty cache. `next_verify_at` is staggered
    /// across `DUTY_CACHE_VERIFY_INTERVAL` so only ~one channel
    /// verifies per tick.
    fn detect_slow_and_seed_duty_cache(
        &mut self,
        type_index: TypeIndex,
        extract_elapsed: Duration,
        driver_name: &str,
        channel_statuses: &[ChannelStatus],
    ) {
        if (extract_elapsed > self.slow_device_init_threshold).not() {
            return;
        }
        info!(
            "Slow HWMon device detected: {driver_name} took {extract_elapsed:?} for initial \
             reads (budget {:?}); enabling duty cache.",
            self.slow_device_init_threshold
        );
        self.slow_devices.insert(type_index);
        let fan_count = channel_statuses
            .iter()
            .filter(|s| s.duty.is_some() || s.rpm.is_some())
            .count()
            .max(1);
        let mut entries = HashMap::with_capacity(channel_statuses.len());
        let now = Instant::now();
        let mut fan_index = 0_u32;
        #[allow(clippy::cast_precision_loss)]
        let fan_count_f64 = fan_count as f64;
        for status in channel_statuses {
            let Some(duty) = status.duty else {
                continue;
            };
            fan_index += 1;
            let stagger = DUTY_CACHE_VERIFY_INTERVAL.mul_f64(f64::from(fan_index) / fan_count_f64);
            // Round f64 → Duty (u8) so the write-skip path can
            // compare apples-to-apples.
            #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
            let duty_u8 = duty.round().clamp(0.0, 100.0) as Duty;
            entries.insert(
                status.name.clone(),
                DutyCacheEntry {
                    last_known: duty_u8,
                    next_verify_at: now + stagger,
                },
            );
        }
        self.duty_cache
            .insert(type_index, Rc::new(RefCell::new(entries)));
    }

    /// Detached task that re-acquires the permit and holds it for
    /// the command delay so post-preload waiters observe the gap.
    fn spawn_command_delay_holder(&self, type_index: TypeIndex, delay_millis: u16) {
        if delay_millis == 0 {
            return;
        }
        let Some(permit) = self.device_permits.get(&type_index) else {
            return;
        };
        let permit = Rc::clone(permit);
        rt::spawn(async move {
            let Ok(_held) = permit.acquire().await else {
                // Semaphore closed; daemon is shutting down.
                return;
            };
            apply_device_command_delay(delay_millis).await;
        });
    }

    /// One writer task per device, spawned after `load_device_delays`.
    fn spawn_writer_tasks(&self) {
        let write_permit_timeout = self.device_write_permit_timeout;
        for (device_uid, (device_lock, driver)) in &self.devices {
            let type_index = device_lock.borrow().type_index;
            let Some(mailbox) = self.writers.get(&type_index) else {
                continue;
            };
            let Some(semaphore) = self.device_permits.get(&type_index) else {
                continue;
            };
            let task = WriterTask {
                type_index,
                mailbox: Rc::clone(mailbox),
                semaphore: Rc::clone(semaphore),
                driver: Rc::clone(driver),
                config: Rc::clone(&self.config),
                preloaded_statuses: Rc::clone(&self.preloaded_statuses),
                duty_cache: self.duty_cache.get(&type_index).map(Rc::clone),
                shutdown: self.shutdown_token.clone(),
                write_permit_timeout,
                fan_control_param: self.fan_control_param(driver),
                delay_millis: self.device_delay(device_uid),
            };
            rt::spawn(run_writer_task(task));
        }
    }

    fn fan_control_param(&self, driver: &HwmonDriverInfo) -> Option<PathBuf> {
        let fan_control = FanControlToggleDriver::of(&driver.hwmon_name)?;
        Some(self.fan_control_option.param(fan_control, driver))
    }

    async fn channel_attributes_inner(
        &self,
        type_index: TypeIndex,
        driver: &HwmonDriverInfo,
        channel: &HwmonChannelInfo,
        drivetemp_suspended: bool,
    ) -> Result<Vec<ChannelAttribute>> {
        // Reading a sleeping drive's attributes would spin it up.
        if drivetemp_suspended {
            return Ok(Vec::new());
        }
        let semaphore = self.device_permits.get(&type_index).expect(
            "invariant: device_permits entry exists for every registered device type_index",
        );
        let device_label = format!("HWMon device: {} channel: {}", driver.name, channel.name);
        // One hold for the whole pass: at most one read per attribute file this channel has.
        let _permit = tokio::select! {
            () = self.shutdown_token.cancelled() => return Ok(Vec::new()),
            permit = attributes::acquire_permit(
                semaphore,
                self.device_read_permit_timeout,
                &device_label,
            ) => permit?,
        };
        let attributes = attributes::read_channel_attributes(driver, channel).await;
        debug_assert!(attributes.len() <= MAX_CHANNEL_ATTRIBUTES);
        Ok(attributes)
    }

    /// `restore_after_sleep` within `budget`, which bounds the whole pass. A request still
    /// waiting when it runs out stays queued for its device.
    async fn restore_after_sleep_inner(&self, budget: Duration) {
        debug_assert!(budget > Duration::ZERO);
        let restore = async {
            // One at a time: the DIMMs share one bus, and a busy bus is what this recovers
            // from.
            for (_device_lock, hwmon_driver) in self.devices.values() {
                if spd5118::affects(&hwmon_driver.hwmon_name).not() {
                    continue;
                }
                let bus = spd5118::reenable_sensors(
                    &hwmon_driver.path,
                    &hwmon_driver.channels,
                    &hwmon_driver.io,
                )
                .await;
                // The others would each wait out a reply timeout on the same bus.
                if bus == spd5118::SensorBus::Stalled {
                    break;
                }
            }
        };
        if rt::timeout(budget, restore).await.is_err() {
            // Names nothing the user can do, so not a warning.
            info!(
                "Restoring the hwmon devices after waking took longer than {budget:?}, \
                 leaving the rest as they are. A DDR5 temperature sensor may read 0."
            );
        }
    }

    async fn set_fan_control_toggle_inner(
        &self,
        device_uid: &UID,
        enable: bool,
    ) -> Result<FanControlToggleChange> {
        let Some((device_lock, hwmon_driver)) = self.devices.get(device_uid) else {
            let msg = format!("Device: {device_uid}");
            return Err(CCError::NotFound { msg }.into());
        };
        let label = self
            .overrides
            .resolve_device_label(device_uid, &hwmon_driver.name);
        let driver = FanControlToggleDriver::of(&hwmon_driver.hwmon_name)
            .ok_or_else(|| anyhow!("\"{label}\" has no fan control toggle"))?;
        let type_index = device_lock.borrow().type_index;
        // Held to the end, so the writer cannot take a fan again before the option is off.
        let _device_permit = self
            .get_permit_with_write_timeout(type_index, &hwmon_driver.name, "fan_control")
            .await
            .map_err(|err| {
                let message = format!("Fan control of \"{label}\" was not changed");
                with_cause(err, &message)
            })?;
        // The shutdown reset has the last word on every fan.
        if self.shutdown_token.is_cancelled() {
            return Err(anyhow!(
                "Fan control of \"{label}\" was not changed: the daemon is shutting down"
            ));
        }
        let was_on = self
            .save_fan_control_toggle(driver, enable, hwmon_driver, &label)
            .await?;
        // An option that cannot be read may well be on.
        let needs_hand_back = enable.not() && was_on != Some(false);
        if needs_hand_back {
            let handed_back = self
                .hand_back_before_off(driver, device_uid, hwmon_driver, &label)
                .await;
            if handed_back.is_err() {
                return Ok(FanControlToggleChange {
                    toggle: driver.toggle(true),
                    result: handed_back,
                });
            }
        }
        let change = self
            .apply_fan_control_toggle(driver, enable, device_lock, hwmon_driver, &label)
            .await;
        if change.toggle.is_on {
            // The option may have been off since the last switch, and a `ThinkPad` fan runs on
            // automatic after its driver loads.
            self.force_next_fan_writes(type_index, hwmon_driver);
        } else if enable.not() {
            self.void_every_queued_write(type_index);
        }
        Ok(change)
    }

    /// Returns the live state with the outcome, as a failed change may still have taken effect.
    async fn apply_fan_control_toggle(
        &self,
        driver: FanControlToggleDriver,
        enable: bool,
        device_lock: &DeviceLock,
        hwmon_driver: &HwmonDriverInfo,
        label: &str,
    ) -> FanControlToggleChange {
        let option = &self.fan_control_option;
        let applied = option.apply(driver, hwmon_driver, enable).await;
        let is_on = option
            .read(driver, hwmon_driver)
            .await
            .unwrap_or(applied.is_ok() && enable);
        driver.set_info(&mut device_lock.borrow_mut().info, Some(is_on));
        let state = if is_on { "on" } else { "off" };
        let set_elsewhere = || {
            anyhow!(
                "something else on this system also sets the fan_control option of {}",
                driver.module_name()
            )
        };
        let result = match applied {
            Ok(()) if is_on == enable => {
                info!("Fan control of \"{label}\" is {state}");
                Ok(())
            }
            applied if is_on && enable.not() => {
                let err = applied.err().unwrap_or_else(set_elsewhere);
                Err(self.save_as_still_on(driver, label, err).await)
            }
            Err(err) => {
                let message = format!(
                    "Fan control of \"{label}\" is {state}, but the change is not complete. It \
                     is saved, so a reboot applies it. {err}"
                );
                Err(err.context(message))
            }
            Ok(()) => {
                let message = format!("Fan control of \"{label}\" is still {state}");
                Err(with_cause(set_elsewhere(), &message))
            }
        };
        FanControlToggleChange {
            toggle: driver.toggle(is_on),
            result,
        }
    }

    /// Returns whether the option was on before, or `None` when it cannot be read.
    async fn save_fan_control_toggle(
        &self,
        driver: FanControlToggleDriver,
        enable: bool,
        hwmon_driver: &HwmonDriverInfo,
        label: &str,
    ) -> Result<Option<bool>> {
        let option = &self.fan_control_option;
        let was_on = option.read(driver, hwmon_driver).await;
        // Asahi kernels 6.12 to 6.16 do not have it. A ThinkPad whose module failed to load does
        // not either, and trying again is the way out of that.
        if was_on.is_none() && driver == FanControlToggleDriver::MacSmc {
            return Err(anyhow!(
                "Fan control of \"{label}\" was not changed: its driver has no fan_control option"
            ));
        }
        option.save(driver, enable).await.map_err(|err| {
            let message = format!("Fan control of \"{label}\" was not changed");
            with_cause(err, &message)
        })?;
        Ok(was_on)
    }

    /// Hands every fan back before the option goes off, as nobody can afterwards. On a failure
    /// the option stays on, and is saved so.
    async fn hand_back_before_off(
        &self,
        driver: FanControlToggleDriver,
        device_uid: &UID,
        hwmon_driver: &HwmonDriverInfo,
        label: &str,
    ) -> Result<()> {
        match self.hand_back_every_fan(device_uid, hwmon_driver).await {
            Ok(()) => Ok(()),
            Err(err) => Err(self.save_as_still_on(driver, label, err).await),
        }
    }

    /// For a switch-off that failed with `err`. Left saved as off, the option would go off at the
    /// next boot, while the fan settings that need it stay saved.
    async fn save_as_still_on(
        &self,
        driver: FanControlToggleDriver,
        label: &str,
        err: anyhow::Error,
    ) -> anyhow::Error {
        let message = match self.fan_control_option.save(driver, true).await {
            Ok(()) => format!("Fan control of \"{label}\" stays on: {err}"),
            Err(save_err) => format!(
                "Fan control of \"{label}\" stays on, but a reboot turns it off: {err}; the saved \
                 setting could not be restored: {save_err}"
            ),
        };
        err.context(message)
    }

    /// Stops at the first failure: fan control then stays on, so the other fans keep their speed.
    /// The caller has the saved settings of the ones already handed back applied again.
    async fn hand_back_every_fan(
        &self,
        device_uid: &UID,
        hwmon_driver: &HwmonDriverInfo,
    ) -> Result<()> {
        let type_index = self.devices[device_uid].0.borrow().type_index;
        debug_assert!(
            self.device_permits[&type_index].available_permits() == 0,
            "the caller holds the device permit, or the writer could take a fan again"
        );
        self.force_next_fan_writes(type_index, hwmon_driver);
        for channel_info in &hwmon_driver.channels {
            if channel_info.hwmon_type != HwmonChannelType::Fan {
                continue;
            }
            if channel_info.caps.is_fan_controllable().not() {
                continue;
            }
            let handed_back = hand_back_fan(hwmon_driver, channel_info).await;
            handed_back.map_err(|err| {
                let label =
                    self.overrides
                        .resolve_channel_label(device_uid, &channel_info.name, None);
                let message = format!("\"{label}\" could not be handed back to the firmware");
                with_cause(err, &message)
            })?;
        }
        Ok(())
    }

    /// Callers hold the device permit, so no write already queued has reached the driver.
    fn void_every_queued_write(&self, type_index: TypeIndex) {
        debug_assert_eq!(self.device_permits[&type_index].available_permits(), 0);
        let Some(mailbox) = self.writers.get(&type_index) else {
            return;
        };
        for channel_index in 0..mailbox.fans.len() {
            mailbox.void_queued_writes(channel_index);
        }
    }

    /// A reset, manual control and a hardware curve go through here, so no earlier write can reach
    /// the fan after them. Two changes do not: fan control going off voids the writes of every fan
    /// at once, and the shutdown reset runs after the writer is cancelled.
    ///
    /// Returns the device's permit, or `None` once shutdown has begun: its reset has the last word
    /// on the fan, so the caller must write nothing.
    async fn take_over_fan(
        &self,
        type_index: TypeIndex,
        hwmon_driver: &HwmonDriverInfo,
        channel_info: &HwmonChannelInfo,
    ) -> Result<Option<SemaphorePermit<'_>>> {
        let channel_name = channel_info.name.as_str();
        if let Some(mailbox) = self.writers.get(&type_index) {
            mailbox.void_queued_writes(channel_index(hwmon_driver, channel_info)?);
        }
        let permit = tokio::select! {
            biased;
            () = self.shutdown_token.cancelled() => {
                debug!(
                    "HWMon change skipped during shutdown: {}:{channel_name}",
                    hwmon_driver.name
                );
                return Ok(None);
            }
            permit = self.get_permit_with_write_timeout(
                type_index,
                &hwmon_driver.name,
                channel_name,
            ) => permit?,
        };
        // Not before: a write that held the permit has just cached its duty.
        self.invalidate_duty_cache_entry(type_index, channel_name);
        Ok(Some(permit))
    }

    /// A Profile that runs on through a switch must write to its fan again, also when its duty
    /// matches the one last read.
    fn force_next_fan_writes(&self, type_index: TypeIndex, hwmon_driver: &HwmonDriverInfo) {
        for channel_info in &hwmon_driver.channels {
            if channel_info.hwmon_type == HwmonChannelType::Fan {
                self.invalidate_duty_cache_entry(type_index, &channel_info.name);
            }
        }
        let Some(mailbox) = self.writers.get(&type_index) else {
            return;
        };
        for fan in &mailbox.fans {
            fan.force_next_write.set(true);
        }
    }
}

/// What decides a hwmon device's UID: its identifier, and the tiebreakers tried on a collision.
struct HwmonIdentity {
    identifier: UID,
    wwid: String,
    serial: String,
}

/// Clears `preload_in_flight` on drop so a panic / cancellation
/// cannot wedge subsequent ticks into permanent coalesce-skip.
struct PreloadInFlightGuard {
    flag: Rc<Cell<bool>>,
}

impl Drop for PreloadInFlightGuard {
    fn drop(&mut self) {
        self.flag.set(false);
    }
}

struct WriterTask {
    type_index: TypeIndex,
    mailbox: Rc<WriterMailbox>,
    semaphore: Rc<Semaphore>,
    driver: Rc<HwmonDriverInfo>,
    config: Rc<Config>,
    /// Shared with `HwmonRepo` for the write-skip lookup; read-only
    /// from the writer task.
    preloaded_statuses: Rc<RefCell<HashMap<TypeIndex, (Vec<ChannelStatus>, Vec<TempStatus>)>>>,
    /// `Some` only for slow devices. Writes update `last_known`;
    /// `next_verify_at` advances only on real verification reads.
    duty_cache: Option<Rc<RefCell<HashMap<ChannelName, DutyCacheEntry>>>>,
    shutdown: CancellationToken,
    write_permit_timeout: Duration,
    /// `None` for a driver without a `fan_control` option.
    fan_control_param: Option<PathBuf>,
    delay_millis: u16,
}

async fn read_one_fan_status_for(
    driver: &Rc<HwmonDriverInfo>,
    channel: &HwmonChannelInfo,
) -> Option<ChannelStatus> {
    match &driver.apple_fans {
        Some(apple_fans) => apple_fans.read_one_fan_status(driver, channel).await,
        None => fans::read_one_fan_status(driver, channel).await,
    }
}

/// An Apple device reads through its own driver, so the duty of its fans is there from the first
/// status on, as it is in every later one.
async fn extract_initial_fan_statuses(driver: &Rc<HwmonDriverInfo>) -> Vec<ChannelStatus> {
    if driver.apple_fans.is_none() {
        return fans::extract_fan_statuses(driver).await.0;
    }
    let mut statuses = Vec::with_capacity(driver.channels.len());
    for channel in &driver.channels {
        if channel.hwmon_type != HwmonChannelType::Fan {
            continue;
        }
        if let Some(status) = read_one_fan_status_for(driver, channel).await {
            statuses.push(status);
        }
    }
    statuses
}

async fn read_one_fan_rpm_only_for(
    driver: &Rc<HwmonDriverInfo>,
    channel: &HwmonChannelInfo,
) -> Option<Option<u32>> {
    match &driver.apple_fans {
        Some(apple_fans) => apple_fans.read_one_fan_rpm_only(driver, channel).await,
        None => fans::read_one_fan_rpm_only(driver, channel).await,
    }
}

/// Each iteration swaps `pending` with a reused empty buffer so concurrent enqueues run next
/// round rather than merging into the in-flight drain. Multi-entry waves are then ordered by
/// per-channel `last_processed`: on a slow device a fixed order would keep re-servicing the head
/// channel while the tail starves.
async fn run_writer_task(task: WriterTask) {
    let channel_count = task.driver.channels.len();
    debug_assert_eq!(
        task.mailbox.pending.borrow().len(),
        channel_count,
        "the mailbox has one slot per channel"
    );
    let mut buffer = empty_pending(channel_count);
    let mut entries: Vec<(usize, PendingWrite)> = Vec::with_capacity(channel_count);
    let mut last_processed: Vec<u64> = vec![0; channel_count];
    let mut process_counter: u64 = 0;
    loop {
        // The biased select in `acquire_write_permit` is what stops a write after the shutdown
        // reset. Cancelling first here keeps a cancelled writer from consuming force flags and
        // pending writes it will never apply.
        tokio::select! {
            biased;
            () = task.shutdown.cancelled() => {
                cancel_remaining_waiters(&task.mailbox);
                return;
            }
            () = task.mailbox.notify.notified() => {}
        }
        debug_assert!(
            buffer.iter().all(Option::is_none),
            "buffer must start each iteration empty"
        );
        debug_assert!(entries.is_empty(), "entries scratch must start empty");
        swap_pending_into(&task.mailbox, &mut buffer);
        order_entries_by_starvation(&mut buffer, &mut entries, &last_processed);
        for (channel_index, pending) in entries.drain(..) {
            run_one_pending_write(&task, channel_index, pending).await;
            // Increment first so any "processed" value is >= 1 and
            // distinguishable from the never-serviced default of 0.
            process_counter = process_counter.wrapping_add(1);
            last_processed[channel_index] = process_counter;
        }
    }
}

/// Drains `buffer` into `entries` ordered ascending by
/// `last_processed`, both by channel index. A never-serviced channel
/// counts 0 and sorts to the head; among already-serviced channels,
/// the one whose write happened longest ago goes next. Single-entry
/// waves short-circuit since order is trivial there.
fn order_entries_by_starvation(
    buffer: &mut [Option<PendingWrite>],
    entries: &mut Vec<(usize, PendingWrite)>,
    last_processed: &[u64],
) {
    debug_assert_eq!(buffer.len(), last_processed.len());
    entries.extend(
        buffer
            .iter_mut()
            .enumerate()
            .filter_map(|(channel_index, slot)| Some((channel_index, slot.take()?))),
    );
    if entries.len() <= 1 {
        return;
    }
    // Unstable, as a stable sort may allocate; the index breaks ties, so the order stays fixed.
    entries.sort_unstable_by_key(|(channel_index, _)| {
        (last_processed[*channel_index], *channel_index)
    });
}

/// An `ignore` statement is final: it is the user's own file saying to hide the sensor, so we
/// respect it rather than offering a way around it. Each dropped channel is logged with the chip
/// and the file that hid it, which is the file to edit to get it back.
fn drop_ignored_channels(
    overrides: &OverridesController,
    chip: Option<&ChipName>,
    channels: &mut Vec<HwmonChannelInfo>,
) -> Vec<ChannelName> {
    let mut dropped = Vec::new();
    channels.retain(|channel| {
        let feature = sensors_feature_name(channel);
        let Some(source) = overrides.sensors_conf_ignore_source(chip, &feature) else {
            return true;
        };
        // `chip` is Some here: without it there is no configuration to match against.
        let chip_name = chip.map(ToString::to_string).unwrap_or_default();
        info!(
            "Hiding channel {} of {chip_name}: ignored by {}",
            channel.name,
            source.display()
        );
        dropped.push(channel.name.clone());
        false
    });
    dropped
}

/// The temp label to show: a label the user wrote in their lm-sensors configuration is used
/// verbatim, the same as one of our own overrides. Only detected labels are title-cased, since
/// they come from the driver and are not written for display.
fn resolve_temp_label(
    overrides: &OverridesController,
    chip: Option<&ChipName>,
    channel: &HwmonChannelInfo,
) -> String {
    if let Some((label, source)) = overrides.sensors_conf_label_source(chip, &channel.name) {
        log_applied_label(chip, &channel.name, label, source);
        return label.to_owned();
    }
    channel
        .label
        .as_ref()
        .map_or_else(|| channel.name.to_title_case(), |l| l.to_title_case())
}

/// The same for channels that keep the driver's label as it is, where an absent label means the
/// UI falls back to the channel name.
fn resolve_channel_label(
    overrides: &OverridesController,
    chip: Option<&ChipName>,
    channel: &HwmonChannelInfo,
) -> Option<String> {
    let feature = sensors_feature_name(channel);
    if let Some((label, source)) = overrides.sensors_conf_label_source(chip, &feature) {
        log_applied_label(chip, &feature, label, source);
        return Some(label.to_owned());
    }
    channel.label.clone()
}

/// The libsensors feature name a sensors.conf statement matches against. Temps and fans
/// already carry it as their channel name, but a power channel is named after the raw
/// sysfs file it reads (`power1_average`, `power1_input`), whose feature name is `power1`.
/// Matching on the file name meant the canonical `ignore power1` silently did nothing.
fn sensors_feature_name(channel: &HwmonChannelInfo) -> Cow<'_, str> {
    match channel.hwmon_type {
        HwmonChannelType::Power => Cow::Owned(format!("power{}", channel.number)),
        _ => Cow::Borrowed(&channel.name),
    }
}

fn log_applied_label(chip: Option<&ChipName>, channel_name: &str, label: &str, source: &Path) {
    // `chip` is Some here: without it there is no configuration to match against.
    let chip_name = chip.map(ToString::to_string).unwrap_or_default();
    info!(
        "Labeling channel {channel_name} of {chip_name} as \"{label}\": from {}",
        source.display()
    );
}

/// Where a channel of the driver has its slot in the mailbox.
fn channel_index(driver: &HwmonDriverInfo, channel_info: &HwmonChannelInfo) -> Result<usize> {
    driver
        .channels
        .iter()
        .position(|channel| std::ptr::eq(channel, channel_info))
        .with_context(|| {
            format!(
                "No writer slot for HWMon device {} channel {}",
                driver.name, channel_info.name
            )
        })
}

fn swap_pending_into(mailbox: &WriterMailbox, buffer: &mut Vec<Option<PendingWrite>>) {
    let mut pending = mailbox.pending.borrow_mut();
    debug_assert_eq!(pending.len(), buffer.len());
    mem::swap(&mut *pending, buffer);
}

/// Puts a fresh pending write in the channel's slot, replacing any
/// waiting one. Borrow of `pending` is released before the caller
/// awaits. The superseded waiter resolves Ok because the latest
/// target supplants its intent and is what the writer will apply;
/// callers only see Err when the actual hardware write fails or is
/// void.
fn enqueue_pending_write(
    mailbox: &WriterMailbox,
    channel_index: usize,
    target_duty: Duty,
) -> Reply<'_, Result<()>> {
    debug_assert!(target_duty <= 100, "caller must validate target_duty");
    let (waiter, reply) = mailbox.replies.channel();
    let write = PendingWrite {
        target_duty,
        handover_count: mailbox.fans[channel_index].handover_count.get(),
        waiter,
    };
    let superseded = mailbox.pending.borrow_mut()[channel_index].replace(write);
    if let Some(superseded) = superseded {
        let answer = mailbox.check_not_void(channel_index, &superseded);
        superseded.waiter.send(answer);
    }
    reply
}

/// Sync (no `.await`) so it can run inside the writer task's
/// shutdown branch with the `pending` borrow held.
fn cancel_remaining_waiters(mailbox: &WriterMailbox) {
    for slot in mailbox.pending.borrow_mut().iter_mut() {
        if let Some(pending) = slot.take() {
            pending
                .waiter
                .send(Err(anyhow!("HWMon writer cancelled: daemon shutting down")));
        }
    }
}

async fn run_one_pending_write(task: &WriterTask, channel_index: usize, mut pending: PendingWrite) {
    debug_assert!(
        pending.target_duty <= 100,
        "enqueue_pending_write validates"
    );
    let channel = &task.driver.channels[channel_index];
    let fan = &task.mailbox.fans[channel_index];
    // Before the force flag, which the fan's new owner may have set for its own write.
    if let Err(voided) = task.mailbox.check_not_void(channel_index, &pending) {
        pending.waiter.send(Err(voided));
        return;
    }
    let channel_name = channel.name.as_str();
    // Cleared before the write and not after it, so one set meanwhile stays for the next write.
    let mut force_write = fan.force_next_write.take();
    if force_write.not() && current_duty_matches_target(task, channel_name, pending.target_duty) {
        pending.waiter.send(Ok(()));
        return;
    }
    let permit = match acquire_write_permit(task, channel_name).await {
        Ok(permit) => permit,
        Err(message) => {
            rearm_force(fan, force_write);
            pending.waiter.send(Err(anyhow!(message)));
            return;
        }
    };
    pending = take_fresher_pending(task, channel_index, pending);
    if let Err(voided) = task.mailbox.check_not_void(channel_index, &pending) {
        pending.waiter.send(Err(voided));
        return;
    }
    // The fresher write may be the one that its fan's new owner needs.
    force_write |= fan.force_next_write.take();
    // Re-check write-skip with the (possibly updated) target so a
    // refreshed value that already matches preloaded duty does not
    // cost a sysfs write. Still bypassed when `force_write` is set:
    // the anchor must reach sysfs even if a later enqueue happened
    // to match preloaded duty.
    if force_write.not() && current_duty_matches_target(task, channel_name, pending.target_duty) {
        pending.waiter.send(Ok(()));
        drop(permit);
        return;
    }
    debug!(
        "Applying HWMON device: {} channel: {channel_name}; Device Duty: {}%",
        task.driver.name, pending.target_duty
    );
    let was_taken = fan_is_taken(&task.driver, channel);
    let result =
        apply_pwm_duty_write(&task.config, &task.driver, channel, pending.target_duty).await;
    if result.is_err() {
        rearm_force(fan, force_write);
    }
    if result.is_err() && was_taken.not() {
        forget_fan_if_control_is_off(task, channel).await;
    }
    apply_device_command_delay(task.delay_millis).await;
    drop(permit);
    if result.is_ok() {
        record_written_duty(task, channel_name, pending.target_duty);
    }
    pending.waiter.send(result);
}

/// A write marks the fan as taken, also one refused because another tool turned fan control off.
/// Left marked, every later reset would try a hand-back that is refused as well.
async fn forget_fan_if_control_is_off(task: &WriterTask, channel: &HwmonChannelInfo) {
    let Some(param) = &task.fan_control_param else {
        return;
    };
    if fan_control_toggle::read_param(param, &task.driver.io).await != Some(false) {
        return;
    }
    match &task.driver.apple_fans {
        Some(apple_fans) => apple_fans.forget_taken(channel.number),
        None => task.driver.taken_channels.release(&channel.name),
    }
}

async fn acquire_write_permit<'t>(
    task: &'t WriterTask,
    channel_name: &str,
) -> Result<SemaphorePermit<'t>, String> {
    let driver_name = task.driver.name.as_str();
    // Cancel first, for the same reason as the writer loop: a free permit after the shutdown
    // reset must not win.
    tokio::select! {
        biased;
        () = task.shutdown.cancelled() => Err(format!(
            "HWMon write cancelled for {driver_name}:{channel_name}: daemon shutting down"
        )),
        () = rt::sleep(task.write_permit_timeout) => Err(format!(
            "TIMEOUT HWMon device: {driver_name} channel: {channel_name}; waiting to apply \
             fan speed. There will be significant issues handling this device due to extreme lag."
        )),
        permit = task.semaphore.acquire() => permit.map_err(|e| format!(
            "HWMon write failed for {driver_name}:{channel_name}: semaphore closed ({e})"
        )),
    }
}

/// Refreshes the target right before issuing the write. On a slow
/// device the buffer takes long enough to drain that the engine's
/// next tick has often already enqueued a newer target for this
/// channel; without this swap we would commit a stale duty to
/// hardware (visible as fans bumping to outdated values), then
/// immediately overwrite it on the next wave. The superseded write
/// is answered `Ok`, unless it is void. Sync borrow only.
fn take_fresher_pending(
    task: &WriterTask,
    channel_index: usize,
    pending: PendingWrite,
) -> PendingWrite {
    let fresh = task
        .mailbox
        .pending
        .borrow_mut()
        .get_mut(channel_index)
        .and_then(Option::take);
    let Some(fresh) = fresh else {
        return pending;
    };
    debug_assert!(fresh.target_duty <= 100, "enqueue_pending_write validates");
    let answer = task.mailbox.check_not_void(channel_index, &pending);
    pending.waiter.send(answer);
    fresh
}

/// `next_verify_at` is unchanged, so writes do not reset the verification clock.
fn record_written_duty(task: &WriterTask, channel_name: &str, duty: Duty) {
    debug_assert!(duty <= 100, "only a validated duty is written");
    let Some(cache) = task.duty_cache.as_ref() else {
        return;
    };
    let mut entries = cache.borrow_mut();
    // Looked up first, so only a channel's first cached write builds a key.
    if let Some(entry) = entries.get_mut(channel_name) {
        entry.last_known = duty;
    } else {
        entries.insert(
            channel_name.to_owned(),
            DutyCacheEntry {
                last_known: duty,
                next_verify_at: Instant::now() + DUTY_CACHE_VERIFY_INTERVAL,
            },
        );
    }
}

/// A forced write that did not happen is still due.
fn rearm_force(fan: &FanSlot, force_write: bool) {
    if force_write {
        fan.force_next_write.set(true);
    }
}

/// True when the channel's preloaded duty already equals
/// `target_duty`; a missing entry returns false (proceed with write).
/// Always false for a driver whose read-back cannot vouch for the last write.
fn current_duty_matches_target(task: &WriterTask, channel_name: &str, target_duty: Duty) -> bool {
    debug_assert!(target_duty <= 100, "caller must validate target_duty");
    if let Some(apple_fans) = &task.driver.apple_fans {
        if apple_fans.read_back_tracks_target().not() {
            return false;
        }
    }
    let map = task.preloaded_statuses.borrow();
    let Some((channels, _)) = map.get(&task.type_index) else {
        return false;
    };
    let Some(status) = channels.iter().find(|c| c.name == channel_name) else {
        return false;
    };
    let Some(current_duty) = status.duty else {
        return false;
    };
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    let current_u8 = current_duty.round().clamp(0.0, 100.0) as Duty;
    debug_assert!(current_u8 <= 100, "ChannelStatus.duty must be 0..=100");
    current_u8 == target_duty
}

async fn apply_pwm_duty_write(
    config: &Rc<Config>,
    driver: &Rc<HwmonDriverInfo>,
    channel_info: &HwmonChannelInfo,
    target_duty: Duty,
) -> Result<()> {
    let channel_name = channel_info.name.as_str();
    if channel_info.hwmon_type != HwmonChannelType::Fan {
        return Err(anyhow!(
            "Channel not found while writing HWMon {}:{channel_name}",
            driver.name
        ));
    }
    if let Some(apple_fans) = &driver.apple_fans {
        return apple_fans
            .set_fan_duty(channel_info.number, target_duty, &driver.io)
            .await;
    }
    driver.taken_channels.mark(channel_name);
    if driver.name == devices::DEVICE_NAME_THINK_PAD {
        thinkpad::apply_speed_fixed(config, driver, channel_info, target_duty).await
    } else {
        fans::set_pwm_duty(&driver.path, channel_info, target_duty, &driver.io)
            .await
            .map_err(|err| {
                anyhow!(
                    "Error on {}:{channel_name} for device duty {target_duty}% - {err}",
                    driver.name
                )
            })
    }
}

/// Callers hold the device's permit.
async fn hand_back_fan(
    hwmon_driver: &HwmonDriverInfo,
    channel_info: &HwmonChannelInfo,
) -> Result<()> {
    debug_assert_eq!(channel_info.hwmon_type, HwmonChannelType::Fan);
    match &hwmon_driver.apple_fans {
        Some(apple_fans) => {
            apple_fans
                .set_to_auto_control(channel_info.number, &hwmon_driver.io)
                .await
        }
        None => hand_back_pwm_fan(hwmon_driver, channel_info).await,
    }
}

/// Callers hold the device's permit.
async fn hand_back_pwm_fan(
    hwmon_driver: &HwmonDriverInfo,
    channel_info: &HwmonChannelInfo,
) -> Result<()> {
    debug_assert!(hwmon_driver.apple_fans.is_none());
    fans::set_pwm_enable_to_default_or_auto(
        &hwmon_driver.path,
        channel_info,
        fans::pwm_enable_fallback(hwmon_driver.kernel_driver.as_deref(), channel_info),
        &hwmon_driver.io,
    )
    .await
    .inspect(|()| hwmon_driver.taken_channels.release(&channel_info.name))
}

/// Only a fan the daemon has driven gets a reset, so one left to the firmware or to another tool
/// is not overwritten.
fn fan_is_taken(driver: &HwmonDriverInfo, channel_info: &HwmonChannelInfo) -> bool {
    match &driver.apple_fans {
        Some(apple_fans) => apple_fans.is_taken(channel_info.number),
        None => driver.taken_channels.is_taken(&channel_info.name),
    }
}

#[async_trait(?Send)]
impl Repository for HwmonRepo {
    fn device_type(&self) -> DeviceType {
        DeviceType::Hwmon
    }

    fn unreachable_devices(&self) -> Vec<UnreachableRef> {
        let mut out = Vec::new();
        for (device_uid, (_, driver)) in &self.devices {
            let DeviceHealth::Unreachable {
                consecutive_timeouts,
            } = driver.io.health()
            else {
                continue;
            };
            out.push(UnreachableRef {
                device_uid: device_uid.clone(),
                device_name: driver.name.clone(),
                consecutive_timeouts,
            });
        }
        out
    }

    fn failsafing(&self) -> Vec<FailsafeRef> {
        let mut out = Vec::new();
        let fsd_map = self.failsafe_statuses.borrow();
        for (device_uid, (device_lock, _)) in &self.devices {
            let type_index = device_lock.borrow().type_index;
            let Some(fsd) = fsd_map.get(&type_index) else {
                continue;
            };
            out.extend(fsd.per_channel_failsafe_refs(device_uid));
        }
        out
    }

    #[allow(clippy::too_many_lines)]
    async fn initialize_devices(&mut self) -> Result<()> {
        debug!("Starting Device Initialization");
        let start_initialization = Instant::now();

        let base_paths = self
            .device_paths_override
            .clone()
            .unwrap_or_else(devices::find_all_hwmon_device_paths);
        if base_paths.is_empty() {
            info!(
                "No HWMon devices were found, try installing lm-sensors and running sensors-detect"
            );
            return Ok(());
        }
        debug!("Detected HWMon device paths: {base_paths:?}");
        let mut hwmon_drivers: Vec<HwmonDriverInfo> = Vec::new();
        let mut chip_names = HashMap::with_capacity(base_paths.len());
        let settings = self.config.get_settings()?;
        // Guards against two devices resolving to the same UID (e.g. two drives whose firmware
        // reports the same wwid, or serial-less duplicates that both hash blank). Candidates are
        // tried strongest first, so a device only loses its hardware identity when every one is
        // shared. The final rung is the sysfs path, which is NOT stable across boots on
        // SCSI/SAS/SATA: which device holds which UID can flip there. Kept as a last resort
        // because location is all that is left to tell two otherwise identical devices apart.
        let mut assigned_uids: HashSet<UID> = HashSet::new();
        // Dropped at the end of init, which ends its thread.
        let identity = IdentityReader::start("hwmon-init", self.device_io_reply_timeout);
        for path in base_paths {
            debug!("Processing HWMon device path: {}", path.display());
            let Ok(device_name) = devices::get_device_name(&path, &identity).await else {
                self.skip_unanswered(&path, &"a hwmon device");
                continue;
            };
            debug!("Detected Device Name: {device_name}");
            if HWMON_DEVICE_NAME_BLACKLIST.contains(&device_name.trim()) {
                self.record_exclusion(&path, HwmonExclusion::ServedByGpuRepository);
                continue;
            }
            if settings.hide_duplicate_devices && self.path_matches_liquidctl_device(&path) {
                info!(
                    "Skipping HWMon detected device: {device_name} due to an existing \
                    duplicate liquidctl device"
                );
                self.record_exclusion(&path, HwmonExclusion::DuplicateOfLiquidctl);
                continue;
            }
            let Ok((u_id, device_uid)) = self
                .resolve_device_uid(&path, &device_name, &mut assigned_uids, &identity)
                .await
            else {
                self.skip_unanswered(&path, &device_name);
                continue;
            };
            let cc_device_setting = self
                .config
                .get_cc_settings_for_device(&device_uid)
                .ok()
                .flatten();
            if cc_device_setting.as_ref().is_some_and(|s| s.disable) {
                info!("Skipping disabled device: {device_name} with UID: {device_uid}");
                self.record_exclusion(&path, HwmonExclusion::UserDisabled);
                continue;
            }
            let disabled_channels = cc_device_setting
                .as_ref()
                .map_or_else(Vec::new, CCDeviceSettings::get_disabled_channels);
            if temps::only_temps_of_another_repo(&path, &device_name) {
                debug!(
                    "No fans or power under {}, and its temps belong to the CPU repository, \
                     skipping.",
                    path.display()
                );
                continue;
            }
            // The chip identity the lm-sensors configuration names, needed here to apply its
            // `ignore` statements, and reused below for the labels and the summary log.
            let Ok(chip) = chip_name::derive(&path, &identity).await else {
                self.skip_unanswered(&path, &device_name);
                continue;
            };
            // Before any value read: detection is exactly where a driver that sleeps inside its
            // sysfs read first bites (issue 609), so it belongs on the device's own thread.
            let io = DeviceIo::isolated_or_inline(&device_name, self.device_io_reply_timeout);
            let mut channels = vec![];
            let apple_driver = apple::detect(&device_name, &path);
            let kernel_driver = devices::get_device_driver_name(&path);
            let detected_fans = match apple_driver {
                Some(apple_driver) => apple_driver.init_fans(&path, &io).await,
                None => fans::init_fans(&path, &device_name, kernel_driver.as_deref(), &io).await,
            };
            let fans = detected_fans.unwrap_or_else(|err| {
                error!("Error initializing Hwmon Fans: {err}");
                Vec::new()
            });
            fans::log_unreadable_fan_speeds(&path, &fans, &io).await;
            // Recorded for both branches, so the report's hidden count is not
            // silently zero on Apple hardware the user has disabled fans on.
            for fan in &fans {
                if disabled_channels.contains(&fan.name) {
                    self.record_excluded_channel(&path, &fan.name, ChannelExclusion::UserDisabled);
                }
            }
            channels.extend(
                fans.into_iter()
                    .filter(|fan| disabled_channels.contains(&fan.name).not()),
            );
            match temps::init_temps(&path, &device_name, &io).await {
                Ok(temps) => channels.extend(
                    temps
                        .into_iter()
                        .filter(|temp| disabled_channels.contains(&temp.name).not())
                        .collect::<Vec<HwmonChannelInfo>>(),
                ),
                Err(err) => error!("Error initializing Hwmon Temps: {err}"),
            }
            match power::init_power(&path, &io).await {
                Ok(power) => channels.extend(
                    power
                        .into_iter()
                        .filter(|power| disabled_channels.contains(&power.name).not())
                        .collect::<Vec<HwmonChannelInfo>>(),
                ),
                Err(err) => error!("Error initializing Hwmon Power: {err}"),
            }
            let ignored_channels =
                drop_ignored_channels(&self.overrides, chip.as_ref(), &mut channels);
            let ignored_count = ignored_channels.len();
            for channel_name in &ignored_channels {
                self.record_excluded_channel(
                    &path,
                    channel_name,
                    ChannelExclusion::IgnoredBySensorsConf,
                );
            }
            // Once the channel set is final, so a disabled or ignored temp is left alone. A
            // sensor left off by a failed resume stays off across a reboot.
            if spd5118::affects(&device_name) {
                spd5118::reenable_sensors(&path, &channels, &io).await;
            }
            if channels.is_empty() {
                if ignored_count > 0 {
                    info!(
                        "Skipping {device_name}: the lm-sensors configuration ignores every one \
                         of its {ignored_count} channel(s)"
                    );
                    self.record_exclusion(&path, HwmonExclusion::AllChannelsIgnored);
                } else {
                    debug!(
                        "No fans, temps, or power detected under {}, skipping.",
                        path.display()
                    );
                }
                continue;
            }
            if let Some(chip) = chip {
                chip_names.insert(path.clone(), chip);
            }
            let drivetemp = if device_name == DRIVETEMP && settings.drivetemp_suspend {
                let block_dev_path = drivetemp::get_verified_block_device_path(&path)
                    .inspect_err(|err| warn!("Error getting block device path: {err}"))
                    .ok();
                DrivetempState {
                    block_dev_path,
                    ioctl_unsupported_logged: Cell::new(false),
                }
            } else {
                DrivetempState::default()
            };
            let apple_fans = match apple_driver {
                Some(apple_driver) => Some(apple_driver.fans(&path, &channels, &io).await),
                None => None,
            };
            if let Err(err) = install_read_registry(&path, None, &mut channels, &io).await {
                error!("Could not install the read table for {device_name}: {err}");
            }
            // Display only, not in the UID: a stall leaves the device without a model.
            let hardware = hardware_info::detect(&path, &device_name, &identity, &io).await;
            debug!("Detected Device Hardware: {hardware:?}");
            let taken_channels = TakenChannels::with_capacity(channels.len());
            let hwmon_driver_info = HwmonDriverInfo {
                hwmon_name: device_name.clone(),
                kernel_driver,
                name: device_name,
                path,
                model: hardware.model,
                details: hardware.details,
                u_id,
                channels,
                drivetemp,
                apple_fans,
                io,
                taken_channels,
            };
            hwmon_drivers.push(hwmon_driver_info);
        }
        devices::name_dimm_devices(&mut hwmon_drivers);
        devices::handle_duplicate_device_names(&mut hwmon_drivers, &identity).await;
        // re-sorted by name to help keep some semblance of order after reboots & device changes.
        hwmon_drivers.sort_by(|d1, d2| d1.name.cmp(&d2.name));

        self.map_into_our_device_model(hwmon_drivers, &chip_names, INIT_EXTRACT_TIMEOUT, &identity)
            .await?;
        self.load_device_delays();
        self.spawn_writer_tasks();

        let mut init_devices = HashMap::new();
        // The libsensors chip name, so that `sensors` output can be matched up with our devices.
        // Our UIDs are stable across boots, the hwmon numbering in the paths is not.
        let mut device_chips = HashMap::with_capacity(self.devices.len());
        for (uid, (device, hwmon_info)) in &self.devices {
            init_devices.insert(uid.clone(), (device.borrow().clone(), hwmon_info.clone()));
            if let Some(chip_name) = chip_names.get(&hwmon_info.path) {
                device_chips.insert(uid.clone(), chip_name.to_string());
            }
        }
        if log::max_level() == log::LevelFilter::Debug {
            info!("Initialized Hwmon Devices: {init_devices:?}, Chip Names: {device_chips:?}");
        } else {
            info!(
                "Initialized Hwmon Devices: {}",
                device_summary::summarize_devices_with_chips(
                    init_devices.values().map(|(device, _)| device),
                    &device_chips
                )
            );
        }
        trace!(
            "Time taken to initialize all Hwmon devices: {:?}",
            start_initialization.elapsed()
        );
        debug!("HWMON Repository initialized");
        Ok(())
    }

    async fn devices(&self) -> DeviceList {
        self.devices
            .values()
            .map(|(device, _)| device.clone())
            .collect()
    }

    async fn preload_statuses(self: Rc<Self>) {
        let start_update = Instant::now();
        // Bump once per tick; round-robin start indices advance
        // together. u64::MAX wrap is unreachable.
        self.tick_count.set(self.tick_count.get().wrapping_add(1));
        // preload_device_statuses self-coalesces and
        // owns its slow-device + staleness logging.
        join_all(
            self.devices
                .iter()
                .map(|(device_uid, (device_lock, driver))| {
                    let type_index = device_lock.borrow().type_index;
                    let self = &self;
                    async move {
                        if let Some(read_elapsed) =
                            self.preload_device_statuses(type_index, driver).await
                        {
                            let device = device_lock.borrow();
                            device.poll_time.record(read_elapsed);
                            // Looked up here, where the device's UID is known: delays are keyed
                            // by it, and a driver carries only the identifier it was hashed
                            // from.
                            self.spawn_command_delay_holder(
                                type_index,
                                self.device_delay(device_uid),
                            );
                        }
                    }
                }),
        )
        .await;
        trace!(
            "STATUS PRELOAD Time taken for all HWMON devices: {:?}",
            start_update.elapsed()
        );
    }

    fn update_statuses(&self, timestamp: DateTime<Local>) -> Result<()> {
        self.store_preloaded_statuses(timestamp);
        Ok(())
    }

    async fn abort_pending(&self) {
        // Free device permits ASAP at shutdown so a slow device's
        // in-flight preload does not keep liqctld's grace window
        // alive past the python service's force-kill deadline.
        // Idempotent with `shutdown` below.
        self.shutdown_token.cancel();
    }

    async fn shutdown(&self) -> Result<()> {
        // Stop accepting writes and unblock pending ones before the
        // reset loop runs.
        self.shutdown_token.cancel();
        let mut failures: Vec<String> = Vec::new();
        for (device_uid, (device_lock, hwmon_driver)) in &self.devices {
            let type_index = device_lock.borrow().type_index;
            // A device that stopped answering during the session may answer now, and this is the
            // most safety-relevant write the daemon makes, so it earns one attempt regardless.
            hwmon_driver.io.allow_probe_now();
            let reset =
                self.reset_device_for_shutdown(device_uid, type_index, hwmon_driver, &mut failures);
            if rt::timeout(SHUTDOWN_RESET_TIMEOUT, reset).await.is_err() {
                // Actionable: an un-reset device keeps the duty the daemon last set instead of
                // returning to firmware control, so name it.
                warn!(
                    "Shutdown reset for HWMon device {} exceeded {:?} and was skipped. Its fans \
                     stay at the last duty set until the firmware takes over.",
                    hwmon_driver.name, SHUTDOWN_RESET_TIMEOUT
                );
                failures.push(format!("{} (timed out)", hwmon_driver.name));
            }
        }
        if failures.is_empty() {
            info!("HWMON Repository shutdown");
            Ok(())
        } else {
            Err(anyhow!(
                "HWMON Repository shutdown completed with {} channel failure(s): {}",
                failures.len(),
                failures.join(", ")
            ))
        }
    }

    async fn apply_setting_reset(&self, device_uid: &UID, channel_name: &str) -> Result<()> {
        let (hwmon_driver, channel_info, type_index) =
            self.get_hwmon_info(device_uid, channel_name)?;
        debug!(
            "Applying HWMON device: {device_uid} channel: {channel_name}; Resetting to Original fan control mode"
        );
        let Some(_device_permit) = self
            .take_over_fan(type_index, hwmon_driver, channel_info)
            .await?
        else {
            return Ok(());
        };
        // Only with the permit: a write that held it may just have taken the fan.
        if fan_is_taken(hwmon_driver, channel_info).not() {
            debug!(
                "Leaving HWMON device: {device_uid} channel: {channel_name} as it is: not taken"
            );
            return Ok(());
        }
        // A locked Apple fan was never taken, so there is nothing to hand back, and its driver
        // would refuse the write.
        let is_locked_apple_fan =
            hwmon_driver.apple_fans.is_some() && channel_info.caps.is_apple_smc().not();
        let result = if is_locked_apple_fan {
            Ok(())
        } else {
            hand_back_fan(hwmon_driver, channel_info).await
        };
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    async fn apply_setting_manual_control(
        &self,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<()> {
        let (hwmon_driver, channel_info, type_index) =
            self.get_hwmon_info(device_uid, channel_name)?;
        // Force the next mailbox write for this channel through to
        // sysfs even when the preloaded duty already matches the
        // engine's target. Anchors manual control on boards whose EC
        // reclaims the hardware fan curve shortly after we set
        // `pwm_enable=1`. See `FanSlot::force_next_write`.
        if let Some(mailbox) = self.writers.get(&type_index) {
            let channel_index = channel_index(hwmon_driver, channel_info)?;
            mailbox.fans[channel_index].force_next_write.set(true);
        }
        let Some(_device_permit) = self
            .take_over_fan(type_index, hwmon_driver, channel_info)
            .await?
        else {
            return Ok(());
        };
        let result = if let Some(apple_fans) = &hwmon_driver.apple_fans {
            apple_fans
                .set_to_manual_control(channel_info.number, &hwmon_driver.io)
                .await
        } else {
            hwmon_driver.taken_channels.mark(channel_name);
            fans::set_pwm_enable(
                fans::PWM_ENABLE_MANUAL_VALUE,
                &hwmon_driver.path,
                channel_info,
                &hwmon_driver.io,
            )
            .await
            .map_err(|err| {
                // pwm_enable is the first write a ThinkPad with fan control
                // off rejects, so the hint belongs here too.
                let hint = if hwmon_driver.name == devices::DEVICE_NAME_THINK_PAD {
                    thinkpad::FAN_CONTROL_HINT
                } else {
                    ""
                };
                anyhow!(
                    "Error on {}:{channel_name} for Manual Control - {err}{hint}",
                    hwmon_driver.name
                )
            })
        };
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    async fn apply_setting_speed_fixed(
        &self,
        device_uid: &UID,
        channel_name: &str,
        speed_fixed: Duty,
    ) -> Result<()> {
        if speed_fixed > 100 {
            return Err(anyhow!("Invalid fixed_speed: {speed_fixed}"));
        }
        // Skip after shutdown so a late call cannot orphan a sender on
        // a writer task that has already exited. Returns Ok so the
        // caller's failure path does not log at error level for what
        // is just shutdown noise.
        if self.shutdown_token.is_cancelled() {
            debug!(
                "HWMon writer skipped during shutdown: {}",
                self.overrides.log_device_channel(device_uid, channel_name)
            );
            return Ok(());
        }
        let (hwmon_driver, channel_info, type_index) =
            self.get_hwmon_info(device_uid, channel_name)?;
        let mailbox = self.writers.get(&type_index).with_context(|| {
            format!(
                "No writer mailbox for HWMon device {} (type_index {type_index})",
                hwmon_driver.name
            )
        })?;
        let channel_index = channel_index(hwmon_driver, channel_info)?;
        let reply = enqueue_pending_write(mailbox, channel_index, speed_fixed);
        mailbox.notify.notify_one();
        match reply.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                if self.shutdown_token.is_cancelled() {
                    debug!("HWMon writer skipped during shutdown: {err}");
                    Ok(())
                } else {
                    Err(err)
                }
            }
            Err(_recv) => {
                if self.shutdown_token.is_cancelled() {
                    debug!(
                        "HWMon writer for {}:{channel_name} stopped during shutdown",
                        hwmon_driver.name
                    );
                    Ok(())
                } else {
                    Err(anyhow!(
                        "HWMon writer for {}:{channel_name} no longer running",
                        hwmon_driver.name
                    ))
                }
            }
        }
    }

    async fn apply_setting_speed_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        temp_source: &TempSource,
        speed_profile: &[(Temp, Duty)],
    ) -> Result<()> {
        let (hwmon_driver, fan_channel_info, type_index) =
            self.get_hwmon_info(device_uid, channel_name)?;
        if fan_channel_info.auto_curve == AutoCurveInfo::None {
            return Err(anyhow!(
                "Applying Internal Profile Error: device_uid: {device_uid} channel: {channel_name} does not support auto curves."
            ));
        }
        if &temp_source.device_uid != device_uid {
            return Err(anyhow!(
                "Applying Internal Profile Error: temp_source device_uid: {} does not match this device. \
                Auto curves temperature sources must be internal to the device.",
                temp_source.device_uid
            ));
        }
        let temp_channel_info = hwmon_driver
            .channels
            .iter()
            .find(|channel| {
                channel.hwmon_type == HwmonChannelType::Temp
                    && channel.name == temp_source.temp_name
            })
            .with_context(|| {
                format!("Searching for temp channel name: {}", temp_source.temp_name)
            })?;
        let Some(_device_permit) = self
            .take_over_fan(type_index, hwmon_driver, fan_channel_info)
            .await?
        else {
            return Ok(());
        };
        debug!(
            "Applying HWMON device: {device_uid} channel: {channel_name}; \
             Speed Profile (device duty): {speed_profile:?}"
        );
        hwmon_driver.taken_channels.mark(channel_name);
        let result = auto_curve::apply_curve(
            &hwmon_driver.path,
            fan_channel_info,
            speed_profile,
            temp_channel_info,
            &hwmon_driver.name,
            &hwmon_driver.io,
        )
        .await
        .map_err(|err| {
            anyhow!(
                "Error on {}:{channel_name} for speed profile (device duty) \
                 {speed_profile:?} - {err}",
                hwmon_driver.name
            )
        });
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    async fn apply_setting_lighting(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _lighting: &LightingSettings,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying Lighting settings are not supported for HWMON devices".to_string(),
        }
        .into())
    }

    async fn apply_setting_lcd(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _lcd: &LcdSettings,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying LCD settings are not supported for HWMON devices".to_string(),
        }
        .into())
    }

    async fn apply_setting_pwm_mode(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _pwm_mode: u8,
    ) -> Result<()> {
        Err(anyhow!(
            "Applying pwm_mode setting is no longer supported for HWMON devices"
        ))
    }

    async fn prepare_for_sleep(&self) {
        // Devices can be gone or renumbered on resume. A held descriptor would fail with ENODEV
        // and recover on its own, but dropping them here means the first tick back never spends a
        // read finding that out.
        for (_device_lock, hwmon_driver) in self.devices.values() {
            hwmon_driver.io.clear_descriptors();
        }
        // Tight systemd-sleep window (1-3 s). No permit taken:
        // ThinkPad EC tolerates concurrent ops with preload, and
        // waiting could blow the suspend budget. A refused write
        // waiting to retry would land after the hand-back, so its
        // retries are cancelled.
        for (device_uid, (_device_lock, hwmon_driver)) in &self.devices {
            if hwmon_driver.name != devices::DEVICE_NAME_THINK_PAD {
                continue;
            }
            for channel_info in &hwmon_driver.channels {
                if channel_info.hwmon_type != HwmonChannelType::Fan {
                    continue;
                }
                if channel_info.caps.is_fan_controllable().not() {
                    continue;
                }
                // Stays taken: the daemon drives this fan again on wake.
                if hwmon_driver
                    .taken_channels
                    .is_taken(&channel_info.name)
                    .not()
                {
                    continue;
                }
                info!(
                    "Setting ThinkPad device: {device_uid} channel: {} to auto mode for sleep",
                    channel_info.name
                );
                hwmon_driver.io.cancel_write_retries();
                let write_fut = fans::set_pwm_enable(
                    fans::PWM_ENABLE_AUTO_VALUE,
                    &hwmon_driver.path,
                    channel_info,
                    &hwmon_driver.io,
                );
                match rt::timeout(PREPARE_FOR_SLEEP_WRITE_TIMEOUT, write_fut).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        warn!(
                            "Failed to set auto mode for ThinkPad device: {device_uid} \
                             channel: {} before sleep: {err}",
                            channel_info.name
                        );
                    }
                    Err(_elapsed) => {
                        warn!(
                            "Timed out ({PREPARE_FOR_SLEEP_WRITE_TIMEOUT:?}) setting auto \
                             mode for ThinkPad device: {device_uid} channel: {} before \
                             sleep - EC may be wedged",
                            channel_info.name
                        );
                    }
                }
                // For a write refused while the hand-back itself was retrying.
                hwmon_driver.io.cancel_write_retries();
            }
        }
    }

    async fn restore_after_sleep(&self) {
        self.restore_after_sleep_inner(WAKE_RESTORE_BUDGET).await;
    }

    async fn set_fan_control_toggle(
        &self,
        device_uid: &UID,
        enable: bool,
    ) -> Result<FanControlToggleChange> {
        let report = |err: anyhow::Error| {
            error!("{err}");
            CCError::external(err)
        };
        let change = self
            .set_fan_control_toggle_inner(device_uid, enable)
            .await
            .map_err(report)?;
        Ok(FanControlToggleChange {
            result: change.result.map_err(report),
            ..change
        })
    }

    async fn reinitialize_devices(&self) {
        error!("Reinitializing Devices is not supported for this Repository");
    }

    async fn channel_attributes(
        &self,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<Vec<ChannelAttribute>> {
        let (device_lock, driver) = self
            .devices
            .get(device_uid)
            .with_context(|| format!("Device UID not found! {device_uid}"))?;
        let Some(channel) = driver.channels.iter().find(|c| c.name == channel_name) else {
            return Ok(Vec::new());
        };
        debug_assert_eq!(channel.name, channel_name);
        if driver.io.is_unreachable() {
            return Err(anyhow!("HWMon device {} is not responding", driver.name));
        }
        let drivetemp_suspended =
            drivetemp::is_suspended(&driver.drivetemp, self.drivetemp_ioctl_timeout).await;
        let type_index = device_lock.borrow().type_index;
        self.channel_attributes_inner(type_index, driver, channel, drivetemp_suspended)
            .await
    }
}

#[cfg(test)]
mod preload_tests {
    use super::*;
    use crate::cc_fs;
    use crate::repositories::failsafe::{self, MISSING_DUTY_FAILSAFE, MISSING_RPM_FAILSAFE};
    use serial_test::serial;
    use std::path::Path;

    const TEST_TYPE_INDEX: TypeIndex = 1;
    const TEST_TYPE_INDEX_B: TypeIndex = 2;

    struct PreloadContext {
        /// Owns the fixture directory, which is removed when the context drops.
        _dir: tempfile::TempDir,
        test_base_path: PathBuf,
    }

    fn setup() -> PreloadContext {
        let dir = tempfile::tempdir().unwrap();
        let test_base_path = dir.path().to_path_buf();
        PreloadContext {
            _dir: dir,
            test_base_path,
        }
    }

    fn new_test_repo() -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        let mut repo = HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        );
        // Per-device-map invariant: one entry per registered
        // type_index across device_permits, preload_in_flight, and
        // delay_logged.
        for type_index in [TEST_TYPE_INDEX, TEST_TYPE_INDEX_B] {
            repo.device_permits
                .insert(type_index, Rc::new(Semaphore::new(1)));
            repo.preload_in_flight
                .insert(type_index, Rc::new(Cell::new(false)));
            repo.delay_logged.insert(type_index, Cell::new(0));
        }
        repo
    }

    #[test]
    #[allow(clippy::float_cmp)] // exact equality on known test constants is intentional
    #[cfg(feature = "gated-tests")]
    fn a_warm_update_stores_the_preloaded_status_without_allocating() {
        let repo = new_test_repo();
        let channels = vec![ChannelStatus {
            name: "fan1".to_string(),
            rpm: Some(1200),
            duty: Some(50.0),
            pwm_mode: Some(1),
            ..Default::default()
        }];
        let temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 40.0,
        }];
        let mut device = Device::new(
            "test_driver".to_string(),
            DeviceType::Hwmon,
            TEST_TYPE_INDEX,
            None,
            DeviceInfo::default(),
            Some("update-test".to_string()),
            1.0,
        );
        device.initialize_status_history_with(
            Status {
                timestamp: Local::now(),
                temps: temps.clone(),
                channels: channels.clone(),
            },
            1.0,
        );
        let uid = device.uid.clone();
        let device = Rc::new(RefCell::new(device));
        let mut devices = HashMap::new();
        devices.insert(
            uid,
            (Rc::clone(&device), Rc::new(HwmonDriverInfo::default())),
        );
        let repo = HwmonRepo { devices, ..repo };
        repo.preloaded_statuses
            .borrow_mut()
            .insert(TEST_TYPE_INDEX, (channels, temps));
        repo.store_preloaded_statuses(Local::now());
        let tick = Local::now();

        let (updated, allocations) =
            crate::alloc_count::count_allocations(|| repo.update_statuses(tick));

        assert!(updated.is_ok());
        assert_eq!(allocations, 0);
        let device = device.borrow();
        assert_eq!(device.latest_timestamp(), Some(tick));
        assert_eq!(device.latest_temp("temp1"), Some(40.0));
        let fan1 = device.latest_channel("fan1").unwrap();
        assert_eq!(
            (fan1.rpm, fan1.duty, fan1.pwm_mode),
            (Some(1200), Some(50.0), Some(1))
        );
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_staleness_tick_without_a_transition_allocates_nothing() {
        let repo = new_test_repo();
        let channels = vec![ChannelStatus {
            name: "fan1".to_string(),
            rpm: Some(1200),
            duty: Some(50.0),
            ..Default::default()
        }];
        let temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 40.0,
        }];
        seed_failsafe(&repo, TEST_TYPE_INDEX, &channels, &temps);
        repo.preloaded_statuses
            .borrow_mut()
            .insert(TEST_TYPE_INDEX, (channels, temps));
        repo.mark_channel_fresh(TEST_TYPE_INDEX, "fan1");
        repo.mark_temp_fresh(TEST_TYPE_INDEX, "temp1");

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            repo.tick_staleness_and_log(TEST_TYPE_INDEX, "test_driver");
        });

        assert_eq!(allocations, 0);
    }

    fn fan_channel_with_paths(number: u8, name: &str, base_path: &Path) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number,
            pwm_enable_default: None,
            name: name.to_string(),
            label: None,
            caps: HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM,
            auto_curve: AutoCurveInfo::None,
            pwm_path: Some(base_path.join(format!("pwm{number}"))),
            rpm_path: Some(base_path.join(format!("fan{number}_input"))),
            temp_path: None,
            read_slot: ChannelReadSlots::default(),
        }
    }

    async fn driver_with_channels(
        base_path: &Path,
        channels: Vec<HwmonChannelInfo>,
    ) -> Rc<HwmonDriverInfo> {
        driver_with_io(base_path, channels, DeviceIo::default()).await
    }

    async fn driver_with_io(
        base_path: &Path,
        channels: Vec<HwmonChannelInfo>,
        io: DeviceIo,
    ) -> Rc<HwmonDriverInfo> {
        Rc::new(
            HwmonDriverInfo {
                name: "test_driver".to_string(),
                path: base_path.to_path_buf(),
                model: None,
                u_id: String::new(),
                channels,
                drivetemp: DrivetempState::default(),
                apple_fans: None,
                io,
                ..Default::default()
            }
            .with_read_registry()
            .await,
        )
    }

    fn seed_failsafe(
        repo: &HwmonRepo,
        type_index: TypeIndex,
        channel_statuses: &[ChannelStatus],
        temp_statuses: &[TempStatus],
    ) {
        let (channel_failsafes, temp_failsafes) =
            failsafe::create_failsafe_data(channel_statuses, temp_statuses);
        if let Some(fsd) = FailsafeStatusData::new(channel_failsafes, temp_failsafes) {
            repo.failsafe_statuses.borrow_mut().insert(type_index, fsd);
        }
    }

    /// A slot pointing at the wrong attribute reads a real value from the wrong sensor instead of
    /// failing.
    #[test]
    #[serial]
    fn every_channel_kind_registers_a_slot_for_its_own_file() {
        cc_fs::test_runtime(async {
            let base = PathBuf::from("/sys/class/hwmon/hwmon9");
            let load_path = PathBuf::from("/sys/class/drm/card0/device/gpu_busy_percent");
            let mut channels = vec![
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Fan,
                    number: 1,
                    name: "fan1".to_string(),
                    caps: HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM,
                    ..Default::default()
                },
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Temp,
                    number: 2,
                    name: "temp2".to_string(),
                    ..Default::default()
                },
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Power,
                    number: 1,
                    name: "power1_average".to_string(),
                    ..Default::default()
                },
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Freq,
                    number: 3,
                    name: "freq3".to_string(),
                    ..Default::default()
                },
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Load,
                    number: 1,
                    name: "load".to_string(),
                    ..Default::default()
                },
            ];

            let io = DeviceIo::default();
            install_read_registry(&base, Some(&load_path), &mut channels, &io)
                .await
                .unwrap();

            let slot_path = |slot: Option<ReadIndex>| {
                io.registered_path(slot.expect("channel has a slot"))
                    .expect("slot is registered")
            };
            assert_eq!(slot_path(channels[0].read_slot.pwm), base.join("pwm1"));
            assert_eq!(
                slot_path(channels[0].read_slot.pwm_enable),
                base.join("pwm1_enable")
            );
            assert_eq!(
                slot_path(channels[0].read_slot.rpm),
                base.join("fan1_input")
            );
            assert_eq!(
                slot_path(channels[1].read_slot.value),
                base.join("temp2_input")
            );
            assert_eq!(
                slot_path(channels[2].read_slot.value),
                base.join("power1_average")
            );
            assert_eq!(
                slot_path(channels[3].read_slot.value),
                base.join("freq3_input")
            );
            assert_eq!(slot_path(channels[4].read_slot.value), load_path);
        });
    }

    #[test]
    #[serial]
    fn a_filtered_channel_gets_no_slot() {
        cc_fs::test_runtime(async {
            let base = PathBuf::from("/sys/class/hwmon/hwmon9");
            let channel = |hwmon_type, number, name: &str| HwmonChannelInfo {
                hwmon_type,
                number,
                name: name.to_string(),
                ..Default::default()
            };
            let mut channels = vec![
                channel(HwmonChannelType::Temp, 1, "temp1"),
                channel(HwmonChannelType::Freq, 0, "CPU Freq Avg"),
                channel(HwmonChannelType::Temp, 2, "temp2"),
            ];

            let io = DeviceIo::default();
            install_read_registry_where(&base, None, &mut channels, &io, |channel| {
                channel.hwmon_type != HwmonChannelType::Freq
            })
            .await
            .unwrap();

            assert_eq!(channels[0].read_slot.value, Some(0));
            assert_eq!(channels[1].read_slot, ChannelReadSlots::default());
            assert_eq!(channels[2].read_slot.value, Some(1));
            assert_eq!(io.registered_path(1), Some(base.join("temp2_input")));
            assert_eq!(io.registered_path(2), None);
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_wedged_device_does_not_stop_a_healthy_one() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let channels = vec![fan_channel_with_paths(1, "fan1", base)];

            // Short budget so the test does not spend the real per-device timeout eight times.
            let (wedged_io, _rx) = DeviceIo::wedged_for_test(Duration::from_millis(20));
            let wedged = driver_with_io(base, channels.clone(), wedged_io).await;
            let healthy = driver_with_channels(base, channels).await;

            let repo = new_test_repo();
            // Seeded as if both had preloaded once at init, so their channels have failsafe state
            // to go stale from. Without this there is nothing for staleness to tick.
            let seed = ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1200),
                duty: Some(50.0),
                ..Default::default()
            };
            seed_failsafe(&repo, TEST_TYPE_INDEX, std::slice::from_ref(&seed), &[]);
            seed_failsafe(&repo, TEST_TYPE_INDEX_B, &[seed], &[]);

            for _ in 0..device_io::UNREACHABLE_AFTER_TIMEOUTS {
                repo.preload_device_statuses(TEST_TYPE_INDEX, &wedged).await;
            }
            assert!(wedged.io.is_unreachable());
            for _ in 0..=MISSING_STATUS_THRESHOLD {
                repo.preload_device_statuses(TEST_TYPE_INDEX, &wedged).await;
            }

            let started = Instant::now();
            repo.preload_device_statuses(TEST_TYPE_INDEX, &wedged).await;
            assert!(
                started.elapsed() < Duration::from_millis(20),
                "skipping an unreachable device still dispatched: {:?}",
                started.elapsed()
            );

            {
                let fsd_map = repo.failsafe_statuses.borrow();
                let fsd = fsd_map
                    .get(&TEST_TYPE_INDEX)
                    .expect("the wedged device has failsafe state");
                let fan1 = &fsd.channel_state["fan1"];
                assert!(
                    (fan1.stale_ticks as usize) > MISSING_STATUS_THRESHOLD,
                    "staleness must keep ticking while the device is unreachable"
                );
                assert!(fan1.is_failsafed, "the failsafe must take the channel over");
                assert!(fsd.was_failsafing);
            }

            assert!(healthy.io.is_unreachable().not());
            repo.preload_device_statuses(TEST_TYPE_INDEX_B, &healthy)
                .await;
            {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, _) = preloaded
                    .get(&TEST_TYPE_INDEX_B)
                    .expect("healthy device produced a status");
                assert_eq!(channels.len(), 1);
                assert_eq!(channels[0].name, "fan1");
                assert_eq!(channels[0].rpm, Some(1200));
            }
            {
                let fsd_map = repo.failsafe_statuses.borrow();
                let fsd = fsd_map.get(&TEST_TYPE_INDEX_B).unwrap();
                assert_eq!(
                    fsd.channel_state["fan1"].stale_ticks, 0,
                    "the healthy device must not inherit the wedged one's staleness"
                );
                assert!(fsd.channel_state["fan1"].is_failsafed.not());
            }
        });
    }

    #[test]
    #[serial]
    fn preload_upserts_fresh_channel_in_place() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let repo = new_test_repo();
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[], &[]);

            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            cc_fs::write(base.join("fan1_input"), b"1800".to_vec())
                .await
                .unwrap();
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, _) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
                assert_eq!(channels.len(), 1);
                assert_eq!(channels[0].name, "fan1");
                assert_eq!(channels[0].rpm, Some(1800));
            }
        });
    }

    #[test]
    #[serial]
    fn a_preload_keeps_each_stored_name() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            let write = |file: &str, value: &str| cc_fs::write(base.join(file), value.into());
            write("pwm1", "128").await.unwrap();
            write("fan1_input", "1200").await.unwrap();
            write("temp1_input", "40000").await.unwrap();
            write("power1_average", "20000000").await.unwrap();
            let temp = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Temp,
                number: 1,
                name: "temp1".to_string(),
                ..Default::default()
            };
            let power = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Power,
                number: 1,
                name: "power1_average".to_string(),
                ..Default::default()
            };
            let fan = fan_channel_with_paths(1, "fan1", base);
            let driver = driver_with_channels(base, vec![fan, temp, power]).await;
            let repo = new_test_repo();
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[], &[]);
            let name_buffers = || {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, temps) = &preloaded[&TEST_TYPE_INDEX];
                let channel_names = channels.iter().map(|c| c.name.as_ptr());
                let temp_names = temps.iter().map(|t| t.name.as_ptr());
                channel_names.chain(temp_names).collect::<Vec<_>>()
            };
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            let first_names = name_buffers();

            write("fan1_input", "1800").await.unwrap();
            write("temp1_input", "45000").await.unwrap();
            write("power1_average", "30000000").await.unwrap();
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            assert_eq!(first_names.len(), 3);
            assert_eq!(name_buffers(), first_names);
            let preloaded = repo.preloaded_statuses.borrow();
            let (channels, temps) = &preloaded[&TEST_TYPE_INDEX];
            let channel = |name: &str| channels.iter().find(|c| c.name == name).unwrap();
            assert_eq!(channel("fan1").rpm, Some(1800));
            assert_eq!(channel("power1_average").watts, Some(30.0));
            assert_eq!(
                temps,
                &vec![TempStatus {
                    name: "temp1".to_string(),
                    temp: 45.0
                }]
            );
        });
    }

    #[test]
    #[serial]
    fn preload_preserves_cache_on_single_channel_failure() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"64".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"900".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("pwm2"), b"200".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan2_input"), b"2500".to_vec())
                .await
                .unwrap();
            let driver = driver_with_channels(
                base,
                vec![
                    fan_channel_with_paths(1, "fan1", base),
                    fan_channel_with_paths(2, "fan2", base),
                ],
            )
            .await;
            let repo = new_test_repo();
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[], &[]);

            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            cc_fs::remove_file(base.join("pwm2")).await.unwrap();
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, _) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
                assert_eq!(channels.len(), 2);
                let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
                assert_eq!(fan1.rpm, Some(1200));
                let fan2 = channels.iter().find(|c| c.name == "fan2").unwrap();
                assert_eq!(fan2.rpm, Some(2500));
            }
        });
    }

    #[test]
    #[serial]
    fn preload_applies_failsafe_only_when_threshold_exceeded() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let repo = new_test_repo();

            let seed_status = ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1200),
                duty: Some(50.0),
                ..Default::default()
            };
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[seed_status], &[]);
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            // Emptying rather than unlinking: an unlinked inode is still
            // readable through the descriptor the fd cache holds, while a
            // removed device is not (its kernfs node returns ENODEV). An
            // unparsable value fails the read on both paths.
            cc_fs::write(base.join("pwm1"), Vec::new()).await.unwrap();
            for _ in 0..=MISSING_STATUS_THRESHOLD {
                repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            }

            {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, _) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
                assert_eq!(channels.len(), 1);
                let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
                assert_eq!(fan1.rpm, Some(MISSING_RPM_FAILSAFE));
                assert_eq!(fan1.duty, Some(MISSING_DUTY_FAILSAFE));
            }
        });
    }

    #[test]
    #[serial]
    fn preload_recovery_clears_failsafe_on_success() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let repo = new_test_repo();
            let seed_status = ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1200),
                duty: Some(50.0),
                ..Default::default()
            };
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[seed_status], &[]);
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            // Emptied, not unlinked: see the note in the failsafe threshold test.
            cc_fs::write(base.join("pwm1"), Vec::new()).await.unwrap();
            for _ in 0..=MISSING_STATUS_THRESHOLD {
                repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            }
            {
                let fsd_map = repo.failsafe_statuses.borrow();
                let fsd = fsd_map.get(&TEST_TYPE_INDEX).unwrap();
                assert!(fsd.was_failsafing);
                let fan1_state = &fsd.channel_state["fan1"];
                assert!((fan1_state.stale_ticks as usize) > MISSING_STATUS_THRESHOLD);
                assert!(fan1_state.is_failsafed);
            }

            cc_fs::write(base.join("pwm1"), b"200".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"2000".to_vec())
                .await
                .unwrap();
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            {
                let fsd_map = repo.failsafe_statuses.borrow();
                let fsd = fsd_map.get(&TEST_TYPE_INDEX).unwrap();
                assert!(fsd.was_failsafing.not());
                let fan1_state = &fsd.channel_state["fan1"];
                assert_eq!(fan1_state.stale_ticks, 0);
                assert!(fan1_state.is_failsafed.not());
            }
            {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, _) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
                assert_eq!(channels.len(), 1);
                let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
                assert_eq!(fan1.rpm, Some(2000));
            }
        });
    }

    fn mark_fresh(
        repo: &HwmonRepo,
        type_index: TypeIndex,
        channel_names: &[&str],
        temp_names: &[&str],
    ) {
        let mut fsd_map = repo.failsafe_statuses.borrow_mut();
        let fsd = fsd_map.get_mut(&type_index).unwrap();
        fsd.reset_fresh_this_tick();
        for name in channel_names {
            fsd.mark_channel_fresh(name);
        }
        for name in temp_names {
            fsd.mark_temp_fresh(name);
        }
    }

    #[test]
    #[serial]
    fn timeout_arm_respects_fresh_this_tick_flags() {
        // Simulates a preload that upserted fan1 but is stuck before fan2 and temp1.
        let repo = new_test_repo();
        let seed_channels = vec![
            ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1200),
                duty: Some(50.0),
                ..Default::default()
            },
            ChannelStatus {
                name: "fan2".to_string(),
                rpm: Some(900),
                duty: Some(30.0),
                ..Default::default()
            },
        ];
        let seed_temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 40.0,
        }];
        seed_failsafe(&repo, TEST_TYPE_INDEX, &seed_channels, &seed_temps);
        repo.preloaded_statuses
            .borrow_mut()
            .insert(TEST_TYPE_INDEX, (seed_channels, seed_temps));

        for _ in 0..=MISSING_STATUS_THRESHOLD {
            mark_fresh(&repo, TEST_TYPE_INDEX, &["fan1"], &[]);
            repo.tick_staleness_and_log(TEST_TYPE_INDEX, "test_driver");
        }

        let fsd_map = repo.failsafe_statuses.borrow();
        let fsd = fsd_map.get(&TEST_TYPE_INDEX).unwrap();
        let fan1_state = &fsd.channel_state["fan1"];
        assert_eq!(fan1_state.stale_ticks, 0);
        assert!(fan1_state.is_failsafed.not());
        let fan2_state = &fsd.channel_state["fan2"];
        assert!((fan2_state.stale_ticks as usize) > MISSING_STATUS_THRESHOLD);
        assert!(fan2_state.is_failsafed);
        let temp1_state = &fsd.temp_state["temp1"];
        assert!((temp1_state.stale_ticks as usize) > MISSING_STATUS_THRESHOLD);
        assert!(temp1_state.is_failsafed);
        assert!(fsd.was_failsafing);
        drop(fsd_map);

        let preloaded = repo.preloaded_statuses.borrow();
        let (channels, temps) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
        let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
        assert_eq!(fan1.rpm, Some(1200));
        let fan2 = channels.iter().find(|c| c.name == "fan2").unwrap();
        assert_eq!(fan2.rpm, Some(MISSING_RPM_FAILSAFE));
        assert_eq!(fan2.duty, Some(MISSING_DUTY_FAILSAFE));
        let temp_entry = temps.iter().find(|t| t.name == "temp1").unwrap();
        assert!((temp_entry.temp - failsafe::MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
    }

    #[test]
    #[serial]
    fn timeout_with_no_fresh_flags_ticks_everything() {
        let repo = new_test_repo();
        let seed_channels = vec![ChannelStatus {
            name: "fan1".to_string(),
            rpm: Some(1200),
            duty: Some(50.0),
            ..Default::default()
        }];
        let seed_temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 40.0,
        }];
        seed_failsafe(&repo, TEST_TYPE_INDEX, &seed_channels, &seed_temps);
        repo.preloaded_statuses
            .borrow_mut()
            .insert(TEST_TYPE_INDEX, (seed_channels, seed_temps));
        // Resets the flags, as a preload attempt that never upserts anything would.
        mark_fresh(&repo, TEST_TYPE_INDEX, &[], &[]);

        for _ in 0..=MISSING_STATUS_THRESHOLD {
            repo.tick_staleness_and_log(TEST_TYPE_INDEX, "test_driver");
        }

        let fsd_map = repo.failsafe_statuses.borrow();
        let fsd = fsd_map.get(&TEST_TYPE_INDEX).unwrap();
        let fan1_state = &fsd.channel_state["fan1"];
        assert!((fan1_state.stale_ticks as usize) > MISSING_STATUS_THRESHOLD);
        assert!(fan1_state.is_failsafed);
        let temp1_state = &fsd.temp_state["temp1"];
        assert!((temp1_state.stale_ticks as usize) > MISSING_STATUS_THRESHOLD);
        assert!(temp1_state.is_failsafed);
        assert!(fsd.was_failsafing);
        drop(fsd_map);

        let preloaded = repo.preloaded_statuses.borrow();
        let (channels, temps) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
        let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
        assert_eq!(fan1.rpm, Some(MISSING_RPM_FAILSAFE));
        let temp_entry = temps.iter().find(|t| t.name == "temp1").unwrap();
        assert!((temp_entry.temp - failsafe::MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
    }

    /// fan1 has no files, so only a flag left set before the preload could leave it fresh.
    #[test]
    #[serial]
    fn preload_start_clears_fresh_this_tick_flags() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let repo = new_test_repo();
            let seed_fan = ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1200),
                duty: Some(50.0),
                ..Default::default()
            };
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[seed_fan], &[]);
            mark_fresh(&repo, TEST_TYPE_INDEX, &["fan1"], &[]);

            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            let fsd_map = repo.failsafe_statuses.borrow();
            let fsd = fsd_map.get(&TEST_TYPE_INDEX).unwrap();
            assert!(fsd.channel_state["fan1"].fresh_this_tick.not());
        });
    }

    #[test]
    #[serial]
    fn preload_holds_permit_across_all_channels() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            for n in 1..=2 {
                cc_fs::write(base.join(format!("pwm{n}")), b"128".to_vec())
                    .await
                    .unwrap();
                cc_fs::write(base.join(format!("fan{n}_input")), b"1200".to_vec())
                    .await
                    .unwrap();
            }
            let driver = driver_with_channels(
                base,
                vec![
                    fan_channel_with_paths(1, "fan1", base),
                    fan_channel_with_paths(2, "fan2", base),
                ],
            )
            .await;
            let repo = new_test_repo();
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[], &[]);

            // With a per-channel handoff the observer would see the permit free between channels.
            let sem = Rc::clone(repo.device_permits.get(&TEST_TYPE_INDEX).unwrap());
            let observed_free_during = Rc::new(Cell::new(false));
            let observed_free_during_clone = Rc::clone(&observed_free_during);
            let stop = Rc::new(Cell::new(false));
            let stop_clone = Rc::clone(&stop);
            let observer = crate::rt::spawn_task(async move {
                while stop_clone.get().not() {
                    if sem.try_acquire().is_ok() {
                        observed_free_during_clone.set(true);
                        return;
                    }
                    crate::rt::yield_now().await;
                }
            });
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            stop.set(true);
            observer.await.unwrap();

            assert!(
                observed_free_during.get().not(),
                "observer must NOT see the permit free during preload \
                 (whole-pass hold)"
            );
            let sem = repo.device_permits.get(&TEST_TYPE_INDEX).unwrap();
            assert!(
                sem.try_acquire().is_ok(),
                "device permit must be free after preload_device_statuses returns"
            );
        });
    }

    #[test]
    #[serial]
    fn overlapping_preloads_are_coalesced() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let repo = new_test_repo();
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[], &[]);

            // Set directly, so the in-flight condition is deterministic.
            let flag = Rc::clone(repo.preload_in_flight.get(&TEST_TYPE_INDEX).unwrap());
            flag.set(true);

            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            {
                let preloaded = repo.preloaded_statuses.borrow();
                assert!(
                    preloaded
                        .get(&TEST_TYPE_INDEX)
                        .is_none_or(|(channels, temps)| channels.is_empty() && temps.is_empty()),
                    "coalesced preload must not upsert any channel/temp"
                );
            }
            assert!(
                flag.get(),
                "the coalesced caller must not clear a flag it did not set"
            );
        });
    }

    #[test]
    #[serial]
    fn coalesced_preload_flag_clears_after_completion() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let repo = new_test_repo();
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[], &[]);

            assert!(
                repo.preload_in_flight
                    .get(&TEST_TYPE_INDEX)
                    .unwrap()
                    .get()
                    .not(),
                "flag must start cleared"
            );
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            assert!(
                repo.preload_in_flight
                    .get(&TEST_TYPE_INDEX)
                    .unwrap()
                    .get()
                    .not(),
                "RAII guard must clear flag on normal completion"
            );
            cc_fs::write(base.join("fan1_input"), b"1800".to_vec())
                .await
                .unwrap();
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, _) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
                let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
                assert_eq!(
                    fan1.rpm,
                    Some(1800),
                    "second preload must run, not coalesce-skip"
                );
            }
        });
    }

    #[test]
    #[serial]
    fn preload_permit_timeout_skips_reads_and_ticks_staleness() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let mut repo = new_test_repo();
            // Shortened so the test does not wait poll_rate * MISSING_STATUS_THRESHOLD (8 s).
            repo.device_read_permit_timeout = Duration::from_millis(100);
            // Seed with a fan1 status so failsafe channel_state has
            // an entry to tick on the timeout path.
            let seed_status = ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1200),
                duty: Some(50.0),
                ..Default::default()
            };
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[seed_status], &[]);

            let sem = Rc::clone(repo.device_permits.get(&TEST_TYPE_INDEX).unwrap());
            let _holder = sem.try_acquire().expect("permit must start free");

            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            {
                let preloaded = repo.preloaded_statuses.borrow();
                assert!(
                    preloaded
                        .get(&TEST_TYPE_INDEX)
                        .is_none_or(|(channels, temps)| channels.is_empty() && temps.is_empty()),
                    "permit-timeout preload must not upsert any channel"
                );
            }
            assert!(
                repo.delay_logged.get(&TEST_TYPE_INDEX).unwrap().get() >= 1,
                "permit-timeout must invoke log_slow_device"
            );
            {
                let fsd_map = repo.failsafe_statuses.borrow();
                let fsd = fsd_map.get(&TEST_TYPE_INDEX).unwrap();
                assert!(
                    fsd.channel_state["fan1"].stale_ticks > 0,
                    "per-channel staleness must tick on permit-timeout"
                );
            }
            assert!(
                repo.preload_in_flight
                    .get(&TEST_TYPE_INDEX)
                    .unwrap()
                    .get()
                    .not(),
                "RAII guard must clear flag on the permit-timeout exit"
            );
        });
    }

    #[test]
    #[serial]
    fn abort_pending_cancels_shutdown_token() {
        // The main loop relies on this so spawned preload tasks bail before its moro scope drops
        // at shutdown.
        cc_fs::test_runtime(async {
            let repo = new_test_repo();
            assert!(
                repo.shutdown_token.is_cancelled().not(),
                "shutdown_token starts uncancelled"
            );
            repo.abort_pending().await;
            assert!(
                repo.shutdown_token.is_cancelled(),
                "abort_pending must cancel shutdown_token"
            );
        });
    }

    #[test]
    #[serial]
    fn preload_device_statuses_bails_when_shutdown_cancelled() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let repo = new_test_repo();
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[], &[]);

            repo.abort_pending().await;

            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            {
                let preloaded = repo.preloaded_statuses.borrow();
                assert!(
                    preloaded
                        .get(&TEST_TYPE_INDEX)
                        .is_none_or(|(channels, temps)| channels.is_empty() && temps.is_empty()),
                    "no channel/temp upserts must occur after shutdown_token is cancelled"
                );
            }
        });
    }

    #[test]
    #[serial]
    fn preload_device_statuses_reports_a_read_time_only_when_it_read() {
        // A skipped tick must not fold a zero into the device's poll time.
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let repo = new_test_repo();
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[], &[]);

            let read = repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            assert!(read.is_some());

            repo.abort_pending().await;
            let bailed = repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            assert!(bailed.is_none());
        });
    }

    #[test]
    #[serial]
    fn preload_device_statuses_bails_after_seeded_cache_when_cancelled() {
        cc_fs::test_runtime(async {
            let ctx = setup();
            let base = &ctx.test_base_path;
            cc_fs::write(base.join("pwm1"), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
                .await
                .unwrap();
            let driver =
                driver_with_channels(base, vec![fan_channel_with_paths(1, "fan1", base)]).await;
            let repo = new_test_repo();
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[], &[]);

            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            // Changed so a re-read would show in the cache.
            cc_fs::write(base.join("fan1_input"), b"3000".to_vec())
                .await
                .unwrap();

            repo.abort_pending().await;
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, _) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
                assert_eq!(channels.len(), 1);
                assert_eq!(channels[0].name, "fan1");
                assert_eq!(
                    channels[0].rpm,
                    Some(1200),
                    "post-shutdown preload must not overwrite the seeded cache"
                );
            }
        });
    }
}

#[cfg(test)]
mod permit_timeout_tests {
    use super::*;

    #[test]
    fn read_permit_timeout_is_symmetric_with_write_permit() {
        for poll_rate in [0.5_f64, 1.0, 5.0] {
            assert_eq!(
                device_read_permit_timeout_for(poll_rate),
                device_write_permit_timeout_for(poll_rate),
                "read and write permit timeouts must match at poll_rate={poll_rate}"
            );
        }
    }

    #[test]
    fn read_permit_timeout_scales_with_poll_rate() {
        // poll_rate * MISSING_STATUS_THRESHOLD (8) at every valid
        // poll rate.
        assert_eq!(device_read_permit_timeout_for(0.5), Duration::from_secs(4));
        assert_eq!(device_read_permit_timeout_for(1.0), Duration::from_secs(8));
        assert_eq!(device_read_permit_timeout_for(5.0), Duration::from_secs(40));
    }

    #[test]
    fn write_permit_timeout_matches_legacy_at_default_poll_rate() {
        assert_eq!(device_write_permit_timeout_for(1.0), Duration::from_secs(8));
    }

    #[test]
    fn write_permit_timeout_scales_with_poll_rate() {
        assert_eq!(device_write_permit_timeout_for(0.5), Duration::from_secs(4));
        assert_eq!(
            device_write_permit_timeout_for(5.0),
            Duration::from_secs(40)
        );
    }

    #[test]
    fn slow_device_init_threshold_matches_legacy_at_min_poll_rate() {
        assert_eq!(
            slow_device_init_threshold_for(0.5),
            Duration::from_millis(350)
        );
    }

    #[test]
    fn slow_device_init_threshold_scales_with_poll_rate() {
        // poll_rate * 0.7 at every valid poll rate.
        assert_eq!(
            slow_device_init_threshold_for(1.0),
            Duration::from_millis(700)
        );
        assert_eq!(
            slow_device_init_threshold_for(5.0),
            Duration::from_millis(3500)
        );
    }

    #[test]
    fn drivetemp_ioctl_timeout_scales_with_poll_rate() {
        // 0.85 of the read-permit timeout.
        assert_eq!(
            drivetemp_ioctl_timeout_for(0.5),
            Duration::from_millis(3400)
        );
        assert_eq!(
            drivetemp_ioctl_timeout_for(1.0),
            Duration::from_millis(6800)
        );
        assert_eq!(drivetemp_ioctl_timeout_for(5.0), Duration::from_secs(34));
    }

    #[test]
    fn drivetemp_ioctl_timeout_strictly_less_than_read_permit_timeout() {
        // The 0.85 ratio gives about 1 tick of headroom at every valid poll rate.
        for poll_rate in [0.5_f64, 1.0, 5.0] {
            let ioctl = drivetemp_ioctl_timeout_for(poll_rate);
            let permit = device_read_permit_timeout_for(poll_rate);
            assert!(
                ioctl < permit,
                "ioctl must be < read_permit_timeout at poll_rate={poll_rate}: \
                 ioctl={ioctl:?} permit={permit:?}"
            );
        }
    }
}

#[cfg(test)]
mod command_delay_handoff_tests {
    use super::*;
    use crate::cc_fs;
    use serial_test::serial;

    const TEST_TYPE_INDEX: TypeIndex = 1;

    fn new_test_repo_with_permit() -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        let mut repo = HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        );
        repo.device_permits
            .insert(TEST_TYPE_INDEX, Rc::new(Semaphore::new(1)));
        repo
    }

    #[test]
    #[serial]
    fn delay_holder_is_noop_for_zero_delay() {
        // The sleep is long enough for any spawned task to run.
        cc_fs::test_runtime(async {
            let repo = new_test_repo_with_permit();
            repo.spawn_command_delay_holder(TEST_TYPE_INDEX, 0);
            sleep(Duration::from_millis(20)).await;
            let sem = repo.device_permits.get(&TEST_TYPE_INDEX).unwrap();
            assert!(
                sem.try_acquire().is_ok(),
                "permit must be free when delay is 0"
            );
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn delay_holder_call_returns_immediately() {
        // The harness runs the rest of the suite alongside this one, so a single sample measures
        // the machine as much as the code. Preemption only ever adds time, so the fastest attempt
        // is the honest one.
        const ATTEMPTS: u32 = 5;
        cc_fs::test_runtime(async {
            let mut best = Duration::MAX;
            for _ in 0..ATTEMPTS {
                // A fresh repo each attempt: the previous holder still
                // owns the permit for its full delay.
                let repo = new_test_repo_with_permit();
                let start = Instant::now();
                repo.spawn_command_delay_holder(TEST_TYPE_INDEX, 500);
                best = best.min(start.elapsed());
            }
            assert!(
                best < Duration::from_millis(50),
                "caller stalled: best of {ATTEMPTS} was {best:?}"
            );
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn delay_holder_gates_permit_for_delay_duration() {
        cc_fs::test_runtime(async {
            const DELAY_MS: u16 = 100;
            let repo = new_test_repo_with_permit();
            repo.spawn_command_delay_holder(TEST_TYPE_INDEX, DELAY_MS);
            // Yield so the spawn_local task can reach acquire
            // before we probe the permit state.
            sleep(Duration::from_millis(10)).await;
            let sem = Rc::clone(repo.device_permits.get(&TEST_TYPE_INDEX).unwrap());
            assert!(
                sem.try_acquire().is_err(),
                "permit must be held by delay task"
            );
            sleep(Duration::from_millis(u64::from(DELAY_MS) + 50)).await;
            assert!(
                sem.try_acquire().is_ok(),
                "permit must be released once delay elapses"
            );
        });
    }

    #[test]
    #[serial]
    fn delay_holder_is_noop_for_unknown_type_index() {
        cc_fs::test_runtime(async {
            let repo = new_test_repo_with_permit();
            repo.spawn_command_delay_holder(TEST_TYPE_INDEX + 1, 100);
            sleep(Duration::from_millis(20)).await;
            let sem = repo.device_permits.get(&TEST_TYPE_INDEX).unwrap();
            assert!(sem.try_acquire().is_ok());
        });
    }
}

#[cfg(test)]
mod coalescer_tests {
    use super::*;
    use crate::cc_fs;
    use crate::device::DeviceInfo;
    use crate::repositories::hwmon::fans::duty_to_pwm_value;
    use serial_test::serial;

    fn fan_channel(number: u8, name: &str, base: &Path) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number,
            name: name.to_string(),
            caps: HwmonChannelCapabilities::FAN_WRITABLE
                | HwmonChannelCapabilities::PWM
                | HwmonChannelCapabilities::RPM,
            pwm_path: Some(base.join(format!("pwm{number}"))),
            rpm_path: Some(base.join(format!("fan{number}_input"))),
            ..Default::default()
        }
    }

    async fn seed_fan_files(base: &Path, fan_numbers: &[u8]) {
        cc_fs::create_dir_all(base).await.unwrap();
        for &n in fan_numbers {
            cc_fs::write(base.join(format!("pwm{n}")), b"128".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join(format!("fan{n}_input")), b"1200".to_vec())
                .await
                .unwrap();
        }
    }

    fn empty_repo() -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        )
    }

    async fn install_device_and_spawn_writer(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        name: &str,
        path: PathBuf,
        channels: Vec<HwmonChannelInfo>,
        delay_millis: u16,
    ) -> UID {
        let writer = TestWriter {
            type_index,
            name,
            path,
            channels,
            delay_millis,
            io: DeviceIo::default(),
        };
        install_writer(repo, writer).await
    }

    struct TestWriter<'n> {
        type_index: TypeIndex,
        name: &'n str,
        path: PathBuf,
        channels: Vec<HwmonChannelInfo>,
        delay_millis: u16,
        io: DeviceIo,
    }

    async fn install_writer(repo: &mut HwmonRepo, writer: TestWriter<'_>) -> UID {
        let (uid, task) = install_device(repo, writer).await;
        crate::rt::spawn(run_writer_task(task));
        uid
    }

    /// Returns the writer task unspawned, so a test decides when it is first polled.
    async fn install_device(repo: &mut HwmonRepo, writer: TestWriter<'_>) -> (UID, WriterTask) {
        let TestWriter {
            type_index,
            name,
            path,
            channels,
            delay_millis,
            io,
        } = writer;
        let driver = HwmonDriverInfo {
            name: name.to_string(),
            path,
            channels,
            u_id: format!("test-uid-{name}-{type_index}"),
            drivetemp: DrivetempState::default(),
            apple_fans: None,
            io,
            ..Default::default()
        }
        .with_read_registry()
        .await;
        let device = Device::new(
            driver.name.clone(),
            DeviceType::Hwmon,
            type_index,
            None,
            DeviceInfo::default(),
            Some(driver.u_id.clone()),
            1.0,
        );
        let uid = device.uid.clone();
        repo.device_permits
            .insert(type_index, Rc::new(Semaphore::new(1)));
        repo.writers.insert(
            type_index,
            Rc::new(WriterMailbox::new(driver.channels.len())),
        );
        repo.delay_logged.insert(type_index, Cell::new(0));
        repo.preload_in_flight
            .insert(type_index, Rc::new(Cell::new(false)));
        if delay_millis > 0 {
            repo.device_delays.insert(uid.clone(), delay_millis);
        }
        let driver_rc = Rc::new(driver);
        repo.devices.insert(
            uid.clone(),
            (Rc::new(RefCell::new(device)), Rc::clone(&driver_rc)),
        );
        let task = WriterTask {
            type_index,
            mailbox: Rc::clone(repo.writers.get(&type_index).unwrap()),
            semaphore: Rc::clone(repo.device_permits.get(&type_index).unwrap()),
            driver: driver_rc,
            config: Rc::clone(&repo.config),
            preloaded_statuses: Rc::clone(&repo.preloaded_statuses),
            duty_cache: repo.duty_cache.get(&type_index).map(Rc::clone),
            shutdown: repo.shutdown_token.clone(),
            write_permit_timeout: repo.device_write_permit_timeout,
            fan_control_param: None,
            delay_millis,
        };
        (uid, task)
    }

    /// Spawned so the write is enqueued before the test inspects state: an async fn does nothing
    /// until polled.
    #[cfg(feature = "gated-tests")]
    fn enqueue_write(
        repo: &Rc<HwmonRepo>,
        uid: &UID,
        channel: &str,
        duty: u8,
    ) -> crate::rt::SpawnTask<Result<()>> {
        let repo = Rc::clone(repo);
        let uid = uid.clone();
        let channel = channel.to_string();
        crate::rt::spawn_task(
            async move { repo.apply_setting_speed_fixed(&uid, &channel, duty).await },
        )
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_warm_dispatched_write_allocates_only_the_repository_future() {
        // The one allocation is the repository's boxed future. Two writes first warm the reply
        // channels.
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_fan_files(&dir, &[1]).await;
            let mut repo = empty_repo();
            let writer = TestWriter {
                type_index: 1,
                name: "dev",
                path: dir.clone(),
                channels: vec![fan_channel(1, "fan1", &dir)],
                delay_millis: 0,
                io: DeviceIo::threaded("dev", Duration::from_secs(5)).unwrap(),
            };
            let uid = install_writer(&mut repo, writer).await;
            let repo = Rc::new(repo);
            let duty_writer =
                crate::calibration::RepoWriter::rc(Rc::clone(&repo) as Rc<dyn Repository>);
            let state = Rc::new(crate::calibration::FanStateMap::new());
            let store = crate::calibration::CalibrationStore::empty();
            let dispatch = |duty| {
                crate::calibration::dispatch(&state, &store, &duty_writer, &uid, "fan1", duty, None)
            };
            for duty in [40, 50] {
                dispatch(duty).await.unwrap();
            }

            let (written, allocations) =
                crate::alloc_count::count_allocations_async(dispatch(60)).await;

            written.unwrap();
            let pwm = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(pwm.trim(), duty_to_pwm_value(60).to_string());
            assert_eq!(allocations, 1);
            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn a_status_poll_holds_the_permit_for_the_command_delay() {
        const DELAY_MS: u16 = 5_000;
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_fan_files(&dir, &[1]).await;
            let mut repo = empty_repo();
            install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                DELAY_MS,
            )
            .await;
            let repo = Rc::new(repo);

            Rc::clone(&repo).preload_statuses().await;
            sleep(Duration::from_millis(20)).await;

            let permit = repo.device_permits.get(&1).unwrap();
            assert!(
                permit.try_acquire().is_err(),
                "the command delay must hold the permit after a status poll"
            );
            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn coalescer_collapses_burst_to_single_write() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1]).await;

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                0,
            )
            .await;
            let repo = Rc::new(repo);
            let permit_sem = Rc::clone(repo.device_permits.get(&1).unwrap());
            let permit_hold = permit_sem.acquire().await.unwrap();

            let mut handles = Vec::with_capacity(5);
            for duty in [10_u8, 20, 30, 40, 50] {
                handles.push(enqueue_write(&repo, &uid, "fan1", duty));
            }
            sleep(Duration::from_millis(20)).await;

            drop(permit_hold);
            for handle in handles {
                handle
                    .await
                    .expect("join should not fail")
                    .expect("each waiter must resolve Ok");
            }
            let pwm_after = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(
                pwm_after.trim(),
                duty_to_pwm_value(50).to_string(),
                "final pwm value must reflect the latest target (duty=50)"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_device_waiting_for_its_permit_holds_up_no_other() {
        // Both orders: read one after another, whichever device came first would keep the second
        // from landing in one of the two passes.
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let mut repo = empty_repo();
            repo.device_read_permit_timeout = Duration::from_secs(30);
            for type_index in [1, 2] {
                let dir = tmp.path().join(format!("dev{type_index}"));
                seed_fan_files(&dir, &[1]).await;
                install_device_and_spawn_writer(
                    &mut repo,
                    type_index,
                    "dev",
                    dir.clone(),
                    vec![fan_channel(1, "fan1", &dir)],
                    0,
                )
                .await;
            }
            let repo = Rc::new(repo);
            for (held, free) in [(1, 2), (2, 1)] {
                repo.preloaded_statuses.borrow_mut().clear();
                let permit = Rc::clone(repo.device_permits.get(&held).unwrap());
                let _hold = permit.acquire().await.unwrap();

                let preload = Rc::clone(&repo).preload_statuses();
                let outcome = crate::rt::timeout(Duration::from_secs(2), preload).await;

                assert!(outcome.is_err(), "device {held} must still be waiting");
                let preloaded = repo.preloaded_statuses.borrow();
                assert!(
                    preloaded.contains_key(&free),
                    "device {free} waited on {held}"
                );
                assert!(preloaded.contains_key(&held).not());
            }
            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn coalescer_pending_supersedes_waiting_per_channel() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1]).await;

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                0,
            )
            .await;
            let repo = Rc::new(repo);
            let permit_sem = Rc::clone(repo.device_permits.get(&1).unwrap());
            let permit_hold = permit_sem.acquire().await.unwrap();

            // First write: writer drains it into its local frame
            // and blocks on acquire while we hold the permit.
            let h0 = enqueue_write(&repo, &uid, "fan1", 10);
            sleep(Duration::from_millis(30)).await;

            let h1 = enqueue_write(&repo, &uid, "fan1", 20);
            let h2 = enqueue_write(&repo, &uid, "fan1", 30);
            let h3 = enqueue_write(&repo, &uid, "fan1", 40);
            let h4 = enqueue_write(&repo, &uid, "fan1", 50);
            sleep(Duration::from_millis(20)).await;

            {
                let pending = repo.writers.get(&1).unwrap().pending.borrow();
                assert_eq!(pending_count(&pending), 1, "one channel, one pending entry");
                let entry = pending[FAN1_INDEX].as_ref().expect("entry must exist");
                assert_eq!(entry.target_duty, 50, "latest target wins");
            }

            // Superseded handles resolve Ok before the permit is
            // released; only the surviving waiter blocks on the
            // hardware write.
            for handle in [h1, h2, h3] {
                handle.await.unwrap().unwrap();
            }

            drop(permit_hold);
            h0.await.unwrap().unwrap();
            h4.await.unwrap().unwrap();
            let pwm_after = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(
                pwm_after.trim(),
                duty_to_pwm_value(50).to_string(),
                "final pwm value must reflect the latest target"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn coalescer_only_surviving_waiter_sees_write_error() {
        // Reporting the failure to a superseded waiter would be a lie since its target was never
        // attempted, and would multiply the same error log per channel.
        cc_fs::test_runtime(async {
            // Skip seeding pwm1: set_pwm_duty's write fails because
            // the parent path doesn't exist.
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("missing-dev");
            cc_fs::create_dir_all(&base).await.unwrap();

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                0,
            )
            .await;
            let repo = Rc::new(repo);
            let permit_sem = Rc::clone(repo.device_permits.get(&1).unwrap());
            let permit_hold = permit_sem.acquire().await.unwrap();

            // h1 is drained into the writer's local frame and blocks
            // on acquire; h2 and h3 land in the mailbox, h3
            // supersedes h2 there.
            let h1 = enqueue_write(&repo, &uid, "fan1", 30);
            sleep(Duration::from_millis(20)).await;
            let h2 = enqueue_write(&repo, &uid, "fan1", 40);
            let h3 = enqueue_write(&repo, &uid, "fan1", 50);

            assert!(
                h2.await.unwrap().is_ok(),
                "superseded waiter must resolve Ok"
            );

            drop(permit_hold);
            let r1 = h1.await.unwrap();
            let r3 = h3.await.unwrap();
            assert!(
                r1.is_ok(),
                "in-flight value is superseded by the post-permit re-check; \
                 only the surviving target hits hardware"
            );
            assert!(
                r3.is_err(),
                "surviving waiter (the freshest value at write time) sees the actual error"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn coalescer_separate_channels_independent() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1, 2]).await;

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir), fan_channel(2, "fan2", &dir)],
                0,
            )
            .await;

            let h1 = repo.apply_setting_speed_fixed(&uid, "fan1", 50);
            let h2 = repo.apply_setting_speed_fixed(&uid, "fan2", 75);
            h1.await.unwrap();
            h2.await.unwrap();

            let pwm1 = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            let pwm2 = cc_fs::read_sysfs(&dir.join("pwm2")).await.unwrap();
            assert_eq!(pwm1.trim(), duty_to_pwm_value(50).to_string());
            assert_eq!(pwm2.trim(), duty_to_pwm_value(75).to_string());

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn coalescer_honors_command_delay() {
        cc_fs::test_runtime(async {
            const DELAY_MS: u16 = 100;
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1, 2]).await;

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir), fan_channel(2, "fan2", &dir)],
                DELAY_MS,
            )
            .await;
            let repo = Rc::new(repo);

            let permit_sem = Rc::clone(repo.device_permits.get(&1).unwrap());
            let permit_hold = permit_sem.acquire().await.unwrap();
            let h1 = enqueue_write(&repo, &uid, "fan1", 50);
            let h2 = enqueue_write(&repo, &uid, "fan2", 60);
            sleep(Duration::from_millis(20)).await;
            let start = Instant::now();
            drop(permit_hold);
            h1.await.unwrap().unwrap();
            h2.await.unwrap().unwrap();
            let elapsed = start.elapsed();
            assert!(
                elapsed >= Duration::from_millis(u64::from(DELAY_MS)),
                "two writes with {DELAY_MS}ms delay must serialize: elapsed={elapsed:?}"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn coalescer_drain_during_inflight_creates_next_pending() {
        cc_fs::test_runtime(async {
            const DELAY_MS: u16 = 100;
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1]).await;

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                DELAY_MS,
            )
            .await;
            let repo = Rc::new(repo);

            let h_first = enqueue_write(&repo, &uid, "fan1", 30);
            // Wait long enough for the writer to drain pending and
            // enter the per-write command delay.
            sleep(Duration::from_millis(30)).await;
            let h_second = enqueue_write(&repo, &uid, "fan1", 70);

            h_first.await.unwrap().unwrap();
            h_second.await.unwrap().unwrap();
            let pwm = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(
                pwm.trim(),
                duty_to_pwm_value(70).to_string(),
                "second write must observably hit hardware after the first"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn coalescer_per_device_isolation() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir_a = base.join("dev_a");
            let dir_b = base.join("dev_b");
            seed_fan_files(&dir_a, &[1]).await;
            seed_fan_files(&dir_b, &[1]).await;

            let mut repo = empty_repo();
            let uid_a = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev_a",
                dir_a.clone(),
                vec![fan_channel(1, "fan1", &dir_a)],
                0,
            )
            .await;
            let uid_b = install_device_and_spawn_writer(
                &mut repo,
                2,
                "dev_b",
                dir_b.clone(),
                vec![fan_channel(1, "fan1", &dir_b)],
                0,
            )
            .await;
            let repo = Rc::new(repo);

            let permit_a_sem = Rc::clone(repo.device_permits.get(&1).unwrap());
            let permit_a = permit_a_sem.acquire().await.unwrap();
            let h_a = enqueue_write(&repo, &uid_a, "fan1", 50);
            let h_b = enqueue_write(&repo, &uid_b, "fan1", 75);

            let b_start = Instant::now();
            h_b.await.unwrap().unwrap();
            let b_elapsed = b_start.elapsed();
            assert!(
                b_elapsed < Duration::from_millis(500),
                "device B should not be blocked by device A: elapsed={b_elapsed:?}"
            );
            let pwm_b = cc_fs::read_sysfs(&dir_b.join("pwm1")).await.unwrap();
            assert_eq!(pwm_b.trim(), duty_to_pwm_value(75).to_string());

            drop(permit_a);
            h_a.await.unwrap().unwrap();

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn coalescer_pending_capped_at_one_waiter_under_flood() {
        cc_fs::test_runtime(async {
            const FLOOD: usize = 200;
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1]).await;

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                0,
            )
            .await;
            let repo = Rc::new(repo);
            let permit_sem = Rc::clone(repo.device_permits.get(&1).unwrap());
            let permit_hold = permit_sem.acquire().await.unwrap();

            // First write so the writer drains it and blocks on
            // acquire. Subsequent writes then collapse onto the
            // mailbox's pending slot without being drained.
            let h_first = enqueue_write(&repo, &uid, "fan1", 1);
            sleep(Duration::from_millis(30)).await;

            let mut handles = Vec::with_capacity(FLOOD);
            for i in 0..FLOOD {
                let duty = u8::try_from((i % 99) + 1).unwrap();
                handles.push(enqueue_write(&repo, &uid, "fan1", duty));
            }
            sleep(Duration::from_millis(50)).await;

            {
                let pending = repo.writers.get(&1).unwrap().pending.borrow();
                assert_eq!(pending_count(&pending), 1, "one channel, one pending entry");
                let entry = pending[FAN1_INDEX]
                    .as_ref()
                    .expect("pending entry must exist");
                let last_duty = u8::try_from(((FLOOD - 1) % 99) + 1).unwrap();
                assert_eq!(entry.target_duty, last_duty, "latest target wins");
            }

            // All but the last caller were superseded and resolve
            // Ok before the permit is released; the last one is the
            // surviving waiter and only completes after the writer
            // drains the mailbox post-permit.
            let surviving = handles.pop().expect("flood must produce handles");
            for handle in handles {
                handle.await.unwrap().unwrap();
            }

            drop(permit_hold);
            h_first.await.unwrap().unwrap();
            surviving.await.unwrap().unwrap();

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn writer_swaps_in_freshest_target_before_writing() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1]).await;

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                0,
            )
            .await;
            let repo = Rc::new(repo);
            let permit_sem = Rc::clone(repo.device_permits.get(&1).unwrap());
            let permit_hold = permit_sem.acquire().await.unwrap();

            // The stale value goes into the writer's local frame and blocks on the held permit,
            // then a fresh value lands in the mailbox.
            let h_stale = enqueue_write(&repo, &uid, "fan1", 20);
            sleep(Duration::from_millis(30)).await;
            let h_fresh = enqueue_write(&repo, &uid, "fan1", 80);
            sleep(Duration::from_millis(20)).await;

            drop(permit_hold);
            assert!(
                h_stale.await.unwrap().is_ok(),
                "in-flight stale value must be superseded by re-check"
            );
            assert!(
                h_fresh.await.unwrap().is_ok(),
                "freshest target must be the one actually written"
            );

            let pwm = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(
                pwm.trim(),
                duty_to_pwm_value(80).to_string(),
                "pwm must reflect the fresh target, not the stale one"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[cfg(feature = "gated-tests")]
    const FAN1_INDEX: usize = 0;

    #[cfg(feature = "gated-tests")]
    fn pending_count(pending: &[Option<PendingWrite>]) -> usize {
        pending.iter().filter(|slot| slot.is_some()).count()
    }

    fn pending_with_duty(duty: u8) -> PendingWrite {
        let replies = ReplyPool::default();
        let (waiter, _reply) = replies.channel();
        PendingWrite {
            target_duty: duty,
            handover_count: 0,
            waiter,
        }
    }

    fn buffer_with(channel_count: usize, indices: &[usize]) -> Vec<Option<PendingWrite>> {
        let mut buffer = empty_pending(channel_count);
        for &channel_index in indices {
            buffer[channel_index] = Some(pending_with_duty(10));
        }
        buffer
    }

    #[test]
    fn order_entries_by_starvation_promotes_never_serviced() {
        let mut entries: Vec<(usize, PendingWrite)> = Vec::with_capacity(8);
        let mut buffer = buffer_with(8, &[0, 1, 5, 6]);
        let mut last_processed = vec![0; 8];
        last_processed[0] = 1;
        last_processed[1] = 2;
        order_entries_by_starvation(&mut buffer, &mut entries, &last_processed);
        let order: Vec<usize> = entries.iter().map(|(index, _)| *index).collect();
        // Both never-serviced channels come before any serviced one, in index order, and the
        // older-serviced channel comes before the newer one.
        assert_eq!(order, vec![5, 6, 0, 1], "never-serviced channels lead");
        assert!(buffer.iter().all(Option::is_none), "the buffer is drained");
    }

    #[test]
    fn order_entries_by_starvation_short_circuits_for_zero_or_one_entry() {
        let mut entries: Vec<(usize, PendingWrite)> = Vec::with_capacity(2);
        let mut buffer = empty_pending(2);
        let last_processed = vec![0; 2];
        order_entries_by_starvation(&mut buffer, &mut entries, &last_processed);
        assert!(entries.is_empty(), "empty buffer drains to empty entries");
        buffer[1] = Some(pending_with_duty(50));
        order_entries_by_starvation(&mut buffer, &mut entries, &last_processed);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, 1);
    }

    #[test]
    fn order_entries_by_starvation_breaks_tie_with_oldest_first() {
        let mut entries: Vec<(usize, PendingWrite)> = Vec::with_capacity(3);
        let mut buffer = buffer_with(3, &[0, 1, 2]);
        let last_processed = vec![30, 10, 20];
        order_entries_by_starvation(&mut buffer, &mut entries, &last_processed);
        let order: Vec<usize> = entries.iter().map(|(index, _)| *index).collect();
        assert_eq!(order, vec![1, 2, 0]);
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn coalescer_cancellation_drops_pending_writes() {
        // Resolution is Ok(()), not an error, so the engine's error-log path stays quiet during
        // shutdown.
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1]).await;

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                0,
            )
            .await;
            let repo = Rc::new(repo);
            let permit_sem = Rc::clone(repo.device_permits.get(&1).unwrap());
            let permit_hold = permit_sem.acquire().await.unwrap();

            let h1 = enqueue_write(&repo, &uid, "fan1", 30);
            let h2 = enqueue_write(&repo, &uid, "fan1", 60);
            let h3 = enqueue_write(&repo, &uid, "fan1", 90);
            // Wait for the spawned tasks to reach rx.await and land
            // their entry in pending before we cancel.
            sleep(Duration::from_millis(20)).await;

            repo.shutdown_token.cancel();
            // Permit stays held; writer must still resolve waiters
            // because its cancel-arm fires before any acquire.
            assert!(h1.await.unwrap().is_ok(), "shutdown waiter must resolve Ok");
            assert!(h2.await.unwrap().is_ok(), "shutdown waiter must resolve Ok");
            assert!(h3.await.unwrap().is_ok(), "shutdown waiter must resolve Ok");

            drop(permit_hold);
        });
    }

    /// An unbiased select! picks among ready branches at random, so each race runs this often.
    const RACE_ROUNDS: usize = 64;

    fn single_fan_writer(dir: &Path) -> TestWriter<'static> {
        TestWriter {
            type_index: 1,
            name: "dev",
            path: dir.to_path_buf(),
            channels: vec![fan_channel(1, "fan1", dir)],
            delay_millis: 0,
            io: DeviceIo::default(),
        }
    }

    #[test]
    #[serial]
    fn a_writer_woken_by_both_a_write_and_shutdown_writes_nothing() {
        // The writer is first polled with a stored notify, the shutdown cancel and a free
        // permit all ready, as when the shutdown reset runs before the writer is scheduled.
        // A write now would land after the fan was handed back to firmware.
        cc_fs::test_runtime(async {
            for _ in 0..RACE_ROUNDS {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path().join("dev");
                seed_fan_files(&dir, &[1]).await;
                let mut repo = empty_repo();
                let (_uid, task) = install_device(&mut repo, single_fan_writer(&dir)).await;
                let mailbox = Rc::clone(&task.mailbox);
                let reply = enqueue_pending_write(&mailbox, 0, 90);
                mailbox.fans[0].force_next_write.set(true);
                mailbox.notify.notify_one();
                repo.shutdown_token.cancel();
                assert_eq!(task.semaphore.available_permits(), 1);

                run_writer_task(task).await;

                assert!(
                    mailbox.fans[0].force_next_write.get(),
                    "a cancelled writer must not drain the mailbox"
                );

                assert!(
                    matches!(reply.await, Ok(Err(_))),
                    "the pending write must be cancelled, not applied"
                );
                let pwm = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
                assert_eq!(pwm.trim(), "128", "no duty may be written after shutdown");
            }
        });
    }

    #[test]
    #[serial]
    fn a_free_write_permit_is_refused_once_shutdown_starts() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_fan_files(&dir, &[1]).await;
            let mut repo = empty_repo();
            let (_uid, task) = install_device(&mut repo, single_fan_writer(&dir)).await;
            let permit = acquire_write_permit(&task, "fan1").await;
            assert!(permit.is_ok(), "a free permit is granted before shutdown");
            drop(permit);

            repo.shutdown_token.cancel();

            for _ in 0..RACE_ROUNDS {
                let permit = acquire_write_permit(&task, "fan1").await;
                assert!(
                    permit.is_err(),
                    "a write must not start once shutdown has begun"
                );
                assert_eq!(task.semaphore.available_permits(), 1);
            }
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn fast_device_no_added_latency() {
        // A neighbour holding the CPU (argon2 hashing, say) inflates a lone sample far past the
        // bound. Preemption only ever adds time, so the fastest of several runs is the one
        // closest to the real per-call cost.
        const ITERATIONS: u32 = 200;
        const ATTEMPTS: u32 = 5;
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1]).await;

            let mut repo = empty_repo();
            let uid = install_device_and_spawn_writer(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                0,
            )
            .await;

            let mut best = Duration::MAX;
            for _ in 0..ATTEMPTS {
                let start = Instant::now();
                for i in 0..ITERATIONS {
                    let duty = u8::try_from(i % 100).unwrap();
                    repo.apply_setting_speed_fixed(&uid, "fan1", duty)
                        .await
                        .unwrap();
                }
                best = best.min(start.elapsed() / ITERATIONS);
            }
            // Generous bound: the writer roundtrip on a healthy
            // host is well under a millisecond. 5 ms keeps CI
            // flakiness low without hiding a real regression.
            assert!(
                best < Duration::from_millis(5),
                "best average end-to-end {best:?} over {ITERATIONS} iterations \
                 regressed past 5 ms in {ATTEMPTS} attempts"
            );

            repo.shutdown_token.cancel();
        });
    }
}

#[cfg(test)]
mod slow_device_tests {
    use super::*;
    use crate::cc_fs;
    use crate::device::DeviceInfo;
    use crate::repositories::hwmon::fans::duty_to_pwm_value;
    use serial_test::serial;

    const TEST_TYPE_INDEX: TypeIndex = 1;

    fn fan_channel(number: u8, name: &str, base: &Path) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number,
            name: name.to_string(),
            caps: HwmonChannelCapabilities::FAN_WRITABLE
                | HwmonChannelCapabilities::PWM
                | HwmonChannelCapabilities::RPM,
            pwm_path: Some(base.join(format!("pwm{number}"))),
            rpm_path: Some(base.join(format!("fan{number}_input"))),
            ..Default::default()
        }
    }

    async fn seed_fan_files(base: &Path, fan_numbers: &[u8], pwm_value: u8) {
        cc_fs::create_dir_all(base).await.unwrap();
        for &n in fan_numbers {
            cc_fs::write(
                base.join(format!("pwm{n}")),
                pwm_value.to_string().into_bytes(),
            )
            .await
            .unwrap();
            cc_fs::write(base.join(format!("fan{n}_input")), b"1200".to_vec())
                .await
                .unwrap();
            cc_fs::write(base.join(format!("pwm{n}_enable")), b"1".to_vec())
                .await
                .unwrap();
        }
    }

    fn empty_repo() -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        )
    }

    async fn install_device(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        name: &str,
        path: PathBuf,
        channels: Vec<HwmonChannelInfo>,
        slow: bool,
        cached_entries: Vec<(&str, Duty, Instant)>,
    ) -> UID {
        let driver = HwmonDriverInfo {
            name: name.to_string(),
            path,
            channels,
            u_id: format!("test-uid-{name}-{type_index}"),
            drivetemp: DrivetempState::default(),
            apple_fans: None,
            ..Default::default()
        }
        .with_read_registry()
        .await;
        install_driver(repo, type_index, driver, slow, cached_entries)
    }

    fn install_driver(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        driver: HwmonDriverInfo,
        slow: bool,
        cached_entries: Vec<(&str, Duty, Instant)>,
    ) -> UID {
        let device = Device::new(
            driver.name.clone(),
            DeviceType::Hwmon,
            type_index,
            None,
            DeviceInfo::default(),
            Some(driver.u_id.clone()),
            1.0,
        );
        let uid = device.uid.clone();
        repo.device_permits
            .insert(type_index, Rc::new(Semaphore::new(1)));
        repo.writers.insert(
            type_index,
            Rc::new(WriterMailbox::new(driver.channels.len())),
        );
        repo.delay_logged.insert(type_index, Cell::new(0));
        repo.preload_in_flight
            .insert(type_index, Rc::new(Cell::new(false)));
        if slow {
            repo.slow_devices.insert(type_index);
            let mut entries = HashMap::new();
            for (name, duty, verify_at) in cached_entries {
                entries.insert(
                    name.to_string(),
                    DutyCacheEntry {
                        last_known: duty,
                        next_verify_at: verify_at,
                    },
                );
            }
            repo.duty_cache
                .insert(type_index, Rc::new(RefCell::new(entries)));
        }
        let driver_rc = Rc::new(driver);
        repo.devices.insert(
            uid.clone(),
            (Rc::new(RefCell::new(device)), Rc::clone(&driver_rc)),
        );
        let task = WriterTask {
            type_index,
            mailbox: Rc::clone(repo.writers.get(&type_index).unwrap()),
            semaphore: Rc::clone(repo.device_permits.get(&type_index).unwrap()),
            driver: driver_rc,
            config: Rc::clone(&repo.config),
            preloaded_statuses: Rc::clone(&repo.preloaded_statuses),
            duty_cache: repo.duty_cache.get(&type_index).map(Rc::clone),
            shutdown: repo.shutdown_token.clone(),
            write_permit_timeout: repo.device_write_permit_timeout,
            fan_control_param: None,
            delay_millis: 0,
        };
        crate::rt::spawn(run_writer_task(task));
        uid
    }

    fn enqueue_write(
        repo: &Rc<HwmonRepo>,
        uid: &UID,
        channel: &str,
        duty: u8,
    ) -> crate::rt::SpawnTask<Result<()>> {
        let repo = Rc::clone(repo);
        let uid = uid.clone();
        let channel = channel.to_string();
        crate::rt::spawn_task(
            async move { repo.apply_setting_speed_fixed(&uid, &channel, duty).await },
        )
    }

    fn seed_failsafe(repo: &HwmonRepo, type_index: TypeIndex, channel_statuses: &[ChannelStatus]) {
        let (cf, tf) = failsafe::create_failsafe_data(channel_statuses, &[]);
        if let Some(fsd) = FailsafeStatusData::new(cf, tf) {
            repo.failsafe_statuses.borrow_mut().insert(type_index, fsd);
        }
    }

    #[test]
    #[serial]
    fn round_robin_rotates_fan_start_index_per_tick() {
        // The Vec is cleared between ticks: an upsert updates in place, which would hide the
        // iteration order.
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1, 2, 3], 128).await;

            let mut repo = empty_repo();
            let _uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![
                    fan_channel(1, "fan1", &dir),
                    fan_channel(2, "fan2", &dir),
                    fan_channel(3, "fan3", &dir),
                ],
                false,
                vec![],
            )
            .await;
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[]);
            let driver = Rc::clone(&repo.devices.values().next().unwrap().1);

            let mut orders: Vec<Vec<String>> = Vec::with_capacity(3);
            for tick in 0..3_u64 {
                repo.preloaded_statuses
                    .borrow_mut()
                    .remove(&TEST_TYPE_INDEX);
                repo.tick_count.set(tick);
                repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
                let order: Vec<String> = repo
                    .preloaded_statuses
                    .borrow()
                    .get(&TEST_TYPE_INDEX)
                    .unwrap()
                    .0
                    .iter()
                    .map(|c| c.name.clone())
                    .collect();
                orders.push(order);
            }
            assert_eq!(orders[0], vec!["fan1", "fan2", "fan3"]);
            assert_eq!(orders[1], vec!["fan2", "fan3", "fan1"]);
            assert_eq!(orders[2], vec!["fan3", "fan1", "fan2"]);

            repo.shutdown_token.cancel();
        });
    }

    /// Batching must still decide per channel, or a slow device's pass stretches from a few hundred
    /// milliseconds to seconds and any queued fan write waits behind it.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn batched_fan_read_honours_each_channels_verify_deadline() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            // Both pwm files say 255 (100%). A cached channel must not show 100.
            seed_fan_files(&dir, &[1, 2], 255).await;

            let mut repo = empty_repo();
            let fresh = Instant::now() + Duration::from_secs(60);
            let due = Instant::now() - Duration::from_secs(1);
            let _uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir), fan_channel(2, "fan2", &dir)],
                true,
                vec![("fan1", 50, fresh), ("fan2", 10, due)],
            )
            .await;
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[]);
            let driver = Rc::clone(&repo.devices.values().next().unwrap().1);

            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;

            {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, _) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
                let duty_of = |name: &str| {
                    channels
                        .iter()
                        .find(|c| c.name == name)
                        .unwrap_or_else(|| panic!("{name} missing"))
                        .duty
                };
                assert_eq!(
                    duty_of("fan1"),
                    Some(50.0),
                    "a channel whose verify is not due keeps its cached duty, so its pwm is not \
                     read"
                );
                assert_eq!(
                    duty_of("fan2"),
                    Some(100.0),
                    "a channel whose verify is due gets a real pwm read"
                );
            }

            // The due channel's verify must have been rescheduled, or it would read every tick.
            {
                let cache = repo.duty_cache.get(&TEST_TYPE_INDEX).unwrap().borrow();
                assert_eq!(cache.get("fan2").unwrap().last_known, 100);
                assert!(
                    cache.get("fan2").unwrap().next_verify_at > Instant::now(),
                    "a real read must push the next verify into the future"
                );
                assert_eq!(
                    cache.get("fan1").unwrap().last_known,
                    50,
                    "an unread channel's cache entry is left alone"
                );
            }

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn slow_device_preload_uses_cached_duty_until_verify_due() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            // pwm1 file says duty=255 (=> 100%); cache says 50.
            // If preload uses the cache, we see 50 in the upsert.
            // If it does a real read, we see 100.
            seed_fan_files(&dir, &[1], 255).await;
            let mut repo = empty_repo();
            let future_verify = Instant::now() + Duration::from_secs(60);
            let _uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                true,
                vec![("fan1", 50, future_verify)],
            )
            .await;
            seed_failsafe(&repo, TEST_TYPE_INDEX, &[]);
            let driver = Rc::clone(&repo.devices.values().next().unwrap().1);

            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            let cached_seen = repo
                .preloaded_statuses
                .borrow()
                .get(&TEST_TYPE_INDEX)
                .unwrap()
                .0[0]
                .duty;
            assert_eq!(cached_seen, Some(50.0), "should use cached duty");

            {
                let mut entries = repo.duty_cache[&TEST_TYPE_INDEX].borrow_mut();
                let entry = entries.get_mut("fan1").unwrap();
                entry.next_verify_at = Instant::now().checked_sub(Duration::from_secs(1)).unwrap();
            }
            repo.preloaded_statuses
                .borrow_mut()
                .remove(&TEST_TYPE_INDEX);
            repo.preload_device_statuses(TEST_TYPE_INDEX, &driver).await;
            let real_seen = repo
                .preloaded_statuses
                .borrow()
                .get(&TEST_TYPE_INDEX)
                .unwrap()
                .0[0]
                .duty;
            assert_eq!(
                real_seen,
                Some(100.0),
                "should refresh from sysfs once verify is due"
            );
            // Borrow scoped so it drops before the next await (clippy::await_holding_refcell_ref).
            {
                let entries = repo.duty_cache[&TEST_TYPE_INDEX].borrow();
                assert_eq!(entries["fan1"].last_known, 100);
            }

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn manual_control_invalidates_cache() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1], 128).await;
            let mut repo = empty_repo();
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                true,
                vec![("fan1", 50, Instant::now() + Duration::from_secs(60))],
            )
            .await;
            assert_eq!(repo.duty_cache[&TEST_TYPE_INDEX].borrow().len(), 1);

            repo.apply_setting_manual_control(&uid, "fan1")
                .await
                .unwrap();

            assert!(
                repo.duty_cache[&TEST_TYPE_INDEX]
                    .borrow()
                    .get("fan1")
                    .is_none(),
                "manual_control must invalidate the cache entry"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn reset_invalidates_cache() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1], 128).await;
            // Channel needs pwm_enable_default for set_pwm_enable_to_default_or_auto.
            let mut channel = fan_channel(1, "fan1", &dir);
            channel.pwm_enable_default = Some(2);
            let mut repo = empty_repo();
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![channel],
                true,
                vec![("fan1", 50, Instant::now() + Duration::from_secs(60))],
            )
            .await;
            assert_eq!(repo.duty_cache[&TEST_TYPE_INDEX].borrow().len(), 1);

            repo.apply_setting_reset(&uid, "fan1").await.unwrap();

            assert!(
                repo.duty_cache[&TEST_TYPE_INDEX]
                    .borrow()
                    .get("fan1")
                    .is_none(),
                "reset must invalidate the cache entry"
            );

            repo.shutdown_token.cancel();
        });
    }

    /// An Apple Silicon fan's duty is derived from its speed, so a fan held at its minimum reads 0%
    /// exactly like one the firmware runs, and skipping the 0% write would leave it held.
    #[test]
    #[serial]
    fn an_apple_silicon_write_is_never_skipped() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().to_path_buf();
            for (file, value) in [
                ("fan1_target", "1499"),
                ("fan1_input", "1499"),
                ("fan1_min", "1499"),
                ("fan1_max", "5348"),
            ] {
                cc_fs::write(dir.join(file), value.as_bytes().to_vec())
                    .await
                    .unwrap();
            }
            let io = DeviceIo::default();
            let apple_driver = apple::detect(devices::DEVICE_NAME_MAC_SMC, &dir).unwrap();
            let channels = apple_driver.init_fans(&dir, &io).await.unwrap();
            let apple_fans = apple_driver.fans(&dir, &channels, &io).await;
            let driver = HwmonDriverInfo {
                name: devices::DEVICE_NAME_MAC_SMC.to_string(),
                path: dir.clone(),
                channels,
                u_id: "test-uid-macsmc".to_string(),
                apple_fans: Some(apple_fans),
                ..Default::default()
            }
            .with_read_registry()
            .await;
            let mut repo = empty_repo();
            let uid = install_driver(&mut repo, TEST_TYPE_INDEX, driver, false, vec![]);
            repo.preloaded_statuses.borrow_mut().insert(
                TEST_TYPE_INDEX,
                (
                    vec![ChannelStatus {
                        name: "fan1".to_string(),
                        duty: Some(0.0),
                        rpm: Some(1499),
                        ..Default::default()
                    }],
                    vec![],
                ),
            );
            let repo = Rc::new(repo);

            enqueue_write(&repo, &uid, "fan1", 0)
                .await
                .unwrap()
                .unwrap();

            let target = cc_fs::read_sysfs(&dir.join("fan1_target")).await.unwrap();
            repo.shutdown_token.cancel();
            assert_eq!(target.trim(), "0", "the fan must be handed to the firmware");
        });
    }

    #[test]
    #[serial]
    fn a_written_duty_takes_a_fan_and_a_skipped_one_does_not() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_fan_files(&dir, &[1], 128).await;
            let mut repo = empty_repo();
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                false,
                vec![],
            )
            .await;
            repo.preloaded_statuses.borrow_mut().insert(
                TEST_TYPE_INDEX,
                (
                    vec![ChannelStatus {
                        name: "fan1".to_string(),
                        duty: Some(50.0),
                        ..Default::default()
                    }],
                    vec![],
                ),
            );
            let repo = Rc::new(repo);
            let is_taken = || repo.devices[&uid].1.taken_channels.is_taken("fan1");

            enqueue_write(&repo, &uid, "fan1", 50)
                .await
                .unwrap()
                .unwrap();
            let taken_after_skip = is_taken();
            enqueue_write(&repo, &uid, "fan1", 60)
                .await
                .unwrap()
                .unwrap();

            assert!(taken_after_skip.not());
            assert!(is_taken());
            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn write_skips_when_preloaded_status_matches_target() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1], 99).await;
            // Place a sentinel in pwm1 we'll detect afterwards.
            cc_fs::write(dir.join("pwm1"), b"42".to_vec())
                .await
                .unwrap();

            let mut repo = empty_repo();
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                false,
                vec![],
            )
            .await;
            repo.preloaded_statuses.borrow_mut().insert(
                TEST_TYPE_INDEX,
                (
                    vec![ChannelStatus {
                        name: "fan1".to_string(),
                        duty: Some(50.0),
                        rpm: Some(1200),
                        ..Default::default()
                    }],
                    vec![],
                ),
            );
            let repo = Rc::new(repo);

            enqueue_write(&repo, &uid, "fan1", 50)
                .await
                .unwrap()
                .unwrap();

            let pwm = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(
                pwm.trim(),
                "42",
                "sentinel must remain: write should have been skipped"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn forces_write_after_manual_control_even_when_preloaded_matches() {
        // Guards the 4.3.0 regression on boards whose EC reclaims pwm_enable immediately after we
        // set manual mode.
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1], 99).await;
            cc_fs::write(dir.join("pwm1"), b"42".to_vec())
                .await
                .unwrap();

            let mut repo = empty_repo();
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                false,
                vec![],
            )
            .await;
            repo.preloaded_statuses.borrow_mut().insert(
                TEST_TYPE_INDEX,
                (
                    vec![ChannelStatus {
                        name: "fan1".to_string(),
                        duty: Some(50.0),
                        rpm: Some(1200),
                        ..Default::default()
                    }],
                    vec![],
                ),
            );

            repo.apply_setting_manual_control(&uid, "fan1")
                .await
                .unwrap();
            assert!(
                repo.writers[&TEST_TYPE_INDEX].fans[0]
                    .force_next_write
                    .get(),
                "manual_control must arm force_next_write for the channel"
            );
            let repo = Rc::new(repo);

            enqueue_write(&repo, &uid, "fan1", 50)
                .await
                .unwrap()
                .unwrap();

            let pwm = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(
                pwm.trim(),
                duty_to_pwm_value(50).to_string(),
                "force flag must defeat write-skip on first write after manual_control"
            );
            assert!(
                repo.writers[&TEST_TYPE_INDEX].fans[0]
                    .force_next_write
                    .get()
                    .not(),
                "force flag must be cleared after the write it forced"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn force_flag_consumed_after_one_write() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1], 99).await;
            cc_fs::write(dir.join("pwm1"), b"42".to_vec())
                .await
                .unwrap();

            let mut repo = empty_repo();
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                false,
                vec![],
            )
            .await;
            repo.preloaded_statuses.borrow_mut().insert(
                TEST_TYPE_INDEX,
                (
                    vec![ChannelStatus {
                        name: "fan1".to_string(),
                        duty: Some(50.0),
                        rpm: Some(1200),
                        ..Default::default()
                    }],
                    vec![],
                ),
            );

            repo.apply_setting_manual_control(&uid, "fan1")
                .await
                .unwrap();
            let repo = Rc::new(repo);

            enqueue_write(&repo, &uid, "fan1", 50)
                .await
                .unwrap()
                .unwrap();
            let pwm_first = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(
                pwm_first.trim(),
                duty_to_pwm_value(50).to_string(),
                "first write must be forced through"
            );

            cc_fs::write(dir.join("pwm1"), b"42".to_vec())
                .await
                .unwrap();
            enqueue_write(&repo, &uid, "fan1", 50)
                .await
                .unwrap()
                .unwrap();
            let pwm_second = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(
                pwm_second.trim(),
                "42",
                "second write must hit normal write-skip (flag is one-shot)"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn force_flag_per_channel_isolated() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1, 2], 99).await;
            cc_fs::write(dir.join("pwm1"), b"42".to_vec())
                .await
                .unwrap();
            cc_fs::write(dir.join("pwm2"), b"42".to_vec())
                .await
                .unwrap();

            let mut repo = empty_repo();
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir), fan_channel(2, "fan2", &dir)],
                false,
                vec![],
            )
            .await;
            repo.preloaded_statuses.borrow_mut().insert(
                TEST_TYPE_INDEX,
                (
                    vec![
                        ChannelStatus {
                            name: "fan1".to_string(),
                            duty: Some(50.0),
                            rpm: Some(1200),
                            ..Default::default()
                        },
                        ChannelStatus {
                            name: "fan2".to_string(),
                            duty: Some(70.0),
                            rpm: Some(1500),
                            ..Default::default()
                        },
                    ],
                    vec![],
                ),
            );

            repo.apply_setting_manual_control(&uid, "fan1")
                .await
                .unwrap();
            let fans = &repo.writers[&TEST_TYPE_INDEX].fans;
            assert!(
                fans[0].force_next_write.get(),
                "fan1 must be armed by manual_control"
            );
            assert!(
                fans[1].force_next_write.get().not(),
                "fan2 must not be affected by manual_control on fan1"
            );
            let repo = Rc::new(repo);

            enqueue_write(&repo, &uid, "fan2", 70)
                .await
                .unwrap()
                .unwrap();
            let pwm2 = cc_fs::read_sysfs(&dir.join("pwm2")).await.unwrap();
            assert_eq!(
                pwm2.trim(),
                "42",
                "fan2 sentinel must survive: write-skip applies, no force"
            );

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn write_proceeds_when_preloaded_status_differs() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1], 99).await;
            cc_fs::write(dir.join("pwm1"), b"42".to_vec())
                .await
                .unwrap();

            let mut repo = empty_repo();
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                false,
                vec![],
            )
            .await;
            repo.preloaded_statuses.borrow_mut().insert(
                TEST_TYPE_INDEX,
                (
                    vec![ChannelStatus {
                        name: "fan1".to_string(),
                        duty: Some(50.0),
                        rpm: Some(1200),
                        ..Default::default()
                    }],
                    vec![],
                ),
            );
            let repo = Rc::new(repo);

            enqueue_write(&repo, &uid, "fan1", 60)
                .await
                .unwrap()
                .unwrap();

            let pwm = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(pwm.trim(), duty_to_pwm_value(60).to_string());

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn write_proceeds_when_preloaded_status_missing() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1], 99).await;

            let mut repo = empty_repo();
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                false,
                vec![],
            )
            .await;
            let repo = Rc::new(repo);

            enqueue_write(&repo, &uid, "fan1", 70)
                .await
                .unwrap()
                .unwrap();

            let pwm = cc_fs::read_sysfs(&dir.join("pwm1")).await.unwrap();
            assert_eq!(pwm.trim(), duty_to_pwm_value(70).to_string());

            repo.shutdown_token.cancel();
        });
    }

    #[test]
    #[serial]
    fn slow_device_duty_cache_updated_on_write() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_fan_files(&dir, &[1], 99).await;

            let mut repo = empty_repo();
            let future_verify = Instant::now() + Duration::from_secs(60);
            let uid = install_device(
                &mut repo,
                TEST_TYPE_INDEX,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir)],
                true,
                vec![("fan1", 30, future_verify)],
            )
            .await;
            // The target differs from the preloaded 30 so the write goes through.
            repo.preloaded_statuses.borrow_mut().insert(
                TEST_TYPE_INDEX,
                (
                    vec![ChannelStatus {
                        name: "fan1".to_string(),
                        duty: Some(30.0),
                        rpm: Some(1200),
                        ..Default::default()
                    }],
                    vec![],
                ),
            );
            let repo = Rc::new(repo);

            enqueue_write(&repo, &uid, "fan1", 80)
                .await
                .unwrap()
                .unwrap();

            // Borrow scoped so it drops before the next await
            // (clippy::await_holding_refcell_ref).
            {
                let entries = repo.duty_cache[&TEST_TYPE_INDEX].borrow();
                assert_eq!(
                    entries["fan1"].last_known, 80,
                    "slow-device cache must absorb the new write"
                );
                assert_eq!(
                    entries["fan1"].next_verify_at, future_verify,
                    "writes do not reset the verification clock"
                );
            }

            repo.shutdown_token.cancel();
        });
    }

    #[cfg(feature = "gated-tests")]
    async fn poll_once<F: Future>(future: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
        let mut future = Some(future);
        std::future::poll_fn(|cx| std::task::Poll::Ready(future.take().unwrap().poll(cx))).await
    }

    /// A slow device with three fans whose worker is served by hand, fan1 and fan2 cached and
    /// fan3 due. Returns the raw value each read slot answers with.
    #[cfg(feature = "gated-tests")]
    async fn mid_read_setup(
        dir: &Path,
    ) -> (
        HwmonRepo,
        Rc<HwmonDriverInfo>,
        tokio::sync::mpsc::Receiver<crate::repositories::hwmon::device_io::Request>,
        HashMap<ReadIndex, String>,
    ) {
        seed_fan_files(dir, &[1, 2, 3], 255).await;
        let mut driver = HwmonDriverInfo {
            name: "dev".to_string(),
            path: dir.to_path_buf(),
            channels: (1..=3)
                .map(|n| fan_channel(n, &format!("fan{n}"), dir))
                .collect(),
            u_id: "test-uid-mid-read".to_string(),
            ..Default::default()
        }
        .with_read_registry()
        .await;
        let (wedged_io, rx) = DeviceIo::wedged_for_test(Duration::from_secs(60));
        driver.io = wedged_io;
        let mut values = HashMap::new();
        let raw = [(255, 1100), (128, 2200), (51, 3300)];
        for (channel, (pwm, rpm)) in driver.channels.iter().zip(raw) {
            values.insert(channel.read_slot.pwm.unwrap(), pwm.to_string());
            values.insert(channel.read_slot.rpm.unwrap(), rpm.to_string());
        }
        let fresh = Instant::now() + Duration::from_secs(60);
        let mut repo = empty_repo();
        install_driver(
            &mut repo,
            TEST_TYPE_INDEX,
            driver,
            true,
            vec![("fan1", 40, fresh), ("fan2", 60, fresh)],
        );
        seed_failsafe(&repo, TEST_TYPE_INDEX, &[]);
        let driver = Rc::clone(&repo.devices.values().next().unwrap().1);
        (repo, driver, rx, values)
    }

    /// A walk that decides again after a mid-read cache drop takes more slots than the batch holds,
    /// shifting every later channel's values and running off the end of the batch.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn fan_decisions_survive_a_cache_drop_mid_read() {
        use crate::repositories::hwmon::device_io::Request;
        use std::pin::pin;

        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let (repo, driver, mut rx, values) = mid_read_setup(&tmp.path().join("dev")).await;

            let mut pass =
                pin!(repo.read_fan_channels(TEST_TYPE_INDEX, &driver, driver.channels.iter()));
            assert!(poll_once(pass.as_mut()).await.is_pending());
            let Ok(Request::ReadMany { mut buffers, reply }) = rx.try_recv() else {
                panic!("the pass must send one batch");
            };
            assert_eq!(
                buffers.indices.len(),
                4,
                "two rpm-only channels and one full"
            );
            repo.invalidate_duty_cache_entry(TEST_TYPE_INDEX, "fan1");
            buffers.values.clear();
            for index in &buffers.indices {
                let value = cc_fs::SysfsValue::from_bytes(values[index].as_bytes());
                buffers.values.push(Ok(value));
            }
            reply.send(Ok(buffers));
            pass.await;

            {
                let preloaded = repo.preloaded_statuses.borrow();
                let (channels, _) = preloaded.get(&TEST_TYPE_INDEX).unwrap();
                let read = |name: &str| {
                    let status = channels.iter().find(|c| c.name == name).unwrap();
                    (status.duty, status.rpm)
                };
                assert_eq!(channels.len(), 3);
                assert_eq!(read("fan1"), (Some(40.0), Some(1100)));
                assert_eq!(read("fan2"), (Some(60.0), Some(2200)));
                assert_eq!(read("fan3"), (Some(20.0), Some(3300)));
            }
            repo.shutdown_token.cancel();
        });
    }
}

/// Stands in for a run that drove every device's fan. Only gated tests call it.
#[cfg(all(test, feature = "gated-tests"))]
fn take_every_fan1(repo: &HwmonRepo) {
    for (_, driver) in repo.devices.values() {
        driver.taken_channels.mark("fan1");
    }
}

#[cfg(all(test, feature = "gated-tests"))]
mod prepare_for_sleep_tests {
    use super::*;
    use crate::cc_fs;
    use crate::device::DeviceInfo;
    use serial_test::serial;

    async fn seed_pwm_dir(base: &Path, pwm_enable_initial: &[u8]) {
        cc_fs::create_dir_all(base).await.unwrap();
        cc_fs::write(base.join("pwm1_enable"), pwm_enable_initial.to_vec())
            .await
            .unwrap();
        cc_fs::write(base.join("pwm1"), b"128".to_vec())
            .await
            .unwrap();
        cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
            .await
            .unwrap();
    }

    fn thinkpad_fan(
        number: u8,
        name: &str,
        base: &Path,
        pwm_enable_default: Option<u8>,
    ) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number,
            name: name.to_string(),
            pwm_enable_default,
            caps: HwmonChannelCapabilities::FAN_WRITABLE | HwmonChannelCapabilities::PWM,
            pwm_path: Some(base.join(format!("pwm{number}"))),
            rpm_path: Some(base.join(format!("fan{number}_input"))),
            ..Default::default()
        }
    }

    fn insert_thinkpad_device(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        driver_path: PathBuf,
        channels: Vec<HwmonChannelInfo>,
    ) {
        let driver = HwmonDriverInfo {
            name: devices::DEVICE_NAME_THINK_PAD.to_string(),
            path: driver_path,
            channels,
            u_id: format!("test-uid-thinkpad-{type_index}"),
            drivetemp: DrivetempState::default(),
            apple_fans: None,
            ..Default::default()
        };
        let device = Device::new(
            driver.name.clone(),
            DeviceType::Hwmon,
            type_index,
            None,
            DeviceInfo::default(),
            Some(driver.u_id.clone()),
            1.0,
        );
        let uid = device.uid.clone();
        repo.device_permits
            .insert(type_index, Rc::new(Semaphore::new(1)));
        repo.delay_logged.insert(type_index, Cell::new(0));
        repo.preload_in_flight
            .insert(type_index, Rc::new(Cell::new(false)));
        repo.devices
            .insert(uid, (Rc::new(RefCell::new(device)), Rc::new(driver)));
    }

    fn empty_repo() -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        )
    }

    #[test]
    #[serial]
    fn prepare_for_sleep_writes_auto_value() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_pwm_dir(&dir, b"1").await;

            let mut repo = empty_repo();
            insert_thinkpad_device(
                &mut repo,
                1,
                dir.clone(),
                vec![thinkpad_fan(1, "fan1", &dir, Some(2))],
            );
            take_every_fan1(&repo);

            repo.prepare_for_sleep().await;

            let after = cc_fs::read_sysfs(&dir.join("pwm1_enable")).await.unwrap();
            assert_eq!(
                after.trim(),
                "2",
                "fan should be set to auto mode for sleep"
            );
            for (_, driver) in repo.devices.values() {
                assert!(
                    driver.taken_channels.is_taken("fan1"),
                    "the fan is taken back on wake, so sleep does not release it"
                );
            }
        });
    }

    #[test]
    #[serial]
    fn prepare_for_sleep_leaves_a_fan_it_never_took() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_pwm_dir(&dir, b"1").await;
            let mut repo = empty_repo();
            let fan = thinkpad_fan(1, "fan1", &dir, Some(2));
            insert_thinkpad_device(&mut repo, 1, dir.clone(), vec![fan]);

            repo.prepare_for_sleep().await;

            let after = cc_fs::read_sysfs(&dir.join("pwm1_enable")).await.unwrap();
            assert_eq!(after.trim(), "1");
        });
    }

    /// Runs `write` against the fan, and the sleep hand-back beside it, each after its delay. The
    /// EC refuses the first `refusals` writes that reach it. Returns the outcome of `write` and
    /// every value sent, in order.
    async fn write_beside_hand_back(
        pwm_enable_initial: &[u8],
        write_delay: Duration,
        hand_back_delay: Duration,
        mut refusals: usize,
        write: impl AsyncFnOnce(&HwmonDriverInfo) -> Result<()>,
    ) -> (Result<()>, Vec<String>) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("dev");
        seed_pwm_dir(&dir, pwm_enable_initial).await;
        let mut repo = empty_repo();
        let fan = thinkpad_fan(1, "fan1", &dir, Some(2));
        insert_thinkpad_device(&mut repo, 1, dir.clone(), vec![fan]);
        take_every_fan1(&repo);
        let (io, mut recorder) = DeviceIo::recording_for_test();
        for (_, driver) in repo.devices.values_mut() {
            Rc::get_mut(driver).unwrap().io = io.clone();
        }
        let driver = Rc::clone(&repo.devices.values().next().unwrap().1);
        tokio::time::pause();

        let writing = async {
            rt::sleep(write_delay).await;
            write(&driver).await
        };
        let handing_back = async {
            rt::sleep(hand_back_delay).await;
            repo.prepare_for_sleep().await;
        };
        let (result, ()) = recorder
            .serve_driver(
                futures_util::future::join(writing, handing_back),
                |path, value| {
                    if refusals > 0 {
                        refusals -= 1;
                        return Err(std::io::Error::from_raw_os_error(nix::libc::EBUSY).into());
                    }
                    // The enable check after a duty write reads the mode back.
                    std::fs::write(path, value).unwrap();
                    Ok(())
                },
            )
            .await;
        let values = recorder.values().into_iter().map(str::to_owned).collect();
        (result, values)
    }

    /// Inside the first backoff, 25 ms.
    const DURING_BACKOFF: Duration = Duration::from_millis(10);

    async fn enable_manual(driver: &HwmonDriverInfo) -> Result<()> {
        let fan = &driver.channels[0];
        fans::set_pwm_enable_if_not_already(1, &driver.path, fan, &driver.io).await
    }

    #[test]
    #[serial]
    fn a_refused_manual_mode_is_not_retried_over_the_sleep_hand_back() {
        cc_fs::test_runtime(async {
            let (result, values) =
                write_beside_hand_back(b"2", Duration::ZERO, DURING_BACKOFF, 1, enable_manual)
                    .await;

            assert!(result.is_err());
            assert_eq!(values, ["1", "2"]);
        });
    }

    #[test]
    #[serial]
    fn a_refused_full_speed_is_not_retried_over_the_sleep_hand_back() {
        cc_fs::test_runtime(async {
            let (result, values) =
                write_beside_hand_back(b"1", Duration::ZERO, DURING_BACKOFF, 1, async |driver| {
                    thinkpad::set_to_full_speed(&driver.path, &driver.channels[0], &driver.io).await
                })
                .await;

            assert!(result.is_err());
            assert_eq!(values, ["255", "2"]);
        });
    }

    #[test]
    #[serial]
    fn a_mode_refused_while_the_sleep_hand_back_retries_is_not_retried_over_it() {
        cc_fs::test_runtime(async {
            let (result, values) =
                write_beside_hand_back(b"2", DURING_BACKOFF, Duration::ZERO, 2, enable_manual)
                    .await;

            assert!(result.is_err());
            assert_eq!(values, ["2", "1", "2"]);
        });
    }

    #[test]
    #[serial]
    fn the_sleep_hand_back_keeps_its_own_retries() {
        cc_fs::test_runtime(async {
            let (_, values) =
                write_beside_hand_back(b"1", Duration::ZERO, Duration::ZERO, 1, async |_| Ok(()))
                    .await;

            assert_eq!(values, ["2", "2"]);
        });
    }

    #[test]
    #[serial]
    fn prepare_for_sleep_does_not_hang_on_wedged_ec_write() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            cc_fs::create_dir_all(&dir).await.unwrap();
            // A write-open on a FIFO with no reader blocks, so set_pwm_enable hangs.
            let fifo_path = dir.join("pwm1_enable");
            let path_c = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
            // SAFETY: CString is valid; mode is a standard POSIX
            // value; mkfifo is safe for these args.
            let rc = unsafe { nix::libc::mkfifo(path_c.as_ptr(), 0o600) };
            assert_eq!(
                rc,
                0,
                "mkfifo failed: errno={}",
                std::io::Error::last_os_error()
            );

            let mut repo = empty_repo();
            insert_thinkpad_device(
                &mut repo,
                1,
                dir.clone(),
                vec![thinkpad_fan(1, "fan1", &dir, Some(2))],
            );
            take_every_fan1(&repo);
            let start = Instant::now();
            repo.prepare_for_sleep().await;
            let elapsed = start.elapsed();

            // Pair the FIFO BEFORE the assertions: a panic here
            // would leave the leaked blocking write thread stuck in
            // open() for the rest of the run. A blocking read-open
            // would itself hang if the timed-out write never reached
            // open(2), so open O_NONBLOCK (never blocks): a parked
            // write-open pairs the instant this fd opens. The write
            // cannot be cancelled: once paired it completes on its
            // own thread, into the pipe or with EPIPE. Hold the fd
            // for a grace period so it can pair and finish, then
            // close.
            let fifo_for_reader = fifo_path.clone();
            let _ = crate::rt::spawn_blocking(move || {
                use std::os::unix::fs::OpenOptionsExt;
                let _reader = std::fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(nix::libc::O_NONBLOCK)
                    .open(&fifo_for_reader)
                    .expect("nonblocking fifo read-open must not fail");
                std::thread::sleep(Duration::from_secs(2));
            })
            .await;

            assert!(
                elapsed >= PREPARE_FOR_SLEEP_WRITE_TIMEOUT,
                "write timeout should have elapsed at least once: {elapsed:?}"
            );
            assert!(
                elapsed < PREPARE_FOR_SLEEP_WRITE_TIMEOUT + Duration::from_millis(500),
                "prepare_for_sleep ran past the write timeout: {elapsed:?}"
            );
        });
    }
}

#[cfg(all(test, feature = "gated-tests"))]
mod restore_after_sleep_tests {
    use super::*;
    use crate::cc_fs;
    use crate::device::DeviceInfo;
    use serial_test::serial;

    const TEMP_ENABLE_FILE: &str = "temp1_enable";

    async fn insert_device_with_disabled_sensor(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        device_name: &str,
        driver_path: PathBuf,
    ) -> PathBuf {
        cc_fs::create_dir_all(&driver_path).await.unwrap();
        let enable_path = driver_path.join(TEMP_ENABLE_FILE);
        cc_fs::write(&enable_path, b"0".to_vec()).await.unwrap();
        cc_fs::write(driver_path.join("temp1_input"), b"0\n".to_vec())
            .await
            .unwrap();
        let io = DeviceIo::default();
        insert_device(repo, type_index, device_name, driver_path, io);
        enable_path
    }

    fn temp1() -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Temp,
            number: 1,
            name: "temp1".to_string(),
            ..Default::default()
        }
    }

    fn insert_device(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        device_name: &str,
        driver_path: PathBuf,
        io: DeviceIo,
    ) {
        insert_device_with_channels(
            repo,
            type_index,
            device_name,
            driver_path,
            io,
            vec![temp1()],
        );
    }

    fn insert_device_with_channels(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        device_name: &str,
        driver_path: PathBuf,
        io: DeviceIo,
        channels: Vec<HwmonChannelInfo>,
    ) {
        // Named as after detection, where a DIMM's driver name gives way to a display name.
        let display_name = if spd5118::affects(device_name) {
            format!("DIMM 0x5{type_index}")
        } else {
            device_name.to_string()
        };
        let driver = HwmonDriverInfo {
            name: display_name,
            path: driver_path,
            u_id: format!("test-uid-{device_name}-{type_index}"),
            channels,
            io,
            hwmon_name: device_name.to_string(),
            ..Default::default()
        };
        let device = Device::new(
            driver.name.clone(),
            DeviceType::Hwmon,
            type_index,
            None,
            DeviceInfo::default(),
            Some(driver.u_id.clone()),
            1.0,
        );
        let uid = device.uid.clone();
        repo.devices
            .insert(uid, (Rc::new(RefCell::new(device)), Rc::new(driver)));
    }

    fn empty_repo() -> HwmonRepo {
        HwmonRepo::new(
            Rc::new(Config::init_default_config().unwrap()),
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        )
    }

    #[test]
    #[serial]
    fn init_reenables_a_spd5118_sensor() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dimm = tmp.path().join("hwmon6");
            cc_fs::create_dir_all(&dimm).await.unwrap();
            for (file, value) in [
                ("name", spd5118::DEVICE_NAME),
                ("temp1_input", "0"),
                (TEMP_ENABLE_FILE, "0"),
            ] {
                cc_fs::write(dimm.join(file), value.as_bytes().to_vec())
                    .await
                    .unwrap();
            }
            // The SPD contents of a real module, as the driver exposes them.
            let eeprom = crate::repositories::hwmon::ddr5_spd::TestSpd::g_skill_24_gb().bytes();
            cc_fs::create_dir_all(dimm.join("device")).await.unwrap();
            cc_fs::write(dimm.join("device").join("eeprom"), eeprom)
                .await
                .unwrap();
            let mut repo = empty_repo();
            repo.device_paths_override = Some(vec![dimm.clone()]);

            repo.initialize_devices().await.unwrap();

            assert_eq!(repo.devices.len(), 1);
            for (device, driver) in repo.devices.values() {
                assert_eq!(driver.hwmon_name, spd5118::DEVICE_NAME);
                assert_eq!(
                    device.borrow().info.model.as_deref(),
                    Some("G.Skill 24 GB DDR5 (F5-8400J4052G24G)")
                );
            }
            let enabled = cc_fs::read_sysfs(dimm.join(TEMP_ENABLE_FILE))
                .await
                .unwrap();
            assert_eq!(enabled.trim(), "1");

            // The device as init left it is also restored on wake: a failed resume switches
            // the sensor off again.
            cc_fs::write(dimm.join(TEMP_ENABLE_FILE), b"0".to_vec())
                .await
                .unwrap();
            repo.restore_after_sleep().await;
            let enabled = cc_fs::read_sysfs(dimm.join(TEMP_ENABLE_FILE))
                .await
                .unwrap();
            assert_eq!(enabled.trim(), "1");
            repo.shutdown().await.unwrap();
        });
    }

    #[test]
    #[serial]
    fn waking_stops_at_the_first_stalled_dimm() {
        cc_fs::test_runtime(async {
            let mut repo = empty_repo();
            let mut queues = Vec::with_capacity(2);
            for type_index in [1, 2] {
                let (io, rx) = DeviceIo::wedged_for_test(Duration::from_millis(20));
                let path = PathBuf::from(format!("/sys/fake/hwmon{type_index}"));
                insert_device(&mut repo, type_index, spd5118::DEVICE_NAME, path, io);
                queues.push(rx);
            }

            repo.restore_after_sleep().await;

            let queued: usize = queues.iter().map(tokio::sync::mpsc::Receiver::len).sum();
            assert_eq!(queued, 1);
        });
    }

    #[test]
    #[serial]
    fn waking_ends_at_its_budget() {
        cc_fs::test_runtime(async {
            let reply_timeout = Duration::from_secs(5);
            let budget = Duration::from_millis(20);
            let mut repo = empty_repo();
            let (io, rx) = DeviceIo::wedged_for_test(reply_timeout);
            let path = PathBuf::from("/sys/fake/hwmon1");
            insert_device(&mut repo, 1, spd5118::DEVICE_NAME, path, io);
            let started = Instant::now();

            repo.restore_after_sleep_inner(budget).await;

            let elapsed = started.elapsed();
            assert!(elapsed >= budget);
            assert!(elapsed < reply_timeout, "took {elapsed:?}");
            // The pass got as far as asking the device.
            assert_eq!(rx.len(), 1);
        });
    }

    /// A disabled channel is absent from the device's channel list, so the fixture has none.
    #[test]
    #[serial]
    fn waking_leaves_a_disabled_temp_channel_alone() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dimm = tmp.path().join("hwmon6");
            cc_fs::create_dir_all(&dimm).await.unwrap();
            let enable_path = dimm.join(TEMP_ENABLE_FILE);
            cc_fs::write(&enable_path, b"0".to_vec()).await.unwrap();
            cc_fs::write(dimm.join("temp1_input"), b"0\n".to_vec())
                .await
                .unwrap();
            let mut repo = empty_repo();
            insert_device_with_channels(
                &mut repo,
                1,
                spd5118::DEVICE_NAME,
                dimm,
                DeviceIo::default(),
                vec![],
            );

            repo.restore_after_sleep().await;

            let enabled = cc_fs::read_sysfs(&enable_path).await.unwrap();
            assert_eq!(enabled.trim(), "0");
        });
    }

    #[test]
    #[serial]
    fn waking_reenables_only_spd5118_sensors() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let mut repo = empty_repo();
            let dimm_a = tmp.path().join("hwmon6");
            let dimm_b = tmp.path().join("hwmon8");
            let other = tmp.path().join("hwmon9");
            let dimm_a_enable =
                insert_device_with_disabled_sensor(&mut repo, 1, spd5118::DEVICE_NAME, dimm_a)
                    .await;
            let dimm_b_enable =
                insert_device_with_disabled_sensor(&mut repo, 2, spd5118::DEVICE_NAME, dimm_b)
                    .await;
            let other_enable =
                insert_device_with_disabled_sensor(&mut repo, 3, "jc42", other).await;

            repo.restore_after_sleep().await;

            for enable_path in [&dimm_a_enable, &dimm_b_enable] {
                let enabled = cc_fs::read_sysfs(enable_path).await.unwrap();
                assert_eq!(enabled.trim(), "1");
            }
            let other_enabled = cc_fs::read_sysfs(&other_enable).await.unwrap();
            assert_eq!(other_enabled.trim(), "0");
        });
    }
}

#[cfg(test)]
mod thinkpad_init_tests {
    use super::*;
    use crate::cc_fs;
    use serial_test::serial;

    async fn seed_manual_fan(dir: &Path) -> HwmonChannelInfo {
        cc_fs::create_dir_all(dir).await.unwrap();
        for (file, value) in [
            ("pwm1_enable", "1"),
            ("pwm1", "128"),
            ("fan1_input", "1200"),
        ] {
            cc_fs::write(dir.join(file), value.as_bytes().to_vec())
                .await
                .unwrap();
        }
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: 1,
            name: "fan1".to_string(),
            pwm_enable_default: Some(2),
            caps: HwmonChannelCapabilities::FAN_WRITABLE | HwmonChannelCapabilities::PWM,
            pwm_path: Some(dir.join("pwm1")),
            rpm_path: Some(dir.join("fan1_input")),
            ..Default::default()
        }
    }

    /// Init must not write `pwm_enable`, so a fan another tool holds in manual stays there. The
    /// timeout only has to outlast a sandbox.
    #[test]
    #[serial]
    fn init_reads_thinkpad_fan_control_without_writing() {
        cc_fs::test_runtime(async {
            for (fan_control, allowed) in [(Some("Y\n"), true), (Some("N\n"), false), (None, false)]
            {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path().join("dev");
                let fan = seed_manual_fan(&dir).await;
                let param_path = tmp.path().join("fan_control");
                if let Some(value) = fan_control {
                    cc_fs::write(&param_path, value.as_bytes().to_vec())
                        .await
                        .unwrap();
                }
                let driver = HwmonDriverInfo {
                    name: devices::DEVICE_NAME_THINK_PAD.to_string(),
                    hwmon_name: devices::DEVICE_NAME_THINK_PAD.to_string(),
                    path: dir.clone(),
                    channels: vec![fan],
                    ..Default::default()
                };
                let config = Rc::new(Config::init_default_config().unwrap());
                let overrides = Rc::new(crate::overrides::OverridesController::empty());
                let mut repo = HwmonRepo::new(config, vec![], overrides);
                repo.fan_control_option.thinkpad_param = param_path;

                repo.map_into_our_device_model(
                    vec![driver],
                    &HashMap::new(),
                    Duration::from_mins(1),
                    &IdentityReader::inline(),
                )
                .await
                .unwrap();

                assert_eq!(repo.devices.len(), 1);
                let (device_lock, _) = repo.devices.values().next().unwrap();
                let info = device_lock.borrow().info.clone();
                let expected = crate::device::FanControlToggle {
                    module: "thinkpad_acpi".to_string(),
                    is_on: allowed,
                    needs_daemon_restart: false,
                };
                assert_eq!(info.fan_control_toggle, Some(expected), "{fan_control:?}");
                assert_eq!(info.thinkpad_fan_control, Some(allowed), "{fan_control:?}");
                let pwm_enable = cc_fs::read_sysfs(dir.join("pwm1_enable")).await.unwrap();
                assert_eq!(pwm_enable.trim(), "1", "{fan_control:?}");
            }
        });
    }
}

#[cfg(test)]
mod shutdown_tests {
    use super::*;
    use crate::cc_fs;
    use crate::device::DeviceInfo;
    use serial_test::serial;

    fn fan_channel(
        number: u8,
        name: &str,
        base: &Path,
        pwm_enable_default: Option<u8>,
    ) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number,
            name: name.to_string(),
            pwm_enable_default,
            caps: HwmonChannelCapabilities::FAN_WRITABLE
                | HwmonChannelCapabilities::PWM
                | HwmonChannelCapabilities::RPM,
            pwm_path: Some(base.join(format!("pwm{number}"))),
            rpm_path: Some(base.join(format!("fan{number}_input"))),
            ..Default::default()
        }
    }

    /// `pwm_enable_initial` should be "1" (manual) so the reset path actually writes.
    async fn seed_pwm_dir(base: &Path, pwm_enable_initial: &[u8]) {
        cc_fs::create_dir_all(base).await.unwrap();
        cc_fs::write(base.join("pwm1_enable"), pwm_enable_initial.to_vec())
            .await
            .unwrap();
        cc_fs::write(base.join("pwm1"), b"128".to_vec())
            .await
            .unwrap();
        cc_fs::write(base.join("fan1_input"), b"1200".to_vec())
            .await
            .unwrap();
    }

    /// `u_id` includes `type_index` so every fake device hashes to a unique uid.
    fn insert_device(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        driver_name: &str,
        driver_path: PathBuf,
        channels: Vec<HwmonChannelInfo>,
    ) {
        insert_device_with_io(
            repo,
            type_index,
            driver_name,
            driver_path,
            channels,
            DeviceIo::default(),
        );
    }

    fn insert_device_with_io(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        driver_name: &str,
        driver_path: PathBuf,
        channels: Vec<HwmonChannelInfo>,
        io: DeviceIo,
    ) {
        let driver = HwmonDriverInfo {
            name: driver_name.to_string(),
            path: driver_path,
            channels,
            u_id: format!("test-uid-{driver_name}-{type_index}"),
            drivetemp: DrivetempState::default(),
            apple_fans: None,
            io,
            ..Default::default()
        };
        insert_driver(repo, type_index, driver);
    }

    fn insert_driver(repo: &mut HwmonRepo, type_index: TypeIndex, driver: HwmonDriverInfo) -> UID {
        let device = Device::new(
            driver.name.clone(),
            DeviceType::Hwmon,
            type_index,
            None,
            DeviceInfo::default(),
            Some(driver.u_id.clone()),
            1.0,
        );
        let uid = device.uid.clone();
        repo.device_permits
            .insert(type_index, Rc::new(Semaphore::new(1)));
        repo.delay_logged.insert(type_index, Cell::new(0));
        repo.preload_in_flight
            .insert(type_index, Rc::new(Cell::new(false)));
        repo.devices.insert(
            uid.clone(),
            (Rc::new(RefCell::new(device)), Rc::new(driver)),
        );
        uid
    }

    #[cfg(feature = "gated-tests")]
    async fn insert_applesmc_device(
        repo: &mut HwmonRepo,
        type_index: TypeIndex,
        dir: &Path,
    ) -> UID {
        cc_fs::create_dir_all(dir).await.unwrap();
        for (file, value) in [
            ("fan1_input", "3100"),
            ("fan1_min", "2000"),
            ("fan1_max", "6200"),
            ("fan1_manual", "1"),
        ] {
            cc_fs::write(dir.join(file), value.as_bytes().to_vec())
                .await
                .unwrap();
        }
        let channels = vec![HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: 1,
            name: "fan1".to_string(),
            caps: HwmonChannelCapabilities::APPLE_SMC
                | HwmonChannelCapabilities::FAN_WRITABLE
                | HwmonChannelCapabilities::RPM,
            rpm_path: Some(dir.join("fan1_input")),
            ..Default::default()
        }];
        let apple_fans = apple::detect("applesmc", dir)
            .unwrap()
            .fans(dir, &channels, &DeviceIo::default())
            .await;
        let driver = HwmonDriverInfo {
            name: "applesmc".to_string(),
            path: dir.to_path_buf(),
            channels,
            u_id: format!("test-uid-applesmc-{type_index}"),
            apple_fans: Some(apple_fans),
            ..Default::default()
        };
        insert_driver(repo, type_index, driver)
    }

    /// Apple drivers have no `pwmN_enable`, so the generic shutdown reset does not cover them.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn shutdown_returns_only_the_apple_fans_the_daemon_took() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir_taken = base.join("taken");
            let dir_untouched = base.join("untouched");
            let mut repo = empty_repo();
            let uid_taken = insert_applesmc_device(&mut repo, 1, &dir_taken).await;
            insert_applesmc_device(&mut repo, 2, &dir_untouched).await;
            repo.apply_setting_manual_control(&uid_taken, "fan1")
                .await
                .unwrap();
            let min_while_manual = cc_fs::read_sysfs(dir_taken.join("fan1_min")).await.unwrap();

            let result = repo.shutdown().await;

            let read = async |dir: &Path, file: &str| {
                cc_fs::read_sysfs(dir.join(file))
                    .await
                    .unwrap()
                    .trim()
                    .to_owned()
            };
            let taken_manual = read(&dir_taken, "fan1_manual").await;
            let taken_min = read(&dir_taken, "fan1_min").await;
            let untouched_manual = read(&dir_untouched, "fan1_manual").await;
            assert!(result.is_ok(), "shutdown should succeed: {result:?}");
            assert_eq!(min_while_manual.trim(), "0");
            assert_eq!(
                taken_manual, "0",
                "a fan the daemon drove returns to automatic"
            );
            assert_eq!(taken_min, "2000", "with its minimum restored");
            assert_eq!(
                untouched_manual, "1",
                "a fan the daemon never drove is left alone"
            );
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_reset_only_returns_the_apple_fans_the_daemon_took() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir_taken = tmp.path().join("taken");
            let dir_untouched = tmp.path().join("untouched");
            let mut repo = empty_repo();
            let uid_taken = insert_applesmc_device(&mut repo, 1, &dir_taken).await;
            let uid_untouched = insert_applesmc_device(&mut repo, 2, &dir_untouched).await;
            repo.apply_setting_manual_control(&uid_taken, "fan1")
                .await
                .unwrap();

            let taken = repo.apply_setting_reset(&uid_taken, "fan1").await;
            let untouched = repo.apply_setting_reset(&uid_untouched, "fan1").await;

            let read = async |dir: &Path| {
                let manual = cc_fs::read_sysfs(dir.join("fan1_manual")).await.unwrap();
                manual.trim().to_owned()
            };
            assert!(taken.is_ok(), "{taken:?}");
            assert!(untouched.is_ok(), "{untouched:?}");
            assert_eq!(read(&dir_taken).await, "0");
            assert_eq!(read(&dir_untouched).await, "1");
        });
    }

    /// With `fan_control` off the driver would refuse the write. The fan is taken first so the
    /// reset gets as far as the read-only check.
    #[test]
    #[serial]
    fn reset_leaves_a_read_only_apple_fan_alone() {
        cc_fs::test_runtime(async {
            use std::os::unix::fs::PermissionsExt;
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().to_path_buf();
            for (file, value) in [
                ("fan1_target", "1234"),
                ("fan1_input", "1520"),
                ("fan1_min", "1499"),
                ("fan1_max", "5348"),
            ] {
                cc_fs::write(dir.join(file), value.as_bytes().to_vec())
                    .await
                    .unwrap();
            }
            let read_only = std::fs::Permissions::from_mode(0o444);
            cc_fs::set_permissions(dir.join("fan1_target"), read_only)
                .await
                .unwrap();
            let io = DeviceIo::default();
            let apple_driver = apple::detect(devices::DEVICE_NAME_MAC_SMC, &dir).unwrap();
            let channels = apple_driver.init_fans(&dir, &io).await.unwrap();
            let apple_fans = apple_driver.fans(&dir, &channels, &io).await;
            let driver = HwmonDriverInfo {
                name: devices::DEVICE_NAME_MAC_SMC.to_string(),
                path: dir.clone(),
                channels,
                u_id: "test-uid-macsmc-read-only".to_string(),
                apple_fans: Some(apple_fans),
                ..Default::default()
            };
            let mut repo = empty_repo();
            let uid = insert_driver(&mut repo, 1, driver);
            repo.apply_setting_manual_control(&uid, "fan1")
                .await
                .unwrap();

            let result = repo.apply_setting_reset(&uid, "fan1").await;

            let target = cc_fs::read_sysfs(dir.join("fan1_target")).await.unwrap();
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(target.trim(), "1234");
        });
    }

    fn empty_repo() -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        )
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn shutdown_continues_after_permit_timeout_on_earlier_device() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir_a = base.join("dev_a");
            let dir_b = base.join("dev_b");
            seed_pwm_dir(&dir_a, b"1").await;
            seed_pwm_dir(&dir_b, b"1").await;

            let mut repo = empty_repo();
            // Short write timeout so the test does not wait 8 s.
            repo.device_write_permit_timeout = Duration::from_millis(100);
            insert_device(
                &mut repo,
                1,
                "dev_a",
                dir_a.clone(),
                vec![fan_channel(1, "fan1", &dir_a, Some(2))],
            );
            insert_device(
                &mut repo,
                2,
                "dev_b",
                dir_b.clone(),
                vec![fan_channel(1, "fan1", &dir_b, Some(2))],
            );

            // The Rc clone outlives the permit to satisfy the borrow checker.
            let sem_a = Rc::clone(repo.device_permits.get(&1).unwrap());
            let permit_a = sem_a.try_acquire().expect("permit A starts free");

            take_every_fan1(&repo);
            let result = repo.shutdown().await;

            assert!(result.is_err(), "shutdown should report failures");
            let err_msg = result.unwrap_err().to_string();
            assert!(
                err_msg.contains("dev_a:fan1"),
                "error should mention failed channel: {err_msg}"
            );
            assert!(
                err_msg.contains("1 channel failure"),
                "error should report count: {err_msg}"
            );
            let a_after = cc_fs::read_sysfs(&dir_a.join("pwm1_enable")).await.unwrap();
            assert_eq!(a_after.trim(), "1", "dev_a should not have been reset");
            let b_after = cc_fs::read_sysfs(&dir_b.join("pwm1_enable")).await.unwrap();
            assert_eq!(b_after.trim(), "2", "dev_b should have been reset");

            drop(permit_a);
        });
    }

    /// Systemd gives the daemon `TimeoutStopSec=10`; exceeding it means SIGKILL with fans left
    /// wherever the daemon last put them.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn shutdown_bounds_a_wedged_device_and_still_resets_the_others() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir_wedged = base.join("dev_wedged");
            let dir_healthy = base.join("dev_healthy");
            seed_pwm_dir(&dir_wedged, b"1").await;
            seed_pwm_dir(&dir_healthy, b"1").await;

            let mut repo = empty_repo();
            let (wedged_io, _rx) = DeviceIo::wedged_for_test(Duration::from_secs(30));
            insert_device_with_io(
                &mut repo,
                1,
                "dev_wedged",
                dir_wedged.clone(),
                vec![fan_channel(1, "fan1", &dir_wedged, Some(2))],
                wedged_io,
            );
            insert_device(
                &mut repo,
                2,
                "dev_healthy",
                dir_healthy.clone(),
                vec![fan_channel(1, "fan1", &dir_healthy, Some(2))],
            );

            take_every_fan1(&repo);
            let started = Instant::now();
            let result = repo.shutdown().await;
            let elapsed = started.elapsed();

            // The wedged device's reply budget is 30 s; the shutdown cap is what must bound this.
            assert!(
                elapsed >= SHUTDOWN_RESET_TIMEOUT,
                "shutdown should have spent the wedged device's budget: {elapsed:?}"
            );
            assert!(
                elapsed < SHUTDOWN_RESET_TIMEOUT * 3,
                "shutdown ran past its per-device cap: {elapsed:?}"
            );

            let err_msg = result
                .expect_err("shutdown reports the wedged device")
                .to_string();
            assert!(
                err_msg.contains("dev_wedged"),
                "error should name the un-reset device: {err_msg}"
            );

            let healthy_after = cc_fs::read_sysfs(&dir_healthy.join("pwm1_enable"))
                .await
                .unwrap();
            assert_eq!(healthy_after.trim(), "2", "healthy device should be reset");
        });
    }

    /// Unreachable is distinct from failsafe: failsafe means the device is alive with stale
    /// readings and safe values substituted; unreachable means nothing can be read from or
    /// written to it.
    #[test]
    #[serial]
    fn unreachable_devices_reports_only_the_wedged_one() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir_wedged = base.join("dev_wedged");
            let dir_healthy = base.join("dev_healthy");
            seed_pwm_dir(&dir_wedged, b"1").await;
            seed_pwm_dir(&dir_healthy, b"1").await;

            let mut repo = empty_repo();
            let (wedged_io, _rx) = DeviceIo::wedged_for_test(Duration::from_millis(10));
            insert_device_with_io(
                &mut repo,
                1,
                "dev_wedged",
                dir_wedged.clone(),
                vec![fan_channel(1, "fan1", &dir_wedged, Some(2))],
                wedged_io.clone(),
            );
            insert_device(
                &mut repo,
                2,
                "dev_healthy",
                dir_healthy.clone(),
                vec![fan_channel(1, "fan1", &dir_healthy, Some(2))],
            );

            assert!(repo.unreachable_devices().is_empty());

            for _ in 0..device_io::UNREACHABLE_AFTER_TIMEOUTS {
                let _ = wedged_io.read_value(&dir_wedged.join("pwm1")).await;
            }

            let reported = repo.unreachable_devices();
            assert_eq!(reported.len(), 1, "only the wedged device is unreachable");
            assert_eq!(reported[0].device_name, "dev_wedged");
            assert_eq!(
                reported[0].consecutive_timeouts,
                device_io::UNREACHABLE_AFTER_TIMEOUTS
            );
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn shutdown_returns_ok_on_happy_path() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let dir = base.join("dev");
            seed_pwm_dir(&dir, b"1").await;

            let mut repo = empty_repo();
            insert_device(
                &mut repo,
                1,
                "dev",
                dir.clone(),
                vec![fan_channel(1, "fan1", &dir, Some(2))],
            );

            take_every_fan1(&repo);
            let result = repo.shutdown().await;

            assert!(
                result.is_ok(),
                "happy-path shutdown should succeed: {result:?}"
            );
            let after = cc_fs::read_sysfs(&dir.join("pwm1_enable")).await.unwrap();
            assert_eq!(after.trim(), "2", "channel should be reset to default");
        });
    }

    fn single_device_uid(repo: &HwmonRepo) -> UID {
        assert_eq!(repo.devices.len(), 1);
        repo.devices.keys().next().unwrap().clone()
    }

    async fn pwm_enable_at(dir: &Path) -> String {
        cc_fs::read_sysfs(&dir.join("pwm1_enable"))
            .await
            .unwrap()
            .trim()
            .to_owned()
    }

    #[test]
    #[serial]
    fn shutdown_leaves_a_fan_it_never_took() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_pwm_dir(&dir, b"1").await;
            let mut repo = empty_repo();
            let fan = fan_channel(1, "fan1", &dir, Some(2));
            insert_device(&mut repo, 1, "dev", dir.clone(), vec![fan]);

            let result = repo.shutdown().await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(pwm_enable_at(&dir).await, "1");
        });
    }

    #[test]
    #[serial]
    fn shutdown_returns_a_fan_taken_by_manual_control() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_pwm_dir(&dir, b"2").await;
            let mut repo = empty_repo();
            let fan = fan_channel(1, "fan1", &dir, Some(2));
            insert_device(&mut repo, 1, "dev", dir.clone(), vec![fan]);
            let uid = single_device_uid(&repo);
            repo.apply_setting_manual_control(&uid, "fan1")
                .await
                .unwrap();
            let while_taken = pwm_enable_at(&dir).await;

            let result = repo.shutdown().await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(while_taken, "1");
            assert_eq!(pwm_enable_at(&dir).await, "2");
        });
    }

    /// The case of a saved Unmanaged setting re-applied at boot or on resume.
    #[test]
    #[serial]
    fn a_reset_leaves_a_fan_it_never_took() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_pwm_dir(&dir, b"1").await;
            let mut repo = empty_repo();
            let fan = fan_channel(1, "fan1", &dir, Some(2));
            insert_device(&mut repo, 1, "dev", dir.clone(), vec![fan]);
            let uid = single_device_uid(&repo);

            let result = repo.apply_setting_reset(&uid, "fan1").await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(pwm_enable_at(&dir).await, "1");
        });
    }

    /// The case of a Mode moving a driven fan to Unmanaged, then reapplied after another tool has
    /// set the fan.
    #[test]
    #[serial]
    fn a_fan_is_reset_once_and_then_left_alone() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_pwm_dir(&dir, b"2").await;
            let mut repo = empty_repo();
            let fan = fan_channel(1, "fan1", &dir, Some(2));
            insert_device(&mut repo, 1, "dev", dir.clone(), vec![fan]);
            let uid = single_device_uid(&repo);
            repo.apply_setting_manual_control(&uid, "fan1")
                .await
                .unwrap();

            repo.apply_setting_reset(&uid, "fan1").await.unwrap();
            let after_first_reset = pwm_enable_at(&dir).await;
            cc_fs::write(dir.join("pwm1_enable"), b"1".to_vec())
                .await
                .unwrap();
            repo.apply_setting_reset(&uid, "fan1").await.unwrap();
            let shutdown = repo.shutdown().await;

            assert_eq!(after_first_reset, "2");
            assert!(shutdown.is_ok(), "{shutdown:?}");
            assert_eq!(pwm_enable_at(&dir).await, "1");
        });
    }

    #[test]
    #[serial]
    fn a_failed_reset_is_retried_at_shutdown() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_pwm_dir(&dir, b"2").await;
            let mut repo = empty_repo();
            let fan = fan_channel(1, "fan1", &dir, Some(2));
            insert_device(&mut repo, 1, "dev", dir.clone(), vec![fan]);
            let uid = single_device_uid(&repo);
            repo.apply_setting_manual_control(&uid, "fan1")
                .await
                .unwrap();
            cc_fs::remove_file(dir.join("pwm1_enable")).await.unwrap();

            let failed_reset = repo.apply_setting_reset(&uid, "fan1").await;

            cc_fs::write(dir.join("pwm1_enable"), b"1".to_vec())
                .await
                .unwrap();
            let shutdown = repo.shutdown().await;

            assert!(failed_reset.is_err());
            assert!(shutdown.is_ok(), "{shutdown:?}");
            assert_eq!(pwm_enable_at(&dir).await, "2");
        });
    }

    /// A curve that fails part way may already have changed the fan. The curve point file is a
    /// directory, which no write can land on.
    #[test]
    #[serial]
    fn a_failed_hardware_curve_still_takes_the_fan() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_pwm_dir(&dir, b"2").await;
            let mut repo = empty_repo();
            let mut fan = fan_channel(1, "fan1", &dir, Some(2));
            fan.auto_curve = AutoCurveInfo::PWM { point_length: 2 };
            let temp = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Temp,
                number: 1,
                name: "temp1".to_string(),
                ..Default::default()
            };
            insert_device(&mut repo, 1, "dev", dir.clone(), vec![fan, temp]);
            cc_fs::create_dir_all(dir.join("pwm1_auto_point1_pwm"))
                .await
                .unwrap();
            let uid = single_device_uid(&repo);
            let temp_source = TempSource {
                device_uid: uid.clone(),
                temp_name: "temp1".to_string(),
            };

            let applied = repo
                .apply_setting_speed_profile(&uid, "fan1", &temp_source, &[(30.0, 40), (60.0, 80)])
                .await;

            assert!(applied.is_err());
            assert!(repo.devices[&uid].1.taken_channels.is_taken("fan1"));
        });
    }

    /// A calibration ends on its own time and restores the curve, which may be after the reset.
    #[test]
    #[serial]
    fn no_hardware_curve_is_written_once_shutdown_starts() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("dev");
            seed_pwm_dir(&dir, b"2").await;
            let mut repo = empty_repo();
            let mut fan = fan_channel(1, "fan1", &dir, Some(2));
            fan.auto_curve = AutoCurveInfo::PWM { point_length: 2 };
            let temp = HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Temp,
                number: 1,
                name: "temp1".to_string(),
                ..Default::default()
            };
            insert_device(&mut repo, 1, "dev", dir.clone(), vec![fan, temp]);
            let uid = single_device_uid(&repo);
            let temp_source = TempSource {
                device_uid: uid.clone(),
                temp_name: "temp1".to_string(),
            };
            repo.abort_pending().await;

            let applied = repo
                .apply_setting_speed_profile(&uid, "fan1", &temp_source, &[(30.0, 40), (60.0, 80)])
                .await;

            assert!(applied.is_ok(), "{applied:?}");
            assert!(dir.join("pwm1_auto_point1_pwm").exists().not());
            let (_, driver) = &repo.devices[&uid];
            assert!(driver.taken_channels.is_taken("fan1").not());
        });
    }
}

#[cfg(test)]
mod fan_control_toggle_tests {
    use super::*;
    use crate::repositories::hwmon::apple::macsmc_hwmon;
    use crate::repositories::hwmon::device_io::WriteRecorder;
    use serial_test::serial;
    use std::io;

    /// One device whose module takes the saved option on a reload, as `modprobe` does.
    struct Fixture {
        _tmp: tempfile::TempDir,
        repo: HwmonRepo,
        recorder: WriteRecorder,
        conf: PathBuf,
        param: PathBuf,
        reload_count: Rc<Cell<usize>>,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Reload {
        TakesSavedOption,
        ChangesNothing,
        Fails,
    }

    fn write_files(dir: &Path, files: &[(&str, &str)]) {
        for (file, value) in files {
            let path = dir.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, value).unwrap();
        }
    }

    fn fake_option(
        tmp: &Path,
        param: PathBuf,
        reload: Reload,
        reload_count: Rc<Cell<usize>>,
    ) -> FanControlOption {
        let conf_dir = tmp.join("modprobe.d");
        let module_param = param.clone();
        let module_conf_dir = conf_dir.clone();
        FanControlOption {
            conf_dir,
            thinkpad_param: param,
            reload_module: Box::new(move |module| {
                reload_count.set(reload_count.get() + 1);
                let result = match reload {
                    Reload::ChangesNothing => Ok(()),
                    Reload::Fails => Err(anyhow!("Unable to reload the {module} module: in use")),
                    Reload::TakesSavedOption => {
                        let conf_path = module_conf_dir.join(format!("{module}.conf"));
                        let conf = std::fs::read_to_string(conf_path).unwrap();
                        let is_on = conf.trim_end().ends_with("fan_control=1");
                        std::fs::write(&module_param, if is_on { "Y\n" } else { "N\n" }).unwrap();
                        Ok(())
                    }
                };
                Box::pin(async move { result })
            }),
        }
    }

    fn insert_device(repo: &mut HwmonRepo, param_value: &str, driver: HwmonDriverInfo) {
        let mut info = DeviceInfo::default();
        let is_on = param_value == "Y\n";
        FanControlToggleDriver::of(&driver.hwmon_name)
            .unwrap()
            .set_info(&mut info, Some(is_on));
        let device = Device::new(
            driver.name.clone(),
            DeviceType::Hwmon,
            1,
            None,
            info,
            Some("test-uid-fan-control".to_string()),
            1.0,
        );
        repo.device_permits.insert(1, Rc::new(Semaphore::new(1)));
        repo.devices.insert(
            device.uid.clone(),
            (Rc::new(RefCell::new(device)), Rc::new(driver)),
        );
    }

    /// The fan is held in manual, by the daemon or by another tool.
    fn thinkpad(param_value: &str, reload: Reload) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("hwmon4");
        write_files(&dir, &[("pwm1_enable", "1"), ("pwm1", "128")]);
        let param = tmp.path().join("fan_control");
        std::fs::write(&param, param_value).unwrap();
        let (io, recorder) = DeviceIo::recording_for_test();
        let driver = HwmonDriverInfo {
            name: "thinkpad".to_string(),
            hwmon_name: "thinkpad".to_string(),
            path: dir,
            channels: vec![HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                number: 1,
                name: "fan1".to_string(),
                pwm_enable_default: Some(2),
                caps: HwmonChannelCapabilities::FAN_WRITABLE | HwmonChannelCapabilities::PWM,
                ..Default::default()
            }],
            io,
            ..Default::default()
        };
        let reload_count = Rc::new(Cell::new(0));
        let mut repo = empty_repo();
        repo.fan_control_option =
            fake_option(tmp.path(), param.clone(), reload, Rc::clone(&reload_count));
        insert_device(&mut repo, param_value, driver);
        Fixture {
            repo,
            recorder,
            conf: tmp.path().join("modprobe.d/thinkpad_acpi.conf"),
            param,
            reload_count,
            _tmp: tmp,
        }
    }

    fn empty_repo() -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        )
    }

    impl Fixture {
        /// `accept` answers each write. Each must land while fan control is on and no other
        /// task can write.
        async fn switch(
            &mut self,
            enable: bool,
            accept: impl FnMut(&Path, &str) -> Result<()>,
        ) -> Result<()> {
            self.try_switch(enable, accept).await?.result
        }

        async fn try_switch(
            &mut self,
            enable: bool,
            mut accept: impl FnMut(&Path, &str) -> Result<()>,
        ) -> Result<FanControlToggleChange> {
            let permit = Rc::clone(&self.repo.device_permits[&1]);
            let param = self.param.clone();
            let device_uid = self.device_uid();
            let change = self.repo.set_fan_control_toggle(&device_uid, enable);
            self.recorder
                .serve_driver(change, |path, value| {
                    assert_eq!(permit.available_permits(), 0);
                    if path != param {
                        assert_eq!(std::fs::read_to_string(&param).unwrap().trim(), "Y");
                    }
                    accept(path, value)
                })
                .await
        }

        /// Not spawned, so a test runs each write itself.
        fn writer_task(&mut self) -> WriterTask {
            let (_, driver) = self.repo.devices.values().next().unwrap();
            let driver = Rc::clone(driver);
            let mailbox = Rc::new(WriterMailbox::new(driver.channels.len()));
            self.repo.writers.insert(1, Rc::clone(&mailbox));
            WriterTask {
                type_index: 1,
                mailbox,
                semaphore: Rc::clone(&self.repo.device_permits[&1]),
                config: Rc::clone(&self.repo.config),
                preloaded_statuses: Rc::clone(&self.repo.preloaded_statuses),
                duty_cache: None,
                shutdown: self.repo.shutdown_token.clone(),
                write_permit_timeout: Duration::from_secs(5),
                fan_control_param: self.repo.fan_control_param(&driver),
                driver,
                delay_millis: 0,
            }
        }

        fn writes(&self) -> Vec<(&str, &str)> {
            self.recorder
                .writes()
                .iter()
                .map(|(path, value)| (path.file_name().unwrap().to_str().unwrap(), value.as_str()))
                .collect()
        }

        fn param(&self) -> String {
            let value = std::fs::read_to_string(&self.param).unwrap();
            value.trim().to_owned()
        }

        fn conf(&self) -> String {
            std::fs::read_to_string(&self.conf).unwrap()
        }

        fn taken_channels(&self) -> &TakenChannels {
            let (_, driver) = self.repo.devices.values().next().unwrap();
            &driver.taken_channels
        }

        fn device_uid(&self) -> UID {
            self.repo.devices.keys().next().unwrap().clone()
        }

        fn is_on(&self) -> Option<bool> {
            let (device_lock, _) = self.repo.devices.values().next().unwrap();
            let device = device_lock.borrow();
            let toggle = device.info.fan_control_toggle.as_ref();
            toggle.map(|toggle| toggle.is_on)
        }
    }

    fn refuse(_: &Path, _: &str) -> Result<()> {
        Err(io::Error::from(io::ErrorKind::PermissionDenied).into())
    }

    const SAVED_ON: &str = "options thinkpad_acpi fan_control=1\n";
    const SAVED_OFF: &str = "options thinkpad_acpi fan_control=0\n";

    #[test]
    #[serial]
    fn a_held_thinkpad_fan_goes_back_before_fan_control_goes_off() {
        cc_fs::test_runtime(async {
            for is_taken in [true, false] {
                let mut thinkpad = thinkpad("Y\n", Reload::TakesSavedOption);
                if is_taken {
                    thinkpad.taken_channels().mark("fan1");
                }
                let reload_count = Rc::clone(&thinkpad.reload_count);

                let result = thinkpad
                    .switch(false, |_, _| {
                        assert_eq!(reload_count.get(), 0);
                        Ok(())
                    })
                    .await;

                assert!(result.is_ok(), "{result:?}");
                assert_eq!(thinkpad.writes(), [("pwm1_enable", "2")]);
                assert_eq!(thinkpad.conf(), SAVED_OFF);
                assert_eq!(thinkpad.param(), "N");
                assert_eq!(thinkpad.reload_count.get(), 1);
                assert_eq!(thinkpad.is_on(), Some(false));
                assert!(thinkpad.taken_channels().is_taken("fan1").not());
                assert_eq!(thinkpad.repo.device_permits[&1].available_permits(), 1);
            }
        });
    }

    /// A Profile runs on through the switch, so a write may be waiting for the device.
    #[test]
    #[serial]
    fn only_a_write_queued_before_the_switch_off_is_void() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::TakesSavedOption);
            let task = thinkpad.writer_task();
            let take_queued = || task.mailbox.pending.borrow_mut()[0].take().unwrap();

            let before = enqueue_pending_write(&task.mailbox, 0, 50);
            let queued_before = take_queued();
            thinkpad.switch(false, |_, _| Ok(())).await.unwrap();
            let writing = run_one_pending_write(&task, 0, queued_before);
            thinkpad.recorder.serve_driver(writing, refuse).await;

            assert!(before.await.unwrap().unwrap_err().is::<VoidedWrite>());
            assert_eq!(thinkpad.writes(), [("pwm1_enable", "2")], "the hand-back");
            assert!(thinkpad.taken_channels().is_taken("fan1").not());

            let after = enqueue_pending_write(&task.mailbox, 0, 50);
            let writing = run_one_pending_write(&task, 0, take_queued());
            thinkpad.recorder.serve_driver(writing, refuse).await;

            assert!(after.await.unwrap().is_err());

            thinkpad.switch(true, |_, _| Ok(())).await.unwrap();
            let back_on = enqueue_pending_write(&task.mailbox, 0, 50);
            let writing = run_one_pending_write(&task, 0, take_queued());
            let accept = |_: &Path, _: &str| Ok(());
            thinkpad.recorder.serve_driver(writing, accept).await;

            assert!(back_on.await.unwrap().is_ok());
            assert_eq!(thinkpad.writes().last(), Some(&("pwm1", "128")));
        });
    }

    #[test]
    #[serial]
    fn a_caller_can_tell_a_void_write_from_a_failed_one() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::Fails);
            let task = thinkpad.writer_task();
            let device_uid = thinkpad.device_uid();
            let repo = &thinkpad.repo;
            let switch_off_and_write = async {
                let permit = task.semaphore.acquire().await.unwrap();
                repo.void_every_queued_write(1);
                drop(permit);
                let pending = task.mailbox.pending.borrow_mut()[0].take().unwrap();
                run_one_pending_write(&task, 0, pending).await;
            };

            let fixed_speed = repo.apply_setting_speed_fixed(&device_uid, "fan1", 50);
            let (applied, ()) = futures_util::join!(fixed_speed, switch_off_and_write);

            let err = CCError::external(applied.unwrap_err());
            assert!(err.is::<VoidedWrite>());
            assert!(matches!(
                CCError::from(err),
                CCError::Conflict { msg } if msg == VoidedWrite.to_string()
            ));
            assert!(thinkpad.writes().is_empty());
        });
    }

    /// `Ok` would have a Mode save the speed of a fan that is Unmanaged.
    #[test]
    #[serial]
    fn a_void_write_is_never_answered_as_applied() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::TakesSavedOption);
            let task = thinkpad.writer_task();
            set_last_read_duty(&task, 50.0);
            let take_queued = || task.mailbox.pending.borrow_mut()[0].take().unwrap();
            let matching_duty = enqueue_pending_write(&task.mailbox, 0, 50);
            let queued_matching = take_queued();
            let refreshed = enqueue_pending_write(&task.mailbox, 0, 60);
            let queued_refreshed = take_queued();
            let superseded = enqueue_pending_write(&task.mailbox, 0, 70);

            thinkpad.switch(false, |_, _| Ok(())).await.unwrap();
            task.mailbox.fans[0].force_next_write.set(false);
            run_one_pending_write(&task, 0, queued_matching).await;
            let _latest = enqueue_pending_write(&task.mailbox, 0, 80);
            take_fresher_pending(&task, 0, queued_refreshed);

            for reply in [matching_duty, refreshed, superseded] {
                assert!(reply.await.unwrap().unwrap_err().is::<VoidedWrite>());
            }
        });
    }

    /// The hand-back is written before the switch fails, and the Profile needs the fan again.
    #[test]
    #[serial]
    fn a_write_queued_before_a_failed_switch_off_is_still_written() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::Fails);
            let task = thinkpad.writer_task();
            let reply = enqueue_pending_write(&task.mailbox, 0, 50);
            let pending = task.mailbox.pending.borrow_mut()[0].take().unwrap();

            let switched = thinkpad.switch(false, |_, _| Ok(())).await;
            let writing = run_one_pending_write(&task, 0, pending);
            let accept = |_: &Path, _: &str| Ok(());
            thinkpad.recorder.serve_driver(writing, accept).await;

            assert!(switched.is_err());
            assert!(reply.await.unwrap().is_ok());
            assert_eq!(thinkpad.writes().last(), Some(&("pwm1", "128")));
        });
    }

    /// Another tool may turn the option off as well.
    #[test]
    #[serial]
    fn a_write_refused_with_fan_control_off_takes_no_fan() {
        cc_fs::test_runtime(async {
            for (param_value, is_taken) in [("N\n", false), ("Y\n", true)] {
                let mac = mac("Y\n", false, Reload::Fails).await;
                let thinkpad = thinkpad("Y\n", Reload::Fails);
                for mut fixture in [mac, thinkpad] {
                    std::fs::write(&fixture.param, param_value).unwrap();
                    let task = fixture.writer_task();
                    let driver = Rc::clone(&task.driver);
                    let reply = enqueue_pending_write(&task.mailbox, 0, 50);
                    let pending = task.mailbox.pending.borrow_mut()[0].take().unwrap();

                    let writing = run_one_pending_write(&task, 0, pending);
                    fixture.recorder.serve_driver(writing, refuse).await;

                    assert!(reply.await.unwrap().is_err());
                    assert_eq!(fan_is_taken(&driver, &driver.channels[0]), is_taken);
                }
            }
        });
    }

    fn set_last_read_duty(task: &WriterTask, duty: f64) {
        let last_read = ChannelStatus {
            name: "fan1".to_string(),
            duty: Some(duty),
            ..Default::default()
        };
        task.preloaded_statuses
            .borrow_mut()
            .insert(1, (vec![last_read], vec![]));
    }

    /// Also for a fan the daemon has not driven yet, where the reset has nothing to hand back.
    #[test]
    #[serial]
    fn a_write_queued_before_a_reset_takes_no_fan() {
        cc_fs::test_runtime(async {
            for is_taken in [true, false] {
                let mut thinkpad = thinkpad("Y\n", Reload::Fails);
                if is_taken {
                    thinkpad.taken_channels().mark("fan1");
                }
                let task = thinkpad.writer_task();
                let device_uid = thinkpad.device_uid();
                let reply = enqueue_pending_write(&task.mailbox, 0, 80);
                let queued = task.mailbox.pending.borrow_mut()[0].take().unwrap();

                let reset = thinkpad.repo.apply_setting_reset(&device_uid, "fan1");
                let result = thinkpad.recorder.serve_driver(reset, |_, _| Ok(())).await;
                let writing = run_one_pending_write(&task, 0, queued);
                thinkpad.recorder.serve_driver(writing, |_, _| Ok(())).await;

                assert!(result.is_ok(), "{result:?}");
                assert!(reply.await.unwrap().unwrap_err().is::<VoidedWrite>());
                let handed_back: &[(&str, &str)] = if is_taken {
                    &[("pwm1_enable", "2")]
                } else {
                    &[]
                };
                assert_eq!(thinkpad.writes(), handed_back);
                assert!(thinkpad.taken_channels().is_taken("fan1").not());
            }
        });
    }

    /// Written late, the Profile's duty would stay: the fixed speed matches the duty last read, so
    /// it would be skipped as already set.
    #[test]
    #[serial]
    fn a_write_queued_before_a_new_fixed_speed_does_not_replace_it() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::Fails);
            let task = thinkpad.writer_task();
            set_last_read_duty(&task, 50.0);
            let device_uid = thinkpad.device_uid();
            let take_queued = || task.mailbox.pending.borrow_mut()[0].take().unwrap();
            let profile_reply = enqueue_pending_write(&task.mailbox, 0, 80);
            let profile_write = take_queued();

            let manual = thinkpad
                .repo
                .apply_setting_manual_control(&device_uid, "fan1");
            let accept = |_: &Path, _: &str| Ok(());
            thinkpad
                .recorder
                .serve_driver(manual, accept)
                .await
                .unwrap();
            let writing = run_one_pending_write(&task, 0, profile_write);
            thinkpad.recorder.serve_driver(writing, accept).await;
            let fixed_reply = enqueue_pending_write(&task.mailbox, 0, 50);
            let writing = run_one_pending_write(&task, 0, take_queued());
            thinkpad.recorder.serve_driver(writing, accept).await;

            assert!(profile_reply.await.unwrap().is_err());
            assert!(fixed_reply.await.unwrap().is_ok());
            assert_eq!(thinkpad.writes(), [("pwm1_enable", "1"), ("pwm1", "128")]);
        });
    }

    /// The duty last read matches the forced one, so nothing else would have it written.
    #[test]
    #[serial]
    fn a_forced_write_that_did_not_happen_stays_due() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum FirstWrite {
            TimesOut,
            IsRefused,
        }
        cc_fs::test_runtime(async {
            for first_write in [FirstWrite::TimesOut, FirstWrite::IsRefused] {
                let mut thinkpad = thinkpad("Y\n", Reload::Fails);
                let mut task = thinkpad.writer_task();
                task.write_permit_timeout = Duration::from_millis(10);
                set_last_read_duty(&task, 50.0);
                let take_queued = || task.mailbox.pending.borrow_mut()[0].take().unwrap();
                task.mailbox.fans[0].force_next_write.set(true);

                let first = enqueue_pending_write(&task.mailbox, 0, 50);
                let writing = run_one_pending_write(&task, 0, take_queued());
                if first_write == FirstWrite::TimesOut {
                    let _held = task.semaphore.acquire().await.unwrap();
                    writing.await;
                } else {
                    thinkpad.recorder.serve_driver(writing, refuse).await;
                }
                let is_still_due = task.mailbox.fans[0].force_next_write.get();
                let second = enqueue_pending_write(&task.mailbox, 0, 50);
                let writing = run_one_pending_write(&task, 0, take_queued());
                thinkpad.recorder.serve_driver(writing, |_, _| Ok(())).await;

                assert!(first.await.unwrap().is_err(), "{first_write:?}");
                assert!(is_still_due, "{first_write:?}");
                assert!(second.await.unwrap().is_ok(), "{first_write:?}");
                assert_eq!(thinkpad.writes().last(), Some(&("pwm1", "128")));
                assert!(task.mailbox.fans[0].force_next_write.get().not());
            }
        });
    }

    /// The write waiting for the device is swapped for the new owner's, which must not be skipped.
    #[test]
    #[serial]
    fn a_fresher_write_brings_its_own_force() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::Fails);
            let task = thinkpad.writer_task();
            set_last_read_duty(&task, 50.0);
            let _old = enqueue_pending_write(&task.mailbox, 0, 80);
            let old = task.mailbox.pending.borrow_mut()[0].take().unwrap();
            let held = task.semaphore.acquire().await.unwrap();
            let change_owner = async {
                rt::sleep(Duration::from_millis(5)).await;
                task.mailbox.void_queued_writes(0);
                task.mailbox.fans[0].force_next_write.set(true);
                let reply = enqueue_pending_write(&task.mailbox, 0, 50);
                drop(held);
                reply.await.unwrap()
            };

            let writing = run_one_pending_write(&task, 0, old);
            let both = async { futures_util::join!(writing, change_owner) };
            let ((), applied) = thinkpad.recorder.serve_driver(both, |_, _| Ok(())).await;

            assert!(applied.is_ok(), "{applied:?}");
            assert_eq!(thinkpad.writes().last(), Some(&("pwm1", "128")));
        });
    }

    #[test]
    fn a_change_to_one_fan_voids_no_write_of_another() {
        let mailbox = WriterMailbox::new(2);
        let _replies = [
            enqueue_pending_write(&mailbox, 0, 50),
            enqueue_pending_write(&mailbox, 1, 50),
        ];

        mailbox.void_queued_writes(0);

        let pending = mailbox.pending.borrow();
        let is_void = |index: usize| {
            let write = pending[index].as_ref().unwrap();
            mailbox.check_not_void(index, write).is_err()
        };
        assert!(is_void(0));
        assert!(is_void(1).not());
    }

    /// The duty last read may match the Profile's, which would skip the write that takes the fan
    /// again.
    #[test]
    #[serial]
    fn a_handed_back_fan_gets_its_next_write() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::Fails);
            let mailbox = Rc::new(WriterMailbox::new(1));
            thinkpad.repo.writers.insert(1, Rc::clone(&mailbox));

            let change = thinkpad.try_switch(false, |_, _| Ok(())).await.unwrap();

            assert!(change.toggle.is_on);
            assert!(mailbox.fans[0].force_next_write.get());
        });
    }

    /// Another tool turned the option off, so turning it on again loads the driver anew.
    #[test]
    #[serial]
    fn a_reload_does_not_skip_the_next_unchanged_duty() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("N\n", Reload::TakesSavedOption);
            let task = thinkpad.writer_task();
            set_last_read_duty(&task, 50.0);
            assert!(current_duty_matches_target(&task, "fan1", 50));

            thinkpad.switch(true, |_, _| Ok(())).await.unwrap();
            assert_eq!(thinkpad.reload_count.get(), 1);
            std::fs::write(task.driver.path.join("pwm1_enable"), "2").unwrap();
            let reply = enqueue_pending_write(&task.mailbox, 0, 50);
            let pending = task.mailbox.pending.borrow_mut()[0].take().unwrap();
            let writing = run_one_pending_write(&task, 0, pending);
            thinkpad.recorder.serve_driver(writing, |_, _| Ok(())).await;

            assert!(reply.await.unwrap().is_ok());
            assert_eq!(thinkpad.writes(), [("pwm1_enable", "1"), ("pwm1", "128")]);
        });
    }

    #[test]
    #[serial]
    fn a_failed_hand_back_leaves_fan_control_on() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::TakesSavedOption);

            let result = thinkpad
                .switch(false, |_, _| Err(io::Error::other("EC timeout").into()))
                .await;

            let err = result.unwrap_err();
            assert!(err.downcast_ref::<io::Error>().is_some());
            assert!(CCError::from(err).to_string().contains("EC timeout"));
            assert_eq!(thinkpad.conf(), SAVED_ON);
            assert_eq!(thinkpad.param(), "Y");
            assert_eq!(thinkpad.reload_count.get(), 0);
            assert_eq!(thinkpad.is_on(), Some(true));
        });
    }

    #[test]
    #[serial]
    fn an_option_that_cannot_be_read_still_hands_the_fan_back() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::Fails);
            std::fs::remove_file(&thinkpad.param).unwrap();
            let device_uid = thinkpad.device_uid();
            let change = thinkpad.repo.set_fan_control_toggle(&device_uid, false);

            let result = thinkpad.recorder.serve_driver(change, |_, _| Ok(())).await;

            assert!(result.unwrap().result.is_err(), "the reload failed");
            assert_eq!(thinkpad.writes(), [("pwm1_enable", "2")]);
        });
    }

    #[test]
    #[serial]
    fn turning_fan_control_on_writes_no_fan() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("N\n", Reload::TakesSavedOption);

            let result = thinkpad.switch(true, |_, _| Ok(())).await;

            assert!(result.is_ok(), "{result:?}");
            assert!(thinkpad.writes().is_empty());
            assert_eq!(thinkpad.conf(), SAVED_ON);
            assert_eq!(thinkpad.reload_count.get(), 1);
            assert_eq!(thinkpad.is_on(), Some(true));
        });
    }

    #[test]
    #[serial]
    fn a_setting_that_already_holds_is_saved_and_reloads_nothing() {
        cc_fs::test_runtime(async {
            for (param_value, enable, saved) in [("Y\n", true, SAVED_ON), ("N\n", false, SAVED_OFF)]
            {
                let mut thinkpad = thinkpad(param_value, Reload::Fails);

                let result = thinkpad.switch(enable, |_, _| Ok(())).await;

                assert!(result.is_ok(), "{result:?}");
                assert!(thinkpad.writes().is_empty());
                assert_eq!(thinkpad.conf(), saved);
                assert_eq!(thinkpad.reload_count.get(), 0);
                assert_eq!(thinkpad.is_on(), Some(enable));
            }
        });
    }

    /// A reload that changes nothing stands for another `modprobe.d` file or the kernel command
    /// line setting the option too. A failed switch-off is saved as on again, as the option is.
    #[test]
    #[serial]
    fn a_change_that_does_not_take_effect_is_an_error() {
        cc_fs::test_runtime(async {
            for reload in [Reload::Fails, Reload::ChangesNothing] {
                for (param_value, enable) in [("N\n", true), ("Y\n", false)] {
                    let mut thinkpad = thinkpad(param_value, reload);

                    let change = thinkpad.try_switch(enable, |_, _| Ok(())).await.unwrap();

                    let message = change.result.unwrap_err().to_string();
                    let is_pending = enable && reload == Reload::Fails;
                    assert_eq!(message.contains("a reboot applies it"), is_pending);
                    assert_eq!(thinkpad.conf(), SAVED_ON);
                    assert_eq!(thinkpad.reload_count.get(), 1);
                    let live = param_value == "Y\n";
                    assert_eq!(change.toggle.is_on, live);
                    assert_eq!(thinkpad.is_on(), Some(live));
                }
            }
        });
    }

    #[test]
    #[serial]
    fn an_option_that_cannot_be_saved_changes_nothing() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::TakesSavedOption);
            std::fs::write(thinkpad.conf.parent().unwrap(), "not a directory").unwrap();

            let result = thinkpad.switch(false, |_, _| Ok(())).await;

            assert!(result.is_err());
            assert!(thinkpad.writes().is_empty());
            assert_eq!(thinkpad.param(), "Y");
            assert_eq!(thinkpad.reload_count.get(), 0);
        });
    }

    /// The shutdown reset may already have handed the fans back.
    #[test]
    #[serial]
    fn fan_control_stays_as_it_is_once_shutdown_starts() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::TakesSavedOption);
            thinkpad.repo.abort_pending().await;

            let result = thinkpad.switch(false, |_, _| Ok(())).await;

            assert!(result.is_err());
            assert!(thinkpad.writes().is_empty());
            assert!(thinkpad.conf.exists().not());
        });
    }

    /// Saved speeds are applied again after a refused change, which may come after the reset.
    #[test]
    #[serial]
    fn no_fan_is_taken_once_shutdown_starts() {
        cc_fs::test_runtime(async {
            let mut thinkpad = thinkpad("Y\n", Reload::TakesSavedOption);
            let device_uid = thinkpad.device_uid();
            thinkpad.repo.abort_pending().await;
            let taking = thinkpad
                .repo
                .apply_setting_manual_control(&device_uid, "fan1");

            let result = thinkpad.recorder.serve_driver(taking, |_, _| Ok(())).await;

            assert!(result.is_ok(), "{result:?}");
            assert!(thinkpad.writes().is_empty());
            assert!(thinkpad.taken_channels().is_taken("fan1").not());
        });
    }

    /// The fan's target is read-only when the option was off as an older driver loaded.
    async fn mac(param_value: &str, is_target_locked: bool, reload: Reload) -> Fixture {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("hwmon2");
        let param = macsmc_hwmon::fan_control_param(&dir);
        write_files(
            &dir,
            &[
                ("fan1_input", "3000"),
                ("fan1_min", "1499"),
                ("fan1_max", "5348"),
                ("fan1_target", "3000"),
            ],
        );
        write_files(param.parent().unwrap(), &[("fan_control", param_value)]);
        if is_target_locked {
            let read_only = std::fs::Permissions::from_mode(0o444);
            std::fs::set_permissions(dir.join("fan1_target"), read_only).unwrap();
        }
        let files = DeviceIo::default();
        let apple_driver = apple::detect(devices::DEVICE_NAME_MAC_SMC, &dir).unwrap();
        let channels = apple_driver.init_fans(&dir, &files).await.unwrap();
        let apple_fans = apple_driver.fans(&dir, &channels, &files).await;
        let (io, recorder) = DeviceIo::recording_for_test();
        let driver = HwmonDriverInfo {
            name: devices::DEVICE_NAME_MAC_SMC.to_string(),
            hwmon_name: devices::DEVICE_NAME_MAC_SMC.to_string(),
            path: dir,
            channels,
            apple_fans: Some(apple_fans),
            io,
            ..Default::default()
        };
        let reload_count = Rc::new(Cell::new(0));
        let mut repo = empty_repo();
        repo.fan_control_option =
            fake_option(tmp.path(), param.clone(), reload, Rc::clone(&reload_count));
        insert_device(&mut repo, param_value, driver);
        Fixture {
            repo,
            recorder,
            conf: tmp.path().join("modprobe.d/macsmc_hwmon.conf"),
            param,
            reload_count,
            _tmp: tmp,
        }
    }

    async fn add_second_mac_fan(mac: &mut Fixture) {
        let (_, driver) = mac.repo.devices.values_mut().next().unwrap();
        let driver = Rc::get_mut(driver).unwrap();
        write_files(
            &driver.path,
            &[
                ("fan2_input", "3000"),
                ("fan2_min", "1499"),
                ("fan2_max", "5348"),
                ("fan2_target", "3000"),
            ],
        );
        let files = DeviceIo::default();
        let apple_driver = apple::detect(devices::DEVICE_NAME_MAC_SMC, &driver.path).unwrap();
        let mut channels = apple_driver.init_fans(&driver.path, &files).await.unwrap();
        channels.sort_by_key(|channel| channel.number);
        assert_eq!(channels.len(), 2);
        driver.apple_fans = Some(apple_driver.fans(&driver.path, &channels, &files).await);
        driver.channels = channels;
    }

    /// Answers a write as the Mac driver does with these fan limits: the option takes effect at
    /// once, and a target other than `0` outside the limits is refused.
    fn mac_answer(
        param: PathBuf,
        limits: std::ops::RangeInclusive<u32>,
    ) -> impl FnMut(&Path, &str) -> Result<()> {
        move |path, value| {
            if path == param {
                std::fs::write(path, if value == "1" { "Y\n" } else { "N\n" })?;
                return Ok(());
            }
            let rpm = value.parse()?;
            if rpm == 0 || limits.contains(&rpm) {
                return Ok(());
            }
            Err(io::Error::from(io::ErrorKind::InvalidInput).into())
        }
    }

    const MAC_SAVED_ON: &str = "options macsmc_hwmon fan_control=1\n";
    const MAC_SAVED_OFF: &str = "options macsmc_hwmon fan_control=0\n";

    #[test]
    #[serial]
    fn a_held_mac_fan_goes_back_before_fan_control_goes_off() {
        cc_fs::test_runtime(async {
            for is_taken in [true, false] {
                let mut mac = mac("Y\n", false, Reload::Fails).await;
                if is_taken {
                    let (_, driver) = mac.repo.devices.values().next().unwrap();
                    let apple_fans = driver.apple_fans.as_ref().unwrap();
                    let io = DeviceIo::default();
                    apple_fans.set_to_manual_control(1, &io).await.unwrap();
                }
                let answer = mac_answer(mac.param.clone(), 1499..=5348);

                let result = mac.switch(false, answer).await;

                assert!(result.is_ok(), "{result:?}");
                assert_eq!(
                    mac.writes(),
                    [
                        ("fan1_target", "1499"),
                        ("fan1_target", "0"),
                        ("fan_control", "0")
                    ]
                );
                assert_eq!(mac.conf(), MAC_SAVED_OFF);
                assert_eq!(mac.reload_count.get(), 0);
                assert_eq!(mac.is_on(), Some(false));
            }
        });
    }

    /// The limits moved since the daemon read them, so the driver refuses the first target with
    /// `EINVAL`.
    #[test]
    #[serial]
    fn a_refused_minimum_does_not_keep_a_free_mac_fan_from_going_back() {
        cc_fs::test_runtime(async {
            let mut mac = mac("Y\n", false, Reload::Fails).await;
            let answer = mac_answer(mac.param.clone(), 1503..=5344);

            let result = mac.switch(false, answer).await;

            assert!(result.is_ok(), "{result:?}");
            assert_eq!(
                mac.writes(),
                [
                    ("fan1_target", "1499"),
                    ("fan1_target", "1519"),
                    ("fan1_target", "0"),
                    ("fan_control", "0")
                ]
            );
        });
    }

    /// The driver ignores a `0` for a fan it does not know to be manual, and still reports
    /// success, so one accepted after a refused minimum proves nothing.
    #[test]
    #[serial]
    fn a_failed_mac_hand_back_leaves_fan_control_on() {
        cc_fs::test_runtime(async {
            for refusal in [io::ErrorKind::InvalidInput, io::ErrorKind::TimedOut] {
                let mut mac = mac("Y\n", false, Reload::Fails).await;

                let result = mac
                    .switch(false, |_, value| match value {
                        "0" => Ok(()),
                        _ => Err(io::Error::from(refusal).into()),
                    })
                    .await;

                assert!(result.is_err());
                assert!(mac.writes().iter().all(|(file, _)| *file == "fan1_target"));
                assert_eq!(mac.conf(), MAC_SAVED_ON);
                assert_eq!(mac.param(), "Y");
                assert_eq!(mac.is_on(), Some(true));
            }
        });
    }

    /// The first fan is with the firmware by then, so the caller must learn that the option is
    /// still on to apply its saved speed again.
    #[test]
    #[serial]
    fn a_second_fan_that_refuses_reports_fan_control_as_on() {
        cc_fs::test_runtime(async {
            let mut mac = mac("Y\n", false, Reload::Fails).await;
            add_second_mac_fan(&mut mac).await;

            let change = mac
                .try_switch(false, |path, _| {
                    if path.ends_with("fan2_target") {
                        return Err(io::Error::from(io::ErrorKind::TimedOut).into());
                    }
                    Ok(())
                })
                .await
                .unwrap();

            assert!(change.result.is_err());
            assert!(change.toggle.is_on);
            let writes = mac.writes();
            assert_eq!(writes[..2], [("fan1_target", "1499"), ("fan1_target", "0")]);
            assert!(writes[2..].iter().all(|(file, _)| *file == "fan2_target"));
            assert_eq!(mac.conf(), MAC_SAVED_ON);
            assert_eq!(mac.param(), "Y");
        });
    }

    #[test]
    #[serial]
    fn only_a_locked_mac_fan_reloads_the_driver_on_enable() {
        cc_fs::test_runtime(async {
            for (is_target_locked, reload_count) in [(true, 1), (false, 0)] {
                let mut mac = mac("N\n", is_target_locked, Reload::TakesSavedOption).await;
                let answer = mac_answer(mac.param.clone(), 1499..=5348);

                let result = mac.switch(true, answer).await;

                assert!(result.is_ok(), "{result:?}");
                assert_eq!(mac.writes(), [("fan_control", "1")]);
                assert_eq!(mac.conf(), MAC_SAVED_ON);
                assert_eq!(mac.reload_count.get(), reload_count);
                assert_eq!(mac.is_on(), Some(true));
            }
        });
    }

    #[test]
    #[serial]
    fn a_failed_mac_reload_is_an_error() {
        cc_fs::test_runtime(async {
            let mut mac = mac("N\n", true, Reload::Fails).await;
            let answer = mac_answer(mac.param.clone(), 1499..=5348);

            let result = mac.switch(true, answer).await;

            let message = result.unwrap_err().to_string();
            assert!(message.contains("a reboot applies it"), "{message}");
            assert_eq!(mac.reload_count.get(), 1);
            assert_eq!(mac.conf(), MAC_SAVED_ON);
            assert_eq!(mac.is_on(), Some(true));
        });
    }

    #[test]
    #[serial]
    fn a_mac_driver_without_the_option_is_left_alone() {
        cc_fs::test_runtime(async {
            let mut mac = mac("Y\n", false, Reload::TakesSavedOption).await;
            std::fs::remove_file(&mac.param).unwrap();

            let result = mac.switch(false, |_, _| Ok(())).await;

            assert!(result.is_err());
            assert!(mac.writes().is_empty());
            assert!(mac.conf.exists().not());
        });
    }

    #[test]
    #[serial]
    fn init_reports_the_mac_option_only_when_it_can_be_read() {
        cc_fs::test_runtime(async {
            for (param_value, reported) in [("Y\n", Some(true)), ("N\n", Some(false)), ("", None)] {
                let mac = mac(param_value, false, Reload::Fails).await;
                let (_, driver) = mac.repo.devices.values().next().unwrap();
                let driver = HwmonDriverInfo {
                    io: DeviceIo::default(),
                    ..HwmonDriverInfo::clone(driver)
                };
                let mut repo = empty_repo();

                repo.map_into_our_device_model(
                    vec![driver],
                    &HashMap::new(),
                    Duration::from_mins(1),
                    &IdentityReader::inline(),
                )
                .await
                .unwrap();

                let (device_lock, _) = repo.devices.values().next().unwrap();
                let info = device_lock.borrow().info.clone();
                let expected = reported.map(|is_on| crate::device::FanControlToggle {
                    module: "macsmc_hwmon".to_string(),
                    is_on,
                    needs_daemon_restart: true,
                });
                assert_eq!(info.fan_control_toggle, expected, "{param_value:?}");
                assert_eq!(info.thinkpad_fan_control, None);
            }
        });
    }

    #[test]
    #[serial]
    fn an_unknown_device_is_not_found() {
        cc_fs::test_runtime(async {
            let repo = empty_repo();

            let result = repo
                .set_fan_control_toggle(&"unknown".to_string(), true)
                .await;

            let err = result.unwrap_err();
            assert!(matches!(
                err.downcast_ref::<CCError>(),
                Some(CCError::NotFound { .. })
            ));
        });
    }
}

#[cfg(test)]
mod synthesize_initial_statuses_tests {
    use super::*;

    #[test]
    fn fan_with_pwm_and_rpm_caps_seeds_both_fields() {
        let channels = vec![HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            name: "fan1".to_string(),
            caps: HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM,
            ..Default::default()
        }];
        let (chans, temps) = synthesize_initial_statuses(&channels);
        assert_eq!(chans.len(), 1);
        assert_eq!(temps.len(), 0);
        assert_eq!(chans[0].name, "fan1");
        assert_eq!(chans[0].rpm, Some(0));
        assert_eq!(chans[0].duty, Some(0.0));
    }

    #[test]
    fn fan_with_only_rpm_caps_omits_duty_field() {
        let channels = vec![HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            name: "fan_rpm_only".to_string(),
            caps: HwmonChannelCapabilities::RPM,
            ..Default::default()
        }];
        let (chans, _) = synthesize_initial_statuses(&channels);
        assert_eq!(chans[0].rpm, Some(0));
        assert_eq!(chans[0].duty, None);
    }

    #[test]
    fn an_apple_fan_seeds_a_duty_only_when_it_is_controllable() {
        let channels = vec![
            HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                name: "fan1".to_string(),
                caps: HwmonChannelCapabilities::APPLE_SMC
                    | HwmonChannelCapabilities::FAN_WRITABLE
                    | HwmonChannelCapabilities::RPM,
                ..Default::default()
            },
            HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Fan,
                name: "fan2".to_string(),
                caps: HwmonChannelCapabilities::RPM,
                ..Default::default()
            },
        ];
        let (chans, _) = synthesize_initial_statuses(&channels);
        assert_eq!(chans[0].rpm, Some(0));
        assert_eq!(chans[0].duty, Some(0.0));
        assert_eq!(chans[1].rpm, Some(0));
        assert_eq!(chans[1].duty, None);
    }

    #[test]
    fn power_and_temp_channels_get_appropriate_stubs() {
        let channels = vec![
            HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Power,
                name: "power1".to_string(),
                ..Default::default()
            },
            HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Temp,
                name: "temp1".to_string(),
                ..Default::default()
            },
        ];
        let (chans, temps) = synthesize_initial_statuses(&channels);
        assert_eq!(chans.len(), 1);
        assert_eq!(chans[0].name, "power1");
        assert_eq!(chans[0].watts, Some(0.0));
        assert_eq!(temps.len(), 1);
        assert_eq!(temps[0].name, "temp1");
    }

    #[test]
    fn unsupported_channel_types_are_skipped() {
        let channels = vec![
            HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Load,
                name: "load1".to_string(),
                ..Default::default()
            },
            HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Freq,
                name: "freq1".to_string(),
                ..Default::default()
            },
            HwmonChannelInfo {
                hwmon_type: HwmonChannelType::PowerCap,
                name: "powercap1".to_string(),
                ..Default::default()
            },
        ];
        let (chans, temps) = synthesize_initial_statuses(&channels);
        assert!(chans.is_empty());
        assert!(temps.is_empty());
    }
}

#[cfg(all(test, feature = "gated-tests"))]
mod init_timeout_tests {
    use super::*;
    use crate::cc_fs;
    use serial_test::serial;

    fn temp_channel(number: u8, name: &str, temp_path: PathBuf) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Temp,
            number,
            name: name.to_string(),
            temp_path: Some(temp_path),
            ..Default::default()
        }
    }

    async fn driver_for_test(
        name: &str,
        base: &Path,
        channels: Vec<HwmonChannelInfo>,
    ) -> HwmonDriverInfo {
        HwmonDriverInfo {
            name: name.to_string(),
            path: base.to_path_buf(),
            channels,
            drivetemp: DrivetempState::default(),
            apple_fans: None,
            ..Default::default()
        }
        .with_read_registry()
        .await
    }

    fn empty_repo() -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        )
    }

    async fn seed_apple_driver(
        name: &str,
        dir: &Path,
        files: impl Iterator<Item = (&str, &str)>,
    ) -> HwmonDriverInfo {
        cc_fs::create_dir_all(dir).await.unwrap();
        for (file, value) in files {
            cc_fs::write(dir.join(file), value.as_bytes().to_vec())
                .await
                .unwrap();
        }
        let io = DeviceIo::default();
        let apple_driver = apple::detect(name, dir).unwrap();
        let channels = apple_driver.init_fans(dir, &io).await.unwrap();
        let apple_fans = apple_driver.fans(dir, &channels, &io).await;
        HwmonDriverInfo {
            name: name.to_string(),
            path: dir.to_path_buf(),
            channels,
            u_id: format!("test-uid-{}", dir.display()),
            apple_fans: Some(apple_fans),
            ..Default::default()
        }
        .with_read_registry()
        .await
    }

    /// The generic reader only knows `pwmN`, so through it an Apple fan's duty appeared one poll
    /// late and the failsafe never had one.
    #[test]
    #[serial]
    fn map_into_model_gives_apple_fans_a_duty_from_the_first_status() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let intel_limits = [
                ("fan1_input", "3100"),
                ("fan1_min", "2000"),
                ("fan1_max", "6200"),
            ];
            let silicon_limits = [
                ("fan1_input", "3424"),
                ("fan1_min", "1499"),
                ("fan1_max", "5348"),
            ];
            let devices = [
                (
                    "applesmc",
                    "before_7_3",
                    [("fan1_output", "0"), ("fan1_manual", "0")],
                    intel_limits,
                ),
                (
                    "applesmc",
                    "from_7_3",
                    [("fan1_target", "0"), ("pwm1_enable", "2")],
                    intel_limits,
                ),
                (
                    "macsmc_hwmon",
                    "silicon",
                    [("fan1_target", "0"), ("fan1_label", "Fan")],
                    silicon_limits,
                ),
            ];
            let mut drivers = Vec::with_capacity(devices.len());
            for (name, dir_name, control_files, limit_files) in devices {
                let files = control_files.into_iter().chain(limit_files);
                drivers.push(seed_apple_driver(name, &base.join(dir_name), files).await);
            }

            let mut repo = empty_repo();
            let result = repo
                .map_into_our_device_model(
                    drivers,
                    &HashMap::new(),
                    Duration::from_secs(5),
                    &IdentityReader::inline(),
                )
                .await;

            assert!(result.is_ok());
            assert_eq!(repo.devices.len(), 3);
            let preloaded = repo.preloaded_statuses.borrow();
            let first_duty = |type_index: TypeIndex| preloaded[&type_index].0[0].duty;
            assert_eq!(first_duty(1), Some(50.0), "applesmc: 3100 of 6200 rpm");
            assert_eq!(
                first_duty(2),
                Some(50.0),
                "applesmc from 7.3: 3100 of 6200 rpm"
            );
            assert_eq!(
                first_duty(3),
                Some(50.0),
                "macsmc_hwmon: halfway from min to max"
            );
            let failsafes = repo.failsafe_statuses.borrow();
            for type_index in [1, 2, 3] {
                let failsafe = failsafes[&type_index].channel_failsafes.get("fan1");
                assert_eq!(failsafe.and_then(|status| status.duty), Some(0.0));
            }
        });
    }

    #[test]
    #[serial]
    fn map_into_model_registers_device_on_happy_path() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            cc_fs::write(base.join("temp1_input"), b"40000".to_vec())
                .await
                .unwrap();
            let driver = driver_for_test(
                "test_ok",
                &base,
                vec![temp_channel(1, "temp1", base.join("temp1_input"))],
            )
            .await;

            let mut repo = empty_repo();
            let result = repo
                .map_into_our_device_model(
                    vec![driver],
                    &HashMap::new(),
                    Duration::from_secs(5),
                    &IdentityReader::inline(),
                )
                .await;

            assert!(
                result.is_ok(),
                "map should succeed on happy path: {result:?}"
            );
            assert_eq!(repo.devices.len(), 1, "one device should be registered");
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn map_into_model_skips_device_on_hanging_temp_read() {
        // A FIFO at the temp path blocks open(2) until a writer connects, so the device's IO thread
        // parks. Threaded, because an inline read would hold the runtime the timer lives on.
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let fifo_path = base.join("temp1_input");
            let path_c = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
            // SAFETY: path is a valid CString; mode is a standard
            // POSIX mode; mkfifo is safe when called with these args.
            let rc = unsafe { nix::libc::mkfifo(path_c.as_ptr(), 0o600) };
            assert_eq!(
                rc,
                0,
                "mkfifo failed: errno={}",
                std::io::Error::last_os_error()
            );

            let driver = HwmonDriverInfo {
                name: "test_slow".to_string(),
                path: base.clone(),
                channels: vec![temp_channel(1, "temp1", fifo_path.clone())],
                io: DeviceIo::threaded("test_slow", Duration::from_secs(5)).unwrap(),
                ..Default::default()
            }
            .with_read_registry()
            .await;

            let mut repo = empty_repo();
            let start = Instant::now();
            let result = repo
                .map_into_our_device_model(
                    vec![driver],
                    &HashMap::new(),
                    Duration::from_millis(200),
                    &IdentityReader::inline(),
                )
                .await;
            let elapsed = start.elapsed();

            assert!(result.is_ok(), "map must return Ok even on timeout");
            assert!(
                elapsed < Duration::from_millis(1500),
                "init timeout did not fire within budget: elapsed={elapsed:?}"
            );
            assert!(
                repo.devices.is_empty(),
                "device with hanging read should be skipped"
            );

            // Pair the FIFO so the parked worker can complete.
            // A blocking write-open would itself hang if the worker
            // never reached open(2). O_NONBLOCK write-open pairs
            // (succeeds) only once a reader is parked and fails with
            // ENXIO otherwise; retry until the deadline. Dropping the
            // paired fd sends EOF and the parked read completes.
            let fifo_for_writer = fifo_path.clone();
            let _ = crate::rt::spawn_blocking(move || {
                use std::os::unix::fs::OpenOptionsExt;
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    match std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(nix::libc::O_NONBLOCK)
                        .open(&fifo_for_writer)
                    {
                        Ok(_paired) => break,
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
            })
            .await;
        });
    }

    fn fan_channel_no_files(name: &str, base: &Path) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: 1,
            name: name.to_string(),
            pwm_enable_default: Some(2),
            caps: HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM,
            // Both paths intentionally point at non-existent files
            // so extract_fan_statuses fails and omits the channel
            // from its result Vec.
            pwm_path: Some(base.join("pwm1")),
            rpm_path: Some(base.join("fan1_input")),
            ..Default::default()
        }
    }

    #[test]
    #[serial]
    fn map_into_model_seeds_failsafe_for_channels_that_failed_to_read() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let driver = driver_for_test(
                "test_no_files",
                &base,
                vec![fan_channel_no_files("fan1", &base)],
            )
            .await;

            let mut repo = empty_repo();
            let result = repo
                .map_into_our_device_model(
                    vec![driver],
                    &HashMap::new(),
                    Duration::from_secs(2),
                    &IdentityReader::inline(),
                )
                .await;
            assert!(result.is_ok(), "map should succeed even if reads failed");
            assert_eq!(repo.devices.len(), 1, "device should be registered");

            {
                let fsd_map = repo.failsafe_statuses.borrow();
                let fsd = fsd_map
                    .get(&1)
                    .expect("failsafe data exists for the device");
                assert!(
                    fsd.channel_state.contains_key("fan1"),
                    "fan1 should be tracked in per-channel state despite init read failure"
                );
                assert!(
                    fsd.channel_failsafes.contains_key("fan1"),
                    "fan1 should have a failsafe value even if it never read successfully"
                );
            }
        });
    }
}

#[cfg(test)]
mod sensors_conf_tests {
    use super::*;
    use crate::repositories::hwmon::chip_name::Bus;
    use crate::sensors_conf::SensorsConf;

    fn overrides_with(conf: SensorsConf) -> OverridesController {
        OverridesController::empty().with_sensors_conf(Rc::new(conf))
    }

    fn nct6687() -> ChipName {
        ChipName {
            prefix: "nct6687".to_owned(),
            bus: Bus::Isa { addr: 0x0a20 },
        }
    }

    fn temp_channel(name: &str, label: Option<&str>) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Temp,
            number: 1,
            name: name.to_owned(),
            label: label.map(ToOwned::to_owned),
            ..Default::default()
        }
    }

    /// Title-casing it, as driver labels are, would turn "CPU Coolant" into "Cpu Coolant".
    #[test]
    fn a_configured_label_is_used_verbatim() {
        let overrides = overrides_with(SensorsConf::from_config_text(
            "chip \"nct6687-*\"\n label temp1 \"CPU Coolant\"\n",
        ));
        let channel = temp_channel("temp1", Some("SYSTIN"));

        assert_eq!(
            resolve_temp_label(&overrides, Some(&nct6687()), &channel),
            "CPU Coolant"
        );
    }

    #[test]
    fn without_a_matching_statement_the_driver_label_stands() {
        let channel = temp_channel("temp1", Some("SYSTIN"));
        let empty = overrides_with(SensorsConf::default());
        assert_eq!(
            resolve_temp_label(&empty, Some(&nct6687()), &channel),
            "Systin"
        );
        // An unidentified chip cannot match anything.
        assert_eq!(resolve_temp_label(&empty, None, &channel), "Systin");

        let other_chip = overrides_with(SensorsConf::from_config_text(
            "chip \"it8686-*\"\n label temp1 \"Elsewhere\"\n",
        ));
        assert_eq!(
            resolve_temp_label(&other_chip, Some(&nct6687()), &channel),
            "Systin"
        );

        let other_feature = overrides_with(SensorsConf::from_config_text(
            "chip \"nct6687-*\"\n label temp2 \"Elsewhere\"\n",
        ));
        assert_eq!(
            resolve_temp_label(&other_feature, Some(&nct6687()), &channel),
            "Systin"
        );
    }

    #[test]
    fn an_unlabelled_temp_still_falls_back_to_its_name() {
        let channel = temp_channel("temp1", None);
        assert_eq!(
            resolve_temp_label(
                &overrides_with(SensorsConf::default()),
                Some(&nct6687()),
                &channel
            ),
            "Temp1"
        );
    }

    /// An absent label must stay absent so the UI keeps its own fallback.
    #[test]
    fn channel_labels_follow_the_same_rule() {
        let overrides = overrides_with(SensorsConf::from_config_text(
            "chip \"nct6687-*\"\n label fan2 \"Pump\"\n",
        ));
        let fan = HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: 2,
            name: "fan2".to_owned(),
            label: None,
            ..Default::default()
        };

        assert_eq!(
            resolve_channel_label(&overrides, Some(&nct6687()), &fan),
            Some("Pump".to_owned())
        );
        assert_eq!(
            resolve_channel_label(
                &overrides_with(SensorsConf::default()),
                Some(&nct6687()),
                &fan
            ),
            None
        );
    }

    /// We key a channel on its fan feature, so `label pwm2` names something that does not exist for
    /// us, and acting on it would relabel a channel the user was not talking about.
    #[test]
    fn a_pwm_label_does_not_name_our_fan_channel() {
        let overrides = overrides_with(SensorsConf::from_config_text(
            "chip \"nct6687-*\"\n label pwm2 \"Pwm Two\"\n",
        ));
        let fan = HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: 2,
            name: "fan2".to_owned(),
            label: Some("Chassis".to_owned()),
            ..Default::default()
        };

        assert_eq!(
            resolve_channel_label(&overrides, Some(&nct6687()), &fan),
            Some("Chassis".to_owned())
        );
    }

    fn fan_channel(name: &str) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Fan,
            number: 1,
            name: name.to_owned(),
            ..Default::default()
        }
    }

    /// A power channel is named after the sysfs file it reads, not its feature.
    fn power_channel(number: u8, file_name: &str) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Power,
            number,
            name: file_name.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn an_ignored_power_channel_is_dropped_by_its_feature_name() {
        let overrides = overrides_with(SensorsConf::from_config_text(
            "chip \"nct6687-*\"\n ignore power1\n",
        ));
        let mut channels = vec![
            power_channel(1, "power1_average"),
            power_channel(2, "power2_input"),
            fan_channel("fan1"),
        ];

        let dropped = drop_ignored_channels(&overrides, Some(&nct6687()), &mut channels);

        assert_eq!(dropped, vec!["power1_average".to_string()]);
        let names: Vec<&str> = channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["power2_input", "fan1"]);
    }

    #[test]
    fn a_power_channel_label_resolves_by_its_feature_name() {
        let overrides = overrides_with(SensorsConf::from_config_text(
            "chip \"nct6687-*\"\n label power1 \"Package\"\n",
        ));
        let power = power_channel(1, "power1_average");

        assert_eq!(
            resolve_channel_label(&overrides, Some(&nct6687()), &power),
            Some("Package".to_owned())
        );
    }

    #[test]
    fn an_ignored_channel_is_dropped() {
        let overrides = overrides_with(SensorsConf::from_config_text(
            "chip \"nct6687-*\"\n ignore fan2\n ignore temp5\n",
        ));
        let mut channels = vec![
            fan_channel("fan1"),
            fan_channel("fan2"),
            temp_channel("temp5", None),
        ];

        let dropped = drop_ignored_channels(&overrides, Some(&nct6687()), &mut channels);

        // Names, not just a count: the report says which channels went and why.
        assert_eq!(dropped, vec!["fan2".to_string(), "temp5".to_string()]);
        let names: Vec<&str> = channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["fan1"]);
    }

    #[test]
    fn nothing_is_dropped_without_a_match() {
        let mut channels = vec![fan_channel("fan2")];
        let empty = overrides_with(SensorsConf::default());
        assert!(drop_ignored_channels(&empty, Some(&nct6687()), &mut channels).is_empty());

        let ignoring = overrides_with(SensorsConf::from_config_text(
            "chip \"nct6687-*\"\n ignore fan2\n",
        ));
        // An unidentified chip matches no statement, so the channel survives.
        assert!(drop_ignored_channels(&ignoring, None, &mut channels).is_empty());
        assert_eq!(channels.len(), 1);

        let other_chip = ChipName {
            prefix: "it8686".to_owned(),
            bus: Bus::Isa { addr: 0x0a40 },
        };
        assert!(drop_ignored_channels(&ignoring, Some(&other_chip), &mut channels).is_empty());
        assert_eq!(channels.len(), 1);
    }
}

#[cfg(all(test, feature = "gated-tests"))]
mod verdict_publish_tests {
    use super::*;
    use crate::diagnostics::support::{ChannelVerdict, HardwareSupportController};
    use serial_test::serial;

    #[test]
    #[serial]
    fn publishes_a_verdict_for_a_pwmless_fan_channel() {
        cc_fs::test_runtime(async {
            let hardware_support = Rc::new(HardwareSupportController::init(None, true).await);
            let repo = HwmonRepo::new(
                Rc::new(Config::init_default_config().unwrap()),
                vec![],
                Rc::new(crate::overrides::OverridesController::empty()),
            )
            .with_hardware_support(Rc::clone(&hardware_support));
            let driver = HwmonDriverInfo {
                name: "aquacomputer_d5next".to_string(),
                channels: vec![HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Fan,
                    number: 9,
                    name: "fan9".to_string(),
                    caps: HwmonChannelCapabilities::RPM,
                    ..Default::default()
                }],
                ..Default::default()
            };
            repo.publish_channel_verdicts(&"dev-uid".to_string(), &driver);
            let (permanent, current) = hardware_support.partitioned_verdicts();
            assert!(current.is_empty(), "unexpected current-state verdicts");
            assert_eq!(permanent.len(), 1, "expected one published verdict");
            assert_eq!(permanent[0].verdict, ChannelVerdict::NoPwm);
            assert_eq!(permanent[0].channel_name, "fan9");
            assert_eq!(permanent[0].device_uid, "dev-uid");
        });
    }

    #[test]
    #[serial]
    fn publishes_a_read_only_verdict_for_a_locked_apple_fan() {
        cc_fs::test_runtime(async {
            let hardware_support = Rc::new(HardwareSupportController::init(None, true).await);
            let repo = HwmonRepo::new(
                Rc::new(Config::init_default_config().unwrap()),
                vec![],
                Rc::new(crate::overrides::OverridesController::empty()),
            )
            .with_hardware_support(Rc::clone(&hardware_support));
            let driver = HwmonDriverInfo {
                name: devices::DEVICE_NAME_MAC_SMC.to_string(),
                channels: vec![HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Fan,
                    number: 1,
                    name: "fan1".to_string(),
                    caps: HwmonChannelCapabilities::RPM
                        | HwmonChannelCapabilities::APPLE_SMC_READ_ONLY,
                    ..Default::default()
                }],
                ..Default::default()
            };

            repo.publish_channel_verdicts(&"dev-uid".to_string(), &driver);
            let (permanent, current) = hardware_support.partitioned_verdicts();

            assert!(current.is_empty(), "unexpected current-state verdicts");
            assert_eq!(permanent.len(), 1, "expected one published verdict");
            assert_eq!(permanent[0].verdict, ChannelVerdict::PwmReadOnly);
            assert_eq!(permanent[0].evidence, None);
            assert_eq!(permanent[0].channel_name, "fan1");
        });
    }
}

#[cfg(test)]
mod uid_migration_tests {
    use super::*;
    use crate::config::Config;
    use crate::setting::{Setting, SettingKind};
    use serial_test::serial;

    const SHARED_SERIAL: &str = "SHARED-SERIAL";

    /// Its `device/serial` is the shared serial, which is what the legacy chain resolves to.
    async fn seed_device_with_serial(dir: &Path) -> PathBuf {
        let path = dir.join("hwmon/hwmon1");
        cc_fs::create_dir_all(path.join("device")).await.unwrap();
        cc_fs::write(
            path.join("device").join("serial"),
            SHARED_SERIAL.as_bytes().to_vec(),
        )
        .await
        .unwrap();
        path
    }

    fn repo_with_setting(uid: &DeviceUID) -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        config.set_device_setting(
            uid,
            &Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::SpeedFixed { speed_fixed: 42 },
            },
        );
        HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        )
    }

    // The incumbent keeps the serial-derived UID while this one falls back to its wwid. Without the
    // guard this moves the incumbent's live settings onto us.
    #[test]
    #[serial]
    fn migration_skips_a_legacy_uid_another_device_claims() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = seed_device_with_serial(dir.path()).await;
            let legacy_uid = Device::create_uid_from(
                "drivetemp",
                DeviceType::Hwmon,
                0,
                Some(&SHARED_SERIAL.to_string()),
            );
            let our_uid = Device::create_uid_from(
                "drivetemp",
                DeviceType::Hwmon,
                0,
                Some(&"naa.5000c500b".to_string()),
            );
            let repo = repo_with_setting(&legacy_uid);
            let assigned: HashSet<UID> =
                [legacy_uid.clone(), our_uid.clone()].into_iter().collect();

            repo.migrate_legacy_device_uid(
                &path,
                "drivetemp",
                &our_uid,
                &assigned,
                &IdentityReader::inline(),
            )
            .await
            .unwrap();

            assert_eq!(
                repo.config.get_device_settings(&legacy_uid).unwrap().len(),
                1,
                "the incumbent keeps its settings"
            );
            assert!(
                repo.config
                    .get_device_settings(&our_uid)
                    .unwrap()
                    .is_empty(),
                "we must not adopt another device's settings"
            );
        });
    }

    #[test]
    #[serial]
    fn migration_moves_settings_when_the_legacy_uid_is_unclaimed() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = seed_device_with_serial(dir.path()).await;
            let legacy_uid = Device::create_uid_from(
                "drivetemp",
                DeviceType::Hwmon,
                0,
                Some(&SHARED_SERIAL.to_string()),
            );
            let our_uid = Device::create_uid_from(
                "drivetemp",
                DeviceType::Hwmon,
                0,
                Some(&"naa.5000c500b".to_string()),
            );
            let repo = repo_with_setting(&legacy_uid);
            let assigned: HashSet<UID> = [our_uid.clone()].into_iter().collect();

            repo.migrate_legacy_device_uid(
                &path,
                "drivetemp",
                &our_uid,
                &assigned,
                &IdentityReader::inline(),
            )
            .await
            .unwrap();

            assert!(
                repo.config
                    .get_device_settings(&legacy_uid)
                    .unwrap()
                    .is_empty(),
                "the legacy entry moves"
            );
            assert_eq!(
                repo.config.get_device_settings(&our_uid).unwrap().len(),
                1,
                "our settings arrive under the new UID"
            );
        });
    }

    #[test]
    #[serial]
    fn migration_moves_an_i2c_clients_settings_off_its_bus_number() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let adapter = root.join("devices/pci0000:00/0000:00:14.0/i2c-15");
            let client = adapter.join("15-0050");
            let path = root.join("hwmon/hwmon1");
            cc_fs::create_dir_all(&client).await.unwrap();
            cc_fs::create_dir_all(&path).await.unwrap();
            cc_fs::write(adapter.join("name"), b"SMBus PIIX4 adapter\n".to_vec())
                .await
                .unwrap();
            std::os::unix::fs::symlink(&client, path.join("device")).unwrap();
            let legacy_id =
                devices::get_legacy_device_unique_id(&path, "spd5118", &IdentityReader::inline())
                    .await
                    .unwrap();
            let our_id = devices::get_device_unique_id(&path, "spd5118", &IdentityReader::inline())
                .await
                .unwrap();
            let legacy_uid =
                Device::create_uid_from("spd5118", DeviceType::Hwmon, 0, Some(&legacy_id));
            let our_uid = Device::create_uid_from("spd5118", DeviceType::Hwmon, 0, Some(&our_id));
            let repo = repo_with_setting(&legacy_uid);
            let assigned: HashSet<UID> = [our_uid.clone()].into_iter().collect();

            repo.migrate_legacy_device_uid(
                &path,
                "spd5118",
                &our_uid,
                &assigned,
                &IdentityReader::inline(),
            )
            .await
            .unwrap();

            assert!(legacy_id.contains("/i2c-15/"), "got {legacy_id}");
            assert!(our_id.contains("/i2c-15/").not(), "got {our_id}");
            assert!(
                repo.config
                    .get_device_settings(&legacy_uid)
                    .unwrap()
                    .is_empty(),
                "the path-derived entry moves"
            );
            assert_eq!(
                repo.config.get_device_settings(&our_uid).unwrap().len(),
                1,
                "the settings arrive under the adapter identity"
            );
        });
    }

    #[test]
    fn migration_moves_every_json_store_off_the_legacy_uid() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let adapter = root.join("devices/pci0000:00/0000:00:14.0/i2c-15");
            let client = adapter.join("15-0050");
            let path = root.join("hwmon/hwmon1");
            cc_fs::create_dir_all(&client).await.unwrap();
            cc_fs::create_dir_all(&path).await.unwrap();
            cc_fs::write(adapter.join("name"), b"SMBus PIIX4 adapter\n".to_vec())
                .await
                .unwrap();
            std::os::unix::fs::symlink(&client, path.join("device")).unwrap();
            let legacy_id =
                devices::get_legacy_device_unique_id(&path, "spd5118", &IdentityReader::inline())
                    .await
                    .unwrap();
            let our_id = devices::get_device_unique_id(&path, "spd5118", &IdentityReader::inline())
                .await
                .unwrap();
            let legacy_uid =
                Device::create_uid_from("spd5118", DeviceType::Hwmon, 0, Some(&legacy_id));
            let our_uid = Device::create_uid_from("spd5118", DeviceType::Hwmon, 0, Some(&our_id));
            let stores: Vec<PathBuf> = [
                "alerts.json",
                "modes.json",
                "calibrations.json",
                "config-ui.json",
            ]
            .iter()
            .map(|store| root.join(store))
            .collect();
            for store in &stores {
                let contents = format!(r#"{{"device_uid":"{legacy_uid}"}}"#);
                cc_fs::write(store, contents.into_bytes()).await.unwrap();
            }
            let mut repo = repo_with_setting(&legacy_uid);
            repo.uid_migration = repo.uid_migration.with_json_stores(stores.clone());
            let assigned: HashSet<UID> = [our_uid.clone()].into_iter().collect();

            repo.migrate_legacy_device_uid(
                &path,
                "spd5118",
                &our_uid,
                &assigned,
                &IdentityReader::inline(),
            )
            .await
            .unwrap();

            for store in &stores {
                let contents = cc_fs::read_txt(store).await.unwrap();
                let name = store.display();
                assert!(
                    contents.contains(our_uid.as_str()),
                    "{name} names the new UID"
                );
                assert!(
                    contents.contains(legacy_uid.as_str()).not(),
                    "{name} drops the legacy UID"
                );
            }
        });
    }
}

#[cfg(test)]
mod channel_attributes_tests {
    use super::*;
    use crate::cc_fs;
    use serial_test::serial;

    const TYPE_INDEX: TypeIndex = 1;

    fn empty_repo() -> HwmonRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        HwmonRepo::new(
            config,
            vec![],
            Rc::new(crate::overrides::OverridesController::empty()),
        )
    }

    /// A temp1 with one real limit and one nvme-style placeholder, and a capped power1.
    async fn seeded_dir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().to_path_buf();
        for (name, contents) in [
            ("temp1_input", "45000"),
            ("temp1_crit", "100000"),
            ("temp1_max", "65261850"),
            ("power1_average", "36000000"),
            ("power1_cap", "230000000"),
        ] {
            cc_fs::write(base.join(name), contents.as_bytes().to_vec())
                .await
                .unwrap();
        }
        tmp
    }

    fn insert_device(repo: &mut HwmonRepo, base: &Path, io: DeviceIo) -> UID {
        let driver = HwmonDriverInfo {
            name: "test_chip".to_string(),
            path: base.to_path_buf(),
            channels: vec![
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Temp,
                    number: 1,
                    name: "temp1".to_string(),
                    temp_path: Some(base.join("temp1_input")),
                    ..Default::default()
                },
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Power,
                    number: 1,
                    name: "power1_average".to_string(),
                    ..Default::default()
                },
            ],
            u_id: "test-uid-attributes".to_string(),
            io,
            ..Default::default()
        };
        let device = Device::new(
            driver.name.clone(),
            DeviceType::Hwmon,
            TYPE_INDEX,
            None,
            DeviceInfo::default(),
            Some(driver.u_id.clone()),
            1.0,
        );
        let uid = device.uid.clone();
        repo.device_permits
            .insert(TYPE_INDEX, Rc::new(Semaphore::new(1)));
        repo.devices.insert(
            uid.clone(),
            (Rc::new(RefCell::new(device)), Rc::new(driver)),
        );
        uid
    }

    #[test]
    #[serial]
    fn reads_attributes_for_a_known_channel() {
        cc_fs::test_runtime(async {
            let tmp = seeded_dir().await;
            let base = tmp.path().to_path_buf();
            let mut repo = empty_repo();
            let uid = insert_device(&mut repo, &base, DeviceIo::default());

            let attributes = repo.channel_attributes(&uid, "temp1").await.unwrap();

            assert_eq!(attributes.len(), 1, "placeholder must be dropped");
            assert_eq!(attributes[0].name, "temp1_crit");
            assert_eq!(attributes[0].value, 100.0);
        });
    }

    #[test]
    #[serial]
    fn power_channel_resolves_by_its_file_name() {
        // A power channel is named after the sysfs file it reads, so the bare feature name is not
        // a channel.
        cc_fs::test_runtime(async {
            let tmp = seeded_dir().await;
            let base = tmp.path().to_path_buf();
            let mut repo = empty_repo();
            let uid = insert_device(&mut repo, &base, DeviceIo::default());

            let attributes = repo
                .channel_attributes(&uid, "power1_average")
                .await
                .unwrap();
            let feature_name = repo.channel_attributes(&uid, "power1").await.unwrap();

            assert_eq!(attributes.len(), 1);
            assert_eq!(attributes[0].name, "power1_cap");
            assert_eq!(
                attributes[0].kind,
                crate::device::ChannelAttributeKind::PowerCap
            );
            assert_eq!(attributes[0].value, 230.0);
            assert!(feature_name.is_empty());
        });
    }

    #[test]
    #[serial]
    fn unknown_channel_reports_nothing_and_unknown_device_errors() {
        cc_fs::test_runtime(async {
            let tmp = seeded_dir().await;
            let base = tmp.path().to_path_buf();
            let mut repo = empty_repo();
            let uid = insert_device(&mut repo, &base, DeviceIo::default());

            let unknown_channel = repo.channel_attributes(&uid, "fan9").await.unwrap();
            let unknown_device = repo.channel_attributes(&"nope".to_string(), "temp1").await;

            assert!(unknown_channel.is_empty());
            assert!(unknown_device.is_err());
        });
    }

    #[test]
    #[serial]
    fn held_permit_times_out_with_an_error() {
        // A busy device must fail the request instead of blocking the API actor.
        cc_fs::test_runtime(async {
            let tmp = seeded_dir().await;
            let base = tmp.path().to_path_buf();
            let mut repo = empty_repo();
            let uid = insert_device(&mut repo, &base, DeviceIo::default());
            repo.device_read_permit_timeout = Duration::from_millis(100);
            let sem = Rc::clone(repo.device_permits.get(&TYPE_INDEX).unwrap());
            let _holder = sem.try_acquire().expect("permit must start free");

            let started = Instant::now();
            let result = repo.channel_attributes(&uid, "temp1").await;

            let err = result.expect_err("held permit must time out");
            assert!(err.to_string().contains("TIMEOUT"), "{err}");
            assert!(started.elapsed() >= Duration::from_millis(100));
        });
    }

    #[test]
    #[serial]
    fn shutdown_during_permit_wait_reports_nothing() {
        // A permit timeout would surface as an error, not an empty list.
        cc_fs::test_runtime(async {
            let tmp = seeded_dir().await;
            let base = tmp.path().to_path_buf();
            let mut repo = empty_repo();
            let uid = insert_device(&mut repo, &base, DeviceIo::default());
            repo.device_read_permit_timeout = Duration::from_secs(2);
            let sem = Rc::clone(repo.device_permits.get(&TYPE_INDEX).unwrap());
            let _holder = sem.try_acquire().expect("permit must start free");
            repo.shutdown_token.cancel();

            let attributes = repo.channel_attributes(&uid, "temp1").await.unwrap();

            assert!(attributes.is_empty());
        });
    }

    #[test]
    #[serial]
    fn suspended_drive_reports_nothing_without_reading() {
        // The permit is held with a short timeout: reaching the read path would fail with a
        // timeout.
        cc_fs::test_runtime(async {
            let tmp = seeded_dir().await;
            let base = tmp.path().to_path_buf();
            let mut repo = empty_repo();
            let uid = insert_device(&mut repo, &base, DeviceIo::default());
            repo.device_read_permit_timeout = Duration::from_millis(100);
            let sem = Rc::clone(repo.device_permits.get(&TYPE_INDEX).unwrap());
            let holder = sem.try_acquire().expect("permit must start free");
            let driver = Rc::clone(&repo.devices.get(&uid).unwrap().1);
            let channel = &driver.channels[0];

            let suspended = repo
                .channel_attributes_inner(TYPE_INDEX, &driver, channel, true)
                .await
                .unwrap();
            drop(holder);
            let awake = repo
                .channel_attributes_inner(TYPE_INDEX, &driver, channel, false)
                .await
                .unwrap();

            assert!(suspended.is_empty());
            assert_eq!(awake.len(), 1, "the same files are returned once awake");
        });
    }

    #[test]
    #[serial]
    fn unreachable_device_errors_without_reading() {
        // Refused up front rather than spending a reply budget per attribute.
        cc_fs::test_runtime(async {
            let tmp = seeded_dir().await;
            let base = tmp.path().to_path_buf();
            let mut repo = empty_repo();
            let (wedged_io, _rx) = DeviceIo::wedged_for_test(Duration::from_millis(10));
            let uid = insert_device(&mut repo, &base, wedged_io.clone());
            for _ in 0..device_io::UNREACHABLE_AFTER_TIMEOUTS {
                let _ = wedged_io.read_value(&base.join("temp1_input")).await;
            }
            assert!(wedged_io.is_unreachable());

            let result = repo.channel_attributes(&uid, "temp1").await;

            let err = result.expect_err("unreachable device must error");
            assert!(err.to_string().contains("not responding"), "{err}");
        });
    }
}

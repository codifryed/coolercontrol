// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::CCError;
use crate::device::health::UnreachableRef;
use crate::repositories::hwmon::device_io::{self, DeviceHealth, DeviceIo};
use chrono::{DateTime, Local};
use futures_util::future::join_all;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::cc_fs;
use crate::config::Config;
use crate::device::{
    ChannelAttribute, ChannelInfo, ChannelKind, ChannelSample, ChannelStatus, Device, DeviceInfo,
    DeviceType, DriverInfo, DriverType, Mhz, Status, StatusRefill, Temp, TempInfo, TempStatus,
    Watts, MAX_CHANNEL_ATTRIBUTES, MAX_NAMES, UID,
};
use crate::overrides::OverridesController;
use crate::repositories::cpu::apple_silicon::{self, AppleSilicon};
use crate::repositories::cpu::association::{
    self, CpuAssociation, CpuDriver, DriverCensus, ZoneID,
};
use crate::repositories::cpu::percent::{CpuPercentCollector, MAX_LOGICAL_CPUS};
use crate::repositories::cpu::topology::{self, CpuFreqs, CpuTopology, PackageThread, PhysicalID};
use crate::repositories::cpu::{CPU_DEVICE_NAMES_ORDERED, CPU_TEMP_NAME, INTEL_DEVICE_NAME};
use crate::repositories::device_summary;
use crate::repositories::hwmon::chip_name::{self, ChipName};
use crate::repositories::hwmon::hwmon_repo::{
    install_read_registry_where, HwmonChannelInfo, HwmonChannelType, HwmonDriverInfo,
};
use crate::repositories::hwmon::identity::{self, IdentityReader, Stalled};
use crate::repositories::hwmon::{attributes, devices, power_cap, temps};
use crate::repositories::repository::{DeviceList, DeviceLock, Repository};
use crate::setting::{CCDeviceSettings, LcdSettings, LightingSettings, TempSource};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use heck::ToTitleCase;
use log::{debug, error, info, log, trace};
use std::time::Instant;

const SINGLE_CPU_LOAD_NAME: &str = "CPU Load";
const SINGLE_CPU_FREQ_AVG_NAME: &str = "CPU Freq Avg";
const SINGLE_CPU_FREQ_MAX_NAME: &str = "CPU Freq Max";
const SINGLE_CPU_FREQ_MIN_NAME: &str = "CPU Freq Min";
const CPUINFO_PATH: &str = "/proc/cpuinfo";
/// Avg, Max and Min, numbered 0 to 2. Apple Silicon numbers its clusters after them.
pub const PACKAGE_FREQ_CHANNEL_COUNT: u8 = 3;
/// Followed by the kernel's processor id, which a poll reads back to find the thread's value.
const CPU_FREQ_THREAD_PREFIX: &str = "CPU Freq Thread ";
/// Bound on cpuinfo: 8 KiB for each of `MAX_LOGICAL_CPUS`, well above the about 2 KiB each
/// processor takes on x86 today.
const CPUINFO_MAX_BYTES: usize = MAX_LOGICAL_CPUS * 8 * 1024;

/// A CPU device and what it was built from. The association is kept rather than recovered from
/// `type_index`, so the `+ 1` that numbers a device lives in `device_type_index` alone.
struct CpuDevice {
    association: CpuAssociation,
    type_index: u8,
    device: DeviceLock,
    driver: Rc<HwmonDriverInfo>,
}

/// One CPU device's status as a tick reads it, kept across ticks so a tick allocates nothing.
#[derive(Default)]
struct CpuStatusBuffers {
    channels: Vec<ChannelStatus>,
    temps: Vec<TempStatus>,
    /// This tick's temp reads in channel order, before the missing ones are filled.
    read_temps: Vec<Option<Temp>>,
}

/// A CPU Repository for CPU status
pub struct CpuRepo {
    config: Rc<Config>,
    /// Owns the lm-sensors labels for the CPU chips, which the hwmon repo leaves to us.
    overrides: Rc<OverridesController>,
    devices: HashMap<UID, CpuDevice>,
    /// What cpuinfo says about this machine's processors. Empty until `initialize_devices` reads
    /// it, which every other path here runs after.
    topology: CpuTopology,
    /// Read every poll for the package frequencies.
    cpuinfo: cc_fs::ProcFile,
    /// Holds the latest load sample for every processor, taken once per poll and shared by all
    /// packages.
    cpu_percent_collector: CpuPercentCollector,
    /// Keyed by association, so a zone-keyed device cannot be confused with the socket whose
    /// physical id happens to be the same number.
    preloaded_statuses: RefCell<HashMap<CpuAssociation, (Vec<ChannelStatus>, Vec<TempStatus>)>>,
    /// The buffers each device's next status is read into, so last tick's stays readable in
    /// `preloaded_statuses` until the two swap.
    spare_statuses: RefCell<HashMap<CpuAssociation, CpuStatusBuffers>>,
    /// Each poll's package frequencies, read into last poll's map. Empty while a poll runs.
    poll_freqs: RefCell<HashMap<PhysicalID, CpuFreqs>>,
    /// Each poll's thread frequencies, indexed by processor id. Sized once at init to the
    /// highest thread channel, and empty when there is none, which skips the thread parse.
    thread_freqs: RefCell<Box<[Option<Mhz>]>>,
    /// Each device that can show thread frequencies, and whether it does this run.
    per_thread_freq_states: HashMap<CpuAssociation, bool>,
    energy_counters: HashMap<PhysicalID, Cell<f64>>,
    poll_rate: f64,
    /// Set on an Apple Silicon machine only, whose frequencies come from its clusters.
    apple_silicon: Option<AppleSilicon>,
}

impl CpuRepo {
    pub fn new(config: Rc<Config>, overrides: Rc<OverridesController>) -> Result<Self> {
        Ok(Self {
            config,
            overrides,
            devices: HashMap::new(),
            apple_silicon: None,
            topology: CpuTopology::default(),
            cpuinfo: cc_fs::ProcFile::new(Path::new(CPUINFO_PATH), CPUINFO_MAX_BYTES),
            cpu_percent_collector: CpuPercentCollector::new()?,
            preloaded_statuses: RefCell::new(HashMap::new()),
            spare_statuses: RefCell::new(HashMap::new()),
            poll_freqs: RefCell::new(HashMap::new()),
            thread_freqs: RefCell::new(Box::default()),
            per_thread_freq_states: HashMap::new(),
            energy_counters: HashMap::new(),
            poll_rate: 0.,
        })
    }

    /// Writes each device's preloaded status into its history, stamped `timestamp`.
    fn store_preloaded_statuses(&self, timestamp: DateTime<Local>) {
        let preloaded_statuses_map = self.preloaded_statuses.borrow();
        for cpu_device in self.devices.values() {
            let Some((channels, temps)) = preloaded_statuses_map.get(&cpu_device.association)
            else {
                error!(
                    "There is no status preloaded for this device: {:?}",
                    cpu_device.association
                );
                continue;
            };
            let device_id = cpu_device.type_index;
            trace!("CPU device #{device_id} status was updated with: {temps:?} {channels:?}");
            let mut device = cpu_device.device.borrow_mut();
            device.write_status(timestamp).write_all(temps, channels);
        }
    }

    /// The temp label to show for a CPU sensor.
    ///
    /// A label from the user's lm-sensors configuration is used exactly as written, without the
    /// title-casing or the `CPU Temp` prefix we add to driver labels: the user already said what
    /// they want this sensor called, and it is shown under the CPU device either way.
    fn resolve_temp_label(&self, chip: Option<&ChipName>, channel: &HwmonChannelInfo) -> String {
        if let Some((label, source)) = self
            .overrides
            .sensors_conf_label_source(chip, &channel.name)
        {
            let chip_name = chip.map(ToString::to_string).unwrap_or_default();
            info!(
                "Labeling CPU channel {} of {chip_name} as \"{label}\": from {}",
                channel.name,
                source.display()
            );
            return label.to_owned();
        }
        let label_base = channel
            .label
            .as_ref()
            .map_or_else(|| channel.name.to_title_case(), |l| l.to_title_case());
        format!("{CPU_TEMP_NAME} {label_base}")
    }

    /// Drops every channel the user hides: those disabled in `CoolerControl`, and those the
    /// lm-sensors configuration ignores.
    async fn retain_visible_channels(
        &self,
        channels: Vec<HwmonChannelInfo>,
        cc_device_setting: Option<&CCDeviceSettings>,
        path: &Path,
        identity: &IdentityReader,
    ) -> Result<Vec<HwmonChannelInfo>, Stalled> {
        let disabled_channels =
            cc_device_setting.map_or_else(Vec::new, CCDeviceSettings::get_disabled_channels);
        let mut channels = channels
            .into_iter()
            .filter(|channel| disabled_channels.contains(&channel.name).not())
            .collect::<Vec<HwmonChannelInfo>>();
        let chip = chip_name::derive(path, identity).await?;
        self.drop_ignored_channels(chip.as_ref(), &mut channels);
        Ok(channels)
    }

    /// Drops the CPU channels the user's lm-sensors configuration ignores. Relabelling and hiding
    /// `coretemp` sensors are both common things to do in that file, so the CPU repository
    /// honours it exactly as the hwmon one does.
    fn drop_ignored_channels(&self, chip: Option<&ChipName>, channels: &mut Vec<HwmonChannelInfo>) {
        channels.retain(|channel| {
            let Some(source) = self
                .overrides
                .sensors_conf_ignore_source(chip, &channel.name)
            else {
                return true;
            };
            let chip_name = chip.map(ToString::to_string).unwrap_or_default();
            info!(
                "Hiding CPU channel {} of {chip_name}: ignored by {}",
                channel.name,
                source.display()
            );
            false
        });
    }

    /// Reads cpuinfo and takes what it says about this machine's processors.
    async fn set_topology(&mut self, cpuinfo_path: &Path) -> Result<()> {
        let cpu_info_data = cc_fs::read_txt(cpuinfo_path).await?;
        let apple_silicon_model = apple_silicon::board_model().await;
        self.apple_silicon = if apple_silicon_model.is_some() {
            // Before any cpufreq read, so cluster discovery is isolated too.
            let io = DeviceIo::isolated_or_inline(
                apple_silicon::DRIVER_NAME,
                device_io::reply_timeout_from(&self.config),
            );
            Some(AppleSilicon::find(apple_silicon::CPUFREQ_POLICY_PATH.as_ref(), io).await)
        } else {
            None
        };
        self.topology =
            CpuTopology::parse_with_board_model(&cpu_info_data, apple_silicon_model.as_deref())?;
        self.cpuinfo.reserve(cpu_info_data.len());
        trace!("CPU topology: {:?}", self.topology);
        Ok(())
    }

    /// Takes one load sample for every processor, which all packages share for this poll.
    ///
    /// A sample per package would give every package after the first a near zero interval. The
    /// processor map is refreshed here when processors went offline or came online, so load
    /// follows them at runtime.
    async fn sample_cpu_load(&self) {
        let collector = &self.cpu_percent_collector;
        // A failed read leaves no percentages, so every package reports 0 load this poll.
        let _ = collector.sample().await;
        let owners_are_current = self.topology.owners_are_current(collector.online_cpu_ids());
        if owners_are_current.not() {
            self.refresh_processor_owners().await;
        }
    }

    /// Re-reads which physical id each online processor belongs to.
    async fn refresh_processor_owners(&self) {
        let Ok(cpu_info_data) = cc_fs::read_txt(CPUINFO_PATH).await else {
            debug!("Could not read cpuinfo to refresh the online processors");
            return;
        };
        match self.topology.refresh_owners(&cpu_info_data) {
            Ok(Some(processor_counts)) => {
                info!("Processor counts have changed and been updated to: {processor_counts:?}");
            }
            Ok(None) => (), // The same processors are online, so nothing to update.
            Err(err) => error!("Could not refresh the online processors: {err}"),
        }
    }

    async fn init_cpu_temp(path: &Path, io: &DeviceIo) -> Result<Vec<HwmonChannelInfo>> {
        let include_all_devices = "";
        temps::init_temps(path, include_all_devices, io).await
    }

    /// Counts a driver's devices, and for `coretemp` checks whether any zone is offline.
    async fn driver_census(
        driver_name: &str,
        potential_cpu_paths: &[(String, PathBuf)],
        identity: &IdentityReader,
    ) -> Result<DriverCensus, Stalled> {
        let driver_paths = potential_cpu_paths
            .iter()
            .filter(|(device_name, _)| device_name == driver_name)
            .map(|(_, path)| path);
        if CpuDriver::of(driver_name) == CpuDriver::Amd {
            return Ok(DriverCensus {
                device_count: driver_paths.count(),
                all_zones_online: true,
                multi_die: false,
            });
        }
        let zone_ids = driver_paths
            .filter_map(|path| devices::get_platform_device_id(path))
            .collect::<Vec<ZoneID>>();
        let platform_zone_count = devices::count_platform_devices(INTEL_DEVICE_NAME);
        let all_zones_online = association::zones_all_online(&zone_ids, platform_zone_count);
        // The die check reads every online CPU, and only the offline fallback needs it.
        let multi_die = all_zones_online.not() && Self::any_cpu_on_a_later_die(identity).await?;
        Ok(DriverCensus {
            device_count: zone_ids.len(),
            all_zones_online,
            multi_die,
        })
    }

    /// The driver's own id for this device, read from where that driver puts it: a `coretemp`
    /// platform instance id, or the PCI slot an AMD node sits at.
    fn driver_zone_id(driver: CpuDriver, path: &Path) -> Option<ZoneID> {
        match driver {
            CpuDriver::Intel => devices::get_platform_device_id(path),
            CpuDriver::Amd => devices::get_amd_node_id(path),
        }
    }

    /// Whether any online CPU reports a die id above 0, i.e. its package holds several dies.
    /// A kernel without `die_id` (before 5.2) predates multi-die support, so it reads as single.
    /// Only asked for `coretemp`: on current AMD a die is a CCD, which a single desktop part
    /// already has two of.
    async fn any_cpu_on_a_later_die(identity: &IdentityReader) -> Result<bool, Stalled> {
        let pattern = "/sys/devices/system/cpu/cpu[0-9]*/topology/die_id";
        let Ok(paths) = glob::glob(pattern) else {
            return Ok(false);
        };
        for path in paths.filter_map(Result::ok) {
            let Some(die_id) = identity.text(&path).await? else {
                continue;
            };
            if die_id.trim().parse::<u32>().is_ok_and(|die_id| die_id > 0) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The channels that only make sense once a device is tied to a processor: load, frequency
    /// and package power are all keyed by cpuinfo's physical id, not by the hwmon device.
    async fn init_socket_channels(
        &self,
        physical_id: PhysicalID,
        cpu_freqs: &mut HashMap<PhysicalID, CpuFreqs>,
        io: &DeviceIo,
    ) -> Vec<HwmonChannelInfo> {
        let mut channels = Vec::with_capacity(5); // one load, up to three freqs, one power
        match self.init_cpu_load(physical_id) {
            Some(load) => channels.push(load),
            None => error!("No CPU load reading for physical processor {physical_id}"),
        }
        if cpu_freqs.is_empty().not() {
            match Self::init_cpu_freq(physical_id, cpu_freqs) {
                Ok(freqs) => channels.extend(freqs),
                Err(err) => error!("Error matching cpu frequencies to processors: {err}"),
            }
        }
        match power_cap::find_power_cap_paths(io).await {
            Ok(power_channels) => {
                if let Some(channel) = power_channels
                    .into_iter()
                    .find(|channel| channel.number == physical_id)
                {
                    channels.push(channel);
                }
            }
            Err(err) => debug!("Error finding power cap paths: {err}"),
        }
        channels
    }

    /// The load of one package: the average of its own online processors, from the sample taken
    /// once per poll by `sample_cpu_load`.
    ///
    /// Every status carries every channel the device has, so a package with no reading this poll
    /// reports 0 rather than leaving the channel out. That happens when all its processors are
    /// offline, which is a true 0, or for the one poll after they come back online.
    fn package_load(&self, physical_id: PhysicalID) -> f64 {
        self.topology
            .package_load_percent(&self.cpu_percent_collector.percents(), physical_id)
            .unwrap_or(0.0)
    }

    /// The frequencies of every package, read fresh from cpuinfo.
    async fn collect_freq(&self) -> HashMap<PhysicalID, CpuFreqs> {
        let mut freqs = HashMap::new();
        self.collect_freq_into(&mut freqs).await;
        freqs
    }

    /// `collect_freq` into `freqs`, keeping its room, except on Apple Silicon, which replaces
    /// it. A failed read leaves it empty.
    async fn collect_freq_into(&self, freqs: &mut HashMap<PhysicalID, CpuFreqs>) {
        if let Some(apple_silicon) = &self.apple_silicon {
            *freqs = apple_silicon.read_freqs().await;
            return;
        }
        let parse = |cpu_info_data: &str| {
            let mut thread_freqs = self.thread_freqs.borrow_mut();
            topology::parse_freqs_into(cpu_info_data, freqs, &mut thread_freqs);
        };
        if self.cpuinfo.read_with(parse).await.is_err() {
            freqs.clear();
            self.thread_freqs.borrow_mut().fill(None);
        }
    }

    /// The cpuinfo frequency a single-CPU frequency channel reports, by its name.
    fn freq_named(freqs: &CpuFreqs, name: &str) -> Option<Mhz> {
        match name {
            SINGLE_CPU_FREQ_AVG_NAME => Some(freqs.avg),
            SINGLE_CPU_FREQ_MAX_NAME => Some(freqs.max),
            SINGLE_CPU_FREQ_MIN_NAME => Some(freqs.min),
            _ => None,
        }
    }

    /// The load channel exists only if the package had a load reading at initialization. From
    /// then on `collect_load` reports it in every poll, as with every other channel.
    fn init_cpu_load(&self, physical_id: PhysicalID) -> Option<HwmonChannelInfo> {
        self.topology
            .package_load_percent(&self.cpu_percent_collector.percents(), physical_id)?;
        Some(HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Load,
            number: physical_id,
            name: SINGLE_CPU_LOAD_NAME.to_string(),
            label: Some(SINGLE_CPU_LOAD_NAME.to_string()),
            ..Default::default()
        })
    }

    fn init_cpu_freq(
        physical_id: PhysicalID,
        cpu_freqs: &mut HashMap<PhysicalID, CpuFreqs>,
    ) -> Result<Vec<HwmonChannelInfo>> {
        if cpu_freqs.remove(&physical_id).is_none() {
            Err(anyhow!("Error: no frequency found!"))
        } else {
            // Numbered within the device: it holds one package, and the number names no file.
            Ok(vec![
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Freq,
                    number: 0,
                    name: SINGLE_CPU_FREQ_AVG_NAME.to_string(),
                    label: Some(SINGLE_CPU_FREQ_AVG_NAME.to_string()),
                    ..Default::default()
                },
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Freq,
                    number: 1,
                    name: SINGLE_CPU_FREQ_MAX_NAME.to_string(),
                    label: Some(SINGLE_CPU_FREQ_MAX_NAME.to_string()),
                    ..Default::default()
                },
                HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Freq,
                    number: 2,
                    name: SINGLE_CPU_FREQ_MIN_NAME.to_string(),
                    label: Some(SINGLE_CPU_FREQ_MIN_NAME.to_string()),
                    ..Default::default()
                },
            ])
        }
    }

    /// Every channel a CPU device has, for this poll. See `read_status`.
    async fn request_status(
        &self,
        association: CpuAssociation,
        driver: &HwmonDriverInfo,
        cpu_freqs: &mut HashMap<PhysicalID, CpuFreqs>,
        init: bool,
    ) -> (Vec<ChannelStatus>, Vec<TempStatus>) {
        let freqs = association
            .physical_id()
            .and_then(|physical_id| cpu_freqs.remove(&physical_id));
        let mut buffers = CpuStatusBuffers::default();
        self.read_status(association, driver, freqs.as_ref(), init, &mut buffers)
            .await;
        (buffers.channels, buffers.temps)
    }

    /// Every channel a CPU device has, for this poll, refilled into `buffers` in place. Last
    /// tick's status is read from `preloaded_statuses`, so `buffers` must not be that status.
    ///
    /// Load, frequency and power exist only on a device tied to a processor, so a zone-keyed
    /// device reports its temps alone. That is enforced by the channels it was built with, and
    /// again here by the physical id its association does not have.
    async fn read_status(
        &self,
        association: CpuAssociation,
        driver: &HwmonDriverInfo,
        freqs: Option<&CpuFreqs>,
        init: bool,
        buffers: &mut CpuStatusBuffers,
    ) {
        let CpuStatusBuffers {
            channels,
            temps,
            read_temps,
        } = buffers;
        let mut refill = StatusRefill::new(channels, temps);
        // Only temps, which are read below, belong to a zone-keyed device.
        if let Some(physical_id) = association.physical_id() {
            self.refill_socket_channels(physical_id, association, driver, freqs, init, &mut refill)
                .await;
        }
        let temp_channels = driver
            .channels
            .iter()
            .filter(|channel| channel.hwmon_type == HwmonChannelType::Temp);
        read_temps.clear();
        temps::read_temps(driver, temp_channels.clone(), |_, temp| {
            read_temps.push(temp);
        })
        .await;
        // The last known temps are only needed when nothing could be read.
        let preloaded_statuses = self.preloaded_statuses.borrow();
        let last_known_temps = preloaded_statuses
            .get(&association)
            .map_or(&[][..], |(_, temps)| temps.as_slice());
        let temp_names = temp_channels.map(|channel| channel.name.as_str());
        Self::fill_missing_temps(temp_names, read_temps, last_known_temps, |name, temp| {
            refill.temp(name, temp);
        });
    }

    /// Reads one device's status for this poll into its spare buffers, then swaps them with last
    /// tick's, which become the spare. So `read_status` sees last tick's status unchanged, and a
    /// tick reading the same channels as the one before last keeps every name.
    async fn preload_status(
        &self,
        association: CpuAssociation,
        driver: &HwmonDriverInfo,
        freqs: Option<&CpuFreqs>,
    ) {
        let mut buffers = std::mem::take(
            self.spare_statuses
                .borrow_mut()
                .entry(association)
                .or_default(),
        );
        self.read_status(association, driver, freqs, false, &mut buffers)
            .await;
        let CpuStatusBuffers {
            channels,
            temps,
            read_temps,
        } = buffers;
        let (channels, temps) = self
            .preloaded_statuses
            .borrow_mut()
            .insert(association, (channels, temps))
            .unwrap_or_default();
        let spare = CpuStatusBuffers {
            channels,
            temps,
            read_temps,
        };
        self.spare_statuses.borrow_mut().insert(association, spare);
    }

    /// The load, frequency and power channels of a device tied to a processor.
    async fn refill_socket_channels(
        &self,
        physical_id: PhysicalID,
        association: CpuAssociation,
        driver: &HwmonDriverInfo,
        freqs: Option<&CpuFreqs>,
        init: bool,
        refill: &mut StatusRefill<'_>,
    ) {
        debug_assert_eq!(association.physical_id(), Some(physical_id));
        let mut contains_freq = false;
        for channel in &driver.channels {
            match channel.hwmon_type {
                HwmonChannelType::Load => {
                    let sample = ChannelSample {
                        duty: Some(self.package_load(physical_id)),
                        ..Default::default()
                    };
                    refill.channel(&channel.name, sample);
                }
                HwmonChannelType::Freq => contains_freq = true,
                HwmonChannelType::PowerCap => {
                    let joule_count =
                        power_cap::extract_power_joule_counter(&driver.io, channel).await;
                    let mut watts = self.power_watts_or_zero(physical_id, joule_count);
                    self.use_cached_value_if_zero(&mut watts, init, association, &channel.name);
                    let sample = ChannelSample {
                        watts: Some(watts),
                        ..Default::default()
                    };
                    refill.channel(&channel.name, sample);
                }
                _ => (),
            }
        }
        if contains_freq {
            Self::refill_freqs(driver, freqs, &self.thread_freqs.borrow(), refill);
            if let Some(apple_silicon) = &self.apple_silicon {
                apple_silicon.fill_cluster_freqs(refill.channels_mut());
            }
        }
    }

    /// Every temp channel the device has, for this poll, in channel order, each passed to
    /// `on_temp`. `read_temps` holds each channel's read, in the same order.
    ///
    /// Every status carries every channel, so a temp that could not be read is still reported.
    /// An offline core's temp is removed with the core, but the core is only parked in an idle
    /// state on the same die as the rest, so it takes the hottest temp the device read this
    /// poll. That follows the die down as it cools, so fans come down, and never reads below it.
    /// With nothing read at all, as when every core of an Intel package is offline and
    /// `coretemp` removes the device, each temp keeps its last known value: the package still
    /// draws idle power, so 0 would understate it.
    fn fill_missing_temps<'a>(
        temp_names: impl Iterator<Item = &'a str> + Clone,
        read_temps: &[Option<Temp>],
        last_known_temps: &[TempStatus],
        mut on_temp: impl FnMut(&'a str, Temp),
    ) {
        debug_assert_eq!(temp_names.clone().count(), read_temps.len());
        let hottest_temp = read_temps.iter().flatten().copied().max_by(f64::total_cmp);
        for (temp_name, read_temp) in temp_names.zip(read_temps) {
            let temp = read_temp.or(hottest_temp).or_else(|| {
                last_known_temps
                    .iter()
                    .find(|temp_status| temp_status.name == temp_name)
                    .map(|temp_status| temp_status.temp)
            });
            // No reading and nothing known before, which only happens at initialization.
            if let Some(temp) = temp {
                on_temp(temp_name, temp);
            }
        }
    }

    /// The watts to report for a power channel this poll.
    ///
    /// Every status carries every channel the device has, so a failed counter read, or a
    /// processor with no counter, reports 0 rather than leaving the channel out. After
    /// initialization `use_cached_value_if_zero` swaps that 0 for the last reading. A failed read
    /// leaves the stored count alone, so the next good read's delta is not skewed by the gap.
    fn power_watts_or_zero(&self, cpu_id: PhysicalID, joule_count: Option<f64>) -> Watts {
        joule_count
            .and_then(|joule_count| self.power_watts_since_last_tick(cpu_id, joule_count))
            .unwrap_or(0.0)
    }

    /// The watts a power channel has drawn since the last tick.
    ///
    /// Returns `None` when this processor has no energy counter, so there is no previous count to
    /// take a delta from. Every device that carries a power channel is seeded with a counter at
    /// initialization, so this is a guard and not an expected path.
    fn power_watts_since_last_tick(&self, cpu_id: PhysicalID, joule_count: f64) -> Option<Watts> {
        let previous_joule_count = self.energy_counters.get(&cpu_id)?.replace(joule_count);
        Some(power_cap::calculate_power_watts(
            joule_count,
            previous_joule_count,
            self.poll_rate,
        ))
    }

    /// CPU power should rarely be 0, but it looks like the energy counter is either not
    /// consistently updated or is regularly reset, and so sometimes it is 0. For that case, we
    /// will reuse the preload-cached value.
    ///
    /// The device initialization request will return 0, but we can't use a cached value in that case.
    fn use_cached_value_if_zero(
        &self,
        watts: &mut Watts,
        init: bool,
        association: CpuAssociation,
        channel_name: &str,
    ) {
        if *watts < 0.01 && init.not() {
            debug!("CPU counter was measured at 0 watts");
            if let Some(preloaded_status) = self.preloaded_statuses.borrow().get(&association) {
                *watts = preloaded_status
                    .0
                    .iter()
                    .find_map(|channel_status| {
                        channel_status
                            .watts
                            .filter(|_| channel_status.name == channel_name)
                    })
                    .unwrap_or_default();
            }
        }
    }

    /// Refills the package's frequency channels from its cpuinfo frequencies, and its thread
    /// channels from `thread_freqs`.
    ///
    /// Every status carries every channel, so a package cpuinfo has no frequency for this poll
    /// reports 0 MHz. That only happens with every processor of the package offline, where 0 is
    /// the true value. A thread taken offline since startup reports 0 MHz the same way.
    fn refill_freqs(
        driver: &HwmonDriverInfo,
        freqs: Option<&CpuFreqs>,
        thread_freqs: &[Option<Mhz>],
        refill: &mut StatusRefill,
    ) {
        debug_assert!(thread_freqs.len() <= MAX_LOGICAL_CPUS);
        for channel in &driver.channels {
            if channel.hwmon_type != HwmonChannelType::Freq {
                continue;
            }
            let freq = match thread_processor_id(&channel.name) {
                Some(processor_id) => thread_freqs.get(processor_id).copied().flatten(),
                None => freqs.and_then(|freqs| Self::freq_named(freqs, &channel.name)),
            }
            .unwrap_or(0);
            let sample = ChannelSample {
                freq: Some(freq),
                ..Default::default()
            };
            refill.channel(&channel.name, sample);
        }
    }

    async fn get_potential_cpu_paths(identity: &IdentityReader) -> Vec<(String, PathBuf)> {
        let mut potential_cpu_paths = Vec::new();
        for path in devices::find_all_hwmon_device_paths() {
            let Ok(device_name) = devices::get_device_name(&path, identity).await else {
                identity::log_skipped(&"a hwmon device", &path);
                continue;
            };
            if CPU_DEVICE_NAMES_ORDERED.contains(&device_name.as_str()) {
                potential_cpu_paths.push((device_name, path));
            }
        }
        potential_cpu_paths
    }

    async fn init_hwmon_cpu_devices(
        &mut self,
        potential_cpu_paths: Vec<(String, PathBuf)>,
        identity: &IdentityReader,
    ) -> HashMap<CpuAssociation, HwmonDriverInfo> {
        let mut hwmon_devices = HashMap::new();
        let num_of_cpus = self.topology.package_count();
        let mut cpu_freqs = self.collect_freq().await;
        if cpu_freqs.is_empty() {
            // should warn for multi-cpus, but info otherwise
            let lvl = if num_of_cpus > 1 {
                log::Level::Warn
            } else {
                log::Level::Info
            };
            log!(lvl, "No CPU frequencies found in cpuinfo");
        }
        for cpu_device_name in CPU_DEVICE_NAMES_ORDERED {
            let Ok(census) =
                Self::driver_census(cpu_device_name, &potential_cpu_paths, identity).await
            else {
                identity::log_driver_skipped(cpu_device_name, "which die each CPU is on");
                continue;
            };
            if census.all_zones_online.not() {
                info!(
                    "A {cpu_device_name} zone has no online CPU, so its CPU devices are matched by \
                    zone id alone. Census: {census:?}"
                );
            }
            for (device_name, path) in &potential_cpu_paths {
                if device_name != cpu_device_name {
                    continue;
                }
                let Some(association) =
                    self.associate_cpu_device(device_name, path, census, &hwmon_devices)
                else {
                    continue;
                };
                let Some((hwmon_driver_info, per_thread_freq)) = self
                    .init_cpu_device(device_name, path, association, &mut cpu_freqs, identity)
                    .await
                else {
                    continue;
                };
                if let Some(per_thread_freq) = per_thread_freq {
                    self.per_thread_freq_states
                        .insert(association, per_thread_freq);
                }
                hwmon_devices.insert(association, hwmon_driver_info);
            }
            // Checked once the driver's devices are all seen, so a multi-die package's later dies
            // are registered even after every processor has its socket. A lower priority driver
            // is only consulted for processors still unmatched.
            if association::unmatched_physical_ids(&self.topology, hwmon_devices.keys().copied())
                .is_empty()
            {
                break;
            }
        }
        hwmon_devices
    }

    /// Ties a CPU hwmon device to a processor, or returns `None` when it is to be skipped.
    fn associate_cpu_device(
        &self,
        device_name: &str,
        path: &Path,
        census: DriverCensus,
        registered: &HashMap<CpuAssociation, HwmonDriverInfo>,
    ) -> Option<CpuAssociation> {
        let driver = CpuDriver::of(device_name);
        let zone_id = Self::driver_zone_id(driver, path);
        let Some(association) = association::associate(&self.topology, driver, zone_id, census)
        else {
            info!(
                "Could not tie {device_name} at {} to a physical processor. Skipping device.",
                path.display()
            );
            return None;
        };
        if registered.contains_key(&association) {
            // Expected for the later dies of a single package, which all resolve to its one
            // socket, so this is not worth an info line on every start.
            debug!(
                "A CPU device is already registered for {association:?}. \
                Skipping {device_name} at {}.",
                path.display()
            );
            return None;
        }
        if association.is_socket().not() {
            // Temps are what a cooling app needs, so they are kept. Load, frequency and power
            // are keyed by physical id and belong to the processor's own device, so they are
            // left off rather than guessed or shown twice.
            info!(
                "{device_name} at {} is not a processor's own device. Its temps are shown on \
                their own, without processor load, frequency or power.",
                path.display()
            );
        }
        Some(association)
    }

    /// Builds the hwmon driver info for an associated CPU device, with its `per_thread_freq`
    /// state, or returns `None` when the device cannot be numbered or named, or the user disabled
    /// it.
    async fn init_cpu_device(
        &self,
        device_name: &str,
        path: &Path,
        association: CpuAssociation,
        cpu_freqs: &mut HashMap<PhysicalID, CpuFreqs>,
        identity: &IdentityReader,
    ) -> Option<(HwmonDriverInfo, Option<bool>)> {
        let Some(type_index) = association::device_type_index(&self.topology, association) else {
            error!(
                "No device number left for {association:?}. Skipping {device_name} at {}.",
                path.display()
            );
            return None;
        };
        // cpu_info is set first, filling in model names:
        let Some(cpu_name) = self.topology.model_name(association.physical_id()) else {
            error!("No CPU model name found. Skipping {device_name} device.");
            return None;
        };
        let device_uid = Device::create_uid_from(&cpu_name, DeviceType::CPU, type_index, None);
        let cc_device_setting = self
            .config
            .get_cc_settings_for_device(&device_uid)
            .unwrap_or(None);
        if cc_device_setting.is_some() && cc_device_setting.as_ref().unwrap().disable {
            info!("Skipping disabled device: {cpu_name} with UID: {device_uid}");
            return None;
        }
        // Before any value read, so detection is isolated too.
        let io =
            DeviceIo::isolated_or_inline(device_name, device_io::reply_timeout_from(&self.config));
        let (channels, per_thread_freq) = self
            .init_channels(
                path,
                association,
                cpu_freqs,
                &io,
                cc_device_setting.as_ref(),
            )
            .await;
        let Ok(mut channels) = self
            .retain_visible_channels(channels, cc_device_setting.as_ref(), path, identity)
            .await
        else {
            identity::log_skipped(&device_name, path);
            return None;
        };
        // Detection is done with this device's channel set, so the per-tick pass can address the
        // worker's table by slot from here on.
        if let Err(err) =
            install_read_registry_where(path, None, &mut channels, &io, Self::reads_sysfs).await
        {
            error!("Could not install the read table for {cpu_name}: {err}");
        }
        let Ok((model, u_id)) = Self::read_model_and_id(path, device_name, identity).await else {
            identity::log_skipped(&device_name, path);
            return None;
        };
        let driver = HwmonDriverInfo {
            name: device_name.to_owned(),
            path: path.to_path_buf(),
            model,
            u_id,
            channels,
            io,
            ..Default::default()
        };
        Some((driver, per_thread_freq))
    }

    /// Every channel of a CPU device before the user's hidden ones are dropped, with its
    /// `per_thread_freq` state. Load, frequencies, power and threads only exist on a device tied
    /// to a package.
    async fn init_channels(
        &self,
        path: &Path,
        association: CpuAssociation,
        cpu_freqs: &mut HashMap<PhysicalID, CpuFreqs>,
        io: &DeviceIo,
        cc_device_setting: Option<&CCDeviceSettings>,
    ) -> (Vec<HwmonChannelInfo>, Option<bool>) {
        let mut channels = Vec::new();
        match Self::init_cpu_temp(path, io).await {
            Ok(temps) => channels.extend(temps),
            Err(err) => error!("Error initializing CPU Temps: {err}"),
        }
        let Some(physical_id) = association.physical_id() else {
            return (channels, None);
        };
        // Taken before the socket channels consume the package's entry.
        let has_cpuinfo_freq = cpu_freqs.contains_key(&physical_id);
        channels.extend(self.init_socket_channels(physical_id, cpu_freqs, io).await);
        if has_cpuinfo_freq.not() {
            return (channels, None);
        }
        let enabled = cc_device_setting.is_some_and(|setting| setting.extensions.per_thread_freq);
        let per_thread_freq = self.add_thread_freqs(physical_id, enabled, &mut channels);
        let thread_channel_count = || {
            channels
                .iter()
                .filter(|channel| thread_processor_id(&channel.name).is_some())
                .count()
        };
        assert!(thread_channel_count() <= MAX_NAMES);
        assert!(per_thread_freq == Some(true) || thread_channel_count() == 0);
        (channels, per_thread_freq)
    }

    /// Adds a frequency channel for each of the package's threads when `enabled`, and returns
    /// the device's `per_thread_freq` state.
    ///
    /// `None` when the package cannot show them: Apple Silicon reads clusters, not cpuinfo, and
    /// a package with more threads than fit the device's channel limit beside `channels` would
    /// have names refused by its history.
    fn add_thread_freqs(
        &self,
        physical_id: PhysicalID,
        enabled: bool,
        channels: &mut Vec<HwmonChannelInfo>,
    ) -> Option<bool> {
        if self.apple_silicon.is_some() {
            return None;
        }
        let threads = self.topology.package_threads(physical_id);
        if threads.is_empty() {
            return None;
        }
        // Temps have a limit of their own.
        let other_channel_count = channels
            .iter()
            .filter(|channel| channel.hwmon_type != HwmonChannelType::Temp)
            .count();
        if threads.len() + other_channel_count > MAX_NAMES {
            info!(
                "Physical processor {physical_id} has {} threads, more than a CPU device can \
                record beside its other channels, so it offers no per-thread frequencies.",
                threads.len()
            );
            return None;
        }
        if enabled {
            channels.extend(threads.iter().map(thread_freq_channel));
        }
        assert!(
            channels
                .iter()
                .filter(|channel| channel.hwmon_type != HwmonChannelType::Temp)
                .count()
                <= MAX_NAMES
        );
        Some(enabled)
    }

    /// Sizes the per-poll thread buffer to the highest processor id a thread channel names, so a
    /// poll fills it in place. Left empty without thread channels, which skips the thread parse.
    fn size_thread_freqs<'a>(&self, drivers: impl Iterator<Item = &'a HwmonDriverInfo>) {
        let len = drivers
            .flat_map(|driver| &driver.channels)
            .filter(|channel| channel.hwmon_type == HwmonChannelType::Freq)
            .filter_map(|channel| thread_processor_id(&channel.name))
            .max()
            .map_or(0, |processor_id| processor_id + 1);
        // The topology only lists processors below the bound.
        assert!(len <= MAX_LOGICAL_CPUS);
        *self.thread_freqs.borrow_mut() = vec![None; len].into_boxed_slice();
    }

    /// Whether a CPU channel is read from its hwmon device. Frequencies come from cpuinfo, so a
    /// slot for them would only register a `freqN_input` that does not exist.
    fn reads_sysfs(channel: &HwmonChannelInfo) -> bool {
        channel.hwmon_type != HwmonChannelType::Freq
    }

    /// The CPU device of an Apple Silicon machine, which has no CPU hwmon device to build one
    /// from. None on any other machine, and when the user disabled the device.
    async fn init_apple_silicon_cpu_device(&self) -> Option<HwmonDriverInfo> {
        let apple_silicon = self.apple_silicon.as_ref()?;
        let cluster_channels = apple_silicon.cluster_channels();
        let association = CpuAssociation::Socket(apple_silicon::PACKAGE);
        let type_index = association::device_type_index(&self.topology, association)?;
        let cpu_name = self.topology.model_name(association.physical_id())?;
        let device_uid = Device::create_uid_from(&cpu_name, DeviceType::CPU, type_index, None);
        let cc_device_setting = self
            .config
            .get_cc_settings_for_device(&device_uid)
            .unwrap_or(None);
        if cc_device_setting.is_some_and(|setting| setting.disable) {
            info!("Skipping disabled device: {cpu_name} with UID: {device_uid}");
            return None;
        }
        let mut cpu_freqs = self.collect_freq().await;
        let mut channels = self
            .init_socket_channels(apple_silicon::PACKAGE, &mut cpu_freqs, apple_silicon.io())
            .await;
        channels.extend(cluster_channels);
        Some(HwmonDriverInfo {
            name: apple_silicon::DRIVER_NAME.to_owned(),
            path: PathBuf::from(apple_silicon::CPU_SYSFS_PATH),
            channels,
            io: apple_silicon.io().clone(),
            ..Default::default()
        })
    }

    /// Seeds a processor's energy counter with a real reading, which `request_status` needs
    /// before it can take a delta. A failed initial read seeds 0, so the next good read still
    /// produces a valid forward delta.
    async fn seed_energy_counter(&mut self, physical_id: PhysicalID, driver: &HwmonDriverInfo) {
        for channel in driver.channels.iter().filter(|channel| {
            channel.hwmon_type == HwmonChannelType::PowerCap && channel.number == physical_id
        }) {
            let joule_count = power_cap::extract_power_joule_counter(&driver.io, channel)
                .await
                .unwrap_or(0.0);
            self.energy_counters
                .insert(physical_id, Cell::new(joule_count));
        }
    }

    /// The device's model, from its own attribute or its PCI ids, and its identifier.
    async fn read_model_and_id(
        path: &Path,
        device_name: &str,
        identity: &IdentityReader,
    ) -> Result<(Option<String>, UID), Stalled> {
        let pci_device_names = devices::get_device_pci_names(path, identity).await?;
        let model = devices::get_device_model_name(path, identity)
            .await?
            .or_else(|| {
                pci_device_names.and_then(|names| names.subdevice_name.or(names.device_name))
            });
        let u_id = devices::get_device_unique_id(path, device_name, identity).await?;
        Ok((model, u_id))
    }

    /// For display only, read once the device is accepted: a stalled read leaves out its entry.
    async fn get_driver_locations(base_path: &Path, identity: &IdentityReader) -> Vec<String> {
        let hwmon_path = base_path.to_str().unwrap_or_default().to_owned();
        let device_path = devices::get_static_device_path_str(base_path);
        let mut locations = vec![hwmon_path, device_path.unwrap_or_default()];
        if let Ok(Some(mod_alias)) = devices::get_device_mod_alias(base_path, identity).await {
            locations.push(mod_alias);
        }
        locations
    }

    /// The kernel driver behind a CPU device, as its device info shows it.
    async fn driver_info(driver: &HwmonDriverInfo, identity: &IdentityReader) -> DriverInfo {
        if driver.name == apple_silicon::DRIVER_NAME {
            DriverInfo {
                drv_type: DriverType::Kernel,
                name: apple_silicon::scaling_driver(&driver.io).await,
                version: sysinfo::System::kernel_version().ok(),
                locations: vec![driver.path.display().to_string()],
            }
        } else {
            DriverInfo {
                drv_type: DriverType::Kernel,
                name: devices::get_device_driver_name(&driver.path),
                version: sysinfo::System::kernel_version().ok(),
                locations: Self::get_driver_locations(&driver.path, identity).await,
            }
        }
    }
}

#[async_trait(?Send)]
impl Repository for CpuRepo {
    fn device_type(&self) -> DeviceType {
        DeviceType::CPU
    }

    #[allow(clippy::too_many_lines)]
    async fn initialize_devices(&mut self) -> Result<()> {
        debug!("Starting Device Initialization");
        let start_initialization = Instant::now();
        self.poll_rate = self.config.get_settings()?.poll_rate;
        self.set_topology(CPUINFO_PATH.as_ref()).await?;
        // The first load status is read during initialization, so it needs a sample already.
        self.sample_cpu_load().await;
        // Dropped at the end of init, which ends its thread.
        let identity =
            IdentityReader::start("cpu-init", device_io::reply_timeout_from(&self.config));
        let potential_cpu_paths = Self::get_potential_cpu_paths(&identity).await;

        let num_of_cpus = self.topology.package_count();
        let mut hwmon_devices = self
            .init_hwmon_cpu_devices(potential_cpu_paths, &identity)
            .await;
        if hwmon_devices.is_empty() {
            if let Some(driver) = self.init_apple_silicon_cpu_device().await {
                hwmon_devices.insert(CpuAssociation::Socket(apple_silicon::PACKAGE), driver);
            }
        }
        if hwmon_devices.is_empty() {
            info!("No CPU specific HWMON devices found.");
        } else {
            let missing_ids =
                association::unmatched_physical_ids(&self.topology, hwmon_devices.keys().copied());
            if missing_ids.is_empty().not() {
                // Load, frequency and power are only shown on a device tied to its processor, so
                // these processors have none. Any temps are kept under their driver zone. There
                // is nothing for the user to act on.
                info!(
                    "No CPU HWMON device is tied to physical processor(s) {missing_ids:?}, so \
                    they show no load, frequency or power. cpuinfo count: {num_of_cpus}, \
                    hwmon devices found: {}",
                    hwmon_devices.len()
                );
            }
        }

        // Before the first status, so it already carries the thread values.
        self.size_thread_freqs(hwmon_devices.values());
        let mut cpu_freqs = self.collect_freq().await;
        // A zone-keyed device has no cpuinfo entry of its own. The name has to be resolved the
        // same way it was when the device was built, or every such device would be dropped here.
        for (association, driver) in hwmon_devices {
            let Some(cpu_name) = self.topology.model_name(association.physical_id()) else {
                error!("No CPU model name for {association:?}. Skipping device.");
                continue;
            };
            let Some(type_index) = association::device_type_index(&self.topology, association)
            else {
                error!("No device number left for {association:?}. Skipping device.");
                continue;
            };
            // Derived when the device was built, so a stall here is the device going quiet since.
            // Read before anything is stored for the device, so skipping it leaves nothing behind.
            let Ok(chip) = chip_name::derive(&driver.path, &identity).await else {
                identity::log_skipped(&driver.name, &driver.path);
                continue;
            };
            // Only a processor's own device has a package power channel, and the counter is per
            // processor, so a zone-keyed device seeds nothing.
            if let Some(physical_id) = association.physical_id() {
                self.seed_energy_counter(physical_id, &driver).await;
            }
            let (channels, temps) = self
                .request_status(association, &driver, &mut cpu_freqs, true)
                .await;
            self.preloaded_statuses
                .borrow_mut()
                .insert(association, (channels.clone(), temps.clone()));
            let temp_infos = driver
                .channels
                .iter()
                .filter(|channel| channel.hwmon_type == HwmonChannelType::Temp)
                .map(|channel| {
                    (
                        channel.name.clone(),
                        TempInfo {
                            label: self.resolve_temp_label(chip.as_ref(), channel),
                            number: channel.number,
                        },
                    )
                })
                .collect();
            let mut channel_infos = HashMap::new();
            for channel in &driver.channels {
                match channel.hwmon_type {
                    HwmonChannelType::Load
                    | HwmonChannelType::Freq
                    | HwmonChannelType::PowerCap => {
                        channel_infos.insert(
                            channel.name.clone(),
                            ChannelInfo {
                                label: channel.label.clone(),
                                kind: ChannelKind::InfoOnly,
                            },
                        );
                    }
                    _ => (),
                }
            }
            let mut device = Device::new(
                cpu_name,
                DeviceType::CPU,
                type_index,
                None,
                DeviceInfo {
                    channels: channel_infos,
                    temps: temp_infos,
                    temp_max: 100,
                    per_thread_freq: self.per_thread_freq_states.get(&association).copied(),
                    details: self.topology.details(association.physical_id()),
                    driver_info: Self::driver_info(&driver, &identity).await,
                    ..Default::default()
                },
                None,
                self.poll_rate,
            );
            let status = Status {
                temps,
                channels,
                ..Default::default()
            };
            device.initialize_status_history_with(status, self.poll_rate);
            self.devices.insert(
                device.uid.clone(),
                CpuDevice {
                    association,
                    type_index,
                    device: Rc::new(RefCell::new(device)),
                    driver: Rc::new(driver),
                },
            );
        }

        let mut init_devices = HashMap::new();
        for (uid, cpu_device) in &self.devices {
            init_devices.insert(
                uid.clone(),
                (
                    cpu_device.device.borrow().clone(),
                    cpu_device.driver.clone(),
                ),
            );
        }
        if log::max_level() == log::LevelFilter::Debug {
            info!("Initialized CPU Devices: {init_devices:?}");
        } else {
            info!(
                "Initialized CPU Devices: {}",
                device_summary::summarize_devices(init_devices.values().map(|(device, _)| device))
            );
        }
        trace!(
            "Time taken to initialize all CPU devices: {:?}",
            start_initialization.elapsed()
        );
        debug!("CPU Repository initialized");
        Ok(())
    }

    async fn devices(&self) -> DeviceList {
        self.devices
            .values()
            .map(|cpu_device| cpu_device.device.clone())
            .collect()
    }

    async fn preload_statuses(self: Rc<Self>) {
        let start_update = Instant::now();
        // Taken out, since the reads below await.
        let mut cpu_freqs = self.poll_freqs.take();
        self.collect_freq_into(&mut cpu_freqs).await;
        self.sample_cpu_load().await;
        join_all(self.devices.values().map(|cpu_device| {
            let association = cpu_device.association;
            let freqs = association
                .physical_id()
                .and_then(|physical_id| cpu_freqs.get(&physical_id));
            let self = &self;
            async move {
                let read_started = Instant::now();
                self.preload_status(association, &cpu_device.driver, freqs)
                    .await;
                let device = cpu_device.device.borrow();
                device.poll_time.record(read_started.elapsed());
            }
        }))
        .await;
        self.poll_freqs.replace(cpu_freqs);
        trace!(
            "STATUS PRELOAD Time taken for all CPU devices: {:?}",
            start_update.elapsed()
        );
    }

    fn update_statuses(&self, timestamp: DateTime<Local>) -> Result<()> {
        self.store_preloaded_statuses(timestamp);
        Ok(())
    }

    fn unreachable_devices(&self) -> Vec<UnreachableRef> {
        let mut out = Vec::new();
        for (device_uid, cpu_device) in &self.devices {
            let DeviceHealth::Unreachable {
                consecutive_timeouts,
            } = cpu_device.driver.io.health()
            else {
                continue;
            };
            out.push(UnreachableRef {
                device_uid: device_uid.clone(),
                device_name: cpu_device.driver.name.clone(),
                consecutive_timeouts,
            });
        }
        out
    }

    async fn channel_attributes(
        &self,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<Vec<ChannelAttribute>> {
        let cpu_device = self
            .devices
            .get(device_uid)
            .ok_or_else(|| anyhow!("Device UID not found! {device_uid}"))?;
        let driver = &cpu_device.driver;
        let Some(channel) = driver.channels.iter().find(|c| c.name == channel_name) else {
            return Ok(Vec::new());
        };
        debug_assert_eq!(channel.name, channel_name);
        if driver.io.is_unreachable() {
            return Err(anyhow!(
                "CPU sensor device {} is not responding",
                driver.name
            ));
        }
        // No permit to take: this repository has none. Its reads go through the same device IO.
        let attributes = attributes::read_channel_attributes(driver, channel).await;
        debug_assert!(attributes.len() <= MAX_CHANNEL_ATTRIBUTES);
        Ok(attributes)
    }

    async fn shutdown(&self) -> Result<()> {
        info!("CPU Repository shutdown");
        Ok(())
    }

    async fn apply_setting_reset(&self, _device_uid: &UID, _channel_name: &str) -> Result<()> {
        Ok(())
    }

    async fn apply_setting_manual_control(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings is not supported for CPU devices".to_string(),
        }
        .into())
    }

    async fn apply_setting_speed_fixed(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _speed_fixed: u8,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings is not supported for CPU devices".to_string(),
        }
        .into())
    }

    async fn apply_setting_speed_profile(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _temp_source: &TempSource,
        _speed_profile: &[(f64, u8)],
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings is not supported for CPU devices".to_string(),
        }
        .into())
    }

    async fn apply_setting_lighting(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _lighting: &LightingSettings,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings is not supported for CPU devices".to_string(),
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
            msg: "Applying settings is not supported for CPU devices".to_string(),
        }
        .into())
    }

    async fn apply_setting_pwm_mode(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _pwm_mode: u8,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings is not supported for CPU devices".to_string(),
        }
        .into())
    }

    async fn reinitialize_devices(&self) {
        error!("Reinitializing Devices is not supported for this Repository");
    }
}

/// A thread's frequency channel, named by its processor id and labelled with its core.
fn thread_freq_channel(thread: &PackageThread) -> HwmonChannelInfo {
    let name = format!("{CPU_FREQ_THREAD_PREFIX}{}", thread.processor_id);
    let label = thread.core_id.map_or_else(
        || name.clone(),
        |core_id| format!("{name} (Core {core_id})"),
    );
    HwmonChannelInfo {
        hwmon_type: HwmonChannelType::Freq,
        // Unused: cpuinfo feeds the channel, so no file is named by it.
        number: 0,
        name,
        label: Some(label),
        ..Default::default()
    }
}

/// The processor id a thread frequency channel's name ends with. `None` for any other channel.
fn thread_processor_id(channel_name: &str) -> Option<usize> {
    channel_name
        .strip_prefix(CPU_FREQ_THREAD_PREFIX)?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "gated-tests")]
    use crate::cc_fs;
    #[cfg(feature = "gated-tests")]
    use crate::config::Config;
    #[cfg(feature = "gated-tests")]
    use crate::device::ChannelStatus;
    use crate::device::Mhz;
    use crate::device::{StatusRefill, TempStatus};
    #[cfg(feature = "gated-tests")]
    use crate::overrides::OverridesController;
    #[cfg(feature = "gated-tests")]
    use crate::repositories::cpu::apple_silicon::AppleSilicon;
    #[cfg(feature = "gated-tests")]
    use crate::repositories::cpu::association::CpuAssociation;
    #[cfg(feature = "gated-tests")]
    use crate::repositories::cpu::cpu_repo::SINGLE_CPU_LOAD_NAME;
    use crate::repositories::cpu::cpu_repo::{
        thread_freq_channel, thread_processor_id, CpuRepo, PACKAGE_FREQ_CHANNEL_COUNT,
    };
    #[cfg(feature = "gated-tests")]
    use crate::repositories::cpu::fixtures;
    #[cfg(feature = "gated-tests")]
    use crate::repositories::cpu::percent::CpuPercent;
    #[cfg(feature = "gated-tests")]
    use crate::repositories::cpu::topology::CpuTopology;
    use crate::repositories::cpu::topology::{CpuFreqs, PackageThread, PhysicalID};
    use crate::repositories::hwmon::hwmon_repo::{
        HwmonChannelInfo, HwmonChannelType, HwmonDriverInfo,
    };
    #[cfg(feature = "gated-tests")]
    use serial_test::serial;
    #[cfg(feature = "gated-tests")]
    use std::cell::Cell;
    use std::collections::HashMap;
    #[cfg(feature = "gated-tests")]
    use std::rc::Rc;

    /// A repository holding what the given cpuinfo says, which is all these tests need of it.
    /// No temp file and no cpuinfo read: the parsing itself is covered in `topology`.
    #[cfg(feature = "gated-tests")]
    fn repo_from_cpuinfo(cpu_info_data: &str) -> CpuRepo {
        let test_config = Rc::new(Config::init_default_config().unwrap());
        let mut cpu_repo =
            CpuRepo::new(test_config, Rc::new(OverridesController::empty())).unwrap();
        cpu_repo.topology = CpuTopology::parse(cpu_info_data).unwrap();
        cpu_repo
    }

    /// Goal: only frequency channels are kept out of the read table, since cpuinfo feeds them.
    /// Method: one channel of each kind a CPU device can have.
    #[test]
    fn only_cpu_frequencies_skip_the_read_table() {
        for (hwmon_type, reads_sysfs) in [
            (HwmonChannelType::Temp, true),
            (HwmonChannelType::Load, true),
            (HwmonChannelType::PowerCap, true),
            (HwmonChannelType::Freq, false),
        ] {
            let channel = HwmonChannelInfo {
                hwmon_type,
                ..Default::default()
            };
            assert_eq!(CpuRepo::reads_sysfs(&channel), reads_sysfs);
        }
    }

    /// Goal: a thread channel is named by its kernel processor id and labelled with its core,
    /// or by its name alone when cpuinfo names no core. Method: a thread of each kind.
    #[test]
    fn thread_freq_channels_are_named_by_processor_and_labelled_by_core() {
        let with_core = thread_freq_channel(&PackageThread {
            processor_id: 17,
            core_id: Some(1),
        });
        assert_eq!(with_core.hwmon_type, HwmonChannelType::Freq);
        assert_eq!(with_core.name, "CPU Freq Thread 17");
        assert_eq!(
            with_core.label.as_deref(),
            Some("CPU Freq Thread 17 (Core 1)")
        );

        let without_core = thread_freq_channel(&PackageThread {
            processor_id: 3,
            core_id: None,
        });
        assert_eq!(without_core.label.as_deref(), Some("CPU Freq Thread 3"));
    }

    /// Goal: only a thread channel's name yields a processor id, so package and Apple cluster
    /// channels are never read from the thread buffer. Method: each kind of frequency name.
    #[test]
    fn only_thread_channels_name_a_processor() {
        assert_eq!(thread_processor_id("CPU Freq Thread 0"), Some(0));
        assert_eq!(thread_processor_id("CPU Freq Thread 2047"), Some(2047));
        assert_eq!(thread_processor_id("CPU Freq Avg"), None);
        assert_eq!(thread_processor_id("CPU Freq Performance Cluster 1"), None);
        assert_eq!(thread_processor_id("CPU Freq Thread x"), None);
    }

    /// Goal: thread channels take their own processor's value, a thread missing from this poll
    /// reports 0 MHz, and every channel is in every status in channel order. Method: package and
    /// thread channels refilled from a poll with every thread, then one with thread 3 offline,
    /// and a thread past the buffer.
    #[test]
    fn thread_freqs_are_refilled_by_processor_id() {
        let freq_channel = |name: &str| HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Freq,
            name: name.to_owned(),
            ..Default::default()
        };
        let driver = HwmonDriverInfo {
            channels: vec![
                freq_channel("CPU Freq Avg"),
                freq_channel("CPU Freq Thread 0"),
                freq_channel("CPU Freq Thread 3"),
                freq_channel("CPU Freq Thread 9"),
            ],
            ..Default::default()
        };
        let package = CpuFreqs {
            min: 600,
            max: 5000,
            avg: 2800,
        };
        let refilled = |thread_freqs: &[Option<Mhz>]| {
            let mut channels = Vec::new();
            let mut temps = Vec::new();
            CpuRepo::refill_freqs(
                &driver,
                Some(&package),
                thread_freqs,
                &mut StatusRefill::new(&mut channels, &mut temps),
            );
            channels
        };

        let online = refilled(&[Some(600), None, None, Some(5000)]);
        let freqs: Vec<Option<u32>> = online.iter().map(|status| status.freq).collect();
        assert_eq!(freqs, vec![Some(2800), Some(600), Some(5000), Some(0)]);

        let offline = refilled(&[Some(600), None, None, None]);
        let names: Vec<&str> = offline.iter().map(|status| status.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "CPU Freq Avg",
                "CPU Freq Thread 0",
                "CPU Freq Thread 3",
                "CPU Freq Thread 9"
            ]
        );
        assert_eq!(offline[2].freq, Some(0));
    }

    /// Goal: a package's frequency channels are numbered within its device, so any physical id
    /// builds them, and a package with no frequency builds none. Method: the lowest physical id,
    /// the first one that overflowed the old `physical_id * 64` numbering, and the highest.
    #[test]
    fn freq_channels_are_numbered_within_the_device() {
        for physical_id in [0, 4, PhysicalID::MAX] {
            let mut cpu_freqs = HashMap::from([(physical_id, CpuFreqs::default())]);
            let channels = CpuRepo::init_cpu_freq(physical_id, &mut cpu_freqs).unwrap();
            let numbers: Vec<u8> = channels.iter().map(|channel| channel.number).collect();
            assert_eq!(numbers, vec![0, 1, 2]);
            assert_eq!(channels.len(), usize::from(PACKAGE_FREQ_CHANNEL_COUNT));
        }
        assert!(CpuRepo::init_cpu_freq(1, &mut HashMap::new()).is_err());
    }

    /// Goal: a package gets a load channel only if it had a load reading at initialization, and
    /// once it has one the channel is in every status, even in a poll with no reading, since the
    /// rest of the app expects each timestamp to carry the same metrics. Method: the dual Xeon
    /// repo with a sample covering only package 0, as when package 1 is offline.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn test_load_is_reported_in_every_poll() {
        cc_fs::test_runtime(async {
            // given:
            let cpu_repo = repo_from_cpuinfo(fixtures::INTEL_DOUBLE_CPU);
            cpu_repo.cpu_percent_collector.set_percents(
                (0..16)
                    .step_by(2)
                    .map(|cpu_id| CpuPercent {
                        cpu_id,
                        percent: 50.0,
                    })
                    .collect(),
            );

            // when:
            let package_0 = cpu_repo.package_load(0);
            let package_1 = cpu_repo.package_load(1);

            // then:
            assert_eq!(package_0, 50.0);
            assert_eq!(package_1, 0.0);
            // then: had this been the sample at initialization, only package 0 gets the channel.
            assert!(cpu_repo.init_cpu_load(0).is_some());
            assert!(cpu_repo.init_cpu_load(1).is_none());
        });
    }

    /// Goal: a device is keyed by its association, not by arithmetic on its device number. A zone
    /// device's number used to be turned back into a physical id as `type_index - 1`, which is a
    /// number no processor owns, so nothing keyed by physical id may be reached through it.
    /// Method: a driver carrying a load channel, asked for as a socket and as a zone, with a
    /// cached status planted under the socket that the zone must not reach.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn test_status_is_keyed_by_association_not_device_number() {
        cc_fs::test_runtime(async {
            // given: package 0 fully loaded, and a driver with a load channel.
            let cpu_repo = repo_from_cpuinfo(fixtures::INTEL_DOUBLE_CPU);
            cpu_repo.cpu_percent_collector.set_percents(
                (0..16)
                    .map(|cpu_id| CpuPercent {
                        cpu_id,
                        percent: 50.0,
                    })
                    .collect(),
            );
            let driver = HwmonDriverInfo {
                channels: vec![HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Load,
                    number: 0,
                    name: SINGLE_CPU_LOAD_NAME.to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let mut freqs = HashMap::new();

            // when: the processor's own device.
            let (channels, _) = cpu_repo
                .request_status(CpuAssociation::Socket(0), &driver, &mut freqs, false)
                .await;

            // then: it reports the load of the processor it is tied to.
            assert_eq!(channels.len(), 1);
            assert_eq!(channels[0].duty, Some(50.0));

            // when: a zone device numbered so that the old `type_index - 1` would land on
            // physical id 0.
            let (channels, _) = cpu_repo
                .request_status(CpuAssociation::Zone(0), &driver, &mut freqs, false)
                .await;

            // then: nothing keyed by physical id is reported for it, not even a 0.
            assert!(channels.is_empty());
        });
    }

    fn temp(name: &str, temp: f64) -> TempStatus {
        TempStatus {
            name: name.to_owned(),
            temp,
        }
    }

    /// Goal: a poll reads into the spare buffers while last tick's status stays readable, then
    /// the two swap. So a poll reading the same temps as the one before last keeps every name,
    /// and a poll that reads nothing still keeps the last known temps. Method: a zone device with
    /// two temps on a temp dir through three polls, checking the first poll's buffers become the
    /// spare and then the status again, then a fourth poll with every temp unreadable.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_poll_swaps_its_status_with_last_ticks() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let write = |file: &str, value: &str| std::fs::write(dir.path().join(file), value);
            write("temp1_input", "40000").unwrap();
            write("temp2_input", "50000").unwrap();
            let temp_channel = |number: u8| HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Temp,
                number,
                name: format!("temp{number}"),
                ..Default::default()
            };
            let driver = HwmonDriverInfo {
                name: "k10temp".to_string(),
                path: dir.path().to_path_buf(),
                channels: vec![temp_channel(1), temp_channel(2)],
                ..Default::default()
            }
            .with_read_registry()
            .await;
            let cpu_repo = repo_from_cpuinfo(fixtures::INTEL_DOUBLE_CPU);
            let zone = CpuAssociation::Zone(0);
            let stored_temps = || cpu_repo.preloaded_statuses.borrow()[&zone].1.clone();
            let name_buffers = || {
                let preloaded = cpu_repo.preloaded_statuses.borrow();
                let names = preloaded[&zone].1.iter().map(|temp| temp.name.as_ptr());
                names.collect::<Vec<_>>()
            };

            cpu_repo.preload_status(zone, &driver, None).await;
            let first_names = name_buffers();
            write("temp1_input", "41000").unwrap();
            cpu_repo.preload_status(zone, &driver, None).await;
            let spare_names: Vec<_> = cpu_repo.spare_statuses.borrow()[&zone]
                .temps
                .iter()
                .map(|temp| temp.name.as_ptr())
                .collect();
            assert_eq!(spare_names, first_names, "the first poll is spare");
            write("temp1_input", "42000").unwrap();
            cpu_repo.preload_status(zone, &driver, None).await;

            assert_eq!(first_names.len(), 2);
            assert_eq!(name_buffers(), first_names);
            let polled = vec![temp("temp1", 42.0), temp("temp2", 50.0)];
            assert_eq!(stored_temps(), polled);
            assert!(cpu_repo.preloaded_statuses.borrow()[&zone].0.is_empty());

            write("temp1_input", "not a temp").unwrap();
            write("temp2_input", "not a temp").unwrap();
            cpu_repo.preload_status(zone, &driver, None).await;
            assert_eq!(
                stored_temps(),
                polled,
                "nothing read keeps the last known temps"
            );
        });
    }

    /// Goal: every temp channel is in every status. An unreadable temp takes the hottest temp
    /// read on the same device, since an offline core is parked on the same die as the rest. With
    /// nothing read at all, as for an Intel package with every core offline, each keeps its last
    /// known value. Method: three channels against each combination of reads and cache.
    #[test]
    fn test_fill_missing_temps() {
        let names = ["temp1", "temp2", "temp3"];
        let last_known = [
            temp("temp1", 70.0),
            temp("temp2", 65.0),
            temp("temp3", 60.0),
        ];

        let fill = |read_temps: &[Option<f64>], last_known: &[TempStatus]| {
            let mut temps = Vec::new();
            CpuRepo::fill_missing_temps(names.into_iter(), read_temps, last_known, |name, t| {
                temps.push(temp(name, t));
            });
            temps
        };

        // then: all read, so nothing is filled and the cache is ignored.
        assert_eq!(
            fill(&[Some(50.0), Some(45.0), Some(40.0)], &last_known),
            vec![
                temp("temp1", 50.0),
                temp("temp2", 45.0),
                temp("temp3", 40.0)
            ]
        );
        // then: an offline core takes the hottest temp read this poll, not its last value or 0.
        assert_eq!(
            fill(&[Some(50.0), None, Some(40.0)], &last_known),
            vec![
                temp("temp1", 50.0),
                temp("temp2", 50.0),
                temp("temp3", 40.0)
            ]
        );
        // then: nothing read, so every temp keeps its last known value.
        assert_eq!(fill(&[None, None, None], &last_known), last_known.to_vec());
        // then: nothing read and nothing known, as at initialization, reports nothing.
        assert!(fill(&[None, None, None], &[]).is_empty());
    }

    /// Goal: a package's frequency channels are in every status, and report 0 MHz in a poll
    /// where cpuinfo has no frequency for it because every processor is offline. Method: a
    /// driver with the three frequency channels, with and without a frequency for package 1.
    #[test]
    fn test_offline_package_reports_zero_mhz() {
        // given:
        let driver = HwmonDriverInfo {
            channels: ["CPU Freq Avg", "CPU Freq Max", "CPU Freq Min"]
                .into_iter()
                .map(|name| HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Freq,
                    name: name.to_owned(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let cpu_freqs = HashMap::from([(
            1,
            CpuFreqs {
                min: 800,
                max: 3000,
                avg: 1900,
            },
        )]);

        let refilled = |freqs: Option<&CpuFreqs>| {
            let mut channels = Vec::new();
            let mut temps = Vec::new();
            CpuRepo::refill_freqs(
                &driver,
                freqs,
                &[],
                &mut StatusRefill::new(&mut channels, &mut temps),
            );
            channels
        };

        // then: online, so the real frequencies are reported.
        let online = refilled(cpu_freqs.get(&1));
        let freqs: Vec<Option<u32>> = online.iter().map(|status| status.freq).collect();
        assert_eq!(freqs, vec![Some(1900), Some(3000), Some(800)]);
        // then: offline, so each channel is still there, at 0 MHz.
        let offline = refilled(None);
        let names: Vec<&str> = offline.iter().map(|status| status.name.as_str()).collect();
        assert_eq!(names, vec!["CPU Freq Avg", "CPU Freq Max", "CPU Freq Min"]);
        assert!(offline.iter().all(|status| status.freq == Some(0)));
    }

    /// Goal: on Apple Silicon the frequency channels are fed by the clusters and never by
    /// cpuinfo, and each cluster channel carries its own clock. Method: a repo holding a fake
    /// cpufreq directory of two clusters, read through the calls a poll makes, with no cpuinfo
    /// file to fall back on.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn test_apple_silicon_frequencies_come_from_its_clusters() {
        cc_fs::test_runtime(async {
            // given:
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            let policies = [
                ("policy0", "2064000", "0 1", "972000"),
                ("policy2", "3228000", "2 3 4 5", "3036000"),
            ];
            for (name, max_khz, cores, current_khz) in policies {
                let dir = base.join(name);
                cc_fs::create_dir_all(&dir).await.unwrap();
                let files = [
                    ("cpuinfo_max_freq", max_khz),
                    ("related_cpus", cores),
                    ("cpuinfo_cur_freq", current_khz),
                ];
                for (file, value) in files {
                    cc_fs::write_string(dir.join(file), format!("{value}\n"))
                        .await
                        .unwrap();
                }
            }
            let io = crate::repositories::hwmon::device_io::DeviceIo::default();
            let apple_silicon = AppleSilicon::find(&base, io).await;
            let mut channels: Vec<HwmonChannelInfo> =
                ["CPU Freq Avg", "CPU Freq Max", "CPU Freq Min"]
                    .into_iter()
                    .map(|name| HwmonChannelInfo {
                        hwmon_type: HwmonChannelType::Freq,
                        name: name.to_owned(),
                        ..Default::default()
                    })
                    .collect();
            channels.extend(apple_silicon.cluster_channels());
            let driver = HwmonDriverInfo {
                channels,
                ..Default::default()
            };
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut cpu_repo =
                CpuRepo::new(test_config, Rc::new(OverridesController::empty())).unwrap();
            cpu_repo.apple_silicon = Some(apple_silicon);

            // when:
            let cpu_freqs = cpu_repo.collect_freq().await;
            let mut statuses = Vec::new();
            let mut temps = Vec::new();
            let mut refill = StatusRefill::new(&mut statuses, &mut temps);
            cpu_repo
                .refill_socket_channels(
                    0,
                    CpuAssociation::Socket(0),
                    &driver,
                    cpu_freqs.get(&0),
                    true,
                    &mut refill,
                )
                .await;
            drop(refill);

            // then:
            let freqs: Vec<(&str, Option<u32>)> = statuses
                .iter()
                .map(|status| (status.name.as_str(), status.freq))
                .collect();
            assert_eq!(
                freqs,
                [
                    ("CPU Freq Avg", Some(2348)),
                    ("CPU Freq Max", Some(3036)),
                    ("CPU Freq Min", Some(972)),
                    ("CPU Freq Efficiency Cluster", Some(972)),
                    ("CPU Freq Performance Cluster", Some(3036)),
                ]
            );
        });
    }

    /// Goal: the power channel is in every status, even when the counter read fails, and the gap
    /// must not skew the next reading. After initialization the reported value is the last one
    /// cached, not 0. Method: a seeded repo with a failed read, a good read after it, and the
    /// cache fallback applied the way `request_status` applies it, at and after initialization.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn test_power_is_reported_in_every_poll() {
        cc_fs::test_runtime(async {
            // given: a seeded counter at 10 joules, a one second poll, and 42 watts cached.
            let mut cpu_repo = repo_from_cpuinfo(fixtures::INTEL_DOUBLE_CPU);
            cpu_repo.poll_rate = 1.0;
            cpu_repo.energy_counters.insert(0, Cell::new(10.0));
            let cached = ChannelStatus {
                name: "CPU Power".to_string(),
                watts: Some(42.0),
                ..Default::default()
            };
            let socket_0 = CpuAssociation::Socket(0);
            cpu_repo
                .preloaded_statuses
                .borrow_mut()
                .insert(socket_0, (vec![cached], Vec::new()));

            // then: a failed read reports 0 and leaves the stored count alone.
            assert_eq!(cpu_repo.power_watts_or_zero(0, None), 0.0);
            assert_eq!(cpu_repo.energy_counters.get(&0).unwrap().get(), 10.0);
            // then: the next good read measures from the count before the gap.
            assert_eq!(cpu_repo.power_watts_or_zero(0, Some(25.0)), 15.0);
            // then: a processor with no counter reports 0 too.
            assert_eq!(cpu_repo.power_watts_or_zero(1, Some(25.0)), 0.0);

            // then: after initialization the 0 becomes the last cached reading.
            let mut watts = 0.0;
            cpu_repo.use_cached_value_if_zero(&mut watts, false, socket_0, "CPU Power");
            assert_eq!(watts, 42.0);
            // then: during initialization there is no cache to use yet, so 0 stands.
            let mut watts = 0.0;
            cpu_repo.use_cached_value_if_zero(&mut watts, true, socket_0, "CPU Power");
            assert_eq!(watts, 0.0);
            // then: a zone device numbered the same as this socket cannot read its cache.
            let mut watts = 0.0;
            cpu_repo.use_cached_value_if_zero(
                &mut watts,
                false,
                CpuAssociation::Zone(0),
                "CPU Power",
            );
            assert_eq!(watts, 0.0);
        });
    }

    /// Goal: a power channel whose processor has no seeded energy counter must not panic, and
    /// must not compute a delta from nothing. Method: a repo with one processor seeded, asked for
    /// that processor and for one it has no counter for.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn test_power_watts_needs_a_seeded_energy_counter() {
        cc_fs::test_runtime(async {
            // given: a seeded counter at 10 joules and a one second poll rate.
            let mut cpu_repo = repo_from_cpuinfo(fixtures::INTEL_DOUBLE_CPU);
            cpu_repo.poll_rate = 1.0;
            cpu_repo.energy_counters.insert(0, Cell::new(10.0));

            // then: the delta against the seeded count becomes watts.
            assert_eq!(cpu_repo.power_watts_since_last_tick(0, 25.0), Some(15.0));
            // then: the counter has advanced, so the next tick measures from there.
            assert_eq!(cpu_repo.power_watts_since_last_tick(0, 30.0), Some(5.0));
            // then: a processor with no counter yields nothing at all, rather than 0 watts.
            assert_eq!(cpu_repo.power_watts_since_last_tick(1, 30.0), None);
        });
    }
}

#[cfg(all(test, feature = "gated-tests"))]
mod per_thread_freq_tests {
    use super::*;
    use crate::repositories::cpu::fixtures;
    use crate::setting::CCChannelSettings;
    use serial_test::serial;

    fn repo_from_cpuinfo(cpu_info_data: &str) -> CpuRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        let mut repo = CpuRepo::new(config, Rc::new(OverridesController::empty())).unwrap();
        repo.topology = CpuTopology::parse(cpu_info_data).unwrap();
        repo
    }

    /// The channels a socket device has before thread channels: a temp, then load, the
    /// package frequencies and power.
    fn socket_channels() -> Vec<HwmonChannelInfo> {
        let channel = |hwmon_type, name: &str| HwmonChannelInfo {
            hwmon_type,
            name: name.to_owned(),
            ..Default::default()
        };
        vec![
            channel(HwmonChannelType::Temp, "temp1"),
            channel(HwmonChannelType::Load, SINGLE_CPU_LOAD_NAME),
            channel(HwmonChannelType::Freq, SINGLE_CPU_FREQ_AVG_NAME),
            channel(HwmonChannelType::Freq, SINGLE_CPU_FREQ_MAX_NAME),
            channel(HwmonChannelType::Freq, SINGLE_CPU_FREQ_MIN_NAME),
            channel(HwmonChannelType::PowerCap, "CPU Power"),
        ]
    }

    /// cpuinfo for one package of `count` threads, each its own core.
    fn package_of(count: usize) -> String {
        let mut cpu_info_data = String::with_capacity(count * 80);
        for processor_id in 0..count {
            cpu_info_data.push_str(&format!(
                "processor\t: {processor_id}\nmodel name\t: Test CPU\n\
                 cpu MHz\t\t: 3000.0\nphysical id\t: 0\ncore id\t\t: {processor_id}\n\n"
            ));
        }
        cpu_info_data
    }

    /// Goal: with the option off the device keeps exactly today's channels and still says it can
    /// show threads; with it on, every online thread gets a channel after the others. Method:
    /// the AMD dump's package, off and then on.
    #[test]
    fn the_option_adds_one_channel_per_thread() {
        let repo = repo_from_cpuinfo(fixtures::AMD_SINGLE_CPU);

        let mut off = socket_channels();
        assert_eq!(repo.add_thread_freqs(0, false, &mut off), Some(false));
        let off_names: Vec<&str> = off.iter().map(|channel| channel.name.as_str()).collect();
        let today = socket_channels();
        let today_names: Vec<&str> = today.iter().map(|channel| channel.name.as_str()).collect();
        assert_eq!(off_names, today_names);

        let mut on = socket_channels();
        assert_eq!(repo.add_thread_freqs(0, true, &mut on), Some(true));
        assert_eq!(on.len(), today.len() + 16);
        assert_eq!(on[today.len()].name, "CPU Freq Thread 0");
        assert_eq!(
            on[today.len() + 8].label.as_deref(),
            Some("CPU Freq Thread 8 (Core 0)")
        );
        assert_eq!(on.last().unwrap().name, "CPU Freq Thread 15");
    }

    /// Goal: a package whose threads do not fit the history's channel limit beside the others
    /// is not offered the option, even when it is on, while one that just fits is. Method: one
    /// package of exactly the room left, then one thread more.
    #[test]
    fn a_package_past_the_channel_limit_offers_no_threads() {
        let other_channel_count = socket_channels().len() - 1; // all but the temp
        let room = MAX_NAMES - other_channel_count;

        let repo = repo_from_cpuinfo(&package_of(room));
        let mut channels = socket_channels();
        assert_eq!(repo.add_thread_freqs(0, true, &mut channels), Some(true));
        assert_eq!(channels.len(), socket_channels().len() + room);

        let repo = repo_from_cpuinfo(&package_of(room + 1));
        let mut channels = socket_channels();
        assert_eq!(repo.add_thread_freqs(0, true, &mut channels), None);
        assert_eq!(channels.len(), socket_channels().len());
    }

    /// Goal: Apple Silicon, whose frequencies come from its clusters, and a package cpuinfo does
    /// not list, are never offered threads. Method: the AMD dump with an Apple cluster reader
    /// set, then a physical id the dump does not have.
    #[test]
    #[serial]
    fn apple_silicon_and_unknown_packages_offer_no_threads() {
        cc_fs::test_runtime(async {
            let mut repo = repo_from_cpuinfo(fixtures::AMD_SINGLE_CPU);
            let mut channels = socket_channels();
            assert_eq!(repo.add_thread_freqs(7, true, &mut channels), None);

            let tmp = tempfile::tempdir().unwrap();
            let io = crate::repositories::hwmon::device_io::DeviceIo::default();
            repo.apple_silicon = Some(AppleSilicon::find(tmp.path(), io).await);
            assert_eq!(repo.add_thread_freqs(0, true, &mut channels), None);
            assert_eq!(channels.len(), socket_channels().len());
        });
    }

    /// Goal: a thread hidden in Manage Sensors is dropped like any other channel. Method: the
    /// AMD package's thread channels with one disabled in the device settings.
    #[test]
    #[serial]
    fn a_hidden_thread_is_dropped() {
        cc_fs::test_runtime(async {
            let repo = repo_from_cpuinfo(fixtures::AMD_SINGLE_CPU);
            let mut channels = socket_channels();
            repo.add_thread_freqs(0, true, &mut channels);
            let mut settings = CCDeviceSettings::default();
            settings.channel_settings.insert(
                "CPU Freq Thread 3".to_owned(),
                CCChannelSettings {
                    disabled: true,
                    ..Default::default()
                },
            );
            let tmp = tempfile::tempdir().unwrap();

            let channels = repo
                .retain_visible_channels(
                    channels,
                    Some(&settings),
                    tmp.path(),
                    &IdentityReader::inline(),
                )
                .await
                .unwrap();

            let names: Vec<&str> = channels
                .iter()
                .map(|channel| channel.name.as_str())
                .collect();
            assert!(names.contains(&"CPU Freq Thread 2"));
            assert!(names.contains(&"CPU Freq Thread 3").not());
            assert_eq!(names.len(), socket_channels().len() + 15);
        });
    }

    /// Goal: the poll buffer reaches the highest thread any device has, and stays empty without
    /// thread channels, so the parse skips threads. Method: two devices whose threads end at 17,
    /// then devices with package channels only.
    #[test]
    fn the_thread_buffer_covers_the_highest_thread() {
        let repo = repo_from_cpuinfo(fixtures::AMD_SINGLE_CPU);
        let driver = |channels| HwmonDriverInfo {
            channels,
            ..Default::default()
        };
        let threads = |ids: &[usize]| -> Vec<HwmonChannelInfo> {
            ids.iter()
                .map(|processor_id| {
                    thread_freq_channel(&PackageThread {
                        processor_id: *processor_id,
                        core_id: None,
                    })
                })
                .collect()
        };
        let drivers = [driver(threads(&[0, 5])), driver(threads(&[1, 17]))];
        repo.size_thread_freqs(drivers.iter());
        assert_eq!(repo.thread_freqs.borrow().len(), 18);

        let drivers = [driver(socket_channels())];
        repo.size_thread_freqs(drivers.iter());
        assert!(repo.thread_freqs.borrow().is_empty());
    }

    /// Goal: a warm poll with thread channels allocates nothing. Method: refill the AMD
    /// package's channels once, then count a second refill into the same buffers.
    #[test]
    fn a_warm_thread_refill_allocates_nothing() {
        let repo = repo_from_cpuinfo(fixtures::AMD_SINGLE_CPU);
        let mut channels = socket_channels();
        repo.add_thread_freqs(0, true, &mut channels);
        let driver = HwmonDriverInfo {
            channels,
            ..Default::default()
        };
        let thread_freqs = vec![Some(3000); 16];
        let freqs = CpuFreqs::default();
        let mut statuses = Vec::new();
        let mut temps = Vec::new();
        let mut refill = || {
            let mut refill = StatusRefill::new(&mut statuses, &mut temps);
            CpuRepo::refill_freqs(&driver, Some(&freqs), &thread_freqs, &mut refill);
        };
        refill();

        let ((), allocations) = crate::alloc_count::count_allocations(&mut refill);

        assert_eq!(allocations, 0);
        assert_eq!(statuses.len(), 3 + 16);
    }

    /// Goal: the device setting decides whether `init_channels` adds thread channels, and its
    /// state is returned either way, while a later die of the same package, whose frequencies
    /// the first device took, gets neither. Method: the AMD package with no setting, off and on,
    /// each from a fresh cpuinfo map, then a second device from the map the last one left.
    #[test]
    #[serial]
    fn init_channels_follows_the_device_setting() {
        cc_fs::test_runtime(async {
            let repo = repo_from_cpuinfo(fixtures::AMD_SINGLE_CPU);
            let tmp = tempfile::tempdir().unwrap();
            let io = DeviceIo::default();
            let socket = CpuAssociation::Socket(0);
            let fresh_freqs = || {
                let mut freqs = HashMap::new();
                topology::parse_freqs_into(fixtures::AMD_SINGLE_CPU, &mut freqs, &mut []);
                freqs
            };
            let thread_count = |channels: &[HwmonChannelInfo]| {
                channels
                    .iter()
                    .filter(|channel| thread_processor_id(&channel.name).is_some())
                    .count()
            };
            let mut setting = CCDeviceSettings::default();

            let (channels, state) = repo
                .init_channels(tmp.path(), socket, &mut fresh_freqs(), &io, None)
                .await;
            assert_eq!(state, Some(false));
            assert_eq!(thread_count(&channels), 0);

            let (channels, state) = repo
                .init_channels(tmp.path(), socket, &mut fresh_freqs(), &io, Some(&setting))
                .await;
            assert_eq!(state, Some(false));
            assert_eq!(thread_count(&channels), 0);

            setting.extensions.per_thread_freq = true;
            let mut cpu_freqs = fresh_freqs();
            let (channels, state) = repo
                .init_channels(tmp.path(), socket, &mut cpu_freqs, &io, Some(&setting))
                .await;
            assert_eq!(state, Some(true));
            assert_eq!(thread_count(&channels), 16);

            let (channels, state) = repo
                .init_channels(tmp.path(), socket, &mut cpu_freqs, &io, Some(&setting))
                .await;
            assert_eq!(state, None);
            assert_eq!(thread_count(&channels), 0);
        });
    }

    /// Goal: a poll fills the sized thread buffer from cpuinfo, each slot by processor id.
    /// Method: the AMD dump in a temp cpuinfo file, the buffer sized from the package's thread
    /// channels, then one frequency read.
    #[test]
    #[serial]
    fn a_poll_fills_the_thread_buffer_from_cpuinfo() {
        cc_fs::test_runtime(async {
            let mut repo = repo_from_cpuinfo(fixtures::AMD_SINGLE_CPU);
            let tmp = tempfile::tempdir().unwrap();
            let cpuinfo_path = tmp.path().join("cpuinfo");
            std::fs::write(&cpuinfo_path, fixtures::AMD_SINGLE_CPU).unwrap();
            repo.cpuinfo = cc_fs::ProcFile::new(&cpuinfo_path, CPUINFO_MAX_BYTES);
            let mut channels = socket_channels();
            repo.add_thread_freqs(0, true, &mut channels);
            let driver = HwmonDriverInfo {
                channels,
                ..Default::default()
            };
            repo.size_thread_freqs(std::iter::once(&driver));

            let mut freqs = HashMap::new();
            repo.collect_freq_into(&mut freqs).await;

            assert!(freqs.contains_key(&0));
            let thread_freqs = repo.thread_freqs.borrow();
            assert_eq!(thread_freqs.len(), 16);
            assert_eq!(thread_freqs[0], Some(3360));
            assert_eq!(thread_freqs[1], Some(4200));
            assert_eq!(thread_freqs[15], Some(3524));
            assert!(thread_freqs.iter().all(Option::is_some));
        });
    }
}

#[cfg(all(test, feature = "gated-tests"))]
mod sensors_conf_tests {
    use crate::config::Config;
    use crate::overrides::OverridesController;
    use crate::repositories::cpu::cpu_repo::CpuRepo;
    use crate::repositories::hwmon::chip_name::{Bus, ChipName};
    use crate::repositories::hwmon::hwmon_repo::{HwmonChannelInfo, HwmonChannelType};
    use crate::sensors_conf::SensorsConf;
    use std::rc::Rc;

    fn k10temp() -> ChipName {
        ChipName {
            prefix: "k10temp".to_owned(),
            bus: Bus::Pci { addr: 0x00c3 },
        }
    }

    fn repo_with(conf: SensorsConf) -> CpuRepo {
        let config = Rc::new(Config::init_default_config().unwrap());
        let overrides = OverridesController::empty().with_sensors_conf(Rc::new(conf));
        CpuRepo::new(config, Rc::new(overrides)).unwrap()
    }

    fn temp_channel_named(name: &str) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Temp,
            number: 1,
            name: name.to_owned(),
            ..Default::default()
        }
    }

    fn temp_channel(label: Option<&str>) -> HwmonChannelInfo {
        HwmonChannelInfo {
            hwmon_type: HwmonChannelType::Temp,
            number: 1,
            name: "temp1".to_owned(),
            label: label.map(ToOwned::to_owned),
            ..Default::default()
        }
    }

    /// Goal: a configured label must replace the whole displayed name, prefix included. We add
    /// "CPU Temp" to driver labels to say what they are, which is not our business to do to a
    /// name the user chose.
    #[test]
    fn a_configured_label_replaces_the_prefixed_name() {
        let repo = repo_with(SensorsConf::from_config_text(
            "chip \"k10temp-*\"\n label temp1 \"Package\"\n",
        ));

        assert_eq!(
            repo.resolve_temp_label(Some(&k10temp()), &temp_channel(Some("Tctl"))),
            "Package"
        );
    }

    /// Goal: without a statement, CPU temps keep the prefixed and title-cased name they have had
    /// all along. Method: an empty configuration, an unidentified chip, and a temp with no
    /// driver label at all.
    #[test]
    fn without_a_statement_the_prefixed_name_stands() {
        let repo = repo_with(SensorsConf::default());

        assert_eq!(
            repo.resolve_temp_label(Some(&k10temp()), &temp_channel(Some("Tctl"))),
            "CPU Temp Tctl"
        );
        assert_eq!(
            repo.resolve_temp_label(None, &temp_channel(Some("Tctl"))),
            "CPU Temp Tctl"
        );
        assert_eq!(
            repo.resolve_temp_label(Some(&k10temp()), &temp_channel(None)),
            "CPU Temp Temp1"
        );
    }

    /// Goal: hiding a CPU sensor from the lm-sensors configuration must work the same as hiding
    /// any other, since `ignore` on `coretemp` is a common thing to write. Method: two ignored
    /// temps and one that nothing names.
    #[test]
    fn ignored_cpu_channels_are_dropped() {
        let repo = repo_with(SensorsConf::from_config_text(
            "chip \"k10temp-*\"\n ignore temp1\n ignore temp2\n",
        ));
        let mut channels = vec![
            temp_channel_named("temp1"),
            temp_channel_named("temp2"),
            temp_channel_named("temp3"),
        ];

        repo.drop_ignored_channels(Some(&k10temp()), &mut channels);

        let names: Vec<&str> = channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["temp3"]);
    }
}

#[cfg(all(test, feature = "gated-tests"))]
mod channel_attributes_tests {
    use super::*;
    use serial_test::serial;

    /// Goal: each CPU status poll is timed. Method: poll a hand-registered device twice.
    /// Gated: a poll also reads the host's processor files.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_cpu_status_poll_is_timed() {
        cc_fs::test_runtime(async {
            let config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CpuRepo::new(config, Rc::new(OverridesController::empty())).unwrap();
            let driver = HwmonDriverInfo::default();
            let device = Rc::new(RefCell::new(Device::new(
                "cpu".to_string(),
                DeviceType::CPU,
                1,
                None,
                DeviceInfo::default(),
                None,
                1.0,
            )));
            let uid = device.borrow().uid.clone();
            repo.devices.insert(
                uid,
                CpuDevice {
                    association: CpuAssociation::Socket(0),
                    type_index: 1,
                    device: Rc::clone(&device),
                    driver: Rc::new(driver),
                },
            );
            let repo = Rc::new(repo);

            Rc::clone(&repo).preload_statuses().await;
            repo.preload_statuses().await;

            let device = device.borrow();
            assert_eq!(device.poll_time.stats_ms().count, 2);
        });
    }

    #[test]
    #[serial]
    fn cpu_temp_attributes_are_read_from_its_driver() {
        // Goal: a CPU temp reports its driver's limits the same way an hwmon one does, and a
        // non-temp channel or unknown device behaves as documented. Method: a k10temp-style
        // device with a crit limit, registered by hand.
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let base = tmp.path().to_path_buf();
            cc_fs::write(base.join("temp1_crit"), b"105000".to_vec())
                .await
                .unwrap();
            let config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CpuRepo::new(config, Rc::new(OverridesController::empty())).unwrap();
            let driver = HwmonDriverInfo {
                name: "k10temp".to_string(),
                path: base.clone(),
                channels: vec![HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Temp,
                    number: 1,
                    name: "temp1".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let device = Device::new(
                "cpu".to_string(),
                DeviceType::CPU,
                1,
                None,
                DeviceInfo::default(),
                None,
                1.0,
            );
            let uid = device.uid.clone();
            repo.devices.insert(
                uid.clone(),
                CpuDevice {
                    association: CpuAssociation::Socket(0),
                    type_index: 1,
                    device: Rc::new(RefCell::new(device)),
                    driver: Rc::new(driver),
                },
            );

            let temp1 = repo.channel_attributes(&uid, "temp1").await.unwrap();
            let load = repo.channel_attributes(&uid, "CPU Load").await.unwrap();
            let unknown = repo.channel_attributes(&"nope".to_string(), "temp1").await;

            assert_eq!(temp1.len(), 1);
            assert_eq!(temp1[0].name, "temp1_crit");
            assert_eq!(temp1[0].value, 105.0);
            assert!(load.is_empty());
            assert!(unknown.is_err());
        });
    }

    #[test]
    fn a_warm_update_stores_the_preloaded_status_without_allocating() {
        // Goal: the update pass writes the preloaded values into the history in place,
        // stamped with the tick's timestamp. Method: one tick warms the stats, then count
        // the allocations of the next.
        let config = Rc::new(Config::init_default_config().unwrap());
        let mut repo = CpuRepo::new(config, Rc::new(OverridesController::empty())).unwrap();
        let channels = vec![
            ChannelStatus {
                name: "CPU Load".to_string(),
                duty: Some(12.5),
                ..Default::default()
            },
            ChannelStatus {
                name: "CPU Freq".to_string(),
                freq: Some(4200),
                ..Default::default()
            },
        ];
        let temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 55.0,
        }];
        let mut device = Device::new(
            "cpu".to_string(),
            DeviceType::CPU,
            1,
            None,
            DeviceInfo::default(),
            None,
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
        let device = Rc::new(RefCell::new(device));
        let uid = device.borrow().uid.clone();
        repo.devices.insert(
            uid,
            CpuDevice {
                association: CpuAssociation::Socket(0),
                type_index: 1,
                device: Rc::clone(&device),
                driver: Rc::new(HwmonDriverInfo::default()),
            },
        );
        repo.preloaded_statuses
            .borrow_mut()
            .insert(CpuAssociation::Socket(0), (channels, temps));
        repo.store_preloaded_statuses(Local::now());
        let tick = Local::now();

        let ((), allocations) =
            crate::alloc_count::count_allocations(|| repo.store_preloaded_statuses(tick));

        assert_eq!(allocations, 0);
        let device = device.borrow();
        assert_eq!(device.latest_timestamp(), Some(tick));
        assert_eq!(device.latest_temp("temp1"), Some(55.0));
        assert_eq!(device.latest_channel("CPU Freq").unwrap().freq, Some(4200));
    }
}

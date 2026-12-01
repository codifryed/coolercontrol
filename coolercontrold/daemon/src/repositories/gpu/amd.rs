// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::repositories::hwmon::device_io::{self, DeviceIo};
use chrono::{DateTime, Local};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::{Not, RangeInclusive};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use super::amd_fdinfo::{self, FdInfoLoad, FdInfoTracker};
use crate::cc_fs;
use crate::config::Config;
use crate::device::{
    ChannelExtensionNames, ChannelInfo, ChannelKind, ChannelSample, ChannelStatus, Device,
    DeviceDetail, DeviceInfo, DeviceType, DriverInfo, DriverType, Duty, SpeedOptions, Status,
    StatusRefill, Temp, TempInfo, TempStatus, TypeIndex, UID,
};
use crate::repositories::gpu::gpu_repo::{
    GPU_FREQ_NAME, GPU_LOAD_NAME, GPU_POWER_NAME, GPU_TEMP_NAME,
};
use crate::repositories::gpu::hardware_details::GpuFacts;
use crate::repositories::hwmon::hwmon_repo::{
    install_read_registry, HwmonChannelInfo, HwmonChannelType, HwmonDriverInfo,
};
use crate::repositories::hwmon::identity::{self, IdentityReader, Stalled};
use crate::repositories::hwmon::{devices, fans, freqs, power, temps};
use crate::repositories::repository::DeviceLock;
use crate::repositories::taken_channels::TakenChannels;
use anyhow::{anyhow, Context, Result};
use heck::ToTitleCase;
use libdrm_amdgpu_sys::LibDrmAmdgpu;
use libdrm_amdgpu_sys::AMDGPU::{CHIP_CLASS, GPU_INFO};
use log::{debug, error, info, trace, warn};
use nix::libc;
use regex::Regex;

pub const TEMP_FOR_FAN_CURVE: &str = "temp1";
const AMD_HWMON_NAME: &str = "amdgpu";
/// Cap on the one-shot libdrm device-name lookup at init, so a wedged DRM driver cannot stall
/// device discovery. The call normally returns in well under a millisecond.
const DRM_NAME_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const PATTERN_FAN_CURVE_POINT: &str = r"(?P<index>\d+):\s+(?P<temp>\d+)C\s+(?P<duty>\d+)%";
const PATTERN_FAN_CURVE_LIMITS_TEMP: &str =
    r"FAN_CURVE\(hotspot temp\):\s+(?P<temp_min>\d+)C\s+(?P<temp_max>\d+)C";
const PATTERN_FAN_CURVE_LIMITS_DUTY: &str =
    r"FAN_CURVE\(fan speed\):\s+(?P<duty_min>\d+)%\s+(?P<duty_max>\d+)%";
const PATTERN_ZERO_RPM_STOP_LIMITS_TEMP: &str =
    r"ZERO_RPM_STOP_TEMPERATURE:\s+(?P<temp_min>\d+)\s+(?P<temp_max>\d+)";
/// Header the driver emits only when the ASIC actually supports the Zero RPM OD feature.
/// amdgpu creates `fan_zero_rpm_enable` whenever a fan curve exists, but the show handler
/// returns an empty buffer when the vBIOS pptable lacks the feature bit, and writes then
/// fail with `ENOTSUPP`. So readability alone does not mean supported.
const HEADER_ZERO_RPM_ENABLE: &str = "FAN_ZERO_RPM_ENABLE:";
/// Same for the Zero RPM stop temperature, which SMU 14.0.2 (RDNA4) does not implement.
const HEADER_ZERO_RPM_STOP_TEMP: &str = "FAN_ZERO_RPM_STOP_TEMPERATURE:";
type CurveTemp = u8;

pub struct GpuAMD {
    config: Rc<Config>,
    pub amd_devices: HashMap<UID, DeviceLock>,
    pub amd_driver_infos: HashMap<UID, Rc<AMDDriverInfo>>,
    pub amd_preloaded_statuses: RefCell<HashMap<TypeIndex, (Vec<ChannelStatus>, Vec<TempStatus>)>>,
    /// The buffers a preload reads into, so the stored status stays readable while it yields.
    amd_spare_statuses: RefCell<HashMap<TypeIndex, (Vec<ChannelStatus>, Vec<TempStatus>)>>,
    /// Per-device fdinfo clients and delta state, keyed by PCI slot, for GPUs that source
    /// load from DRM fdinfo instead of `gpu_busy_percent`.
    amd_fdinfo_state: RefCell<HashMap<String, FdInfoTracker>>,
    /// Holds the fdinfo reads of a scan, kept so scans do not allocate one per client.
    amd_fdinfo_read_buf: RefCell<Vec<u8>>,
}

impl GpuAMD {
    pub fn new(config: Rc<Config>) -> Self {
        Self {
            config,
            amd_devices: HashMap::new(),
            amd_driver_infos: HashMap::new(),
            amd_preloaded_statuses: RefCell::new(HashMap::new()),
            amd_spare_statuses: RefCell::new(HashMap::new()),
            amd_fdinfo_state: RefCell::new(HashMap::new()),
            amd_fdinfo_read_buf: RefCell::new(Vec::new()),
        }
    }

    #[allow(clippy::too_many_lines)]
    pub async fn init_devices(&self) -> Vec<AMDDriverInfo> {
        let base_paths = devices::find_all_hwmon_device_paths();
        let mut amd_infos = vec![];
        // Set when an amdgpu device is present but libdrm could not be loaded,
        // so we can warn once after probing all devices.
        let mut libdrm_unavailable = false;
        // Guards against two GPUs resolving to the same UID (e.g. serial-less duplicates that both
        // hash blank). base_paths is path-sorted, so the assignment is stable across boots.
        let mut assigned_uids: HashSet<UID> = HashSet::new();
        let io_reply_timeout = device_io::reply_timeout_from(&self.config);
        // Dropped at the end of detection, which ends its thread.
        let identity = IdentityReader::start("gpu-init", io_reply_timeout);
        for path in base_paths {
            let Ok(device_name) = devices::get_device_name(&path, &identity).await else {
                identity::log_skipped(&"a hwmon device", &path);
                continue;
            };
            if device_name != AMD_HWMON_NAME {
                continue;
            }
            // Before any value read, so detection is isolated too.
            let io = DeviceIo::isolated_or_inline(&device_name, io_reply_timeout);
            let Ok((u_id, device_uid)) =
                Self::resolve_uid(&path, &device_name, &mut assigned_uids, &identity).await
            else {
                identity::log_skipped(&device_name, &path);
                continue;
            };
            let cc_device_setting = self
                .config
                .get_cc_settings_for_device(&device_uid)
                .unwrap_or(None);
            if cc_device_setting.is_some() && cc_device_setting.as_ref().unwrap().disable {
                info!("Skipping disabled device: {device_name} with UID: {device_uid}");
                continue;
            }
            let disabled_channels =
                cc_device_setting.map_or_else(Vec::new, |setting| setting.get_disabled_channels());
            let mut channels = vec![];
            match fans::init_fans(&path, &device_name, &io).await {
                Ok(fans) => channels.extend(
                    fans.into_iter()
                        .filter(|fan| disabled_channels.contains(&fan.name).not())
                        .collect::<Vec<HwmonChannelInfo>>(),
                ),
                Err(err) => error!("Error initializing AMD Hwmon Fans: {err}"),
            }
            match temps::init_temps(&path, &device_name, &io).await {
                Ok(temps) => channels.extend(
                    temps
                        .into_iter()
                        .filter(|temp| disabled_channels.contains(&temp.name).not())
                        .collect::<Vec<HwmonChannelInfo>>(),
                ),
                Err(err) => error!("Error initializing AMD Hwmon Temps: {err}"),
            }
            let device_path = path
                .join("device")
                .canonicalize()
                .unwrap_or_else(|_| path.join("device"));
            let Ok(fdinfo_load) = Self::init_load_channel(
                &path,
                &device_path,
                &io,
                &identity,
                &disabled_channels,
                &mut channels,
            )
            .await
            else {
                identity::log_skipped(&device_name, &path);
                continue;
            };
            match freqs::init_freqs(&path, &io).await {
                Ok(freqs) => channels.extend(
                    freqs
                        .into_iter()
                        .filter(|freq| disabled_channels.contains(&freq.name).not())
                        .collect::<Vec<HwmonChannelInfo>>(),
                ),
                Err(err) => error!("Error initializing AMD Hwmon Freqs: {err}"),
            }
            match power::init_power(&path, &io).await {
                Ok(power) => channels.extend(
                    power
                        .into_iter()
                        .filter(|power| disabled_channels.contains(&power.name).not())
                        .collect::<Vec<HwmonChannelInfo>>(),
                ),
                Err(err) => error!("Error initializing AMD Hwmon Power: {err}"),
            }
            let fan_curve_info = Self::get_fan_curve_info(&device_path, &io)
                .await
                .inspect_err(|err| {
                    debug!("Could not get RDNA3/4 fan curve info: {err}");
                })
                .ok();
            let has_rdna_fan_ctrl = device_path.join("gpu_od/fan_ctrl").is_dir();
            let overdrive_enabled = super::amd_overdrive::is_overdrive_enabled().await;
            let Ok(drm_probe) = Self::get_drm_info(&path, &identity).await else {
                identity::log_skipped(&device_name, &path);
                continue;
            };
            let (drm_device_name, is_rdna3_or_newer) = match drm_probe {
                DrmProbe::Info(info) => (info.device_name, info.is_rdna3_or_newer),
                DrmProbe::LibUnavailable => {
                    libdrm_unavailable = true;
                    (None, false)
                }
            };
            // `gpu_busy_percent` sits outside the hwmon directory, so the Load channel's slot is
            // registered against the device path rather than the hwmon one.
            let load_path = device_path.join("gpu_busy_percent");
            if let Err(err) =
                install_read_registry(&path, Some(&load_path), &mut channels, &io).await
            {
                error!("Could not install the read table for {device_name}: {err}");
            }
            let Ok((model, details)) = Self::read_hardware(&path, drm_device_name, &identity).await
            else {
                identity::log_skipped(&device_name, &path);
                continue;
            };
            let taken_channels = TakenChannels::with_capacity(channels.len());
            let amd_driver_info = AMDDriverInfo {
                hwmon: HwmonDriverInfo {
                    name: device_name,
                    path,
                    model,
                    details,
                    u_id,
                    channels,
                    io,
                    taken_channels,
                    ..Default::default()
                },
                device_path,
                fan_curve_info,
                has_rdna_fan_ctrl,
                overdrive_enabled,
                is_rdna3_or_newer,
                fdinfo_load,
            };
            amd_infos.push(amd_driver_info);
        }
        if libdrm_unavailable {
            warn!(
                "libdrm could not be loaded. It provides AMD GPU model names and \
                identifies RDNA3/4 GPUs while AMD GPU Overdrive is disabled. Without it, \
                those GPUs do not show the Overdrive setting, and their fans appear \
                controllable but cannot be set. Install libdrm for full support."
            );
        }
        amd_infos
    }

    /// The GPU's UID from its identity, unique among `assigned_uids`.
    ///
    /// # Errors
    ///
    /// `Stalled` when its identity did not read.
    async fn resolve_uid(
        path: &Path,
        device_name: &str,
        assigned_uids: &mut HashSet<UID>,
        identity: &IdentityReader,
    ) -> Result<(String, UID), Stalled> {
        let raw_id = devices::get_device_unique_id(path, device_name, identity).await?;
        // Distinct per-device sysfs path, used only if raw_id collides (e.g. a blank serial).
        let path_id = devices::get_static_device_path_str(path)
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let (u_id, device_uid) = Device::assign_unique(
            assigned_uids,
            DeviceType::GPU,
            device_name,
            &raw_id,
            &[path_id.as_str()],
        );
        debug_assert!(assigned_uids.contains(&device_uid));
        Ok((u_id, device_uid))
    }

    /// Adds the GPU's Load channel unless the user disabled it: from hwmon, or from DRM fdinfo,
    /// whose source is returned, where the hwmon sensor is unsupported.
    ///
    /// # Errors
    ///
    /// `Stalled` when the fdinfo fallback's PCI slot did not read.
    async fn init_load_channel(
        base_path: &Path,
        device_path: &Path,
        io: &DeviceIo,
        identity: &IdentityReader,
        disabled_channels: &[String],
        channels: &mut Vec<HwmonChannelInfo>,
    ) -> Result<Option<FdInfoLoad>, Stalled> {
        match Self::init_load(device_path, io).await {
            HwmonLoad::Supported(load_channel) => {
                if disabled_channels.contains(&load_channel.name).not() {
                    channels.push(load_channel);
                }
                Ok(None)
            }
            HwmonLoad::Unsupported => {
                // hwmon load sensor is unsupported (older ASICs): fall back to
                // DRM fdinfo, the only load source these GPUs have.
                let load_disabled = disabled_channels.iter().any(|c| c == GPU_LOAD_NAME);
                if load_disabled {
                    return Ok(None);
                }
                let fdinfo = Self::init_fdinfo_load(base_path, identity).await?;
                if fdinfo.is_some() {
                    channels.push(HwmonChannelInfo {
                        hwmon_type: HwmonChannelType::Load,
                        name: GPU_LOAD_NAME.to_string(),
                        label: Some(GPU_LOAD_NAME.to_string()),
                        ..Default::default()
                    });
                }
                Ok(fdinfo)
            }
            HwmonLoad::Unanswered => Ok(None),
        }
    }

    /// On the GPU's thread: the read is an SMU message, which can wait on the firmware.
    async fn init_load(device_path: &Path, io: &DeviceIo) -> HwmonLoad {
        let load_path = device_path.join("gpu_busy_percent");
        match io.read_value(&load_path).await {
            Ok(load) => match fans::check_parsing_8(load) {
                Ok(_) => HwmonLoad::Supported(HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Load,
                    name: GPU_LOAD_NAME.to_string(),
                    label: Some(GPU_LOAD_NAME.to_string()),
                    ..Default::default()
                }),
                Err(err) => {
                    warn!(
                        "Error parsing AMD GPU load from {}: {err}",
                        load_path.display()
                    );
                    HwmonLoad::Unsupported
                }
            },
            Err(err) if device_io::is_unanswered(&err) => {
                // A GPU waking from D3cold can miss the timeout. Not a sign the sensor is
                // unsupported, so fdinfo is not taken on for the whole boot.
                warn!(
                    "AMD GPU load at {} got no answer; GPU load is off for this start: {err}",
                    load_path.display()
                );
                HwmonLoad::Unanswered
            }
            Err(err) => {
                // The file may be absent, or present but unsupported on this ASIC
                // (older GPUs return an error rather than a value).
                debug!(
                    "AMD GPU load unavailable from hwmon at {}: {err}",
                    load_path.display()
                );
                HwmonLoad::Unsupported
            }
        }
    }

    /// Sets up the DRM fdinfo load fallback for a GPU whose `gpu_busy_percent`
    /// is unsupported. Gated on `fdinfo_engine_available` (not on a client being
    /// present), so it works at boot before any GPU client exists yet is not
    /// enabled on kernels that lack `drm-engine-*` accounting. Load then always
    /// reports a value (0 while idle).
    ///
    /// # Errors
    ///
    /// `Stalled` when the GPU's PCI slot did not read.
    async fn init_fdinfo_load(
        base_path: &Path,
        identity: &IdentityReader,
    ) -> Result<Option<FdInfoLoad>, Stalled> {
        let Some(pci_slot) = devices::get_pci_slot_name(base_path, identity).await? else {
            return Ok(None);
        };
        // Off the runtime thread and bounded: opening the render node resumes a GPU in D3cold.
        let probe_slot = pci_slot.clone();
        let probe = crate::rt::spawn_blocking(move || Self::fdinfo_engine_available(&probe_slot));
        let available = matches!(
            crate::rt::timeout(DRM_NAME_LOOKUP_TIMEOUT, probe).await,
            Ok(Ok(true))
        );
        if available.not() {
            debug!("amdgpu DRM fdinfo engine accounting unavailable for {pci_slot}; GPU load off");
            return Ok(None);
        }
        info!("AMD GPU load sourced from DRM fdinfo (hwmon sensor unsupported): {pci_slot}");
        Ok(Some(FdInfoLoad::new(pci_slot)))
    }

    /// Probes whether the amdgpu DRM driver exposes per-engine fdinfo accounting
    /// for this GPU, independent of any client being active. Opens the GPU's
    /// render node to create our own DRM client and inspects its
    /// `/proc/self/fdinfo`: the standard framework that carries `drm-engine-*`
    /// always emits a `drm-client-id`, even when the engine lines are absent
    /// because our probe client has submitted no work.
    ///
    /// Blocking calls, for the blocking pool.
    fn fdinfo_engine_available(pci_slot: &str) -> bool {
        let render_path = format!("/dev/dri/by-path/pci-{pci_slot}-render");
        let Ok(render_node) = cc_fs::open_options()
            .read(true)
            .write(true)
            .open(&render_path)
        else {
            return false;
        };
        let fdinfo_path = format!("/proc/self/fdinfo/{}", render_node.as_raw_fd());
        cc_fs::read_bytes_blocking(Path::new(&fdinfo_path)).is_ok_and(|content| {
            std::str::from_utf8(&content).is_ok_and(amd_fdinfo::engine_accounting_available)
        })
    }

    /// This tick's load percent from the GPU's DRM clients: 0 on the first sample and while
    /// idle, since once fdinfo is chosen it reports every tick.
    async fn sample_fdinfo_load(&self, fdinfo: &FdInfoLoad) -> f64 {
        // Both taken out rather than borrowed, as the scan yields. Two GPUs scanning at once
        // leaves the second with a buffer of its own, which then replaces this one. The tracker
        // goes back under the key it came out with, so only the first tick builds one.
        let mut read_buf = self.amd_fdinfo_read_buf.take();
        let taken = self
            .amd_fdinfo_state
            .borrow_mut()
            .remove_entry(fdinfo.pci_slot());
        let (pci_slot, mut tracker) =
            taken.unwrap_or_else(|| (fdinfo.pci_slot().to_owned(), FdInfoTracker::default()));
        let percent = tracker.sample(&pci_slot, &mut read_buf).await;
        self.amd_fdinfo_state.borrow_mut().insert(pci_slot, tracker);
        self.amd_fdinfo_read_buf.replace(read_buf);
        percent.round()
    }

    /// Queries libdrm for the device name and GPU generation. libdrm is loaded
    /// dynamically, so it may be absent; that case is reported distinctly via
    /// `DrmProbe::LibUnavailable` so the caller can warn the user to install it.
    ///
    /// # Errors
    ///
    /// `Stalled` when the GPU's PCI slot did not read: a guessed generation would pick the wrong
    /// fan control path.
    async fn get_drm_info(
        base_path: &Path,
        identity: &IdentityReader,
    ) -> Result<DrmProbe, Stalled> {
        let render_path = devices::get_pci_slot_name(base_path, identity)
            .await?
            .map(|slot_name| format!("/dev/dri/by-path/pci-{slot_name}-render"));
        // libdrm performs synchronous DRM ioctls, so probe off the runtime thread
        // (the offload-blocking-FFI rule), bounded by a timeout so a wedged driver
        // cannot stall init. The handle lives entirely inside the closure, never
        // crossing threads.
        let probe = move || -> DrmProbe {
            let Ok(drm_amdgpu) = LibDrmAmdgpu::new() else {
                return DrmProbe::LibUnavailable;
            };
            let info = render_path
                .and_then(|path| Self::query_drm_gpu_info(&drm_amdgpu, &path))
                .unwrap_or_default();
            DrmProbe::Info(info)
        };
        match crate::rt::timeout(DRM_NAME_LOOKUP_TIMEOUT, crate::rt::spawn_blocking(probe)).await {
            Ok(Ok(probe)) => Ok(probe),
            _ => Ok(DrmProbe::Info(DrmGpuInfo::default())),
        }
    }

    /// The GPU's model, and the details that model leaves out. The model is its own attribute,
    /// then libdrm's name for it, then its PCI ids.
    ///
    /// # Errors
    ///
    /// `Stalled` when the model or the PCI ids did not read. A detail that did not is left out.
    async fn read_hardware(
        path: &Path,
        drm_device_name: Option<String>,
        identity: &IdentityReader,
    ) -> Result<(Option<String>, Vec<DeviceDetail>), Stalled> {
        let pci = devices::get_device_pci_names(path, identity).await?;
        let model = devices::get_device_model_name(path, identity)
            .await?
            .or(drm_device_name)
            .or_else(|| pci.as_ref().and_then(|names| names.device_name.clone()));
        let device = devices::device_path(path);
        // Display only: a stall leaves the detail out, and the GPU is kept.
        let memory = identity
            .text(&device.join("mem_info_vram_total"))
            .await
            .unwrap_or_default();
        let vbios_version = identity
            .text(&device.join("vbios_version"))
            .await
            .unwrap_or_default();
        let facts = GpuFacts {
            pci: pci.as_ref(),
            vbios_version: vbios_version.as_deref(),
            memory_bytes: memory.and_then(|bytes| bytes.trim().parse().ok()),
        };
        let details = facts.details(model.as_deref());
        Ok((model, details))
    }

    /// Opens the GPU's DRM render node and reads its device info. Returns `None`
    /// if the node or any query fails (e.g. permissions). Called on the blocking
    /// pool via `get_drm_info`; performs synchronous libdrm ioctls inline.
    fn query_drm_gpu_info(drm_amdgpu: &LibDrmAmdgpu, render_path: &str) -> Option<DrmGpuInfo> {
        let drm_file = cc_fs::open_options()
            .read(true)
            .write(true)
            .open(render_path)
            .ok()?;
        let (handle, _, _) = drm_amdgpu.init_device_handle_with_fd(drm_file).ok()?;
        let device_info = handle.device_info().ok()?;
        Some(DrmGpuInfo {
            device_name: Some(device_info.find_device_name_or_default()),
            // RDNA3 (GFX11) or newer use the PMFW fan-curve interface; the legacy
            // hwmon pwm controls return EINVAL on these. APUs are excluded: they
            // have no controllable GPU fan via amdgpu.
            is_rdna3_or_newer: device_info.is_apu().not()
                && device_info.get_chip_class() >= CHIP_CLASS::GFX11,
        })
    }

    /// Gets the PMFW (power management firmware) fan curve information.
    /// Note: if the device is in auto mode or no custom curve is used,
    /// all the curve points may be set to 0.
    /// See: <https://docs.kernel.org/gpu/amdgpu/thermal.html#fan-curve>
    ///
    /// Only available on Navi3x (RDNA 3) or newer devices.
    ///
    /// The PMFW tables are read on the GPU's thread: each read takes the SMU mutex.
    async fn get_fan_curve_info(device_path: &Path, io: &DeviceIo) -> Result<FanCurveInfo> {
        let (path, fan_curve, temperature_range, speed_range) =
            Self::get_fan_curve_with_ranges(device_path, io).await?;
        let changeable = super::amd_overdrive::is_overdrive_enabled().await;
        if changeable.not() {
            let fan_control_boot_option = super::amd_overdrive::get_fan_control_boot_option().await;
            warn!(
                "AMD RDNA3/4 fan curve detected but overdrive is not enabled. \
                Enable it in the device's Advanced Settings \
                or add kernel boot parameter: {fan_control_boot_option}"
            );
        }

        let zero_rpm = Self::get_zero_rpm_enable_path(device_path, io).await;
        if zero_rpm.is_none() {
            // Whether the firmware applies Zero RPM at all is a per-device pptable decision.
            // Some cards, such as the Radeon AI PRO R9700, never stop the fan. Do not claim
            // a behavior we cannot observe, only that we cannot change it.
            info!(
                "AMD GPU RDNA 3/4 Fan Control limitations: Zero RPM Mode is not adjustable \
                for this device. If its firmware stops the fan below a temperature threshold, \
                that cannot be changed."
            );
        }

        let (zero_rpm_stop_temp, zero_rpm_stop_temp_range) =
            Self::get_zero_rpm_stop_temp_with_range(device_path, io).await?;
        Ok(FanCurveInfo {
            fan_curve,
            changeable,
            temperature_range,
            speed_range,
            path,
            zero_rpm,
            zero_rpm_stop_temp,
            zero_rpm_stop_temp_range,
        })
    }

    async fn get_fan_curve_with_ranges(
        device_path: &Path,
        io: &DeviceIo,
    ) -> Result<(
        PathBuf,
        FanCurve,
        RangeInclusive<CurveTemp>,
        RangeInclusive<Duty>,
    )> {
        let path = device_path.join("gpu_od/fan_ctrl/fan_curve");
        let fan_curve_file = io.read_text(&path).await?;
        let mut points = Vec::new();
        let mut temp_min: CurveTemp = 0;
        let mut temp_max: CurveTemp = 0;
        let mut duty_min: Duty = 0;
        let mut duty_max: Duty = 0;
        let regex_fan_point = Regex::new(PATTERN_FAN_CURVE_POINT)?;
        let regex_fan_limits_temp = Regex::new(PATTERN_FAN_CURVE_LIMITS_TEMP)?;
        let regex_fan_limits_duty = Regex::new(PATTERN_FAN_CURVE_LIMITS_DUTY)?;
        for line in fan_curve_file.lines() {
            if let Some(fan_point_cap) = regex_fan_point.captures(line) {
                // let index: u8 = fan_point_cap.name("index").unwrap().as_str().parse().ok()?;
                let temp: CurveTemp = fan_point_cap.name("temp").unwrap().as_str().parse()?;
                let duty: Duty = fan_point_cap.name("duty").unwrap().as_str().parse()?;
                points.push((temp, duty));
            } else if let Some(fan_limits_temp_cap) = regex_fan_limits_temp.captures(line) {
                temp_min = fan_limits_temp_cap
                    .name("temp_min")
                    .unwrap()
                    .as_str()
                    .parse()?;
                temp_max = fan_limits_temp_cap
                    .name("temp_max")
                    .unwrap()
                    .as_str()
                    .parse()?;
            } else if let Some(fan_limits_duty_cap) = regex_fan_limits_duty.captures(line) {
                duty_min = fan_limits_duty_cap
                    .name("duty_min")
                    .unwrap()
                    .as_str()
                    .parse()?;
                duty_max = fan_limits_duty_cap
                    .name("duty_max")
                    .unwrap()
                    .as_str()
                    .parse()?;
            }
        }
        // A readable file is not a usable curve. Without points there is no curve length,
        // and without OD_RANGE every value would clamp to zero, so treat either as no PMFW
        // fan curve at all rather than advertising a control that cannot work.
        if points.is_empty() {
            return Err(anyhow!("No fan curve points found in {}", path.display()));
        }
        if temp_max == 0 || duty_max == 0 {
            return Err(anyhow!("No fan curve OD_RANGE found in {}", path.display()));
        }
        let fan_curve = FanCurve { points };
        let temperature_range = temp_min..=temp_max;
        let speed_range = duty_min..=duty_max;
        Ok((path, fan_curve, temperature_range, speed_range))
    }

    /// Whether the driver reported an OD feature as usable.
    ///
    /// The show handlers emit nothing at all when the feature is unsupported, so a present
    /// and readable file proves only that amdgpu created the attribute.
    fn feature_is_supported(content: &str, header: &str) -> bool {
        content.contains(header)
    }

    /// The Zero RPM Enable path, but only when the driver reports the feature as usable.
    async fn get_zero_rpm_enable_path(device_path: &Path, io: &DeviceIo) -> Option<PathBuf> {
        let path = device_path.join("gpu_od/fan_ctrl/fan_zero_rpm_enable");
        io.read_text(&path)
            .await
            .ok()
            .filter(|content| Self::feature_is_supported(content, HEADER_ZERO_RPM_ENABLE))
            .map(|_| path)
    }

    async fn get_zero_rpm_stop_temp_with_range(
        device_path: &Path,
        io: &DeviceIo,
    ) -> Result<(Option<PathBuf>, RangeInclusive<CurveTemp>)> {
        let mut zero_rpm_stop_temp_min: CurveTemp = 0;
        let mut zero_rpm_stop_temp_max: CurveTemp = 0;
        let zero_rpm_stop_temp_path =
            device_path.join("gpu_od/fan_ctrl/fan_zero_rpm_stop_temperature");
        let supported_content = io
            .read_text(&zero_rpm_stop_temp_path)
            .await
            .ok()
            .filter(|content| Self::feature_is_supported(content, HEADER_ZERO_RPM_STOP_TEMP));
        let zero_rpm_stop_temp = if let Some(zero_rpm_stop_temp_content) = supported_content {
            let regex_zero_rpm_stop_limits_temp = Regex::new(PATTERN_ZERO_RPM_STOP_LIMITS_TEMP)?;
            for line in zero_rpm_stop_temp_content.lines() {
                if let Some(stop_limits_temp_cap) = regex_zero_rpm_stop_limits_temp.captures(line) {
                    zero_rpm_stop_temp_min = stop_limits_temp_cap
                        .name("temp_min")
                        .unwrap()
                        .as_str()
                        .parse()?;
                    zero_rpm_stop_temp_max = stop_limits_temp_cap
                        .name("temp_max")
                        .unwrap()
                        .as_str()
                        .parse()?;
                }
            }
            Some(zero_rpm_stop_temp_path)
        } else {
            None
        };
        let zero_rpm_stop_temp_range = zero_rpm_stop_temp_min..=zero_rpm_stop_temp_max;
        Ok((zero_rpm_stop_temp, zero_rpm_stop_temp_range))
    }

    /// Builds a device for each GPU `init_devices` detected.
    ///
    /// Takes the detection result rather than detecting again: detection reads every init
    /// attribute and starts each GPU's `ccio-amdgpu` thread, so a second pass would double both.
    #[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
    pub async fn initialize_amd_devices(
        &mut self,
        amd_drivers: Vec<AMDDriverInfo>,
    ) -> Result<HashMap<UID, DeviceLock>> {
        assert!(
            amd_drivers.len() < usize::from(u8::MAX),
            "AMD GPU type indexes fit in a u8"
        );
        let mut devices = HashMap::with_capacity(amd_drivers.len());
        let poll_rate = self.config.get_settings()?.poll_rate;
        // Detection cached each GPU's `uevent`, so this starts a thread only if one was not.
        let identity =
            IdentityReader::start("gpu-init", device_io::reply_timeout_from(&self.config));
        for (index, amd_driver) in amd_drivers.into_iter().enumerate() {
            let id = index as u8 + 1;
            let mut channels = HashMap::new();
            let (min_duty, max_duty) = Self::get_min_max_duty(amd_driver.fan_curve_info.as_ref());
            let fan_is_controllable = Self::get_fan_is_controllable(&amd_driver);
            let supports_internal_profiles = amd_driver
                .fan_curve_info
                .as_ref()
                .is_some_and(|fc| fc.changeable);
            for channel in &amd_driver.hwmon.channels {
                match channel.hwmon_type {
                    HwmonChannelType::Fan => {
                        let extension = if supports_internal_profiles {
                            Some(ChannelExtensionNames::AmdRdnaGpu)
                        } else {
                            None
                        };
                        let channel_info = ChannelInfo {
                            label: channel.label.clone(),
                            kind: ChannelKind::Speed(SpeedOptions {
                                extension,
                                fixed_enabled: fan_is_controllable,
                                min_duty,
                                max_duty,
                            }),
                        };
                        channels.insert(channel.name.clone(), channel_info);
                    }
                    HwmonChannelType::Load => {
                        let channel_info = ChannelInfo {
                            label: channel.label.clone(),
                            kind: ChannelKind::InfoOnly,
                        };
                        channels.insert(channel.name.clone(), channel_info);
                    }
                    HwmonChannelType::Freq => {
                        let label_base = channel
                            .label
                            .as_ref()
                            .map_or_else(|| channel.name.to_title_case(), |l| l.to_title_case());
                        let channel_info = ChannelInfo {
                            label: Some(format!("{GPU_FREQ_NAME} {label_base}")),
                            kind: ChannelKind::InfoOnly,
                        };
                        channels.insert(channel.name.clone(), channel_info);
                    }
                    HwmonChannelType::Power => {
                        let label_ext = channel
                            .label
                            .as_ref()
                            .map(|l| format!(" {l}"))
                            .unwrap_or_default();
                        let channel_info = ChannelInfo {
                            label: Some(format!("{GPU_POWER_NAME}{label_ext}")),
                            kind: ChannelKind::InfoOnly,
                        };
                        channels.insert(channel.name.clone(), channel_info);
                    }
                    HwmonChannelType::Temp | HwmonChannelType::PowerCap => (),
                }
            }
            let amd_status = self.get_amd_status(&amd_driver).await;
            self.amd_preloaded_statuses
                .borrow_mut()
                .insert(id, amd_status.clone());
            let temps = amd_driver
                .hwmon
                .channels
                .iter()
                .filter(|channel| channel.hwmon_type == HwmonChannelType::Temp)
                .map(|channel| {
                    let label_base = channel
                        .label
                        .as_ref()
                        .map_or_else(|| channel.name.to_title_case(), |l| l.to_title_case());
                    (
                        channel.name.clone(),
                        TempInfo {
                            label: format!("{GPU_TEMP_NAME} {label_base}"),
                            number: channel.number,
                        },
                    )
                })
                .collect();
            let (temp_min, temp_max) = Self::get_min_max_temps(amd_driver.fan_curve_info.as_ref());
            let mut device = Device::new(
                amd_driver.hwmon.name.clone(),
                DeviceType::GPU,
                id,
                None,
                DeviceInfo {
                    temps,
                    channels,
                    temp_min,
                    temp_max,
                    profile_max_length: amd_driver
                        .fan_curve_info
                        .as_ref()
                        .map_or(17, |fc| fc.fan_curve.points.len() as u8),
                    model: amd_driver.hwmon.model.clone(),
                    details: amd_driver.hwmon.details.clone(),
                    amd_gpu_overdrive: if amd_driver.uses_pmfw_fan_control() {
                        Some(amd_driver.overdrive_enabled)
                    } else {
                        None
                    },
                    driver_info: DriverInfo {
                        drv_type: DriverType::Kernel,
                        name: devices::get_device_driver_name(&amd_driver.hwmon.path),
                        version: sysinfo::System::kernel_version().ok(),
                        locations: Self::get_driver_locations(&amd_driver.hwmon.path, &identity)
                            .await,
                    },
                    ..Default::default()
                },
                Some(amd_driver.hwmon.u_id.clone()),
                poll_rate,
            );
            if let Some(write_time) = amd_driver.hwmon.io.write_time() {
                device.write_time = write_time;
            }
            let status = Status {
                channels: amd_status.0,
                temps: amd_status.1,
                ..Default::default()
            };
            device.initialize_status_history_with(status, poll_rate);
            self.amd_driver_infos
                .insert(device.uid.clone(), Rc::new(amd_driver));
            devices.insert(device.uid.clone(), Rc::new(RefCell::new(device)));
        }
        if log::max_level() >= log::LevelFilter::Debug {
            info!("Initialized AMD HwmonInfos: {:?}", self.amd_driver_infos);
        }
        self.amd_devices.clone_from(&devices);
        Ok(devices)
    }

    fn get_min_max_duty(fan_curve_info: Option<&FanCurveInfo>) -> (Duty, Duty) {
        if let Some(fan_curve_info) = fan_curve_info {
            if fan_curve_info.zero_rpm.is_none() {
                // otherwise we have full range and can use the standard defaults
                return (
                    fan_curve_info.speed_range.start().to_owned(),
                    fan_curve_info.speed_range.end().to_owned(),
                );
            }
        }
        (0, 100) // Standard Defaults
    }

    fn get_min_max_temps(fan_curve_info: Option<&FanCurveInfo>) -> (CurveTemp, CurveTemp) {
        if let Some(fan_curve_info) = fan_curve_info {
            (
                fan_curve_info.temperature_range.start().to_owned(),
                fan_curve_info.temperature_range.end().to_owned(),
            )
        } else {
            (0, 150) // Standard Defaults
        }
    }

    /// If `FanCurve` is present, we check if fan control is enabled, otherwise it must use
    /// the standard pwm sysfs interface (pre-RDNA3).
    fn get_fan_is_controllable(amd_driver: &AMDDriverInfo) -> bool {
        if let Some(fan_curve_info) = &amd_driver.fan_curve_info {
            // RDNA3/4 with parsed fan curve: controllable only if overdrive enabled
            fan_curve_info.changeable
        } else if amd_driver.uses_pmfw_fan_control() {
            // RDNA3/4 without a readable fan curve (overdrive off or gpu_od absent):
            // the legacy pwm interface returns EINVAL, so the fan only becomes
            // controllable once overdrive is enabled and the curve appears.
            amd_driver.overdrive_enabled
        } else {
            // Pre-RDNA3: standard hwmon controls, always controllable
            true
        }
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

    pub async fn get_amd_status(
        &self,
        amd_driver: &AMDDriverInfo,
    ) -> (Vec<ChannelStatus>, Vec<TempStatus>) {
        let channel_count = amd_driver.hwmon.channels.len();
        let mut channels = Vec::with_capacity(channel_count);
        let mut temps = Vec::with_capacity(channel_count);
        self.read_amd_status(amd_driver, &mut channels, &mut temps)
            .await;
        (channels, temps)
    }

    /// Reads one GPU's status into its spare buffers, then swaps them with last tick's, which
    /// become the spare. So a snapshot taken during the read sees last tick's status, and a tick
    /// reading the same channels as the one before last keeps every name.
    pub async fn preload_amd_status(&self, type_index: TypeIndex, amd_driver: &AMDDriverInfo) {
        let (mut channels, mut temps) = std::mem::take(
            self.amd_spare_statuses
                .borrow_mut()
                .entry(type_index)
                .or_default(),
        );
        self.read_amd_status(amd_driver, &mut channels, &mut temps)
            .await;
        let spare = self
            .amd_preloaded_statuses
            .borrow_mut()
            .insert(type_index, (channels, temps))
            .unwrap_or_default();
        self.amd_spare_statuses
            .borrow_mut()
            .insert(type_index, spare);
    }

    /// Reads one GPU's status into `channels` and `temps` in place, leaving them as
    /// `get_amd_status` would build them. A tick that reads the same channels as the last keeps
    /// every name.
    pub async fn read_amd_status(
        &self,
        amd_driver: &AMDDriverInfo,
        channels: &mut Vec<ChannelStatus>,
        temps: &mut Vec<TempStatus>,
    ) {
        let hwmon = &amd_driver.hwmon;
        let typed = |hwmon_type: HwmonChannelType| {
            hwmon
                .channels
                .iter()
                .filter(move |channel| channel.hwmon_type == hwmon_type)
        };
        let mut refill = StatusRefill::new(channels, temps);
        let full = |_: &HwmonChannelInfo| fans::FanRead::Full;
        fans::read_fan_statuses(
            hwmon,
            typed(HwmonChannelType::Fan),
            full,
            |channel, reading| {
                if let fans::FanReading::Full { rpm, duty } = reading {
                    let sample = ChannelSample {
                        rpm,
                        duty,
                        ..Default::default()
                    };
                    refill.channel(&channel.name, sample);
                }
            },
        )
        .await;
        let load_sample = |load| ChannelSample {
            duty: Some(load),
            ..Default::default()
        };
        if let Some(fdinfo) = &amd_driver.fdinfo_load {
            let load = self.sample_fdinfo_load(fdinfo).await;
            refill.channel(GPU_LOAD_NAME, load_sample(load));
        } else {
            Self::read_loads(amd_driver, |channel, load| {
                refill.channel(&channel.name, load_sample(load));
            })
            .await;
        }
        freqs::read_freqs(hwmon, |channel, freq| {
            let sample = ChannelSample {
                freq: Some(freq),
                ..Default::default()
            };
            refill.channel(&channel.name, sample);
        })
        .await;
        power::read_watts(hwmon, typed(HwmonChannelType::Power), |channel, watts| {
            if let Some(watts) = watts {
                let sample = ChannelSample {
                    watts: Some(watts),
                    ..Default::default()
                };
                refill.channel(&channel.name, sample);
            }
        })
        .await;
        temps::read_temps(hwmon, typed(HwmonChannelType::Temp), |channel, temp| {
            if let Some(temp) = temp {
                refill.temp(&channel.name, temp);
            }
        })
        .await;
        drop(refill);
        // Each hwmon channel reports at most once, plus the fdinfo load.
        debug_assert!(channels.len() <= hwmon.channels.len() + 1);
        debug_assert!(temps.len() <= typed(HwmonChannelType::Temp).count());
    }

    /// Reads each load channel, calling `on_load` with the percent of each that read.
    async fn read_loads<'a>(
        driver: &'a AMDDriverInfo,
        mut on_load: impl FnMut(&'a HwmonChannelInfo, f64),
    ) {
        for channel in &driver.hwmon.channels {
            if channel.hwmon_type != HwmonChannelType::Load {
                continue;
            }
            // `gpu_busy_percent` has a slot like every other per-tick attribute, so it keeps its
            // descriptor across ticks. The path is only built if detection never registered one.
            let result = driver
                .hwmon
                .io
                .read_one(channel.read_slot.value, || {
                    driver.device_path.join("gpu_busy_percent")
                })
                .await
                .and_then(fans::check_parsing_8);
            if let Ok(load) = result {
                on_load(channel, f64::from(load));
            }
        }
    }

    pub fn update_all_statuses(&self, timestamp: DateTime<Local>) {
        let preloaded_statuses_map = self.amd_preloaded_statuses.borrow();
        for (uid, amd_driver) in &self.amd_driver_infos {
            let Some(device_lock) = self.amd_devices.get(uid) else {
                continue;
            };
            let device_index = device_lock.borrow().type_index;
            let Some((channels, temps)) = preloaded_statuses_map.get(&device_index) else {
                error!("There is no status preloaded for this AMD device: {device_index}");
                continue;
            };
            trace!(
                "Device: {} status updated: {temps:?} {channels:?}",
                amd_driver.hwmon.name
            );
            let mut device = device_lock.borrow_mut();
            device.write_status(timestamp).write_all(temps, channels);
        }
    }

    /// Whether the daemon has driven this channel. A reset writes to nothing else, so what the
    /// firmware or another tool set is not overwritten.
    pub fn is_channel_taken(&self, device_uid: &UID, channel_name: &str) -> bool {
        self.amd_driver_infos
            .get(device_uid)
            .is_some_and(|info| info.hwmon.taken_channels.is_taken(channel_name))
    }

    pub async fn reset_amd_to_default(&self, device_uid: &UID, channel_name: &str) -> Result<()> {
        let amd_hwmon_info = self
            .amd_driver_infos
            .get(device_uid)
            .with_context(|| "Hwmon Info should exist")?;
        let taken_channels = &amd_hwmon_info.hwmon.taken_channels;
        if let Some(fan_curve_info) = &amd_hwmon_info.fan_curve_info {
            if fan_curve_info.changeable {
                Self::reset_fan_curve_and_zero_rpm(fan_curve_info, &amd_hwmon_info.hwmon.io)
                    .await
                    .inspect(|()| taken_channels.release_device())
            } else {
                Err(anyhow!(
                    "PMFW Fan Curve control is present for this device, but not enabled"
                ))
            }
        } else {
            let channel_info = amd_hwmon_info
                .hwmon
                .channels
                .iter()
                .find(|channel| {
                    channel.hwmon_type == HwmonChannelType::Fan && channel.name == channel_name
                })
                .with_context(|| format!("Searching for channel name: {channel_name}"))?;
            fans::set_pwm_enable_to_default_or_auto(
                &amd_hwmon_info.hwmon.path,
                channel_info,
                &amd_hwmon_info.hwmon.io,
            )
            .await
            .inspect(|()| taken_channels.release(channel_name))
        }
    }

    /// Returns the whole fan control interface to firmware automatic mode.
    ///
    /// For the reset-to-default and shutdown paths, where the curve itself must be given back.
    /// Zero RPM goes back to its boot default, which is enabled on most RDNA3/4 cards. Each
    /// restore commits by itself, since the kernel falls through from restore into commit.
    ///
    /// Every restore is attempted, so one failure hands back what it can, then any error returns:
    /// firmware keeps a stop temperature that was not restored, so the card stays taken. The
    /// curve's error returns first, as the fan is still on our curve and Zero RPM's are warned.
    async fn reset_fan_curve_and_zero_rpm(
        fan_curve_info: &FanCurveInfo,
        io: &DeviceIo,
    ) -> Result<()> {
        let mut zero_rpm_reset = Ok(());
        if let Some(zero_rpm_path) = &fan_curve_info.zero_rpm {
            zero_rpm_reset = io
                .write_value(zero_rpm_path, b"r\n".to_vec())
                .await
                .with_context(|| "Resetting Zero RPM Enable")
                .inspect_err(|err| warn!("{err:#}"));
        }
        let mut stop_temp_reset = Ok(());
        if let Some(zero_rpm_stop_temp_path) = &fan_curve_info.zero_rpm_stop_temp {
            stop_temp_reset = io
                .write_value(zero_rpm_stop_temp_path, b"r\n".to_vec())
                .await
                .with_context(|| "Resetting Zero RPM Stop Temperature")
                .inspect_err(|err| warn!("{err:#}"));
        }
        let curve_reset = io
            .write_value(&fan_curve_info.path, b"r\n".to_vec())
            .await
            .with_context(|| "Resetting Fan Curve file to automatic mode");
        curve_reset.and(zero_rpm_reset).and(stop_temp_reset)
    }

    /// PMFW `FAN_CURVE_SPEED` floor for an RDNA3/4 card, `None` for any
    /// device that takes plain hwmon pwm writes. `set_amd_duty` clamps
    /// every non-zero duty into this range, so duties in `1..floor` all
    /// land on the floor.
    pub fn pmfw_duty_floor(&self, device_uid: &UID) -> Option<Duty> {
        let fan_curve_info = self
            .amd_driver_infos
            .get(device_uid)?
            .fan_curve_info
            .as_ref()?;
        fan_curve_info
            .changeable
            .then(|| *fan_curve_info.speed_range.start())
    }

    pub async fn set_amd_duty(
        &self,
        device_uid: &UID,
        channel_name: &str,
        fixed_speed: Duty,
    ) -> Result<()> {
        let amd_driver_info = self
            .amd_driver_infos
            .get(device_uid)
            .with_context(|| "Hwmon Info should exist")?;
        // RDNA3/4 Fan Curve logic:
        if let Some(fan_curve_info) = &amd_driver_info.fan_curve_info {
            if fan_curve_info.changeable.not() {
                return Err(anyhow!(
                    "PMFW Fan Curve control is present for this device, but not enabled. Please see documentation."
                ));
            }
            amd_driver_info.hwmon.taken_channels.mark_device();
            Self::set_pmfw_duty(fan_curve_info, fixed_speed, &amd_driver_info.hwmon.io)
                .await
                .map_err(|err| {
                    anyhow!(
                        "Error setting PMFW device duty of {fixed_speed}% on {} - {err}",
                        amd_driver_info.hwmon.name
                    )
                })
        } else if amd_driver_info.uses_pmfw_fan_control() {
            // RDNA3/4 without a usable PMFW fan curve: the legacy pwm interface
            // returns EINVAL on these cards, so refuse with actionable guidance
            // rather than attempting a write that cannot succeed.
            Err(anyhow!(
                "Fan control on this RDNA3/4 GPU requires AMD GPU Overdrive to be enabled. \
                Enable it in the device's Advanced Settings, then reboot."
            ))
        } else {
            // Standard HWMon Fan controls (pre-RDNA3):
            let channel_info = amd_driver_info
                .hwmon
                .channels
                .iter()
                .find(|channel| {
                    channel.hwmon_type == HwmonChannelType::Fan && channel.name == channel_name
                })
                .with_context(|| "Searching for channel name")?;
            amd_driver_info.hwmon.taken_channels.mark(channel_name);
            fans::set_pwm_enable_if_not_already(
                fans::PWM_ENABLE_MANUAL_VALUE,
                &amd_driver_info.hwmon.path,
                channel_info,
                &amd_driver_info.hwmon.io,
            )
            .await?;
            fans::set_pwm_duty(
                &amd_driver_info.hwmon.path,
                channel_info,
                fixed_speed,
                &amd_driver_info.hwmon.io,
            )
            .await
            .map_err(|err| {
                anyhow!(
                    "Error on {}:{channel_name} for device duty {fixed_speed}% - {err}",
                    amd_driver_info.hwmon.name
                )
            })
        }
    }

    /// Applies a fixed duty as a flat curve.
    ///
    /// A duty of 0 turns Zero RPM on, with the stop temperature at its highest so the fan
    /// stays stopped as long as it can, and the floor curve for above it. Any other duty turns
    /// Zero RPM off, which would otherwise stop a fan asked to spin.
    async fn set_pmfw_duty(fan_curve_info: &FanCurveInfo, duty: Duty, io: &DeviceIo) -> Result<()> {
        debug_assert!(fan_curve_info.changeable);
        if duty == 0 {
            if fan_curve_info.zero_rpm.is_some() {
                let stop_temperature_celsius = fan_curve_info
                    .zero_rpm_stop_temp
                    .as_ref()
                    .map(|_| *fan_curve_info.zero_rpm_stop_temp_range.end());
                let floor_duty = *fan_curve_info.speed_range.start();
                let floor_curve = Self::create_flat_curve(fan_curve_info, floor_duty);
                let zero_rpm = ZeroRpm::On {
                    stop_temperature_celsius,
                };
                return Self::apply_fan_ctrl(fan_curve_info, zero_rpm, floor_curve, io).await;
            }
            // Without a Zero RPM file the fan cannot be stopped from here, so a zero duty
            // falls through and clamps to the floor.
        }
        let flat_curve = Self::create_flat_curve(fan_curve_info, duty);
        Self::apply_fan_ctrl(fan_curve_info, ZeroRpm::Off, flat_curve, io).await
    }

    /// Stages Zero RPM, its stop temperature and every curve point, then commits them once.
    ///
    /// Each staged setting flags its feature for the next upload, and the kernel clears the
    /// flags after every upload. Current PMFW resets any feature an upload does not flag, so
    /// settings committed one by one undo each other: a curve uploaded alone turns Zero RPM back
    /// on, and Zero RPM uploaded alone drops the curve. One commit flags them all. Zero RPM is
    /// staged every time, because an unchanged value still sets its flag, and the kernel skips
    /// the upload when nothing changed.
    ///
    /// A failure to turn Zero RPM off is logged and the curve still goes out, since a spinning
    /// fan is the safe side. A failure to turn it on fails the apply.
    async fn apply_fan_ctrl(
        fan_curve_info: &FanCurveInfo,
        zero_rpm: ZeroRpm,
        fan_curve: FanCurve,
        io: &DeviceIo,
    ) -> Result<()> {
        assert!(fan_curve.points.is_empty().not(), "a curve needs points");
        assert_eq!(
            fan_curve.points.len(),
            fan_curve_info.fan_curve.points.len(),
            "an unstaged point would leave a stale table for the commit"
        );
        let zero_rpm_enable = zero_rpm.is_on();
        if zero_rpm_enable {
            debug_assert!(fan_curve_info.zero_rpm.is_some());
        }
        if let Some(zero_rpm_path) = &fan_curve_info.zero_rpm {
            if let Err(err) = Self::stage_zero_rpm(zero_rpm_path, zero_rpm_enable, io).await {
                if zero_rpm_enable {
                    return Err(err);
                }
                error!("{err}. Applying the Fan Curve anyway, so the fan may still stop at idle");
            }
        }
        if let ZeroRpm::On {
            stop_temperature_celsius: Some(temp),
        } = zero_rpm
        {
            debug_assert!(fan_curve_info.zero_rpm_stop_temp.is_some());
            debug_assert!(fan_curve_info.zero_rpm_stop_temp_range.contains(&temp));
            if let Some(stop_temp_path) = &fan_curve_info.zero_rpm_stop_temp {
                Self::stage_zero_rpm_stop_temp(stop_temp_path, temp, io).await?;
            }
        }
        Self::set_fan_curve(fan_curve, &fan_curve_info.path, io).await
    }

    /// Stages Zero RPM on or off. Nothing reaches the firmware until the next commit.
    async fn stage_zero_rpm(zero_rpm_path: &Path, enable: bool, io: &DeviceIo) -> Result<()> {
        let binary_bool = u8::from(enable);
        io.write_value(zero_rpm_path, format!("{binary_bool}\n").into_bytes())
            .await
            .map_err(|err| anyhow!("Error applying {binary_bool} to Zero RPM Enable: {err}"))
    }

    /// Stages the Zero RPM stop temperature. Nothing reaches the firmware until the next commit.
    async fn stage_zero_rpm_stop_temp(
        stop_temp_path: &Path,
        temp: CurveTemp,
        io: &DeviceIo,
    ) -> Result<()> {
        io.write_value(stop_temp_path, format!("{temp}\n").into_bytes())
            .await
            .map_err(|err| anyhow!("Error applying {temp} to Zero RPM Stop Temperature: {err}"))
    }

    /// Stages every curve point and commits them as one table.
    ///
    /// A point write only stages a value; the commit uploads all points at once and flips the
    /// firmware into manual curve mode, where it validates every point. Points that were never
    /// staged keep whatever the last reset left, which on a card with no custom curve is 0C/0%,
    /// below both minimums. Committing that half-written table is rejected with `EIO`
    /// (`OD_FAN_CURVE_PWM_ERROR`), so a failed point write must abandon the commit and reset
    /// back to automatic rather than leave the table poisoned.
    async fn set_fan_curve(
        fan_curve: FanCurve,
        fan_curve_path: &Path,
        io: &DeviceIo,
    ) -> Result<()> {
        for (i, (temp, duty)) in fan_curve.points.into_iter().enumerate() {
            let Err(err) = io
                .write_value(fan_curve_path, format!("{i} {temp} {duty}\n").into_bytes())
                .await
            else {
                continue;
            };
            // Only a partially staged table needs discarding. Failing on the first point
            // means nothing was staged, and resetting would throw away the curve that is
            // currently applied and hand the fan back to firmware automatic control.
            if i > 0 {
                Self::reset_fan_curve(fan_curve_path, io).await;
            }
            return Err(anyhow!(
                "Error applying '{i} {temp} {duty}' to Fan Curve: {err}"
            ));
        }
        io.write_value(fan_curve_path, b"c\n".to_vec())
            .await
            .map_err(|err| Self::describe_commit_error(&err))
    }

    /// Explains a fan curve commit failure, since the bare errno is not actionable.
    ///
    /// `EIO` means PMFW rejected the uploaded `OverDrive` table and named the reason in the
    /// kernel log. The reason we cannot recover from is a stale unsupported feature bit left
    /// staged by a write to an unsupported Zero RPM endpoint, which disables `OverDrive` for
    /// the rest of the boot.
    fn describe_commit_error(err: &anyhow::Error) -> anyhow::Error {
        if Self::is_firmware_rejection(err).not() {
            return anyhow!("Error committing Fan Curve changes: {err}");
        }
        anyhow!(
            "Error committing Fan Curve changes: {err}. The GPU firmware rejected the \
            OverDrive table. Search the kernel log for 'Invalid overdrive table content' \
            for the reason. If it reports OD_UNSUPPORTED_FEATURE, this GPU's OverDrive is \
            disabled until the amdgpu module is reloaded or the machine is rebooted."
        )
    }

    fn is_firmware_rejection(err: &anyhow::Error) -> bool {
        err.downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            .is_some_and(|errno| errno == libc::EIO)
    }

    /// Returns the curve to firmware automatic mode, discarding anything staged.
    ///
    /// The kernel falls through from restore into commit, so this needs no separate commit.
    async fn reset_fan_curve(fan_curve_path: &Path, io: &DeviceIo) {
        if let Err(err) = io.write_value(fan_curve_path, b"r\n".to_vec()).await {
            error!("Error resetting Fan Curve to automatic mode: {err}");
        }
    }

    /// Creates a "flat" fan curve by setting the duty with the `temp_min` and all the rest of
    /// the points set to `temp_max`. This allows `CoolerControl` to handle Profiles and Functions
    /// natively, which the firmware cannot do.
    fn create_flat_curve(fan_curve_info: &FanCurveInfo, duty: Duty) -> FanCurve {
        let clamped_duty = if fan_curve_info.speed_range.contains(&duty) {
            duty
        } else {
            debug!(
                "AMD GPU RDNA 3 - Only fan duties within range of {}% to {}% are allowed. \
                Clamping passed duty of {duty}% to nearest limit",
                fan_curve_info.speed_range.start(),
                fan_curve_info.speed_range.end(),
            );
            *fan_curve_info
                .speed_range
                .end()
                .min(fan_curve_info.speed_range.start().max(&duty))
        };
        let mut new_fan_curve = FanCurve::default();
        new_fan_curve
            .points
            .push((*fan_curve_info.temperature_range.start(), clamped_duty));
        for _ in 1..fan_curve_info.fan_curve.points.len() {
            new_fan_curve
                .points
                .push((*fan_curve_info.temperature_range.end(), clamped_duty));
        }
        new_fan_curve
    }

    /// Applies a speed profile to the GPU's fan curve.
    /// This is only supported on Navi3x (RDNA 3/7000 series) or newer devices.
    pub async fn set_amd_fan_curve(
        &self,
        device_uid: &UID,
        speed_profile: &[(Temp, Duty)],
    ) -> Result<()> {
        let amd_driver_info = self
            .amd_driver_infos
            .get(device_uid)
            .with_context(|| "Hwmon Info should exist")?;
        let Some(fan_curve_info) = &amd_driver_info.fan_curve_info else {
            return Err(anyhow!(
                "Applying Internal Profiler Error: device_uid: {device_uid}. \
                Only AMD GPU's with fan curves are supported."
            ));
        };
        if fan_curve_info.changeable.not() {
            return Err(anyhow!(
                "Applying Internal Profiler Error: PMFW Fan Curve control is present for this device, \
                but not enabled. Please see the documentation about enabling this in the kernel."
            ));
        }
        amd_driver_info.hwmon.taken_channels.mark_device();
        Self::set_pmfw_profile(fan_curve_info, speed_profile, &amd_driver_info.hwmon.io)
            .await
            .map_err(|err| {
                anyhow!(
                    "Error setting PMFW fan curve (device duty) of {speed_profile:?} on {} - {err}",
                    amd_driver_info.hwmon.name
                )
            })
    }

    /// Applies a speed profile as the firmware curve.
    ///
    /// Zero RPM follows the profile: on when the profile reaches 0, off otherwise, so the
    /// firmware never stops a fan the profile wants spinning.
    async fn set_pmfw_profile(
        fan_curve_info: &FanCurveInfo,
        speed_profile: &[(Temp, Duty)],
        io: &DeviceIo,
    ) -> Result<()> {
        debug_assert!(fan_curve_info.changeable);
        let zero_rpm = Self::profile_zero_rpm(fan_curve_info, speed_profile);
        let fan_curve = Self::create_fan_curve(fan_curve_info, speed_profile, zero_rpm.is_on());
        Self::apply_fan_ctrl(fan_curve_info, zero_rpm, fan_curve, io).await
    }

    /// Whether a profile turns Zero RPM on, and the stop temperature to stage with it.
    ///
    /// The stop temperature is where the profile reaches 0. Without a stop temperature file,
    /// the firmware's own threshold applies.
    fn profile_zero_rpm(fan_curve_info: &FanCurveInfo, speed_profile: &[(Temp, Duty)]) -> ZeroRpm {
        if fan_curve_info.zero_rpm.is_none() {
            return ZeroRpm::Off;
        }
        if fan_curve_info.zero_rpm_stop_temp.is_some() {
            let stop_temp = Self::find_zero_rpm_stop_temp(fan_curve_info, speed_profile);
            return stop_temp.map_or(ZeroRpm::Off, |temp| ZeroRpm::On {
                stop_temperature_celsius: Some(temp),
            });
        }
        let reaches_zero = speed_profile.iter().any(|(_, duty)| *duty < 1);
        if reaches_zero {
            return ZeroRpm::On {
                stop_temperature_celsius: None,
            };
        }
        ZeroRpm::Off
    }

    /// Returns the temperature at which the fan curve hits 0.
    /// If the fan curve never hits 0, returns None.
    /// We use this to auto-set the `zero_rpm_stop_temp`.
    fn find_zero_rpm_stop_temp(
        fan_curve_info: &FanCurveInfo,
        speed_profile: &[(Temp, Duty)],
    ) -> Option<CurveTemp> {
        // We don't need to interpolate here really, we can just reverse check the points to find
        // the first point that hits 0.
        // (as the curve can never go below 0, and it therefore has to be a point)
        speed_profile.iter().rev().find_map(|(temp, duty)| {
            if duty < &1 {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                let curve_temp = temp.round() as CurveTemp;
                let clamped_temp = if fan_curve_info.zero_rpm_stop_temp_range.contains(&curve_temp) {
                    curve_temp
                } else {
                    warn!(
                    "AMD GPU RDNA - Only zero_rpm stop temps within range of {}C to {}C are allowed. \
                Clamping passed temp of {curve_temp}% to nearest limit",
                    fan_curve_info.zero_rpm_stop_temp_range.start(),
                    fan_curve_info.zero_rpm_stop_temp_range.end(),
                );
                    *fan_curve_info
                        .zero_rpm_stop_temp_range
                        .end()
                        .min(fan_curve_info.zero_rpm_stop_temp_range.start().max(&curve_temp))
                };
                return Some(clamped_temp);
            }
            None
        })
    }

    /// Returns a sanitized fan curve with clamped values.
    fn create_fan_curve(
        fan_curve_info: &FanCurveInfo,
        speed_profile: &[(Temp, Duty)],
        set_zero_rpm: bool,
    ) -> FanCurve {
        let mut fan_curve = FanCurve::default();
        let fan_curve_length = fan_curve_info.fan_curve.points.len();
        let capped_profile = Self::cap_speed_profile(speed_profile, fan_curve_length);
        let capped_profile_length = capped_profile.len();
        for (temp, duty) in capped_profile {
            let clamped_duty = if fan_curve_info.speed_range.contains(&duty) {
                duty
            } else {
                if set_zero_rpm.not() && duty != 0 {
                    warn!(
                        "AMD GPU RDNA - Only fan duties within range of {}% to {}% are allowed. \
                    Clamping passed duty of {duty}% to nearest limit",
                        fan_curve_info.speed_range.start(),
                        fan_curve_info.speed_range.end(),
                    );
                }
                *fan_curve_info
                    .speed_range
                    .end()
                    .min(fan_curve_info.speed_range.start().max(&duty))
            };
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let temp_integer = temp.round() as CurveTemp;
            let clamped_temp = if fan_curve_info.temperature_range.contains(&temp_integer) {
                temp_integer
            } else {
                warn!(
                    "AMD GPU RDNA - Only fan curve temps within range of {}C to {}C are allowed. \
                Clamping passed temp of {temp_integer}% to nearest limit",
                    fan_curve_info.temperature_range.start(),
                    fan_curve_info.temperature_range.end(),
                );
                *fan_curve_info
                    .temperature_range
                    .end()
                    .min(fan_curve_info.temperature_range.start().max(&temp_integer))
            };
            fan_curve.points.push((clamped_temp, clamped_duty));
        }
        let last_point = *fan_curve
            .points
            .last()
            .expect("Should be at least one point");
        // add any missing points:
        for _ in capped_profile_length..fan_curve_length {
            fan_curve.points.push((last_point.0, last_point.1));
        }
        fan_curve
    }

    /// Caps the speed profile to the max number of points allowed by the fan curve.
    ///
    /// If the speed profile is longer than the fan curve, we truncate the speed profile to the
    /// max number of points allowed by the fan curve. We keep the last point as reference for
    /// the fan curve, safety-wise, but allow setting it truncated.
    fn cap_speed_profile(
        speed_profile: &[(Temp, Duty)],
        fan_curve_length: usize,
    ) -> Vec<(Temp, Duty)> {
        let mut capped_profile = speed_profile.to_vec();
        if capped_profile.len() > fan_curve_length {
            warn!(
                "AMD GPU RDNA - Max {fan_curve_length} fan curve points are allowed. \
                Truncating speed profile with {} points. Please adjust the \
                Graph Profile to match the number of points allowed by the device fan curve.",
                capped_profile.len()
            );
            capped_profile.truncate(fan_curve_length - 1); // remove all but the last point
            capped_profile.push(speed_profile.last().copied().unwrap_or((100., 100_u8)));
        }
        capped_profile
    }
}

/// The Zero RPM setting an apply stages with its curve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZeroRpm {
    /// The firmware never stops the fan.
    Off,
    /// The fan stops below the stop temperature, or the firmware's own threshold without one.
    On {
        stop_temperature_celsius: Option<CurveTemp>,
    },
}

impl ZeroRpm {
    fn is_on(self) -> bool {
        matches!(self, Self::On { .. })
    }
}

#[derive(Debug, Clone)]
pub struct AMDDriverInfo {
    pub hwmon: HwmonDriverInfo,
    device_path: PathBuf,
    pub fan_curve_info: Option<FanCurveInfo>,
    /// Whether the `gpu_od/fan_ctrl/` directory exists (RDNA3/4 indicator).
    /// Only present once overdrive is enabled, so absence does not rule out RDNA3/4.
    has_rdna_fan_ctrl: bool,
    /// Whether the ppfeaturemask has the overdrive bit enabled.
    overdrive_enabled: bool,
    /// RDNA3 (GFX11) or newer discrete GPU, detected via libdrm independently of
    /// the `gpu_od` interface. Lets us identify PMFW cards even when overdrive is
    /// disabled (so `gpu_od/fan_ctrl` is absent). False when libdrm is unavailable.
    is_rdna3_or_newer: bool,
    /// Set when the hwmon load sensor is unsupported and load is sourced from
    /// DRM fdinfo instead. The matching per-device delta state lives in
    /// `GpuAMD::amd_fdinfo_state`.
    fdinfo_load: Option<FdInfoLoad>,
}

impl AMDDriverInfo {
    /// A pre-RDNA3 card with only its hwmon side set, for tests outside this module.
    #[cfg(test)]
    pub fn for_test(hwmon: HwmonDriverInfo) -> Self {
        Self {
            hwmon,
            device_path: PathBuf::default(),
            fan_curve_info: None,
            has_rdna_fan_ctrl: false,
            overdrive_enabled: false,
            is_rdna3_or_newer: false,
            fdinfo_load: None,
        }
    }

    /// An RDNA3/4 card with a five point firmware curve, for tests outside this module.
    #[cfg(test)]
    pub fn for_test_with_fan_curve(
        hwmon: HwmonDriverInfo,
        fan_curve_path: PathBuf,
        changeable: bool,
    ) -> Self {
        Self {
            fan_curve_info: Some(FanCurveInfo {
                fan_curve: FanCurve {
                    points: vec![(0, 0); 5],
                },
                changeable,
                temperature_range: RangeInclusive::new(25, 100),
                speed_range: RangeInclusive::new(15, 100),
                path: fan_curve_path,
                zero_rpm: None,
                zero_rpm_stop_temp: None,
                zero_rpm_stop_temp_range: RangeInclusive::new(30, 80),
            }),
            has_rdna_fan_ctrl: true,
            ..Self::for_test(hwmon)
        }
    }

    /// As `for_test_with_fan_curve`, with both Zero RPM files.
    #[cfg(test)]
    pub fn for_test_with_zero_rpm(
        hwmon: HwmonDriverInfo,
        fan_curve_path: PathBuf,
        zero_rpm_path: PathBuf,
        zero_rpm_stop_temp_path: PathBuf,
    ) -> Self {
        let mut driver = Self::for_test_with_fan_curve(hwmon, fan_curve_path, true);
        if let Some(fan_curve_info) = &mut driver.fan_curve_info {
            fan_curve_info.zero_rpm = Some(zero_rpm_path);
            fan_curve_info.zero_rpm_stop_temp = Some(zero_rpm_stop_temp_path);
        }
        driver
    }

    /// Whether this card uses the RDNA3/4 PMFW fan-curve interface, for which the
    /// legacy hwmon pwm controls are non-functional (EINVAL). True if libdrm
    /// identified it as RDNA3+ or the `gpu_od/fan_ctrl` directory is present.
    fn uses_pmfw_fan_control(&self) -> bool {
        self.is_rdna3_or_newer || self.has_rdna_fan_ctrl
    }
}

/// Outcome of probing `gpu_busy_percent` for a GPU's Load channel.
#[derive(Debug)]
enum HwmonLoad {
    /// It answered with a load: the channel.
    Supported(HwmonChannelInfo),
    /// It answered with an error or no load, as on older ASICs: DRM fdinfo stands in.
    Unsupported,
    /// It gave no answer in time, as a GPU waking from D3cold can: no Load channel this start.
    Unanswered,
}

/// Outcome of probing libdrm for an amdgpu device.
enum DrmProbe {
    /// libdrm could not be dynamically loaded (not installed, or a static build).
    LibUnavailable,
    /// libdrm loaded; carries whatever device info could be queried.
    Info(DrmGpuInfo),
}

#[derive(Default)]
struct DrmGpuInfo {
    device_name: Option<String>,
    is_rdna3_or_newer: bool,
}

/// The PMFW (power management firmware) fan curve information.
/// Only available on Navi3x (RDNA 3/7000 series) or newer devices.
#[derive(Debug, Clone)]
pub struct FanCurveInfo {
    /// Fan curve points
    fan_curve: FanCurve,

    /// Whether the fan curve is changeable or not. Determined by the present of the ranges below.
    changeable: bool,

    /// Temperature range allowed in curve points
    temperature_range: RangeInclusive<CurveTemp>,

    /// Fan speed range allowed in curve points
    speed_range: RangeInclusive<Duty>,

    /// The path to the gpu fan curve file
    path: PathBuf,

    /// The optionally supported (Kernel 6.13+) ability to disable the Zero RPM feature.
    /// The Path to the sysfs file if exists.
    zero_rpm: Option<PathBuf>,

    /// The optionally supported (Kernel 6.13+) ability to disable the Zero RPM Stop Temperature
    /// feature. Note: Not likely supported for RDNA4 devices (9000 series)
    /// The Path to the sysfs file if exists.
    zero_rpm_stop_temp: Option<PathBuf>,
    zero_rpm_stop_temp_range: RangeInclusive<CurveTemp>,
}

impl Default for FanCurveInfo {
    fn default() -> Self {
        Self {
            fan_curve: FanCurve::default(),
            changeable: false,
            temperature_range: RangeInclusive::new(0, 0),
            speed_range: RangeInclusive::new(0, 0),
            path: PathBuf::default(),
            zero_rpm: None,
            zero_rpm_stop_temp: None,
            zero_rpm_stop_temp_range: RangeInclusive::new(0, 0),
        }
    }
}

#[derive(Debug, Default, Clone)]
struct FanCurve {
    /// Fan curve points in the (temperature, speed) format
    points: Vec<(CurveTemp, Duty)>,
}

#[cfg(test)]
mod tests {
    use crate::device::Duty;
    use crate::repositories::gpu::amd::{
        AMDDriverInfo, CurveTemp, FanCurve, FanCurveInfo, GpuAMD, HwmonLoad,
        HEADER_ZERO_RPM_ENABLE, HEADER_ZERO_RPM_STOP_TEMP,
    };
    use crate::repositories::hwmon::device_io::DeviceIo;
    use crate::repositories::hwmon::hwmon_repo::HwmonDriverInfo;
    use crate::repositories::hwmon::identity::IdentityReader;
    use nix::libc;
    use std::ops::Not;
    use std::ops::RangeInclusive;
    use std::path::PathBuf;
    use std::time::Duration;

    async fn extract_load_status(driver: &AMDDriverInfo) -> Vec<crate::device::ChannelStatus> {
        let mut loads = Vec::new();
        GpuAMD::read_loads(driver, |channel, load| {
            loads.push(crate::device::ChannelStatus {
                name: channel.name.clone(),
                duty: Some(load),
                ..Default::default()
            });
        })
        .await;
        loads
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_warm_update_stores_the_preloaded_status_without_allocating() {
        // Goal: the update pass writes the preloaded values into the history in place,
        // stamped with the tick's timestamp. Method: one tick warms the stats, then count
        // the allocations of the next.
        use crate::config::Config;
        use crate::device::{ChannelStatus, Device, DeviceInfo, DeviceType, Status, TempStatus};
        use chrono::Local;
        use std::cell::RefCell;
        use std::rc::Rc;

        let mut gpus = GpuAMD::new(Rc::new(Config::init_default_config().unwrap()));
        let channels = vec![ChannelStatus {
            name: "fan1".to_string(),
            rpm: Some(900),
            duty: Some(30.0),
            ..Default::default()
        }];
        let temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 50.0,
        }];
        let mut device = Device::new(
            "Test AMD GPU".to_string(),
            DeviceType::GPU,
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
        let uid = device.uid.clone();
        let device = Rc::new(RefCell::new(device));
        gpus.amd_devices.insert(uid.clone(), Rc::clone(&device));
        gpus.amd_driver_infos.insert(
            uid,
            Rc::new(AMDDriverInfo::for_test(HwmonDriverInfo::default())),
        );
        gpus.amd_preloaded_statuses
            .borrow_mut()
            .insert(1, (channels, temps));
        gpus.update_all_statuses(Local::now());
        let tick = Local::now();

        let ((), allocations) =
            crate::alloc_count::count_allocations(|| gpus.update_all_statuses(tick));

        assert_eq!(allocations, 0);
        let device = device.borrow();
        assert_eq!(device.latest_timestamp(), Some(tick));
        assert_eq!(device.latest_temp("temp1"), Some(50.0));
        assert_eq!(device.latest_channel("fan1").unwrap().rpm, Some(900));
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    #[serial_test::serial]
    fn a_snapshot_during_a_preload_writes_last_ticks_status() {
        // Goal: a preload reads into spare buffers, so a snapshot taken while its read is
        // pending still writes last tick's status. Method: preload a one-temp GPU on a temp dir,
        // change the temp, poll a second preload once so its read is in flight, update the
        // device, then finish the preload. Gated: the read runs on a real IO thread.
        use crate::config::Config;
        use crate::device::{Device, DeviceInfo, DeviceType};
        use crate::repositories::hwmon::hwmon_repo::{HwmonChannelInfo, HwmonChannelType};
        use chrono::Local;
        use std::cell::RefCell;
        use std::pin::pin;
        use std::rc::Rc;
        use std::task::Poll;

        crate::cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let write = |value: &str| std::fs::write(dir.path().join("temp1_input"), value);
            write("40000").unwrap();
            let hwmon = HwmonDriverInfo {
                name: "amdgpu".to_string(),
                path: dir.path().to_path_buf(),
                channels: vec![HwmonChannelInfo {
                    hwmon_type: HwmonChannelType::Temp,
                    number: 1,
                    name: "temp1".to_string(),
                    ..Default::default()
                }],
                ..Default::default()
            }
            .with_read_registry()
            .await;
            let driver = Rc::new(AMDDriverInfo::for_test(hwmon));
            let mut gpus = GpuAMD::new(Rc::new(Config::init_default_config().unwrap()));
            let device = Device::new(
                "Test AMD GPU".to_string(),
                DeviceType::GPU,
                1,
                None,
                DeviceInfo::default(),
                None,
                1.0,
            );
            let uid = device.uid.clone();
            let device = Rc::new(RefCell::new(device));
            gpus.amd_devices.insert(uid.clone(), Rc::clone(&device));
            gpus.amd_driver_infos.insert(uid, Rc::clone(&driver));
            gpus.preload_amd_status(1, &driver).await;
            write("41000").unwrap();

            let mut preload = pin!(gpus.preload_amd_status(1, &driver));
            let first_poll =
                std::future::poll_fn(|cx| Poll::Ready(preload.as_mut().poll(cx))).await;
            assert!(first_poll.is_pending(), "the read is in flight");
            gpus.update_all_statuses(Local::now());
            assert_eq!(device.borrow().latest_temp("temp1"), Some(40.0));
            preload.await;

            let stored = &gpus.amd_preloaded_statuses.borrow()[&1].1;
            assert_eq!(stored.len(), 1);
            assert_eq!(stored[0].temp, 41.0);
        });
    }

    #[test]
    fn a_stalled_detail_read_keeps_the_gpu() {
        // Goal: a GPU is not dropped for a value that is only shown. A stall on its video memory
        // leaves that detail out, and its model is still read. Method: play the identity worker
        // on the test thread, answer every read from disk but the video memory's, and drop that
        // one unanswered, which the reader sees as a stall.
        use crate::device::DeviceDetailKey;
        use crate::repositories::hwmon::device_io::Request;
        use futures_util::future::{select, Either};

        crate::cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let device = dir.path().join("device");
            std::fs::create_dir(&device).unwrap();
            std::fs::write(device.join("model"), "Radeon RX 6700 XT\n").unwrap();
            std::fs::write(device.join("mem_info_vram_total"), "12868124672\n").unwrap();
            let (io, mut rx) = DeviceIo::wedged_for_test(Duration::from_secs(5));
            let reader = IdentityReader::with_io(io, |_, _| DeviceIo::default());
            let serving = async {
                while let Some(request) = rx.recv().await {
                    if let Request::ReadBytes { path, reply } = request {
                        if path.ends_with("mem_info_vram_total").not() {
                            let _ = reply.send(std::fs::read(&path).map_err(Into::into));
                        }
                    }
                }
                std::future::pending::<std::convert::Infallible>().await
            };
            let reading = GpuAMD::read_hardware(dir.path(), None, &reader);

            let hardware = match select(std::pin::pin!(reading), std::pin::pin!(serving)).await {
                Either::Left((hardware, _)) => hardware,
                Either::Right((never, _)) => match never {},
            };

            let (model, details) = hardware.expect("a stalled detail must not skip the GPU");
            assert_eq!(model.as_deref(), Some("Radeon RX 6700 XT"));
            let has_memory = details
                .iter()
                .any(|detail| detail.key == DeviceDetailKey::VideoMemory);
            assert!(has_memory.not());
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    #[serial_test::serial]
    fn initialization_builds_only_the_detected_gpus() {
        // Goal: AMD GPUs are detected once. Initialization builds a device for each GPU the
        // detection step handed it and detects nothing itself. Method: initialize from one
        // hand-made GPU on a temp dir; a second detection on a host with an AMD GPU would add
        // more. Gated: the device's driver info reads the host's kernel version.
        use crate::config::Config;
        use std::rc::Rc;

        crate::cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let hwmon = HwmonDriverInfo {
                name: "amdgpu".to_string(),
                path: dir.path().to_path_buf(),
                u_id: "amd-test-gpu".to_string(),
                ..Default::default()
            };
            let mut gpus = GpuAMD::new(Rc::new(Config::init_default_config().unwrap()));

            let devices = gpus
                .initialize_amd_devices(vec![AMDDriverInfo::for_test(hwmon)])
                .await
                .unwrap();

            assert_eq!(devices.len(), 1);
            assert_eq!(gpus.amd_driver_infos.len(), 1);
            let device = devices.values().next().unwrap().borrow();
            assert_eq!(device.type_index, 1);
            assert!(gpus.amd_driver_infos.contains_key(&device.uid));
        });
    }

    /// Goal: the per-tick AMD status hands back the temps it read, each under its own name and in
    /// channel order. Method: two temp channels on a temp dir, then read the status once.
    #[test]
    fn the_amd_status_reports_each_temp_it_read() {
        use crate::config::Config;
        use crate::repositories::hwmon::hwmon_repo::{
            AutoCurveInfo, ChannelReadSlots, HwmonChannelCapabilities, HwmonChannelInfo,
            HwmonChannelType,
        };
        use std::rc::Rc;

        crate::cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("temp1_input"), "45000\n").unwrap();
            std::fs::write(dir.path().join("temp2_input"), "61500\n").unwrap();
            let temp_channel = |number: u8| HwmonChannelInfo {
                hwmon_type: HwmonChannelType::Temp,
                number,
                pwm_enable_default: None,
                name: format!("temp{number}"),
                label: None,
                auto_curve: AutoCurveInfo::None,
                caps: HwmonChannelCapabilities::empty(),
                pwm_path: None,
                rpm_path: None,
                temp_path: None,
                read_slot: ChannelReadSlots::default(),
            };
            let hwmon = HwmonDriverInfo {
                name: "amdgpu".to_string(),
                path: dir.path().to_path_buf(),
                channels: vec![temp_channel(1), temp_channel(2)],
                ..Default::default()
            }
            .with_read_registry()
            .await;
            let gpus = GpuAMD::new(Rc::new(Config::init_default_config().unwrap()));

            let (_, temps) = gpus.get_amd_status(&AMDDriverInfo::for_test(hwmon)).await;

            let read: Vec<(&str, f64)> = temps
                .iter()
                .map(|temp| (temp.name.as_str(), temp.temp))
                .collect();
            assert_eq!(read, vec![("temp1", 45.0), ("temp2", 61.5)]);
        });
    }

    /// Goal: a tick refills the stored status in place: it ends as a fresh build would, and a tick
    /// reading the same channels keeps every stored name. Method: a fan, a power and a temp
    /// channel on a temp dir, read three ticks into one pair, the last with the fan's pwm
    /// unreadable, comparing each against `get_amd_status` and the names' buffers against the
    /// first tick's.
    #[test]
    fn a_tick_refills_the_stored_amd_status_in_place() {
        use crate::config::Config;
        use crate::repositories::hwmon::hwmon_repo::{
            HwmonChannelCapabilities, HwmonChannelInfo, HwmonChannelType,
        };
        use std::rc::Rc;

        crate::cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let write = |file: &str, value: &str| std::fs::write(dir.path().join(file), value);
            write("pwm1", "128").unwrap();
            write("fan1_input", "1200").unwrap();
            write("power1_average", "20000000").unwrap();
            write("temp1_input", "45000").unwrap();
            let channel = |hwmon_type, name: &str| HwmonChannelInfo {
                hwmon_type,
                number: 1,
                name: name.to_string(),
                ..Default::default()
            };
            let fan = HwmonChannelInfo {
                caps: HwmonChannelCapabilities::PWM | HwmonChannelCapabilities::RPM,
                ..channel(HwmonChannelType::Fan, "fan1")
            };
            let hwmon = HwmonDriverInfo {
                name: "amdgpu".to_string(),
                path: dir.path().to_path_buf(),
                channels: vec![
                    fan,
                    channel(HwmonChannelType::Power, "power1_average"),
                    channel(HwmonChannelType::Temp, "temp1"),
                ],
                ..Default::default()
            }
            .with_read_registry()
            .await;
            let driver = AMDDriverInfo::for_test(hwmon);
            let gpus = GpuAMD::new(Rc::new(Config::init_default_config().unwrap()));
            let mut channels = Vec::new();
            let mut temps = Vec::new();
            gpus.read_amd_status(&driver, &mut channels, &mut temps)
                .await;
            let name_buffers =
                |channels: &[crate::device::ChannelStatus], temps: &[crate::device::TempStatus]| {
                    let channel_names = channels.iter().map(|c| c.name.as_ptr());
                    let temp_names = temps.iter().map(|t| t.name.as_ptr());
                    channel_names.chain(temp_names).collect::<Vec<_>>()
                };
            let first_names = name_buffers(&channels, &temps);
            assert_eq!(first_names.len(), 3);

            write("fan1_input", "1800").unwrap();
            write("temp1_input", "50000").unwrap();
            gpus.read_amd_status(&driver, &mut channels, &mut temps)
                .await;
            assert_eq!(name_buffers(&channels, &temps), first_names);
            assert_eq!(
                (channels.clone(), temps.clone()),
                gpus.get_amd_status(&driver).await
            );
            assert_eq!(channels[0].rpm, Some(1800));
            assert_eq!(temps[0].temp, 50.0);

            write("pwm1", "not a duty").unwrap();
            gpus.read_amd_status(&driver, &mut channels, &mut temps)
                .await;
            assert_eq!(
                (channels.clone(), temps.clone()),
                gpus.get_amd_status(&driver).await
            );
            assert_eq!(
                channels.len(),
                1,
                "the fan that failed is left out, as in a rebuild"
            );
            assert_eq!(channels[0].name, "power1_average");
        });
    }

    fn basic_test_fan_curve_info() -> FanCurveInfo {
        FanCurveInfo {
            changeable: true,
            temperature_range: RangeInclusive::new(0, 100),
            speed_range: RangeInclusive::new(0, 100),
            path: PathBuf::default(),
            zero_rpm: None,
            zero_rpm_stop_temp: None,
            zero_rpm_stop_temp_range: RangeInclusive::new(0, 100),
            fan_curve: FanCurve {
                // default curve from auto mode: (5 points)
                points: vec![(0, 0), (0, 0), (0, 0), (0, 0), (0, 0)],
            },
        }
    }

    #[test]
    fn create_fan_curve_valid_length() {
        // given
        let fan_curve_info = basic_test_fan_curve_info();
        let speed_profile = vec![(25.0, 29), (35.2, 30), (62.5, 50), (81.3, 75), (100.0, 100)];

        // when
        let resulting_fan_curve = GpuAMD::create_fan_curve(&fan_curve_info, &speed_profile, false);

        // then
        assert_eq!(resulting_fan_curve.points.len(), 5);
    }

    #[test]
    fn create_fan_curve_caps_to_length() {
        // given
        let fan_curve_info = basic_test_fan_curve_info();
        let speed_profile = vec![
            (25.0, 29),
            (35.2, 30),
            (35.2, 30),
            (62.5, 50),
            (81.3, 75),
            (100.0, 100),
        ];

        // when
        let resulting_fan_curve = GpuAMD::create_fan_curve(&fan_curve_info, &speed_profile, false);

        // then
        assert_eq!(resulting_fan_curve.points.len(), 5);
        let (curve_temps, curve_duties): (Vec<u8>, Vec<u8>) =
            resulting_fan_curve.points.into_iter().unzip();
        let (expected_curve_temps, expected_curve_duties): (Vec<u8>, Vec<u8>) =
            vec![(25, 29), (35, 30), (35, 30), (63, 50), (100, 100)]
                .into_iter()
                .unzip();
        assert_eq!(curve_temps, expected_curve_temps);
        assert_eq!(curve_duties, expected_curve_duties);
    }

    #[test]
    fn create_fan_curve_expands_to_length() {
        // given
        let fan_curve_info = basic_test_fan_curve_info();
        let speed_profile = vec![(25.0, 29), (62.5, 50), (81.3, 75), (100.0, 100)];

        // when
        let resulting_fan_curve = GpuAMD::create_fan_curve(&fan_curve_info, &speed_profile, false);

        // then
        assert_eq!(resulting_fan_curve.points.len(), 5);
        let (curve_temps, curve_duties): (Vec<u8>, Vec<u8>) =
            resulting_fan_curve.points.into_iter().unzip();
        let (expected_curve_temps, expected_curve_duties): (Vec<u8>, Vec<u8>) =
            vec![(25, 29), (63, 50), (81, 75), (100, 100), (100, 100)]
                .into_iter()
                .unzip();
        assert_eq!(curve_temps, expected_curve_temps);
        assert_eq!(curve_duties, expected_curve_duties);
    }

    #[test]
    fn create_fan_curve_rounds_temps() {
        // given
        let fan_curve_info = basic_test_fan_curve_info();
        let speed_profile = vec![(25.0, 29), (35.2, 30), (62.5, 50), (81.7, 75), (100.0, 100)];

        // when
        let resulting_fan_curve = GpuAMD::create_fan_curve(&fan_curve_info, &speed_profile, false);

        // then
        let (curve_temps, _): (Vec<u8>, Vec<u8>) = resulting_fan_curve.points.into_iter().unzip();
        let expected_curve_temps = vec![25, 35, 63, 82, 100];
        assert_eq!(curve_temps, expected_curve_temps);
    }

    #[test]
    fn create_fan_curve_clamps_temps_and_duties() {
        // given
        let fan_curve_info = FanCurveInfo {
            changeable: true,
            temperature_range: RangeInclusive::new(50, 90),
            speed_range: RangeInclusive::new(50, 90),
            path: PathBuf::default(),
            zero_rpm: None,
            zero_rpm_stop_temp: None,
            zero_rpm_stop_temp_range: RangeInclusive::new(0, 100),
            fan_curve: FanCurve {
                // default curve from auto mode: (5 points)
                points: vec![(0, 0), (0, 0), (0, 0), (0, 0), (0, 0)],
            },
        };
        let speed_profile = vec![(25.0, 29), (35.2, 30), (62.5, 50), (81.7, 75), (100.0, 100)];

        // when
        let resulting_fan_curve = GpuAMD::create_fan_curve(&fan_curve_info, &speed_profile, false);

        // then
        let (curve_temps, curve_duties): (Vec<u8>, Vec<u8>) =
            resulting_fan_curve.points.into_iter().unzip();
        let (expected_curve_temps, expected_curve_duties): (Vec<u8>, Vec<u8>) =
            vec![(50, 50), (50, 50), (63, 50), (82, 75), (90, 90)]
                .into_iter()
                .unzip();
        assert_eq!(curve_temps, expected_curve_temps);
        assert_eq!(curve_duties, expected_curve_duties);
    }

    #[test]
    fn find_zero_rpm_stop_temp() {
        // given
        let fan_curve_info = basic_test_fan_curve_info();
        let speed_profile = vec![(25.0, 0), (35.2, 30), (62.5, 50), (81.3, 75), (100.0, 100)];

        // when
        let stop_temp = GpuAMD::find_zero_rpm_stop_temp(&fan_curve_info, &speed_profile);

        // then
        assert!(stop_temp.is_some(), "Expected a stop temp");
        assert_eq!(stop_temp.unwrap(), 25);
    }

    #[test]
    fn find_zero_rpm_stop_temp_highest() {
        // given
        let fan_curve_info = basic_test_fan_curve_info();
        let speed_profile = vec![(25.0, 0), (35.2, 0), (62.5, 0), (81.3, 75), (100.0, 100)];

        // when
        let stop_temp = GpuAMD::find_zero_rpm_stop_temp(&fan_curve_info, &speed_profile);

        // then
        assert!(stop_temp.is_some(), "Expected a stop temp");
        assert_eq!(stop_temp.unwrap(), 63);
    }

    fn basic_test_amd_driver(
        fan_curve_info: Option<FanCurveInfo>,
        has_rdna_fan_ctrl: bool,
        overdrive_enabled: bool,
    ) -> AMDDriverInfo {
        AMDDriverInfo {
            hwmon: HwmonDriverInfo::default(),
            device_path: PathBuf::default(),
            fan_curve_info,
            has_rdna_fan_ctrl,
            overdrive_enabled,
            is_rdna3_or_newer: false,
            fdinfo_load: None,
        }
    }

    /// RDNA3/4 card identified by libdrm while `gpu_od/fan_ctrl` is absent
    /// (overdrive disabled), i.e. the work-item-589 scenario.
    fn rdna3_libdrm_driver(overdrive_enabled: bool) -> AMDDriverInfo {
        AMDDriverInfo {
            hwmon: HwmonDriverInfo::default(),
            device_path: PathBuf::default(),
            fan_curve_info: None,
            has_rdna_fan_ctrl: false,
            overdrive_enabled,
            is_rdna3_or_newer: true,
            fdinfo_load: None,
        }
    }

    #[test]
    fn fan_controllable_pre_rdna3() {
        // Pre-RDNA3 GPUs have no fan curve info and no gpu_od directory
        let driver = basic_test_amd_driver(None, false, false);
        assert!(GpuAMD::get_fan_is_controllable(&driver));
    }

    // Verify RDNA3/4 with fan curve and overdrive enabled is controllable.
    #[test]
    fn fan_controllable_with_overdrive_enabled() {
        let driver = basic_test_amd_driver(Some(basic_test_fan_curve_info()), true, true);
        assert!(GpuAMD::get_fan_is_controllable(&driver));
    }

    // Verify RDNA3/4 with fan curve but overdrive disabled is not controllable.
    #[test]
    fn fan_not_controllable_with_overdrive_disabled() {
        let mut info = basic_test_fan_curve_info();
        info.changeable = false;
        let driver = basic_test_amd_driver(Some(info), true, false);
        assert!(GpuAMD::get_fan_is_controllable(&driver).not());
    }

    #[test]
    fn fan_not_controllable_rdna_without_fan_curve_and_no_overdrive() {
        // RDNA3/4 GPU where fan_curve_info failed to parse, overdrive not enabled
        let driver = basic_test_amd_driver(None, true, false);
        assert!(GpuAMD::get_fan_is_controllable(&driver).not());
    }

    #[test]
    fn fan_controllable_rdna_without_fan_curve_but_overdrive_enabled() {
        // RDNA3/4 GPU where fan_curve_info failed to parse, but overdrive is enabled
        let driver = basic_test_amd_driver(None, true, true);
        assert!(GpuAMD::get_fan_is_controllable(&driver));
    }

    // Work item 589: RDNA3/4 identified by libdrm while gpu_od is absent (overdrive
    // off). Must NOT be controllable: the legacy pwm path returns EINVAL on these.
    #[test]
    fn fan_not_controllable_rdna3_libdrm_without_overdrive() {
        let driver = rdna3_libdrm_driver(false);
        assert!(GpuAMD::get_fan_is_controllable(&driver).not());
    }

    // Same libdrm-detected RDNA3/4 card once overdrive is enabled: controllable.
    #[test]
    fn fan_controllable_rdna3_libdrm_with_overdrive() {
        let driver = rdna3_libdrm_driver(true);
        assert!(GpuAMD::get_fan_is_controllable(&driver));
    }

    // libdrm detection alone marks the card as a PMFW fan-control card, even with
    // no gpu_od directory; a pre-RDNA3 card (neither signal) does not.
    #[test]
    fn uses_pmfw_fan_control_from_libdrm_or_gpu_od() {
        assert!(rdna3_libdrm_driver(false).uses_pmfw_fan_control());
        assert!(basic_test_amd_driver(None, true, false).uses_pmfw_fan_control());
        assert!(basic_test_amd_driver(None, false, false)
            .uses_pmfw_fan_control()
            .not());
    }

    use crate::cc_fs;
    use crate::repositories::hwmon::hwmon_repo::{HwmonChannelInfo, HwmonChannelType};
    use serial_test::serial;

    struct LoadFileContext {
        /// Owns the fixture directory, which is removed when the context drops.
        _dir: tempfile::TempDir,
        test_base_path: PathBuf,
    }

    fn load_setup() -> LoadFileContext {
        let dir = tempfile::tempdir().unwrap();
        let test_base_path = dir.path().to_path_buf();
        LoadFileContext {
            _dir: dir,
            test_base_path,
        }
    }

    #[test]
    fn init_probes_and_pmfw_tables_are_read_on_the_gpu_thread() {
        // Goal: the load probe and the PMFW tables, which wait on the SMU, are asked of the GPU's
        // worker rather than read on the runtime thread. Method: probe through a wedged worker and
        // look for each read on its queue.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            let (io, mut rx) = DeviceIo::wedged_for_test(Duration::from_millis(20));

            let load = GpuAMD::init_load(&ctx.test_base_path, &io).await;
            let curve = GpuAMD::get_fan_curve_info(&ctx.test_base_path, &io).await;

            assert!(matches!(load, HwmonLoad::Unanswered), "{load:?}");
            assert!(curve.is_err());
            let mut queued = Vec::new();
            while let Ok(request) = rx.try_recv() {
                match request {
                    crate::repositories::hwmon::device_io::Request::Read { path, .. }
                    | crate::repositories::hwmon::device_io::Request::ReadBytes { path, .. } => {
                        queued.push(path);
                    }
                    _ => {}
                }
            }
            let base = &ctx.test_base_path;
            assert_eq!(
                queued,
                [
                    base.join("gpu_busy_percent"),
                    base.join("gpu_od/fan_ctrl/fan_curve")
                ]
            );
        });
    }

    #[test]
    #[serial]
    fn extract_load_status_returns_value_on_success() {
        // Verifies a readable gpu_busy_percent results in a channel status
        // with the expected duty.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: gpu_busy_percent sysfs file is present and parseable.
            cc_fs::write(ctx.test_base_path.join("gpu_busy_percent"), b"42".to_vec())
                .await
                .unwrap();
            let driver = AMDDriverInfo {
                hwmon: HwmonDriverInfo {
                    channels: vec![HwmonChannelInfo {
                        hwmon_type: HwmonChannelType::Load,
                        name: "load".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                device_path: ctx.test_base_path.clone(),
                fan_curve_info: None,
                has_rdna_fan_ctrl: false,
                overdrive_enabled: false,
                is_rdna3_or_newer: false,
                fdinfo_load: None,
            };

            // when:
            let result = extract_load_status(&driver).await;

            // then:
            assert_eq!(result.len(), 1);
            assert_eq!(result[0].name, "load");
            assert_eq!(result[0].duty, Some(42.0));
        });
    }

    #[test]
    #[serial]
    fn extract_load_status_skips_on_failure() {
        // Verifies that when gpu_busy_percent is missing, no channel
        // status is emitted at all. Fabricating a 0% duty would lie to
        // downstream GPU fan curves.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: load channel configured but sysfs file absent.
            let driver = AMDDriverInfo {
                hwmon: HwmonDriverInfo {
                    channels: vec![HwmonChannelInfo {
                        hwmon_type: HwmonChannelType::Load,
                        name: "load".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                device_path: ctx.test_base_path.clone(),
                fan_curve_info: None,
                has_rdna_fan_ctrl: false,
                overdrive_enabled: false,
                is_rdna3_or_newer: false,
                fdinfo_load: None,
            };

            // when:
            let result = extract_load_status(&driver).await;

            // then:
            assert_eq!(result.len(), 0);
        });
    }

    #[test]
    #[serial]
    fn extract_load_status_ignores_non_load_channels() {
        // Verifies that non-Load channel types never emit load entries.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: only a Temp channel exists; no Load channels.
            cc_fs::write(ctx.test_base_path.join("gpu_busy_percent"), b"50".to_vec())
                .await
                .unwrap();
            let driver = AMDDriverInfo {
                hwmon: HwmonDriverInfo {
                    channels: vec![HwmonChannelInfo {
                        hwmon_type: HwmonChannelType::Temp,
                        name: "edge".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                device_path: ctx.test_base_path.clone(),
                fan_curve_info: None,
                has_rdna_fan_ctrl: false,
                overdrive_enabled: false,
                is_rdna3_or_newer: false,
                fdinfo_load: None,
            };

            // when:
            let result = extract_load_status(&driver).await;

            // then:
            assert_eq!(result.len(), 0);
        });
    }

    /// Real content from an RX 9070 XT, which does support the Zero RPM OD feature.
    const ZERO_RPM_ENABLE_SUPPORTED: &str =
        "FAN_ZERO_RPM_ENABLE:\n0\nOD_RANGE:\nZERO_RPM_ENABLE: 0 1\n";
    /// Real content from a Radeon AI PRO R9700. amdgpu creates the attribute because a fan
    /// curve exists, but the pptable lacks the feature bit, so the show handler emits nothing.
    const ZERO_RPM_ENABLE_UNSUPPORTED: &str = "\n";
    const ZERO_RPM_STOP_TEMP_SUPPORTED: &str =
        "FAN_ZERO_RPM_STOP_TEMPERATURE:\n55\nOD_RANGE:\nZERO_RPM_STOP_TEMPERATURE: 25 100\n";

    async fn write_fan_ctrl_file(ctx: &LoadFileContext, name: &str, content: &str) -> PathBuf {
        let fan_ctrl_dir = ctx.test_base_path.join("gpu_od/fan_ctrl");
        cc_fs::create_dir_all(&fan_ctrl_dir).await.unwrap();
        let path = fan_ctrl_dir.join(name);
        cc_fs::write(&path, content.as_bytes().to_vec())
            .await
            .unwrap();
        path
    }

    #[test]
    fn feature_is_supported_requires_the_header() {
        // Verifies support is judged by content, not by the file being readable: the driver
        // emits the header only when the ASIC actually supports the feature.
        assert!(GpuAMD::feature_is_supported(
            ZERO_RPM_ENABLE_SUPPORTED,
            HEADER_ZERO_RPM_ENABLE
        ));
        assert!(
            GpuAMD::feature_is_supported(ZERO_RPM_ENABLE_UNSUPPORTED, HEADER_ZERO_RPM_ENABLE).not()
        );
        assert!(GpuAMD::feature_is_supported("", HEADER_ZERO_RPM_ENABLE).not());
        assert!(
            GpuAMD::feature_is_supported(ZERO_RPM_STOP_TEMP_SUPPORTED, HEADER_ZERO_RPM_ENABLE)
                .not()
        );

        assert!(GpuAMD::feature_is_supported(
            ZERO_RPM_STOP_TEMP_SUPPORTED,
            HEADER_ZERO_RPM_STOP_TEMP
        ));
        assert!(GpuAMD::feature_is_supported("", HEADER_ZERO_RPM_STOP_TEMP).not());
        // The OD_RANGE block alone carries "ZERO_RPM_STOP_TEMPERATURE:" without the value
        // header, so matching the short form would report an unsupported feature as usable.
        assert!(GpuAMD::feature_is_supported(
            "OD_RANGE:\nZERO_RPM_STOP_TEMPERATURE: 25 100\n",
            HEADER_ZERO_RPM_STOP_TEMP
        )
        .not());
    }

    #[test]
    #[serial]
    fn fan_curve_without_points_is_not_usable() {
        // Verifies a curve file that parses into nothing is rejected rather than yielding a
        // zero-length curve, which would underflow cap_speed_profile's `fan_curve_length - 1`.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: a fan_curve carrying only its range lines.
            write_fan_ctrl_file(
                &ctx,
                "fan_curve",
                "OD_FAN_CURVE:\nOD_RANGE:\nFAN_CURVE(hotspot temp): 25C 100C\n\
                 FAN_CURVE(fan speed): 25% 100%\n",
            )
            .await;

            // when:
            let result =
                GpuAMD::get_fan_curve_with_ranges(&ctx.test_base_path, &DeviceIo::default()).await;

            // then:
            assert!(result.is_err());
        });
    }

    #[test]
    #[serial]
    fn fan_curve_without_od_range_is_not_usable() {
        // Verifies a curve with no OD_RANGE is rejected. Keeping it would leave both ranges at
        // 0..=0, silently clamping every applied duty and temperature to zero.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: points but no limits.
            write_fan_ctrl_file(&ctx, "fan_curve", "OD_FAN_CURVE:\n0: 40C 30%\n1: 60C 50%\n").await;

            // when:
            let result =
                GpuAMD::get_fan_curve_with_ranges(&ctx.test_base_path, &DeviceIo::default()).await;

            // then:
            assert!(result.is_err());
        });
    }

    #[test]
    #[serial]
    fn zero_rpm_enable_found_when_driver_reports_support() {
        // Verifies a card whose driver emits the header is detected as supporting Zero RPM.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: fan_zero_rpm_enable holds real content.
            let expected =
                write_fan_ctrl_file(&ctx, "fan_zero_rpm_enable", ZERO_RPM_ENABLE_SUPPORTED).await;

            // when:
            let result =
                GpuAMD::get_zero_rpm_enable_path(&ctx.test_base_path, &DeviceIo::default()).await;

            // then:
            assert_eq!(result, Some(expected));
        });
    }

    #[test]
    #[serial]
    fn zero_rpm_enable_rejected_when_file_reads_empty() {
        // Verifies the R9700 case: the attribute exists and reads without error, but is empty
        // because the feature is unsupported. Writing to it would return ENOTSUPP.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: fan_zero_rpm_enable is present but empty.
            write_fan_ctrl_file(&ctx, "fan_zero_rpm_enable", ZERO_RPM_ENABLE_UNSUPPORTED).await;

            // when:
            let result =
                GpuAMD::get_zero_rpm_enable_path(&ctx.test_base_path, &DeviceIo::default()).await;

            // then:
            assert_eq!(result, None);
        });
    }

    #[test]
    #[serial]
    fn zero_rpm_enable_rejected_when_file_absent() {
        // Verifies pre-6.13 kernels, where the attribute does not exist at all.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: no gpu_od/fan_ctrl tree at all.

            // when:
            let result =
                GpuAMD::get_zero_rpm_enable_path(&ctx.test_base_path, &DeviceIo::default()).await;

            // then:
            assert_eq!(result, None);
        });
    }

    #[test]
    #[serial]
    fn zero_rpm_stop_temp_found_with_range_when_supported() {
        // Verifies the stop temperature is accepted and its OD_RANGE parsed when present.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: fan_zero_rpm_stop_temperature holds real content.
            let expected = write_fan_ctrl_file(
                &ctx,
                "fan_zero_rpm_stop_temperature",
                ZERO_RPM_STOP_TEMP_SUPPORTED,
            )
            .await;

            // when:
            let (path, range) = GpuAMD::get_zero_rpm_stop_temp_with_range(
                &ctx.test_base_path,
                &DeviceIo::default(),
            )
            .await
            .unwrap();

            // then:
            assert_eq!(path, Some(expected));
            assert_eq!(range, 25..=100);
        });
    }

    #[test]
    #[serial]
    fn zero_rpm_stop_temp_rejected_when_file_reads_empty() {
        // Verifies SMU 14.0.2 (RDNA4), which has no stop temperature support. A readable but
        // empty file must not be treated as supported, or every write returns an error and the
        // parsed range silently stays 0..=0.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: the attribute is present but empty.
            write_fan_ctrl_file(&ctx, "fan_zero_rpm_stop_temperature", "\n").await;

            // when:
            let (path, range) = GpuAMD::get_zero_rpm_stop_temp_with_range(
                &ctx.test_base_path,
                &DeviceIo::default(),
            )
            .await
            .unwrap();

            // then:
            assert_eq!(path, None);
            assert_eq!(range, 0..=0);
        });
    }

    #[test]
    #[serial]
    fn set_fan_curve_commits_after_staging_every_point() {
        // Verifies the commit is the last thing written, so the firmware receives the whole
        // table in one upload.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: a writable fan_curve file.
            let path = write_fan_ctrl_file(&ctx, "fan_curve", "").await;
            let fan_curve = FanCurve {
                points: vec![(25, 25), (50, 50), (75, 75)],
            };

            // when:
            let result = GpuAMD::set_fan_curve(fan_curve, &path, &DeviceIo::default()).await;
            let last_written = cc_fs::read_txt(&path).await.unwrap();

            // then:
            assert!(result.is_ok());
            assert_eq!(last_written, "c\n");
        });
    }

    #[test]
    #[serial]
    fn set_fan_curve_reports_the_failing_point_and_skips_the_commit() {
        // Verifies a point that cannot be staged aborts the whole apply. Committing a
        // half-staged table is what the firmware rejects with EIO (OD_FAN_CURVE_PWM_ERROR),
        // because the points never written keep the 0C/0% defaults left by the last reset.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: a fan_curve path that cannot be written, because its parent is a file.
            let blocker = ctx.test_base_path.join("not_a_dir");
            cc_fs::write(&blocker, b"x".to_vec()).await.unwrap();
            let path = blocker.join("fan_curve");
            let fan_curve = FanCurve {
                points: vec![(25, 25), (50, 50)],
            };

            // when:
            let result = GpuAMD::set_fan_curve(fan_curve, &path, &DeviceIo::default()).await;

            // then:
            let err = result.unwrap_err().to_string();
            assert!(err.contains("Error applying '0 25 25'"), "actual: {err}");
            assert!(err.contains("committing").not(), "actual: {err}");
        });
    }

    #[test]
    fn commit_error_explains_a_firmware_rejection() {
        // Verifies an EIO commit failure carries the recovery guidance, since the bare errno
        // gives a user no way to tell a rejected table from a wedged OverDrive state.
        let err: anyhow::Error = std::io::Error::from_raw_os_error(libc::EIO).into();

        let described = GpuAMD::describe_commit_error(&err).to_string();

        assert!(
            described.contains("Invalid overdrive table content"),
            "{described}"
        );
        assert!(described.contains("OD_UNSUPPORTED_FEATURE"), "{described}");
        assert!(described.contains("rebooted"), "{described}");
    }

    #[test]
    fn commit_error_stays_terse_for_other_errnos() {
        // Verifies unrelated failures are not dressed up with firmware guidance that would
        // send the user looking for a kernel message that is not there.
        for errno in [libc::EINVAL, libc::EACCES, libc::ENOTSUP] {
            let err: anyhow::Error = std::io::Error::from_raw_os_error(errno).into();

            let described = GpuAMD::describe_commit_error(&err).to_string();

            assert!(
                described.starts_with("Error committing Fan Curve changes:"),
                "{described}"
            );
            assert!(
                described.contains("OD_UNSUPPORTED_FEATURE").not(),
                "{described}"
            );
        }
    }

    async fn fan_curve_info_with_paths(ctx: &LoadFileContext) -> FanCurveInfo {
        let curve = write_fan_ctrl_file(ctx, "fan_curve", "OD_FAN_CURVE:\n").await;
        let zero_rpm =
            write_fan_ctrl_file(ctx, "fan_zero_rpm_enable", ZERO_RPM_ENABLE_SUPPORTED).await;
        let stop_temp = write_fan_ctrl_file(
            ctx,
            "fan_zero_rpm_stop_temperature",
            ZERO_RPM_STOP_TEMP_SUPPORTED,
        )
        .await;
        FanCurveInfo {
            path: curve,
            zero_rpm: Some(zero_rpm),
            zero_rpm_stop_temp: Some(stop_temp),
            ..basic_test_fan_curve_info()
        }
    }

    /// A five point card with the given Zero RPM endpoints, for a recording device. The paths
    /// are never opened.
    fn recorded_fan_curve_info(zero_rpm: bool, stop_temp: bool) -> FanCurveInfo {
        FanCurveInfo {
            temperature_range: RangeInclusive::new(25, 100),
            speed_range: RangeInclusive::new(15, 100),
            path: PathBuf::from("/fake/fan_curve"),
            zero_rpm: zero_rpm.then(|| PathBuf::from("/fake/fan_zero_rpm_enable")),
            zero_rpm_stop_temp: stop_temp
                .then(|| PathBuf::from("/fake/fan_zero_rpm_stop_temperature")),
            zero_rpm_stop_temp_range: RangeInclusive::new(30, 80),
            ..basic_test_fan_curve_info()
        }
    }

    /// The writes one apply must make, in order: Zero RPM and its stop temperature when given,
    /// every curve point, then the single commit.
    fn expected_apply(
        info: &FanCurveInfo,
        zero_rpm: Option<&str>,
        stop_temp: Option<&str>,
        points: &[(CurveTemp, Duty)],
    ) -> Vec<(PathBuf, String)> {
        let mut writes = Vec::with_capacity(points.len() + 3);
        if let Some(value) = zero_rpm {
            writes.push((info.zero_rpm.clone().unwrap(), value.to_owned()));
        }
        if let Some(value) = stop_temp {
            writes.push((info.zero_rpm_stop_temp.clone().unwrap(), value.to_owned()));
        }
        for (i, (temp, duty)) in points.iter().enumerate() {
            writes.push((info.path.clone(), format!("{i} {temp} {duty}\n")));
        }
        writes.push((info.path.clone(), "c\n".to_owned()));
        writes
    }

    fn flat_points(duty: Duty) -> [(CurveTemp, Duty); 5] {
        [
            (25, duty),
            (100, duty),
            (100, duty),
            (100, duty),
            (100, duty),
        ]
    }

    #[test]
    fn a_duty_turns_zero_rpm_off_in_the_same_upload_as_the_curve() {
        // Goal: current PMFW stops the fan when a curve upload lacks the Zero RPM flag, so
        // Zero RPM off must be staged with the curve and committed once. Method: apply a duty
        // through a recording device and compare every write, which also rules out an `r`.
        cc_fs::test_runtime(async {
            let info = recorded_fan_curve_info(true, true);
            let (io, mut recorder) = DeviceIo::recording_for_test();

            recorder
                .serve(GpuAMD::set_pmfw_duty(&info, 20, &io))
                .await
                .unwrap();

            let expected = expected_apply(&info, Some("0\n"), None, &flat_points(20));
            assert_eq!(recorder.writes(), expected);
        });
    }

    #[test]
    fn a_zero_duty_stages_the_highest_stop_temp_and_the_floor_curve() {
        // Goal: a zero duty keeps the fan stopped as long as possible and leaves the firmware
        // on a CoolerControl curve, not its own, above the stop temperature. Method: apply 0
        // through a recording device and compare every write.
        cc_fs::test_runtime(async {
            let info = recorded_fan_curve_info(true, true);
            let (io, mut recorder) = DeviceIo::recording_for_test();

            recorder
                .serve(GpuAMD::set_pmfw_duty(&info, 0, &io))
                .await
                .unwrap();

            let expected = expected_apply(&info, Some("1\n"), Some("80\n"), &flat_points(15));
            assert_eq!(recorder.writes(), expected);
        });
    }

    #[test]
    fn a_zero_duty_without_a_stop_temp_file_stages_the_floor_curve() {
        // Goal: RDNA4 on kernels without the stop temperature file still stops the fan on a
        // zero duty, at the firmware's threshold. Method: apply 0 to a card with only the
        // Zero RPM file and compare every write.
        cc_fs::test_runtime(async {
            let info = recorded_fan_curve_info(true, false);
            let (io, mut recorder) = DeviceIo::recording_for_test();

            recorder
                .serve(GpuAMD::set_pmfw_duty(&info, 0, &io))
                .await
                .unwrap();

            let expected = expected_apply(&info, Some("1\n"), None, &flat_points(15));
            assert_eq!(recorder.writes(), expected);
        });
    }

    #[test]
    fn a_card_without_zero_rpm_gets_only_the_curve() {
        // Goal: a card without the Zero RPM file is never written one. Method: apply a duty
        // and a zero duty, which clamps to the floor, and compare every write.
        cc_fs::test_runtime(async {
            let info = recorded_fan_curve_info(false, false);
            let (io, mut recorder) = DeviceIo::recording_for_test();

            recorder
                .serve(GpuAMD::set_pmfw_duty(&info, 20, &io))
                .await
                .unwrap();
            recorder
                .serve(GpuAMD::set_pmfw_duty(&info, 0, &io))
                .await
                .unwrap();

            let mut expected = expected_apply(&info, None, None, &flat_points(20));
            expected.extend(expected_apply(&info, None, None, &flat_points(15)));
            assert_eq!(recorder.writes(), expected);
        });
    }

    #[test]
    fn a_profile_reaching_zero_stages_its_stop_temp_with_the_curve() {
        // Goal: the stop temperature shares the Zero RPM flag, so it must ride in the curve's
        // upload or the firmware resets it. Method: apply a profile that reaches 0 at 40C and
        // compare every write.
        cc_fs::test_runtime(async {
            let info = recorded_fan_curve_info(true, true);
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let profile = [(40.0, 0), (60.0, 50), (80.0, 100)];

            recorder
                .serve(GpuAMD::set_pmfw_profile(&info, &profile, &io))
                .await
                .unwrap();

            let points = [(40, 15), (60, 50), (80, 100), (80, 100), (80, 100)];
            let expected = expected_apply(&info, Some("1\n"), Some("40\n"), &points);
            assert_eq!(recorder.writes(), expected);
        });
    }

    #[test]
    fn a_profile_reaching_zero_without_a_stop_temp_file_turns_zero_rpm_on() {
        // Goal: without a stop temperature file, a profile that reaches 0 still gets Zero RPM,
        // at the firmware's threshold. Method: apply such a profile and compare every write.
        cc_fs::test_runtime(async {
            let info = recorded_fan_curve_info(true, false);
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let profile = [(40.0, 0), (60.0, 50), (80.0, 100)];

            recorder
                .serve(GpuAMD::set_pmfw_profile(&info, &profile, &io))
                .await
                .unwrap();

            let points = [(40, 15), (60, 50), (80, 100), (80, 100), (80, 100)];
            let expected = expected_apply(&info, Some("1\n"), None, &points);
            assert_eq!(recorder.writes(), expected);
        });
    }

    #[test]
    fn a_profile_that_never_reaches_zero_turns_zero_rpm_off() {
        // Goal: the firmware must not stop a fan the profile wants spinning, so a profile that
        // stays above 0 turns Zero RPM off, and no stop temperature or reset is written.
        // Method: apply such a profile to a card with both files and compare every write.
        cc_fs::test_runtime(async {
            let info = recorded_fan_curve_info(true, true);
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let profile = [(40.0, 20), (60.0, 50), (80.0, 100)];

            recorder
                .serve(GpuAMD::set_pmfw_profile(&info, &profile, &io))
                .await
                .unwrap();

            let points = [(40, 20), (60, 50), (80, 100), (80, 100), (80, 100)];
            let expected = expected_apply(&info, Some("0\n"), None, &points);
            assert_eq!(recorder.writes(), expected);
        });
    }

    #[test]
    #[serial]
    fn failing_to_turn_zero_rpm_off_still_applies_the_curve() {
        // Goal: a spinning fan is the safe side, so a Zero RPM write that fails must not block
        // the duty. Method: point Zero RPM under a file so its write fails, apply a duty, and
        // check the curve was still committed.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            let blocker = ctx.test_base_path.join("not_a_dir");
            cc_fs::write(&blocker, b"x".to_vec()).await.unwrap();
            let info = FanCurveInfo {
                zero_rpm: Some(blocker.join("fan_zero_rpm_enable")),
                zero_rpm_stop_temp: None,
                ..fan_curve_info_with_paths(&ctx).await
            };

            let result = GpuAMD::set_pmfw_duty(&info, 20, &DeviceIo::default()).await;

            let curve = cc_fs::read_txt(&info.path).await.unwrap();
            assert!(result.is_ok(), "{result:?}");
            assert_eq!(curve, "c\n");
        });
    }

    #[test]
    #[serial]
    fn failing_to_turn_zero_rpm_on_fails_before_any_commit() {
        // Goal: a zero duty that cannot turn Zero RPM on must say so, not commit a floor curve
        // that leaves the fan spinning silently. Method: point Zero RPM under a file so its
        // write fails, apply 0, and check the curve file was never written.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            let blocker = ctx.test_base_path.join("not_a_dir");
            cc_fs::write(&blocker, b"x".to_vec()).await.unwrap();
            let info = FanCurveInfo {
                zero_rpm: Some(blocker.join("fan_zero_rpm_enable")),
                ..fan_curve_info_with_paths(&ctx).await
            };

            let result = GpuAMD::set_pmfw_duty(&info, 0, &DeviceIo::default()).await;

            let curve = cc_fs::read_txt(&info.path).await.unwrap();
            let err = result.unwrap_err().to_string();
            assert!(err.contains("Zero RPM Enable"), "actual: {err}");
            assert_eq!(curve, "OD_FAN_CURVE:\n", "nothing may be committed");
        });
    }

    #[test]
    #[serial]
    fn failing_to_stage_the_stop_temp_fails_before_any_commit() {
        // Goal: with Zero RPM on, a stop temperature that cannot be staged must fail the apply
        // before the curve goes out, even though Zero RPM itself staged. Method: point the stop
        // temperature under a file so its write fails, apply 0, and check Zero RPM was staged
        // but the curve file was never written.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            let blocker = ctx.test_base_path.join("not_a_dir");
            cc_fs::write(&blocker, b"x".to_vec()).await.unwrap();
            let info = FanCurveInfo {
                zero_rpm_stop_temp: Some(blocker.join("fan_zero_rpm_stop_temperature")),
                ..fan_curve_info_with_paths(&ctx).await
            };

            let result = GpuAMD::set_pmfw_duty(&info, 0, &DeviceIo::default()).await;

            let zero_rpm = cc_fs::read_txt(info.zero_rpm.as_ref().unwrap())
                .await
                .unwrap();
            let curve = cc_fs::read_txt(&info.path).await.unwrap();
            let err = result.unwrap_err().to_string();
            assert!(err.contains("Zero RPM Stop Temperature"), "actual: {err}");
            assert_eq!(
                zero_rpm, "1\n",
                "Zero RPM stages before the stop temperature"
            );
            assert_eq!(curve, "OD_FAN_CURVE:\n", "nothing may be committed");
        });
    }

    #[test]
    fn resetting_restores_every_setting_and_stages_nothing() {
        // Goal: the reset and shutdown path hands everything back with restores, each of which
        // commits by itself, and never stages a value. Method: reset through a recording
        // device and compare every write.
        cc_fs::test_runtime(async {
            let info = recorded_fan_curve_info(true, true);
            let (io, mut recorder) = DeviceIo::recording_for_test();

            recorder
                .serve(GpuAMD::reset_fan_curve_and_zero_rpm(&info, &io))
                .await
                .unwrap();

            let expected = [
                (info.zero_rpm.clone().unwrap(), "r\n".to_owned()),
                (info.zero_rpm_stop_temp.clone().unwrap(), "r\n".to_owned()),
                (info.path.clone(), "r\n".to_owned()),
            ];
            assert_eq!(recorder.writes(), expected);
        });
    }

    /// Goal: the shutdown reset must go through the device's worker, not inline, or a wedged
    /// card blocks shutdown past its budget. Method: reset through a worker nobody drains and
    /// assert it gives up instead of writing.
    #[test]
    #[serial]
    fn resetting_a_wedged_device_fails_instead_of_blocking() {
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            let info = fan_curve_info_with_paths(&ctx).await;
            let (wedged, _rx) = DeviceIo::wedged_for_test(Duration::from_millis(20));

            let result = GpuAMD::reset_fan_curve_and_zero_rpm(&info, &wedged).await;

            let curve = cc_fs::read_txt(&info.path).await.unwrap();
            assert!(result.is_err(), "a wedged device must not report success");
            assert!(curve.contains('r').not(), "nothing may reach the card");
        });
    }

    /// Goal: a failed curve reset must surface even when the Zero RPM resets also fail, since the
    /// fan is then still on the daemon's curve. Method: fail all three writes through a worker
    /// nobody drains and assert the returned error is the curve's.
    #[test]
    #[serial]
    fn a_failed_curve_reset_outranks_failed_zero_rpm_resets() {
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            let info = fan_curve_info_with_paths(&ctx).await;
            assert!(info.zero_rpm.is_some());
            assert!(info.zero_rpm_stop_temp.is_some());
            let (wedged, _rx) = DeviceIo::wedged_for_test(Duration::from_millis(20));

            let result = GpuAMD::reset_fan_curve_and_zero_rpm(&info, &wedged).await;

            let err = result.expect_err("a wedged device must not report success");
            assert_eq!(
                err.to_string(),
                "Resetting Fan Curve file to automatic mode"
            );
        });
    }

    #[test]
    #[serial]
    fn resetting_to_default_does_return_the_fan_curve() {
        // Verifies the reset-to-default and shutdown path still hands the curve back to the
        // firmware, which is the one case where resetting it is the whole point.
        cc_fs::test_runtime(async {
            let ctx = load_setup();
            // given: a device with both Zero RPM endpoints present.
            let info = fan_curve_info_with_paths(&ctx).await;

            // when:
            let result = GpuAMD::reset_fan_curve_and_zero_rpm(&info, &DeviceIo::default()).await;

            // then:
            let curve = cc_fs::read_txt(&info.path).await.unwrap();
            let zero_rpm = cc_fs::read_txt(info.zero_rpm.as_ref().unwrap())
                .await
                .unwrap();
            assert!(result.is_ok());
            assert_eq!(curve, "r\n");
            assert_eq!(zero_rpm, "r\n");
        });
    }

    #[test]
    fn an_unanswered_load_channel_leaves_load_off_without_fdinfo() {
        // Goal: a load read that got no answer adds no Load channel and never probes the fdinfo
        // fallback. Method: init the channel through a GPU worker that never answers and an
        // identity reader whose worker records every read, then require no channel and no read.
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("gpu_busy_percent"), "42\n").unwrap();
            let (wedged, _gpu_rx) = DeviceIo::wedged_for_test(Duration::from_millis(20));
            let (identity_io, mut identity_rx) =
                DeviceIo::wedged_for_test(Duration::from_millis(20));
            let identity = IdentityReader::with_io(identity_io, |_, _| {
                panic!("the fdinfo fallback restarted the identity worker")
            });
            let mut channels = Vec::new();

            let fdinfo = GpuAMD::init_load_channel(
                dir.path(),
                dir.path(),
                &wedged,
                &identity,
                &[],
                &mut channels,
            )
            .await;

            assert!(matches!(fdinfo, Ok(None)), "{fdinfo:?}");
            assert!(channels.is_empty(), "{channels:?}");
            assert!(
                identity_rx.try_recv().is_err(),
                "the fdinfo fallback read the GPU's identity"
            );
        });
    }

    #[test]
    fn a_load_read_with_no_answer_takes_no_fallback() {
        // Goal: only an answered error moves Load to DRM fdinfo; a read that got no answer, as from
        // a GPU waking from D3cold, leaves Load off instead of committing the boot to fdinfo.
        // Method: probe a readable load, an absent one and one through a worker that never answers.
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("gpu_busy_percent"), "42\n").unwrap();
            let absent = dir.path().join("absent");
            let (wedged, _rx) = DeviceIo::wedged_for_test(Duration::from_millis(20));

            let supported = GpuAMD::init_load(dir.path(), &DeviceIo::default()).await;
            let unsupported = GpuAMD::init_load(&absent, &DeviceIo::default()).await;
            let unanswered = GpuAMD::init_load(dir.path(), &wedged).await;

            assert!(
                matches!(supported, HwmonLoad::Supported(_)),
                "{supported:?}"
            );
            assert!(
                matches!(unsupported, HwmonLoad::Unsupported),
                "{unsupported:?}"
            );
            assert!(
                matches!(unanswered, HwmonLoad::Unanswered),
                "{unanswered:?}"
            );
        });
    }
}

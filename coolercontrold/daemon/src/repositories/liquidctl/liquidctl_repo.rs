// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use chrono::{DateTime, Local};
use std::cell::{Cell, RefCell};
use std::clone::Clone;
use std::collections::{HashMap, HashSet};
use std::ops::Not;
use std::path::Path;
use std::rc::Rc;
use std::str::FromStr;
use std::string::ToString;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::device::health::FailsafeRef;
use crate::device::{
    ChannelKind, ChannelName, ChannelSample, ChannelStatus, DeviceInfo, DeviceType, DeviceUID,
    Duty, LcInfo, Status, StatusWriter, Temp, TempInfo, TempStatus, TypeIndex, UID,
};
use crate::diagnostics::support::HardwareSupportController;
use crate::overrides::OverridesController;
use crate::repositories::device_summary;
use crate::repositories::failsafe::{self, FailsafeStatusData};
use crate::repositories::hwmon::device_io::reply_timeout_for;
use crate::repositories::hwmon::devices;
use crate::repositories::liquidctl::base_driver::BaseDriver;
use crate::repositories::liquidctl::device_mapper::DeviceMapper;
use crate::repositories::liquidctl::liqctld_http::{Endpoint, LIQCTLD_CONNECTION_TRIES};
use crate::repositories::liquidctl::liqctld_io::{is_unanswered, LiqctldControl, LiqctldIo};
use crate::repositories::liquidctl::liqctld_schema::{
    ColorRequest, DeviceResponse, DevicesResponse, LCStatus, StatusResponse,
};
use crate::repositories::liquidctl::liqctld_service;
use crate::repositories::liquidctl::supported_devices::device_support;
use crate::repositories::liquidctl::supported_devices::device_support::StatusMap;
use crate::repositories::repository::{DeviceList, DeviceLock, InitError, Repository};
use crate::repositories::utils::{apply_device_command_delay, is_timed_read};
use crate::rt::{sleep, timeout};
use crate::setting::{
    LcdModeKind, LcdModeName, LcdSettings, LightingSettings, SettingKind, TempSource,
};
use crate::Device;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use futures_util::future::join_all;
use futures_util::TryFutureExt;
use heck::ToTitleCase;
use log::{debug, error, info, trace, warn};
use regex::Regex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::{oneshot, Semaphore};
use tokio_util::sync::CancellationToken;

const PATTERN_TEMP_SOURCE_NUMBER: &str = r"(?P<number>\d+)$";
/// Time to wait for the liqctld Python service to start listening on its socket.
const LIQCTLD_STARTUP_WAIT_MS: u64 = 300;
/// Best-effort window for liqctld to acknowledge `/quit` at shutdown. A wedged service would
/// otherwise block on the full 15s request timeout, so bound it tightly here.
const LIQCTLD_QUIT_TIMEOUT: Duration = Duration::from_secs(2);
/// Time to wait for the liqctld child to exit gracefully before force-killing its process group.
/// The Python service self-exits within ~4s of a signal, so this covers it with margin while
/// keeping total shutdown well under systemd's `TimeoutStopSec`.
const LIQCTLD_GRACEFUL_EXIT_TIMEOUT: Duration = Duration::from_secs(4);
const LIQCTLD_REAP_TIMEOUT: Duration = Duration::from_secs(1);
/// liqctld answers a handshake from a thread of its own at once, even while a device call is stuck,
/// so this only has to cover a loaded host.
const LIQCTLD_HANG_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
/// Total initialization attempts, the first plus its retries. Kept low: a failure escalates to
/// reconnecting the device, which reopens it. Retrying a dead handle only delays that.
const LIQCTLD_INIT_ATTEMPTS_MAX: usize = 2;
const _: () = assert!(LIQCTLD_INIT_ATTEMPTS_MAX >= 1);
const LIQCTLD_INIT_PAUSE_MS: u64 = 1_000;
/// Attempts at a device's first status read at startup, one poll interval apart. liquidctl reveals
/// temps only in a status, so a device that never answers is left out rather than kept with no
/// known temps or failsafe values. The retries keep one glitched read from dropping it.
const FIRST_STATUS_ATTEMPTS: usize = 3;
const _: () = assert!(FIRST_STATUS_ATTEMPTS >= 1);

/// Delay before each attempt after the first. The first failure escalates with no wait, so this is
/// indexed by the number of attempts already made. Past the end, recovery stops until the next
/// resume: a device that is simply gone must not be retried forever.
const RECOVERY_BACKOFF: [Duration; 3] = [
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

/// An attempt reconnects each device and restarts liqctld only when liqctld itself does not
/// answer. A restart cannot reach a device wedged below the process: in #608 two Asetek 690LCs
/// timed out on their first USB control transfer from a fresh liqctld too. And a fresh liqctld
/// leaves out a device that fails to connect, so restarting for it loses it until the daemon
/// restarts.
#[derive(Debug, Default)]
struct RecoveryState {
    /// Devices whose last re-initialization failed, by liqctld device id.
    failed_devices: HashSet<TypeIndex>,
    attempts: usize,
    /// When the next attempt may run. `None` when none is scheduled or recovery has given up.
    next_attempt_at: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum RecoveryOutcome {
    Recovered,
    Retrying(Duration),
    GaveUp,
}

impl RecoveryState {
    /// The first attempt is due immediately: the devices that hit this fail every init retry on
    /// every resume, so waiting only leaves them dead for longer.
    fn begin_episode(&mut self, failed_devices: HashSet<TypeIndex>) {
        if failed_devices.is_empty() {
            self.clear();
            return;
        }
        self.failed_devices = failed_devices;
        self.attempts = 0;
        self.next_attempt_at = Some(Instant::now());
    }

    /// Adds devices to recovery without resetting a scheduled episode's attempts or timing.
    ///
    /// An episode that gave up starts over with all of them only when a device is new to it: the
    /// same devices failing again must not respawn liqctld forever.
    fn merge_episode(&mut self, failed_devices: HashSet<TypeIndex>) {
        if failed_devices.is_empty() {
            return;
        }
        if self.next_attempt_at.is_some() || failed_devices.is_subset(&self.failed_devices) {
            self.failed_devices.extend(failed_devices);
        } else {
            let mut all_failed = std::mem::take(&mut self.failed_devices);
            all_failed.extend(failed_devices);
            self.begin_episode(all_failed);
            assert!(self.next_attempt_at.is_some());
        }
        assert!(self.failed_devices.is_empty().not());
    }

    fn clear(&mut self) {
        self.failed_devices.clear();
        self.attempts = 0;
        self.next_attempt_at = None;
    }

    fn is_attempt_due(&self) -> bool {
        if self.failed_devices.is_empty() {
            return false;
        }
        self.next_attempt_at
            .is_some_and(|attempt_at| Instant::now() >= attempt_at)
    }

    /// Claims the due attempt so a concurrent poll cannot start a second one. Returns its number.
    fn claim_attempt(&mut self) -> usize {
        self.next_attempt_at = None;
        self.attempts += 1;
        self.attempts
    }

    fn record_attempt(&mut self, still_failed: HashSet<TypeIndex>) -> RecoveryOutcome {
        assert!(
            self.attempts > 0,
            "an attempt must be claimed before it is recorded"
        );
        if still_failed.is_empty() {
            self.clear();
            return RecoveryOutcome::Recovered;
        }
        self.failed_devices = still_failed;
        let Some(delay) = RECOVERY_BACKOFF.get(self.attempts - 1).copied() else {
            self.next_attempt_at = None;
            return RecoveryOutcome::GaveUp;
        };
        self.next_attempt_at = Some(Instant::now() + delay);
        RecoveryOutcome::Retrying(delay)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CatchUpEscalation {
    CaughtUp,
    /// Recovery initializes devices, which `no_init` forbids.
    NotEscalated,
    Escalated,
}

fn escalate_catch_up(
    recovery: &mut RecoveryState,
    failed_devices: HashSet<TypeIndex>,
    no_init: bool,
) -> CatchUpEscalation {
    if failed_devices.is_empty() {
        return CatchUpEscalation::CaughtUp;
    }
    if no_init {
        return CatchUpEscalation::NotEscalated;
    }
    recovery.merge_episode(failed_devices);
    CatchUpEscalation::Escalated
}

#[derive(Debug, Default)]
struct ServiceRestarts {
    /// Bumped by the supervisor before each in-place restart.
    count: Arc<AtomicU32>,
    seen: Cell<u32>,
}

impl ServiceRestarts {
    fn claim_unseen(&self) -> bool {
        let count = self.count.load(Ordering::Acquire);
        debug_assert!(count >= self.seen.get());
        if count == self.seen.get() {
            return false;
        }
        self.seen.set(count);
        true
    }

    /// A service the repository starts itself supersedes every restart counted so far.
    fn mark_seen(&self) {
        self.seen.set(self.count.load(Ordering::Acquire));
    }
}

/// Clears the flag when dropped, so a read cancelled midway leaves its device readable.
struct StatusReadClaim<'f>(&'f Cell<bool>);

impl<'f> StatusReadClaim<'f> {
    fn take(in_flight: &'f Cell<bool>) -> Option<Self> {
        if in_flight.replace(true) {
            return None;
        }
        Some(Self(in_flight))
    }
}

impl Drop for StatusReadClaim<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

struct DeviceGate {
    /// A `Semaphore(1)` serializes the daemon's liqctld requests for the device, so it never opens
    /// more concurrent connections to one device than liqctld (which processes each device
    /// serially) can use.
    permit: Semaphore,
    /// A tick that finds a status read still running skips the device instead of queueing behind
    /// the permit, so an unanswering device builds no backlog of reads and every tick it misses
    /// counts toward failsafe.
    status_read_in_flight: Cell<bool>,
}

pub struct LiquidctlRepo {
    config: Rc<Config>,
    overrides: Rc<OverridesController>,
    /// Serves the liqctld calls that belong to no device.
    liqctld_control: LiqctldControl,
    /// Apart from `liqctld_control` so the hang check never queues behind a control call, and with
    /// one connect try so a liqctld that is not listening, starting or gone, is never taken for one
    /// that hangs.
    liqctld_probe: LiqctldControl,
    /// At most one hang check runs at a time. Status reads from overlapping ticks time out together.
    hang_check_active: Cell<bool>,
    /// One worker per device, by liqctld id, so this thread does no socket IO.
    liqctld_devices: HashMap<TypeIndex, LiqctldIo>,
    /// Set true when the supervisor task is spawned, false when it exits. The sidecar `JoinHandle`
    /// cannot cross back to this thread, so this flag stands in for `JoinHandle::is_finished`.
    liqctld_service_running: Arc<AtomicBool>,
    /// Receives the supervisor's exit `Result` so shutdown can await its graceful exit and startup
    /// can report why it died. Replaced on each (re)spawn.
    liqctld_service_done: RefCell<Option<oneshot::Receiver<Result<()>>>>,
    liqctld_stop_token: RefCell<CancellationToken>,
    run_token: CancellationToken,
    device_mapper: DeviceMapper,
    devices: HashMap<UID, DeviceLock>,
    hardware_support: Option<Rc<HardwareSupportController>>,
    preloaded_statuses: RefCell<HashMap<u8, LCStatus>>,
    /// The lines each device's next status is parsed into: the one before last tick's, handed
    /// back when a new status replaces it.
    spare_statuses: RefCell<HashMap<u8, LCStatus>>,
    /// Each device's status map, kept across ticks and refreshed in place from its preloaded
    /// lines, so a tick costs no map or key allocations: see `refresh_status_map`.
    status_maps: RefCell<HashMap<TypeIndex, StatusMap>>,
    /// Each device's status as its driver maps it, kept across ticks and refilled in place, so a
    /// tick reporting the same channels as the last keeps every name.
    driver_statuses: RefCell<HashMap<TypeIndex, (Vec<ChannelStatus>, Vec<TempStatus>)>>,
    failsafe_statuses: RefCell<HashMap<TypeIndex, FailsafeStatusData>>,
    disabled_channels: RefCell<HashMap<UID, Vec<ChannelName>>>,
    /// In milliseconds. Loaded once at startup from config.
    device_delays: HashMap<UID, u16>,
    device_gates: HashMap<TypeIndex, DeviceGate>,
    /// What each device reported at discovery, before any legacy690 flip rewrote its name and
    /// driver class. A fresh liqctld reports these pre-flip values again, so they are what a
    /// post-restart device list has to be compared against; comparing against the current, flipped
    /// state would see every 690LC as a different device.
    initial_descriptors: HashMap<TypeIndex, InitialDescriptor>,
    initial_found_count: usize,
    /// Driver locations of devices left out for returning no first status. They stay claimed so
    /// hwmon does not pick the same unresponsive device up through its kernel driver.
    unreadable_locations: Vec<String>,
    recovery: RefCell<RecoveryState>,
    /// Devices the running liqctld has not re-bound since it replaced the one that discovered
    /// them: unmatched after a restart, or without their legacy690 or direct access re-applied.
    /// Their id may now be another cooler, or a 690LC without its flip, so a reconnect by id could
    /// drive the wrong one. Only a later restart that re-binds them takes them out. Outlives a
    /// recovery episode, as the service it describes does.
    unbound_devices: RefCell<HashSet<TypeIndex>>,
    /// True while liqctld is being restarted, or while a catch-up re-applies driver choices.
    /// Preloads spawned by a later tick skip their reads rather than counting them as failures:
    /// during our own restart the service is deliberately down, and latching failsafe for it would
    /// be a self-inflicted fan spin-up.
    restart_in_progress: Cell<bool>,
    /// True for a whole catch-up, so neither recovery nor another catch-up overlaps it.
    catch_up_active: Cell<bool>,
    service_restarts: ServiceRestarts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InitialDescriptor {
    device_type: String,
    description: String,
}

/// What liqctld reports gif support under, in the statuses `initialize` returns.
const LCD_GIF_SUPPORT_KEY: &str = "lcd gif support";
const LCD_IMAGE_MODE_NAME_NO_GIF: &str = "Image";

/// An absent key means the device was never asked, which is every device but the one screen
/// that can refuse, so only an explicit denial withdraws anything.
fn lcd_gif_refused(status_map: &StatusMap) -> bool {
    status_map
        .get(LCD_GIF_SUPPORT_KEY)
        .is_some_and(|supported| supported == "false")
}

/// liqctld answers for this rather than the daemon deciding: liquidctl gates its refusal on
/// the USB product id as well as the firmware major, and the product id never leaves that
/// process. Runs before anything reads the device list, so the mode is never offered at all.
fn withdraw_lcd_gif_support(device_info: &mut DeviceInfo) {
    for channel in device_info.channels.values_mut() {
        let ChannelKind::Lcd { modes, info } = &mut channel.kind else {
            continue;
        };
        if let Some(lcd_info) = info.as_mut() {
            lcd_info.gif_supported = false;
        }
        for mode in modes.iter_mut().filter(|mode| mode.image) {
            mode.frontend_name = LCD_IMAGE_MODE_NAME_NO_GIF.to_string();
        }
    }
}

/// A pure helper so the mapping is testable without standing up liqctld. Adds the two things
/// only this repository knows: the liquidctl driver class, which is more precise than the
/// generic driver name, and the device firmware.
fn liquidctl_summary(device: &Device, enabled: bool) -> crate::diagnostics::report::DeviceSummary {
    let mut summary = crate::diagnostics::report::DeviceSummary::from_device(device, enabled);
    if let Some(lc_info) = device.lc_info.as_ref() {
        summary.driver = Some(lc_info.driver_type.to_string());
        summary
            .firmware_version
            .clone_from(&lc_info.firmware_version);
    }
    summary.hwmon_backed = device
        .info
        .driver_info
        .locations
        .iter()
        .any(|location| location.contains("hwmon"));
    summary
}

/// liquidctl reports every channel whatever its settings, so the disabled ones are left out
/// every tick.
fn write_enabled(
    writer: &mut StatusWriter<'_>,
    channels: &[ChannelStatus],
    temps: &[TempStatus],
    disabled: &[ChannelName],
) {
    let enabled = |name: &String| disabled.contains(name).not();
    for temp in temps.iter().filter(|temp| enabled(&temp.name)) {
        writer.temp(&temp.name, temp.temp);
    }
    for channel in channels.iter().filter(|channel| enabled(&channel.name)) {
        writer.channel(&channel.name, ChannelSample::from(channel));
    }
}

impl LiquidctlRepo {
    pub async fn new(
        config: Rc<Config>,
        run_token: CancellationToken,
        overrides: Rc<OverridesController>,
    ) -> Result<Self> {
        if config
            .get_settings()
            .is_ok_and(|settings| settings.liquidctl_integration.not())
        {
            let _: Result<()> = async {
                // attempt to quickly shut down the liqctld service if it happens to be running.
                LiqctldControl::spawn(Endpoint::liqctld(1))?
                    .post_quit()
                    .await
            }
            .await;
            return Err(InitError::LiqctldDisabled.into());
        }
        // verify_env spawns a Python process via the supervisor's `tokio::process`, so it runs on
        // the sidecar, where the supervisor's child processes live.
        if let Err(err) = crate::sidecar::handle()
            .run(liqctld_service::verify_env)
            .await
            .unwrap_or_else(Err)
        {
            let msg = format!(
                "Python liquidctl system package not detected. If you want liquidctl device \
                support, please make sure the liquidctl package is installed with your \
                distribution's package manager. If not, you may disable liquidctl support \
                to no longer see this message. {err}"
            );
            return Err(InitError::PythonEnv { msg }.into());
        }
        let stop_token = CancellationToken::new();
        let running = Arc::new(AtomicBool::new(false));
        let service_restarts = ServiceRestarts::default();
        let done_rx = Self::spawn_service_task(
            &running,
            run_token.clone(),
            stop_token.clone(),
            Arc::clone(&service_restarts.count),
        );
        sleep(Duration::from_millis(LIQCTLD_STARTUP_WAIT_MS)).await;
        let liqctld_control = LiqctldControl::spawn(Endpoint::liqctld(LIQCTLD_CONNECTION_TRIES))
            .map_err(|err| InitError::Connection {
                msg: err.to_string(),
            })?;
        // The handshake's connect tries cover liqctld's startup device scan.
        if let Err(err) = liqctld_control.handshake().await {
            let err_msg = Self::service_exit_message(&running, done_rx, &err).await;
            return Err(InitError::Connection { msg: err_msg }.into());
        }
        let probe_endpoint = Endpoint {
            io_timeout: LIQCTLD_HANG_CHECK_TIMEOUT,
            ..Endpoint::liqctld(1)
        };
        let liqctld_probe =
            LiqctldControl::spawn(probe_endpoint).map_err(|err| InitError::Connection {
                msg: err.to_string(),
            })?;
        Ok(LiquidctlRepo {
            config,
            overrides,
            liqctld_control,
            liqctld_probe,
            hang_check_active: Cell::new(false),
            liqctld_devices: HashMap::new(),
            liqctld_service_running: running,
            liqctld_service_done: RefCell::new(Some(done_rx)),
            liqctld_stop_token: RefCell::new(stop_token),
            run_token,
            device_mapper: DeviceMapper::new(),
            devices: HashMap::new(),
            hardware_support: None,
            preloaded_statuses: RefCell::new(HashMap::new()),
            spare_statuses: RefCell::new(HashMap::new()),
            status_maps: RefCell::new(HashMap::new()),
            driver_statuses: RefCell::new(HashMap::new()),
            failsafe_statuses: RefCell::new(HashMap::new()),
            disabled_channels: RefCell::new(HashMap::new()),
            device_delays: HashMap::new(),
            device_gates: HashMap::new(),
            initial_descriptors: HashMap::new(),
            initial_found_count: 0,
            unreadable_locations: Vec::new(),
            recovery: RefCell::new(RecoveryState::default()),
            unbound_devices: RefCell::default(),
            restart_in_progress: Cell::new(false),
            catch_up_active: Cell::new(false),
            service_restarts,
        })
    }

    /// `None` in tests, which skips publishing.
    #[must_use]
    pub fn with_hardware_support(
        mut self,
        hardware_support: Rc<HardwareSupportController>,
    ) -> Self {
        self.hardware_support = Some(hardware_support);
        self
    }

    /// Reads only what is already in memory, so generating a report never re-enumerates USB
    /// devices.
    fn record_detected_device(&self, device: &Device, enabled: bool) {
        let Some(hardware_support) = self.hardware_support.as_ref() else {
            return;
        };
        hardware_support.record_device_summary(&device.uid, liquidctl_summary(device, enabled));
    }

    /// This repository has no sysfs-level evidence, so the verdict carries none: an unexplained
    /// "not controllable" is honest, invented measurements are not.
    fn publish_channel_drivability(&self) {
        let Some(hardware_support) = self.hardware_support.as_ref() else {
            return;
        };
        for (device_uid, device_lock) in &self.devices {
            hardware_support.record_device_channels(device_uid, &device_lock.borrow().info);
        }
    }

    fn spawn_service_task(
        running: &Arc<AtomicBool>,
        run_token: CancellationToken,
        stop_token: CancellationToken,
        restarts: Arc<AtomicU32>,
    ) -> oneshot::Receiver<Result<()>> {
        running.store(true, Ordering::Release);
        let running = Arc::clone(running);
        let (done_tx, done_rx) = oneshot::channel();
        crate::sidecar::handle().spawn(move || async move {
            let result = liqctld_service::run(run_token, stop_token, restarts).await;
            running.store(false, Ordering::Release);
            let _ = done_tx.send(result);
        });
        done_rx
    }

    /// A supervisor that already exited sends its result right after clearing `running`, so it is
    /// awaited to report why. Otherwise the failure is purely client-side.
    async fn service_exit_message(
        running: &Arc<AtomicBool>,
        done_rx: oneshot::Receiver<Result<()>>,
        client_err: &anyhow::Error,
    ) -> String {
        if running.load(Ordering::Acquire) {
            return client_err.to_string();
        }
        match done_rx.await {
            Ok(Ok(())) => {
                format!("liqctld service exited without error. Client error: {client_err}")
            }
            Ok(Err(service_err)) => {
                format!(
                    "liqctld service exited with error: {service_err} ; Client error: {client_err}"
                )
            }
            Err(_) => client_err.to_string(),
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

    fn device_gate(&self, device_id: TypeIndex) -> &DeviceGate {
        self.device_gates
            .get(&device_id)
            .expect("device_gates has an entry for every registered device")
    }

    fn device_permit(&self, device_id: TypeIndex) -> &Semaphore {
        &self.device_gate(device_id).permit
    }

    fn device_io(&self, device_id: TypeIndex) -> Result<&LiqctldIo> {
        self.liqctld_devices
            .get(&device_id)
            .with_context(|| format!("No liqctld worker for liquidctl device #{device_id}"))
    }

    /// Returns false when the device has to be left out.
    async fn attach_device(
        &mut self,
        device: &mut Device,
        direct_access: bool,
        poll_rate: f64,
    ) -> Result<bool> {
        if let Err(err) = self.start_device_io(device, poll_rate) {
            error!("{err:#}. This device is unmanaged.");
            return Ok(false);
        }
        debug_assert!(self.liqctld_devices.contains_key(&device.type_index));
        device.write_time = self.device_io(device.type_index)?.write_time();
        self.check_for_legacy_690(device).await?;
        self.rename_device_io(device);
        if direct_access {
            if let Err(err) = self.device_io(device.type_index)?.put_direct_access().await {
                error!("Error enabling direct access for: {} - {err}", device.name);
            }
        }
        Ok(true)
    }

    /// A device without a worker is left out: talking to it from this thread is what the worker
    /// exists to avoid.
    fn start_device_io(&mut self, device: &Device, poll_rate: f64) -> Result<()> {
        let device_name = self.overrides.log_device_name(&device.uid, &device.name);
        let io = LiqctldIo::spawn(
            device.type_index,
            device_name.clone(),
            Endpoint::liqctld(LIQCTLD_CONNECTION_TRIES),
            reply_timeout_for(poll_rate),
        )
        .with_context(|| {
            format!("Could not start a liqctld thread for liquidctl device {device_name}")
        })?;
        self.liqctld_devices.insert(device.type_index, io);
        Ok(())
    }

    /// Names the worker after the device again, since a legacy690 flip renames it.
    fn rename_device_io(&mut self, device: &Device) {
        let device_name = self.overrides.log_device_name(&device.uid, &device.name);
        if let Some(io) = self.liqctld_devices.get_mut(&device.type_index) {
            io.rename(device_name);
        }
    }

    pub async fn get_devices(&mut self) -> Result<()> {
        let devices_response = self.liqctld_control.get_all_devices().await?;
        self.initial_found_count = devices_response.found_count;
        let mut unique_device_identifiers = get_unique_identifiers(&devices_response.devices);
        let poll_rate = self.config.get_settings()?.poll_rate;
        // Final guard so no two liquidctl devices share a UID and get dropped from the map.
        let mut assigned_uids: HashSet<UID> = HashSet::new();

        for device_response in devices_response.devices {
            // Recorded before anything filters or rewrites it: unsupported and user-disabled
            // devices still appear in a fresh liqctld's device list, so the comparison a restart
            // runs has to know about them too.
            self.initial_descriptors.insert(
                device_response.id,
                InitialDescriptor {
                    device_type: device_response.device_type.clone(),
                    description: device_response.description.clone(),
                },
            );
            let Some(driver_type) = self.map_driver_type(&device_response) else {
                info!(
                    "The liquidctl Driver: {:?} is currently not supported. If support is desired, please create a feature request.",
                    device_response.device_type
                );
                continue;
            };
            self.preloaded_statuses
                .borrow_mut()
                .insert(device_response.id, Vec::new());
            let device_info = self
                .device_mapper
                .extract_info(&driver_type, &device_response);
            // get_unique_identifiers already dedupes co-present devices; this is the final safety
            // net. A distinct per-device address is used only on a residual collision.
            let identifier = unique_device_identifiers
                .remove(&device_response.id)
                .unwrap_or_default();
            // Resolve to the device's stable sysfs realpath (like the hwmon repo); the raw hidraw
            // and hwmon class paths renumber across boots. Falls back to the liqctld id.
            let distinguisher = stable_device_path(&device_response)
                .unwrap_or_else(|| device_response.id.to_string());
            let (identifier, _) = Device::assign_unique(
                &mut assigned_uids,
                DeviceType::Liquidctl,
                &device_response.description,
                &identifier,
                &[distinguisher.as_str()],
            );
            let mut device = Device::new(
                device_response.description,
                DeviceType::Liquidctl,
                device_response.id,
                Some(LcInfo {
                    driver_type,
                    firmware_version: None,
                    unknown_asetek: false,
                }),
                device_info,
                Some(identifier),
                poll_rate,
            );
            let cc_device_setting = self.config.get_cc_settings_for_device(&device.uid)?;
            let disabled = cc_device_setting.as_ref().is_some_and(|s| s.disable);
            // Recorded before the skip: a disabled device must still appear in
            // the report, or "not detected" and "turned off" look identical.
            self.record_detected_device(&device, disabled.not());
            if disabled {
                info!(
                    "Skipping disabled device: {} with UID: {}",
                    device.name, device.uid
                );
                continue;
            }
            let disabled_channels = cc_device_setting.as_ref().map_or_else(
                Vec::new,
                crate::setting::CCDeviceSettings::get_disabled_channels,
            );
            device
                .info
                .channels
                .retain(|channel_name, _| disabled_channels.contains(channel_name).not());
            self.disabled_channels
                .borrow_mut()
                .insert(device.uid.clone(), disabled_channels);
            let direct_access = cc_device_setting.is_some_and(|s| s.extensions.direct_access);
            if self
                .attach_device(&mut device, direct_access, poll_rate)
                .await?
                .not()
            {
                continue;
            }
            self.register_device(Rc::new(RefCell::new(device)));
        }
        if self.devices.is_empty() {
            info!(
                "No Liqctld supported and enabled devices found. Shutting coolercontrol-liqctld down."
            );
            self.shutdown_service_and_client().await;
        }
        debug!("List of received Devices: {:?}", self.devices);
        info!(
            "Number of liquidctl devices received: {}",
            self.devices.len()
        );
        Ok(())
    }

    fn register_device(&mut self, device_lock: DeviceLock) {
        let (type_index, uid) = {
            let device = device_lock.borrow();
            (device.type_index, device.uid.clone())
        };
        self.device_gates.insert(
            type_index,
            DeviceGate {
                permit: Semaphore::new(1),
                status_read_in_flight: Cell::new(false),
            },
        );
        self.devices.insert(uid, device_lock);
    }

    /// Modifies no cached state: used for device change detection. Devices with empty
    /// descriptions are not usable.
    pub async fn scan_devices(&self) -> Result<Vec<String>> {
        let response = self.liqctld_control.scan_devices().await?;
        Ok(response
            .devices
            .into_iter()
            .map(|d| d.description)
            .filter(|desc| desc.is_empty().not())
            .collect())
    }

    pub fn is_service_running(&self) -> bool {
        self.liqctld_service_running.load(Ordering::Acquire)
    }

    async fn start_service(&self) -> Result<()> {
        debug_assert!(
            self.is_service_running().not(),
            "start_service called while service is already running."
        );
        let stop_token = CancellationToken::new();
        *self.liqctld_stop_token.borrow_mut() = stop_token.clone();
        self.service_restarts.mark_seen();
        let done_rx = Self::spawn_service_task(
            &self.liqctld_service_running,
            self.run_token.clone(),
            stop_token,
            Arc::clone(&self.service_restarts.count),
        );
        *self.liqctld_service_done.borrow_mut() = Some(done_rx);
        sleep(Duration::from_millis(LIQCTLD_STARTUP_WAIT_MS)).await;
        self.liqctld_control.handshake().await?;
        debug_assert!(
            self.is_service_running(),
            "Service must be running after successful start."
        );
        Ok(())
    }

    pub async fn scan_devices_with_restart(&self) -> Vec<String> {
        debug_assert!(
            self.is_service_running().not(),
            "scan_devices_with_restart called while service is running."
        );
        if let Err(err) = self.start_service().await {
            debug!("Failed to start liqctld for on-demand scan: {err}");
            return Vec::new();
        }
        let descriptions = self.scan_devices().await.unwrap_or_default();
        self.shutdown_service_and_client().await;
        debug_assert!(
            self.is_service_running().not(),
            "Service must be stopped after scan_devices_with_restart."
        );
        descriptions
    }

    /// Devices left out for returning no first status are included, so hwmon skips them too.
    pub fn get_all_driver_locations(&self) -> Vec<String> {
        claimed_driver_locations(&self.unreadable_locations, &self.devices)
    }

    /// Completes each device's info from its first status, which is where liquidctl reveals
    /// the temps and whatever else a driver does not announce up front.
    #[allow(clippy::cast_possible_truncation)]
    pub fn update_infos_from_first_status(&self) {
        for device_lock in self.devices.values() {
            let (driver_type, status) = {
                let device = device_lock.borrow();
                let preloaded_statuses = self.preloaded_statuses.borrow();
                let lc_status = preloaded_statuses.get(&device.type_index);
                let Some(status) = lc_status else {
                    error!(
                        "There is no status preloaded for this device: {}",
                        device.uid
                    );
                    continue;
                };
                let driver_type = device
                    .lc_info
                    .as_ref()
                    .expect("Should always be present for LC devices")
                    .driver_type
                    .clone();
                let status = self.map_status(&driver_type, &device.uid, status, device.type_index);
                (driver_type, status)
            };
            let mut device = device_lock.borrow_mut();
            device.info.temps = status
                .temps
                .iter()
                .enumerate()
                .map(|(index, temp_status)| {
                    (
                        temp_status.name.clone(),
                        TempInfo {
                            label: temp_status.name.to_title_case(),
                            number: index as u8 + 1,
                        },
                    )
                })
                .collect();
            self.device_mapper
                .extend_info_from_status(&driver_type, &status, &mut device.info);
        }
    }

    fn map_driver_type(&self, device: &DeviceResponse) -> Option<BaseDriver> {
        BaseDriver::from_str(device.device_type.as_str())
            .ok()
            .filter(|driver| self.device_mapper.is_device_supported(driver))
    }

    /// Returns the status with how long the device took to answer: the permit wait and the
    /// command delay are the daemon's own, so they are left out. No time for a read that failed
    /// without waiting out its timeout, such as one refused unsent: it would average a device
    /// that is not answering down to a cheap one.
    async fn call_status(
        &self,
        device_id: &u8,
        delay_millis: u16,
    ) -> (Result<LCStatus>, Option<Duration>) {
        let _permit = self
            .device_permit(*device_id)
            .acquire()
            .await
            .expect("device permit never closed");
        let recycled = self
            .spare_statuses
            .borrow_mut()
            .remove(device_id)
            .unwrap_or_default();
        let read_started = Instant::now();
        let status_response = match self.device_io(*device_id) {
            Ok(io) => io.status(recycled).await,
            Err(err) => Err(err),
        };
        let elapsed = is_timed_read(&status_response).then(|| read_started.elapsed());
        // Hold the permit through the command delay so the next request to this device observes the
        // gap, matching the write paths. Applied on success or failure (a failed read still spaces
        // the device's next command).
        apply_device_command_delay(delay_millis).await;
        (status_response.map(|response| response.status), elapsed)
    }

    async fn read_first_statuses(&self, retry_interval: Duration) -> Vec<DeviceUID> {
        let overrides = &self.overrides;
        let unreadable = join_all(self.devices.iter().map(|(uid, device_lock)| async move {
            let device_id = device_lock.borrow().type_index;
            let delay_millis = self.device_delay(uid);
            let device_name = || overrides.log_device_name(uid, &device_lock.borrow().name);
            let read = || async { self.call_status(&device_id, delay_millis).await.0 };
            match read_with_retries(&device_name, &self.run_token, retry_interval, read).await {
                Ok(status) => {
                    self.store_status(device_id, status, device_name);
                    None
                }
                Err(err) => {
                    error!(
                        "Liquidctl device {} returned no status after {FIRST_STATUS_ATTEMPTS} \
                         attempts and is left out until the daemon restarts. Check its power and \
                         USB connection; a frozen device may need a full power cycle. - {err}",
                        device_name()
                    );
                    Some(uid.clone())
                }
            }
        }))
        .await;
        let unreadable: Vec<DeviceUID> = unreadable.into_iter().flatten().collect();
        assert!(unreadable.len() <= self.devices.len());
        unreadable
    }

    fn create_status_map(lc_statuses: &LCStatus) -> StatusMap {
        let mut status_map = HashMap::new();
        for lc_status in lc_statuses {
            status_map.insert(lc_status.0.to_lowercase(), lc_status.1.clone());
        }
        status_map
    }

    fn store_status(
        &self,
        device_id: u8,
        mut status: LCStatus,
        device_name: impl FnOnce() -> String,
    ) {
        Self::lowercase_names(&mut status);
        let replaced = self
            .preloaded_statuses
            .borrow_mut()
            .insert(device_id, status);
        if let Some(replaced) = replaced {
            self.spare_statuses.borrow_mut().insert(device_id, replaced);
        }
        let mut fsd_map = self.failsafe_statuses.borrow_mut();
        if let Some(fsd) = fsd_map.get_mut(&device_id) {
            if fsd.record_success() {
                info!(
                    "Recovered from failsafe for liquidctl device: {}. \
                     Resuming normal status reads.",
                    device_name()
                );
            }
        }
    }

    /// Status maps are keyed by lowercase name. liquidctl's names are ASCII, which changes in
    /// place without allocating.
    fn lowercase_names(lc_statuses: &mut LCStatus) {
        for (name, _, _) in lc_statuses {
            if name.is_ascii() {
                name.make_ascii_lowercase();
            } else {
                *name = name.to_lowercase();
            }
        }
    }

    /// Leaves what `create_status_map` would build, from lines already lowercased. Values
    /// overwrite the strings already there and lines that are gone leave, so a device reporting the
    /// same lines costs no allocation.
    fn refresh_status_map(status_map: &mut StatusMap, lc_statuses: &LCStatus) {
        status_map.retain(|key, _| lc_statuses.iter().any(|(name, _, _)| name == key));
        for (name, value, _) in lc_statuses {
            debug_assert!(name.bytes().all(|byte| byte.is_ascii_uppercase().not()));
            match status_map.get_mut(name) {
                Some(current) => current.clone_from(value),
                None => {
                    status_map.insert(name.clone(), value.clone());
                }
            }
        }
        debug_assert!(status_map.len() <= lc_statuses.len());
        debug_assert!(lc_statuses
            .iter()
            .all(|(name, _, _)| status_map.contains_key(name)));
    }

    fn write_normal_status(&self, device: &mut Device, timestamp: DateTime<Local>) {
        let preloaded_statuses = self.preloaded_statuses.borrow();
        let Some(lc_status) = preloaded_statuses.get(&device.type_index) else {
            error!(
                "There is no status preloaded for this device: {}",
                device.uid
            );
            return;
        };
        let Some(lc_info) = device.lc_info.as_ref() else {
            return;
        };
        let driver_type = &lc_info.driver_type;
        let mut driver_statuses = self.driver_statuses.borrow_mut();
        let (channels, temps) = driver_statuses.entry(device.type_index).or_default();
        {
            let mut status_maps = self.status_maps.borrow_mut();
            let status_map = status_maps.entry(device.type_index).or_default();
            Self::refresh_status_map(status_map, lc_status);
            self.device_mapper.refill_status(
                driver_type,
                status_map,
                device.type_index,
                channels,
                temps,
            );
        }
        trace!(
            "Device: {} status updated: {temps:?} {channels:?}",
            device.name
        );
        let disabled_channels = self.disabled_channels.borrow();
        let disabled = disabled_channels
            .get(&device.uid)
            .map_or(&[][..], Vec::as_slice);
        write_enabled(
            &mut device.write_status(timestamp),
            channels,
            temps,
            disabled,
        );
    }

    fn map_status(
        &self,
        driver_type: &BaseDriver,
        device_uid: &DeviceUID,
        lc_statuses: &LCStatus,
        device_index: u8,
    ) -> Status {
        let mut status = {
            let mut status_maps = self.status_maps.borrow_mut();
            let status_map = status_maps.entry(device_index).or_default();
            Self::refresh_status_map(status_map, lc_statuses);
            self.device_mapper
                .extract_status(driver_type, status_map, device_index)
        };
        // liquidctl reports every channel whatever its settings.
        let disabled_channels_lock = self.disabled_channels.borrow();
        let disabled_channels = disabled_channels_lock.get(device_uid).unwrap();
        status
            .channels
            .retain(|channel| disabled_channels.contains(&channel.name).not());
        status
            .temps
            .retain(|channel| disabled_channels.contains(&channel.name).not());
        status
    }

    async fn call_initialize_concurrently(&self) -> Vec<DeviceUID> {
        let devices_to_remove = Rc::new(RefCell::new(vec![]));
        let mut futures = vec![];
        for (uid, device) in &self.devices {
            let delay_millis = self.device_delay(uid);
            let initialize = async move {
                let result = self.call_initialize_per_device(device).await;
                // Awaited here, so the first reads start only after every device's delay.
                apply_device_command_delay(delay_millis).await;
                result
            };
            futures.push(initialize.map_err(|err| {
                let devices_to_remove = Rc::clone(&devices_to_remove);
                devices_to_remove
                    .borrow_mut()
                    .push(device.borrow().uid.clone());
                anyhow!(
                    "Failed to initialize device '{}'. If this occurs during system boot, \
                    the device may require additional time to become ready. Consider increasing \
                    the 'Device Delay at Startup' in the daemon settings - {}",
                    device.borrow().name,
                    err
                )
            }));
        }
        let results: Vec<Result<()>> = join_all(futures).await;
        for result in results {
            if let Err(err) = result {
                error!("{err}");
            }
        }
        Rc::into_inner(devices_to_remove).unwrap().into_inner()
    }

    /// The reconnect gets a single try: the device list is fixed when startup ends, and every other
    /// repository waits on this one. With device initialization off there is no reconnect: another
    /// program may own the device, and a reconnect releases and reclaims its interface.
    async fn call_initialize_per_device(&self, device_lock: &DeviceLock) -> Result<()> {
        let device_index = device_lock.borrow().type_index;
        let status_response = match self.initialize_device(device_index, None).await {
            Ok(status_response) => status_response,
            // Shutting down: a reconnect would only hold up the exit.
            Err(err) if self.run_token.is_cancelled() => return Err(err),
            Err(err) if self.no_init() => return Err(err),
            Err(err) => {
                info!(
                    "Liquidctl device #{device_index} did not initialize, reconnecting it: {err}"
                );
                let io = self.device_io(device_index)?;
                io.put_reconnect().await?;
                io.initialize(None).await?
            }
        };
        let mut device = device_lock.borrow_mut();
        let status_map = Self::create_status_map(&status_response.status);
        let firmware_version = device_support::get_firmware_ver(&status_map);
        device
            .lc_info
            .as_mut()
            .expect("This should always be set for LIQUIDCTL devices")
            .firmware_version = firmware_version;
        if lcd_gif_refused(&status_map) {
            withdraw_lcd_gif_support(&mut device.info);
        }
        Ok(())
    }

    /// Logged at `warn`: the repository escalates from here, so the `error!` belongs to giving up,
    /// not to a failure that is about to be acted on.
    ///
    /// An unbound id may name another device, or one without its legacy690 driver. Initializing it
    /// could succeed and hide that, so it fails unsent and recovery restarts liqctld instead.
    async fn call_reinitialize_concurrently(&self) -> HashSet<TypeIndex> {
        let mut failed_devices = self.unbound_devices.borrow().clone();
        let mut futures = vec![];
        for (uid, device) in &self.devices {
            let device_index = device.borrow().type_index;
            if failed_devices.contains(&device_index) {
                continue;
            }
            let delay = self.device_delay(uid);
            futures.push(async move {
                let result = self.call_reinitialize_per_device(device).await;
                apply_device_command_delay(delay).await;
                (device_index, result)
            });
        }
        for (device_index, result) in join_all(futures).await {
            if let Err(err) = result {
                warn!("Error re-initializing liquidctl device #{device_index}: {err}");
                failed_devices.insert(device_index);
            }
        }
        failed_devices
    }

    /// Returns the ids still failed.
    ///
    /// Only for ids the running liqctld holds bound (see `unbound_devices`): its driver objects
    /// survive a reconnect, so there is no legacy690 flip or direct access to re-apply here.
    async fn reconnect_failed_devices(
        &self,
        failed_devices: &HashSet<TypeIndex>,
    ) -> HashSet<TypeIndex> {
        let mut still_failed = HashSet::with_capacity(failed_devices.len());
        for &device_index in failed_devices {
            match self.reconnect_and_initialize(device_index).await {
                Ok(()) => {
                    info!("Liquidctl device #{device_index} recovered after reconnecting it.");
                }
                Err(err) => {
                    debug!("Reconnecting liquidctl device #{device_index} did not help: {err}");
                    still_failed.insert(device_index);
                }
            }
        }
        debug_assert!(still_failed.is_subset(failed_devices));
        still_failed
    }

    async fn reconnect_and_initialize(&self, device_index: TypeIndex) -> Result<()> {
        self.device_io(device_index)?.put_reconnect().await?;
        self.initialize_device(device_index, None).await?;
        Ok(())
    }

    /// Re-applies legacy690 and direct access after the supervisor restarted liqctld on its own.
    /// No re-init: it resets device modes, and only the wake path re-applies settings after it.
    async fn poll_service_restart(&self) {
        // A restart counted during our own work on the service is claimed on a later tick.
        if self.restart_in_progress.get() {
            return;
        }
        if self.catch_up_active.get() {
            return;
        }
        if self.service_restarts.claim_unseen().not() {
            return;
        }
        self.catch_up_active.set(true);
        let result = self.catch_up_with_service_restart().await;
        self.catch_up_active.set(false);
        let failed_devices = result.unwrap_or_else(|err| {
            debug!("Catching up with the restarted coolercontrol-liqctld failed: {err}");
            self.devices
                .values()
                .map(|device_lock| device_lock.borrow().type_index)
                .collect()
        });
        self.unbound_devices
            .borrow_mut()
            .clone_from(&failed_devices);
        let no_init = self.no_init();
        let failed_names = no_init.then(|| self.log_device_names(&failed_devices));
        let escalation =
            escalate_catch_up(&mut self.recovery.borrow_mut(), failed_devices, no_init);
        match escalation {
            CatchUpEscalation::CaughtUp => {
                debug!("Liquidctl devices caught up with the restarted coolercontrol-liqctld.");
            }
            CatchUpEscalation::NotEscalated => {
                let failed_names = failed_names.expect("not escalated only when init is disabled");
                info!(
                    "Liquidctl devices {failed_names} could not be caught up with after \
                    coolercontrol-liqctld restarted. Init is disabled, so they are not recovered \
                    and are still read without their legacy690 or direct access settings."
                );
            }
            CatchUpEscalation::Escalated => {}
        }
    }

    /// Returns the ids that could not be caught up with.
    async fn catch_up_with_service_restart(&self) -> Result<HashSet<TypeIndex>> {
        assert!(self.catch_up_active.get());
        // The supervisor counts a restart before the new service listens. This first request's
        // connection retries wait for it.
        let fresh = self.liqctld_control.get_all_devices().await?;
        // A device that went unreachable did so against the old service, so each gets a fresh
        // probe against the new one.
        rearm_device_probes(&self.liqctld_devices);
        let matched_devices = self.match_devices_after_restart(&fresh);
        let mut failed_devices = HashSet::new();
        // Reads stay off the driver objects being changed. Up to here they ran, so a service that
        // never came back still latches failsafe.
        self.restart_in_progress.set(true);
        for device_lock in self.devices.values() {
            let device_index = device_lock.borrow().type_index;
            if matched_devices.contains(&device_index).not() {
                failed_devices.insert(device_index);
                continue;
            }
            // Reads that started before the restart may still be retrying. Let them finish first.
            let _permit = self
                .device_permit(device_index)
                .acquire()
                .await
                .expect("device permit never closed");
            if let Err(err) = self.reapply_driver_choices(device_lock).await {
                debug!("Device #{device_index} could not be caught up with: {err}");
                failed_devices.insert(device_index);
            }
        }
        self.restart_in_progress.set(false);
        assert!(failed_devices.len() <= self.devices.len());
        Ok(failed_devices)
    }

    /// Driven from `preload_statuses`, which the main loop spawns per tick and bounds with its
    /// snapshot timeout, so an attempt taking several seconds delays this repository's reads
    /// without stalling the tick loop. Waits while a restart is being caught up with, so the two
    /// never work on the service at once.
    async fn poll_recovery(&self) {
        if self.restart_in_progress.get() {
            return;
        }
        if self.catch_up_active.get() {
            return;
        }
        if self.recovery.borrow().is_attempt_due().not() {
            return;
        }
        let attempt = self.recovery.borrow_mut().claim_attempt();
        if attempt == 1 {
            warn!(
                "A liquidctl device did not come back. Reconnecting it, and retrying on a backoff \
                if that fails."
            );
        } else {
            debug!("Liquidctl device recovery attempt {attempt}.");
        }
        let attempted = self.recovery.borrow().failed_devices.clone();
        let mut still_failed = self.recover_devices(&attempted).await;
        let mut recovery = self.recovery.borrow_mut();
        // A catch-up can merge devices in while a reconnect is under way. They were not
        // attempted, so they stay failed.
        still_failed.extend(recovery.failed_devices.difference(&attempted).copied());
        let outcome = recovery.record_attempt(still_failed);
        Self::log_recovery_outcome(&outcome);
    }

    /// Returns the ids still failed.
    async fn recover_devices(&self, failed_devices: &HashSet<TypeIndex>) -> HashSet<TypeIndex> {
        assert!(failed_devices.is_empty().not());
        let still_failed = if self.can_reconnect(failed_devices).await {
            self.reconnect_failed_devices(failed_devices).await
        } else {
            self.unbind_all_devices();
            self.restart_liqctld_and_recover()
                .await
                .unwrap_or_else(|err| {
                    debug!("Restarting coolercontrol-liqctld failed: {err}");
                    failed_devices.clone()
                })
        };
        let known_devices: HashSet<TypeIndex> = self
            .devices
            .values()
            .map(|device_lock| device_lock.borrow().type_index)
            .collect();
        assert!(still_failed.is_subset(&known_devices));
        still_failed
    }

    /// A restart drops every binding the moment the old service stops, so this runs before it.
    fn unbind_all_devices(&self) {
        let mut unbound_devices = self.unbound_devices.borrow_mut();
        unbound_devices.clear();
        unbound_devices.extend(
            self.devices
                .values()
                .map(|device_lock| device_lock.borrow().type_index),
        );
        assert_eq!(unbound_devices.len(), self.devices.len());
    }

    async fn can_reconnect(&self, failed_devices: &HashSet<TypeIndex>) -> bool {
        if self
            .unbound_devices
            .borrow()
            .is_disjoint(failed_devices)
            .not()
        {
            debug!(
                "Restarting coolercontrol-liqctld, as it has not re-bound these devices since it \
                restarted."
            );
            return false;
        }
        if self.liqctld_control.handshake().await.is_err() {
            info!("coolercontrol-liqctld is not answering. Restarting it.");
            return false;
        }
        true
    }

    fn log_recovery_outcome(outcome: &RecoveryOutcome) {
        match outcome {
            RecoveryOutcome::Recovered => {
                // Deliberately narrow: every device re-initialized, which is all that was
                // verified. A device can initialize and still answer the next read badly, so
                // claiming it is reconnected would put a reassuring line above the errors
                // that follow.
                info!("All liquidctl devices re-initialized.");
            }
            RecoveryOutcome::Retrying(delay) => {
                debug!("Liquidctl devices still unreachable, retrying in {delay:?}.");
            }
            RecoveryOutcome::GaveUp => error!(
                "Liquidctl devices are still unreachable. Giving up until the next resume from \
                sleep. Their failsafe values stay applied."
            ),
        }
    }

    /// The in-progress flag is cleared on every path, so a failed restart cannot leave status
    /// reads suppressed forever.
    async fn restart_liqctld_and_recover(&self) -> Result<HashSet<TypeIndex>> {
        self.restart_in_progress.set(true);
        let result = self.restart_and_reestablish().await;
        self.restart_in_progress.set(false);
        result
    }

    async fn restart_and_reestablish(&self) -> Result<HashSet<TypeIndex>> {
        self.shutdown_service_and_client().await;
        // Shutdown is bounded and force-kills, but if even the reap timed out the supervisor is
        // still alive. Starting another one would leave two services fighting over one socket,
        // which is worse than the unreachable devices we are trying to fix.
        if self.is_service_running() {
            return Err(anyhow!(
                "coolercontrol-liqctld did not exit, so a replacement was not started"
            ));
        }
        self.start_service().await?;
        // A device that went unreachable did so against the old service, so each gets a fresh
        // probe against the new one.
        rearm_device_probes(&self.liqctld_devices);
        let fresh = self.liqctld_control.get_all_devices().await?;
        let matched_devices = self.match_devices_after_restart(&fresh);
        let mut still_failed = HashSet::new();
        for device_lock in self.devices.values() {
            let device_index = device_lock.borrow().type_index;
            if matched_devices.contains(&device_index).not() {
                still_failed.insert(device_index);
                continue;
            }
            if let Err(err) = self.reestablish_device(device_lock).await {
                debug!("Device #{device_index} did not come back after the restart: {err}");
                still_failed.insert(device_index);
            }
        }
        Ok(still_failed)
    }

    /// Which of our devices a fresh liqctld still accounts for.
    ///
    /// Matched by liqctld id against the descriptor each device reported at discovery, which is
    /// why that descriptor is recorded pre-flip: a fresh service reports every flipped 690LC as
    /// its `Modern690Lc` self again, and comparing against our current state would match nothing.
    ///
    /// A different found count re-binds nothing at all. liquidctl enumeration order has not been
    /// observed to move except when devices change USB ports or one is added or removed, and a
    /// changed count is the visible half of exactly those cases. Binding by position into a list
    /// that demonstrably changed shape would hand a saved fan curve to the wrong cooler. The count
    /// is what liqctld found, not what it connected: a device it left out keeps its id unused, so
    /// the others still bind.
    fn match_devices_after_restart(&self, fresh: &DevicesResponse) -> HashSet<TypeIndex> {
        match_fresh_devices(&self.initial_descriptors, self.initial_found_count, fresh)
    }

    fn log_device_names(&self, type_indexes: &HashSet<TypeIndex>) -> String {
        self.devices
            .iter()
            .filter(|(_, device_lock)| type_indexes.contains(&device_lock.borrow().type_index))
            .map(|(uid, device_lock)| {
                self.overrides
                    .log_device_name(uid, &device_lock.borrow().name)
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn no_init(&self) -> bool {
        match self.config.get_settings() {
            Ok(settings) => settings.no_init,
            Err(err) => {
                error!("Error reading settings: {err}");
                false
            }
        }
    }
}

/// See `LiquidctlRepo::match_devices_after_restart`.
fn match_fresh_devices(
    initial_descriptors: &HashMap<TypeIndex, InitialDescriptor>,
    initial_found_count: usize,
    fresh: &DevicesResponse,
) -> HashSet<TypeIndex> {
    {
        let mut matched_devices = HashSet::with_capacity(fresh.devices.len());
        if fresh.found_count != initial_found_count {
            warn!(
                "coolercontrol-liqctld came back having found {} liquidctl device(s) instead of \
                {initial_found_count}. Not re-binding any of them, as their order can no longer \
                be trusted.",
                fresh.found_count
            );
            return matched_devices;
        }
        for fresh_device in &fresh.devices {
            let Some(initial) = initial_descriptors.get(&fresh_device.id) else {
                continue;
            };
            if initial.device_type != fresh_device.device_type {
                continue;
            }
            if initial.description != fresh_device.description {
                continue;
            }
            matched_devices.insert(fresh_device.id);
        }
        matched_devices
    }
}

impl LiquidctlRepo {
    /// The settings re-apply that follows on the wake path restores duties and lighting on top.
    async fn reestablish_device(&self, device_lock: &DeviceLock) -> Result<()> {
        self.reapply_driver_choices(device_lock).await?;
        let device_index = device_lock.borrow().type_index;
        self.unbound_devices.borrow_mut().remove(&device_index);
        self.initialize_device(device_index, None).await?;
        Ok(())
    }

    /// A new service connects each device but knows nothing of either, as both are only ever
    /// applied during discovery.
    async fn reapply_driver_choices(&self, device_lock: &DeviceLock) -> Result<()> {
        let (device_index, device_uid) = {
            let device = device_lock.borrow();
            (device.type_index, device.uid.clone())
        };
        let is_legacy690 = self
            .config
            .legacy690_ids()?
            .get(&device_uid)
            .copied()
            .unwrap_or(false);
        let io = self.device_io(device_index)?;
        if is_legacy690 {
            // Our own name and driver type already carry the flip; only liqctld has forgotten it.
            io.put_legacy690().await?;
        }
        let direct_access = self
            .config
            .get_cc_settings_for_device(&device_uid)?
            .is_some_and(|settings| settings.extensions.direct_access);
        if direct_access {
            io.put_direct_access().await?;
        }
        Ok(())
    }

    async fn call_reinitialize_per_device(&self, device_lock: &DeviceLock) -> Result<()> {
        let device_index = device_lock.borrow().type_index;
        // pump_modes will be set after re-initializing
        let _ = self.initialize_device(device_index, None).await?;
        Ok(())
    }

    async fn initialize_device(
        &self,
        device_index: TypeIndex,
        pump_mode: Option<String>,
    ) -> Result<StatusResponse> {
        let io = self.device_io(device_index)?;
        initialize_with_retries(
            device_index,
            &self.run_token,
            Duration::from_millis(LIQCTLD_INIT_PAUSE_MS),
            || io.initialize(pump_mode.clone()),
        )
        .await
    }

    async fn check_for_legacy_690(&self, device: &mut Device) -> Result<()> {
        let lc_info = device.lc_info.as_mut().expect("Should be present");
        if lc_info.driver_type == BaseDriver::Modern690Lc {
            if let Some(is_legacy690) = self.config.legacy690_ids()?.get(&device.uid) {
                if *is_legacy690 {
                    let device_response =
                        self.device_io(device.type_index)?.put_legacy690().await?;
                    device.name.clone_from(&device_response.description);
                    lc_info.driver_type = self
                        .map_driver_type(&device_response)
                        .expect("Should be Legacy690Lc");
                    device.info = self
                        .device_mapper
                        .extract_info(&lc_info.driver_type, &device_response);
                }
            } else {
                // No saved choice for this device, so the user is asked for one.
                lc_info.unknown_asetek = true;
            }
        }
        Ok(())
    }

    async fn set_fixed_speed(
        &self,
        device_data: &CachedDeviceData<'_>,
        channel_name: &str,
        fixed_speed: u8,
    ) -> Result<()> {
        let _permit = self
            .device_permit(device_data.type_index)
            .acquire()
            .await
            .expect("device permit never closed");
        let result = if device_data.driver_type == BaseDriver::HydroPlatinum
            && channel_name == "pump"
        {
            // limits from tested Hydro H150i Pro XT
            let pump_mode = if fixed_speed < 56 {
                "quiet".to_string()
            } else if fixed_speed > 75 {
                "extreme".to_string()
            } else {
                "balanced".to_string()
            };
            self.initialize_device(device_data.type_index, Some(pump_mode))
                .await
                .map(|_| ())
                .map_err(|err| {
                    anyhow!(
                        "Setting fixed speed through initialization for LIQUIDCTL Device #{}: {} - {err}",
                        device_data.type_index, device_data.uid
                    )
                })
        } else if device_data.driver_type == BaseDriver::HydroPro && channel_name == "pump" {
            // Splits 0 to 100 in thirds, untested on hardware.
            let pump_mode = if fixed_speed < 34 {
                "quiet".to_string()
            } else if fixed_speed > 66 {
                "performance".to_string()
            } else {
                "balanced".to_string()
            };
            self.initialize_device(device_data.type_index, Some(pump_mode))
                .await
                .map(|_| ())
                .map_err(|err| {
                    anyhow!(
                        "Setting fixed speed through initialization for LIQUIDCTL Device #{}: {} - {err}",
                        device_data.type_index, device_data.uid
                    )
                })
        } else {
            let io = self.device_io(device_data.type_index)?;
            io.put_fixed_speed(channel_name, fixed_speed)
                .await
                .map_err(|err| {
                    anyhow!(
                        "Setting fixed speed for LIQUIDCTL Device #{}: {} - {err}",
                        device_data.type_index,
                        device_data.uid
                    )
                })
        };
        // Hold the permit through the configured command delay so the next request to this device
        // observes the gap (liqctld serializes per device, but the gap itself is ours to enforce).
        apply_device_command_delay(self.device_delay(device_data.uid)).await;
        result
    }

    async fn set_speed_profile(
        &self,
        device_data: &CachedDeviceData<'_>,
        channel_name: &str,
        temp_source: &TempSource,
        profile: &[(f64, u8)],
    ) -> Result<()> {
        let _permit = self
            .device_permit(device_data.type_index)
            .acquire()
            .await
            .expect("device permit never closed");
        let max_points = self
            .devices
            .get(device_data.uid)
            .map(|dev| dev.borrow().info.profile_max_length)
            .with_context(|| {
                format!(
                    "Failed to get device info for {} to set internal speed profile",
                    device_data.uid
                )
            })?;
        let capped_profile = Self::cap_speed_profile(profile, max_points as usize);
        let regex_temp_sensor_number = Regex::new(PATTERN_TEMP_SOURCE_NUMBER)?;
        let temperature_sensor = if regex_temp_sensor_number.is_match(&temp_source.temp_name) {
            let temp_sensor_number: u8 = regex_temp_sensor_number
                .captures(&temp_source.temp_name)
                .context("Temp Sensor Number should exist")?
                .name("number")
                .context("Number Group should exist")?
                .as_str()
                .parse()?;
            Some(temp_sensor_number)
        } else {
            None
        };
        let result = self
            .device_io(device_data.type_index)?
            .put_speed_profile(channel_name, &capped_profile, temperature_sensor)
            .await
            .map_err(|err| {
                anyhow!(
                    "Setting speed profile for LIQUIDCTL Device #{}: {} - {err}",
                    device_data.type_index,
                    device_data.uid
                )
            });
        apply_device_command_delay(self.device_delay(device_data.uid)).await;
        result
    }

    /// A profile longer than the device allows is truncated but keeps its last point, the
    /// curve's safety reference.
    fn cap_speed_profile(speed_profile: &[(Temp, Duty)], max_points: usize) -> Vec<(Temp, Duty)> {
        let mut capped_profile = speed_profile.to_vec();
        if capped_profile.len() > max_points {
            warn!(
                "Liquidctl Device - Max {max_points} fan curve points are allowed. \
                Truncating speed profile with {} points. Please adjust the \
                Graph Profile to match the number of points allowed by the device fan curve.",
                capped_profile.len()
            );
            capped_profile.truncate(max_points - 1);
            capped_profile.push(speed_profile.last().copied().unwrap_or((100., 100_u8)));
        }
        capped_profile
    }

    async fn set_color(
        &self,
        device_data: &CachedDeviceData<'_>,
        channel_name: &str,
        lighting_settings: &LightingSettings,
    ) -> Result<()> {
        let _permit = self
            .device_permit(device_data.type_index)
            .acquire()
            .await
            .expect("device permit never closed");
        let mode = &lighting_settings.mode;
        let colors = lighting_settings.colors.clone();
        let mut time_per_color: Option<u8> = None;
        let mut speed: Option<String> = None;
        if let Some(speed_setting) = &lighting_settings.speed {
            if device_data.driver_type == BaseDriver::Legacy690Lc
                || device_data.driver_type == BaseDriver::Hydro690Lc
            {
                time_per_color = Some(speed_setting.parse::<u8>()?); // time is always an integer
            } else if device_data.driver_type == BaseDriver::Modern690Lc {
                // EVGA uses both for different modes
                time_per_color = Some(speed_setting.parse::<u8>()?);
                speed = Some(speed_setting.clone()); // liquidctl will handle convert to int here
            } else {
                speed = Some(speed_setting.clone());
            }
        }
        let direction = if lighting_settings.backward.unwrap_or(false) {
            Some("backward".to_string())
        } else {
            None
        };
        let lc_channel_name = self
            .device_mapper
            .liquidctl_color_channel_name(&device_data.driver_type, channel_name);
        let color_request = ColorRequest {
            channel: lc_channel_name.to_owned(),
            mode: mode.clone(),
            colors,
            time_per_color,
            speed,
            direction,
        };
        let result = self
            .device_io(device_data.type_index)?
            .put_color(color_request)
            .await
            .map_err(|err| {
                anyhow!(
                    "Setting Lighting for LIQUIDCTL Device #{}: {} - {err}",
                    device_data.type_index,
                    device_data.uid
                )
            });
        apply_device_command_delay(self.device_delay(device_data.uid)).await;
        result
    }

    async fn set_screen(
        &self,
        device_data: &CachedDeviceData<'_>,
        channel_name: &str,
        lcd_settings: &LcdSettings,
    ) -> Result<()> {
        let _permit = self
            .device_permit(device_data.type_index)
            .acquire()
            .await
            .expect("device permit never closed");
        // No re-initialize before applying: it cost ~800 ms of a ~950 ms apply, spent waiting on
        // the device's next lighting-info report. The image artifacts it cleared come from
        // liquidctl's bucket allocator rewriting the displayed bucket, which liqctld avoids at the
        // source and re-initializes itself on the fallback that cannot. Screens with an unrelated
        // protocol (Lian Li GA II LCD, MSI Coreliquid) have no allocator and no artifacts; if one
        // ever needs a re-initialize, add it for that driver, not for everything.
        let start_lcd_settings_apply = Instant::now();
        if let Some(brightness) = lcd_settings.brightness {
            if let Err(err) = self
                .send_screen_request(
                    &device_data.type_index,
                    device_data.uid,
                    channel_name,
                    "brightness",
                    Some(brightness.to_string()), // liquidctl handles conversion to int
                )
                .await
            {
                warn!("Error setting lcd/screen brightness {brightness} | {err}.");
            }
        }
        if let Some(orientation) = lcd_settings.orientation {
            if let Err(err) = self
                .send_screen_request(
                    &device_data.type_index,
                    device_data.uid,
                    channel_name,
                    "orientation",
                    Some(orientation.to_string()), // liquidctl handles conversion to int
                )
                .await
            {
                warn!("Error setting lcd/screen orientation {orientation} | {err}.");
            }
        }
        if lcd_settings.mode_name() == LcdModeName::Image {
            if let Some(image_file) = lcd_settings.image_file_processed() {
                // The processed file's extension is set from its content type, so it is reliable.
                let mode = if image_file.contains(".gif") {
                    "gif".to_string()
                } else {
                    "static".to_string()
                };
                self.send_screen_request(
                    &device_data.type_index,
                    device_data.uid,
                    channel_name,
                    &mode,
                    Some(image_file.clone()),
                )
                .await
                .map_err(|err| anyhow!("Setting lcd/screen 'image/gif' - {err}"))?;
            }
        } else if lcd_settings.mode_name() == LcdModeName::Liquid {
            self.send_screen_request(
                &device_data.type_index,
                device_data.uid,
                channel_name,
                &lcd_settings.mode.to_string(),
                None,
            )
            .await
            .map_err(|err| anyhow!("Setting lcd/screen 'liquid' mode - {err}"))?;
        }
        trace!(
            "Time taken to apply all LIQUIDCTL IMAGE LCD settings: {:?}",
            start_lcd_settings_apply.elapsed()
        );
        // Held under the device permit so the next request to this device observes the command
        // gap. Skipped only if a sub-command above returned early, in which case the device is
        // failing and the next apply re-delays.
        apply_device_command_delay(self.device_delay(device_data.uid)).await;
        Ok(())
    }

    async fn send_screen_request(
        &self,
        type_index: &u8,
        uid: &String,
        channel_name: &str,
        mode: &str,
        value: Option<String>,
    ) -> Result<()> {
        self.device_io(*type_index)?
            .put_screen(channel_name, mode, value)
            .await
            .map_err(|err| {
                anyhow!("Setting screen for LIQUIDCTL Device #{type_index}: {uid} - {err}")
            })
    }

    fn cache_device_data<'u>(&self, device_uid: &'u UID) -> Result<CachedDeviceData<'u>> {
        let device = self
            .devices
            .get(device_uid)
            .with_context(|| format!("Device UID not found! {device_uid}"))?
            .borrow();
        debug_assert_eq!(&device.uid, device_uid);
        Ok(CachedDeviceData {
            type_index: device.type_index,
            uid: device_uid,
            driver_type: device
                .lc_info
                .as_ref()
                .expect("lc_info for LC Device should always be present")
                .driver_type
                .clone(),
        })
    }

    /// Returns true when any device's read went unanswered, the one failure that can mean
    /// liqctld itself is stuck rather than a device.
    async fn read_statuses(&self) -> bool {
        let status_unanswered = Cell::new(false);
        let overrides = &self.overrides;
        join_all(self.devices.iter().map(|(uid, device_lock)| {
            let device_id = device_lock.borrow().type_index;
            // Formatting the name allocates, so it waits for a line that logs it.
            let device_name = || overrides.log_device_name(uid, &device_lock.borrow().name);
            let delay = self.device_delay(uid);
            let status_unanswered = &status_unanswered;
            async move {
                let Some(_claim) =
                    StatusReadClaim::take(&self.device_gate(device_id).status_read_in_flight)
                else {
                    self.record_missed_status(device_id, None, device_name);
                    return;
                };
                let (status, elapsed) = self.call_status(&device_id, delay).await;
                // A failed poll counts too: a timeout is the cost this device had this tick.
                device_lock.borrow().poll_time.record_some(elapsed);
                match status {
                    Ok(status) => self.store_status(device_id, status, device_name),
                    Err(err) => {
                        if is_unanswered(&err) {
                            status_unanswered.set(true);
                        }
                        debug!("Error getting status from device #{device_id}: {err}");
                        self.record_missed_status(device_id, Some(&err), device_name);
                    }
                }
            }
        }))
        .await;
        status_unanswered.get()
    }

    async fn read_statuses_then_check_liqctld(
        &self,
        liqctld_pid: impl FnOnce() -> Option<i32>,
        kill: impl FnOnce(i32) -> bool,
    ) {
        let start_update = Instant::now();
        let status_unanswered = self.read_statuses().await;
        trace!(
            "STATUS PRELOAD Time taken for all LIQUIDCTL devices: {:?}",
            start_update.elapsed()
        );
        if status_unanswered {
            self.restart_liqctld_if_stuck(liqctld_pid(), kill).await;
        }
    }

    /// Logged only when failsafe takes over: a device that is not answering would otherwise log on
    /// every tick. The latching failure's error goes with it, so a driver error that fails every
    /// read is told apart from a device that stopped answering.
    fn record_missed_status(
        &self,
        device_id: TypeIndex,
        cause: Option<&anyhow::Error>,
        device_name: impl FnOnce() -> String,
    ) {
        let mut fsd_map = self.failsafe_statuses.borrow_mut();
        let Some(fsd) = fsd_map.get_mut(&device_id) else {
            return;
        };
        if fsd.record_failure_latches().not() {
            return;
        }
        match cause {
            Some(err) => error!(
                "Significant issue retrieving status for liquidctl device: {}. Setting failsafe \
                 values. Last error: {err}",
                device_name()
            ),
            None => error!(
                "Significant issue retrieving status for liquidctl device: {}. Setting failsafe \
                 values.",
                device_name()
            ),
        }
    }

    /// An unanswered status read is either one wedged device or the whole service. liqctld serves
    /// every request on a thread of its own, so only a stuck service leaves a handshake unanswered
    /// too. A stuck service never exits by itself, so it is killed: the supervisor restarts it as
    /// it would a crashed one, and the restart catch-up rebinds the devices.
    ///
    /// `liqctld_pid` is read before the handshake, so only the child that failed it is killed.
    async fn restart_liqctld_if_stuck(
        &self,
        liqctld_pid: Option<i32>,
        kill: impl FnOnce(i32) -> bool,
    ) {
        let Some(pid) = liqctld_pid else {
            return;
        };
        debug_assert!(pid > 0);
        if self.hang_check_active.get() {
            return;
        }
        self.hang_check_active.set(true);
        let handshake = self.liqctld_probe.handshake().await;
        debug_assert!(self.hang_check_active.get());
        // liqctld keeps a thread per open connection, and checks are rare.
        self.liqctld_probe.disconnect();
        self.hang_check_active.set(false);
        let Err(err) = handshake else {
            debug!(
                "coolercontrol-liqctld answered a handshake, so only a device is not answering."
            );
            return;
        };
        if is_unanswered(&err).not() {
            debug!("coolercontrol-liqctld hang check found no hang: {err}");
            return;
        }
        // Checked after the handshake, with no await before the kill, as the service may have been
        // stopped on purpose meanwhile. The repository is then already stopping or replacing it,
        // and the supervisor restarts nothing.
        if self.liqctld_stopping_or_restarting() {
            return;
        }
        if kill(pid) {
            warn!(
                "coolercontrol-liqctld stopped answering, not even a handshake within \
                 {LIQCTLD_HANG_CHECK_TIMEOUT:?}. Killed it so that it is restarted."
            );
        }
    }

    /// Stopped on purpose for shutdown, a recovery restart or an on-demand scan, or a restart is
    /// being caught up with.
    fn liqctld_stopping_or_restarting(&self) -> bool {
        if self.run_token.is_cancelled() {
            return true;
        }
        if self.liqctld_stop_token.borrow().is_cancelled() {
            return true;
        }
        if self.restart_in_progress.get() {
            return true;
        }
        self.catch_up_active.get()
    }

    /// Bounded and best-effort, so a wedged Python service cannot stall the daemon past systemd's
    /// `TimeoutStopSec`. The process group gets `SIGKILL` as a fallback so the child is never left
    /// for systemd to reap.
    async fn shutdown_service_and_client(&self) {
        // sometimes we want to shut the service down before the daemon, hence the stop token:
        self.liqctld_stop_token.borrow().cancel();
        // Best-effort graceful quit. Ignore both a timeout and a device error here: the child still
        // exits on its own signal handler, and the bounded await below plus the force-kill fallback
        // guarantee it is gone regardless.
        if timeout(LIQCTLD_QUIT_TIMEOUT, self.liqctld_control.post_quit())
            .await
            .is_err()
        {
            debug!("liqctld did not acknowledge /quit within {LIQCTLD_QUIT_TIMEOUT:?}");
        }
        let done_rx = self.liqctld_service_done.borrow_mut().take();
        if let Some(mut done_rx) = done_rx {
            match timeout(LIQCTLD_GRACEFUL_EXIT_TIMEOUT, &mut done_rx).await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(err))) => warn!("liqctld service did not shutdown properly: {err}"),
                Ok(Err(_)) => debug!("liqctld supervisor already gone before shutdown await"),
                Err(_) => {
                    warn!(
                        "liqctld did not exit within {LIQCTLD_GRACEFUL_EXIT_TIMEOUT:?}; \
                        force-killing its process group"
                    );
                    liqctld_service::force_kill_liqctld();
                    let _ = timeout(LIQCTLD_REAP_TIMEOUT, &mut done_rx).await;
                }
            }
        }
        self.liqctld_control.disconnect();
        for io in self.liqctld_devices.values() {
            io.disconnect();
        }
    }

    #[allow(dead_code)]
    /// Due to issue quickly mentioned
    /// [here:](https://github.com/liquidctl/liquidctl/issues/631#issuecomment-1826568352)
    /// setting the LCD to the default 'liquid' mode is ill-advised for newer 2023+ Krakens
    async fn reset_lcd_to_default(&self) {
        for device_lock in self.devices.values() {
            if device_lock
                .borrow()
                .lc_info
                .as_ref()
                .expect("Liquidctl devices should always have lc_info")
                .driver_type
                != BaseDriver::KrakenZ3
            {
                continue;
            }
            let device_uid = device_lock.borrow().uid.clone();
            if let Ok(device_settings) = self.config.get_device_settings(&device_uid) {
                if device_settings
                    .iter()
                    .any(|setting| matches!(setting.kind, SettingKind::Lcd { .. }))
                    .not()
                {
                    continue;
                }
                let lcd_settings = LcdSettings {
                    brightness: None,
                    orientation: None,
                    mode: LcdModeKind::Liquid,
                };
                if let Ok(cached_device_data) = self.cache_device_data(&device_uid) {
                    if let Err(err) = self
                        .set_screen(&cached_device_data, "lcd", &lcd_settings)
                        .await
                    {
                        error!("Error setting LCD screen to default upon shutdown: {err}");
                    }
                }
            }
        }
    }

    /// Also builds the failsafe data. Startup only.
    pub fn initialize_all_device_status_histories_with_current_status(&self) -> Result<()> {
        let poll_rate = self.config.get_settings()?.poll_rate;
        for device_lock in self.devices.values() {
            let device = device_lock.borrow();
            let channels: Vec<ChannelStatus> = device
                .latest_channels()
                .map(|(name, sample)| sample.to_status(name))
                .collect();
            let temps: Vec<TempStatus> = device
                .latest_temps()
                .map(|(name, temp)| TempStatus {
                    name: name.to_string(),
                    temp,
                })
                .collect();
            let (channel_failsafes, temp_failsafes) =
                failsafe::create_failsafe_data(&channels, &temps);
            if let Some(fsd) = FailsafeStatusData::new(channel_failsafes, temp_failsafes) {
                self.failsafe_statuses
                    .borrow_mut()
                    .insert(device.type_index, fsd);
            }
            drop(device);
            device_lock
                .borrow_mut()
                .initialize_status_history_from_latest(poll_rate);
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl Repository for LiquidctlRepo {
    fn device_type(&self) -> DeviceType {
        DeviceType::Liquidctl
    }

    fn failsafing(&self) -> Vec<FailsafeRef> {
        let mut out = Vec::new();
        let fsd_map = self.failsafe_statuses.borrow();
        for (device_uid, device_lock) in &self.devices {
            let type_index = device_lock.borrow().type_index;
            let Some(fsd) = fsd_map.get(&type_index) else {
                continue;
            };
            out.extend(fsd.device_failsafe_refs(device_uid));
        }
        out
    }

    async fn initialize_devices(&mut self) -> Result<()> {
        debug!("Starting Device Initialization");
        let start_initialization = Instant::now();
        // Loaded first: the initialize calls and the first reads honor each device's delay.
        self.load_device_delays();
        let failed_init_devices = self.call_initialize_concurrently().await;
        remove_failed_devices(
            &mut self.devices,
            &mut self.liqctld_devices,
            failed_init_devices,
        );
        let poll_rate = self.config.get_settings()?.poll_rate;
        let unreadable_devices = self
            .read_first_statuses(Duration::from_secs_f64(poll_rate))
            .await;
        let devices_read = self.devices.len();
        self.unreadable_locations = drop_unreadable_devices(
            &mut self.devices,
            &mut self.liqctld_devices,
            &unreadable_devices,
        );
        // Exactly the unreadable devices were dropped, each with its worker.
        assert_eq!(self.devices.len() + unreadable_devices.len(), devices_read);
        assert_eq!(self.liqctld_devices.len(), self.devices.len());
        let mut init_devices = HashMap::new();
        for (uid, device) in &self.devices {
            init_devices.insert(uid.clone(), device.borrow().clone());
        }
        if log::max_level() == log::LevelFilter::Debug {
            info!("Initialized Liquidctl Devices: {init_devices:?}");
        } else {
            info!(
                "Initialized Liquidctl Devices: {}",
                device_summary::summarize_devices(init_devices.values())
            );
        }
        trace!(
            "Time taken to initialize all LIQUIDCTL devices: {:?}",
            start_initialization.elapsed()
        );
        self.publish_channel_drivability();
        debug!("LIQUIDCTL Repository initialized");
        Ok(())
    }

    async fn devices(&self) -> DeviceList {
        self.devices.values().cloned().collect()
    }

    async fn preload_statuses(self: Rc<Self>) {
        self.poll_service_restart().await;
        self.poll_recovery().await;
        if self.restart_in_progress.get() {
            trace!("Skipping liquidctl status preload while the service is restarting.");
            return;
        }
        self.read_statuses_then_check_liqctld(
            liqctld_service::liqctld_pid,
            liqctld_service::kill_liqctld_if_current,
        )
        .await;
    }

    fn update_statuses(&self, timestamp: DateTime<Local>) -> Result<()> {
        let fsd_map = self.failsafe_statuses.borrow();
        for device_lock in self.devices.values() {
            let mut device = device_lock.borrow_mut();
            let failsafe = fsd_map
                .get(&device.type_index)
                .filter(|fsd| fsd.threshold_exceeded());
            if let Some(fsd) = failsafe {
                trace!("Device: {} using failsafe status", device.name);
                fsd.write_failsafe_status(&mut device.write_status(timestamp));
                continue;
            }
            self.write_normal_status(&mut device, timestamp);
        }
        Ok(())
    }

    async fn shutdown(&self) -> Result<()> {
        // Tear down whenever the supervisor was started, whatever state the connections are in:
        // skipping `/quit` would leave liqctld running for systemd to SIGKILL.
        if self.liqctld_service_running.load(Ordering::Acquire) {
            // The LCD is not reset to its default 'liquid' mode: ill-advised for 2023+ Krakens, see
            // https://github.com/liquidctl/liquidctl/issues/631#issuecomment-1826568352
            self.shutdown_service_and_client().await;
        }
        info!("LIQUIDCTL Repository Shutdown");
        Ok(())
    }

    async fn apply_setting_reset(&self, device_uid: &UID, channel_name: &str) -> Result<()> {
        let cached_device_data = self.cache_device_data(device_uid)?;
        let _permit = self
            .device_permit(cached_device_data.type_index)
            .acquire()
            .await
            .expect("device permit never closed");
        // The only drivers so far with a hardware control mode to hand back to.
        let result = if cached_device_data.driver_type == BaseDriver::CorsairHidPsu {
            self.initialize_device(cached_device_data.type_index, None)
                .await
                .map(|_| ())
                .map_err(|err| {
                    anyhow!(
                        "Resetting to hardware control through initialization for LIQUIDCTL Device #{}: {device_uid} - {err}",
                        cached_device_data.type_index
                    )
                })
        } else if cached_device_data.driver_type == BaseDriver::LianLiUni {
            self.device_io(cached_device_data.type_index)?
                .put_control_mode(channel_name, "auto")
                .await
                .map_err(|err| {
                    anyhow!(
                        "Resetting to auto control for LIQUIDCTL Device #{}: {device_uid} | {channel_name} - {err}",
                        cached_device_data.type_index
                    )
                })
        } else {
            Ok(())
        };
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    /// liquidctl drivers handle this themselves, so we don't need to do anything.
    async fn apply_setting_manual_control(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
    ) -> Result<()> {
        Ok(())
    }

    async fn apply_setting_speed_fixed(
        &self,
        device_uid: &UID,
        channel_name: &str,
        speed_fixed: u8,
    ) -> Result<()> {
        let cached_device_data = self.cache_device_data(device_uid)?;
        debug!(
            "Applying LiquidCtl device: {device_uid} channel: {channel_name}; \
             Device Duty: {speed_fixed}%"
        );
        self.set_fixed_speed(&cached_device_data, channel_name, speed_fixed)
            .await
            .map_err(|err| {
                anyhow!(
                    "Error on {}:{channel_name} for device duty {speed_fixed}% - {err}",
                    cached_device_data.driver_type
                )
            })
    }

    async fn apply_setting_speed_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        temp_source: &TempSource,
        speed_profile: &[(f64, u8)],
    ) -> Result<()> {
        debug!(
            "Applying LiquidCtl device: {device_uid} channel: {channel_name}; \
             Speed Profile (device duty): {speed_profile:?}"
        );
        let cached_device_data = self.cache_device_data(device_uid)?;
        self.set_speed_profile(
            &cached_device_data,
            channel_name,
            temp_source,
            speed_profile,
        )
        .await
    }

    async fn apply_setting_lighting(
        &self,
        device_uid: &UID,
        channel_name: &str,
        lighting: &LightingSettings,
    ) -> Result<()> {
        debug!(
            "Applying LiquidCtl device: {device_uid} channel: {channel_name}; Lighting: {lighting:?}"
        );
        let cached_device_data = self.cache_device_data(device_uid)?;
        self.set_color(&cached_device_data, channel_name, lighting)
            .await
    }

    async fn apply_setting_lcd(
        &self,
        device_uid: &UID,
        channel_name: &str,
        lcd: &LcdSettings,
    ) -> Result<()> {
        debug!("Applying LiquidCtl device: {device_uid} channel: {channel_name}; LCD: {lcd:?}");
        let cached_device_data = self.cache_device_data(device_uid)?;
        self.set_screen(&cached_device_data, channel_name, lcd)
            .await
    }

    async fn apply_setting_pwm_mode(&self, _: &UID, _: &str, _: u8) -> Result<()> {
        Err(anyhow!(
            "Applying PWM Modes are not supported for LiquidCtl devices"
        ))
    }

    async fn reinitialize_devices(&self) {
        if self.no_init() {
            return;
        }
        // A device that went unreachable before the suspend must still get its reinit and
        // reconnect, or a probe gate left over from before would refuse them unsent.
        rearm_device_probes(&self.liqctld_devices);
        let failed_devices = self.call_reinitialize_concurrently().await;
        if failed_devices.is_empty() {
            return;
        }
        self.recovery.borrow_mut().begin_episode(failed_devices);
        // No wait before the first attempt: the wake path already paused for the configured
        // startup delay.
        self.poll_recovery().await;
    }
}

/// Returns false when the daemon is shutting down.
async fn pause_unless_cancelled(run_token: &CancellationToken, pause: Duration) -> bool {
    tokio::select! {
        // Biased, so a token already cancelled wins over a zero pause.
        biased;
        () = run_token.cancelled() => false,
        () = sleep(pause) => true,
    }
}

async fn initialize_with_retries<T, F, Fut>(
    device_index: TypeIndex,
    run_token: &CancellationToken,
    pause: Duration,
    mut attempt: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut response = attempt().await;
    if response.is_ok() {
        return response;
    }
    for _ in 1..LIQCTLD_INIT_ATTEMPTS_MAX {
        // Do not retry while shutting down: the device is already failing, and each retry
        // only adds a 1s delay plus log spam to the shutdown path (e.g. the LCD shutdown
        // image). One failed attempt is enough.
        if pause_unless_cancelled(run_token, pause).await.not() {
            return response;
        }
        info!("Retrying liquidctl device #{device_index} initialization request.");
        response = attempt().await;
        if response.is_ok() {
            return response;
        }
    }
    warn!(
        "Failed to successfully initialize liquidctl device after {LIQCTLD_INIT_ATTEMPTS_MAX} \
         tries."
    );
    response
}

async fn read_with_retries<T, F, Fut>(
    device_name: impl Fn() -> String,
    run_token: &CancellationToken,
    retry_interval: Duration,
    mut read: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut last_err = None;
    for attempt in 1..=FIRST_STATUS_ATTEMPTS {
        // Shutting down: further reads only delay the exit.
        if attempt > 1
            && pause_unless_cancelled(run_token, retry_interval)
                .await
                .not()
        {
            break;
        }
        match read().await {
            Ok(value) => return Ok(value),
            Err(err) => {
                debug!(
                    "First status read attempt {attempt} failed for liquidctl device {}: {err}",
                    device_name()
                );
                last_err = Some(err);
            }
        }
    }
    // FIRST_STATUS_ATTEMPTS >= 1, so the first pass ran and every pass set an error.
    Err(last_err.expect("at least one attempt was made"))
}

fn driver_locations_of<'u>(
    devices: &HashMap<UID, DeviceLock>,
    device_uids: impl Iterator<Item = &'u DeviceUID>,
) -> Vec<String> {
    let mut driver_locations = Vec::new();
    for device_uid in device_uids {
        let Some(device_lock) = devices.get(device_uid) else {
            continue;
        };
        let device = device_lock.borrow();
        driver_locations.extend(device.info.driver_info.locations.iter().cloned());
    }
    driver_locations
}

fn claimed_driver_locations(
    unreadable_locations: &[String],
    devices: &HashMap<UID, DeviceLock>,
) -> Vec<String> {
    let mut driver_locations = unreadable_locations.to_vec();
    driver_locations.extend(driver_locations_of(devices, devices.keys()));
    driver_locations
}

/// Returns the dropped devices' driver locations so they stay claimed from hwmon.
fn drop_unreadable_devices(
    devices: &mut HashMap<UID, DeviceLock>,
    liqctld_devices: &mut HashMap<TypeIndex, LiqctldIo>,
    unreadable_devices: &[DeviceUID],
) -> Vec<String> {
    let locations = driver_locations_of(devices, unreadable_devices.iter());
    remove_failed_devices(devices, liqctld_devices, unreadable_devices.to_vec());
    for device_uid in unreadable_devices {
        assert!(devices.contains_key(device_uid).not());
    }
    locations
}

/// Dropping a device's handle closes the queue, and its worker thread exits.
fn remove_failed_devices(
    devices: &mut HashMap<UID, DeviceLock>,
    liqctld_devices: &mut HashMap<TypeIndex, LiqctldIo>,
    failed_devices: Vec<DeviceUID>,
) {
    for device_uid in failed_devices {
        if let Some(device_lock) = devices.remove(&device_uid) {
            liqctld_devices.remove(&device_lock.borrow().type_index);
        }
    }
}

fn rearm_device_probes(liqctld_devices: &HashMap<TypeIndex, LiqctldIo>) {
    for io in liqctld_devices.values() {
        io.reset_health();
    }
}

/// Borrows the device's UID from the caller, so an apply copies no name.
#[derive(Debug)]
struct CachedDeviceData<'u> {
    type_index: u8,
    uid: &'u UID,
    driver_type: BaseDriver,
}

#[derive(Debug)]
struct DeviceIdMetadata {
    serial_number: String,
    name: String,
    device_index: TypeIndex,
}

/// Resolves to the device realpath, the same way the hwmon repo derives device identity. The raw
/// class paths (`/dev/hidrawN`, `/sys/class/hidraw/hidrawN/device/hwmon/hwmonM`) embed
/// enumeration numbers that renumber across boots, so both are resolved through the `device`
/// symlink to the underlying USB topology path.
fn stable_device_path(device_response: &DeviceResponse) -> Option<String> {
    if let Some(hwmon_address) = &device_response.hwmon_address {
        if let Some(path) = devices::get_static_device_path_str(Path::new(hwmon_address)) {
            return Some(path);
        }
    }
    hidraw_device_path(device_response.hid_address.as_deref())
}

/// liquidctl's address is only a hidraw node for devices on the hidraw backend. The hidapi libusb
/// backend reports `bus:device:interface`, and `PyUSB` devices (the whole Asetek 690LC family) a
/// bare USB device number, neither of which names anything under `/sys/class/hidraw`. Those carry
/// no hidraw identity at all, so they are rejected here rather than looked up and warned about as a
/// missing path on every startup.
fn hidraw_device_path(hid_address: Option<&str>) -> Option<String> {
    hidraw_device_path_in(hid_address, Path::new("/sys/class/hidraw"))
}

/// The class root is a parameter so a test can assert which addresses are looked up there at all.
fn hidraw_device_path_in(hid_address: Option<&str>, class_root: &Path) -> Option<String> {
    debug_assert!(
        class_root.is_absolute(),
        "the hidraw class root must be an absolute path"
    );
    let hid_address = hid_address?;
    if hid_address.starts_with("/dev/hidraw").not() {
        return None;
    }
    // `/dev/hidrawN` has no `device` link; map it to its `/sys/class/hidraw/hidrawN` entry first.
    let node = Path::new(hid_address).file_name()?.to_str()?;
    devices::get_static_device_path_str(&class_root.join(node))
}

/// On duplicates, picks the identifier that best persists across device plug-in order, adding
/// and removal.
fn get_unique_identifiers(devices_response: &[DeviceResponse]) -> HashMap<TypeIndex, String> {
    let mut unique_device_identifiers = HashMap::new();
    let mut unique_identifier_metadata = HashMap::new();
    for device_response in devices_response {
        let serial_number = device_response
            .serial_number
            .clone()
            .unwrap_or(String::new());
        unique_identifier_metadata.insert(
            device_response.id,
            DeviceIdMetadata {
                serial_number,
                name: device_response.description.clone(),
                device_index: device_response.id,
            },
        );
    }

    let non_unique_serials = find_duplicate_serial_numbers(&unique_identifier_metadata);

    let non_unique_names = find_duplicate_names(&non_unique_serials);

    if let Some(message) = enumeration_dependent_identity_notice(&non_unique_names) {
        info!("{message}");
    }

    for id_metadata in unique_identifier_metadata.values() {
        let device_index = id_metadata.device_index;
        let unique_identifier = if non_unique_names.contains_key(&device_index) {
            format!("{}{}", id_metadata.name, id_metadata.device_index)
        } else if non_unique_serials.contains_key(&device_index) {
            format!("{}{}", id_metadata.serial_number, id_metadata.name)
        } else {
            id_metadata.serial_number.clone()
        };
        unique_device_identifiers.insert(device_index, unique_identifier);
    }

    unique_device_identifiers
}

/// The enumeration-order fallback is the only branch where a liquidctl UID depends on that order
/// rather than on the hardware, so those devices swap their saved settings with each other if it
/// ever changes. In practice it only changes when the devices move between USB ports or a
/// liquidctl device is added or removed, but a user hitting it has no way to know that, and
/// neither does anyone reading their journal afterwards.
fn enumeration_dependent_identity_notice(
    non_unique_names: &HashMap<TypeIndex, &DeviceIdMetadata>,
) -> Option<String> {
    if non_unique_names.is_empty() {
        return None;
    }
    let mut affected: Vec<String> = non_unique_names
        .values()
        .map(|id_metadata| format!("#{} {}", id_metadata.device_index, id_metadata.name))
        .collect();
    affected.sort();
    Some(format!(
        "These liquidctl devices share both a name and a serial number, so their identity falls \
        back to enumeration order: {}. Their saved settings follow that order, so moving them \
        between USB ports may swap the settings between them.",
        affected.join(", ")
    ))
}

fn find_duplicate_serial_numbers(
    unique_identifier_metadata: &HashMap<u8, DeviceIdMetadata>,
) -> HashMap<TypeIndex, &DeviceIdMetadata> {
    let mut serials = HashSet::new();
    let mut serial_map: HashMap<String, &DeviceIdMetadata> = HashMap::new();
    let mut non_unique_serials: HashMap<TypeIndex, &DeviceIdMetadata> = HashMap::new();
    for id_metadata in unique_identifier_metadata.values() {
        if serials.contains(&id_metadata.serial_number) {
            non_unique_serials.insert(id_metadata.device_index, id_metadata);
            if let Some(existing_serial_device_data) = serial_map.get(&id_metadata.serial_number) {
                non_unique_serials.insert(
                    existing_serial_device_data.device_index,
                    existing_serial_device_data.to_owned(),
                );
            }
        } else {
            serials.insert(id_metadata.serial_number.clone());
            serial_map.insert(id_metadata.serial_number.clone(), id_metadata.to_owned());
        }
    }
    non_unique_serials
}

fn find_duplicate_names<'a>(
    non_unique_serials: &HashMap<TypeIndex, &'a DeviceIdMetadata>,
) -> HashMap<TypeIndex, &'a DeviceIdMetadata> {
    let mut names = HashSet::new();
    let mut name_map: HashMap<String, &DeviceIdMetadata> = HashMap::new();
    let mut non_unique_names: HashMap<TypeIndex, &DeviceIdMetadata> = HashMap::new();
    for id_metadata in non_unique_serials.values() {
        if names.contains(&id_metadata.name) {
            non_unique_names.insert(id_metadata.device_index, id_metadata.to_owned());
            if let Some(existing_device_data) = name_map.get(&id_metadata.name) {
                non_unique_names.insert(
                    existing_device_data.device_index,
                    existing_device_data.to_owned(),
                );
            }
        } else {
            names.insert(id_metadata.name.clone());
            name_map.insert(id_metadata.name.clone(), id_metadata.to_owned());
        }
    }
    non_unique_names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{ChannelInfo, DeviceInfo, DeviceType, LcdInfo, LcdMode, LcdModeType};
    use crate::repositories::hwmon::device_io::DeviceHealth;
    #[cfg(feature = "gated-tests")]
    use crate::repositories::liquidctl::liqctld_fake::{
        socket_in, test_endpoint, Action, Event, FakeLiqctld,
    };
    use crate::repositories::liquidctl::liqctld_schema::{DeviceProperties, LCStatus, SkippedUnit};
    use crate::setting::CCDeviceSettings;

    const DEV_PROPS: DeviceProperties = DeviceProperties {
        speed_channels: Vec::new(),
        color_channels: Vec::new(),
        supports_cooling: None,
        supports_cooling_profiles: None,
        supports_lighting: None,
        led_count: None,
        lcd_resolution: None,
    };

    fn unused_worker(device_index: TypeIndex) -> LiqctldIo {
        LiqctldIo::spawn(
            device_index,
            format!("Test Cooler {device_index}"),
            Endpoint::liqctld(1),
            Duration::from_secs(1),
        )
        .unwrap()
    }

    #[test]
    fn rearming_probes_clears_every_unreachable_gate() {
        let devices: HashMap<TypeIndex, LiqctldIo> =
            [(1, unused_worker(1)), (2, unused_worker(2))].into();
        for io in devices.values() {
            io.force_unreachable();
            assert!(matches!(io.health(), DeviceHealth::Unreachable { .. }));
        }

        rearm_device_probes(&devices);

        for io in devices.values() {
            assert_eq!(io.health(), DeviceHealth::Healthy);
        }
    }

    #[test]
    fn one_timeout_after_rearm_keeps_the_device_dispatchable() {
        let devices: HashMap<TypeIndex, LiqctldIo> = [(1, unused_worker(1))].into();
        let io = &devices[&1];
        io.force_unreachable();

        rearm_device_probes(&devices);
        io.record_timeout();

        assert_eq!(
            io.health(),
            DeviceHealth::Degraded {
                consecutive_timeouts: 1
            }
        );
    }

    fn run_init(succeeds_from: usize, run_token: &CancellationToken) -> (Result<u8>, usize) {
        let attempts = Cell::new(0_usize);
        let result = crate::rt::test_runtime(initialize_with_retries(
            1,
            run_token,
            Duration::ZERO,
            || {
                attempts.set(attempts.get() + 1);
                let number = attempts.get();
                async move {
                    if number >= succeeds_from {
                        Ok(7)
                    } else {
                        Err(anyhow!("attempt {number} failed"))
                    }
                }
            },
        ));
        (result, attempts.get())
    }

    #[test]
    fn init_success_makes_one_attempt() {
        let (result, attempts) = run_init(1, &CancellationToken::new());
        assert_eq!(result.unwrap(), 7);
        assert_eq!(attempts, 1);
    }

    #[test]
    fn init_success_on_the_last_attempt_is_returned() {
        let (result, attempts) = run_init(LIQCTLD_INIT_ATTEMPTS_MAX, &CancellationToken::new());
        assert_eq!(result.unwrap(), 7);
        assert_eq!(attempts, LIQCTLD_INIT_ATTEMPTS_MAX);
    }

    #[test]
    fn init_failure_stops_after_every_attempt() {
        let (result, attempts) = run_init(usize::MAX, &CancellationToken::new());
        assert!(result.is_err());
        assert_eq!(attempts, LIQCTLD_INIT_ATTEMPTS_MAX);
    }

    #[test]
    fn init_is_not_retried_while_shutting_down() {
        let run_token = CancellationToken::new();
        run_token.cancel();
        let (result, attempts) = run_init(2, &run_token);
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    async fn cancel_during_pause(run_token: &CancellationToken) {
        sleep(Duration::from_millis(10)).await;
        run_token.cancel();
    }

    /// A pause far longer than any test may wait, so only shutdown can end it.
    const PAUSE_ONLY_SHUTDOWN_ENDS: Duration = Duration::from_secs(3600);
    const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn init_retry_pause_ends_on_shutdown() {
        let run_token = CancellationToken::new();
        let attempts = Cell::new(0_usize);
        let attempt = || {
            attempts.set(attempts.get() + 1);
            async { Err::<u8, _>(anyhow!("no answer")) }
        };
        let init = initialize_with_retries(1, &run_token, PAUSE_ONLY_SHUTDOWN_ENDS, attempt);

        let (result, ()) = timeout(SHUTDOWN_GRACE, async {
            tokio::join!(init, cancel_during_pause(&run_token))
        })
        .await
        .expect("shutdown ends the retry pause");

        assert!(result.is_err());
        assert_eq!(attempts.get(), 1);
    }

    fn device_lock(type_index: TypeIndex) -> DeviceLock {
        Rc::new(RefCell::new(Device::new(
            format!("Test Cooler {type_index}"),
            DeviceType::Liquidctl,
            type_index,
            None,
            DeviceInfo::default(),
            None,
            1.0,
        )))
    }

    fn test_name() -> String {
        "Test Cooler".to_string()
    }

    /// A repository with no liqctld behind it, for tests that send it no request.
    fn repo_without_service(run_token: CancellationToken) -> LiquidctlRepo {
        LiquidctlRepo {
            config: Rc::new(Config::init_default_config().unwrap()),
            overrides: Rc::new(OverridesController::empty()),
            liqctld_control: LiqctldControl::spawn(Endpoint::liqctld(1)).unwrap(),
            liqctld_probe: LiqctldControl::spawn(Endpoint::liqctld(1)).unwrap(),
            hang_check_active: Cell::new(false),
            liqctld_devices: HashMap::new(),
            liqctld_service_running: Arc::default(),
            liqctld_service_done: RefCell::new(None),
            liqctld_stop_token: RefCell::new(CancellationToken::new()),
            run_token,
            device_mapper: DeviceMapper::new(),
            devices: HashMap::new(),
            hardware_support: None,
            preloaded_statuses: RefCell::default(),
            spare_statuses: RefCell::default(),
            status_maps: RefCell::default(),
            driver_statuses: RefCell::default(),
            failsafe_statuses: RefCell::default(),
            disabled_channels: RefCell::default(),
            device_delays: HashMap::new(),
            device_gates: HashMap::new(),
            initial_descriptors: HashMap::new(),
            initial_found_count: 0,
            unreadable_locations: Vec::new(),
            recovery: RefCell::default(),
            unbound_devices: RefCell::default(),
            restart_in_progress: Cell::new(false),
            catch_up_active: Cell::new(false),
            service_restarts: ServiceRestarts::default(),
        }
    }

    fn add_device(repo: &mut LiquidctlRepo, type_index: TypeIndex, io: LiqctldIo) -> DeviceLock {
        let device = device_lock(type_index);
        repo.liqctld_devices.insert(type_index, io);
        repo.register_device(Rc::clone(&device));
        device
    }

    /// Registers a device that is out of rotation, so every request to it is refused unsent
    /// and the socket is never touched.
    fn add_unreachable_device(repo: &mut LiquidctlRepo, type_index: TypeIndex) -> DeviceLock {
        let io = unused_worker(type_index);
        io.force_unreachable();
        add_device(repo, type_index, io)
    }

    /// The refused reads would otherwise average a device that is not answering down to a cheap
    /// one.
    #[test]
    fn a_refused_status_read_adds_no_poll_time() {
        crate::rt::test_runtime(async {
            let mut repo = repo_without_service(CancellationToken::new());
            let device = add_unreachable_device(&mut repo, 1);

            Rc::new(repo).preload_statuses().await;

            assert_eq!(device.borrow().poll_time.stats_ms().count, 0);
        });
    }

    /// A device whose reads cannot reach liqctld would otherwise average down to a cheap one.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_status_read_that_fails_fast_adds_no_poll_time() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let endpoint = Endpoint {
                socket_path: dir.path().join("liqctld.sock"),
                connect_tries: 1,
                connect_pause: Duration::from_millis(10),
                io_timeout: Duration::from_secs(1),
            };
            let io = LiqctldIo::spawn(1, test_name(), endpoint, Duration::from_secs(5)).unwrap();
            let mut repo = repo_without_service(CancellationToken::new());
            let device = add_device(&mut repo, 1, io);

            Rc::new(repo).preload_statuses().await;

            assert_eq!(device.borrow().poll_time.stats_ms().count, 0);
        });
    }

    /// Needs the delays loaded before the initialize calls. The run token is cancelled so the
    /// failed initialize is not retried.
    #[test]
    fn initialize_waits_out_each_device_command_delay() {
        const DELAY_MILLIS: u16 = 40;
        crate::rt::test_runtime(async {
            let run_token = CancellationToken::new();
            run_token.cancel();
            let mut repo = repo_without_service(run_token);
            let uid = add_unreachable_device(&mut repo, 1).borrow().uid.clone();
            let mut settings = CCDeviceSettings::default();
            settings.extensions.delay_millis = DELAY_MILLIS;
            repo.config.set_cc_settings_for_device(&uid, &settings);
            let started = Instant::now();

            repo.initialize_devices().await.unwrap();

            assert!(started.elapsed() >= Duration::from_millis(u64::from(DELAY_MILLIS)));
            assert!(repo.devices.is_empty(), "a device that failed is left out");
        });
    }

    #[tokio::test]
    async fn first_status_read_that_succeeds_is_not_retried() {
        let calls = Cell::new(0_usize);
        let read = || {
            calls.set(calls.get() + 1);
            async { Ok::<_, anyhow::Error>(7) }
        };

        let value = read_with_retries(test_name, &CancellationToken::new(), Duration::ZERO, read)
            .await
            .unwrap();

        assert_eq!(value, 7);
        assert_eq!(calls.get(), 1);
    }

    #[tokio::test]
    async fn first_status_read_recovers_on_the_last_attempt() {
        let calls = Cell::new(0_usize);
        let read = || {
            calls.set(calls.get() + 1);
            let answered = calls.get() == FIRST_STATUS_ATTEMPTS;
            async move {
                if answered {
                    Ok(7)
                } else {
                    Err(anyhow!("no data"))
                }
            }
        };

        let value = read_with_retries(test_name, &CancellationToken::new(), Duration::ZERO, read)
            .await
            .unwrap();

        assert_eq!(value, 7);
        assert_eq!(calls.get(), FIRST_STATUS_ATTEMPTS);
    }

    #[tokio::test]
    async fn first_status_read_gives_up_after_every_attempt_fails() {
        let retry_interval = Duration::from_millis(5);
        let calls = Cell::new(0_usize);
        let read = || {
            calls.set(calls.get() + 1);
            let attempt = calls.get();
            async move { Err::<u8, _>(anyhow!("no data {attempt}")) }
        };
        let start = Instant::now();

        let err = read_with_retries(test_name, &CancellationToken::new(), retry_interval, read)
            .await
            .unwrap_err();

        assert_eq!(calls.get(), FIRST_STATUS_ATTEMPTS);
        assert_eq!(err.to_string(), format!("no data {FIRST_STATUS_ATTEMPTS}"));
        let pauses = u32::try_from(FIRST_STATUS_ATTEMPTS - 1).unwrap();
        assert!(start.elapsed() >= retry_interval * pauses);
    }

    #[tokio::test]
    async fn first_status_read_stops_retrying_once_cancelled() {
        let run_token = CancellationToken::new();
        run_token.cancel();
        let calls = Cell::new(0_usize);
        let read = || {
            calls.set(calls.get() + 1);
            async { Err::<u8, _>(anyhow!("no data")) }
        };

        let err = read_with_retries(test_name, &run_token, Duration::ZERO, read)
            .await
            .unwrap_err();

        assert_eq!(calls.get(), 1);
        assert_eq!(err.to_string(), "no data");
    }

    #[tokio::test]
    async fn first_status_retry_pause_ends_on_shutdown() {
        let run_token = CancellationToken::new();
        let calls = Cell::new(0_usize);
        let read = || {
            calls.set(calls.get() + 1);
            async { Err::<u8, _>(anyhow!("no data")) }
        };
        let reads = read_with_retries(test_name, &run_token, PAUSE_ONLY_SHUTDOWN_ENDS, read);

        let (result, ()) = timeout(SHUTDOWN_GRACE, async {
            tokio::join!(reads, cancel_during_pause(&run_token))
        })
        .await
        .expect("shutdown ends the retry pause");

        assert_eq!(calls.get(), 1);
        assert_eq!(result.unwrap_err().to_string(), "no data");
    }

    #[test]
    fn driver_locations_cover_only_the_given_devices() {
        let (unreadable, kept) = (device_lock(1), device_lock(2));
        unreadable.borrow_mut().info.driver_info.locations = vec![
            "/dev/hidraw4".to_string(),
            "/sys/class/hidraw/hidraw4/device/hwmon/hwmon12".to_string(),
        ];
        kept.borrow_mut().info.driver_info.locations = vec!["/dev/hidraw6".to_string()];
        let unreadable_uid = unreadable.borrow().uid.clone();
        let kept_uid = kept.borrow().uid.clone();
        let devices: HashMap<UID, DeviceLock> =
            [(unreadable_uid.clone(), unreadable), (kept_uid, kept)].into();
        let unknown_uid = "not-a-device".to_string();

        let locations = driver_locations_of(&devices, [&unreadable_uid, &unknown_uid].into_iter());

        assert_eq!(
            locations,
            vec![
                "/dev/hidraw4",
                "/sys/class/hidraw/hidraw4/device/hwmon/hwmon12"
            ]
        );
        assert!(locations.contains(&"/dev/hidraw6".to_string()).not());
    }

    #[test]
    fn an_unreadable_device_is_dropped_and_its_locations_kept() {
        let (unreadable, kept) = (device_lock(1), device_lock(2));
        unreadable.borrow_mut().info.driver_info.locations = vec!["/dev/hidraw4".to_string()];
        kept.borrow_mut().info.driver_info.locations = vec!["/dev/hidraw6".to_string()];
        let unreadable_uid = unreadable.borrow().uid.clone();
        let kept_uid = kept.borrow().uid.clone();
        let mut devices: HashMap<UID, DeviceLock> = [
            (unreadable_uid.clone(), unreadable),
            (kept_uid.clone(), kept),
        ]
        .into();
        let mut workers: HashMap<TypeIndex, LiqctldIo> =
            [(1, unused_worker(1)), (2, unused_worker(2))].into();

        let locations = drop_unreadable_devices(&mut devices, &mut workers, &[unreadable_uid]);

        assert_eq!(locations, vec!["/dev/hidraw4"]);
        assert_eq!(devices.keys().collect::<Vec<_>>(), vec![&kept_uid]);
        assert_eq!(workers.keys().collect::<Vec<_>>(), vec![&2]);
    }

    #[test]
    fn claimed_locations_include_unreadable_devices() {
        let kept = device_lock(2);
        kept.borrow_mut().info.driver_info.locations = vec!["/dev/hidraw6".to_string()];
        let kept_uid = kept.borrow().uid.clone();
        let devices: HashMap<UID, DeviceLock> = [(kept_uid, kept)].into();
        let unreadable_locations = vec!["/dev/hidraw4".to_string()];

        let locations = claimed_driver_locations(&unreadable_locations, &devices);

        assert_eq!(locations, vec!["/dev/hidraw4", "/dev/hidraw6"]);
    }

    #[test]
    fn a_failed_device_loses_its_worker() {
        let (failed, kept) = (device_lock(1), device_lock(2));
        let failed_uid = failed.borrow().uid.clone();
        let kept_uid = kept.borrow().uid.clone();
        assert_ne!(failed_uid, kept_uid);
        let mut devices: HashMap<UID, DeviceLock> =
            [(failed_uid.clone(), failed), (kept_uid.clone(), kept)].into();
        let mut workers: HashMap<TypeIndex, LiqctldIo> =
            [(1, unused_worker(1)), (2, unused_worker(2))].into();

        remove_failed_devices(&mut devices, &mut workers, vec![failed_uid]);

        assert_eq!(devices.keys().collect::<Vec<_>>(), vec![&kept_uid]);
        assert_eq!(workers.keys().collect::<Vec<_>>(), vec![&2]);
    }

    #[test]
    fn test_no_devices() {
        let devices_response = vec![];
        let returned_identifiers = get_unique_identifiers(&devices_response);
        assert!(returned_identifiers.is_empty());
    }

    #[test]
    fn stable_device_path_is_none_without_addresses() {
        // The caller then falls back to the liqctld id.
        let response = DeviceResponse {
            id: 1,
            description: "dev".to_string(),
            device_type: "DeviceType".to_string(),
            serial_number: None,
            properties: DEV_PROPS.clone(),
            liquidctl_version: None,
            hid_address: None,
            hwmon_address: None,
        };
        assert_eq!(stable_device_path(&response), None);
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn stable_device_path_is_none_for_unresolvable_address() {
        let response = DeviceResponse {
            id: 1,
            description: "dev".to_string(),
            device_type: "DeviceType".to_string(),
            serial_number: None,
            properties: DEV_PROPS.clone(),
            liquidctl_version: None,
            hid_address: Some("/dev/hidraw-cc-does-not-exist".to_string()),
            hwmon_address: None,
        };
        assert_eq!(stable_device_path(&response), None);
    }

    fn descriptor(device_type: &str, description: &str) -> InitialDescriptor {
        InitialDescriptor {
            device_type: device_type.to_string(),
            description: description.to_string(),
        }
    }

    fn fresh(id: TypeIndex, device_type: &str, description: &str) -> DeviceResponse {
        DeviceResponse {
            id,
            description: description.to_string(),
            device_type: device_type.to_string(),
            serial_number: None,
            properties: DEV_PROPS.clone(),
            liquidctl_version: None,
            hid_address: None,
            hwmon_address: None,
        }
    }

    fn devices_response(found_count: usize, devices: Vec<DeviceResponse>) -> DevicesResponse {
        DevicesResponse {
            devices,
            found_count,
        }
    }

    #[test]
    fn a_restart_matches_devices_by_their_pre_flip_descriptor() {
        // A fresh service has forgotten the flip and reports the device as Modern690Lc again, so
        // matching against our current, flipped state would find nothing and leave a working
        // device marked failed.
        let mut initial = HashMap::new();
        initial.insert(
            1,
            descriptor("Modern690Lc", "Asetek 690LC (assuming EVGA CLC)"),
        );
        initial.insert(
            2,
            descriptor("Modern690Lc", "Asetek 690LC (assuming EVGA CLC)"),
        );
        let fresh_devices = devices_response(
            2,
            vec![
                fresh(1, "Modern690Lc", "Asetek 690LC (assuming EVGA CLC)"),
                fresh(2, "Modern690Lc", "Asetek 690LC (assuming EVGA CLC)"),
            ],
        );
        let matched = match_fresh_devices(&initial, 2, &fresh_devices);
        assert_eq!(matched, HashSet::from([1, 2]));
    }

    #[test]
    fn a_changed_device_count_matches_nothing() {
        // A cooler unplugged while the machine slept changes the list's shape, and binding by
        // position into it would hand one device's saved fan curve to another.
        let mut initial = HashMap::new();
        initial.insert(1, descriptor("Legacy690Lc", "NZXT Kraken X61"));
        initial.insert(2, descriptor("Legacy690Lc", "NZXT Kraken X41"));
        let fresh_devices = devices_response(1, vec![fresh(1, "Legacy690Lc", "NZXT Kraken X61")]);
        assert!(match_fresh_devices(&initial, 2, &fresh_devices).is_empty());
    }

    #[test]
    fn a_device_left_out_of_a_restart_does_not_unbind_the_others() {
        let mut initial = HashMap::new();
        initial.insert(1, descriptor("Legacy690Lc", "NZXT Kraken X61"));
        initial.insert(2, descriptor("KrakenZ3", "NZXT Kraken Z73"));
        let fresh_devices = devices_response(2, vec![fresh(2, "KrakenZ3", "NZXT Kraken Z73")]);
        assert_eq!(
            match_fresh_devices(&initial, 2, &fresh_devices),
            HashSet::from([2])
        );
    }

    #[test]
    fn a_device_whose_descriptor_changed_is_left_failed() {
        // The count can match while a device is still not the one we had.
        let mut initial = HashMap::new();
        initial.insert(1, descriptor("Legacy690Lc", "NZXT Kraken X61"));
        initial.insert(2, descriptor("KrakenZ3", "NZXT Kraken Z73"));
        let fresh_devices = devices_response(
            2,
            vec![
                fresh(1, "Legacy690Lc", "NZXT Kraken X61"),
                fresh(2, "SmartDevice2", "NZXT Smart Device V2"),
            ],
        );
        assert_eq!(
            match_fresh_devices(&initial, 2, &fresh_devices),
            HashSet::from([1])
        );
    }

    #[test]
    fn a_service_restart_is_caught_up_with_once() {
        let restarts = ServiceRestarts::default();
        assert!(restarts.claim_unseen().not());
        restarts.count.fetch_add(1, Ordering::AcqRel);
        assert!(restarts.claim_unseen());
        assert!(restarts.claim_unseen().not());
    }

    #[test]
    fn a_service_the_repository_starts_supersedes_earlier_restarts() {
        // Catching up afterwards would re-apply choices the new service already has.
        let restarts = ServiceRestarts::default();
        restarts.count.fetch_add(2, Ordering::AcqRel);
        restarts.mark_seen();
        assert!(restarts.claim_unseen().not());
    }

    #[test]
    fn a_successful_reinit_starts_no_recovery_episode() {
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::new());
        assert!(recovery.is_attempt_due().not());
    }

    #[test]
    fn the_first_attempt_is_due_immediately() {
        // A device that fails every init retry on every resume must not also wait out a backoff
        // before the restart that fixes it.
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::from([1]));
        assert!(recovery.is_attempt_due());
    }

    #[test]
    fn merging_with_no_episode_starts_one() {
        let mut recovery = RecoveryState::default();
        recovery.merge_episode(HashSet::from([2]));
        assert_eq!(recovery.failed_devices, HashSet::from([2]));
        assert!(recovery.is_attempt_due());
    }

    #[test]
    fn merging_keeps_a_scheduled_episode_and_its_devices() {
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::from([1]));
        recovery.claim_attempt();
        recovery.record_attempt(HashSet::from([1]));
        let next_attempt_at = recovery.next_attempt_at;
        recovery.merge_episode(HashSet::from([2]));
        assert_eq!(recovery.failed_devices, HashSet::from([1, 2]));
        assert_eq!(recovery.attempts, 1);
        assert_eq!(recovery.next_attempt_at, next_attempt_at);
    }

    #[test]
    fn merging_a_new_device_restarts_an_episode_that_gave_up() {
        // A newly failed device is new evidence.
        let mut recovery = gave_up_on(HashSet::from([1]));
        recovery.merge_episode(HashSet::from([2]));
        assert_eq!(recovery.failed_devices, HashSet::from([1, 2]));
        assert_eq!(recovery.attempts, 0);
        assert!(recovery.is_attempt_due());
    }

    #[test]
    fn merging_the_same_devices_keeps_an_episode_given_up() {
        // A device that makes liqctld exit, failing every catch-up, must not respawn it forever.
        let mut recovery = gave_up_on(HashSet::from([1]));
        recovery.merge_episode(HashSet::from([1]));
        assert_eq!(recovery.failed_devices, HashSet::from([1]));
        assert_eq!(recovery.attempts, RECOVERY_BACKOFF.len() + 1);
        assert!(recovery.next_attempt_at.is_none());
    }

    fn gave_up_on(failed_devices: HashSet<TypeIndex>) -> RecoveryState {
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(failed_devices.clone());
        for _ in 0..=RECOVERY_BACKOFF.len() {
            recovery.claim_attempt();
            recovery.record_attempt(failed_devices.clone());
        }
        assert!(recovery.is_attempt_due().not());
        recovery
    }

    #[test]
    fn merging_nothing_leaves_an_episode_untouched() {
        // A clean catch-up must not end recovery for devices still failed.
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::from([1]));
        recovery.merge_episode(HashSet::new());
        assert_eq!(recovery.failed_devices, HashSet::from([1]));
        assert!(recovery.is_attempt_due());
    }

    #[test]
    fn a_clean_catch_up_leaves_recovery_alone() {
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::from([1]));
        let escalation = escalate_catch_up(&mut recovery, HashSet::new(), false);
        assert_eq!(escalation, CatchUpEscalation::CaughtUp);
        assert_eq!(recovery.failed_devices, HashSet::from([1]));
        assert!(recovery.is_attempt_due());
    }

    #[test]
    fn a_failed_catch_up_escalates_to_recovery() {
        let mut recovery = RecoveryState::default();
        let escalation = escalate_catch_up(&mut recovery, HashSet::from([2]), false);
        assert_eq!(escalation, CatchUpEscalation::Escalated);
        assert_eq!(recovery.failed_devices, HashSet::from([2]));
        assert!(recovery.is_attempt_due());
    }

    #[test]
    fn a_failed_catch_up_joins_a_scheduled_episode() {
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::from([1]));
        recovery.claim_attempt();
        recovery.record_attempt(HashSet::from([1]));
        let next_attempt_at = recovery.next_attempt_at;
        let escalation = escalate_catch_up(&mut recovery, HashSet::from([2]), false);
        assert_eq!(escalation, CatchUpEscalation::Escalated);
        assert_eq!(recovery.failed_devices, HashSet::from([1, 2]));
        assert_eq!(recovery.attempts, 1);
        assert_eq!(recovery.next_attempt_at, next_attempt_at);
    }

    #[test]
    fn a_failed_catch_up_with_init_disabled_starts_no_recovery() {
        // Recovery initializes devices, which `no_init` forbids.
        let mut recovery = RecoveryState::default();
        let escalation = escalate_catch_up(&mut recovery, HashSet::from([1]), true);
        assert_eq!(escalation, CatchUpEscalation::NotEscalated);
        assert!(recovery.failed_devices.is_empty());
        assert!(recovery.is_attempt_due().not());
    }

    #[test]
    fn claiming_an_attempt_stops_a_concurrent_poll_starting_a_second() {
        // Preloads from successive ticks can overlap while a restart is running, and two
        // concurrent restarts would fight over the same service.
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::from([1]));
        assert_eq!(recovery.claim_attempt(), 1);
        assert!(recovery.is_attempt_due().not());
    }

    #[test]
    fn a_recovered_device_ends_the_episode() {
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::from([1]));
        recovery.claim_attempt();
        assert_eq!(
            recovery.record_attempt(HashSet::new()),
            RecoveryOutcome::Recovered
        );
        assert!(recovery.is_attempt_due().not());
        assert!(recovery.failed_devices.is_empty());
    }

    #[test]
    fn failed_attempts_back_off_and_then_give_up() {
        // A device that is simply gone must not respawn a Python service forever.
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::from([1]));
        let mut delays = Vec::with_capacity(RECOVERY_BACKOFF.len());
        for _ in 0..=RECOVERY_BACKOFF.len() {
            recovery.claim_attempt();
            match recovery.record_attempt(HashSet::from([1])) {
                RecoveryOutcome::Retrying(delay) => delays.push(delay),
                RecoveryOutcome::GaveUp => break,
                RecoveryOutcome::Recovered => panic!("the device never recovered"),
            }
        }
        assert_eq!(delays, RECOVERY_BACKOFF.to_vec());
        assert_eq!(recovery.attempts, RECOVERY_BACKOFF.len() + 1);
        assert!(recovery.is_attempt_due().not());
        // The device stays known-failed after giving up, so the next resume can pick it up again.
        assert!(recovery.failed_devices.contains(&1));
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_later_attempt_is_not_due_until_its_delay_elapses() {
        let mut recovery = RecoveryState::default();
        recovery.begin_episode(HashSet::from([1]));
        recovery.claim_attempt();
        recovery.record_attempt(HashSet::from([1]));
        assert!(recovery.is_attempt_due().not());
    }

    #[cfg(feature = "gated-tests")]
    fn repo_against(server: &FakeLiqctld, run_token: CancellationToken) -> LiquidctlRepo {
        const REPLY_WAIT: Duration = Duration::from_secs(5);
        let mut repo = repo_without_service(run_token);
        repo.liqctld_control = LiqctldControl::spawn(server.endpoint(REPLY_WAIT)).unwrap();
        let io = LiqctldIo::spawn(1, test_name(), server.endpoint(REPLY_WAIT), REPLY_WAIT).unwrap();
        add_device(&mut repo, 1, io).borrow_mut().lc_info = Some(LcInfo {
            driver_type: BaseDriver::Legacy690Lc,
            firmware_version: None,
            unknown_asetek: false,
        });
        repo
    }

    #[cfg(feature = "gated-tests")]
    fn repo_recovering_against(server: &FakeLiqctld) -> LiquidctlRepo {
        let repo = repo_against(server, CancellationToken::new());
        repo.recovery.borrow_mut().begin_episode(HashSet::from([1]));
        repo
    }

    #[cfg(feature = "gated-tests")]
    fn request_lines(server: &FakeLiqctld) -> Vec<String> {
        server
            .requests()
            .into_iter()
            .filter_map(|event| match event {
                Event::Request { line, .. } => Some(line),
                Event::Accepted | Event::Closed => None,
            })
            .collect()
    }

    /// Shutdown then finds the service still running, so a restart stops before it would spawn a
    /// real liqctld.
    #[cfg(feature = "gated-tests")]
    fn keep_service_running(repo: &LiquidctlRepo) {
        repo.liqctld_service_running.store(true, Ordering::Release);
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_device_failing_a_catch_up_is_not_reconnected_by_id() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|request| {
                if request == 0 {
                    Action::ReplyWith(r#"{"devices": [], "found": 2}"#)
                } else {
                    Action::Reply
                }
            });
            let mut repo = repo_against(&server, CancellationToken::new());
            repo.initial_found_count = 1;
            keep_service_running(&repo);
            repo.service_restarts.count.fetch_add(1, Ordering::AcqRel);

            repo.poll_service_restart().await;
            assert_eq!(repo.recovery.borrow().failed_devices, HashSet::from([1]));
            repo.poll_recovery().await;

            let lines = request_lines(&server);
            assert_eq!(lines[0], "GET /devices HTTP/1.1");
            assert!(
                lines.iter().all(|line| line.contains("reconnect").not()),
                "{lines:?}"
            );
            let recovery = repo.recovery.borrow();
            assert_eq!(recovery.failed_devices, HashSet::from([1]));
            assert_eq!(*repo.unbound_devices.borrow(), HashSet::from([1]));
            assert!(repo.restart_in_progress.get().not());
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_device_caught_up_with_is_reconnected_by_id_again() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|request| {
                if request == 0 {
                    Action::ReplyWith(
                        r#"{"devices": [{"id": 1, "description": "Test Cooler",
                        "device_type": "Legacy690Lc", "serial_number": null,
                        "properties": {"speed_channels": [], "color_channels": []},
                        "liquidctl_version": null, "hid_address": null,
                        "hwmon_address": null}], "found": 1}"#,
                    )
                } else {
                    Action::Reply
                }
            });
            let mut repo = repo_against(&server, CancellationToken::new());
            repo.initial_found_count = 1;
            repo.initial_descriptors.insert(
                1,
                InitialDescriptor {
                    device_type: "Legacy690Lc".to_string(),
                    description: "Test Cooler".to_string(),
                },
            );
            repo.unbound_devices.borrow_mut().insert(1);
            keep_service_running(&repo);
            repo.service_restarts.count.fetch_add(1, Ordering::AcqRel);

            repo.poll_service_restart().await;
            assert!(repo.unbound_devices.borrow().is_empty());
            repo.recovery.borrow_mut().begin_episode(HashSet::from([1]));
            repo.poll_recovery().await;

            assert_eq!(
                request_lines(&server),
                [
                    "GET /devices HTTP/1.1",
                    "GET /handshake HTTP/1.1",
                    "PUT /devices/1/reconnect HTTP/1.1",
                    "POST /devices/1/initialize HTTP/1.1",
                ]
            );
            assert!(repo.recovery.borrow().failed_devices.is_empty());
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_device_reestablished_after_a_restart_is_bound_again() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let repo = repo_against(&server, CancellationToken::new());
            repo.unbound_devices.borrow_mut().insert(1);
            let device = Rc::clone(repo.devices.values().next().unwrap());

            repo.reestablish_device(&device).await.unwrap();

            assert!(repo.unbound_devices.borrow().is_empty());
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn liqctld_not_answering_is_restarted_instead_of_reconnecting() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let mut repo = repo_recovering_against(&server);
            let dir = tempfile::tempdir().unwrap();
            let silent = test_endpoint(socket_in(dir.path()), 1, Duration::from_secs(1));
            repo.liqctld_control = LiqctldControl::spawn(silent).unwrap();
            keep_service_running(&repo);

            repo.poll_recovery().await;

            assert!(request_lines(&server).is_empty(), "no reconnect is sent");
            let recovery = repo.recovery.borrow();
            assert_eq!(recovery.failed_devices, HashSet::from([1]));
            assert_eq!(recovery.attempts, 1);
            assert!(
                recovery.next_attempt_at.is_some(),
                "a later attempt is scheduled"
            );
            assert_eq!(*repo.unbound_devices.borrow(), HashSet::from([1]));
            assert!(repo.restart_in_progress.get().not());
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_device_left_unbound_by_a_restart_is_not_reconnected_on_the_next_resume() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let mut repo = repo_recovering_against(&server);
            let dir = tempfile::tempdir().unwrap();
            let silent = test_endpoint(socket_in(dir.path()), 1, Duration::from_secs(1));
            let answering = std::mem::replace(
                &mut repo.liqctld_control,
                LiqctldControl::spawn(silent).unwrap(),
            );
            keep_service_running(&repo);
            repo.poll_recovery().await;
            {
                let mut recovery = repo.recovery.borrow_mut();
                let mut outcome = RecoveryOutcome::Recovered;
                while recovery.next_attempt_at.is_some() {
                    recovery.claim_attempt();
                    outcome = recovery.record_attempt(HashSet::from([1]));
                }
                assert_eq!(outcome, RecoveryOutcome::GaveUp);
            }
            repo.liqctld_control = answering;

            repo.recovery.borrow_mut().begin_episode(HashSet::from([1]));
            repo.poll_recovery().await;

            let lines = request_lines(&server);
            assert!(
                lines.iter().all(|line| line.contains("reconnect").not()),
                "{lines:?}"
            );
            assert_eq!(*repo.unbound_devices.borrow(), HashSet::from([1]));
            assert_eq!(repo.recovery.borrow().failed_devices, HashSet::from([1]));
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_resume_does_not_initialize_an_unbound_device_but_recovers_it() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let repo = repo_against(&server, CancellationToken::new());
            repo.unbound_devices.borrow_mut().insert(1);
            keep_service_running(&repo);

            repo.reinitialize_devices().await;

            let lines = request_lines(&server);
            assert!(
                lines.iter().all(|line| line.contains("/devices/1/").not()),
                "{lines:?}"
            );
            let recovery = repo.recovery.borrow();
            assert_eq!(recovery.failed_devices, HashSet::from([1]));
            assert_eq!(recovery.attempts, 1, "the restart was attempted");
            assert_eq!(*repo.unbound_devices.borrow(), HashSet::from([1]));
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_resume_initializes_a_bound_device() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let repo = repo_against(&server, CancellationToken::new());

            repo.reinitialize_devices().await;

            assert_eq!(
                request_lines(&server),
                ["POST /devices/1/initialize HTTP/1.1"]
            );
            assert!(repo.recovery.borrow().failed_devices.is_empty());
        });
    }

    /// #608: after a resume two Asetek 690LCs timed out on every request while liqctld itself
    /// answered.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_device_failing_while_liqctld_answers_is_retried_without_a_restart() {
        crate::rt::test_runtime(async {
            // Request 0 is the handshake and 1 the reconnect.
            let server = FakeLiqctld::start(|request| {
                if request == 1 {
                    Action::Fail
                } else {
                    Action::Reply
                }
            });
            let repo = repo_recovering_against(&server);

            repo.poll_recovery().await;

            assert_eq!(
                request_lines(&server),
                [
                    "GET /handshake HTTP/1.1",
                    "PUT /devices/1/reconnect HTTP/1.1"
                ]
            );
            let recovery = repo.recovery.borrow();
            assert_eq!(recovery.failed_devices, HashSet::from([1]));
            assert_eq!(recovery.attempts, 1);
            assert!(
                recovery.next_attempt_at.is_some(),
                "a later attempt is scheduled"
            );
            assert!(repo.restart_in_progress.get().not());
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_device_that_reconnects_ends_recovery_without_a_restart() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let repo = repo_recovering_against(&server);

            repo.poll_recovery().await;

            assert_eq!(
                request_lines(&server),
                [
                    "GET /handshake HTTP/1.1",
                    "PUT /devices/1/reconnect HTTP/1.1",
                    "POST /devices/1/initialize HTTP/1.1",
                ]
            );
            let recovery = repo.recovery.borrow();
            assert!(recovery.failed_devices.is_empty());
            assert!(recovery.next_attempt_at.is_none());
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_device_failing_initialize_at_startup_is_reconnected_and_kept() {
        crate::rt::test_runtime(async {
            // Requests 0 and 1 are the two initialize tries.
            let server = FakeLiqctld::start(|request| {
                if request < 2 {
                    Action::Fail
                } else {
                    Action::Reply
                }
            });
            let repo = repo_against(&server, CancellationToken::new());

            let failed = repo.call_initialize_concurrently().await;

            assert!(failed.is_empty(), "the reconnected device is kept");
            assert_eq!(
                request_lines(&server),
                [
                    "POST /devices/1/initialize HTTP/1.1",
                    "POST /devices/1/initialize HTTP/1.1",
                    "PUT /devices/1/reconnect HTTP/1.1",
                    "POST /devices/1/initialize HTTP/1.1",
                ]
            );
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_device_failing_after_its_reconnect_at_startup_is_left_out() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|request| {
                if request == 2 {
                    Action::Reply
                } else {
                    Action::Fail
                }
            });
            let repo = repo_against(&server, CancellationToken::new());

            let failed = repo.call_initialize_concurrently().await;

            assert_eq!(failed.len(), 1);
            assert_eq!(
                request_lines(&server).len(),
                4,
                "one reconnect, one more try"
            );
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_startup_with_device_initialization_off_does_not_reconnect() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Fail);
            let repo = repo_against(&server, CancellationToken::new());
            let mut settings = repo.config.get_settings().unwrap();
            settings.no_init = true;
            repo.config.set_settings(&settings);

            let failed = repo.call_initialize_concurrently().await;

            assert_eq!(failed.len(), 1);
            assert_eq!(
                request_lines(&server),
                [
                    "POST /devices/1/initialize HTTP/1.1",
                    "POST /devices/1/initialize HTTP/1.1",
                ]
            );
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_startup_that_is_shutting_down_does_not_reconnect() {
        crate::rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Fail);
            let run_token = CancellationToken::new();
            run_token.cancel();
            let repo = repo_against(&server, run_token);

            let failed = repo.call_initialize_concurrently().await;

            assert_eq!(failed.len(), 1);
            assert_eq!(
                request_lines(&server),
                ["POST /devices/1/initialize HTTP/1.1"]
            );
        });
    }

    #[test]
    fn identical_devices_get_an_enumeration_order_notice() {
        // The line names both devices: this is the case that made one report read as a missing
        // device.
        let mut metadata = HashMap::new();
        metadata.insert(
            1,
            DeviceIdMetadata {
                serial_number: "CCVI_1.0".to_string(),
                name: "Asetek 690LC".to_string(),
                device_index: 1,
            },
        );
        metadata.insert(
            2,
            DeviceIdMetadata {
                serial_number: "CCVI_1.0".to_string(),
                name: "Asetek 690LC".to_string(),
                device_index: 2,
            },
        );
        let non_unique_serials = find_duplicate_serial_numbers(&metadata);
        let non_unique_names = find_duplicate_names(&non_unique_serials);
        let notice = enumeration_dependent_identity_notice(&non_unique_names)
            .expect("two identical devices must produce a notice");
        assert!(notice.contains("#1 Asetek 690LC"), "got {notice}");
        assert!(notice.contains("#2 Asetek 690LC"), "got {notice}");
    }

    #[test]
    fn distinguishable_devices_get_no_notice() {
        let mut metadata = HashMap::new();
        metadata.insert(
            1,
            DeviceIdMetadata {
                serial_number: "serial-a".to_string(),
                name: "Kraken X62".to_string(),
                device_index: 1,
            },
        );
        metadata.insert(
            2,
            DeviceIdMetadata {
                serial_number: "serial-b".to_string(),
                name: "Kraken X62".to_string(),
                device_index: 2,
            },
        );
        let non_unique_serials = find_duplicate_serial_numbers(&metadata);
        let non_unique_names = find_duplicate_names(&non_unique_serials);
        assert_eq!(
            enumeration_dependent_identity_notice(&non_unique_names),
            None
        );
    }

    #[test]
    fn hidraw_device_path_looks_up_only_hidraw_nodes() {
        // The lookup of a non-hidraw address is what logged the "Error getting device path from
        // /sys/class/hidraw/5" warnings for PyUSB devices. The class root holds both `hidraw6` and
        // `6`, each resolving through a `device` link, so only the guard can tell the two apart.
        let temp_dir = tempfile::tempdir().unwrap();
        let device_dir = temp_dir.path().join("devices/usb1/1-2.4");
        std::fs::create_dir_all(&device_dir).unwrap();
        let class_root = temp_dir.path().join("class/hidraw");
        for node in ["hidraw6", "6"] {
            let node_dir = class_root.join(node);
            std::fs::create_dir_all(&node_dir).unwrap();
            std::os::unix::fs::symlink(&device_dir, node_dir.join("device")).unwrap();
        }
        let expected = std::fs::canonicalize(&device_dir).unwrap();
        assert_eq!(
            hidraw_device_path_in(Some("/dev/hidraw6"), &class_root),
            Some(expected.to_str().unwrap().to_string())
        );
        // The PyUSB device number and the hidapi libusb address name no hidraw node.
        assert_eq!(hidraw_device_path_in(Some("6"), &class_root), None);
        assert_eq!(
            hidraw_device_path_in(Some("0001:0007:00"), &class_root),
            None
        );
        assert_eq!(hidraw_device_path_in(None, &class_root), None);
    }

    #[test]
    fn test_all_serials_unique() {
        let devices_response = vec![
            DeviceResponse {
                id: 1,
                description: "3".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial1".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
            DeviceResponse {
                id: 2,
                description: "3".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial2".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
        ];
        let returned_identifiers = get_unique_identifiers(&devices_response);
        assert_eq!(returned_identifiers.len(), 2);
        assert_eq!(returned_identifiers.get(&1), Some(&"serial1".to_string()));
        assert_eq!(returned_identifiers.get(&2), Some(&"serial2".to_string()));
    }

    #[test]
    fn test_duplicate_serial_unique_names() {
        let devices_response = vec![
            DeviceResponse {
                id: 1,
                description: "name1".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
            DeviceResponse {
                id: 2,
                description: "name2".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
        ];
        let returned_identifiers = get_unique_identifiers(&devices_response);
        assert_eq!(returned_identifiers.len(), 2);
        assert_eq!(
            returned_identifiers.get(&1),
            Some(&"serialname1".to_string())
        );
        assert_eq!(
            returned_identifiers.get(&2),
            Some(&"serialname2".to_string())
        );
    }

    #[test]
    fn test_duplicate_serial_duplicate_names() {
        let devices_response = vec![
            DeviceResponse {
                id: 1,
                description: "name".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
            DeviceResponse {
                id: 2,
                description: "name".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
        ];
        let returned_identifiers = get_unique_identifiers(&devices_response);
        assert_eq!(returned_identifiers.len(), 2);
        assert_eq!(returned_identifiers.get(&1), Some(&"name1".to_string()));
        assert_eq!(returned_identifiers.get(&2), Some(&"name2".to_string()));
    }

    #[test]
    fn test_mix_of_duplicates() {
        let devices_response = vec![
            DeviceResponse {
                id: 1,
                description: "name1".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial1".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
            DeviceResponse {
                id: 2,
                description: "name".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
            DeviceResponse {
                id: 3,
                description: "othername".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
            DeviceResponse {
                id: 4,
                description: "name".to_string(),
                device_type: "DeviceType".to_string(),
                serial_number: Some("serial".to_string()),
                properties: DEV_PROPS.clone(),
                liquidctl_version: None,
                hid_address: None,
                hwmon_address: None,
            },
        ];
        let returned_identifiers = get_unique_identifiers(&devices_response);
        assert_eq!(returned_identifiers.len(), 4);
        assert_eq!(returned_identifiers.get(&1), Some(&"serial1".to_string()));
        assert_eq!(returned_identifiers.get(&2), Some(&"name2".to_string()));
        assert_eq!(
            returned_identifiers.get(&3),
            Some(&"serialothername".to_string())
        );
        assert_eq!(returned_identifiers.get(&4), Some(&"name4".to_string()));
    }

    #[test]
    fn device_permits_serialize_one_device_and_overlap_others() {
        let mut permits: HashMap<u8, Semaphore> = HashMap::new();
        permits.insert(1, Semaphore::new(1));
        permits.insert(2, Semaphore::new(1));
        let held = permits
            .get(&1)
            .unwrap()
            .try_acquire()
            .expect("device 1 free");
        assert!(
            permits.get(&1).unwrap().try_acquire().is_err(),
            "same device must serialize"
        );
        assert!(
            permits.get(&2).unwrap().try_acquire().is_ok(),
            "different devices must overlap"
        );
        drop(held);
        assert!(
            permits.get(&1).unwrap().try_acquire().is_ok(),
            "permit frees on release"
        );
    }

    #[test]
    fn command_delay_is_held_under_the_device_permit() {
        // The gap applies to the device's next command, not just to the apply caller.
        crate::rt::test_runtime(async {
            let sem = Rc::new(Semaphore::new(1));
            let waiter_entered = Rc::new(RefCell::new(false));
            let held = sem.acquire().await.expect("permit starts free");
            let sem_for_waiter = Rc::clone(&sem);
            let entered = Rc::clone(&waiter_entered);
            let waiter = crate::rt::spawn_task(async move {
                let _permit = sem_for_waiter
                    .acquire()
                    .await
                    .expect("permit frees eventually");
                *entered.borrow_mut() = true;
            });
            apply_device_command_delay(20).await;
            assert!(
                !*waiter_entered.borrow(),
                "a same-device request must stay blocked through the command delay"
            );
            drop(held);
            let _ = waiter.await;
            assert!(
                *waiter_entered.borrow(),
                "the waiter proceeds once the delay elapses and the permit drops"
            );
        });
    }

    fn status_map_of(entries: &[(&str, &str)]) -> StatusMap {
        LiquidctlRepo::create_status_map(&lines_of(entries))
    }

    fn lines_of(entries: &[(&str, &str)]) -> LCStatus {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string(), SkippedUnit))
            .collect()
    }

    /// The third tick repeats a name within one reply.
    #[test]
    fn a_refreshed_status_map_matches_a_fresh_build() {
        let ticks = [
            lines_of(&[
                ("Liquid temperature", "31.5"),
                ("Pump speed", "2000"),
                ("Fan 1 speed", "800"),
            ]),
            lines_of(&[
                ("Liquid temperature", "31.25"),
                ("Fan 1 speed", "810"),
                ("Fan 2 speed", "790"),
            ]),
            lines_of(&[("Pump speed", "1900"), ("Pump speed", "1950")]),
        ];
        let mut status_map = StatusMap::new();

        for tick in ticks {
            let fresh = LiquidctlRepo::create_status_map(&tick);
            let mut lines = tick;
            LiquidctlRepo::lowercase_names(&mut lines);
            LiquidctlRepo::refresh_status_map(&mut status_map, &lines);

            assert_eq!(status_map, fresh);
        }
    }

    #[test]
    fn status_names_lowercase_like_to_lowercase() {
        let mut lines = lines_of(&[("Liquid Temperature", "31"), ("ÄUSSERE TEMP", "20")]);

        LiquidctlRepo::lowercase_names(&mut lines);

        assert_eq!(lines[0].0, "liquid temperature");
        assert_eq!(lines[1].0, "äussere temp");
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_warm_status_map_refresh_allocates_nothing() {
        let mut first = lines_of(&[("Liquid temperature", "31.50"), ("Pump speed", "2000")]);
        let mut next = lines_of(&[("Liquid temperature", "31.25"), ("Pump speed", "1990")]);
        LiquidctlRepo::lowercase_names(&mut first);
        let mut status_map = StatusMap::new();
        LiquidctlRepo::refresh_status_map(&mut status_map, &first);

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            LiquidctlRepo::lowercase_names(&mut next);
            LiquidctlRepo::refresh_status_map(&mut status_map, &next);
        });

        assert_eq!(allocations, 0);
        assert_eq!(status_map["pump speed"], "1990");
        assert_eq!(status_map["liquid temperature"], "31.25");
    }

    #[test]
    fn a_dropped_status_read_claim_frees_the_device() {
        let in_flight = Cell::new(false);
        let claim = StatusReadClaim::take(&in_flight);
        assert!(claim.is_some());
        assert!(StatusReadClaim::take(&in_flight).is_none());

        drop(claim);

        assert!(in_flight.get().not());
        assert!(StatusReadClaim::take(&in_flight).is_some());
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_missed_status_allocates_nothing_below_or_past_the_latch() {
        fn unformatted_name() -> String {
            panic!("a missed status that does not latch formatted the device name");
        }
        crate::rt::test_runtime(async {
            let repo = repo_without_service(CancellationToken::new());
            let temp_failsafes = HashMap::from([(
                "liquid".to_string(),
                TempStatus {
                    name: "liquid".to_string(),
                    temp: failsafe::MISSING_TEMP_FAILSAFE,
                },
            )]);
            let fsd = FailsafeStatusData::new(HashMap::new(), temp_failsafes).unwrap();
            repo.failsafe_statuses.borrow_mut().insert(1, fsd);
            let err = anyhow!("USB I/O error");
            let in_flight = Cell::new(true);
            repo.record_missed_status(1, None, unformatted_name);

            let ((), below_latch) = crate::alloc_count::count_allocations(|| {
                assert!(StatusReadClaim::take(&in_flight).is_none());
                for _ in 1..failsafe::MISSING_STATUS_THRESHOLD {
                    repo.record_missed_status(1, Some(&err), unformatted_name);
                }
            });
            assert!(repo.failsafe_statuses.borrow()[&1]
                .threshold_exceeded()
                .not());
            repo.record_missed_status(1, Some(&err), test_name);
            assert!(repo.failsafe_statuses.borrow()[&1].threshold_exceeded());
            let ((), past_latch) = crate::alloc_count::count_allocations(|| {
                assert!(StatusReadClaim::take(&in_flight).is_none());
                for _ in 0..failsafe::MISSING_STATUS_THRESHOLD {
                    repo.record_missed_status(1, None, unformatted_name);
                    repo.record_missed_status(1, Some(&err), unformatted_name);
                }
            });

            assert_eq!(below_latch, 0);
            assert_eq!(past_latch, 0);
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_driver_status_is_written_without_its_disabled_channels() {
        let channels = vec![
            ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(800),
                ..Default::default()
            },
            ChannelStatus {
                name: "pump".to_string(),
                rpm: Some(2000),
                ..Default::default()
            },
        ];
        let temps = vec![
            TempStatus {
                name: "liquid".to_string(),
                temp: 31.5,
            },
            TempStatus {
                name: "temp1".to_string(),
                temp: 40.0,
            },
        ];
        let disabled = vec!["fan1".to_string(), "temp1".to_string()];
        let mut device = Device::new(
            "Kraken".to_string(),
            DeviceType::Liquidctl,
            1,
            None,
            DeviceInfo::default(),
            None,
            1.0,
        );
        write_enabled(
            &mut device.write_status(Local::now()),
            &channels,
            &temps,
            &disabled,
        );
        let tick = Local::now();

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            write_enabled(&mut device.write_status(tick), &channels, &temps, &disabled);
        });

        assert_eq!(allocations, 0);
        assert_eq!(device.latest_temp("liquid"), Some(31.5));
        assert_eq!(device.latest_channel("pump").unwrap().rpm, Some(2000));
        assert_eq!(device.latest_temp("temp1"), None);
        assert!(device.latest_channel("fan1").is_none());
    }

    fn lcd_device_info() -> DeviceInfo {
        let mut channels = HashMap::new();
        channels.insert(
            "lcd".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Lcd {
                    modes: vec![
                        LcdMode {
                            name: "image".to_string(),
                            frontend_name: "Image/gif".to_string(),
                            brightness: true,
                            orientation: true,
                            image: true,
                            colors_min: 0,
                            colors_max: 0,
                            type_: LcdModeType::Liquidctl,
                        },
                        LcdMode {
                            name: "liquid".to_string(),
                            frontend_name: "Liquid(default)".to_string(),
                            brightness: true,
                            orientation: true,
                            image: false,
                            colors_min: 0,
                            colors_max: 0,
                            type_: LcdModeType::Liquidctl,
                        },
                    ],
                    info: Some(LcdInfo {
                        screen_width: 240,
                        screen_height: 240,
                        max_image_size_bytes: 24_320 * 1024,
                        gif_supported: true,
                    }),
                },
            },
        );
        channels.insert(
            "pump".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::InfoOnly,
            },
        );
        DeviceInfo {
            channels,
            ..Default::default()
        }
    }

    fn lcd_info_of(device_info: &DeviceInfo) -> &LcdInfo {
        let ChannelKind::Lcd { info, .. } = &device_info.channels["lcd"].kind else {
            panic!("the lcd channel should be an lcd channel");
        };
        info.as_ref().expect("lcd info should be present")
    }

    fn lcd_modes_of(device_info: &DeviceInfo) -> &Vec<LcdMode> {
        let ChannelKind::Lcd { modes, .. } = &device_info.channels["lcd"].kind else {
            panic!("the lcd channel should be an lcd channel");
        };
        modes
    }

    #[test]
    fn gif_support_is_withdrawn_only_on_an_explicit_refusal() {
        assert!(
            lcd_gif_refused(&status_map_of(&[("LCD Gif Support", "false")])),
            "liqctld sends the key capitalized; the status map is what lowercases it"
        );
        assert!(lcd_gif_refused(&status_map_of(&[("LCD Gif Support", "true")])).not());
        assert!(
            lcd_gif_refused(&status_map_of(&[("Firmware version", "2.0.0")])).not(),
            "a device that was never asked keeps the mode"
        );
        assert!(lcd_gif_refused(&status_map_of(&[])).not());
    }

    /// The flag is what the upload path checks, the name what the user reads.
    #[test]
    fn withdrawing_gif_support_clears_the_flag_and_renames_the_image_mode() {
        let mut device_info = lcd_device_info();

        withdraw_lcd_gif_support(&mut device_info);

        assert!(lcd_info_of(&device_info).gif_supported.not());
        let modes = lcd_modes_of(&device_info);
        assert_eq!(modes[0].frontend_name, "Image");
        assert_eq!(
            modes[1].frontend_name, "Liquid(default)",
            "a mode that takes no image never offered a gif to withdraw"
        );
    }

    #[test]
    fn withdrawing_gif_support_leaves_other_channels_alone() {
        let mut device_info = lcd_device_info();

        withdraw_lcd_gif_support(&mut device_info);

        assert_eq!(device_info.channels.len(), 2);
        assert!(matches!(
            device_info.channels["pump"].kind,
            ChannelKind::InfoOnly
        ));
    }

    #[cfg(feature = "gated-tests")]
    mod hang_check {
        use super::*;
        use crate::repositories::liquidctl::liqctld_fake::{
            socket_in, test_endpoint, Action, Event, FakeLiqctld,
        };
        use futures_util::future::join;

        const PID: i32 = 4242;
        const CHECK_TIMEOUT: Duration = Duration::from_millis(100);

        fn repo_with_probe(
            probe_endpoint: Endpoint,
            run_token: CancellationToken,
        ) -> LiquidctlRepo {
            let mut repo = repo_without_service(run_token);
            repo.liqctld_probe = LiqctldControl::spawn(probe_endpoint).unwrap();
            repo
        }

        fn add_device_behind(repo: &mut LiquidctlRepo, server: &FakeLiqctld) {
            let io = LiqctldIo::spawn(
                1,
                test_name(),
                server.endpoint(Duration::from_secs(1)),
                Duration::from_millis(50),
            )
            .unwrap();
            add_device(repo, 1, io);
        }

        async fn check(repo: &LiquidctlRepo, kills: &RefCell<Vec<i32>>) {
            repo.restart_liqctld_if_stuck(Some(PID), |pid| {
                kills.borrow_mut().push(pid);
                true
            })
            .await;
        }

        fn handshakes() -> Vec<Event> {
            vec![Event::request("GET /handshake HTTP/1.1", "")]
        }

        #[test]
        fn a_status_timeout_with_an_unanswered_handshake_kills_liqctld_once() {
            crate::rt::test_runtime(async {
                let device = FakeLiqctld::start(|_| Action::Hold);
                let probe = FakeLiqctld::start(|_| Action::Hold);
                let mut repo =
                    repo_with_probe(probe.endpoint(CHECK_TIMEOUT), CancellationToken::new());
                add_device_behind(&mut repo, &device);
                let kills = RefCell::new(Vec::new());

                assert!(
                    repo.read_statuses().await,
                    "the held status read is unanswered"
                );
                check(&repo, &kills).await;

                assert_eq!(*kills.borrow(), [PID]);
                assert_eq!(probe.requests(), handshakes());
            });
        }

        #[test]
        fn an_unanswered_status_read_runs_the_hang_check() {
            crate::rt::test_runtime(async {
                let device = FakeLiqctld::start(|_| Action::Hold);
                let probe = FakeLiqctld::start(|_| Action::Hold);
                let mut repo =
                    repo_with_probe(probe.endpoint(CHECK_TIMEOUT), CancellationToken::new());
                add_device_behind(&mut repo, &device);
                let kills = RefCell::new(Vec::new());

                repo.read_statuses_then_check_liqctld(
                    || Some(PID),
                    |pid| {
                        kills.borrow_mut().push(pid);
                        true
                    },
                )
                .await;

                assert_eq!(*kills.borrow(), [PID]);
                assert_eq!(probe.requests(), handshakes());
            });
        }

        /// liqctld answers a handshake from its own thread, so one wedged device leaves the
        /// service alone.
        #[test]
        fn a_status_timeout_with_an_answered_handshake_kills_nothing() {
            crate::rt::test_runtime(async {
                let device = FakeLiqctld::start(|_| Action::Hold);
                let probe = FakeLiqctld::start(|_| Action::Reply);
                let mut repo =
                    repo_with_probe(probe.endpoint(CHECK_TIMEOUT), CancellationToken::new());
                add_device_behind(&mut repo, &device);
                let kills = RefCell::new(Vec::new());

                assert!(repo.read_statuses().await);
                check(&repo, &kills).await;

                assert!(kills.borrow().is_empty());
                assert_eq!(probe.requests(), handshakes());
            });
        }

        #[test]
        fn a_device_error_reply_runs_no_hang_check() {
            crate::rt::test_runtime(async {
                let device = FakeLiqctld::start(|_| Action::Fail);
                let mut repo = repo_without_service(CancellationToken::new());
                add_device_behind(&mut repo, &device);

                let status_unanswered = repo.read_statuses().await;

                assert!(status_unanswered.not());
                assert_eq!(device.requests().len(), 1, "liqctld answered the read");
            });
        }

        /// Reads from overlapping ticks time out together, and each must not add a handshake.
        #[test]
        fn no_second_hang_check_starts_while_one_runs() {
            crate::rt::test_runtime(async {
                let probe = FakeLiqctld::start(|_| Action::Hold);
                let repo = repo_with_probe(probe.endpoint(CHECK_TIMEOUT), CancellationToken::new());
                let kills = RefCell::new(Vec::new());

                join(check(&repo, &kills), check(&repo, &kills)).await;

                assert_eq!(*kills.borrow(), [PID]);
                assert_eq!(probe.requests(), handshakes());
            });
        }

        /// A liqctld that is starting up is not listening yet, and killing it would restart it
        /// again and again.
        #[test]
        fn a_liqctld_that_is_not_listening_is_not_killed() {
            crate::rt::test_runtime(async {
                let dir = tempfile::tempdir().unwrap();
                let endpoint = test_endpoint(socket_in(dir.path()), 1, CHECK_TIMEOUT);
                let repo = repo_with_probe(endpoint, CancellationToken::new());
                let kills = RefCell::new(Vec::new());

                check(&repo, &kills).await;

                assert!(kills.borrow().is_empty());
            });
        }

        /// The supervisor restarts nothing once shutdown began, and the stop is the daemon's own.
        #[test]
        fn a_stuck_liqctld_is_not_killed_once_shutdown_began() {
            crate::rt::test_runtime(async {
                let probe = FakeLiqctld::start(|_| Action::Hold);
                let run_token = CancellationToken::new();
                let repo = repo_with_probe(probe.endpoint(CHECK_TIMEOUT), run_token.clone());
                let kills = RefCell::new(Vec::new());
                let shut_down = async {
                    sleep(Duration::from_millis(20)).await;
                    run_token.cancel();
                };

                join(check(&repo, &kills), shut_down).await;

                assert!(kills.borrow().is_empty());
                assert_eq!(probe.requests(), handshakes(), "shutdown began mid-check");
            });
        }
    }

    #[cfg(feature = "gated-tests")]
    mod status_failsafe {
        use super::*;
        use crate::repositories::failsafe::{MISSING_STATUS_THRESHOLD, MISSING_TEMP_FAILSAFE};
        use crate::repositories::liquidctl::liqctld_fake::{Action, FakeLiqctld};

        const TICK: Duration = Duration::from_millis(40);
        const LIQUID: &str = "liquid";
        const LIQUID_READING: Temp = 31.5;

        struct Liqctld {
            server: FakeLiqctld,
            wedged: Arc<AtomicBool>,
        }

        impl Liqctld {
            fn start() -> Self {
                let wedged = Arc::new(AtomicBool::new(false));
                let server = FakeLiqctld::start({
                    let wedged = Arc::clone(&wedged);
                    move |_| {
                        if wedged.load(Ordering::SeqCst) {
                            Action::Hold
                        } else {
                            Action::Reply
                        }
                    }
                });
                Self { server, wedged }
            }

            fn wedge(&self, wedged: bool) {
                self.wedged.store(wedged, Ordering::SeqCst);
            }
        }

        /// Started as the daemon starts a device: a first status, then failsafe values built
        /// from it. The status timeout is the threshold in ticks, as `reply_timeout_for` sets it.
        async fn started_repo(liqctld: &Liqctld) -> (Rc<LiquidctlRepo>, DeviceLock) {
            let status_timeout = TICK * u32::try_from(MISSING_STATUS_THRESHOLD).unwrap();
            let io = LiqctldIo::spawn(
                1,
                test_name(),
                liqctld.server.endpoint(status_timeout),
                status_timeout,
            )
            .unwrap();
            let mut repo = repo_without_service(CancellationToken::new());
            let device = add_device(&mut repo, 1, io);
            device.borrow_mut().lc_info = Some(LcInfo {
                driver_type: BaseDriver::Legacy690Lc,
                firmware_version: None,
                unknown_asetek: false,
            });
            repo.read_statuses().await;
            repo.update_statuses(Local::now()).unwrap();
            repo.initialize_all_device_status_histories_with_current_status()
                .unwrap();
            assert_eq!(device.borrow().latest_temp(LIQUID), Some(LIQUID_READING));
            (Rc::new(repo), device)
        }

        /// As the main loop runs them: a read that outlasts its tick carries on in the background
        /// while the next tick starts.
        async fn run_ticks(repo: &Rc<LiquidctlRepo>, ticks: usize) {
            for _ in 0..ticks {
                let reading = Rc::clone(repo);
                tokio::task::spawn_local(async move {
                    reading.read_statuses().await;
                });
                crate::rt::sleep(TICK).await;
                repo.update_statuses(Local::now()).unwrap();
            }
        }

        #[test]
        fn an_unanswering_device_reads_failsafe_after_the_threshold() {
            crate::rt::test_runtime(async {
                let liqctld = Liqctld::start();
                let (repo, device) = started_repo(&liqctld).await;
                liqctld.wedge(true);

                run_ticks(&repo, MISSING_STATUS_THRESHOLD + 3).await;

                assert_eq!(
                    device.borrow().latest_temp(LIQUID),
                    Some(MISSING_TEMP_FAILSAFE)
                );
            });
        }

        #[test]
        fn a_device_answering_again_reads_normally() {
            crate::rt::test_runtime(async {
                let liqctld = Liqctld::start();
                let (repo, device) = started_repo(&liqctld).await;
                liqctld.wedge(true);
                run_ticks(&repo, MISSING_STATUS_THRESHOLD + 3).await;
                assert_eq!(
                    device.borrow().latest_temp(LIQUID),
                    Some(MISSING_TEMP_FAILSAFE)
                );

                liqctld.wedge(false);
                // The request held when the device stopped answering ties up its worker until
                // the request times out.
                run_ticks(&repo, 2 * MISSING_STATUS_THRESHOLD + 2).await;

                assert_eq!(device.borrow().latest_temp(LIQUID), Some(LIQUID_READING));
            });
        }

        /// Reads queued behind an unanswered one would all reach the device once it answers.
        #[test]
        fn a_device_answering_again_gets_no_backlog_of_reads() {
            crate::rt::test_runtime(async {
                let liqctld = Liqctld::start();
                let (repo, _device) = started_repo(&liqctld).await;
                liqctld.wedge(true);
                run_ticks(&repo, 3 * MISSING_STATUS_THRESHOLD).await;

                liqctld.wedge(false);
                liqctld.server.requests();
                let ticks = 2 * MISSING_STATUS_THRESHOLD;
                run_ticks(&repo, ticks).await;

                let sent = liqctld.server.requests().len();
                assert!(sent <= ticks + 1, "{sent} reads in {ticks} ticks");
            });
        }
    }
}

#[cfg(test)]
mod summary_tests {
    use super::*;
    use crate::device::{DeviceInfo, DeviceType, DriverInfo, DriverType};

    fn device_with(driver: DriverInfo) -> Device {
        Device::new(
            "NZXT Kraken".to_string(),
            DeviceType::Liquidctl,
            1,
            None,
            DeviceInfo {
                driver_info: driver,
                ..Default::default()
            },
            None,
            1.0,
        )
    }

    /// Kernel-driver backing decides whether hwmon shows the device too.
    #[test]
    fn hwmon_backing_comes_from_the_driver_locations() {
        let backed = liquidctl_summary(
            &device_with(DriverInfo {
                drv_type: DriverType::Liquidctl,
                name: Some("Kraken".to_string()),
                version: Some("1.14.0".to_string()),
                locations: vec!["/sys/class/hwmon/hwmon4".to_string()],
            }),
            true,
        );
        assert!(backed.hwmon_backed);
        assert!(backed.enabled);
        assert_eq!(backed.driver.as_deref(), Some("Kraken"));
        assert_eq!(backed.driver_version.as_deref(), Some("1.14.0"));

        let usb_only = liquidctl_summary(
            &device_with(DriverInfo {
                drv_type: DriverType::Liquidctl,
                name: Some("Kraken".to_string()),
                version: Some("1.14.0".to_string()),
                locations: vec!["/dev/hidraw3".to_string()],
            }),
            false,
        );
        // A disabled device still belongs in the report: it explains why the
        // app shows nothing for hardware the user can see is plugged in.
        assert!(usb_only.hwmon_backed.not());
        assert!(usb_only.enabled.not());
    }
}

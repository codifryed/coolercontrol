// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::config::Config;
use crate::events::notifier::{self, NotificationHandle, NotificationIcon};
use crate::repositories::hwmon::device_io;
use crate::repositories::hwmon::devices::{self, HWMON_DEVICE_NAME_BLACKLIST};
use crate::repositories::hwmon::identity::{IdentityReader, Stalled};
use crate::repositories::liquidctl::liquidctl_repo::LiquidctlRepo;
use crate::rt;
use crate::setting::CCDeviceSettings;
use crate::{AllDevices, ENV_DEVICE_EVENTS};
use anyhow::Result;
use log::{debug, info, warn};
use moro_local::Scope;
use nix::errno::Errno;
use nix::sys::socket::{
    bind, recv, socket, AddressFamily, MsgFlags, NetlinkAddr, SockFlag, SockProtocol, SockType,
};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::env;
use std::ops::Not;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;
use tokio::io::unix::{AsyncFd, AsyncFdReadyGuard};
use tokio::io::Interest;
use tokio_util::sync::CancellationToken;

/// One plug event (a USB hub, say) fires several uevents in quick succession, each of which would
/// trigger a slow liquidctl rescan. 5 s still reacts reasonably fast.
const DEBOUNCE_DURATION: Duration = Duration::from_secs(5);
/// Standard kernel uevent buffer size. Messages exceeding this are truncated.
const UEVENT_BUF_SIZE: usize = 4096;
/// Bounds the drain per readable notification: prevents starvation if the kernel
/// produces events faster than we consume them.
const MAX_DRAIN_PER_WAKE: usize = 256;
const _: () = assert!(UEVENT_BUF_SIZE >= 1024);
const _: () = assert!(MAX_DRAIN_PER_WAKE > 0);

pub struct DeviceListener {
    device_changed: Rc<Cell<bool>>,
}

impl<'s> DeviceListener {
    pub async fn new(
        config: &Config,
        all_devices: AllDevices,
        liquidctl_repo: Option<Rc<LiquidctlRepo>>,
        notification_handle: NotificationHandle,
        run_token: CancellationToken,
        device_listener_enabled: bool,
        scope: &'s Scope<'s, 's, Result<()>>,
    ) -> Result<Self> {
        if device_listener_enabled.not() || is_listener_disabled() {
            info!("Device change listener disabled.");
            return Ok(Self::deaf());
        }
        let fd = match create_netlink_socket() {
            Ok(fd) => fd,
            Err(err) => {
                info!(
                    "Could not create netlink socket for device change \
                     detection: {err}"
                );
                return Ok(Self::deaf());
            }
        };
        // SAFETY: `OwnedFd` holds its fd open and returns the same one until the `AsyncFd` drops.
        let registered = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) };
        let event_source = match registered {
            Ok(async_fd) => async_fd,
            Err(err) => {
                info!("Could not register netlink socket for device change detection: {err}");
                return Ok(Self::deaf());
            }
        };
        // One for the listener's lifetime, so a device that stalled is not read again on every
        // scan, each read parking another thread beside the first.
        let identity = IdentityReader::start("hotplug", device_io::reply_timeout_from(config));
        let hwmon_baseline = build_hwmon_baseline(&identity).await;
        let lc_baseline = build_liquidctl_baseline(&all_devices);
        // Disabled-device state requires a daemon restart to take effect, so a
        // one-time snapshot is sufficient for the listener's lifetime.
        let disabled_names = collect_disabled_device_names(config);
        debug!(
            "Device listener baseline: {} hwmon paths, {} liquidctl devices, \
             {} disabled names",
            hwmon_baseline.len(),
            lc_baseline.len(),
            disabled_names.len()
        );
        let listener = Self {
            device_changed: Rc::new(Cell::new(false)),
        };
        let device_changed = Rc::clone(&listener.device_changed);
        scope.spawn(async move {
            run_event_loop(
                event_source,
                identity,
                hwmon_baseline,
                lc_baseline,
                disabled_names,
                liquidctl_repo,
                notification_handle,
                device_changed,
                run_token,
            )
            .await;
        });
        Ok(listener)
    }

    pub fn deaf() -> Self {
        Self {
            device_changed: Rc::new(Cell::new(false)),
        }
    }

    #[allow(dead_code)]
    pub fn has_device_changed(&self) -> bool {
        self.device_changed.get()
    }
}

fn is_listener_disabled() -> bool {
    is_listener_disabled_from(env::var(ENV_DEVICE_EVENTS).ok().as_deref())
}

/// Split from the env read so the branches are testable without writing to the process
/// environment, which is shared with every other test running at the same time.
fn is_listener_disabled_from(env_device_events: Option<&str>) -> bool {
    let Some(env_device_events) = env_device_events else {
        return false;
    };
    if let Ok(value) = env_device_events.parse::<u8>() {
        return value == 0;
    }
    env_device_events.trim().eq_ignore_ascii_case("off")
}

fn create_netlink_socket() -> Result<OwnedFd> {
    let fd = socket(
        AddressFamily::Netlink,
        SockType::Datagram,
        SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
        Some(SockProtocol::NetlinkKObjectUEvent),
    )?;
    // Group bitmask 1 = kernel broadcast group for uevents.
    let addr = NetlinkAddr::new(std::process::id(), 1);
    bind(fd.as_raw_fd(), &addr)?;
    Ok(fd)
}

/// A device whose name gets no answer is left out: the hwmon repository skipped it for the same
/// reason, so a later scan that reads it reports it as new, which it is to the daemon.
async fn build_hwmon_baseline(identity: &IdentityReader) -> HashSet<PathBuf> {
    let paths = devices::find_all_hwmon_device_paths();
    let mut baseline = HashSet::with_capacity(paths.len());
    for path in paths {
        let Ok(name) = devices::get_device_name(&path, identity).await else {
            continue;
        };
        if is_hwmon_applicable(&name) {
            baseline.insert(path);
        }
    }
    baseline
}

fn is_hwmon_applicable(device_name: &str) -> bool {
    for blacklisted in &HWMON_DEVICE_NAME_BLACKLIST {
        if device_name == *blacklisted {
            return false;
        }
    }
    true
}

fn build_liquidctl_baseline(all_devices: &AllDevices) -> HashSet<String> {
    let mut baseline = HashSet::with_capacity(all_devices.len());
    for device_lock in all_devices.values() {
        let device = device_lock.borrow();
        if device.d_type == crate::device::DeviceType::Liquidctl {
            baseline.insert(device.name.clone());
        }
    }
    baseline
}

/// Suppresses new-device notifications for devices the daemon is intentionally not using.
fn collect_disabled_device_names(config: &Config) -> HashSet<String> {
    config
        .get_all_cc_devices_settings()
        .map(|all| extract_disabled_device_names(&all))
        .unwrap_or_default()
}

/// Split from the config read for unit testing.
fn extract_disabled_device_names(
    all_settings: &HashMap<String, CCDeviceSettings>,
) -> HashSet<String> {
    all_settings
        .values()
        .filter(|s| s.disable)
        .map(|s| s.name.clone())
        .collect()
}

/// Trailing-edge debounce: relevant events set or extend a single deadline
/// while accumulating which device categories (hwmon / liquidctl) were
/// affected. When the deadline expires all pending categories are scanned
/// together, so a device that triggers both hwmon and usb subsystem events
/// results in one combined scan rather than two separate ones.
async fn run_event_loop(
    netlink_fd: AsyncFd<OwnedFd>,
    identity: IdentityReader,
    mut hwmon_baseline: HashSet<PathBuf>,
    mut lc_baseline: HashSet<String>,
    disabled_names: HashSet<String>,
    liquidctl_repo: Option<Rc<LiquidctlRepo>>,
    notification_handle: NotificationHandle,
    device_changed: Rc<Cell<bool>>,
    run_token: CancellationToken,
) {
    let mut buf = vec![0u8; UEVENT_BUF_SIZE];
    let mut debounce_deadline: Option<Instant> = None;
    let mut pending = PendingScans::default();
    let lc_available = liquidctl_repo.is_some();

    loop {
        let scan_now = tokio::select! {
            () = run_token.cancelled() => break,
            () = sleep_until_deadline(debounce_deadline) => {
                debounce_deadline = None;
                true
            },
            ready = netlink_fd.readable() => {
                let Ok(guard) = ready else {
                    // Only fails when the reactor is shutting down.
                    break;
                };
                drain_uevents(guard, &mut buf, &mut debounce_deadline, &mut pending, lc_available);
                continue;
            },
        };
        if scan_now {
            let scans = pending.take();
            let mut detected = false;
            if scans.hwmon {
                detected |= scan_hwmon_changes(
                    &mut hwmon_baseline,
                    &identity,
                    &notification_handle,
                    &disabled_names,
                )
                .await;
            }
            if scans.liquidctl {
                detected |= scan_liquidctl_changes(
                    &mut lc_baseline,
                    liquidctl_repo.as_ref(),
                    &notification_handle,
                    &disabled_names,
                )
                .await;
            }
            if detected {
                device_changed.set(true);
            }
        }
    }
}

async fn sleep_until_deadline(deadline: Option<Instant>) {
    match deadline {
        Some(dl) => rt::sleep_until(dl).await,
        None => std::future::pending::<()>().await,
    }
}

/// Readiness is cleared only when the socket reports it is empty, so messages
/// left past the drain limit wake the loop again at once.
fn drain_uevents(
    mut guard: AsyncFdReadyGuard<'_, OwnedFd>,
    buf: &mut [u8],
    debounce_deadline: &mut Option<Instant>,
    pending: &mut PendingScans,
    lc_available: bool,
) {
    debug_assert!(buf.len() >= UEVENT_BUF_SIZE);
    let mut any_relevant = false;
    for _ in 0..MAX_DRAIN_PER_WAKE {
        let received = guard.try_io(|fd| {
            recv(fd.as_raw_fd(), buf, MsgFlags::MSG_DONTWAIT).map_err(std::io::Error::from)
        });
        let Ok(received) = received else {
            // Would block: the socket is empty and readiness is cleared.
            break;
        };
        match received {
            Ok(n) if n > 0 => match classify_uevent(&buf[..n]) {
                UeventKind::Hwmon => {
                    pending.hwmon = true;
                    any_relevant = true;
                }
                UeventKind::Liquidctl if lc_available => {
                    pending.liquidctl = true;
                    any_relevant = true;
                }
                UeventKind::Liquidctl | UeventKind::Irrelevant => {}
            },
            Err(err) if is_overrun(&err) => {
                // Dropped uevents may have been relevant, so scan everything. The queued ones are
                // still readable.
                pending.hwmon = true;
                pending.liquidctl |= lc_available;
                any_relevant = true;
            }
            _ => {
                // A failed or empty read would stay ready and spin; wait for the next uevent.
                guard.clear_ready();
                break;
            }
        }
    }
    if any_relevant {
        *debounce_deadline = Some(Instant::now() + DEBOUNCE_DURATION);
    }
}

/// The kernel reports `ENOBUFS` once when the socket buffer overflowed and uevents were dropped.
fn is_overrun(err: &std::io::Error) -> bool {
    err.raw_os_error() == Some(Errno::ENOBUFS as i32)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum UeventKind {
    Hwmon,
    Liquidctl,
    Irrelevant,
}

/// A single physical device can generate both hwmon and usb/hidraw events, so both flags
/// may be set simultaneously.
#[derive(Default)]
struct PendingScans {
    hwmon: bool,
    liquidctl: bool,
}

impl PendingScans {
    fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

/// Uevent messages from the kernel are formatted as null-byte separated
/// key=value pairs. The first line is the event path with action prefix
/// (e.g., "add@/devices/...").
fn classify_uevent(buf: &[u8]) -> UeventKind {
    let mut action_relevant = false;
    let mut subsystem: Option<&str> = None;
    for field in buf.split(|&b| b == 0) {
        if field.is_empty() {
            continue;
        }
        if let Ok(s) = std::str::from_utf8(field) {
            if let Some(action) = s.strip_prefix("ACTION=") {
                if action == "add" || action == "remove" {
                    action_relevant = true;
                }
            } else if let Some(sub) = s.strip_prefix("SUBSYSTEM=") {
                subsystem = Some(sub);
            }
        }
        if action_relevant && subsystem.is_some() {
            break;
        }
    }
    if action_relevant.not() {
        return UeventKind::Irrelevant;
    }
    match subsystem {
        Some("hwmon") => UeventKind::Hwmon,
        Some("usb" | "hidraw") => UeventKind::Liquidctl,
        _ => UeventKind::Irrelevant,
    }
}

/// The baseline updates on any change, including one that only affects user-disabled
/// devices, so the same diff is not re-processed next scan. Returns true only when a
/// notification was emitted for a non-disabled device: that is what callers track as a
/// real device change.
async fn scan_hwmon_changes(
    baseline: &mut HashSet<PathBuf>,
    reader: &IdentityReader,
    notification_handle: &NotificationHandle,
    disabled_names: &HashSet<String>,
) -> bool {
    let current_paths = devices::find_all_hwmon_device_paths();
    // hwmon numbers are reused, so a stalled device that left must not skip what replaces it.
    reader.forget_stalled_except(&current_paths);
    let mut current_applicable = HashSet::with_capacity(current_paths.len());
    let mut names = HashMap::with_capacity(current_paths.len());
    for path in current_paths {
        match devices::get_device_name(&path, reader).await {
            Ok(name) if is_hwmon_applicable(&name) => {
                current_applicable.insert(path.clone());
                names.insert(path, name);
            }
            Ok(_) => {}
            // Unread is unchanged: a device the baseline holds stays in it rather than reading as
            // removed, and one it lacks waits for a scan that reads it.
            Err(Stalled) => {
                if baseline.contains(&path) {
                    current_applicable.insert(path);
                }
            }
        }
    }
    let mut detected_real = false;
    let mut baseline_changed = false;
    for path in &current_applicable {
        if baseline.contains(path).not() {
            baseline_changed = true;
            // Only a path whose name was read can be new, by the loop above.
            debug_assert!(names.contains_key(path));
            let Some(name) = names.get(path) else {
                continue;
            };
            if disabled_names.contains(name) {
                debug!("Ignoring add for user-disabled hwmon device: {name}");
                continue;
            }
            notify_device_added(name, notification_handle);
            detected_real = true;
        }
    }
    for path in baseline.iter() {
        if current_applicable.contains(path).not() {
            baseline_changed = true;
            let name = device_name_for_removed(path, reader).await;
            if disabled_names.contains(&name) {
                debug!("Ignoring remove for user-disabled hwmon device: {name}");
                continue;
            }
            notify_device_removed(&name, notification_handle);
            detected_real = true;
        }
    }
    if baseline_changed {
        *baseline = current_applicable;
    }
    detected_real
}

/// The sysfs name file may no longer exist, so fall back to the path itself.
async fn device_name_for_removed(path: &Path, reader: &IdentityReader) -> String {
    if let Ok(Some(contents)) = reader.text(&path.join("name")).await {
        let name = contents.trim().to_string();
        if name.is_empty().not() {
            return name;
        }
    }
    path.display().to_string()
}

/// Same baseline and return contract as `scan_hwmon_changes`.
async fn scan_liquidctl_changes(
    baseline: &mut HashSet<String>,
    liquidctl_repo: Option<&Rc<LiquidctlRepo>>,
    notification_handle: &NotificationHandle,
    disabled_names: &HashSet<String>,
) -> bool {
    let Some(repo) = liquidctl_repo else {
        return false;
    };
    let current_descriptions = if repo.is_service_running() {
        match repo.scan_devices().await {
            Ok(descriptions) => descriptions,
            Err(err) => {
                debug!("Liquidctl device scan failed: {err}");
                return false;
            }
        }
    } else {
        repo.scan_devices_with_restart().await
    };
    debug!("Liquidctl device scan returned: {current_descriptions:?}");
    let current_set: HashSet<&String> = current_descriptions.iter().collect();
    let mut detected_real = false;
    let mut baseline_changed = false;
    for desc in &current_descriptions {
        if baseline.contains(desc).not() {
            baseline_changed = true;
            if disabled_names.contains(desc) {
                debug!("Ignoring add for user-disabled liquidctl device: {desc}");
                continue;
            }
            notify_device_added(desc, notification_handle);
            detected_real = true;
        }
    }
    for desc in baseline.iter() {
        if current_set.contains(desc).not() {
            baseline_changed = true;
            if disabled_names.contains(desc) {
                debug!("Ignoring remove for user-disabled liquidctl device: {desc}");
                continue;
            }
            notify_device_removed(desc, notification_handle);
            detected_real = true;
        }
    }
    if baseline_changed {
        *baseline = current_descriptions.into_iter().collect();
    }
    detected_real
}

fn notify_device_added(name: &str, notification_handle: &NotificationHandle) {
    warn!(
        "New applicable device detected: {name}. \
         Restart the daemon to use this device."
    );
    notifier::notify_all_sessions(
        "New Device Detected",
        &format!(
            "New applicable device detected: {name}. \
             Restart the daemon to use this device."
        ),
        NotificationIcon::Info,
        false,
        None,
        Some(notification_handle),
    );
}

fn notify_device_removed(name: &str, notification_handle: &NotificationHandle) {
    warn!(
        "Known device removed: {name}. \
         Restart the daemon to update the device list."
    );
    notifier::notify_all_sessions(
        "Device Removed",
        &format!(
            "Known device removed: {name}. \
             Restart the daemon to update the device list."
        ),
        NotificationIcon::Info,
        false,
        None,
        Some(notification_handle),
    );
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn deaf_listener_reports_no_changes() {
        let listener = DeviceListener::deaf();
        assert!(listener.has_device_changed().not());
    }

    #[test]
    fn hwmon_add_event_classified_as_hwmon() {
        let uevent = b"add@/devices/platform/coretemp.0/hwmon/hwmon3\0\
            ACTION=add\0SUBSYSTEM=hwmon\0DEVPATH=/devices/platform\0";
        assert_eq!(classify_uevent(uevent), UeventKind::Hwmon);
    }

    #[test]
    fn hwmon_remove_event_classified_as_hwmon() {
        let uevent = b"remove@/devices/platform/coretemp.0/hwmon/hwmon3\0\
            ACTION=remove\0SUBSYSTEM=hwmon\0DEVPATH=/devices/platform\0";
        assert_eq!(classify_uevent(uevent), UeventKind::Hwmon);
    }

    #[test]
    fn usb_add_event_classified_as_liquidctl() {
        // USB add events cover liquidctl HID devices.
        let uevent = b"add@/devices/pci0000:00/usb1/1-4\0\
            ACTION=add\0SUBSYSTEM=usb\0DEVPATH=/devices/pci\0";
        assert_eq!(classify_uevent(uevent), UeventKind::Liquidctl);
    }

    #[test]
    fn hidraw_add_event_classified_as_liquidctl() {
        let uevent = b"add@/devices/pci0000:00/hidraw/hidraw0\0\
            ACTION=add\0SUBSYSTEM=hidraw\0DEVPATH=/devices/pci\0";
        assert_eq!(classify_uevent(uevent), UeventKind::Liquidctl);
    }

    #[test]
    fn network_add_event_is_irrelevant() {
        let uevent = b"add@/devices/virtual/net/eth0\0\
            ACTION=add\0SUBSYSTEM=net\0DEVPATH=/devices/virtual\0";
        assert_eq!(classify_uevent(uevent), UeventKind::Irrelevant);
    }

    #[test]
    fn hwmon_change_event_is_irrelevant() {
        let uevent = b"change@/devices/platform/coretemp.0/hwmon/hwmon3\0\
            ACTION=change\0SUBSYSTEM=hwmon\0DEVPATH=/devices/platform\0";
        assert_eq!(classify_uevent(uevent), UeventKind::Irrelevant);
    }

    #[test]
    fn block_device_event_is_irrelevant() {
        let uevent = b"add@/devices/pci0000:00/block/sda\0\
            ACTION=add\0SUBSYSTEM=block\0DEVPATH=/devices/pci\0";
        assert_eq!(classify_uevent(uevent), UeventKind::Irrelevant);
    }

    #[test]
    fn empty_buffer_is_irrelevant() {
        assert_eq!(classify_uevent(b""), UeventKind::Irrelevant);
    }

    #[test]
    fn malformed_buffer_is_irrelevant() {
        assert_eq!(
            classify_uevent(b"garbage data with no null bytes"),
            UeventKind::Irrelevant
        );
    }

    #[test]
    fn action_without_subsystem_is_irrelevant() {
        let uevent = b"add@/devices/something\0ACTION=add\0";
        assert_eq!(classify_uevent(uevent), UeventKind::Irrelevant);
    }

    #[test]
    fn subsystem_without_action_is_irrelevant() {
        let uevent = b"bind@/devices/something\0\
            ACTION=bind\0SUBSYSTEM=hwmon\0";
        assert_eq!(classify_uevent(uevent), UeventKind::Irrelevant);
    }

    #[test]
    fn blacklisted_hwmon_device_is_not_applicable() {
        // GPU hwmon devices are managed by the GPU repo, not hwmon.
        assert!(is_hwmon_applicable("amdgpu").not());
    }

    #[test]
    fn normal_hwmon_device_is_applicable() {
        assert!(is_hwmon_applicable("coretemp"));
        assert!(is_hwmon_applicable("nct6775"));
        assert!(is_hwmon_applicable("drivetemp"));
    }

    #[test]
    fn listener_disabled_when_env_is_zero() {
        assert!(is_listener_disabled_from(Some("0")));
    }

    #[test]
    fn listener_disabled_when_env_is_off() {
        assert!(is_listener_disabled_from(Some("OFF")));
    }

    #[test]
    fn listener_enabled_when_env_is_one() {
        assert!(is_listener_disabled_from(Some("1")).not());
    }

    #[test]
    fn listener_enabled_when_env_is_unset() {
        assert!(is_listener_disabled_from(None).not());
    }

    #[cfg(feature = "gated-tests")]
    mod uevent_drain {
        use super::*;

        // A nonblocking Unix datagram pair stands in for the netlink socket: same
        // datagram reads, same readiness, no privileges or real uevents needed.

        const HWMON_ADD: &[u8] = b"add@/devices/hwmon/hwmon3\0ACTION=add\0SUBSYSTEM=hwmon\0";
        const NET_ADD: &[u8] = b"add@/devices/virtual/net/eth0\0ACTION=add\0SUBSYSTEM=net\0";
        const USB_ADD: &[u8] = b"add@/devices/pci0000:00/usb1/1-4\0ACTION=add\0SUBSYSTEM=usb\0";

        /// Returns (sender, registered receiver). Must run inside the test runtime.
        fn uevent_socket_pair() -> (OwnedFd, AsyncFd<OwnedFd>) {
            use nix::sys::socket::{setsockopt, socketpair, sockopt};
            let (sender, receiver) = socketpair(
                AddressFamily::Unix,
                SockType::Datagram,
                None,
                SockFlag::SOCK_CLOEXEC | SockFlag::SOCK_NONBLOCK,
            )
            .unwrap();
            // Room for more than one drain's worth of small datagrams.
            setsockopt(&sender, sockopt::SndBuf, &(1 << 20)).unwrap();
            // SAFETY: `OwnedFd` holds its fd open and returns the same one until the `AsyncFd` drops.
            let receiver =
                unsafe { AsyncFd::register_with_interest(receiver, Interest::READABLE) }.unwrap();
            (sender, receiver)
        }

        fn send_uevent(sender: &OwnedFd, uevent: &[u8]) {
            let sent =
                nix::sys::socket::send(sender.as_raw_fd(), uevent, MsgFlags::empty()).unwrap();
            assert_eq!(sent, uevent.len());
        }

        #[test]
        fn drain_reads_queued_uevents_and_clears_readiness() {
            crate::rt::test_runtime(async {
                use futures_util::FutureExt;
                let (sender, receiver) = uevent_socket_pair();
                send_uevent(&sender, NET_ADD);
                send_uevent(&sender, HWMON_ADD);
                let mut buf = vec![0u8; UEVENT_BUF_SIZE];
                let mut deadline = None;
                let mut pending = PendingScans::default();
                let guard = receiver.readable().await.unwrap();
                drain_uevents(guard, &mut buf, &mut deadline, &mut pending, true);
                assert!(pending.hwmon);
                assert!(pending.liquidctl.not());
                assert!(deadline.is_some());
                assert!(receiver.readable().now_or_never().is_none());
                // A new uevent wakes it again, once the reactor sees it.
                send_uevent(&sender, NET_ADD);
                let woken = crate::rt::timeout(Duration::from_secs(5), receiver.readable()).await;
                assert!(woken.is_ok());
            });
        }

        #[test]
        fn drain_of_irrelevant_uevents_sets_no_deadline() {
            crate::rt::test_runtime(async {
                let (sender, receiver) = uevent_socket_pair();
                send_uevent(&sender, NET_ADD);
                let mut buf = vec![0u8; UEVENT_BUF_SIZE];
                let mut deadline = None;
                let mut pending = PendingScans::default();
                let guard = receiver.readable().await.unwrap();
                drain_uevents(guard, &mut buf, &mut deadline, &mut pending, true);
                assert!(deadline.is_none());
                assert!(pending.hwmon.not());
                assert!(pending.liquidctl.not());
            });
        }

        #[test]
        fn drain_of_usb_uevent_marks_only_liquidctl_pending() {
            crate::rt::test_runtime(async {
                let (sender, receiver) = uevent_socket_pair();
                send_uevent(&sender, USB_ADD);
                let mut buf = vec![0u8; UEVENT_BUF_SIZE];
                let mut deadline = None;
                let mut pending = PendingScans::default();
                let guard = receiver.readable().await.unwrap();
                drain_uevents(guard, &mut buf, &mut deadline, &mut pending, true);
                assert!(pending.liquidctl);
                assert!(pending.hwmon.not());
                assert!(deadline.is_some());
            });
        }

        #[test]
        fn drain_of_usb_uevent_without_liquidctl_marks_nothing() {
            crate::rt::test_runtime(async {
                let (sender, receiver) = uevent_socket_pair();
                send_uevent(&sender, USB_ADD);
                let mut buf = vec![0u8; UEVENT_BUF_SIZE];
                let mut deadline = None;
                let mut pending = PendingScans::default();
                let guard = receiver.readable().await.unwrap();
                drain_uevents(guard, &mut buf, &mut deadline, &mut pending, false);
                assert!(pending.liquidctl.not());
                assert!(pending.hwmon.not());
                assert!(deadline.is_none());
            });
        }

        #[test]
        fn drain_of_relevant_uevent_pushes_out_armed_deadline() {
            crate::rt::test_runtime(async {
                let (sender, receiver) = uevent_socket_pair();
                send_uevent(&sender, HWMON_ADD);
                let mut buf = vec![0u8; UEVENT_BUF_SIZE];
                let armed = Instant::now();
                let mut deadline = Some(armed);
                let mut pending = PendingScans::default();
                let guard = receiver.readable().await.unwrap();
                drain_uevents(guard, &mut buf, &mut deadline, &mut pending, true);
                assert!(deadline.unwrap() >= armed + DEBOUNCE_DURATION);
            });
        }

        #[test]
        fn drain_past_limit_stays_ready_for_the_rest() {
            crate::rt::test_runtime(async {
                use futures_util::FutureExt;
                let (sender, receiver) = uevent_socket_pair();
                for _ in 0..MAX_DRAIN_PER_WAKE {
                    send_uevent(&sender, NET_ADD);
                }
                send_uevent(&sender, HWMON_ADD);
                let mut buf = vec![0u8; UEVENT_BUF_SIZE];
                let mut deadline = None;
                let mut pending = PendingScans::default();
                let guard = receiver.readable().await.unwrap();
                drain_uevents(guard, &mut buf, &mut deadline, &mut pending, true);
                assert!(pending.hwmon.not());
                let guard = receiver.readable().now_or_never().unwrap().unwrap();
                drain_uevents(guard, &mut buf, &mut deadline, &mut pending, true);
                assert!(pending.hwmon);
                assert!(deadline.is_some());
                assert!(receiver.readable().now_or_never().is_none());
            });
        }
    }

    #[test]
    fn only_enobufs_is_an_overrun() {
        assert!(is_overrun(&std::io::Error::from(Errno::ENOBUFS)));
        assert!(is_overrun(&std::io::Error::from(Errno::EAGAIN)).not());
        assert!(is_overrun(&std::io::Error::other("not an errno")).not());
    }

    fn make_cc_settings(name: &str, disable: bool) -> CCDeviceSettings {
        CCDeviceSettings {
            name: name.to_string(),
            disable,
            ..Default::default()
        }
    }

    #[test]
    fn extract_disabled_returns_only_disabled_device_names() {
        let mut settings = HashMap::new();
        settings.insert("uid-a".to_string(), make_cc_settings("Kraken X63", false));
        settings.insert("uid-b".to_string(), make_cc_settings("Disabled Pump", true));
        settings.insert("uid-c".to_string(), make_cc_settings("nct6775", false));
        settings.insert("uid-d".to_string(), make_cc_settings("Old Sensor", true));
        let disabled = extract_disabled_device_names(&settings);
        assert_eq!(disabled.len(), 2);
        assert!(disabled.contains("Disabled Pump"));
        assert!(disabled.contains("Old Sensor"));
        assert!(disabled.contains("Kraken X63").not());
        assert!(disabled.contains("nct6775").not());
    }

    #[test]
    fn extract_disabled_returns_empty_for_no_entries() {
        let settings: HashMap<String, CCDeviceSettings> = HashMap::new();
        let disabled = extract_disabled_device_names(&settings);
        assert!(disabled.is_empty());
    }

    #[test]
    fn extract_disabled_returns_empty_when_none_disabled() {
        let mut settings = HashMap::new();
        settings.insert("uid-a".to_string(), make_cc_settings("Device A", false));
        settings.insert("uid-b".to_string(), make_cc_settings("Device B", false));
        let disabled = extract_disabled_device_names(&settings);
        assert!(disabled.is_empty());
    }
}

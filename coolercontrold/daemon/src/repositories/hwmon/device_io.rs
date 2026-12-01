// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-device sysfs IO, isolated on a thread of its own.
//!
//! A sysfs read blocks in the driver's `show()`, and cannot be cancelled. A driver that does a
//! USB round trip inside its read would therefore park the whole single-threaded runtime, were it
//! read there, and with it the snapshot cap, the permit timeouts and the failsafe's staleness
//! counting: every protection the daemon has is a timer on the runtime the stall would hold.
//!
//! One thread and one `SysfsFdCache` per device makes that machinery able to run. It adds no
//! safety of its own. The thread runs no runtime: it blocks on its queue and in plain syscalls.
use std::cell::{Cell, RefCell};
use std::fmt::Display;
use std::future::Future;
use std::io::{Error, ErrorKind};
use std::ops::{Deref, Not};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use log::{debug, warn};
use tokio::sync::{mpsc, oneshot};

use crate::affinity;
use crate::cc_fs::{self, ReadIndex, SysfsValue};
use crate::config::Config;
use crate::device::TimeStats;
use crate::repositories::failsafe::MISSING_STATUS_THRESHOLD;
use crate::rt;
use crate::rt::reply::{ReplyPool, ReplySender};

/// Consecutive reply timeouts before a device is declared unreachable and taken out of the
/// per-tick rotation.
///
/// Deliberately the same count as `MISSING_STATUS_THRESHOLD`, which the failsafe already uses to
/// decide a channel's readings are stale. One staleness concept is easier to reason about than two
/// that can drift apart.
pub const UNREACHABLE_AFTER_TIMEOUTS: u8 = 8;
const _: () = assert!(UNREACHABLE_AFTER_TIMEOUTS > 0);

/// How long an unreachable device is left alone before one probe is allowed through.
///
/// Cheap enough to ignore next to a 1 s poll rate, frequent enough that a device which comes back
/// is noticed within a minute rather than needing a daemon restart.
pub const UNREACHABLE_PROBE_INTERVAL: Duration = Duration::from_secs(30);

/// Requests a worker will accept before the queue applies backpressure.
///
/// This bounds memory, not correctness: a send waits for room inside the caller's timeout, so any
/// depth of at least one behaves the same. Sized past the widest per-device concurrent read fan-out
/// (`temps::extract_temp_statuses` spawns one task per temp channel) so a healthy device with many
/// channels never waits here.
pub const QUEUE_DEPTH: usize = 128;
const _: () = assert!(QUEUE_DEPTH > 0);

/// Upper bound on one batched read.
///
/// A batch is one device's attributes of one kind, so it is bounded by that device's channel
/// count. The cap is the descriptor cache's, since a batch can hold at most one descriptor per
/// entry; past it the caller splits rather than growing a request without limit.
pub const READ_BATCH_MAX: usize = 512;
const _: () = assert!(READ_BATCH_MAX > 0);

/// Stack for a worker thread. It runs one blocking loop over fixed buffers with no recursion, so
/// the default 8 MiB is wasted address space once there is one per device.
const WORKER_STACK_BYTES: usize = 256 * 1024;

/// How long one operation may take before it counts against the device's health.
///
/// Deliberately generous, and matched to the hwmon read permit budget: `asus_rog_ryujin` waits up
/// to 1.5 s per round trip and does four on its first read, and timing that out would mark a
/// working device unreachable. Being generous costs nothing now that the wait no longer parks the
/// runtime.
#[allow(clippy::cast_precision_loss)]
#[must_use]
pub fn reply_timeout_for(poll_rate: f64) -> Duration {
    debug_assert!(poll_rate >= 0.5);
    debug_assert!(poll_rate <= 5.0);
    Duration::from_secs_f64(poll_rate * MISSING_STATUS_THRESHOLD as f64)
}

/// `reply_timeout_for` the configured poll rate.
#[must_use]
pub fn reply_timeout_from(config: &Config) -> Duration {
    reply_timeout_for(config.poll_rate_or_default())
}

/// What the caller can observe about a device's IO.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceHealth {
    /// Answering normally, or not isolated at all (`DeviceIo::Inline`).
    Healthy,
    /// At least one reply timed out, but not yet enough to give up on it.
    Degraded { consecutive_timeouts: u8 },
    /// Not answering. Out of the per-tick rotation until the next probe is due.
    Unreachable { consecutive_timeouts: u8 },
}

/// One device's sysfs IO.
///
/// `Inline` is the historical behaviour and what tests use: reads run on the caller's runtime
/// against a shared descriptor cache. `Threaded` moves them to a thread of the device's own.
/// A timeout only exists on the `Threaded` path, because a timer cannot fire while an inline read
/// holds the runtime it lives on.
#[derive(Clone, Debug)]
pub enum DeviceIo {
    /// Reads run on the caller's runtime against a descriptor cache of their own, exactly as
    /// before this type existed.
    Inline(cc_fs::SysfsFdCache),
    /// `Rc` because a device's `HwmonDriverInfo` is cloned around the main thread; every clone
    /// must talk to the same worker.
    Threaded(Rc<Worker>),
}

impl Default for DeviceIo {
    /// Not isolated. Every device starts here and the hwmon repo promotes the ones it can, so a
    /// failure to start a worker degrades to the historical behaviour instead of losing a device.
    fn default() -> Self {
        Self::Inline(cc_fs::SysfsFdCache::default())
    }
}

impl DeviceIo {
    /// Start a worker thread for one device, so a driver that blocks inside its sysfs read parks
    /// only its own thread.
    ///
    /// # Errors
    ///
    /// When the OS refuses the thread. The caller should fall back to `Inline`, losing the
    /// isolation rather than the device.
    pub fn threaded(device_name: &str, reply_timeout: Duration) -> Result<Self> {
        debug_assert!(reply_timeout > Duration::ZERO);
        let (tx, rx) = mpsc::channel::<Request>(QUEUE_DEPTH);
        let thread_name = worker_thread_name(device_name);
        debug!("device IO worker starting: {thread_name}");
        let running = Arc::new(());
        let liveness = WorkerLiveness(Arc::downgrade(&running));
        // Detached deliberately: a wedged worker never returns, so there is no handle worth
        // keeping. Holding one would only invite a `join` that cannot be bounded.
        let builder = std::thread::Builder::new()
            .name(thread_name)
            .stack_size(WORKER_STACK_BYTES);
        affinity::spawn_worker(builder, move || {
            run_worker(rx);
            // Held for the thread's whole life, so its exit can be seen once every handle is
            // gone: see `WorkerLiveness`.
            drop(running);
        })?;
        Ok(Self::Threaded(Rc::new(Worker {
            state: HealthState::new(device_name.to_owned()),
            tx,
            reply_timeout,
            pending_registry: RefCell::new(None),
            spare_indices: RefCell::default(),
            spare_values: RefCell::default(),
            read_replies: ReplyPool::default(),
            batch_replies: ReplyPool::default(),
            write_replies: ReplyPool::default(),
            liveness,
            write_time: Rc::default(),
        })))
    }

    /// Starts an isolated worker, falling back to inline IO if the OS refuses the thread.
    ///
    /// The fallback loses the isolation, not the device, which is the right way round: a machine
    /// short on threads should still report its temperatures.
    #[must_use]
    pub fn isolated_or_inline(device_name: &str, reply_timeout: Duration) -> Self {
        match Self::threaded(device_name, reply_timeout) {
            Ok(io) => io,
            Err(err) => {
                warn!(
                    "Could not start an IO thread for device {device_name}: {err}. Falling back \
                     to shared IO, where a stall in this device's driver delays others."
                );
                Self::default()
            }
        }
    }

    /// Leaves the unreachable and answering-again warnings to the owner, which can name what a
    /// stall affects. The health rules are unchanged. A no-op when not isolated, as nothing is
    /// announced there.
    #[must_use]
    pub fn owner_announces_health(self) -> Self {
        if let Self::Threaded(worker) = &self {
            worker.state.leave_announcements_to_owner();
        }
        self
    }

    /// Reads one attribute by path, without caching its descriptor.
    ///
    /// For detection probes, labels and read-before-write checks, none of which repeat per tick.
    /// Custom sensor File sources are the per-tick exception: they read user-named files by path.
    /// The hwmon per-tick set goes through `read_many`.
    pub async fn read_value(&self, path: &Path) -> Result<SysfsValue> {
        match self {
            Self::Inline(_) => cc_fs::read_sysfs_value(path).await,
            Self::Threaded(worker) => {
                worker
                    .dispatch(
                        "reading",
                        &path.display(),
                        || worker.read_replies.channel(),
                        |reply| Request::Read {
                            path: path.to_path_buf(),
                            reply,
                        },
                    )
                    .await
            }
        }
    }

    /// Reads one whole attribute by path, for what does not fit a `SysfsValue`: labels, multi-line
    /// attributes such as `uevent` and the PMFW tables, and binary pages such as SCSI VPD.
    ///
    /// One-shot like `read_value`, and bounded by `cc_fs::ATTRIBUTE_MAX_BYTES` on the worker.
    pub async fn read_bytes(&self, path: &Path) -> Result<Vec<u8>> {
        match self {
            Self::Inline(_) => cc_fs::read_bytes(path).await,
            Self::Threaded(worker) => {
                worker
                    .dispatch("reading", &path.display(), oneshot::channel, |reply| {
                        Request::ReadBytes {
                            path: path.to_path_buf(),
                            reply,
                        }
                    })
                    .await
            }
        }
    }

    /// `read_bytes` as UTF-8 text.
    pub async fn read_text(&self, path: &Path) -> Result<String> {
        let bytes = self.read_bytes(path).await?;
        Ok(String::from_utf8(bytes)?)
    }

    /// Reads one attribute through its slot when the registry gave it one, by path otherwise.
    ///
    /// The per-tick single reads all want this: the slot keeps the descriptor across ticks, and
    /// the path is the honest fallback for a device whose table never installed. The path is
    /// built only for that fallback, so a slotted read allocates none.
    pub async fn read_one(
        &self,
        slot: Option<ReadIndex>,
        path: impl FnOnce() -> PathBuf,
    ) -> Result<SysfsValue> {
        match slot {
            Some(slot) => self.read_many([slot]).await.take(0),
            None => self.read_value(&path()).await,
        }
    }

    /// Hands the device its read table, covering every attribute the per-tick pass reads.
    ///
    /// Called once, after detection settles the channel set.
    ///
    /// # Errors
    ///
    /// When the worker is gone or does not answer.
    pub async fn install_registry(&self, paths: Vec<PathBuf>) -> Result<()> {
        match self {
            Self::Inline(fds) => {
                fds.install(paths);
                Ok(())
            }
            Self::Threaded(worker) => {
                *worker.pending_registry.borrow_mut() = Some(paths);
                worker.ensure_registry().await;
                Ok(())
            }
        }
    }

    /// The path a slot was registered with, for tests that assert the mapping. `Inline` only: the
    /// threaded table lives on the worker and reading it would cost a round trip per read.
    #[cfg(test)]
    #[must_use]
    pub fn registered_path(&self, index: ReadIndex) -> Option<PathBuf> {
        match self {
            Self::Inline(fds) => fds.path_of(index),
            Self::Threaded(_) => None,
        }
    }

    /// Debug-only check that a slot addresses the attribute the caller meant.
    ///
    /// Slots trade a loud failure for a quiet one: a wrong path fails `ENOENT`, but a wrong slot
    /// reads a different sensor and reports it as this channel's. Only `Inline` can answer without
    /// a round trip, which is the configuration tests run in, and tests are where a mismatch would
    /// be introduced.
    pub fn debug_assert_slot(&self, index: ReadIndex, expected: &Path) {
        let Self::Inline(fds) = self else {
            return;
        };
        if let Some(registered) = fds.path_of(index) {
            debug_assert_eq!(
                registered, expected,
                "read slot {index} addresses the wrong attribute"
            );
        }
    }

    /// Reads several attributes in one hop, so a device's whole attribute set costs one round
    /// trip rather than one each. Results are positional, with per-path errors preserved.
    ///
    /// On the threaded path a warm batch allocates nothing: the slot and result buffers travel to
    /// the worker and back, the result buffer comes home when the `ReadBatch` drops, and the
    /// reply channel is a recycled one.
    ///
    /// # Panics
    ///
    /// Debug builds assert the batch is within `READ_BATCH_MAX`, and on the threaded path that the
    /// reply is positional.
    pub async fn read_many(&self, indices: impl IntoIterator<Item = ReadIndex>) -> ReadBatch<'_> {
        match self {
            Self::Inline(fds) => {
                let indices = indices.into_iter();
                let mut values = Vec::with_capacity(indices.size_hint().0);
                for index in indices {
                    debug_assert!(values.len() < READ_BATCH_MAX);
                    values.push(fds.read_index(index));
                    // Each read blocks the runtime thread, so other ready tasks run between them.
                    rt::yield_now().await;
                }
                ReadBatch { values, home: None }
            }
            Self::Threaded(worker) => worker.read_many(indices).await,
        }
    }

    /// Writes one attribute, replacing its contents.
    pub async fn write_value(&self, path: &Path, data: Vec<u8>) -> Result<()> {
        match self {
            // Writes are open-write-close on both paths: a held descriptor buys nothing when the
            // kernel regenerates the attribute anyway, and sysfs writes are not on the hot path.
            Self::Inline(_) => cc_fs::write(path, data).await,
            Self::Threaded(worker) => {
                worker
                    .timed_write(worker.dispatch(
                        "writing",
                        &path.display(),
                        oneshot::channel,
                        |reply| Request::Write {
                            path: path.to_path_buf(),
                            data,
                            reply,
                        },
                    ))
                    .await
            }
        }
    }

    /// Writes one number to an attribute through its slot when the registry gave it one, by path
    /// otherwise.
    ///
    /// For the per-tick duty write: through a slot, neither the path nor the value is copied to
    /// the heap, and the reply channel is a recycled one. The path is built only for the
    /// fallback. The inline path writes by path, as it has no worker to resolve a slot.
    pub async fn write_one(
        &self,
        slot: Option<ReadIndex>,
        value: u8,
        path: impl FnOnce() -> PathBuf,
    ) -> Result<()> {
        match (self, slot) {
            (Self::Threaded(worker), Some(index)) => worker.write_index(index, value).await,
            (_, slot) => {
                let path = path();
                debug_assert!(path.as_os_str().is_empty().not(), "a write needs a path");
                if let Some(index) = slot {
                    self.debug_assert_slot(index, &path);
                }
                self.write_value(&path, value.to_string().into_bytes())
                    .await
            }
        }
    }

    /// Releases every held descriptor, for when the devices behind them may be gone (suspend).
    ///
    /// Best effort on the threaded path: a wedged worker never gets to act on it, which is
    /// harmless because its descriptors are already unusable.
    pub fn clear_descriptors(&self) {
        match self {
            Self::Inline(fds) => fds.clear(),
            Self::Threaded(worker) => {
                if worker.tx.try_send(Request::ClearDescriptors).is_err() {
                    debug!(
                        "could not clear descriptors for {}: worker busy or gone",
                        worker.state.device_name()
                    );
                }
            }
        }
    }

    /// A `DeviceIo` whose worker never answers, for tests that need a wedged device.
    ///
    /// Nothing drains the returned receiver, so every dispatch times out. That is what a wedged
    /// driver looks like from the main thread, without needing a driver that wedges or a thread
    /// that never returns. The caller must keep the receiver alive: dropping it closes the
    /// channel, which is the distinct "worker gone" path.
    #[cfg(test)]
    #[must_use]
    pub fn wedged_for_test(reply_timeout: Duration) -> (Self, mpsc::Receiver<Request>) {
        let (io, rx, _running) = Self::wedged_running_for_test(reply_timeout);
        (io, rx)
    }

    /// `wedged_for_test`, with the token that stands in for the worker's thread: its
    /// `WorkerLiveness` reports it running until the token is dropped, which is what a worker
    /// whose read finally returned does.
    #[cfg(test)]
    #[must_use]
    pub fn wedged_running_for_test(
        reply_timeout: Duration,
    ) -> (Self, mpsc::Receiver<Request>, Arc<()>) {
        let (tx, rx) = mpsc::channel::<Request>(QUEUE_DEPTH);
        let running = Arc::new(());
        let worker = Worker {
            state: HealthState::new("wedged".to_owned()),
            tx,
            reply_timeout,
            pending_registry: RefCell::new(None),
            spare_indices: RefCell::default(),
            spare_values: RefCell::default(),
            read_replies: ReplyPool::default(),
            batch_replies: ReplyPool::default(),
            write_replies: ReplyPool::default(),
            liveness: WorkerLiveness(Arc::downgrade(&running)),
            write_time: Rc::default(),
        };
        (Self::Threaded(Rc::new(worker)), rx, running)
    }

    /// A `DeviceIo` whose writes a `WriteRecorder` answers with `Ok` and records, for tests
    /// that check which writes reach a device and in what order.
    ///
    /// A file only keeps its last write, so a file-backed test cannot tell one commit from two.
    /// The recorder plays the worker on the test thread, so no OS thread or real-time window is
    /// involved.
    #[cfg(test)]
    #[must_use]
    pub fn recording_for_test() -> (Self, WriteRecorder) {
        // Never elapses: the recorder replies within the same poll the request is sent in,
        // and the timeout polls the reply before its timer.
        let (io, rx) = Self::wedged_for_test(Duration::from_secs(5));
        let recorder = WriteRecorder {
            rx,
            writes: Vec::new(),
        };
        (io, recorder)
    }

    /// Whether this device's worker thread still runs, observable after every handle is
    /// dropped. `None` when not isolated.
    #[must_use]
    pub fn liveness(&self) -> Option<WorkerLiveness> {
        match self {
            Self::Inline(_) => None,
            Self::Threaded(worker) => Some(worker.liveness.clone()),
        }
    }

    /// Lets the next dispatch through even if the device is currently unreachable.
    ///
    /// Shutdown uses it: resetting a channel to its firmware default is the most safety-relevant
    /// write the daemon makes, and a device that stopped answering may well answer now.
    pub fn allow_probe_now(&self) {
        match self {
            Self::Inline(_) => {}
            Self::Threaded(worker) => worker.state.allow_next_dispatch(),
        }
    }

    /// Whether this device is answering. Always `Healthy` when not isolated.
    #[must_use]
    pub fn health(&self) -> DeviceHealth {
        match self {
            Self::Inline(_) => DeviceHealth::Healthy,
            Self::Threaded(worker) => worker.health(),
        }
    }

    /// Descriptors currently held open, asked of the worker thread on the threaded path.
    ///
    /// The descriptor cache has no observable effect other than not reopening, so a test has to
    /// count them to prove it. The round trip is why this is test-only: it is the only reason the
    /// main thread ever needs to see inside a worker's cache.
    #[cfg(test)]
    pub async fn descriptor_count(&self) -> usize {
        match self {
            Self::Inline(fds) => fds.len(),
            Self::Threaded(worker) => worker
                .dispatch("sending", &"descriptor-count", oneshot::channel, |reply| {
                    Request::DescriptorCount { reply }
                })
                .await
                .unwrap_or_default(),
        }
    }

    /// Where this device's writes are timed, for its `Device` to share. `None` when not
    /// isolated: inline writes are not timed.
    #[must_use]
    pub fn write_time(&self) -> Option<Rc<TimeStats>> {
        match self {
            Self::Inline(_) => None,
            Self::Threaded(worker) => Some(Rc::clone(&worker.write_time)),
        }
    }

    /// Whether the per-tick rotation should skip this device for now.
    #[must_use]
    pub fn is_unreachable(&self) -> bool {
        matches!(self.health(), DeviceHealth::Unreachable { .. })
    }
}

/// What we have observed about one device's responsiveness.
///
/// Split from `Worker` because it says nothing about sysfs: the NVML worker counts timeouts,
/// goes unreachable and probes back on exactly the same rules.
#[derive(Debug)]
pub struct HealthState {
    device_name: String,
    consecutive_timeouts: Cell<u8>,
    /// `Some` while the device is unreachable: no request is dispatched until this instant.
    probe_after: Cell<Option<Instant>>,
    /// Whether going unreachable and answering again are warned here. Off when the owner can
    /// name what the stall affects better than `device_name` does.
    announces: Cell<bool>,
}

impl HealthState {
    #[must_use]
    pub fn new(device_name: String) -> Self {
        Self {
            device_name,
            consecutive_timeouts: Cell::new(0),
            probe_after: Cell::new(None),
            announces: Cell::new(true),
        }
    }

    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    /// Names the device in later logs, for when detection learns its name after the worker
    /// started.
    pub fn rename(&mut self, device_name: String) {
        self.device_name = device_name;
    }

    /// Whether a device that is not answering should be given its next probe yet.
    #[must_use]
    pub fn dispatchable(&self) -> bool {
        self.probe_after
            .get()
            .is_none_or(|probe_after| Instant::now() >= probe_after)
    }

    /// The device answered, so whatever it said, it is alive.
    pub fn record_answered(&self) {
        if self.consecutive_timeouts.get() > 0 {
            debug!("device IO recovered: {}", self.device_name);
        }
        if self.probe_after.get().is_some() {
            if self.announces.get() {
                warn!(
                    "Device {} is answering again after being unreachable.",
                    self.device_name
                );
            }
        }
        self.consecutive_timeouts.set(0);
        self.probe_after.set(None);
    }

    /// The device did not answer in time. `what` names the operation, for the log only.
    pub fn record_timeout(&self, what: &dyn std::fmt::Display) {
        let timeouts = self.consecutive_timeouts.get().saturating_add(1);
        self.consecutive_timeouts.set(timeouts);
        let was_unreachable = self.probe_after.get().is_some();
        if timeouts < UNREACHABLE_AFTER_TIMEOUTS {
            debug!(
                "device IO timeout {timeouts} of {UNREACHABLE_AFTER_TIMEOUTS} for {} at {what}",
                self.device_name
            );
            return;
        }
        self.probe_after
            .set(Some(Instant::now() + UNREACHABLE_PROBE_INTERVAL));
        // Once, on the way in. A device that stays wedged must not log every probe.
        if was_unreachable.not() {
            if self.announces.get() {
                warn!("{}", unreachable_warning(&self.device_name, timeouts));
            }
        }
    }

    /// Leaves the unreachable and answering-again warnings to the owner.
    pub fn leave_announcements_to_owner(&self) {
        self.announces.set(false);
    }

    /// Lets the next dispatch through even if the device is currently unreachable.
    pub fn allow_next_dispatch(&self) {
        self.probe_after.set(None);
    }

    /// Forgets every past timeout, for when the service behind the device was restarted.
    pub fn reset(&self) {
        self.consecutive_timeouts.set(0);
        self.probe_after.set(None);
    }

    /// Puts the device into the state `record_timeout` would have left it in.
    #[cfg(test)]
    pub fn force_unreachable_at(&self, timeouts: u8, probe_after: Instant) {
        self.consecutive_timeouts.set(timeouts);
        self.probe_after.set(Some(probe_after));
    }

    #[must_use]
    pub fn health(&self) -> DeviceHealth {
        let consecutive_timeouts = self.consecutive_timeouts.get();
        if self.probe_after.get().is_some() {
            return DeviceHealth::Unreachable {
                consecutive_timeouts,
            };
        }
        if consecutive_timeouts == 0 {
            return DeviceHealth::Healthy;
        }
        DeviceHealth::Degraded {
            consecutive_timeouts,
        }
    }
}

/// Pairs each channel with its own result from a positional batch.
///
/// A channel with no slot added nothing to the batch, so it gets `None`. Zipping the reply onto
/// the channels directly would hand it the next channel's reading, which a fan curve then follows
/// with nothing logged.
pub fn pair_with_results<T, R>(
    channels: impl Iterator<Item = T>,
    has_slot: impl Fn(&T) -> bool,
    mut results: impl Iterator<Item = R>,
) -> impl Iterator<Item = (T, Option<R>)> {
    channels.map(move |channel| {
        let result = if has_slot(&channel) {
            results.next()
        } else {
            None
        };
        (channel, result)
    })
}

/// The main-thread half of a worker: the queue into it, and what we have observed about it.
#[derive(Debug)]
pub struct Worker {
    state: HealthState,
    tx: mpsc::Sender<Request>,
    reply_timeout: Duration,
    /// The read table, kept until the worker acknowledges it.
    ///
    /// A device that is already wedged when detection ends cannot take delivery: the install
    /// times out like any other dispatch. Holding the table and retrying on the next batch means
    /// such a device still reports timeouts and still goes unreachable, rather than failing every
    /// read as unregistered and looking healthy while doing it.
    pending_registry: RefCell<Option<Vec<PathBuf>>>,
    /// Batch buffers kept between batches, so a warm batch allocates neither. Empty while a batch
    /// is in flight; a batch that overlaps it, or follows a timeout, allocates its own.
    spare_indices: RefCell<Vec<ReadIndex>>,
    spare_values: RefCell<Vec<Result<SysfsValue>>>,
    /// Reply channels for the per-tick requests, kept so a warm one allocates nothing.
    read_replies: ReplyPool<Result<SysfsValue>>,
    batch_replies: ReplyPool<Result<BatchBuffers>>,
    write_replies: ReplyPool<Result<()>>,
    liveness: WorkerLiveness,
    write_time: Rc<TimeStats>,
}

/// Whether a worker thread still runs.
///
/// Dropping a worker's last handle closes its queue, and the thread exits once the request it is
/// serving returns: at once for a healthy device, never for one parked in the kernel. This tells
/// the two apart without keeping a handle, which would keep the thread alive.
#[derive(Clone, Debug)]
pub struct WorkerLiveness(std::sync::Weak<()>);

impl WorkerLiveness {
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.0.strong_count() > 0
    }
}

impl Worker {
    /// Send one request and wait for its reply, within the device's budget.
    ///
    /// Only a timeout counts against the device's health. An `io::Error` coming back means the
    /// device answered and the answer was an error, which says nothing about whether it is wedged.
    ///
    /// `channel` makes the reply channel, and is called only once the request will be sent.
    async fn dispatch<T, Tx, Rx, E>(
        &self,
        verb: &'static str,
        what: &dyn Display,
        channel: impl FnOnce() -> (Tx, Rx),
        make_request: impl FnOnce(Tx) -> Request,
    ) -> Result<T>
    where
        Rx: Future<Output = std::result::Result<Result<T>, E>>,
    {
        // Refuse to queue for a device that is not answering, until its next probe is due.
        // Otherwise every tick adds a request to a queue nobody drains and pays a full timeout
        // to learn what it already knew.
        if self.state.dispatchable().not() {
            return Err(unreachable(self.state.device_name(), what));
        }
        let (reply_tx, reply_rx) = channel();
        let request = make_request(reply_tx);
        let exchange = async {
            self.tx
                .send(request)
                .await
                .map_err(|_| worker_gone(self.state.device_name()))?;
            reply_rx
                .await
                .map_err(|_| worker_gone(self.state.device_name()))?
        };
        match rt::timeout(self.reply_timeout, exchange).await {
            Ok(result) => {
                self.state.record_answered();
                result
            }
            Err(_elapsed) => {
                self.state.record_timeout(what);
                Err(timed_out(
                    self.state.device_name(),
                    verb,
                    what,
                    self.reply_timeout,
                ))
            }
        }
    }

    async fn read_many(&self, indices: impl IntoIterator<Item = ReadIndex>) -> ReadBatch<'_> {
        let mut batch_indices = self.spare_indices.take();
        batch_indices.clear();
        batch_indices.extend(indices);
        debug_assert!(batch_indices.len() <= READ_BATCH_MAX);
        if batch_indices.is_empty() {
            self.spare_indices.replace(batch_indices);
            return ReadBatch {
                values: Vec::new(),
                home: None,
            };
        }
        self.ensure_registry().await;
        let expected = batch_indices.len();
        let label = BatchLabel(batch_indices[0], expected);
        let buffers = BatchBuffers {
            indices: batch_indices,
            values: self.spare_values.take(),
        };
        let dispatched = self
            .dispatch(
                "reading",
                &label,
                || self.batch_replies.channel(),
                |reply| Request::ReadMany { buffers, reply },
            )
            .await;
        let values = match dispatched {
            Ok(buffers) => {
                debug_assert_eq!(buffers.values.len(), expected);
                debug_assert_eq!(buffers.indices.len(), expected);
                self.spare_indices.replace(buffers.indices);
                buffers.values
            }
            // The device did not answer at all, so every path in the batch failed the same way.
            // Fanning the one error out keeps the result positional. The buffers stay with the
            // worker, so the next batch allocates a fresh pair.
            Err(err) => {
                let message = err.to_string();
                (0..expected)
                    .map(|_| Err(anyhow::anyhow!("{message}")))
                    .collect()
            }
        };
        ReadBatch {
            values,
            home: Some(&self.spare_values),
        }
    }

    /// Writes `value` to a slot's attribute. The table goes first, as a write through a slot the
    /// worker has not been given fails as unregistered.
    async fn write_index(&self, index: ReadIndex, value: u8) -> Result<()> {
        debug_assert!(
            self.pending_registry
                .borrow()
                .as_ref()
                .is_none_or(|paths| usize::from(index) < paths.len()),
            "write slot {index} is outside the read table"
        );
        self.ensure_registry().await;
        self.timed_write(self.dispatch(
            "writing",
            &SlotLabel(index),
            || self.write_replies.channel(),
            |reply| Request::WriteIndex {
                index,
                value,
                reply,
            },
        ))
        .await
    }

    /// Times one write, for the device's `write_time`. Only a write the device answered counts:
    /// one refused for an unreachable device took no time, and a timed out one says how long
    /// the daemon waited, not how long a write takes.
    async fn timed_write(&self, write: impl Future<Output = Result<()>>) -> Result<()> {
        let write_started = Instant::now();
        let result = write.await;
        if result.as_ref().is_err_and(is_unanswered) {
            return result;
        }
        self.write_time.record(write_started.elapsed());
        result
    }

    fn health(&self) -> DeviceHealth {
        self.state.health()
    }

    /// Delivers the read table if the worker has not taken it yet.
    async fn ensure_registry(&self) {
        let Some(paths) = self.pending_registry.borrow().clone() else {
            return;
        };
        if self
            .dispatch("sending", &"install", oneshot::channel, |reply| {
                Request::Install { paths, reply }
            })
            .await
            .is_ok()
        {
            *self.pending_registry.borrow_mut() = None;
        }
    }
}

/// Work for a device's worker. Every payload is plain data, so the thread boundary needs no shared
/// ownership and no lock.
#[derive(Debug)]
pub enum Request {
    Read {
        path: PathBuf,
        reply: ReplySender<Result<SysfsValue>>,
    },
    ReadBytes {
        path: PathBuf,
        reply: oneshot::Sender<Result<Vec<u8>>>,
    },
    ReadMany {
        buffers: BatchBuffers,
        reply: ReplySender<Result<BatchBuffers>>,
    },
    /// Hands the worker its read table. Sent once, after detection settles the channel set.
    Install {
        paths: Vec<PathBuf>,
        reply: oneshot::Sender<Result<()>>,
    },
    Write {
        path: PathBuf,
        data: Vec<u8>,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Writes a number to a slot's attribute, formatted on the worker, so nothing is copied to
    /// the heap for it.
    WriteIndex {
        index: ReadIndex,
        value: u8,
        reply: ReplySender<Result<()>>,
    },
    /// Counts the worker's own descriptor cache, so a test can prove it is not reopening.
    #[cfg(test)]
    DescriptorCount {
        reply: oneshot::Sender<Result<usize>>,
    },
    ClearDescriptors,
}

/// Plays the worker of a `DeviceIo::recording_for_test` device on the test thread, and keeps
/// the writes it answered in the order it received them.
#[cfg(test)]
#[derive(Debug)]
pub struct WriteRecorder {
    rx: mpsc::Receiver<Request>,
    writes: Vec<(PathBuf, String)>,
}

#[cfg(test)]
impl WriteRecorder {
    /// Runs `future` to completion while answering every write it makes with `Ok`.
    ///
    /// Any other request is dropped unanswered, which its caller sees as a gone worker.
    pub async fn serve<F: Future>(&mut self, future: F) -> F::Output {
        let rx = &mut self.rx;
        let writes = &mut self.writes;
        let serving = async move {
            while let Some(request) = rx.recv().await {
                if let Request::Write { path, data, reply } = request {
                    writes.push((path, String::from_utf8_lossy(&data).into_owned()));
                    let _ = reply.send(Ok(()));
                }
            }
            // The device holds the sender, and it outlives this call.
            std::future::pending::<std::convert::Infallible>().await
        };
        let future = std::pin::pin!(future);
        let serving = std::pin::pin!(serving);
        match futures_util::future::select(future, serving).await {
            futures_util::future::Either::Left((output, _)) => output,
            futures_util::future::Either::Right((never, _)) => match never {},
        }
    }

    /// Every write answered so far, as `(path, data)`.
    #[must_use]
    pub fn writes(&self) -> &[(PathBuf, String)] {
        &self.writes
    }
}

/// One batch's slots and results, sent to the worker and back so a warm batch allocates neither.
#[derive(Debug)]
pub struct BatchBuffers {
    pub indices: Vec<ReadIndex>,
    pub values: Vec<Result<SysfsValue>>,
}

/// One batch's results, positional with the slots asked for.
///
/// Dropping it hands the result buffer back to the device's worker for the next batch.
#[derive(Debug)]
pub struct ReadBatch<'io> {
    values: Vec<Result<SysfsValue>>,
    /// `None` on the inline path and for an empty batch, which have no buffer worth keeping.
    home: Option<&'io RefCell<Vec<Result<SysfsValue>>>>,
}

impl ReadBatch<'_> {
    /// Moves one result out, leaving an empty value behind, which costs no heap the way an error
    /// would. Each position is taken once, so the placeholder is never read; read anyway, it fails
    /// to parse.
    pub fn take(&mut self, index: usize) -> Result<SysfsValue> {
        debug_assert!(index < self.values.len());
        std::mem::replace(&mut self.values[index], Ok(SysfsValue::empty()))
    }

    /// Every result in order, each taken as by `take`.
    pub fn take_all(&mut self) -> impl Iterator<Item = Result<SysfsValue>> + '_ {
        self.values
            .iter_mut()
            .map(|value| std::mem::replace(value, Ok(SysfsValue::empty())))
    }
}

impl Deref for ReadBatch<'_> {
    type Target = [Result<SysfsValue>];

    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

impl Drop for ReadBatch<'_> {
    fn drop(&mut self) {
        let Some(home) = self.home else {
            return;
        };
        // Errors hold heap, so they are freed now rather than when the buffer is next filled.
        self.values.clear();
        home.replace(std::mem::take(&mut self.values));
    }
}

/// The worker thread body: its own descriptor cache, one blocking request at a time, until the
/// last `DeviceIo` handle is dropped and the queue closes.
fn run_worker(mut rx: mpsc::Receiver<Request>) {
    let fds = cc_fs::SysfsFdCache::default();
    while let Some(request) = rx.blocking_recv() {
        serve_one(&fds, request);
    }
    debug!("device IO worker stopped");
}

fn serve_one(fds: &cc_fs::SysfsFdCache, request: Request) {
    match request {
        Request::Read { path, reply } => {
            // Uncached: one-shots are detection probes, labels and pre-write reads, none of
            // which repeat per tick. The table is for the per-tick set alone.
            // A caller that already timed out never reads it. Expected, not an error.
            reply.send(cc_fs::read_sysfs_value_blocking(&path));
        }
        Request::ReadBytes { path, reply } => {
            let _ = reply.send(cc_fs::read_bytes_blocking(&path));
        }
        Request::ReadMany { mut buffers, reply } => {
            buffers.values.clear();
            buffers
                .values
                .extend(buffers.indices.iter().map(|index| fds.read_index(*index)));
            debug_assert_eq!(buffers.values.len(), buffers.indices.len());
            reply.send(Ok(buffers));
        }
        Request::Install { paths, reply } => {
            fds.install(paths);
            let _ = reply.send(Ok(()));
        }
        #[cfg(test)]
        Request::DescriptorCount { reply } => {
            let _ = reply.send(Ok(fds.len()));
        }
        Request::Write { path, data, reply } => {
            let _ = reply.send(cc_fs::write_blocking(&path, &data));
        }
        Request::WriteIndex {
            index,
            value,
            reply,
        } => {
            let mut digits = [0; 3];
            reply.send(fds.write_index(index, decimal_digits(value, &mut digits)));
        }
        Request::ClearDescriptors => fds.clear(),
    }
}

/// Thread names are capped at 15 bytes by the kernel, so the device name is truncated rather than
/// silently rejected.
fn worker_thread_name(device_name: &str) -> String {
    const PREFIX: &str = "ccio-";
    const NAME_MAX_BYTES: usize = 15;
    const _: () = assert!(PREFIX.len() < NAME_MAX_BYTES);
    let mut name = String::with_capacity(NAME_MAX_BYTES);
    name.push_str(PREFIX);
    for ch in device_name.chars() {
        if name.len() + ch.len_utf8() > NAME_MAX_BYTES {
            break;
        }
        name.push(ch);
    }
    debug_assert!(name.len() <= NAME_MAX_BYTES);
    debug_assert!(name.starts_with(PREFIX));
    name
}

fn unreachable_warning(device_name: &str, timeouts: u8) -> String {
    format!(
        "Device {device_name} stopped answering after {timeouts} timed out requests. Its readings \
         and fan control are suspended; retrying every {} seconds.",
        UNREACHABLE_PROBE_INTERVAL.as_secs()
    )
}

/// Whether `err` means the worker never answered, rather than answered with an error.
///
/// The kind alone cannot tell them apart: a driver that fails its own read with `ETIMEDOUT`
/// answered. Callers that must not mistake a stall for a missing attribute ask here.
#[must_use]
pub fn is_unanswered(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<Error>()
            .and_then(Error::get_ref)
            .is_some_and(<dyn std::error::Error + Send + Sync>::is::<Unanswered>)
    })
}

/// The payload of every error that means no answer came: a timeout, an unreachable device, or a
/// worker that is gone. Carried inside the `io::Error`, so its kind and message stay as they were.
#[derive(Debug)]
struct Unanswered(String);

impl Display for Unanswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Unanswered {}

fn unanswered(kind: ErrorKind, message: String) -> anyhow::Error {
    Error::new(kind, Unanswered(message)).into()
}

fn timed_out(
    device_name: &str,
    verb: &'static str,
    what: &dyn Display,
    budget: Duration,
) -> anyhow::Error {
    unanswered(
        ErrorKind::TimedOut,
        format!(
            "device {device_name} did not answer within {} ms {verb} {what}",
            budget.as_millis()
        ),
    )
}

fn unreachable(device_name: &str, what: &dyn Display) -> anyhow::Error {
    unanswered(
        ErrorKind::HostUnreachable,
        format!("device {device_name} is unreachable, skipping {what}"),
    )
}

/// `value` in decimal, written into `digits`, as a sysfs attribute takes a number.
fn decimal_digits(value: u8, digits: &mut [u8; 3]) -> &[u8] {
    let mut start = digits.len();
    let mut rest = value;
    loop {
        start -= 1;
        digits[start] = b'0' + rest % 10;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    debug_assert!(start < digits.len());
    &digits[start..]
}

/// Names a slot in a timeout message without carrying a path across the boundary.
struct SlotLabel(ReadIndex);

impl Display for SlotLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the attribute in slot {}", self.0)
    }
}

/// Names a batch in a timeout message without carrying a path across the boundary.
struct BatchLabel(ReadIndex, usize);

impl Display for BatchLabel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} attribute(s) from slot {}", self.1, self.0)
    }
}

fn worker_gone(device_name: &str) -> anyhow::Error {
    unanswered(
        ErrorKind::BrokenPipe,
        format!("device {device_name} IO worker is gone"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_timeout_from_follows_the_configured_poll_rate() {
        // Goal: the reply timeout scales with the configured poll rate. Method: set a non-default
        // rate and compare against the timeout derived from it.
        let config = Config::init_default_config().unwrap();
        let mut settings = config.get_settings().unwrap();
        settings.poll_rate = 2.5;
        config.set_settings(&settings);
        assert_eq!(reply_timeout_from(&config), reply_timeout_for(2.5));
        assert_ne!(reply_timeout_for(2.5), reply_timeout_for(1.0));
    }

    /// Goal: a write a real worker answers is timed, and one the device never
    /// answered is not. Method: write through a worker, then through a wedged one.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn an_answered_write_is_timed_and_an_unanswered_one_is_not() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pwm1");
            std::fs::write(&path, "0\n").unwrap();
            let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();
            let write_time = io.write_time().unwrap();

            io.write_value(&path, b"64".to_vec()).await.unwrap();
            assert_eq!(write_time.stats_ms().count, 1);

            let (wedged, _rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let wedged_time = wedged.write_time().unwrap();
            assert!(wedged.write_value(&path, b"1".to_vec()).await.is_err());
            assert_eq!(wedged_time.stats_ms().count, 0);
        });
    }

    /// Goal: the descriptor cache is the reason a device thread is cheaper than a pool, but it
    /// lives on the worker where nothing could see it, so the no-leak claim was only ever proven
    /// for `Inline`. Method: batch the same paths twice on a real worker and count its cache.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_worker_holds_its_descriptors_across_batches() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let first = dir.path().join("temp1_input");
            let second = dir.path().join("temp2_input");
            std::fs::write(&first, "41000\n").unwrap();
            std::fs::write(&second, "52000\n").unwrap();
            let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();
            io.install_registry(vec![first, second]).await.unwrap();
            let slots = [0, 1];
            assert_eq!(
                io.descriptor_count().await,
                0,
                "nothing open before the first read"
            );

            io.read_many(slots.iter().copied()).await;
            assert_eq!(io.descriptor_count().await, 2);

            io.read_many(slots.iter().copied()).await;
            assert_eq!(
                io.descriptor_count().await,
                2,
                "a second batch reopened instead of reusing the cache"
            );
        });
    }

    /// Goal: a device already wedged when detection ends cannot take delivery of its read table,
    /// and it must still report timeouts rather than failing every read as unregistered and
    /// looking healthy while it does. Method: install against a worker nobody drains, then batch.
    #[test]
    fn a_wedged_device_still_times_out_when_it_never_took_its_table() {
        crate::rt::test_runtime(async {
            let (io, _rx) = DeviceIo::wedged_for_test(Duration::from_millis(10));
            io.install_registry(vec![PathBuf::from("/sys/class/hwmon/hwmon0/temp1_input")])
                .await
                .expect("install never reports failure, it retries");

            let results = io.read_many([0]).await;

            assert_eq!(results.len(), 1);
            let message = results[0].as_ref().unwrap_err().to_string();
            assert!(
                message.contains("did not answer"),
                "an undelivered table must not turn a wedged device into an unregistered slot, \
                 got: {message}"
            );
            assert!(matches!(io.health(), DeviceHealth::Degraded { .. }));
        });
    }

    // --- pair_with_results: keeping a positional reply aligned ---

    /// Goal: slots are positional, so a channel with no slot must get nothing, not the next
    /// channel's value. The debug assertion in the readers catches a missing slot in tests; this
    /// is what keeps release builds correct.
    ///
    /// Method: gaps at both ends and in the middle, then pair the reply the way the readers do and
    /// check each value lands on its own channel.
    #[test]
    fn an_unslotted_channel_gets_no_result_so_the_reply_stays_aligned() {
        let channels = [None, Some(7), None, Some(3), None];
        let reply = ["value-for-7", "value-for-3"];

        let landed: Vec<Option<&str>> =
            pair_with_results(channels.iter(), |slot| slot.is_some(), reply.into_iter())
                .map(|(_, value)| value)
                .collect();

        assert_eq!(
            landed,
            vec![None, Some("value-for-7"), None, Some("value-for-3"), None],
            "each value must land on the channel that asked for it"
        );
    }

    /// Goal: a per-tick single read through its slot must not build the fallback path, which
    /// costs a heap allocation per read. Method: read once with a slot and once without, counting
    /// how often each builds its path, and check both read the file.
    #[test]
    fn only_an_unslotted_read_builds_its_path() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("temp1_input");
            std::fs::write(&path, "45000\n").unwrap();
            let io = DeviceIo::default();
            io.install_registry(vec![path.clone()]).await.unwrap();
            let built = Cell::new(0);
            let path_for = || {
                built.set(built.get() + 1);
                path.clone()
            };

            let slotted = io.read_one(Some(0), path_for).await.unwrap();
            assert_eq!(built.get(), 0, "a slotted read must not build its path");
            let unslotted = io.read_one(None, path_for).await.unwrap();

            assert_eq!(built.get(), 1);
            assert_eq!(slotted.trimmed_str().unwrap(), "45000");
            assert_eq!(unslotted.trimmed_str().unwrap(), "45000");
        });
    }

    // --- ReadBatch: buffers that come home ---

    /// Plays the worker for one batch: fills every slot and replies, returning where the two
    /// buffers live so a test can tell a reused buffer from a new one.
    async fn serve_one_batch_by_hand(rx: &mut mpsc::Receiver<Request>) -> (usize, usize) {
        let Some(Request::ReadMany { mut buffers, reply }) = rx.recv().await else {
            panic!("expected a batch");
        };
        buffers.values.clear();
        buffers.values.extend(
            buffers
                .indices
                .iter()
                .map(|_| Ok(SysfsValue::from_bytes(b"41000\n"))),
        );
        let addresses = (
            buffers.indices.as_ptr() as usize,
            buffers.values.as_ptr() as usize,
        );
        reply.send(Ok(buffers));
        addresses
    }

    /// Goal: a warm batch must travel in the buffers the last one brought back, which is what
    /// keeps the per-tick read path from allocating. Method: play the worker by hand, note where
    /// each batch's buffers live, and check the second batch arrives in the first one's. Also
    /// check the result buffer is out while a batch is alive and home once it drops.
    #[test]
    fn a_warm_batch_travels_in_the_last_batchs_buffers() {
        crate::rt::test_runtime(async {
            let (io, mut rx) = DeviceIo::wedged_for_test(WORKER_TIMEOUT);
            let worker = worker_of(&io);
            let mut addresses = Vec::with_capacity(2);
            for _ in 0..2 {
                let (batch, served) = futures_util::future::join(
                    io.read_many([0, 1, 2]),
                    serve_one_batch_by_hand(&mut rx),
                )
                .await;
                assert_eq!(batch.len(), 3);
                assert!(batch.iter().all(Result::is_ok));
                assert_eq!(
                    worker.spare_values.borrow().capacity(),
                    0,
                    "the result buffer is with the batch while it lives"
                );
                drop(batch);
                assert!(worker.spare_values.borrow().capacity() >= 3);
                assert!(
                    worker.spare_values.borrow().is_empty(),
                    "results are cleared"
                );
                assert_eq!(
                    worker.batch_replies.spare_count(),
                    1,
                    "the reply channel is kept for the next batch"
                );
                addresses.push(served);
            }
            assert_eq!(
                addresses[0], addresses[1],
                "the second batch must reuse the first one's buffers"
            );
        });
    }

    /// Goal: a batch that times out must not leave the next batch without results; it just
    /// loses the buffers and its reply slot, so a late reply can never reach the next batch.
    /// Method: time a batch out, let its late reply land, then serve the next by hand.
    #[test]
    fn a_batch_after_a_timeout_still_reads() {
        crate::rt::test_runtime(async {
            let (io, mut rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let worker = worker_of(&io);
            let lost = io.read_many([0]).await;
            assert!(lost[0].is_err());
            drop(lost);
            assert_eq!(
                worker.batch_replies.spare_count(),
                0,
                "a timed-out batch orphans its reply slot"
            );
            let Ok(Request::ReadMany { mut buffers, reply }) = rx.try_recv() else {
                panic!("the timed-out batch left its request queued");
            };
            buffers.values.clear();
            buffers.values.push(Ok(SysfsValue::from_bytes(b"99000\n")));
            reply.send(Ok(buffers));

            let (batch, _) =
                futures_util::future::join(io.read_many([0]), serve_one_batch_by_hand(&mut rx))
                    .await;

            assert_eq!(batch.len(), 1);
            assert_eq!(batch[0].as_ref().unwrap().trimmed_str().unwrap(), "41000");
        });
    }

    /// Goal: a warm batch costs the worker thread no heap, so the `ccio-*` threads stop
    /// allocating per tick. Method: serve the same batch twice against real files on the test
    /// thread, and count the second.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_warm_batch_allocates_nothing_on_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = (1..=3)
            .map(|n| dir.path().join(format!("temp{n}_input")))
            .collect();
        for path in &paths {
            std::fs::write(path, "41000\n").unwrap();
        }
        let fds = cc_fs::SysfsFdCache::default();
        fds.install(paths);
        let replies = ReplyPool::default();
        let (reply, reply_rx) = replies.channel();
        let cold = BatchBuffers {
            indices: vec![0, 1, 2],
            values: Vec::new(),
        };
        serve_one(
            &fds,
            Request::ReadMany {
                buffers: cold,
                reply,
            },
        );
        let warm = crate::rt::poll_to_end(reply_rx).0.unwrap().unwrap();
        let (reply, reply_rx) = replies.channel();

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            serve_one(
                &fds,
                Request::ReadMany {
                    buffers: warm,
                    reply,
                },
            );
        });

        assert_eq!(allocations, 0);
        let served = crate::rt::poll_to_end(reply_rx).0.unwrap().unwrap();
        assert_eq!(served.values.len(), 3);
        for value in &served.values {
            assert_eq!(value.as_ref().unwrap().trimmed_str().unwrap(), "41000");
        }
    }

    /// Goal: taking values out of a batch allocates nothing, and a position taken twice still
    /// reads as an error, never as a number. Method: count the allocations of two takes, then
    /// parse what a second take of the same position returns.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn taking_a_batched_result_allocates_nothing() {
        let mut batch = ReadBatch {
            values: vec![
                Ok(SysfsValue::from_bytes(b"1200\n")),
                Ok(SysfsValue::from_bytes(b"128\n")),
            ],
            home: None,
        };

        let ((pwm, rpm), allocations) =
            crate::alloc_count::count_allocations(|| (batch.take(1), batch.take(0)));

        assert_eq!(allocations, 0);
        assert_eq!(pwm.unwrap().parse::<u8>().unwrap(), 128);
        assert_eq!(rpm.unwrap().parse::<u32>().unwrap(), 1200);
        let again = batch.take(0).and_then(|value| value.parse::<u32>());
        assert!(again.is_err());
    }

    // --- HealthState: the rules both workers share ---

    /// Goal: a device is only given up on after the full budget, or one slow read would suspend
    /// a working device. Method: count timeouts up to the threshold and check each verdict.
    #[test]
    fn health_degrades_before_it_gives_up() {
        let state = HealthState::new("gpu0".to_owned());
        assert_eq!(state.health(), DeviceHealth::Healthy);
        for expected in 1..UNREACHABLE_AFTER_TIMEOUTS {
            state.record_timeout(&"read");
            assert_eq!(
                state.health(),
                DeviceHealth::Degraded {
                    consecutive_timeouts: expected
                }
            );
            assert!(state.dispatchable(), "a degraded device still gets work");
        }
        state.record_timeout(&"read");
        assert_eq!(
            state.health(),
            DeviceHealth::Unreachable {
                consecutive_timeouts: UNREACHABLE_AFTER_TIMEOUTS
            }
        );
    }

    /// Goal: an unreachable device must stop being dispatched to, or every tick queues work
    /// nobody drains and pays a timeout to learn what it already knew.
    #[test]
    fn an_unreachable_device_is_not_dispatched_to_until_its_probe() {
        let state = HealthState::new("gpu0".to_owned());
        for _ in 0..UNREACHABLE_AFTER_TIMEOUTS {
            state.record_timeout(&"read");
        }
        assert!(state.dispatchable().not(), "work must not be queued");

        state.force_unreachable_at(UNREACHABLE_AFTER_TIMEOUTS, Instant::now());
        assert!(state.dispatchable(), "the probe is due, let one through");
    }

    /// Goal: a device that answers again must clear completely, so a later blip starts from zero
    /// rather than tipping it straight back to unreachable.
    #[test]
    fn answering_clears_the_whole_history() {
        let state = HealthState::new("gpu0".to_owned());
        for _ in 0..UNREACHABLE_AFTER_TIMEOUTS {
            state.record_timeout(&"read");
        }
        state.record_answered();
        assert_eq!(state.health(), DeviceHealth::Healthy);
        assert!(state.dispatchable());
    }

    /// Short so a wedge test, which always waits it out, finishes quickly.
    const TEST_TIMEOUT: Duration = Duration::from_millis(80);

    /// For real workers, which must never time out. A loaded CI runner can miss 80 ms.
    const WORKER_TIMEOUT: Duration = Duration::from_secs(10);

    fn worker_of(io: &DeviceIo) -> &Rc<Worker> {
        match io {
            DeviceIo::Threaded(worker) => worker,
            DeviceIo::Inline(_) => panic!("expected a threaded DeviceIo"),
        }
    }

    /// Goal: a batch must be positional and per-path, because every caller zips the results back
    /// against the channels that asked for them. A shifted or collapsed result would silently
    /// report one channel's value under another channel's name.
    /// Method: mix readable and missing paths and assert each slot carries its own outcome.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_batch_returns_one_result_per_path_in_order() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let good = dir.path().join("temp1_input");
            let absent = dir.path().join("temp2_input");
            let other = dir.path().join("temp3_input");
            std::fs::write(&good, "41000\n").unwrap();
            std::fs::write(&other, "52000\n").unwrap();

            let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();
            io.install_registry(vec![good.clone(), absent.clone(), other.clone()])
                .await
                .unwrap();
            let results = io.read_many([0, 1, 2]).await;

            assert_eq!(results.len(), 3);
            assert_eq!(results[0].as_ref().unwrap().trimmed_str().unwrap(), "41000");
            let err = results[1].as_ref().unwrap_err();
            assert_eq!(
                err.downcast_ref::<Error>().unwrap().kind(),
                ErrorKind::NotFound,
                "a missing path fails only its own slot"
            );
            assert_eq!(results[2].as_ref().unwrap().trimmed_str().unwrap(), "52000");
        });
    }

    /// Goal: batching is the whole point of `read_many`, so it must cost one message rather than
    /// one per path. Method: drain the queue after a batch and count what was actually sent.
    #[test]
    fn a_batch_costs_one_message_regardless_of_size() {
        crate::rt::test_runtime(async {
            let (io, mut rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let slots: Vec<ReadIndex> = (0..12).collect();

            let results = io.read_many(slots.iter().copied()).await;

            assert_eq!(results.len(), 12, "every slot still gets a result");
            let mut queued = 0;
            while let Ok(request) = rx.try_recv() {
                assert!(matches!(request, Request::ReadMany { .. }));
                queued += 1;
            }
            assert_eq!(queued, 1, "12 paths must cost one message, not 12");
        });
    }

    /// Goal: when the device does not answer at all, every path in the batch has to fail, or a
    /// caller zipping results would read a stale slot as a fresh value.
    #[test]
    fn a_batch_that_times_out_fails_every_path() {
        crate::rt::test_runtime(async {
            let (io, _rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let slots: Vec<ReadIndex> = (0..4).collect();

            let results = io.read_many(slots.iter().copied()).await;

            assert_eq!(results.len(), 4);
            assert!(results.iter().all(Result::is_err), "no slot may look fresh");
        });
    }

    /// Goal: an empty batch must not dispatch. A device with no channels of a given kind calls
    /// this every tick, and a round trip for nothing is exactly the cost batching exists to remove.
    #[test]
    fn an_empty_batch_dispatches_nothing() {
        crate::rt::test_runtime(async {
            let (io, mut rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            assert!(io.read_many(std::iter::empty()).await.is_empty());
            assert!(rx.try_recv().is_err(), "an empty batch must not be sent");
        });
    }

    /// Goal: the inline variant must agree with the threaded one, since tests and any device
    /// without a worker take that path.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn inline_batches_match_the_threaded_results() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let good = dir.path().join("temp1_input");
            std::fs::write(&good, "33000\n").unwrap();
            let absent = dir.path().join("nope_input");
            let inline_io = DeviceIo::default();
            inline_io
                .install_registry(vec![good.clone(), absent.clone()])
                .await
                .unwrap();
            let inline = inline_io.read_many([0, 1]).await;
            let threaded_io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();
            threaded_io
                .install_registry(vec![good, absent])
                .await
                .unwrap();
            let threaded = threaded_io.read_many([0, 1]).await;

            assert_eq!(inline.len(), threaded.len());
            assert_eq!(
                inline[0].as_ref().unwrap().trimmed_str().unwrap(),
                threaded[0].as_ref().unwrap().trimmed_str().unwrap()
            );
            assert!(inline[1].is_err());
            assert!(threaded[1].is_err());
        });
    }

    /// Goal: thread names must fit the kernel's 15-byte cap, whatever the device is called.
    /// Method: check a short name is kept whole (positive space) and an over-long one is truncated
    /// rather than rejected (negative space), with the prefix intact in both.
    #[test]
    fn worker_thread_name_fits_the_kernel_limit() {
        let short = worker_thread_name("octo");
        assert_eq!(short, "ccio-octo");
        assert!(short.len() <= 15);

        let long = worker_thread_name("a-very-long-hwmon-device-name");
        assert!(long.len() <= 15, "got {} bytes: {long}", long.len());
        assert!(long.starts_with("ccio-"));
        assert_ne!(long, "ccio-a-very-long-hwmon-device-name");

        // Multi-byte characters must not be split across the boundary.
        let wide = worker_thread_name("日本語のデバイス名");
        assert!(wide.len() <= 15, "got {} bytes: {wide}", wide.len());
        assert!(std::str::from_utf8(wide.as_bytes()).is_ok());
    }

    /// Goal: the inline variant must behave exactly as the historical path did, since every test
    /// in the daemon and every non-isolated device relies on it. Method: read a real file through
    /// `DeviceIo::default()` and compare with the expected contents.
    #[test]
    fn inline_reads_the_file_contents() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("temp1_input");
            std::fs::write(&path, "45000\n").unwrap();

            let io = DeviceIo::default();
            assert!(matches!(io, DeviceIo::Inline(_)));
            let value = io.read_value(&path).await.unwrap();
            assert_eq!(value.trimmed_str().unwrap(), "45000");
            assert_eq!(io.health(), DeviceHealth::Healthy);
            assert!(io.is_unreachable().not());
        });
    }

    /// Goal: the inline path reads on the runtime thread, so it must give other tasks a turn
    /// between reads rather than hold the thread for a whole batch. Method: poll a three-slot
    /// batch with a no-op waker and count the polls: one yield per read, then the result.
    #[test]
    fn an_inline_batch_yields_after_each_read() {
        let dir = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = (1..=3)
            .map(|n| dir.path().join(format!("temp{n}_input")))
            .collect();
        for path in &paths {
            std::fs::write(path, "41000\n").unwrap();
        }
        let io = DeviceIo::default();
        let (installed, _) = crate::rt::poll_to_end(io.install_registry(paths));
        installed.unwrap();

        let (values, polls) = crate::rt::poll_to_end(io.read_many([0, 1, 2]));

        assert_eq!(values.len(), 3);
        assert!(values.iter().all(Result::is_ok));
        assert_eq!(polls, 4, "three reads must yield three times, then finish");
    }

    /// Goal: a real worker thread must return the same bytes the inline path would, so isolating a
    /// device changes only where the read runs. Method: start a worker, read a file written from
    /// the test thread, and read it again after a rewrite to prove the descriptor stays live.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn threaded_reads_the_file_contents() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("fan1_input");
            let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();

            for expected in ["1200", "0", "2400"] {
                std::fs::write(&path, format!("{expected}\n")).unwrap();
                let value = io.read_value(&path).await.unwrap();
                assert_eq!(value.trimmed_str().unwrap(), expected);
            }
            assert_eq!(io.health(), DeviceHealth::Healthy);
        });
    }

    /// Goal: writes must cross the thread boundary too, because the failsafe's job is to write to
    /// healthy devices while another is wedged. Method: write through a worker and read the file
    /// back from the test thread.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn threaded_writes_the_file_contents() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("pwm1");
            std::fs::write(&path, "0\n").unwrap();

            let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();
            io.write_value(&path, b"128".to_vec()).await.unwrap();

            let written = std::fs::read_to_string(&path).unwrap();
            assert_eq!(written, "128");
            assert_eq!(io.health(), DeviceHealth::Healthy);
        });
    }

    /// Goal: a duty written through a slot reaches the file the slot was registered with, and
    /// only an unslotted write builds its path. Method: register two files on a real worker,
    /// write each way, and read both back.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_slotted_write_reaches_its_registered_file() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let slotted = dir.path().join("pwm1");
            let unslotted = dir.path().join("pwm2");
            std::fs::write(&slotted, "0\n").unwrap();
            std::fs::write(&unslotted, "0\n").unwrap();
            let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();
            io.install_registry(vec![slotted.clone()]).await.unwrap();

            io.write_one(Some(0), 128, || panic!("a slotted write builds no path"))
                .await
                .unwrap();
            io.write_one(None, 7, || unslotted.clone()).await.unwrap();

            assert_eq!(std::fs::read_to_string(&slotted).unwrap(), "128");
            assert_eq!(std::fs::read_to_string(&unslotted).unwrap(), "7");
            assert_eq!(io.health(), DeviceHealth::Healthy);
        });
    }

    /// Goal: a write through a slot the table does not have fails, and touches no file.
    /// Method: write through slot 1 of a one-entry table.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_write_through_an_unregistered_slot_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pwm1");
        std::fs::write(&path, "0\n").unwrap();
        let fds = cc_fs::SysfsFdCache::default();
        fds.install(vec![path.clone()]);

        let written = fds.write_index(1, b"128");

        assert!(written.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "0\n");
    }

    /// Goal: a slotted write costs the worker thread no heap. Method: serve one write against a
    /// real file on the test thread, then count a second.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_slotted_write_allocates_nothing_on_the_worker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pwm1");
        std::fs::write(&path, "0\n").unwrap();
        let fds = cc_fs::SysfsFdCache::default();
        fds.install(vec![path.clone()]);
        let replies = ReplyPool::default();
        let (reply, reply_rx) = replies.channel();
        serve_one(
            &fds,
            Request::WriteIndex {
                index: 0,
                value: 64,
                reply,
            },
        );
        crate::rt::poll_to_end(reply_rx).0.unwrap().unwrap();
        let (reply, reply_rx) = replies.channel();

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            serve_one(
                &fds,
                Request::WriteIndex {
                    index: 0,
                    value: 255,
                    reply,
                },
            );
        });

        assert_eq!(allocations, 0);
        crate::rt::poll_to_end(reply_rx).0.unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "255");
    }

    /// Goal: a value is written as the decimal a sysfs attribute parses, at every width.
    /// Method: format the bounds and a value of each digit count.
    #[test]
    fn a_value_is_written_in_decimal() {
        let mut digits = [0; 3];
        for (value, expected) in [(0, "0"), (7, "7"), (42, "42"), (128, "128"), (255, "255")] {
            assert_eq!(decimal_digits(value, &mut digits), expected.as_bytes());
        }
    }

    /// Goal: whole-attribute reads cross the thread boundary unchanged, past the 64 bytes of a
    /// `SysfsValue`, so moving a label or `uevent` read onto the worker changes only where it runs.
    /// Method: read a multi-line text file and a binary file through a real worker and inline, and
    /// compare both with what was written.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn threaded_whole_attribute_reads_match_inline() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let uevent =
                "OF_NAME=fan\nOF_FULLNAME=/soc/fan\nOF_COMPATIBLE_0=pwm-fan\nMODALIAS=of\n";
            assert!(uevent.len() > cc_fs::SYSFS_VALUE_MAX_BYTES);
            let text = dir.path().join("uevent");
            std::fs::write(&text, uevent).unwrap();
            let binary = dir.path().join("vpd_pg80");
            std::fs::write(&binary, [0x80, 0x00, 0x01, b'S']).unwrap();
            let threaded = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();

            for io in [&threaded, &DeviceIo::default()] {
                assert_eq!(io.read_text(&text).await.unwrap(), uevent);
                assert_eq!(
                    io.read_bytes(&binary).await.unwrap(),
                    [0x80, 0x00, 0x01, b'S']
                );
                assert!(io.read_text(&binary).await.is_err());
            }
            assert_eq!(threaded.health(), DeviceHealth::Healthy);
        });
    }

    /// Goal: a caller can tell a worker that never answered from a driver that answered with an
    /// error, its own `ETIMEDOUT` included, without changing what either error says. Method: time
    /// out, gate and lose a wedged worker, and compare with answered errors of every kind.
    #[test]
    fn only_a_missing_answer_reads_as_unanswered() {
        crate::rt::test_runtime(async {
            let path = Path::new("/sys/class/hwmon/hwmon0/temp1_input");
            let (io, _rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let timed_out = io.read_text(path).await.unwrap_err();
            worker_of(&io).state.force_unreachable_at(
                UNREACHABLE_AFTER_TIMEOUTS,
                Instant::now() + UNREACHABLE_PROBE_INTERVAL,
            );
            let gated = io.read_value(path).await.unwrap_err();
            let (gone_io, gone_rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            drop(gone_rx);
            let gone = gone_io.read_bytes(path).await.unwrap_err();

            for err in [&timed_out, &gated, &gone] {
                assert!(is_unanswered(err), "{err}");
            }
            assert!(timed_out.to_string().contains("did not answer within"));
            let driver_timeout = anyhow::Error::from(Error::from(ErrorKind::TimedOut));
            let dir = tempfile::tempdir().unwrap();
            let missing = DeviceIo::default()
                .read_text(&dir.path().join("temp1_label"))
                .await
                .unwrap_err();
            let wrapped = gone.context("reading a label");
            assert!(is_unanswered(&driver_timeout).not());
            assert!(is_unanswered(&missing).not());
            assert!(is_unanswered(&wrapped), "context must not hide it");
        });
    }

    /// Goal: a worker's liveness outlives its handle and follows its thread alone, so an owner
    /// can drop a stalled worker and still tell when its thread is gone. Method: drop the handle
    /// of a wedged worker, then the token standing in for its thread; and ask an inline one.
    #[test]
    fn liveness_follows_the_thread_not_the_handle() {
        let (io, _rx, running) = DeviceIo::wedged_running_for_test(TEST_TIMEOUT);
        let liveness = io.liveness().unwrap();
        assert!(liveness.is_running());

        drop(io);
        assert!(liveness.is_running(), "a parked thread outlives its handle");
        drop(running);

        assert!(liveness.is_running().not());
        assert!(DeviceIo::default().liveness().is_none());
    }

    /// Goal: a real worker's thread ends once its last handle is dropped and it is idle, and its
    /// liveness says so. Method: start a worker, drop it, and wait a bounded time for the thread.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn an_idle_worker_exits_once_its_last_handle_drops() {
        let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();
        let liveness = io.liveness().unwrap();
        assert!(liveness.is_running());

        drop(io);
        let deadline = Instant::now() + Duration::from_secs(5);
        while liveness.is_running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }

        assert!(
            liveness.is_running().not(),
            "the worker thread did not exit"
        );
    }

    /// Goal: a device that answers with an error is alive, and must not be counted as wedged.
    /// Otherwise a board full of unreadable attributes would mark its device unreachable. Method:
    /// read a missing file through a real worker and assert the error surfaces while health does
    /// not move.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn an_io_error_does_not_count_against_health() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();

            let result = io.read_value(&dir.path().join("absent_input")).await;
            assert!(result.is_err());
            let err = result.unwrap_err();
            let io_err = err.downcast_ref::<Error>().unwrap();
            assert_eq!(io_err.kind(), ErrorKind::NotFound);
            assert_eq!(io.health(), DeviceHealth::Healthy);
        });
    }

    /// Goal: a read that never comes back must return control to the caller, which is the entire
    /// point of the work. Method: dispatch to a queue nobody drains and assert the call returns a
    /// timeout inside a bounded wall-clock window, and that the device is recorded as degraded.
    #[test]
    fn a_wedged_device_times_out_instead_of_blocking() {
        crate::rt::test_runtime(async {
            let (io, _rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            assert_eq!(io.health(), DeviceHealth::Healthy);

            let started = Instant::now();
            let result = io
                .read_value(Path::new("/sys/class/hwmon/hwmon0/temp1_input"))
                .await;
            let elapsed = started.elapsed();

            assert!(result.is_err());
            let err = result.unwrap_err();
            let io_err = err.downcast_ref::<Error>().unwrap();
            assert_eq!(io_err.kind(), ErrorKind::TimedOut);
            // Lower bound only: an upper bound would flake on a busy build host.
            assert!(elapsed >= TEST_TIMEOUT, "returned after {elapsed:?}");
            assert_eq!(
                io.health(),
                DeviceHealth::Degraded {
                    consecutive_timeouts: 1
                }
            );
        });
    }

    /// Goal: writes and control requests count toward the threshold too, so the warning must not
    /// call every timeout a read. Method: render the warning and check its wording.
    #[test]
    fn the_unreachable_warning_counts_requests_not_reads() {
        let warning = unreachable_warning("gpu0", UNREACHABLE_AFTER_TIMEOUTS);
        assert!(
            warning.contains(&format!("{UNREACHABLE_AFTER_TIMEOUTS} timed out requests")),
            "got: {warning}"
        );
        assert!(warning.contains("reads").not(), "got: {warning}");
    }

    /// Goal: a timeout message must name the operation that stalled, so a wedged fan write is not
    /// reported as a read. Method: time out a read and a write and check each message's verb.
    #[test]
    fn a_timeout_names_the_operation_that_stalled() {
        crate::rt::test_runtime(async {
            let (io, _rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let path = Path::new("/sys/class/hwmon/hwmon0/pwm1");

            let read = io.read_value(path).await.unwrap_err().to_string();
            assert!(read.contains("ms reading /sys"), "got: {read}");

            let write = io
                .write_value(path, b"128".to_vec())
                .await
                .unwrap_err()
                .to_string();
            assert!(write.contains("ms writing /sys"), "got: {write}");
        });
    }

    /// Goal: a device that stays wedged must leave the per-tick rotation, or every tick pays a
    /// full timeout to learn what the last one already knew, and the queue grows without bound.
    /// Method: time out exactly the threshold number of times, then assert the next dispatch is
    /// refused immediately rather than after another timeout.
    #[test]
    fn a_wedged_device_becomes_unreachable_and_stops_dispatching() {
        crate::rt::test_runtime(async {
            let (io, _rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let path = Path::new("/sys/class/hwmon/hwmon0/temp1_input");

            for _ in 0..UNREACHABLE_AFTER_TIMEOUTS {
                assert!(io.read_value(path).await.is_err());
            }
            assert_eq!(
                io.health(),
                DeviceHealth::Unreachable {
                    consecutive_timeouts: UNREACHABLE_AFTER_TIMEOUTS
                }
            );
            assert!(io.is_unreachable());

            // Only the gate returns HostUnreachable, and it does so before dispatching, so this
            // proves no timeout was paid without an upper-bound timing check.
            let result = io.read_value(path).await;
            assert!(result.is_err());
            let err = result.unwrap_err();
            let io_err = err.downcast_ref::<Error>().unwrap();
            assert_eq!(io_err.kind(), ErrorKind::HostUnreachable);
        });
    }

    /// Goal: leaving the warnings to the owner must change only who logs, never the health rules
    /// the owner reads back. Method: wedge a worker that leaves its announcements to the owner,
    /// time it out to the threshold and check it went unreachable as any other does.
    #[test]
    fn an_owner_announced_device_keeps_the_health_rules() {
        crate::rt::test_runtime(async {
            let (io, _rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let io = io.owner_announces_health();
            assert!(worker_of(&io).state.announces.get().not());
            let path = Path::new("/sys/class/hwmon/hwmon0/temp1_input");

            for _ in 0..UNREACHABLE_AFTER_TIMEOUTS {
                assert!(io.read_value(path).await.is_err());
            }

            assert_eq!(
                io.health(),
                DeviceHealth::Unreachable {
                    consecutive_timeouts: UNREACHABLE_AFTER_TIMEOUTS
                }
            );
            let inline = DeviceIo::default().owner_announces_health();
            assert!(matches!(inline, DeviceIo::Inline(_)));
        });
    }

    /// Goal: the queue must not grow while a device is unreachable, which is what bounds memory
    /// for a device that never comes back. Method: wedge the device past the threshold, then
    /// dispatch many more times and assert nothing further was enqueued.
    #[test]
    fn an_unreachable_device_enqueues_nothing_further() {
        crate::rt::test_runtime(async {
            let (io, mut rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let path = Path::new("/sys/class/hwmon/hwmon0/temp1_input");

            for _ in 0..UNREACHABLE_AFTER_TIMEOUTS {
                let _ = io.read_value(path).await;
            }
            let queued_at_threshold = drain(&mut rx);
            assert_eq!(queued_at_threshold, usize::from(UNREACHABLE_AFTER_TIMEOUTS));

            for _ in 0..50 {
                let _ = io.read_value(path).await;
            }
            assert_eq!(drain(&mut rx), 0, "unreachable device still queued work");
        });
    }

    /// Goal: a device that recovers must come back without a daemon restart, so the unreachable
    /// state has to be a pause and not a death sentence. Method: mark a real worker unreachable
    /// with its probe already due, then read a real file and assert health resets.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn an_unreachable_device_recovers_on_its_next_probe() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("temp1_input");
            std::fs::write(&path, "41000\n").unwrap();

            let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();
            let worker = worker_of(&io);
            worker
                .state
                .force_unreachable_at(UNREACHABLE_AFTER_TIMEOUTS, Instant::now());
            assert_eq!(
                io.health(),
                DeviceHealth::Unreachable {
                    consecutive_timeouts: UNREACHABLE_AFTER_TIMEOUTS
                }
            );

            let value = io.read_value(&path).await.unwrap();
            assert_eq!(value.trimmed_str().unwrap(), "41000");
            assert_eq!(io.health(), DeviceHealth::Healthy);
            assert!(io.is_unreachable().not());
        });
    }

    /// Goal: a probe that is not yet due must not dispatch, or the backoff does nothing. Method:
    /// mark the device unreachable with a probe well in the future and assert the gate holds.
    #[test]
    fn an_unreachable_device_waits_for_its_probe_interval() {
        crate::rt::test_runtime(async {
            let (io, mut rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            let worker = worker_of(&io);
            worker.state.force_unreachable_at(
                UNREACHABLE_AFTER_TIMEOUTS,
                Instant::now() + UNREACHABLE_PROBE_INTERVAL,
            );

            let result = io
                .read_value(Path::new("/sys/class/hwmon/hwmon0/temp1_input"))
                .await;
            assert!(result.is_err());
            assert_eq!(drain(&mut rx), 0);
            assert_eq!(
                io.health(),
                DeviceHealth::Unreachable {
                    consecutive_timeouts: UNREACHABLE_AFTER_TIMEOUTS
                }
            );
        });
    }

    /// Goal: a dead worker must be distinguishable from a slow one, and must not take a full
    /// timeout to report. Method: drop the receiver so the channel closes, then dispatch.
    #[test]
    fn a_gone_worker_reports_immediately() {
        crate::rt::test_runtime(async {
            let (io, rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            drop(rx);

            let result = io
                .read_value(Path::new("/sys/class/hwmon/hwmon0/temp1_input"))
                .await;

            // Waiting out the budget would have returned TimedOut, so BrokenPipe proves it did
            // not wait, without an upper-bound timing check.
            assert!(result.is_err());
            let err = result.unwrap_err();
            let io_err = err.downcast_ref::<Error>().unwrap();
            assert_eq!(io_err.kind(), ErrorKind::BrokenPipe);
        });
    }

    /// Goal: clearing descriptors must be safe on both variants and on a wedged device, because
    /// suspend calls it without knowing a device's state. Method: call it on each and assert no
    /// panic and no health change.
    #[test]
    fn clearing_descriptors_is_harmless() {
        crate::rt::test_runtime(async {
            DeviceIo::default().clear_descriptors();

            let io = DeviceIo::threaded("testdev", WORKER_TIMEOUT).unwrap();
            io.clear_descriptors();
            assert_eq!(io.health(), DeviceHealth::Healthy);

            let (wedged, _rx) = DeviceIo::wedged_for_test(TEST_TIMEOUT);
            wedged.clear_descriptors();
            assert_eq!(wedged.health(), DeviceHealth::Healthy);
        });
    }

    /// Goal: the recorder must answer writes and keep every one in order, repeats included,
    /// since that is what a file-backed test cannot see. Method: write the same path twice and
    /// another once through the recorder, then compare the record, and check a read is refused.
    #[test]
    fn a_recording_device_keeps_every_write_in_order() {
        crate::rt::test_runtime(async {
            let (io, mut recorder) = DeviceIo::recording_for_test();
            let first = Path::new("/sys/fake/fan_curve");
            let second = Path::new("/sys/fake/fan_zero_rpm_enable");

            let written = recorder
                .serve(async {
                    io.write_value(first, b"0 25 20\n".to_vec()).await?;
                    io.write_value(second, b"0\n".to_vec()).await?;
                    io.write_value(first, b"c\n".to_vec()).await
                })
                .await;
            let read = recorder.serve(io.read_value(first)).await;

            assert!(written.is_ok(), "{written:?}");
            assert_eq!(
                recorder.writes(),
                [
                    (first.to_path_buf(), "0 25 20\n".to_owned()),
                    (second.to_path_buf(), "0\n".to_owned()),
                    (first.to_path_buf(), "c\n".to_owned()),
                ]
            );
            assert!(read.is_err(), "reads are not answered");
        });
    }

    /// Count and discard whatever is sitting in a worker's queue.
    fn drain(rx: &mut mpsc::Receiver<Request>) -> usize {
        let mut count = 0;
        while rx.try_recv().is_ok() {
            count += 1;
        }
        count
    }
}

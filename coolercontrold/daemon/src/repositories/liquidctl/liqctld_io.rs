// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! liqctld requests, isolated on threads of their own.
//!
//! One worker thread and one connection per liquidctl device, so the main thread does no socket
//! IO and a request stalled inside liqctld parks only its own device's thread. Health follows the
//! rules of a sysfs device: enough timeouts in a row take a device out of rotation until its next
//! probe. A control thread serves the calls that belong to no device.
use std::cell::RefCell;
use std::future::Future;
use std::io::{Error, ErrorKind};
use std::ops::Not;
use std::rc::Rc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use log::{debug, trace};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::Serialize;
use tokio::sync::{mpsc, oneshot};

use crate::affinity;
use crate::device::TimeStats;
#[cfg(test)]
use crate::repositories::hwmon::device_io::DeviceHealth;
use crate::repositories::hwmon::device_io::{HealthState, QUEUE_DEPTH};
use crate::repositories::liquidctl::liqctld_http::{
    Endpoint, LiqctldHttp, Method, LIQCTLD_RESPONSE_TIMEOUT,
};
use crate::repositories::liquidctl::liqctld_schema::{
    parse_status_into, ColorRequest, ControlModeRequest, DeviceResponse, DevicesResponse,
    FixedSpeedRequest, InitializeRequest, LCStatus, ScreenRequest, SpeedProfileRequest,
    StatusResponse,
};
use crate::rt;
use crate::rt::reply::{ReplyPool, ReplySender};

/// Matches the socket timeout, which covers liquidctl's own 9.5 s job timeout.
const COMMAND_TIMEOUT: Duration = LIQCTLD_RESPONSE_TIMEOUT;
/// A worker runs one blocking loop, and liqctld's replies nest a few levels deep at most, so the
/// default 8 MiB is wasted address space once there is one per device.
const WORKER_STACK_BYTES: usize = 256 * 1024;
const THREAD_NAME_PREFIX: &str = "ccliq-";
const CONTROL_THREAD_NAME: &str = "ccliq-ctl";
/// The kernel caps thread names at 15 bytes, and a `u8` id adds at most 3.
const _: () = assert!(THREAD_NAME_PREFIX.len() + 3 <= 15);
const _: () = assert!(CONTROL_THREAD_NAME.len() <= 15);
const NO_BODY: Option<&()> = None;
/// Channel names a device keeps for its fixed-speed requests. Past it a request copies its own.
const CHANNEL_NAMES_MAX: usize = 32;

type Reply<T> = oneshot::Sender<Result<T>>;

trait ReplyTo<T> {
    fn is_closed(&self) -> bool;
    /// A caller that already timed out never reads it. Expected, not an error.
    fn send(self, result: Result<T>);
}

impl<T> ReplyTo<T> for Reply<T> {
    fn is_closed(&self) -> bool {
        oneshot::Sender::is_closed(self)
    }

    fn send(self, result: Result<T>) {
        let _ = oneshot::Sender::send(self, result);
    }
}

impl<T> ReplyTo<T> for ReplySender<Result<T>> {
    fn is_closed(&self) -> bool {
        ReplySender::is_closed(self)
    }

    fn send(self, result: Result<T>) {
        ReplySender::send(self, result);
    }
}

/// Every payload is plain data, so the thread boundary needs no shared ownership and no lock.
#[derive(Debug)]
pub enum Request {
    /// `recycled` is last tick's lines, which the reply is parsed into.
    Status {
        recycled: LCStatus,
        reply: ReplySender<Result<StatusResponse>>,
    },
    Initialize {
        body: InitializeRequest,
        reply: Reply<StatusResponse>,
    },
    Legacy690 {
        reply: Reply<DeviceResponse>,
    },
    Reconnect {
        reply: Reply<()>,
    },
    DirectAccess {
        reply: Reply<()>,
    },
    FixedSpeed {
        body: FixedSpeedRequest,
        reply: ReplySender<Result<()>>,
    },
    SpeedProfile {
        body: SpeedProfileRequest,
        reply: Reply<()>,
    },
    ControlMode {
        body: ControlModeRequest,
        reply: Reply<()>,
    },
    Color {
        body: ColorRequest,
        reply: Reply<()>,
    },
    Screen {
        body: ScreenRequest,
        reply: Reply<()>,
    },
    /// Closes the connection, for when the service behind it is gone.
    Disconnect,
}

#[derive(Debug)]
pub enum ControlRequest {
    Handshake { reply: Reply<()> },
    Devices { reply: Reply<DevicesResponse> },
    Scan { reply: Reply<DevicesResponse> },
    Quit { reply: Reply<()> },
    Disconnect,
}

trait Job {
    /// A request whose caller stopped waiting is not sent at all.
    fn is_abandoned(&self) -> bool;
}

impl Job for Request {
    fn is_abandoned(&self) -> bool {
        match self {
            Self::Status { reply, .. } => reply.is_closed(),
            Self::Initialize { reply, .. } => reply.is_closed(),
            Self::Legacy690 { reply } => reply.is_closed(),
            Self::FixedSpeed { reply, .. } => reply.is_closed(),
            Self::Reconnect { reply }
            | Self::DirectAccess { reply }
            | Self::SpeedProfile { reply, .. }
            | Self::ControlMode { reply, .. }
            | Self::Color { reply, .. }
            | Self::Screen { reply, .. } => reply.is_closed(),
            Self::Disconnect => false,
        }
    }
}

impl Job for ControlRequest {
    fn is_abandoned(&self) -> bool {
        match self {
            Self::Handshake { reply } | Self::Quit { reply } => reply.is_closed(),
            Self::Devices { reply } | Self::Scan { reply } => reply.is_closed(),
            Self::Disconnect => false,
        }
    }
}

pub struct LiqctldIo {
    tx: mpsc::Sender<Request>,
    status_timeout: Duration,
    state: HealthState,
    /// Kept so a warm status allocates nothing.
    status_replies: ReplyPool<Result<StatusResponse>>,
    /// Kept so a warm duty write allocates nothing.
    fixed_speed_replies: ReplyPool<Result<()>>,
    /// The device's channel names, each copied once, on its first duty write.
    channel_names: RefCell<Vec<Arc<str>>>,
    write_time: Rc<TimeStats>,
}

impl LiqctldIo {
    /// # Errors
    ///
    /// When the OS refuses the thread.
    pub fn spawn(
        device_index: u8,
        device_name: String,
        endpoint: Endpoint,
        status_timeout: Duration,
    ) -> Result<Self> {
        debug_assert!(status_timeout > Duration::ZERO);
        let (tx, rx) = mpsc::channel::<Request>(QUEUE_DEPTH);
        let mut http = LiqctldHttp::new(endpoint);
        start_worker_thread(format!("{THREAD_NAME_PREFIX}{device_index}"), move || {
            run_loop(rx, |request| serve_device(&mut http, device_index, request));
        })?;
        Ok(Self {
            tx,
            status_timeout,
            state: HealthState::new(device_name),
            status_replies: ReplyPool::default(),
            fixed_speed_replies: ReplyPool::default(),
            channel_names: RefCell::new(Vec::new()),
            write_time: Rc::default(),
        })
    }

    pub async fn status(&self, recycled: LCStatus) -> Result<StatusResponse> {
        self.dispatch(
            "status",
            self.status_timeout,
            || self.status_replies.channel(),
            |reply| Request::Status { recycled, reply },
        )
        .await
    }

    pub async fn initialize(&self, pump_mode: Option<String>) -> Result<StatusResponse> {
        let body = InitializeRequest { pump_mode };
        self.dispatch("initialize", COMMAND_TIMEOUT, oneshot::channel, |reply| {
            Request::Initialize { body, reply }
        })
        .await
    }

    /// Sets the device to legacy 690 mode (old Krakens and the EVGA CLC).
    pub async fn put_legacy690(&self) -> Result<DeviceResponse> {
        self.dispatch("legacy690", COMMAND_TIMEOUT, oneshot::channel, |reply| {
            Request::Legacy690 { reply }
        })
        .await
    }

    /// Releases and re-opens the device's USB handle, leaving the others alone.
    ///
    /// Does to a single device what restarting liqctld does to every device, and keeps the driver
    /// object, so a legacy690 flip and a forced direct access survive it. The device still has to
    /// be re-initialized afterwards.
    pub async fn put_reconnect(&self) -> Result<()> {
        self.dispatch("reconnect", COMMAND_TIMEOUT, oneshot::channel, |reply| {
            Request::Reconnect { reply }
        })
        .await
    }

    /// Forces direct access, before the device is initialized.
    pub async fn put_direct_access(&self) -> Result<()> {
        self.dispatch(
            "direct access",
            COMMAND_TIMEOUT,
            oneshot::channel,
            |reply| Request::DirectAccess { reply },
        )
        .await
    }

    /// Once warm it allocates nothing: the channel name is shared, and the reply channel is a
    /// recycled one.
    pub async fn put_fixed_speed(&self, channel_name: &str, duty: u8) -> Result<()> {
        debug_assert!(duty <= 100);
        let body = FixedSpeedRequest {
            channel: self.shared_channel_name(channel_name),
            duty,
        };
        self.timed_write(self.dispatch(
            "fixed speed",
            COMMAND_TIMEOUT,
            || self.fixed_speed_replies.channel(),
            |reply| Request::FixedSpeed { body, reply },
        ))
        .await
    }

    /// A failed write is not timed: it only says how long the daemon waited.
    async fn timed_write(&self, write: impl Future<Output = Result<()>>) -> Result<()> {
        let write_started = Instant::now();
        let result = write.await;
        if result.is_ok() {
            self.write_time.record(write_started.elapsed());
        }
        result
    }

    pub fn write_time(&self) -> Rc<TimeStats> {
        Rc::clone(&self.write_time)
    }

    fn shared_channel_name(&self, channel_name: &str) -> Arc<str> {
        let mut channel_names = self.channel_names.borrow_mut();
        if let Some(shared) = channel_names
            .iter()
            .find(|shared| shared.as_ref() == channel_name)
        {
            return Arc::clone(shared);
        }
        let shared: Arc<str> = Arc::from(channel_name);
        if channel_names.len() < CHANNEL_NAMES_MAX {
            channel_names.push(Arc::clone(&shared));
        }
        debug_assert!(channel_names.len() <= CHANNEL_NAMES_MAX);
        shared
    }

    pub async fn put_speed_profile(
        &self,
        channel_name: &str,
        profile: &[(f64, u8)],
        temperature_sensor: Option<u8>,
    ) -> Result<()> {
        let body = SpeedProfileRequest {
            channel: channel_name.to_owned(),
            profile: profile.to_vec(),
            temperature_sensor,
        };
        self.timed_write(self.dispatch(
            "speed profile",
            COMMAND_TIMEOUT,
            oneshot::channel,
            |reply| Request::SpeedProfile { body, reply },
        ))
        .await
    }

    pub async fn put_control_mode(&self, channel_name: &str, control_mode: &str) -> Result<()> {
        let body = ControlModeRequest {
            channel: channel_name.to_owned(),
            desired_state: control_mode.to_owned(),
        };
        self.timed_write(self.dispatch(
            "control mode",
            COMMAND_TIMEOUT,
            oneshot::channel,
            |reply| Request::ControlMode { body, reply },
        ))
        .await
    }

    pub async fn put_color(&self, body: ColorRequest) -> Result<()> {
        self.timed_write(
            self.dispatch("color", COMMAND_TIMEOUT, oneshot::channel, |reply| {
                Request::Color { body, reply }
            }),
        )
        .await
    }

    /// `mode` is one of "gif", "static", "orientation", "brightness" or a liquid mode.
    pub async fn put_screen(
        &self,
        channel_name: &str,
        mode: &str,
        value: Option<String>,
    ) -> Result<()> {
        let body = ScreenRequest {
            channel: channel_name.to_owned(),
            mode: mode.to_owned(),
            value,
        };
        self.timed_write(
            self.dispatch("screen", COMMAND_TIMEOUT, oneshot::channel, |reply| {
                Request::Screen { body, reply }
            }),
        )
        .await
    }

    /// Closes the worker's connection, so it reconnects on its next request.
    ///
    /// Best effort: a worker stuck in a read acts on it once the read returns.
    pub fn disconnect(&self) {
        if self.tx.try_send(Request::Disconnect).is_err() {
            debug!(
                "could not disconnect liquidctl device {}: worker busy or gone",
                self.state.device_name()
            );
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn health(&self) -> DeviceHealth {
        self.state.health()
    }

    /// Puts the device out of rotation with its probe not yet due.
    #[cfg(test)]
    pub fn force_unreachable(&self) {
        let probe_after = std::time::Instant::now() + Duration::from_secs(3600);
        self.state.force_unreachable_at(
            crate::repositories::hwmon::device_io::UNREACHABLE_AFTER_TIMEOUTS,
            probe_after,
        );
    }

    /// Clears the device's timeout count and probe gate, for when the service behind it was
    /// restarted.
    pub fn reset_health(&self) {
        self.state.reset();
    }

    #[cfg(test)]
    pub fn record_timeout(&self) {
        self.state.record_timeout(&"test");
    }

    pub fn rename(&mut self, device_name: String) {
        self.state.rename(device_name);
    }

    /// Only a timeout counts against the device's health. An error coming back means liqctld
    /// answered, which says nothing about whether the device is wedged.
    ///
    /// `channel` makes the reply channel, and is called only once the request will be sent.
    async fn dispatch<T, Tx, Rx, E>(
        &self,
        what: &'static str,
        budget: Duration,
        channel: impl FnOnce() -> (Tx, Rx),
        make_request: impl FnOnce(Tx) -> Request,
    ) -> Result<T>
    where
        Rx: Future<Output = std::result::Result<Result<T>, E>>,
    {
        debug_assert!(what.is_empty().not());
        debug_assert!(budget > Duration::ZERO);
        // Refuse to queue for a device that is not answering until its next probe is due, or
        // every tick queues a request nobody serves and pays a full timeout to learn that.
        if self.state.dispatchable().not() {
            return Err(unreachable(self.state.device_name(), what));
        }
        let (reply_tx, reply_rx) = channel();
        let gone = || worker_gone(self.state.device_name());
        let request = make_request(reply_tx);
        let Some(result) = round_trip(&self.tx, request, reply_rx, budget, gone).await else {
            self.state.record_timeout(&what);
            return Err(timed_out(self.state.device_name(), what, budget));
        };
        self.state.record_answered();
        result
    }
}

/// Not health-gated: startup, recovery and shutdown depend on these calls going through, and
/// they are rare.
pub struct LiqctldControl {
    tx: mpsc::Sender<ControlRequest>,
    budget: Duration,
}

impl LiqctldControl {
    /// Each call may take every connect try of `endpoint`, for liqctld's startup scan.
    ///
    /// # Errors
    ///
    /// When the OS refuses the thread.
    pub fn spawn(endpoint: Endpoint) -> Result<Self> {
        let budget = endpoint.exchange_budget();
        let (tx, rx) = mpsc::channel::<ControlRequest>(QUEUE_DEPTH);
        let mut http = LiqctldHttp::new(endpoint);
        start_worker_thread(CONTROL_THREAD_NAME.to_owned(), move || {
            run_loop(rx, |request| serve_control(&mut http, request));
        })?;
        Ok(Self { tx, budget })
    }

    pub async fn handshake(&self) -> Result<()> {
        self.dispatch("handshake", |reply| ControlRequest::Handshake { reply })
            .await
    }

    /// The devices liqctld connected at startup.
    pub async fn get_all_devices(&self) -> Result<DevicesResponse> {
        self.dispatch("devices", |reply| ControlRequest::Devices { reply })
            .await
    }

    /// A fresh scan for connected devices, leaving liqctld's own device state alone.
    pub async fn scan_devices(&self) -> Result<DevicesResponse> {
        self.dispatch("scan", |reply| ControlRequest::Scan { reply })
            .await
    }

    pub async fn post_quit(&self) -> Result<()> {
        self.dispatch("quit", |reply| ControlRequest::Quit { reply })
            .await
    }

    pub fn disconnect(&self) {
        if self.tx.try_send(ControlRequest::Disconnect).is_err() {
            debug!("could not disconnect the liqctld control connection: busy or gone");
        }
    }

    async fn dispatch<T, F>(&self, what: &'static str, make_request: F) -> Result<T>
    where
        F: FnOnce(Reply<T>) -> ControlRequest,
    {
        debug_assert!(what.is_empty().not());
        debug_assert!(self.budget > Duration::ZERO);
        let (reply_tx, reply_rx) = oneshot::channel();
        let gone = || worker_gone("control");
        round_trip(
            &self.tx,
            make_request(reply_tx),
            reply_rx,
            self.budget,
            gone,
        )
        .await
        .unwrap_or_else(|| Err(timed_out("control", what, self.budget)))
    }
}

/// `None` when `budget` ran out first.
async fn round_trip<R, T, E>(
    tx: &mpsc::Sender<R>,
    request: R,
    reply_rx: impl Future<Output = std::result::Result<Result<T>, E>>,
    budget: Duration,
    gone: impl Fn() -> anyhow::Error,
) -> Option<Result<T>> {
    debug_assert!(budget > Duration::ZERO);
    let exchange = async {
        tx.send(request).await.map_err(|_| gone())?;
        reply_rx.await.map_err(|_| gone())?
    };
    rt::timeout(budget, exchange).await.ok()
}

fn start_worker_thread(thread_name: String, body: impl FnOnce() + Send + 'static) -> Result<()> {
    debug!("liqctld worker starting: {thread_name}");
    // Detached deliberately: a worker stuck in a socket read only returns at its timeout, so a
    // handle would only invite a `join` that cannot be bounded.
    let builder = thread::Builder::new()
        .name(thread_name)
        .stack_size(WORKER_STACK_BYTES);
    affinity::spawn_worker(builder, body)?;
    Ok(())
}

/// Runs until the last handle is dropped and the queue closes.
fn run_loop<J: Job>(mut rx: mpsc::Receiver<J>, mut serve: impl FnMut(J)) {
    while let Some(job) = rx.blocking_recv() {
        if job.is_abandoned() {
            trace!("Skipping an abandoned liqctld request");
            continue;
        }
        serve(job);
    }
    debug!("liqctld worker stopped");
}

fn serve_device(http: &mut LiqctldHttp, id: u8, request: Request) {
    match request {
        Request::Status { recycled, reply } => answer(reply, |abandoned| {
            status_call(http, id, recycled, abandoned)
        }),
        Request::Initialize { body, reply } => answer(reply, |abandoned| {
            call(http, id, Method::Post, "initialize", Some(&body), abandoned)
        }),
        Request::Legacy690 { reply } => answer(reply, |abandoned| {
            call(http, id, Method::Put, "legacy690", NO_BODY, abandoned)
        }),
        Request::Reconnect { reply } => answer(reply, |abandoned| {
            put(http, id, "reconnect", NO_BODY, abandoned)
        }),
        Request::DirectAccess { reply } => answer(reply, |abandoned| {
            put(http, id, "direct-access", NO_BODY, abandoned)
        }),
        Request::FixedSpeed { body, reply } => answer(reply, |abandoned| {
            put(http, id, "speed/fixed", Some(&body), abandoned)
        }),
        Request::SpeedProfile { body, reply } => answer(reply, |abandoned| {
            put(http, id, "speed/profile", Some(&body), abandoned)
        }),
        Request::ControlMode { body, reply } => answer(reply, |abandoned| {
            put(http, id, "control-mode", Some(&body), abandoned)
        }),
        Request::Color { body, reply } => answer(reply, |abandoned| {
            put(http, id, "color", Some(&body), abandoned)
        }),
        Request::Screen { body, reply } => answer(reply, |abandoned| {
            put(http, id, "screen", Some(&body), abandoned)
        }),
        Request::Disconnect => http.disconnect(),
    }
}

fn serve_control(http: &mut LiqctldHttp, request: ControlRequest) {
    match request {
        ControlRequest::Handshake { reply } => answer(reply, |abandoned| {
            control_call::<IgnoredAny>(http, Method::Get, "/handshake", abandoned).map(drop)
        }),
        ControlRequest::Devices { reply } => answer(reply, |abandoned| {
            control_call(http, Method::Get, "/devices", abandoned)
        }),
        ControlRequest::Scan { reply } => answer(reply, |abandoned| {
            control_call(http, Method::Get, "/devices/scan", abandoned)
        }),
        ControlRequest::Quit { reply } => answer(reply, |abandoned| {
            control_call::<IgnoredAny>(http, Method::Post, "/quit", abandoned).map(drop)
        }),
        ControlRequest::Disconnect => http.disconnect(),
    }
}

fn answer<T>(reply: impl ReplyTo<T>, work: impl FnOnce(&dyn Fn() -> bool) -> Result<T>) {
    let result = work(&|| reply.is_closed());
    reply.send(result);
}

/// The reply is parsed here rather than on the main thread.
fn call<T, B>(
    http: &mut LiqctldHttp,
    id: u8,
    method: Method,
    route: &str,
    body: Option<&B>,
    abandoned: &dyn Fn() -> bool,
) -> Result<T>
where
    T: DeserializeOwned,
    B: Serialize,
{
    debug_assert!(route.is_empty().not());
    debug_assert!(route.starts_with('/').not());
    let reply_body = http.exchange(
        method,
        format_args!("/devices/{id}/{route}"),
        body,
        abandoned,
    )?;
    Ok(serde_json::from_slice(reply_body)?)
}

fn status_call(
    http: &mut LiqctldHttp,
    id: u8,
    mut lines: LCStatus,
    abandoned: &dyn Fn() -> bool,
) -> Result<StatusResponse> {
    let reply_body = http.exchange(
        Method::Get,
        format_args!("/devices/{id}/status"),
        NO_BODY,
        abandoned,
    )?;
    parse_status_into(reply_body, &mut lines)?;
    Ok(StatusResponse { status: lines })
}

/// The reply carries nothing but success. Still parsed, so a reply that is not JSON fails loudly.
fn put<B: Serialize>(
    http: &mut LiqctldHttp,
    id: u8,
    route: &str,
    body: Option<&B>,
    abandoned: &dyn Fn() -> bool,
) -> Result<()> {
    call::<IgnoredAny, B>(http, id, Method::Put, route, body, abandoned).map(drop)
}

fn control_call<T: DeserializeOwned>(
    http: &mut LiqctldHttp,
    method: Method,
    path: &str,
    abandoned: &dyn Fn() -> bool,
) -> Result<T> {
    debug_assert!(path.starts_with('/'));
    let reply_body = http.exchange(method, format_args!("{path}"), NO_BODY, abandoned)?;
    Ok(serde_json::from_slice(reply_body)?)
}

fn timed_out(device_name: &str, what: &str, budget: Duration) -> anyhow::Error {
    Error::new(
        ErrorKind::TimedOut,
        format!(
            "liquidctl device {device_name} did not answer {what} within {} ms",
            budget.as_millis()
        ),
    )
    .into()
}

fn unreachable(device_name: &str, what: &str) -> anyhow::Error {
    Error::new(
        ErrorKind::HostUnreachable,
        format!("liquidctl device {device_name} is not responding; skipping {what}"),
    )
    .into()
}

fn worker_gone(device_name: &str) -> anyhow::Error {
    Error::new(
        ErrorKind::BrokenPipe,
        format!("liqctld worker for liquidctl device {device_name} is gone"),
    )
    .into()
}

#[cfg(all(test, feature = "gated-tests"))]
mod tests {
    use super::*;
    use crate::repositories::hwmon::device_io::UNREACHABLE_AFTER_TIMEOUTS;
    use crate::repositories::liquidctl::liqctld_schema::SkippedUnit;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{mpsc as std_mpsc, Arc, Mutex};

    const STATUS_BODY: &str = r#"{"status": [["Liquid temperature", "31.5", "°C"]]}"#;
    const LONG: Duration = Duration::from_secs(5);
    const EVENT_WAIT: Duration = Duration::from_secs(5);

    enum Action {
        Reply,
        ReplyAndClose,
        /// Never answers, and keeps the connection open.
        Hold,
    }

    #[derive(Debug, PartialEq)]
    enum Event {
        Accepted,
        Request { line: String, body: String },
        Closed,
    }

    impl Event {
        fn request(line: &str, body: &str) -> Self {
            Self::Request {
                line: line.to_owned(),
                body: body.to_owned(),
            }
        }
    }

    type Handler = dyn Fn(usize) -> Action + Send + Sync;

    /// `handler` picks the action by request number.
    struct FakeLiqctld {
        _dir: tempfile::TempDir,
        socket_path: PathBuf,
        events: std_mpsc::Receiver<Event>,
    }

    impl FakeLiqctld {
        fn start(handler: impl Fn(usize) -> Action + Send + Sync + 'static) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let socket_path = socket_in(dir.path());
            let events = listen(&socket_path, Arc::new(handler));
            Self {
                _dir: dir,
                socket_path,
                events,
            }
        }

        fn endpoint(&self, io_timeout: Duration) -> Endpoint {
            test_endpoint(self.socket_path.clone(), 2, io_timeout)
        }

        fn next_event(&self) -> Event {
            self.events.recv_timeout(EVENT_WAIT).unwrap()
        }

        fn requests(&self) -> Vec<Event> {
            self.events
                .try_iter()
                .filter(|event| matches!(event, Event::Request { .. }))
                .collect()
        }
    }

    fn socket_in(dir: &Path) -> PathBuf {
        dir.join("liqctld.sock")
    }

    fn test_endpoint(socket_path: PathBuf, connect_tries: usize, io_timeout: Duration) -> Endpoint {
        Endpoint {
            socket_path,
            connect_tries,
            connect_pause: Duration::from_millis(10),
            io_timeout,
        }
    }

    /// Serves until the test process exits.
    fn listen(socket_path: &Path, handler: Arc<Handler>) -> std_mpsc::Receiver<Event> {
        let listener = UnixListener::bind(socket_path).unwrap();
        let (events_tx, events) = std_mpsc::channel();
        let served = Arc::new(AtomicUsize::new(0));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                let _ = events_tx.send(Event::Accepted);
                let (handler, served, events_tx) =
                    (Arc::clone(&handler), Arc::clone(&served), events_tx.clone());
                thread::spawn(move || serve_connection(stream, &*handler, &served, &events_tx));
            }
        });
        events
    }

    fn serve_connection(
        stream: UnixStream,
        handler: &Handler,
        served: &AtomicUsize,
        events: &std_mpsc::Sender<Event>,
    ) {
        let mut writer = stream.try_clone().unwrap();
        let mut reader = BufReader::new(stream);
        while let Some((line, body)) = read_request(&mut reader) {
            let _ = events.send(Event::Request { line, body });
            match handler(served.fetch_add(1, Ordering::SeqCst)) {
                Action::Reply => write_reply(&mut writer),
                Action::ReplyAndClose => {
                    write_reply(&mut writer);
                    return;
                }
                Action::Hold => {}
            }
        }
        let _ = events.send(Event::Closed);
    }

    fn read_request(reader: &mut BufReader<UnixStream>) -> Option<(String, String)> {
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).ok()? == 0 {
            return None;
        }
        let mut content_length = 0;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).ok()? == 0 {
                return None;
            }
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; content_length];
        reader.read_exact(&mut body).ok()?;
        Some((
            request_line.trim_end().to_owned(),
            String::from_utf8(body).unwrap(),
        ))
    }

    fn write_reply(writer: &mut UnixStream) {
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{STATUS_BODY}",
            STATUS_BODY.len()
        );
        let _ = writer.write_all(reply.as_bytes());
    }

    fn worker(server: &FakeLiqctld, status_timeout: Duration, io_timeout: Duration) -> LiqctldIo {
        LiqctldIo::spawn(
            3,
            "Test Cooler".to_owned(),
            server.endpoint(io_timeout),
            status_timeout,
        )
        .unwrap()
    }

    fn kind_of(err: &anyhow::Error) -> ErrorKind {
        err.downcast_ref::<Error>().unwrap().kind()
    }

    #[test]
    fn a_status_round_trip_reaches_the_device_path() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let io = worker(&server, LONG, LONG);

            let status = io.status(Vec::new()).await.unwrap();

            assert_eq!(status.status.len(), 1);
            assert_eq!(status.status[0].0, "Liquid temperature");
            assert_eq!(server.next_event(), Event::Accepted);
            assert_eq!(
                server.next_event(),
                Event::request("GET /devices/3/status HTTP/1.1", "")
            );
            assert_eq!(io.health(), DeviceHealth::Healthy);
        });
    }

    #[test]
    fn a_status_comes_back_in_the_lines_it_was_sent() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let io = worker(&server, LONG, LONG);
            let mut name = String::with_capacity(32);
            name.push_str("liquid temperature");
            let mut value = String::with_capacity(32);
            value.push_str("30.0");
            let buffers = (name.as_ptr(), value.as_ptr());
            let recycled = vec![(name, value, SkippedUnit)];

            let status = io.status(recycled).await.unwrap();

            let line = &status.status[0];
            assert_eq!(status.status.len(), 1);
            assert_eq!(
                (line.0.as_str(), line.1.as_str()),
                ("Liquid temperature", "31.5")
            );
            assert_eq!((line.0.as_ptr(), line.1.as_ptr()), buffers);
            assert_eq!(
                io.status_replies.spare_count(),
                1,
                "the reply channel is kept for the next status"
            );
        });
    }

    /// liqctld reads a command's arguments from its JSON body by `Content-Length`, so the body
    /// must arrive whole and as liqctld names the fields.
    #[test]
    fn a_command_carries_its_json_body() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let io = worker(&server, LONG, LONG);

            io.put_fixed_speed("fan1", 40).await.unwrap();
            io.initialize(Some("quiet".to_owned())).await.unwrap();

            assert_eq!(
                server.requests(),
                vec![
                    Event::request(
                        "PUT /devices/3/speed/fixed HTTP/1.1",
                        r#"{"channel":"fan1","duty":40}"#
                    ),
                    Event::request(
                        "POST /devices/3/initialize HTTP/1.1",
                        r#"{"pump_mode":"quiet"}"#
                    ),
                ]
            );
        });
    }

    #[test]
    fn duty_writes_share_their_channel_name_and_reply_channel() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let io = worker(&server, LONG, LONG);

            io.put_fixed_speed("fan1", 40).await.unwrap();
            io.put_fixed_speed("fan1", 50).await.unwrap();
            io.put_fixed_speed("pump", 60).await.unwrap();

            let channel_names = io.channel_names.borrow();
            let kept: Vec<&str> = channel_names.iter().map(AsRef::as_ref).collect();
            assert_eq!(kept, vec!["fan1", "pump"]);
            assert_eq!(io.fixed_speed_replies.spare_count(), 1);
        });
    }

    /// Two writes warm the name and the reply channel.
    #[test]
    fn a_warm_duty_write_allocates_nothing_on_the_main_thread() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let io = worker(&server, LONG, LONG);
            io.put_fixed_speed("fan1", 40).await.unwrap();
            io.put_fixed_speed("fan1", 50).await.unwrap();

            let (written, allocations) =
                crate::alloc_count::count_allocations_async(io.put_fixed_speed("fan1", 60)).await;

            written.unwrap();
            assert_eq!(allocations, 0);
        });
    }

    /// liqctld may drop an idle connection, and the next request must reconnect rather than fail.
    #[test]
    fn a_connection_closed_between_requests_is_reopened() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::ReplyAndClose);
            let io = worker(&server, LONG, LONG);

            io.status(Vec::new()).await.unwrap();
            io.status(Vec::new()).await.unwrap();

            let accepted = server
                .events
                .try_iter()
                .filter(|event| *event == Event::Accepted)
                .count();
            assert_eq!(accepted, 2, "the second request must have reconnected");
        });
    }

    #[test]
    fn an_answered_write_is_timed_and_a_failed_one_is_not() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let io = worker(&server, LONG, LONG);
            let write_time = io.write_time();

            io.put_fixed_speed("fan1", 40).await.unwrap();

            assert_eq!(write_time.stats_ms().count, 1);

            let stalled = FakeLiqctld::start(|_| Action::Hold);
            let io = worker(&stalled, LONG, Duration::from_millis(50));

            assert!(io.put_fixed_speed("fan1", 40).await.is_err());

            assert_eq!(io.write_time().stats_ms().count, 0);
        });
    }

    /// A device that stops answering must cost the caller its budget, not the socket timeout.
    #[test]
    fn a_stalled_reply_times_out_within_the_budget() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Hold);
            let io = worker(
                &server,
                Duration::from_millis(50),
                Duration::from_millis(500),
            );

            let err = io.status(Vec::new()).await.unwrap_err();

            assert_eq!(kind_of(&err), ErrorKind::TimedOut, "{err}");
            assert_eq!(
                io.health(),
                DeviceHealth::Degraded {
                    consecutive_timeouts: 1
                }
            );
            assert_eq!(
                io.status_replies.spare_count(),
                0,
                "a timed out reply channel waits for its late reply, never reused"
            );
        });
    }

    #[test]
    fn enough_timeouts_stop_dispatch_until_the_probe() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Hold);
            let budget = Duration::from_millis(20);
            let io = worker(&server, budget, Duration::from_secs(1));
            for _ in 0..UNREACHABLE_AFTER_TIMEOUTS {
                let err = io.status(Vec::new()).await.unwrap_err();
                assert_eq!(kind_of(&err), ErrorKind::TimedOut, "{err}");
            }
            assert!(matches!(io.health(), DeviceHealth::Unreachable { .. }));

            let err = io.status(Vec::new()).await.unwrap_err();

            assert_eq!(
                kind_of(&err),
                ErrorKind::HostUnreachable,
                "an unreachable device must be skipped, not waited on: {err}"
            );
        });
    }

    /// Sending a request whose caller gave up would make a stalled device work through a backlog
    /// of stale reads before the request that is still wanted.
    #[test]
    fn an_abandoned_request_is_skipped() {
        rt::test_runtime(async {
            let (release_tx, release_rx) = std_mpsc::channel::<()>();
            let release_rx = Mutex::new(release_rx);
            let server = FakeLiqctld::start(move |index| {
                if index == 0 {
                    let _ = release_rx.lock().unwrap().recv();
                }
                Action::Reply
            });
            let mut io = worker(&server, Duration::from_millis(50), LONG);
            assert!(
                io.status(Vec::new()).await.is_err(),
                "the held first request times out"
            );
            assert!(
                io.status(Vec::new()).await.is_err(),
                "the second times out while queued"
            );

            release_tx.send(()).unwrap();
            io.status_timeout = LONG;
            io.status(Vec::new()).await.unwrap();

            assert_eq!(
                server.requests().len(),
                2,
                "the abandoned second request was sent"
            );
        });
    }

    #[test]
    fn disconnect_closes_the_connection() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let io = worker(&server, LONG, LONG);
            io.status(Vec::new()).await.unwrap();
            assert_eq!(server.next_event(), Event::Accepted);
            assert!(matches!(server.next_event(), Event::Request { .. }));

            io.disconnect();

            assert_eq!(server.next_event(), Event::Closed);
        });
    }

    #[test]
    fn control_calls_use_the_service_routes() {
        rt::test_runtime(async {
            let server = FakeLiqctld::start(|_| Action::Reply);
            let control = LiqctldControl::spawn(server.endpoint(LONG)).unwrap();

            control.handshake().await.unwrap();
            control.post_quit().await.unwrap();

            assert_eq!(
                server.requests(),
                vec![
                    Event::request("GET /handshake HTTP/1.1", ""),
                    Event::request("POST /quit HTTP/1.1", ""),
                ]
            );
        });
    }

    /// liqctld's startup scan can keep it from listening for a while, and the first call must
    /// ride that out on its connect tries rather than fail.
    #[test]
    fn a_control_call_waits_for_liqctld_to_listen() {
        rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let socket_path = socket_in(dir.path());
            let endpoint = test_endpoint(socket_path.clone(), 100, LONG);
            let control = LiqctldControl::spawn(endpoint).unwrap();
            let binder = thread::spawn(move || {
                thread::sleep(Duration::from_millis(50));
                listen(&socket_path, Arc::new(|_: usize| Action::Reply))
            });

            control.handshake().await.unwrap();

            let events = binder.join().unwrap();
            assert_eq!(events.recv_timeout(EVENT_WAIT).unwrap(), Event::Accepted);
        });
    }

    /// A late `/quit` would stop the liqctld that a restart has just started.
    #[test]
    fn a_call_abandoned_while_connecting_is_never_sent() {
        rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let socket_path = socket_in(dir.path());
            let endpoint = test_endpoint(socket_path.clone(), 100, LONG);
            let control = LiqctldControl::spawn(endpoint).unwrap();
            let quit = rt::timeout(Duration::from_millis(30), control.post_quit()).await;
            assert!(quit.is_err(), "nothing is listening yet, so the quit waits");

            let events = listen(&socket_path, Arc::new(|_: usize| Action::Reply));
            control.handshake().await.unwrap();

            let requests: Vec<Event> = events
                .try_iter()
                .filter(|event| matches!(event, Event::Request { .. }))
                .collect();
            assert_eq!(
                requests,
                vec![Event::request("GET /handshake HTTP/1.1", "")]
            );
        });
    }
}

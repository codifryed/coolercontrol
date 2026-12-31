// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the tray knows and decides. It is given events and answers with effects, and touches
//! nothing itself: no network, no D-Bus, no clock.

use crate::notice::Notice;
use crate::readings::format_reading;
use chrono::{DateTime, Utc};
use coolercontrol_client::api::{Alert, ApiError, DeviceStatus, Health, Mode};
use coolercontrol_client::connection::Connection;
use coolercontrol_client::link::{FromWindow, ToWindow};
use coolercontrol_client::settings::{PinnedSensor, Settings};
use coolercontrol_client::sse;
use log::{debug, info, warn};
use serde::Deserialize;
use std::ops::Not;
use std::time::{Duration, Instant};

const PROBE_INTERVAL: Duration = Duration::from_secs(2);
/// How long the daemon must stay unreachable before the user is told. A shorter drop is a blip,
/// which a mobile connection produces all the time. The web UI's overlay waits as long.
const LOSS_GRACE: Duration = Duration::from_secs(10);
/// Backoff for an event stream the daemon answers but refuses. It is reachable, so trying at the
/// probe interval forever would only make noise.
const STREAM_RETRY_MAX: Duration = Duration::from_mins(1);
const READINGS_INTERVAL: Duration = Duration::from_millis(1500);
/// Readings stop this long after the menu opened: no tray host says that it closed.
const READINGS_MAX: Duration = Duration::from_mins(2);
/// How long a login that starts in the tray waits for a tray to appear. Panels can start later
/// than autostarted apps.
const TRAY_GRACE: Duration = Duration::from_secs(10);

/// The time an event is handled at. Silences end by the wall clock, everything else by the other.
#[derive(Debug, Clone, Copy)]
pub struct Now {
    pub instant: Instant,
    pub utc: DateTime<Utc>,
}

#[derive(Debug)]
pub enum Event {
    /// Left click, or Show/Hide in the menu. A Wayland activation token lets the window take focus.
    ToggleWindow(Option<String>),
    /// The checkbox in the menu.
    ToggleMini(Option<String>),
    OpenSensor {
        route: String,
        token: Option<String>,
    },
    SwitchDaemon {
        key: String,
        token: Option<String>,
    },
    OpenConnections(Option<String>),
    MenuOpened,
    ActivateMode(String),
    Quit,
    TrayAvailable(bool),
    /// The app was started a second time.
    ShowRequested(Option<String>),
    Window(Program, FromWindow),
    /// With whether it ended without an error.
    WindowExited(Program, bool),
    /// The settings file was read again.
    Settings(Settings),
    /// With the number of the connection it came from. See `Daemon`.
    Answer(u64, Answer),
}

/// What came back from the daemon.
#[derive(Debug)]
pub enum Answer {
    Health(Result<Health, ApiError>),
    Modes(Result<Vec<Mode>, ApiError>),
    ActiveMode(Result<Option<String>, ApiError>),
    ModeActivated(Result<(), ApiError>),
    Alerts(Result<Vec<Alert>, ApiError>),
    Status(Result<Vec<DeviceStatus>, ApiError>),
    Stream(sse::Event),
    /// With the error when the stream never opened.
    StreamEnded(Option<ApiError>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Health,
    Modes,
    ActiveMode,
    ActivateMode(String),
    Alerts,
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Drop the daemon connection and everything still under way on it, and use this one.
    Connect(Target),
    Request(Request),
    OpenStream,
    /// Starts the window first if it is not running.
    OpenWindow {
        program: Program,
        command: ToWindow,
        token: Option<String>,
    },
    /// Only if it is running.
    TellWindow(Program, ToWindow),
    /// Keep the choice of window for the next start.
    SaveUseMini(bool),
    Notify(Notice),
    Exit,
}

/// Everything a connection to the daemon depends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub connection: Connection,
    pub tls_pin: Option<String>,
    pub token: Option<String>,
}

impl Target {
    fn from_settings(settings: &Settings) -> Self {
        let connection = settings.current();
        Self {
            tls_pin: settings.tls_pin(&connection),
            token: settings.access_token(&connection),
            connection,
        }
    }

    fn same_as(&self, other: &Self) -> bool {
        self.connection.same_target(&other.connection)
            && self.tls_pin == other.tls_pin
            && self.token == other.token
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    /// Waiting for a health answer.
    Probing,
    ProbeAt(Instant),
    /// The event stream is open, or opening.
    Connected,
    ReopenStreamAt(Instant),
    /// Only the window can continue: it asks for the password, or about the certificate.
    NeedsWindow,
}

/// The two windows. Only one is on screen at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// The web UI.
    Full,
    /// The Mini Monitor.
    Mini,
}

impl Program {
    fn other(self) -> Self {
        match self {
            Self::Full => Self::Mini,
            Self::Mini => Self::Full,
        }
    }
}

#[derive(Debug, Default)]
struct Window {
    stage: Stage,
    /// What it was last asked to open, until it says it is shown.
    unanswered: Option<ToWindow>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Stage {
    #[default]
    Closed,
    Hidden,
    Shown,
}

#[derive(Debug, Clone, Copy)]
struct ReadingsPoll {
    until: Instant,
    /// None while a request is under way.
    next: Option<Instant>,
}

/// State that belongs to one daemon and is worthless for the next.
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
struct DaemonState {
    link: Link,
    /// Delay of the last refused stream, so the next one waits longer.
    stream_delay: Duration,
    was_connected: bool,
    lost_since: Option<Instant>,
    loss_notified: bool,
    window_asked: bool,
    has_issues: IssueFlags,
    alerts_active: bool,
    /// When the next silence runs out, which no event announces.
    silence_ends: Option<DateTime<Utc>>,
    modes: Vec<Mode>,
    active_mode: Option<String>,
    status: Vec<DeviceStatus>,
    /// Where the window ended, so that it opens there again.
    last_page: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
struct IssueFlags {
    errors: bool,
    warnings: bool,
}

impl DaemonState {
    fn new() -> Self {
        Self {
            link: Link::Probing,
            stream_delay: Duration::ZERO,
            was_connected: false,
            lost_since: None,
            loss_notified: false,
            window_asked: false,
            has_issues: IssueFlags::default(),
            alerts_active: false,
            silence_ends: None,
            modes: Vec::new(),
            active_mode: None,
            status: Vec::new(),
            last_page: None,
        }
    }
}

pub struct Core {
    settings: Settings,
    target: Target,
    daemon: DaemonState,
    full: Window,
    mini: Window,
    /// The one last asked to open. The other one leaves when this one is on screen.
    front: Program,
    /// The user's choice of window.
    use_mini: bool,
    readings: Option<ReadingsPoll>,
    tray_available: bool,
    /// When to give up on a tray and open the window instead.
    tray_deadline: Option<Instant>,
}

/// What the tray shows. The tray is redrawn when this changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct View {
    pub alert: bool,
    pub sensors: Vec<SensorRow>,
    pub modes: Vec<Mode>,
    pub active_mode: Option<String>,
    pub window_shown: bool,
    pub use_mini: bool,
    /// Key and name. Empty when there is no choice to make.
    pub daemons: Vec<(String, String)>,
    pub live_daemon: String,
    pub texts: Texts,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SensorRow {
    pub text: String,
    pub color: String,
    pub route: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Texts {
    pub show: String,
    pub hide: String,
    pub mini: String,
    pub sensors: String,
    pub modes: String,
    pub daemons: String,
    pub connection: String,
    pub quit: String,
}

impl Core {
    /// The token only serves a window that opens at once: it is stale when the wait for a tray
    /// ends.
    pub fn start(
        settings: Settings,
        use_mini: bool,
        token: Option<String>,
        now: Now,
    ) -> (Self, Vec<Effect>) {
        let target = Target::from_settings(&settings);
        let mut core = Self {
            settings,
            target,
            daemon: DaemonState::new(),
            full: Window::default(),
            mini: Window::default(),
            front: Program::Full,
            use_mini,
            readings: None,
            tray_available: true,
            tray_deadline: None,
        };
        let mut effects = core.connect(false, token.clone());
        if core.window_shown().not() {
            if core.settings.start_in_tray() {
                core.tray_deadline = Some(now.instant + TRAY_GRACE);
            } else {
                effects.push(core.open_main(token));
            }
        }
        (core, effects)
    }

    pub fn handle(&mut self, event: Event, now: Now) -> Vec<Effect> {
        match event {
            Event::ToggleWindow(token) => self.toggle_window(token),
            Event::ToggleMini(token) => self.set_use_mini(self.use_mini.not(), token),
            Event::OpenSensor { route, token } => {
                vec![self.open_window(Program::Full, ToWindow::Open(route), token)]
            }
            Event::SwitchDaemon { key, token } => {
                if key == self.target.connection.key() {
                    return Vec::new();
                }
                // The window writes the settings, and may have to log in there.
                vec![self.open_window(Program::Full, ToWindow::Connect(key), token)]
            }
            Event::OpenConnections(token) => {
                vec![self.open_window(Program::Full, ToWindow::Connections, token)]
            }
            Event::MenuOpened => self.menu_opened(now),
            Event::ActivateMode(uid) => vec![Effect::Request(Request::ActivateMode(uid))],
            Event::Quit | Event::Window(_, FromWindow::Quit) => Self::quit(),
            Event::TrayAvailable(available) => {
                self.tray_available = available;
                Vec::new()
            }
            Event::ShowRequested(token) => vec![if self.window_shown() {
                self.open_window(self.front, ToWindow::Show, token)
            } else {
                self.open_main(token)
            }],
            Event::Window(program, message) => self.window_says(program, message),
            Event::WindowExited(program, clean) => self.window_exited(program, clean),
            Event::Settings(settings) => self.settings_changed(settings),
            Event::Answer(_, answer) => self.answered(answer, now),
        }
    }

    /// When `on_time` has something to do next.
    pub fn deadline(&self, now: Now) -> Option<Instant> {
        let link = match self.daemon.link {
            Link::ProbeAt(at) | Link::ReopenStreamAt(at) => Some(at),
            Link::Probing | Link::Connected | Link::NeedsWindow => None,
        };
        let silence = self
            .daemon
            .silence_ends
            .map(|end| now.instant + (end - now.utc).to_std().unwrap_or_default());
        [
            link,
            silence,
            self.readings.and_then(|poll| poll.next),
            self.tray_deadline,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    pub fn on_time(&mut self, now: Now) -> Vec<Effect> {
        let mut effects = Vec::new();
        match self.daemon.link {
            Link::ProbeAt(at) if at <= now.instant => {
                self.daemon.link = Link::Probing;
                effects.push(Effect::Request(Request::Health));
            }
            Link::ReopenStreamAt(at) if at <= now.instant => {
                self.daemon.link = Link::Connected;
                effects.push(Effect::OpenStream);
            }
            _ => {}
        }
        if self.daemon.silence_ends.is_some_and(|end| end <= now.utc) {
            self.daemon.silence_ends = None;
            effects.push(Effect::Request(Request::Alerts));
        }
        if let Some(poll) = &mut self.readings
            && poll.next.is_some_and(|next| next <= now.instant)
        {
            poll.next = None;
            effects.push(Effect::Request(Request::Status));
        }
        if self.tray_deadline.is_some_and(|at| at <= now.instant) {
            self.tray_deadline = None;
            if self.tray_available.not() && self.window_shown().not() {
                info!("This desktop shows no tray icon, so the window opens instead.");
                effects.push(self.open_main(None));
            }
        }
        effects
    }

    pub fn view(&self) -> View {
        let daemon = &self.daemon;
        let saved = self.settings.saved_connections();
        View {
            alert: daemon.alerts_active
                || daemon.has_issues.errors
                || daemon.has_issues.warnings
                || daemon.loss_notified,
            sensors: self
                .pinned_sensors()
                .iter()
                .map(|sensor| SensorRow {
                    text: match format_reading(sensor, &daemon.status) {
                        Some(reading) => format!("{}   {reading}", sensor.label),
                        None => sensor.label.clone(),
                    },
                    color: sensor.color.clone(),
                    route: sensor.route.clone(),
                })
                .collect(),
            modes: daemon.modes.clone(),
            active_mode: daemon.active_mode.clone(),
            window_shown: self.window_shown(),
            use_mini: self.use_mini,
            daemons: if saved.len() > 1 {
                saved
                    .iter()
                    .map(|connection| (connection.key(), connection.display_name()))
                    .collect()
            } else {
                Vec::new()
            },
            live_daemon: self.target.connection.key(),
            texts: self.texts(),
        }
    }

    fn texts(&self) -> Texts {
        let text = |key: &str, fallback: &str| self.settings.text(key, fallback);
        Texts {
            show: text("tray.show", "&Show"),
            hide: text("tray.hide", "&Hide"),
            mini: text("tray.miniMonitor", "&Mini Monitor"),
            sensors: text("tray.sensors", "Sensors"),
            modes: text("tray.modes", "Modes"),
            daemons: text("tray.daemons", "Daemons"),
            connection: text("tray.daemonConnection", "&Daemon Connection\u{2026}"),
            quit: text("tray.quit", "&Quit"),
        }
    }

    fn pinned_sensors(&self) -> Vec<PinnedSensor> {
        self.settings.pinned_sensors(&self.target.connection)
    }

    fn connect(&mut self, window_asked: bool, token: Option<String>) -> Vec<Effect> {
        self.daemon = DaemonState::new();
        self.daemon.window_asked = window_asked;
        self.readings = None;
        let mut effects = vec![Effect::Connect(self.target.clone())];
        if self.target.token.is_some() {
            effects.push(Effect::Request(Request::Health));
        } else {
            effects.extend(self.needs_window(token));
        }
        effects
    }

    /// Asks once until the daemon accepts a login: a window the user closed again must not keep
    /// coming back.
    fn needs_window(&mut self, token: Option<String>) -> Option<Effect> {
        self.daemon.link = Link::NeedsWindow;
        if self.daemon.window_asked {
            return None;
        }
        self.daemon.window_asked = true;
        info!("The daemon needs a login or a certificate check, so the window opens.");
        (self.full.stage != Stage::Shown)
            .then(|| self.open_window(Program::Full, ToWindow::Show, token))
    }

    /// For a rejected token or certificate.
    fn turned_down(&mut self, err: &ApiError) -> Vec<Effect> {
        // A window that is only starting tries the token by itself. And only once: a daemon that
        // refuses every new token would otherwise be sent another one for ever.
        let tell = *err == ApiError::Unauthorized
            && self.daemon.window_asked.not()
            && self.full.stage != Stage::Closed;
        let mut effects: Vec<_> = self.needs_window(None).into_iter().collect();
        if tell {
            effects.push(Effect::TellWindow(Program::Full, ToWindow::LoginNeeded));
        }
        effects
    }

    fn quit() -> Vec<Effect> {
        vec![
            Effect::TellWindow(Program::Full, ToWindow::Quit),
            Effect::TellWindow(Program::Mini, ToWindow::Quit),
            Effect::Exit,
        ]
    }

    fn window(&mut self, program: Program) -> &mut Window {
        match program {
            Program::Full => &mut self.full,
            Program::Mini => &mut self.mini,
        }
    }

    fn window_shown(&self) -> bool {
        self.full.stage == Stage::Shown || self.mini.stage == Stage::Shown
    }

    fn toggle_window(&mut self, token: Option<String>) -> Vec<Effect> {
        if self.window_shown().not() {
            return vec![self.open_main(token)];
        }
        // Both, when one is about to replace the other.
        [Program::Full, Program::Mini]
            .into_iter()
            .filter_map(|program| self.hide(program))
            .collect()
    }

    fn hide(&mut self, program: Program) -> Option<Effect> {
        let window = self.window(program);
        (window.stage == Stage::Shown).then(|| {
            window.stage = Stage::Hidden;
            window.unanswered = None;
            Effect::TellWindow(program, ToWindow::Hide)
        })
    }

    /// The window of the user's choice, unless only the full one can continue.
    fn main_program(&self) -> Program {
        if self.use_mini && self.daemon.link != Link::NeedsWindow {
            Program::Mini
        } else {
            Program::Full
        }
    }

    fn open_main(&mut self, token: Option<String>) -> Effect {
        self.open_window(self.main_program(), ToWindow::Show, token)
    }

    fn open_window(
        &mut self,
        program: Program,
        command: ToWindow,
        token: Option<String>,
    ) -> Effect {
        let command = match command {
            ToWindow::Show if program == Program::Full && self.full.stage == Stage::Closed => self
                .daemon
                .last_page
                .take()
                .map_or(ToWindow::Show, ToWindow::Open),
            command => command,
        };
        self.front = program;
        self.tray_deadline = None;
        *self.window(program) = Window {
            stage: Stage::Shown,
            unanswered: Some(command.clone()),
        };
        Effect::OpenWindow {
            program,
            command,
            token,
        }
    }

    fn set_use_mini(&mut self, on: bool, token: Option<String>) -> Vec<Effect> {
        let mut effects = Vec::new();
        if on != self.use_mini {
            self.use_mini = on;
            effects.push(Effect::SaveUseMini(on));
            effects.push(Effect::TellWindow(Program::Full, ToWindow::UseMini(on)));
        }
        // Also without a change: a login or a link opens the full window whatever the choice.
        if self.window_shown() && self.front != self.main_program() {
            effects.push(self.open_main(token));
        }
        effects
    }

    fn window_exited(&mut self, program: Program, clean: bool) -> Vec<Effect> {
        let window = std::mem::take(self.window(program));
        // A hidden window ends itself after a while, which can cross with a click.
        if clean && let Some(command) = window.unanswered {
            let effects = vec![self.open_window(program, command, None)];
            self.window(program).unanswered = None;
            return effects;
        }
        if clean.not() {
            warn!("The window closed unexpectedly.");
        }
        Vec::new()
    }

    fn window_says(&mut self, program: Program, message: FromWindow) -> Vec<Effect> {
        match message {
            FromWindow::Shown => return self.window_appeared(program),
            FromWindow::Hidden => self.window(program).stage = Stage::Hidden,
            FromWindow::Closed => {
                self.window(program).stage = Stage::Hidden;
                if self.settings.close_quits() {
                    return Self::quit();
                }
            }
            FromWindow::UseMini(on) => return self.set_use_mini(on, None),
            FromWindow::OpenFull(route) => {
                return vec![self.open_window(Program::Full, ToWindow::Open(route), None)];
            }
            FromWindow::AlertsActive(active) => self.daemon.alerts_active = active,
            FromWindow::IssuesAcknowledged => self.daemon.has_issues = IssueFlags::default(),
            FromWindow::LastPage(route) => self.daemon.last_page = Some(route),
            // The window can be logged in before the tray has a token.
            FromWindow::ModesChanged if self.is_connected() => {
                return vec![Effect::Request(Request::Modes)];
            }
            // The caller turns the last two into events of their own.
            FromWindow::ModesChanged | FromWindow::SettingsChanged | FromWindow::Quit => {}
        }
        Vec::new()
    }

    fn window_appeared(&mut self, program: Program) -> Vec<Effect> {
        *self.window(program) = Window {
            stage: Stage::Shown,
            unanswered: None,
        };
        // The user can change their mind while the full window is still loading.
        let leaves = if program == self.front {
            program.other()
        } else {
            program
        };
        let mut effects: Vec<_> = self.hide(leaves).into_iter().collect();
        if program == Program::Full {
            effects.push(Effect::TellWindow(
                Program::Full,
                ToWindow::UseMini(self.use_mini),
            ));
        }
        effects
    }

    fn settings_changed(&mut self, settings: Settings) -> Vec<Effect> {
        self.settings = settings;
        let target = Target::from_settings(&self.settings);
        let changed = target.same_as(&self.target).not();
        // Only the user changes a pin, so asking again after that cannot loop.
        let window_asked = self.daemon.window_asked
            && target.connection.same_target(&self.target.connection)
            && target.tls_pin == self.target.tls_pin;
        self.target = target;
        if changed {
            info!("Connecting to {}", self.target.connection.display_name());
            return self.connect(window_asked, None);
        }
        Vec::new()
    }

    fn menu_opened(&mut self, now: Now) -> Vec<Effect> {
        if self.is_connected().not() {
            return Vec::new();
        }
        // Another client may have silenced an alert, which sends no event.
        let mut effects = vec![Effect::Request(Request::Alerts)];
        if self.pinned_sensors().is_empty().not() {
            let already_asked = self.readings.is_some_and(|poll| poll.next.is_none());
            self.readings = Some(ReadingsPoll {
                until: now.instant + READINGS_MAX,
                next: None,
            });
            if already_asked.not() {
                effects.push(Effect::Request(Request::Status));
            }
        }
        effects
    }

    fn is_connected(&self) -> bool {
        matches!(self.daemon.link, Link::Connected | Link::ReopenStreamAt(_))
    }

    fn answered(&mut self, answer: Answer, now: Now) -> Vec<Effect> {
        match answer {
            Answer::Health(Ok(health)) => self.reached(&health),
            Answer::Health(Err(err)) => self.not_reached(&err, now),
            Answer::Stream(event) => self.stream_event(&event),
            Answer::StreamEnded(err) => self.stream_ended(err.as_ref(), now),
            Answer::Modes(Ok(modes)) => {
                self.daemon.modes = modes;
                Vec::new()
            }
            Answer::ActiveMode(Ok(uid)) => {
                self.daemon.active_mode = uid;
                Vec::new()
            }
            // The daemon announces the new mode on the event stream.
            Answer::ModeActivated(Ok(())) => Vec::new(),
            Answer::ModeActivated(Err(ApiError::Unauthorized)) => {
                warn!("Log in again to switch modes.");
                let running = self.full.stage != Stage::Closed;
                let mut effects = vec![self.open_window(Program::Full, ToWindow::Show, None)];
                if running {
                    effects.push(Effect::TellWindow(Program::Full, ToWindow::LoginNeeded));
                }
                effects
            }
            Answer::Alerts(Ok(alerts)) => {
                self.alerts_known(&alerts, now);
                Vec::new()
            }
            Answer::Status(result) => {
                self.readings_arrived(result, now);
                Vec::new()
            }
            Answer::Modes(Err(err))
            | Answer::ActiveMode(Err(err))
            | Answer::ModeActivated(Err(err))
            | Answer::Alerts(Err(err)) => {
                warn!("A request for the tray failed: {err}");
                Vec::new()
            }
        }
    }

    fn reached(&mut self, health: &Health) -> Vec<Effect> {
        let daemon = &mut self.daemon;
        let mut effects = Vec::new();
        if daemon.was_connected {
            info!("Connection to the daemon restored.");
            // The readings on screen are from before the gap.
            daemon.status.clear();
            effects.push(Effect::TellWindow(Program::Full, ToWindow::Reconnected));
        } else {
            info!("Connected to the daemon.");
        }
        if daemon.loss_notified {
            effects.push(Effect::Notify(Notice::connection_restored()));
        }
        daemon.link = Link::Connected;
        daemon.was_connected = true;
        daemon.window_asked = false;
        daemon.lost_since = None;
        daemon.loss_notified = false;
        daemon.has_issues = IssueFlags {
            errors: health.details.errors > 0,
            warnings: health.details.warnings > 0,
        };
        if daemon.has_issues.errors {
            effects.push(Effect::Notify(Notice::daemon_errors()));
        }
        effects.extend([
            Effect::Request(Request::Modes),
            Effect::Request(Request::ActiveMode),
            Effect::Request(Request::Alerts),
            Effect::OpenStream,
        ]);
        effects
    }

    fn not_reached(&mut self, err: &ApiError, now: Now) -> Vec<Effect> {
        if matches!(err, ApiError::Unauthorized | ApiError::UntrustedCertificate) {
            warn!("Cannot use the daemon: {err}");
            return self.turned_down(err);
        }
        debug!("Connection attempt failed: {err}");
        let daemon = &mut self.daemon;
        daemon.link = Link::ProbeAt(now.instant + PROBE_INTERVAL);
        let lost_since = *daemon.lost_since.get_or_insert(now.instant);
        // Judged when a probe has just failed, not by a timer of its own, so a daemon coming back
        // at that very moment is never reported lost and restored at once.
        if daemon.loss_notified || now.instant < lost_since + LOSS_GRACE {
            return Vec::new();
        }
        warn!("No connection to the daemon: {err}");
        daemon.loss_notified = true;
        daemon.status.clear();
        vec![Effect::Notify(if daemon.was_connected {
            Notice::connection_lost()
        } else {
            Notice::connection_failed()
        })]
    }

    fn stream_ended(&mut self, err: Option<&ApiError>, now: Now) -> Vec<Effect> {
        let daemon = &mut self.daemon;
        if let Some(ApiError::Refused(status)) = err {
            // The daemon answered, so it is not lost. An old one without this route would
            // otherwise report lost and restored every two seconds.
            if daemon.stream_delay.is_zero() {
                warn!("The daemon refused its event stream ({status}), so the tray is not live.");
            }
            daemon.stream_delay = (daemon.stream_delay * 2).clamp(PROBE_INTERVAL, STREAM_RETRY_MAX);
            daemon.link = Link::ReopenStreamAt(now.instant + daemon.stream_delay);
            return Vec::new();
        }
        debug!("The event stream ended: {err:?}");
        daemon.stream_delay = Duration::ZERO;
        self.readings = None;
        if let Some(err @ (ApiError::Unauthorized | ApiError::UntrustedCertificate)) = err {
            return self.turned_down(err);
        }
        daemon.lost_since.get_or_insert(now.instant);
        daemon.link = Link::ProbeAt(now.instant + PROBE_INTERVAL);
        Vec::new()
    }

    fn stream_event(&mut self, event: &sse::Event) -> Vec<Effect> {
        match event.name.as_str() {
            "log" => self.log_event(&event.data),
            "mode" => self.mode_event(&event.data),
            "alert" | "alerts" => vec![Effect::Request(Request::Alerts)],
            "notification" => Notice::from_event(&event.data)
                .map(Effect::Notify)
                .into_iter()
                .collect(),
            _ => Vec::new(),
        }
    }

    fn log_event(&mut self, log: &str) -> Vec<Effect> {
        let issues = &mut self.daemon.has_issues;
        let had_errors = issues.errors;
        for line in log.lines() {
            match log_level(line) {
                Some("ERROR") => issues.errors = true,
                Some("WARN") => issues.warnings = true,
                _ => {}
            }
        }
        if issues.errors && had_errors.not() {
            vec![Effect::Notify(Notice::daemon_errors())]
        } else {
            Vec::new()
        }
    }

    fn mode_event(&mut self, data: &str) -> Vec<Effect> {
        #[derive(Deserialize)]
        struct ModeEvent {
            uid: Option<String>,
            #[serde(default)]
            name: Option<String>,
        }
        let Ok(mode) = serde_json::from_str::<ModeEvent>(data) else {
            return Vec::new();
        };
        let already_active = mode.uid == self.daemon.active_mode;
        self.daemon.active_mode = mode.uid.filter(|uid| uid.is_empty().not());
        // None when a setting was changed by hand, which leaves every mode.
        if self.daemon.active_mode.is_none() {
            return Vec::new();
        }
        vec![Effect::Notify(Notice::mode(
            &mode.name.unwrap_or_default(),
            already_active,
        ))]
    }

    fn alerts_known(&mut self, alerts: &[Alert], now: Now) {
        self.daemon.alerts_active = alerts.iter().any(|alert| alert.needs_attention(now.utc));
        self.daemon.silence_ends = alerts
            .iter()
            .filter(|alert| alert.enabled)
            .filter_map(|alert| alert.silenced_until)
            .map(|until| until.to_utc())
            .filter(|until| *until > now.utc)
            .min();
    }

    fn readings_arrived(&mut self, result: Result<Vec<DeviceStatus>, ApiError>, now: Now) {
        match result {
            Ok(status) => self.daemon.status = status,
            Err(err) => debug!("Could not read the sensors: {err}"),
        }
        self.readings = self
            .readings
            .filter(|poll| now.instant < poll.until)
            .map(|poll| ReadingsPoll {
                next: Some(now.instant + READINGS_INTERVAL),
                ..poll
            });
    }
}

/// The level of a daemon log line, `[timestamp LEVEL ...]`. Only the word after the timestamp
/// counts: any message may quote ERROR or WARN.
fn log_level(line: &str) -> Option<&str> {
    let (_, rest) = line.strip_prefix('[')?.split_once(' ')?;
    rest.split(|c: char| c.is_ascii_alphabetic().not()).next()
}

#[cfg(test)]
#[path = "core_tests.rs"]
mod tests;

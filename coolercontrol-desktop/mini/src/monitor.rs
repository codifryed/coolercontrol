// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The connection to the daemon and everything now on show.

use crate::bridge::ffi::{Chart, Colors, Hover, Overview, Size, TableRow, Tick};
use crate::catalog::{Catalog, Selection};
use crate::chart::TimeChart;
use crate::format::{mini_text, Texts};
use crate::history::History;
use crate::memory::Memory;
use crate::table::Totals;
use crate::theme::{SystemPalette, Theme};
use chrono::TimeDelta;
use coolercontrol_client::api::{ApiError, DaemonClient, DeviceStatus, Mode};
use coolercontrol_client::settings::Settings;
use coolercontrol_client::ui_settings::{ChartType, Dashboard, DataType, UiSettings};
use log::{debug, warn};
use serde::Deserialize;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

const EVENT_KINDS: &str = "status,modes";
const RETRY_INTERVAL: Duration = Duration::from_secs(2);
/// Until the web UI has saved any, it shows this one.
const DEFAULT_DASHBOARD: &str = "System";

pub struct Monitor {
    state: Shared,
    work: Sender<Work>,
    settings: Settings,
}

type Shared = Arc<Mutex<State>>;

/// Requests to the daemon, which must not hold up the window.
enum Work {
    LoadView,
    LoadModes,
    ActivateMode(String),
}

struct State {
    link: Link,
    ui: UiSettings,
    catalog: Catalog,
    poll_rate: f64,
    modes: Vec<Mode>,
    active_mode: Option<String>,
    view: View,
    /// Tells an answer for a dashboard that is no longer on show.
    view_number: u64,
    texts: Texts,
    system: SystemPalette,
    high_contrast: bool,
    /// The `host:port` the memory is filed under.
    daemon: String,
    memory: Memory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Connecting,
    Connected,
    Lost,
    LoginNeeded,
    UntrustedCertificate,
}

#[derive(Default)]
struct View {
    dashboard: Dashboard,
    selection: Selection,
    content: Content,
}

enum Content {
    Chart(History),
    Table(Totals),
}

impl Default for Content {
    fn default() -> Self {
        Self::Chart(History::default())
    }
}

/// What the daemon knows that rarely changes.
struct Base {
    ui: UiSettings,
    catalog: Catalog,
    poll_rate: f64,
    modes: Vec<Mode>,
    active_mode: Option<String>,
}

#[derive(Deserialize)]
struct StatusEvent {
    devices: Vec<DeviceStatus>,
}

impl Monitor {
    pub fn start(settings: Settings, config_dir: &Path, wake: fn()) -> Self {
        let connection = settings.current();
        let client = DaemonClient::new(
            &connection,
            settings.tls_pin(&connection),
            settings.access_token(&connection),
        );
        let state = Arc::new(Mutex::new(State::new(
            Texts::new(&settings),
            connection.key(),
            Memory::load(config_dir),
        )));
        let (work, queue) = mpsc::channel();
        let worker = Worker {
            client,
            state: Arc::clone(&state),
            wake,
        };
        let listener = worker.clone();
        let listener_work = work.clone();
        thread::spawn(move || worker.run(&queue));
        thread::spawn(move || listener.listen(&listener_work));
        Self {
            state,
            work,
            settings,
        }
    }

    pub fn overview(&self) -> Overview {
        lock(&self.state).overview(&self.settings)
    }

    pub fn colors(&self) -> Colors {
        lock(&self.state).colors()
    }

    pub fn chart(&self, height: f64) -> Chart {
        let state = lock(&self.state);
        let chart = state.time_chart().map(|chart| chart.draw(height));
        chart.unwrap_or_default()
    }

    pub fn time_ticks(&self, width: f64, rem: f64) -> Vec<Tick> {
        let state = lock(&self.state);
        let ticks = state.time_chart().map(|chart| chart.time_ticks(width, rem));
        ticks.unwrap_or_default()
    }

    pub fn hover(&self, x: f64, y: f64, all: bool) -> Hover {
        let state = lock(&self.state);
        let hover = state.time_chart().map(|chart| chart.hover(x, y, all));
        hover.unwrap_or_default()
    }

    pub fn table(&self) -> Vec<TableRow> {
        let state = lock(&self.state);
        match &state.view.content {
            Content::Table(totals) => {
                totals.rows(&state.catalog, state.ui.frequency_precision, &state.texts)
            }
            Content::Chart(_) => Vec::new(),
        }
    }

    pub fn text(&self, key: &str, fallback: &str) -> String {
        mini_text(&self.settings, key, fallback)
    }

    pub fn window_size(&self) -> Size {
        let state = lock(&self.state);
        Size {
            width: state.memory.width,
            height: state.memory.height,
        }
    }

    pub fn save_window_size(&self, size: Size) {
        let mut state = lock(&self.state);
        (state.memory.width, state.memory.height) = (size.width, size.height);
        state.memory.save();
    }

    pub fn select_dashboard(&self, index: i32) {
        if lock(&self.state).select_dashboard(index) {
            self.request(Work::LoadView);
        }
    }

    pub fn activate_mode(&self, index: i32) {
        let uid = at(&lock(&self.state).modes, index).map(|mode| mode.uid.clone());
        if let Some(uid) = uid {
            self.request(Work::ActivateMode(uid));
        }
    }

    pub fn set_system_palette(&self, json: &str, high_contrast: bool) {
        let system = if json.is_empty() {
            SystemPalette::default()
        } else {
            serde_json::from_str(json).unwrap_or_else(|err| {
                warn!("Ignoring the desktop's colours: {err}");
                SystemPalette::default()
            })
        };
        let mut state = lock(&self.state);
        state.system = system;
        state.high_contrast = high_contrast;
    }

    fn request(&self, work: Work) {
        let _ = self.work.send(work);
    }
}

/// A panic in one thread must not take the window with it.
fn lock(state: &Shared) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn at<T>(items: &[T], index: i32) -> Option<&T> {
    items.get(usize::try_from(index).ok()?)
}

fn index_of<T>(items: &[T], wanted: impl Fn(&T) -> bool) -> i32 {
    items
        .iter()
        .position(wanted)
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1)
}

impl State {
    fn new(texts: Texts, daemon: String, memory: Memory) -> Self {
        Self {
            link: Link::Connecting,
            ui: UiSettings::default(),
            catalog: Catalog::default(),
            poll_rate: 1.0,
            modes: Vec::new(),
            active_mode: None,
            view: View::default(),
            view_number: 0,
            texts,
            system: SystemPalette::default(),
            high_contrast: false,
            daemon,
            memory,
        }
    }

    fn overview(&self, settings: &Settings) -> Overview {
        let text = |key: &str, fallback: &str| mini_text(settings, key, fallback);
        let message = match self.link {
            Link::Connected => String::new(),
            Link::Connecting => text("connecting", "Connecting\u{2026}"),
            Link::Lost => text(
                "connectionLost",
                "Connection to the daemon lost. Reconnecting\u{2026}",
            ),
            Link::LoginNeeded => text("loginNeeded", "Log in with the full window first."),
            Link::UntrustedCertificate => text(
                "untrustedCertificate",
                "The daemon's certificate is not trusted. Open the full window to check it.",
            ),
        };
        Overview {
            dashboards: self
                .ui
                .dashboards
                .iter()
                .map(|dashboard| dashboard.name.clone())
                .collect(),
            dashboard: index_of(&self.ui.dashboards, |dashboard| {
                dashboard.uid == self.view.dashboard.uid
            }),
            modes: self.modes.iter().map(|mode| mode.name.clone()).collect(),
            mode: index_of(&self.modes, |mode| {
                Some(&mode.uid) == self.active_mode.as_ref()
            }),
            is_table: matches!(self.view.content, Content::Table(_)),
            message,
            line_width: self.ui.chart_line_scale,
        }
    }

    fn colors(&self) -> Colors {
        let theme = Theme::new(&self.ui, &self.system, self.high_contrast);
        Colors {
            accent: theme.accent.argb(),
            on_accent: theme.on_accent().argb(),
            background: theme.background.argb(),
            surface: theme.surface.argb(),
            border: theme.border.argb(),
            text: theme.text.argb(),
            text_secondary: theme.text_secondary.argb(),
            dark: theme.is_dark(),
            system_fonts: self.ui.interface_font == "system",
        }
    }

    fn time_chart(&self) -> Option<TimeChart<'_>> {
        match &self.view.content {
            Content::Chart(history) => Some(TimeChart {
                history,
                catalog: &self.catalog,
                dashboard: &self.view.dashboard,
                ui: &self.ui,
                texts: &self.texts,
            }),
            Content::Table(_) => None,
        }
    }

    /// Everything the daemon sent, with the dashboard to start with: the one last picked, or else
    /// the home dashboard.
    fn connected(&mut self, mut base: Base) {
        if base.ui.dashboards.is_empty() {
            base.ui.dashboards.push(Dashboard {
                name: DEFAULT_DASHBOARD.to_owned(),
                data_types: vec![DataType::Temp, DataType::Duty, DataType::Load],
                ..Dashboard::default()
            });
        }
        let exists = |uid: &&String| base.ui.dashboards.iter().any(|item| item.uid == **uid);
        let uid = self
            .memory
            .dashboards
            .get(&self.daemon)
            .filter(exists)
            .or(base.ui.home_dashboard.as_ref())
            .cloned()
            .unwrap_or_default();
        self.link = Link::Connected;
        self.ui = base.ui;
        self.catalog = base.catalog;
        self.poll_rate = base.poll_rate;
        self.modes = base.modes;
        self.active_mode = base.active_mode;
        self.show(&uid);
    }

    /// Falls back to the first dashboard.
    fn show(&mut self, uid: &str) {
        let dashboards = &self.ui.dashboards;
        let wanted = dashboards.iter().find(|dashboard| dashboard.uid == uid);
        let Some(dashboard) = wanted.or(dashboards.first()).cloned() else {
            return;
        };
        self.view = View {
            selection: Selection::new(&dashboard, &self.ui),
            content: match dashboard.chart_type {
                ChartType::TimeChart => Content::Chart(History::new(self.samples_max(&dashboard))),
                ChartType::Table => Content::Table(Totals::default()),
            },
            dashboard,
        };
        self.view_number += 1;
    }

    fn samples_max(&self, dashboard: &Dashboard) -> usize {
        let samples = f64::from(dashboard.time_range_seconds) / self.poll_rate.max(0.1);
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let samples = samples as usize;
        samples.max(2)
    }

    /// Whether that is another dashboard.
    fn select_dashboard(&mut self, index: i32) -> bool {
        let Some(dashboard) = at(&self.ui.dashboards, index) else {
            return false;
        };
        let uid = dashboard.uid.clone();
        if uid == self.view.dashboard.uid {
            return false;
        }
        self.show(&uid);
        self.memory.dashboards.insert(self.daemon.clone(), uid);
        self.memory.save();
        true
    }

    fn push(&mut self, latest: &[DeviceStatus]) {
        let View {
            selection, content, ..
        } = &mut self.view;
        match content {
            Content::Chart(history) => {
                history.push_latest(selection, latest);
                history.sort_lines(|a, b| self.catalog.compare(a, b));
            }
            Content::Table(totals) => totals.push(selection, latest),
        }
    }

    fn loaded(&mut self, view_number: u64, mut content: Content) {
        if view_number != self.view_number {
            return;
        }
        if let (Content::Chart(loaded), Content::Chart(live)) = (&mut content, &self.view.content) {
            loaded.continue_with(live);
            loaded.sort_lines(|a, b| self.catalog.compare(a, b));
        }
        self.view.content = content;
    }
}

#[derive(Clone)]
struct Worker {
    client: DaemonClient,
    state: Shared,
    wake: fn(),
}

impl Worker {
    fn run(&self, queue: &Receiver<Work>) {
        for work in queue {
            let result = match work {
                Work::LoadView => self.load_view(),
                Work::LoadModes => self.load_modes(),
                // The daemon announces the change, which loads the modes again.
                Work::ActivateMode(uid) => self.client.activate_mode(&uid),
            };
            if let Err(err) = result {
                warn!("A request to the daemon failed: {err}");
                if matches!(err, ApiError::Unauthorized) {
                    lock(&self.state).link = Link::LoginNeeded;
                }
            }
            (self.wake)();
        }
    }

    fn load_modes(&self) -> Result<(), ApiError> {
        let modes = self.client.modes()?;
        let active = self.client.active_mode()?;
        let mut state = lock(&self.state);
        (state.modes, state.active_mode) = (modes, active);
        Ok(())
    }

    fn load_view(&self) -> Result<(), ApiError> {
        let (number, dashboard, selection, samples_max) = {
            let state = lock(&self.state);
            (
                state.view_number,
                state.view.dashboard.clone(),
                state.view.selection.clone(),
                state.samples_max(&state.view.dashboard),
            )
        };
        let latest = self.client.latest_status()?;
        let content = match dashboard.chart_type {
            ChartType::Table => {
                Content::Table(Totals::load(&selection, &latest, &self.client.stats()?))
            }
            ChartType::TimeChart => {
                let newest = latest
                    .iter()
                    .filter_map(|device| Some(device.status_history.last()?.timestamp))
                    .max();
                // Counted from the daemon's clock, which need not agree with this machine's.
                let range = TimeDelta::seconds(dashboard.time_range_seconds.into());
                let since = newest.unwrap_or_default() - range;
                let history = self.client.status_since(since)?;
                Content::Chart(History::load(samples_max, &selection, &history))
            }
        };
        lock(&self.state).loaded(number, content);
        Ok(())
    }

    /// Stays connected until the program ends, or until only the full window can help.
    fn listen(&self, work: &Sender<Work>) {
        loop {
            let link = match self.follow(work) {
                Ok(()) => Link::Lost,
                Err(ApiError::Unauthorized) => Link::LoginNeeded,
                Err(ApiError::UntrustedCertificate) => Link::UntrustedCertificate,
                Err(err) => {
                    debug!("No connection to the daemon: {err}");
                    Link::Lost
                }
            };
            lock(&self.state).link = link;
            (self.wake)();
            if link != Link::Lost {
                return;
            }
            thread::sleep(RETRY_INTERVAL);
        }
    }

    fn follow(&self, work: &Sender<Work>) -> Result<(), ApiError> {
        // Opened first, so that no reading falls between the history and the stream.
        let mut events = self.client.events(EVENT_KINDS)?;
        let base = self.load_base()?;
        lock(&self.state).connected(base);
        let _ = work.send(Work::LoadView);
        while let Ok(Some(event)) = events.next_event() {
            match event.name.as_str() {
                "status" => match serde_json::from_str::<StatusEvent>(&event.data) {
                    Ok(status) => lock(&self.state).push(&status.devices),
                    Err(err) => warn!("Ignoring an unreadable reading: {err}"),
                },
                "mode" => {
                    let _ = work.send(Work::LoadModes);
                    continue;
                }
                _ => continue,
            }
            (self.wake)();
        }
        Ok(())
    }

    fn load_base(&self) -> Result<Base, ApiError> {
        let client = &self.client;
        let ui = client.ui_settings()?;
        let overrides = client.name_overrides()?;
        Ok(Base {
            catalog: Catalog::new(client.devices()?, &ui, &overrides, &client.latest_status()?),
            ui,
            poll_rate: client.poll_rate()?,
            modes: client.modes()?,
            active_mode: client.active_mode()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    fn state(memory: &str) -> State {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mini.json"), memory).unwrap();
        State::new(
            Texts::default(),
            "localhost:11987".to_owned(),
            Memory::load(dir.path()),
        )
    }

    fn base(ui: &str) -> Base {
        Base {
            ui: serde_json::from_str(ui).unwrap(),
            catalog: Catalog::default(),
            poll_rate: 0.5,
            modes: vec![Mode {
                uid: "m".to_owned(),
                name: "Silent".to_owned(),
            }],
            active_mode: Some("m".to_owned()),
        }
    }

    fn reading(second: u32) -> Vec<DeviceStatus> {
        serde_json::from_str(&format!(
            r#"[{{"uid":"d","status_history":[{{"timestamp":"2026-01-01T00:00:{second:02}Z",
                "temps":[{{"name":"t","temp":{second}}}]}}]}}]"#
        ))
        .unwrap()
    }

    const THREE: &str = r#"{"homeDashboard":"b","dashboards":[{"uid":"a","name":"A"},
        {"uid":"b","name":"B"},{"uid":"c","name":"C","chartType":"Table"}]}"#;

    #[test]
    fn opens_on_the_home_dashboard_until_another_was_picked() {
        let mut fresh = state("{}");
        fresh.connected(base(THREE));
        assert_eq!(fresh.view.dashboard.name, "B");
        let mut picked = state(r#"{"dashboards":{"localhost:11987":"c"}}"#);
        picked.connected(base(THREE));
        assert_eq!(picked.view.dashboard.name, "C");
        let mut deleted = state(r#"{"dashboards":{"localhost:11987":"gone"}}"#);
        deleted.connected(base(THREE));
        assert_eq!(deleted.view.dashboard.name, "B");
    }

    #[test]
    fn a_daemon_without_dashboards_shows_the_default_one() {
        let mut state = state("{}");
        state.connected(base("{}"));
        let overview = state.overview(&Settings::default());
        assert_eq!(overview.dashboards, ["System"]);
        assert_eq!((overview.dashboard, overview.mode), (0, 0));
        assert_eq!(overview.message, "");
    }

    #[test]
    fn a_late_answer_for_another_dashboard_is_dropped() {
        let mut state = state("{}");
        state.connected(base(THREE));
        let asked_for = state.view_number;
        assert!(state.select_dashboard(2));
        assert!(state.select_dashboard(2).not(), "already on show");
        assert!(state.select_dashboard(9).not(), "does not exist");
        state.loaded(asked_for, Content::Chart(History::new(9)));
        assert!(matches!(state.view.content, Content::Table(_)));
    }

    #[test]
    fn readings_during_the_load_stay() {
        let mut state = state("{}");
        state.connected(base(THREE));
        state.push(&reading(2));
        let selection = state.view.selection.clone();
        let loaded = History::load(9, &selection, &reading(1));
        state.loaded(state.view_number, Content::Chart(loaded));
        let chart = state.time_chart().unwrap();
        assert_eq!(chart.history.times().len(), 2);
    }

    #[test]
    fn the_message_replaces_the_dashboard_only_without_a_connection() {
        let mut state = state("{}");
        let message = |state: &State| state.overview(&Settings::default()).message;
        assert_eq!(message(&state), "Connecting\u{2026}");
        state.link = Link::LoginNeeded;
        assert_eq!(message(&state), "Log in with the full window first.");
        state.connected(base(THREE));
        assert_eq!(message(&state), "");
    }

    #[test]
    fn a_dashboard_keeps_as_many_samples_as_its_range_needs() {
        let mut state = state("{}");
        state.connected(base(THREE));
        assert_eq!(state.samples_max(&Dashboard::default()), 120);
    }
}

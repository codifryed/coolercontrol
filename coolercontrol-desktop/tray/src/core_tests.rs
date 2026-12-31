// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use chrono::TimeDelta;
use coolercontrol_client::api::HealthDetails;

const TOKEN: (&str, &str) = ("daemonAccessTokens/localhost:11987", "cc_test");
const IN_TRAY: (&str, &str) = ("startInTray", "true");
const QUIT: [Effect; 3] = [
    Effect::TellWindow(Program::Full, ToWindow::Quit),
    Effect::TellWindow(Program::Mini, ToWindow::Quit),
    Effect::Exit,
];

/// Drives a core with a clock of its own.
struct Rig {
    core: Core,
    now: Now,
}

impl Rig {
    fn start<const N: usize>(values: [(&str, &str); N]) -> (Self, Vec<Effect>) {
        Self::start_with(values, None)
    }

    fn start_with<const N: usize>(
        values: [(&str, &str); N],
        token: Option<&str>,
    ) -> (Self, Vec<Effect>) {
        let now = Now {
            instant: Instant::now(),
            utc: Utc::now(),
        };
        let (core, effects) =
            Core::start(Settings::from(values), false, token.map(str::to_owned), now);
        (Self { core, now }, effects)
    }

    /// Connected, with the Mini Monitor chosen and shown.
    fn with_mini() -> Self {
        let mut rig = Self::connected();
        rig.send(Event::ToggleMini(None));
        assert_eq!(rig.send(Event::ToggleWindow(None)), [open_mini()]);
        assert_eq!(
            rig.send(Event::Window(Program::Mini, FromWindow::Shown)),
            []
        );
        rig
    }

    /// Logged in, connected, streaming, no window.
    fn connected() -> Self {
        let (mut rig, _) = Self::start([TOKEN, IN_TRAY]);
        rig.answer(Answer::Health(Ok(Health::default())));
        rig
    }

    fn send(&mut self, event: Event) -> Vec<Effect> {
        self.core.handle(event, self.now)
    }

    fn answer(&mut self, answer: Answer) -> Vec<Effect> {
        self.send(Event::Answer(1, answer))
    }

    fn stream(&mut self, name: &str, data: &str) -> Vec<Effect> {
        self.answer(Answer::Stream(sse::Event {
            name: name.to_owned(),
            data: data.to_owned(),
        }))
    }

    fn unreachable(&mut self) -> Vec<Effect> {
        self.answer(Answer::Health(Err(ApiError::Unreachable(
            "gone".to_owned(),
        ))))
    }

    /// Moves the clock to the next deadline.
    fn wait(&mut self) -> Vec<Effect> {
        let at = self.core.deadline(self.now).expect("something is due");
        self.advance(at - self.now.instant);
        self.core.on_time(self.now)
    }

    fn advance(&mut self, by: Duration) {
        self.now.instant += by;
        self.now.utc += TimeDelta::from_std(by).unwrap();
    }

    fn alert(&self) -> bool {
        self.core.view().alert
    }
}

fn open(command: ToWindow) -> Effect {
    Effect::OpenWindow {
        program: Program::Full,
        command,
        token: None,
    }
}

fn open_mini() -> Effect {
    Effect::OpenWindow {
        program: Program::Mini,
        command: ToWindow::Show,
        token: None,
    }
}

fn tell(program: Program, message: ToWindow) -> Effect {
    Effect::TellWindow(program, message)
}

fn notices(effects: &[Effect]) -> Vec<&str> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Notify(notice) => Some(notice.title.as_str()),
            _ => None,
        })
        .collect()
}

fn alerts(json: &str) -> Answer {
    Answer::Alerts(Ok(serde_json::from_str(json).unwrap()))
}

#[test]
fn a_login_into_the_tray_starts_no_window() {
    let (mut rig, effects) = Rig::start([TOKEN, IN_TRAY]);
    assert!(matches!(
        effects[..],
        [Effect::Connect(_), Effect::Request(Request::Health)]
    ));
    let effects = rig.answer(Answer::Health(Ok(Health::default())));
    assert!(effects.contains(&Effect::OpenStream));
    assert_eq!(notices(&effects), [""; 0]);
    // The wait for a tray ends quietly when there is one.
    assert_eq!(rig.wait(), []);
}

#[test]
fn the_window_opens_unless_it_should_start_in_the_tray() {
    let (_, effects) = Rig::start([TOKEN]);
    assert_eq!(effects.last(), Some(&open(ToWindow::Show)));
}

#[test]
fn a_window_that_opens_at_once_takes_the_focus_token_of_the_start() {
    let opened = Effect::OpenWindow {
        program: Program::Full,
        command: ToWindow::Show,
        token: Some("focus".to_owned()),
    };
    for logged_in_or_not in [TOKEN, IN_TRAY] {
        let (_, effects) = Rig::start_with([logged_in_or_not], Some("focus"));
        assert_eq!(effects.last(), Some(&opened));
    }
    let (mut rig, _) = Rig::start_with([TOKEN, IN_TRAY], Some("focus"));
    rig.answer(Answer::Health(Ok(Health::default())));
    rig.send(Event::TrayAvailable(false));
    assert_eq!(rig.wait(), [open(ToWindow::Show)]);
}

#[test]
fn without_a_login_only_the_window_opens_and_only_once() {
    let (rig, effects) = Rig::start([IN_TRAY]);
    assert!(matches!(effects[0], Effect::Connect(_)));
    assert_eq!(effects[1..], [open(ToWindow::Show)]);
    assert_eq!(rig.core.deadline(rig.now), None);
}

#[test]
fn a_rejected_token_opens_the_window_until_a_new_one_is_saved() {
    let (mut rig, _) = Rig::start([TOKEN, IN_TRAY]);
    let unauthorized = || Answer::Health(Err(ApiError::Unauthorized));
    assert_eq!(rig.answer(unauthorized()), [open(ToWindow::Show)]);
    rig.send(Event::Window(Program::Full, FromWindow::Hidden));
    // Other settings changing is no reason to try the same token again.
    let same = Settings::from([TOKEN, ("closeToTray", "true")]);
    assert_eq!(rig.send(Event::Settings(same)), []);
    let new = Settings::from([("daemonAccessTokens/localhost:11987", "cc_new")]);
    let effects = rig.send(Event::Settings(new));
    assert!(matches!(
        &effects[..],
        [Effect::Connect(target), Effect::Request(Request::Health)]
            if target.token.as_deref() == Some("cc_new")
    ));
}

#[test]
fn a_desktop_without_a_tray_gets_the_window() {
    let (mut rig, _) = Rig::start([TOKEN, IN_TRAY]);
    rig.answer(Answer::Health(Ok(Health::default())));
    rig.send(Event::TrayAvailable(false));
    assert_eq!(rig.wait(), [open(ToWindow::Show)]);
}

#[test]
fn a_panel_that_starts_late_still_counts_as_a_tray() {
    let (mut rig, _) = Rig::start([TOKEN, IN_TRAY]);
    rig.answer(Answer::Health(Ok(Health::default())));
    rig.send(Event::TrayAvailable(false));
    rig.advance(Duration::from_secs(4));
    rig.send(Event::TrayAvailable(true));
    assert_eq!(rig.wait(), []);
}

#[test]
fn a_click_shows_and_hides_the_window() {
    let mut rig = Rig::connected();
    assert!(rig.core.view().window_shown.not());
    let effects = rig.send(Event::ToggleWindow(Some("t".to_owned())));
    assert_eq!(
        effects,
        [Effect::OpenWindow {
            program: Program::Full,
            command: ToWindow::Show,
            token: Some("t".to_owned())
        }]
    );
    rig.send(Event::Window(Program::Full, FromWindow::Shown));
    assert!(rig.core.view().window_shown);
    assert_eq!(
        rig.send(Event::ToggleWindow(None)),
        [Effect::TellWindow(Program::Full, ToWindow::Hide)]
    );
    assert!(rig.core.view().window_shown.not());
}

#[test]
fn a_click_that_crosses_with_the_window_ending_starts_it_again() {
    let mut rig = Rig::connected();
    rig.send(Event::ToggleWindow(None));
    rig.send(Event::Window(Program::Full, FromWindow::Shown));
    rig.send(Event::Window(Program::Full, FromWindow::Hidden));
    let open_page = || Event::OpenSensor {
        route: "#/a".to_owned(),
        token: None,
    };
    rig.send(open_page());
    let again = [open(ToWindow::Open("#/a".to_owned()))];
    assert_eq!(rig.send(Event::WindowExited(Program::Full, true)), again);
    // Once: a window that cannot stay open must not be restarted for ever.
    assert_eq!(rig.send(Event::WindowExited(Program::Full, true)), []);
    rig.send(open_page());
    assert_eq!(rig.send(Event::WindowExited(Program::Full, false)), []);
    assert!(rig.core.view().window_shown.not());
}

#[test]
fn the_window_opens_again_where_it_ended() {
    let mut rig = Rig::connected();
    rig.send(Event::ToggleWindow(None));
    rig.send(Event::Window(Program::Full, FromWindow::Shown));
    rig.send(Event::Window(Program::Full, FromWindow::Hidden));
    rig.send(Event::Window(
        Program::Full,
        FromWindow::LastPage("#/cooling".to_owned()),
    ));
    rig.send(Event::WindowExited(Program::Full, true));
    let there = ToWindow::Open("#/cooling".to_owned());
    assert_eq!(rig.send(Event::ToggleWindow(None)), [open(there)]);
}

#[test]
fn a_short_loss_is_not_reported() {
    let mut rig = Rig::connected();
    assert_eq!(rig.answer(Answer::StreamEnded(None)), []);
    assert_eq!(rig.wait(), [Effect::Request(Request::Health)]);
    assert_eq!(rig.unreachable(), []);
    rig.wait();
    let effects = rig.answer(Answer::Health(Ok(Health::default())));
    assert_eq!(notices(&effects), [""; 0]);
    assert!(effects.contains(&Effect::TellWindow(Program::Full, ToWindow::Reconnected)));
    assert!(rig.alert().not());
}

#[test]
fn a_real_loss_is_reported_once_and_so_is_its_end() {
    let mut rig = Rig::connected();
    rig.answer(Answer::StreamEnded(None));
    let mut reported = Vec::new();
    for _ in 0..20 {
        rig.wait();
        reported.extend(rig.unreachable());
    }
    assert_eq!(notices(&reported), ["Daemon Disconnected"]);
    assert!(rig.alert());
    let effects = rig.answer(Answer::Health(Ok(Health::default())));
    assert_eq!(notices(&effects), ["Daemon Connection Restored"]);
    assert!(rig.alert().not());
}

#[test]
fn a_daemon_that_was_never_reached_is_not_called_lost() {
    let (mut rig, _) = Rig::start([TOKEN, IN_TRAY]);
    let mut reported = rig.unreachable();
    for _ in 0..8 {
        rig.wait();
        reported.extend(rig.unreachable());
    }
    assert_eq!(notices(&reported), ["Daemon Connection Error"]);
}

#[test]
fn a_refused_stream_is_retried_ever_less_often() {
    let mut rig = Rig::connected();
    let mut waits = Vec::new();
    for _ in 0..7 {
        let refused = Answer::StreamEnded(Some(ApiError::Refused(404)));
        assert_eq!(rig.answer(refused), []);
        let before = rig.now.instant;
        while rig.wait() != [Effect::OpenStream] {}
        waits.push((rig.now.instant - before).as_secs());
    }
    assert_eq!(waits, [2, 4, 8, 16, 32, 60, 60]);
    assert!(rig.alert().not());
}

#[test]
fn a_stream_that_needs_a_login_opens_the_window_instead_of_looping() {
    let mut rig = Rig::connected();
    let unauthorized = Answer::StreamEnded(Some(ApiError::Unauthorized));
    assert_eq!(rig.answer(unauthorized), [open(ToWindow::Show)]);
}

#[test]
fn a_window_that_runs_is_told_to_replace_a_rejected_token() {
    let rejected = || Answer::StreamEnded(Some(ApiError::Unauthorized));
    let login = || tell(Program::Full, ToWindow::LoginNeeded);
    let mut shown = Rig::connected();
    shown.send(Event::ToggleWindow(None));
    shown.send(Event::Window(Program::Full, FromWindow::Shown));
    assert_eq!(shown.answer(rejected()), [login()]);
    let mut hidden = Rig::connected();
    hidden.send(Event::ToggleWindow(None));
    hidden.send(Event::Window(Program::Full, FromWindow::Shown));
    hidden.send(Event::Window(Program::Full, FromWindow::Hidden));
    assert_eq!(hidden.answer(rejected()), [open(ToWindow::Show), login()]);
}

#[test]
fn a_daemon_that_rejects_every_token_asks_for_one_login() {
    let rejected = || Answer::Health(Err(ApiError::Unauthorized));
    let save = |token| Settings::from([("daemonAccessTokens/localhost:11987", token)]);
    let mut rig = Rig::connected();
    rig.send(Event::ToggleWindow(None));
    rig.send(Event::Window(Program::Full, FromWindow::Shown));
    assert_eq!(rig.answer(rejected()).len(), 1);
    rig.send(Event::Window(Program::Full, FromWindow::Hidden));
    // The window drops the rejected token, then saves a new one.
    let effects = rig.send(Event::Settings(Settings::from([IN_TRAY])));
    assert!(matches!(effects[..], [Effect::Connect(_)]));
    rig.send(Event::Settings(save("cc_new")));
    assert_eq!(rig.answer(rejected()), []);
    // One that worked for a while is worth another login.
    rig.send(Event::Settings(save("cc_good")));
    rig.answer(Answer::Health(Ok(Health::default())));
    assert_eq!(rig.answer(rejected()).len(), 2);
}

#[test]
fn a_trusted_certificate_leaves_the_login_request_unused() {
    let mut rig = Rig::connected();
    rig.send(Event::ToggleWindow(None));
    rig.send(Event::Window(Program::Full, FromWindow::Shown));
    let untrusted = Answer::Health(Err(ApiError::UntrustedCertificate));
    assert_eq!(rig.answer(untrusted), []);
    let trusted = Settings::from([TOKEN, IN_TRAY, ("tlsPins/localhost:11987", "aa:bb")]);
    let effects = rig.send(Event::Settings(trusted));
    assert!(matches!(
        effects[..],
        [Effect::Connect(_), Effect::Request(Request::Health)]
    ));
    let rejected = Answer::Health(Err(ApiError::Unauthorized));
    let login = tell(Program::Full, ToWindow::LoginNeeded);
    assert_eq!(rig.answer(rejected), [login]);
}

#[test]
fn a_mode_that_needs_a_login_opens_the_window_for_it() {
    let rejected = || Answer::ModeActivated(Err(ApiError::Unauthorized));
    let mut rig = Rig::connected();
    assert_eq!(rig.answer(rejected()), [open(ToWindow::Show)]);
    let login = tell(Program::Full, ToWindow::LoginNeeded);
    assert_eq!(rig.answer(rejected()), [open(ToWindow::Show), login]);
}

#[test]
fn logged_problems_raise_the_badge_until_they_are_seen() {
    let mut rig = Rig::connected();
    let harmless = "[2026-12-23T08:00:00 INFO cc] no ERROR here\n[x DEBUG] WARN";
    assert_eq!(rig.stream("log", harmless), []);
    assert!(rig.alert().not());
    assert_eq!(rig.stream("log", "[2026-12-23T08:00:00 WARN  cc] a"), []);
    assert!(rig.alert());
    let error = "[2026-12-23T08:00:00 ERROR cc] b";
    assert_eq!(notices(&rig.stream("log", error)), ["Daemon Errors"]);
    assert_eq!(rig.stream("log", error), []);
    rig.send(Event::Window(Program::Full, FromWindow::IssuesAcknowledged));
    assert!(rig.alert().not());
}

#[test]
fn errors_from_before_the_connection_count_too() {
    let (mut rig, _) = Rig::start([TOKEN, IN_TRAY]);
    let details = HealthDetails {
        errors: 1,
        ..HealthDetails::default()
    };
    let effects = rig.answer(Answer::Health(Ok(Health { details })));
    assert_eq!(notices(&effects), ["Daemon Errors"]);
    assert!(rig.alert());
}

#[test]
fn the_badge_returns_when_a_silence_ends() {
    let mut rig = Rig::connected();
    let until = (rig.now.utc + TimeDelta::minutes(5)).to_rfc3339();
    let silenced = format!(r#"[{{"state":"Active","silenced_until":"{until}"}}]"#);
    rig.answer(alerts(&silenced));
    assert!(rig.alert().not());
    let mut due = Vec::new();
    while due.is_empty() {
        due = rig.wait();
    }
    assert_eq!(due, [Effect::Request(Request::Alerts)]);
    rig.answer(alerts(&silenced));
    assert!(rig.alert());
    assert_eq!(rig.core.deadline(rig.now), None);
}

#[test]
fn modes_follow_the_daemons_events() {
    let mut rig = Rig::connected();
    let quiet = r#"{"uid":"m1","name":"Quiet"}"#;
    assert_eq!(
        notices(&rig.stream("mode", quiet)),
        ["Mode Quiet Activated"]
    );
    assert_eq!(rig.core.view().active_mode.as_deref(), Some("m1"));
    let again = rig.stream("mode", quiet);
    assert_eq!(notices(&again), ["Mode Quiet Already Active"]);
    assert_eq!(rig.stream("mode", r#"{"uid":null,"name":null}"#), []);
    assert_eq!(rig.core.view().active_mode, None);
}

#[test]
fn modes_the_window_changed_are_fetched_only_with_a_login() {
    let modes_changed = || Event::Window(Program::Full, FromWindow::ModesChanged);
    let fetch = [Effect::Request(Request::Modes)];
    assert_eq!(Rig::connected().send(modes_changed()), fetch);
    assert_eq!(Rig::start([IN_TRAY]).0.send(modes_changed()), []);
}

const PINNED: (&str, &str) = (
    "trayPinnedSensors/localhost:11987",
    r##"[{"deviceUid":"d1","channelName":"fan1","label":"Rear","color":"#ff0000","route":"#/x"}]"##,
);

#[test]
fn readings_are_polled_only_for_a_while_after_the_menu_opens() {
    let (mut rig, _) = Rig::start([TOKEN, IN_TRAY, PINNED]);
    rig.answer(Answer::Health(Ok(Health::default())));
    rig.wait();
    assert_eq!(rig.core.deadline(rig.now), None);
    let effects = rig.send(Event::MenuOpened);
    assert!(effects.contains(&Effect::Request(Request::Status)));
    let status = || {
        let json = r#"[{"uid":"d1","status_history":[{"channels":[{"name":"fan1","rpm":900}]}]}]"#;
        Answer::Status(Ok(serde_json::from_str(json).unwrap()))
    };
    rig.answer(status());
    assert_eq!(rig.core.view().sensors[0].text, "Rear   900 RPM");
    let mut polls = 0;
    while rig.core.deadline(rig.now).is_some() {
        assert_eq!(rig.wait(), [Effect::Request(Request::Status)]);
        rig.answer(status());
        polls += 1;
    }
    assert_eq!(polls, 80);
}

#[test]
fn opening_the_menu_twice_does_not_poll_twice() {
    let (mut rig, _) = Rig::start([TOKEN, IN_TRAY, PINNED]);
    rig.answer(Answer::Health(Ok(Health::default())));
    rig.send(Event::MenuOpened);
    let effects = rig.send(Event::MenuOpened);
    assert!(effects.contains(&Effect::Request(Request::Status)).not());
}

#[test]
fn daemons_are_offered_only_when_there_is_a_choice() {
    let one = [
        TOKEN,
        ("daemonConnections/size", "1"),
        ("daemonConnections/1/host", "localhost"),
    ];
    assert_eq!(Rig::start(one).0.core.view().daemons, []);
    let two = [
        TOKEN,
        ("daemonConnections/size", "2"),
        ("daemonConnections/1/host", "localhost"),
        ("daemonConnections/2/host", "nas"),
        ("daemonConnections/2/name", "Storage"),
    ];
    let (mut rig, _) = Rig::start(two);
    let view = rig.core.view();
    assert_eq!(view.live_daemon, "localhost:11987");
    let nas = &view.daemons[1];
    assert_eq!((nas.0.as_str(), nas.1.as_str()), ("nas:11987", "Storage"));
    let switch = |key: &str| Event::SwitchDaemon {
        key: key.to_owned(),
        token: None,
    };
    assert_eq!(rig.send(switch("localhost:11987")), []);
    let connect = ToWindow::Connect("nas:11987".to_owned());
    assert_eq!(rig.send(switch("nas:11987")), [open(connect)]);
}

#[test]
fn quitting_from_either_side_ends_both() {
    for event in [Event::Quit, Event::Window(Program::Full, FromWindow::Quit)] {
        let effects = Rig::connected().send(event);
        assert_eq!(effects, QUIT);
    }
}

#[test]
fn the_choice_of_window_is_kept_and_opens_nothing_by_itself() {
    let mut rig = Rig::connected();
    let effects = rig.send(Event::ToggleMini(None));
    let told = tell(Program::Full, ToWindow::UseMini(true));
    assert_eq!(effects, [Effect::SaveUseMini(true), told]);
    assert!(rig.core.view().use_mini);
    let (core, effects) = Core::start(Settings::from([TOKEN]), true, None, rig.now);
    assert_eq!(effects.last(), Some(&open_mini()));
    assert!(core.view().use_mini);
}

#[test]
fn a_new_choice_swaps_the_open_window_once_the_other_is_on_screen() {
    let mut rig = Rig::with_mini();
    let effects = rig.send(Event::Window(Program::Mini, FromWindow::UseMini(false)));
    assert_eq!(
        effects,
        [
            Effect::SaveUseMini(false),
            tell(Program::Full, ToWindow::UseMini(false)),
            open(ToWindow::Show)
        ]
    );
    assert_eq!(
        rig.send(Event::Window(Program::Full, FromWindow::Shown)),
        [
            tell(Program::Mini, ToWindow::Hide),
            tell(Program::Full, ToWindow::UseMini(false))
        ]
    );
    rig.send(Event::WindowExited(Program::Mini, true));
    assert!(rig.core.view().window_shown);
}

#[test]
fn a_page_of_the_full_window_replaces_the_mini_monitor_without_changing_the_choice() {
    let mut rig = Rig::with_mini();
    let page = "#/monitoring/dashboards/a".to_owned();
    let link = Event::Window(Program::Mini, FromWindow::OpenFull(page.clone()));
    assert_eq!(rig.send(link), [open(ToWindow::Open(page))]);
    rig.send(Event::Window(Program::Full, FromWindow::Shown));
    // Starting the app again raises what is open.
    assert_eq!(rig.send(Event::ShowRequested(None)), [open(ToWindow::Show)]);
    let hide = [tell(Program::Full, ToWindow::Hide)];
    assert_eq!(rig.send(Event::ToggleWindow(None)), hide);
    assert_eq!(rig.send(Event::ToggleWindow(None)), [open_mini()]);
}

#[test]
fn the_full_window_swaps_back_when_the_mini_monitor_was_already_chosen() {
    let mut rig = Rig::with_mini();
    let link = FromWindow::OpenFull("#/".to_owned());
    rig.send(Event::Window(Program::Mini, link));
    rig.send(Event::Window(Program::Full, FromWindow::Shown));
    let swap = Event::Window(Program::Full, FromWindow::UseMini(true));
    assert_eq!(rig.send(swap), [open_mini()]);
}

#[test]
fn a_window_that_loads_too_late_goes_away_again() {
    let mut rig = Rig::with_mini();
    rig.send(Event::ToggleMini(None));
    let effects = rig.send(Event::ToggleMini(None));
    assert_eq!(effects.last(), Some(&open_mini()));
    let effects = rig.send(Event::Window(Program::Full, FromWindow::Shown));
    assert_eq!(effects[0], tell(Program::Full, ToWindow::Hide));
    assert!(rig.core.view().window_shown);
}

#[test]
fn a_login_needs_the_full_window_whatever_the_choice() {
    let (mut core, effects) =
        Core::start(Settings::from([IN_TRAY]), true, None, Rig::connected().now);
    assert_eq!(effects.last(), Some(&open(ToWindow::Show)));
    let now = Rig::connected().now;
    core.handle(Event::WindowExited(Program::Full, true), now);
    core.handle(Event::WindowExited(Program::Full, true), now);
    assert_eq!(
        core.handle(Event::ToggleWindow(None), now),
        [open(ToWindow::Show)]
    );
}

#[test]
fn closing_the_mini_monitor_keeps_the_tray_unless_the_user_chose_to_quit() {
    let close = || Event::Window(Program::Mini, FromWindow::Closed);
    let mut rig = Rig::with_mini();
    assert_eq!(rig.send(close()), []);
    assert!(rig.core.view().window_shown.not());
    let mut rig = Rig::with_mini();
    let quits = Settings::from([TOKEN, ("closePromptShown", "true")]);
    rig.send(Event::Settings(quits));
    assert_eq!(rig.send(close()), QUIT);
    let mut rig = Rig::with_mini();
    let stays = Settings::from([TOKEN, ("closePromptShown", "true"), ("closeToTray", "true")]);
    rig.send(Event::Settings(stays));
    assert_eq!(rig.send(close()), []);
}

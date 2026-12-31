// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

mod choice;
mod core;
mod daemon;
mod display;
mod icons;
mod instance;
mod notice;
mod readings;
mod tray;
mod window;

use crate::core::{Core, Effect, Event, Now, Program};
use chrono::Utc;
use clap::{ArgAction, Parser};
use coolercontrol_client::link::FromWindow;
use coolercontrol_client::logger;
use coolercontrol_client::settings::Settings;
use daemon::Daemon;
use icons::{IconNames, IconTheme};
use ksni::blocking::{Handle, TrayMethods};
use log::{error, info, warn, LevelFilter};
use notice::Notifier;
use std::ops::Not;
use std::process::{Command, ExitCode};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use std::{env, thread};
use tray::Tray;
use window::Window;
use zbus::blocking::Connection;

/// CoolerControl GUI Desktop Application
///
/// This is the desktop app only. The daemon has its own command line with many more commands and
/// options, see: coolercontrold --help
#[derive(Parser)]
#[command(
    name = "CoolerControl",
    bin_name = "coolercontrol",
    version,
    disable_version_flag = true
)]
// The comments are the help text, where backticks would show.
#[allow(clippy::struct_excessive_bools, clippy::doc_markdown)]
struct Args {
    /// Enable debug output.
    #[arg(short, long)]
    debug: bool,
    /// Enable full debug output. This outputs a lot of data.
    #[arg(long)]
    full_debug: bool,
    /// Disable GPU hardware acceleration.
    #[arg(long)]
    disable_gpu: bool,
    /// Additional Chromium flags to pass to the WebEngine (e.g. "--ozone-platform=wayland").
    #[arg(long, value_name = "flags", allow_hyphen_values = true)]
    chromium_flags: Option<String>,
    /// Clear the browser HTTP cache and exit.
    #[arg(long)]
    clear_cache: bool,
    /// Keep the window's process running while the window is closed to the system tray. Uses
    /// considerably more memory.
    #[arg(long)]
    no_discard: bool,
    /// Print version
    #[arg(short = 'v', short_alias = 'V', long, action = ArgAction::Version)]
    version: (),
}

impl Args {
    fn log_level(&self) -> LevelFilter {
        if self.full_debug {
            LevelFilter::Trace
        } else if self.debug {
            LevelFilter::Debug
        } else {
            LevelFilter::Info
        }
    }

    fn for_mini(&self) -> Vec<String> {
        [(self.debug, "--debug"), (self.full_debug, "--full-debug")]
            .into_iter()
            .filter(|(set, _)| *set)
            .map(|(_, flag)| flag.to_owned())
            .collect()
    }

    fn for_full(&self) -> Vec<String> {
        let mut args: Vec<String> = [
            (self.debug, "--debug"),
            (self.full_debug, "--full-debug"),
            (self.disable_gpu, "--disable-gpu"),
            (self.clear_cache, "--clear-cache"),
            (self.no_discard, "--no-discard"),
        ]
        .into_iter()
        .filter(|(set, _)| *set)
        .map(|(_, flag)| flag.to_owned())
        .collect();
        if let Some(flags) = &self.chromium_flags {
            args.push(format!("--chromium-flags={flags}"));
        }
        args
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    logger::init(args.log_level());
    if args.clear_cache {
        return clear_cache(&args);
    }
    let (events, queue) = mpsc::channel();
    let send = move |event| {
        // Only fails while the app is ending.
        let _ = events.send(event);
    };
    let session_ended = send.clone();
    if let Err(err) = display::watch(move || session_ended(Event::Quit)) {
        error!("Cannot connect to a display: {err}");
        return ExitCode::FAILURE;
    }
    let bus = Connection::session()
        .inspect_err(|err| warn!("Cannot connect to the D-Bus session bus: {err}"))
        .ok();
    // Meant for the window this start should bring up.
    let token = env::var("XDG_ACTIVATION_TOKEN").ok();
    if let Some(bus) = &bus {
        let token = token.clone();
        let show = send.clone();
        match instance::claim(bus, move |token| show(Event::ShowRequested(token)), token) {
            Ok(true) => {}
            Ok(false) => {
                error!(
                    "CoolerControl is already running. Look for its icon in the system tray, or \
                     for its process in the task manager."
                );
                return ExitCode::FAILURE;
            }
            Err(err) => warn!("Cannot tell whether the app already runs: {err}"),
        }
    }
    let settings = Settings::load();
    let delay = settings.startup_delay_secs();
    if delay > 0 {
        info!("Waiting for the startup delay: {delay} s");
        thread::sleep(Duration::from_secs(delay));
    }
    App::start(&args, settings, token, bus, send).run(&queue);
    ExitCode::SUCCESS
}

fn clear_cache(args: &Args) -> ExitCode {
    match Command::new(window::path(Program::Full))
        .args(args.for_full())
        .status()
    {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(err) => {
            error!(
                "Could not start {}: {err}",
                window::path(Program::Full).display()
            );
            ExitCode::FAILURE
        }
    }
}

fn now() -> Now {
    Now {
        instant: Instant::now(),
        utc: Utc::now(),
    }
}

/// Carries out what the core decides.
struct App<S> {
    core: Core,
    daemon: Daemon<S>,
    full: Window,
    mini: Window,
    notifier: Option<Notifier>,
    tray: Option<Handle<Tray>>,
    send: S,
}

impl<S: Fn(Event) + Clone + Send + Sync + 'static> App<S> {
    fn start(
        args: &Args,
        settings: Settings,
        token: Option<String>,
        bus: Option<Connection>,
        send: S,
    ) -> Self {
        let (core, effects) = Core::start(settings, choice::use_mini(), token, now());
        let tray = Tray::new(core.view(), send.clone())
            .assume_sni_available(true)
            .spawn()
            .inspect_err(|err| {
                warn!("Cannot show a tray icon: {err}");
                send(Event::TrayAvailable(false));
            })
            .ok();
        if let (Some(tray), Some(bus)) = (tray.clone(), bus.clone()) {
            // The desktop portal can take seconds to answer at login.
            thread::spawn(move || {
                let icons = IconNames::find(&IconTheme::of_desktop(&bus));
                tray.update(|tray| tray.icons = icons);
            });
        }
        let mut app = Self {
            core,
            daemon: Daemon::new(send.clone()),
            full: Window::new(Program::Full, args.for_full()),
            mini: Window::new(Program::Mini, args.for_mini()),
            notifier: bus.map(Notifier::start),
            tray,
            send,
        };
        app.carry_out(effects);
        app
    }

    fn run(mut self, queue: &Receiver<Event>) {
        loop {
            let event = match self.core.deadline(now()) {
                Some(at) => queue.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => queue.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            let effects = match event {
                Ok(event) => self.handle(event),
                Err(RecvTimeoutError::Timeout) => self.core.on_time(now()),
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if self.carry_out(effects).not() {
                break;
            }
            self.redraw();
        }
        if let Some(tray) = &self.tray {
            tray.shutdown().wait();
        }
        self.daemon.disconnect();
        self.full.wait_for_exit();
        self.mini.wait_for_exit();
    }

    fn handle(&mut self, event: Event) -> Vec<Effect> {
        let event = match event {
            Event::Answer(generation, _) if self.daemon.is_current(generation).not() => {
                return Vec::new();
            }
            Event::Window(_, FromWindow::SettingsChanged) => Event::Settings(Settings::load()),
            Event::WindowExited(program, clean) => {
                self.window(program).forget();
                Event::WindowExited(program, clean)
            }
            event => event,
        };
        self.core.handle(event, now())
    }

    /// False when the app should end.
    fn carry_out(&mut self, effects: Vec<Effect>) -> bool {
        for effect in effects {
            match effect {
                Effect::Connect(target) => self.daemon.connect(target),
                Effect::Request(request) => self.daemon.request(request),
                Effect::OpenStream => self.daemon.open_stream(),
                Effect::OpenWindow {
                    program,
                    command,
                    token,
                } => {
                    let send = self.send.clone();
                    self.window(program).open(&command, token, send);
                }
                Effect::TellWindow(program, message) => self.window(program).tell(&message),
                Effect::SaveUseMini(on) => choice::save_use_mini(on),
                Effect::Notify(notice) => {
                    if let Some(notifier) = &self.notifier {
                        notifier.send(notice);
                    }
                }
                Effect::Exit => return false,
            }
        }
        true
    }

    fn window(&mut self, program: Program) -> &mut Window {
        match program {
            Program::Full => &mut self.full,
            Program::Mini => &mut self.mini,
        }
    }

    fn redraw(&self) {
        let view = self.core.view();
        if let Some(tray) = &self.tray {
            tray.update(|tray| tray.view = view);
        }
    }
}

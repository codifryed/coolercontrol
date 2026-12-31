// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A window program, started when it is needed.

use crate::core::{Event, Program};
use coolercontrol_client::link::{FromWindow, ToWindow, LINK_FLAG};
use log::{debug, error, warn};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use std::{env, thread};

/// Two windows cannot share the browser profile, so a quit that is followed by a new start should
/// find it free.
const EXIT_WAIT: Duration = Duration::from_secs(5);

pub struct Window {
    program: Program,
    args: Vec<String>,
    running: Option<Running>,
}

struct Running {
    socket: UnixStream,
    exited: Receiver<()>,
}

impl Window {
    pub fn new(program: Program, args: Vec<String>) -> Self {
        Self {
            program,
            args,
            running: None,
        }
    }

    /// Starts the window if it is not running.
    pub fn open(
        &mut self,
        command: &ToWindow,
        token: Option<String>,
        send: impl Fn(Event) + Clone + Send + 'static,
    ) {
        if self.running.is_none() {
            match self.start(token.as_deref(), send.clone()) {
                Ok(running) => self.running = Some(running),
                Err(err) => {
                    error!("Could not start {}: {err}", path(self.program).display());
                    send(Event::WindowExited(self.program, false));
                    return;
                }
            }
        } else if let Some(token) = token {
            self.tell(&ToWindow::ActivationToken(token));
        }
        self.tell(command);
    }

    pub fn tell(&mut self, message: &ToWindow) {
        let Some(running) = &mut self.running else {
            return;
        };
        let line = message.to_string();
        // A line break in a page address would smuggle in a second message.
        if line.contains(char::is_control) {
            warn!("Not passing on a message with control characters.");
            return;
        }
        debug!("To the window: {message:?}");
        if let Err(err) = writeln!(running.socket, "{line}") {
            debug!("The window is gone: {err}");
        }
    }

    pub fn forget(&mut self) {
        self.running = None;
    }

    pub fn wait_for_exit(self) {
        if let Some(running) = self.running {
            drop(running.socket);
            let _ = running.exited.recv_timeout(EXIT_WAIT);
        }
    }

    fn start(
        &self,
        token: Option<&str>,
        send: impl Fn(Event) + Clone + Send + 'static,
    ) -> io::Result<Running> {
        let (socket, window_end) = UnixStream::pair()?;
        let mut command = Command::new(path(self.program));
        command
            .args(&self.args)
            .arg(LINK_FLAG)
            .stdin(Stdio::from(OwnedFd::from(window_end)))
            .env_remove("XDG_ACTIVATION_TOKEN");
        if let Some(token) = token {
            command.env("XDG_ACTIVATION_TOKEN", token);
        }
        let child = command.spawn()?;
        // Dropped so that the window holds the only copy of its end.
        drop(command);
        let messages = socket.try_clone()?;
        let (exit, exited) = mpsc::channel();
        let program = self.program;
        let listen = send.clone();
        let reader = thread::spawn(move || read_messages(program, messages, &listen));
        thread::spawn(move || {
            let clean = wait(child);
            // The last messages must arrive before the news that the window is gone.
            let _ = reader.join();
            send(Event::WindowExited(program, clean));
            let _ = exit.send(());
        });
        Ok(Running { socket, exited })
    }
}

fn read_messages(program: Program, socket: UnixStream, send: &impl Fn(Event)) {
    for line in BufReader::new(socket).lines().map_while(Result::ok) {
        match FromWindow::parse(&line) {
            Some(message) => send(Event::Window(program, message)),
            None => debug!("Unknown message from the window: {line}"),
        }
    }
}

fn wait(mut child: Child) -> bool {
    match child.wait() {
        Ok(status) if status.success() => true,
        Ok(status) => {
            warn!("The window ended with {status}");
            false
        }
        Err(err) => {
            warn!("Lost track of the window: {err}");
            false
        }
    }
}

pub fn path(program: Program) -> PathBuf {
    let name = match program {
        Program::Full => "coolercontrol-window",
        Program::Mini => "coolercontrol-mini",
    };
    path_from(&env::current_exe().unwrap_or_default(), name)
}

/// Beside this program in a build folder. Installed, the windows are outside of `PATH`, because
/// users are not meant to run them, and relative to this program, because not every prefix is
/// `/usr`.
fn path_from(tray: &Path, name: &str) -> PathBuf {
    let beside = tray.with_file_name(name);
    if beside.exists() {
        return beside;
    }
    let prefix = tray.parent().and_then(Path::parent);
    prefix
        .unwrap_or(Path::new("/usr"))
        .join("lib/coolercontrol")
        .join(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn finds_the_windows_of_a_build_and_of_an_install() {
        let prefix = tempfile::tempdir().unwrap();
        let tray = prefix.path().join("bin/coolercontrol");
        let installed = prefix.path().join("lib/coolercontrol/coolercontrol-mini");
        assert_eq!(path_from(&tray, "coolercontrol-mini"), installed);

        let beside = prefix.path().join("bin/coolercontrol-mini");
        fs::create_dir(prefix.path().join("bin")).unwrap();
        fs::write(&beside, "").unwrap();
        assert_eq!(path_from(&tray, "coolercontrol-mini"), beside);
    }
}

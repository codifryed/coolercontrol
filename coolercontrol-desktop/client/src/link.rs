// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the tray and the windows it started say to each other: one message per line, over a socket
//! that is the window's standard input. The tray closing its end is what tells an orphaned window
//! to quit. `tray_link.cpp` is the windows' side.

use std::fmt;

/// Tells the window its standard input is the tray's socket.
pub const LINK_FLAG: &str = "--tray-link";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToWindow {
    /// Lets the window take the focus on Wayland. Sent ahead of the message it belongs to.
    ActivationToken(String),
    Show,
    Hide,
    /// Show this page, a `#/...` route the web UI resolved earlier.
    Open(String),
    /// Switch to the saved daemon with this `host:port` key.
    Connect(String),
    /// Show the connection dialog.
    Connections,
    /// The daemon came back, perhaps as another version.
    Reconnected,
    /// The daemon turned the access token down, so the window has to get a new one.
    LoginNeeded,
    /// Whether the Mini Monitor is now the window of choice, for the settings page.
    UseMini(bool),
    Quit,
}

impl fmt::Display for ToWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ActivationToken(token) => write!(f, "activation-token {token}"),
            Self::Show => f.write_str("show"),
            Self::Hide => f.write_str("hide"),
            Self::Open(route) => write!(f, "open {route}"),
            Self::Connect(key) => write!(f, "connect {key}"),
            Self::Connections => f.write_str("connections"),
            Self::Reconnected => f.write_str("reconnected"),
            Self::LoginNeeded => f.write_str("login-needed"),
            Self::UseMini(on) => write!(f, "use-mini {on}"),
            Self::Quit => f.write_str("quit"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromWindow {
    Shown,
    Hidden,
    SettingsChanged,
    ModesChanged,
    AlertsActive(bool),
    /// The user has seen the daemon's logged errors.
    IssuesAcknowledged,
    /// Where the window was when it ended, a `#/...` route.
    LastPage(String),
    /// The user chose which window opens from now on.
    UseMini(bool),
    /// Show this page in the full window, a `#/...` route.
    OpenFull(String),
    /// The user closed the Mini Monitor, which ends it.
    Closed,
    /// The user quit the whole app, not just the window.
    Quit,
}

impl FromWindow {
    pub fn parse(line: &str) -> Option<Self> {
        Some(match line.trim_end() {
            "shown" => Self::Shown,
            "hidden" => Self::Hidden,
            "settings-changed" => Self::SettingsChanged,
            "modes-changed" => Self::ModesChanged,
            "alerts-active true" => Self::AlertsActive(true),
            "alerts-active false" => Self::AlertsActive(false),
            "issues-acknowledged" => Self::IssuesAcknowledged,
            "use-mini true" => Self::UseMini(true),
            "use-mini false" => Self::UseMini(false),
            "closed" => Self::Closed,
            "quit" => Self::Quit,
            line => match line.split_once(' ')? {
                ("last-page", route) => Self::LastPage(route.to_owned()),
                ("open-full", route) => Self::OpenFull(route.to_owned()),
                _ => return None,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_the_window_says() {
        for (line, expected) in [
            ("shown\n", Some(FromWindow::Shown)),
            ("alerts-active true", Some(FromWindow::AlertsActive(true))),
            (
                "last-page #/devices/a%20b",
                Some(FromWindow::LastPage("#/devices/a%20b".to_owned())),
            ),
            (
                "open-full #/monitoring",
                Some(FromWindow::OpenFull("#/monitoring".to_owned())),
            ),
            ("from-a-newer-window", None),
            ("from-a-newer-window x", None),
            ("", None),
        ] {
            assert_eq!(FromWindow::parse(line), expected, "{line}");
        }
    }
}

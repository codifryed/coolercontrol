// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Desktop notifications, sent straight to the notification service: toolkit helpers give too
//! little control over icons and hints, which GNOME and KDE treat differently.

use crate::icons::decode_png;
use log::warn;
use serde::Deserialize;
use std::collections::HashMap;
use std::ops::Not;
use std::sync::mpsc::{self, Sender};
use std::{env, thread};
use zbus::blocking::Connection;
use zbus::zvariant::{StructureBuilder, Value};

use coolercontrol_client::APP_ID;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeIcon {
    Triggered,
    Resolved,
    Error,
    Info,
    Shutdown,
}

impl NoticeIcon {
    fn png(self) -> &'static [u8] {
        match self {
            Self::Triggered => include_bytes!("../../../packaging/metadata/alert-triggered.png"),
            Self::Resolved => include_bytes!("../../../packaging/metadata/alert-resolved.png"),
            Self::Error => include_bytes!("../../../packaging/metadata/alert-error.png"),
            Self::Info => include_bytes!("../../../packaging/metadata/information.png"),
            Self::Shutdown => include_bytes!("../../../packaging/metadata/shutdown.png"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
    pub icon: NoticeIcon,
    pub sound: bool,
    /// 0 low, 1 normal, 2 critical.
    pub urgency: u8,
}

impl Notice {
    fn new(title: impl Into<String>, body: &str, icon: NoticeIcon) -> Self {
        Self {
            title: title.into(),
            body: body.to_owned(),
            icon,
            sound: false,
            urgency: 1,
        }
    }

    pub fn connection_failed() -> Self {
        Self::new(
            "Daemon Connection Error",
            "Connection with the daemon could not be established",
            NoticeIcon::Triggered,
        )
    }

    pub fn connection_lost() -> Self {
        Self::new(
            "Daemon Disconnected",
            "Connection with the daemon has been lost",
            NoticeIcon::Triggered,
        )
    }

    pub fn connection_restored() -> Self {
        Self::new(
            "Daemon Connection Restored",
            "Connection with the daemon has been restored.",
            NoticeIcon::Resolved,
        )
    }

    pub fn daemon_errors() -> Self {
        Self::new(
            "Daemon Errors",
            "The daemon logs contain errors. You should investigate.",
            NoticeIcon::Info,
        )
    }

    pub fn mode(name: &str, already_active: bool) -> Self {
        let what = if already_active {
            "Already Active"
        } else {
            "Activated"
        };
        Self::new(format!("Mode {name} {what}"), "", NoticeIcon::Info)
    }

    /// A notification the daemon asks for on its event stream.
    pub fn from_event(data: &str) -> Option<Self> {
        #[derive(Deserialize)]
        struct NotificationEvent {
            #[serde(default)]
            title: String,
            #[serde(default)]
            body: String,
            #[serde(default)]
            icon: String,
            #[serde(default)]
            audio: bool,
            #[serde(default = "normal")]
            urgency: u8,
        }
        fn normal() -> u8 {
            1
        }
        let event: NotificationEvent = serde_json::from_str(data)
            .inspect_err(|err| warn!("Ignoring an unreadable notification: {err}"))
            .ok()?;
        Some(Self {
            title: event.title,
            body: event.body,
            icon: match event.icon.as_str() {
                "triggered" => NoticeIcon::Triggered,
                "resolved" => NoticeIcon::Resolved,
                "error" => NoticeIcon::Error,
                "shutdown" => NoticeIcon::Shutdown,
                _ => NoticeIcon::Info,
            },
            sound: event.audio,
            urgency: event.urgency.min(2),
        })
    }
}

/// Sends from a thread of its own: a notification service that is slow to start would hold up the
/// tray.
pub struct Notifier {
    queue: Sender<Notice>,
}

impl Notifier {
    pub fn start(bus: Connection) -> Self {
        let (queue, notices) = mpsc::channel();
        thread::spawn(move || {
            for notice in notices {
                if let Err(err) = send(&bus, &notice) {
                    warn!("Could not show the notification {:?}: {err}", notice.title);
                }
            }
        });
        Self { queue }
    }

    pub fn send(&self, notice: Notice) {
        // Only fails when the thread is gone, which ends with the process.
        let _ = self.queue.send(notice);
    }
}

fn send(bus: &Connection, notice: &Notice) -> zbus::Result<()> {
    let no_actions: [&str; 0] = [];
    let default_timeout = -1_i32;
    bus.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "CoolerControl",
            0_u32,
            APP_ID,
            &notice.title,
            escape_markup(&notice.body),
            no_actions,
            hints(notice, is_gnome())?,
            default_timeout,
        ),
    )?;
    Ok(())
}

fn hints(notice: &Notice, gnome: bool) -> zbus::Result<HashMap<&'static str, Value<'static>>> {
    // KDE keeps a notification in its history only with "resident".
    let mut hints = HashMap::from([
        ("resident", Value::from(true)),
        ("urgency", Value::from(notice.urgency)),
    ]);
    if gnome.not() {
        // GNOME misbehaves with this one, and KDE needs it to keep notifications.
        hints.insert("desktop-entry", Value::from(APP_ID));
    }
    if notice.sound {
        hints.insert("sound-name", Value::from("alarm-clock-elapsed"));
    }
    if let Some(image) = decode_png(notice.icon.png()) {
        // width, height, bytes per row, has alpha, bits per sample, channels, RGBA pixels. Inline
        // pixels need no icon theme on the other side.
        let data = StructureBuilder::new()
            .add_field(image.width)
            .add_field(image.height)
            .add_field(image.width * 4)
            .add_field(true)
            .add_field(8_i32)
            .add_field(4_i32)
            .add_field(image.rgba)
            .build()?;
        hints.insert("image-data", Value::from(data));
    }
    Ok(hints)
}

fn is_gnome() -> bool {
    env::var("XDG_CURRENT_DESKTOP").is_ok_and(|name| name.to_lowercase().contains("gnome"))
}

/// Notification bodies may hold markup, so a device or alert name must not be read as some.
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_daemons_notifications() {
        let notice = Notice::from_event(
            r#"{"title":"Hot","body":"a <b>","icon":"triggered","audio":true,"urgency":7}"#,
        )
        .unwrap();
        assert_eq!(notice.icon, NoticeIcon::Triggered);
        assert!(notice.sound);
        assert_eq!(notice.urgency, 2);
        assert_eq!(Notice::from_event("{}").unwrap().urgency, 1);
        assert_eq!(Notice::from_event("nonsense"), None);
    }

    #[test]
    fn names_cannot_inject_markup() {
        assert_eq!(
            escape_markup(r#"<a href="x">&"#),
            "&lt;a href=&quot;x&quot;&gt;&amp;"
        );
    }

    #[test]
    fn hints_follow_the_desktop() {
        let notice = Notice::connection_lost();
        let gnome = hints(&notice, true).unwrap();
        assert!(gnome.contains_key("desktop-entry").not());
        assert!(gnome.contains_key("image-data"));
        assert!(gnome.contains_key("sound-name").not());
        assert!(hints(&notice, false).unwrap().contains_key("desktop-entry"));
        assert_eq!(
            gnome["image-data"].value_signature().to_string(),
            "(iiibiiay)"
        );
    }
}

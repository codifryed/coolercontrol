// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The window's settings file, as it was when read. The window is its only writer and replaces it
//! atomically, so a reader never sees half a write.

use crate::connection::{Connection, DEFAULT_PORT};
use crate::{ini, APP_ID};
use log::warn;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::{env, fs, io};

#[derive(Debug, Clone, Default)]
pub struct Settings {
    values: BTreeMap<String, String>,
}

/// A sensor the user pinned, resolved by the web UI: its colour, page and unit rules live there.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinnedSensor {
    pub device_uid: String,
    pub channel_name: String,
    pub label: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub route: String,
    /// Empty means rpm.
    #[serde(default)]
    pub unit: String,
}

/// Where the programs keep their settings.
pub fn config_dir() -> PathBuf {
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| env::home_dir().map(|home| home.join(".config")))
        .unwrap_or_default();
    base.join(APP_ID)
}

impl Settings {
    pub fn load() -> Self {
        Self::load_from(&config_dir().join("CoolerControl.conf"))
    }

    fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => Self {
                values: ini::parse(&text),
            },
            // Normal before the window has run once.
            Err(err) if err.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(err) => {
                warn!("Could not read the settings in {}: {err}", path.display());
                Self::default()
            }
        }
    }

    pub fn current(&self) -> Connection {
        let default = Connection::default();
        Connection {
            name: String::new(),
            host: self.non_empty("daemonAddress").unwrap_or(default.host),
            port: self.number("daemonPort", DEFAULT_PORT),
            ssl: self.flag("daemonSSLEnabled", default.ssl),
            strict_tls: self.flag("tlsStrict", default.strict_tls),
        }
    }

    pub fn saved_connections(&self) -> Vec<Connection> {
        let size = self.number("daemonConnections/size", 0_usize);
        (1..=size)
            .filter_map(|index| {
                let key = |name: &str| format!("daemonConnections/{index}/{name}");
                Some(Connection {
                    name: self.non_empty(&key("name")).unwrap_or_default(),
                    host: self.non_empty(&key("host"))?,
                    port: self.number(&key("port"), DEFAULT_PORT),
                    ssl: self.flag(&key("ssl"), true),
                    strict_tls: self.flag(&key("strictTls"), false),
                })
            })
            .collect()
    }

    pub fn access_token(&self, connection: &Connection) -> Option<String> {
        self.non_empty(&format!("daemonAccessTokens/{}", connection.key()))
    }

    pub fn tls_pin(&self, connection: &Connection) -> Option<String> {
        self.non_empty(&format!("tlsPins/{}", connection.key()))
    }

    pub fn pinned_sensors(&self, connection: &Connection) -> Vec<PinnedSensor> {
        self.json(&format!("trayPinnedSensors/{}", connection.key()))
    }

    /// A text in the web UI's language, or `fallback` until it has been cached once.
    pub fn text(&self, key: &str, fallback: &str) -> String {
        self.non_empty(&format!("translations/{key}"))
            .unwrap_or_else(|| fallback.to_owned())
    }

    pub fn start_in_tray(&self) -> bool {
        self.flag("startInTray", false)
    }

    /// Whether closing a window quits the app. False until an answer is remembered.
    pub fn close_quits(&self) -> bool {
        self.flag("closePromptShown", false) && self.flag("closeToTray", false).not()
    }

    pub fn startup_delay_secs(&self) -> u64 {
        self.number("startupDelay", 0)
    }

    fn json<T: DeserializeOwned + Default>(&self, key: &str) -> T {
        self.non_empty(key)
            .and_then(|json| {
                serde_json::from_str(&json)
                    .inspect_err(|err| warn!("Ignoring the unreadable setting {key}: {err}"))
                    .ok()
            })
            .unwrap_or_default()
    }

    fn non_empty(&self, key: &str) -> Option<String> {
        self.values.get(key).filter(|v| v.is_empty().not()).cloned()
    }

    fn flag(&self, key: &str, default: bool) -> bool {
        match self.values.get(key).map(String::as_str) {
            Some("true" | "1") => true,
            Some("false" | "0") => false,
            _ => default,
        }
    }

    fn number<T: std::str::FromStr>(&self, key: &str, default: T) -> T {
        self.values
            .get(key)
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    }
}

/// For tests of the programs that read these settings.
impl<const N: usize> From<[(&str, &str); N]> for Settings {
    fn from(values: [(&str, &str); N]) -> Self {
        Self {
            values: values
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qt_file() -> Settings {
        Settings::load_from(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/qsettings.conf"
        )))
    }

    #[test]
    fn reads_the_live_connection_and_its_secrets() {
        let settings = qt_file();
        let connection = settings.current();
        assert_eq!(connection.key(), "nas.local:11987");
        assert_eq!(
            settings.access_token(&connection).as_deref(),
            Some("cc_example")
        );
        assert_eq!(settings.tls_pin(&connection).as_deref(), Some("aa:bb:0c"));
        assert!(settings.start_in_tray());
        assert_eq!(settings.startup_delay_secs(), 3);
    }

    #[test]
    fn reads_saved_connections_in_order() {
        let names: Vec<_> = qt_file()
            .saved_connections()
            .iter()
            .map(Connection::display_name)
            .collect();
        assert_eq!(names, ["localhost:11987", "Büro 100%"]);
    }

    #[test]
    fn another_daemon_has_no_token_pin_or_sensors() {
        let settings = qt_file();
        let other = Connection::default();
        assert_eq!(settings.access_token(&other), None);
        assert_eq!(settings.tls_pin(&other), None);
        assert!(settings.pinned_sensors(&other).is_empty());
    }

    #[test]
    fn reads_pinned_sensors() {
        let settings = qt_file();
        let sensors = settings.pinned_sensors(&settings.current());
        assert_eq!(sensors.len(), 1);
        assert_eq!(sensors[0].label, "Lüfter, vorn");
        assert_eq!(sensors[0].unit, "");
    }

    #[test]
    fn a_missing_file_means_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::load_from(&dir.path().join("none.conf"));
        assert_eq!(settings.current(), Connection::default());
        assert!(settings.saved_connections().is_empty());
        assert_eq!(settings.text("tray.quit", "&Quit"), "&Quit");
    }
}

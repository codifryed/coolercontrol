// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `manifest.toml` written into every backup.
//!
//! It makes a backup self-describing: `list` renders it and `restore` reads it
//! to warn on a daemon-version mismatch before overwriting live config.

use std::path::Path;

use anyhow::{Context, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::cc_fs;

/// File name of the manifest inside a backup directory.
pub const MANIFEST_FILE_NAME: &str = "manifest.toml";

/// Bumped only when the manifest schema changes in a non-additive way.
pub const FORMAT_VERSION: u32 = 1;

/// Why a backup was taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
#[schemars(rename = "BackupReason")]
pub enum Reason {
    /// Asked for by the user. Manifests written before reasons existed read as this.
    #[default]
    Manual,
    /// Taken when the daemon started.
    Startup,
    /// Taken when the daemon started as another version than the newest backup's.
    Upgrade,
    /// Taken before the daemon changed a config file.
    Change,
    /// Taken by `restore` before it overwrote the config.
    PreRestore,
}

impl Reason {
    /// The name the manifest stores, for display.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Startup => "startup",
            Self::Upgrade => "upgrade",
            Self::Change => "change",
            Self::PreRestore => "pre-restore",
        }
    }
}

/// Metadata describing the contents and origin of a single backup.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub format_version: u32,
    pub daemon_version: String,
    /// RFC 3339 local timestamp of when the backup was taken.
    pub created: String,
    /// Additive: an older manifest has none and reads as `manual`, so
    /// `FORMAT_VERSION` stays 1.
    #[serde(default)]
    pub reason: Reason,
    pub hostname: String,
    pub includes_secrets: bool,
    /// File names captured in the backup, in backup order.
    pub files: Vec<String>,
}

impl Manifest {
    pub fn new(
        created: String,
        reason: Reason,
        files: Vec<String>,
        includes_secrets: bool,
    ) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            daemon_version: crate::VERSION.to_string(),
            created,
            reason,
            hostname: sysinfo::System::host_name().unwrap_or_default(),
            includes_secrets,
            files,
        }
    }

    /// Renders the manifest as a TOML string.
    pub fn to_toml(&self) -> Result<String> {
        Ok(toml_edit::ser::to_document(self)
            .context("Serializing backup manifest")?
            .to_string())
    }

    /// Parses a manifest from a TOML string.
    pub fn from_toml(contents: &str) -> Result<Self> {
        toml_edit::de::from_str(contents).context("Parsing backup manifest")
    }

    /// Reads the manifest of the backup in `dir`; none when it is missing or
    /// unreadable.
    pub async fn read(dir: &Path) -> Option<Self> {
        let contents = cc_fs::read_txt(dir.join(MANIFEST_FILE_NAME)).await.ok()?;
        Self::from_toml(&contents).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal: a manifest must survive a TOML round-trip byte-for-value so `list`
    /// and `restore` read back exactly what `backup` wrote. Method: build a
    /// manifest, render to TOML, parse it back, and assert every field matches.
    #[test]
    fn manifest_round_trips_through_toml() {
        let manifest = Manifest::new(
            "2026-07-12T14:30:00+00:00".to_string(),
            Reason::PreRestore,
            vec!["config.toml".to_string(), "alerts.json".to_string()],
            false,
        );

        let toml = manifest.to_toml().unwrap();
        let parsed = Manifest::from_toml(&toml).unwrap();

        assert_eq!(parsed.format_version, FORMAT_VERSION);
        assert_eq!(parsed.daemon_version, crate::VERSION);
        assert_eq!(parsed.created, "2026-07-12T14:30:00+00:00");
        assert_eq!(parsed.reason, Reason::PreRestore);
        assert!(!parsed.includes_secrets);
        assert_eq!(parsed.files, vec!["config.toml", "alerts.json"]);
    }

    /// Goal: a manifest written before reasons existed still parses, as a manual
    /// backup, and each reason is stored under its display name. Method: parse a
    /// reason-less manifest, then render one manifest per reason and read it back.
    #[test]
    fn reason_defaults_to_manual_and_stores_its_name() {
        let old = "format_version = 1\ndaemon_version = \"4.0.0\"\n\
            created = \"2026-07-12T14:30:00+00:00\"\nhostname = \"h\"\n\
            includes_secrets = false\nfiles = [\"config.toml\"]\n";
        assert_eq!(Manifest::from_toml(old).unwrap().reason, Reason::Manual);

        for reason in [
            Reason::Manual,
            Reason::Startup,
            Reason::Upgrade,
            Reason::Change,
            Reason::PreRestore,
        ] {
            let manifest = Manifest::new(String::new(), reason, Vec::new(), false);
            let toml = manifest.to_toml().unwrap();
            let line = format!("reason = \"{}\"", reason.as_str());
            assert!(toml.contains(&line), "{toml}");
            assert_eq!(Manifest::from_toml(&toml).unwrap().reason, reason);
        }
    }
}

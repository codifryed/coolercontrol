// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Automatic backups, taken when the daemon starts and before it changes a config
//! file.
//!
//! They rotate in `backups/auto/`, apart from the manual backups, and never hold
//! credentials. A backup is skipped when it would equal the newest automatic one,
//! the UI's settings aside except before a restore, and while any config file is
//! invalid, so a broken file never pushes a good backup out of the rotation. A
//! failure is logged and never stops the daemon or the save.

use std::ops::Not;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Result;
use log::{debug, info, warn};

use super::manifest::{Manifest, Reason};
use super::{
    all_backup_dirs, auto_dir, config_sources, prepare_backups_dir, publish, read_sources,
    valid_backup_dirs, CapturedFile,
};
use crate::cc_fs;
use crate::config_validate;

pub const AUTO_KEEP: u32 = 20;

/// How long after an attempt a change is backed up again. A burst of edits in the
/// UI then costs one backup, not one per save.
const CHANGE_INTERVAL: Duration = Duration::from_hours(1);

/// The UI's own settings, saved on trivial state such as an expanded menu. A change
/// to them alone never makes a backup due, or each start after a UI session would
/// take one; a backup still holds them.
const UI_SETTINGS_FILE: &str = "config-ui.json";

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Written(PathBuf),
    Unchanged,
    Invalid { name: String, error: String },
    Empty,
}

#[derive(Debug)]
pub struct AutoBackups {
    config_dir: PathBuf,
    backups_dir: PathBuf,
    /// Held across an attempt, so two never run at once. `None` before the first.
    last_attempt: tokio::sync::Mutex<Option<Instant>>,
}

impl AutoBackups {
    pub fn new(config_dir: &Path, backups_dir: &Path) -> Self {
        assert!(config_dir.as_os_str().is_empty().not());
        assert!(backups_dir.as_os_str().is_empty().not());
        Self {
            config_dir: config_dir.to_path_buf(),
            backups_dir: backups_dir.to_path_buf(),
            last_attempt: tokio::sync::Mutex::new(None),
        }
    }

    /// Backs up the config before the daemon writes anything, so the backup holds
    /// the files as the last run, or the last version, left them.
    pub async fn at_startup(&self) {
        let mut last_attempt = self.last_attempt.lock().await;
        let reason = startup_reason(&self.backups_dir).await;
        self.attempt(reason).await;
        *last_attempt = Some(Instant::now());
    }

    /// Awaited before the write, so the backup holds the files as they were. The
    /// clock starts at startup, which captured them then.
    pub async fn before_change(&self) {
        let mut last_attempt = self.last_attempt.lock().await;
        if is_due(*last_attempt, Instant::now()).not() {
            return;
        }
        self.attempt(Reason::Change).await;
        *last_attempt = Some(Instant::now());
    }

    async fn attempt(&self, reason: Reason) {
        let kind = reason.as_str();
        let now = chrono::Local::now();
        match create_auto_backup(&self.config_dir, &self.backups_dir, reason, now).await {
            Ok(Outcome::Written(dir)) => {
                info!("Automatic {kind} backup written to {}", dir.display());
            }
            Ok(Outcome::Unchanged) => {
                debug!("Automatic {kind} backup skipped: unchanged since the last one");
            }
            Ok(Outcome::Invalid { name, error }) => {
                info!("Automatic {kind} backup skipped: {name} is invalid: {error}");
            }
            Ok(Outcome::Empty) => debug!("Automatic {kind} backup skipped: no config files"),
            Err(err) => warn!("Automatic {kind} backup failed: {err:#}"),
        }
    }
}

/// Fails only when the backup could not be written, so the restore stops instead
/// of overwriting the config with no copy of it.
pub async fn snapshot_before_restore(
    config_dir: &Path,
    backups_dir: &Path,
    restoring: &[CapturedFile],
    now: chrono::DateTime<chrono::Local>,
) -> Result<()> {
    match create_auto_backup(config_dir, backups_dir, Reason::PreRestore, now).await? {
        Outcome::Written(dir) => info!(
            "The replaced configuration was backed up to {}",
            dir.display()
        ),
        Outcome::Unchanged => {
            info!("The replaced configuration matches the newest automatic backup");
        }
        Outcome::Invalid { name, error } => {
            // INFO either way: by the time this is read the restore has run, so
            // there is nothing left to act on. Naming the lost files says where
            // edits went.
            let lost = valid_files_overwritten(config_dir, restoring).await;
            if lost.is_empty() {
                info!("The replaced configuration was not backed up: {name} is invalid: {error}");
            } else {
                info!(
                    "The replaced configuration was not backed up: {name} is invalid: {error}. \
                    The restore overwrites {} with no backup of the replaced contents.",
                    lost.join(", ")
                );
            }
        }
        Outcome::Empty => info!("No current configuration to back up"),
    }
    Ok(())
}

/// With no backup taken, what these files held is gone. Credentials are left
/// out: no automatic backup ever holds them.
async fn valid_files_overwritten(config_dir: &Path, restoring: &[CapturedFile]) -> Vec<String> {
    let reports = config_validate::check_dir(config_dir).await;
    let invalid: Vec<String> = config_validate::invalid_reports(reports)
        .map(|(name, _)| name)
        .collect();
    assert!(invalid.len() <= config_validate::CONFIG_FILE_NAMES.len());
    let mut lost = Vec::new();
    for file in restoring {
        if super::restore::is_secret(&file.name) {
            continue;
        }
        if invalid.contains(&file.name) {
            continue;
        }
        // A file that cannot be read is not compared: the restore reports it.
        let Ok(current) = cc_fs::read_image(config_dir.join(&file.name)).await else {
            continue;
        };
        if current != file.bytes {
            lost.push(file.name.clone());
        }
    }
    assert!(lost.len() <= restoring.len());
    lost
}

fn is_due(last_attempt: Option<Instant>, now: Instant) -> bool {
    match last_attempt {
        None => true,
        Some(last) => now.saturating_duration_since(last) >= CHANGE_INTERVAL,
    }
}

async fn startup_reason(backups_dir: &Path) -> Reason {
    let Some(newest) = all_backup_dirs(backups_dir).into_iter().next() else {
        return Reason::Startup;
    };
    match Manifest::read(&newest).await {
        Some(manifest) if manifest.daemon_version != crate::VERSION => Reason::Upgrade,
        _ => Reason::Startup,
    }
}

/// Before a restore the UI's settings count as a change too, as the restore
/// replaces them.
async fn create_auto_backup(
    config_dir: &Path,
    backups_dir: &Path,
    reason: Reason,
    now: chrono::DateTime<chrono::Local>,
) -> Result<Outcome> {
    assert!(
        reason != Reason::Manual,
        "an automatic backup has its own reason"
    );
    let files = read_sources(&config_sources(config_dir)).await?;
    if files.is_empty() {
        return Ok(Outcome::Empty);
    }
    if let Some((name, error)) = first_invalid(&files) {
        return Ok(Outcome::Invalid { name, error });
    }
    let rotation_dir = auto_dir(backups_dir);
    let ui_counts = reason == Reason::PreRestore;
    if newest_holds(&rotation_dir, &files, ui_counts).await {
        return Ok(Outcome::Unchanged);
    }
    // The parent is created with the rotation, so secure it first.
    prepare_backups_dir(backups_dir).await?;
    let dir = publish(&rotation_dir, files, reason, false, AUTO_KEEP, now).await?;
    Ok(Outcome::Written(dir))
}

fn first_invalid(files: &[CapturedFile]) -> Option<(String, String)> {
    files.iter().find_map(|file| {
        config_validate::loader_error(&file.name, &file.bytes).map(|err| (file.name.clone(), err))
    })
}

async fn newest_holds(rotation_dir: &Path, files: &[CapturedFile], ui_counts: bool) -> bool {
    // Read from the config files, so one each at most.
    assert!(files.len() <= config_validate::CONFIG_FILE_NAMES.len());
    let Some(newest) = valid_backup_dirs(rotation_dir).into_iter().next() else {
        return false;
    };
    assert!(newest.starts_with(rotation_dir));
    let Some(manifest) = Manifest::read(&newest).await else {
        return false;
    };
    let counts = |name: &str| ui_counts || name != UI_SETTINGS_FILE;
    let held: Vec<&String> = manifest.files.iter().filter(|name| counts(name)).collect();
    let current: Vec<&CapturedFile> = files.iter().filter(|file| counts(&file.name)).collect();
    if held.len() != current.len() {
        return false;
    }
    for (name, file) in held.into_iter().zip(current) {
        if *name != file.name {
            return false;
        }
        match cc_fs::read_image(newest.join(name)).await {
            Ok(bytes) if bytes == file.bytes => {}
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::manifest::MANIFEST_FILE_NAME;

    const VALID_ALERTS: &str = "{\"alerts\":[]}";
    const VALID_MODES: &str = "{\"modes\":[],\"order\":[]}";

    struct Dirs {
        _tmp: tempfile::TempDir,
        config: PathBuf,
        backups: PathBuf,
    }

    fn dirs() -> Dirs {
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        std::fs::create_dir_all(&config).unwrap();
        let backups = config.join("backups");
        Dirs {
            _tmp: tmp,
            config,
            backups,
        }
    }

    fn write(dir: &Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).unwrap();
    }

    fn auto_backups(dirs: &Dirs) -> Vec<PathBuf> {
        valid_backup_dirs(&auto_dir(&dirs.backups))
    }

    /// A fixed time `second` seconds into a day, so backups sort as taken.
    fn at(second: i64) -> chrono::DateTime<chrono::Local> {
        let start = chrono::DateTime::parse_from_rfc3339("2026-07-12T10:00:00+00:00").unwrap();
        (start + chrono::Duration::seconds(second)).with_timezone(&chrono::Local)
    }

    fn manifest_of(dir: &Path) -> Manifest {
        Manifest::from_toml(&std::fs::read_to_string(dir.join(MANIFEST_FILE_NAME)).unwrap())
            .unwrap()
    }

    #[test]
    fn writes_once_per_change() {
        crate::rt::test_runtime(async {
            let dirs = dirs();
            write(&dirs.config, "alerts.json", VALID_ALERTS);
            write(&dirs.config, "modes.json", VALID_MODES);

            let first = create_auto_backup(&dirs.config, &dirs.backups, Reason::Startup, at(0))
                .await
                .unwrap();
            let Outcome::Written(dir) = first else {
                panic!("expected a backup, got {first:?}");
            };
            assert_eq!(dir.parent().unwrap(), auto_dir(&dirs.backups));
            let manifest = manifest_of(&dir);
            assert_eq!(manifest.reason, Reason::Startup);
            assert_eq!(manifest.files, vec!["alerts.json", "modes.json"]);
            assert!(manifest.includes_secrets.not());
            let copied = std::fs::read_to_string(dir.join("alerts.json")).unwrap();
            assert_eq!(copied, VALID_ALERTS);

            let again = create_auto_backup(&dirs.config, &dirs.backups, Reason::Change, at(1))
                .await
                .unwrap();
            assert_eq!(again, Outcome::Unchanged);
            assert_eq!(auto_backups(&dirs).len(), 1);

            write(&dirs.config, "alerts.json", "{\"alerts\":[ ]}");
            let changed = create_auto_backup(&dirs.config, &dirs.backups, Reason::Change, at(2))
                .await
                .unwrap();
            assert!(matches!(changed, Outcome::Written(_)), "{changed:?}");
            assert_eq!(auto_backups(&dirs).len(), 2);
            assert_eq!(manifest_of(&auto_backups(&dirs)[0]).reason, Reason::Change);
        });
    }

    #[test]
    fn ui_settings_alone_are_no_change_but_before_a_restore() {
        crate::rt::test_runtime(async {
            let dirs = dirs();
            write(&dirs.config, "alerts.json", VALID_ALERTS);
            write(&dirs.config, UI_SETTINGS_FILE, "{\"menu\":[]}");
            create_auto_backup(&dirs.config, &dirs.backups, Reason::Startup, at(0))
                .await
                .unwrap();

            let expanded = "{\"menu\":[\"fans\"]}";
            write(&dirs.config, UI_SETTINGS_FILE, expanded);
            for (second, reason) in [
                (1, Reason::Startup),
                (2, Reason::Upgrade),
                (3, Reason::Change),
            ] {
                let outcome = create_auto_backup(&dirs.config, &dirs.backups, reason, at(second))
                    .await
                    .unwrap();
                assert_eq!(outcome, Outcome::Unchanged, "{reason:?}");
            }
            assert_eq!(auto_backups(&dirs).len(), 1);

            let restoring =
                create_auto_backup(&dirs.config, &dirs.backups, Reason::PreRestore, at(4))
                    .await
                    .unwrap();
            let Outcome::Written(dir) = restoring else {
                panic!("expected a backup, got {restoring:?}");
            };
            let held = std::fs::read_to_string(dir.join(UI_SETTINGS_FILE)).unwrap();
            assert_eq!(held, expanded);
            assert_eq!(auto_backups(&dirs).len(), 2);
        });
    }

    #[test]
    fn a_new_or_removed_file_is_a_change() {
        crate::rt::test_runtime(async {
            let dirs = dirs();
            write(&dirs.config, "alerts.json", VALID_ALERTS);
            create_auto_backup(&dirs.config, &dirs.backups, Reason::Startup, at(0))
                .await
                .unwrap();

            write(&dirs.config, "modes.json", VALID_MODES);
            let added = create_auto_backup(&dirs.config, &dirs.backups, Reason::Change, at(1))
                .await
                .unwrap();
            assert!(matches!(added, Outcome::Written(_)), "{added:?}");

            std::fs::remove_file(dirs.config.join("modes.json")).unwrap();
            let removed = create_auto_backup(&dirs.config, &dirs.backups, Reason::Change, at(2))
                .await
                .unwrap();
            assert!(matches!(removed, Outcome::Written(_)), "{removed:?}");
            assert_eq!(auto_backups(&dirs).len(), 3);
        });
    }

    #[test]
    fn skips_invalid_and_empty_configs() {
        crate::rt::test_runtime(async {
            let dirs = dirs();
            let empty = create_auto_backup(&dirs.config, &dirs.backups, Reason::Startup, at(0))
                .await
                .unwrap();
            assert_eq!(empty, Outcome::Empty);

            write(&dirs.config, "alerts.json", VALID_ALERTS);
            write(&dirs.config, "modes.json", "{ not json");
            let invalid = create_auto_backup(&dirs.config, &dirs.backups, Reason::Startup, at(1))
                .await
                .unwrap();
            let Outcome::Invalid { name, error } = invalid else {
                panic!("expected an invalid file, got {invalid:?}");
            };
            assert_eq!(name, "modes.json");
            assert!(error.is_empty().not());
            assert!(dirs.backups.exists().not());
        });
    }

    #[test]
    fn rotation_keeps_the_newest_and_spares_manual_backups() {
        crate::rt::test_runtime(async {
            let dirs = dirs();
            let manual = dirs.backups.join("2020-01-01T00-00-00");
            std::fs::create_dir_all(&manual).unwrap();
            write(&manual, MANIFEST_FILE_NAME, "format_version = 1\n");

            let total = AUTO_KEEP + 2;
            for index in 0..total {
                write(
                    &dirs.config,
                    "alerts.json",
                    &format!("{{\"alerts\":[]{}}}", " ".repeat(index as usize)),
                );
                let now = at(i64::from(index));
                let outcome = create_auto_backup(&dirs.config, &dirs.backups, Reason::Change, now)
                    .await
                    .unwrap();
                assert!(matches!(outcome, Outcome::Written(_)), "{outcome:?}");
            }

            let kept = auto_backups(&dirs);
            assert_eq!(kept.len(), AUTO_KEEP as usize);
            // The newest holds the last write.
            let newest = std::fs::read_to_string(kept[0].join("alerts.json")).unwrap();
            assert_eq!(newest.len(), "{\"alerts\":[]}".len() + total as usize - 1);
            assert_eq!(valid_backup_dirs(&dirs.backups), vec![manual]);
        });
    }

    #[test]
    fn a_restore_loses_only_valid_files_it_changes() {
        crate::rt::test_runtime(async {
            let dirs = dirs();
            write(&dirs.config, "modes.json", "{ not json");
            write(&dirs.config, "alerts.json", "{\"alerts\":[]}");
            write(&dirs.config, ".passwd", "current hash");
            let restoring = |alerts: &str| {
                [
                    ("modes.json", "{}"),
                    ("alerts.json", alerts),
                    (".passwd", "old hash"),
                ]
                .map(|(name, contents)| CapturedFile {
                    name: name.to_string(),
                    bytes: contents.as_bytes().to_vec(),
                })
            };

            let changed =
                valid_files_overwritten(&dirs.config, &restoring("{\"alerts\":[ ]}")).await;
            let same = valid_files_overwritten(&dirs.config, &restoring("{\"alerts\":[]}")).await;

            assert_eq!(changed, ["alerts.json"]);
            assert!(same.is_empty(), "{same:?}");
        });
    }

    #[test]
    fn is_due_after_the_interval_only() {
        let start = Instant::now();
        let just_before = start + CHANGE_INTERVAL - Duration::from_secs(1);
        assert!(is_due(None, start));
        assert!(is_due(Some(start), start).not());
        assert!(is_due(Some(start), just_before).not());
        assert!(is_due(Some(start), start + CHANGE_INTERVAL));
        // A clock read earlier than the last attempt is not due.
        assert!(is_due(Some(just_before), start).not());
    }

    #[test]
    fn before_change_backs_up_once_per_interval() {
        crate::rt::test_runtime(async {
            let dirs = dirs();
            write(&dirs.config, "alerts.json", VALID_ALERTS);
            let backups = AutoBackups::new(&dirs.config, &dirs.backups);

            backups.before_change().await;
            let first = auto_backups(&dirs);
            assert_eq!(first.len(), 1);
            assert_eq!(manifest_of(&first[0]).reason, Reason::Change);

            write(&dirs.config, "alerts.json", "{\"alerts\":[ ]}");
            backups.before_change().await;
            assert_eq!(auto_backups(&dirs).len(), 1);

            let restarted = AutoBackups::new(&dirs.config, &dirs.backups);
            restarted.at_startup().await;
            assert_eq!(auto_backups(&dirs).len(), 2);
            write(&dirs.config, "alerts.json", "{\"alerts\":[  ]}");
            restarted.before_change().await;
            assert_eq!(auto_backups(&dirs).len(), 2);
        });
    }

    #[test]
    fn startup_labels_an_upgrade() {
        crate::rt::test_runtime(async {
            let dirs = dirs();
            write(&dirs.config, "alerts.json", VALID_ALERTS);
            let backups = AutoBackups::new(&dirs.config, &dirs.backups);

            backups.at_startup().await;
            assert!(backups.last_attempt.lock().await.is_some());
            let first = auto_backups(&dirs);
            assert_eq!(first.len(), 1);
            assert_eq!(manifest_of(&first[0]).reason, Reason::Startup);
            assert_eq!(startup_reason(&dirs.backups).await, Reason::Startup);

            let mut old = manifest_of(&first[0]);
            old.daemon_version = "0.0.1".to_string();
            write(&first[0], MANIFEST_FILE_NAME, &old.to_toml().unwrap());
            assert_eq!(startup_reason(&dirs.backups).await, Reason::Upgrade);

            write(&dirs.config, "alerts.json", "{\"alerts\":[ ]}");
            backups.at_startup().await;
            // By reason, not position: both are named by the wall clock.
            let reasons: Vec<Reason> = auto_backups(&dirs)
                .iter()
                .map(|dir| manifest_of(dir).reason)
                .collect();
            assert_eq!(reasons.len(), 2);
            assert!(reasons.contains(&Reason::Upgrade), "{reasons:?}");
        });
    }
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A restore chosen in the UI. A running daemon never writes over the config it
//! has loaded, so the chosen backup is copied into `pending-restore/` and applied
//! at the next start, before the config is read. The copy, not a pointer, is what
//! waits: a rotation may remove the backup itself before the restart.
//!
//! Credentials are never restored this way: an old `.tokens` would bring back a
//! revoked token. `coolercontrold restore` still restores them when asked.

use std::fs::Permissions;
use std::ops::Not;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use log::{error, info, warn};

use super::manifest::{Manifest, MANIFEST_FILE_NAME};
use super::restore::{describe, is_plain_file_name, is_secret, read_backup, write_files};
use crate::cc_fs;

const PENDING_DIR_NAME: &str = "pending-restore";
/// Hidden, so a crash while staging never leaves something that looks staged.
const PENDING_STAGING_NAME: &str = ".pending-restore-staging";
/// Hidden, so a removal cut short never leaves part of a restore that looks staged.
const PENDING_DISCARD_NAME: &str = ".pending-restore-discard";

#[derive(Debug, thiserror::Error)]
pub enum StageRestoreError {
    #[error("No backup named {0}")]
    NotFound(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0:#}")]
    Failed(anyhow::Error),
}

fn pending_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(PENDING_DIR_NAME)
}

/// Whether a restore waits for the next start.
pub fn is_restore_pending(config_dir: &Path) -> bool {
    pending_dir(config_dir).join(MANIFEST_FILE_NAME).exists()
}

/// Validates the listed backup `name` and copies it, without credentials, to be
/// restored at the next start. Replaces a restore already waiting.
pub async fn stage_restore(
    config_dir: &Path,
    backups_dir: &Path,
    name: &str,
) -> Result<(), StageRestoreError> {
    let backup = super::list_backups(backups_dir)
        .await
        .into_iter()
        .find(|backup| backup.name == name)
        .ok_or_else(|| StageRestoreError::NotFound(name.to_string()))?;
    assert!(backup.path.starts_with(backups_dir), "only a listed backup");
    let invalid = loader_failures(&backup.path).await;
    if invalid.is_empty().not() {
        return Err(StageRestoreError::Invalid(format!(
            "The backup cannot be restored. {}",
            invalid.join("; ")
        )));
    }
    copy_to_pending(&backup.path, config_dir)
        .await
        .map_err(StageRestoreError::Failed)?;
    info!("Backup {name} will be restored when the daemon restarts, without credentials");
    Ok(())
}

async fn copy_to_pending(backup_dir: &Path, config_dir: &Path) -> Result<()> {
    let manifest = cc_fs::read_image(backup_dir.join(MANIFEST_FILE_NAME))
        .await
        .context("Reading the backup manifest")?;
    let files = read_backup(backup_dir).await?;
    let staging = config_dir.join(PENDING_STAGING_NAME);
    if cc_fs::exists(&staging) {
        cc_fs::remove_dir_all(&staging)
            .await
            .context("Clearing a stale pending restore staging dir")?;
    }
    cc_fs::create_dir_all(&staging)
        .await
        .context("Creating the pending restore staging dir")?;
    // Root-only, like the backups it copies.
    cc_fs::set_permissions(&staging, Permissions::from_mode(0o700))
        .await
        .context("Securing the pending restore staging dir")?;
    for file in files.into_iter().filter(|file| is_secret(&file.name).not()) {
        assert!(
            is_plain_file_name(&file.name),
            "read_backup keeps plain names"
        );
        cc_fs::write(staging.join(&file.name), file.bytes)
            .await
            .with_context(|| format!("Staging {}", file.name))?;
    }
    cc_fs::write(staging.join(MANIFEST_FILE_NAME), manifest)
        .await
        .context("Staging the backup manifest")?;
    discard_pending_restore(config_dir).await?;
    cc_fs::rename(&staging, pending_dir(config_dir))
        .await
        .context("Publishing the pending restore")
}

/// Removes a restore waiting for the next start. Returns whether one was waiting.
pub async fn discard_pending_restore(config_dir: &Path) -> Result<bool> {
    let pending = pending_dir(config_dir);
    if cc_fs::exists(&pending).not() {
        return Ok(false);
    }
    let discard = config_dir.join(PENDING_DISCARD_NAME);
    if cc_fs::exists(&discard) {
        cc_fs::remove_dir_all(&discard)
            .await
            .context("Clearing a stale discarded pending restore")?;
    }
    // Renamed away first: one step, so a crash never leaves a part to apply.
    cc_fs::rename(&pending, &discard)
        .await
        .with_context(|| format!("Removing the pending restore {}", pending.display()))?;
    cc_fs::remove_dir_all(&discard)
        .await
        .with_context(|| format!("Removing the discarded restore {}", discard.display()))?;
    Ok(true)
}

/// Applies a restore staged by `stage_restore`, at startup before the config is
/// read. Backs the current config up first, like `coolercontrold restore`. Never
/// fails startup: a restore that cannot be applied is logged and the current
/// config kept.
pub async fn apply_pending_restore(config_dir: &Path, backups_dir: &Path) {
    let pending = pending_dir(config_dir);
    if cc_fs::exists(&pending).not() {
        return;
    }
    // Without its manifest it is the rest of a discard cut short, never applied.
    let staged = if is_restore_pending(config_dir) {
        read_staged(&pending).await
    } else {
        Err(anyhow::anyhow!("it has no manifest"))
    };
    // One shot: gone before anything is applied, so a restore that fails is not
    // tried again at every start.
    if let Err(err) = discard_pending_restore(config_dir).await {
        error!(
            "The restore chosen in the UI was not applied: removing {} failed: {err:#}. \
            Remove it by hand.",
            pending.display()
        );
        return;
    }
    let (files, taken_description) = match staged {
        Ok(staged) => staged,
        Err(err) => {
            warn!(
                "The restore chosen in the UI was discarded and the current configuration \
                kept: {err:#}"
            );
            return;
        }
    };
    assert!(files.is_empty().not());
    let now = chrono::Local::now();
    let snapshot = super::auto::snapshot_before_restore(config_dir, backups_dir, &files, now);
    if let Err(err) = snapshot.await {
        error!(
            "The restore chosen in the UI was not applied: backing up the current \
            configuration failed: {err:#}"
        );
        return;
    }
    match write_files(files, config_dir).await {
        Ok(restored) => info!(
            "Restored {restored} configuration file(s) from the backup chosen in the UI, \
            {taken_description}"
        ),
        Err(err) => error!(
            "Restoring the backup chosen in the UI failed part way: {err:#}. The configuration \
            from before it is in the newest automatic backup."
        ),
    }
}

/// The staged files and when they were taken, once they validate again.
async fn read_staged(pending: &Path) -> Result<(Vec<super::CapturedFile>, String)> {
    let invalid = loader_failures(pending).await;
    anyhow::ensure!(invalid.is_empty(), "{}", invalid.join("; "));
    let taken_description = describe(Manifest::read(pending).await.as_ref(), chrono::Local::now());
    let files = read_backup(pending).await?;
    let files: Vec<_> = files
        .into_iter()
        .filter(|file| is_secret(&file.name).not())
        .collect();
    anyhow::ensure!(files.is_empty().not(), "it holds no configuration files");
    assert!(files.iter().all(|file| is_plain_file_name(&file.name)));
    assert!(taken_description.is_empty().not());
    Ok((files, taken_description))
}

/// Why each file in `dir` fails at the loader's bar: a file the next start loads in
/// part is restorable.
async fn loader_failures(dir: &Path) -> Vec<String> {
    let reports = crate::config_validate::check_dir_loadable(dir).await;
    crate::config_validate::invalid_reports(reports)
        .map(|(name, msg)| format!("{name} is invalid: {msg}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::manifest::Reason;
    use super::*;

    const VALID_ALERTS: &str = "{\"alerts\":[]}";

    fn write(dir: &Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).unwrap();
    }

    /// A manual backup named `name` holding `alerts.json` and a `.passwd`.
    fn stage_backup(backups: &Path, name: &str, alerts: &str) {
        stage_backup_of(
            backups,
            name,
            &[("alerts.json", alerts), (".passwd", "old hash")],
        );
    }

    /// A manual backup named `name` holding `files`, credentials included.
    fn stage_backup_of(backups: &Path, name: &str, files: &[(&str, &str)]) {
        let dir = backups.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for (file_name, contents) in files {
            write(&dir, file_name, contents);
        }
        let manifest = Manifest::new(
            "2026-07-12T10:00:00+00:00".to_string(),
            Reason::Manual,
            files.iter().map(|(name, _)| (*name).to_string()).collect(),
            true,
        );
        write(&dir, MANIFEST_FILE_NAME, &manifest.to_toml().unwrap());
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap()
    }

    /// Goal: a staged restore is applied at the next start, without credentials,
    /// after the current config is backed up, and only once. Method: stage, apply
    /// twice, and look at the files, the automatic backups and the pending dir.
    #[test]
    fn a_staged_restore_applies_once_at_the_next_start() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            let backups = config.join("backups");
            std::fs::create_dir_all(&config).unwrap();
            write(&config, "alerts.json", "{\"alerts\":[ ]}");
            write(&config, ".passwd", "current hash");
            let restored_alerts = "{\"alerts\":[  ]}";
            stage_backup(&backups, "2026-07-12T10-00-00", restored_alerts);

            stage_restore(&config, &backups, "2026-07-12T10-00-00")
                .await
                .unwrap();
            assert!(is_restore_pending(&config));
            assert!(pending_dir(&config).join(".passwd").exists().not());
            // Nothing changes until the next start.
            assert_eq!(read(&config, "alerts.json"), "{\"alerts\":[ ]}");

            apply_pending_restore(&config, &backups).await;
            assert_eq!(read(&config, "alerts.json"), restored_alerts);
            assert_eq!(read(&config, ".passwd"), "current hash");
            assert!(is_restore_pending(&config).not());
            assert!(pending_dir(&config).exists().not());
            let auto = super::super::valid_backup_dirs(&backups.join("auto"));
            assert_eq!(auto.len(), 1);
            assert_eq!(read(&auto[0], "alerts.json"), "{\"alerts\":[ ]}");

            write(&config, "alerts.json", VALID_ALERTS);
            apply_pending_restore(&config, &backups).await;
            assert_eq!(read(&config, "alerts.json"), VALID_ALERTS);
        });
    }

    /// Goal: only a listed, valid backup is staged, and a refusal leaves a restore
    /// already waiting alone. Method: stage one, then try a missing name, a path
    /// outside the backups and an invalid backup.
    #[test]
    fn only_a_listed_valid_backup_is_staged() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            let backups = config.join("backups");
            std::fs::create_dir_all(&config).unwrap();
            stage_backup(&backups, "2026-07-12T10-00-00", VALID_ALERTS);
            stage_backup(&backups, "2026-07-12T11-00-00", "{ not json");
            stage_restore(&config, &backups, "2026-07-12T10-00-00")
                .await
                .unwrap();

            let missing = stage_restore(&config, &backups, "2026-01-01T00-00-00").await;
            assert!(matches!(missing, Err(StageRestoreError::NotFound(_))));
            let outside = stage_restore(&config, &backups, "../../etc").await;
            assert!(matches!(outside, Err(StageRestoreError::NotFound(_))));
            let invalid = stage_restore(&config, &backups, "2026-07-12T11-00-00").await;
            let Err(StageRestoreError::Invalid(msg)) = invalid else {
                panic!("expected Invalid, got {invalid:?}");
            };
            assert!(msg.contains("alerts.json"), "{msg}");

            assert_eq!(read(&pending_dir(&config), "alerts.json"), VALID_ALERTS);
            assert!(discard_pending_restore(&config).await.unwrap());
            assert!(is_restore_pending(&config).not());
            assert!(discard_pending_restore(&config).await.unwrap().not());
        });
    }

    /// Goal: a backup the next start loads in part, as it drops a legacy calibration
    /// entry, is staged and applied like any other. Method: stage and apply a backup
    /// holding such a calibrations.json.
    #[test]
    fn a_backup_the_loader_accepts_is_staged_and_applied() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            let backups = config.join("backups");
            std::fs::create_dir_all(&config).unwrap();
            let legacy = "{\"calibrations\":[{\"legacy\":1}]}";
            stage_backup_of(
                &backups,
                "2026-07-12T10-00-00",
                &[("calibrations.json", legacy)],
            );

            stage_restore(&config, &backups, "2026-07-12T10-00-00")
                .await
                .unwrap();
            apply_pending_restore(&config, &backups).await;

            assert_eq!(read(&config, "calibrations.json"), legacy);
            assert!(pending_dir(&config).exists().not());
        });
    }

    /// Goal: a pending dir without its manifest, as a discard cut short leaves it,
    /// is removed and never applied. Method: leave a config file in a pending dir
    /// with no manifest, then apply.
    #[test]
    fn a_pending_restore_without_a_manifest_is_discarded() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            let backups = config.join("backups");
            std::fs::create_dir_all(pending_dir(&config)).unwrap();
            write(&config, "alerts.json", VALID_ALERTS);
            write(&pending_dir(&config), "alerts.json", "{\"alerts\":[ ]}");
            assert!(is_restore_pending(&config).not());

            apply_pending_restore(&config, &backups).await;

            assert_eq!(read(&config, "alerts.json"), VALID_ALERTS);
            assert!(pending_dir(&config).exists().not());
            assert!(config.join(PENDING_DISCARD_NAME).exists().not());
        });
    }

    /// Goal: a staged restore that no longer validates is discarded at startup and
    /// the current config kept. Method: corrupt the staged copy, then apply.
    #[test]
    fn an_invalid_staged_restore_is_discarded() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            let backups = config.join("backups");
            std::fs::create_dir_all(&config).unwrap();
            write(&config, "alerts.json", VALID_ALERTS);
            stage_backup(&backups, "2026-07-12T10-00-00", "{\"alerts\":[ ]}");
            stage_restore(&config, &backups, "2026-07-12T10-00-00")
                .await
                .unwrap();
            write(&pending_dir(&config), "alerts.json", "{ not json");

            apply_pending_restore(&config, &backups).await;

            assert_eq!(read(&config, "alerts.json"), VALID_ALERTS);
            assert!(pending_dir(&config).exists().not());
            assert!(super::super::valid_backup_dirs(&backups.join("auto")).is_empty());
        });
    }
}

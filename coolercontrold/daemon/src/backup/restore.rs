// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A running daemon refuses to save over a file changed on disk, so restored files
//! wait for its restart, which loads them.

use std::ffi::OsStr;
use std::fs::Permissions;
use std::io::{IsTerminal, Write};
use std::ops::Not;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use log::{error, info, warn};

use super::archive;
use super::manifest::{Manifest, MANIFEST_FILE_NAME};
use super::CapturedFile;
use crate::cc_fs;
use crate::paths;

pub struct RestoreOptions {
    pub source: Option<PathBuf>,
    pub yes: bool,
    pub force: bool,
}

enum Source {
    Dir(PathBuf),
    Archive(PathBuf),
}

pub async fn run_restore(opts: &RestoreOptions) -> Result<()> {
    restore_at(
        opts,
        paths::config_dir(),
        paths::backups_dir(),
        chrono::Local::now,
    )
    .await
}

/// `clock` is read again after the confirmation, which can wait: the backup of the
/// current config is dated when it is taken.
async fn restore_at(
    opts: &RestoreOptions,
    config_dir: &Path,
    backups_dir: &Path,
    clock: impl Fn() -> chrono::DateTime<chrono::Local>,
) -> Result<()> {
    let source = resolve_source(opts.source.as_deref(), backups_dir)?;
    // Keep the temp dir alive until the files have been copied out of it.
    let mut _extracted: Option<tempfile::TempDir> = None;
    let restoring_dir = match source {
        Source::Dir(dir) => dir,
        Source::Archive(archive_path) => {
            let tmp = tempfile::tempdir().context("Creating temp dir for archive")?;
            let root = archive::extract(&archive_path, tmp.path())?;
            _extracted = Some(tmp);
            root
        }
    };

    warn_on_version_mismatch(&restoring_dir).await;
    verify_backup(&restoring_dir, opts.force).await?;

    let taken_description = describe(Manifest::read(&restoring_dir).await.as_ref(), clock());
    info!("Backup {}: {taken_description}", restoring_dir.display());
    if confirm(&restoring_dir, &taken_description, opts.yes)?.not() {
        info!("Restore cancelled");
        return Ok(());
    }

    // Read first: the snapshot's rotation may prune this very backup.
    let files = read_backup(&restoring_dir).await?;
    super::auto::snapshot_before_restore(config_dir, backups_dir, &files, clock())
        .await
        .context("Nothing was restored: backing up the current configuration failed")?;
    let restored = write_files(files, config_dir).await?;
    info!(
        "Restored {restored} configuration file(s) from {}",
        restoring_dir.display()
    );
    // Else it would undo this restore at the next start.
    if super::pending::discard_pending_restore(config_dir).await? {
        info!("Discarded the restore that was chosen in the UI");
    }
    info!("Start or restart the CoolerControl daemon to apply the restored configuration");
    Ok(())
}

fn resolve_source(source: Option<&Path>, backups_dir: &Path) -> Result<Source> {
    match source {
        None => {
            let latest = super::all_backup_dirs(backups_dir)
                .into_iter()
                .next()
                .ok_or_else(|| anyhow!("No backups found in {}", backups_dir.display()))?;
            info!("Restoring the most recent backup: {}", latest.display());
            Ok(Source::Dir(latest))
        }
        Some(path) if path.is_dir() => Ok(Source::Dir(path.to_path_buf())),
        Some(path) if path.is_file() => Ok(Source::Archive(path.to_path_buf())),
        Some(path) => bail!("Backup source not found: {}", path.display()),
    }
}

async fn warn_on_version_mismatch(backup_dir: &Path) {
    let Ok(contents) = cc_fs::read_txt(backup_dir.join(MANIFEST_FILE_NAME)).await else {
        warn!("Backup has no manifest; it may not be a CoolerControl backup");
        return;
    };
    match Manifest::from_toml(&contents) {
        Ok(manifest) if manifest.daemon_version != crate::VERSION => warn!(
            "Backup was made by daemon {} but this is {}; restoring anyway",
            manifest.daemon_version,
            crate::VERSION
        ),
        Ok(_) => {}
        Err(err) => warn!("Backup manifest is unreadable: {err}"),
    }
}

/// Refuses an invalid backup (unless `force`) so it cannot be restored into a startup
/// failure.
async fn verify_backup(backup_dir: &Path, force: bool) -> Result<()> {
    let reports = crate::config_validate::check_dir(backup_dir).await;
    let mut any_invalid = false;
    for report in &reports {
        if let Some(msg) = &report.error {
            any_invalid = true;
            if force {
                warn!("Backup file {} is invalid: {msg}", report.name);
            } else {
                error!("Backup file {} is invalid: {msg}", report.name);
            }
        }
    }
    if any_invalid.not() {
        return Ok(());
    }
    if force {
        warn!("Restoring despite invalid config (--force)");
        Ok(())
    } else {
        bail!("Backup contains invalid config; fix it or pass --force to restore anyway")
    }
}

pub fn describe(manifest: Option<&Manifest>, now: chrono::DateTime<chrono::Local>) -> String {
    let Some(manifest) = manifest else {
        return "taken at an unknown time (no readable manifest)".to_string();
    };
    format!(
        "taken {} ({}, daemon {})",
        describe_age(&manifest.created, now),
        manifest.reason.as_str(),
        manifest.daemon_version
    )
}

fn describe_age(created: &str, now: chrono::DateTime<chrono::Local>) -> String {
    let Ok(created_at) = chrono::DateTime::parse_from_rfc3339(created) else {
        return format!("at {created}");
    };
    let seconds = now.signed_duration_since(created_at).num_seconds();
    let age = match seconds {
        // A clock set back since: the time itself says more.
        ..0 => format!("at {created}"),
        0..60 => "just now".to_string(),
        60..3_600 => ago(seconds / 60, "minute"),
        3_600..86_400 => ago(seconds / 3_600, "hour"),
        _ => ago(seconds / 86_400, "day"),
    };
    assert!(age.is_empty().not());
    age
}

fn ago(count: i64, unit: &str) -> String {
    assert!(count >= 1);
    if count == 1 {
        format!("1 {unit} ago")
    } else {
        format!("{count} {unit}s ago")
    }
}

/// Refuses rather than hangs when stdin is not a terminal and no bypass was given.
fn confirm(backup_dir: &Path, taken_description: &str, yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if std::io::stdin().is_terminal().not() {
        bail!("Refusing to restore without confirmation (stdin is not a terminal); pass --yes");
    }
    println!("This will OVERWRITE your current CoolerControl configuration with the backup at");
    println!("  {}", backup_dir.display());
    println!("  {taken_description}");
    println!("The current configuration is backed up to the automatic backups first, unless one");
    println!("of its files is invalid. Restart the daemon afterwards to apply the restored files.");
    print!("Type 'yes' to continue: ");
    std::io::stdout()
        .flush()
        .context("Flushing confirmation prompt")?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("Reading confirmation")?;
    Ok(line.trim() == "yes")
}

pub async fn read_backup(backup_dir: &Path) -> Result<Vec<CapturedFile>> {
    let names = restorable_files(backup_dir).await;
    let mut files = Vec::with_capacity(names.len());
    for name in names {
        let source = backup_dir.join(&name);
        if source.is_file().not() {
            continue;
        }
        let bytes = cc_fs::read_image(&source)
            .await
            .with_context(|| format!("Reading backup file {name}"))?;
        files.push(CapturedFile { name, bytes });
    }
    Ok(files)
}

pub async fn write_files(files: Vec<CapturedFile>, config_dir: &Path) -> Result<usize> {
    cc_fs::create_dir_all(config_dir)
        .await
        .with_context(|| format!("Creating config directory {}", config_dir.display()))?;
    let mut restored = 0;
    for CapturedFile { name, bytes } in files {
        assert!(
            is_plain_file_name(&name),
            "restorable_files keeps plain names"
        );
        let target = config_dir.join(&name);
        let tmp = config_dir.join(format!(".{name}.restore-tmp"));
        if is_secret(&name) {
            // Owner-only from creation: avoids the world-readable window that a
            // write-then-chmod would open for a credential file in the config dir.
            write_secret_temp(&tmp, &bytes)
                .with_context(|| format!("Writing {}", target.display()))?;
        } else {
            cc_fs::write(&tmp, bytes)
                .await
                .with_context(|| format!("Writing {}", target.display()))?;
        }
        cc_fs::rename(&tmp, &target)
            .await
            .with_context(|| format!("Publishing {}", target.display()))?;
        restored += 1;
    }
    Ok(restored)
}

/// Taken from the manifest so only files the backup declares are applied: an
/// untrusted archive cannot smuggle arbitrary files, and a manifest that declares
/// no secrets cannot carry credentials. Names are held to a single path component
/// so a crafted entry cannot escape the config directory.
async fn restorable_files(backup_dir: &Path) -> Vec<String> {
    let Some(manifest) = Manifest::read(backup_dir).await else {
        warn!("Backup has no readable manifest; restoring only recognized config files");
        return known_config_names();
    };
    let includes_secrets = manifest.includes_secrets;
    manifest
        .files
        .into_iter()
        .filter(|name| is_plain_file_name(name))
        .filter(|name| name != MANIFEST_FILE_NAME)
        .filter(|name| includes_secrets || is_secret(name).not())
        .collect()
}

/// A single path component, so `config_dir.join(name)` cannot escape the config
/// directory.
pub fn is_plain_file_name(name: &str) -> bool {
    Path::new(name).file_name() == Some(OsStr::new(name))
}

fn known_config_names() -> Vec<String> {
    let mut names: Vec<String> = crate::config_validate::CONFIG_FILE_NAMES
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    names.push(".passwd".to_string());
    names.push(".tokens".to_string());
    names
}

/// Synchronous std IO on a small file is fine for this one-shot CLI command about to
/// exit.
fn write_secret_temp(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("Creating {}", path.display()))?;
    // Enforce 0600 even if a stale temp from a crashed run pre-existed at looser perms.
    file.set_permissions(Permissions::from_mode(0o600))
        .with_context(|| format!("Securing {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("Writing {}", path.display()))
}

pub fn is_secret(name: &str) -> bool {
    name == ".passwd" || name == ".tokens"
}

#[cfg(test)]
mod tests {
    use super::super::manifest::Reason;
    use super::*;

    fn write(dir: &Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).unwrap();
    }

    async fn apply_backup(backup_dir: &Path, config_dir: &Path) -> Result<usize> {
        let files = read_backup(backup_dir).await?;
        write_files(files, config_dir).await
    }

    #[test]
    fn apply_backup_overwrites_and_secures_secrets() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let backup = tmp.path().join("backup");
            let config = tmp.path().join("config");
            std::fs::create_dir_all(&backup).unwrap();
            std::fs::create_dir_all(&config).unwrap();
            write(&backup, "config.toml", "new = true\n");
            write(&backup, ".passwd", "hash");
            let manifest = Manifest::new(
                "2026-07-12T10:00:00+00:00".to_string(),
                Reason::Manual,
                vec!["config.toml".to_string(), ".passwd".to_string()],
                true,
            );
            write(&backup, MANIFEST_FILE_NAME, &manifest.to_toml().unwrap());
            write(&config, "config.toml", "old = true\n");

            let restored = apply_backup(&backup, &config).await.unwrap();

            assert_eq!(restored, 2); // config.toml + .passwd, not the manifest
            assert_eq!(
                std::fs::read_to_string(config.join("config.toml")).unwrap(),
                "new = true\n"
            );
            assert!(!config.join(MANIFEST_FILE_NAME).exists());
            let mode = std::fs::metadata(config.join(".passwd"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        });
    }

    #[test]
    fn verify_backup_gates_on_force() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let backup = tmp.path().join("backup");
            std::fs::create_dir_all(&backup).unwrap();
            write(&backup, "alerts.json", "{ not valid");

            assert!(verify_backup(&backup, false).await.is_err());
            assert!(verify_backup(&backup, true).await.is_ok());
        });
    }

    #[test]
    fn resolve_source_detects_dir_file_and_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("d");
        std::fs::create_dir_all(&dir).unwrap();
        let file = tmp.path().join("a.tar.gz");
        std::fs::write(&file, b"x").unwrap();

        assert!(matches!(
            resolve_source(Some(&dir), tmp.path()).unwrap(),
            Source::Dir(_)
        ));
        assert!(matches!(
            resolve_source(Some(&file), tmp.path()).unwrap(),
            Source::Archive(_)
        ));
        assert!(resolve_source(Some(&tmp.path().join("missing")), tmp.path()).is_err());
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn confirm_yes_bypasses_and_non_tty_refuses() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(confirm(tmp.path(), "taken just now", true).unwrap());
        if std::io::stdin().is_terminal().not() {
            assert!(confirm(tmp.path(), "taken just now", false).is_err());
        }
    }

    #[test]
    fn restore_from_extracted_archive_round_trips() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let backup = tmp.path().join("2026-07-12T10-00-00");
            std::fs::create_dir_all(&backup).unwrap();
            write(&backup, "config.toml", "from = \"archive\"\n");
            write(&backup, MANIFEST_FILE_NAME, "format_version = 1\n");

            let out = tmp.path().join("out");
            std::fs::create_dir_all(&out).unwrap();
            let archive_path =
                archive::write(&backup, "2026-07-12T10-00-00", Some(&out), false).unwrap();

            let extract_dir = tmp.path().join("x");
            let root = archive::extract(&archive_path, &extract_dir).unwrap();
            let config = tmp.path().join("config");
            let restored = apply_backup(&root, &config).await.unwrap();

            assert_eq!(restored, 1);
            assert_eq!(
                std::fs::read_to_string(config.join("config.toml")).unwrap(),
                "from = \"archive\"\n"
            );
        });
    }

    #[test]
    fn apply_backup_restores_only_manifested_files() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let backup = tmp.path().join("backup");
            let config = tmp.path().join("config");
            std::fs::create_dir_all(&backup).unwrap();
            std::fs::create_dir_all(&config).unwrap();
            let manifest = Manifest::new(
                "2026-07-12T10:00:00+00:00".to_string(),
                Reason::Manual,
                vec!["config.toml".to_string()],
                false,
            );
            write(&backup, MANIFEST_FILE_NAME, &manifest.to_toml().unwrap());
            write(&backup, "config.toml", "ok = true\n");
            write(&backup, "evil.sh", "rm -rf /\n");
            write(&backup, ".passwd", "attacker-known");

            let restored = apply_backup(&backup, &config).await.unwrap();

            assert_eq!(restored, 1);
            assert!(config.join("config.toml").exists());
            assert!(
                config.join("evil.sh").exists().not(),
                "an unlisted file must not be restored"
            );
            assert!(
                config.join(".passwd").exists().not(),
                "a secret must not be restored when the manifest excludes it"
            );
        });
    }

    #[test]
    fn restorable_files_rejects_path_traversal() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let backup = tmp.path().join("backup");
            std::fs::create_dir_all(&backup).unwrap();
            let manifest = Manifest::new(
                "2026-07-12T10:00:00+00:00".to_string(),
                Reason::Manual,
                vec![
                    "config.toml".to_string(),
                    "../escape.toml".to_string(),
                    "sub/nested.toml".to_string(),
                ],
                false,
            );
            write(&backup, MANIFEST_FILE_NAME, &manifest.to_toml().unwrap());

            let names = restorable_files(&backup).await;

            assert_eq!(names, vec!["config.toml"]);
        });
    }

    #[test]
    fn write_secret_temp_is_owner_only_over_stale_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".passwd.restore-tmp");
        std::fs::write(&path, b"stale").unwrap();
        std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();

        write_secret_temp(&path, b"secret").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "secret");
    }

    const VALID_ALERTS: &str = "{\"alerts\":[]}";

    fn stage_backup(dir: &Path, reason: Reason, alerts: &str) {
        std::fs::create_dir_all(dir).unwrap();
        write(dir, "alerts.json", alerts);
        let manifest = Manifest::new(
            "2026-07-12T10:00:00+00:00".to_string(),
            reason,
            vec!["alerts.json".to_string()],
            false,
        );
        write(dir, MANIFEST_FILE_NAME, &manifest.to_toml().unwrap());
    }

    fn confirmed(source: Option<PathBuf>) -> RestoreOptions {
        RestoreOptions {
            source,
            yes: true,
            force: false,
        }
    }

    /// Later than every fixture backup, so the backup a restore takes sorts first.
    fn restore_time() -> chrono::DateTime<chrono::Local> {
        chrono::DateTime::parse_from_rfc3339("2026-03-01T00:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Local)
    }

    fn reasons_in(auto_dir: &Path) -> Vec<Reason> {
        super::super::valid_backup_dirs(auto_dir)
            .iter()
            .map(|dir| {
                let toml = std::fs::read_to_string(dir.join(MANIFEST_FILE_NAME)).unwrap();
                Manifest::from_toml(&toml).unwrap().reason
            })
            .collect()
    }

    #[test]
    fn describe_names_the_age_and_the_reason() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-04T12:00:00+00:00")
            .unwrap()
            .with_timezone(&chrono::Local);
        let cases = [
            ("2026-12-04T12:00:00+00:00", "just now"),
            ("2026-12-04T11:59:01+00:00", "just now"),
            ("2026-12-04T11:59:00+00:00", "1 minute ago"),
            ("2026-12-04T11:57:30+00:00", "2 minutes ago"),
            ("2026-12-04T11:00:00+00:00", "1 hour ago"),
            ("2026-12-03T12:00:01+00:00", "23 hours ago"),
            ("2026-12-03T12:00:00+00:00", "1 day ago"),
            ("2026-11-01T12:00:00+00:00", "33 days ago"),
            ("2026-12-04T12:00:01+00:00", "at 2026-12-04T12:00:01+00:00"),
            ("yesterday", "at yesterday"),
        ];
        for (created, expected) in cases {
            assert_eq!(describe_age(created, now), expected, "{created}");
        }

        let manifest = Manifest::new(
            "2026-12-04T11:00:00+00:00".to_string(),
            Reason::PreRestore,
            Vec::new(),
            false,
        );
        let described = describe(Some(&manifest), now);
        assert!(described.starts_with("taken 1 hour ago (pre-restore, daemon "));
        assert!(described.contains(crate::VERSION), "{described}");
        assert!(describe(None, now).contains("unknown"));
    }

    #[test]
    fn restore_backs_up_the_current_config_first() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            let backups = tmp.path().join("backups");
            std::fs::create_dir_all(&config).unwrap();
            write(&config, "alerts.json", VALID_ALERTS);
            stage_backup(
                &backups.join("2026-01-01T00-00-00"),
                Reason::Manual,
                "{\"alerts\":[ ]}",
            );
            let newest = "{\"alerts\":[  ]}";
            stage_backup(
                &backups.join("auto").join("2026-02-01T00-00-00"),
                Reason::Change,
                newest,
            );

            restore_at(&confirmed(None), &config, &backups, restore_time)
                .await
                .unwrap();

            assert_eq!(
                std::fs::read_to_string(config.join("alerts.json")).unwrap(),
                newest
            );
            let auto = super::super::valid_backup_dirs(&backups.join("auto"));
            assert_eq!(
                reasons_in(&backups.join("auto")),
                [Reason::PreRestore, Reason::Change]
            );
            assert_eq!(
                std::fs::read_to_string(auto[0].join("alerts.json")).unwrap(),
                VALID_ALERTS
            );
        });
    }

    #[test]
    fn restore_over_an_invalid_config_skips_the_backup() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            let backups = tmp.path().join("backups");
            std::fs::create_dir_all(&config).unwrap();
            write(&config, "alerts.json", "{ not json");
            stage_backup(
                &backups.join("2026-01-01T00-00-00"),
                Reason::Manual,
                VALID_ALERTS,
            );

            restore_at(&confirmed(None), &config, &backups, restore_time)
                .await
                .unwrap();

            assert_eq!(
                std::fs::read_to_string(config.join("alerts.json")).unwrap(),
                VALID_ALERTS
            );
            assert!(reasons_in(&backups.join("auto")).is_empty());
        });
    }

    #[test]
    fn restore_of_the_oldest_automatic_backup_survives_its_rotation() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            let backups = tmp.path().join("backups");
            std::fs::create_dir_all(&config).unwrap();
            // Unlike the newest backup, so the backup taken first is not skipped.
            write(&config, "alerts.json", "{\"alerts\":[   ]}");
            let auto = backups.join("auto");
            let oldest_contents = "{\"alerts\":[ ]}";
            for second in 0..super::super::auto::AUTO_KEEP {
                let contents = if second == 0 {
                    oldest_contents
                } else {
                    VALID_ALERTS
                };
                let name = format!("2026-01-01T00-00-{second:02}");
                stage_backup(&auto.join(name), Reason::Change, contents);
            }
            let oldest = auto.join("2026-01-01T00-00-00");

            restore_at(
                &confirmed(Some(oldest.clone())),
                &config,
                &backups,
                restore_time,
            )
            .await
            .unwrap();

            assert_eq!(
                std::fs::read_to_string(config.join("alerts.json")).unwrap(),
                oldest_contents
            );
            assert!(oldest.exists().not());
            let reasons = reasons_in(&auto);
            assert_eq!(reasons.len(), super::super::auto::AUTO_KEEP as usize);
            assert_eq!(reasons[0], Reason::PreRestore);
        });
    }

    #[test]
    fn the_backup_before_a_restore_is_dated_when_taken() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            let backups = tmp.path().join("backups");
            std::fs::create_dir_all(&config).unwrap();
            write(&config, "alerts.json", "{\"alerts\":[ ]}");
            stage_backup(
                &backups.join("2026-01-01T00-00-00"),
                Reason::Manual,
                VALID_ALERTS,
            );
            let readings = std::cell::Cell::new(0);
            let last = std::cell::Cell::new(restore_time());
            let clock = || {
                readings.set(readings.get() + 1);
                last.set(restore_time() + chrono::Duration::minutes(readings.get()));
                last.get()
            };

            restore_at(&confirmed(None), &config, &backups, clock)
                .await
                .unwrap();

            assert!(readings.get() > 1);
            let taken = super::super::valid_backup_dirs(&backups.join("auto"));
            assert_eq!(taken.len(), 1);
            let stamp = last.get().format(super::super::STAMP_FORMAT).to_string();
            assert!(
                taken[0].ends_with(&stamp),
                "{} not dated {stamp}",
                taken[0].display()
            );
        });
    }
}

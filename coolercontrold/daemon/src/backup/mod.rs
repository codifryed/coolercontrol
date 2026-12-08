// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A backup is a timestamped directory under `<config_dir>/backups/` holding a
//! byte-for-byte copy of the daemon's on-disk config files plus a
//! `manifest.toml`. Byte copies (not re-serialization) keep the exact bytes and
//! capture every file regardless of what the running command has loaded. Each
//! backup is built in a staging directory and renamed into place, so an
//! interrupted backup never leaves a partial directory in the rotation set.
//! Automatic backups rotate apart, under `backups/auto/`.

mod archive;
mod auto;
mod list;
mod manifest;
mod pending;
mod restore;

pub use auto::AutoBackups;
pub use list::{describe_backup, list_backups, run_list, BackupInfo};
pub use manifest::Reason;
pub use pending::{
    apply_pending_restore, discard_pending_restore, is_restore_pending, stage_restore,
    StageRestoreError,
};
pub use restore::{run_restore, RestoreOptions};

use std::fs::Permissions;
use std::ops::Not;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use log::warn;

use crate::cc_fs;
use crate::config_validate::CONFIG_FILE_NAMES;
use crate::paths;
use manifest::{Manifest, MANIFEST_FILE_NAME};

pub const DEFAULT_KEEP: u32 = 10;

/// `strftime` pattern for backup directory names. Colon-free so it is a valid,
/// tidy path segment, and fixed-width so a reverse lexical sort is newest-first.
const STAMP_FORMAT: &str = "%Y-%m-%dT%H-%M-%S";

/// Hidden, so rotation skips an in-progress staging directory.
const STAGING_PREFIX: &str = ".staging-";

const AUTO_DIR_NAME: &str = "auto";

const MAX_SAME_SECOND_BACKUPS: u32 = 99;

pub struct BackupOptions {
    pub keep: u32,
    pub include_secrets: bool,
    pub archive: bool,
    /// `None` means the current directory.
    pub output: Option<PathBuf>,
}

impl Default for BackupOptions {
    fn default() -> Self {
        Self {
            keep: DEFAULT_KEEP,
            include_secrets: false,
            archive: false,
            output: None,
        }
    }
}

pub struct BackupOutput {
    pub dir: PathBuf,
    pub archive: Option<PathBuf>,
}

struct SourceFile {
    path: PathBuf,
    name: String,
}

struct CapturedFile {
    name: String,
    bytes: Vec<u8>,
}

pub async fn run_backup(opts: &BackupOptions) -> Result<BackupOutput> {
    let sources = default_sources(opts.include_secrets);
    create_backup(paths::backups_dir(), &sources, opts).await
}

/// As `coolercontrold backup` takes it by default: no credentials, the default
/// keep.
pub async fn back_up_now(config_dir: &Path, backups_dir: &Path) -> Result<PathBuf> {
    let files = read_sources(&config_sources(config_dir)).await?;
    let now = chrono::Local::now();
    publish(backups_dir, files, Reason::Manual, false, DEFAULT_KEEP, now).await
}

/// Parameterized on the backups directory and source list so it is testable
/// without touching the global config paths.
async fn create_backup(
    backups_dir: &Path,
    sources: &[SourceFile],
    opts: &BackupOptions,
) -> Result<BackupOutput> {
    let files = read_sources(sources).await?;
    let dir = publish(
        backups_dir,
        files,
        Reason::Manual,
        opts.include_secrets,
        opts.keep,
        chrono::Local::now(),
    )
    .await?;
    let archive = maybe_archive(&dir, opts)?;
    Ok(BackupOutput { dir, archive })
}

async fn publish(
    rotation_dir: &Path,
    files: Vec<CapturedFile>,
    reason: Reason,
    includes_secrets: bool,
    keep: u32,
    now: chrono::DateTime<chrono::Local>,
) -> Result<PathBuf> {
    assert!(keep >= 1, "a backup rotation must retain at least one");
    prepare_backups_dir(rotation_dir).await?;

    let stamp = now.format(STAMP_FORMAT).to_string();
    let staging = rotation_dir.join(format!("{STAGING_PREFIX}{stamp}"));
    reset_staging_dir(&staging).await?;

    let mut names = Vec::with_capacity(files.len());
    for file in files {
        let target = staging.join(&file.name);
        cc_fs::write(&target, file.bytes)
            .await
            .with_context(|| format!("Writing backup file {}", target.display()))?;
        names.push(file.name);
    }
    let manifest = Manifest::new(now.to_rfc3339(), reason, names, includes_secrets);
    cc_fs::write_string(staging.join(MANIFEST_FILE_NAME), manifest.to_toml()?)
        .await
        .context("Writing backup manifest")?;

    let final_dir = unique_dir(rotation_dir, &stamp);
    cc_fs::rename(&staging, &final_dir)
        .await
        .with_context(|| format!("Publishing backup to {}", final_dir.display()))?;
    prune_backups(rotation_dir, keep).await;
    Ok(final_dir)
}

/// Named by the backup's unique directory name so distinct backups never collide
/// on the same destination.
fn maybe_archive(final_dir: &Path, opts: &BackupOptions) -> Result<Option<PathBuf>> {
    if !opts.archive {
        return Ok(None);
    }
    let name = final_dir
        .file_name()
        .expect("backup dir has a name")
        .to_string_lossy();
    let path = archive::write(
        final_dir,
        name.as_ref(),
        opts.output.as_deref(),
        opts.include_secrets,
    )?;
    Ok(Some(path))
}

fn default_sources(include_secrets: bool) -> Vec<SourceFile> {
    let mut sources = config_sources(paths::config_dir());
    if include_secrets {
        sources.push(source(paths::passwd_file()));
        sources.push(source(paths::tokens_file()));
    }
    sources
}

fn config_sources(config_dir: &Path) -> Vec<SourceFile> {
    // Room for the two credential files a manual backup may add.
    let mut sources = Vec::with_capacity(CONFIG_FILE_NAMES.len() + 2);
    sources.extend(CONFIG_FILE_NAMES.iter().map(|name| SourceFile {
        path: config_dir.join(name),
        name: (*name).to_string(),
    }));
    sources
}

fn source(path: &Path) -> SourceFile {
    // Every config path is a constant ending in a file name.
    let name = path
        .file_name()
        .expect("config path has a file name")
        .to_string_lossy()
        .into_owned();
    SourceFile {
        path: path.to_path_buf(),
        name,
    }
}

async fn prepare_backups_dir(backups_dir: &Path) -> Result<()> {
    cc_fs::create_dir_all(backups_dir)
        .await
        .with_context(|| format!("Creating backups directory {}", backups_dir.display()))?;
    // Root-only: backups hold config and, when opted in, credential files.
    cc_fs::set_permissions(backups_dir, Permissions::from_mode(0o700))
        .await
        .with_context(|| format!("Securing backups directory {}", backups_dir.display()))
}

async fn reset_staging_dir(staging: &Path) -> Result<()> {
    // A crashed run may have left one behind.
    if cc_fs::exists(staging) {
        cc_fs::remove_dir_all(staging)
            .await
            .with_context(|| format!("Clearing stale staging dir {}", staging.display()))?;
    }
    cc_fs::create_dir_all(staging)
        .await
        .with_context(|| format!("Creating staging dir {}", staging.display()))
}

/// Missing files are skipped so a fresh install with no alerts/modes still backs
/// up.
async fn read_sources(sources: &[SourceFile]) -> Result<Vec<CapturedFile>> {
    let mut files = Vec::with_capacity(sources.len());
    for source in sources {
        if cc_fs::exists(&source.path).not() {
            continue;
        }
        let bytes = cc_fs::read_image(&source.path)
            .await
            .with_context(|| format!("Reading {} for backup", source.path.display()))?;
        files.push(CapturedFile {
            name: source.name.clone(),
            bytes,
        });
    }
    Ok(files)
}

/// Picks a backup directory name that sorts after every backup of the same second,
/// with a bounded, zero-padded suffix (`-09` before `-10`). It never takes a gap a
/// prune left, which would sort the newest backup as the oldest.
fn unique_dir(backups_dir: &Path, stamp: &str) -> PathBuf {
    const _: () = assert!(MAX_SAME_SECOND_BACKUPS <= 99);
    let suffixed = |n: u32| backups_dir.join(format!("{stamp}-{n:02}"));
    let highest = (1..=MAX_SAME_SECOND_BACKUPS)
        .rev()
        .find(|n| suffixed(*n).exists());
    match highest {
        Some(n) => suffixed((n + 1).min(MAX_SAME_SECOND_BACKUPS)),
        None if backups_dir.join(stamp).exists() => suffixed(1),
        None => backups_dir.join(stamp),
    }
}

/// Failures are logged, not fatal: a fresh backup already succeeded by this
/// point.
async fn prune_backups(backups_dir: &Path, keep: u32) {
    let mut dirs = valid_backup_dirs(backups_dir);
    let keep = keep as usize;
    if dirs.len() <= keep {
        return;
    }
    for path in dirs.split_off(keep) {
        if let Err(err) = cc_fs::remove_dir_all(&path).await {
            warn!("Could not prune old backup {}: {err}", path.display());
        }
    }
}

/// Only a directory containing a manifest is a backup. A staging directory is
/// hidden and skipped, even when a crash left it with a manifest.
fn valid_backup_dirs(backups_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = cc_fs::read_dir(backups_dir) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with('.').not())
        .map(|entry| entry.path())
        .filter(|path| path.join(MANIFEST_FILE_NAME).exists())
        .collect();
    sort_newest_first(&mut dirs);
    dirs
}

/// It holds no manifest at its root, so the manual rotation, and daemons from
/// before automatic backups, skip it.
fn auto_dir(backups_dir: &Path) -> PathBuf {
    backups_dir.join(AUTO_DIR_NAME)
}

fn all_backup_dirs(backups_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = valid_backup_dirs(backups_dir);
    dirs.extend(valid_backup_dirs(&auto_dir(backups_dir)));
    sort_newest_first(&mut dirs);
    dirs
}

fn sort_newest_first(dirs: &mut [PathBuf]) {
    // Directory names are fixed-width timestamps, so reverse name order is newest-first.
    dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(dir: &Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).unwrap();
    }

    fn source_file(dir: &Path, name: &str) -> SourceFile {
        SourceFile {
            path: dir.join(name),
            name: name.to_string(),
        }
    }

    fn make_backup_dir(backups_dir: &Path, name: &str) {
        let dir = backups_dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(MANIFEST_FILE_NAME), "format_version = 1\n").unwrap();
    }

    #[test]
    fn create_backup_captures_present_files_and_skips_missing() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("src");
            std::fs::create_dir_all(&src).unwrap();
            write_file(&src, "config.toml", "answer = 42\n");
            write_file(&src, "alerts.json", "{\"a\":1}");
            // modes.json intentionally absent to exercise the skip path.
            let sources = [
                source_file(&src, "config.toml"),
                source_file(&src, "alerts.json"),
                source_file(&src, "modes.json"),
            ];
            let backups = tmp.path().join("backups");

            let out = create_backup(
                &backups,
                &sources,
                &BackupOptions {
                    keep: 10,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
            let dir = out.dir;
            assert!(out.archive.is_none());

            assert!(dir.exists());
            assert_eq!(
                std::fs::read_to_string(dir.join("config.toml")).unwrap(),
                "answer = 42\n"
            );
            assert!(dir.join("alerts.json").exists());
            assert!(!dir.join("modes.json").exists());

            let manifest = Manifest::from_toml(
                &std::fs::read_to_string(dir.join(MANIFEST_FILE_NAME)).unwrap(),
            )
            .unwrap();
            assert_eq!(manifest.files, vec!["config.toml", "alerts.json"]);
            assert_eq!(manifest.reason, Reason::Manual);
            assert!(!manifest.includes_secrets);
            assert_eq!(manifest.daemon_version, crate::VERSION);

            let leftover_staging = std::fs::read_dir(&backups)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(STAGING_PREFIX));
            assert!(!leftover_staging);
        });
    }

    #[test]
    fn unique_dir_names_sort_after_the_same_second() {
        let tmp = tempfile::tempdir().unwrap();
        let stamp = "2026-07-12T10-00-00";
        let mut names = Vec::new();
        for _ in 0..12 {
            let dir = unique_dir(tmp.path(), stamp);
            assert!(dir.exists().not());
            std::fs::create_dir_all(&dir).unwrap();
            names.push(dir.file_name().unwrap().to_string_lossy().into_owned());
        }
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        assert_eq!(names[1], format!("{stamp}-01"));
        assert_eq!(names[11], format!("{stamp}-11"));

        // A prune freed the bare stamp and the first suffix.
        std::fs::remove_dir(tmp.path().join(stamp)).unwrap();
        std::fs::remove_dir(tmp.path().join(format!("{stamp}-01"))).unwrap();
        let next = unique_dir(tmp.path(), stamp);
        assert_eq!(
            next.file_name().unwrap().to_string_lossy(),
            format!("{stamp}-12")
        );
    }

    #[test]
    fn rotation_keeps_newest_n() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let backups = tmp.path().join("backups");
            std::fs::create_dir_all(&backups).unwrap();
            for i in 0..12 {
                make_backup_dir(&backups, &format!("2026-07-12T10-00-{i:02}"));
            }

            prune_backups(&backups, 10).await;

            let remaining: std::collections::BTreeSet<String> = std::fs::read_dir(&backups)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(remaining.len(), 10);
            assert!(!remaining.contains("2026-07-12T10-00-00"));
            assert!(!remaining.contains("2026-07-12T10-00-01"));
            assert!(remaining.contains("2026-07-12T10-00-02"));
            assert!(remaining.contains("2026-07-12T10-00-11"));
        });
    }

    #[test]
    fn valid_backup_dirs_ignores_non_backups() {
        let tmp = tempfile::tempdir().unwrap();
        let backups = tmp.path().join("backups");
        std::fs::create_dir_all(&backups).unwrap();
        make_backup_dir(&backups, "2026-07-12T10-00-00");
        std::fs::create_dir_all(backups.join("not-a-backup")).unwrap();
        std::fs::write(backups.join("loose.txt"), "x").unwrap();

        // A crash after the manifest was written but before the rename.
        make_backup_dir(&backups, &format!("{STAGING_PREFIX}2026-07-12T11-00-00"));
        // The automatic rotation directory has no manifest of its own.
        make_backup_dir(&auto_dir(&backups), "2026-07-12T12-00-00");

        let dirs = valid_backup_dirs(&backups);

        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].file_name().unwrap(), "2026-07-12T10-00-00");
    }

    #[test]
    fn all_backup_dirs_merges_both_rotations_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let backups = tmp.path().join("backups");
        let auto = auto_dir(&backups);
        make_backup_dir(&backups, "2026-07-12T10-00-00");
        make_backup_dir(&auto, "2026-07-12T11-00-00");
        make_backup_dir(&backups, "2026-07-12T12-00-00");
        make_backup_dir(&auto, "2026-07-12T12-00-00-01");

        let all = all_backup_dirs(&backups);

        let expected = [
            auto.join("2026-07-12T12-00-00-01"),
            backups.join("2026-07-12T12-00-00"),
            auto.join("2026-07-12T11-00-00"),
            backups.join("2026-07-12T10-00-00"),
        ];
        assert_eq!(all, expected);
        assert_eq!(valid_backup_dirs(&backups).len(), 2);
        assert_eq!(valid_backup_dirs(&auto).len(), 2);
        assert!(all_backup_dirs(&tmp.path().join("missing")).is_empty());
    }

    #[test]
    fn default_sources_adds_secrets_only_when_opted_in() {
        let paths: Vec<PathBuf> = default_sources(false).into_iter().map(|s| s.path).collect();
        let expected = [
            paths::config_file(),
            paths::ui_config_file(),
            paths::alert_config_file(),
            paths::mode_config_file(),
            paths::calibration_config_file(),
            paths::overrides_file(),
            paths::detect_override_file(),
        ];
        assert_eq!(paths, expected);

        let without: Vec<String> = default_sources(false)
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(without.len(), 7);
        assert!(!without.iter().any(|n| n == ".passwd"));
        assert!(!without.iter().any(|n| n == ".tokens"));

        let with: Vec<String> = default_sources(true)
            .iter()
            .map(|s| s.name.clone())
            .collect();
        assert_eq!(with.len(), 9);
        assert!(with.iter().any(|n| n == ".passwd"));
        assert!(with.iter().any(|n| n == ".tokens"));
    }

    #[test]
    fn create_backup_with_secrets_and_archive() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let src = tmp.path().join("src");
            std::fs::create_dir_all(&src).unwrap();
            write_file(&src, "config.toml", "answer = 42\n");
            write_file(&src, ".passwd", "hash");
            let sources = [
                source_file(&src, "config.toml"),
                source_file(&src, ".passwd"),
            ];
            let backups = tmp.path().join("backups");
            let out_dir = tmp.path().join("out");
            std::fs::create_dir_all(&out_dir).unwrap();

            let out = create_backup(
                &backups,
                &sources,
                &BackupOptions {
                    keep: 10,
                    include_secrets: true,
                    archive: true,
                    output: Some(out_dir.clone()),
                },
            )
            .await
            .unwrap();

            assert!(out.dir.join(".passwd").exists());
            let manifest = Manifest::from_toml(
                &std::fs::read_to_string(out.dir.join(MANIFEST_FILE_NAME)).unwrap(),
            )
            .unwrap();
            assert!(manifest.includes_secrets);

            let archive = out.archive.expect("archive was requested");
            assert_eq!(archive.parent().unwrap(), out_dir);
            let name = out.dir.file_name().unwrap().to_string_lossy().into_owned();
            let extract = tmp.path().join("extract");
            let decoder = flate2::read::GzDecoder::new(std::fs::File::open(&archive).unwrap());
            tar::Archive::new(decoder).unpack(&extract).unwrap();
            assert!(extract.join(&name).join(".passwd").exists());
            assert_eq!(
                std::fs::read_to_string(extract.join(&name).join("config.toml")).unwrap(),
                "answer = 42\n"
            );
        });
    }
}

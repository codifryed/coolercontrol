// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Lists the available backups, newest first, from each backup's manifest.

use std::path::{Path, PathBuf};

use anyhow::Result;

use super::manifest::Manifest;
use crate::cc_fs;
use crate::paths;

/// A backup, manual or automatic, as listed.
#[derive(Debug, Clone)]
pub struct BackupInfo {
    /// Its path under the backups directory: the time it was taken, under `auto/`
    /// for an automatic backup.
    pub name: String,
    pub path: PathBuf,
    pub automatic: bool,
    /// None when the manifest is unreadable.
    pub manifest: Option<Manifest>,
    pub size_bytes: u64,
}

/// The manual and automatic backups in `backups_dir`, newest first.
pub async fn list_backups(backups_dir: &Path) -> Vec<BackupInfo> {
    let dirs = super::all_backup_dirs(backups_dir);
    let mut backups = Vec::with_capacity(dirs.len());
    for dir in dirs {
        backups.push(describe_backup(backups_dir, dir).await);
    }
    backups
}

/// The backup at `dir`, one of those in `backups_dir`.
pub async fn describe_backup(backups_dir: &Path, dir: PathBuf) -> BackupInfo {
    assert!(dir.starts_with(backups_dir));
    BackupInfo {
        name: display_name(backups_dir, &dir),
        automatic: dir.starts_with(super::auto_dir(backups_dir)),
        manifest: Manifest::read(&dir).await,
        size_bytes: dir_size(&dir),
        path: dir,
    }
}

/// Prints a table of the manual and automatic backups, newest first.
pub async fn run_list() -> Result<()> {
    let backups_dir = paths::backups_dir();
    let backups = list_backups(backups_dir).await;
    if backups.is_empty() {
        println!("No backups found in {}", backups_dir.display());
        return Ok(());
    }
    println!(
        "{:<27}  {:<11}  {:<9}  {:>5}  {:>9}  secrets",
        "NAME", "REASON", "VERSION", "FILES", "SIZE"
    );
    for backup in &backups {
        let (reason, version, files, includes_secrets) = match &backup.manifest {
            Some(manifest) => (
                manifest.reason.as_str(),
                manifest.daemon_version.as_str(),
                manifest.files.len(),
                manifest.includes_secrets,
            ),
            None => ("?", "?", 0, false),
        };
        println!(
            "{:<27}  {:<11}  {:<9}  {:>5}  {:>9}  {}",
            backup.name,
            reason,
            version,
            files,
            human_size(backup.size_bytes),
            if includes_secrets { "yes" } else { "no" }
        );
    }
    println!("Backups are in {}", backups_dir.display());
    Ok(())
}

/// The backup's path under the backups directory, so an automatic backup reads as
/// `auto/<timestamp>`.
fn display_name(backups_dir: &Path, dir: &Path) -> String {
    dir.strip_prefix(backups_dir)
        .unwrap_or(dir)
        .to_string_lossy()
        .into_owned()
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = cc_fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(std::fs::Metadata::is_file)
        .map(|meta| meta.len())
        .sum()
}

#[allow(clippy::cast_precision_loss)] // Backup sizes are tiny; float rounding is irrelevant.
fn human_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::super::manifest::{Reason, MANIFEST_FILE_NAME};
    use super::*;
    use std::ops::Not;

    /// Goal: `human_size` renders bytes, KiB, and MiB with one decimal. Method:
    /// probe one value in each range.
    #[test]
    fn human_size_scales_units() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(2048), "2.0 KiB");
        assert_eq!(human_size(3 * 1024 * 1024), "3.0 MiB");
    }

    /// Goal: a listed backup carries its manifest, its place, and a non-zero size;
    /// an unreadable manifest is listed without one. Method: list one manual and
    /// one automatic backup, then break a manifest.
    #[test]
    fn list_backups_reads_manifest_place_and_size() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let manual = tmp.path().join("2026-07-12T10-00-00");
            let auto = tmp.path().join("auto").join("2026-07-12T11-00-00");
            for (dir, reason) in [(&manual, Reason::Manual), (&auto, Reason::Upgrade)] {
                std::fs::create_dir_all(dir).unwrap();
                let manifest = Manifest::new(
                    "2026-07-12T10:00:00+00:00".to_string(),
                    reason,
                    vec!["config.toml".to_string()],
                    true,
                );
                std::fs::write(dir.join(MANIFEST_FILE_NAME), manifest.to_toml().unwrap()).unwrap();
                std::fs::write(dir.join("config.toml"), "x = 1\n").unwrap();
            }

            let backups = list_backups(tmp.path()).await;

            assert_eq!(backups.len(), 2);
            assert_eq!(backups[0].name, "auto/2026-07-12T11-00-00");
            assert_eq!(backups[0].path, auto);
            assert!(backups[0].automatic);
            let manifest = backups[0].manifest.as_ref().unwrap();
            assert_eq!(manifest.reason, Reason::Upgrade);
            assert_eq!(manifest.daemon_version, crate::VERSION);
            assert_eq!(manifest.files, ["config.toml"]);
            assert!(backups[0].size_bytes > 0);
            assert_eq!(backups[1].name, "2026-07-12T10-00-00");
            assert!(backups[1].automatic.not());

            std::fs::write(manual.join(MANIFEST_FILE_NAME), "not toml [").unwrap();
            let unreadable = describe_backup(tmp.path(), manual).await;
            assert!(unreadable.manifest.is_none());
        });
    }

    /// Goal: an automatic backup is named by its place under the backups directory,
    /// a manual one by its timestamp alone. Method: name one of each.
    #[test]
    fn display_name_tags_automatic_backups() {
        let backups = Path::new("/etc/coolercontrol/backups");
        assert_eq!(
            display_name(backups, &backups.join("2026-07-12T10-00-00")),
            "2026-07-12T10-00-00"
        );
        assert_eq!(
            display_name(
                backups,
                &backups.join("auto").join("2026-07-12T10-00-00-01")
            ),
            "auto/2026-07-12T10-00-00-01"
        );
    }
}

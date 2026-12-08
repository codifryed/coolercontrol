// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use anyhow::{anyhow, Result};
use log::debug;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata, OpenOptions, Permissions};
use std::io::{ErrorKind, Write};
use std::ops::Not;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The mode of a file only the daemon may read.
pub const PRIVATE_MODE: u32 = 0o600;

/// Numbers the tmp files of this process, so overlapping saves of one file never share a tmp.
static TMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// A taken tmp name is a leftover of a dead process that had our pid. Each try takes a new name.
const TMP_CREATE_ATTEMPTS_MAX: u32 = 4;

/// Directory entries one startup sweep looks at. The config and data dirs hold a handful of files.
const TMP_SWEEP_ENTRIES_MAX: usize = 1024;

/// Writes the given string `txt` to a file at the given `path`.
///
/// This function writes the bytes of `txt` to the file at `path`. If any of
/// the operations fail, the function will return an error.
pub async fn write_string(path: impl AsRef<Path>, txt: String) -> Result<()> {
    write(path, txt.into_bytes()).await
}

/// Writes the given `data` to a file at the given `path`.
///
/// Opens (or creates/truncates) the file at `path` and writes all of `data` to it. Returns an error
/// if any of the operations fail.
pub async fn write(path: impl AsRef<Path>, data: Vec<u8>) -> Result<()> {
    Ok(tokio::fs::write(path, data).await?)
}

/// `write` as a blocking call, for a device's IO thread, which has no runtime.
pub fn write_blocking(path: &Path, data: &[u8]) -> Result<()> {
    Ok(std::fs::write(path, data)?)
}

/// `write_atomic` for text.
pub async fn write_string_atomic(path: impl AsRef<Path>, txt: String) -> Result<()> {
    write_atomic(path, txt.into_bytes()).await
}

/// Replaces the file at `path` with `data` so that a reader, or a crash, sees either the whole old
/// file or the whole new one.
///
/// `write` truncates first, so a stop between the truncate and the write leaves an empty file. For
/// config and state files only: a sysfs or procfs file cannot be renamed over.
pub async fn write_atomic(path: impl AsRef<Path>, data: Vec<u8>) -> Result<()> {
    let path = path.as_ref().to_path_buf();
    crate::rt::spawn_blocking(move || write_atomic_blocking(&path, &data)).await?
}

/// Writes a tmp sibling, syncs it, and renames it over the target.
fn write_atomic_blocking(path: &Path, data: &[u8]) -> Result<()> {
    // Written through a symlink, so the link survives. A target that does not exist yet has
    // nothing to resolve.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Some(file_name) = target.file_name() else {
        return Err(anyhow!("No file name in {}", target.display()));
    };
    let target_metadata = std::fs::metadata(&target).ok();
    let (file, tmp) = match create_tmp(&target, file_name, target_metadata.is_some()) {
        Ok(created) => created,
        Err(err) => {
            if create_needs_in_place_write(&err, target_metadata.is_some()) {
                debug!(
                    "Cannot create a tmp file beside {}, writing in place: {err}",
                    target.display()
                );
                return Ok(std::fs::write(&target, data)?);
            }
            return Err(err.into());
        }
    };
    assert_eq!(tmp.parent(), target.parent());
    assert_ne!(tmp, target);
    if let Err(err) = write_tmp(file, target_metadata.as_ref(), data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    let Err(err) = std::fs::rename(&tmp, &target) else {
        sync_parent_dir(&target);
        return Ok(());
    };
    let _ = std::fs::remove_file(&tmp);
    if rename_needs_in_place_write(&err) {
        debug!(
            "Cannot rename over {}, writing in place: {err}",
            target.display()
        );
        return Ok(std::fs::write(&target, data)?);
    }
    Err(err.into())
}

/// Replaces the file at `path` with `data` in a file that is private from its first byte.
///
/// A write in place keeps the mode of the file it truncates, so a secret written over a
/// readable file is readable until its mode is set. This writes a private tmp sibling and
/// renames it over the target, whatever the mode of the file it replaces.
pub async fn write_private_atomic(path: impl AsRef<Path>, data: Vec<u8>) -> Result<()> {
    let path = path.as_ref().to_path_buf();
    crate::rt::spawn_blocking(move || write_private_atomic_blocking(&path, &data)).await?
}

pub fn write_private_atomic_blocking(path: &Path, data: &[u8]) -> Result<()> {
    let Some(file_name) = path.file_name() else {
        return Err(anyhow!("No file name in {}", path.display()));
    };
    // The shared tmp name, so the startup sweep removes one a crash leaves behind. One
    // sequence is enough: the tmp of an earlier write is removed first.
    let tmp = tmp_sibling(path, file_name, 0);
    assert_ne!(tmp, path);
    assert_eq!(tmp.parent(), path.parent());
    // A tmp left by a stopped earlier run. `create_new` does not follow a planted link.
    let _ = std::fs::remove_file(&tmp);
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_MODE)
        .open(&tmp)
        .and_then(|mut file| {
            // The umask can only take bits away, so this pins the exact mode.
            file.set_permissions(Permissions::from_mode(PRIVATE_MODE))?;
            file.write_all(data)?;
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(err) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    sync_parent_dir(path);
    Ok(())
}

/// Creates a tmp that no other writer has. `create_new` neither truncates another writer's tmp
/// nor follows a planted symlink.
fn create_tmp(
    target: &Path,
    file_name: &OsStr,
    target_exists: bool,
) -> std::io::Result<(File, PathBuf)> {
    create_tmp_from(target, file_name, target_exists, || {
        TMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
    })
}

/// `create_tmp` with the sequence source passed in, so a test can pick the names tried.
fn create_tmp_from(
    target: &Path,
    file_name: &OsStr,
    target_exists: bool,
    mut sequence_next: impl FnMut() -> u64,
) -> std::io::Result<(File, PathBuf)> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    if target_exists {
        // Private until the target's mode is applied. A new file keeps the default mode.
        options.mode(0o600);
    }
    for _ in 0..TMP_CREATE_ATTEMPTS_MAX {
        let tmp = tmp_sibling(target, file_name, sequence_next());
        match options.open(&tmp) {
            Ok(file) => return Ok((file, tmp)),
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                let _ = std::fs::remove_file(&tmp);
            }
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        ErrorKind::AlreadyExists,
        format!("No free tmp file name beside {}", target.display()),
    ))
}

/// `.{name}.{pid}.{sequence}.tmp` beside the target: the same filesystem, which a rename needs.
pub fn tmp_sibling(target: &Path, file_name: &OsStr, sequence: u64) -> PathBuf {
    let suffix = format!(".{}.{sequence}.tmp", std::process::id());
    let mut tmp_name = OsString::with_capacity(1 + file_name.len() + suffix.len());
    tmp_name.push(".");
    tmp_name.push(file_name);
    tmp_name.push(suffix);
    target.with_file_name(tmp_name)
}

/// Writes `data` to the tmp and syncs it to disk. A rename gives the target a new inode, so the
/// mode of an existing target is carried over.
fn write_tmp(
    mut file: File,
    target_metadata: Option<&Metadata>,
    data: &[u8],
) -> std::io::Result<()> {
    file.write_all(data)?;
    if let Some(metadata) = target_metadata {
        file.set_permissions(metadata.permissions())?;
    }
    file.sync_all()
}

/// A writable file can sit in a directory that takes no new files, such as one bind-mounted into
/// a read-only container root. Without a target there is nothing to write in place.
fn create_needs_in_place_write(err: &std::io::Error, target_exists: bool) -> bool {
    if target_exists {
        matches!(
            err.kind(),
            ErrorKind::ReadOnlyFilesystem | ErrorKind::PermissionDenied
        )
    } else {
        false
    }
}

/// A file bind-mounted into a container on its own is a mount point, which refuses a rename over
/// it. The in-place write is all that is left there.
fn rename_needs_in_place_write(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::ResourceBusy | ErrorKind::CrossesDevices
    )
}

/// Makes the rename itself durable. Best effort: the new contents are already safe.
pub fn sync_parent_dir(target: &Path) {
    let Some(parent) = target.parent() else {
        return;
    };
    if let Ok(dir) = File::open(parent) {
        let _ = dir.sync_all();
    }
}

/// Removes the tmp files a stopped daemon left in `dir`, and returns how many it removed.
///
/// For startup only, before the first save: the tmp file of a running save has the same name
/// shape. Best effort: a directory that cannot be read, or a file that cannot be removed, is left.
pub async fn remove_stale_tmp_files(dir: impl AsRef<Path>) -> usize {
    let dir = dir.as_ref().to_path_buf();
    let removed_count = crate::rt::spawn_blocking(move || remove_stale_tmp_files_blocking(&dir))
        .await
        .unwrap_or(0);
    assert!(removed_count <= TMP_SWEEP_ENTRIES_MAX);
    removed_count
}

fn remove_stale_tmp_files_blocking(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed_count = 0;
    for entry in entries.take(TMP_SWEEP_ENTRIES_MAX).flatten() {
        if is_tmp_file_name(&entry.file_name()).not() {
            continue;
        }
        // Not followed: only a regular file is one of ours.
        let is_file = entry.file_type().is_ok_and(|file_type| file_type.is_file());
        if is_file.not() {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => {
                debug!("Removed leftover tmp file {}", entry.path().display());
                removed_count += 1;
            }
            Err(err) => debug!(
                "Cannot remove leftover tmp file {}: {err}",
                entry.path().display()
            ),
        }
    }
    removed_count
}

/// Whether `file_name` has the shape `tmp_sibling` gives: `.{name}.{pid}.{sequence}.tmp`.
fn is_tmp_file_name(file_name: &OsStr) -> bool {
    let Some(file_name) = file_name.to_str() else {
        return false;
    };
    let Some(stem) = file_name
        .strip_prefix('.')
        .and_then(|rest| rest.strip_suffix(".tmp"))
    else {
        return false;
    };
    let mut parts = stem.rsplitn(3, '.');
    let (Some(sequence), Some(pid), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    sequence.parse::<u64>().is_ok() && pid.parse::<u32>().is_ok()
}

/// Records the files created directly in a directory, which a rename into it is not.
#[cfg(all(test, feature = "gated-tests"))]
pub struct CreateWatch(nix::sys::inotify::Inotify);

#[cfg(all(test, feature = "gated-tests"))]
impl CreateWatch {
    pub fn new(dir: &Path) -> Self {
        use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
        let inotify = Inotify::init(InitFlags::IN_NONBLOCK).unwrap();
        inotify.add_watch(dir, AddWatchFlags::IN_CREATE).unwrap();
        Self(inotify)
    }

    /// The names created since `new`.
    pub fn created_names(&self) -> Vec<OsString> {
        const EVENT_READS_MAX: usize = 64;
        let mut names = Vec::new();
        for _ in 0..EVENT_READS_MAX {
            match self.0.read_events() {
                Ok(events) => names.extend(events.into_iter().filter_map(|event| event.name)),
                Err(nix::errno::Errno::EAGAIN) => return names,
                Err(err) => panic!("Reading inotify events failed: {err}"),
            }
        }
        panic!("More than {EVENT_READS_MAX} reads of inotify events");
    }
}

/// Atomically renames `from` to `to` on the same filesystem (a metadata-only
/// operation). Used to publish a fully written tmp file over its target so a
/// crash mid-write cannot leave a partial file at `to`.
pub async fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<()> {
    Ok(tokio::fs::rename(from, to).await?)
}

/// Recursively creates a directory and all of its parent components if they
/// are missing.
///
/// This function creates all directories in the specified path that do not
/// already exist. If the directory already exists, this function does nothing.
///
/// # Returns
///
/// Returns a `Result` indicating success or failure. If the directory creation
/// fails, an error is returned.
///
/// # Errors
///
/// This function will return an error if the directory or any parent component
/// cannot be created. Possible reasons include lack of permissions, or if a
/// non-directory file exists at one of the parent component paths.
pub async fn create_dir_all(path: impl AsRef<Path>) -> Result<()> {
    Ok(tokio::fs::create_dir_all(path).await?)
}

/// Removes a file from the filesystem.
///
/// This function removes the specified file from the filesystem. If the
/// file does not exist, this function does nothing.
///
/// # Returns
///
/// Returns a `Result` indicating success or failure. If the removal fails, an
/// error is returned.
///
/// # Errors
///
/// This function will return an error if the file cannot be removed. Possible
/// reasons include lack of permissions, or if the file is a directory.
pub async fn remove_file(path: impl AsRef<Path>) -> Result<()> {
    Ok(tokio::fs::remove_file(path).await?)
}

/// Recursively removes a directory and all of its contents.
///
/// This function removes the specified directory and all of its contents from
/// the filesystem. If the directory does not exist, this function does nothing.
///
/// # Returns
///
/// Returns a `Result` indicating success or failure. If the removal fails, an
/// error is returned.
///
/// # Errors
///
/// This function will return an error if the directory cannot be removed.
/// Possible reasons include lack of permissions, or if a non-directory file
/// exists at the specified path.
///
pub async fn remove_dir_all(path: impl AsRef<Path>) -> Result<()> {
    Ok(tokio::fs::remove_dir_all(path).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cc_fs::test_runtime;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// Goal: a store that does not exist yet is created with the given contents. Method: write to
    /// a fresh path in a tempdir and read it back.
    #[test]
    fn write_atomic_creates_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alerts.json");
        test_runtime(async {
            write_string_atomic(&path, "new".to_string()).await.unwrap();
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    }

    /// Goal: an existing file is replaced, not truncated in place, and no tmp file is left.
    /// Method: overwrite a file and check its contents, that its inode changed, and that the
    /// directory holds only the target.
    #[test]
    fn write_atomic_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alerts.json");
        std::fs::write(&path, "old").unwrap();
        let inode_old = std::fs::metadata(&path).unwrap().ino();
        test_runtime(async {
            write_string_atomic(&path, "new".to_string()).await.unwrap();
        });
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_ne!(std::fs::metadata(&path).unwrap().ino(), inode_old);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Goal: the replacement keeps the mode the file had, since a rename brings a new inode.
    /// Method: restrict a file to its owner, overwrite it, and read the mode back.
    #[test]
    fn write_atomic_keeps_the_existing_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        test_runtime(async {
            write_string_atomic(&path, "new".to_string()).await.unwrap();
        });
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// Goal: a write that fails leaves what was there and no tmp file. Method: make the target
    /// a directory that is not empty, which refuses the rename, and check both.
    #[test]
    fn write_atomic_failure_leaves_the_target_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alerts.json");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("kept"), "old").unwrap();
        let result = test_runtime(write_string_atomic(&path, "new".to_string()));
        assert!(result.is_err());
        assert_eq!(std::fs::read_to_string(path.join("kept")).unwrap(), "old");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Goal: a new file gets the mode a plain create gives, not the private tmp mode.
    /// Method: create one file with each kind of write and compare their modes.
    #[test]
    fn write_atomic_creates_a_new_file_with_the_default_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("modes.json");
        let path_plain = dir.path().join("plain.json");
        std::fs::write(&path_plain, "new").unwrap();
        test_runtime(async {
            write_string_atomic(&path, "new".to_string()).await.unwrap();
        });
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        let mode_plain = std::fs::metadata(&path_plain).unwrap().permissions().mode();
        assert_eq!(mode, mode_plain);
    }

    /// Goal: the tmp of an existing target is private while it is filled, sits beside the
    /// target, and shares its name with no other tmp. Method: create two tmp files for one
    /// existing target and compare their modes, directories and names.
    #[test]
    fn tmp_of_an_existing_target_is_private_and_unique() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "old").unwrap();
        let file_name = path.file_name().unwrap();
        let (file, tmp) = create_tmp(&path, file_name, true).unwrap();
        let (_file_other, tmp_other) = create_tmp(&path, file_name, true).unwrap();
        let mode = file.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(tmp.parent(), path.parent());
        assert_ne!(tmp, tmp_other);
    }

    /// Goal: a stale tmp that holds the next name is removed and the create moves on to the
    /// name after it. Method: plant a file at the first sequence an injected counter gives, then
    /// check which name the tmp got and that the planted file is gone.
    #[test]
    fn create_tmp_skips_and_removes_a_stale_tmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let file_name = path.file_name().unwrap();
        let stale = tmp_sibling(&path, file_name, 7);
        std::fs::write(&stale, "stale").unwrap();
        let mut sequence = 7;
        let (_file, tmp) = create_tmp_from(&path, file_name, false, || {
            sequence += 1;
            sequence - 1
        })
        .unwrap();
        assert_eq!(tmp, tmp_sibling(&path, file_name, 8));
        assert!(stale.exists().not());
        assert_eq!(std::fs::metadata(&tmp).unwrap().len(), 0);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Goal: the create gives up with `AlreadyExists` once every attempt met a taken name, and
    /// tries no further name. Method: plant a file at each sequence the attempts reach and at
    /// the one after, then check the error, the count of names tried, and which files remain.
    #[test]
    fn create_tmp_gives_up_after_the_attempts_are_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let file_name = path.file_name().unwrap();
        let attempts_max = u64::from(TMP_CREATE_ATTEMPTS_MAX);
        for sequence in 0..=attempts_max {
            std::fs::write(tmp_sibling(&path, file_name, sequence), "stale").unwrap();
        }
        let mut sequence = 0;
        let result = create_tmp_from(&path, file_name, false, || {
            sequence += 1;
            sequence - 1
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(sequence, attempts_max);
        for sequence_tried in 0..attempts_max {
            let tried = tmp_sibling(&path, file_name, sequence_tried);
            assert!(tried.exists().not());
        }
        assert!(tmp_sibling(&path, file_name, attempts_max).exists());
    }

    /// Goal: the startup sweep removes the tmp files of earlier processes and nothing else.
    /// Method: fill a dir with two leftovers, a store, look-alike names, and a directory named
    /// like a tmp file, sweep it, and check what is left.
    #[test]
    fn remove_stale_tmp_files_removes_only_tmp_files() {
        let dir = tempfile::tempdir().unwrap();
        let kept = [
            "config.toml",
            "overrides.toml.tmp",
            ".config.toml.tmp",
            ".config.toml.1.x.tmp",
            ".hidden",
        ];
        for name in kept {
            std::fs::write(dir.path().join(name), "kept").unwrap();
        }
        std::fs::create_dir(dir.path().join(".dir.1.0.tmp")).unwrap();
        let target = dir.path().join("config.toml");
        let file_name = target.file_name().unwrap();
        std::fs::write(tmp_sibling(&target, file_name, 3), "stale").unwrap();
        std::fs::write(dir.path().join(".alerts.json.1.0.tmp"), "stale").unwrap();
        let removed_count = test_runtime(remove_stale_tmp_files(dir.path()));
        assert_eq!(removed_count, 2);
        for name in kept {
            assert!(dir.path().join(name).exists());
        }
        assert!(dir.path().join(".dir.1.0.tmp").is_dir());
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            kept.len() + 1
        );
    }

    /// Goal: a directory that does not exist is not an error for the sweep. Method: sweep a
    /// path that was never created.
    #[test]
    fn remove_stale_tmp_files_ignores_a_missing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let removed_count = test_runtime(remove_stale_tmp_files(dir.path().join("missing")));
        assert_eq!(removed_count, 0);
    }

    /// Goal: a symlinked config file stays a symlink and its real file gets the contents.
    /// Method: write through a link into another directory and inspect both ends.
    #[test]
    fn write_atomic_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        let real = real_dir.join("modes.json");
        std::fs::write(&real, "old").unwrap();
        let link = dir.path().join("modes.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        test_runtime(async {
            write_string_atomic(&link, "new".to_string()).await.unwrap();
        });
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "new");
        assert_eq!(std::fs::read_dir(&real_dir).unwrap().count(), 1);
    }

    /// Goal: overlapping saves of one file each publish a whole copy, and none fails.
    /// Method: threads write payloads of different sizes to one path in rounds. The file must
    /// then equal one payload and be alone in its directory.
    #[test]
    fn write_atomic_concurrent_writers_do_not_clobber_each_other() {
        const WRITER_COUNT: usize = 8;
        const ROUND_COUNT: usize = 25;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "old").unwrap();
        let payloads: Vec<Vec<u8>> = (0..WRITER_COUNT)
            .map(|index| vec![b'a' + u8::try_from(index).unwrap(); (index + 1) * 16 * 1024])
            .collect();
        std::thread::scope(|scope| {
            for payload in &payloads {
                let path = &path;
                scope.spawn(move || {
                    for _ in 0..ROUND_COUNT {
                        write_atomic_blocking(path, payload).unwrap();
                    }
                });
            }
        });
        let written = std::fs::read(&path).unwrap();
        assert!(payloads.contains(&written));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Goal: a tmp that cannot be created falls back to writing in place only when the directory
    /// refuses new files and there is a target to write. Method: exercise the policy directly.
    #[test]
    fn only_a_refused_create_of_an_existing_target_falls_back_to_in_place() {
        let read_only = std::io::Error::from(ErrorKind::ReadOnlyFilesystem);
        let denied = std::io::Error::from(ErrorKind::PermissionDenied);
        let full = std::io::Error::from(ErrorKind::StorageFull);
        assert!(create_needs_in_place_write(&read_only, true));
        assert!(create_needs_in_place_write(&denied, true));
        assert!(create_needs_in_place_write(&full, true).not());
        assert!(create_needs_in_place_write(&read_only, false).not());
        assert!(create_needs_in_place_write(&denied, false).not());
    }

    /// Goal: a writable file in a directory that takes no new files is still saved.
    /// Method: drop the write bit of a tempdir that holds a writable file and write the file.
    /// Gated: root ignores the directory mode, so there the write takes the rename path.
    #[cfg(feature = "gated-tests")]
    #[test]
    fn write_atomic_writes_in_place_in_an_unwritable_directory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let result = test_runtime(write_string_atomic(&path, "new".to_string()));
        // Restored first, so the tempdir can be removed whatever the outcome.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    /// Goal: only a refused rename falls back to writing in place; other failures surface.
    /// Method: exercise the policy directly, since a mount point cannot be made in a test.
    #[test]
    fn only_a_refused_rename_falls_back_to_in_place() {
        let busy = std::io::Error::from(ErrorKind::ResourceBusy);
        let cross = std::io::Error::from(ErrorKind::CrossesDevices);
        let denied = std::io::Error::from(ErrorKind::PermissionDenied);
        assert!(rename_needs_in_place_write(&busy));
        assert!(rename_needs_in_place_write(&cross));
        assert!(rename_needs_in_place_write(&denied).not());
    }
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! File utilities that always run on Tokio, for the auth/session/token subsystem.
//!
//! Unlike the rest of `cc_fs`, which is awaited on the main thread, these are awaited on the
//! sidecar and produce `Send` futures. They exist because that subsystem serves the REST API,
//! which lives on the sidecar: tower-sessions requires `Send` futures, and the axum handlers run
//! there. Main-thread callers (a few startup paths) dispatch onto the sidecar via
//! `SidecarHandle::run`. The contents are tiny and rarely written.

use anyhow::Result;
use std::fs::Permissions;
use std::path::Path;

/// Reads the entire contents of a text file into a UTF-8 encoded string.
pub async fn read_txt(path: impl AsRef<Path>) -> Result<String> {
    Ok(tokio::fs::read_to_string(path).await?)
}

/// Writes the given string `txt` to a file at the given `path`.
pub async fn write_string(path: impl AsRef<Path>, txt: String) -> Result<()> {
    write(path, txt.into_bytes()).await
}

/// Opens (or creates/truncates) the file at `path` and writes all of `data` to it.
pub async fn write(path: impl AsRef<Path>, data: Vec<u8>) -> Result<()> {
    tokio::fs::write(path, data).await?;
    Ok(())
}

/// Recursively creates a directory and all of its missing parent components.
pub async fn create_dir_all(path: impl AsRef<Path>) -> Result<()> {
    Ok(tokio::fs::create_dir_all(path).await?)
}

/// Removes a file from the filesystem.
pub async fn remove_file(path: impl AsRef<Path>) -> Result<()> {
    Ok(tokio::fs::remove_file(path).await?)
}

/// Sets the permissions for the given path.
pub async fn set_permissions(path: impl AsRef<Path>, perm: Permissions) -> Result<()> {
    Ok(tokio::fs::set_permissions(path, perm).await?)
}

/// Replaces the file at `path` with `data` in a file that is private from its first byte.
///
/// A write in place keeps the mode of the file it truncates, so a secret written over a
/// readable file is readable until its mode is set. This writes a private tmp sibling and
/// renames it over the target, whatever the mode of the file it replaces.
pub async fn write_private_atomic(path: impl AsRef<Path>, data: Vec<u8>) -> Result<()> {
    let path = path.as_ref().to_path_buf();
    tokio::task::spawn_blocking(move || super::write_private_atomic_blocking(&path, &data)).await?
}

/// Initialize and run a Tokio runtime for tests of sidecar-resident code.
///
/// A runtime like the sidecar's, for the auth/session/token tests that exercise these helpers. As
/// with the other runtimes, tests must run single-threaded (`serial_test`).
#[allow(dead_code)]
pub fn test_runtime<F: std::future::Future>(future: F) -> F::Output {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio test runtime builds");
    rt.block_on(tokio::task::LocalSet::new().run_until(future))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cc_fs::PRIVATE_MODE;
    use std::ops::Not;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// Goal: a secret replacing a readable file never sits in that file: the target is a
    /// new private file, not the old one rewritten. Method: write over a 0644 file and
    /// check the content, the mode, that the inode changed, and that no tmp is left; then
    /// write where no file exists.
    #[test]
    fn write_private_atomic_replaces_a_readable_file_with_a_private_one() {
        test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(".session_key");
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
            let inode_before = std::fs::metadata(&path).unwrap().ino();

            write_private_atomic(&path, b"secret".to_vec())
                .await
                .unwrap();

            let metadata = std::fs::metadata(&path).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"secret");
            assert_eq!(metadata.permissions().mode() & 0o777, PRIVATE_MODE);
            // Both files exist until the rename, so the new one cannot reuse the inode.
            assert_ne!(metadata.ino(), inode_before);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

            // A tmp a crash left behind has the swept shape and does not block the write.
            let tmp = crate::cc_fs::tmp_sibling(&path, path.file_name().unwrap(), 0);
            std::fs::write(&tmp, "stale").unwrap();
            assert_eq!(crate::cc_fs::remove_stale_tmp_files(dir.path()).await, 1);
            std::fs::write(&tmp, "stale").unwrap();
            write_private_atomic(&path, b"again".to_vec())
                .await
                .unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"again");
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

            let fresh = dir.path().join("fresh");
            assert!(fresh.exists().not());
            write_private_atomic(&fresh, b"secret".to_vec())
                .await
                .unwrap();
            let mode = std::fs::metadata(&fresh).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, PRIVATE_MODE);
        });
    }
}

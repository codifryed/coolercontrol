// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The config backups: listed, taken on request, and restored at the next start.

use axum::extract::State;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::{AppState, CCError, Json};
use crate::backup::{BackupInfo, Reason, StageRestoreError};

#[derive(Debug, Serialize, JsonSchema)]
pub struct BackupsDto {
    /// Where the backups are kept.
    pub directory: String,
    /// Manual and automatic backups, newest first.
    pub backups: Vec<BackupDto>,
    /// A backup is restored when the daemon next starts.
    pub restore_pending: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RestoreBackupRequest {
    /// The backup's `name`, as listed.
    pub name: String,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct BackupDto {
    /// The backup's path under the backups directory: the time it was taken, under
    /// `auto/` for an automatic backup.
    pub name: String,
    /// The full path, as `coolercontrold restore <path>` takes it.
    pub path: String,
    /// Taken by the daemon on its own: at startup, before a change, or before a
    /// restore.
    pub automatic: bool,
    /// Null when the backup's manifest is unreadable, as are `created` and
    /// `daemon_version`.
    pub reason: Option<Reason>,
    /// When it was taken, in RFC 3339.
    pub created: Option<String>,
    /// The version of the daemon that took it.
    pub daemon_version: Option<String>,
    /// The config files it holds.
    pub files: Vec<String>,
    /// Whether it holds the password and access token files.
    pub includes_secrets: bool,
    pub size_bytes: u64,
}

impl From<BackupInfo> for BackupDto {
    fn from(backup: BackupInfo) -> Self {
        let path = backup.path.to_string_lossy().into_owned();
        match backup.manifest {
            Some(manifest) => Self {
                name: backup.name,
                path,
                automatic: backup.automatic,
                reason: Some(manifest.reason),
                created: Some(manifest.created),
                daemon_version: Some(manifest.daemon_version),
                files: manifest.files,
                includes_secrets: manifest.includes_secrets,
                size_bytes: backup.size_bytes,
            },
            None => Self {
                name: backup.name,
                path,
                automatic: backup.automatic,
                reason: None,
                created: None,
                daemon_version: None,
                files: Vec::new(),
                includes_secrets: false,
                size_bytes: backup.size_bytes,
            },
        }
    }
}

/// GET /backups
pub async fn list(
    State(AppState { backup_handle, .. }): State<AppState>,
) -> Result<Json<BackupsDto>, CCError> {
    let list = backup_handle
        .list()
        .await
        .map_err(|err| CCError::InternalError {
            msg: format!("Could not list the backups: {err}"),
        })?;
    Ok(Json(BackupsDto {
        directory: list.directory.to_string_lossy().into_owned(),
        backups: list.backups.into_iter().map(BackupDto::from).collect(),
        restore_pending: list.restore_pending,
    }))
}

/// POST /backups
pub async fn create(
    State(AppState { backup_handle, .. }): State<AppState>,
) -> Result<Json<BackupDto>, CCError> {
    let backup = backup_handle
        .create()
        .await
        .map_err(|err| CCError::InternalError {
            msg: format!("Could not back up the configuration: {err:#}"),
        })?;
    Ok(Json(BackupDto::from(backup)))
}

/// POST /backups/restore
pub async fn restore(
    State(AppState { backup_handle, .. }): State<AppState>,
    Json(request): Json<RestoreBackupRequest>,
) -> Result<(), CCError> {
    backup_handle
        .stage_restore(request.name)
        .await
        .map_err(|err| match err {
            StageRestoreError::NotFound(_) => CCError::NotFound {
                msg: err.to_string(),
            },
            StageRestoreError::Invalid(msg) => CCError::UserError { msg },
            StageRestoreError::Failed(err) => CCError::InternalError {
                msg: format!("Could not prepare the restore: {err:#}"),
            },
        })
}

/// DELETE /backups/restore
pub async fn cancel_restore(
    State(AppState { backup_handle, .. }): State<AppState>,
) -> Result<(), CCError> {
    backup_handle
        .cancel_restore()
        .await
        .map(|_| ())
        .map_err(|err| CCError::InternalError {
            msg: format!("Could not cancel the restore: {err:#}"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::actor::BackupHandle;
    use anyhow::Result;
    use std::ops::Not;
    use std::path::PathBuf;
    use tokio_util::sync::CancellationToken;

    /// Goal: "back up now" takes a manual backup of the config files and no
    /// credentials, and the list then shows it as its manifest says. Method: drive
    /// the handle over a temp config dir, as the handlers do.
    #[test]
    fn back_up_now_is_listed_as_a_manual_backup() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(config.join("config.toml"), "x = 1\n").unwrap();
            std::fs::write(config.join(".passwd"), "hash").unwrap();
            let backups = config.join("backups");
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let handle = BackupHandle::new(
                    config.clone(),
                    backups.clone(),
                    cancel_token.clone(),
                    main_scope,
                );
                let before = handle.list().await.unwrap();
                assert_eq!(before.directory, backups);
                assert!(before.backups.is_empty());
                let created = BackupDto::from(handle.create().await.unwrap());
                let listed = handle.list().await.unwrap().backups;
                // Stops the actor so the scope can finish.
                cancel_token.cancel();

                assert_eq!(created.reason, Some(Reason::Manual));
                assert!(created.automatic.not());
                assert_eq!(created.files, ["config.toml"]);
                assert!(created.includes_secrets.not());
                assert_eq!(created.daemon_version.as_deref(), Some(crate::VERSION));
                assert!(created.path.starts_with(backups.to_str().unwrap()));
                assert_eq!(listed.len(), 1);
                assert_eq!(BackupDto::from(listed[0].clone()).path, created.path);
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Goal: a listed backup can be staged for the next start, the list says one
    /// waits, and a cancel drops it. An unlisted name is not found. Method: drive
    /// the handle over a temp config dir, as the handlers do.
    #[test]
    fn a_restore_waits_for_the_next_start_until_cancelled() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = tmp.path().join("config");
            std::fs::create_dir_all(&config).unwrap();
            std::fs::write(config.join("alerts.json"), "{\"alerts\":[]}").unwrap();
            let backups = config.join("backups");
            let cancel_token = CancellationToken::new();
            moro_local::async_scope!(|main_scope| -> Result<()> {
                let handle = BackupHandle::new(
                    config.clone(),
                    backups.clone(),
                    cancel_token.clone(),
                    main_scope,
                );
                let name = handle.create().await.unwrap().name;
                let missing = handle.stage_restore("nope".to_string()).await;
                let idle = handle.list().await.unwrap().restore_pending;
                handle.stage_restore(name).await.unwrap();
                let staged = handle.list().await.unwrap().restore_pending;
                let cancelled = handle.cancel_restore().await.unwrap();
                let after = handle.list().await.unwrap().restore_pending;
                // Stops the actor so the scope can finish.
                cancel_token.cancel();

                assert!(matches!(missing, Err(StageRestoreError::NotFound(_))));
                assert!(idle.not());
                assert!(staged);
                assert!(cancelled);
                assert!(after.not());
                Ok(())
            })
            .await
            .unwrap();
        });
    }

    /// Goal: a backup whose manifest is unreadable is still listed, with nothing
    /// claimed about it. Method: map one without a manifest.
    #[test]
    fn an_unreadable_manifest_lists_as_unknown() {
        let backup = BackupDto::from(BackupInfo {
            name: "auto/2026-07-12T10-00-00".to_string(),
            path: PathBuf::from("/etc/coolercontrol/backups/auto/2026-07-12T10-00-00"),
            automatic: true,
            manifest: None,
            size_bytes: 12,
        });
        assert!(backup.automatic);
        assert_eq!(backup.reason, None);
        assert_eq!(backup.created, None);
        assert_eq!(backup.daemon_version, None);
        assert!(backup.files.is_empty());
        assert_eq!(backup.size_bytes, 12);
    }
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Runs the config backup work the API asks for on the main runtime: the backup code
//! goes through `cc_fs`, whose futures are not `Send`.

use std::path::PathBuf;

use anyhow::Result;
use log::info;
use moro_local::Scope;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::api::actor::{run_api_actor, ApiActor};
use crate::backup::{self, BackupInfo, StageRestoreError};

struct BackupActor {
    receiver: mpsc::Receiver<BackupMessage>,
    config_dir: PathBuf,
    backups_dir: PathBuf,
}

enum BackupMessage {
    List {
        respond_to: oneshot::Sender<BackupList>,
    },
    Create {
        respond_to: oneshot::Sender<Result<BackupInfo>>,
    },
    StageRestore {
        name: String,
        respond_to: oneshot::Sender<Result<(), StageRestoreError>>,
    },
    CancelRestore {
        respond_to: oneshot::Sender<Result<bool>>,
    },
}

/// The backups and where they are kept.
pub struct BackupList {
    pub directory: PathBuf,
    /// Manual and automatic, newest first.
    pub backups: Vec<BackupInfo>,
    /// A backup is restored at the next start.
    pub restore_pending: bool,
}

impl ApiActor<BackupMessage> for BackupActor {
    fn name(&self) -> &'static str {
        "BackupActor"
    }

    fn receiver(&mut self) -> &mut mpsc::Receiver<BackupMessage> {
        &mut self.receiver
    }

    async fn handle_message(&mut self, msg: BackupMessage) {
        match msg {
            BackupMessage::List { respond_to } => {
                let _ = respond_to.send(BackupList {
                    directory: self.backups_dir.clone(),
                    backups: backup::list_backups(&self.backups_dir).await,
                    restore_pending: backup::is_restore_pending(&self.config_dir),
                });
            }
            BackupMessage::Create { respond_to } => {
                let created = match backup::back_up_now(&self.config_dir, &self.backups_dir).await {
                    Ok(dir) => Ok(backup::describe_backup(&self.backups_dir, dir).await),
                    Err(err) => Err(err),
                };
                let _ = respond_to.send(created);
            }
            BackupMessage::StageRestore { name, respond_to } => {
                let staged =
                    backup::stage_restore(&self.config_dir, &self.backups_dir, &name).await;
                let _ = respond_to.send(staged);
            }
            BackupMessage::CancelRestore { respond_to } => {
                let cancelled = backup::discard_pending_restore(&self.config_dir).await;
                if let Ok(true) = cancelled {
                    // The staging said it would restore; say that it no longer will.
                    info!("The restore chosen in the UI was cancelled");
                }
                let _ = respond_to.send(cancelled);
            }
        }
    }
}

/// Cloneable handle for listing and taking config backups. Only a sender, since
/// `AppState` is cloned for every request.
///
/// Capacity 1: backups are taken by hand, so a burst of requests queues on the
/// send rather than piling up work.
#[derive(Clone)]
pub struct BackupHandle {
    sender: mpsc::Sender<BackupMessage>,
}

impl BackupHandle {
    pub fn new<'s>(
        config_dir: PathBuf,
        backups_dir: PathBuf,
        cancel_token: CancellationToken,
        main_scope: &'s Scope<'s, 's, Result<()>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(1);
        let actor = BackupActor {
            receiver,
            config_dir,
            backups_dir,
        };
        main_scope.spawn(run_api_actor(actor, cancel_token));
        Self { sender }
    }

    pub async fn list(&self) -> Result<BackupList> {
        let (tx, rx) = oneshot::channel();
        let _ = self
            .sender
            .send(BackupMessage::List { respond_to: tx })
            .await;
        Ok(rx.await?)
    }

    /// Takes a manual backup now.
    pub async fn create(&self) -> Result<BackupInfo> {
        let (tx, rx) = oneshot::channel();
        let _ = self
            .sender
            .send(BackupMessage::Create { respond_to: tx })
            .await;
        rx.await?
    }

    /// Stages the backup `name` to be restored at the next start.
    pub async fn stage_restore(&self, name: String) -> Result<(), StageRestoreError> {
        let (tx, rx) = oneshot::channel();
        let _ = self
            .sender
            .send(BackupMessage::StageRestore {
                name,
                respond_to: tx,
            })
            .await;
        rx.await
            .map_err(|err| StageRestoreError::Failed(err.into()))?
    }

    /// Drops a staged restore. Returns whether one was waiting.
    pub async fn cancel_restore(&self) -> Result<bool> {
        let (tx, rx) = oneshot::channel();
        let _ = self
            .sender
            .send(BackupMessage::CancelRestore { respond_to: tx })
            .await;
        rx.await?
    }
}

#[cfg(test)]
impl BackupHandle {
    /// A handle whose actor is gone, so every request fails as if the actor had stopped.
    /// For router tests whose requests never reach a handler.
    pub fn detached() -> Self {
        let (sender, _) = mpsc::channel(1);
        Self { sender }
    }
}

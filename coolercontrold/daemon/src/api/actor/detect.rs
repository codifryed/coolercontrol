// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;

use anyhow::Result;
use moro_local::Scope;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::api::actor::{run_api_actor, ApiActor};

struct DetectActor {
    receiver: mpsc::Receiver<DetectMessage>,
    /// Override path is held here so handlers carry no CoolerControl-specific paths.
    override_path: PathBuf,
}

enum DetectMessage {
    Run {
        load_modules: bool,
        respond_to: oneshot::Sender<Result<cc_detect::DetectionResults>>,
    },
}

impl DetectActor {
    pub fn new(receiver: mpsc::Receiver<DetectMessage>, override_path: PathBuf) -> Self {
        Self {
            receiver,
            override_path,
        }
    }
}

impl ApiActor<DetectMessage> for DetectActor {
    fn name(&self) -> &'static str {
        "DetectActor"
    }

    fn receiver(&mut self) -> &mut mpsc::Receiver<DetectMessage> {
        &mut self.receiver
    }

    async fn handle_message(&mut self, msg: DetectMessage) {
        match msg {
            DetectMessage::Run {
                load_modules,
                respond_to,
            } => {
                // Probes I/O ports and may call modprobe, both blocking.
                let override_path = self.override_path.clone();
                let result = crate::rt::spawn_blocking(move || {
                    cc_detect::run_detection(load_modules, Some(&override_path))
                })
                .await
                .map_err(anyhow::Error::from);
                let _ = respond_to.send(result);
            }
        }
    }
}

/// One detection at a time: concurrent I/O port probing of a Super-I/O chip
/// would interleave config-mode entry/exit sequences and could corrupt chip
/// state. Capacity 1 lets one request queue; further requests await the send.
#[derive(Clone)]
pub struct DetectHandle {
    sender: mpsc::Sender<DetectMessage>,
}

impl DetectHandle {
    pub fn new<'s>(
        override_path: PathBuf,
        cancel_token: CancellationToken,
        main_scope: &'s Scope<'s, 's, Result<()>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(1);
        let actor = DetectActor::new(receiver, override_path);
        main_scope.spawn(run_api_actor(actor, cancel_token));
        Self { sender }
    }

    pub async fn run(&self, load_modules: bool) -> Result<cc_detect::DetectionResults> {
        let (tx, rx) = oneshot::channel();
        let msg = DetectMessage::Run {
            load_modules,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }
}

#[cfg(test)]
impl DetectHandle {
    /// A handle whose actor is gone, so every request fails as if the actor had stopped.
    /// For router tests whose requests never reach a handler.
    pub fn detached() -> Self {
        let (sender, _) = mpsc::channel(1);
        Self { sender }
    }
}

// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::actor::{run_api_actor, ApiActor};
use crate::api::base::{HealthCheck, HealthDetails, SystemDetails};
use crate::config_health::{ConfigHealth, FileProblem};
use crate::device::DeviceType;
use crate::logger::LogLevelInfo;
use crate::{Repos, VERSION};
use anyhow::Result;
use chrono::Local;
use moro_local::Scope;
use std::collections::HashMap;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

struct HealthActor {
    receiver: mpsc::Receiver<HealthMessage>,
    repos: Repos,
    safe_mode: bool,
    config_problems: Vec<FileProblem>,
}

enum HealthMessage {
    Check {
        warnings: usize,
        errors: usize,
        level_info: LogLevelInfo,
        respond_to: oneshot::Sender<Result<HealthCheck>>,
    },
}

impl HealthActor {
    pub fn new(
        receiver: mpsc::Receiver<HealthMessage>,
        repos: Repos,
        config_health: &ConfigHealth,
    ) -> Self {
        Self {
            receiver,
            repos,
            safe_mode: config_health.safe_mode(),
            config_problems: config_health.problems().to_vec(),
        }
    }
}

impl ApiActor<HealthMessage> for HealthActor {
    fn name(&self) -> &'static str {
        "HealthActor"
    }

    fn receiver(&mut self) -> &mut mpsc::Receiver<HealthMessage> {
        &mut self.receiver
    }

    #[allow(clippy::cast_precision_loss)]
    async fn handle_message(&mut self, msg: HealthMessage) {
        match msg {
            HealthMessage::Check {
                warnings,
                errors,
                level_info,
                respond_to,
            } => {
                let response = async {
                    let own = own_process(sysinfo::ProcessRefreshKind::nothing().with_memory());
                    // A System that cannot be built reads as a missing process: the defaults.
                    let daemon_process = own
                        .as_ref()
                        .ok()
                        .and_then(|(pid, sys_info)| sys_info.process(*pid));
                    let status =
                        daemon_process.map_or_else(|| "UP".to_string(), |p| p.status().to_string());
                    let uptime = daemon_process.map_or_else(
                        || "00:00:00".to_string(),
                        |p| {
                            let total_seconds = p.run_time();
                            let hours = total_seconds / 3600;
                            let minutes = (total_seconds % 3600) / 60;
                            let seconds = total_seconds % 60;
                            format!("{hours:02}:{minutes:02}:{seconds:02}")
                        },
                    );
                    let memory_mb = daemon_process.map_or(0., |p| {
                        // bytes to MB rounded to double precision.
                        ((p.memory() as f64 / 1024. / 1024.) * 100.).round() / 100.
                    });
                    let version = VERSION.to_string();
                    let liquidctl_connected =
                        self.repos.get_by_type(DeviceType::Liquidctl).is_some();
                    let system_name = sysinfo::System::host_name().unwrap_or_default();
                    HealthCheck {
                        status,
                        description: "Health check for CoolerControl Daemon".to_string(),
                        current_timestamp: Local::now(),
                        details: HealthDetails {
                            uptime,
                            version,
                            pid: std::process::id(),
                            memory_mb,
                            warnings,
                            errors,
                            liquidctl_connected,
                            log_level: level_info.level.to_string(),
                            log_level_source: level_info.source,
                            log_to_journal: level_info.journal,
                            safe_mode: self.safe_mode,
                            config_problems: self.config_problems.clone(),
                        },
                        system: SystemDetails { name: system_name },
                        links: HashMap::from([
                            (
                                "repository".to_string(),
                                "https://gitlab.com/coolercontrol/coolercontrol".to_string(),
                            ),
                            (
                                "docs".to_string(),
                                "https://docs.coolercontrol.org".to_string(),
                            ),
                        ]),
                    }
                }
                .await;
                let _ = respond_to.send(Ok(response));
            }
        }
    }
}

#[derive(Clone)]
pub struct HealthHandle {
    sender: mpsc::Sender<HealthMessage>,
    safe_mode: bool,
}

impl HealthHandle {
    pub fn new<'s>(
        repos: Repos,
        config_health: &ConfigHealth,
        cancel_token: CancellationToken,
        main_scope: &'s Scope<'s, 's, Result<()>>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel(10);
        let actor = HealthActor::new(receiver, repos, config_health);
        main_scope.spawn(run_api_actor(actor, cancel_token));
        Self {
            sender,
            safe_mode: config_health.safe_mode(),
        }
    }

    /// Fixed at startup, so the handshake answers without a round trip to the actor.
    pub fn safe_mode(&self) -> bool {
        self.safe_mode
    }

    pub async fn check(
        &self,
        warnings: usize,
        errors: usize,
        level_info: LogLevelInfo,
    ) -> Result<HealthCheck> {
        let (tx, rx) = oneshot::channel();
        let msg = HealthMessage::Check {
            warnings,
            errors,
            level_info,
            respond_to: tx,
        };
        let _ = self.sender.send(msg).await;
        rx.await?
    }
}

/// Refreshes only the daemon's own process. A `System` built with a process refresh reads
/// every process and thread on the host instead.
pub fn own_process(
    refresh_kind: sysinfo::ProcessRefreshKind,
) -> Result<(sysinfo::Pid, sysinfo::System), sysinfo::Error> {
    let pid = sysinfo::Pid::from_u32(std::process::id());
    let mut system = sysinfo::System::new()?;
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[pid]),
        false,
        refresh_kind.without_tasks(),
    );
    Ok((pid, system))
}

#[cfg(all(test, feature = "gated-tests"))]
mod tests {
    use super::*;

    /// Goal: a health check reads one process, not the whole host, and it is the PID the check
    /// reports. Method: the refreshed process table holds only the daemon, with its memory
    /// filled in.
    #[test]
    fn own_process_refreshes_only_this_process() {
        let (pid, system) =
            own_process(sysinfo::ProcessRefreshKind::nothing().with_memory()).unwrap();
        assert_eq!(pid.as_u32(), std::process::id());
        assert_eq!(system.processes().len(), 1);
        let process = system.process(pid).expect("own process refreshed");
        assert!(process.memory() > 0);
    }
}

#[cfg(test)]
impl HealthHandle {
    /// A handle whose actor is gone, so every request fails as if the actor had stopped.
    /// For router tests whose requests never reach a handler.
    pub fn detached() -> Self {
        let (sender, _) = mpsc::channel(1);
        Self {
            sender,
            safe_mode: false,
        }
    }
}

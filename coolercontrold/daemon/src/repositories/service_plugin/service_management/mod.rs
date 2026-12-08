// SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::repositories::utils::DirectCommand;
use anyhow::Result;
use log::{info, warn};
use std::env;
use std::ops::Not;
use std::path::PathBuf;
use std::time::Duration;

pub mod manager;
mod openrc;
pub mod systemd;

pub type ServiceId = String;

pub trait ServiceIdExt {
    fn to_service_name(&self) -> String;
    fn to_description(&self) -> String;
}

impl ServiceIdExt for ServiceId {
    fn to_service_name(&self) -> String {
        format!("cc-plugin-{self}")
    }

    fn to_description(&self) -> String {
        format!("CoolerControl Plugin {self}")
    }
}

const USER_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Checks whether the given system user already exists via the `id` command.
pub async fn plugin_user_exists(username: &str) -> bool {
    DirectCommand::new("id", USER_CMD_TIMEOUT)
        .arg(username)
        .run_with_code()
        .await
        .is_ok_and(|(code, _, _)| code == 0)
}

/// Creates the plugin user if it does not already exist. Logs a warning on failure.
pub async fn ensure_plugin_user(username: &str) {
    if plugin_user_exists(username).await {
        info!("Plugin user '{username}' already exists");
        return;
    }
    info!("Creating plugin user '{username}'");
    if let Err(err) = create_plugin_user(username).await {
        warn!("Failed to create plugin user '{username}': {err}");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UserAddTool {
    /// shadow: systemd distros, Gentoo, Artix, Void.
    UserAdd,
    /// Alpine Linux without the `shadow` package.
    BusyBoxAddUser,
}

impl UserAddTool {
    fn program(self) -> &'static str {
        match self {
            Self::UserAdd => "useradd",
            Self::BusyBoxAddUser => "adduser",
        }
    }

    fn command(self, username: &str) -> DirectCommand {
        let command = DirectCommand::new(self.program(), USER_CMD_TIMEOUT);
        match self {
            Self::UserAdd => command
                .arg("--system")
                .arg("--comment")
                .arg("CoolerControl unprivileged plugin user")
                .arg("--shell")
                .arg("/usr/sbin/nologin")
                .arg(username),
            Self::BusyBoxAddUser => command
                .arg("-S") // system user
                .arg("-D") // no password
                .arg("-H") // no home directory
                .arg("-h")
                .arg("/dev/null")
                .arg("-s")
                .arg("/sbin/nologin")
                .arg(username),
        }
    }
}

/// The tools to try, in order. `adduser` stays the fallback after a failed `useradd`.
fn user_add_tools(useradd_on_path: bool) -> &'static [UserAddTool] {
    if useradd_on_path {
        &[UserAddTool::UserAdd, UserAddTool::BusyBoxAddUser]
    } else {
        &[UserAddTool::BusyBoxAddUser]
    }
}

async fn create_plugin_user(username: &str) -> Result<()> {
    let useradd_on_path = find_on_path(UserAddTool::UserAdd.program()).is_some();
    let tools = user_add_tools(useradd_on_path);
    debug_assert!(tools.is_empty().not());
    let mut failures = Vec::with_capacity(tools.len());
    for tool in tools {
        let program = tool.program();
        let failure = match tool.command(username).run_with_code().await {
            Ok((0, _, _)) => return Ok(()),
            Ok((code, _, stderr)) => anyhow::anyhow!("{program} exited with {code}: {stderr}"),
            Err(err) => err.context(format!("{program} failed")),
        };
        failures.push(failure);
    }
    assert_eq!(failures.len(), tools.len());
    Err(user_add_error(&failures))
}

/// Every tool's failure: a fallback's usage error must not mask the real one before it.
fn user_add_error(failures: &[anyhow::Error]) -> anyhow::Error {
    assert!(failures.is_empty().not());
    let messages: Vec<String> = failures.iter().map(|err| format!("{err:#}")).collect();
    anyhow::anyhow!(messages.join("; "))
}

/// Deletes the plugin user if it exists.
/// Tries `userdel` first (systemd distros, Gentoo, Artix, Void), then falls back
/// to `deluser` for Alpine Linux (`BusyBox`).
pub async fn delete_plugin_user(username: &str) -> Result<()> {
    let userdel_ok = DirectCommand::new("userdel", USER_CMD_TIMEOUT)
        .arg(username)
        .run_with_code()
        .await
        .is_ok_and(|(code, _, _)| code == 0);
    if userdel_ok {
        return Ok(());
    }
    // Fall back to `deluser` for Alpine Linux (BusyBox).
    let (code, _, stderr) = DirectCommand::new("deluser", USER_CMD_TIMEOUT)
        .arg(username)
        .run_with_code()
        .await?;
    if code != 0 {
        anyhow::bail!("Failed to delete user {username}: {stderr}");
    }
    Ok(())
}

fn find_on_path(executable: &str) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|paths| {
        env::split_paths(&paths).find_map(|dir| {
            let full_path = dir.join(executable);
            if full_path.is_file() {
                Some(full_path)
            } else {
                None
            }
        })
    })
}

#[cfg(all(test, feature = "gated-tests"))]
mod tests {
    use super::*;

    fn is_root() -> bool {
        nix::unistd::geteuid().is_root()
    }

    #[tokio::test]
    async fn test_plugin_user_exists_returns_true_for_root() {
        // root always exists on Linux
        crate::sidecar::ensure_test_handle();
        assert!(plugin_user_exists("root").await);
    }

    #[tokio::test]
    async fn test_plugin_user_exists_returns_false_for_nonexistent() {
        crate::sidecar::ensure_test_handle();
        assert!(!plugin_user_exists("nonexistent_user_xyz_12345").await);
    }

    #[tokio::test]
    async fn test_ensure_plugin_user_does_not_panic_for_nonexistent() {
        // Should not panic; will log a warning when user creation fails
        // (expected in test environment without root privileges).
        crate::sidecar::ensure_test_handle();
        if is_root() {
            // Skip: as root `useradd` would succeed and leave a real account behind on the
            // build host, and the second run would no longer exercise the failure path at all.
            return;
        }
        ensure_plugin_user("cc-plugin-test-nonexistent").await;
    }
}

#[cfg(test)]
mod user_add_tool_tests {
    use super::*;

    #[test]
    fn busybox_adduser_is_tried_when_useradd_is_missing() {
        // Goal: Alpine without `shadow` still creates the plugin user. Method: the tool choice
        // with and without `useradd` on PATH; spawning them is a manual check on Alpine.
        assert_eq!(user_add_tools(false), [UserAddTool::BusyBoxAddUser]);
        assert_eq!(
            user_add_tools(true),
            [UserAddTool::UserAdd, UserAddTool::BusyBoxAddUser]
        );
    }

    #[test]
    fn user_add_error_reports_every_tool() {
        let failures = [
            anyhow::anyhow!("useradd exited with 9: user exists"),
            anyhow::anyhow!("unknown option -S").context("adduser failed"),
        ];

        let message = user_add_error(&failures).to_string();

        assert!(message.contains("useradd exited with 9: user exists"));
        assert!(message.contains("adduser failed: unknown option -S"));
    }
}

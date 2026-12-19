// SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::ENV_CC_LOG;
use anyhow::{anyhow, Result};
use log::{debug, info, log, warn};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use std::collections::HashMap;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdout, Command};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_stream::adapters::Merge;
use tokio_stream::wrappers::LinesStream;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;

const MAX_RETRIES: u32 = 3;
const SHUTDOWN_TIMEOUT_SECS: u64 = 10;
const RESTART_PAUSE: Duration = Duration::from_secs(2);
/// A service that ran this long before exiting gets its restart budget back, so only one that keeps
/// failing soon after it starts, such as one with a broken Python setup, is given up on. Crashes and
/// hang kills days apart must not add up to a liqctld that stays down.
const HEALTHY_RUN: Duration = Duration::from_secs(60);

/// 0 when no child is running. Recorded so shutdown and the sidecar force-exit backstop can SIGKILL
/// the process group: `std::process::exit` runs no destructors, so the child's `kill_on_drop` would
/// leak it and leave systemd to reap (and SIGABRT) an orphan.
static LIQCTLD_PID: AtomicI32 = AtomicI32::new(0);

/// The stored PID is swapped out so repeated calls (the bounded shutdown fallback, then the sidecar
/// backstop) send at most one signal, and a recycled PID is never signalled after the child was
/// reaped. The child has its own process group (`process_group(0)`), so its PGID equals its PID and
/// signalling `-pid` reaches the whole group.
pub fn force_kill_liqctld() {
    let pid = LIQCTLD_PID.swap(0, Ordering::AcqRel);
    if pid > 0 {
        let _ = kill_process_group(pid);
    }
}

#[must_use]
pub fn liqctld_pid() -> Option<i32> {
    let pid = LIQCTLD_PID.load(Ordering::Acquire);
    (pid > 0).then_some(pid)
}

/// Kills liqctld only while `pid` is still the running child, so a caller that read it before a
/// slow check never kills the replacement the supervisor started meanwhile. Returns whether the
/// signal was sent. The supervisor sees the child exit as a crash and restarts it.
pub fn kill_liqctld_if_current(pid: i32) -> bool {
    debug_assert!(pid > 0);
    if LIQCTLD_PID
        .compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    kill_process_group(pid)
}

fn kill_process_group(pid: i32) -> bool {
    debug_assert!(pid > 0);
    kill(Pid::from_raw(-pid), Signal::SIGKILL).is_ok()
}

const PY_VERIFY: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/resources/liqctld/verify.py"
));
const PY_SERVICE: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/resources/liqctld/main.py"
));

pub async fn verify_env() -> Result<()> {
    debug!("Verifying Python environment...");
    run_python(PY_VERIFY, CancellationToken::new()).await
}

/// `run_token` signals that the daemon is shutting down, `stop_token` that only the service should
/// stop.
pub async fn run(
    run_token: CancellationToken,
    stop_token: CancellationToken,
    restarts: Arc<AtomicU32>,
) -> Result<()> {
    debug!("Starting...");
    let start = || run_python(PY_SERVICE, run_token.clone());
    supervise(
        start,
        RESTART_PAUSE,
        HEALTHY_RUN,
        &run_token,
        &stop_token,
        &restarts,
    )
    .await
}

/// Each restart is counted before the new service starts. A fresh service has lost what the
/// repository applied to its devices at discovery, and the count is how the repository learns that.
async fn supervise<F, Fut>(
    mut start: F,
    pause: Duration,
    healthy_run: Duration,
    run_token: &CancellationToken,
    stop_token: &CancellationToken,
    restarts: &AtomicU32,
) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let mut tries = 0;
    loop {
        let started = Instant::now();
        let result = start().await;
        if started.elapsed() >= healthy_run {
            tries = 0;
        }
        if run_token.is_cancelled() {
            return result;
        }
        if stop_token.is_cancelled() {
            return result;
        }
        if tries >= MAX_RETRIES {
            debug_assert!(tries <= MAX_RETRIES);
            return result;
        }
        warn!("liqctld exited prematurely! Restarting...");
        debug!("liqctld run result: {result:?}");
        sleep(pause).await;
        restarts.fetch_add(1, Ordering::AcqRel);
        tries += 1;
    }
}

#[allow(unused_assignments)]
async fn run_python(script: &[u8], run_token: CancellationToken) -> Result<()> {
    let (cmd, arg) = create_command();
    let mut child = Command::new(cmd)
        .arg(arg)
        .envs(child_envs())
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0)
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;

    child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("Child process stdin has not been captured!"))?
        .write_all(script)
        .await?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("Child process stdout could not be captured!"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("Child process stderr could not be captured!"))?;

    let stdout_lines = LinesStream::new(BufReader::new(stdout).lines());
    let stderr_lines = LinesStream::new(BufReader::new(stderr).lines());
    let merged_lines = StreamExt::merge(stdout_lines, stderr_lines);

    let child_handle = watch_child(child, run_token);
    process_log_output(merged_lines).await;
    match child_handle.await? {
        Ok(status) => match status.code() {
            Some(0) => Ok(()),
            Some(code) => Err(anyhow!("liqctld exited with a non-zero exit code: {code}")),
            _ => Err(anyhow!("liqctld exited with an unknown exit code")),
        },
        Err(err) => Err(anyhow!("liqctld exited with an error: {err}")),
    }
}

/// Inside an `AppImage` the bundled isolated Python environment is used.
fn create_command() -> (String, &'static str) {
    if let Ok(appdir) = std::env::var("APPDIR") {
        info!("Running liqctld inside an AppImage");
        (format!("{appdir}/usr/bin/python3"), "-I")
    } else {
        ("python3".to_string(), "-q")
    }
}

/// The log level can be set several ways, so the child is given the parent's effective level.
fn child_envs() -> HashMap<String, String> {
    let mut envs = HashMap::new();
    envs.insert("LC_ALL".to_string(), "C".to_string());
    envs.insert("PYTHONUNBUFFERED".to_string(), "1".to_string());
    if log::log_enabled!(log::Level::Trace) {
        envs.insert(ENV_CC_LOG.to_string(), log::Level::Trace.to_string());
    } else if log::log_enabled!(log::Level::Debug) {
        envs.insert(ENV_CC_LOG.to_string(), log::Level::Debug.to_string());
    } else if log::log_enabled!(log::Level::Info) {
        envs.insert(ENV_CC_LOG.to_string(), log::Level::Info.to_string());
    } else if log::log_enabled!(log::Level::Warn) {
        envs.insert(ENV_CC_LOG.to_string(), log::Level::Warn.to_string());
    } else if log::log_enabled!(log::Level::Error) {
        envs.insert(ENV_CC_LOG.to_string(), log::Level::Error.to_string());
    }
    envs
}

fn watch_child(mut child: Child, run_token: CancellationToken) -> JoinHandle<Result<ExitStatus>> {
    tokio::task::spawn_local(async move {
        // Cleared on any exit so a recycled PID is never signalled. A PID always fits in an i32 on
        // Linux, so a failed conversion just skips recording.
        if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
            LIQCTLD_PID.store(pid, Ordering::Release);
        }
        let result = tokio::select! {
            () = delayed_cancelled(run_token) => {
                if let Ok(Some(status)) = child.try_wait() {
                    Ok(status)
                } else {
                    let _ = child.kill().await;
                    Err(anyhow!("Forced to kill liqctld child process"))
                }
            }
            Ok(status) = child.wait() => Ok(status),
            else => {Err(anyhow!("liqctld Child process exited unexpectedly!"))}
        };
        LIQCTLD_PID.store(0, Ordering::Release);
        result
    })
}

async fn delayed_cancelled(run_token: CancellationToken) {
    run_token.cancelled().await;
    sleep(Duration::from_secs(SHUTDOWN_TIMEOUT_SECS)).await;
}

async fn process_log_output(
    mut merged_lines: Merge<
        LinesStream<BufReader<ChildStdout>>,
        LinesStream<BufReader<ChildStderr>>,
    >,
) {
    let mut lvl = log::Level::Info;
    let mut kraken_bucket_error_logged = false;
    let mut aquacomputer_pwm_logged = false;
    while let Some(unread_line) = merged_lines.next().await {
        let Ok(line) = unread_line else {
            warn!("Failed to read log line from liqctld: {unread_line:?}");
            continue;
        };
        let log_line = if let Some(stripped) = line.strip_prefix("INFO") {
            lvl = log::Level::Info;
            stripped
        } else if let Some(mut stripped) = line.strip_prefix("WARNING") {
            lvl = log::Level::Warn;
            if stripped.starts_with("some attributes cannot be read") {
                continue; // drop this repeating log
            } else if stripped.starts_with("bound to corsair-psu kernel driver") {
                stripped = "Corsair PSU kernel driver conflict detected. \
                Solution: Use the HWMon kernel driver (no fan control) \
                OR enable liquidctl 'Direct Access' in advanced device settings.";
            } else if stripped
                .starts_with("required PWM functionality is not available in aquacomputer_d5next")
            {
                // The device keeps working, but liquidctl repeats this warning every write.
                if aquacomputer_pwm_logged {
                    continue;
                }
                lvl = log::Level::Info;
                aquacomputer_pwm_logged = true;
            }
            stripped
        } else if let Some(mut stripped) = line.strip_prefix("ERROR") {
            lvl = log::Level::Error;
            if stripped.starts_with("Failed to setup bucket")
                || stripped.starts_with("Failed to switch active bucket")
            {
                if kraken_bucket_error_logged {
                    continue;
                }
                lvl = log::Level::Warn;
                stripped = "The liquidctl KrakenZ3 driver has reported an image bucket error. Warning: The LCD display may flicker or be unstable.";
                kraken_bucket_error_logged = true;
            }
            stripped
        } else if let Some(stripped) = line.strip_prefix("DEBUG") {
            lvl = log::Level::Debug;
            stripped
        } else {
            // allows multi-line log messages to be logged with the same level
            line.as_str()
        };
        log!(target: "coolercontrold::liqctld", lvl, "{log_line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cc_fs::sidecar_fs;
    use serial_test::serial;
    use std::cell::RefCell;
    use std::ops::Not;
    #[cfg(feature = "gated-tests")]
    use std::os::unix::process::CommandExt;
    #[cfg(feature = "gated-tests")]
    use std::process::Command as StdCommand;

    const NEVER_HEALTHY: Duration = Duration::MAX;

    #[test]
    fn each_in_place_restart_is_counted_before_its_start() {
        sidecar_fs::test_runtime(async {
            let restarts = AtomicU32::new(0);
            let counts_at_start = RefCell::new(Vec::new());
            let start = || {
                counts_at_start
                    .borrow_mut()
                    .push(restarts.load(Ordering::Acquire));
                async { anyhow::Ok(()) }
            };
            let (run_token, stop_token) = (CancellationToken::new(), CancellationToken::new());
            supervise(
                start,
                Duration::ZERO,
                NEVER_HEALTHY,
                &run_token,
                &stop_token,
                &restarts,
            )
            .await
            .expect("the last start succeeds");
            assert_eq!(*counts_at_start.borrow(), [0, 1, 2, 3]);
            assert_eq!(restarts.load(Ordering::Acquire), MAX_RETRIES);
        });
    }

    #[cfg(feature = "gated-tests")]
    #[test]
    fn a_service_that_ran_healthy_gets_its_restart_budget_back() {
        const HEALTHY: Duration = Duration::from_millis(20);
        const HEALTHY_RUNS: usize = 5;
        sidecar_fs::test_runtime(async {
            let restarts = AtomicU32::new(0);
            let mut starts = 0;
            let start = || {
                starts += 1;
                let healthy = starts <= HEALTHY_RUNS;
                async move {
                    if healthy {
                        sleep(HEALTHY * 2).await;
                    }
                    Err(anyhow!("exited"))
                }
            };
            let (run_token, stop_token) = (CancellationToken::new(), CancellationToken::new());
            supervise(
                start,
                Duration::ZERO,
                HEALTHY,
                &run_token,
                &stop_token,
                &restarts,
            )
            .await
            .expect_err("the last start fails");
            // The restart after the last healthy run is the first of the crash loop's budget.
            assert_eq!(starts, HEALTHY_RUNS + MAX_RETRIES as usize);
            assert_eq!(restarts.load(Ordering::Acquire) as usize, starts - 1);
        });
    }

    // A counted stop would make the repository re-establish devices for a stop of its own.
    #[test]
    fn a_stopped_service_is_not_restarted_or_counted() {
        sidecar_fs::test_runtime(async {
            let restarts = AtomicU32::new(0);
            let stop_token = CancellationToken::new();
            let mut starts = 0;
            let start = || {
                starts += 1;
                stop_token.cancel();
                async { anyhow::Ok(()) }
            };
            let run_token = CancellationToken::new();
            supervise(
                start,
                Duration::ZERO,
                NEVER_HEALTHY,
                &run_token,
                &stop_token,
                &restarts,
            )
            .await
            .expect("the only start succeeds");
            assert_eq!(starts, 1);
            assert_eq!(restarts.load(Ordering::Acquire), 0);
        });
    }

    #[test]
    #[serial]
    fn force_kill_is_noop_without_a_recorded_child() {
        LIQCTLD_PID.store(0, Ordering::Release);
        force_kill_liqctld();
        assert_eq!(LIQCTLD_PID.load(Ordering::Acquire), 0);
    }

    // The child gets its own process group, as run_python gives liqctld via process_group(0).
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn force_kill_terminates_recorded_process_group_and_clears_pid() {
        let mut child = StdCommand::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .expect("spawn sleep child");
        assert!(child.id() > 0);
        let pid = i32::try_from(child.id()).expect("PID fits in i32");
        LIQCTLD_PID.store(pid, Ordering::Release);

        force_kill_liqctld();
        assert_eq!(
            LIQCTLD_PID.load(Ordering::Acquire),
            0,
            "PID must be cleared after force-kill"
        );

        let status = child.wait().expect("reap the killed child");
        assert!(
            status.success().not(),
            "child must have been killed, not exited cleanly"
        );
        force_kill_liqctld();
    }

    #[test]
    #[serial]
    fn a_kill_for_a_replaced_child_is_not_sent() {
        let (checked_pid, current_pid) = (i32::MAX - 1, i32::MAX);
        LIQCTLD_PID.store(current_pid, Ordering::Release);

        let killed = kill_liqctld_if_current(checked_pid);

        assert!(killed.not());
        assert_eq!(LIQCTLD_PID.load(Ordering::Acquire), current_pid);
        LIQCTLD_PID.store(0, Ordering::Release);
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_kill_for_the_current_child_terminates_it_and_clears_pid() {
        let mut child = StdCommand::new("sleep")
            .arg("60")
            .process_group(0)
            .spawn()
            .expect("spawn sleep child");
        let pid = i32::try_from(child.id()).expect("PID fits in i32");
        LIQCTLD_PID.store(pid, Ordering::Release);

        let killed = kill_liqctld_if_current(pid);

        assert!(killed);
        assert_eq!(liqctld_pid(), None);
        let status = child.wait().expect("reap the killed child");
        assert!(status.success().not());
    }
}

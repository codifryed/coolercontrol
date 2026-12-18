// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A current-thread runtime with a `LocalSet`, so tasks stay on the main thread and need not be
//! `Send`.
use std::future::Future;
use std::ops::Not;
use std::time::{Duration, Instant};

use log::info;
use nix::sys::signal::{sigprocmask, SigSet, SigmaskHow, Signal};
use tokio::runtime::{Builder, Runtime};
use tokio::signal::unix::{signal, SignalKind};
use tokio::task::LocalSet;

use crate::ENV_RUNTIME_DRIVER;

pub use tokio::time::{sleep, timeout};

/// Threads the blocking pool may hold at once. A read that never answers parks its thread for
/// good, so the cap is what bounds a run of stalled one-shot reads, with room left for the rest.
const BLOCKING_THREADS_MAX: usize = 256;

const BLOCKING_THREAD_KEEP_ALIVE: Duration = Duration::from_secs(60);

pub fn runtime<F: Future>(future: F) -> F::Output {
    // Masked before the runtime and the sidecar spawn any threads. See `block_termination_signals`.
    block_termination_signals();
    // A failed build means the OS denied the epoll reactor at startup; the daemon cannot run
    // without it, so failing fast is correct.
    let runtime = build_runtime().expect("tokio runtime builds");
    let output = LocalSet::new().block_on(&runtime, future);
    // A blocking job still running now is a read a timeout already gave up on. Waiting for it
    // could hold the exit forever, so leave it to end with the process.
    runtime.shutdown_background();
    output
}

fn build_runtime() -> std::io::Result<Runtime> {
    Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(BLOCKING_THREADS_MAX)
        .thread_keep_alive(BLOCKING_THREAD_KEEP_ALIVE)
        .thread_name("cc-main-wrk")
        // The pool starts its threads from the pinned main thread.
        .on_thread_start(crate::affinity::release_inherited_pin)
        .build()
}

/// Notes an `ENV_RUNTIME_DRIVER` left over from the compio runtime, which read it. Call after
/// logging is set up.
pub fn log_ignored_driver_override() {
    if std::env::var_os(ENV_RUNTIME_DRIVER).is_some() {
        info!("{ENV_RUNTIME_DRIVER} no longer has an effect: the runtime always uses epoll");
    }
}

/// Each call builds its own runtime, so callers may run in parallel. `#[serial]` only excludes
/// other `#[serial]` tests, never the rest of the suite, so it is not a licence to touch
/// process-global state such as the environment or the current directory.
#[allow(dead_code)]
pub fn test_runtime<F: Future>(future: F) -> F::Output {
    let runtime = build_runtime().expect("tokio test runtime builds");
    let output = LocalSet::new().block_on(&runtime, future);
    // Tests park blocking jobs on purpose (a FIFO nobody writes), which a plain drop would wait
    // on forever.
    runtime.shutdown_background();
    output
}

pub fn spawn<F>(future: F)
where
    F: Future + 'static,
{
    // Dropping a tokio `JoinHandle` detaches the task, which keeps running.
    tokio::task::spawn_local(future);
}

/// Dropping the handle before awaiting detaches the task.
#[cfg(test)]
pub fn spawn_task<F>(future: F) -> SpawnTask<F::Output>
where
    F: Future + 'static,
{
    SpawnTask(tokio::task::spawn_local(future))
}

#[cfg(test)]
pub struct SpawnTask<T>(tokio::task::JoinHandle<T>);

#[cfg(test)]
impl<T> Future for SpawnTask<T> {
    type Output = Result<T, super::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0)
            .poll(cx)
            .map_err(|err| super::JoinError::new(err.to_string()))
    }
}

/// If the future is dropped (e.g. a `timeout` fires) the blocking thread still runs to completion:
/// tokio does not cancel blocking tasks.
pub async fn spawn_blocking<F, T>(f: F) -> Result<T, super::JoinError>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|err| super::JoinError::new(err.to_string()))
}

/// Takes a `std::time::Instant` so call sites stay runtime-neutral.
pub async fn sleep_until(deadline: Instant) {
    tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
}

pub fn interval(period: Duration) -> Interval {
    assert!(period.is_zero().not());
    Interval {
        start: Instant::now(),
        period,
        first_ticked: false,
    }
}

/// A tick called late waits for the next boundary, skipping the ones it missed. tokio's own
/// interval would instead fire at once, off the phase, which moves every later main-loop tick that
/// follows a long one.
pub struct Interval {
    start: Instant,
    period: Duration,
    first_ticked: bool,
}

impl Interval {
    pub async fn tick(&mut self) -> Instant {
        if self.first_ticked.not() {
            self.first_ticked = true;
            return self.start;
        }
        let now = Instant::now();
        let into_period_nanos = (now - self.start).as_nanos() % self.period.as_nanos();
        // Below the period, so far under `u64::MAX` nanoseconds for any poll rate. The zero
        // fallback would only wait one whole period.
        let into_period = Duration::from_nanos(u64::try_from(into_period_nanos).unwrap_or(0));
        let until_next = self
            .period
            .checked_sub(into_period)
            .expect("the remainder of a period is below the period");
        let next = now + until_next;
        debug_assert!(next > now);
        sleep_until(next).await;
        next
    }
}

/// `SIGQUIT` is the one the REST `/shutdown` endpoint sends itself, so a restart from the UI rides
/// on this set just as `systemctl stop` does.
fn termination_signals() -> SigSet {
    let mut set = SigSet::empty();
    set.add(Signal::SIGINT);
    set.add(Signal::SIGTERM);
    set.add(Signal::SIGQUIT);
    set
}

/// Called on the main thread before the runtime and the tokio sidecar spawn their threads, so
/// every thread, and every process spawned later, inherits the mask unless it opts out with
/// `unblock_termination_signals_in_child`. That buys two things:
///
/// - A signal arriving before the listeners exist stays pending instead of taking the default
///   action and killing the daemon part-way through startup.
/// - liqctld and the shell helpers inherit the mask, so the cgroup-wide `SIGTERM` from
///   `systemctl stop` cannot kill them out from under a graceful shutdown that still has to talk
///   to them. liqctld is stopped by its own `/quit` request and then SIGKILL (unblockable).
///
/// The mask has to come back off before the daemon waits on a signal, which `shutdown_signal` does
/// once its listeners exist. tokio delivers signals through a process-wide `sigaction` handler,
/// and a blocked signal never reaches a handler: leaving the mask on across the wait makes the
/// daemon deaf to every termination signal, so `/shutdown` does nothing and `systemctl stop` has
/// to escalate to SIGKILL.
fn block_termination_signals() {
    // `SIG_BLOCK` unions onto the current mask, so unrelated masked signals are preserved. The only
    // documented failure is an invalid signal/how, impossible for these constants; on the off
    // chance it fails we report it and continue rather than refuse to boot.
    if let Err(err) = termination_signals().thread_block() {
        eprintln!("could not mask termination signals: {err}");
    }
}

/// Only the thread awaiting `shutdown_signal` calls this; every other thread, and every child
/// process, keeps the startup mask.
fn unblock_termination_signals() {
    // `SIG_UNBLOCK` subtracts from the current mask, leaving unrelated masked signals alone. The
    // failure mode matches `block_termination_signals`: report and continue.
    if let Err(err) = termination_signals().thread_unblock() {
        eprintln!("could not unmask termination signals: {err}");
    }
}

/// For a child that outlives the request that started it, such as a plugin service started
/// through `rc-service`: `supervise-daemon` passes the mask on, so the plugin ignores the
/// `SIGTERM` that stops it and every stop or restart leaves it running.
///
/// Meant for `pre_exec`: it only fills a set on the stack and calls `sigprocmask`, both
/// async-signal-safe.
pub fn unblock_termination_signals_in_child() -> std::io::Result<()> {
    sigprocmask(SigmaskHow::SIG_UNBLOCK, Some(&termination_signals()), None)
        .map_err(std::io::Error::from)
}

/// Lifts the startup mask from `block_termination_signals` once the listeners exist, and puts it
/// back before returning.
pub async fn shutdown_signal() {
    // tokio installs each signal's handler when its listener is created, so all three exist
    // before the mask comes off. A registration error (a bad signal number, no runtime) leaves the
    // daemon unable to observe a shutdown request; panicking is better than silently never
    // shutting down.
    let mut sigint = signal(SignalKind::interrupt()).expect("failed to install SIGINT handler");
    let mut sigterm = signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
    let mut sigquit = signal(SignalKind::quit()).expect("failed to install SIGQUIT handler");
    // This is the only thread that ever unmasks, so a process-directed signal is steered to the
    // one thread waiting for it, and anything left pending from startup is delivered now.
    unblock_termination_signals();
    tokio::select! {
        _ = sigint.recv() => {}
        _ = sigterm.recv() => {}
        _ = sigquit.recv() => {}
    }
    // tokio's handlers stay installed, so a second Ctrl-C or a stray SIGTERM would be caught and
    // dropped. Re-masking keeps it pending through graceful shutdown instead.
    block_termination_signals();
}

#[cfg(all(test, feature = "gated-tests"))]
pub mod test_support {
    use super::{block_termination_signals, termination_signals};
    use nix::sys::signal::{pthread_sigmask, SigSet, SigmaskHow, Signal};

    /// Puts the previous mask back on drop, so the shared test-runner thread is left as found.
    pub struct TerminationSignalsBlocked(SigSet);

    impl TerminationSignalsBlocked {
        pub fn on_this_thread() -> Self {
            let mut original = SigSet::empty();
            pthread_sigmask(SigmaskHow::SIG_SETMASK, None, Some(&mut original))
                .expect("read current signal mask");
            block_termination_signals();
            Self(original)
        }
    }

    impl Drop for TerminationSignalsBlocked {
        fn drop(&mut self) {
            pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&self.0), None)
                .expect("restore original signal mask");
        }
    }

    pub const SIGBLK_COMMAND: [&str; 2] = ["SigBlk", "/proc/self/status"];

    /// Reads the output of `grep` run with [`SIGBLK_COMMAND`].
    pub fn blocked_termination_signals(sigblk_line: &str) -> Vec<Signal> {
        let hex = sigblk_line.trim().trim_start_matches("SigBlk:").trim();
        let blocked = u64::from_str_radix(hex, 16).expect("hex mask");
        termination_signals()
            .iter()
            // SigBlk puts signal N at bit N-1.
            .filter(|&signal| blocked & (1_u64 << (signal as i32 - 1)) != 0)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::signal::{pthread_sigmask, raise};
    use std::future::poll_fn;
    use std::ops::Not;
    #[cfg(feature = "gated-tests")]
    use std::os::unix::process::CommandExt;
    use std::pin::pin;
    use std::task::Poll;

    #[cfg(feature = "gated-tests")]
    fn blocked_in_child(unblock: bool) -> Vec<Signal> {
        let mut cmd = std::process::Command::new("grep");
        cmd.args(test_support::SIGBLK_COMMAND);
        if unblock {
            // SAFETY: the hook only calls sigprocmask, which is async-signal-safe.
            unsafe { cmd.pre_exec(unblock_termination_signals_in_child) };
        }
        let output = cmd.output().expect("grep runs");
        let line = String::from_utf8(output.stdout).expect("utf8 status");
        test_support::blocked_termination_signals(&line)
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_child_can_drop_the_termination_mask() {
        let blocked = test_support::TerminationSignalsBlocked::on_this_thread();
        let kept = blocked_in_child(false);
        let dropped = blocked_in_child(true);
        drop(blocked);

        assert_eq!(kept, [Signal::SIGINT, Signal::SIGQUIT, Signal::SIGTERM]);
        assert!(dropped.is_empty(), "{dropped:?}");
    }

    /// Restores the snapshot so the shared test-runner thread is left as found.
    #[test]
    fn block_termination_signals_masks_int_term_quit() {
        let mut original = SigSet::empty();
        pthread_sigmask(SigmaskHow::SIG_SETMASK, None, Some(&mut original))
            .expect("read current signal mask");

        block_termination_signals();

        let mut now_masked = SigSet::empty();
        pthread_sigmask(SigmaskHow::SIG_SETMASK, None, Some(&mut now_masked))
            .expect("read signal mask after block");
        assert!(now_masked.contains(Signal::SIGINT));
        assert!(now_masked.contains(Signal::SIGTERM));
        assert!(now_masked.contains(Signal::SIGQUIT));

        pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&original), None)
            .expect("restore original signal mask");
    }

    /// Only the three may be cleared: this runs on a live runtime thread whose mask is not ours
    /// alone to reset. The mask is restored before asserting so a failure cannot leave the shared
    /// test-runner thread masked.
    #[test]
    fn unblock_termination_signals_clears_only_the_termination_set() {
        let mut original = SigSet::empty();
        pthread_sigmask(SigmaskHow::SIG_SETMASK, None, Some(&mut original))
            .expect("read current signal mask");

        let mut unrelated = SigSet::empty();
        unrelated.add(Signal::SIGUSR1);
        unrelated.thread_block().expect("mask an unrelated signal");
        block_termination_signals();
        unblock_termination_signals();

        let mut now_masked = SigSet::empty();
        pthread_sigmask(SigmaskHow::SIG_SETMASK, None, Some(&mut now_masked))
            .expect("read signal mask after unblock");
        pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&original), None)
            .expect("restore original signal mask");

        assert!(now_masked.contains(Signal::SIGINT).not());
        assert!(now_masked.contains(Signal::SIGTERM).not());
        assert!(now_masked.contains(Signal::SIGQUIT).not());
        assert!(now_masked.contains(Signal::SIGUSR1));
    }

    /// No signal is ever raised, so the shared test process is untouched; the original mask is put
    /// back before the assertions so a failure cannot strand the thread.
    #[test]
    fn shutdown_signal_lifts_the_startup_mask_once_handlers_are_installed() {
        test_runtime(async {
            let mut original = SigSet::empty();
            pthread_sigmask(SigmaskHow::SIG_SETMASK, None, Some(&mut original))
                .expect("read current signal mask");

            block_termination_signals();
            let (state, masked) = {
                let mut waiting = pin!(shutdown_signal());
                let state = poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx))).await;

                let mut masked = SigSet::empty();
                pthread_sigmask(SigmaskHow::SIG_SETMASK, None, Some(&mut masked))
                    .expect("read signal mask after the first poll");
                (state, masked)
            };
            pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&original), None)
                .expect("restore original signal mask");

            assert!(
                state.is_pending(),
                "no signal was raised, so the wait must still be pending"
            );
            assert!(masked.contains(Signal::SIGINT).not());
            assert!(masked.contains(Signal::SIGTERM).not());
            assert!(masked.contains(Signal::SIGQUIT).not());
        });
    }

    /// `raise` targets this thread alone, and the first poll has installed tokio's handler, so the
    /// signal is caught rather than ending the test process.
    #[test]
    fn shutdown_signal_returns_once_a_termination_signal_arrives() {
        test_runtime(async {
            let mut original = SigSet::empty();
            pthread_sigmask(SigmaskHow::SIG_SETMASK, None, Some(&mut original))
                .expect("read current signal mask");

            block_termination_signals();
            let (first, returned) = {
                let mut waiting = pin!(shutdown_signal());
                let first = poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx))).await;
                raise(Signal::SIGTERM).expect("raise SIGTERM");
                let returned = timeout(Duration::from_secs(5), waiting).await.is_ok();
                (first, returned)
            };
            pthread_sigmask(SigmaskHow::SIG_SETMASK, Some(&original), None)
                .expect("restore original signal mask");

            assert!(first.is_pending());
            assert!(returned, "SIGTERM must end the wait");
        });
    }

    /// Stalled three and a half periods, the next tick must wait out the rest of the period it
    /// landed in.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_late_tick_waits_for_the_next_boundary() {
        test_runtime(async {
            let period = Duration::from_millis(40);
            let mut ticks = interval(period);
            ticks.tick().await;
            std::thread::sleep(period * 3 + period / 2);
            let late = Instant::now();

            ticks.tick().await;

            assert!(late.elapsed() >= period / 4, "{:?}", late.elapsed());
        });
    }

    #[test]
    fn a_parked_blocking_job_does_not_hold_the_runtime() {
        let (_never, parked) = std::sync::mpsc::channel::<()>();
        test_runtime(async move {
            let job = spawn_blocking(move || parked.recv());
            let waited = timeout(Duration::from_millis(10), job).await;
            assert!(waited.is_err(), "the job must still be parked");
        });
    }
}

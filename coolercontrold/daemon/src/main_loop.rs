// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Main daemon loop and the timing layers it orchestrates.
//!
//! Each tick has three independent wall-clock budgets, one per
//! invariant. They do *not* derive from each other; changing one
//! does not (and must not) implicitly resize the others.
//!
//! 1. `poll_rate` (configurable, 0.5..=5.0 s, default 1.0 s).
//!    Interval between ticks. Sets how often device state is
//!    sampled and the engine's processors run.
//!
//! 2. `SNAPSHOT_TIMEOUT_MS` (this module, fixed 400 ms). Hard
//!    cap on how long a tick waits for device preloads before
//!    forcing a snapshot. Bounds engine reaction time so a
//!    wedged device cannot delay the engine's response to a
//!    temperature change. Constant on purpose: a user picking
//!    a slow poll for low CPU usage does not also want a slow
//!    engine reaction.
//!
//! 3. Per-device read permit timeout (in each repository,
//!    scales with `poll_rate`). Cap on how long the *next*
//!    tick's preload waits to acquire a device's permit while
//!    the previous tick's reads are still in flight. Allowed
//!    to exceed `SNAPSHOT_TIMEOUT_MS`: a slow read just lands
//!    in the next snapshot. The repo's per-channel staleness
//!    counter ticks while a read is overdue, and after
//!    `MISSING_STATUS_THRESHOLD` consecutive misses the
//!    failsafe layer substitutes safe defaults so the engine
//!    never hands stale values to a processor.
//!
//! Worst-case engine reaction latency to a temperature change
//! is `poll_rate + SNAPSHOT_TIMEOUT_MS` (the change can happen
//! just after a tick fires, the next tick may take up to the
//! snapshot timeout before processors run). With defaults that
//! is 1.4 s; at minimum poll rate it is 0.9 s. Both are well
//! below CPU/GPU thermal time constants, so this latency does
//! not bound control quality.
//!
//! Healthy reads complete in tens of milliseconds, so layer 2
//! almost never triggers in practice; when it does, at least
//! one device is wedged and the engine should not be waiting
//! for it.
//!
//! Every tick, each repository preloads and then writes one
//! status history entry, all stamped with the same instant, so
//! device histories advance in lockstep. Startup initializes
//! every device before the first tick, and wake zeroes every
//! history at once, so each device's first real reading lands
//! on the same tick. Failsafe substitutions are written as
//! ordinary entries. Code that reasons about history age, such
//! as the custom sensors' `reading_count_since_reset`, relies on this.

use crate::alerts::AlertController;
use crate::api::actor::StatusHandle;
use crate::config::Config;
use crate::device::health::DeviceHealthController;
use crate::engine::main::Engine;
use crate::listeners::sleep::{SleepListener, SleepPhase};
use crate::modes::ModeController;
use crate::rt;
use crate::setting::POLL_RATE_SECONDS_MIN;
use crate::watchdog::Watchdog;
use crate::{AllDevices, Repos};
use anyhow::Result;
use chrono::Local;
use futures_util::future::join_all;
use log::{debug, error, info, trace, warn};
use moro_local::Scope;
use std::ops::Not;
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

/// Independent of `poll_rate`: see the module doc.
const SNAPSHOT_TIMEOUT_MS: u64 = 400;
// Worst-case reaction latency, kept well below CPU and GPU thermal time constants.
const _: () =
    assert!(POLL_RATE_SECONDS_MIN + Duration::from_millis(SNAPSHOT_TIMEOUT_MS).as_secs_f64() < 1.);
const WAKE_PAUSE_MINIMUM_S: u64 = 1;
// setting (temp) images is pretty quick, <2s, but gifs can take significantly longer >3-4s
const LCD_TIMEOUT_S: u64 = 5;
const LCD_MAX_UPDATE_RATE_S: f64 = 2.0;
const FULL_SECOND_MS: u64 = 1000;

pub async fn run(
    config: Rc<Config>,
    repos: Repos,
    engine: Rc<Engine>,
    mode_controller: Rc<ModeController>,
    alert_controller: Rc<AlertController>,
    device_health_controller: Rc<DeviceHealthController>,
    status_handle: StatusHandle,
    all_devices: AllDevices,
    watchdog: Rc<Watchdog>,
    run_token: CancellationToken,
) -> Result<()> {
    let poll_rate = config.get_settings()?.poll_rate;
    let poll_period = Duration::from_secs_f64(poll_rate);
    watchdog.warn_if_poll_rate_too_slow(poll_period);
    let snapshot_timeout_duration = Duration::from_millis(SNAPSHOT_TIMEOUT_MS);
    let mut lcd_update_trigger = LCDUpdateTrigger::new(poll_rate);
    moro_local::async_scope!(|scope| -> Result<()> {
        let sleep_listener = SleepListener::new(run_token.clone());
        align_loop_timing_with_clock().await;
        // The sub-second position is set on interval creation:
        let mut loop_interval = rt::interval(poll_period);
        let mut sleep_prepared = false;
        while run_token.is_cancelled().not() {
            next_tick(&mut loop_interval, &sleep_listener).await;
            lcd_update_trigger.tick();
            let sleep_phase = sleep_listener.phase();
            if sleep_phase == SleepPhase::Awake {
                preload_statuses(&repos, snapshot_timeout_duration, scope).await;
                fire_snapshots_and_processes(
                    &repos,
                    &engine,
                    &mut lcd_update_trigger,
                    &status_handle,
                    &all_devices,
                    scope,
                );
                alert_controller.process_alerts();
                device_health_controller.process().await;
                // At the foot of the working arm: a heartbeat asserts the tick
                // did its work. The sleep-preparation arm below does no work,
                // so it holds a widened deadline instead (`sleep_tick`). The
                // resume arm heartbeats from inside `wake_from_sleep`.
                watchdog.ping();
            } else if let SleepPhase::Woken { wake_count } = sleep_phase {
                sleep_prepared = false;
                let woke = wake_from_sleep(
                    &config,
                    &engine,
                    &mode_controller,
                    &sleep_listener,
                    &watchdog,
                )
                .await?;
                // Wakes that arrived meanwhile stay pending for the next tick.
                sleep_listener.wake_handled(wake_count);
                if woke.not() {
                    // Asleep again: logind is waiting on the lock, so do not wait for a tick.
                    if let SleepPhase::Sleeping { wake_count } = sleep_listener.phase() {
                        sleep_arm_tick(
                            &repos,
                            &watchdog,
                            &sleep_listener,
                            &mut sleep_prepared,
                            poll_period,
                            wake_count,
                        )
                        .await;
                    }
                }
            } else if let SleepPhase::Sleeping { wake_count } = sleep_phase {
                sleep_arm_tick(
                    &repos,
                    &watchdog,
                    &sleep_listener,
                    &mut sleep_prepared,
                    poll_period,
                    wake_count,
                )
                .await;
            }
        }
        // Abort each repo's queued work so the scope's spawned preload tasks bail instead of
        // holding the scope open. Critical for hwmon: a slow device's mid-tick preload would
        // otherwise keep the scope alive long enough for liqctld's watch_child grace window to
        // fire and force-kill the python service before liquidctl_repo::shutdown could /quit it
        // cleanly.
        for repo in repos.iter() {
            repo.abort_pending().await;
        }
        engine.apply_lcd_shutdown_images().await;
        Ok(())
    })
    .await
}

/// Waits for the next tick. A sleep signal starts one at once: logind waits on the delay lock
/// for only a few seconds, and the next tick can be a whole poll away.
async fn next_tick(loop_interval: &mut rt::Interval, sleep_listener: &SleepListener) {
    tokio::select! {
        _ = loop_interval.tick() => {}
        () = sleep_listener.changed() => {}
    }
}

/// Ticking at a consistent sub-second position gives frontends consistent timestamps, free of
/// random start-timing fluctuation.
async fn align_loop_timing_with_clock() {
    let current_millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_millis();
    let wait_duration = FULL_SECOND_MS - u64::from(current_millis);
    rt::sleep(Duration::from_millis(wait_duration)).await;
}

/// If the timeout wins, at least one device is slower than the snapshot budget: the tick goes on
/// with what the cache holds, and the late reads finish on the scope and land in the next tick's
/// snapshot.
///
/// The preloads are awaited here, and spawned only once they are late. A scope polls its tasks
/// through a `FuturesUnordered`, which wakes its parent again whenever it has polled every task
/// it holds. As the scope's only task, the preloads did that on every device reply, and each
/// time cost the runtime an empty turn and an `epoll_wait` that found nothing.
async fn preload_statuses<'s>(
    repos: &'s Repos,
    snapshot_timeout: Duration,
    scope: &'s Scope<'s, 's, Result<()>>,
) {
    debug_assert!(snapshot_timeout.is_zero().not());
    let mut preloads = Box::pin(async move {
        let poll_started = Instant::now();
        join_all(repos.iter().map(|repo| Rc::clone(repo).preload_statuses())).await;
        // Recorded in full even when the snapshot timeout has already let the tick go on.
        repos.poll_time.record(poll_started.elapsed());
    });
    tokio::select! {
        () = &mut preloads => trace!("Preload finished before snapshot timeout"),
        () = rt::sleep(snapshot_timeout) => {
            trace!("Snapshot timeout triggered before preload finished");
            scope.spawn(preloads);
        }
    }
}

fn fire_snapshots_and_processes<'s>(
    repos: &'s Repos,
    engine: &'s Rc<Engine>,
    lcd_update_trigger: &mut LCDUpdateTrigger,
    status_handle: &StatusHandle,
    all_devices: &AllDevices,
    scope: &'s Scope<'s, 's, Result<()>>,
) {
    // One instant for the whole tick, so every device's entry for it carries the same time.
    let timestamp = Local::now();
    for repo in repos.iter() {
        if let Err(err) = repo.update_statuses(timestamp) {
            error!("Error trying to update status: {err}");
        }
    }
    fire_lcd_update(engine, lcd_update_trigger, scope);
    engine.process_scheduled_speeds(scope);
    status_handle.broadcast_status(all_devices);
}

/// An LCD update is slow (>1.0s, <2.0s) in device communication, so it runs in its own task and
/// times out rather than pile up. The CPU-bound image generation and PNG write go to the
/// blocking pool so they do not stall the other jobs in the main loop.
fn fire_lcd_update<'s>(
    engine: &Rc<Engine>,
    lcd_update_trigger: &mut LCDUpdateTrigger,
    scope: &'s Scope<'s, 's, Result<()>>,
) {
    if lcd_update_trigger.not_triggered()
        || engine.lcd_commander.scheduled_settings.borrow().is_empty()
    {
        return;
    }
    let lcd_commander = Rc::clone(&engine.lcd_commander);
    scope.spawn(async move {
        if rt::timeout(
            Duration::from_secs(LCD_TIMEOUT_S),
            lcd_commander.update_lcd(),
        )
        .await
        .is_err()
        {
            warn!(
                "LCD Scheduler timed out after {LCD_TIMEOUT_S}s. \
                 LCD communication is taking longer than expected"
            );
        }
    });
}

/// One tick while the system goes to sleep: hold the widened watchdog deadline, prepare every
/// repo once per sleep, then let logind go ahead. The deadline comes first, so a slow repo is
/// covered too. The lock goes only once both are done, so logind waits for both. A deadline the
/// service manager has no room for is retried next tick; a failed one is retried once a ping
/// interval, so with logind's default `InhibitDelayMaxSec` it holds the lock until that runs out.
async fn sleep_arm_tick(
    repos: &Repos,
    watchdog: &Watchdog,
    sleep_listener: &SleepListener,
    sleep_prepared: &mut bool,
    poll_period: Duration,
    wake_count: u64,
) {
    debug_assert!(poll_period.is_zero().not());
    let sleep_budget_in_force = watchdog.sleep_tick(poll_period);
    if sleep_prepared.not() {
        for repo in repos.iter() {
            repo.prepare_for_sleep().await;
        }
        *sleep_prepared = true;
    }
    if sleep_budget_in_force {
        // Not a lock taken since `wake_count`: that is for a later sleep, not yet prepared for.
        sleep_listener.release_inhibitor(wake_count);
    }
    debug_assert!(*sleep_prepared);
    debug!("Skipping polling loop operations while system is entering/leaving sleep mode.");
}

/// False when a new sleep began during the pause: re-init and re-apply would only run against
/// devices that are suspending, so they wait for the next wake.
async fn wake_from_sleep(
    config: &Rc<Config>,
    engine: &Rc<Engine>,
    mode_controller: &Rc<ModeController>,
    sleep_listener: &SleepListener,
    watchdog: &Watchdog,
) -> Result<bool> {
    // Restores the unit's deadline, which the sleep arm widened.
    watchdog.ping();
    // Not after the pause, as a sweep could finish during it.
    engine.cancel_calibrations_after_sleep();
    let startup_delay = config
        .get_settings()?
        .startup_delay
        .max(Duration::from_secs(WAKE_PAUSE_MINIMUM_S));
    info!(
        "Waiting {}s before resuming after waking from sleep.",
        startup_delay.as_secs()
    );
    // `startup_delay` reaches 120s and blocks the loop. The daemon is idle here
    // on purpose, which must not read to systemd as a wedged loop.
    if wake_pause(watchdog, sleep_listener, startup_delay)
        .await
        .not()
    {
        info!("The system is going to sleep again; re-initializing after the next wake instead.");
        return Ok(false);
    }
    // Again, for one started during the pause: re-applying a setting skips a swept fan.
    engine.cancel_calibrations_after_sleep();
    engine.restore_devices_after_sleep().await;
    watchdog.ping();
    if config.get_settings()?.apply_on_boot {
        info!("Re-initializing and re-applying settings after waking from sleep");
        engine.reinitialize_devices().await;
        // Re-init and re-apply are each unbounded and can together outlast the
        // watchdog deadline on a machine with many slow devices. A heartbeat
        // between them keeps that from reading as a wedge. A single step
        // blocking past the deadline is still a restart, which is correct: at
        // that point the daemon really has stopped making progress.
        watchdog.ping();
        moro_local::async_scope!(|scope| mode_controller.apply_all_saved_device_settings(scope))
            .await;
        watchdog.ping();
    }
    engine.reinitialize_all_status_histories().await?;
    Ok(true)
}

/// The wake pause, with heartbeats. Cut short, returning false, when a new sleep begins; a
/// further wake does not cut it short. Each pass of the loop takes a signal, and the pause
/// ends it, so it is bounded by `total`.
async fn wake_pause(watchdog: &Watchdog, sleep_listener: &SleepListener, total: Duration) -> bool {
    // `WAKE_PAUSE_MINIMUM_S` floors it: devices need time to power up.
    debug_assert!(total.is_zero().not());
    let mut pause = std::pin::pin!(watchdog.sleep_with_heartbeat(total));
    loop {
        tokio::select! {
            () = pause.as_mut() => return true,
            () = sleep_listener.changed() => {
                let phase = sleep_listener.phase();
                if let SleepPhase::Sleeping { .. } = phase {
                    return false;
                }
                // A further wake leaves the one being handled pending, never handled.
                debug_assert_ne!(phase, SleepPhase::Awake);
            }
        }
    }
}

/// The LCD driver needs a complete image sent on every update, which is slow, so updates are
/// limited to one per `LCD_MAX_UPDATE_RATE_S`.
struct LCDUpdateTrigger {
    loop_count: usize,
    trigger_count: usize,
}

impl LCDUpdateTrigger {
    /// `loop_count` starts at `trigger_count`, so the first tick triggers an LCD update.
    fn new(poll_rate_secs: f64) -> Self {
        let trigger_count = Self::calc_lcd_update_rate(poll_rate_secs);
        Self {
            loop_count: trigger_count,
            trigger_count,
        }
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn calc_lcd_update_rate(poll_rate: f64) -> usize {
        let lcd_update_rate = LCD_MAX_UPDATE_RATE_S / poll_rate;
        lcd_update_rate.ceil() as usize
    }

    fn tick(&mut self) {
        self.loop_count += 1;
    }

    fn not_triggered(&mut self) -> bool {
        if self.loop_count >= self.trigger_count {
            self.loop_count = 0;
            false
        } else {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::{CalibrationStore, ChannelKey, DiagnosisFailure, FanStateMap};
    use crate::device::{
        ChannelInfo, ChannelKind, ChannelStatus, Device, DeviceInfo, DeviceType, SpeedOptions,
        Status,
    };
    use crate::listeners::power_profile::PowerProfiles;
    use crate::overrides::OverridesController;
    use crate::repositories::repository::DeviceLock;
    use crate::repositories::repository::{RepositoriesBuilder, Repository, StubRepo};
    use crate::setting::{Setting, SettingKind};
    use serial_test::serial;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use tokio::sync::Barrier;

    /// Two repos whose preloads each wait for the other at `meeting`.
    fn meeting_repos(meeting: &Rc<Barrier>, finished: &Rc<Cell<u8>>) -> Repos {
        let repo = |device_type| -> Option<Rc<dyn Repository>> {
            Some(Rc::new(StubRepo {
                meeting: Some(Rc::clone(meeting)),
                finished: Rc::clone(finished),
                ..StubRepo::new(device_type)
            }))
        };
        Rc::new(
            RepositoriesBuilder {
                cpu: repo(DeviceType::CPU),
                hwmon: repo(DeviceType::Hwmon),
                ..Default::default()
            }
            .build(),
        )
    }

    /// Run one after another, the first preload would wait for the second forever, and the
    /// snapshot timeout would have to end the wait.
    #[test]
    fn every_repo_preloads_at_the_same_time() {
        let finished = Rc::new(Cell::new(0));
        let repos = meeting_repos(&Rc::new(Barrier::new(2)), &finished);
        rt::test_runtime(async {
            let finished_in_time = Cell::new(0);
            let outcome = moro_local::async_scope!(|scope| -> Result<()> {
                preload_statuses(&repos, Duration::from_secs(30), scope).await;
                finished_in_time.set(finished.get());
                Ok(())
            })
            .await;

            assert!(outcome.is_ok());
            assert_eq!(finished_in_time.get(), 2);
        });
    }

    /// The preloads wait for a third party, who shows up only after the timeout has let the tick
    /// go on.
    #[test]
    fn a_late_preload_finishes_in_the_background() {
        let meeting = Rc::new(Barrier::new(3));
        let finished = Rc::new(Cell::new(0));
        let repos = meeting_repos(&meeting, &finished);
        rt::test_runtime(async {
            let finished_at_timeout = Cell::new(u8::MAX);
            let outcome = moro_local::async_scope!(|scope| -> Result<()> {
                preload_statuses(&repos, Duration::from_millis(20), scope).await;
                finished_at_timeout.set(finished.get());
                meeting.wait().await;
                Ok(())
            })
            .await;

            assert!(outcome.is_ok());
            assert_eq!(finished_at_timeout.get(), 0);
            // The scope ends only once its tasks have.
            assert_eq!(finished.get(), 2);
            assert_eq!(repos.poll_time.stats_ms().count, 1);
        });
    }

    #[test]
    fn each_tick_records_one_whole_poll_time() {
        let repos: Repos = Rc::new(
            RepositoriesBuilder {
                cpu: Some(Rc::new(StubRepo::new(DeviceType::CPU))),
                ..Default::default()
            }
            .build(),
        );
        assert_eq!(repos.poll_time.stats_ms().count, 0);
        rt::test_runtime(async {
            for _ in 0..2 {
                let outcome = moro_local::async_scope!(|scope| -> Result<()> {
                    preload_statuses(&repos, Duration::from_secs(30), scope).await;
                    Ok(())
                })
                .await;
                assert!(outcome.is_ok());
            }
        });

        let poll_time_ms = repos.poll_time.stats_ms();
        assert_eq!(poll_time_ms.count, 2);
        assert!(poll_time_ms.min >= 0.0);
        assert!(poll_time_ms.min <= poll_time_ms.max);
    }

    #[cfg(feature = "gated-tests")]
    fn warm_preload_allocations(repos: &Repos) -> u64 {
        rt::test_runtime(async {
            let allocations = Cell::new(u64::MAX);
            let outcome = moro_local::async_scope!(|scope| -> Result<()> {
                let timeout = Duration::from_secs(30);
                preload_statuses(repos, timeout, scope).await;
                let preload = preload_statuses(repos, timeout, scope);
                let ((), counted) = crate::alloc_count::count_allocations_async(preload).await;
                allocations.set(counted);
                Ok(())
            })
            .await;
            assert!(outcome.is_ok());
            allocations.get()
        })
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn an_in_time_preload_allocates_twice_plus_once_per_repo() {
        let one_repo: Repos = Rc::new(
            RepositoriesBuilder {
                cpu: Some(Rc::new(StubRepo::new(DeviceType::CPU))),
                ..Default::default()
            }
            .build(),
        );
        let two_repos: Repos = Rc::new(
            RepositoriesBuilder {
                cpu: Some(Rc::new(StubRepo::new(DeviceType::CPU))),
                hwmon: Some(Rc::new(StubRepo::new(DeviceType::Hwmon))),
                ..Default::default()
            }
            .build(),
        );

        let repo = |device_type| -> Option<Rc<dyn Repository>> {
            Some(Rc::new(StubRepo::new(device_type)))
        };
        let six_repos: Repos = Rc::new(
            RepositoriesBuilder {
                liquidctl: repo(DeviceType::Liquidctl),
                cpu: repo(DeviceType::CPU),
                gpu: repo(DeviceType::GPU),
                hwmon: repo(DeviceType::Hwmon),
                external: repo(DeviceType::ServicePlugin),
                custom_sensors: repo(DeviceType::CustomSensors),
            }
            .build(),
        );

        // The pinned preloads, then `join_all`'s slice, sized once as the repo iterator knows
        // its length. Then each repo's boxed preload future.
        assert_eq!(warm_preload_allocations(&one_repo), 3);
        assert_eq!(warm_preload_allocations(&two_repos), 4);
        assert_eq!(warm_preload_allocations(&six_repos), 8);
    }

    fn fan_turning_at(rpm: u32) -> DeviceLock {
        let speed_options = SpeedOptions {
            fixed_enabled: true,
            ..Default::default()
        };
        let mut info = DeviceInfo::default();
        info.channels.insert(
            "fan1".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(speed_options),
            },
        );
        let mut device = Device::new("fan".into(), DeviceType::Hwmon, 0, None, info, None, 1.0);
        let mut status = Status::default();
        status.channels.push(ChannelStatus {
            name: "fan1".to_string(),
            rpm: Some(rpm),
            ..Default::default()
        });
        device.set_status(status);
        Rc::new(RefCell::new(device))
    }

    fn engine_with_saved_speed(
        all_devices: &AllDevices,
        repos: &Repos,
        (device_uid, channel_name): &ChannelKey,
        speed_fixed: u8,
    ) -> (Rc<Config>, Rc<Engine>) {
        let config = Rc::new(Config::init_default_config().unwrap());
        let saved = Setting {
            channel_name: channel_name.clone(),
            kind: SettingKind::SpeedFixed { speed_fixed },
        };
        config.set_device_setting(device_uid, &saved);
        let engine = Engine::new(
            Rc::clone(all_devices),
            repos,
            Rc::clone(&config),
            Rc::new(CalibrationStore::empty()),
            Rc::new(FanStateMap::new()),
            Rc::new(OverridesController::empty()),
        );
        (config, Rc::new(engine))
    }

    /// A sweep of a spinning fan first lets it slow down for 3 s, and notices the wake only after
    /// the settings were re-applied. That of a fan at rest notices at once.
    #[test]
    #[serial(modes_file)]
    fn a_wake_ends_a_sweep_and_its_fan_gets_the_saved_speed_back() {
        for (rpm, is_swept_after_wake) in [(0, false), (900, true)] {
            let stub = StubRepo::new(DeviceType::Hwmon);
            let manual_controls = Rc::clone(&stub.manual_controls);
            let last_duty = Rc::clone(&stub.last_duty);
            let repos: Repos = Rc::new(
                RepositoriesBuilder {
                    hwmon: Some(Rc::new(stub)),
                    ..Default::default()
                }
                .build(),
            );
            let device = fan_turning_at(rpm);
            let key = (device.borrow().uid.clone(), "fan1".to_string());
            let all_devices: AllDevices = Rc::new(HashMap::from([(key.0.clone(), device)]));
            let (config, engine) = engine_with_saved_speed(&all_devices, &repos, &key, 40);

            rt::test_runtime(async {
                let mode_controller = ModeController::init(
                    Rc::clone(&config),
                    all_devices,
                    Rc::clone(&engine),
                    PowerProfiles::default(),
                );
                let mode_controller = Rc::new(mode_controller.await.unwrap());
                tokio::time::pause();
                let sweep = engine.start_calibration_diagnosis(key.0.clone(), key.1.clone());
                let wake = async {
                    rt::sleep(Duration::from_millis(100)).await;
                    assert_eq!(manual_controls.get(), 1, "the sweep is running");
                    let sleep_listener = SleepListener::deaf();
                    let watchdog = Watchdog::disabled();
                    let woke = wake_from_sleep(
                        &config,
                        &engine,
                        &mode_controller,
                        &sleep_listener,
                        &watchdog,
                    )
                    .await;
                    assert!(woke.unwrap());
                    assert_eq!(engine.is_calibration_in_progress(&key), is_swept_after_wake);
                };

                let (outcome, ()) = futures_util::join!(sweep, wake);

                assert_eq!(outcome.unwrap_err(), DiagnosisFailure::Cancelled);
                assert!(manual_controls.get() > 1);
                assert_eq!(last_duty.get(), Some(40));
            });
        }
    }

    /// A repo with a slow sleep preparation must already be covered by the widened deadline.
    #[test]
    fn the_sleep_arm_widens_before_preparing_once() {
        let watchdog = Rc::new(Watchdog::supervised(Duration::from_secs(30)));
        let widened_at_prepare = Rc::new(Cell::new(false));
        let on_prepare: Rc<dyn Fn()> = {
            let watchdog = Rc::clone(&watchdog);
            let widened_at_prepare = Rc::clone(&widened_at_prepare);
            Rc::new(move || widened_at_prepare.set(watchdog.sleep_budget_in_force()))
        };
        let stub = StubRepo {
            on_prepare: Some(on_prepare),
            ..StubRepo::new(DeviceType::Hwmon)
        };
        let prepared = Rc::clone(&stub.prepared);
        let repos: Repos = Rc::new(
            RepositoriesBuilder {
                hwmon: Some(Rc::new(stub)),
                ..Default::default()
            }
            .build(),
        );
        let sleep_listener = SleepListener::deaf();
        let mut sleep_prepared = false;
        let poll_period = Duration::from_secs(1);

        rt::test_runtime(async {
            sleep_arm_tick(
                &repos,
                &watchdog,
                &sleep_listener,
                &mut sleep_prepared,
                poll_period,
                0,
            )
            .await;
            sleep_arm_tick(
                &repos,
                &watchdog,
                &sleep_listener,
                &mut sleep_prepared,
                poll_period,
                0,
            )
            .await;
        });

        assert!(widened_at_prepare.get());
        assert_eq!(prepared.get(), 1);
        assert!(sleep_prepared);
    }

    /// logind sleeps once the delay lock is gone, so it must outlast the preparation. A pipe
    /// stands in for the lock.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn the_sleep_arm_releases_the_lock_after_preparing() {
        let sleep_listener = Rc::new(SleepListener::deaf());
        let (reader, _writer) = std::io::pipe().unwrap();
        sleep_listener.hold_inhibitor(reader.into());
        let held_at_prepare = Rc::new(Cell::new(false));
        let on_prepare: Rc<dyn Fn()> = {
            let sleep_listener = Rc::clone(&sleep_listener);
            let held_at_prepare = Rc::clone(&held_at_prepare);
            Rc::new(move || held_at_prepare.set(sleep_listener.holds_inhibitor()))
        };
        let repos: Repos = Rc::new(
            RepositoriesBuilder {
                hwmon: Some(Rc::new(StubRepo {
                    on_prepare: Some(on_prepare),
                    ..StubRepo::new(DeviceType::Hwmon)
                })),
                ..Default::default()
            }
            .build(),
        );
        let watchdog = Watchdog::disabled();
        let mut sleep_prepared = false;

        rt::test_runtime(async {
            sleep_arm_tick(
                &repos,
                &watchdog,
                &sleep_listener,
                &mut sleep_prepared,
                Duration::from_secs(1),
                0,
            )
            .await;
        });

        assert!(held_at_prepare.get());
        assert!(sleep_listener.holds_inhibitor().not());
    }

    /// Released on the unit's own deadline, logind would sleep on it and the freeze would read
    /// as a wedge. A missing service manager socket makes the widening fail.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn the_sleep_arm_keeps_the_lock_until_the_deadline_is_widened() {
        let dir = tempfile::tempdir().unwrap();
        let notify_socket = dir.path().join("absent").into_os_string();
        let watchdog = Watchdog::supervised_at(Duration::from_secs(30), notify_socket);
        let sleep_listener = SleepListener::deaf();
        let (reader, _writer) = std::io::pipe().unwrap();
        sleep_listener.hold_inhibitor(reader.into());
        let repos: Repos = Rc::default();
        let mut sleep_prepared = false;

        rt::test_runtime(async {
            sleep_arm_tick(
                &repos,
                &watchdog,
                &sleep_listener,
                &mut sleep_prepared,
                Duration::from_secs(1),
                0,
            )
            .await;
        });

        assert!(watchdog.sleep_budget_in_force().not());
        assert!(sleep_prepared);
        assert!(sleep_listener.holds_inhibitor());
    }

    /// logind waits on the delay lock for only a few seconds, so a sleep signal must start a
    /// tick rather than wait out the poll.
    #[test]
    fn a_sleep_signal_starts_a_tick_at_once() {
        use futures_util::FutureExt;
        let sleep_listener = SleepListener::deaf();

        rt::test_runtime(async {
            let mut loop_interval = rt::interval(Duration::from_secs(3_600));
            next_tick(&mut loop_interval, &sleep_listener).await;
            sleep_listener.record(true);

            let tick = next_tick(&mut loop_interval, &sleep_listener);
            assert_eq!(tick.now_or_never(), Some(()));
        });
    }

    /// logind is waiting on the delay lock, so a sleep that begins during the wake pause must
    /// end it at once.
    #[test]
    fn a_new_sleep_cuts_the_wake_pause_short() {
        use futures_util::FutureExt;
        let watchdog = Watchdog::disabled();
        let sleep_listener = SleepListener::deaf();
        sleep_listener.record(true);

        rt::test_runtime(async {
            let pause = wake_pause(&watchdog, &sleep_listener, Duration::from_secs(120));
            assert_eq!(pause.now_or_never(), Some(false));
        });
    }

    /// A further wake is handled after this one, so it must not cut the pause short.
    #[test]
    fn a_further_wake_leaves_the_wake_pause_running() {
        use futures_util::FutureExt;
        let watchdog = Watchdog::disabled();
        let sleep_listener = SleepListener::deaf();
        sleep_listener.record(false);

        rt::test_runtime(async {
            let pause = wake_pause(&watchdog, &sleep_listener, Duration::from_secs(120));
            assert_eq!(pause.now_or_never(), None);
        });
    }

    #[test]
    fn an_undisturbed_wake_pause_runs_to_the_end() {
        let watchdog = Watchdog::disabled();
        let sleep_listener = SleepListener::deaf();

        rt::test_runtime(async {
            let start = std::time::Instant::now();
            assert!(wake_pause(&watchdog, &sleep_listener, Duration::from_millis(10)).await);
            assert!(start.elapsed() >= Duration::from_millis(10));
        });
    }
}

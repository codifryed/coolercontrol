// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-channel diagnosis sweep that produces a `Calibration`. All I/O routes
//! through [`DiagnosisHost`] so the sweep is testable against a mock.

use super::curve::{
    classify_curve, derive_scalars, Calibration, CurveKind, DerivedScalars, DutySample,
    DUTY_STEP_DENSE, DUTY_STEP_SPARSE, KICK_ZONE_BUFFER_PERCENT, MAX_SAMPLES_PER_CURVE,
    UP_SWEEP_DENSE_RANGE_END_DUTY,
};
use super::state::FanStateMap;
use super::store::CalibrationStore;
use super::ChannelKey;
use crate::device::{ChannelName, DeviceUID, Duty, RPM, UID};
use anyhow::Result;
use async_trait::async_trait;
use chrono::Local;
use std::collections::VecDeque;
use std::ops::Not;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct DiagnosisSettings {
    pub start_temp_max_c: f64,
    pub abort_temp_max_c: f64,
    pub start_rpm_min: RPM,
    pub kick_duration_default_ms: u32,
    /// Post-write wait at the first non-zero up-sweep step. Longer than
    /// `kick_duration_default_ms` because the diagnoser must see the
    /// true sustain RPM, not the kick peak: a long-lasting firmware
    /// kick at consistent RPM otherwise fills the stability window and
    /// gets recorded as the steady-state.
    pub kick_decay_settle_ms: u32,
    pub min_settle_ms: u32,
    pub stability_window: u32,
    pub stability_tolerance_rpm: RPM,
    /// Tighter tolerance for dense (2%) steps and the saturation tail,
    /// where settling is slower so we wait for tighter agreement.
    pub stability_tolerance_rpm_extremes: RPM,
    /// Duty at/above which a step is treated as extreme regardless of
    /// step size (catches the saturation tail).
    pub saturation_extreme_duty_min: Duty,
    /// Relative tolerance (percent of largest sample in the window).
    pub stability_tolerance_percent: u8,
    /// Readings that must stop moving one way before a step counts as settled.
    /// Longer than `stability_window`: a slow fan creeps by less per reading
    /// than any tolerance that still allows for tach noise.
    pub creep_window: u32,
    pub creep_tolerance_rpm: RPM,
    pub status_poll_interval_ms: u32,
    /// The most a steady tach may vary by itself. Only a larger change proves
    /// that the fan answered a write; set too low, the RPM of the step before
    /// is recorded.
    pub steady_noise_max_rpm: RPM,
    /// Fraction of `step_settle_cap_ms` to wait for that change
    /// after a write before accepting the cache. A timestamp
    /// advance proves only that the loop ticked; an RPM change proves
    /// a fresh post-write read landed. Fallback covers non-controllable
    /// fans, faulty sensors, and genuinely-stopped low-duty cases.
    pub fresh_read_cap_percent: u8,
}

impl Default for DiagnosisSettings {
    fn default() -> Self {
        Self {
            start_temp_max_c: 75.0,
            abort_temp_max_c: 85.0,
            start_rpm_min: 50,
            kick_duration_default_ms: 3000,
            kick_decay_settle_ms: 6000,
            min_settle_ms: 400,
            stability_window: 3,
            stability_tolerance_rpm: 30,
            stability_tolerance_rpm_extremes: 15,
            saturation_extreme_duty_min: 90,
            stability_tolerance_percent: 3,
            creep_window: 5,
            creep_tolerance_rpm: 4,
            status_poll_interval_ms: 50,
            steady_noise_max_rpm: 10,
            fresh_read_cap_percent: 50,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DiagnosisFailure {
    /// `sensor` names the hottest reading, which may belong to an unrelated
    /// device; `others_over_limit` counts additional sensors also over the gate.
    PreflightTempTooHigh {
        observed: f64,
        limit: f64,
        sensor: String,
        others_over_limit: usize,
    },
    /// Channel was zeroed and snapshot restored.
    TempAbortedAt {
        observed: f64,
        limit: f64,
        sensor: String,
        others_over_limit: usize,
    },
    Cancelled,
    /// An alert already Active before the sweep was not caused by it, so the fan
    /// itself is suspect and calibration refuses to run.
    BlockedByAlert {
        alert_name: String,
    },
    WriteFailed(String),
    /// Restore failed after the sweep. The calibration stays in memory
    /// but the engine does not save it to disk.
    RestoreFailed(String),
    /// Disk persistence failed; snapshot has already been restored.
    PersistFailed(String),
}

/// What a restore needs from before the sweep. Not the channel's setting: a restore applies the
/// one saved by then, as it may have changed during the sweep.
#[derive(Debug, Clone, PartialEq)]
pub struct ChannelSnapshot {
    pub device_uid: DeviceUID,
    pub channel_name: ChannelName,
    /// Device duty before the sweep. A reset hands control back but
    /// leaves the duty where the sweep put it, so a restore that ends in
    /// a reset writes this first.
    /// Approximate on a smooth-calibrated channel: mapped back from
    /// true-duty, it may land higher, at the sustain floor.
    pub prior_device_duty: Option<Duty>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DiagnosisProgress {
    pub device_uid: DeviceUID,
    pub channel_name: ChannelName,
    pub phase: DiagnosisPhase,
    pub percent: u8,
    pub current_duty: Option<Duty>,
    pub current_rpm: Option<RPM>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosisPhase {
    Preflight,
    UpSweep,
    DownSweep,
    Finalizing,
}

/// `sensor` names the offending reading (often an unrelated CPU or GPU) so a
/// temp failure tells the user which sensor to cool.
#[derive(Debug, Clone, PartialEq)]
pub struct HottestTemp {
    pub celsius: f64,
    /// Override-resolved "Device | Sensor" label. Empty only when no
    /// device reports any temperature, in which case `celsius` is 0.0
    /// and no gate can trip.
    pub sensor: String,
    /// How many sensors are at or above the `limit_celsius` passed to
    /// `hottest_temp`, including the hottest. Lets a temp failure report
    /// breadth (a common false-hot board sensor rarely stands alone)
    /// without listing every reading.
    pub over_limit_count: usize,
}

/// Covers both a genuinely warm system and the common case of a faulty board
/// sensor that reads high and blocks calibration until it is disabled.
pub const CALIBRATION_TEMP_HINT: &str =
    "Disable inaccurate sensors or let the system cool, then retry.";

#[must_use]
pub fn others_over_limit_note(others_over_limit: usize) -> String {
    match others_over_limit {
        0 => String::new(),
        1 => "; 1 other sensor is also over the limit".to_string(),
        n => format!("; {n} other sensors are also over the limit"),
    }
}

#[async_trait(?Send)]
pub trait DiagnosisHost {
    async fn current_rpm(&self, device_uid: &UID, channel_name: &str) -> Option<RPM>;

    /// `None` until the first status arrives.
    async fn latest_status_timestamp_ms(&self, device_uid: &UID) -> Option<i64>;

    /// Per-step settle cap. Should be `write_timeout + read_timeout`
    /// so a step never waits longer than the daemon's own I/O budget.
    fn step_settle_cap_ms(&self, device_uid: &UID) -> u32;

    /// Buckets the calibrated `kick_duration_ms` to a multiple of the poll
    /// period, so identical-model fans land on the same value despite
    /// cache-alignment jitter. The 1 s default matches the daemon's typical
    /// `poll_rate`.
    fn poll_period_ms(&self, _device_uid: &UID) -> u32 {
        1000
    }

    /// On hwmon this sets `pwm_enable=1`; a board left in automatic mode (every
    /// channel Unmanaged, so the firmware drives its own fan curve) rejects or
    /// ignores raw duty writes on some drivers until then. A no-op for
    /// non-controllable device types.
    async fn enter_manual_control(&self, device_uid: &UID, channel_name: &str) -> Result<()>;

    /// Writes raw duty, bypassing dispatch (channel is `under_diagnosis`).
    async fn write_raw_duty(&self, device_uid: &UID, channel_name: &str, duty: Duty) -> Result<()>;

    /// Lowest non-zero duty the channel can be driven at. Duties in `1..floor`
    /// are clamped up by the driver or firmware, so the sweep skips that band
    /// instead of sampling one operating point a dozen times. `0` means no floor.
    fn duty_floor(&self, _device_uid: &UID, _channel_name: &str) -> Duty {
        0
    }

    /// Also counts how many sensors are at or above `limit_celsius`.
    async fn hottest_temp(&self, limit_celsius: f64) -> HottestTemp;

    fn snapshot_channel(&self, device_uid: &UID, channel_name: &str) -> ChannelSnapshot;

    async fn restore_setting(&self, snapshot: &ChannelSnapshot) -> Result<()>;

    /// Abstracted so tests can no-op the wall-clock waits.
    async fn sleep_millis(&self, millis: u32);

    /// Default no-op so minimal mocks don't have to implement it.
    fn emit_progress(&self, _progress: DiagnosisProgress) {}
}

/// Inserts the `Calibration` in-memory only; the caller flushes via
/// `store.save_to_disk()`, which keeps the diagnoser free of filesystem deps
/// for tests.
pub async fn run_diagnosis<H: DiagnosisHost + ?Sized>(
    state: &FanStateMap,
    store: &CalibrationStore,
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: DeviceUID,
    channel_name: ChannelName,
    cancellation: CancellationToken,
) -> Result<Calibration, DiagnosisFailure> {
    let key: ChannelKey = (device_uid.clone(), channel_name.clone());
    run_preflight(host, settings, &device_uid, &channel_name).await?;

    let snapshot = host.snapshot_channel(&device_uid, &channel_name);
    state.begin_diagnosis(key.clone());

    // Before any duty write: a channel left in automatic mode rejects or
    // ignores raw duty writes on some drivers.
    if let Err(err) = host.enter_manual_control(&device_uid, &channel_name).await {
        state.set_under_diagnosis(key, false);
        let _ = host.restore_setting(&snapshot).await;
        return Err(DiagnosisFailure::WriteFailed(err.to_string()));
    }

    let measured =
        sweep_and_measure_kick(host, settings, &device_uid, &channel_name, &cancellation).await;
    let (sweep_data, scalars, kick_duration_ms) = match measured {
        Ok(measured) => measured,
        Err(failure) => {
            return abort_diagnosis(host, state, key, &snapshot, failure).await;
        }
    };

    finalize_diagnosis(
        host,
        state,
        store,
        key,
        &snapshot,
        &device_uid,
        &channel_name,
        sweep_data,
        scalars,
        kick_duration_ms,
    )
    .await
}

fn emit_phase<H: DiagnosisHost + ?Sized>(
    host: &H,
    device_uid: &DeviceUID,
    channel_name: &ChannelName,
    phase: DiagnosisPhase,
    percent: u8,
) {
    host.emit_progress(DiagnosisProgress {
        device_uid: device_uid.clone(),
        channel_name: channel_name.clone(),
        phase,
        percent,
        current_duty: None,
        current_rpm: None,
    });
}

/// Up-sweep curve, down-sweep curve, and the down-sweep stability flags.
type SweepData = (Vec<DutySample>, Vec<DutySample>, Vec<bool>);

/// A cancel or write failure during the kick measurement aborts the whole run: writes worked
/// for the entire sweep, so a failure there is a real fault, not a reason to fall back.
async fn sweep_and_measure_kick<H: DiagnosisHost + ?Sized>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    cancellation: &CancellationToken,
) -> Result<(SweepData, Option<DerivedScalars>, u32), DiagnosisFailure> {
    let sweep_data =
        probe_and_sweep(host, settings, device_uid, channel_name, cancellation).await?;
    debug_assert!(sweep_data.0.is_empty().not());
    debug_assert_eq!(sweep_data.1.len(), sweep_data.2.len());
    let scalars = derive_scalars(&sweep_data.0, &sweep_data.1);
    let Some(measured_scalars) = scalars else {
        debug_assert!(settings.kick_duration_default_ms > 0);
        return Ok((sweep_data, scalars, settings.kick_duration_default_ms));
    };
    let kick_duration_ms = measure_settled_kick_duration(
        host,
        settings,
        device_uid,
        channel_name,
        cancellation,
        &sweep_data,
        measured_scalars,
    )
    .await?;
    debug_assert!(kick_duration_ms > 0);
    Ok((sweep_data, scalars, kick_duration_ms))
}

async fn abort_diagnosis<H: DiagnosisHost + ?Sized>(
    host: &H,
    state: &FanStateMap,
    key: ChannelKey,
    snapshot: &ChannelSnapshot,
    failure: DiagnosisFailure,
) -> Result<Calibration, DiagnosisFailure> {
    debug_assert!(matches!(
        failure,
        DiagnosisFailure::Cancelled
            | DiagnosisFailure::WriteFailed(_)
            | DiagnosisFailure::TempAbortedAt { .. }
    ));
    let (device_uid, channel_name) = &key;
    emit_phase(
        host,
        device_uid,
        channel_name,
        DiagnosisPhase::Finalizing,
        100,
    );
    state.set_under_diagnosis(key, false);
    let _ = host.restore_setting(snapshot).await;
    Err(failure)
}

async fn run_preflight<H: DiagnosisHost + ?Sized>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &DeviceUID,
    channel_name: &ChannelName,
) -> Result<(), DiagnosisFailure> {
    emit_phase(host, device_uid, channel_name, DiagnosisPhase::Preflight, 0);
    let hottest = host.hottest_temp(settings.start_temp_max_c).await;
    if hottest.celsius >= settings.start_temp_max_c {
        return Err(DiagnosisFailure::PreflightTempTooHigh {
            observed: hottest.celsius,
            limit: settings.start_temp_max_c,
            sensor: hottest.sensor,
            others_over_limit: hottest.over_limit_count.saturating_sub(1),
        });
    }
    Ok(())
}

/// Clears `under_diagnosis` BEFORE restore, or the restore path's dispatch
/// would be skipped.
#[allow(clippy::too_many_arguments)]
async fn finalize_diagnosis<H: DiagnosisHost + ?Sized>(
    host: &H,
    state: &FanStateMap,
    store: &CalibrationStore,
    key: ChannelKey,
    snapshot: &ChannelSnapshot,
    device_uid: &DeviceUID,
    channel_name: &ChannelName,
    sweep_data: SweepData,
    scalars: Option<DerivedScalars>,
    kick_duration_ms: u32,
) -> Result<Calibration, DiagnosisFailure> {
    emit_phase(
        host,
        device_uid,
        channel_name,
        DiagnosisPhase::Finalizing,
        100,
    );
    state.set_under_diagnosis(key.clone(), false);
    let restore_result = host.restore_setting(snapshot).await;

    let (up_curve, down_curve, down_stable) = sweep_data;
    let calibration = build_calibration(
        up_curve,
        down_curve,
        &down_stable,
        scalars,
        kick_duration_ms,
    );
    store.insert_unsaved(key, calibration.clone());

    if let Err(err) = restore_result {
        return Err(DiagnosisFailure::RestoreFailed(err.to_string()));
    }
    Ok(calibration)
}

/// `scalars = None` persists a passthrough record with `NoTachometer`
/// so the popover keeps the warning visible.
fn build_calibration(
    up_curve: Vec<DutySample>,
    down_curve: Vec<DutySample>,
    down_stable: &[bool],
    scalars: Option<DerivedScalars>,
    kick_duration_ms: u32,
) -> Calibration {
    use crate::calibration::curve::CalibrationWarning;
    match scalars {
        Some(scalars) => {
            build_smooth_calibration(up_curve, down_curve, down_stable, scalars, kick_duration_ms)
        }
        None => Calibration {
            up_curve,
            down_curve,
            kick_duration_ms,
            min_start_duty: 100,
            min_sustain_duty: 100,
            min_stable_duty: 100,
            max_eff_duty: 100,
            rpm_max: 0,
            curve_kind: CurveKind::Stepped,
            warnings: vec![CalibrationWarning::NoTachometer],
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        },
    }
}

/// A record rejected by `derive_warnings` still persists, as `Stepped`
/// carrying the warning, so the popover can explain why the channel is
/// back to passthrough after a reload.
fn build_smooth_calibration(
    up_curve: Vec<DutySample>,
    down_curve: Vec<DutySample>,
    down_stable: &[bool],
    scalars: DerivedScalars,
    kick_duration_ms: u32,
) -> Calibration {
    use crate::calibration::curve::{derive_min_stable_duty, derive_warnings, CalibrationWarning};
    let (min_stable_duty, band) = derive_min_stable_duty(
        &down_curve,
        down_stable,
        scalars.rpm_max,
        scalars.min_sustain_duty,
    );
    let mut curve_kind = classify_curve(&up_curve, scalars.rpm_max, scalars.min_sustain_duty);
    let mut warnings = derive_warnings(&up_curve, scalars, min_stable_duty, &mut curve_kind);
    // The band is read off the same stability flags the plausibility gate
    // just rejected, so an oscillation range alongside would contradict it.
    let trustworthy = warnings
        .contains(&CalibrationWarning::ImplausibleCurve)
        .not();
    if let Some((lower_duty, upper_duty)) = band.filter(|_| trustworthy) {
        warnings.push(CalibrationWarning::Oscillating {
            lower_duty,
            upper_duty,
        });
    }
    Calibration {
        up_curve,
        down_curve,
        kick_duration_ms,
        min_start_duty: scalars.min_start_duty,
        min_sustain_duty: scalars.min_sustain_duty,
        min_stable_duty,
        max_eff_duty: scalars.max_eff_duty,
        rpm_max: scalars.rpm_max,
        curve_kind,
        warnings,
        was_rpm_only: false,
        kick_boost_override: None,
        kick_duration_override_ms: None,
        walk_after_kick_override: None,
        timestamp: Local::now(),
    }
}

/// True-duty used to compute the dispatcher's worst-case kick. At
/// low true-duty with boost on, `mapped.kick` lands at the boost
/// target (largest kick the dispatcher will write); above the
/// boost crossover the natural lookup takes over and produces an
/// even higher duty that spins up faster.
const KICK_MEASUREMENT_TRUE_DUTY: Duty = 1;

/// Measures how long the dispatcher must hold its worst-case kick duty before
/// the fan settles into a stable RPM band. The result is bucketed up to the
/// next multiple of the device poll period, plus one period of safety, so
/// identical-model fans land on the same `kick_duration` regardless of
/// cache-tick alignment.
///
/// `kick_boost_override` is forced on so the measurement mirrors the largest
/// kick the dispatcher will write.
///
/// Stability uses the relaxed mid-sweep tolerance: the measurement only needs
/// the fan past its spin-up transient, and firmware-kick fans dither 20-30 RPM
/// at the kick duty, which the tight tolerance would turn into an inflated
/// time-to-stable for no dispatch benefit.
async fn measure_settled_kick_duration<H>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    cancellation: &CancellationToken,
    sweep_data: &SweepData,
    scalars: DerivedScalars,
) -> Result<u32, DiagnosisFailure>
where
    H: DiagnosisHost + ?Sized,
{
    if cancellation.is_cancelled() {
        return Err(DiagnosisFailure::Cancelled);
    }
    let (up, down, down_stable) = sweep_data;
    let mut provisional = build_calibration(
        up.clone(),
        down.clone(),
        down_stable,
        Some(scalars),
        settings.kick_duration_default_ms,
    );
    provisional.kick_boost_override = Some(true);
    let Some(mapped) = provisional.true_to_device(KICK_MEASUREMENT_TRUE_DUTY) else {
        return Ok(settings.kick_duration_default_ms);
    };

    // Cold-start from rest, mirroring the dispatcher's Off->Kicking entry.
    host.write_raw_duty(device_uid, channel_name, 0)
        .await
        .map_err(|err| DiagnosisFailure::WriteFailed(err.to_string()))?;
    host.sleep_millis(settings.kick_duration_default_ms).await;
    host.write_raw_duty(device_uid, channel_name, mapped.kick)
        .await
        .map_err(|err| DiagnosisFailure::WriteFailed(err.to_string()))?;

    let cap_ms = host.step_settle_cap_ms(device_uid);
    let poll_period_ms = host.poll_period_ms(device_uid).max(1);
    let mut waited_ms: u32 = 0;
    let mut last_seen_ts = host.latest_status_timestamp_ms(device_uid).await;
    let mut window = SettleWindow::new(settings, settings.stability_tolerance_rpm);

    while waited_ms < cap_ms {
        if cancellation.is_cancelled() {
            return Err(DiagnosisFailure::Cancelled);
        }
        let current_ts = host.latest_status_timestamp_ms(device_uid).await;
        if current_ts != last_seen_ts && current_ts.is_some() {
            last_seen_ts = current_ts;
            let rpm = host
                .current_rpm(device_uid, channel_name)
                .await
                .unwrap_or(0);
            // Gated on `start_rpm_min` so "stably at 0 RPM" never satisfies
            // the exit: a broken tach or never-spinning fan must time out at
            // cap_ms instead of returning a tiny duration. Samples below the
            // threshold are not pushed, keeping "not yet spinning" noise out
            // of the window.
            if rpm >= settings.start_rpm_min {
                window.push(rpm);
                if window.is_stable() {
                    let ticks = waited_ms.div_ceil(poll_period_ms).max(1);
                    let bucketed = ticks.saturating_add(1).saturating_mul(poll_period_ms);
                    return Ok(bucketed.clamp(poll_period_ms, cap_ms));
                }
            }
        }
        host.sleep_millis(settings.status_poll_interval_ms).await;
        waited_ms = waited_ms.saturating_add(settings.status_poll_interval_ms);
    }
    // Fan never stabilized within cap_ms: hand the dispatcher the
    // largest plausible kick window so it at least spins up
    // (cap_ms = poll_rate * 16 in production).
    Ok(cap_ms)
}

/// The one duty every working fan starts at, whatever its start
/// threshold.
const TACH_PROBE_DUTY: Duty = 100;
const _: () = assert!(TACH_PROBE_DUTY <= 100);

/// A fan that reports no RPM at full duty cannot be measured at any
/// duty, so the sweep is skipped and the lone probe sample becomes the
/// `NoTachometer` record.
async fn probe_and_sweep<H>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    cancellation: &CancellationToken,
) -> Result<SweepData, DiagnosisFailure>
where
    H: DiagnosisHost + ?Sized,
{
    if tach_responds(host, settings, device_uid, channel_name, cancellation)
        .await?
        .not()
    {
        let probe_sample = DutySample {
            duty: TACH_PROBE_DUTY,
            rpm: 0,
        };
        return Ok((vec![probe_sample], Vec::new(), Vec::new()));
    }
    // 0% baseline: let prior momentum or a pending firmware kick decay.
    // Write failures here are not fatal; perform_sweep surfaces its own.
    let _ = host.write_raw_duty(device_uid, channel_name, 0).await;
    host.sleep_millis(settings.kick_duration_default_ms).await;

    // Resolved once: the floor is a property of the driver, not of the
    // sweep's position in the range.
    let duty_floor = host.duty_floor(device_uid, channel_name).min(100);
    perform_sweep(
        host,
        settings,
        device_uid,
        channel_name,
        cancellation,
        duty_floor,
    )
    .await
}

/// A fan already at `start_rpm_min` proves it with no write. Probing
/// here, not by position in the up-sweep, lets a fan with a high start
/// duty calibrate and reports a disconnected fan after one step.
async fn tach_responds<H>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    cancellation: &CancellationToken,
) -> Result<bool, DiagnosisFailure>
where
    H: DiagnosisHost + ?Sized,
{
    // Each pass of the loop below must consume time to stay bounded.
    assert!(settings.status_poll_interval_ms > 0);
    // A zero cap would drive full duty and give up without one read.
    let cap_ms = host.step_settle_cap_ms(device_uid);
    assert!(cap_ms > 0, "the settle cap must leave time for a read");
    let rpm_before = host
        .current_rpm(device_uid, channel_name)
        .await
        .unwrap_or(0);
    if rpm_before >= settings.start_rpm_min {
        return Ok(true);
    }
    host.write_raw_duty(device_uid, channel_name, TACH_PROBE_DUTY)
        .await
        .map_err(|err| DiagnosisFailure::WriteFailed(err.to_string()))?;

    let mut waited_ms: u32 = 0;
    let mut last_seen_ts = host.latest_status_timestamp_ms(device_uid).await;
    while waited_ms < cap_ms {
        wait_for_fresh_status(
            host,
            settings,
            device_uid,
            cancellation,
            &mut last_seen_ts,
            &mut waited_ms,
            cap_ms,
        )
        .await?;
        let rpm = host
            .current_rpm(device_uid, channel_name)
            .await
            .unwrap_or(0);
        if rpm >= settings.start_rpm_min {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The down-sweep is skipped when the up-curve never crossed `start_rpm_min`
/// (the passthrough + `NoTachometer` path).
async fn perform_sweep<H>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    cancellation: &CancellationToken,
    duty_floor: Duty,
) -> Result<SweepData, DiagnosisFailure>
where
    H: DiagnosisHost + ?Sized,
{
    let up_curve = perform_up_sweep(
        host,
        settings,
        device_uid,
        channel_name,
        cancellation,
        duty_floor,
    )
    .await?;
    let kick_in_duty = up_curve
        .iter()
        .find(|s| s.rpm >= settings.start_rpm_min)
        .map(|s| s.duty);
    let (down_curve, down_stable) = match kick_in_duty {
        Some(duty) => {
            perform_down_sweep(
                host,
                settings,
                device_uid,
                channel_name,
                cancellation,
                duty,
                duty_floor,
            )
            .await?
        }
        None => (Vec::new(), Vec::new()),
    };
    Ok((up_curve, down_curve, down_stable))
}

/// From 0 the sweep jumps straight to `duty_floor`: the band below it is
/// clamped up by the driver, so sampling it would re-measure the floor's
/// operating point a dozen times.
fn next_up_duty(duty: Duty, duty_floor: Duty) -> Option<Duty> {
    if duty >= 100 {
        return None;
    }
    if duty == 0 {
        return Some(duty_floor.clamp(DUTY_STEP_DENSE, 100));
    }
    let step = if duty < UP_SWEEP_DENSE_RANGE_END_DUTY {
        DUTY_STEP_DENSE
    } else {
        DUTY_STEP_SPARSE
    };
    Some(duty.saturating_add(step).min(100))
}

/// Always runs to 100: the tachometer probe has already ruled out an
/// unresponsive fan, and a fan may not start until well past mid-range.
async fn perform_up_sweep<H>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    cancellation: &CancellationToken,
    duty_floor: Duty,
) -> Result<Vec<DutySample>, DiagnosisFailure>
where
    H: DiagnosisHost + ?Sized,
{
    let mut samples = Vec::with_capacity(64);
    let mut duty: Duty = 0;
    let first_non_zero_duty = next_up_duty(0, duty_floor);
    loop {
        assert!(
            samples.len() < MAX_SAMPLES_PER_CURVE,
            "up-sweep sample bound"
        );
        let in_dense = duty < UP_SWEEP_DENSE_RANGE_END_DUTY;
        // On a firmware-kick fan the kick fires when duty leaves 0%, spiking
        // RPM well above the steady-state. The extra post-write sleep lets it
        // decay before settle_and_sample's stability window starts.
        let extra_post_write_settle_ms = if first_non_zero_duty == Some(duty) {
            settings.kick_decay_settle_ms
        } else {
            0
        };
        let (rpm, _was_stable) = sweep_step(
            host,
            settings,
            device_uid,
            channel_name,
            cancellation,
            duty,
            DiagnosisPhase::UpSweep,
            in_dense,
            extra_post_write_settle_ms,
        )
        .await?;
        samples.push(DutySample { duty, rpm });
        let Some(next) = next_up_duty(duty, duty_floor) else {
            break;
        };
        duty = next;
    }
    Ok(samples)
}

/// The walk lands exactly on `duty_floor` before dropping to 0: the floor is
/// the sample that becomes the sustain floor, and the band below it is
/// unreachable.
fn next_down_duty(duty: Duty, zone_top: Duty, duty_floor: Duty) -> Option<Duty> {
    if duty == 0 {
        return None;
    }
    if duty <= duty_floor {
        return Some(0);
    }
    let step = if duty <= zone_top {
        DUTY_STEP_DENSE
    } else {
        DUTY_STEP_SPARSE
    };
    Some(duty.saturating_sub(step).max(duty_floor))
}

/// Unstable samples mark firmware-kick oscillation; the
/// sustain floor must sit above them (see `derive_min_stable_duty`).
async fn perform_down_sweep<H>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    cancellation: &CancellationToken,
    kick_in_duty: Duty,
    duty_floor: Duty,
) -> Result<(Vec<DutySample>, Vec<bool>), DiagnosisFailure>
where
    H: DiagnosisHost + ?Sized,
{
    let mut sample_pairs: Vec<(DutySample, bool)> = Vec::with_capacity(64);
    let zone_top = kick_in_duty
        .saturating_add(KICK_ZONE_BUFFER_PERCENT)
        .min(100);
    let mut duty: Duty = 100;
    loop {
        assert!(
            sample_pairs.len() < MAX_SAMPLES_PER_CURVE,
            "down-sweep sample bound"
        );
        let in_dense = duty <= zone_top;
        let (rpm, was_stable) = sweep_step(
            host,
            settings,
            device_uid,
            channel_name,
            cancellation,
            duty,
            DiagnosisPhase::DownSweep,
            in_dense,
            0,
        )
        .await?;
        sample_pairs.push((DutySample { duty, rpm }, was_stable));
        let Some(next) = next_down_duty(duty, zone_top, duty_floor) else {
            break;
        };
        duty = next;
    }
    sample_pairs.sort_by_key(|(s, _)| s.duty);
    Ok(sample_pairs.into_iter().unzip())
}

async fn sweep_step<H>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    cancellation: &CancellationToken,
    duty: Duty,
    phase: DiagnosisPhase,
    in_dense: bool,
    extra_post_write_settle_ms: u32,
) -> Result<(RPM, bool), DiagnosisFailure>
where
    H: DiagnosisHost + ?Sized,
{
    if cancellation.is_cancelled() {
        return Err(DiagnosisFailure::Cancelled);
    }
    // The settle loop compares against the pre-write RPM to confirm a fresh
    // post-write read landed: the value must change, not just the status
    // timestamp.
    let pre_write_rpm = host
        .current_rpm(device_uid, channel_name)
        .await
        .unwrap_or(0);
    host.write_raw_duty(device_uid, channel_name, duty)
        .await
        .map_err(|err| DiagnosisFailure::WriteFailed(err.to_string()))?;
    if extra_post_write_settle_ms > 0 {
        host.sleep_millis(extra_post_write_settle_ms).await;
    }

    // Dense (2%) regions need tighter stabilization than the middle of the
    // range: ramp-up from rest and the kick-in zone on the down-sweep. The
    // saturation tail gets the same tight tolerance.
    let is_extreme = in_dense || duty >= settings.saturation_extreme_duty_min;
    let abs_tolerance_rpm = if is_extreme {
        settings.stability_tolerance_rpm_extremes
    } else {
        settings.stability_tolerance_rpm
    };

    let (rpm, was_stable) = match settle_and_sample(
        host,
        settings,
        device_uid,
        channel_name,
        cancellation,
        pre_write_rpm,
        abs_tolerance_rpm,
    )
    .await
    {
        Ok(pair) => pair,
        Err(failure @ DiagnosisFailure::TempAbortedAt { .. }) => {
            let _ = host.write_raw_duty(device_uid, channel_name, 0).await;
            return Err(failure);
        }
        Err(err) => return Err(err),
    };

    host.emit_progress(DiagnosisProgress {
        device_uid: device_uid.clone(),
        channel_name: channel_name.to_string(),
        phase,
        percent: progress_percent(phase, duty),
        current_duty: Some(duty),
        current_rpm: Some(rpm),
    });
    Ok((rpm, was_stable))
}

async fn settle_and_sample<H: DiagnosisHost + ?Sized>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    cancellation: &CancellationToken,
    pre_write_rpm: RPM,
    abs_tolerance_rpm: RPM,
) -> Result<(RPM, bool), DiagnosisFailure> {
    host.sleep_millis(settings.min_settle_ms).await;
    let cap_ms = host.step_settle_cap_ms(device_uid);
    // Cache-acceptance cap for stuck sensor / stopped-fan / non-controllable.
    let fresh_read_cap_ms = u32::try_from(
        u64::from(cap_ms).saturating_mul(u64::from(settings.fresh_read_cap_percent.min(100))) / 100,
    )
    .unwrap_or(cap_ms);

    let mut waited_ms: u32 = settings.min_settle_ms;
    let mut last_seen_ts = host.latest_status_timestamp_ms(device_uid).await;
    let mut saw_rpm_change = false;
    let mut window = SettleWindow::new(settings, abs_tolerance_rpm);

    loop {
        wait_for_fresh_status(
            host,
            settings,
            device_uid,
            cancellation,
            &mut last_seen_ts,
            &mut waited_ms,
            cap_ms,
        )
        .await?;
        let rpm = sample_with_temp_check(
            host,
            settings,
            device_uid,
            channel_name,
            pre_write_rpm,
            &mut saw_rpm_change,
        )
        .await?;

        // Fresh post-write read proven by an RPM change OR fresh-read cap
        // elapsing (assume the stuck reading is real).
        if saw_rpm_change || waited_ms >= fresh_read_cap_ms {
            window.push(rpm);
            if window.is_settled() {
                return Ok((window.median_rpm(), true));
            }
        }
        if waited_ms >= cap_ms {
            // A fan still creeping here stays stable: `false` marks oscillation
            // and lifts the sustain floor in `derive_min_stable_duty`.
            return Ok((window.median_rpm(), window.is_stable()));
        }
    }
}

async fn sample_with_temp_check<H: DiagnosisHost + ?Sized>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    channel_name: &str,
    pre_write_rpm: RPM,
    saw_rpm_change: &mut bool,
) -> Result<RPM, DiagnosisFailure> {
    let hottest = host.hottest_temp(settings.abort_temp_max_c).await;
    if hottest.celsius >= settings.abort_temp_max_c {
        return Err(DiagnosisFailure::TempAbortedAt {
            observed: hottest.celsius,
            limit: settings.abort_temp_max_c,
            sensor: hottest.sensor,
            others_over_limit: hottest.over_limit_count.saturating_sub(1),
        });
    }
    let rpm = host
        .current_rpm(device_uid, channel_name)
        .await
        .unwrap_or(0);
    if rpm.abs_diff(pre_write_rpm) > settings.steady_noise_max_rpm {
        *saw_rpm_change = true;
    }
    Ok(rpm)
}

async fn wait_for_fresh_status<H: DiagnosisHost + ?Sized>(
    host: &H,
    settings: &DiagnosisSettings,
    device_uid: &UID,
    cancellation: &CancellationToken,
    last_seen_ts: &mut Option<i64>,
    waited_ms: &mut u32,
    cap_ms: u32,
) -> Result<(), DiagnosisFailure> {
    loop {
        if cancellation.is_cancelled() {
            return Err(DiagnosisFailure::Cancelled);
        }
        if *waited_ms >= cap_ms {
            return Ok(());
        }
        let current = host.latest_status_timestamp_ms(device_uid).await;
        if current != *last_seen_ts && current.is_some() {
            *last_seen_ts = current;
            return Ok(());
        }
        host.sleep_millis(settings.status_poll_interval_ms).await;
        *waited_ms = waited_ms.saturating_add(settings.status_poll_interval_ms);
    }
}

/// The latest readings of one step. Creep is judged over all of them, stability and the sampled
/// speed only over the newest `stability_window`.
struct SettleWindow {
    readings: VecDeque<RPM>,
    readings_max: usize,
    stability_window: usize,
    abs_tolerance_rpm: RPM,
    tolerance_percent: u8,
    creep_tolerance_rpm: RPM,
}

impl SettleWindow {
    fn new(settings: &DiagnosisSettings, abs_tolerance_rpm: RPM) -> Self {
        let stability_window = (settings.stability_window as usize).max(1);
        let readings_max = (settings.creep_window as usize).max(stability_window);
        Self {
            readings: VecDeque::with_capacity(readings_max),
            readings_max,
            stability_window,
            abs_tolerance_rpm,
            tolerance_percent: settings.stability_tolerance_percent,
            creep_tolerance_rpm: settings.creep_tolerance_rpm,
        }
    }

    fn push(&mut self, rpm: RPM) {
        if self.readings.len() == self.readings_max {
            self.readings.pop_front();
        }
        self.readings.push_back(rpm);
        debug_assert!(self.readings.len() <= self.readings_max);
    }

    /// The absolute tolerance covers low RPM, where the percent rounds to
    /// almost nothing; the percent covers high RPM.
    fn is_stable(&self) -> bool {
        if self.readings.len() < self.stability_window {
            return false;
        }
        let rpm_max = self.newest().max().unwrap_or(0);
        let rpm_min = self.newest().min().unwrap_or(0);
        // The tolerated share of the fastest reading; `u64` keeps the product from overflowing.
        let percent_tolerance_rpm = (u64::from(rpm_max) * u64::from(self.tolerance_percent) / 100)
            .try_into()
            .unwrap_or(RPM::MAX);
        rpm_max.abs_diff(rpm_min) <= self.abs_tolerance_rpm.max(percent_tolerance_rpm)
    }

    fn is_settled(&self) -> bool {
        if self.readings.len() < self.readings_max {
            return false;
        }
        self.is_stable() && self.is_creeping().not()
    }

    /// Tach noise reverses direction within a few readings; a fan still on its
    /// way to a new speed does not.
    fn is_creeping(&self) -> bool {
        let (Some(&first), Some(&last)) = (self.readings.front(), self.readings.back()) else {
            return false;
        };
        let one_way = self.readings.iter().is_sorted() || self.readings.iter().rev().is_sorted();
        one_way && first.abs_diff(last) > self.creep_tolerance_rpm
    }

    /// 0 for a window without readings.
    fn median_rpm(&self) -> RPM {
        let mut sorted: Vec<RPM> = self.newest().collect();
        sorted.sort_unstable();
        // Half the length is the middle index, the upper one for an even count.
        sorted.get(sorted.len() / 2).copied().unwrap_or(0)
    }

    fn newest(&self) -> impl Iterator<Item = RPM> + '_ {
        // Skips the older readings, which only the creep check covers.
        let older_count = self.readings.len().saturating_sub(self.stability_window);
        self.readings.iter().skip(older_count).copied()
    }
}

/// Duty is the only thing that advances monotonically across a
/// variable-resolution sweep (sample count is data-dependent). The up-sweep
/// maps to percent 0 -> 50, the down-sweep to 50 -> 100.
fn progress_percent(phase: DiagnosisPhase, duty: Duty) -> u8 {
    let duty_u32 = u32::from(duty);
    let percent = match phase {
        DiagnosisPhase::UpSweep => duty_u32 / 2,
        DiagnosisPhase::DownSweep => 50 + (100 - duty_u32) / 2,
        DiagnosisPhase::Preflight => 0,
        DiagnosisPhase::Finalizing => 100,
    };
    u8::try_from(percent.min(100)).unwrap_or(100)
}

#[cfg(test)]
mod tests {
    use super::super::state::FanState;
    use super::*;
    use anyhow::anyhow;
    use std::cell::{Cell, RefCell};

    struct MockHost {
        rpm_for_duty: RefCell<std::collections::HashMap<Duty, RPM>>,
        duty_writes: RefCell<Vec<Duty>>,
        last_written_duty: Cell<Duty>,
        temp: Cell<f64>,
        temp_after_step: Cell<Option<(usize, f64)>>,
        step_counter: Cell<usize>,
        snapshots_taken: RefCell<Vec<ChannelSnapshot>>,
        restores_applied: RefCell<Vec<ChannelSnapshot>>,
        restore_should_fail: Cell<bool>,
        fail_write_at_step: Cell<Option<usize>>,
        progress_events: RefCell<Vec<DiagnosisProgress>>,
        // Auto-advances on each sleep_millis so the settle loop sees a
        // fresh cache refresh per tick without explicit timestamp wiring.
        status_timestamp_ms: Cell<i64>,
        // Sleeps are instant in tests; the cap only gates inner loop count.
        step_cap_ms: Cell<u32>,
        // Returns `stale_rpm` for the next N reads, simulating a cache
        // that has not yet refreshed after a duty write.
        stale_reads_remaining: Cell<usize>,
        stale_rpm: Cell<RPM>,
        // `step_at_manual_control` is the step_counter at call time, so tests can
        // assert manual control was entered before any duty write.
        manual_control_calls: RefCell<Vec<(String, String)>>,
        step_at_manual_control: Cell<Option<usize>>,
        fail_manual_control: Cell<bool>,
        duty_floor: Cell<Duty>,
        unstable_below_duty: Cell<Duty>,
        unstable_swing_rpm: Cell<RPM>,
        read_counter: Cell<usize>,
        // One reading per second since the last duty write; the last one holds.
        rpm_log: RefCell<Vec<RPM>>,
        last_write_ms: Cell<i64>,
        // Cancels the token when the write at this step lands, so a test
        // can cancel during a chosen phase.
        cancel_at_step: RefCell<Option<(usize, CancellationToken)>>,
    }

    impl MockHost {
        fn new() -> Self {
            // step_cap_ms rides out 5+ stale reads: `fresh_read_cap` is 50% of
            // cap, so 2500 ms keeps the stale fallback from firing prematurely.
            Self {
                rpm_for_duty: RefCell::new(std::collections::HashMap::new()),
                duty_writes: RefCell::new(Vec::new()),
                // The channel runs at its snapshotted `Manual(50)` when
                // a diagnosis starts, so a live fan is already spinning.
                last_written_duty: Cell::new(50),
                temp: Cell::new(30.0),
                temp_after_step: Cell::new(None),
                step_counter: Cell::new(0),
                snapshots_taken: RefCell::new(Vec::new()),
                restores_applied: RefCell::new(Vec::new()),
                restore_should_fail: Cell::new(false),
                fail_write_at_step: Cell::new(None),
                progress_events: RefCell::new(Vec::new()),
                status_timestamp_ms: Cell::new(0),
                step_cap_ms: Cell::new(2500),
                stale_reads_remaining: Cell::new(0),
                stale_rpm: Cell::new(0),
                manual_control_calls: RefCell::new(Vec::new()),
                step_at_manual_control: Cell::new(None),
                fail_manual_control: Cell::new(false),
                duty_floor: Cell::new(0),
                unstable_below_duty: Cell::new(0),
                unstable_swing_rpm: Cell::new(0),
                read_counter: Cell::new(0),
                rpm_log: RefCell::new(Vec::new()),
                last_write_ms: Cell::new(0),
                cancel_at_step: RefCell::new(None),
            }
        }

        fn with_stale_reads(self, count: usize, value: RPM) -> Self {
            self.stale_reads_remaining.set(count);
            self.stale_rpm.set(value);
            self
        }

        fn with_smooth_fan(self) -> Self {
            for duty in 0u8..=100 {
                self.rpm_for_duty
                    .borrow_mut()
                    .insert(duty, 20 * u32::from(duty));
            }
            self
        }

        fn with_stepped_fan(self) -> Self {
            for duty in 0u8..=100 {
                let rpm = if duty < 25 {
                    0
                } else if duty < 65 {
                    1000
                } else {
                    2000
                };
                self.rpm_for_duty.borrow_mut().insert(duty, rpm);
            }
            self
        }

        /// RDNA3-style hardware duty clamp: duty 0 is truly off (Zero RPM), and
        /// every non-zero duty below `floor` is driven at `floor`.
        fn with_clamped_fan(self, floor: Duty) -> Self {
            self.duty_floor.set(floor);
            for duty in 0u8..=100 {
                let effective = if duty == 0 { 0 } else { duty.max(floor) };
                self.rpm_for_duty
                    .borrow_mut()
                    .insert(duty, 20 * u32::from(effective));
            }
            self
        }

        /// Reads below `below_duty` swing by `swing_rpm` on alternating calls, so
        /// the settle window never converges and the step returns
        /// `was_stable = false`: the unreliable tach `derive_min_stable_duty`
        /// reads as an oscillating fan.
        fn with_unstable_reads_below(self, below_duty: Duty, swing_rpm: RPM) -> Self {
            self.unstable_below_duty.set(below_duty);
            self.unstable_swing_rpm.set(swing_rpm);
            self
        }

        fn with_high_start_fan(self) -> Self {
            for duty in 0u8..=100 {
                let rpm = if duty < 65 { 0 } else { 20 * u32::from(duty) };
                self.rpm_for_duty.borrow_mut().insert(duty, rpm);
            }
            self
        }

        fn with_dead_fan(self) -> Self {
            for duty in 0u8..=100 {
                self.rpm_for_duty.borrow_mut().insert(duty, 0);
            }
            self
        }
    }

    #[async_trait(?Send)]
    impl DiagnosisHost for MockHost {
        async fn current_rpm(&self, _device_uid: &UID, _channel_name: &str) -> Option<RPM> {
            let remaining = self.stale_reads_remaining.get();
            if remaining > 0 {
                self.stale_reads_remaining.set(remaining - 1);
                return Some(self.stale_rpm.get());
            }
            if let Some(&rpm_last) = self.rpm_log.borrow().last() {
                let elapsed_ms = self.status_timestamp_ms.get() - self.last_write_ms.get();
                // Milliseconds to whole seconds: one log entry per second.
                let index = usize::try_from(elapsed_ms / 1000).unwrap();
                return Some(
                    self.rpm_log
                        .borrow()
                        .get(index)
                        .copied()
                        .unwrap_or(rpm_last),
                );
            }
            let duty = self.last_written_duty.get();
            let base = self.rpm_for_duty.borrow().get(&duty).copied()?;
            let swing = self.unstable_swing_rpm.get();
            if duty >= self.unstable_below_duty.get() || swing == 0 {
                return Some(base);
            }
            let reads = self.read_counter.get().wrapping_add(1);
            self.read_counter.set(reads);
            if reads.is_multiple_of(2) {
                Some(base.saturating_add(swing))
            } else {
                Some(base.saturating_sub(swing))
            }
        }

        async fn latest_status_timestamp_ms(&self, _device_uid: &UID) -> Option<i64> {
            Some(self.status_timestamp_ms.get())
        }

        fn step_settle_cap_ms(&self, _device_uid: &UID) -> u32 {
            self.step_cap_ms.get()
        }

        async fn enter_manual_control(&self, device_uid: &UID, channel_name: &str) -> Result<()> {
            self.step_at_manual_control
                .set(Some(self.step_counter.get()));
            self.manual_control_calls
                .borrow_mut()
                .push((device_uid.clone(), channel_name.to_string()));
            if self.fail_manual_control.get() {
                return Err(anyhow!("simulated manual-control failure"));
            }
            Ok(())
        }

        async fn write_raw_duty(
            &self,
            _device_uid: &UID,
            _channel_name: &str,
            duty: Duty,
        ) -> Result<()> {
            let step = self.step_counter.get();
            self.step_counter.set(step + 1);
            if let Some((cancel_at, token)) = self.cancel_at_step.borrow().as_ref() {
                if step == *cancel_at {
                    token.cancel();
                }
            }
            if let Some(fail_at) = self.fail_write_at_step.get() {
                if step == fail_at {
                    return Err(anyhow!("simulated write failure at step {step}"));
                }
            }
            self.duty_writes.borrow_mut().push(duty);
            self.last_written_duty.set(duty);
            self.last_write_ms.set(self.status_timestamp_ms.get());
            Ok(())
        }

        fn duty_floor(&self, _device_uid: &UID, _channel_name: &str) -> Duty {
            self.duty_floor.get()
        }

        async fn hottest_temp(&self, limit_celsius: f64) -> HottestTemp {
            let celsius = match self.temp_after_step.get() {
                Some((step, override_temp)) if self.step_counter.get() >= step => override_temp,
                _ => self.temp.get(),
            };
            HottestTemp {
                celsius,
                sensor: "mock-device | mock-temp".to_string(),
                over_limit_count: usize::from(celsius >= limit_celsius),
            }
        }

        fn snapshot_channel(&self, device_uid: &UID, channel_name: &str) -> ChannelSnapshot {
            let snapshot = ChannelSnapshot {
                device_uid: device_uid.clone(),
                channel_name: channel_name.to_string(),
                prior_device_duty: None,
            };
            self.snapshots_taken.borrow_mut().push(snapshot.clone());
            snapshot
        }

        async fn restore_setting(&self, snapshot: &ChannelSnapshot) -> Result<()> {
            if self.restore_should_fail.get() {
                return Err(anyhow!("simulated restore failure"));
            }
            self.restores_applied.borrow_mut().push(snapshot.clone());
            Ok(())
        }

        async fn sleep_millis(&self, ms: u32) {
            self.status_timestamp_ms
                .set(self.status_timestamp_ms.get() + i64::from(ms.max(1)));
        }

        fn emit_progress(&self, progress: DiagnosisProgress) {
            self.progress_events.borrow_mut().push(progress);
        }
    }

    fn key(dev: &str, chan: &str) -> ChannelKey {
        (dev.to_string(), chan.to_string())
    }

    #[test]
    fn happy_path_smooth_fan_produces_smooth_calibration() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let result = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("smooth fan diagnoses successfully");

            assert_eq!(result.curve_kind, CurveKind::Smooth);
            assert!(result.rpm_max > 0);
            assert!(store.has(&key("dev-a", "fan1")));
            assert_eq!(host.snapshots_taken.borrow().len(), 1);
            assert_eq!(host.restores_applied.borrow().len(), 1);
            assert!(state.is_under_diagnosis(&key("dev-a", "fan1")).not());
            // step_counter still 0: manual control was entered before any duty
            // write.
            assert_eq!(host.manual_control_calls.borrow().len(), 1);
            assert_eq!(host.step_at_manual_control.get(), Some(0));
        });
    }

    #[test]
    fn manual_control_failure_aborts_before_sweep_and_restores() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            host.fail_manual_control.set(true);
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect_err("manual-control failure aborts diagnosis");

            assert!(matches!(err, DiagnosisFailure::WriteFailed(_)));
            assert!(
                host.duty_writes.borrow().is_empty(),
                "no duty may be written when manual control could not be entered"
            );
            assert!(store.has(&key("dev-a", "fan1")).not());
            assert_eq!(host.restores_applied.borrow().len(), 1);
            assert!(state.is_under_diagnosis(&key("dev-a", "fan1")).not());
        });
    }

    #[test]
    fn stepped_fan_produces_stepped_calibration() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_stepped_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let result = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("stepped fan diagnoses successfully");

            assert_eq!(result.curve_kind, CurveKind::Stepped);
            assert!(store.has(&key("dev-a", "fan1")));
        });
    }

    #[test]
    fn preflight_temp_too_high_short_circuits() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            host.temp.set(80.0);
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect_err("preflight rejects hot system");

            let DiagnosisFailure::PreflightTempTooHigh {
                observed,
                sensor,
                others_over_limit,
                ..
            } = &err
            else {
                panic!("expected PreflightTempTooHigh, got {err:?}");
            };
            assert!((observed - 80.0).abs() < f64::EPSILON);
            assert_eq!(sensor, "mock-device | mock-temp");
            assert_eq!(*others_over_limit, 0);
            assert!(host.duty_writes.borrow().is_empty());
            assert!(host.snapshots_taken.borrow().is_empty());
            assert!(store.has(&key("dev-a", "fan1")).not());
        });
    }

    #[test]
    fn bios_controlled_fan_persists_with_not_controllable_warning() {
        crate::rt::test_runtime(async {
            use crate::calibration::CalibrationWarning;
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new();
            for duty in 0u8..=100 {
                host.rpm_for_duty.borrow_mut().insert(duty, 1200);
            }
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let calibration = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("BIOS-stuck fan persists with warning, not error");

            assert!(
                calibration
                    .warnings
                    .contains(&CalibrationWarning::NotControllable),
                "expected NotControllable, got {:?}",
                calibration.warnings
            );
            assert_eq!(
                calibration.curve_kind,
                CurveKind::Stepped,
                "NotControllable must force passthrough"
            );
        });
    }

    #[test]
    fn unreliable_tach_disables_the_mapping_instead_of_pinning_full_duty() {
        // Regression: when the tach reads unreliably, the down-sweep settle
        // window misses on every step below the top few, so
        // `derive_min_stable_duty` stops its walk near duty 100 and reports that
        // as `min_stable_duty` with no warning. `true_to_device_smooth` clamps
        // kick and sustain to that floor, so the fan ran at ~full duty for every
        // true-duty the user set. Without the gate this fixture produces
        // `Smooth`, no warnings, a stable floor of 90, and `true_to_device`
        // answering 90% at true-duty 1, 30 and 70 alike.
        crate::rt::test_runtime(async {
            use crate::calibration::CalibrationWarning;
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new()
                .with_smooth_fan()
                .with_unstable_reads_below(90, 400);
            let settings = DiagnosisSettings::default();

            let calibration = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                CancellationToken::new(),
            )
            .await
            .expect("an unreliable tach persists with a warning, not an error");

            assert!(
                calibration.min_stable_duty >= 50,
                "precondition: the flaky settle must pin the stable floor high, got {}",
                calibration.min_stable_duty
            );
            assert_eq!(
                calibration.warnings,
                vec![CalibrationWarning::ImplausibleCurve],
                "the implausible model must be the only finding reported"
            );
            assert_eq!(
                calibration.curve_kind,
                CurveKind::Stepped,
                "an implausible model must force passthrough"
            );
            assert!(
                calibration.true_to_device(50).is_none(),
                "passthrough leaves the dispatcher writing the user's duty unchanged"
            );
        });
    }

    #[test]
    fn dead_fan_persists_no_tachometer_warning() {
        crate::rt::test_runtime(async {
            use crate::calibration::CalibrationWarning;
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_dead_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let calibration = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("dead fan persists with warning, not error");

            assert!(
                calibration
                    .warnings
                    .contains(&CalibrationWarning::NoTachometer),
                "expected NoTachometer warning, got {:?}",
                calibration.warnings
            );
            assert_eq!(calibration.curve_kind, CurveKind::Stepped);
            assert!(store.has(&key("dev-a", "fan1")));
            assert_eq!(host.restores_applied.borrow().len(), 1);
            assert!(state.is_under_diagnosis(&key("dev-a", "fan1")).not());
        });
    }

    #[test]
    fn dead_fan_is_reported_from_the_probe_alone() {
        crate::rt::test_runtime(async {
            use crate::calibration::CalibrationWarning;
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_dead_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let calibration = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("dead fan still persists passthrough");

            assert_eq!(*host.duty_writes.borrow(), vec![TACH_PROBE_DUTY]);
            assert_eq!(
                calibration.up_curve,
                vec![DutySample {
                    duty: TACH_PROBE_DUTY,
                    rpm: 0
                }]
            );
            assert!(calibration.down_curve.is_empty());

            assert!(
                calibration
                    .warnings
                    .contains(&CalibrationWarning::NoTachometer),
                "expected NoTachometer warning, got {:?}",
                calibration.warnings
            );
            assert_eq!(calibration.curve_kind, CurveKind::Stepped);
            assert_eq!(calibration.rpm_max, 0);

            assert!(store.has(&key("dev-a", "fan1")));
            assert_eq!(host.restores_applied.borrow().len(), 1);
            assert!(state.is_under_diagnosis(&key("dev-a", "fan1")).not());
        });
    }

    async fn calibrate_high_start_fan(duty_before: Duty) -> (Calibration, Vec<Duty>) {
        let state = FanStateMap::new();
        let store = CalibrationStore::empty();
        let host = MockHost::new().with_high_start_fan();
        host.last_written_duty.set(duty_before);
        let calibration = run_diagnosis(
            &state,
            &store,
            &host,
            &DiagnosisSettings::default(),
            "dev-a".to_string(),
            "fan1".to_string(),
            CancellationToken::new(),
        )
        .await
        .expect("a high start duty is not a failure");
        (calibration, host.duty_writes.take())
    }

    #[test]
    fn stopped_fan_with_high_start_duty_calibrates_after_the_probe() {
        crate::rt::test_runtime(async {
            // Issue 656.
            use crate::calibration::CalibrationWarning;
            let (calibration, duty_writes) = calibrate_high_start_fan(0).await;

            assert_eq!(duty_writes[0], TACH_PROBE_DUTY);
            assert_eq!(duty_writes[1], 0);
            assert_eq!(calibration.min_start_duty, 65);
            assert_eq!(calibration.curve_kind, CurveKind::Smooth);
            assert!(calibration
                .warnings
                .contains(&CalibrationWarning::NoTachometer)
                .not());
        });
    }

    #[test]
    fn spinning_fan_skips_the_full_duty_probe() {
        crate::rt::test_runtime(async {
            let (calibration, duty_writes) = calibrate_high_start_fan(80).await;

            assert_eq!(duty_writes[0], 0);
            assert_eq!(calibration.min_start_duty, 65);
            assert_eq!(calibration.up_curve.last().map(|s| s.duty), Some(100));
        });
    }

    #[test]
    fn probe_holds_full_duty_until_a_slow_fan_reports_rpm() {
        crate::rt::test_runtime(async {
            use crate::calibration::CalibrationWarning;
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            // One stale read for the pre-check, then five fresh statuses
            // taken before the fan has spun up.
            let host = MockHost::new().with_high_start_fan().with_stale_reads(6, 0);
            host.last_written_duty.set(0);

            let calibration = run_diagnosis(
                &state,
                &store,
                &host,
                &DiagnosisSettings::default(),
                "dev-a".to_string(),
                "fan1".to_string(),
                CancellationToken::new(),
            )
            .await
            .expect("a slow start is not a failure");

            assert_eq!(host.stale_reads_remaining.get(), 0);
            assert_eq!(host.duty_writes.borrow()[..2], [TACH_PROBE_DUTY, 0]);
            assert_eq!(calibration.min_start_duty, 65);
            assert!(calibration
                .warnings
                .contains(&CalibrationWarning::NoTachometer)
                .not());
        });
    }

    #[test]
    #[should_panic(expected = "the settle cap must leave time for a read")]
    fn probe_rejects_a_zero_settle_cap() {
        crate::rt::test_runtime(async {
            let host = MockHost::new().with_dead_fan();
            host.step_cap_ms.set(0);

            let _ = run_diagnosis(
                &FanStateMap::new(),
                &CalibrationStore::empty(),
                &host,
                &DiagnosisSettings::default(),
                "dev-a".to_string(),
                "fan1".to_string(),
                CancellationToken::new(),
            )
            .await;
        });
    }

    #[test]
    fn cancel_during_the_probe_is_not_persisted() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            host.last_written_duty.set(0);
            let cancellation = CancellationToken::new();
            *host.cancel_at_step.borrow_mut() = Some((0, cancellation.clone()));

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &DiagnosisSettings::default(),
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect_err("cancellation propagates");

            assert_eq!(err, DiagnosisFailure::Cancelled);
            assert_eq!(*host.duty_writes.borrow(), vec![TACH_PROBE_DUTY]);
            assert_aborted_cleanly(&state, &store, &host);
        });
    }

    #[test]
    fn write_failure_during_the_probe_is_not_persisted() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            host.last_written_duty.set(0);
            host.fail_write_at_step.set(Some(0));

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &DiagnosisSettings::default(),
                "dev-a".to_string(),
                "fan1".to_string(),
                CancellationToken::new(),
            )
            .await
            .expect_err("probe write failure surfaces");

            assert!(matches!(err, DiagnosisFailure::WriteFailed(_)));
            assert_eq!(host.step_counter.get(), 1);
            assert_aborted_cleanly(&state, &store, &host);
        });
    }

    #[test]
    fn temp_abort_mid_sweep_zeros_channel_and_restores_snapshot() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            host.temp_after_step.set(Some((5, 90.0)));
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect_err("abort surfaces on hot temp");

            let DiagnosisFailure::TempAbortedAt {
                observed,
                sensor,
                others_over_limit,
                ..
            } = &err
            else {
                panic!("expected TempAbortedAt, got {err:?}");
            };
            assert!((observed - 90.0).abs() < f64::EPSILON);
            assert_eq!(sensor, "mock-device | mock-temp");
            assert_eq!(*others_over_limit, 0);
            let writes = host.duty_writes.borrow();
            let last_write = *writes.last().expect("at least one write");
            assert_eq!(last_write, 0, "safety write of 0% must be last");
            assert!(store.has(&key("dev-a", "fan1")).not());
            assert_eq!(host.restores_applied.borrow().len(), 1);
            assert!(state.is_under_diagnosis(&key("dev-a", "fan1")).not());
        });
    }

    #[test]
    fn cancellation_short_circuits_and_restores_snapshot() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();
            cancellation.cancel();

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect_err("cancellation propagates");

            assert_eq!(err, DiagnosisFailure::Cancelled);
            assert_eq!(host.restores_applied.borrow().len(), 1);
            assert!(state.is_under_diagnosis(&key("dev-a", "fan1")).not());
        });
    }

    /// Step index of the kick duty write: the last write of a clean run.
    async fn kick_write_step(settings: &DiagnosisSettings) -> usize {
        let clean_host = MockHost::new().with_smooth_fan();
        run_diagnosis(
            &FanStateMap::new(),
            &CalibrationStore::empty(),
            &clean_host,
            settings,
            "dev-a".to_string(),
            "fan1".to_string(),
            CancellationToken::new(),
        )
        .await
        .expect("smooth fan diagnoses successfully");
        clean_host.step_counter.get() - 1
    }

    fn assert_aborted_cleanly(state: &FanStateMap, store: &CalibrationStore, host: &MockHost) {
        assert!(store.has(&key("dev-a", "fan1")).not());
        assert_eq!(host.restores_applied.borrow().len(), 1);
        assert!(state.is_under_diagnosis(&key("dev-a", "fan1")).not());
    }

    #[test]
    fn cancel_during_kick_measurement_is_not_persisted() {
        crate::rt::test_runtime(async {
            let settings = DiagnosisSettings::default();
            let kick_write_step = kick_write_step(&settings).await;

            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            let cancellation = CancellationToken::new();
            *host.cancel_at_step.borrow_mut() = Some((kick_write_step, cancellation.clone()));

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect_err("cancellation propagates");

            assert_eq!(err, DiagnosisFailure::Cancelled);
            assert_eq!(host.step_counter.get(), kick_write_step + 1);
            assert_aborted_cleanly(&state, &store, &host);
        });
    }

    #[test]
    fn write_failure_during_kick_measurement_is_not_persisted() {
        crate::rt::test_runtime(async {
            let settings = DiagnosisSettings::default();
            let kick_write_step = kick_write_step(&settings).await;

            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            host.fail_write_at_step.set(Some(kick_write_step));

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                CancellationToken::new(),
            )
            .await
            .expect_err("kick write failure surfaces");

            assert!(matches!(err, DiagnosisFailure::WriteFailed(_)));
            assert_eq!(host.step_counter.get(), kick_write_step + 1);
            assert_aborted_cleanly(&state, &store, &host);
        });
    }

    #[test]
    fn write_failure_during_sweep_surfaces_as_write_failed() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            host.fail_write_at_step.set(Some(3));
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect_err("write failure surfaces");

            assert!(matches!(err, DiagnosisFailure::WriteFailed(_)));
            assert!(store.has(&key("dev-a", "fan1")).not());
        });
    }

    #[test]
    fn restore_failure_surfaces_after_persistence() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            host.restore_should_fail.set(true);
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect_err("restore failure surfaces");

            assert!(matches!(err, DiagnosisFailure::RestoreFailed(_)));
            assert!(
                store.has(&key("dev-a", "fan1")),
                "calibration persisted even when restore fails"
            );
            assert!(state.is_under_diagnosis(&key("dev-a", "fan1")).not());
        });
    }

    #[test]
    fn under_diagnosis_flag_set_during_sweep() {
        crate::rt::test_runtime(async {
            struct ProbingHost {
                inner: MockHost,
                state_seen_during_writes: RefCell<Vec<bool>>,
                state: Rc<FanStateMap>,
                channel_key: ChannelKey,
            }

            #[async_trait(?Send)]
            impl DiagnosisHost for ProbingHost {
                async fn current_rpm(&self, d: &UID, c: &str) -> Option<RPM> {
                    self.inner.current_rpm(d, c).await
                }
                async fn latest_status_timestamp_ms(&self, d: &UID) -> Option<i64> {
                    self.inner.latest_status_timestamp_ms(d).await
                }
                fn step_settle_cap_ms(&self, d: &UID) -> u32 {
                    self.inner.step_settle_cap_ms(d)
                }
                async fn enter_manual_control(&self, d: &UID, c: &str) -> Result<()> {
                    self.inner.enter_manual_control(d, c).await
                }
                async fn write_raw_duty(&self, d: &UID, c: &str, duty: Duty) -> Result<()> {
                    self.state_seen_during_writes
                        .borrow_mut()
                        .push(self.state.is_under_diagnosis(&self.channel_key));
                    self.inner.write_raw_duty(d, c, duty).await
                }
                async fn hottest_temp(&self, limit_celsius: f64) -> HottestTemp {
                    self.inner.hottest_temp(limit_celsius).await
                }
                fn snapshot_channel(&self, d: &UID, c: &str) -> ChannelSnapshot {
                    self.inner.snapshot_channel(d, c)
                }
                async fn restore_setting(&self, s: &ChannelSnapshot) -> Result<()> {
                    self.inner.restore_setting(s).await
                }
                async fn sleep_millis(&self, m: u32) {
                    self.inner.sleep_millis(m).await;
                }
            }

            let state = Rc::new(FanStateMap::new());
            let store = CalibrationStore::empty();
            let probing_host = ProbingHost {
                inner: MockHost::new().with_smooth_fan(),
                state_seen_during_writes: RefCell::new(Vec::new()),
                state: Rc::clone(&state),
                channel_key: key("dev-a", "fan1"),
            };
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            run_diagnosis(
                &state,
                &store,
                &probing_host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("happy path");

            assert!(
                probing_host
                    .state_seen_during_writes
                    .borrow()
                    .iter()
                    .all(|seen| *seen),
                "under_diagnosis flag must be true on every write"
            );
            assert!(state.is_under_diagnosis(&key("dev-a", "fan1")).not());
        });
    }

    #[test]
    fn progress_events_cover_preflight_sweep_and_finalize() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("happy path");

            let events = host.progress_events.borrow();
            assert!(events.len() >= 3, "at least preflight + sweep + finalize");
            assert_eq!(
                events.first().expect("preflight").phase,
                DiagnosisPhase::Preflight
            );
            assert_eq!(
                events.last().expect("finalize").phase,
                DiagnosisPhase::Finalizing
            );
            assert_eq!(events.last().expect("finalize").percent, 100);
            let up_event_count = events
                .iter()
                .filter(|e| e.phase == DiagnosisPhase::UpSweep)
                .count();
            let down_event_count = events
                .iter()
                .filter(|e| e.phase == DiagnosisPhase::DownSweep)
                .count();
            // The sweep is variable-resolution, so the exact count is not pinned:
            // dense + sparse combined gives ~25-30 per direction.
            assert!(
                up_event_count >= 12,
                "expected at least 12 up-sweep events, got {up_event_count}"
            );
            assert!(
                down_event_count >= 12,
                "expected at least 12 down-sweep events, got {down_event_count}"
            );

            // Regression: the down-sweep once derived percent from its step index
            // and, iterating in reverse, counted DOWN from 100% to ~52%.
            let mut last_percent: u8 = 0;
            for event in events.iter() {
                assert!(
                    event.percent >= last_percent,
                    "progress percent must not decrease: {} then {} (phase {:?})",
                    last_percent,
                    event.percent,
                    event.phase
                );
                last_percent = event.percent;
            }
            let first_down = events
                .iter()
                .find(|e| e.phase == DiagnosisPhase::DownSweep)
                .expect("at least one down-sweep event");
            let last_down = events
                .iter()
                .rev()
                .find(|e| e.phase == DiagnosisPhase::DownSweep)
                .expect("at least one down-sweep event");
            assert!(
                first_down.percent >= 50,
                "down-sweep should start at or above 50%, got {}",
                first_down.percent
            );
            assert_eq!(
                last_down.percent, 100,
                "last down-sweep step should reach 100%"
            );
        });
    }

    #[test]
    fn pre_diagnosis_kicking_state_is_cleared_at_sweep_start() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            state.replace(
                (&key("dev-a", "fan1")).into(),
                crate::calibration::state::ChannelEntry {
                    state: FanState::Kicking { sustain_target: 60 },
                    under_diagnosis: false,
                    commanded_true_duty: None,
                },
            );
            let host = MockHost::new().with_smooth_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("happy path");

            // The sweep ended at 0%, so FanState stays Off.
            let entry = state.entry(&key("dev-a", "fan1"));
            assert_eq!(entry.state, FanState::Off);
            assert!(entry.under_diagnosis.not());
        });
    }

    #[test]
    fn stale_cache_does_not_lock_in_pre_write_value() {
        crate::rt::test_runtime(async {
            // A main-loop read that failed or was coalesced away leaves the
            // pre-write RPM in the cache for several status updates; recording it
            // would bias the calibration curve.
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan().with_stale_reads(5, 800);
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let result = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("smooth fan diagnoses successfully even with stale reads");

            // rpm = 20 * duty, so real samples at duty <= 10 are at most 200; a
            // stale 800 among them means settle did not wait for the cache refresh.
            let first = result
                .up_curve
                .iter()
                .find(|s| s.duty == 0)
                .expect("first sample at duty 0");
            assert_eq!(
            first.rpm, 0,
            "stale 800 must not be recorded at duty 0; settle should wait for the post-write change to 0"
        );
            let max_early_rpm = result
                .up_curve
                .iter()
                .filter(|s| s.duty <= 10)
                .map(|s| s.rpm)
                .max()
                .expect("at least one low-duty sample");
            assert!(
            max_early_rpm < 300,
            "no low-duty sample should carry the stale 800 RPM; max in duty<=10 was {max_early_rpm}"
        );
        });
    }

    const LOG_UP: [RPM; 18] = [
        226, 226, 228, 355, 355, 357, 359, 362, 365, 368, 370, 372, 374, 376, 378, 380, 382, 382,
    ];
    const LOG_DOWN: [RPM; 18] = [
        706, 706, 567, 567, 564, 561, 558, 555, 552, 549, 546, 543, 540, 537, 535, 533, 531, 529,
    ];
    const LOG_DOWN_TO_FLOOR: [RPM; 18] = [
        466, 464, 352, 350, 347, 245, 245, 245, 245, 245, 243, 243, 243, 241, 241, 241, 241, 241,
    ];

    /// The fan still creeps at the 16-poll cap: the steps up and down to 20% are sampled 62 and
    /// 69 RPM short of where they settle.
    const CREEP_LEFT_RPM_MAX: RPM = 75;

    /// Samples one mid-range step at the daemon's default 1 s poll rate.
    async fn sample_logged_step(rpm_log: &[RPM]) -> (RPM, bool, i64) {
        let host = MockHost::new();
        host.rpm_log.replace(rpm_log.to_vec());
        host.step_cap_ms.set(16_000);
        let settings = DiagnosisSettings {
            status_poll_interval_ms: 1000,
            ..DiagnosisSettings::default()
        };
        let (rpm, was_stable) = sweep_step(
            &host,
            &settings,
            &"dev-a".to_string(),
            "fan1",
            &CancellationToken::new(),
            50,
            DiagnosisPhase::UpSweep,
            false,
            0,
        )
        .await
        .expect("the step is sampled");
        (rpm, was_stable, host.status_timestamp_ms.get())
    }

    #[test]
    fn a_slow_fan_is_sampled_after_it_answers_the_step() {
        crate::rt::test_runtime(async {
            // Logged on an Aquacomputer Octo: it ignores a new duty for 2 s, jumps,
            // then creeps for over a minute.
            let steps: [(&str, &[RPM], RPM); 3] = [
                ("10 to 20%", &LOG_UP, 442),
                ("30 to 20%", &LOG_DOWN, 464),
                ("20 to 10%", &LOG_DOWN_TO_FLOOR, 227),
            ];
            for (step, rpm_log, rpm_settled) in steps {
                let (rpm, was_stable, _) = sample_logged_step(rpm_log).await;

                assert!(
                    rpm.abs_diff(rpm_settled) <= CREEP_LEFT_RPM_MAX,
                    "{step}: sampled {rpm}, settles at {rpm_settled}"
                );
                assert!(
                    was_stable,
                    "{step}: a creeping fan is not an oscillating one"
                );
            }
        });
    }

    #[test]
    fn tach_noise_is_not_taken_for_the_answer_to_a_step() {
        crate::rt::test_runtime(async {
            let mut rpm_log = [226, 228].repeat(3);
            rpm_log.push(442);

            let (rpm, _, _) = sample_logged_step(&rpm_log).await;

            assert_eq!(rpm, 442);
        });
    }

    #[test]
    fn a_steady_fan_with_a_noisy_tach_is_not_held_to_the_cap() {
        crate::rt::test_runtime(async {
            let mut rpm_log = vec![300, 500];
            rpm_log.extend([507, 498, 512].repeat(6));

            let (rpm, was_stable, elapsed_ms) = sample_logged_step(&rpm_log).await;

            assert!((498..=512).contains(&rpm), "sampled {rpm}");
            assert!(was_stable);
            assert!(elapsed_ms <= 8000, "took {elapsed_ms} ms");
        });
    }

    #[test]
    fn a_fan_that_keeps_swinging_is_reported_unstable() {
        crate::rt::test_runtime(async {
            let rpm_log = [300, 600].repeat(12);

            let (_, was_stable, _) = sample_logged_step(&rpm_log).await;

            assert!(was_stable.not());
        });
    }

    /// Every other setting at its default.
    fn settle_window(readings: &[RPM], abs_tolerance_rpm: RPM) -> SettleWindow {
        let mut window = SettleWindow::new(&DiagnosisSettings::default(), abs_tolerance_rpm);
        for &rpm in readings {
            window.push(rpm);
        }
        window
    }

    #[test]
    fn is_stable_returns_true_when_window_fits_absolute_tolerance() {
        // The absolute tolerance covers very low RPMs, where the percent
        // tolerance rounds to zero.
        assert!(settle_window(&[100, 125, 115], 30).is_stable());
    }

    #[test]
    fn is_stable_extreme_tolerance_is_stricter() {
        assert!(settle_window(&[100, 125, 115], 15).is_stable().not());
    }

    fn up_sweep_duties(duty_floor: Duty) -> Vec<Duty> {
        let mut duties = vec![0];
        let mut duty = 0;
        while let Some(next) = next_up_duty(duty, duty_floor) {
            duties.push(next);
            duty = next;
        }
        duties
    }

    fn down_sweep_duties(zone_top: Duty, duty_floor: Duty) -> Vec<Duty> {
        let mut duties = vec![100];
        let mut duty = 100;
        while let Some(next) = next_down_duty(duty, zone_top, duty_floor) {
            duties.push(next);
            duty = next;
        }
        duties
    }

    #[test]
    fn duty_floor_zero_reproduces_the_original_sweep_sequences() {
        // Floor 0 covers every device except an RDNA3/4 card with Zero RPM and
        // any driver with an enforced minimum.
        let expected_up: Vec<Duty> = (0u8..=30)
            .step_by(2)
            .chain((35u8..=100).step_by(5))
            .collect();
        assert_eq!(up_sweep_duties(0), expected_up);
        // zone_top 16: a fan kicking in at 6% plus the 10% buffer.
        let expected_down: Vec<Duty> = (20u8..=100)
            .rev()
            .step_by(5)
            .chain([15, 13, 11, 9, 7, 5, 3, 1, 0])
            .collect();
        assert_eq!(down_sweep_duties(16, 0), expected_down);
    }

    #[test]
    fn duty_floor_skips_the_clamped_band() {
        // 15 is a typical RDNA3 FAN_CURVE_SPEED minimum.
        let up = up_sweep_duties(15);
        assert_eq!(&up[..4], &[0, 15, 17, 19]);
        assert!(up.iter().any(|&d| (1..15).contains(&d)).not(), "{up:?}");
        assert_eq!(up.last().copied(), Some(100));
        // zone_top 25: kicking in at the floor plus the 10% buffer.
        let down = down_sweep_duties(25, 15);
        assert_eq!(&down[down.len() - 4..], &[19, 17, 15, 0]);
        assert!(down.iter().any(|&d| (1..15).contains(&d)).not(), "{down:?}");
    }

    #[test]
    fn clamped_fan_derives_scalars_at_the_floor() {
        crate::rt::test_runtime(async {
            // Without the floor, 7 of the dense up-samples measured the same
            // operating point and the scalars came out at the first dense step
            // (2%) instead of 15%.
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_clamped_fan(15);
            let settings = DiagnosisSettings::default();

            let result = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                CancellationToken::new(),
            )
            .await
            .expect("clamped fan diagnoses");

            let writes = host.duty_writes.borrow().clone();
            assert!(
                writes.iter().any(|&d| (1..15).contains(&d)).not(),
                "clamped band was written: {writes:?}"
            );
            let duties: Vec<Duty> = result.up_curve.iter().map(|s| s.duty).collect();
            assert_eq!(&duties[..2], &[0, 15]);
            assert_eq!(result.min_start_duty, 15);
            assert_eq!(result.min_sustain_duty, 15);
            assert_eq!(result.curve_kind, CurveKind::Smooth);
        });
    }

    #[test]
    fn up_sweep_uses_dense_steps_before_kick_in() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let result = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("smooth fan diagnoses");

            let duties: Vec<Duty> = result.up_curve.iter().map(|s| s.duty).collect();
            for expected in (0u8..=28).step_by(2) {
                assert!(
                    duties.contains(&expected),
                    "dense duty {expected} missing: {duties:?}"
                );
            }
            let post_dense: Vec<Duty> = duties.iter().copied().filter(|&d| d >= 30).collect();
            let consecutive_5_gap = post_dense.windows(2).any(|w| w[1] - w[0] == 5);
            assert!(
                consecutive_5_gap,
                "post-dense samples must include a 5% step: {post_dense:?}"
            );
            assert_eq!(
                result.up_curve[result.up_curve.len() - 1].duty,
                100,
                "up_curve must end at duty 100"
            );
            assert!(
                duties.contains(&47).not(),
                "duty 47 should not be sampled: {duties:?}"
            );
        });
    }

    #[test]
    fn up_sweep_stays_dense_through_firmware_kick_artifact() {
        crate::rt::test_runtime(async {
            // A firmware-kick fan spikes at the first non-zero duty (850 RPM at
            // 2%, then 300 RPM at 4-28%). Switching to sparse steps at that first
            // RPM reading would miss the floor, so the dense range is fixed by
            // duty.
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new();
            {
                let mut map = host.rpm_for_duty.borrow_mut();
                for duty in 0u8..=100 {
                    let rpm = match duty {
                        0 => 0,
                        2 => 850,
                        d if d <= 30 => 300,
                        d => 300 + u32::from(d - 30) * 1700 / 70,
                    };
                    map.insert(duty, rpm);
                }
            }
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let result = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("firmware-kick fan diagnoses");

            let duties: Vec<Duty> = result.up_curve.iter().map(|s| s.duty).collect();
            for expected in (0u8..=28).step_by(2) {
                assert!(
                    duties.contains(&expected),
                    "firmware-kick fan missed dense duty {expected}: {duties:?}"
                );
            }
            let sample_at_2 = result
                .up_curve
                .iter()
                .find(|s| s.duty == 2)
                .expect("duty 2 sample present");
            assert_eq!(
                sample_at_2.rpm, 850,
                "spike at duty 2 must be preserved as-is"
            );
        });
    }

    #[test]
    fn kick_duration_is_measured_and_bounded() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let result = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("smooth fan diagnoses");

            let cap_ms = host.step_cap_ms.get();
            let poll_period = host.poll_period_ms(&"dev-a".to_string());
            assert!(
            result.kick_duration_ms >= poll_period,
            "kick_duration must be at least one poll period, got {} (poll_period={poll_period})",
            result.kick_duration_ms
        );
            assert_eq!(
            result.kick_duration_ms % poll_period,
            0,
            "kick_duration must be a multiple of the poll period for cross-fan consistency, got {} (poll_period={poll_period})",
            result.kick_duration_ms
        );
            assert!(
                result.kick_duration_ms <= cap_ms,
                "kick_duration must not exceed cap_ms ({cap_ms}), got {}",
                result.kick_duration_ms
            );
        });
    }

    #[test]
    fn kick_duration_falls_back_to_default_on_dead_fan() {
        crate::rt::test_runtime(async {
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_dead_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let result = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("dead fan persists passthrough");

            assert_eq!(result.kick_duration_ms, settings.kick_duration_default_ms);
        });
    }

    #[test]
    fn down_sweep_uses_dense_steps_in_kick_in_zone() {
        crate::rt::test_runtime(async {
            // The smooth fixture kicks in at duty 4 on the up-sweep, so
            // zone_top = 14.
            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let host = MockHost::new().with_smooth_fan();
            let settings = DiagnosisSettings::default();
            let cancellation = CancellationToken::new();

            let result = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect("smooth fan diagnoses");

            let duties: Vec<Duty> = result.down_curve.iter().map(|s| s.duty).collect();
            assert!(duties.contains(&0), "down_curve must include 0");
            assert!(duties.contains(&100), "down_curve must include 100");
            assert!(duties.contains(&8), "down_curve missing duty 8: {duties:?}");
            assert!(
                duties.contains(&50),
                "down_curve missing duty 50: {duties:?}"
            );
        });
    }

    #[test]
    fn is_stable_returns_true_when_window_fits_percent_tolerance() {
        // spread = 50; 3% of 2050 = 61, which beats the absolute 30.
        assert!(settle_window(&[2000, 2020, 2050], 30).is_stable());
    }

    #[test]
    fn is_stable_returns_false_when_window_exceeds_tolerance() {
        assert!(settle_window(&[0, 400, 800], 30).is_stable().not());
    }

    #[test]
    fn median_rpm_is_the_middle_of_the_newest_readings() {
        let window = settle_window(&[3000, 3000, 1500, 900, 1200], 30);
        assert_eq!(window.median_rpm(), 1200);
    }

    #[test]
    fn a_window_judges_stability_by_its_newest_readings_and_creep_by_all() {
        // (readings, is stable, is settled)
        let cases: [(&[RPM], bool, bool); 6] = [
            (&[500, 501], false, false),
            (&[500, 501, 500], true, false),
            (&[900, 700, 500, 501, 500], true, true),
            (&[500, 502, 504, 506, 508], true, false),
            (&[500, 501, 502, 503, 504], true, true),
            (&[500, 500, 500, 500, 700], false, false),
        ];
        for (readings, is_stable, is_settled) in cases {
            let window = settle_window(readings, 30);
            assert_eq!(window.is_stable(), is_stable, "{readings:?}");
            assert_eq!(window.is_settled(), is_settled, "{readings:?}");
        }
    }

    #[test]
    fn a_full_window_drops_its_oldest_reading() {
        let window = settle_window(&[100, 500, 501, 500, 501, 500], 30);
        assert_eq!(window.readings, [500, 501, 500, 501, 500]);
    }

    #[test]
    fn cancellation_during_settle_short_circuits_step() {
        crate::rt::test_runtime(async {
            // A single step can wait up to step_settle_cap_ms on slow devices, so
            // cancellation is checked inside the settle loop, not just at step
            // boundaries.
            struct CancellingHost {
                inner: MockHost,
                cancel_on_status_check: Rc<RefCell<Option<CancellationToken>>>,
            }
            #[async_trait(?Send)]
            impl DiagnosisHost for CancellingHost {
                async fn current_rpm(&self, d: &UID, c: &str) -> Option<RPM> {
                    self.inner.current_rpm(d, c).await
                }
                async fn latest_status_timestamp_ms(&self, d: &UID) -> Option<i64> {
                    if let Some(token) = self.cancel_on_status_check.borrow_mut().take() {
                        token.cancel();
                    }
                    self.inner.latest_status_timestamp_ms(d).await
                }
                fn step_settle_cap_ms(&self, d: &UID) -> u32 {
                    self.inner.step_settle_cap_ms(d)
                }
                async fn enter_manual_control(&self, d: &UID, c: &str) -> Result<()> {
                    self.inner.enter_manual_control(d, c).await
                }
                async fn write_raw_duty(&self, d: &UID, c: &str, duty: Duty) -> Result<()> {
                    self.inner.write_raw_duty(d, c, duty).await
                }
                async fn hottest_temp(&self, limit_celsius: f64) -> HottestTemp {
                    self.inner.hottest_temp(limit_celsius).await
                }
                fn snapshot_channel(&self, d: &UID, c: &str) -> ChannelSnapshot {
                    self.inner.snapshot_channel(d, c)
                }
                async fn restore_setting(&self, s: &ChannelSnapshot) -> Result<()> {
                    self.inner.restore_setting(s).await
                }
                async fn sleep_millis(&self, m: u32) {
                    self.inner.sleep_millis(m).await;
                }
            }

            let state = FanStateMap::new();
            let store = CalibrationStore::empty();
            let cancellation = CancellationToken::new();
            let cancel_on_status_check = Rc::new(RefCell::new(Some(cancellation.clone())));
            let inner = MockHost::new().with_smooth_fan();
            inner.step_cap_ms.set(60_000);
            let host = CancellingHost {
                inner,
                cancel_on_status_check,
            };
            let settings = DiagnosisSettings::default();

            let err = run_diagnosis(
                &state,
                &store,
                &host,
                &settings,
                "dev-a".to_string(),
                "fan1".to_string(),
                cancellation,
            )
            .await
            .expect_err("cancellation surfaces");
            assert_eq!(err, DiagnosisFailure::Cancelled);
        });
    }

    use std::rc::Rc;
}

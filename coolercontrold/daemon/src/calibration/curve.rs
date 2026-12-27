// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Smooth curves map; stepped ones return `None` so the dispatcher passes
//! through.

use crate::device::{Duty, SpeedOptions, RPM};
use chrono::{DateTime, Local};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Sparse duty step (post kick-in on up-sweep, outside kick-zone on down).
pub const DUTY_STEP_SPARSE: u8 = 5;

/// Dense duty step (ramp from rest, inside kick-zone). Tighter resolution
/// where the duty-to-RPM gradient is steepest.
pub const DUTY_STEP_DENSE: u8 = 2;

/// Buffer above `min_start_duty` treated as the kick-in zone on the
/// down-sweep. Wide enough to cover hysteresis.
pub const KICK_ZONE_BUFFER_PERCENT: u8 = 10;

/// Up-sweep dense range. Dense (2%) below, sparse (5%) above. Wide
/// enough to capture firmware-floor / firmware-kick fans cleanly; the
/// real start-of-response can sit at ~20-25% on those.
pub const UP_SWEEP_DENSE_RANGE_END_DUTY: Duty = 30;

/// Sample cap enforced at deserialization to guard against pathological data.
pub const MAX_SAMPLES_PER_CURVE: usize = 128;

const RPM_START_THRESHOLD_ABSOLUTE: RPM = 50;
const RPM_START_THRESHOLD_FRACTION_PERCENT: u32 = 5;
const RPM_JITTER_ABSOLUTE: RPM = 50;
const RPM_JITTER_FRACTION_PERCENT: u32 = 3;
/// Duty at which the sweep already treats a fan as saturated (mirrors
/// `DiagnosisSettings::saturation_extreme_duty_min`). Backstops the
/// floor check for a fan whose plateau sits at duty 100, where judging
/// against `max_eff_duty` alone would only fire on a floor of exactly
/// 100.
const SATURATION_TAIL_DUTY: Duty = 90;

/// Consecutive rising gaps that mark a sustained ramp in `classify_curve`
/// (a 5+ sample climb). Distinguishes a hardware floor plus ramp (one
/// long unbroken run) from a multi-plateau staircase (isolated single-gap
/// risers).
const RAMP_MIN_RISING_GAPS: u32 = 4;

/// Cold-start kick targets at least this fraction of the floor-to-max
/// RPM range above `rpm_floor`. Sized to give a momentum-threshold fan
/// a noticeable nudge above sustain (typically 7-18 percentage points
/// of device-duty in practice) without overshooting toward mid-range
/// speeds on every cold start. Sluggish / server-style fans are still
/// backstopped by the `.max(min_start_duty)` / `.max(min_stable_duty)`
/// clamps in `true_to_device_smooth`, which keep the kick at or above
/// the per-fan calibrated start floor regardless of this constant.
const KICK_RPM_BOOST_PERCENT: u32 = 15;

/// A calibrated floor can read high: one fan holds 227 RPM at the duty calibrated to 285, 20% less.
const SUSTAINED_RPM_TOLERANCE_PERCENT: u32 = 25;
const _: () = assert!(SUSTAINED_RPM_TOLERANCE_PERCENT < 100);

/// A (device-duty, RPM) sample. Curves are sorted ascending by `duty`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct DutySample {
    pub duty: Duty,
    pub rpm: RPM,
}

/// The duty/RPM curve and derived scalars for one channel. Always
/// represents a successful diagnosis.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
pub struct Calibration {
    /// Up-sweep samples (duty 0..=100 ascending). Dense in kick-in, sparse above.
    pub up_curve: Vec<DutySample>,

    /// Down-sweep samples. Same shape, dense around the kick-in zone.
    pub down_curve: Vec<DutySample>,

    /// Measured time from writing `min_start_duty` to RPM crossing the
    /// start floor, plus a 50% safety margin. Used by the dispatcher's
    /// Off -> Kicking -> On hand-off. Bounded by the daemon's poll rate
    /// so values land on second-aligned increments.
    pub kick_duration_ms: u32,

    /// Lowest device-duty that reliably starts the fan from rest.
    pub min_start_duty: Duty,

    /// Lowest device-duty that keeps the fan spinning once started.
    pub min_sustain_duty: Duty,

    /// Lowest device-duty without oscillation. Equals `min_sustain_duty`
    /// on healthy fans; sits above it on firmware-kicked fans that
    /// oscillate just above sustain (dispatcher clamps kick + sustain
    /// to this value).
    pub min_stable_duty: Duty,

    /// "Near plateau" duty (within `jitter` of `rpm_max`). Informational:
    /// `true_to_device(100)` can still write above this on fans that
    /// keep gaining RPM past it.
    pub max_eff_duty: Duty,

    /// Peak RPM observed. Always positive.
    pub rpm_max: RPM,

    pub curve_kind: CurveKind,

    /// Non-fatal reliability findings. Empty for a healthy calibration.
    pub warnings: Vec<CalibrationWarning>,

    /// Diagnoser backfilled `duty: None` history entries with derived
    /// values (channel has no native duty reporting). Clears on delete;
    /// the UI uses it to decide whether to prompt for a chart reload.
    pub was_rpm_only: bool,

    /// User override for the cold-start kick boost. `None` defers to
    /// the heuristic (`needs_kick_boost`); `Some(true)` forces the
    /// boost on; `Some(false)` forces it off.
    pub kick_boost_override: Option<bool>,

    /// User override for the kick-write duration. `None` uses the
    /// calibrated `kick_duration_ms`; `Some(ms)` forces the dispatcher
    /// to hold the kick for `ms` before dropping to sustain. Useful
    /// when a fan needs longer than the measured start-to-spin time to
    /// stabilize at the boosted kick duty.
    pub kick_duration_override_ms: Option<u32>,

    /// User override for the post-kick walk-down. `None` defers to the
    /// default (walk down in small steps from kick to sustain); `Some(true)`
    /// forces the walk on; `Some(false)` jumps from kick straight to
    /// sustain. Skipping the walk is safe on hardware that tolerates an
    /// abrupt drop and removes a visible 1-22 second ramp on every cold
    /// start. Serialized with `#[serde(default)]` so calibrations written
    /// before this field existed deserialize cleanly to `None`.
    #[serde(default)]
    pub walk_after_kick_override: Option<bool>,

    pub timestamp: DateTime<Local>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum CurveKind {
    Smooth,
    Stepped,
}

/// Non-fatal reliability findings. The calibration persists either way;
/// these inform the popover and the completion notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CalibrationWarning {
    /// Tachometer reported 0 RPM throughout: fan disconnected, tach
    /// wire unplugged, or firmware holding the fan off.
    NoTachometer,
    /// Fan spins but does not track duty (RPM span within noise). Most
    /// often BIOS/firmware-controlled. Mapping disabled (forced Stepped).
    NotControllable,
    /// Usable RPM span is small enough that mapping resolution is coarse.
    /// Mapping stays active.
    LimitedRange { rpm_span: RPM, rpm_max: RPM },
    /// Fan never settled above `min_sustain_duty` (cheap firmware-kicked
    /// fan). `min_stable_duty` undefined; dispatcher falls back to
    /// `min_sustain_duty`. The range marks the observed oscillation band.
    Oscillating { lower_duty: Duty, upper_duty: Duty },
    /// Derived model leaves nothing to map: a duty floor high enough that
    /// every duty the map can write is already max speed, or a responsive
    /// region that never rises. Both come from unreliable RPM reads
    /// during the sweep. Mapping disabled (forced Stepped).
    ImplausibleCurve,
}

/// (kick, sustain) device duties from the forward true-duty map.
/// `kick` is the cold-start (Off->Kicking) value, possibly inflated
/// above `sustain` so the fan breaks past its momentum threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedDuty {
    pub kick: Duty,
    pub sustain: Duty,
}

/// Everything one duty write reads from a calibration. Small and `Copy`, so
/// the dispatcher takes it out of the store without cloning the curves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchPlan {
    pub mapped: MappedDuty,
    pub kick_duration_ms: u32,
    /// Whether that kick steps down to sustain or drops in one write.
    pub walk_after_kick: bool,
    /// A slower fan may be coasting to a stop, and sustain alone may not hold it.
    pub sustained_rpm_min: RPM,
}

impl Calibration {
    pub fn true_to_device(&self, true_duty: Duty) -> Option<MappedDuty> {
        if self.curve_kind == CurveKind::Stepped {
            return None;
        }
        Some(self.true_to_device_smooth(true_duty))
    }

    pub fn dispatch_plan(&self, true_duty: Duty) -> Option<DispatchPlan> {
        let mapped = self.true_to_device(true_duty)?;
        Some(DispatchPlan {
            mapped,
            kick_duration_ms: self.kick_duration_ms_effective(),
            walk_after_kick: self.walk_after_kick_enabled(),
            sustained_rpm_min: self.sustained_rpm_min(),
        })
    }

    pub fn kick_boost_active(&self) -> bool {
        self.kick_boost_override
            .unwrap_or_else(|| self.needs_kick_boost())
    }

    pub fn kick_duration_ms_effective(&self) -> u32 {
        self.kick_duration_override_ms
            .unwrap_or(self.kick_duration_ms)
    }

    pub fn walk_after_kick_enabled(&self) -> bool {
        self.walk_after_kick_override.unwrap_or(true)
    }

    /// Healthy fans grow monotonically from `min_start_duty` and need no
    /// inflated kick; firmware-oscillating fans drop by more than jitter
    /// between adjacent up-curve samples and benefit from the boost.
    fn needs_kick_boost(&self) -> bool {
        let above = curve_above(&self.up_curve, self.min_start_duty);
        let jitter = jitter_threshold(self.rpm_max);
        above
            .windows(2)
            .any(|pair| pair[1].rpm + jitter < pair[0].rpm)
    }

    pub fn rpm_to_true_duty(&self, rpm: RPM) -> Option<Duty> {
        if self.curve_kind == CurveKind::Stepped {
            return None;
        }
        Some(self.rpm_to_true_duty_smooth(rpm))
    }

    /// True means the hardware still shows what was commanded, so the status
    /// augmenter can display the commanded value exactly instead of the
    /// midpoint approximation.
    pub fn preimage_contains_true_duty(&self, device_duty: Duty, true_duty: Duty) -> bool {
        if self.curve_kind == CurveKind::Stepped {
            return false;
        }
        let dut = device_duty.min(100);
        let t = true_duty.min(100);
        // Mirror the forward map's special-cases at the saturation ends.
        if t == 0 {
            return dut == 0;
        }
        if dut == 0 {
            return false;
        }
        if t == 100 {
            return dut == 100;
        }
        if dut == 100 {
            return false;
        }
        assert!(self.rpm_max > 0);
        let rpm_floor = self.rpm_floor();
        assert!(self.rpm_max >= rpm_floor);
        let target_rpm = interpolate_rpm(rpm_floor, self.rpm_max, t);
        let down_above = curve_above(&self.down_curve, self.min_sustain_duty);
        let rpm_low = rpm_at_device_duty(down_above, dut);
        let rpm_high = rpm_at_device_duty(down_above, dut + 1).max(rpm_low);
        // Forward `duty_for_rpm` truncates the fractional segment offset,
        // so target_rpm lands at dut iff it falls in [rpm_low, rpm_high).
        target_rpm >= rpm_low && target_rpm < rpm_high
    }

    /// Device-duty maps to the midpoint of its rpm preimage on the down-curve,
    /// then back to true-duty via round-to-nearest. Centering on the midpoint
    /// is slope-aware, so the round trip lands on the commanded integer
    /// true-duty regardless of curve slope.
    pub fn device_to_true_duty(&self, device_duty: Duty) -> Option<Duty> {
        if self.curve_kind == CurveKind::Stepped {
            return None;
        }
        let dut = device_duty.min(100);
        // Mirror the forward `true_duty == 0 -> device 0` special case so
        // an off fan always displays as 0% regardless of where the
        // filtered curve's first sample sits.
        if dut == 0 {
            return Some(0);
        }
        // Mirror the forward `true_duty == 100 -> device 100` special case:
        // full is full regardless of where the down-curve tops out, which
        // sits below `rpm_max` whenever the peak was seen on the up-curve.
        if dut == 100 {
            return Some(100);
        }
        assert!(self.rpm_max > 0);
        // Skip kick-artifact samples below the sustain floor: the
        // firmware-kick dense region has non-monotonic rpms that would
        // otherwise pull `rpm_at_device_duty` to inflated values.
        let down_above = curve_above(&self.down_curve, self.min_sustain_duty);
        let rpm_low = rpm_at_device_duty(down_above, dut);
        let rpm_floor = self.rpm_floor();
        // Under the sustain floor the fan stalls, so the honest inverse is
        // off. Reporting the floor instead would turn a stopped fan into a
        // spinning one. `rpm_to_true_duty` still answers 1 below the floor
        // because a non-zero rpm proves the fan is actually turning.
        if dut < self.min_sustain_duty {
            return Some(0);
        }
        // At the floor: fan at minimum, 1% (distinguished from fan-off).
        if rpm_low <= rpm_floor {
            return Some(1);
        }
        debug_assert!(dut < 100);
        let rpm_high = rpm_at_device_duty(down_above, dut + 1).max(rpm_low);
        let rpm_mid = RPM::midpoint(rpm_low, rpm_high);
        if rpm_mid >= self.rpm_max {
            return Some(100);
        }
        let range = u64::from(self.rpm_max - rpm_floor);
        assert!(range > 0);
        let above = u64::from(rpm_mid - rpm_floor);
        // Round-to-nearest; clamp to 1 so above-floor always displays >=1%.
        let result = ((above * 100 + range / 2) / range).max(1);
        Some(u8::try_from(result.min(100)).unwrap_or(100))
    }

    fn true_to_device_smooth(&self, true_duty: Duty) -> MappedDuty {
        debug_assert_eq!(self.curve_kind, CurveKind::Smooth);
        assert!(self.rpm_max > 0);

        let true_clamped = true_duty.min(100);
        if true_clamped == 0 {
            return MappedDuty {
                kick: 0,
                sustain: 0,
            };
        }
        // Saturation tail: write full device duty rather than chasing
        // `rpm_max`, which may sit at a sample slightly below duty 100
        // due to measurement variance. Fans that actually throttle at
        // saturation are rare and the user can recalibrate; the common
        // case is the user expects 100% to give the fan's full speed.
        if true_clamped == 100 {
            return MappedDuty {
                kick: 100,
                sustain: 100,
            };
        }
        let rpm_floor = self.rpm_floor();
        assert!(self.rpm_max >= rpm_floor);
        let target_rpm = interpolate_rpm(rpm_floor, self.rpm_max, true_clamped);
        // Cold-start kick: when active, target a fraction of the RPM
        // range above the floor so the dispatcher's Off->Kicking write
        // pushes the fan past its static-friction / momentum threshold
        // before the sustain write drops back to `target_rpm`. The
        // dispatcher consumes `mapped.kick` only on Off->Kicking, so
        // this boost is implicitly cold-start only. Gated on
        // `kick_boost_active` so healthy fans don't audibly kick on
        // every cold start.
        let kick_rpm = if self.kick_boost_active() {
            let boost_rpm = (self.rpm_max - rpm_floor).saturating_mul(KICK_RPM_BOOST_PERCENT) / 100;
            let kick_target_rpm = rpm_floor.saturating_add(boost_rpm);
            target_rpm.max(kick_target_rpm)
        } else {
            target_rpm
        };
        // Skip artifact samples below the floor on both curves. Without
        // this, kick spikes in the dense region (e.g., down_curve has
        // rpm 1012 at duty 4) would land as the first sample matching a
        // mid-range target_rpm and drag the lookup to a bogus low duty
        // before the `.max(min_stable_duty)` clamp.
        let up_above = curve_above(&self.up_curve, self.min_start_duty);
        let down_above = curve_above(&self.down_curve, self.min_sustain_duty);
        let kick = duty_for_rpm(up_above, kick_rpm)
            .max(self.min_start_duty)
            .max(self.min_stable_duty);
        let sustain = duty_for_rpm(down_above, target_rpm).max(self.min_stable_duty);
        MappedDuty { kick, sustain }
    }

    /// Ceiling division so the inverse round-trips: setting 98% would
    /// otherwise display as 97% when integer truncation in `duty_for_rpm`
    /// shaves a few RPM off the target. `rpm == 0` is fan-off; any
    /// non-zero rpm at or below the floor is "fan running at minimum"
    /// and maps to 1 so the user can tell a spinning fan from a stopped
    /// one in the display.
    fn rpm_to_true_duty_smooth(&self, rpm: RPM) -> Duty {
        debug_assert_eq!(self.curve_kind, CurveKind::Smooth);
        assert!(self.rpm_max > 0);

        if rpm == 0 {
            return 0;
        }
        let rpm_floor = self.rpm_floor();
        if rpm <= rpm_floor {
            return 1;
        }
        if rpm >= self.rpm_max {
            return 100;
        }
        let range = u64::from(self.rpm_max - rpm_floor);
        assert!(range > 0);
        let above = u64::from(rpm - rpm_floor);
        let result = (above * 100).div_ceil(range);
        u8::try_from(result.min(100)).unwrap_or(100)
    }

    /// Never 0, so a stopped fan is always below it.
    fn sustained_rpm_min(&self) -> RPM {
        // The floor less the tolerance: 285 RPM gives 213.
        let rpm_kept =
            u64::from(self.rpm_floor()) * u64::from(100 - SUSTAINED_RPM_TOLERANCE_PERCENT) / 100;
        u32::try_from(rpm_kept).unwrap_or(RPM::MAX).max(1)
    }

    /// RPM at `min_sustain_duty` on the down-curve: lowest RPM the fan
    /// can hold once spinning. The reverse map uses this (not the
    /// up-curve's higher kick threshold) so hysteretic fans don't get
    /// their legitimate low-duty samples clamped to 0%.
    fn rpm_floor(&self) -> RPM {
        self.down_curve
            .iter()
            .find(|s| s.duty == self.min_sustain_duty)
            .map_or_else(
                || rpm_at_device_duty(&self.down_curve, self.min_sustain_duty),
                |s| s.rpm,
            )
    }
}

fn interpolate_rpm(rpm_floor: RPM, rpm_max: RPM, true_duty: Duty) -> RPM {
    assert!(true_duty > 0);
    assert!(true_duty <= 100);
    assert!(rpm_max >= rpm_floor);

    let range = u64::from(rpm_max - rpm_floor);
    let pct = u64::from(true_duty);
    let offset = (range * pct + 50) / 100;
    rpm_floor + u32::try_from(offset).unwrap_or(u32::MAX - rpm_floor)
}

/// Slice of `curve` at and above `floor`. Strips the kick-artifact
/// zone so the linear scans in `duty_for_rpm` and `rpm_at_device_duty`
/// don't trip on non-monotonic samples below the sustain floor.
fn curve_above(curve: &[DutySample], floor: Duty) -> &[DutySample] {
    let start = curve
        .iter()
        .position(|s| s.duty >= floor)
        .unwrap_or(curve.len());
    &curve[start..]
}

fn duty_for_rpm(curve: &[DutySample], rpm: RPM) -> Duty {
    if curve.is_empty() {
        return 0;
    }
    let Some(idx) = curve.iter().position(|s| s.rpm >= rpm) else {
        return curve[curve.len() - 1].duty;
    };
    if idx == 0 {
        return curve[0].duty;
    }
    let lo = curve[idx - 1];
    let hi = curve[idx];
    if hi.rpm <= lo.rpm || rpm <= lo.rpm {
        return lo.duty;
    }
    let span = hi.duty - lo.duty;
    let numerator = (rpm - lo.rpm) * u32::from(span);
    let denominator = hi.rpm - lo.rpm;
    let frac = numerator / denominator;
    lo.duty + u8::try_from(frac).unwrap_or(span)
}

/// Classifies the up-curve as `Smooth` (mapping applies) or `Stepped`
/// (passthrough). Either of two independent signals marks it Smooth,
/// over the responsive region (samples at/above `min_sustain_duty`):
///
/// 1. Growth dominates: at least half the inter-sample gaps show RPM
///    growth above the jitter tolerance.
/// 2. A sustained ramp: a run of `RAMP_MIN_RISING_GAPS`+ consecutive
///    rising gaps. This rescues hardware-floor devices (pumps): their
///    long flat floor band drags signal 1 below half, but the climb above
///    the floor is a long unbroken run that a genuine multi-plateau
///    staircase (isolated single-gap risers) never produces.
///
/// Jitter scales with step size so dense (2%) gaps are not unfairly
/// penalized vs. sparse (5%) gaps.
pub fn classify_curve(up_curve: &[DutySample], rpm_max: RPM, min_sustain_duty: Duty) -> CurveKind {
    assert!(rpm_max > 0);
    let responsive = curve_above(up_curve, min_sustain_duty);
    if responsive.len() < 2 {
        return CurveKind::Stepped;
    }

    let sparse_jitter = jitter_threshold(rpm_max);
    let mut transitions: u32 = 0;
    let mut longest_run: u32 = 0;
    let mut current_run: u32 = 0;
    for pair in responsive.windows(2) {
        let step = u32::from(pair[1].duty.saturating_sub(pair[0].duty)).max(1);
        let threshold =
            u32::try_from(u64::from(sparse_jitter) * u64::from(step) / u64::from(DUTY_STEP_SPARSE))
                .unwrap_or(sparse_jitter);
        if pair[1].rpm > pair[0].rpm.saturating_add(threshold) {
            transitions += 1;
            current_run += 1;
            longest_run = longest_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    let total_gaps = u32::try_from(responsive.len() - 1).unwrap_or(u32::MAX);
    let growth_dominates = transitions * 2 >= total_gaps;
    let sustained_ramp = longest_run >= RAMP_MIN_RISING_GAPS;
    if growth_dominates || sustained_ramp {
        CurveKind::Smooth
    } else {
        CurveKind::Stepped
    }
}

pub fn start_threshold(rpm_max: RPM) -> RPM {
    let relative_u64 = u64::from(rpm_max) * u64::from(RPM_START_THRESHOLD_FRACTION_PERCENT) / 100;
    let relative = u32::try_from(relative_u64).unwrap_or(u32::MAX);
    relative.max(RPM_START_THRESHOLD_ABSOLUTE)
}

fn jitter_threshold(rpm_max: RPM) -> RPM {
    let relative_u64 = u64::from(rpm_max) * u64::from(RPM_JITTER_FRACTION_PERCENT) / 100;
    let relative = u32::try_from(relative_u64).unwrap_or(u32::MAX);
    relative.max(RPM_JITTER_ABSOLUTE)
}

/// First sample in `curve` (low duty to high) whose `rpm` clears
/// `threshold` AND is not significantly above the minimum of all later
/// samples. A sample well above that minimum is a firmware-kick
/// transient that decays once the fan settles past the dense region.
fn first_monotonic_above_threshold(
    curve: &[DutySample],
    threshold: RPM,
    jitter: RPM,
) -> Option<&DutySample> {
    for (i, sample) in curve.iter().enumerate() {
        if sample.rpm < threshold {
            continue;
        }
        let later_min = curve[i + 1..]
            .iter()
            .map(|s| s.rpm)
            .min()
            .unwrap_or(sample.rpm);
        if sample.rpm <= later_min.saturating_add(jitter) {
            return Some(sample);
        }
    }
    None
}

/// Down-sweep sample with the lowest mean RPM across the matched
/// up-curve and down-curve at the same duty. Both samples must clear
/// `threshold`. A firmware-kick fan oscillates at low duty, so a single
/// down-sample can land on the oscillation valley (artificially low)
/// while the up-sample at the same duty lands on a peak (artificially
/// high). Averaging the two cancels the timing-of-sample bias and
/// identifies the duty where the fan actually sits at its floor.
fn lowest_mean_floor_duty<'a>(
    up_curve: &'a [DutySample],
    down_curve: &'a [DutySample],
    threshold: RPM,
) -> Option<&'a DutySample> {
    let mut best: Option<(&'a DutySample, u32)> = None;
    for down in down_curve {
        if down.rpm < threshold {
            continue;
        }
        // Interpolate rather than require an exact duty match: the two
        // sweeps step on different grids in the dense region, so exact
        // matches can vanish below the sparse step and drag the floor up
        // to it. A coasting down-sample is still rejected here, because
        // the up-curve reads 0 where the fan was actually stopped.
        let up_rpm = rpm_at_device_duty(up_curve, down.duty);
        if up_rpm < threshold {
            continue;
        }
        let mean = u32::midpoint(up_rpm, down.rpm);
        match best {
            None => best = Some((down, mean)),
            Some((_, prev)) if mean < prev => best = Some((down, mean)),
            _ => {}
        }
    }
    best.map(|(s, _)| s)
}

pub fn derive_scalars(
    up_curve: &[DutySample],
    down_curve: &[DutySample],
) -> Option<DerivedScalars> {
    // Take rpm_max from both curves: a delayed RPM sensor often reads
    // slightly higher on the down-sweep near saturation, and the true
    // peak should reflect that.
    let rpm_max = up_curve
        .iter()
        .chain(down_curve.iter())
        .map(|s| s.rpm)
        .max()
        .unwrap_or(0);
    if rpm_max == 0 || up_curve.is_empty() {
        return None;
    }
    let threshold = start_threshold(rpm_max);
    let jitter = jitter_threshold(rpm_max);

    let min_start_duty = first_monotonic_above_threshold(up_curve, threshold, jitter)?.duty;
    // Lowest-mean over both curves: oscillation at low duty makes the
    // raw down-curve minimum unreliable (the sample lands wherever the
    // oscillation cycle is at sample time). The mean cancels that bias.
    let min_sustain_duty =
        lowest_mean_floor_duty(up_curve, down_curve, threshold).map_or(min_start_duty, |s| s.duty);
    let plateau_target = rpm_max.saturating_sub(jitter);
    let max_eff_duty = up_curve
        .iter()
        .find(|s| s.rpm >= plateau_target)
        .map_or_else(|| up_curve[up_curve.len() - 1].duty, |s| s.duty);

    Some(DerivedScalars {
        min_start_duty,
        min_sustain_duty,
        max_eff_duty,
        rpm_max,
    })
}

fn rpm_at_device_duty(curve: &[DutySample], device_duty: Duty) -> RPM {
    if curve.is_empty() {
        return 0;
    }
    if device_duty <= curve[0].duty {
        return curve[0].rpm;
    }
    let last = curve[curve.len() - 1];
    if device_duty >= last.duty {
        return last.rpm;
    }
    let hi_idx = curve
        .iter()
        .position(|s| s.duty > device_duty)
        .unwrap_or(curve.len() - 1);
    let lo = curve[hi_idx - 1];
    let hi = curve[hi_idx];
    let span = u32::from(hi.duty - lo.duty);
    if span == 0 {
        return lo.rpm;
    }
    let frac = u32::from(device_duty - lo.duty);
    let delta = hi.rpm.saturating_sub(lo.rpm);
    lo.rpm + delta * frac / span
}

/// Three disqualifying checks run in order, and the first to fire is the
/// only one reported. The two flatness checks come first because the
/// floor check reads `max_eff_duty`, which is meaningless until the curve
/// is known to rise.
pub fn derive_warnings(
    up_curve: &[DutySample],
    scalars: DerivedScalars,
    min_stable_duty: Duty,
    curve_kind: &mut CurveKind,
) -> Vec<CalibrationWarning> {
    let mut warnings = Vec::new();
    let effective_span = effective_rpm_span(up_curve, scalars);
    let jitter = jitter_threshold(scalars.rpm_max);
    let not_controllable_limit = jitter.saturating_mul(2);
    if effective_span <= not_controllable_limit {
        warnings.push(CalibrationWarning::NotControllable);
        *curve_kind = CurveKind::Stepped;
        // Skip LimitedRange: NotControllable already implies tiny range.
        return warnings;
    }
    // `effective_span` measures against `rpm_max`, the maximum over BOTH
    // sweeps, so a single spurious high sample inflates it past the check
    // above on a curve that is flat or inverted end to end. Re-measure
    // across the responsive region's own endpoints to catch that.
    if responsive_rpm_rise(up_curve, scalars.min_start_duty) <= not_controllable_limit {
        warnings.push(CalibrationWarning::ImplausibleCurve);
        *curve_kind = CurveKind::Stepped;
        return warnings;
    }
    // Last of the three, because it is the only one that needs a curve
    // that demonstrably rises: `max_eff_duty` is the duty at which the fan
    // reaches its plateau, and on a flat curve that is the very first
    // sample, which would make the check fire on every BIOS-driven fan.
    if floor_leaves_no_range(scalars, min_stable_duty) {
        warnings.push(CalibrationWarning::ImplausibleCurve);
        *curve_kind = CurveKind::Stepped;
        return warnings;
    }
    // LimitedRange fires regardless of curve_kind: stepped fans benefit
    // from the explicit "narrow band" cue alongside "mapping disabled".
    let limited_relative = scalars.rpm_max.saturating_mul(25) / 100;
    let limited_limit = limited_relative.max(500);
    if effective_span < limited_limit {
        warnings.push(CalibrationWarning::LimitedRange {
            rpm_span: effective_span,
            rpm_max: scalars.rpm_max,
        });
    }
    warnings
}

/// Smooth-calibrated channels widen the user-facing range to [0, 100]
/// because the mapping absorbs the device's dead zone. Stepped /
/// uncalibrated channels keep their raw limits (passthrough).
pub fn effective_speed_options(
    raw: &SpeedOptions,
    calibration: Option<&Calibration>,
) -> SpeedOptions {
    let mut so = raw.clone();
    if let Some(cal) = calibration {
        if cal.curve_kind == CurveKind::Smooth {
            so.min_duty = 0;
            so.max_duty = 100;
        }
    }
    so
}

/// Only the contiguous stable run down from the top counts: a lone stable
/// sample inside an unstable region is a phase coincidence, and a stopped
/// fan reads noise-stable near 0 RPM, hence the start threshold too.
pub fn derive_min_stable_duty(
    down_curve: &[DutySample],
    down_stable: &[bool],
    rpm_max: RPM,
    min_sustain_duty: Duty,
) -> (Duty, Option<(Duty, Duty)>) {
    assert!(rpm_max > 0);
    assert_eq!(down_curve.len(), down_stable.len());
    if down_curve.is_empty() {
        return (min_sustain_duty, None);
    }
    let threshold_rpm = start_threshold(rpm_max);
    let mut floor: Option<Duty> = None;
    for (sample, &stable) in down_curve.iter().rev().zip(down_stable.iter().rev()) {
        if stable && sample.rpm >= threshold_rpm {
            floor = Some(sample.duty);
            continue;
        }
        break;
    }
    match floor {
        Some(duty) if duty <= min_sustain_duty => (min_sustain_duty, None),
        Some(duty) => (duty, None),
        None => {
            let upper = down_curve.last().map_or(min_sustain_duty, |s| s.duty);
            (min_sustain_duty, Some((min_sustain_duty, upper)))
        }
    }
}

/// RPM span from `min_start_duty` up to peak. Excluding the off-prefix
/// stops a toggle fan from looking like a healthy `0..rpm_max` range.
fn effective_rpm_span(up_curve: &[DutySample], scalars: DerivedScalars) -> RPM {
    let rpm_at_start = up_curve
        .iter()
        .find(|s| s.duty == scalars.min_start_duty)
        .map_or(0, |s| s.rpm);
    scalars.rpm_max.saturating_sub(rpm_at_start)
}

/// Judged against the fan's OWN plateau first, not a fixed number: a
/// server fan or pump that will not hold a steady speed below, say, 60%
/// duty derives a floor there legitimately, and mapping true 0-100% onto
/// device 60-100% is exactly the job. What disqualifies a floor is
/// reaching `max_eff_duty`, where every duty the map can still write
/// already produces `rpm_max`, so the map answers one speed for every
/// request. At a floor of 100 that is literally true.
fn floor_leaves_no_range(scalars: DerivedScalars, min_stable_duty: Duty) -> bool {
    let limit = scalars.max_eff_duty.min(SATURATION_TAIL_DUTY);
    highest_floor_duty(scalars, min_stable_duty) >= limit
}

/// Highest of the three derived duty floors. `true_to_device_smooth`
/// clamps its writes to each of them, so the highest is what actually
/// bounds the forward map from below.
fn highest_floor_duty(scalars: DerivedScalars, min_stable_duty: Duty) -> Duty {
    scalars
        .min_start_duty
        .max(scalars.min_sustain_duty)
        .max(min_stable_duty)
}

/// RPM gained from the bottom to the top of the up-curve's responsive
/// region. Zero when the region falls or holds flat, since the fan is
/// then not tracking duty at all across the range we would map over.
///
/// The last sample is the top of the range: the up-sweep always runs to
/// 100, and the lone probe sample of an unresponsive fan has no
/// `rpm_max`, so `derive_scalars` answers `None` for it and this is
/// never reached with a partial curve.
fn responsive_rpm_rise(up_curve: &[DutySample], min_start_duty: Duty) -> RPM {
    let responsive = curve_above(up_curve, min_start_duty);
    let Some(bottom) = responsive.first() else {
        return 0;
    };
    let top = responsive[responsive.len() - 1];
    top.rpm.saturating_sub(bottom.rpm)
}

/// `max_eff_duty` is informational, not a cap on the mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DerivedScalars {
    pub min_start_duty: Duty,
    pub min_sustain_duty: Duty,
    pub max_eff_duty: Duty,
    pub rpm_max: RPM,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    const TEST_SAMPLE_COUNT: usize = 21;
    const TEST_STEP: u8 = 5;

    fn smooth_curve(rpm_top: RPM) -> Vec<DutySample> {
        let denominator =
            u32::try_from(TEST_SAMPLE_COUNT - 1).expect("TEST_SAMPLE_COUNT - 1 fits in u32");
        (0..TEST_SAMPLE_COUNT)
            .map(|i| {
                let frac = u32::try_from(i).expect("TEST_SAMPLE_COUNT fits in u32");
                let duty = u8::try_from(i).expect("fits in u8") * TEST_STEP;
                DutySample {
                    duty,
                    rpm: (rpm_top * frac) / denominator,
                }
            })
            .collect()
    }

    fn stepped_curve(rpm_top: RPM) -> Vec<DutySample> {
        (0..TEST_SAMPLE_COUNT)
            .map(|i| {
                let duty = u8::try_from(i).expect("fits in u8") * TEST_STEP;
                let rpm = match i {
                    0..=4 => 0,
                    5..=12 => rpm_top / 2,
                    _ => rpm_top,
                };
                DutySample { duty, rpm }
            })
            .collect()
    }

    fn make_smooth_calibration() -> Calibration {
        let rpm_top = 2000;
        let up = smooth_curve(rpm_top);
        let down = smooth_curve(rpm_top);
        let scalars = derive_scalars(&up, &down).expect("smooth curve derives");
        Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 800,
            min_start_duty: scalars.min_start_duty,
            min_sustain_duty: scalars.min_sustain_duty,
            min_stable_duty: scalars.min_sustain_duty,
            max_eff_duty: scalars.max_eff_duty,
            rpm_max: scalars.rpm_max,
            curve_kind: CurveKind::Smooth,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        }
    }

    #[test]
    fn classify_smooth_curve_is_smooth() {
        let curve = smooth_curve(2000);
        let kind = classify_curve(&curve, 2000, 0);
        assert_eq!(kind, CurveKind::Smooth);
    }

    #[test]
    fn classify_stepped_curve_is_stepped() {
        let curve = stepped_curve(2000);
        let kind = classify_curve(&curve, 2000, 0);
        assert_eq!(kind, CurveKind::Stepped);
    }

    #[test]
    fn classify_jittery_smooth_curve_stays_smooth() {
        let mut curve = smooth_curve(2000);
        for (i, sample) in curve.iter_mut().enumerate() {
            if i % 2 == 0 {
                sample.rpm = sample.rpm.saturating_add(30);
            } else {
                sample.rpm = sample.rpm.saturating_sub(30);
            }
        }
        let rpm_max = curve.iter().map(|s| s.rpm).max().unwrap();
        let kind = classify_curve(&curve, rpm_max, 0);
        assert_eq!(kind, CurveKind::Smooth);
    }

    fn pump_hardware_floor_up_curve() -> Vec<DutySample> {
        // Mirrors the user-reported water pump (calibrations.json,
        // device 722fd1e6.../pump): RPM idles around 1100 for 0-30%
        // (pump cannot go below that hardware floor), then climbs
        // smoothly to ~2843 at 100%.
        const SAMPLES: &[(Duty, RPM)] = &[
            (0, 977),
            (2, 988),
            (4, 993),
            (6, 1142),
            (8, 1138),
            (10, 1165),
            (12, 1140),
            (14, 1151),
            (16, 1160),
            (18, 1142),
            (20, 1136),
            (22, 1151),
            (24, 1160),
            (26, 1134),
            (28, 1132),
            (30, 1136),
            (35, 1295),
            (40, 1445),
            (45, 1550),
            (50, 1699),
            (55, 1791),
            (60, 1941),
            (65, 2013),
            (70, 2158),
            (75, 2298),
            (80, 2390),
            (85, 2469),
            (90, 2575),
            (95, 2702),
            (100, 2843),
        ];
        SAMPLES
            .iter()
            .map(|&(duty, rpm)| DutySample { duty, rpm })
            .collect()
    }

    #[test]
    fn classify_hardware_floor_pump_curve_is_smooth() {
        // The pump idles at its hardware floor for the first ~30% of duty.
        // Classifying only the responsive region (at/above `min_sustain_duty`)
        // escapes the flat-band penalty.
        let up = pump_hardware_floor_up_curve();
        let kind = classify_curve(&up, 2843, 20);
        assert_eq!(kind, CurveKind::Smooth);
    }

    #[test]
    fn classify_hardware_floor_pump_smooth_at_real_min_sustain() {
        // The pump's real `min_sustain_duty` is 2%, so the flat floor band 2-30%
        // stays in the responsive region and drags the growth ratio just below
        // half (26 of 28 gaps). The sustained-ramp signal rescues it.
        let up = pump_hardware_floor_up_curve();
        let kind = classify_curve(&up, 2843, 2);
        assert_eq!(kind, CurveKind::Smooth);
    }

    fn pump_high_floor_up_curve() -> Vec<DutySample> {
        // A hardware floor at ~50% duty: the sustained-ramp signal must not be
        // tied to the ~30% floor of the first reported pump.
        const SAMPLES: &[(Duty, RPM)] = &[
            (0, 1470),
            (2, 1485),
            (4, 1495),
            (6, 1500),
            (8, 1490),
            (10, 1505),
            (12, 1495),
            (14, 1500),
            (16, 1510),
            (18, 1490),
            (20, 1500),
            (22, 1505),
            (24, 1495),
            (26, 1500),
            (28, 1488),
            (30, 1500),
            (35, 1505),
            (40, 1495),
            (45, 1500),
            (50, 1502),
            (55, 1650),
            (60, 1790),
            (65, 1910),
            (70, 2060),
            (75, 2190),
            (80, 2320),
            (85, 2455),
            (90, 2585),
            (95, 2705),
            (100, 2825),
        ];
        SAMPLES
            .iter()
            .map(|&(duty, rpm)| DutySample { duty, rpm })
            .collect()
    }

    #[test]
    fn classify_high_floor_pump_is_smooth() {
        let up = pump_high_floor_up_curve();
        let kind = classify_curve(&up, 2825, 2);
        assert_eq!(kind, CurveKind::Smooth);
    }

    #[test]
    fn forward_map_zero_is_zero() {
        let cal = make_smooth_calibration();
        let mapped = cal.true_to_device(0).expect("smooth maps");
        assert_eq!(mapped.kick, 0);
        assert_eq!(mapped.sustain, 0);
    }

    #[test]
    fn forward_map_hundred_writes_full_device_duty() {
        let cal = make_smooth_calibration();
        let mapped = cal.true_to_device(100).expect("smooth maps");
        assert_eq!(
            mapped.sustain, 100,
            "true=100 must drive the full device-duty range, not cap at max_eff_duty"
        );
        assert_eq!(mapped.kick, 100);
    }

    #[test]
    fn forward_map_is_monotonic_in_true_duty() {
        let cal = make_smooth_calibration();
        let mut last_kick = 0;
        let mut last_sustain = 0;
        for t in 0..=100 {
            let mapped = cal.true_to_device(t).expect("smooth maps");
            assert!(
                mapped.kick >= last_kick,
                "kick non-monotonic at true={t}: prev={last_kick} now={}",
                mapped.kick
            );
            assert!(
                mapped.sustain >= last_sustain,
                "sustain non-monotonic at true={t}: prev={last_sustain} now={}",
                mapped.sustain
            );
            last_kick = mapped.kick;
            last_sustain = mapped.sustain;
        }
    }

    fn momentum_threshold_calibration() -> Calibration {
        // 0 RPM below duty 20, then linear from 500 to 2000 at duty 100. The
        // curves are monotonic, so the heuristic would not enable the boost;
        // the override forces it on to isolate the boost math from the gate.
        let mut samples = vec![DutySample { duty: 0, rpm: 0 }];
        for d in (2..=18).step_by(2) {
            samples.push(DutySample { duty: d, rpm: 0 });
        }
        for d in (20..=100).step_by(5) {
            let frac = u32::from(d - 20);
            let rpm = 500 + (1500 * frac) / 80;
            samples.push(DutySample { duty: d, rpm });
        }
        Calibration {
            up_curve: samples.clone(),
            down_curve: samples,
            kick_duration_ms: 1500,
            min_start_duty: 20,
            min_sustain_duty: 20,
            min_stable_duty: 20,
            max_eff_duty: 100,
            rpm_max: 2000,
            curve_kind: CurveKind::Smooth,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: Some(true),
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        }
    }

    #[test]
    fn forward_map_low_true_duty_kicks_above_sustain() {
        // Regression: with min_stable_duty=20, kick == sustain at low true_duty
        // (both clamped to 20), so the Off->Kicking->On window had no kick
        // effect and the fan oscillated around its static-friction threshold.
        let cal = momentum_threshold_calibration();
        for t in 1..=5u8 {
            let mapped = cal.true_to_device(t).expect("smooth maps");
            assert!(
                mapped.kick > mapped.sustain,
                "kick must boost above sustain at true={t}: kick={} sustain={}",
                mapped.kick,
                mapped.sustain
            );
        }
    }

    #[test]
    fn forward_map_high_true_duty_boost_is_noop() {
        // up_curve == down_curve on the fixture, so kick == sustain proves the
        // boost did not shift the kick away from the natural lookup.
        let cal = momentum_threshold_calibration();
        for t in [50u8, 80, 95] {
            let mapped = cal.true_to_device(t).expect("smooth maps");
            assert_eq!(
                mapped.kick, mapped.sustain,
                "boost must be a no-op at true={t}: kick={} sustain={}",
                mapped.kick, mapped.sustain
            );
        }
    }

    fn oscillating_up_curve_calibration() -> Calibration {
        // Models the user-reported oscillating fan (21091c4f.../fan1):
        // up-curve from min_start_duty=16 bounces 778, 851, 889, 760,
        // 823, 878, 939, 1007 -- a clear non-monotonic dip at duty 22.
        let up = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 12, rpm: 0 },
            DutySample { duty: 16, rpm: 778 },
            DutySample { duty: 18, rpm: 851 },
            DutySample { duty: 20, rpm: 889 },
            DutySample { duty: 22, rpm: 760 },
            DutySample { duty: 24, rpm: 823 },
            DutySample { duty: 26, rpm: 878 },
            DutySample { duty: 28, rpm: 939 },
            DutySample {
                duty: 30,
                rpm: 1007,
            },
            DutySample {
                duty: 40,
                rpm: 1342,
            },
            DutySample {
                duty: 60,
                rpm: 2069,
            },
            DutySample {
                duty: 100,
                rpm: 3370,
            },
        ];
        let down = up.clone();
        Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 1425,
            min_start_duty: 16,
            min_sustain_duty: 18,
            min_stable_duty: 18,
            max_eff_duty: 100,
            rpm_max: 3370,
            curve_kind: CurveKind::Smooth,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        }
    }

    #[test]
    fn kick_boost_heuristic_fires_on_up_curve_oscillation() {
        let cal = oscillating_up_curve_calibration();
        assert!(cal.kick_boost_active(), "oscillating fan should auto-boost");
    }

    #[test]
    fn kick_boost_heuristic_silent_on_monotonic_up_curve() {
        let mut cal = momentum_threshold_calibration();
        cal.kick_boost_override = None;
        assert!(
            cal.kick_boost_active().not(),
            "monotonic fan should not auto-boost"
        );
    }

    #[test]
    fn kick_boost_override_some_true_forces_boost_on_monotonic_fan() {
        let mut cal = momentum_threshold_calibration();
        cal.kick_boost_override = Some(true);
        assert!(cal.kick_boost_active());
        let mapped = cal.true_to_device(1).expect("smooth maps");
        assert!(
            mapped.kick > mapped.sustain,
            "forced boost must inflate kick: kick={} sustain={}",
            mapped.kick,
            mapped.sustain
        );
    }

    #[test]
    fn kick_boost_override_some_false_silences_boost_on_oscillating_fan() {
        let mut cal = oscillating_up_curve_calibration();
        cal.kick_boost_override = Some(false);
        assert!(cal.kick_boost_active().not());
        let mapped = cal.true_to_device(1).expect("smooth maps");
        assert_eq!(
            mapped.kick, mapped.sustain,
            "silenced boost must leave kick == sustain on symmetric curves"
        );
    }

    #[test]
    fn kick_duration_uses_calibrated_value_by_default() {
        let mut cal = momentum_threshold_calibration();
        cal.kick_duration_ms = 1425;
        cal.kick_duration_override_ms = None;

        cal.kick_boost_override = Some(true);
        assert_eq!(cal.kick_duration_ms_effective(), 1425);
        cal.kick_boost_override = Some(false);
        assert_eq!(cal.kick_duration_ms_effective(), 1425);
    }

    #[test]
    fn kick_duration_override_forces_user_value() {
        let mut cal = momentum_threshold_calibration();
        cal.kick_duration_ms = 1425;
        cal.kick_duration_override_ms = Some(5000);

        assert_eq!(
            cal.kick_duration_ms_effective(),
            5000,
            "override must replace calibrated duration"
        );
    }

    #[test]
    fn walk_after_kick_enabled_defaults_true() {
        let mut cal = make_smooth_calibration();
        cal.walk_after_kick_override = None;
        assert!(cal.walk_after_kick_enabled());
    }

    #[test]
    fn walk_after_kick_override_some_false_disables_walk() {
        let mut cal = make_smooth_calibration();
        cal.walk_after_kick_override = Some(false);
        assert!(cal.walk_after_kick_enabled().not());
    }

    #[test]
    fn walk_after_kick_override_some_true_forces_walk() {
        // Same resolved value as None, but the explicit state is persisted so
        // the UI can render the user's choice.
        let mut cal = make_smooth_calibration();
        cal.walk_after_kick_override = Some(true);
        assert!(cal.walk_after_kick_enabled());
    }

    #[test]
    fn reverse_map_round_trips_within_tolerance() {
        let cal = make_smooth_calibration();
        for t in (5..=95).step_by(5) {
            let mapped = cal.true_to_device(t).expect("smooth maps");
            let rpm = rpm_at_device_duty(&cal.down_curve, mapped.sustain);
            let recovered = cal.rpm_to_true_duty(rpm).expect("smooth maps");
            assert!(
                recovered.abs_diff(t) <= 3,
                "round-trip drifted: input={t} sustain_duty={} rpm={rpm} recovered={recovered}",
                mapped.sustain
            );
        }
    }

    #[test]
    fn reverse_map_clamps_above_max() {
        let cal = make_smooth_calibration();
        let result = cal
            .rpm_to_true_duty(cal.rpm_max + 5000)
            .expect("smooth maps");
        assert_eq!(result, 100);
    }

    #[test]
    fn reverse_map_clamps_below_floor() {
        let cal = make_smooth_calibration();
        let result = cal.rpm_to_true_duty(0).expect("smooth maps");
        assert_eq!(result, 0);
    }

    #[test]
    fn stepped_calibration_returns_none_from_mapping() {
        let up = stepped_curve(2000);
        let down = stepped_curve(2000);
        let scalars = derive_scalars(&up, &down).expect("derives");
        let cal = Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 800,
            min_start_duty: scalars.min_start_duty,
            min_sustain_duty: scalars.min_sustain_duty,
            min_stable_duty: scalars.min_sustain_duty,
            max_eff_duty: scalars.max_eff_duty,
            rpm_max: scalars.rpm_max,
            curve_kind: CurveKind::Stepped,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        };
        assert!(cal.true_to_device(50).is_none());
        assert!(cal.rpm_to_true_duty(1000).is_none());
        assert!(cal.device_to_true_duty(50).is_none());
    }

    #[test]
    fn device_to_true_duty_zero_maps_to_zero() {
        let cal = make_smooth_calibration();
        assert_eq!(cal.device_to_true_duty(0).expect("smooth maps"), 0);
    }

    #[test]
    fn device_to_true_duty_saturated_returns_full() {
        let cal = make_smooth_calibration();
        let recovered = cal.device_to_true_duty(100).expect("smooth maps");
        assert_eq!(recovered, 100);
    }

    #[test]
    fn device_to_true_duty_hundred_returns_full_when_max_lands_at_lower_duty() {
        // When rpm_max was seen on the up-curve, the down-curve's top sample
        // sits below it, and the midpoint math would hand back less than 100
        // for a fan commanded to full.
        let mut cal = artifact_calibration();
        let len = cal.down_curve.len();
        cal.down_curve[len - 2] = DutySample {
            duty: 95,
            rpm: 1930,
        };
        cal.down_curve[len - 1] = DutySample {
            duty: 100,
            rpm: 1922,
        };
        // Peak seen on the up-sweep, above everything the down-curve holds.
        cal.rpm_max = 1985;
        // Without the pin the midpoint math lands near 98 here.
        assert_eq!(cal.device_to_true_duty(100), Some(100));
    }

    #[test]
    fn device_to_true_duty_under_the_floor_is_off_not_minimum() {
        let cal = artifact_calibration();
        assert!(cal.min_sustain_duty > 1);
        assert_eq!(cal.device_to_true_duty(cal.min_sustain_duty - 1), Some(0));
        assert_eq!(cal.device_to_true_duty(cal.min_sustain_duty), Some(1));
    }

    #[test]
    fn device_to_true_duty_round_trips_within_tolerance() {
        let cal = make_smooth_calibration();
        for t in (5..=95).step_by(5) {
            let mapped = cal.true_to_device(t).expect("smooth maps");
            let recovered = cal
                .device_to_true_duty(mapped.sustain)
                .expect("smooth maps");
            assert!(
                recovered.abs_diff(t) <= 1,
                "round-trip drifted: input={t} sustain_duty={} recovered={recovered}",
                mapped.sustain
            );
        }
    }

    #[test]
    fn derive_warnings_empty_for_healthy_smooth_curve() {
        let up = smooth_curve(2000);
        let down = smooth_curve(2000);
        let scalars = derive_scalars(&up, &down).expect("derives");
        let mut kind = classify_curve(&up, scalars.rpm_max, scalars.min_sustain_duty);
        let warnings = derive_warnings(&up, scalars, scalars.min_sustain_duty, &mut kind);
        assert!(
            warnings.is_empty(),
            "expected no warnings, got {warnings:?}"
        );
        assert_eq!(kind, CurveKind::Smooth);
    }

    #[test]
    fn derive_warnings_flags_not_controllable_when_span_within_jitter() {
        let up: Vec<DutySample> = (0..TEST_SAMPLE_COUNT)
            .map(|i| {
                let duty = u8::try_from(i).expect("fits in u8") * TEST_STEP;
                let rpm = if duty == 0 { 0 } else { 1500 };
                DutySample { duty, rpm }
            })
            .collect();
        let down = up.clone();
        let scalars = derive_scalars(&up, &down).expect("derives");
        let mut kind = CurveKind::Smooth; // pretend classify said smooth
        let warnings = derive_warnings(&up, scalars, scalars.min_sustain_duty, &mut kind);
        assert!(
            warnings.contains(&CalibrationWarning::NotControllable),
            "expected NotControllable in {warnings:?}"
        );
        assert_eq!(
            kind,
            CurveKind::Stepped,
            "NotControllable must force passthrough"
        );
    }

    #[test]
    fn derive_warnings_flags_limited_range_when_span_too_small() {
        let up: Vec<DutySample> = (0..TEST_SAMPLE_COUNT)
            .map(|i| {
                let duty = u8::try_from(i).expect("fits in u8") * TEST_STEP;
                let rpm = if duty == 0 {
                    0
                } else if duty < 50 {
                    600
                } else {
                    900
                };
                DutySample { duty, rpm }
            })
            .collect();
        let down = up.clone();
        let scalars = derive_scalars(&up, &down).expect("derives");
        let mut kind = classify_curve(&up, scalars.rpm_max, scalars.min_sustain_duty);
        let warnings = derive_warnings(&up, scalars, scalars.min_sustain_duty, &mut kind);
        let limited = warnings.iter().find_map(|w| match w {
            CalibrationWarning::LimitedRange { rpm_span, rpm_max } => Some((*rpm_span, *rpm_max)),
            _ => None,
        });
        assert!(limited.is_some(), "expected LimitedRange in {warnings:?}");
        let (span, _) = limited.expect("limited variant");
        assert_eq!(span, 300, "expected 900 - 600 = 300 RPM span, got {span}");
    }

    #[test]
    fn hysteretic_fan_low_true_duty_does_not_clamp_to_zero() {
        // Regression: a hysteretic fan (down_curve[min_start_duty] <
        // up_curve[min_start_duty]) displayed 0% true-duty across the whole
        // 1-5% set range. The shape mirrors the user's fan1 in calibrations.json.
        let up = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 2, rpm: 0 },
            DutySample { duty: 4, rpm: 0 },
            DutySample { duty: 6, rpm: 0 },
            DutySample { duty: 8, rpm: 0 },
            DutySample { duty: 10, rpm: 720 },
            DutySample { duty: 15, rpm: 960 },
            DutySample {
                duty: 20,
                rpm: 1257,
            },
            DutySample {
                duty: 50,
                rpm: 2391,
            },
            DutySample {
                duty: 100,
                rpm: 3518,
            },
        ];
        let down = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 2, rpm: 0 },
            DutySample { duty: 4, rpm: 0 },
            DutySample { duty: 6, rpm: 648 },
            DutySample { duty: 8, rpm: 662 },
            DutySample { duty: 10, rpm: 713 },
            DutySample { duty: 12, rpm: 867 },
            DutySample {
                duty: 20,
                rpm: 1285,
            },
            DutySample {
                duty: 50,
                rpm: 2378,
            },
            DutySample {
                duty: 100,
                rpm: 3517,
            },
        ];
        let cal = Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 1500,
            min_start_duty: 10,
            min_sustain_duty: 6,
            min_stable_duty: 6,
            max_eff_duty: 95,
            rpm_max: 3518,
            curve_kind: CurveKind::Smooth,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        };
        for t in 1..=5u8 {
            let mapped = cal.true_to_device(t).expect("smooth maps");
            assert!(
                mapped.kick >= cal.min_start_duty,
                "kick must clamp to min_start_duty; got {} for true={t}",
                mapped.kick
            );
            let recovered = cal
                .device_to_true_duty(mapped.sustain)
                .expect("smooth maps");
            assert!(
                recovered > 0,
                "true={t} -> sustain={} -> recovered={recovered} must not collapse to 0",
                mapped.sustain
            );
        }
    }

    #[test]
    fn device_to_true_duty_round_trips_via_midpoint_at_high_duty() {
        // Regression for "set 98%, display 97%": `duty_for_rpm` truncates the
        // forward mapping, so the reverse takes the midpoint of the device-duty's
        // rpm preimage and rounds to nearest.
        //
        // 98% true_duty -> ~1962 RPM target -> truncated to duty 93. The midpoint
        // of duty 93's preimage maps back to 98%.
        let mut up = vec![DutySample { duty: 0, rpm: 0 }];
        for d in (5..=100).step_by(5) {
            let rpm = match d {
                90 => 1880,
                95 | 100 => 2000,
                _ => 20 * u32::from(d),
            };
            up.push(DutySample { duty: d, rpm });
        }
        let down = up.clone();
        let scalars = derive_scalars(&up, &down).expect("derives");
        let cal = Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 500,
            min_start_duty: scalars.min_start_duty,
            min_sustain_duty: scalars.min_sustain_duty,
            min_stable_duty: scalars.min_sustain_duty,
            max_eff_duty: scalars.max_eff_duty,
            rpm_max: scalars.rpm_max,
            curve_kind: CurveKind::Smooth,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        };
        let mapped = cal.true_to_device(98).expect("smooth maps");
        let recovered = cal
            .device_to_true_duty(mapped.sustain)
            .expect("smooth maps");
        assert_eq!(
            recovered, 98,
            "98% true must round-trip to 98% display; got {recovered}"
        );
    }

    #[test]
    fn same_true_duty_displays_consistently_across_curves() {
        // Fans on a shared Profile with different curves: forward truncation in
        // `duty_for_rpm` plus ceiling compensation in the reverse landed off by 1
        // on steeper slopes, so displayed duties drifted across fans.
        let make = |samples: Vec<DutySample>| -> Calibration {
            let down = samples.clone();
            let scalars = derive_scalars(&samples, &down).expect("derives");
            Calibration {
                up_curve: samples,
                down_curve: down,
                kick_duration_ms: 800,
                min_start_duty: scalars.min_start_duty,
                min_sustain_duty: scalars.min_sustain_duty,
                min_stable_duty: scalars.min_sustain_duty,
                max_eff_duty: scalars.max_eff_duty,
                rpm_max: scalars.rpm_max,
                curve_kind: CurveKind::Smooth,
                warnings: Vec::new(),
                was_rpm_only: false,
                kick_boost_override: None,
                kick_duration_override_ms: None,
                walk_after_kick_override: None,
                timestamp: Local::now(),
            }
        };
        let to_samples = |pairs: &[(u8, RPM)]| -> Vec<DutySample> {
            pairs
                .iter()
                .map(|&(d, r)| DutySample { duty: d, rpm: r })
                .collect()
        };
        // Gentle slope near 13% (d=10..15 rises at ~20 RPM/duty).
        let gentle = make(to_samples(&[
            (0, 0),
            (5, 100),
            (10, 200),
            (15, 300),
            (20, 400),
            (25, 500),
            (30, 600),
            (40, 800),
            (50, 1000),
            (60, 1200),
            (70, 1400),
            (80, 1600),
            (90, 1800),
            (100, 2000),
        ]));
        // Steep slope near 13% (d=10..15 rises at ~40 RPM/duty).
        let steep = make(to_samples(&[
            (0, 0),
            (5, 100),
            (10, 200),
            (15, 400),
            (20, 500),
            (25, 600),
            (30, 700),
            (40, 900),
            (50, 1100),
            (60, 1300),
            (70, 1500),
            (80, 1700),
            (90, 1900),
            (100, 2000),
        ]));
        let mapped_gentle = gentle.true_to_device(13).expect("smooth maps");
        let mapped_steep = steep.true_to_device(13).expect("smooth maps");
        assert_ne!(
            mapped_gentle.sustain, mapped_steep.sustain,
            "test setup: curves must produce different device duties"
        );
        let displayed_gentle = gentle
            .device_to_true_duty(mapped_gentle.sustain)
            .expect("smooth maps");
        let displayed_steep = steep
            .device_to_true_duty(mapped_steep.sustain)
            .expect("smooth maps");
        assert_eq!(
            displayed_gentle, displayed_steep,
            "same Profile target must display same duty across curves; \
             gentle={displayed_gentle} steep={displayed_steep}"
        );
        assert_eq!(
            displayed_gentle, 13,
            "both curves should round-trip to 13; got {displayed_gentle}"
        );
    }

    #[test]
    fn preimage_contains_true_duty_matches_forward_truncation() {
        let cal = make_smooth_calibration();
        for t in (5..=95).step_by(5) {
            let mapped = cal.true_to_device(t).expect("smooth maps");
            assert!(
                cal.preimage_contains_true_duty(mapped.sustain, t),
                "expected preimage of dut={} to contain t={t}",
                mapped.sustain
            );
        }
        assert!(cal.preimage_contains_true_duty(0, 0));
        assert!(cal.preimage_contains_true_duty(100, 100));
        assert!(cal.preimage_contains_true_duty(0, 50).not());
        assert!(cal.preimage_contains_true_duty(50, 0).not());
        assert!(cal.preimage_contains_true_duty(100, 50).not());
    }

    #[test]
    fn preimage_contains_returns_false_for_stepped() {
        let up = stepped_curve(2000);
        let down = stepped_curve(2000);
        let scalars = derive_scalars(&up, &down).expect("derives");
        let cal = Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 800,
            min_start_duty: scalars.min_start_duty,
            min_sustain_duty: scalars.min_sustain_duty,
            min_stable_duty: scalars.min_sustain_duty,
            max_eff_duty: scalars.max_eff_duty,
            rpm_max: scalars.rpm_max,
            curve_kind: CurveKind::Stepped,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        };
        assert!(cal.preimage_contains_true_duty(50, 50).not());
        assert!(cal.preimage_contains_true_duty(0, 0).not());
    }

    #[test]
    fn rpm_at_device_duty_interpolates_across_variable_spacing() {
        let curve = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 2, rpm: 40 },
            DutySample { duty: 4, rpm: 80 },
            DutySample { duty: 9, rpm: 180 },
            DutySample { duty: 14, rpm: 280 },
            DutySample { duty: 19, rpm: 380 },
            DutySample {
                duty: 100,
                rpm: 2000,
            },
        ];
        // Between 2% samples (at duty 3, mid of 2 and 4): expect 60.
        assert_eq!(rpm_at_device_duty(&curve, 3), 60);
        // Between 5% samples (at duty 11, between 9 and 14 at +2/5 of
        // the way): 180 + (280-180) * 2/5 = 220.
        assert_eq!(rpm_at_device_duty(&curve, 11), 220);
        assert_eq!(rpm_at_device_duty(&curve, 14), 280);
        assert_eq!(rpm_at_device_duty(&curve, 100), 2000);
    }

    #[test]
    fn derive_scalars_finds_the_floor_when_sweep_grids_do_not_align() {
        // Regression: the up-sweep steps on even duties while the
        // down-sweep enters its dense region on odd ones, so the two
        // curves share no low-duty sample. Requiring an exact duty match
        // found nothing below the sparse step and pinned the sustain
        // floor to 30, which made every duty under it unreachable once
        // calibrated. Modelled on a real PSU fan that also coasts: its
        // down-sweep reads a stale 372 rpm all the way to duty 0, which
        // the up-curve must veto since the fan is stopped there.
        let mut up = vec![DutySample { duty: 0, rpm: 0 }];
        for duty in (2..=14).step_by(2) {
            up.push(DutySample { duty, rpm: 0 });
        }
        for (duty, rpm) in [
            (16, 372),
            (18, 400),
            (20, 452),
            (24, 600),
            (28, 684),
            (30, 744),
        ] {
            up.push(DutySample { duty, rpm });
        }
        for duty in (35..=100).step_by(5) {
            let rpm = 744 + u32::from(duty - 30) * 17;
            up.push(DutySample { duty, rpm });
        }
        let mut down = vec![DutySample { duty: 0, rpm: 372 }];
        for duty in (1..=15).step_by(2) {
            // Coast-down: the fan has not actually stopped spinning yet.
            down.push(DutySample { duty, rpm: 372 });
        }
        for (duty, rpm) in [(17, 392), (19, 488), (21, 524), (23, 588), (25, 628)] {
            down.push(DutySample { duty, rpm });
        }
        for duty in (30..=100).step_by(5) {
            let rpm = 760 + u32::from(duty - 30) * 17;
            down.push(DutySample { duty, rpm });
        }
        let shared_low = up
            .iter()
            .filter(|u| u.duty > 0 && u.duty < 30)
            .any(|u| down.iter().any(|d| d.duty == u.duty));
        assert!(
            shared_low.not(),
            "fixture must have no shared low-duty sample"
        );

        let scalars = derive_scalars(&up, &down).expect("derives");
        assert_eq!(scalars.min_start_duty, 16);
        assert!(
            scalars.min_sustain_duty < 20,
            "sustain floor pinned to the sparse grid: {}",
            scalars.min_sustain_duty
        );
    }

    #[test]
    fn derive_scalars_rejects_zero_curve() {
        let zero: Vec<DutySample> = (0..TEST_SAMPLE_COUNT)
            .map(|i| DutySample {
                duty: u8::try_from(i).expect("fits in u8") * TEST_STEP,
                rpm: 0,
            })
            .collect();
        assert!(derive_scalars(&zero, &zero).is_none());
    }

    #[test]
    fn derive_scalars_finds_start_and_plateau() {
        let up = smooth_curve(2000);
        let down = smooth_curve(2000);
        let scalars = derive_scalars(&up, &down).expect("derives");
        assert!(scalars.min_start_duty > 0);
        assert!(scalars.min_start_duty <= 25);
        assert!(scalars.max_eff_duty >= 95);
        assert_eq!(scalars.rpm_max, 2000);
    }

    #[test]
    fn derive_scalars_rejects_kick_artifact_at_low_duty() {
        // min_sustain_duty must land on the first post-artifact sample so the
        // dispatcher's rpm_floor reflects the real floor.
        let up = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 5, rpm: 1130 }, // kick spike
            DutySample { duty: 10, rpm: 290 },
            DutySample { duty: 15, rpm: 290 },
            DutySample { duty: 20, rpm: 400 },
            DutySample { duty: 30, rpm: 700 },
            DutySample {
                duty: 50,
                rpm: 1200,
            },
            DutySample {
                duty: 70,
                rpm: 1600,
            },
            DutySample {
                duty: 100,
                rpm: 2000,
            },
        ];
        let down = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 5, rpm: 1230 }, // kick spike
            DutySample { duty: 10, rpm: 970 }, // kick decay
            DutySample { duty: 15, rpm: 290 },
            DutySample { duty: 20, rpm: 400 },
            DutySample { duty: 30, rpm: 700 },
            DutySample {
                duty: 50,
                rpm: 1200,
            },
            DutySample {
                duty: 70,
                rpm: 1600,
            },
            DutySample {
                duty: 100,
                rpm: 2000,
            },
        ];
        let scalars = derive_scalars(&up, &down).expect("derives");
        assert_eq!(
            scalars.min_start_duty, 10,
            "first up sample without kick spike is duty 10"
        );
        assert_eq!(
            scalars.min_sustain_duty, 15,
            "first down sample without kick spike or decay is duty 15"
        );
        let floor_rpm = down
            .iter()
            .find(|s| s.duty == scalars.min_sustain_duty)
            .expect("min_sustain sample present")
            .rpm;
        assert_eq!(floor_rpm, 290, "rpm_floor must be the real floor, not kick");
    }

    #[test]
    fn derive_scalars_min_sustain_uses_lowest_mean_across_oscillation() {
        // Firmware-kick fan oscillates at duty 4 so the down-sweep
        // happens to catch the valley (270) while the up-sweep catches
        // a higher point (310). The raw "lowest down sample" would pin
        // min_sustain to duty 4, but the fan isn't actually stable
        // there. At duty 6 both curves agree at the true floor, giving
        // the lowest mean and the correct min_sustain_duty.
        let up = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 4, rpm: 310 }, // oscillation peak
            DutySample { duty: 6, rpm: 280 },
            DutySample { duty: 8, rpm: 280 },
            DutySample { duty: 10, rpm: 290 },
            DutySample { duty: 30, rpm: 700 },
            DutySample {
                duty: 100,
                rpm: 2000,
            },
        ];
        let down = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 4, rpm: 270 }, // oscillation valley
            DutySample { duty: 6, rpm: 270 },
            DutySample { duty: 8, rpm: 280 },
            DutySample { duty: 10, rpm: 290 },
            DutySample { duty: 30, rpm: 700 },
            DutySample {
                duty: 100,
                rpm: 2000,
            },
        ];
        let scalars = derive_scalars(&up, &down).expect("derives");
        // Means: duty 4 = 290, duty 6 = 275, duty 8 = 280, duty 10 = 290.
        // Lowest is at duty 6.
        assert_eq!(scalars.min_sustain_duty, 6);
    }

    fn artifact_calibration() -> Calibration {
        // Models the firmware-kick fan from `/etc/coolercontrol/calibrations.json`
        // device e0d1df00: kick artifacts at duty 2 and 4 on both curves,
        // real floor at duty 6, monotonic from there to duty 100.
        let up = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 2, rpm: 1139 },
            DutySample { duty: 4, rpm: 1222 },
            DutySample { duty: 6, rpm: 335 },
            DutySample { duty: 10, rpm: 320 },
            DutySample { duty: 20, rpm: 427 },
            DutySample { duty: 30, rpm: 662 },
            DutySample { duty: 40, rpm: 883 },
            DutySample { duty: 50, rpm: 997 },
            DutySample {
                duty: 70,
                rpm: 1466,
            },
            DutySample {
                duty: 100,
                rpm: 1914,
            },
        ];
        let down = vec![
            DutySample { duty: 0, rpm: 0 },
            DutySample { duty: 2, rpm: 564 },
            DutySample { duty: 4, rpm: 1012 },
            DutySample { duty: 6, rpm: 311 },
            DutySample { duty: 10, rpm: 328 },
            DutySample { duty: 20, rpm: 554 },
            DutySample { duty: 30, rpm: 774 },
            DutySample {
                duty: 40,
                rpm: 1004,
            },
            DutySample {
                duty: 50,
                rpm: 1250,
            },
            DutySample {
                duty: 70,
                rpm: 1581,
            },
            DutySample {
                duty: 100,
                rpm: 1922,
            },
        ];
        Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 1125,
            min_start_duty: 6,
            min_sustain_duty: 6,
            min_stable_duty: 6,
            max_eff_duty: 100,
            rpm_max: 1930,
            curve_kind: CurveKind::Smooth,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        }
    }

    #[test]
    fn true_to_device_skips_low_duty_kick_artifacts() {
        // Without the kick-zone filter, all true_duty values from ~1 to
        // ~43 would map to the same device duty (the min_stable clamp)
        // because duty_for_rpm hits the artifact samples first. With
        // the filter, the lookup escapes the kick zone and the mapping
        // is monotonically increasing across the whole range.
        let cal = artifact_calibration();
        let mut last_sustain: Duty = 0;
        let mut sustains: Vec<Duty> = Vec::new();
        for t in [1u8, 10, 30, 50, 100] {
            let mapped = cal.true_to_device(t).expect("smooth maps");
            sustains.push(mapped.sustain);
            assert!(
                mapped.sustain >= last_sustain,
                "sustain non-monotonic across artifacts at t={t}: \
                 prev={last_sustain} now={} (all: {sustains:?})",
                mapped.sustain
            );
            last_sustain = mapped.sustain;
        }
        assert!(
            sustains[0] > cal.min_sustain_duty,
            "true_duty=1 must map above the floor: got {}",
            sustains[0]
        );
        assert!(
            sustains[0] < 30,
            "true_duty=1 must map near the floor, not mid-range: got {}",
            sustains[0]
        );
        assert!(
            *sustains.last().unwrap() >= 90,
            "true_duty=100 must reach near-100% device duty: got {sustains:?}"
        );
    }

    #[test]
    fn true_to_device_hundred_writes_full_device_duty_when_max_lands_at_lower_duty() {
        // Without the special case, true_duty=100 would map to device 95, where
        // rpm_max sits.
        let mut cal = artifact_calibration();
        // Modify down_curve to put rpm_max at duty 95, slight dip at 100.
        let len = cal.down_curve.len();
        cal.down_curve[len - 2] = DutySample {
            duty: 95,
            rpm: 1930,
        };
        cal.down_curve[len - 1] = DutySample {
            duty: 100,
            rpm: 1922,
        };
        let mapped = cal.true_to_device(100).expect("smooth maps");
        assert_eq!(mapped.sustain, 100);
        assert_eq!(mapped.kick, 100);
    }

    #[test]
    fn rpm_to_true_duty_distinguishes_off_from_running_at_floor() {
        let cal = artifact_calibration();
        assert_eq!(cal.rpm_to_true_duty(0), Some(0));
        // The floor for this cal is down_curve at duty 6 = 311 rpm.
        assert_eq!(cal.rpm_to_true_duty(311), Some(1));
        assert_eq!(cal.rpm_to_true_duty(280), Some(1));
    }

    #[test]
    fn device_to_true_duty_ignores_kick_artifacts_below_floor() {
        let cal = artifact_calibration();
        assert_eq!(cal.device_to_true_duty(0), Some(0));
        assert_eq!(cal.device_to_true_duty(6), Some(1));
        // device_duty 50 has down_curve rpm 1250.
        let mid = cal
            .device_to_true_duty(50)
            .expect("device_to_true_duty maps");
        assert!(
            (50..=70).contains(&mid),
            "device_duty 50 should map to ~58% true-duty, got {mid}"
        );
    }

    #[test]
    fn derive_scalars_takes_rpm_max_from_both_curves() {
        let up = smooth_curve(1900);
        let down: Vec<DutySample> = up
            .iter()
            .map(|s| DutySample {
                duty: s.duty,
                rpm: if s.duty == 100 { 1925 } else { s.rpm },
            })
            .collect();
        let scalars = derive_scalars(&up, &down).expect("derives");
        assert_eq!(scalars.rpm_max, 1925);
    }

    #[test]
    fn jitter_threshold_uses_relative_when_large() {
        // 3% of 10000 is 300, above the absolute floor of 50.
        let t = jitter_threshold(10_000);
        assert_eq!(t, 300);
    }

    #[test]
    fn jitter_threshold_uses_absolute_when_small() {
        // 3% of 500 is 15, below the absolute floor of 50.
        let t = jitter_threshold(500);
        assert_eq!(t, RPM_JITTER_ABSOLUTE);
    }

    #[test]
    fn classify_does_not_panic_on_uniform_curve() {
        let curve: Vec<DutySample> = (0..TEST_SAMPLE_COUNT)
            .map(|i| DutySample {
                duty: u8::try_from(i).expect("fits in u8") * TEST_STEP,
                rpm: 1500,
            })
            .collect();
        let kind = classify_curve(&curve, 1500, 0);
        assert_eq!(kind, CurveKind::Stepped);
    }

    #[test]
    fn smooth_calibration_kick_is_at_or_above_sustain() {
        // The dispatch state machine relies on kick >= sustain. The synthetic
        // up and down curves are identical, so here the two are equal.
        let cal = make_smooth_calibration();
        for t in 1..=100 {
            let mapped = cal.true_to_device(t).expect("smooth maps");
            assert!(
                mapped.kick >= mapped.sustain,
                "expected kick >= sustain at true={t}, got kick={} sustain={}",
                mapped.kick,
                mapped.sustain
            );
        }
    }

    fn down_curve_with_flags(
        per_duty_rpm: &[(Duty, RPM)],
        unstable_duties: &[Duty],
    ) -> (Vec<DutySample>, Vec<bool>) {
        let samples: Vec<DutySample> = per_duty_rpm
            .iter()
            .map(|&(duty, rpm)| DutySample { duty, rpm })
            .collect();
        let flags: Vec<bool> = samples
            .iter()
            .map(|s| unstable_duties.contains(&s.duty).not())
            .collect();
        (samples, flags)
    }

    #[test]
    fn derive_min_stable_duty_all_stable_collapses_to_min_sustain() {
        let samples: Vec<(Duty, RPM)> = (0..=20)
            .map(|i| {
                (
                    u8::try_from(i).unwrap() * 5,
                    100 * u32::try_from(i).unwrap(),
                )
            })
            .collect();
        let (down, stable) = down_curve_with_flags(&samples, &[]);
        let (floor, band) = derive_min_stable_duty(&down, &stable, 2000, 5);
        assert_eq!(floor, 5, "all-stable: floor collapses to min_sustain_duty");
        assert!(band.is_none(), "all-stable: no oscillation band reported");
    }

    #[test]
    fn derive_min_stable_duty_firmware_kick_lifts_floor_above_band() {
        let mut samples: Vec<(Duty, RPM)> = Vec::new();
        for i in 0..=20 {
            samples.push((
                u8::try_from(i).unwrap() * 5,
                100 * u32::try_from(i).unwrap(),
            ));
        }
        let unstable: Vec<Duty> = vec![10, 15, 20, 25];
        let (down, stable) = down_curve_with_flags(&samples, &unstable);
        let (floor, band) = derive_min_stable_duty(&down, &stable, 2000, 5);
        assert_eq!(
            floor, 30,
            "floor lifts to the bottom of the contiguous-stable run"
        );
        assert!(
            band.is_none(),
            "partial-unstable: no Oscillating warning (threshold conveys it)"
        );
    }

    #[test]
    fn derive_min_stable_duty_fully_unstable_falls_back_and_warns() {
        let mut samples: Vec<(Duty, RPM)> = Vec::new();
        for i in 0..=20 {
            samples.push((
                u8::try_from(i).unwrap() * 5,
                100 * u32::try_from(i).unwrap(),
            ));
        }
        let unstable: Vec<Duty> = (5..=100).step_by(5).collect();
        let (down, stable) = down_curve_with_flags(&samples, &unstable);
        let (floor, band) = derive_min_stable_duty(&down, &stable, 2000, 5);
        assert_eq!(
            floor, 5,
            "fully-unstable: floor falls back to min_sustain_duty"
        );
        let (lower, upper) = band.expect("fully-unstable: oscillation band surfaced");
        assert_eq!(lower, 5);
        assert_eq!(upper, 100);
    }

    #[test]
    fn derive_min_stable_duty_ignores_phase_coincidence_stable_island() {
        // A stable sample inside an otherwise-unstable region is a phase
        // coincidence, not a floor: the unstable samples above it break the run.
        let mut samples: Vec<(Duty, RPM)> = Vec::new();
        for i in 0..=20 {
            samples.push((
                u8::try_from(i).unwrap() * 5,
                100 * u32::try_from(i).unwrap(),
            ));
        }
        // 15 is a stable island; 20 and 25 unstable; 30+ stable. The
        // contiguous run from the top stops at 30 (because 25 broke it).
        let unstable: Vec<Duty> = vec![10, 20, 25];
        let (down, stable) = down_curve_with_flags(&samples, &unstable);
        let (floor, band) = derive_min_stable_duty(&down, &stable, 2000, 5);
        assert_eq!(
            floor, 30,
            "phase-coincidence stable at 15 must NOT be chosen; floor is bottom of run above 25"
        );
        assert!(band.is_none());
    }

    #[test]
    fn derive_min_stable_duty_low_rpm_samples_block_floor() {
        // A stopped fan reads noise-stable around 0 RPM, so stability alone
        // must not qualify a sample.
        let mut samples: Vec<(Duty, RPM)> = Vec::new();
        // Fan is below start threshold (50 RPM or 5% of 2000 = 100) for
        // duty 0-15, then climbs. All samples are tagged stable.
        for i in 0..=20 {
            let duty = u8::try_from(i).unwrap() * 5;
            let rpm = if duty < 20 { 30 } else { 100 * u32::from(duty) };
            samples.push((duty, rpm));
        }
        let (down, stable) = down_curve_with_flags(&samples, &[]);
        let (floor, _band) = derive_min_stable_duty(&down, &stable, 2000, 5);
        assert_eq!(
            floor, 20,
            "low-RPM samples (below start_threshold) must not be eligible as the floor"
        );
    }

    #[test]
    fn true_to_device_smooth_clamps_sustain_to_min_stable_duty() {
        let mut cal = make_smooth_calibration();
        cal.min_stable_duty = 40;
        let mapped = cal.true_to_device(1).expect("smooth maps");
        assert!(
            mapped.sustain >= 40,
            "sustain must clamp at min_stable_duty; got {}",
            mapped.sustain
        );
        // Otherwise the post-kick landing would sit above the kick value.
        assert!(
            mapped.kick >= 40,
            "kick must lift to min_stable_duty too; got {}",
            mapped.kick
        );
    }

    #[test]
    fn true_to_device_smooth_zero_still_off_with_clamp() {
        let mut cal = make_smooth_calibration();
        cal.min_stable_duty = 40;
        let mapped = cal.true_to_device(0).expect("smooth maps");
        assert_eq!(mapped.sustain, 0);
        assert_eq!(mapped.kick, 0);
    }

    #[test]
    fn true_to_device_smooth_no_clamp_when_threshold_at_sustain() {
        let cal = make_smooth_calibration();
        let baseline = cal.min_sustain_duty;
        let mut at_default = cal.clone();
        at_default.min_stable_duty = 0;
        let mut at_sustain = cal.clone();
        at_sustain.min_stable_duty = baseline;
        for t in 1..=100 {
            let a = at_default.true_to_device(t).expect("smooth maps");
            let b = at_sustain.true_to_device(t).expect("smooth maps");
            assert_eq!(a.sustain, b.sustain, "no-op clamp mismatch at true={t}");
            assert_eq!(a.kick, b.kick, "no-op clamp mismatch at true={t}");
        }
        let mapped = cal.true_to_device(80).expect("smooth maps");
        assert!(
            mapped.sustain >= baseline,
            "sustain at 80% must remain at or above min_sustain (no regression)"
        );
        let _ = at_default;
        let _ = mapped;
    }

    fn raw_speed_options(min_duty: Duty, max_duty: Duty) -> SpeedOptions {
        SpeedOptions {
            min_duty,
            max_duty,
            fixed_enabled: true,
            extension: None,
        }
    }

    #[test]
    fn effective_speed_options_returns_raw_when_no_calibration() {
        let raw = raw_speed_options(15, 80);
        let out = effective_speed_options(&raw, None);
        assert_eq!(out.min_duty, 15);
        assert_eq!(out.max_duty, 80);
        assert_eq!(out.fixed_enabled, raw.fixed_enabled);
        assert_eq!(out.extension, raw.extension);
    }

    #[test]
    fn effective_speed_options_widens_both_ends_on_smooth_calibration() {
        // Both ends matter: AMDGPU often exposes a non-zero min_duty
        // (fan_curve_info.speed_range.start), and some configs cap max_duty
        // below 100.
        let raw = raw_speed_options(15, 80);
        let cal = make_smooth_calibration();
        let out = effective_speed_options(&raw, Some(&cal));
        assert_eq!(out.min_duty, 0);
        assert_eq!(out.max_duty, 100);
        assert_eq!(out.fixed_enabled, raw.fixed_enabled);
    }

    #[test]
    fn effective_speed_options_keeps_raw_on_stepped_calibration() {
        let raw = raw_speed_options(15, 100);
        let mut cal = make_smooth_calibration();
        cal.curve_kind = CurveKind::Stepped;
        let out = effective_speed_options(&raw, Some(&cal));
        assert_eq!(out.min_duty, 15);
        assert_eq!(out.max_duty, 100);
    }

    #[test]
    fn effective_speed_options_preserves_fixed_enabled_and_extension() {
        // Losing the AmdRdnaGpu extension on a calibrated AMDGPU channel would
        // break HW fan-curve routing in the engine.
        let raw = SpeedOptions {
            min_duty: 15,
            max_duty: 100,
            fixed_enabled: true,
            extension: Some(crate::device::ChannelExtensionNames::AmdRdnaGpu),
        };
        let cal = make_smooth_calibration();
        let out = effective_speed_options(&raw, Some(&cal));
        assert!(out.fixed_enabled);
        assert_eq!(
            out.extension,
            Some(crate::device::ChannelExtensionNames::AmdRdnaGpu)
        );
    }

    fn warnings_for(
        up_curve: &[DutySample],
        scalars: DerivedScalars,
        min_stable_duty: Duty,
    ) -> (Vec<CalibrationWarning>, CurveKind) {
        let mut kind = classify_curve(up_curve, scalars.rpm_max, scalars.min_sustain_duty);
        let warnings = derive_warnings(up_curve, scalars, min_stable_duty, &mut kind);
        (warnings, kind)
    }

    fn scalars_for(
        up_curve: &[DutySample],
        min_start_duty: Duty,
        min_sustain_duty: Duty,
    ) -> DerivedScalars {
        let rpm_max = up_curve
            .iter()
            .map(|s| s.rpm)
            .max()
            .expect("non-empty curve");
        DerivedScalars {
            min_start_duty,
            min_sustain_duty,
            max_eff_duty: 100,
            rpm_max,
        }
    }

    #[test]
    fn implausible_when_stable_floor_pins_the_map_near_full_duty() {
        // The reported field failure: unreliable RPM reads make the settle
        // window miss on nearly every down-sweep step, so
        // `derive_min_stable_duty` stops three samples from the top and reports
        // `min_stable_duty = 90` with no warning. The curve itself is textbook
        // linear, to pin that the floor alone disqualifies it.
        let up = smooth_curve(2000);
        let scalars = scalars_for(&up, 5, 5);
        let (warnings, kind) = warnings_for(&up, scalars, 90);
        assert_eq!(warnings, vec![CalibrationWarning::ImplausibleCurve]);
        assert_eq!(
            kind,
            CurveKind::Stepped,
            "a stable floor at 90% duty leaves no range to map across"
        );
    }

    #[test]
    fn implausible_when_curve_is_inverted() {
        // The only sample of a strictly decreasing curve that is not above every
        // later one is the last, so `first_monotonic_above_threshold` derives
        // `min_start_duty = 100` and the responsive region collapses to a point.
        let up: Vec<DutySample> = (0..=20)
            .map(|i| DutySample {
                duty: u8::try_from(i).expect("fits in u8") * 5,
                rpm: 2000 - 90 * u32::try_from(i).expect("fits in u32"),
            })
            .collect();
        let scalars = derive_scalars(&up, &up).expect("inverted curve still derives");
        assert_eq!(
            scalars.min_start_duty, 100,
            "inverted: the start floor lands at the top of the range"
        );
        let (warnings, kind) = warnings_for(&up, scalars, scalars.min_sustain_duty);
        assert_eq!(warnings, vec![CalibrationWarning::ImplausibleCurve]);
        assert_eq!(kind, CurveKind::Stepped);
    }

    #[test]
    fn implausible_when_flat_curve_carries_a_spurious_spike() {
        // The 4000 RPM spike makes the span read 3100 while the region's own
        // endpoints read 0.
        let mut up: Vec<DutySample> = (0..=20)
            .map(|i| DutySample {
                duty: u8::try_from(i).expect("fits in u8") * 5,
                rpm: if i == 0 { 0 } else { 900 },
            })
            .collect();
        up[6].rpm = 4000;
        let scalars = scalars_for(&up, 5, 5);
        assert!(
            effective_rpm_span(&up, scalars) > jitter_threshold(scalars.rpm_max) * 2,
            "precondition: the spike must hide the flat curve from the span check"
        );
        let (warnings, kind) = warnings_for(&up, scalars, 5);
        assert_eq!(warnings, vec![CalibrationWarning::ImplausibleCurve]);
        assert_eq!(kind, CurveKind::Stepped);
    }

    #[test]
    fn flat_curve_still_reads_as_not_controllable() {
        // A BIOS-driven fan is flat by both measures, and the user needs to hear
        // "BIOS" rather than "bad readings".
        let up: Vec<DutySample> = (0..=20)
            .map(|i| DutySample {
                duty: u8::try_from(i).expect("fits in u8") * 5,
                rpm: 1200,
            })
            .collect();
        let scalars = scalars_for(&up, 0, 0);
        let (warnings, kind) = warnings_for(&up, scalars, 0);
        assert_eq!(warnings, vec![CalibrationWarning::NotControllable]);
        assert_eq!(kind, CurveKind::Stepped);
    }

    #[test]
    fn plausible_for_a_healthy_smooth_curve() {
        let up = smooth_curve(2000);
        let scalars = derive_scalars(&up, &up).expect("smooth curve derives");
        let (warnings, kind) = warnings_for(&up, scalars, scalars.min_sustain_duty);
        assert!(
            warnings.is_empty(),
            "expected no findings, got {warnings:?}"
        );
        assert_eq!(kind, CurveKind::Smooth);
    }

    #[test]
    fn plausible_for_a_hardware_floor_pump() {
        let up = pump_high_floor_up_curve();
        let scalars = derive_scalars(&up, &up).expect("pump curve derives");
        let (warnings, kind) = warnings_for(&up, scalars, scalars.min_sustain_duty);
        assert!(
            warnings
                .contains(&CalibrationWarning::ImplausibleCurve)
                .not(),
            "a real hardware-floor pump must stay mappable, got {warnings:?}"
        );
        assert_eq!(kind, CurveKind::Smooth);
    }

    #[test]
    fn plausible_for_a_server_fan_that_only_holds_a_speed_high_up() {
        let up = smooth_curve(12000);
        let scalars = scalars_for(&up, 5, 5);
        for floor in [40, 55, 60, 75, SATURATION_TAIL_DUTY - 1] {
            let (warnings, kind) = warnings_for(&up, scalars, floor);
            assert!(
                warnings.is_empty(),
                "a stable floor of {floor}% is a usable band, got {warnings:?}"
            );
            assert_eq!(kind, CurveKind::Smooth);
        }
    }

    #[test]
    fn implausible_once_the_floor_reaches_the_saturation_tail() {
        let up = smooth_curve(12000);
        let scalars = scalars_for(&up, 5, 5);
        let (warnings, kind) = warnings_for(&up, scalars, SATURATION_TAIL_DUTY);
        assert_eq!(warnings, vec![CalibrationWarning::ImplausibleCurve]);
        assert_eq!(kind, CurveKind::Stepped);
    }

    #[test]
    fn implausible_when_the_floor_reaches_an_early_plateau() {
        let up: Vec<DutySample> = (0..=20)
            .map(|i| {
                let duty = u8::try_from(i).expect("fits in u8") * 5;
                DutySample {
                    duty,
                    rpm: 2000 * u32::from(duty.min(70)) / 70,
                }
            })
            .collect();
        let scalars = derive_scalars(&up, &up).expect("early-plateau curve derives");
        assert!(
            scalars.max_eff_duty <= 70,
            "precondition: the fan must plateau early, got {}",
            scalars.max_eff_duty
        );
        let (warnings, kind) = warnings_for(&up, scalars, 75);
        assert_eq!(warnings, vec![CalibrationWarning::ImplausibleCurve]);
        assert_eq!(kind, CurveKind::Stepped);
    }

    #[test]
    fn plausible_for_a_genuine_multi_plateau_staircase() {
        let up = stepped_curve(2000);
        let scalars = derive_scalars(&up, &up).expect("stepped curve derives");
        let (warnings, kind) = warnings_for(&up, scalars, scalars.min_sustain_duty);
        assert!(
            warnings
                .contains(&CalibrationWarning::ImplausibleCurve)
                .not(),
            "a genuine staircase is measured data, not bad data: {warnings:?}"
        );
        assert_eq!(kind, CurveKind::Stepped);
    }
}

// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::ops::Not;
use std::rc::Rc;

use crate::device::{Duty, Temp};
use crate::engine::{utils, NormalizedGraphProfile, Processor, SpeedProfileData};
use crate::repositories::repository::DeviceLock;
use crate::setting::{
    Function, FunctionType, ProfileUID, POLL_RATE_SECONDS_MIN,
    STABILIZATION_WINDOW_DOWN_SECONDS_MAX, STABILIZATION_WINDOW_UP_SECONDS_MAX,
};
use crate::AllDevices;
use log::{error, trace};
use serde::{Deserialize, Serialize};

const MIN_TEMP_HIST_STACK_SIZE: u8 = 1;
const MAX_DUTY_SAMPLE_SIZE: usize = 20;
const DEFAULT_MAX_NO_DUTY_SET_SECONDS: f64 = 30.;
const MIN_NO_DUTY_SET_SECONDS: f64 = 30.;
const MAX_NO_DUTY_SET_SECONDS: f64 = 60.;
const EMERGENCY_MISSING_TEMP: Temp = 100.;
const MAX_DUTY: Duty = 100;
/// The longest window at the poll rate floor, plus the current sample.
#[allow(
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
const STABILIZATION_WINDOW_SAMPLES_MAX: usize =
    (STABILIZATION_WINDOW_DOWN_SECONDS_MAX as f64 / POLL_RATE_SECONDS_MIN).ceil() as usize + 1;
const _: () =
    assert!(STABILIZATION_WINDOW_UP_SECONDS_MAX as u16 <= STABILIZATION_WINDOW_DOWN_SECONDS_MAX);

/// The depth of the hysteresis temp stack that holds a Function's response delay,
/// in poll cycles. Derived once per schedule into `NormalizedGraphProfile` so that a
/// live Function edit cannot leave a stale depth behind, and so the per-tick path
/// stays free of this arithmetic.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn calc_ideal_stack_size(function: &Function, poll_rate: f64) -> usize {
    debug_assert!(poll_rate > 0.0, "poll_rate must be positive");
    let response_delay_secs = f64::from(
        function
            .response_delay()
            .unwrap_or(DEFAULT_MAX_NO_DUTY_SET_SECONDS as u8),
    );
    let stack_size = (response_delay_secs / poll_rate).ceil() as u8;
    MIN_TEMP_HIST_STACK_SIZE.max(stack_size) as usize
}

/// The target duties a stabilization window covers: the current one plus those of the last
/// `window_seconds`. A target that changes at t0 and holds is then applied on the first tick at
/// or after t0 plus the window. A window of 0 covers only the current target.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub fn calc_stabilization_window_samples(window_seconds: u16, poll_rate: f64) -> usize {
    debug_assert!(
        poll_rate >= POLL_RATE_SECONDS_MIN,
        "poll_rate is clamped to its floor"
    );
    debug_assert!(window_seconds <= STABILIZATION_WINDOW_DOWN_SECONDS_MAX);
    let samples = (f64::from(window_seconds) / poll_rate).ceil() as usize + 1;
    samples.min(STABILIZATION_WINDOW_SAMPLES_MAX)
}

pub struct FunctionIdentityPreProcessor {
    all_devices: AllDevices,
}

impl FunctionIdentityPreProcessor {
    pub fn new(all_devices: AllDevices) -> Self {
        Self { all_devices }
    }
}

impl Processor for FunctionIdentityPreProcessor {
    fn is_applicable(&self, data: &SpeedProfileData) -> bool {
        data.profile.function.f_type() == FunctionType::Identity && data.temp.is_none()
    }

    fn init_state(&self, _: &ProfileUID) {}

    fn clear_state(&self, _: &ProfileUID) {}

    fn process<'a>(&'a self, data: &'a mut SpeedProfileData) -> &'a mut SpeedProfileData {
        let Some(temp_source_device) = self
            .all_devices
            .get(data.profile.temp_source.device_uid.as_str())
        else {
            log_missing_temp_device(data);
            data.temp = Some(EMERGENCY_MISSING_TEMP);
            return data;
        };
        let device = temp_source_device.borrow();
        data.temp = if device.history_len() == 0 {
            None
        } else {
            device
                .latest_temp(&data.profile.temp_source.temp_name)
                .or_else(|| {
                    log_missing_temp_sensor(data);
                    Some(EMERGENCY_MISSING_TEMP)
                })
        };
        drop(device);
        data
    }
}

pub struct FunctionStandardPreProcessor {
    all_devices: AllDevices,
    channel_settings_metadata: Rc<RefCell<HashMap<ProfileUID, ChannelSettingMetadata>>>,
}

impl FunctionStandardPreProcessor {
    pub fn new(all_devices: AllDevices) -> Self {
        Self {
            all_devices,
            channel_settings_metadata: Rc::new(RefCell::new(HashMap::new())),
        }
    }

    /// Returns a post-processor that shares metadata with this pre-processor.
    pub fn create_post_processor(&self) -> FunctionStandardPostProcessor {
        FunctionStandardPostProcessor {
            channel_settings_metadata: Rc::clone(&self.channel_settings_metadata),
        }
    }

    /// Returns the stabilization window processor, which shares metadata with this
    /// pre-processor for the last applied duty.
    pub fn create_stabilization_window_processor(&self) -> FunctionStabilizationWindowProcessor {
        FunctionStabilizationWindowProcessor {
            channel_settings_metadata: Rc::clone(&self.channel_settings_metadata),
        }
    }

    fn data_is_sane(data: &SpeedProfileData) -> bool {
        if data.profile.function.response_delay().is_none()
            || data.profile.function.deviance().is_none()
            || data.profile.function.only_downward().is_none()
        {
            error!(
                "All required fields must be set for the standard Function: {:?}, {:?}, {:?}",
                data.profile.function.response_delay(),
                data.profile.function.deviance(),
                data.profile.function.only_downward(),
            );
            return false;
        }
        true
    }

    fn fill_temp_stack(
        metadata: &mut ChannelSettingMetadata,
        data: &mut SpeedProfileData,
        temp_source_device_option: Option<&DeviceLock>,
    ) {
        let Some(temp_source_device_lock) = temp_source_device_option else {
            log_missing_temp_device(data);
            metadata.temp_hist_stack.push_back(EMERGENCY_MISSING_TEMP);
            return;
        };
        // Never seeded from the history: after a start or wake that is zeros up to the latest
        // reading, and the oldest entry is the one applied.
        let current_temp_celsius = temp_source_device_lock
            .borrow()
            .latest_temp(&data.profile.temp_source.temp_name)
            .unwrap_or_else(|| {
                log_missing_temp_sensor(data);
                EMERGENCY_MISSING_TEMP
            });
        metadata.temp_hist_stack.push_back(current_temp_celsius);
    }

    fn apply_hysteresis<'a>(
        metadata: &mut ChannelSettingMetadata,
        data: &'a mut SpeedProfileData,
    ) -> &'a mut SpeedProfileData {
        let only_downward = data.profile.function.only_downward().unwrap_or(false);
        let deviance = data.profile.function.deviance().unwrap_or(2.0);
        debug_assert!(deviance >= 0.0, "deviance must not be negative");

        if only_downward {
            if Self::should_bypass_for_upward_temp(metadata, data) {
                return data;
            }
        }
        let Some(&oldest_temp_celsius) = metadata.temp_hist_stack.front() else {
            return data;
        };
        let Some(last_applied_temp) = metadata.last_applied_temp else {
            debug_assert!(false, "hysteresis runs only after the first application");
            return data;
        };
        let oldest_temp_within_tolerance =
            Self::temp_within_tolerance(oldest_temp_celsius, last_applied_temp, deviance);
        if metadata.temp_hist_stack.len() > MIN_TEMP_HIST_STACK_SIZE as usize {
            let newest_temp_within_tolerance = metadata
                .temp_hist_stack
                .back()
                .is_some_and(|&t| Self::temp_within_tolerance(t, last_applied_temp, deviance));
            if oldest_temp_within_tolerance && newest_temp_within_tolerance {
                // Normalize the stack to skip spikes within the delay period.
                let adjust_count = metadata.temp_hist_stack.len() - 1;
                metadata
                    .temp_hist_stack
                    .iter_mut()
                    .take(adjust_count)
                    .for_each(|temp| *temp = oldest_temp_celsius);
            }
        }
        if data.safety_latch_triggered {
            if data.profile.function.threshold_hopping {
                data.temp = Some(oldest_temp_celsius);
                metadata.last_applied_temp = Some(oldest_temp_celsius);
                data
            } else {
                // Re-apply the last applied temp, not the oldest temp,
                // which would bypass the hysteresis thresholds.
                data.temp = Some(last_applied_temp);
                data
            }
        } else if oldest_temp_within_tolerance {
            if Self::should_continue_stepping(metadata, data) {
                // Replay the accepted temp so the step limiter can take its
                // next step. The stack and last_applied_temp stay untouched,
                // so the hysteresis deadband is unaffected.
                data.temp = Some(last_applied_temp);
            }
            data
        } else {
            data.temp = Some(oldest_temp_celsius);
            metadata.last_applied_temp = Some(oldest_temp_celsius);
            data
        }
    }

    /// Bypasses the hysteresis stack when `only_downward` is set and
    /// either the temperature is rising or the target duty has not dropped
    /// meaningfully (within `step_decrease_min` of the last applied duty).
    /// This prevents the stack from allowing an unwanted duty drop when
    /// temps dip and then slowly rise again.
    fn should_bypass_for_upward_temp(
        metadata: &mut ChannelSettingMetadata,
        data: &mut SpeedProfileData,
    ) -> bool {
        debug_assert!(
            data.profile.speed_profile.is_empty().not(),
            "speed profile must not be empty for interpolation"
        );
        let Some(&newest_temp_celsius) = metadata.temp_hist_stack.back() else {
            return false;
        };
        let Some(last_applied_duty) = metadata.last_applied_duty else {
            return false;
        };
        debug_assert!(last_applied_duty <= 100, "duty must be in valid range");
        let Some(last_applied_temp) = metadata.last_applied_temp else {
            return false;
        };
        let temp_rising = newest_temp_celsius > last_applied_temp;
        let duty_not_dropping = || {
            let target_duty =
                utils::interpolate_profile(&data.profile.speed_profile, newest_temp_celsius);
            let step_decrease_min = if data.profile.function.step_size_min_decreasing == 0 {
                data.profile.function.step_size_min
            } else {
                data.profile.function.step_size_min_decreasing
            };
            target_duty > last_applied_duty.saturating_sub(step_decrease_min)
        };
        if temp_rising || duty_not_dropping() {
            metadata.temp_hist_stack.clear();
            metadata.temp_hist_stack.push_back(newest_temp_celsius);
            metadata.last_applied_temp = Some(newest_temp_celsius);
            data.temp = Some(newest_temp_celsius);
            return true;
        }
        false
    }

    /// True when the duty step limiter clamped the last write short of the
    /// target duty for the already-accepted temp. Without this the chain stops
    /// running as soon as the temp goes flat, which leaves the 30 second safety
    /// latch as the only thing that advances a rate-limited ramp.
    /// Compares against `last_applied_temp` rather than the live temp so that
    /// the target is fixed for the length of the ramp and the deadband holds.
    /// Each continuation cycle sets a duty, which resets the safety latch
    /// counter, so threshold hopping cannot hop mid-ramp. The target stays
    /// pinned until the temp leaves the deviance band, which is the deadband
    /// working as intended.
    fn should_continue_stepping(
        metadata: &ChannelSettingMetadata,
        data: &SpeedProfileData,
    ) -> bool {
        let Some(last_applied_duty) = metadata.last_applied_duty else {
            return false;
        };
        debug_assert!(last_applied_duty <= MAX_DUTY, "duty must be in valid range");
        let Some(last_applied_temp) = metadata.last_applied_temp else {
            return false;
        };
        if data.profile.speed_profile.is_empty() {
            return false;
        }
        let (step_increase_min, step_increase_max, step_decrease_min, step_decrease_max) =
            FunctionDutyThresholdPostProcessor::determine_step_sizes(&data.profile.function);
        // A duty diff can never exceed 100, so a max step of 100 never clamps
        // and there is never a remainder to continue. This is the default
        // function, so keep it off the interpolation below entirely.
        if step_increase_max >= MAX_DUTY {
            if step_decrease_max >= MAX_DUTY {
                return false;
            }
        }
        let target_duty =
            utils::interpolate_profile(&data.profile.speed_profile, last_applied_temp);
        debug_assert!(
            target_duty <= MAX_DUTY,
            "interpolated duty must be in valid range"
        );
        // The post-processor applies a sub-min step at the extremes when
        // bypass_min_at_extremes is set, so the continuation has to keep
        // feeding it or that last remainder falls back to the safety latch.
        let extreme_bypass_active = data.profile.function.bypass_min_at_extremes
            && (target_duty == 0 || target_duty == MAX_DUTY);
        // An equal target needs no step. Anything short of the min step is the
        // limiter's own deadband and belongs to the safety latch, not here.
        match target_duty.cmp(&last_applied_duty) {
            Ordering::Less => {
                extreme_bypass_active || last_applied_duty - target_duty >= step_decrease_min
            }
            Ordering::Greater => {
                extreme_bypass_active || target_duty - last_applied_duty >= step_increase_min
            }
            Ordering::Equal => false,
        }
    }

    fn temp_within_tolerance(temp_to_verify: f64, last_applied_temp: f64, deviance: f64) -> bool {
        temp_to_verify <= (last_applied_temp + deviance)
            && temp_to_verify >= (last_applied_temp - deviance)
    }

    /// Keeps the hysteresis stack sized to the Profile's response delay. A Profile
    /// that stays scheduled on another device channel keeps this metadata across a
    /// Function edit, so the size has to follow the Profile rather than be set once,
    /// otherwise the old response delay stays in force until the daemon restarts.
    /// Shrinking drops the oldest temps, which are the ones a shorter delay must no
    /// longer wait on.
    fn sync_ideal_stack_size(
        metadata: &mut ChannelSettingMetadata,
        profile: &NormalizedGraphProfile,
    ) {
        debug_assert!(
            profile.ideal_stack_size > 0,
            "stack must hold at least one temp"
        );
        if metadata.ideal_stack_size == profile.ideal_stack_size {
            return;
        }
        metadata.ideal_stack_size = profile.ideal_stack_size;
        while metadata.temp_hist_stack.len() > metadata.ideal_stack_size {
            metadata.temp_hist_stack.pop_front();
        }
        assert!(
            metadata.temp_hist_stack.len() <= metadata.ideal_stack_size,
            "stack must be within the ideal size after sync"
        );
        // Room for one temp over the ideal size, as each tick pushes before it pops.
        let additional = metadata.ideal_stack_size + 1 - metadata.temp_hist_stack.len();
        metadata.temp_hist_stack.reserve_exact(additional);
    }
}

impl Processor for FunctionStandardPreProcessor {
    fn is_applicable(&self, data: &SpeedProfileData) -> bool {
        data.profile.function.f_type() == FunctionType::Standard && data.temp.is_none()
    }

    fn init_state(&self, profile_uid: &ProfileUID) {
        self.channel_settings_metadata
            .borrow_mut()
            .insert(profile_uid.clone(), ChannelSettingMetadata::new());
    }

    fn clear_state(&self, profile_uid: &ProfileUID) {
        self.channel_settings_metadata
            .borrow_mut()
            .remove(profile_uid);
    }

    fn process<'a>(&'a self, data: &'a mut SpeedProfileData) -> &'a mut SpeedProfileData {
        let temp_source_device_option = self
            .all_devices
            .get(data.profile.temp_source.device_uid.as_str());
        if Self::data_is_sane(data).not() {
            return data;
        }

        let mut metadata_lock = self.channel_settings_metadata.borrow_mut();
        let Some(metadata) = metadata_lock.get_mut(&data.profile.profile_uid) else {
            error!("Missing metadata for profile: {}", data.profile.profile_uid);
            return data;
        };
        Self::sync_ideal_stack_size(metadata, &data.profile);
        Self::fill_temp_stack(metadata, data, temp_source_device_option);

        if metadata.last_applied_temp.is_none() {
            // The first run applies right away, as hysteresis has no applied temp to compare
            // against.
            data.temp = metadata.temp_hist_stack.back().copied();
            metadata.last_applied_temp = data.temp;
            return data;
        }
        if metadata.temp_hist_stack.len() > metadata.ideal_stack_size {
            metadata.temp_hist_stack.pop_front();
        }

        Self::apply_hysteresis(metadata, data)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelSettingMetadata {
    pub temp_hist_stack: VecDeque<f64>,
    pub ideal_stack_size: usize,
    /// None until the first application.
    pub last_applied_temp: Option<f64>,
    pub last_applied_duty: Option<Duty>,
    /// The curve's recent target duties, newest last, for the stabilization windows.
    pub target_duty_window: VecDeque<Duty>,
}

impl ChannelSettingMetadata {
    pub fn new() -> Self {
        Self {
            temp_hist_stack: VecDeque::new(),
            ideal_stack_size: 0,
            last_applied_temp: None,
            last_applied_duty: None,
            target_duty_window: VecDeque::with_capacity(STABILIZATION_WINDOW_SAMPLES_MAX),
        }
    }
}

/// Holds the curve's target duty back the way a Kubernetes HPA stabilization window does: the
/// duty never drops below the highest target of the down window, nor rises above the lowest
/// target of the up window. It runs on duties, after the curve, so a temp that dips and comes
/// back part way moves the fan straight to the later target instead of undershooting.
///
/// A windowed Function is a Standard one with its hysteresis zeroed, so it keeps the Standard
/// gate. That gate is silent only on a tick whose temp equals the last applied temp, where the
/// target is unchanged, so this repeats the last target on such a tick. Without the repeat a
/// window that expires on a flat temp waits for the safety latch, as the ramp in issue #602 did.
pub struct FunctionStabilizationWindowProcessor {
    channel_settings_metadata: Rc<RefCell<HashMap<ProfileUID, ChannelSettingMetadata>>>,
}

impl Processor for FunctionStabilizationWindowProcessor {
    fn is_applicable(&self, data: &SpeedProfileData) -> bool {
        data.profile.function.f_type() == FunctionType::Standard
            && data.profile.function.has_stabilization_window()
    }

    /// Restarts the windows. The pre-processor creates the metadata, and a Profile that stays
    /// scheduled keeps it across a reschedule, so this is what lets a reschedule start over.
    fn init_state(&self, profile_uid: &ProfileUID) {
        if let Some(metadata) = self
            .channel_settings_metadata
            .borrow_mut()
            .get_mut(profile_uid)
        {
            metadata.target_duty_window.clear();
        }
    }

    fn clear_state(&self, _profile_uid: &ProfileUID) {
        // State is managed by the pre-processor.
    }

    fn process<'a>(&'a self, data: &'a mut SpeedProfileData) -> &'a mut SpeedProfileData {
        let mut metadata_lock = self.channel_settings_metadata.borrow_mut();
        let Some(metadata) = metadata_lock.get_mut(&data.profile.profile_uid) else {
            error!("Missing metadata for profile: {}", data.profile.profile_uid);
            return data;
        };
        let Some(target_duty) = data
            .duty
            .or_else(|| metadata.target_duty_window.back().copied())
        else {
            return data;
        };
        let duty = stabilize_target_duty(
            &mut metadata.target_duty_window,
            metadata.last_applied_duty,
            target_duty,
            data.profile.stabilization_window_up_samples,
            data.profile.stabilization_window_down_samples,
        );
        // A hold leaves the duty to the safety latch. Passing it on would write it again on
        // every tick at 0% or 100%, where bypass_min_at_extremes skips the min step.
        if data.safety_latch_triggered.not() {
            if metadata.last_applied_duty == Some(duty) {
                data.duty = None;
                return data;
            }
        }
        data.duty = Some(duty);
        data
    }
}

/// Pushes the target into the window and returns the duty to apply: the last applied duty,
/// raised to the up window's lowest target or lowered to the down window's highest target.
fn stabilize_target_duty(
    target_duty_window: &mut VecDeque<Duty>,
    last_applied_duty: Option<Duty>,
    target_duty: Duty,
    up_samples: usize,
    down_samples: usize,
) -> Duty {
    debug_assert!(target_duty <= MAX_DUTY, "duty must be in valid range");
    debug_assert!(
        up_samples >= 1,
        "a window covers at least the current target"
    );
    debug_assert!(
        down_samples >= 1,
        "a window covers at least the current target"
    );
    let samples_kept = up_samples.max(down_samples);
    assert!(samples_kept <= STABILIZATION_WINDOW_SAMPLES_MAX);
    // Trimming before the push keeps the length within the preallocated capacity.
    while target_duty_window.len() >= samples_kept {
        target_duty_window.pop_front();
    }
    target_duty_window.push_back(target_duty);
    let up_min = target_duty_window
        .iter()
        .rev()
        .take(up_samples)
        .min()
        .copied()
        .unwrap_or(target_duty);
    let down_max = target_duty_window
        .iter()
        .rev()
        .take(down_samples)
        .max()
        .copied()
        .unwrap_or(target_duty);
    debug_assert!(up_min <= target_duty);
    debug_assert!(target_duty <= down_max);
    let current_duty = last_applied_duty.unwrap_or(target_duty);
    let duty = if up_min > current_duty {
        up_min
    } else if down_max < current_duty {
        down_max
    } else {
        current_duty
    };
    debug_assert!(up_min <= duty);
    debug_assert!(duty <= down_max);
    duty
}

/// Records the applied duty back into the Standard function's metadata
/// so that `only_downward` bypass decisions use the actual fan duty.
pub struct FunctionStandardPostProcessor {
    channel_settings_metadata: Rc<RefCell<HashMap<ProfileUID, ChannelSettingMetadata>>>,
}

impl Processor for FunctionStandardPostProcessor {
    fn is_applicable(&self, data: &SpeedProfileData) -> bool {
        data.profile.function.f_type() == FunctionType::Standard && data.duty.is_some()
    }

    fn init_state(&self, _profile_uid: &ProfileUID) {
        // State is managed by the pre-processor.
    }

    fn clear_state(&self, _profile_uid: &ProfileUID) {
        // State is managed by the pre-processor.
    }

    fn process<'a>(&'a self, data: &'a mut SpeedProfileData) -> &'a mut SpeedProfileData {
        let Some(duty) = data.duty else {
            // is_applicable guarantees duty.is_some(); this is unreachable.
            debug_assert!(false, "process called with duty=None");
            return data;
        };
        debug_assert!(duty <= 100, "duty must be in valid range");
        let mut metadata_lock = self.channel_settings_metadata.borrow_mut();
        let Some(metadata) = metadata_lock.get_mut(&data.profile.profile_uid) else {
            error!("Missing metadata for profile: {}", data.profile.profile_uid);
            return data;
        };
        metadata.last_applied_duty = Some(duty);
        data
    }
}

pub struct FunctionDutyThresholdPostProcessor {
    scheduled_settings_metadata: RefCell<HashMap<ProfileUID, DutySettingMetadata>>,
}

impl FunctionDutyThresholdPostProcessor {
    pub fn new() -> Self {
        Self {
            scheduled_settings_metadata: RefCell::new(HashMap::new()),
        }
    }

    fn apply_step_size_thresholds(&self, data: &SpeedProfileData) -> Option<u8> {
        if self.scheduled_settings_metadata.borrow()[&data.profile.profile_uid]
            .last_manual_speeds_set
            .is_empty()
        {
            return data.duty; // first application (startup)
        }
        let last_duty = self.get_appropriate_last_duty(&data.profile.profile_uid);
        let (step_increase_min, step_increase_max, step_decrease_min, step_decrease_max) =
            Self::determine_step_sizes(&data.profile.function);

        let target_duty = data.duty.unwrap();
        let extreme_bypass_active = data.profile.function.bypass_min_at_extremes
            && (target_duty == 0 || target_duty == 100);

        #[allow(clippy::cast_possible_wrap)]
        let diff_to_last_duty: i8 = target_duty as i8 - last_duty as i8;
        let duty_has_decreased = diff_to_last_duty < 0;
        let abs_diff_to_last_duty = diff_to_last_duty.unsigned_abs();

        if data.safety_latch_triggered {
            // If the safety-latch is triggered, we want to bypass only the MIN step size thresholds
            // as that is the only case where a duty is possibly not applied.
            // MAX step size limits we will respect in all cases.
            if data.profile.function.threshold_hopping || extreme_bypass_active {
                if duty_has_decreased {
                    if abs_diff_to_last_duty < step_decrease_min {
                        return data.duty;
                    }
                } else if abs_diff_to_last_duty < step_increase_min {
                    return data.duty;
                }
            } else {
                // if hopping is disabled, we apply the last duty and NOT bypass the min step size thresholds.
                // The last_duty is guaranteed to be within threshold limits and the purpose here to
                // apply the last duty again to make sure the device is doing what it's supposed to.
                if duty_has_decreased {
                    if abs_diff_to_last_duty < step_decrease_min {
                        return Some(last_duty);
                    }
                } else if abs_diff_to_last_duty < step_increase_min {
                    return Some(last_duty);
                }
            }
        }

        // Extreme bypass skips the min check; max clamp still applies.
        if duty_has_decreased {
            if abs_diff_to_last_duty < step_decrease_min && extreme_bypass_active.not() {
                None
            } else if abs_diff_to_last_duty > step_decrease_max {
                Some(last_duty - step_decrease_max)
            } else {
                data.duty
            }
        } else if abs_diff_to_last_duty < step_increase_min && extreme_bypass_active.not() {
            None
        } else if abs_diff_to_last_duty > step_increase_max {
            Some(last_duty + step_increase_max)
        } else {
            data.duty
        }
    }

    fn get_appropriate_last_duty(&self, profile_uid: &ProfileUID) -> u8 {
        *self.scheduled_settings_metadata.borrow()[profile_uid]
            .last_manual_speeds_set
            .back()
            .unwrap() // already checked to exist
    }

    fn determine_step_sizes(data_function: &Function) -> (Duty, Duty, Duty, Duty) {
        let step_is_symmetric = data_function.step_size_min_decreasing == 0;
        let step_has_fixed_increase = data_function.step_size_max == 0;
        let step_has_fixed_decrease = data_function.step_size_max_decreasing == 0;
        let step_increase_min = data_function.step_size_min;
        let step_increase_max = if step_has_fixed_increase {
            step_increase_min
        } else {
            data_function.step_size_max
        };
        let step_decrease_min = if step_is_symmetric {
            step_increase_min
        } else {
            data_function.step_size_min_decreasing
        };
        let step_decrease_max = if step_is_symmetric {
            step_increase_max
        } else if step_has_fixed_decrease {
            step_decrease_min
        } else {
            data_function.step_size_max_decreasing
        };
        (
            step_increase_min,
            step_increase_max,
            step_decrease_min,
            step_decrease_max,
        )
    }
}

impl Processor for FunctionDutyThresholdPostProcessor {
    fn is_applicable(&self, data: &SpeedProfileData) -> bool {
        data.duty.is_some()
    }

    fn init_state(&self, profile_uid: &ProfileUID) {
        self.scheduled_settings_metadata
            .borrow_mut()
            .insert(profile_uid.clone(), DutySettingMetadata::new());
    }

    fn clear_state(&self, profile_uid: &ProfileUID) {
        self.scheduled_settings_metadata
            .borrow_mut()
            .remove(profile_uid);
    }

    fn process<'a>(&'a self, data: &'a mut SpeedProfileData) -> &'a mut SpeedProfileData {
        if let Some(duty_to_set) = self.apply_step_size_thresholds(data) {
            {
                let mut metadata_lock = self.scheduled_settings_metadata.borrow_mut();
                let metadata = metadata_lock.get_mut(&data.profile.profile_uid).unwrap();
                metadata.last_manual_speeds_set.push_back(duty_to_set);
                if metadata.last_manual_speeds_set.len() > MAX_DUTY_SAMPLE_SIZE {
                    metadata.last_manual_speeds_set.pop_front();
                }
            }
            data.duty = Some(duty_to_set);
            data
        } else {
            data.duty = None;
            trace!("Duty not above threshold to be applied to device. Skipping");
            trace!(
                "Last applied duties: {:?}",
                self.scheduled_settings_metadata.borrow()[&data.profile.profile_uid]
                    .last_manual_speeds_set
            );
            data
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DutySettingMetadata {
    /// Tracks applied settings to not re-apply the same setting over and over again
    /// needlessly. eg: [20, 25, 30]
    #[serde(skip_serializing, skip_deserializing)]
    pub last_manual_speeds_set: VecDeque<u8>,
}

impl DutySettingMetadata {
    pub fn new() -> Self {
        Self {
            last_manual_speeds_set: VecDeque::with_capacity(MAX_DUTY_SAMPLE_SIZE + 1),
        }
    }
}

/// This processor handles a so-called Safety-Latch. The makes sure that actual fan profile targets
/// are hit, regardless of thresholds set. It also makes sure that the device is actually doing
/// what it should. This processor needs to run at both the start and end of the processing chain.
pub struct FunctionSafetyLatchProcessor {
    scheduled_settings_metadata: RefCell<HashMap<ProfileUID, SafetyLatchMetadata>>,
}

impl FunctionSafetyLatchProcessor {
    pub fn new() -> Self {
        Self {
            scheduled_settings_metadata: RefCell::new(HashMap::new()),
        }
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn initial_max_no_duty_set_count(profile: &NormalizedGraphProfile) -> u8 {
        if let Some(response_delay) = profile.function.response_delay() {
            let response_delay_secs = f64::from(response_delay);
            let response_delay_count = response_delay_secs / profile.poll_rate;
            // use response_delay but within a reasonable limit
            let min_count = (MIN_NO_DUTY_SET_SECONDS / profile.poll_rate).ceil();
            let max_count = (MAX_NO_DUTY_SET_SECONDS / profile.poll_rate).ceil();
            response_delay_count.clamp(min_count, max_count) as u8
        } else {
            (DEFAULT_MAX_NO_DUTY_SET_SECONDS / profile.poll_rate).ceil() as u8
        }
    }
}

impl Processor for FunctionSafetyLatchProcessor {
    fn is_applicable(&self, _data: &SpeedProfileData) -> bool {
        // applies to all function types (they all have a minimum duty change setting)
        true
    }

    fn init_state(&self, profile_uid: &ProfileUID) {
        self.scheduled_settings_metadata
            .borrow_mut()
            .insert(profile_uid.clone(), SafetyLatchMetadata::new());
    }

    fn clear_state(&self, profile_uid: &ProfileUID) {
        self.scheduled_settings_metadata
            .borrow_mut()
            .remove(profile_uid);
    }

    fn process<'a>(&'a self, data: &'a mut SpeedProfileData) -> &'a mut SpeedProfileData {
        let mut metadata_lock = self.scheduled_settings_metadata.borrow_mut();
        let metadata = metadata_lock.get_mut(&data.profile.profile_uid).unwrap();
        if data.processing_started.not() {
            if metadata.max_no_duty_set_count == 0 {
                metadata.max_no_duty_set_count = Self::initial_max_no_duty_set_count(&data.profile);
            }
            if metadata.no_duty_set_counter >= metadata.max_no_duty_set_count {
                data.safety_latch_triggered = true;
            }
            data.processing_started = true;
            return data;
        }
        if data.duty.is_some() {
            metadata.no_duty_set_counter = 0;
        } else {
            if data.safety_latch_triggered {
                error!("No Duty Set AND Safety latch triggered. This should not happen.");
            }
            metadata.no_duty_set_counter += 1;
        }
        data
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SafetyLatchMetadata {
    /// (internal use) a counter to be able to know how many times the to-be-applied duty was under
    /// the various processor thresholds. This will help hit the target profile duty regardless of
    /// various threshold settings
    #[serde(skip_serializing, skip_deserializing)]
    pub no_duty_set_counter: u8,

    #[serde(skip_serializing, skip_deserializing)]
    pub max_no_duty_set_count: u8,
}

impl SafetyLatchMetadata {
    pub fn new() -> Self {
        Self {
            // This will force the SafetyLatch to trigger on latch initialization. (such as when
            // applying the profile to a second device channel)
            no_duty_set_counter: u8::MAX,
            max_no_duty_set_count: 0,
        }
    }
}

fn log_missing_temp_device(data: &SpeedProfileData) {
    error!(
        "Temperature Source Device: {} is missing for Profile: {}, \
         using emergency default temp: {EMERGENCY_MISSING_TEMP}C",
        data.profile.temp_source.device_uid, data.profile.profile_name,
    );
}

fn log_missing_temp_sensor(data: &SpeedProfileData) {
    error!(
        "Temperature Sensor: {} - {} is missing for Profile: {}, \
         using emergency default temp: {EMERGENCY_MISSING_TEMP}C",
        data.profile.temp_source.device_uid,
        data.profile.temp_source.temp_name,
        data.profile.profile_name,
    );
}

#[cfg(test)]
mod tests {
    use crate::device::Duty;
    use crate::engine::processors::functions::MIN_TEMP_HIST_STACK_SIZE;
    use crate::engine::processors::functions::{
        calc_ideal_stack_size, calc_stabilization_window_samples, stabilize_target_duty,
        FunctionDutyThresholdPostProcessor, FunctionStabilizationWindowProcessor,
        FunctionStandardPreProcessor, MAX_DUTY, STABILIZATION_WINDOW_SAMPLES_MAX,
    };
    use crate::engine::{NormalizedGraphProfile, SpeedProfileData, TempSource};
    use crate::setting::{
        Function, FunctionKind, POLL_RATE_SECONDS_MIN, STABILIZATION_WINDOW_DOWN_SECONDS_MAX,
    };
    use std::collections::{HashMap, VecDeque};
    use std::ops::Not;

    fn create_test_function(
        step_size_min: u8,
        step_size_max: u8,
        step_size_min_decreasing: u8,
        step_size_max_decreasing: u8,
        threshold_hopping: bool,
    ) -> Function {
        Function {
            step_size_min,
            step_size_max,
            step_size_min_decreasing,
            step_size_max_decreasing,
            threshold_hopping,
            ..Default::default()
        }
    }

    fn create_test_profile(function: Function) -> std::rc::Rc<NormalizedGraphProfile> {
        let ideal_stack_size = calc_ideal_stack_size(&function, 1.0);
        std::rc::Rc::new(NormalizedGraphProfile {
            profile_uid: "test-profile".to_string(),
            profile_name: "Test Profile".to_string(),
            speed_profile: vec![],
            temp_source: TempSource {
                device_uid: "test-device".to_string(),
                temp_name: "test-temp".to_string(),
            },
            function,
            poll_rate: 1.0,
            ideal_stack_size,
            ..Default::default()
        })
    }

    #[test]
    fn determine_step_sizes_symmetric_variable() {
        let function = create_test_function(2, 100, 0, 0, true);
        let (inc_min, inc_max, dec_min, dec_max) =
            FunctionDutyThresholdPostProcessor::determine_step_sizes(&function);

        assert_eq!(inc_min, 2, "increase min should be step_size_min");
        assert_eq!(inc_max, 100, "increase max should be step_size_max");
        assert_eq!(
            dec_min, 2,
            "decrease min should mirror increase min (symmetric)"
        );
        assert_eq!(
            dec_max, 100,
            "decrease max should mirror increase max (symmetric)"
        );
    }

    #[test]
    fn determine_step_sizes_symmetric_fixed() {
        let function = create_test_function(5, 0, 0, 0, true);
        let (inc_min, inc_max, dec_min, dec_max) =
            FunctionDutyThresholdPostProcessor::determine_step_sizes(&function);

        assert_eq!(inc_min, 5);
        assert_eq!(inc_max, 5, "fixed step: max should equal min");
        assert_eq!(dec_min, 5, "symmetric: decrease min mirrors increase");
        assert_eq!(
            dec_max, 5,
            "symmetric + fixed: decrease max mirrors increase"
        );
    }

    #[test]
    fn determine_step_sizes_asymmetric_variable() {
        let function = create_test_function(2, 50, 5, 30, true);
        let (inc_min, inc_max, dec_min, dec_max) =
            FunctionDutyThresholdPostProcessor::determine_step_sizes(&function);

        assert_eq!(inc_min, 2);
        assert_eq!(inc_max, 50);
        assert_eq!(dec_min, 5, "asymmetric: uses step_size_min_decreasing");
        assert_eq!(dec_max, 30, "asymmetric: uses step_size_max_decreasing");
    }

    #[test]
    fn determine_step_sizes_asymmetric_fixed_decrease() {
        let function = create_test_function(2, 50, 10, 0, true);
        let (inc_min, inc_max, dec_min, dec_max) =
            FunctionDutyThresholdPostProcessor::determine_step_sizes(&function);

        assert_eq!(inc_min, 2);
        assert_eq!(inc_max, 50);
        assert_eq!(dec_min, 10);
        assert_eq!(dec_max, 10, "fixed decrease: max equals min");
    }

    #[test]
    fn determine_step_sizes_asymmetric_fixed_increase() {
        let function = create_test_function(3, 0, 5, 20, true);
        let (inc_min, inc_max, dec_min, dec_max) =
            FunctionDutyThresholdPostProcessor::determine_step_sizes(&function);

        assert_eq!(inc_min, 3);
        assert_eq!(inc_max, 3, "fixed increase: max equals min");
        assert_eq!(dec_min, 5);
        assert_eq!(dec_max, 20);
    }

    fn setup_processor_with_last_duty(last_duty: u8) -> FunctionDutyThresholdPostProcessor {
        use crate::engine::Processor;
        let processor = FunctionDutyThresholdPostProcessor::new();
        let profile_uid = "test-profile".to_string();
        processor.init_state(&profile_uid);
        processor
            .scheduled_settings_metadata
            .borrow_mut()
            .get_mut(&profile_uid)
            .unwrap()
            .last_manual_speeds_set
            .push_back(last_duty);
        processor
    }

    fn create_test_data(
        function: Function,
        duty: u8,
        safety_latch_triggered: bool,
    ) -> SpeedProfileData {
        SpeedProfileData {
            profile: create_test_profile(function),
            temp: None,
            duty: Some(duty),
            processing_started: true,
            safety_latch_triggered,
        }
    }

    #[test]
    fn apply_step_size_first_application_returns_duty() {
        use crate::engine::Processor;
        let processor = FunctionDutyThresholdPostProcessor::new();
        let profile_uid = "test-profile".to_string();
        processor.init_state(&profile_uid);

        let function = create_test_function(2, 100, 0, 0, true);
        let data = create_test_data(function, 50, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(50),
            "first application should return duty as-is"
        );
    }

    #[test]
    fn apply_step_size_increase_below_min_threshold() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(5, 100, 0, 0, true);
        let data = create_test_data(function, 53, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result, None,
            "increase below min threshold should return None"
        );
    }

    #[test]
    fn apply_step_size_increase_within_range() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(5, 100, 0, 0, true);
        let data = create_test_data(function, 60, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(result, Some(60), "increase within range should return duty");
    }

    #[test]
    fn apply_step_size_increase_above_max_threshold() {
        let processor = setup_processor_with_last_duty(30);
        let function = create_test_function(2, 20, 0, 0, true);
        let data = create_test_data(function, 80, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(50),
            "increase above max should be limited to last_duty + max"
        );
    }

    #[test]
    fn apply_step_size_decrease_below_min_threshold() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(5, 100, 0, 0, true);
        let data = create_test_data(function, 47, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result, None,
            "decrease below min threshold should return None"
        );
    }

    #[test]
    fn apply_step_size_decrease_within_range() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(5, 100, 0, 0, true);
        let data = create_test_data(function, 40, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(result, Some(40), "decrease within range should return duty");
    }

    #[test]
    fn apply_step_size_decrease_above_max_threshold() {
        let processor = setup_processor_with_last_duty(70);
        let function = create_test_function(2, 20, 0, 0, true);
        let data = create_test_data(function, 20, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(50),
            "decrease above max should be limited to last_duty - max"
        );
    }

    #[test]
    fn apply_step_size_asymmetric_decrease() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(2, 100, 10, 100, true);
        let data = create_test_data(function, 45, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result, None,
            "asymmetric decrease below min should return None"
        );
    }

    #[test]
    fn apply_step_size_asymmetric_decrease_within_range() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(2, 100, 10, 100, true);
        let data = create_test_data(function, 35, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(35),
            "asymmetric decrease within range should return duty"
        );
    }

    #[test]
    fn apply_step_size_safety_latch_hopping_bypasses_min_increase() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(10, 100, 0, 0, true);
        let data = create_test_data(function, 55, true);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(55),
            "safety latch + hopping should bypass min threshold"
        );
    }

    #[test]
    fn apply_step_size_safety_latch_hopping_bypasses_min_decrease() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(10, 100, 0, 0, true);
        let data = create_test_data(function, 45, true);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(45),
            "safety latch + hopping should bypass min threshold for decrease"
        );
    }

    #[test]
    fn apply_step_size_safety_latch_hopping_respects_max() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(2, 20, 0, 0, true);
        let data = create_test_data(function, 90, true);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(70),
            "safety latch + hopping should still respect max threshold"
        );
    }

    #[test]
    fn apply_step_size_safety_latch_no_hopping_returns_last_duty() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(10, 100, 0, 0, false);
        let data = create_test_data(function, 55, true);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(50),
            "safety latch without hopping should return last_duty"
        );
    }

    #[test]
    fn apply_step_size_safety_latch_no_hopping_decrease_returns_last_duty() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(10, 100, 0, 0, false);
        let data = create_test_data(function, 45, true);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(50),
            "safety latch without hopping should return last_duty for decrease"
        );
    }

    #[test]
    fn apply_step_size_fixed_step_size() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(5, 0, 0, 0, true);
        let data = create_test_data(function, 60, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(55),
            "fixed step size should limit to exactly step_size_min"
        );
    }

    #[test]
    fn apply_step_size_fixed_step_size_exact_match() {
        let processor = setup_processor_with_last_duty(50);
        let function = create_test_function(5, 0, 0, 0, true);
        let data = create_test_data(function, 55, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(55),
            "exact fixed step size match should return duty"
        );
    }

    fn create_test_function_with_bypass_extremes(
        step_size_min: u8,
        step_size_max: u8,
        step_size_min_decreasing: u8,
        step_size_max_decreasing: u8,
        threshold_hopping: bool,
    ) -> Function {
        Function {
            step_size_min,
            step_size_max,
            step_size_min_decreasing,
            step_size_max_decreasing,
            threshold_hopping,
            bypass_min_at_extremes: true,
            ..Default::default()
        }
    }

    #[test]
    fn apply_step_size_bypass_increase_to_100_below_min() {
        let processor = setup_processor_with_last_duty(98);
        let function = create_test_function_with_bypass_extremes(5, 100, 0, 0, true);
        let data = create_test_data(function, 100, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(100),
            "bypass should apply target=100 even when below min threshold"
        );
    }

    #[test]
    fn apply_step_size_bypass_decrease_to_0_below_min() {
        let processor = setup_processor_with_last_duty(2);
        let function = create_test_function_with_bypass_extremes(5, 100, 0, 0, true);
        let data = create_test_data(function, 0, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(0),
            "bypass should apply target=0 even when below min threshold"
        );
    }

    #[test]
    fn apply_step_size_bypass_target_99_not_extreme() {
        let processor = setup_processor_with_last_duty(98);
        let function = create_test_function_with_bypass_extremes(5, 100, 0, 0, true);
        let data = create_test_data(function, 99, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result, None,
            "bypass should not fire for target=99 (not strictly extreme)"
        );
    }

    #[test]
    fn apply_step_size_bypass_target_1_not_extreme() {
        let processor = setup_processor_with_last_duty(2);
        let function = create_test_function_with_bypass_extremes(5, 100, 0, 0, true);
        let data = create_test_data(function, 1, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result, None,
            "bypass should not fire for target=1 (not strictly extreme)"
        );
    }

    #[test]
    fn apply_step_size_bypass_disabled_unchanged_behavior() {
        let processor = setup_processor_with_last_duty(98);
        let function = create_test_function(5, 100, 0, 0, true);
        let data = create_test_data(function, 100, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result, None,
            "with bypass disabled, increase below min should still return None"
        );
    }

    #[test]
    fn apply_step_size_bypass_increase_above_max_still_clamps() {
        let processor = setup_processor_with_last_duty(80);
        let function = create_test_function_with_bypass_extremes(2, 10, 0, 0, true);
        let data = create_test_data(function, 100, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(90),
            "max clamp must still apply when target=100 and diff > step_size_max"
        );
    }

    #[test]
    fn apply_step_size_bypass_decrease_above_max_still_clamps() {
        let processor = setup_processor_with_last_duty(20);
        let function = create_test_function_with_bypass_extremes(2, 100, 2, 10, true);
        let data = create_test_data(function, 0, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(10),
            "max clamp must still apply when target=0 and diff > step_size_max_decreasing"
        );
    }

    #[test]
    fn apply_step_size_bypass_asymmetric_decrease_to_0() {
        let processor = setup_processor_with_last_duty(10);
        let function = create_test_function_with_bypass_extremes(5, 100, 15, 100, true);
        let data = create_test_data(function, 0, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(0),
            "bypass should apply target=0 below the asymmetric decrease min"
        );
    }

    #[test]
    fn apply_step_size_bypass_safety_latch_no_hopping_extreme_applies() {
        // Bypass is independent of threshold_hopping: with hopping off and the safety latch
        // triggered, the normal path replays last_duty when below min.
        let processor = setup_processor_with_last_duty(98);
        let function = create_test_function_with_bypass_extremes(10, 100, 0, 0, false);
        let data = create_test_data(function, 100, true);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(100),
            "bypass should apply target=100 even with safety_latch and threshold_hopping=false"
        );
    }

    #[test]
    fn apply_step_size_bypass_last_equals_target_extreme() {
        // With no diff, bypass still re-applies the extreme. The device-level dedup handles
        // redundant writes; the post-processor just needs to not return None.
        let processor = setup_processor_with_last_duty(100);
        let function = create_test_function_with_bypass_extremes(5, 100, 0, 0, true);
        let data = create_test_data(function, 100, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(100),
            "bypass should re-apply target=100 even when diff is zero"
        );
    }

    #[test]
    fn apply_step_size_bypass_first_application_target_100() {
        use crate::engine::Processor;
        let processor = FunctionDutyThresholdPostProcessor::new();
        let profile_uid = "test-profile".to_string();
        processor.init_state(&profile_uid);
        let function = create_test_function_with_bypass_extremes(5, 100, 0, 0, true);
        let data = create_test_data(function, 100, false);

        let result = processor.apply_step_size_thresholds(&data);
        assert_eq!(
            result,
            Some(100),
            "first application should apply target=100 (bypass irrelevant here)"
        );
    }

    fn create_bypass_test_data(
        speed_profile: Vec<(f64, u8)>,
        step_size_min: u8,
    ) -> SpeedProfileData {
        let function = Function {
            step_size_min,
            kind: FunctionKind::Standard {
                deviance: Some(2.0),
                only_downward: Some(true),
                response_delay: Some(5),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        };
        let ideal_stack_size = calc_ideal_stack_size(&function, 1.0);
        SpeedProfileData {
            profile: std::rc::Rc::new(NormalizedGraphProfile {
                profile_uid: "test-profile".to_string(),
                profile_name: "Test Profile".to_string(),
                speed_profile,
                temp_source: TempSource {
                    device_uid: "test-device".to_string(),
                    temp_name: "test-temp".to_string(),
                },
                function,
                poll_rate: 1.0,
                ideal_stack_size,
                ..Default::default()
            }),
            temp: None,
            duty: None,
            processing_started: true,
            safety_latch_triggered: false,
        }
    }

    #[test]
    fn bypass_returns_false_when_temp_steady_and_duty_dropping_beyond_step() {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(50.0);
        metadata.last_applied_duty = Some(80);
        metadata.temp_hist_stack.push_back(50.0);
        // At 50C with profile (20,20)-(80,100), target duty = 60.
        // step_size_min=2 (symmetric), so threshold = 80-2 = 78.
        // 60 < 78, so neither condition fires.
        let mut data = create_bypass_test_data(vec![(20.0, 20), (80.0, 100)], 2);

        assert!(
            !FunctionStandardPreProcessor::should_bypass_for_upward_temp(&mut metadata, &mut data),
            "should not bypass when duty drops beyond step_decrease_min"
        );
    }

    #[test]
    fn bypass_returns_true_when_temp_steady_and_duty_within_step() {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(50.0);
        metadata.last_applied_duty = Some(62);
        metadata.temp_hist_stack.push_back(50.0);
        // At 50C with profile (20,20)-(80,100), target duty = 60.
        // step_size_min=5 (symmetric), so threshold = 62-5 = 57.
        // 60 >= 57, so duty condition fires.
        let mut data = create_bypass_test_data(vec![(20.0, 20), (80.0, 100)], 5);

        assert!(
            FunctionStandardPreProcessor::should_bypass_for_upward_temp(&mut metadata, &mut data),
            "should bypass when duty drop is within step_decrease_min"
        );
    }

    #[test]
    fn bypass_returns_true_when_temp_steady_and_duty_equal() {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(50.0);
        metadata.last_applied_duty = Some(60);
        metadata.temp_hist_stack.push_back(50.0);
        // At 50C with profile (20,20)-(80,100), target duty = 60.
        // 60 >= 60-2 = 58, so duty condition fires.
        let mut data = create_bypass_test_data(vec![(20.0, 20), (80.0, 100)], 2);

        assert!(
            FunctionStandardPreProcessor::should_bypass_for_upward_temp(&mut metadata, &mut data),
            "should bypass when target duty equals last applied duty"
        );
    }

    #[test]
    fn bypass_returns_false_when_temp_decreasing_and_duty_dropping_beyond_step() {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(50.0);
        metadata.last_applied_duty = Some(80);
        metadata.temp_hist_stack.push_back(45.0);
        // At 45C with profile (20,20)-(80,100), target duty = 53.
        // step_size_min=2 (symmetric), so threshold = 80-2 = 78.
        // 53 < 78, so neither condition fires.
        let mut data = create_bypass_test_data(vec![(20.0, 20), (80.0, 100)], 2);

        assert!(
            !FunctionStandardPreProcessor::should_bypass_for_upward_temp(&mut metadata, &mut data),
            "should not bypass when temp decreasing and duty drops beyond step"
        );
    }

    #[test]
    fn bypass_returns_true_when_temp_rising_even_if_duty_dropping() {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(49.0);
        metadata.last_applied_duty = Some(80);
        metadata.temp_hist_stack.push_back(50.0);
        // At 50C with profile (20,20)-(80,100), target duty = 60.
        // 60 < 80-2 = 78 (duty drops beyond step), but temp is rising
        // so bypass fires anyway.
        let mut data = create_bypass_test_data(vec![(20.0, 20), (80.0, 100)], 2);

        assert!(
            FunctionStandardPreProcessor::should_bypass_for_upward_temp(&mut metadata, &mut data),
            "should bypass when temp is rising even if duty would drop"
        );
    }

    #[test]
    fn bypass_returns_true_when_duty_above_last_even_if_temp_steady() {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(50.0);
        metadata.last_applied_duty = Some(20);
        metadata.temp_hist_stack.push_back(50.0);
        // At 50C with profile (20,20)-(80,100), target duty = 60.
        // 60 >= 20-2 = 18, so duty condition fires.
        let mut data = create_bypass_test_data(vec![(20.0, 20), (80.0, 100)], 2);

        assert!(
            FunctionStandardPreProcessor::should_bypass_for_upward_temp(&mut metadata, &mut data),
            "should bypass when target duty exceeds last applied even if temp steady"
        );
    }

    #[test]
    fn bypass_uses_asymmetric_step_decrease_min() {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(50.0);
        metadata.last_applied_duty = Some(65);
        metadata.temp_hist_stack.push_back(50.0);
        // At 50C with profile (20,20)-(80,100), target duty = 60.
        // step_size_min_decreasing=10, so threshold = 65-10 = 55.
        // 60 >= 55, so duty condition fires.
        let function = Function {
            step_size_min: 2,
            step_size_min_decreasing: 10,
            kind: FunctionKind::Standard {
                deviance: Some(2.0),
                only_downward: Some(true),
                response_delay: Some(5),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        };
        let ideal_stack_size = calc_ideal_stack_size(&function, 1.0);
        let mut data = SpeedProfileData {
            profile: std::rc::Rc::new(NormalizedGraphProfile {
                profile_uid: "test-profile".to_string(),
                profile_name: "Test Profile".to_string(),
                speed_profile: vec![(20.0, 20), (80.0, 100)],
                temp_source: TempSource {
                    device_uid: "test-device".to_string(),
                    temp_name: "test-temp".to_string(),
                },
                function,
                poll_rate: 1.0,
                ideal_stack_size,
                ..Default::default()
            }),
            temp: None,
            duty: None,
            processing_started: true,
            safety_latch_triggered: false,
        };

        assert!(
            FunctionStandardPreProcessor::should_bypass_for_upward_temp(&mut metadata, &mut data),
            "should use asymmetric step_size_min_decreasing"
        );
    }

    #[test]
    fn bypass_returns_false_when_no_duty_history() {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(30.0);
        metadata.temp_hist_stack.push_back(50.0);
        let mut data = create_bypass_test_data(vec![(20.0, 20), (80.0, 100)], 2);

        assert!(
            !FunctionStandardPreProcessor::should_bypass_for_upward_temp(&mut metadata, &mut data),
            "should not bypass when there is no duty history"
        );
    }

    #[test]
    fn bypass_returns_false_when_no_temp_history() {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(30.0);
        metadata.last_applied_duty = Some(20);
        let mut data = create_bypass_test_data(vec![(20.0, 20), (80.0, 100)], 2);

        assert!(
            !FunctionStandardPreProcessor::should_bypass_for_upward_temp(&mut metadata, &mut data),
            "should not bypass when there is no temp history"
        );
    }

    /// The curve is linear from 20C/20% to 80C/100%, so 50C interpolates to 60%.
    fn create_continuation_test_data(
        step_size_min: u8,
        step_size_max: u8,
        step_size_min_decreasing: u8,
        step_size_max_decreasing: u8,
    ) -> SpeedProfileData {
        let mut data = create_bypass_test_data(vec![(20.0, 20), (80.0, 100)], step_size_min);
        let profile = std::rc::Rc::get_mut(&mut data.profile).unwrap();
        profile.function.step_size_max = step_size_max;
        profile.function.step_size_min_decreasing = step_size_min_decreasing;
        profile.function.step_size_max_decreasing = step_size_max_decreasing;
        data
    }

    fn continuation_metadata(
        last_applied_temp: f64,
        last_applied_duty: Option<u8>,
    ) -> super::ChannelSettingMetadata {
        let mut metadata = super::ChannelSettingMetadata::new();
        metadata.last_applied_temp = Some(last_applied_temp);
        metadata.last_applied_duty = last_applied_duty;
        metadata
    }

    #[test]
    fn continue_stepping_fires_on_a_clamped_decrease() {
        // 50C targets 60%, the fan sits at 80%.
        let data = create_continuation_test_data(1, 100, 1, 1);
        let metadata = continuation_metadata(50.0, Some(80));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data),
            "a 20% remainder above the 1% min step must continue"
        );
    }

    #[test]
    fn continue_stepping_fires_on_a_clamped_increase() {
        // 50C targets 60%, the fan sits at 40%.
        let data = create_continuation_test_data(1, 1, 1, 1);
        let metadata = continuation_metadata(50.0, Some(40));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data),
            "a 20% remainder above the 1% min step must continue"
        );
    }

    #[test]
    fn continue_stepping_stops_on_target() {
        // Without this the chain would run and re-write the same duty forever.
        let data = create_continuation_test_data(1, 100, 1, 1);
        let metadata = continuation_metadata(50.0, Some(60));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data).not(),
            "an exact target match must not continue"
        );
    }

    #[test]
    fn continue_stepping_stops_below_the_min_decreasing_step() {
        // 50C targets 60%, the fan sits at 65%, min decreasing step is 10.
        let data = create_continuation_test_data(2, 100, 10, 20);
        let metadata = continuation_metadata(50.0, Some(65));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data).not(),
            "a 5% remainder under the 10% min decreasing step must not continue"
        );
    }

    #[test]
    fn continue_stepping_stops_below_the_min_increasing_step() {
        // 50C targets 60%, the fan sits at 55%, min increasing step is 10.
        let data = create_continuation_test_data(10, 20, 0, 0);
        let metadata = continuation_metadata(50.0, Some(55));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data).not(),
            "a 5% remainder under the 10% min increasing step must not continue"
        );
    }

    #[test]
    fn continue_stepping_uses_the_symmetric_min_step() {
        // With step_size_min_decreasing=0 the decrease side must mirror step_size_min,
        // matching determine_step_sizes.
        let data = create_continuation_test_data(10, 100, 0, 0);
        let metadata = continuation_metadata(50.0, Some(65));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data).not(),
            "the symmetric min step must apply to the decrease side"
        );
    }

    #[test]
    fn continue_stepping_skips_interpolation_without_a_max_clamp() {
        // The fast path is verified through behaviour: a remainder that would otherwise
        // continue must not.
        let data = create_continuation_test_data(2, 100, 0, 0);
        let metadata = continuation_metadata(50.0, Some(80));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data).not(),
            "a max step of 100 never clamps, so there is nothing to continue"
        );
    }

    #[test]
    fn continue_stepping_fires_when_only_one_direction_is_clamped() {
        let data = create_continuation_test_data(2, 100, 1, 1);
        let metadata = continuation_metadata(50.0, Some(80));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data),
            "a clamped decrease must continue even when the increase is free"
        );
    }

    #[test]
    fn continue_stepping_fires_below_the_min_step_at_an_extreme_target() {
        // Without the continuation the last remainder stalls on the 30 second safety latch,
        // which is the exact symptom this fix exists to remove.
        // 80C targets 100%, the fan sits at 95%, min increasing step is 10.
        let mut data = create_continuation_test_data(10, 20, 0, 0);
        std::rc::Rc::get_mut(&mut data.profile)
            .unwrap()
            .function
            .bypass_min_at_extremes = true;
        let metadata = continuation_metadata(80.0, Some(95));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data),
            "a sub-min remainder at an extreme target must continue"
        );
    }

    #[test]
    fn continue_stepping_stops_below_the_min_step_without_extreme_bypass() {
        let data = create_continuation_test_data(10, 20, 0, 0);
        let metadata = continuation_metadata(80.0, Some(95));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data).not(),
            "the extreme bypass must not apply when the option is disabled"
        );
    }

    #[test]
    fn continue_stepping_ignores_extreme_bypass_off_the_extremes() {
        // 50C targets 60%, the fan sits at 65%, min decreasing step is 10.
        let mut data = create_continuation_test_data(2, 100, 10, 20);
        std::rc::Rc::get_mut(&mut data.profile)
            .unwrap()
            .function
            .bypass_min_at_extremes = true;
        let metadata = continuation_metadata(50.0, Some(65));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data).not(),
            "a mid-curve target must not use the extreme bypass"
        );
    }

    #[test]
    fn continue_stepping_stops_without_duty_history() {
        let data = create_continuation_test_data(1, 100, 1, 1);
        let metadata = continuation_metadata(50.0, None);

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data).not(),
            "no duty history must not continue"
        );
    }

    #[test]
    fn continue_stepping_stops_on_an_empty_speed_profile() {
        // Goal: an empty curve cannot be interpolated, so refuse rather than
        // ramp toward the 0% that interpolate_profile returns for one.
        let mut data = create_continuation_test_data(1, 100, 1, 1);
        std::rc::Rc::get_mut(&mut data.profile)
            .unwrap()
            .speed_profile
            .clear();
        let metadata = continuation_metadata(50.0, Some(80));

        assert!(
            FunctionStandardPreProcessor::should_continue_stepping(&metadata, &data).not(),
            "an empty speed profile must not continue"
        );
    }

    #[test]
    fn test_calc_ideal_stack_size_zero_delay_clamps_to_min() {
        // A zero response_delay still leaves room for one temp, since the stack is what the
        // hysteresis reads from.
        let function = Function {
            kind: FunctionKind::Standard {
                deviance: None,
                only_downward: None,
                response_delay: Some(0),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        };
        let size = calc_ideal_stack_size(&function, 1.0);
        assert_eq!(size, MIN_TEMP_HIST_STACK_SIZE as usize);
    }

    #[test]
    fn test_calc_ideal_stack_size_exact() {
        // response_delay=5 with poll_rate=1.0 gives exactly 5, not 6 (the old off-by-one
        // behavior).
        let function = Function {
            kind: FunctionKind::Standard {
                deviance: None,
                only_downward: None,
                response_delay: Some(5),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        };
        let size = calc_ideal_stack_size(&function, 1.0);
        assert_eq!(size, 5);
    }

    #[test]
    fn test_calc_ideal_stack_size_fractional_poll() {
        // response_delay=3 / poll_rate=0.5 = 6.0 (exact, no rounding needed).
        let function = Function {
            kind: FunctionKind::Standard {
                deviance: None,
                only_downward: None,
                response_delay: Some(3),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        };
        let size = calc_ideal_stack_size(&function, 0.5);
        assert_eq!(size, 6);
    }

    #[test]
    fn stabilization_window_samples_cover_the_window_plus_the_current_target() {
        assert_eq!(calc_stabilization_window_samples(0, 1.0), 1);
        assert_eq!(calc_stabilization_window_samples(0, 0.5), 1);
        assert_eq!(calc_stabilization_window_samples(3, 1.0), 4);
        assert_eq!(calc_stabilization_window_samples(3, 0.5), 7);
        assert_eq!(calc_stabilization_window_samples(3, 1.5), 3);
        assert_eq!(calc_stabilization_window_samples(3, 2.5), 3);
        assert_eq!(calc_stabilization_window_samples(300, 5.0), 61);
        assert_eq!(calc_stabilization_window_samples(300, 0.5), 601);
        assert_eq!(
            calc_stabilization_window_samples(
                STABILIZATION_WINDOW_DOWN_SECONDS_MAX,
                POLL_RATE_SECONDS_MIN
            ),
            STABILIZATION_WINDOW_SAMPLES_MAX,
            "the longest window at the fastest poll rate must fit uncut"
        );
    }

    /// Feeds `targets` one tick each, applying every output, and returns the outputs.
    fn stabilized_outputs(
        targets: &[Duty],
        up_samples: usize,
        down_samples: usize,
        start_duty: Duty,
    ) -> Vec<Duty> {
        let mut window = VecDeque::with_capacity(STABILIZATION_WINDOW_SAMPLES_MAX);
        let mut last_applied_duty = start_duty;
        targets
            .iter()
            .map(|&target_duty| {
                last_applied_duty = stabilize_target_duty(
                    &mut window,
                    Some(last_applied_duty),
                    target_duty,
                    up_samples,
                    down_samples,
                );
                last_applied_duty
            })
            .collect()
    }

    /// Ticks after a step from 75 to 50 until the output follows, with only a down window.
    fn ticks_to_follow_a_drop(window_seconds: u16, poll_rate: f64) -> usize {
        let down_samples = calc_stabilization_window_samples(window_seconds, poll_rate);
        let mut targets = vec![75; down_samples];
        targets.extend([50].repeat(down_samples + 1));
        let outputs = stabilized_outputs(&targets, 1, down_samples, 75);
        outputs.iter().position(|&duty| duty == 50).unwrap() - down_samples
    }

    #[test]
    fn a_drop_lands_on_the_first_tick_at_or_after_the_window() {
        assert_eq!(ticks_to_follow_a_drop(0, 1.0), 0);
        assert_eq!(ticks_to_follow_a_drop(3, 1.0), 3);
        // 3s at 0.5s and 1.5s ticks is exactly 6 and 2 ticks.
        assert_eq!(ticks_to_follow_a_drop(3, 0.5), 6);
        assert_eq!(ticks_to_follow_a_drop(3, 1.5), 2);
        // 3s at 2.5s ticks is 1.2 ticks, so the drop lands at 5s.
        assert_eq!(ticks_to_follow_a_drop(3, 2.5), 2);
    }

    #[test]
    fn an_up_window_ignores_a_spike_shorter_than_itself() {
        let outputs = stabilized_outputs(&[50, 80, 80, 50, 50], 4, 1, 50);
        assert_eq!(outputs, vec![50, 50, 50, 50, 50]);
    }

    #[test]
    fn an_up_window_follows_a_sustained_rise_at_its_lowest_target() {
        let outputs = stabilized_outputs(&[50, 60, 70, 80, 80, 80], 4, 1, 50);
        assert_eq!(outputs, vec![50, 50, 50, 50, 60, 70]);
    }

    #[test]
    fn a_down_window_goes_from_a_dip_straight_to_the_later_target() {
        // The 75C, 50C, 62C path from the stabilization window design, on a duty = temp curve.
        let outputs = stabilized_outputs(&[75, 50, 50, 62, 62, 62, 62, 62], 1, 4, 75);
        assert_eq!(outputs, vec![75, 75, 75, 75, 62, 62, 62, 62]);
    }

    #[test]
    fn a_down_window_follows_a_rise_at_once() {
        let outputs = stabilized_outputs(&[50, 80], 1, 61, 50);
        assert_eq!(outputs, vec![50, 80]);
    }

    #[test]
    fn a_window_starts_from_the_last_applied_duty() {
        // The step limiter left the fan at 60 or 90, short of an 80 target the windows agree on.
        let mut window = VecDeque::from([80, 80]);
        let duty = stabilize_target_duty(&mut window, Some(60), 80, 1, 4);
        assert_eq!(duty, 80);
        let duty = stabilize_target_duty(&mut window, Some(90), 80, 4, 1);
        assert_eq!(duty, 80);
    }

    #[test]
    fn a_window_never_grows_past_its_longest_span() {
        let mut window = VecDeque::with_capacity(STABILIZATION_WINDOW_SAMPLES_MAX);
        let capacity = window.capacity();
        for target_duty in 0..=MAX_DUTY {
            stabilize_target_duty(&mut window, None, target_duty, 3, 5);
            assert!(window.len() <= 5);
        }
        assert_eq!(window, VecDeque::from([96, 97, 98, 99, 100]));
        assert_eq!(window.capacity(), capacity);
    }

    fn windowed_profile(up_seconds: u8, down_seconds: u16) -> std::rc::Rc<NormalizedGraphProfile> {
        let function = Function {
            kind: FunctionKind::Standard {
                deviance: Some(0.0),
                only_downward: Some(false),
                response_delay: Some(0),
                stabilization_window_up: up_seconds,
                stabilization_window_down: down_seconds,
            },
            ..Default::default()
        };
        std::rc::Rc::new(NormalizedGraphProfile {
            profile_uid: "test-profile".to_string(),
            ideal_stack_size: calc_ideal_stack_size(&function, 1.0),
            stabilization_window_up_samples: calc_stabilization_window_samples(
                u16::from(up_seconds),
                1.0,
            ),
            stabilization_window_down_samples: calc_stabilization_window_samples(down_seconds, 1.0),
            function,
            ..Default::default()
        })
    }

    fn window_processor_with_last_duty(
        last_applied_duty: Duty,
    ) -> FunctionStabilizationWindowProcessor {
        use crate::engine::Processor;
        let pre_processor = FunctionStandardPreProcessor::new(std::rc::Rc::new(HashMap::new()));
        pre_processor.init_state(&"test-profile".to_string());
        pre_processor
            .channel_settings_metadata
            .borrow_mut()
            .get_mut("test-profile")
            .unwrap()
            .last_applied_duty = Some(last_applied_duty);
        pre_processor.create_stabilization_window_processor()
    }

    fn window_tick(
        processor: &FunctionStabilizationWindowProcessor,
        profile: &std::rc::Rc<NormalizedGraphProfile>,
        target_duty: Option<Duty>,
    ) -> Option<Duty> {
        window_tick_with_latch(processor, profile, target_duty, false)
    }

    fn window_tick_with_latch(
        processor: &FunctionStabilizationWindowProcessor,
        profile: &std::rc::Rc<NormalizedGraphProfile>,
        target_duty: Option<Duty>,
        safety_latch_triggered: bool,
    ) -> Option<Duty> {
        use crate::engine::Processor;
        let mut data = SpeedProfileData {
            profile: std::rc::Rc::clone(profile),
            temp: None,
            duty: target_duty,
            processing_started: true,
            safety_latch_triggered,
        };
        processor.process(&mut data).duty
    }

    #[test]
    fn a_held_tick_repeats_the_last_target_and_sets_only_a_change() {
        let profile = windowed_profile(0, 2);
        let processor = window_processor_with_last_duty(75);
        assert_eq!(window_tick(&processor, &profile, Some(75)), None);
        assert_eq!(window_tick(&processor, &profile, Some(50)), None);
        assert_eq!(window_tick(&processor, &profile, None), None);
        assert_eq!(window_tick(&processor, &profile, None), Some(50));
    }

    #[test]
    fn a_hold_sets_a_duty_only_for_the_safety_latch() {
        let profile = windowed_profile(0, 60);
        let processor = window_processor_with_last_duty(100);
        assert_eq!(window_tick(&processor, &profile, Some(100)), None);
        assert_eq!(window_tick(&processor, &profile, Some(80)), None);
        assert_eq!(
            window_tick_with_latch(&processor, &profile, Some(80), true),
            Some(100)
        );
    }

    #[test]
    fn a_held_tick_with_no_target_yet_sets_nothing() {
        let profile = windowed_profile(3, 3);
        let processor = window_processor_with_last_duty(75);
        assert_eq!(window_tick(&processor, &profile, None), None);
    }

    #[test]
    fn a_restarted_window_passes_the_next_target_straight_through() {
        use crate::engine::Processor;
        let profile = windowed_profile(0, 60);
        let processor = window_processor_with_last_duty(75);
        assert_eq!(window_tick(&processor, &profile, Some(75)), None);
        assert_eq!(window_tick(&processor, &profile, Some(50)), None);
        processor.init_state(&"test-profile".to_string());
        assert_eq!(window_tick(&processor, &profile, Some(50)), Some(50));
    }

    #[test]
    fn the_window_applies_only_to_a_windowed_standard_function() {
        use crate::engine::Processor;
        let processor = window_processor_with_last_duty(50);
        let data = |profile| SpeedProfileData {
            profile,
            temp: None,
            duty: Some(50),
            processing_started: true,
            safety_latch_triggered: false,
        };
        assert!(processor.is_applicable(&data(windowed_profile(3, 0))));
        assert!(processor.is_applicable(&data(windowed_profile(0, 3))));
        assert!(processor.is_applicable(&data(windowed_profile(0, 0))).not());
        let identity = std::rc::Rc::new(NormalizedGraphProfile::default());
        assert!(processor.is_applicable(&data(identity)).not());
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_window_tick_allocates_nothing() {
        let profile = windowed_profile(30, 300);
        let processor = window_processor_with_last_duty(50);
        for target_duty in 0..=MAX_DUTY {
            window_tick(&processor, &profile, Some(target_duty));
        }

        let (_, allocations) = crate::alloc_count::count_allocations(|| {
            for target_duty in 0..=MAX_DUTY {
                window_tick(&processor, &profile, Some(target_duty));
                window_tick(&processor, &profile, None);
            }
        });

        assert_eq!(allocations, 0);
    }

    struct HysteresisTest {
        profile: std::rc::Rc<NormalizedGraphProfile>,
        processor: FunctionStandardPreProcessor,
        source: std::rc::Rc<std::cell::RefCell<crate::device::Device>>,
    }

    impl HysteresisTest {
        /// A response delay of 3 ticks.
        fn new(source_exists: bool) -> Self {
            use crate::device::{Device, DeviceInfo, DeviceType};
            use crate::engine::Processor;
            let profile = create_test_profile(Function {
                kind: FunctionKind::Standard {
                    deviance: Some(2.0),
                    only_downward: Some(false),
                    response_delay: Some(3),
                    stabilization_window_up: 0,
                    stabilization_window_down: 0,
                },
                ..Default::default()
            });
            assert_eq!(profile.ideal_stack_size, 3);
            let source = std::rc::Rc::new(std::cell::RefCell::new(Device::new(
                "test-device".to_string(),
                DeviceType::Hwmon,
                0,
                None,
                DeviceInfo::default(),
                None,
                1.0,
            )));
            let mut devices = HashMap::new();
            if source_exists {
                devices.insert("test-device".to_string(), std::rc::Rc::clone(&source));
            }
            let processor = FunctionStandardPreProcessor::new(std::rc::Rc::new(devices));
            processor.init_state(&profile.profile_uid);
            Self {
                profile,
                processor,
                source,
            }
        }

        /// Stores a status, without the sensor for `None`.
        fn report(&self, reading: Option<f64>) {
            use crate::device::{Status, TempStatus};
            let temps = reading.map(|temp| TempStatus {
                name: "test-temp".to_string(),
                temp,
            });
            self.source.borrow_mut().set_status(Status {
                temps: temps.into_iter().collect(),
                ..Default::default()
            });
        }

        /// The temp that one tick applies.
        fn process(&self) -> Option<f64> {
            use crate::engine::Processor;
            let mut data = SpeedProfileData {
                profile: std::rc::Rc::clone(&self.profile),
                temp: None,
                duty: None,
                processing_started: true,
                safety_latch_triggered: false,
            };
            self.processor.process(&mut data);
            data.temp
        }

        fn ticks(&self, reading: Option<f64>, tick_count: usize) -> Vec<Option<f64>> {
            (0..tick_count)
                .map(|_| {
                    self.report(reading);
                    self.process()
                })
                .collect()
        }
    }

    #[test]
    fn a_missing_temp_source_applies_the_emergency_temp_on_the_first_run() {
        let no_device = HysteresisTest::new(false);
        assert_eq!(no_device.process(), Some(100.0));

        let no_history = HysteresisTest::new(true);
        assert_eq!(no_history.process(), Some(100.0));

        let no_sensor = HysteresisTest::new(true);
        assert_eq!(no_sensor.ticks(None, 1), [Some(100.0)]);
    }

    #[test]
    fn a_temp_source_lost_and_found_goes_through_the_response_delay() {
        let t = HysteresisTest::new(true);
        assert_eq!(t.ticks(Some(50.0), 3), [Some(50.0), None, None]);
        assert_eq!(t.ticks(None, 3), [None, None, Some(100.0)]);
        assert_eq!(t.ticks(Some(50.0), 3), [None, None, Some(50.0)]);
    }

    #[cfg(feature = "gated-tests")]
    fn standard_profile(only_downward: bool) -> std::rc::Rc<NormalizedGraphProfile> {
        let function = Function {
            kind: FunctionKind::Standard {
                deviance: Some(2.0),
                only_downward: Some(only_downward),
                response_delay: Some(30),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            },
            ..Default::default()
        };
        let mut profile = std::rc::Rc::unwrap_or_clone(create_test_profile(function));
        profile.speed_profile = vec![(0.0, 0), (100.0, 100)];
        std::rc::Rc::new(profile)
    }

    /// Returns the allocations of each tick, and the temp stack's final length.
    #[cfg(feature = "gated-tests")]
    fn standard_tick_allocations(
        profile: &std::rc::Rc<NormalizedGraphProfile>,
        temps_celsius: &[f64],
    ) -> (Vec<u64>, usize) {
        use crate::device::{Device, DeviceInfo, DeviceType, Status, TempStatus};
        use crate::engine::Processor;
        let device = std::rc::Rc::new(std::cell::RefCell::new(Device::new(
            "test-device".to_string(),
            DeviceType::Hwmon,
            0,
            None,
            DeviceInfo::default(),
            None,
            1.0,
        )));
        let processor = FunctionStandardPreProcessor::new(std::rc::Rc::new(HashMap::from([(
            "test-device".to_string(),
            std::rc::Rc::clone(&device),
        )])));
        processor.init_state(&profile.profile_uid);
        // A duty above every target lets the falling temps reach the stack with only_downward.
        processor
            .channel_settings_metadata
            .borrow_mut()
            .get_mut(&profile.profile_uid)
            .unwrap()
            .last_applied_duty = Some(MAX_DUTY);

        let mut allocations_per_tick = Vec::with_capacity(temps_celsius.len());
        for &temp in temps_celsius {
            device.borrow_mut().set_status(Status {
                temps: vec![TempStatus {
                    name: "test-temp".to_string(),
                    temp,
                }],
                ..Default::default()
            });
            let mut data = SpeedProfileData {
                profile: std::rc::Rc::clone(profile),
                temp: None,
                duty: None,
                processing_started: true,
                safety_latch_triggered: false,
            };
            let (_, allocations) = crate::alloc_count::count_allocations(|| {
                processor.process(&mut data);
            });
            allocations_per_tick.push(allocations);
        }
        let metadata = processor.channel_settings_metadata.borrow();
        let stack_len = metadata[&profile.profile_uid].temp_hist_stack.len();
        (allocations_per_tick, stack_len)
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_standard_tick_allocates_only_on_the_first_run() {
        // Falling temps fill the stack, the rise clears it with only_downward, then it refills.
        let falling = (0..50).map(|tick| 90.0 - f64::from(tick));
        let temps_celsius: Vec<f64> = falling.clone().chain([95.0]).chain(falling).collect();
        for only_downward in [false, true] {
            let profile = standard_profile(only_downward);
            assert_eq!(profile.ideal_stack_size, 30);

            let (allocations, stack_len) = standard_tick_allocations(&profile, &temps_celsius);

            assert_eq!(stack_len, profile.ideal_stack_size);
            assert_eq!(allocations[0], 1, "the stack is reserved up front");
            assert!(allocations[1..].iter().all(|&count| count == 0));
        }
    }

    // Random inputs differ per run, so these run in CI only, not in distro builds.
    #[cfg(feature = "gated-tests")]
    mod properties {
        use super::*;
        use proptest::prelude::*;

        fn any_targets() -> impl Strategy<Value = Vec<Duty>> {
            prop::collection::vec(0..=MAX_DUTY, 1..200)
        }

        proptest! {
            #![proptest_config(crate::property::config())]

            #[test]
            fn windows_of_zero_seconds_pass_every_target_through(
                targets in any_targets(),
                start_duty in 0..=MAX_DUTY,
            ) {
                let outputs = stabilized_outputs(&targets, 1, 1, start_duty);
                prop_assert_eq!(outputs, targets);
            }

            #[test]
            fn a_down_window_never_drops_below_the_current_target(
                targets in any_targets(),
                last_applied_duties in prop::collection::vec(
                    prop::option::of(0..=MAX_DUTY),
                    200,
                ),
                down_samples in 1..=STABILIZATION_WINDOW_SAMPLES_MAX,
            ) {
                let mut window = VecDeque::with_capacity(STABILIZATION_WINDOW_SAMPLES_MAX);
                for (&target_duty, &last_applied_duty) in
                    targets.iter().zip(&last_applied_duties)
                {
                    let duty = stabilize_target_duty(
                        &mut window,
                        last_applied_duty,
                        target_duty,
                        1,
                        down_samples,
                    );
                    prop_assert!(duty >= target_duty);
                }
            }

            #[test]
            fn an_up_window_never_rises_above_the_current_target(
                targets in any_targets(),
                last_applied_duties in prop::collection::vec(
                    prop::option::of(0..=MAX_DUTY),
                    200,
                ),
                up_samples in 1..=calc_stabilization_window_samples(30, 0.5),
            ) {
                let mut window = VecDeque::with_capacity(STABILIZATION_WINDOW_SAMPLES_MAX);
                for (&target_duty, &last_applied_duty) in
                    targets.iter().zip(&last_applied_duties)
                {
                    let duty = stabilize_target_duty(
                        &mut window,
                        last_applied_duty,
                        target_duty,
                        up_samples,
                        1,
                    );
                    prop_assert!(duty <= target_duty);
                }
            }
        }
    }
}

// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ops::Not;
use std::rc::Rc;

use crate::calibration::{self, effective_speed_options, CalibrationStore, FanStateMap};
use crate::config::Config;
use crate::device::{ChannelName, DeviceUID, Duty, UID};
use crate::engine::commanders::{spawn_duty_writes, DutyBuffer};
use crate::engine::main::DutyWritersByType;
use crate::engine::processors::functions::{
    calc_ideal_stack_size, calc_stabilization_window_samples, FunctionDutyThresholdPostProcessor,
    FunctionIdentityPreProcessor, FunctionSafetyLatchProcessor,
    FunctionStabilizationWindowProcessor, FunctionStandardPostProcessor,
    FunctionStandardPreProcessor,
};
use crate::engine::processors::profiles::GraphProcessor;
use crate::engine::{
    end_schedule, utils, ChannelDuty, DeviceChannelProfileSetting, NormalizedGraphProfile,
    Processor, ScheduledChannel, SpeedProfileData,
};
use crate::repositories::repository::VoidedWrite;
use crate::setting::{Function, FunctionUID, Profile, ProfileType, ProfileUID};
use crate::AllDevices;
use anyhow::{anyhow, Context, Result};
use futures_util::future::join_all;
use log::{debug, info, warn};
use moro_local::Scope;

/// Tracks which device channels are in a run of failing duty writes.
///
/// A device that stops answering fails every write on every tick. Ungated, that produced ~9,000
/// identical lines in one user's journal, enough that pasting it into an issue truncated. Only the
/// start and the end of a run are worth a line; the repository owns the escalation and the
/// `error!` that goes with giving up. Bounded by the number of scheduled device channels.
#[derive(Debug, Default)]
struct WriteFailureLog {
    failing_channels_by_device: HashMap<DeviceUID, HashSet<ChannelName>>,
}

impl WriteFailureLog {
    /// Returns `true` when this failure starts a new run and should be logged, `false` while a
    /// run for this channel is already in progress.
    ///
    /// A run repeats on every tick, so it is found by borrowed lookups; keys are copied only when
    /// a run starts.
    fn record_failure(&mut self, device_uid: &UID, channel_name: &str) -> bool {
        if let Some(failing_channels) = self.failing_channels_by_device.get_mut(device_uid) {
            if failing_channels.contains(channel_name) {
                return false;
            }
            return failing_channels.insert(channel_name.to_string());
        }
        self.failing_channels_by_device.insert(
            device_uid.clone(),
            HashSet::from([channel_name.to_string()]),
        );
        true
    }

    /// Returns `true` when this ends a run and recovery should be logged, `false` when the
    /// channel was not failing.
    ///
    /// Borrowed lookups throughout: this runs on every successful write on every tick, so it must
    /// not allocate a key to discover that nothing is wrong.
    fn record_success(&mut self, device_uid: &UID, channel_name: &str) -> bool {
        let Some(failing_channels) = self.failing_channels_by_device.get_mut(device_uid) else {
            return false;
        };
        let was_failing = failing_channels.remove(channel_name);
        if failing_channels.is_empty() {
            self.failing_channels_by_device.remove(device_uid);
        }
        was_failing
    }
}

struct ProcessorCollection {
    fun_safety_latch: FunctionSafetyLatchProcessor,
    fun_identity_pre: FunctionIdentityPreProcessor,
    fun_std_pre: FunctionStandardPreProcessor,
    graph_proc: GraphProcessor,
    fun_stabilization_window: FunctionStabilizationWindowProcessor,
    fun_duty_thresh_post: FunctionDutyThresholdPostProcessor,
    fun_std_post: FunctionStandardPostProcessor,
}

/// Schedules speeds on devices in relation to temperature sources that are not supported on
/// the device itself. For ex. Fan and Pump controls based on CPU Temp,
/// or profile speed settings for devices that only support fixed speeds.
pub struct GraphProfileCommander {
    all_devices: AllDevices,
    duty_writers_by_type: DutyWritersByType,
    scheduled_settings: RefCell<HashMap<Rc<NormalizedGraphProfile>, HashSet<ScheduledChannel>>>,
    config: Rc<Config>,
    processors: ProcessorCollection,
    /// Lets other Profiles use the output of a Graph Profile.
    pub process_output_cache: RefCell<HashMap<ProfileUID, Option<Duty>>>,
    calibration_store: Rc<CalibrationStore>,
    fan_state_map: Rc<FanStateMap>,
    write_failure_log: RefCell<WriteFailureLog>,
    duty_buffer: DutyBuffer,
    /// Being handed to another setting, so no Profile may write to them.
    paused_channels: RefCell<HashSet<DeviceChannelProfileSetting>>,
}

impl GraphProfileCommander {
    pub fn new(
        all_devices: AllDevices,
        duty_writers_by_type: DutyWritersByType,
        config: Rc<Config>,
        calibration_store: Rc<CalibrationStore>,
        fan_state_map: Rc<FanStateMap>,
    ) -> Self {
        Self {
            duty_writers_by_type,
            scheduled_settings: RefCell::new(HashMap::new()),
            config,
            processors: {
                let fun_std_pre = FunctionStandardPreProcessor::new(all_devices.clone());
                let fun_std_post = fun_std_pre.create_post_processor();
                let fun_stabilization_window = fun_std_pre.create_stabilization_window_processor();
                ProcessorCollection {
                    fun_safety_latch: FunctionSafetyLatchProcessor::new(),
                    fun_identity_pre: FunctionIdentityPreProcessor::new(all_devices.clone()),
                    fun_std_pre,
                    graph_proc: GraphProcessor::new(),
                    fun_stabilization_window,
                    fun_duty_thresh_post: FunctionDutyThresholdPostProcessor::new(),
                    fun_std_post,
                }
            },
            all_devices,
            process_output_cache: RefCell::new(HashMap::new()),
            calibration_store,
            fan_state_map,
            write_failure_log: RefCell::new(WriteFailureLog::default()),
            duty_buffer: DutyBuffer::default(),
            paused_channels: RefCell::new(HashSet::new()),
        }
    }

    /// This is called on both the initial setting of Settings and when a Profile is updated
    pub fn schedule_setting(
        &self,
        device_channel: DeviceChannelProfileSetting,
        profile: &Profile,
    ) -> Result<()> {
        if profile.p_type() != ProfileType::Graph {
            return Err(anyhow!(
                "Only Graph Profiles are supported for scheduling in the GraphProfileCommander"
            ));
        }
        let normalized_profile_setting = self.normalize_profile_setting(
            device_channel.device_uid(),
            device_channel.channel_name(),
            profile,
        )?;
        let mut settings_lock = self.scheduled_settings.borrow_mut();
        if let Some(mut existing_device_channels) =
            settings_lock.remove(&normalized_profile_setting)
        {
            // We replace the existing NormalizedGraphProfile if it exists to make sure it's
            // internal settings are up-to-date
            existing_device_channels.insert(ScheduledChannel::new(device_channel));
            settings_lock.insert(
                Rc::new(normalized_profile_setting),
                existing_device_channels,
            );
            // When applying a profile to an additional device_channel, we re-init the safety
            // latch so that the setting is applied right away.
            self.processors.fun_safety_latch.init_state(&profile.uid);
            // Any reschedule restarts the windows, so an edit takes effect at once. The windows
            // are kept per Profile, not per channel, so this also releases a hold on the
            // Profile's other channels.
            self.processors
                .fun_stabilization_window
                .init_state(&profile.uid);
        } else {
            let mut new_device_channels = HashSet::new();
            new_device_channels.insert(ScheduledChannel::new(device_channel));
            settings_lock.insert(Rc::new(normalized_profile_setting), new_device_channels);
            self.processors.fun_safety_latch.init_state(&profile.uid);
            self.processors
                .fun_duty_thresh_post
                .init_state(&profile.uid);
            self.processors.fun_std_pre.init_state(&profile.uid);
            self.process_output_cache
                .borrow_mut()
                .insert(profile.uid.clone(), None);
        }
        Ok(())
    }

    /// `schedule_setting` fails as this does, such as when the temp source's device is gone.
    pub fn verify_schedulable(
        &self,
        device_uid: &DeviceUID,
        channel_name: &str,
        profile: &Profile,
    ) -> Result<()> {
        self.normalize_profile_setting(device_uid, channel_name, profile)
            .map(drop)
    }

    pub fn clear_channel_setting(&self, device_uid: &DeviceUID, channel_name: &str) {
        // The mix commander schedules multiple profiles for the same channel.
        let mut profiles_to_remove = HashSet::new();
        let device_channel_setting = DeviceChannelProfileSetting::key(device_uid, channel_name);
        let mut scheduled_settings_lock = self.scheduled_settings.borrow_mut();
        for (profile, device_channels) in scheduled_settings_lock.iter_mut() {
            end_schedule(device_channels, &device_channel_setting);
            if device_channels.is_empty() {
                self.processors
                    .fun_safety_latch
                    .clear_state(&profile.profile_uid);
                self.processors
                    .fun_duty_thresh_post
                    .clear_state(&profile.profile_uid);
                self.processors
                    .fun_std_pre
                    .clear_state(&profile.profile_uid);
                self.process_output_cache
                    .borrow_mut()
                    .remove(&profile.profile_uid);
                profiles_to_remove.insert(profile.profile_uid.clone());
            }
        }
        scheduled_settings_lock
            .retain(|profile, _| profiles_to_remove.contains(&profile.profile_uid).not());
    }

    /// Has the next tick write the channel's duty, also an unchanged one. Returns whether a Profile
    /// is scheduled on the channel at all.
    pub fn rewrite_next_tick(&self, channel: &DeviceChannelProfileSetting) -> bool {
        let mut is_scheduled = false;
        for (profile, device_channels) in self.scheduled_settings.borrow().iter() {
            if device_channels.contains(channel) {
                self.processors
                    .fun_safety_latch
                    .init_state(&profile.profile_uid);
                is_scheduled = true;
            }
        }
        is_scheduled
    }

    pub fn is_scheduled(&self, channel: &DeviceChannelProfileSetting) -> bool {
        let scheduled = self.scheduled_settings.borrow();
        scheduled
            .values()
            .any(|channels| channels.contains(channel))
    }

    pub fn pause(&self, channel: DeviceChannelProfileSetting) {
        self.paused_channels.borrow_mut().insert(channel);
    }

    pub fn unpause(&self, channel: &DeviceChannelProfileSetting) {
        self.paused_channels.borrow_mut().remove(channel);
    }

    /// This should be called first and only once per update cycle.
    pub fn process_all_profiles(&self) {
        let mut output_cache_lock = self.process_output_cache.borrow_mut();
        for normalized_profile in self.scheduled_settings.borrow().keys() {
            let optional_duty_to_set = self.process_speed_setting(normalized_profile);
            if let Some(cache) = output_cache_lock.get_mut(&normalized_profile.profile_uid) {
                *cache = optional_duty_to_set;
            }
        }
    }

    pub fn update_speeds<'s>(&'s self, scope: &'s Scope<'s, 's, Result<()>>) {
        let mut duties = self.duty_buffer.take();
        self.collect_processed_outputs(&mut duties);
        spawn_duty_writes(scope, self, &self.duty_buffer, duties);
    }

    /// Writes one tick's duties: each device's channels in turn, all devices at once, so a slow
    /// device holds up no other. Used by every profile commander.
    pub async fn apply_duties(&self, duties: &mut [ChannelDuty]) {
        // Unstable: a stable sort allocates a buffer, and the order within a device is free.
        duties.sort_unstable_by(|(left, _), (right, _)| left.device_uid().cmp(right.device_uid()));
        let same_device = |(left, _): &ChannelDuty, (right, _): &ChannelDuty| {
            left.device_uid() == right.device_uid()
        };
        let device_count = duties.chunk_by(same_device).count();
        debug_assert!(device_count <= duties.len());
        let duties = &*duties;
        // Indexed by a range, so `join_all` sees an exact length and sizes its buffer once.
        join_all((0..device_count).map(|device_index| {
            let device_duties = duties
                .chunk_by(same_device)
                .nth(device_index)
                .unwrap_or_default();
            debug_assert!(device_duties.is_empty().not(), "every chunk holds a duty");
            async move {
                for (channel, duty) in device_duties {
                    // Something else may have taken the channel over during an earlier write.
                    if channel.has_ended() || self.paused_channels.borrow().contains(&**channel) {
                        continue;
                    }
                    self.set_device_speed(channel.device_uid(), channel.channel_name(), *duty)
                        .await;
                }
            }
        }))
        .await;
    }

    fn collect_processed_outputs(&self, duties: &mut Vec<ChannelDuty>) {
        let settings = self.scheduled_settings.borrow();
        for (normalized_profile, device_channels) in settings.iter() {
            let optional_duty_to_set = self.process_output_cache.borrow()
                [&normalized_profile.profile_uid]
                .as_ref()
                .copied();
            let Some(duty_to_set) = optional_duty_to_set else {
                continue;
            };
            for device_channel in device_channels {
                // We only apply Graph Profiles directly applied to fan channels, as we
                // can also schedule Overlay Member Profiles and Mix Member Profiles,
                // which need to be handled properly upstream.
                if let DeviceChannelProfileSetting::Graph { .. } = **device_channel {
                    duties.push((device_channel.clone(), duty_to_set));
                }
            }
        }
    }

    fn process_speed_setting(
        &self,
        normalized_profile: &Rc<NormalizedGraphProfile>,
    ) -> Option<Duty> {
        SpeedProfileData {
            temp: None,
            duty: None,
            profile: Rc::clone(normalized_profile),
            processing_started: false,
            safety_latch_triggered: false,
        }
        .apply(&self.processors.fun_safety_latch)
        .apply(&self.processors.fun_identity_pre)
        .apply(&self.processors.fun_std_pre)
        .apply(&self.processors.graph_proc)
        .apply(&self.processors.fun_stabilization_window)
        .apply(&self.processors.fun_duty_thresh_post)
        .apply(&self.processors.fun_std_post)
        .apply(&self.processors.fun_safety_latch)
        .return_processed_duty()
    }

    /// The writer is looked up from the pre-built `duty_writers_by_type` cache so the hot path
    /// has no clones or allocations.
    ///
    /// The duty is logged after the write, because only the dispatch knows
    /// which device duty a calibrated channel was given.
    pub async fn set_device_speed(&self, device_uid: &UID, channel_name: &str, duty_to_set: u8) {
        let device = &self.all_devices[device_uid];
        let device_type = device.borrow().d_type;
        let Some(writer) = self.duty_writers_by_type.get(&device_type) else {
            return;
        };
        let rpm = device
            .borrow()
            .latest_channel(channel_name)
            .and_then(|sample| sample.rpm);
        let write_result = calibration::dispatch(
            &self.fan_state_map,
            &self.calibration_store,
            writer,
            device_uid,
            channel_name,
            duty_to_set,
            rpm,
        )
        .await;
        if let Ok(applied) = &write_result {
            let outcome = if applied.was_skipped() {
                "Not applied"
            } else {
                "Applied"
            };
            debug!(
                "{outcome} scheduled Speed Profile:: {} | Duty: {}",
                self.calibration_store
                    .log_device_channel(device_uid, channel_name),
                applied.describe(duty_to_set)
            );
            if applied.wrote_nothing() {
                // So a run of failures has not ended.
                return;
            }
        }
        let write_error = write_result.err();
        if write_error
            .as_ref()
            .is_some_and(anyhow::Error::is::<VoidedWrite>)
        {
            // Neither a failure nor a write that ends a run of them.
            return;
        }
        self.log_write_outcome(device_uid, channel_name, duty_to_set, write_error);
    }

    /// Logs the start and the end of a run of failing duty writes for one device channel, and
    /// nothing in between. The device and channel are named here because the error alone does not
    /// carry them, which made the untargeted spam hard to attribute to a specific cooler. The name
    /// is resolved only where a line is emitted, so a healthy channel pays nothing for it.
    fn log_write_outcome(
        &self,
        device_uid: &UID,
        channel_name: &str,
        duty: Duty,
        write_error: Option<anyhow::Error>,
    ) {
        let mut write_failure_log = self.write_failure_log.borrow_mut();
        let Some(err) = write_error else {
            if write_failure_log.record_success(device_uid, channel_name) {
                info!(
                    "Applying duties to {} is working again.",
                    self.calibration_store
                        .log_device_channel(device_uid, channel_name)
                );
            }
            return;
        };
        if write_failure_log.record_failure(device_uid, channel_name) {
            warn!(
                "Error applying Graph/Mix Profile calculated duty of {duty}% to {} - {err}. \
                Further failures for this channel are suppressed until it recovers.",
                self.calibration_store
                    .log_device_channel(device_uid, channel_name)
            );
        }
    }

    /// For a channel no longer driven, so the next thing to drive it starts a run of its own.
    pub fn forget_write_failures(&self, device_uid: &UID, channel_name: &str) {
        self.write_failure_log
            .borrow_mut()
            .record_success(device_uid, channel_name);
    }

    #[cfg(test)]
    pub fn is_failing(&self, device_uid: &UID, channel_name: &str) -> bool {
        self.write_failure_log
            .borrow()
            .failing_channels_by_device
            .get(device_uid)
            .is_some_and(|channels| channels.contains(channel_name))
    }

    fn normalize_profile_setting(
        &self,
        device_uid: &UID,
        channel_name: &str,
        profile: &Profile,
    ) -> Result<NormalizedGraphProfile> {
        let (Some(temp_source), Some(speed_profile)) =
            (profile.temp_source(), profile.speed_profile())
        else {
            return Err(anyhow!(
                "Not enough info to schedule a manual speed profile"
            ));
        };
        let temp_source_device = self
            .all_devices
            .get(temp_source.device_uid.as_str())
            .with_context(|| {
                format!(
                    "temp_source Device must currently be present to schedule speed: {}",
                    temp_source.device_uid
                )
            })?;
        let max_temp = f64::from(temp_source_device.borrow().info.temp_max);
        let max_duty = self.get_max_device_duty(device_uid, channel_name)?;
        let function = self.get_profiles_function(&profile.function_uid)?;
        let normalized_speed_profile = utils::normalize_profile(speed_profile, max_temp, max_duty);
        let poll_rate = self.config.get_settings()?.poll_rate;
        let ideal_stack_size = calc_ideal_stack_size(&function, poll_rate);
        let stabilization_window_up_samples = calc_stabilization_window_samples(
            u16::from(function.stabilization_window_up()),
            poll_rate,
        );
        let stabilization_window_down_samples =
            calc_stabilization_window_samples(function.stabilization_window_down(), poll_rate);
        Ok(NormalizedGraphProfile {
            profile_uid: profile.uid.clone(),
            profile_name: profile.name.clone(),
            speed_profile: normalized_speed_profile,
            temp_source: temp_source.clone(),
            function,
            poll_rate,
            ideal_stack_size,
            stabilization_window_up_samples,
            stabilization_window_down_samples,
        })
    }

    fn get_max_device_duty(&self, device_uid: &UID, channel_name: &str) -> Result<Duty> {
        let device_to_schedule = self.all_devices.get(device_uid).with_context(|| {
            format!("Target Device to schedule speed must be present: {device_uid}")
        })?;
        let device_lock = device_to_schedule.borrow();
        let channel_info = device_lock.info.channels.get(channel_name).with_context(|| {
            format!(
                "Channel Info for channel: {channel_name} in setting must be present for target device: {device_uid}"
            )
        })?;
        let raw_speed_options = channel_info.speed_options().with_context(|| {
            format!("Speed Options must be present for target device: {device_uid}")
        })?;
        // Consult the calibration store so a Smooth calibration's
        // RPM-normalised range (0-100 true-duty) is respected by the
        // profile normaliser. Without this, `normalize_profile` would
        // silently cap a calibrated Graph profile's high points at the
        // device's raw `max_duty` (e.g. 80 on some AMDGPU configs),
        // discarding the user's intent above that threshold.
        let key = (device_uid.clone(), channel_name.to_string());
        let calibration = self.calibration_store.get(&key);
        let effective = effective_speed_options(raw_speed_options, calibration.as_ref());
        Ok(effective.max_duty)
    }

    fn get_profiles_function(&self, function_uid: &FunctionUID) -> Result<Function> {
        self.config.get_function(function_uid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calibration::RepoWriter;
    use crate::device::{ChannelStatus, Device, DeviceInfo, DeviceType, Status};
    use crate::engine::commanders::by_device;
    use crate::repositories::repository::StubRepo;
    use std::cell::Cell;

    const DEVICE: &str = "device-uid";
    const OTHER_DEVICE: &str = "other-device-uid";
    const FAN: &str = "fan1";
    const PUMP: &str = "pump";

    /// A commander over one hwmon device, its UID, and the writer's failure switch.
    fn commander_with_toggle_writer() -> (GraphProfileCommander, UID, Rc<Cell<bool>>) {
        let failing = Rc::new(Cell::new(true));
        let repo = StubRepo {
            failing_writes: Rc::clone(&failing),
            ..StubRepo::new(DeviceType::Hwmon)
        };
        let (commander, mut device_uids) = commander_over_hwmon_devices(1, repo);
        (commander, device_uids.remove(0), failing)
    }

    fn commander_over_hwmon_devices(
        device_count: u8,
        repo: StubRepo,
    ) -> (GraphProfileCommander, Vec<UID>) {
        let mut devices = HashMap::new();
        for type_index in 0..device_count {
            let mut device = Device::new(
                "nct6687".to_string(),
                DeviceType::Hwmon,
                type_index,
                None,
                DeviceInfo::default(),
                None,
                1.0,
            );
            let channels = [FAN, PUMP].map(|name| ChannelStatus {
                name: name.to_string(),
                rpm: Some(800),
                ..Default::default()
            });
            let status = Status {
                channels: channels.into(),
                ..Default::default()
            };
            device.initialize_status_history_with(status, 1.0);
            devices.insert(device.uid.clone(), Rc::new(RefCell::new(device)));
        }
        let device_uids = devices.keys().cloned().collect();
        let all_devices: AllDevices = Rc::new(devices);
        let commander = GraphProfileCommander::new(
            all_devices,
            HashMap::from([(DeviceType::Hwmon, RepoWriter::rc(Rc::new(repo)))]),
            Rc::new(Config::init_default_config().unwrap()),
            Rc::new(CalibrationStore::empty()),
            Rc::new(FanStateMap::new()),
        );
        (commander, device_uids)
    }

    fn graph_duty(device_uid: &UID, channel_name: &str, duty: Duty) -> ChannelDuty {
        let channel = DeviceChannelProfileSetting::Graph {
            device_uid: device_uid.clone(),
            channel_name: channel_name.to_string(),
        };
        (ScheduledChannel::new(channel), duty)
    }

    #[test]
    fn every_duty_of_a_tick_is_written() {
        let written = Rc::new(Cell::new(0));
        let repo = StubRepo {
            written: Rc::clone(&written),
            ..StubRepo::new(DeviceType::Hwmon)
        };
        let (commander, device_uids) = commander_over_hwmon_devices(2, repo);
        let mut duties = vec![
            graph_duty(&device_uids[0], FAN, 40),
            graph_duty(&device_uids[1], FAN, 50),
            graph_duty(&device_uids[0], PUMP, 60),
        ];

        crate::rt::poll_to_end(commander.apply_duties(&mut duties));

        assert_eq!(written.get(), 3);
    }

    #[test]
    fn a_channel_whose_schedule_ended_gets_no_duty() {
        // The first write waits at a barrier, and the other channel's schedule ends meanwhile.
        crate::rt::test_runtime(async {
            let written = Rc::new(Cell::new(0));
            let barrier = Rc::new(tokio::sync::Barrier::new(2));
            let repo = StubRepo {
                write_meeting: Some(Rc::clone(&barrier)),
                written: Rc::clone(&written),
                ..StubRepo::new(DeviceType::Hwmon)
            };
            let (commander, device_uids) = commander_over_hwmon_devices(1, repo);
            let profile = Rc::new(NormalizedGraphProfile::default());
            let mut duties = vec![
                graph_duty(&device_uids[0], FAN, 40),
                graph_duty(&device_uids[0], PUMP, 60),
            ];
            let scheduled = duties.iter().map(|(channel, _)| channel.clone()).collect();
            commander
                .scheduled_settings
                .borrow_mut()
                .insert(profile, scheduled);
            let end_both_schedules = async {
                crate::rt::sleep(std::time::Duration::from_millis(5)).await;
                commander.clear_channel_setting(&device_uids[0], FAN);
                commander.clear_channel_setting(&device_uids[0], PUMP);
                barrier.wait().await;
            };

            let writes = commander.apply_duties(&mut duties);
            // A second write would wait at the barrier forever.
            futures_util::join!(writes, end_both_schedules);

            assert_eq!(written.get(), 1);
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn skipping_an_ended_channel_allocates_nothing() {
        let repo = StubRepo::new(DeviceType::Hwmon);
        let (commander, device_uids) = commander_over_hwmon_devices(1, repo);
        let mut duties = vec![graph_duty(&device_uids[0], FAN, 40)];
        let mut scheduled = HashSet::from([duties[0].0.clone()]);
        let channel = duties[0].0.clone();
        end_schedule(&mut scheduled, &channel);

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            crate::rt::poll_to_end(commander.apply_duties(&mut duties));
        });

        // The join, as with a duty to write.
        assert_eq!(allocations, 1);
    }

    #[test]
    fn devices_are_written_at_the_same_time() {
        // Each device's write waits at one barrier for two; written one device after the other,
        // the first would wait forever.
        crate::rt::test_runtime(async {
            let written = Rc::new(Cell::new(0));
            let repo = StubRepo {
                write_meeting: Some(Rc::new(tokio::sync::Barrier::new(2))),
                written: Rc::clone(&written),
                ..StubRepo::new(DeviceType::Hwmon)
            };
            let (commander, device_uids) = commander_over_hwmon_devices(2, repo);
            let mut duties = vec![
                graph_duty(&device_uids[0], FAN, 40),
                graph_duty(&device_uids[1], FAN, 50),
            ];

            commander.apply_duties(&mut duties).await;

            assert_eq!(written.get(), 2);
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn applying_a_ticks_duties_allocates_once_plus_one_per_write() {
        // One allocation for the join, whatever the device count, plus the repository's boxed
        // future per write. The first apply warms the writer.
        let repo = StubRepo::new(DeviceType::Hwmon);
        let (commander, device_uids) = commander_over_hwmon_devices(2, repo);
        for device_uid in &device_uids {
            let device = commander.all_devices[device_uid].borrow();
            // Each write reads the latest RPM, so the count covers that lookup.
            assert!([FAN, PUMP]
                .iter()
                .all(|name| device.latest_channel(name).is_some()));
        }
        let mut duties = vec![
            graph_duty(&device_uids[0], FAN, 40),
            graph_duty(&device_uids[1], FAN, 50),
            graph_duty(&device_uids[0], PUMP, 60),
        ];
        crate::rt::poll_to_end(commander.apply_duties(&mut duties));

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            crate::rt::poll_to_end(commander.apply_duties(&mut duties));
        });

        assert_eq!(allocations, 1 + 3);
    }

    #[test]
    fn a_skipped_dispatch_does_not_end_a_run_of_failures() {
        // A channel under diagnosis takes no write, so its dispatch is skipped.
        crate::rt::test_runtime(async {
            let (commander, device_uid, failing) = commander_with_toggle_writer();
            let is_failing = || commander.is_failing(&device_uid, FAN);
            commander.set_device_speed(&device_uid, FAN, 40).await;
            assert!(is_failing());

            let key = (device_uid.clone(), FAN.to_string());
            commander
                .fan_state_map
                .set_under_diagnosis(key.clone(), true);
            commander.set_device_speed(&device_uid, FAN, 40).await;
            assert!(is_failing());

            commander.fan_state_map.set_under_diagnosis(key, false);
            failing.set(false);
            commander.set_device_speed(&device_uid, FAN, 40).await;
            assert!(is_failing().not());
        });
    }

    #[test]
    fn a_void_write_is_neither_a_failure_nor_a_recovery() {
        crate::rt::test_runtime(async {
            let failing = Rc::new(Cell::new(false));
            let repo = StubRepo {
                failing_writes: Rc::clone(&failing),
                voiding_writes: Rc::new(Cell::new(true)),
                ..StubRepo::new(DeviceType::Hwmon)
            };
            let (commander, device_uids) = commander_over_hwmon_devices(1, repo);
            let device_uid = &device_uids[0];

            commander.set_device_speed(device_uid, FAN, 40).await;
            assert!(commander.is_failing(device_uid, FAN).not());

            failing.set(true);
            commander.set_device_speed(device_uid, FAN, 40).await;
            failing.set(false);
            commander.set_device_speed(device_uid, FAN, 40).await;
            assert!(commander.is_failing(device_uid, FAN));
        });
    }

    #[test]
    fn a_run_of_failures_logs_once_and_recovery_logs_once() {
        let mut write_failure_log = WriteFailureLog::default();
        assert!(write_failure_log.record_failure(&DEVICE.to_string(), FAN));
        for _ in 0..1_000 {
            assert!(write_failure_log
                .record_failure(&DEVICE.to_string(), FAN)
                .not());
        }
        assert!(write_failure_log.record_success(&DEVICE.to_string(), FAN));
        assert!(write_failure_log.record_failure(&DEVICE.to_string(), FAN));
    }

    #[test]
    fn each_channel_gets_its_own_run() {
        // A single channel can fail on its own while the rest of the device is fine, and
        // per-device gating would hide that.
        let mut write_failure_log = WriteFailureLog::default();
        assert!(write_failure_log.record_failure(&DEVICE.to_string(), FAN));
        assert!(write_failure_log.record_failure(&DEVICE.to_string(), PUMP));
        assert!(write_failure_log.record_success(&DEVICE.to_string(), FAN));
        assert!(write_failure_log.record_failure(&DEVICE.to_string(), FAN));
        assert!(write_failure_log.record_success(&DEVICE.to_string(), PUMP));
    }

    #[test]
    fn devices_do_not_share_channel_state() {
        // This gate was written for two identically named AIOs.
        let mut write_failure_log = WriteFailureLog::default();
        assert!(write_failure_log.record_failure(&DEVICE.to_string(), FAN));
        assert!(write_failure_log.record_failure(&OTHER_DEVICE.to_string(), FAN));
        assert!(write_failure_log.record_success(&DEVICE.to_string(), FAN));
        assert!(write_failure_log.record_success(&OTHER_DEVICE.to_string(), FAN));
    }

    #[test]
    fn a_success_with_nothing_failing_logs_nothing() {
        let mut write_failure_log = WriteFailureLog::default();
        assert!(write_failure_log
            .record_success(&DEVICE.to_string(), FAN)
            .not());
        write_failure_log.record_failure(&OTHER_DEVICE.to_string(), PUMP);
        assert!(write_failure_log
            .record_success(&DEVICE.to_string(), FAN)
            .not());
        assert!(write_failure_log
            .record_success(&OTHER_DEVICE.to_string(), FAN)
            .not());
    }

    #[test]
    fn a_recovered_device_is_dropped_from_the_map() {
        let mut write_failure_log = WriteFailureLog::default();
        write_failure_log.record_failure(&DEVICE.to_string(), FAN);
        write_failure_log.record_failure(&DEVICE.to_string(), PUMP);
        write_failure_log.record_success(&DEVICE.to_string(), FAN);
        assert_eq!(write_failure_log.failing_channels_by_device.len(), 1);
        write_failure_log.record_success(&DEVICE.to_string(), PUMP);
        assert!(write_failure_log.failing_channels_by_device.is_empty());
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_failure_in_a_run_allocates_nothing() {
        let mut write_failure_log = WriteFailureLog::default();
        let device_uid = DEVICE.to_string();
        assert!(write_failure_log.record_failure(&device_uid, FAN));

        let (starts_a_run, allocations) = crate::alloc_count::count_allocations(|| {
            write_failure_log.record_failure(&device_uid, FAN)
        });

        assert!(starts_a_run.not());
        assert_eq!(allocations, 0);
    }

    fn schedule_g1(commander: &GraphProfileCommander, device_uid: &UID, output: Option<Duty>) {
        let profile = Rc::new(NormalizedGraphProfile {
            profile_uid: "g1".to_string(),
            ..Default::default()
        });
        let channel = DeviceChannelProfileSetting::Graph {
            device_uid: device_uid.clone(),
            channel_name: FAN.to_string(),
        };
        commander
            .scheduled_settings
            .borrow_mut()
            .insert(profile, HashSet::from([ScheduledChannel::new(channel)]));
        commander
            .process_output_cache
            .borrow_mut()
            .insert("g1".to_string(), output);
    }

    #[test]
    fn a_duty_to_set_is_collected_for_its_channel() {
        let (commander, device_uid, _) = commander_with_toggle_writer();
        schedule_g1(&commander, &device_uid, Some(50));
        let mut duties = Vec::new();

        commander.collect_processed_outputs(&mut duties);

        assert_eq!(by_device(&duties)[&device_uid], vec![(FAN.to_string(), 50)]);
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn collecting_with_no_duty_to_set_allocates_nothing() {
        let (commander, device_uid, _) = commander_with_toggle_writer();
        schedule_g1(&commander, &device_uid, None);
        let mut duties = Vec::new();

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            commander.collect_processed_outputs(&mut duties);
        });

        assert!(duties.is_empty());
        assert_eq!(allocations, 0);
    }
}

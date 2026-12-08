// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
#[cfg(test)]
use std::collections::HashSet;
use std::ops::Not;

use crate::device::health::{FailsafeKind, FailsafeRef};
use crate::device::{
    ChannelName, ChannelSample, ChannelStatus, DeviceUID, Mhz, StatusWriter, Temp, TempStatus,
    Watts, RPM,
};

/// Consecutive missing readings tolerated before failsafe values activate.
/// Also the multiplier applied to `poll_rate` by the per-device wait
/// timeouts in hwmon, gpu, and service-plugin repositories, so a write
/// held to its maximum and a read path declaring the device lost
/// coincide rather than race.
pub const MISSING_STATUS_THRESHOLD: usize = 8;
/// Hot, so a fan curve fed by a lost temp drives its fans up, never down on a fake-cool value.
pub const MISSING_TEMP_FAILSAFE: Temp = 100.;
pub const MISSING_DUTY_FAILSAFE: f64 = 0.;
pub const MISSING_RPM_FAILSAFE: RPM = 0;
pub const MISSING_WATTS_FAILSAFE: Watts = 0.;
pub const MISSING_FREQ_FAILSAFE: Mhz = 0;
pub const STALE_FAILSAFE_REASON: &str = "stale readings";

const _: () = assert!(MISSING_STATUS_THRESHOLD > 0);
const _: () = assert!(MISSING_RPM_FAILSAFE == 0);
const _: () = assert!(MISSING_FREQ_FAILSAFE == 0);

/// Seeded per known channel / temp name at device init, so the hot
/// path never allocates or clones the channel name.
#[derive(Default)]
pub struct FailsafeTickState {
    pub stale_ticks: u16,
    pub fresh_this_tick: bool,
    /// Lets `tick_per_channel_staleness` clone the failsafe value into
    /// the cache once, on the transition tick, not on every stale tick.
    pub is_failsafed: bool,
}

pub struct FailsafeStatusData {
    pub count: usize,
    pub logged: bool,
    pub channel_failsafes: HashMap<ChannelName, ChannelStatus>,
    pub temp_failsafes: HashMap<ChannelName, TempStatus>,
    /// Hwmon only, where just the stale channels are failsafed.
    /// `liquidctl` / `service_plugin` use the device-level `count`.
    pub channel_state: HashMap<ChannelName, FailsafeTickState>,
    pub temp_state: HashMap<ChannelName, FailsafeTickState>,
    pub was_failsafing: bool,
}

/// Past the threshold further increments serve no purpose; the cap
/// prevents overflow.
const MAX_FAILURE_COUNT: usize = MISSING_STATUS_THRESHOLD + 1;
const _: () = assert!(MAX_FAILURE_COUNT > MISSING_STATUS_THRESHOLD);

/// Gates a dead device's endless per-poll errors to one episode: each
/// failure logs until the failsafe latch, the latch itself logs once,
/// then silence until recovery resets the episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureLogAction {
    PerPollError,
    FailsafeLatch,
    Silent,
}

impl FailsafeStatusData {
    /// `None` when both maps are empty: the device has no status data
    /// to protect (e.g. read paths not yet available).
    pub fn new(
        channel_failsafes: HashMap<ChannelName, ChannelStatus>,
        temp_failsafes: HashMap<ChannelName, TempStatus>,
    ) -> Option<Self> {
        if channel_failsafes.is_empty() && temp_failsafes.is_empty() {
            return None;
        }
        // Every known name is seeded here: the hot path only mutates
        // existing entries via `get_mut`, so it never allocates.
        let mut channel_state = HashMap::with_capacity(channel_failsafes.len());
        for name in channel_failsafes.keys() {
            channel_state.insert(name.clone(), FailsafeTickState::default());
        }
        let mut temp_state = HashMap::with_capacity(temp_failsafes.len());
        for name in temp_failsafes.keys() {
            temp_state.insert(name.clone(), FailsafeTickState::default());
        }
        debug_assert_eq!(channel_state.len(), channel_failsafes.len());
        debug_assert_eq!(temp_state.len(), temp_failsafes.len());
        Some(Self {
            count: 0,
            logged: false,
            channel_failsafes,
            temp_failsafes,
            channel_state,
            temp_state,
            was_failsafing: false,
        })
    }

    /// No-op for an unknown name, so a streaming sink carrying a renamed
    /// or phantom channel cannot introduce new keys or allocate.
    pub fn mark_channel_fresh(&mut self, name: &str) {
        if let Some(state) = self.channel_state.get_mut(name) {
            state.fresh_this_tick = true;
        }
    }

    pub fn mark_temp_fresh(&mut self, name: &str) {
        if let Some(state) = self.temp_state.get_mut(name) {
            state.fresh_this_tick = true;
        }
    }

    pub fn reset_fresh_this_tick(&mut self) {
        for state in self.channel_state.values_mut() {
            state.fresh_this_tick = false;
        }
        for state in self.temp_state.values_mut() {
            state.fresh_this_tick = false;
        }
    }

    pub fn record_failure(&mut self) -> bool {
        if self.count < MAX_FAILURE_COUNT {
            self.count += 1;
        }
        debug_assert!(self.count <= MAX_FAILURE_COUNT);
        self.count > MISSING_STATUS_THRESHOLD
    }

    pub fn record_success(&mut self) -> bool {
        let recovered = self.count > MISSING_STATUS_THRESHOLD;
        if self.count > 0 {
            self.count = 0;
        }
        if recovered {
            self.logged = false;
        }
        recovered
    }

    pub fn threshold_exceeded(&self) -> bool {
        self.count > MISSING_STATUS_THRESHOLD
    }

    pub fn log_once(&mut self) -> bool {
        if self.logged {
            return false;
        }
        self.logged = true;
        true
    }

    pub fn record_failure_log_action(&mut self) -> FailureLogAction {
        let action = if self.record_failure() {
            if self.log_once() {
                FailureLogAction::FailsafeLatch
            } else {
                FailureLogAction::Silent
            }
        } else {
            FailureLogAction::PerPollError
        };
        match action {
            FailureLogAction::PerPollError => assert!(self.threshold_exceeded().not()),
            FailureLogAction::FailsafeLatch | FailureLogAction::Silent => {
                assert!(self.threshold_exceeded());
            }
        }
        action
    }

    #[cfg(test)]
    fn overwrite_missing(
        &self,
        channels: &mut Vec<ChannelStatus>,
        temps: &mut Vec<TempStatus>,
        fresh_channel_names: &HashSet<&str>,
        fresh_temp_names: &HashSet<&str>,
    ) {
        for (name, failsafe_channel) in &self.channel_failsafes {
            if fresh_channel_names.contains(name.as_str()) {
                continue;
            }
            if let Some(entry) = channels.iter_mut().find(|c| &c.name == name) {
                *entry = failsafe_channel.clone();
            } else {
                channels.push(failsafe_channel.clone());
            }
        }
        for (name, failsafe_temp) in &self.temp_failsafes {
            if fresh_temp_names.contains(name.as_str()) {
                continue;
            }
            if let Some(entry) = temps.iter_mut().find(|t| &t.name == name) {
                *entry = failsafe_temp.clone();
            } else {
                temps.push(failsafe_temp.clone());
            }
        }
    }

    /// Returns `(newly_failsafing, just_recovered)` so the caller can
    /// log each transition once. Hwmon only, where a device's sensors
    /// can go stale independently.
    pub fn tick_per_channel_staleness(
        &mut self,
        channels: &mut Vec<ChannelStatus>,
        temps: &mut Vec<TempStatus>,
    ) -> (bool, bool) {
        let channels_before = channels.len();
        let temps_before = temps.len();
        let mut any_failsafing = false;
        let channel_failsafes = &self.channel_failsafes;
        for (name, state) in &mut self.channel_state {
            Self::advance_channel_tick(name, state, channel_failsafes, channels);
            if state.is_failsafed {
                any_failsafing = true;
            }
        }
        let temp_failsafes = &self.temp_failsafes;
        for (name, state) in &mut self.temp_state {
            Self::advance_temp_tick(name, state, temp_failsafes, temps);
            if state.is_failsafed {
                any_failsafing = true;
            }
        }
        let newly_failsafing = any_failsafing && self.was_failsafing.not();
        let just_recovered = any_failsafing.not() && self.was_failsafing;
        self.was_failsafing = any_failsafing;
        debug_assert!(channels.len() >= channels_before);
        debug_assert!(temps.len() >= temps_before);
        (newly_failsafing, just_recovered)
    }

    fn advance_channel_tick(
        name: &ChannelName,
        state: &mut FailsafeTickState,
        channel_failsafes: &HashMap<ChannelName, ChannelStatus>,
        channels: &mut Vec<ChannelStatus>,
    ) {
        if state.fresh_this_tick {
            state.stale_ticks = 0;
            state.is_failsafed = false;
            debug_assert!(state.is_failsafed.not());
            return;
        }
        state.stale_ticks = state.stale_ticks.saturating_add(1);
        debug_assert!(state.stale_ticks > 0);
        if (state.stale_ticks as usize) <= MISSING_STATUS_THRESHOLD {
            return;
        }
        if state.is_failsafed {
            return;
        }
        if let Some(failsafe) = channel_failsafes.get(name) {
            if let Some(entry) = channels.iter_mut().find(|c| &c.name == name) {
                *entry = failsafe.clone();
            } else {
                channels.push(failsafe.clone());
            }
            state.is_failsafed = true;
        }
    }

    fn advance_temp_tick(
        name: &ChannelName,
        state: &mut FailsafeTickState,
        temp_failsafes: &HashMap<ChannelName, TempStatus>,
        temps: &mut Vec<TempStatus>,
    ) {
        if state.fresh_this_tick {
            state.stale_ticks = 0;
            state.is_failsafed = false;
            debug_assert!(state.is_failsafed.not());
            return;
        }
        state.stale_ticks = state.stale_ticks.saturating_add(1);
        debug_assert!(state.stale_ticks > 0);
        if (state.stale_ticks as usize) <= MISSING_STATUS_THRESHOLD {
            return;
        }
        if state.is_failsafed {
            return;
        }
        if let Some(failsafe) = temp_failsafes.get(name) {
            if let Some(entry) = temps.iter_mut().find(|t| &t.name == name) {
                *entry = failsafe.clone();
            } else {
                temps.push(failsafe.clone());
            }
            state.is_failsafed = true;
        }
    }

    /// An iterator, so the usual device, with nothing failsafed, costs
    /// no allocation each tick.
    pub fn per_channel_failsafe_refs<'a>(
        &'a self,
        device_uid: &'a DeviceUID,
    ) -> impl Iterator<Item = FailsafeRef> + 'a {
        let temps = self
            .temp_state
            .iter()
            .filter(|(_, state)| state.is_failsafed)
            .map(|(name, _)| Self::stale_ref(device_uid, name, FailsafeKind::Temp));
        let channels = self
            .channel_state
            .iter()
            .filter(|(_, state)| state.is_failsafed)
            .map(|(name, _)| Self::stale_ref(device_uid, name, FailsafeKind::Channel));
        temps.chain(channels)
    }

    /// The counter is device-wide, so every seeded channel/temp is reported.
    pub fn device_failsafe_refs(&self, device_uid: &DeviceUID) -> Vec<FailsafeRef> {
        if self.threshold_exceeded().not() {
            return Vec::new();
        }
        let mut refs = Vec::with_capacity(self.temp_failsafes.len() + self.channel_failsafes.len());
        for name in self.temp_failsafes.keys() {
            refs.push(Self::stale_ref(device_uid, name, FailsafeKind::Temp));
        }
        for name in self.channel_failsafes.keys() {
            refs.push(Self::stale_ref(device_uid, name, FailsafeKind::Channel));
        }
        refs
    }

    fn stale_ref(device_uid: &DeviceUID, name: &ChannelName, kind: FailsafeKind) -> FailsafeRef {
        FailsafeRef {
            device_uid: device_uid.clone(),
            name: name.clone(),
            kind,
            reason: STALE_FAILSAFE_REASON.to_string(),
        }
    }

    pub fn write_failsafe_status(&self, writer: &mut StatusWriter<'_>) {
        for temp in self.temp_failsafes.values() {
            writer.temp(&temp.name, temp.temp);
        }
        for channel in self.channel_failsafes.values() {
            writer.channel(&channel.name, ChannelSample::from(channel));
        }
    }
}

/// A field gets its failsafe constant only if the device reported it,
/// preserving the channel's shape.
pub fn create_failsafe_data(
    channel_statuses: &[ChannelStatus],
    temp_statuses: &[TempStatus],
) -> (
    HashMap<ChannelName, ChannelStatus>,
    HashMap<ChannelName, TempStatus>,
) {
    let channel_failsafes = channel_statuses
        .iter()
        .map(|s| {
            let status = ChannelStatus {
                name: s.name.clone(),
                rpm: s.rpm.and(Some(MISSING_RPM_FAILSAFE)),
                duty: s.duty.and(Some(MISSING_DUTY_FAILSAFE)),
                freq: s.freq.and(Some(MISSING_FREQ_FAILSAFE)),
                watts: s.watts.and(Some(MISSING_WATTS_FAILSAFE)),
                pwm_mode: s.pwm_mode,
            };
            (s.name.clone(), status)
        })
        .collect();
    let temp_failsafes = temp_statuses
        .iter()
        .map(|t| {
            (
                t.name.clone(),
                TempStatus {
                    name: t.name.clone(),
                    temp: MISSING_TEMP_FAILSAFE,
                },
            )
        })
        .collect();
    (channel_failsafes, temp_failsafes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::Status;
    use std::ops::Not;

    fn sample_channels() -> Vec<ChannelStatus> {
        vec![
            ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1200),
                duty: Some(50.0),
                freq: None,
                watts: None,
                pwm_mode: Some(1),
            },
            ChannelStatus {
                name: "power1".to_string(),
                rpm: None,
                duty: None,
                freq: None,
                watts: Some(65.0),
                pwm_mode: None,
            },
        ]
    }

    fn sample_temps() -> Vec<TempStatus> {
        vec![TempStatus {
            name: "temp1".to_string(),
            temp: 45.0,
        }]
    }

    #[test]
    fn failsafe_data_preserves_channel_structure() {
        let (channels, _) = create_failsafe_data(&sample_channels(), &sample_temps());
        assert_eq!(channels.len(), 2);

        let fan = &channels["fan1"];
        assert_eq!(fan.rpm, Some(MISSING_RPM_FAILSAFE));
        assert_eq!(fan.duty, Some(MISSING_DUTY_FAILSAFE));
        assert!(fan.freq.is_none());
        assert!(fan.watts.is_none());
        assert_eq!(fan.pwm_mode, Some(1));

        let power = &channels["power1"];
        assert!(power.rpm.is_none());
        assert!(power.duty.is_none());
        assert_eq!(power.watts, Some(MISSING_WATTS_FAILSAFE));
    }

    #[test]
    fn failsafe_data_sets_critical_temp() {
        let (_, temps) = create_failsafe_data(&sample_channels(), &sample_temps());
        assert_eq!(temps.len(), 1);
        let temp = &temps["temp1"];
        assert!((temp.temp - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
    }

    #[test]
    fn new_returns_none_when_both_maps_empty() {
        let result = FailsafeStatusData::new(HashMap::new(), HashMap::new());
        assert!(result.is_none());
    }

    #[test]
    fn new_starts_at_zero_count() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let fsd = FailsafeStatusData::new(ch, te).unwrap();
        assert_eq!(fsd.count, 0);
        assert!(fsd.logged.not());
        assert!(fsd.threshold_exceeded().not());
    }

    #[test]
    fn record_failure_increments_count() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for i in 1..=MISSING_STATUS_THRESHOLD {
            let exceeded = fsd.record_failure();
            assert_eq!(fsd.count, i);
            assert!(exceeded.not());
        }
        let exceeded = fsd.record_failure();
        assert!(exceeded);
        assert!(fsd.threshold_exceeded());
    }

    #[test]
    fn record_success_resets_count() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..5 {
            fsd.record_failure();
        }
        assert_eq!(fsd.count, 5);
        let recovered = fsd.record_success();
        assert_eq!(fsd.count, 0);
        assert!(fsd.threshold_exceeded().not());
        assert!(recovered.not());
    }

    #[test]
    fn record_success_noop_at_zero() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        let recovered = fsd.record_success();
        assert_eq!(fsd.count, 0);
        assert!(recovered.not());
    }

    #[test]
    fn record_success_signals_recovery_from_above_threshold() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..=MISSING_STATUS_THRESHOLD {
            fsd.record_failure();
        }
        assert!(fsd.threshold_exceeded());
        assert!(fsd.log_once());
        assert!(fsd.logged);
        let recovered = fsd.record_success();
        assert!(recovered);
        assert_eq!(fsd.count, 0);
        assert!(fsd.logged.not());
    }

    #[test]
    fn record_success_no_recovery_at_exact_threshold() {
        // At exactly the threshold failsafe has not tripped; returning
        // true here would produce a spurious "recovered" log.
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..MISSING_STATUS_THRESHOLD {
            fsd.record_failure();
        }
        assert_eq!(fsd.count, MISSING_STATUS_THRESHOLD);
        assert!(fsd.threshold_exceeded().not());
        let recovered = fsd.record_success();
        assert!(recovered.not());
    }

    #[test]
    fn log_once_returns_true_only_first_time() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        assert!(fsd.log_once());
        assert!(fsd.log_once().not());
        assert!(fsd.log_once().not());
    }

    #[test]
    fn failure_log_action_gates_episode() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..MISSING_STATUS_THRESHOLD {
            assert_eq!(
                fsd.record_failure_log_action(),
                FailureLogAction::PerPollError
            );
        }
        assert_eq!(
            fsd.record_failure_log_action(),
            FailureLogAction::FailsafeLatch
        );
        for _ in 0..(MISSING_STATUS_THRESHOLD * 2) {
            assert_eq!(fsd.record_failure_log_action(), FailureLogAction::Silent);
        }
    }

    #[test]
    fn failure_log_action_new_episode_logs_again_after_recovery() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..=MISSING_STATUS_THRESHOLD {
            fsd.record_failure_log_action();
        }
        assert_eq!(fsd.record_failure_log_action(), FailureLogAction::Silent);
        assert!(fsd.record_success());
        for _ in 0..MISSING_STATUS_THRESHOLD {
            assert_eq!(
                fsd.record_failure_log_action(),
                FailureLogAction::PerPollError
            );
        }
        assert_eq!(
            fsd.record_failure_log_action(),
            FailureLogAction::FailsafeLatch
        );
    }

    #[test]
    fn failure_log_action_transient_blip_keeps_logging() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..3 {
            assert_eq!(
                fsd.record_failure_log_action(),
                FailureLogAction::PerPollError
            );
        }
        assert!(fsd.record_success().not());
        assert_eq!(
            fsd.record_failure_log_action(),
            FailureLogAction::PerPollError
        );
    }

    #[test]
    fn write_failsafe_status_contains_all_entries() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let fsd = FailsafeStatusData::new(ch, te).unwrap();
        let status = written_failsafe_status(&fsd);
        assert_eq!(status.channels.len(), 2);
        assert_eq!(status.temps.len(), 1);
    }

    fn failsafe_test_device() -> crate::device::Device {
        crate::device::Device::new(
            "device".to_string(),
            crate::device::DeviceType::Liquidctl,
            1,
            None,
            crate::device::DeviceInfo::default(),
            None,
            1.0,
        )
    }

    fn written_failsafe_status(fsd: &FailsafeStatusData) -> Status {
        let mut device = failsafe_test_device();
        fsd.write_failsafe_status(&mut device.write_status(chrono::Local::now()));
        device.latest_status().unwrap()
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn writing_the_failsafe_status_allocates_nothing_once_warm() {
        // A device held in failsafe writes its substitutes every tick, so after the first
        // tick named them it must not allocate.
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let fsd = FailsafeStatusData::new(ch, te).unwrap();
        let mut device = failsafe_test_device();
        fsd.write_failsafe_status(&mut device.write_status(chrono::Local::now()));
        let tick = chrono::Local::now();

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            fsd.write_failsafe_status(&mut device.write_status(tick));
        });

        assert_eq!(allocations, 0);
        assert_eq!(device.latest_timestamp(), Some(tick));
    }

    #[test]
    fn threshold_not_exceeded_at_exact_boundary() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..MISSING_STATUS_THRESHOLD {
            fsd.record_failure();
        }
        assert_eq!(fsd.count, MISSING_STATUS_THRESHOLD);
        assert!(fsd.threshold_exceeded().not());
    }

    #[test]
    fn threshold_exceeded_one_past_boundary() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..=MISSING_STATUS_THRESHOLD {
            fsd.record_failure();
        }
        assert_eq!(fsd.count, MISSING_STATUS_THRESHOLD + 1);
        assert!(fsd.threshold_exceeded());
    }

    #[test]
    fn record_failure_caps_at_max() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..1000 {
            fsd.record_failure();
        }
        assert_eq!(fsd.count, super::MAX_FAILURE_COUNT);
        assert!(fsd.threshold_exceeded());
    }

    #[test]
    fn overwrite_missing_no_op_when_all_fresh_names_present() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let fsd = FailsafeStatusData::new(ch, te).unwrap();
        let mut channels = vec![
            ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1500),
                duty: Some(60.0),
                ..Default::default()
            },
            ChannelStatus {
                name: "power1".to_string(),
                watts: Some(40.0),
                ..Default::default()
            },
        ];
        let mut temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 48.0,
        }];
        let fresh_channels: HashSet<&str> = ["fan1", "power1"].into_iter().collect();
        let fresh_temps: HashSet<&str> = ["temp1"].into_iter().collect();

        fsd.overwrite_missing(&mut channels, &mut temps, &fresh_channels, &fresh_temps);

        assert_eq!(channels.len(), 2);
        let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
        assert_eq!(fan1.rpm, Some(1500));
        assert_eq!(fan1.duty, Some(60.0));
        let power1 = channels.iter().find(|c| c.name == "power1").unwrap();
        assert_eq!(power1.watts, Some(40.0));
        assert_eq!(temps.len(), 1);
        assert!((temps[0].temp - 48.0).abs() < f64::EPSILON);
    }

    #[test]
    fn overwrite_missing_replaces_only_absent_entry_in_place() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let fsd = FailsafeStatusData::new(ch, te).unwrap();
        let mut channels = vec![
            ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1500),
                duty: Some(60.0),
                ..Default::default()
            },
            ChannelStatus {
                name: "power1".to_string(),
                watts: Some(40.0),
                ..Default::default()
            },
        ];
        let mut temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 48.0,
        }];
        let fresh_channels: HashSet<&str> = ["fan1"].into_iter().collect();
        let fresh_temps: HashSet<&str> = ["temp1"].into_iter().collect();

        fsd.overwrite_missing(&mut channels, &mut temps, &fresh_channels, &fresh_temps);

        assert_eq!(channels.len(), 2);
        let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
        assert_eq!(fan1.rpm, Some(1500));
        assert_eq!(fan1.duty, Some(60.0));
        let power1 = channels.iter().find(|c| c.name == "power1").unwrap();
        assert_eq!(power1.watts, Some(MISSING_WATTS_FAILSAFE));
        assert_eq!(temps.len(), 1);
        assert!((temps[0].temp - 48.0).abs() < f64::EPSILON);
    }

    #[test]
    fn overwrite_missing_replaces_every_entry_when_all_absent() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let fsd = FailsafeStatusData::new(ch, te).unwrap();
        let mut channels = vec![
            ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1500),
                duty: Some(60.0),
                ..Default::default()
            },
            ChannelStatus {
                name: "power1".to_string(),
                watts: Some(40.0),
                ..Default::default()
            },
        ];
        let mut temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 48.0,
        }];
        let fresh_channels: HashSet<&str> = HashSet::new();
        let fresh_temps: HashSet<&str> = HashSet::new();

        fsd.overwrite_missing(&mut channels, &mut temps, &fresh_channels, &fresh_temps);

        assert_eq!(channels.len(), 2);
        let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
        assert_eq!(fan1.rpm, Some(MISSING_RPM_FAILSAFE));
        assert_eq!(fan1.duty, Some(MISSING_DUTY_FAILSAFE));
        let power1 = channels.iter().find(|c| c.name == "power1").unwrap();
        assert_eq!(power1.watts, Some(MISSING_WATTS_FAILSAFE));
        assert_eq!(temps.len(), 1);
        assert!((temps[0].temp - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
    }

    #[test]
    fn overwrite_missing_ignores_unexpected_fresh_names() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let fsd = FailsafeStatusData::new(ch, te).unwrap();
        let mut channels = vec![
            ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1500),
                duty: Some(60.0),
                ..Default::default()
            },
            ChannelStatus {
                name: "power1".to_string(),
                watts: Some(40.0),
                ..Default::default()
            },
        ];
        let mut temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 48.0,
        }];
        let fresh_channels: HashSet<&str> = ["fan1", "power1", "unknown_fan"].into_iter().collect();
        let fresh_temps: HashSet<&str> = ["temp1"].into_iter().collect();

        fsd.overwrite_missing(&mut channels, &mut temps, &fresh_channels, &fresh_temps);

        assert_eq!(channels.len(), 2);
        let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
        assert_eq!(fan1.rpm, Some(1500));
        let power1 = channels.iter().find(|c| c.name == "power1").unwrap();
        assert_eq!(power1.watts, Some(40.0));
        assert_eq!(temps.len(), 1);
        assert!((temps[0].temp - 48.0).abs() < f64::EPSILON);
    }

    fn simulate_tick(
        fsd: &mut FailsafeStatusData,
        cached_channels: &mut Vec<ChannelStatus>,
        cached_temps: &mut Vec<TempStatus>,
        fresh_channels: Vec<ChannelStatus>,
        fresh_temps: Vec<TempStatus>,
        any_failure: bool,
    ) {
        let failsafe_active = if any_failure {
            fsd.record_failure()
        } else {
            fsd.record_success();
            false
        };
        let fresh_channel_names_owned: Vec<String> =
            fresh_channels.iter().map(|c| c.name.clone()).collect();
        let fresh_temp_names_owned: Vec<String> =
            fresh_temps.iter().map(|t| t.name.clone()).collect();
        for fresh in fresh_channels {
            if let Some(entry) = cached_channels.iter_mut().find(|c| c.name == fresh.name) {
                *entry = fresh;
            } else {
                cached_channels.push(fresh);
            }
        }
        for fresh in fresh_temps {
            if let Some(entry) = cached_temps.iter_mut().find(|t| t.name == fresh.name) {
                *entry = fresh;
            } else {
                cached_temps.push(fresh);
            }
        }
        if failsafe_active {
            let fresh_channel_names: HashSet<&str> = fresh_channel_names_owned
                .iter()
                .map(String::as_str)
                .collect();
            let fresh_temp_names: HashSet<&str> =
                fresh_temp_names_owned.iter().map(String::as_str).collect();
            fsd.overwrite_missing(
                cached_channels,
                cached_temps,
                &fresh_channel_names,
                &fresh_temp_names,
            );
        }
    }

    #[test]
    fn mixed_reads_serve_last_known_good_until_threshold_then_failsafe() {
        // Regression guard for a user report: before the threshold a
        // failing temp must keep its last-known-good value, never 0.0.
        let initial_temps = vec![
            TempStatus {
                name: "tempA".to_string(),
                temp: 40.0,
            },
            TempStatus {
                name: "tempB".to_string(),
                temp: 48.0,
            },
        ];
        let (ch, te) = create_failsafe_data(&[], &initial_temps);
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        let mut cached_channels: Vec<ChannelStatus> = Vec::new();
        let mut cached_temps = initial_temps.clone();

        for tick in 1..=MISSING_STATUS_THRESHOLD {
            #[allow(clippy::cast_precision_loss)]
            let fresh_a_value = 40.0 + tick as f64;
            let fresh_temps = vec![TempStatus {
                name: "tempA".to_string(),
                temp: fresh_a_value,
            }];
            simulate_tick(
                &mut fsd,
                &mut cached_channels,
                &mut cached_temps,
                Vec::new(),
                fresh_temps,
                true,
            );
            let temp_a = cached_temps.iter().find(|t| t.name == "tempA").unwrap();
            assert!((temp_a.temp - fresh_a_value).abs() < f64::EPSILON);
            let temp_b = cached_temps.iter().find(|t| t.name == "tempB").unwrap();
            assert!(
                (temp_b.temp - 48.0).abs() < f64::EPSILON,
                "pre-threshold tick {tick}: tempB must be 48.0, got {}",
                temp_b.temp,
            );
            assert!(temp_b.temp.abs() > f64::EPSILON);
        }

        let fresh_temps = vec![TempStatus {
            name: "tempA".to_string(),
            temp: 50.0,
        }];
        simulate_tick(
            &mut fsd,
            &mut cached_channels,
            &mut cached_temps,
            Vec::new(),
            fresh_temps,
            true,
        );
        let temp_a = cached_temps.iter().find(|t| t.name == "tempA").unwrap();
        assert!((temp_a.temp - 50.0).abs() < f64::EPSILON);
        let temp_b = cached_temps.iter().find(|t| t.name == "tempB").unwrap();
        assert!(
            (temp_b.temp - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON,
            "post-threshold: tempB must be MISSING_TEMP_FAILSAFE (100.0), got {}",
            temp_b.temp,
        );
    }

    #[test]
    fn recovery_after_failsafe_serves_fresh_values_only() {
        let initial_temps = vec![TempStatus {
            name: "tempA".to_string(),
            temp: 40.0,
        }];
        let (ch, te) = create_failsafe_data(&[], &initial_temps);
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        let mut cached_channels: Vec<ChannelStatus> = Vec::new();
        let mut cached_temps = initial_temps.clone();

        for _ in 0..=MISSING_STATUS_THRESHOLD {
            simulate_tick(
                &mut fsd,
                &mut cached_channels,
                &mut cached_temps,
                Vec::new(),
                Vec::new(),
                true,
            );
        }
        assert!(fsd.threshold_exceeded());
        let temp_a = cached_temps.iter().find(|t| t.name == "tempA").unwrap();
        assert!((temp_a.temp - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);

        let fresh_temps = vec![TempStatus {
            name: "tempA".to_string(),
            temp: 55.0,
        }];
        simulate_tick(
            &mut fsd,
            &mut cached_channels,
            &mut cached_temps,
            Vec::new(),
            fresh_temps,
            false,
        );
        assert!(fsd.threshold_exceeded().not());
        let temp_a = cached_temps.iter().find(|t| t.name == "tempA").unwrap();
        assert!((temp_a.temp - 55.0).abs() < f64::EPSILON);
    }

    #[test]
    fn write_failsafe_status_has_correct_values() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let fsd = FailsafeStatusData::new(ch, te).unwrap();
        let status = written_failsafe_status(&fsd);
        for temp in &status.temps {
            assert!((temp.temp - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
        }
        for channel in &status.channels {
            if let Some(duty) = channel.duty {
                assert!((duty - MISSING_DUTY_FAILSAFE).abs() < f64::EPSILON);
            }
            if let Some(rpm) = channel.rpm {
                assert_eq!(rpm, MISSING_RPM_FAILSAFE);
            }
        }
    }

    fn make_fsd_for_staleness_tests() -> FailsafeStatusData {
        let channels = vec![
            ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(1200),
                duty: Some(50.0),
                freq: None,
                watts: None,
                pwm_mode: None,
            },
            ChannelStatus {
                name: "fan2".to_string(),
                rpm: Some(900),
                duty: Some(30.0),
                freq: None,
                watts: None,
                pwm_mode: None,
            },
        ];
        let temps = vec![TempStatus {
            name: "temp1".to_string(),
            temp: 40.0,
        }];
        let (ch, te) = create_failsafe_data(&channels, &temps);
        FailsafeStatusData::new(ch, te).unwrap()
    }

    fn starting_cache() -> (Vec<ChannelStatus>, Vec<TempStatus>) {
        (
            vec![
                ChannelStatus {
                    name: "fan1".to_string(),
                    rpm: Some(1200),
                    duty: Some(50.0),
                    freq: None,
                    watts: None,
                    pwm_mode: None,
                },
                ChannelStatus {
                    name: "fan2".to_string(),
                    rpm: Some(900),
                    duty: Some(30.0),
                    freq: None,
                    watts: None,
                    pwm_mode: None,
                },
            ],
            vec![TempStatus {
                name: "temp1".to_string(),
                temp: 40.0,
            }],
        )
    }

    fn tick_with_all_fresh(
        fsd: &mut FailsafeStatusData,
        channels: &mut Vec<ChannelStatus>,
        temps: &mut Vec<TempStatus>,
    ) -> (bool, bool) {
        fsd.reset_fresh_this_tick();
        fsd.mark_channel_fresh("fan1");
        fsd.mark_channel_fresh("fan2");
        fsd.mark_temp_fresh("temp1");
        fsd.tick_per_channel_staleness(channels, temps)
    }

    fn tick_with_one_fresh_channel(
        fsd: &mut FailsafeStatusData,
        channels: &mut Vec<ChannelStatus>,
        temps: &mut Vec<TempStatus>,
        name: &str,
    ) -> (bool, bool) {
        fsd.reset_fresh_this_tick();
        fsd.mark_channel_fresh(name);
        fsd.tick_per_channel_staleness(channels, temps)
    }

    #[test]
    fn tick_per_channel_never_failsafes_a_consistently_fresh_channel() {
        let mut fsd = make_fsd_for_staleness_tests();
        let (mut channels, mut temps) = starting_cache();
        for _ in 0..(MISSING_STATUS_THRESHOLD * 2) {
            let (newly, recovered) = tick_with_all_fresh(&mut fsd, &mut channels, &mut temps);
            assert!(newly.not());
            assert!(recovered.not());
        }
        assert_eq!(fsd.channel_state["fan1"].stale_ticks, 0);
        assert_eq!(fsd.channel_state["fan2"].stale_ticks, 0);
        assert_eq!(fsd.temp_state["temp1"].stale_ticks, 0);
        assert!(fsd.channel_state["fan1"].is_failsafed.not());
        assert!(fsd.was_failsafing.not());
        let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
        assert_eq!(fan1.rpm, Some(1200));
        let temp_entry = temps.iter().find(|t| t.name == "temp1").unwrap();
        assert!((temp_entry.temp - 40.0).abs() < f64::EPSILON);
    }

    #[test]
    fn tick_per_channel_failsafes_only_the_stale_channel() {
        let mut fsd = make_fsd_for_staleness_tests();
        let (mut channels, mut temps) = starting_cache();
        let mut newly_count = 0_u32;
        for _ in 0..=MISSING_STATUS_THRESHOLD {
            let (newly, recovered) =
                tick_with_one_fresh_channel(&mut fsd, &mut channels, &mut temps, "fan1");
            if newly {
                newly_count += 1;
            }
            assert!(recovered.not());
        }
        assert_eq!(newly_count, 1);
        assert!(fsd.was_failsafing);
        assert_eq!(fsd.channel_state["fan1"].stale_ticks, 0);
        assert!(fsd.channel_state["fan1"].is_failsafed.not());
        assert!(fsd.channel_state["fan2"].stale_ticks as usize > MISSING_STATUS_THRESHOLD);
        assert!(fsd.channel_state["fan2"].is_failsafed);
        assert!(fsd.temp_state["temp1"].stale_ticks as usize > MISSING_STATUS_THRESHOLD);
        assert!(fsd.temp_state["temp1"].is_failsafed);
        let fan1 = channels.iter().find(|c| c.name == "fan1").unwrap();
        assert_eq!(fan1.rpm, Some(1200));
        let fan2 = channels.iter().find(|c| c.name == "fan2").unwrap();
        assert_eq!(fan2.rpm, Some(MISSING_RPM_FAILSAFE));
        assert_eq!(fan2.duty, Some(MISSING_DUTY_FAILSAFE));
        let temp_entry = temps.iter().find(|t| t.name == "temp1").unwrap();
        assert!((temp_entry.temp - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
    }

    #[test]
    fn tick_per_channel_clones_failsafe_only_on_transition() {
        let mut fsd = make_fsd_for_staleness_tests();
        let (mut channels, mut temps) = starting_cache();
        for _ in 0..=MISSING_STATUS_THRESHOLD {
            tick_with_one_fresh_channel(&mut fsd, &mut channels, &mut temps, "fan1");
        }
        assert!(fsd.channel_state["fan2"].is_failsafed);
        let fan2 = channels.iter().find(|c| c.name == "fan2").unwrap();
        assert_eq!(fan2.rpm, Some(MISSING_RPM_FAILSAFE));
        // A sentinel: re-cloning the failsafe every tick would overwrite it.
        let sentinel_rpm = Some(4242);
        let fan2_mut = channels.iter_mut().find(|c| c.name == "fan2").unwrap();
        fan2_mut.rpm = sentinel_rpm;
        tick_with_one_fresh_channel(&mut fsd, &mut channels, &mut temps, "fan1");
        let fan2 = channels.iter().find(|c| c.name == "fan2").unwrap();
        assert_eq!(fan2.rpm, sentinel_rpm);
    }

    #[test]
    fn tick_per_channel_recovers_when_channel_returns_fresh() {
        let mut fsd = make_fsd_for_staleness_tests();
        let (mut channels, mut temps) = starting_cache();
        for _ in 0..=MISSING_STATUS_THRESHOLD {
            tick_with_one_fresh_channel(&mut fsd, &mut channels, &mut temps, "fan1");
        }
        assert!(fsd.was_failsafing);
        for channel in &mut channels {
            match channel.name.as_str() {
                "fan1" => channel.rpm = Some(1300),
                "fan2" => channel.rpm = Some(950),
                _ => {}
            }
        }
        for temp in &mut temps {
            if temp.name == "temp1" {
                temp.temp = 42.5;
            }
        }
        let (newly, recovered) = tick_with_all_fresh(&mut fsd, &mut channels, &mut temps);
        assert!(newly.not());
        assert!(recovered);
        assert_eq!(fsd.channel_state["fan2"].stale_ticks, 0);
        assert!(fsd.channel_state["fan2"].is_failsafed.not());
        assert_eq!(fsd.temp_state["temp1"].stale_ticks, 0);
        assert!(fsd.temp_state["temp1"].is_failsafed.not());
        assert!(fsd.was_failsafing.not());
        let fan2 = channels.iter().find(|c| c.name == "fan2").unwrap();
        assert_eq!(fan2.rpm, Some(950));
        let temp_entry = temps.iter().find(|t| t.name == "temp1").unwrap();
        assert!((temp_entry.temp - 42.5).abs() < f64::EPSILON);
    }

    #[test]
    fn tick_per_channel_counter_saturates_at_u16_max() {
        let mut fsd = make_fsd_for_staleness_tests();
        let (mut channels, mut temps) = starting_cache();
        fsd.channel_state.get_mut("fan2").unwrap().stale_ticks = u16::MAX - 1;
        fsd.reset_fresh_this_tick();
        fsd.mark_temp_fresh("temp1");
        fsd.tick_per_channel_staleness(&mut channels, &mut temps);
        assert_eq!(fsd.channel_state["fan2"].stale_ticks, u16::MAX);
        fsd.reset_fresh_this_tick();
        fsd.mark_temp_fresh("temp1");
        fsd.tick_per_channel_staleness(&mut channels, &mut temps);
        assert_eq!(fsd.channel_state["fan2"].stale_ticks, u16::MAX);
    }

    #[test]
    fn mark_fresh_ignores_unexpected_names() {
        let mut fsd = make_fsd_for_staleness_tests();
        let (mut channels, mut temps) = starting_cache();
        let initial_len = fsd.channel_state.len();
        fsd.reset_fresh_this_tick();
        fsd.mark_channel_fresh("fan1");
        fsd.mark_channel_fresh("ghost_channel");
        fsd.mark_temp_fresh("temp1");
        fsd.mark_temp_fresh("ghost_temp");
        fsd.tick_per_channel_staleness(&mut channels, &mut temps);
        assert_eq!(fsd.channel_state.len(), initial_len);
        assert_eq!(fsd.channel_state["fan1"].stale_ticks, 0);
        assert_eq!(fsd.channel_state["fan2"].stale_ticks, 1);
        assert_eq!(fsd.temp_state["temp1"].stale_ticks, 0);
        assert!(fsd.channel_state.contains_key("ghost_channel").not());
        assert!(fsd.temp_state.contains_key("ghost_temp").not());
    }

    #[test]
    fn per_channel_refs_report_only_failsafed_nodes() {
        let mut fsd = make_fsd_for_staleness_tests();
        let (mut channels, mut temps) = starting_cache();
        for _ in 0..=MISSING_STATUS_THRESHOLD {
            tick_with_one_fresh_channel(&mut fsd, &mut channels, &mut temps, "fan1");
        }
        let refs: Vec<_> = fsd.per_channel_failsafe_refs(&"dev1".to_string()).collect();
        assert_eq!(refs.len(), 2);
        assert!(refs.iter().all(|r| r.device_uid == "dev1"));
        assert!(refs.iter().all(|r| r.reason == STALE_FAILSAFE_REASON));
        let temp_ref = refs.iter().find(|r| r.kind == FailsafeKind::Temp).unwrap();
        assert_eq!(temp_ref.name, "temp1");
        let channel_ref = refs
            .iter()
            .find(|r| r.kind == FailsafeKind::Channel)
            .unwrap();
        assert_eq!(channel_ref.name, "fan2");
    }

    #[test]
    fn per_channel_refs_empty_when_all_fresh() {
        let mut fsd = make_fsd_for_staleness_tests();
        let (mut channels, mut temps) = starting_cache();
        tick_with_all_fresh(&mut fsd, &mut channels, &mut temps);
        assert_eq!(
            fsd.per_channel_failsafe_refs(&"dev1".to_string()).count(),
            0
        );
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn gathering_refs_of_a_fresh_device_allocates_nothing() {
        let mut fsd = make_fsd_for_staleness_tests();
        let (mut channels, mut temps) = starting_cache();
        tick_with_all_fresh(&mut fsd, &mut channels, &mut temps);
        let device_uid = "dev1".to_string();
        let mut refs = Vec::new();

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            refs.extend(fsd.per_channel_failsafe_refs(&device_uid));
        });

        assert_eq!(allocations, 0);
        assert!(refs.is_empty());
    }

    #[test]
    fn device_refs_empty_below_threshold() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..MISSING_STATUS_THRESHOLD {
            fsd.record_failure();
        }
        assert!(fsd.device_failsafe_refs(&"dev1".to_string()).is_empty());
    }

    #[test]
    fn device_refs_report_every_node_once_tripped() {
        let (ch, te) = create_failsafe_data(&sample_channels(), &sample_temps());
        let mut fsd = FailsafeStatusData::new(ch, te).unwrap();
        for _ in 0..=MISSING_STATUS_THRESHOLD {
            fsd.record_failure();
        }
        let refs = fsd.device_failsafe_refs(&"dev1".to_string());
        assert_eq!(refs.len(), 3);
        assert!(refs.iter().all(|r| r.device_uid == "dev1"));
        assert!(refs.iter().all(|r| r.reason == STALE_FAILSAFE_REASON));
        let temp_count = refs.iter().filter(|r| r.kind == FailsafeKind::Temp).count();
        let channel_count = refs
            .iter()
            .filter(|r| r.kind == FailsafeKind::Channel)
            .count();
        assert_eq!(temp_count, 1);
        assert_eq!(channel_count, 2);
    }
}

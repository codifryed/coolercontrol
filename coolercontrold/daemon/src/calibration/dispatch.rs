// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Unified write entry point for calibrated channels: every duty write goes
//! through [`dispatch`].

// `state` / `store` / `writer` / `writes` are well-established semantic
// names in this module (the state map, the calibration store, the duty
// writer, and the captured write log). Renaming any of them to satisfy
// pedantic similar_names would hurt readability.
#![allow(clippy::similar_names)]

use super::curve::DispatchPlan;
use super::state::{ChannelEntry, FanState, FanStateMap};
use super::store::CalibrationStore;
use super::ChannelRef;
use crate::api::CCError;
use crate::device::{Duty, RPM, UID};
use crate::repositories::repository::{Repository, VoidedWrite};
use crate::rt;
use anyhow::Result;
use log::{debug, warn};
use std::fmt;
use std::ops::Not;
use std::rc::Rc;
use std::time::Duration;

/// Small enough that fan controllers with steep cutoff thresholds can follow
/// the descent without cutting power on the way down.
const WALK_STEP_DUTY: Duty = 3;

/// Gives fans with sluggish controllers time to settle at each intermediate
/// duty before the next step down.
const WALK_STEP_INTERVAL_MS: u64 = 1000;

/// Upper bound on walk-down iterations. The walk decreases by exactly
/// `WALK_STEP_DUTY` per step until reaching the target, so the worst
/// case from kick=100 to target=0 needs `ceil(100 / WALK_STEP_DUTY)`
/// writes plus one final iteration to hand off to `complete_kick`.
const MAX_WALK_STEPS: u32 = 34;
const _: () = assert!((MAX_WALK_STEPS as usize) * (WALK_STEP_DUTY as usize) > 100);

/// A trait so tests can capture the sequence of writes. Dispatched statically,
/// so a write boxes no future of its own.
// The daemon's runtime is single-threaded, so no caller needs the future to be `Send`.
#[allow(async_fn_in_trait)]
pub trait DutyWriter {
    async fn write_device_duty(
        &self,
        device_uid: &UID,
        channel_name: &str,
        device_duty: Duty,
    ) -> Result<()>;
}

pub struct RepoWriter {
    repo: Rc<dyn Repository>,
}

impl RepoWriter {
    pub fn new(repo: Rc<dyn Repository>) -> Self {
        Self { repo }
    }

    pub fn rc(repo: Rc<dyn Repository>) -> Rc<Self> {
        Rc::new(Self::new(repo))
    }
}

impl DutyWriter for RepoWriter {
    async fn write_device_duty(
        &self,
        device_uid: &UID,
        channel_name: &str,
        device_duty: Duty,
    ) -> Result<()> {
        self.repo
            .apply_setting_speed_fixed(device_uid, channel_name, device_duty)
            .await
            .map_err(CCError::external)
    }
}

/// Every duty here is a device duty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppliedDuty {
    /// Uncalibrated or stepped channel: the duty was written unchanged.
    Unmapped,
    Mapped {
        device_duty: Duty,
    },
    /// Calibrated channel starting from rest: `kick` was written, and
    /// `sustain` follows once the kick window and its walk-down end.
    Kick {
        kick: Duty,
        sustain: Duty,
    },
    /// Calibrated channel with a kick queued or in flight: nothing was written,
    /// the kick now settles at `sustain`.
    Retargeted {
        sustain: Duty,
    },
    /// Channel under diagnosis: nothing was written.
    Skipped,
}

impl AppliedDuty {
    /// A channel under diagnosis takes no write, so it must not read as
    /// applied.
    pub fn was_skipped(self) -> bool {
        self == Self::Skipped
    }

    /// Such a dispatch says nothing about whether the device takes writes.
    pub fn wrote_nothing(self) -> bool {
        matches!(self, Self::Skipped | Self::Retargeted { .. })
    }

    pub fn describe(self, true_duty: Duty) -> AppliedDutyLog {
        AppliedDutyLog {
            applied: self,
            true_duty,
        }
    }
}

/// `Display` adapter from [`AppliedDuty::describe`], so both callers share
/// one wording and nothing is formatted unless the line is emitted.
pub struct AppliedDutyLog {
    applied: AppliedDuty,
    true_duty: Duty,
}

impl fmt::Display for AppliedDutyLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let true_duty = self.true_duty;
        match self.applied {
            AppliedDuty::Unmapped => write!(f, "{true_duty}%"),
            AppliedDuty::Mapped { device_duty } => {
                write!(f, "{true_duty}% true duty (device duty: {device_duty}%)")
            }
            AppliedDuty::Kick { kick, sustain } => write!(
                f,
                "{true_duty}% true duty (device duty: {kick}% kick, then {sustain}%)"
            ),
            AppliedDuty::Retargeted { sustain } => write!(
                f,
                "{true_duty}% true duty (device duty: {sustain}% after the kick)"
            ),
            AppliedDuty::Skipped => write!(f, "{true_duty}% | calibration in progress"),
        }
    }
}

enum DispatchOutcome {
    Done(AppliedDuty),
    SustainPending {
        kick_duration_ms: u32,
        kick_duty: Duty,
        sustain_duty: Duty,
        walk_enabled: bool,
    },
}

impl DispatchOutcome {
    fn applied(&self) -> AppliedDuty {
        match *self {
            Self::Done(applied) => applied,
            Self::SustainPending {
                kick_duty,
                sustain_duty,
                ..
            } => AppliedDuty::Kick {
                kick: kick_duty,
                sustain: sustain_duty,
            },
        }
    }
}

/// The clone of `state`, `writer` and the channel's names into the spawned
/// task, and the name resolution its log lines need, happen only on the rare
/// `Off -> Kicking` transition; the per-tick paths clone nothing and resolve
/// no names.
///
/// Not `moro_local::Scope::spawn`: `dispatch` is called from inside futures
/// already spawned on the main scope, and re-entering `scope.spawn` from an
/// active scope task panics with `RefCell already borrowed` in
/// `moro-local 0.4.0`.
pub async fn dispatch(
    state: &Rc<FanStateMap>,
    store: &CalibrationStore,
    writer: &Rc<impl DutyWriter + 'static>,
    device_uid: &UID,
    channel_name: &str,
    true_duty: Duty,
    rpm: Option<RPM>,
) -> Result<AppliedDuty> {
    let channel = ChannelRef::new(device_uid, channel_name);
    let outcome = dispatch_core(state, store, writer, channel, true_duty, rpm).await?;
    let applied = outcome.applied();
    if let DispatchOutcome::SustainPending {
        kick_duration_ms,
        kick_duty,
        sustain_duty: _,
        walk_enabled,
    } = outcome
    {
        let state_owned = Rc::clone(state);
        let writer_owned = Rc::clone(writer);
        let key = channel.to_key();
        // Resolved here: the deferred task outlives this borrow of the store, and resolving
        // inside the error arms would repeat the work on every failing walk step.
        let log_label = store.log_device_channel(device_uid, channel_name);
        rt::spawn(async move {
            rt::sleep(Duration::from_millis(u64::from(kick_duration_ms))).await;
            let channel = ChannelRef::from(&key);
            if walk_enabled {
                complete_kick_with_walk(
                    &state_owned,
                    &writer_owned,
                    channel,
                    &log_label,
                    kick_duty,
                    WALK_STEP_INTERVAL_MS,
                )
                .await;
            } else {
                complete_kick(&state_owned, &writer_owned, channel, &log_label).await;
            }
        });
    }
    Ok(applied)
}

async fn dispatch_core(
    state: &Rc<FanStateMap>,
    store: &CalibrationStore,
    writer: &Rc<impl DutyWriter + 'static>,
    channel: ChannelRef<'_>,
    true_duty: Duty,
    rpm: Option<RPM>,
) -> Result<DispatchOutcome> {
    if state.is_under_diagnosis(&channel) {
        return Ok(DispatchOutcome::Done(AppliedDuty::Skipped));
    }

    let Some(plan) = store.dispatch_plan(&channel, true_duty) else {
        writer
            .write_device_duty(channel.device_uid, channel.channel_name, true_duty)
            .await?;
        return Ok(DispatchOutcome::Done(AppliedDuty::Unmapped));
    };
    debug_assert!(plan.mapped.kick <= 100);
    debug_assert!(plan.mapped.sustain <= 100);

    if true_duty == 0 {
        handle_write_zero(state, writer, channel).await?;
        return Ok(DispatchOutcome::Done(AppliedDuty::Mapped {
            device_duty: 0,
        }));
    }
    dispatch_mapped(state, writer, plan, channel, true_duty, rpm).await
}

async fn dispatch_mapped(
    state: &Rc<FanStateMap>,
    writer: &Rc<impl DutyWriter + 'static>,
    plan: DispatchPlan,
    channel: ChannelRef<'_>,
    true_duty: Duty,
    rpm: Option<RPM>,
) -> Result<DispatchOutcome> {
    let mapped = plan.mapped;
    let entry = state.entry(&channel);
    match entry.state {
        FanState::Off if state.is_driven(&channel).not() && keeps_spinning(plan, rpm) => {
            start_at_sustain(state, writer, channel, mapped.sustain, true_duty).await?;
            Ok(DispatchOutcome::Done(AppliedDuty::Mapped {
                device_duty: mapped.sustain,
            }))
        }
        FanState::Off => start_kick(state, writer, channel, entry, plan, true_duty).await,
        FanState::KickQueued { .. } | FanState::Kicking { .. } => {
            update_kick_target(state, channel, entry, mapped.sustain, true_duty);
            Ok(DispatchOutcome::Done(AppliedDuty::Retargeted {
                sustain: mapped.sustain,
            }))
        }
        FanState::On => {
            let on = entry.turned_on(true_duty);
            write_sustain_on(state, writer, channel, on, mapped.sustain).await?;
            Ok(DispatchOutcome::Done(AppliedDuty::Mapped {
                device_duty: mapped.sustain,
            }))
        }
    }
}

/// Holds only for a channel not driven yet: a fan the daemon stopped may still turn, and once
/// marked `On` it is never kicked.
fn keeps_spinning(plan: DispatchPlan, rpm: Option<RPM>) -> bool {
    debug_assert!(plan.sustained_rpm_min > 0, "a stopped fan needs its kick");
    rpm.is_some_and(|rpm| rpm >= plan.sustained_rpm_min)
}

async fn handle_write_zero(
    state: &Rc<FanStateMap>,
    writer: &Rc<impl DutyWriter + 'static>,
    channel: ChannelRef<'_>,
) -> Result<()> {
    let prior = state.entry(&channel);
    state.replace(
        channel,
        ChannelEntry {
            state: FanState::Off,
            under_diagnosis: prior.under_diagnosis,
            commanded_true_duty: Some(0),
        },
    );
    writer
        .write_device_duty(channel.device_uid, channel.channel_name, 0)
        .await
}

/// Only the channel's current kick may move its state on once its write is answered. A newer change
/// may have replaced it by then: a takeover, another kick, write-zero, a reset or a diagnosis
/// start. A replaced kick starts no sustain, as hwmon also answers `Ok` for a write that a newer
/// one replaced before it reached the fan.
async fn start_kick(
    state: &Rc<FanStateMap>,
    writer: &Rc<impl DutyWriter + 'static>,
    channel: ChannelRef<'_>,
    prior: ChannelEntry,
    plan: DispatchPlan,
    true_duty: Duty,
) -> Result<DispatchOutcome> {
    let mapped = plan.mapped;
    let kick_id = state.next_kick_id();
    state.replace(
        channel,
        ChannelEntry {
            state: FanState::KickQueued {
                kick_id,
                sustain_target: mapped.sustain,
            },
            under_diagnosis: prior.under_diagnosis,
            commanded_true_duty: Some(true_duty),
        },
    );
    let written = writer
        .write_device_duty(channel.device_uid, channel.channel_name, mapped.kick)
        .await;
    let current = state.entry(&channel);
    let latest_target = match current.state {
        FanState::KickQueued {
            kick_id: current_id,
            sustain_target,
        } if current_id == kick_id => Some(sustain_target),
        _ => None,
    };
    if let Some(sustain_target) = latest_target {
        let answered = if written.is_ok() {
            ChannelEntry {
                state: FanState::Kicking { sustain_target },
                ..current
            }
        } else {
            ChannelEntry {
                state: FanState::Off,
                commanded_true_duty: prior.commanded_true_duty,
                ..current
            }
        };
        state.replace(channel, answered);
    }
    written?;
    if latest_target.is_none() {
        return Ok(DispatchOutcome::Done(AppliedDuty::Kick {
            kick: mapped.kick,
            sustain: mapped.sustain,
        }));
    }
    Ok(DispatchOutcome::SustainPending {
        kick_duration_ms: plan.kick_duration_ms,
        kick_duty: mapped.kick,
        sustain_duty: mapped.sustain,
        walk_enabled: plan.walk_after_kick,
    })
}

/// Only the pending sustain target changes, so a target that oscillates
/// during a kick does not re-kick.
fn update_kick_target(
    state: &Rc<FanStateMap>,
    channel: ChannelRef<'_>,
    prior: ChannelEntry,
    new_sustain: Duty,
    true_duty: Duty,
) {
    let retargeted = match prior.state {
        FanState::KickQueued { kick_id, .. } => FanState::KickQueued {
            kick_id,
            sustain_target: new_sustain,
        },
        FanState::Off | FanState::Kicking { .. } | FanState::On => FanState::Kicking {
            sustain_target: new_sustain,
        },
    };
    state.replace(
        channel,
        ChannelEntry {
            state: retargeted,
            under_diagnosis: prior.under_diagnosis,
            commanded_true_duty: Some(true_duty),
        },
    );
}

async fn write_sustain_on(
    state: &Rc<FanStateMap>,
    writer: &Rc<impl DutyWriter + 'static>,
    channel: ChannelRef<'_>,
    on: ChannelEntry,
    sustain_duty: Duty,
) -> Result<()> {
    debug_assert_eq!(on.state, FanState::On);
    state.replace(channel, on);
    writer
        .write_device_duty(channel.device_uid, channel.channel_name, sustain_duty)
        .await
}

/// A failed write leaves the channel not driven, so a fan that stops before the next one still
/// gets its kick. Not if a newer change replaced the entry meanwhile.
async fn start_at_sustain(
    state: &Rc<FanStateMap>,
    writer: &Rc<impl DutyWriter + 'static>,
    channel: ChannelRef<'_>,
    sustain_duty: Duty,
    true_duty: Duty,
) -> Result<()> {
    debug_assert!(state.is_driven(&channel).not());
    let on = ChannelEntry::default_off().turned_on(true_duty);
    let written = write_sustain_on(state, writer, channel, on, sustain_duty).await;
    if written.is_err() && state.entry(&channel) == on {
        state.forget(&channel);
    }
    written
}

pub async fn complete_kick(
    state: &Rc<FanStateMap>,
    writer: &Rc<impl DutyWriter + 'static>,
    channel: ChannelRef<'_>,
    log_label: &str,
) {
    let target = {
        let entry = state.entry(&channel);
        match entry.state {
            FanState::Kicking { sustain_target } => {
                state.replace(
                    channel,
                    ChannelEntry {
                        state: FanState::On,
                        under_diagnosis: entry.under_diagnosis,
                        commanded_true_duty: entry.commanded_true_duty,
                    },
                );
                Some(sustain_target)
            }
            FanState::Off | FanState::KickQueued { .. } | FanState::On => None,
        }
    };
    if let Some(duty) = target {
        debug!("Calibration kick finished:: {log_label} | settling at device duty: {duty}%");
        if let Err(err) = writer
            .write_device_duty(channel.device_uid, channel.channel_name, duty)
            .await
        {
            if err.is::<VoidedWrite>().not() {
                warn!(
                    "Calibration sustain write of device duty {duty}% failed for {log_label} - {err}"
                );
            }
        }
    }
}

/// Separate from the timing loop so the step logic, including mid-walk target changes, is
/// testable without a runtime.
#[derive(Debug, PartialEq, Eq)]
enum WalkStep {
    Abort,
    Finalize,
    Write(Duty),
}

/// The caller passes the freshly read `FanState`, so a target lowered or raised mid-walk is
/// picked up on the next step (Graph-profile responsiveness).
fn next_walk_step(channel_state: FanState, walk_position: Duty) -> WalkStep {
    let target = match channel_state {
        FanState::Kicking { sustain_target } => sustain_target,
        FanState::Off | FanState::KickQueued { .. } | FanState::On => return WalkStep::Abort,
    };
    if target >= walk_position {
        return WalkStep::Finalize;
    }
    let next = walk_position.saturating_sub(WALK_STEP_DUTY).max(target);
    if next == target {
        WalkStep::Finalize
    } else {
        WalkStep::Write(next)
    }
}

pub async fn complete_kick_with_walk(
    state: &Rc<FanStateMap>,
    writer: &Rc<impl DutyWriter + 'static>,
    channel: ChannelRef<'_>,
    log_label: &str,
    kick_duty: Duty,
    step_interval_ms: u64,
) {
    let mut walk_position = kick_duty;
    let mut steps_taken: u32 = 0;
    loop {
        assert!(steps_taken < MAX_WALK_STEPS);
        match next_walk_step(state.entry(&channel).state, walk_position) {
            WalkStep::Abort => return,
            WalkStep::Finalize => {
                complete_kick(state, writer, channel, log_label).await;
                return;
            }
            WalkStep::Write(next) => {
                write_walk_step(writer, channel, log_label, next).await;
                walk_position = next;
                steps_taken += 1;
                rt::sleep(Duration::from_millis(step_interval_ms)).await;
            }
        }
    }
}

/// Logs and continues on error so a transient hardware failure does not
/// abandon the fan at the kick duty.
async fn write_walk_step(
    writer: &Rc<impl DutyWriter + 'static>,
    channel: ChannelRef<'_>,
    log_label: &str,
    duty: Duty,
) {
    debug!("Calibration walk-down:: {log_label} | device duty: {duty}%");
    if let Err(err) = writer
        .write_device_duty(channel.device_uid, channel.channel_name, duty)
        .await
    {
        if err.is::<VoidedWrite>().not() {
            warn!(
                "Calibration walk-down write of device duty {duty}% failed for {log_label} - {err}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::curve::{Calibration, CurveKind, DutySample};
    use super::super::ChannelKey;
    use super::*;

    const LABEL: &str = "dev-a | fan1";
    use crate::device::RPM;
    use chrono::Local;
    use std::cell::RefCell;
    use tokio::sync::oneshot;

    fn build_curve<F: FnMut(usize) -> RPM>(mut rpm_at: F) -> Vec<DutySample> {
        (0..21usize)
            .map(|i| DutySample {
                duty: u8::try_from(i).expect("fits in u8") * 5,
                rpm: rpm_at(i),
            })
            .collect()
    }

    struct MockWriter {
        writes: Rc<RefCell<Vec<(String, String, Duty)>>>,
        fail_next: Rc<RefCell<bool>>,
    }

    impl MockWriter {
        fn make() -> (Rc<Self>, Rc<RefCell<Vec<(String, String, Duty)>>>) {
            let writes = Rc::new(RefCell::new(Vec::new()));
            let writer = Rc::new(Self {
                writes: Rc::clone(&writes),
                fail_next: Rc::new(RefCell::new(false)),
            });
            (writer, writes)
        }

        fn make_failing_first() -> (Rc<Self>, Rc<RefCell<Vec<(String, String, Duty)>>>) {
            let writes = Rc::new(RefCell::new(Vec::new()));
            let writer = Rc::new(Self {
                writes: Rc::clone(&writes),
                fail_next: Rc::new(RefCell::new(true)),
            });
            (writer, writes)
        }
    }

    impl DutyWriter for MockWriter {
        async fn write_device_duty(
            &self,
            device_uid: &UID,
            channel_name: &str,
            device_duty: Duty,
        ) -> Result<()> {
            if *self.fail_next.borrow() {
                *self.fail_next.borrow_mut() = false;
                return Err(anyhow::anyhow!("simulated failure"));
            }
            self.writes.borrow_mut().push((
                device_uid.clone(),
                channel_name.to_string(),
                device_duty,
            ));
            Ok(())
        }
    }

    fn k(dev: &str, chan: &str) -> ChannelKey {
        (dev.to_string(), chan.to_string())
    }

    fn smooth_cal() -> Calibration {
        let up = build_curve(|i| 100 * u32::try_from(i).expect("fits in u32"));
        let down = up.clone();
        Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 500,
            min_start_duty: 5,
            min_sustain_duty: 5,
            min_stable_duty: 5,
            max_eff_duty: 95,
            rpm_max: 2000,
            curve_kind: CurveKind::Smooth,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        }
    }

    /// Its kick is far above its sustain duty.
    fn boosted_cal() -> Calibration {
        Calibration {
            kick_boost_override: Some(true),
            ..smooth_cal()
        }
    }

    fn stepped_cal() -> Calibration {
        let up = build_curve(|i| {
            if i < 5 {
                0
            } else if i < 13 {
                1000
            } else {
                2000
            }
        });
        let down = up.clone();
        Calibration {
            up_curve: up,
            down_curve: down,
            kick_duration_ms: 0,
            min_start_duty: 25,
            min_sustain_duty: 25,
            min_stable_duty: 25,
            max_eff_duty: 65,
            rpm_max: 2000,
            curve_kind: CurveKind::Stepped,
            warnings: Vec::new(),
            was_rpm_only: false,
            kick_boost_override: None,
            kick_duration_override_ms: None,
            walk_after_kick_override: None,
            timestamp: Local::now(),
        }
    }

    /// Keeps only the last device duty written, so a write allocates nothing of its own.
    #[cfg(feature = "gated-tests")]
    #[derive(Default)]
    struct LastDutyWriter {
        last_duty: std::cell::Cell<Option<Duty>>,
    }

    #[cfg(feature = "gated-tests")]
    impl DutyWriter for LastDutyWriter {
        async fn write_device_duty(&self, _: &UID, _: &str, device_duty: Duty) -> Result<()> {
            self.last_duty.set(Some(device_duty));
            Ok(())
        }
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_warm_dispatch_builds_no_channel_key() {
        let state = Rc::new(FanStateMap::new());
        let store = CalibrationStore::empty();
        let device_uid = "dev-a".to_string();
        store.insert_unsaved(k("dev-a", "fan2"), smooth_cal());
        let on = ChannelEntry {
            state: FanState::On,
            under_diagnosis: false,
            commanded_true_duty: Some(30),
        };
        state.replace(ChannelRef::new(&device_uid, "fan2"), on);
        let writer = Rc::new(LastDutyWriter::default());

        let (applied, allocations) = crate::alloc_count::count_allocations(|| {
            let unmapped = dispatch(&state, &store, &writer, &device_uid, "fan1", 42, None);
            let mapped = dispatch(&state, &store, &writer, &device_uid, "fan2", 50, None);
            (
                crate::rt::poll_to_end(unmapped).0.expect("ok"),
                crate::rt::poll_to_end(mapped).0.expect("ok"),
            )
        });

        assert_eq!(applied.0, AppliedDuty::Unmapped);
        assert!(matches!(applied.1, AppliedDuty::Mapped { .. }));
        assert!(writer.last_duty.get().is_some());
        assert_eq!(state.len(), 1, "the passthrough stores no entry");
        assert_eq!(allocations, 0);
    }

    #[test]
    fn uncalibrated_channel_passes_through() {
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let store = CalibrationStore::empty();
            let (writer, writes) = MockWriter::make();
            let applied = dispatch(
                &state,
                &store,
                &writer,
                &"dev-a".to_string(),
                "fan1",
                42,
                None,
            )
            .await
            .expect("ok");
            assert_eq!(applied, AppliedDuty::Unmapped);
            assert_eq!(
                writes.borrow().as_slice(),
                &[("dev-a".to_string(), "fan1".to_string(), 42)]
            );
            assert_eq!(state.entry(&k("dev-a", "fan1")).state, FanState::Off);
        });
    }

    #[test]
    fn stepped_calibration_passes_through() {
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let store = CalibrationStore::empty();
            store.insert_unsaved(k("dev-a", "fan1"), stepped_cal());
            let (writer, writes) = MockWriter::make();
            let applied = dispatch(
                &state,
                &store,
                &writer,
                &"dev-a".to_string(),
                "fan1",
                42,
                None,
            )
            .await
            .expect("ok");
            assert_eq!(applied, AppliedDuty::Unmapped);
            assert_eq!(writes.borrow().len(), 1);
            assert_eq!(writes.borrow()[0].2, 42);
            assert_eq!(state.entry(&k("dev-a", "fan1")).state, FanState::Off);
        });
    }

    #[test]
    fn channel_under_diagnosis_is_a_noop() {
        crate::rt::test_runtime(async {
            // The diagnoser writes directly to the repo, so an engine tick here
            // would stomp the sweep.
            let state = Rc::new(FanStateMap::new());
            state.set_under_diagnosis(k("dev-a", "fan1"), true);
            let store = CalibrationStore::empty();
            store.insert_unsaved(k("dev-a", "fan1"), smooth_cal());
            let (writer, writes) = MockWriter::make();
            let applied = dispatch(
                &state,
                &store,
                &writer,
                &"dev-a".to_string(),
                "fan1",
                42,
                None,
            )
            .await
            .expect("ok");
            assert_eq!(applied, AppliedDuty::Skipped);
            assert!(writes.borrow().is_empty());
        });
    }

    #[test]
    fn off_to_kicking_writes_kick_duty_and_updates_state() {
        crate::rt::test_runtime(async {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    let state = Rc::new(FanStateMap::new());
                    let store = CalibrationStore::empty();
                    store.insert_unsaved(k("dev-a", "fan1"), smooth_cal());
                    let (writer, writes) = MockWriter::make();
                    let applied = dispatch(
                        &state,
                        &store,
                        &writer,
                        &"dev-a".to_string(),
                        "fan1",
                        50,
                        None,
                    )
                    .await
                    .expect("ok");
                    // The timer is never driven here, so the deferred sustain
                    // write never fires before the LocalSet is dropped.
                    assert_eq!(writes.borrow().len(), 1);
                    let kick_written = writes.borrow()[0].2;
                    let mapped = smooth_cal().true_to_device(50).expect("smooth");
                    assert_eq!(kick_written, mapped.kick);
                    assert_eq!(
                        applied,
                        AppliedDuty::Kick {
                            kick: mapped.kick,
                            sustain: mapped.sustain
                        }
                    );
                    let entry = state.entry(&k("dev-a", "fan1"));
                    assert_eq!(
                        entry.state,
                        FanState::Kicking {
                            sustain_target: mapped.sustain
                        }
                    );
                })
                .await;
        });
    }

    #[test]
    fn failed_kick_write_returns_to_off_and_next_dispatch_kicks() {
        crate::rt::test_runtime(async {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    let state = Rc::new(FanStateMap::new());
                    let store = CalibrationStore::empty();
                    let key = k("dev-a", "fan1");
                    store.insert_unsaved(key.clone(), smooth_cal());
                    let (writer, writes) = MockWriter::make_failing_first();
                    let mapped = smooth_cal().true_to_device(50).expect("smooth");

                    let failed = dispatch(
                        &state,
                        &store,
                        &writer,
                        &"dev-a".to_string(),
                        "fan1",
                        50,
                        None,
                    )
                    .await;
                    assert!(failed.is_err());
                    assert!(writes.borrow().is_empty());
                    // The prior entry is back: the failed duty was never commanded.
                    assert_eq!(state.entry(&key), ChannelEntry::default_off());

                    let applied = dispatch(
                        &state,
                        &store,
                        &writer,
                        &"dev-a".to_string(),
                        "fan1",
                        50,
                        None,
                    )
                    .await
                    .expect("retry kicks");
                    assert_eq!(
                        applied,
                        AppliedDuty::Kick {
                            kick: mapped.kick,
                            sustain: mapped.sustain
                        }
                    );
                    assert_eq!(
                        writes.borrow().as_slice(),
                        &[("dev-a".to_string(), "fan1".to_string(), mapped.kick)]
                    );
                    assert_eq!(
                        state.entry(&key).state,
                        FanState::Kicking {
                            sustain_target: mapped.sustain
                        }
                    );
                })
                .await;
        });
    }

    #[test]
    fn an_undriven_fan_at_a_sustained_speed_is_not_kicked() {
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let store = CalibrationStore::empty();
            let key = k("dev-a", "fan1");
            store.insert_unsaved(key.clone(), boosted_cal());
            let (writer, writes) = MockWriter::make();

            // The least that counts as sustained: 100 RPM less the 25% tolerance.
            let applied = dispatch(&state, &store, &writer, &key.0, "fan1", 10, Some(75))
                .await
                .expect("ok");

            let sustain = boosted_cal().true_to_device(10).expect("smooth").sustain;
            assert_eq!(
                applied,
                AppliedDuty::Mapped {
                    device_duty: sustain
                }
            );
            assert_eq!(
                writes.borrow().as_slice(),
                &[(key.0.clone(), key.1.clone(), sustain)]
            );
            let entry = state.entry(&key);
            assert_eq!(entry.state, FanState::On);
            assert_eq!(entry.commanded_true_duty, Some(10));
        });
    }

    #[test]
    fn a_fan_that_may_not_keep_spinning_is_kicked() {
        crate::rt::test_runtime(async {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    // The calibration sustains 100 RPM at the least, less the 25% tolerance.
                    for rpm in [None, Some(0), Some(74)] {
                        let state = Rc::new(FanStateMap::new());
                        let store = CalibrationStore::empty();
                        let key = k("dev-a", "fan1");
                        store.insert_unsaved(key.clone(), boosted_cal());
                        let (writer, writes) = MockWriter::make();

                        dispatch(&state, &store, &writer, &key.0, "fan1", 10, rpm)
                            .await
                            .expect("ok");

                        let kick = boosted_cal().true_to_device(10).expect("smooth").kick;
                        assert_eq!(
                            writes.borrow().as_slice(),
                            &[(key.0.clone(), key.1.clone(), kick)],
                            "{rpm:?}"
                        );
                    }
                })
                .await;
        });
    }

    #[test]
    fn a_fan_commanded_to_zero_is_kicked_while_it_still_turns() {
        crate::rt::test_runtime(async {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    let state = Rc::new(FanStateMap::new());
                    let store = CalibrationStore::empty();
                    let key = k("dev-a", "fan1");
                    store.insert_unsaved(key.clone(), boosted_cal());
                    let (writer, writes) = MockWriter::make();

                    for true_duty in [0, 10] {
                        dispatch(
                            &state,
                            &store,
                            &writer,
                            &key.0,
                            "fan1",
                            true_duty,
                            Some(700),
                        )
                        .await
                        .expect("ok");
                    }

                    let kick = boosted_cal().true_to_device(10).expect("smooth").kick;
                    let duties: Vec<Duty> = writes.borrow().iter().map(|write| write.2).collect();
                    assert_eq!(duties, vec![0, kick]);
                })
                .await;
        });
    }

    #[test]
    fn a_fan_that_stops_after_a_failed_first_write_is_kicked() {
        crate::rt::test_runtime(async {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    let state = Rc::new(FanStateMap::new());
                    let store = CalibrationStore::empty();
                    let key = k("dev-a", "fan1");
                    store.insert_unsaved(key.clone(), boosted_cal());
                    let (writer, writes) = MockWriter::make_failing_first();

                    let failed =
                        dispatch(&state, &store, &writer, &key.0, "fan1", 10, Some(700)).await;
                    assert!(failed.is_err());
                    assert!(state.is_driven(&key).not());

                    dispatch(&state, &store, &writer, &key.0, "fan1", 10, Some(0))
                        .await
                        .expect("ok");

                    let kick = boosted_cal().true_to_device(10).expect("smooth").kick;
                    assert_eq!(
                        writes.borrow().as_slice(),
                        &[(key.0.clone(), key.1.clone(), kick)]
                    );
                })
                .await;
        });
    }

    /// Answers its first write only when told to, and every later one at once.
    struct LateFirstAnswer {
        first_answer: RefCell<Option<oneshot::Receiver<Result<()>>>>,
        duties: RefCell<Vec<Duty>>,
    }

    impl DutyWriter for LateFirstAnswer {
        async fn write_device_duty(&self, _: &UID, _: &str, device_duty: Duty) -> Result<()> {
            self.duties.borrow_mut().push(device_duty);
            let first_answer = self.first_answer.borrow_mut().take();
            match first_answer {
                Some(answer) => answer.await.expect("the test answers"),
                None => Ok(()),
            }
        }
    }

    #[test]
    fn a_coasting_fan_is_kicked_after_a_cancelled_sweep() {
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let store = CalibrationStore::empty();
            let key = k("dev-a", "fan1");
            store.insert_unsaved(key.clone(), boosted_cal());
            let (writer, writes) = MockWriter::make();

            // The sweep writes its raw duties past the dispatch, 0 among them.
            state.begin_diagnosis(key.clone());
            state.set_under_diagnosis(key.clone(), false);
            dispatch(&state, &store, &writer, &key.0, "fan1", 10, Some(700))
                .await
                .expect("ok");

            let kick = boosted_cal().true_to_device(10).expect("smooth").kick;
            assert_eq!(
                writes.borrow().as_slice(),
                &[(key.0.clone(), key.1.clone(), kick)]
            );
        });
    }

    #[test]
    fn a_coasting_fan_is_kicked_after_a_takeover_voids_its_kick() {
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let store = CalibrationStore::empty();
            let key = k("dev-a", "fan1");
            store.insert_unsaved(key.clone(), boosted_cal());
            let writer = Rc::new(LateFirstAnswer {
                first_answer: RefCell::default(),
                duties: RefCell::default(),
            });
            dispatch(&state, &store, &writer, &key.0, "fan1", 0, Some(700))
                .await
                .expect("ok");
            let (answer_kick, kick_answer) = oneshot::channel();
            writer.first_answer.replace(Some(kick_answer));
            let takeover = async {
                state.end_queued_kick(&key);
                answer_kick.send(Err(VoidedWrite.into())).unwrap();
                dispatch(&state, &store, &writer, &key.0, "fan1", 10, Some(700)).await
            };

            let voided = dispatch(&state, &store, &writer, &key.0, "fan1", 30, Some(700));
            let (voided, newer) = futures_util::join!(voided, takeover);

            assert!(voided.is_err());
            assert!(newer.is_ok(), "{newer:?}");
            let kick_at = |true_duty| boosted_cal().true_to_device(true_duty).unwrap().kick;
            assert_eq!(
                writer.duties.borrow().as_slice(),
                &[0, kick_at(30), kick_at(10)]
            );
        });
    }

    #[test]
    fn a_coasting_fan_is_kicked_after_a_reset() {
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let store = CalibrationStore::empty();
            let key = k("dev-a", "fan1");
            store.insert_unsaved(key.clone(), boosted_cal());
            let (writer, writes) = MockWriter::make();

            dispatch(&state, &store, &writer, &key.0, "fan1", 0, Some(700))
                .await
                .expect("ok");
            state.stop_driving(&key);
            dispatch(&state, &store, &writer, &key.0, "fan1", 10, Some(700))
                .await
                .expect("ok");

            let kick = boosted_cal().true_to_device(10).expect("smooth").kick;
            let duties: Vec<Duty> = writes.borrow().iter().map(|write| write.2).collect();
            assert_eq!(duties, vec![0, kick]);
        });
    }

    #[test]
    fn a_speed_set_while_a_kick_is_unanswered_reaches_the_fan() {
        crate::rt::test_runtime(async {
            for (is_reset_between, is_first_void) in
                [(false, true), (false, false), (true, true), (true, false)]
            {
                let state = Rc::new(FanStateMap::new());
                let store = CalibrationStore::empty();
                let device_uid = "dev-a".to_string();
                let key = k("dev-a", "fan1");
                store.insert_unsaved(key.clone(), smooth_cal());
                let (answer_first, first_answer) = oneshot::channel();
                let writer = Rc::new(LateFirstAnswer {
                    first_answer: RefCell::new(Some(first_answer)),
                    duties: RefCell::default(),
                });
                let newer_change = async {
                    if is_reset_between {
                        state.stop_driving(&key);
                    } else {
                        // As the engine does when a setting takes the fan over.
                        state.end_queued_kick(&key);
                    }
                    let first_written = if is_first_void {
                        Err(VoidedWrite.into())
                    } else {
                        Ok(())
                    };
                    answer_first.send(first_written).unwrap();
                    dispatch(&state, &store, &writer, &device_uid, "fan1", 70, None).await
                };

                let older = dispatch(&state, &store, &writer, &device_uid, "fan1", 50, None);
                let (older, newer) = futures_util::join!(older, newer_change);
                complete_kick(&state, &writer, (&key).into(), LABEL).await;

                let mapped = smooth_cal().true_to_device(70).expect("smooth");
                assert_eq!(older.is_err(), is_first_void);
                assert!(newer.is_ok(), "{newer:?}");
                assert_eq!(writer.duties.borrow().last(), Some(&mapped.sustain));
                let entry = state.entry(&key);
                assert_eq!(entry.state, FanState::On);
                assert_eq!(entry.commanded_true_duty, Some(70));
            }
        });
    }

    #[test]
    fn duties_during_an_unanswered_kick_only_move_its_sustain() {
        crate::rt::test_runtime(async {
            tokio::time::pause();
            for is_written in [true, false] {
                let state = Rc::new(FanStateMap::new());
                let store = CalibrationStore::empty();
                let device_uid = "dev-a".to_string();
                let key = k("dev-a", "fan1");
                store.insert_unsaved(key.clone(), smooth_cal());
                let (answer_first, first_answer) = oneshot::channel();
                let writer = Rc::new(LateFirstAnswer {
                    first_answer: RefCell::new(Some(first_answer)),
                    duties: RefCell::default(),
                });
                let ticks = async {
                    for true_duty in [60, 70] {
                        let ticked = dispatch(
                            &state,
                            &store,
                            &writer,
                            &device_uid,
                            "fan1",
                            true_duty,
                            None,
                        );
                        let sustain = smooth_cal().true_to_device(true_duty).unwrap().sustain;
                        let applied = ticked.await.unwrap();
                        assert_eq!(applied, AppliedDuty::Retargeted { sustain });
                        assert!(applied.wrote_nothing());
                    }
                    let answer = if is_written {
                        Ok(())
                    } else {
                        Err(anyhow::anyhow!("simulated failure"))
                    };
                    answer_first.send(answer).unwrap();
                };

                let kick = dispatch(&state, &store, &writer, &device_uid, "fan1", 50, None);
                let (kicked, ()) = futures_util::join!(kick, ticks);
                // Virtual time, long past the kick window and the walk-down.
                rt::sleep(Duration::from_secs(600)).await;

                assert_eq!(kicked.is_ok(), is_written);
                let duties = writer.duties.borrow();
                assert_eq!(duties[0], smooth_cal().true_to_device(50).unwrap().kick);
                let entry = state.entry(&key);
                if is_written {
                    let sustain = smooth_cal().true_to_device(70).unwrap().sustain;
                    assert_eq!(duties.last(), Some(&sustain));
                    assert_eq!(entry.state, FanState::On);
                    assert_eq!(entry.commanded_true_duty, Some(70));
                } else {
                    assert_eq!(duties.len(), 1);
                    assert_eq!(entry, ChannelEntry::default_off());
                }
            }
        });
    }

    #[test]
    fn write_zero_from_kicking_returns_to_off() {
        crate::rt::test_runtime(async {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    let state = Rc::new(FanStateMap::new());
                    let store = CalibrationStore::empty();
                    store.insert_unsaved(k("dev-a", "fan1"), smooth_cal());
                    let (writer, writes) = MockWriter::make();
                    dispatch(
                        &state,
                        &store,
                        &writer,
                        &"dev-a".to_string(),
                        "fan1",
                        50,
                        None,
                    )
                    .await
                    .expect("kick");
                    let applied = dispatch(
                        &state,
                        &store,
                        &writer,
                        &"dev-a".to_string(),
                        "fan1",
                        0,
                        None,
                    )
                    .await
                    .expect("zero");
                    assert_eq!(applied, AppliedDuty::Mapped { device_duty: 0 });
                    let log = writes.borrow().clone();
                    assert_eq!(log.len(), 2);
                    assert_eq!(log[1].2, 0);
                    assert_eq!(state.entry(&k("dev-a", "fan1")).state, FanState::Off);
                    complete_kick(&state, &writer, (&k("dev-a", "fan1")).into(), LABEL).await;
                    assert_eq!(writes.borrow().len(), 2);
                    assert_eq!(state.entry(&k("dev-a", "fan1")).state, FanState::Off);
                })
                .await;
        });
    }

    #[test]
    fn mid_kick_dispatch_updates_sustain_target_without_writing() {
        crate::rt::test_runtime(async {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    let state = Rc::new(FanStateMap::new());
                    let store = CalibrationStore::empty();
                    store.insert_unsaved(k("dev-a", "fan1"), smooth_cal());
                    let (writer, writes) = MockWriter::make();
                    let cal = smooth_cal();
                    dispatch(
                        &state,
                        &store,
                        &writer,
                        &"dev-a".to_string(),
                        "fan1",
                        50,
                        None,
                    )
                    .await
                    .expect("kick");
                    assert_eq!(writes.borrow().len(), 1);
                    let applied = dispatch(
                        &state,
                        &store,
                        &writer,
                        &"dev-a".to_string(),
                        "fan1",
                        70,
                        None,
                    )
                    .await
                    .expect("mid-kick update");
                    assert_eq!(writes.borrow().len(), 1, "no extra hardware write");
                    let expected_sustain = cal.true_to_device(70).expect("smooth").sustain;
                    assert_eq!(
                        applied,
                        AppliedDuty::Retargeted {
                            sustain: expected_sustain
                        }
                    );
                    assert_eq!(
                        state.entry(&k("dev-a", "fan1")).state,
                        FanState::Kicking {
                            sustain_target: expected_sustain
                        }
                    );
                    complete_kick(&state, &writer, (&k("dev-a", "fan1")).into(), LABEL).await;
                    assert_eq!(writes.borrow().len(), 2);
                    assert_eq!(writes.borrow()[1].2, expected_sustain);
                    assert_eq!(state.entry(&k("dev-a", "fan1")).state, FanState::On);
                })
                .await;
        });
    }

    #[test]
    fn on_state_writes_sustain_directly() {
        crate::rt::test_runtime(async {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    let state = Rc::new(FanStateMap::new());
                    let key = k("dev-a", "fan1");
                    state.replace(
                        (&key).into(),
                        ChannelEntry {
                            state: FanState::On,
                            under_diagnosis: false,
                            commanded_true_duty: None,
                        },
                    );
                    let store = CalibrationStore::empty();
                    store.insert_unsaved(key.clone(), smooth_cal());
                    let (writer, writes) = MockWriter::make();
                    let applied = dispatch(
                        &state,
                        &store,
                        &writer,
                        &"dev-a".to_string(),
                        "fan1",
                        80,
                        None,
                    )
                    .await
                    .expect("ok");
                    let expected = smooth_cal().true_to_device(80).expect("smooth").sustain;
                    assert_eq!(
                        applied,
                        AppliedDuty::Mapped {
                            device_duty: expected
                        }
                    );
                    assert_eq!(writes.borrow().len(), 1);
                    assert_eq!(writes.borrow()[0].2, expected);
                    assert_eq!(state.entry(&key).state, FanState::On);
                })
                .await;
        });
    }

    #[test]
    fn complete_kick_on_off_state_is_noop() {
        crate::rt::test_runtime(async {
            // A stale spawned task must not overwrite a user-set zero with a
            // stale sustain.
            let state = Rc::new(FanStateMap::new());
            let key = k("dev-a", "fan1");
            state.replace(
                (&key).into(),
                ChannelEntry {
                    state: FanState::Off,
                    under_diagnosis: false,
                    commanded_true_duty: None,
                },
            );
            let (writer, writes) = MockWriter::make();
            complete_kick(&state, &writer, (&key).into(), LABEL).await;
            assert!(writes.borrow().is_empty());
            assert_eq!(state.entry(&key).state, FanState::Off);
        });
    }

    // 0 so the walk's inter-step sleeps resolve instantly on any runtime, with no dependency on
    // Tokio's paused virtual clock.
    const TEST_STEP_INTERVAL_MS: u64 = 0;

    #[test]
    fn walk_steps_down_in_increments() {
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let key = k("dev-a", "fan1");
            let (writer, writes) = MockWriter::make();
            state.replace(
                (&key).into(),
                ChannelEntry {
                    state: FanState::Kicking { sustain_target: 5 },
                    under_diagnosis: false,
                    commanded_true_duty: None,
                },
            );
            // Walk: 20 -> 17 -> 14 -> 11 -> 8 -> 5: four stepped writes plus the
            // final write of the target via complete_kick.
            complete_kick_with_walk(
                &state,
                &writer,
                (&key).into(),
                LABEL,
                20,
                TEST_STEP_INTERVAL_MS,
            )
            .await;
            let writes_vec = writes.borrow().clone();
            assert_eq!(writes_vec.len(), 5, "writes: {writes_vec:?}");
            assert_eq!(writes_vec[0].2, 17);
            assert_eq!(writes_vec[1].2, 14);
            assert_eq!(writes_vec[2].2, 11);
            assert_eq!(writes_vec[3].2, 8);
            assert_eq!(writes_vec[4].2, 5);
            assert_eq!(state.entry(&key).state, FanState::On);
        });
    }

    #[test]
    fn walk_skipped_when_kick_equals_sustain() {
        // At high true-duty the boost is a no-op, so kick == sustain.
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let key = k("dev-a", "fan1");
            let (writer, writes) = MockWriter::make();
            state.replace(
                (&key).into(),
                ChannelEntry {
                    state: FanState::Kicking { sustain_target: 50 },
                    under_diagnosis: false,
                    commanded_true_duty: None,
                },
            );
            complete_kick_with_walk(
                &state,
                &writer,
                (&key).into(),
                LABEL,
                50,
                TEST_STEP_INTERVAL_MS,
            )
            .await;
            let writes_vec = writes.borrow().clone();
            assert_eq!(writes_vec.len(), 1, "writes: {writes_vec:?}");
            assert_eq!(writes_vec[0].2, 50);
            assert_eq!(state.entry(&key).state, FanState::On);
        });
    }

    #[test]
    fn walk_picks_up_mid_walk_lower_target() {
        assert_eq!(
            next_walk_step(FanState::Kicking { sustain_target: 15 }, 30),
            WalkStep::Write(27)
        );
        assert_eq!(
            next_walk_step(FanState::Kicking { sustain_target: 10 }, 27),
            WalkStep::Write(24)
        );
        assert_eq!(
            next_walk_step(FanState::Kicking { sustain_target: 10 }, 12),
            WalkStep::Finalize
        );
    }

    #[test]
    fn walk_jumps_up_when_mid_walk_target_rises() {
        // A target that rises to or above the walk position (a temperature spike during the
        // walk) must finalize at once: cooling responsiveness.
        assert_eq!(
            next_walk_step(FanState::Kicking { sustain_target: 5 }, 30),
            WalkStep::Write(27)
        );
        assert_eq!(
            next_walk_step(FanState::Kicking { sustain_target: 28 }, 27),
            WalkStep::Finalize
        );
    }

    #[test]
    fn walk_aborts_when_state_goes_off() {
        // Aborting keeps the walk from stomping the just-written zero.
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let key = k("dev-a", "fan1");
            let (writer, writes) = MockWriter::make();
            state.replace(
                (&key).into(),
                ChannelEntry {
                    state: FanState::Off,
                    under_diagnosis: false,
                    commanded_true_duty: None,
                },
            );
            complete_kick_with_walk(
                &state,
                &writer,
                (&key).into(),
                LABEL,
                30,
                TEST_STEP_INTERVAL_MS,
            )
            .await;
            assert!(writes.borrow().is_empty());
            assert_eq!(state.entry(&key).state, FanState::Off);
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn dispatch_skips_walk_when_override_disables_it() {
        // The kick-duration override is 0 so the deferred task runs promptly without depending on
        // a paused clock.
        crate::rt::test_runtime(async {
            let state = Rc::new(FanStateMap::new());
            let store = CalibrationStore::empty();
            let mut cal = smooth_cal();
            cal.walk_after_kick_override = Some(false);
            cal.kick_duration_override_ms = Some(0);
            store.insert_unsaved(k("dev-a", "fan1"), cal.clone());
            let (writer, writes) = MockWriter::make();
            dispatch(
                &state,
                &store,
                &writer,
                &"dev-a".to_string(),
                "fan1",
                50,
                None,
            )
            .await
            .expect("kick");
            assert_eq!(writes.borrow().len(), 1);
            let mapped = cal.true_to_device(50).expect("smooth");
            assert_eq!(writes.borrow()[0].2, mapped.kick);

            // The walk path would produce several intermediate writes, so a single sustain
            // write distinguishes the two.
            crate::rt::sleep(Duration::from_millis(20)).await;

            let log = writes.borrow().clone();
            assert_eq!(log.len(), 2, "expected kick + sustain, got: {log:?}");
            assert_eq!(log[1].2, mapped.sustain);
            assert_eq!(state.entry(&k("dev-a", "fan1")).state, FanState::On);
        });
    }

    #[test]
    fn dispatch_records_commanded_true_duty_across_state_transitions() {
        crate::rt::test_runtime(async {
            let local = tokio::task::LocalSet::new();
            local
                .run_until(async {
                    let state = Rc::new(FanStateMap::new());
                    let store = CalibrationStore::empty();
                    let device_uid = "dev-a".to_string();
                    let key = k(&device_uid, "fan1");
                    store.insert_unsaved(key.clone(), smooth_cal());
                    let (writer, _writes) = MockWriter::make();

                    dispatch(&state, &store, &writer, &device_uid, "fan1", 50, None)
                        .await
                        .expect("kick");
                    assert_eq!(state.entry(&key).commanded_true_duty, Some(50));

                    dispatch(&state, &store, &writer, &device_uid, "fan1", 70, None)
                        .await
                        .expect("update");
                    assert_eq!(state.entry(&key).commanded_true_duty, Some(70));

                    complete_kick(&state, &writer, (&key).into(), LABEL).await;
                    assert_eq!(state.entry(&key).state, FanState::On);
                    assert_eq!(state.entry(&key).commanded_true_duty, Some(70));

                    dispatch(&state, &store, &writer, &device_uid, "fan1", 40, None)
                        .await
                        .expect("on-write");
                    assert_eq!(state.entry(&key).commanded_true_duty, Some(40));

                    dispatch(&state, &store, &writer, &device_uid, "fan1", 0, None)
                        .await
                        .expect("zero");
                    assert_eq!(state.entry(&key).state, FanState::Off);
                    assert_eq!(state.entry(&key).commanded_true_duty, Some(0));
                })
                .await;
        });
    }
}

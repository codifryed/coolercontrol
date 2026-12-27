// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-channel runtime state for the calibrated dispatch layer. Transition
//! logic lives in `dispatch.rs`.

use super::{ChannelKey, ChannelRef};
use crate::device::Duty;
use indexmap::{Equivalent, IndexMap};
use std::cell::{Cell, RefCell};
use std::hash::Hash;
use std::ops::Not;

/// `commanded_true_duty` lets the status augmenter recover the user-facing
/// duty exactly when the hardware-reported device duty's preimage still
/// contains it, closing the residual cross-fan drift the stateless reverse
/// map can not eliminate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelEntry {
    pub state: FanState,
    pub under_diagnosis: bool,
    pub commanded_true_duty: Option<Duty>,
}

impl ChannelEntry {
    pub fn default_off() -> Self {
        Self {
            state: FanState::Off,
            under_diagnosis: false,
            commanded_true_duty: None,
        }
    }

    pub fn turned_on(self, true_duty: Duty) -> Self {
        Self {
            state: FanState::On,
            commanded_true_duty: Some(true_duty),
            ..self
        }
    }
}

/// `KickQueued` lasts until the kick write is answered. A takeover must end it, as
/// the kick may be void: a target given to it would be lost.
///
/// Both kick states carry the sustain duty the deferred task writes when the kick
/// window elapses. Later ticks update it in place, so a new target does not re-kick,
/// which on a slow device would put the sustain off for as long as the duty changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FanState {
    Off,
    KickQueued { kick_id: u64, sustain_target: Duty },
    Kicking { sustain_target: Duty },
    On,
}

#[allow(dead_code)] // predicate helpers; dispatch uses pattern matching directly.
impl FanState {
    pub fn is_off(self) -> bool {
        matches!(self, Self::Off)
    }

    pub fn is_kicking(self) -> bool {
        matches!(self, Self::Kicking { .. })
    }

    pub fn is_on(self) -> bool {
        matches!(self, Self::On)
    }

    pub fn sustain_target(self) -> Option<Duty> {
        match self {
            Self::KickQueued { sustain_target, .. } | Self::Kicking { sustain_target } => {
                Some(sustain_target)
            }
            Self::Off | Self::On => None,
        }
    }
}

/// Looked up by `&ChannelKey` or by `&ChannelRef`, so the duty write path builds no owned key.
///
/// An entry means that the daemon has driven the channel since it started, so its fan may be
/// stopping, whatever its RPM says. Only `forget` removes one.
pub struct FanStateMap {
    inner: RefCell<IndexMap<ChannelKey, ChannelEntry>>,
    /// Not kept per entry: a reset ends the kick's state, while the kick itself is unanswered.
    last_kick_id: Cell<u64>,
}

impl Default for FanStateMap {
    fn default() -> Self {
        Self::new()
    }
}

impl FanStateMap {
    pub fn new() -> Self {
        Self {
            inner: RefCell::new(IndexMap::new()),
            last_kick_id: Cell::new(0),
        }
    }

    pub fn next_kick_id(&self) -> u64 {
        // One more than the last, so no two kicks share an id.
        let kick_id = self.last_kick_id.get() + 1;
        self.last_kick_id.set(kick_id);
        kick_id
    }

    pub fn entry<Q>(&self, key: &Q) -> ChannelEntry
    where
        Q: Hash + Equivalent<ChannelKey> + ?Sized,
    {
        self.inner
            .borrow()
            .get(key)
            .copied()
            .unwrap_or_else(ChannelEntry::default_off)
    }

    /// Only a channel's first entry builds an owned key.
    pub fn replace(&self, key: ChannelRef<'_>, entry: ChannelEntry) {
        let mut inner = self.inner.borrow_mut();
        if let Some(stored) = inner.get_mut(&key) {
            *stored = entry;
        } else {
            inner.insert(key.to_key(), entry);
        }
        debug_assert_eq!(inner.get(&key), Some(&entry));
    }

    pub fn is_driven<Q>(&self, key: &Q) -> bool
    where
        Q: Hash + Equivalent<ChannelKey> + ?Sized,
    {
        self.inner.borrow().contains_key(key)
    }

    pub fn is_under_diagnosis<Q>(&self, key: &Q) -> bool
    where
        Q: Hash + Equivalent<ChannelKey> + ?Sized,
    {
        self.inner
            .borrow()
            .get(key)
            .is_some_and(|entry| entry.under_diagnosis)
    }

    /// Sweep start must use `begin_diagnosis` instead, which also resets the
    /// `FanState` to `Off`.
    pub fn set_under_diagnosis(&self, key: ChannelKey, value: bool) {
        let mut inner = self.inner.borrow_mut();
        let entry = inner.entry(key).or_insert_with(ChannelEntry::default_off);
        entry.under_diagnosis = value;
    }

    /// Resetting to `Off` prevents a stale pre-diagnosis `Kicking` from firing
    /// its deferred sustain-write over the sweep's raw writes, and lets the
    /// post-sweep restore start afresh under the new calibration.
    /// The commanded cache is cleared so the post-sweep augmenter does not match
    /// stale values against the new calibration's curves.
    pub fn begin_diagnosis(&self, key: ChannelKey) {
        self.inner.borrow_mut().insert(
            key,
            ChannelEntry {
                state: FanState::Off,
                under_diagnosis: true,
                commanded_true_duty: None,
            },
        );
    }

    /// `None` for channels never written by us (uncalibrated pass-through,
    /// post-diagnosis, fresh startup) or reset to device control.
    pub fn commanded_true_duty<Q>(&self, key: &Q) -> Option<Duty>
    where
        Q: Hash + Equivalent<ChannelKey> + ?Sized,
    {
        self.inner
            .borrow()
            .get(key)
            .and_then(|entry| entry.commanded_true_duty)
    }

    /// Stop driving a channel: back to `Off` with no commanded duty, so a kick in flight
    /// aborts and the next start from rest kicks again. Keeps `under_diagnosis`, which only the
    /// sweep that set it may clear.
    pub fn stop_driving<Q>(&self, key: &Q)
    where
        Q: Hash + Equivalent<ChannelKey> + ?Sized,
    {
        if let Some(entry) = self.inner.borrow_mut().get_mut(key) {
            entry.state = FanState::Off;
            entry.commanded_true_duty = None;
        }
    }

    /// The firmware drives the channel by a curve of ours, and may stop its fan, so this counts as
    /// driven also for a channel without an entry.
    pub fn hand_to_firmware(&self, key: ChannelRef<'_>) {
        debug_assert!(self.is_under_diagnosis(&key).not());
        self.replace(key, ChannelEntry::default_off());
    }

    /// For a takeover of the channel, which makes an unanswered kick void. One already answered
    /// goes on to settle at the new owner's duty. Should it end before that duty is known, it
    /// writes its old one first.
    pub fn end_queued_kick<Q>(&self, key: &Q)
    where
        Q: Hash + Equivalent<ChannelKey> + ?Sized,
    {
        if let Some(entry) = self.inner.borrow_mut().get_mut(key) {
            if matches!(entry.state, FanState::KickQueued { .. }) {
                entry.state = FanState::Off;
                entry.commanded_true_duty = None;
            }
        }
    }

    /// Only for a channel whose first write failed: it counts as not driven again.
    pub fn forget<Q>(&self, key: &Q)
    where
        Q: Hash + Equivalent<ChannelKey> + ?Sized,
    {
        self.inner.borrow_mut().swap_remove(key);
    }

    #[allow(dead_code)] // test-only; useful production API.
    pub fn len(&self) -> usize {
        self.inner.borrow().len()
    }

    #[allow(dead_code)] // test-only; useful production API.
    pub fn is_empty(&self) -> bool {
        self.inner.borrow().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(dev: &str, chan: &str) -> ChannelKey {
        (dev.to_string(), chan.to_string())
    }

    #[test]
    fn fresh_map_is_empty() {
        let map = FanStateMap::new();
        assert_eq!(map.len(), 0);
        assert!(map.is_empty());
        let entry = map.entry(&k("dev-a", "fan1"));
        assert_eq!(entry.state, FanState::Off);
        assert!(entry.under_diagnosis.not());
    }

    #[test]
    fn replace_then_entry_returns_value() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        let target = ChannelEntry {
            state: FanState::Kicking { sustain_target: 30 },
            under_diagnosis: false,
            commanded_true_duty: None,
        };
        map.replace((&key).into(), target);
        assert_eq!(map.entry(&key), target);
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn replace_overwrites_previous_state() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        map.replace(
            (&key).into(),
            ChannelEntry {
                state: FanState::Kicking { sustain_target: 30 },
                under_diagnosis: false,
                commanded_true_duty: None,
            },
        );
        map.replace(
            (&key).into(),
            ChannelEntry {
                state: FanState::On,
                under_diagnosis: false,
                commanded_true_duty: None,
            },
        );
        assert_eq!(map.entry(&key).state, FanState::On);
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn a_borrowed_key_reaches_the_entry_an_owned_key_stored() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        let on = ChannelEntry {
            state: FanState::On,
            under_diagnosis: false,
            commanded_true_duty: Some(40),
        };

        map.replace(ChannelRef::new(&key.0, "fan1"), on);
        map.set_under_diagnosis(key.clone(), true);

        assert_eq!(map.entry(&key).state, FanState::On);
        assert!(map.is_under_diagnosis(&ChannelRef::from(&key)));
        assert_eq!(map.commanded_true_duty(&ChannelRef::from(&key)), Some(40));
        assert!(map
            .is_under_diagnosis(&ChannelRef::new(&key.0, "fan2"))
            .not());
        assert_eq!(map.len(), 1);
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn replacing_a_known_channels_entry_allocates_nothing() {
        let map = FanStateMap::new();
        let device_uid = "dev-a".to_string();
        let channel = ChannelRef::new(&device_uid, "fan1");
        map.replace(channel, ChannelEntry::default_off());
        let on = ChannelEntry {
            state: FanState::On,
            under_diagnosis: false,
            commanded_true_duty: Some(55),
        };

        let (entry, allocations) = crate::alloc_count::count_allocations(|| {
            map.replace(channel, on);
            map.entry(&channel)
        });

        assert_eq!(entry, on);
        assert_eq!(map.len(), 1);
        assert_eq!(allocations, 0);
    }

    #[test]
    fn set_under_diagnosis_round_trips() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        assert!(map.is_under_diagnosis(&key).not());
        map.set_under_diagnosis(key.clone(), true);
        assert!(map.is_under_diagnosis(&key));
        map.set_under_diagnosis(key.clone(), false);
        assert!(map.is_under_diagnosis(&key).not());
    }

    #[test]
    fn set_under_diagnosis_preserves_fan_state() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        map.replace(
            (&key).into(),
            ChannelEntry {
                state: FanState::On,
                under_diagnosis: false,
                commanded_true_duty: None,
            },
        );
        map.set_under_diagnosis(key.clone(), true);
        let observed = map.entry(&key);
        assert_eq!(observed.state, FanState::On);
        assert!(observed.under_diagnosis);
    }

    #[test]
    fn forget_drops_entry() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        map.replace(
            (&key).into(),
            ChannelEntry {
                state: FanState::On,
                under_diagnosis: false,
                commanded_true_duty: None,
            },
        );
        assert!(map.is_driven(&key));
        map.forget(&key);
        assert!(map.is_driven(&key).not());
        assert_eq!(map.entry(&key).state, FanState::Off);
    }

    #[test]
    fn stop_driving_keeps_the_channel_marked_as_driven() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        map.replace(
            (&key).into(),
            ChannelEntry {
                state: FanState::Kicking { sustain_target: 30 },
                under_diagnosis: false,
                commanded_true_duty: Some(35),
            },
        );
        assert!(map.entry(&key).state.is_kicking());

        map.stop_driving(&ChannelRef::from(&key));

        assert_eq!(map.entry(&key), ChannelEntry::default_off());
        assert!(map.is_driven(&key));
    }

    #[test]
    fn stop_driving_keeps_the_diagnosis_flag() {
        // Only the sweep clears its own flag, or a later apply would write over the
        // sweep's raw duties.
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        map.replace(
            (&key).into(),
            ChannelEntry {
                state: FanState::On,
                under_diagnosis: true,
                commanded_true_duty: Some(40),
            },
        );

        map.stop_driving(&ChannelRef::from(&key));

        let observed = map.entry(&key);
        assert!(observed.under_diagnosis);
        assert_eq!(observed.state, FanState::Off);
        assert!(observed.commanded_true_duty.is_none());
    }

    #[test]
    fn a_takeover_ends_only_a_kick_that_is_not_answered() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        let queued = FanState::KickQueued {
            kick_id: 1,
            sustain_target: 30,
        };
        let kicking = FanState::Kicking { sustain_target: 30 };
        for (before, after) in [
            (queued, FanState::Off),
            (kicking, kicking),
            (FanState::On, FanState::On),
        ] {
            let entry = ChannelEntry {
                state: before,
                ..ChannelEntry::default_off()
            };
            map.replace((&key).into(), entry);

            map.end_queued_kick(&ChannelRef::from(&key));

            assert_eq!(map.entry(&key).state, after);
        }
    }

    #[test]
    fn stop_driving_an_unknown_channel_adds_no_entry() {
        let map = FanStateMap::new();
        map.stop_driving(&ChannelRef::from(&k("dev-a", "fan1")));
        assert!(map.is_empty());
    }

    #[test]
    fn begin_diagnosis_resets_kicking_state_to_off() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        map.replace(
            (&key).into(),
            ChannelEntry {
                state: FanState::Kicking { sustain_target: 60 },
                under_diagnosis: false,
                commanded_true_duty: None,
            },
        );
        map.begin_diagnosis(key.clone());
        let observed = map.entry(&key);
        assert_eq!(observed.state, FanState::Off);
        assert!(observed.under_diagnosis);
    }

    #[test]
    fn begin_diagnosis_resets_on_state_to_off() {
        let map = FanStateMap::new();
        let key = k("dev-a", "fan1");
        map.replace(
            (&key).into(),
            ChannelEntry {
                state: FanState::On,
                under_diagnosis: false,
                commanded_true_duty: None,
            },
        );
        map.begin_diagnosis(key.clone());
        let observed = map.entry(&key);
        assert_eq!(observed.state, FanState::Off);
        assert!(observed.under_diagnosis);
    }

    #[test]
    fn fan_state_predicates_are_consistent() {
        let off = FanState::Off;
        let kicking = FanState::Kicking { sustain_target: 20 };
        let on = FanState::On;
        assert!(off.is_off() && off.is_kicking().not() && off.is_on().not());
        assert!(kicking.is_off().not() && kicking.is_kicking() && kicking.is_on().not());
        assert!(on.is_off().not() && on.is_kicking().not() && on.is_on());
        assert_eq!(kicking.sustain_target(), Some(20));
        assert_eq!(off.sustain_target(), None);
        assert_eq!(on.sustain_target(), None);
    }
}

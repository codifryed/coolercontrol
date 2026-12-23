// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Per-channel `CancellationToken` registry. Parallel to
//! `FanStateMap::under_diagnosis`, but exposes the handle so a cancel request or
//! a wake can interrupt a sweep.

use super::ChannelKey;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Not;
use tokio_util::sync::CancellationToken;

pub struct DiagnosisRegistry {
    in_flight: RefCell<HashMap<ChannelKey, CancellationToken>>,
}

impl Default for DiagnosisRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DiagnosisRegistry {
    pub fn new() -> Self {
        Self {
            in_flight: RefCell::new(HashMap::new()),
        }
    }

    /// Replaces any existing token for the key. Callers wanting to
    /// reject duplicates should check `is_in_flight` first.
    pub fn register(&self, key: ChannelKey) -> CancellationToken {
        let token = CancellationToken::new();
        self.in_flight.borrow_mut().insert(key, token.clone());
        token
    }

    pub fn cancel(&self, key: &ChannelKey) -> bool {
        let token = self.in_flight.borrow().get(key).cloned();
        if let Some(token) = token {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// Returns how many of them were not cancelled yet.
    pub fn cancel_all(&self) -> usize {
        let in_flight = self.in_flight.borrow();
        let running = in_flight
            .values()
            .filter(|token| token.is_cancelled().not());
        running.inspect(|token| token.cancel()).count()
    }

    pub fn clear(&self, key: &ChannelKey) {
        self.in_flight.borrow_mut().remove(key);
    }

    pub fn is_in_flight(&self, key: &ChannelKey) -> bool {
        self.in_flight.borrow().contains_key(key)
    }

    /// Allocation-free for per-tick callers (alert suppression). The map holds
    /// at most a handful of concurrent sweeps, so iteration beats hashing.
    pub fn is_in_flight_parts(&self, device_uid: &str, channel_name: &str) -> bool {
        self.in_flight
            .borrow()
            .keys()
            .any(|(dev, chan)| dev == device_uid && chan == channel_name)
    }

    #[allow(dead_code)] // test-only; useful production API.
    pub fn len(&self) -> usize {
        self.in_flight.borrow().len()
    }

    #[allow(dead_code)] // test-only; useful production API.
    pub fn is_empty(&self) -> bool {
        self.in_flight.borrow().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(dev: &str, chan: &str) -> ChannelKey {
        (dev.to_string(), chan.to_string())
    }

    #[test]
    fn fresh_registry_is_empty() {
        let registry = DiagnosisRegistry::new();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
        assert!(!registry.is_in_flight(&key("dev-a", "fan1")));
    }

    #[test]
    fn register_inserts_and_marks_in_flight() {
        let registry = DiagnosisRegistry::new();
        let _token = registry.register(key("dev-a", "fan1"));
        assert!(registry.is_in_flight(&key("dev-a", "fan1")));
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn cancel_triggers_token_and_returns_true() {
        let registry = DiagnosisRegistry::new();
        let token = registry.register(key("dev-a", "fan1"));
        assert!(!token.is_cancelled());
        assert!(registry.cancel(&key("dev-a", "fan1")));
        assert!(token.is_cancelled());
    }

    #[test]
    fn cancel_unknown_returns_false() {
        let registry = DiagnosisRegistry::new();
        assert!(!registry.cancel(&key("dev-a", "fan1")));
    }

    #[test]
    fn cancel_all_counts_only_the_newly_cancelled() {
        let registry = DiagnosisRegistry::new();
        assert_eq!(registry.cancel_all(), 0);
        let tokens = ["fan1", "fan2", "fan3"].map(|fan| registry.register(key("dev-a", fan)));
        registry.cancel(&key("dev-a", "fan1"));

        assert_eq!(registry.cancel_all(), 2);

        assert!(tokens.iter().all(CancellationToken::is_cancelled));
        assert_eq!(registry.cancel_all(), 0);
    }

    #[test]
    fn clear_removes_registration() {
        let registry = DiagnosisRegistry::new();
        let _token = registry.register(key("dev-a", "fan1"));
        registry.clear(&key("dev-a", "fan1"));
        assert!(!registry.is_in_flight(&key("dev-a", "fan1")));
        assert!(registry.is_empty());
    }

    #[test]
    fn clear_idempotent_on_unknown_key() {
        let registry = DiagnosisRegistry::new();
        registry.clear(&key("dev-a", "fan1"));
        assert!(registry.is_empty());
    }

    #[test]
    fn register_replaces_existing_token() {
        let registry = DiagnosisRegistry::new();
        let first = registry.register(key("dev-a", "fan1"));
        let second = registry.register(key("dev-a", "fan1"));
        assert!(registry.cancel(&key("dev-a", "fan1")));
        assert!(second.is_cancelled());
        assert!(!first.is_cancelled());
    }

    #[test]
    fn is_in_flight_parts_matches_without_key_allocation() {
        let registry = DiagnosisRegistry::new();
        assert!(!registry.is_in_flight_parts("dev-a", "fan1"));
        let _token = registry.register(key("dev-a", "fan1"));
        assert!(registry.is_in_flight_parts("dev-a", "fan1"));
        assert!(!registry.is_in_flight_parts("dev-a", "fan2"));
        assert!(!registry.is_in_flight_parts("dev-b", "fan1"));
        registry.clear(&key("dev-a", "fan1"));
        assert!(!registry.is_in_flight_parts("dev-a", "fan1"));
    }

    #[test]
    fn multiple_channels_are_independent() {
        let registry = DiagnosisRegistry::new();
        let token_a = registry.register(key("dev-a", "fan1"));
        let token_b = registry.register(key("dev-b", "fan1"));
        registry.cancel(&key("dev-a", "fan1"));
        assert!(token_a.is_cancelled());
        assert!(!token_b.is_cancelled());
        assert_eq!(registry.len(), 2);
    }
}

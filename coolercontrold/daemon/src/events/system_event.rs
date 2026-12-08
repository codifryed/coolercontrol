// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// System state changes are rare (a user toggling a power profile), so a small buffer covers
/// any realistic burst.
const SYSTEM_EVENT_CHANNEL_CAPACITY: usize = 8;

/// What kind of system state the event describes.
///
/// This exists so external consumers can subscribe to one stream and dispatch on `kind` rather
/// than needing a new event name, and a new SSE substream, per integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SystemEventKind {
    /// The system power profile, as reported by `power-profiles-daemon` or `tuned-ppd`.
    PowerProfile,
}

/// A change in observed system state, broadcast to connected clients via SSE.
///
/// The daemon reports what changed; clients decide what to do about it. `previous` is `None` for
/// the first observation after the daemon connects to the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SystemEvent {
    pub kind: SystemEventKind,
    pub value: String,
    pub previous: Option<String>,
}

#[derive(Clone)]
pub struct SystemEventHandle {
    broadcaster: broadcast::Sender<SystemEvent>,
    cancel_token: CancellationToken,
}

impl SystemEventHandle {
    pub fn new(cancel_token: CancellationToken) -> Self {
        let (broadcaster, _) = broadcast::channel(SYSTEM_EVENT_CHANNEL_CAPACITY);
        Self {
            broadcaster,
            cancel_token,
        }
    }

    pub fn broadcast(&self, event: SystemEvent) {
        if self.broadcaster.receiver_count() > 0 {
            let _ = self.broadcaster.send(event);
        }
    }

    pub fn broadcaster(&self) -> &broadcast::Sender<SystemEvent> {
        &self.broadcaster
    }

    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel_token.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_event_kind_serializes_to_snake_case() {
        let json = serde_json::to_string(&SystemEventKind::PowerProfile).unwrap();
        assert_eq!(json, "\"power_profile\"");
    }

    #[test]
    fn system_event_kind_deserializes_from_snake_case() {
        let kind: SystemEventKind = serde_json::from_str("\"power_profile\"").unwrap();
        assert_eq!(kind, SystemEventKind::PowerProfile);
    }

    #[test]
    fn system_event_serde_roundtrip() {
        let first = SystemEvent {
            kind: SystemEventKind::PowerProfile,
            value: "balanced".to_string(),
            previous: None,
        };
        let json = serde_json::to_string(&first).unwrap();
        assert_eq!(
            serde_json::from_str::<SystemEvent>(&json).unwrap(),
            first,
            "First observation must round trip with a null previous"
        );

        let changed = SystemEvent {
            kind: SystemEventKind::PowerProfile,
            value: "performance".to_string(),
            previous: Some("balanced".to_string()),
        };
        let json = serde_json::to_string(&changed).unwrap();
        assert_eq!(serde_json::from_str::<SystemEvent>(&json).unwrap(), changed);
    }

    /// The listener publishes unconditionally, whether or not a client is attached.
    #[test]
    fn system_event_handle_broadcast_no_receivers() {
        let handle = SystemEventHandle::new(CancellationToken::new());
        handle.broadcast(SystemEvent {
            kind: SystemEventKind::PowerProfile,
            value: "power-saver".to_string(),
            previous: None,
        });
    }

    #[test]
    fn system_event_handle_broadcast_with_receiver() {
        let handle = SystemEventHandle::new(CancellationToken::new());
        let mut rx = handle.broadcaster().subscribe();
        handle.broadcast(SystemEvent {
            kind: SystemEventKind::PowerProfile,
            value: "performance".to_string(),
            previous: Some("balanced".to_string()),
        });
        let received = rx.try_recv().unwrap();
        assert_eq!(received.kind, SystemEventKind::PowerProfile);
        assert_eq!(received.value, "performance");
        assert_eq!(received.previous.as_deref(), Some("balanced"));
    }
}

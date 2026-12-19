// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::alerts::AlertLog;
use crate::api::actor::{AlertHandle, DeviceHealthHandle, ModeHandle, StatusHandle};
use crate::api::alerts::AlertsDto;
use crate::api::modes::ActiveMode;
use crate::api::status::{DeviceStatusDto, SharedStatusResponse, StatusResponse};
use crate::api::{json, AppState, CCError};
use crate::device::health::{
    DeviceHealthDto, FailsafeDelta, HealthEvent, SourceDelta, UnreachableDelta,
};
use crate::events::amd_gpu_overdrive::{AmdGpuOverdriveHandle, AmdGpuOverdriveStatus};
use crate::events::notifier::{DesktopNotification, NotificationHandle};
use crate::events::system_event::{SystemEvent, SystemEventHandle};
use crate::logger::LogBufHandle;
use aide::generate::GenContext;
use aide::openapi::{Example, MediaType, Operation, ReferenceOr, Response, SchemaObject};
use aide::operation::OperationOutput;
use aide::NoApi;
use axum::extract::{Query, State};
use axum::response::sse::{Event, KeepAlive, KeepAliveStream};
use axum::response::Sse;
use futures_util::stream::{select_all, SelectAll};
use futures_util::StreamExt;
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::ops::Not;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_stream::wrappers::errors::BroadcastStreamRecvError;
use tokio_stream::wrappers::BroadcastStream;
use zbus::export::futures_core::Stream;

const DEFAULT_KEEP_ALIVE_INTERVAL_SECONDS: u64 = 30;

/// Boxed so the selected substreams, which have unrelated concrete types, can share a `Vec`.
type EventStream = Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>>;

type SseResponse = NoApi<Sse<KeepAliveStream<SelectAll<EventStream>>>>;

/// Every event `/sse` publishes, pairing the SSE event name with its payload.
///
/// This is the single source of truth for the wire format. Substreams construct these
/// and `Event::from` is the only place an event is named, so the compiler rejects a new
/// variant until it has a name and a payload. The `OpenAPI` schema derives from the same
/// type, which is what keeps the documentation from drifting away from what is sent.
///
/// The serde representation models a frame logically as `{"event": ..., "data": ...}`.
/// The wire form is SSE framing (`event: status\ndata: {...}`), not that envelope:
/// `OpenAPI` 3.1 has no way to describe a stream of tagged frames, so the envelope is the
/// closest honest description. `sse_event_names_match_serde_tags` pins the two together.
/// Each variant has a title so client generators name its type instead of numbering it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(tag = "event", content = "data", rename_all = "kebab-case")]
pub enum SseEvent {
    /// One poll tick of every device's most recent status.
    #[schemars(title = "SseStatusEvent")]
    Status(#[schemars(with = "StatusResponse")] SharedStatusResponse),
    /// Temp sources that appeared or disappeared this tick.
    #[schemars(title = "SseMissingEvent")]
    Missing(Vec<SourceDelta>),
    /// Temp sources that went stale or recovered this tick.
    #[schemars(title = "SseStaleSourceEvent")]
    StaleSource(Vec<SourceDelta>),
    /// Channels that entered or left failsafe this tick.
    #[schemars(title = "SseFailsafeEvent")]
    Failsafe(Vec<FailsafeDelta>),
    /// Devices that stopped or resumed answering this tick.
    #[schemars(title = "SseUnreachableEvent")]
    Unreachable(Vec<UnreachableDelta>),
    /// Full device-health snapshot, sent to a consumer that lagged the transitions.
    #[schemars(title = "SseHealthEvent")]
    Health(DeviceHealthDto),
    /// One or more daemon log lines, pre-coalesced. Raw text, not JSON.
    #[schemars(title = "SseLogEvent")]
    Log(String),
    /// The mode that just became active.
    #[schemars(title = "SseModeEvent")]
    Mode(ActiveMode),
    /// An alert whose state changed.
    #[schemars(title = "SseAlertEvent")]
    Alert(AlertLog),
    /// Every alert and the alert log, sent to a consumer that lagged the alert changes.
    #[schemars(title = "SseAlertsEvent")]
    Alerts(AlertsDto),
    /// A desktop notification for the client to display.
    #[schemars(title = "SseNotificationEvent")]
    Notification(DesktopNotification),
    /// A change in observed system state, discriminated by its `kind`.
    #[schemars(title = "SseSystemEvent")]
    System(SystemEvent),
    /// The AMD GPU overdrive setup state changed.
    #[schemars(title = "SseAmdGpuOverdriveEvent")]
    AmdGpuOverdrive(AmdGpuOverdriveStatus),
}

impl From<SseEvent> for Event {
    fn from(event: SseEvent) -> Self {
        event.into_event_with(&mut Vec::new())
    }
}

impl SseEvent {
    /// A stream that keeps `buffer` across events serializes without growing it again.
    fn into_event_with(self, buffer: &mut Vec<u8>) -> Event {
        match self {
            SseEvent::Status(payload) => json_event("status", &payload, buffer),
            SseEvent::Missing(payload) => json_event("missing", &payload, buffer),
            SseEvent::StaleSource(payload) => json_event("stale-source", &payload, buffer),
            SseEvent::Failsafe(payload) => json_event("failsafe", &payload, buffer),
            SseEvent::Unreachable(payload) => json_event("unreachable", &payload, buffer),
            SseEvent::Health(payload) => json_event("health", &payload, buffer),
            // The only payload that is not JSON.
            SseEvent::Log(line) => Event::default().event("log").data(line),
            SseEvent::Mode(payload) => json_event("mode", &payload, buffer),
            SseEvent::Alert(payload) => json_event("alert", &payload, buffer),
            SseEvent::Alerts(payload) => json_event("alerts", &payload, buffer),
            SseEvent::Notification(payload) => json_event("notification", &payload, buffer),
            SseEvent::System(payload) => json_event("system", &payload, buffer),
            SseEvent::AmdGpuOverdrive(payload) => json_event("amd-gpu-overdrive", &payload, buffer),
        }
    }
}

fn json_event<T: Serialize>(name: &str, payload: &T, buffer: &mut Vec<u8>) -> Event {
    buffer.clear();
    serde_json::to_writer(&mut *buffer, payload).expect("derived DTO serialization cannot fail");
    assert!(buffer.is_empty().not(), "JSON is never empty");
    let json = std::str::from_utf8(buffer).expect("serde_json writes UTF-8");
    Event::default().event(name).data(json)
}

/// The handler returns a stream, which aide cannot describe on its own, so the `/sse` 200
/// response is built here from `SseEvent`'s schema plus literal wire samples.
pub struct SseStream;

impl OperationOutput for SseStream {
    type Inner = SseEvent;

    fn operation_response(_ctx: &mut GenContext, _operation: &mut Operation) -> Option<Response> {
        // Events are only ever sent, so they follow the serialize contract.
        let (json_schema, _) = json::serialize_subschema_for::<SseEvent>();
        Some(Response {
            description: "A stream of Server Sent Events. Each frame is `event: <name>` \
                          followed by `data: <payload>` and a blank line. Dispatch on the \
                          event name. Frames beginning with `:` are keep-alive ticks and \
                          carry no data."
                .to_string(),
            content: IndexMap::from_iter([(
                "text/event-stream".into(),
                MediaType {
                    schema: Some(SchemaObject {
                        json_schema,
                        example: None,
                        external_docs: None,
                    }),
                    examples: wire_examples(),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        })
    }
}

/// Literal frames as they arrive, since the schema above models a frame logically
/// rather than as the bytes on the wire.
fn wire_examples() -> IndexMap<String, ReferenceOr<Example>> {
    let sample = |summary: &str, frame: &str| {
        ReferenceOr::Item(Example {
            summary: Some(summary.to_string()),
            value: Some(serde_json::Value::String(frame.to_string())),
            ..Default::default()
        })
    };
    IndexMap::from_iter([
        (
            "status".to_string(),
            sample(
                "One poll tick, sent continuously",
                "event: status\ndata: {\"devices\":[{\"type\":\"Hwmon\",\"type_index\":1,\
                 \"uid\":\"8f2a...\",\
                 \"status_history\":[{\"timestamp\":\"2026-08-01T13:22:04.001Z\",\
                 \"temps\":[{\"name\":\"CPUTIN\",\"temp\":42.0}],\
                 \"channels\":[{\"name\":\"fan1\",\"rpm\":1180,\"duty\":45.0}]}]}]}\n\n",
            ),
        ),
        (
            "log".to_string(),
            sample(
                "Raw daemon log text, not JSON",
                "event: log\ndata: 2026-08-01T13:22:04.123 INFO coolercontrold Applied setting\n\n",
            ),
        ),
        (
            "mode".to_string(),
            sample(
                "A mode became active",
                "event: mode\ndata: {\"uid\":\"3c91...\",\"name\":\"Silent\",\
                 \"previous_uid\":\"7ab2...\"}\n\n",
            ),
        ),
        (
            "alert".to_string(),
            sample(
                "An alert changed state",
                "event: alert\ndata: {\"uid\":\"aa10...\",\"name\":\"CPU too hot\",\
                 \"state\":\"Active\",\"message\":\"CPUTIN at 95C\",\"silenced\":false,\
                 \"resolved\":false}\n\n",
            ),
        ),
        (
            "stale-source".to_string(),
            sample(
                "Device-health transitions arrive as a batch of deltas",
                "event: stale-source\ndata: [{\"entity_type\":\"Profile\",\
                 \"entity_uid\":\"11bd...\",\"entity_name\":\"GPU Curve\",\"present\":false}]\n\n",
            ),
        ),
        (
            "notification".to_string(),
            sample(
                "A desktop notification to display",
                "event: notification\ndata: {\"title\":\"CoolerControl\",\
                 \"body\":\"CPU too hot\",\"icon\":\"triggered\",\"audio\":true,\
                 \"urgency\":2}\n\n",
            ),
        ),
        (
            "system".to_string(),
            sample(
                "System state changed outside CoolerControl",
                "event: system\ndata: {\"kind\":\"power_profile\",\
                 \"value\":\"performance\",\"previous\":\"balanced\"}\n\n",
            ),
        ),
        (
            "amd-gpu-overdrive".to_string(),
            sample(
                "The AMD GPU overdrive setup state changed",
                "event: amd-gpu-overdrive\ndata: {\"state\":\"reboot_required\",\
                 \"tool\":\"mkinitcpio\",\"manual_command\":null,\
                 \"error\":null,\"rebuild_skipped\":false,\"action\":\"enable\",\
                 \"removable\":true}\n\n",
            ),
        ),
        (
            "keep-alive".to_string(),
            sample(
                "Sent only when the subscription has been idle; ignore it",
                ":\n\n",
            ),
        ),
    ])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Substream {
    Status,
    Health,
    Logs,
    Modes,
    Alerts,
    Notifications,
    System,
    AmdGpuOverdrive,
}

impl Substream {
    pub const ALL: [Self; 8] = [
        Self::Status,
        Self::Health,
        Self::Logs,
        Self::Modes,
        Self::Alerts,
        Self::Notifications,
        Self::System,
        Self::AmdGpuOverdrive,
    ];

    fn parse(token: &str) -> Option<Self> {
        match token {
            "status" => Some(Self::Status),
            "health" => Some(Self::Health),
            "logs" => Some(Self::Logs),
            "modes" => Some(Self::Modes),
            "alerts" => Some(Self::Alerts),
            "notifications" => Some(Self::Notifications),
            "system" => Some(Self::System),
            "amd-gpu-overdrive" => Some(Self::AmdGpuOverdrive),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SseQuery {
    /// Comma-separated substreams to subscribe to. All of them when absent.
    events: Option<String>,
}

/// Multiplexes every event kind onto one connection. Browsers cap concurrent connections
/// per origin over HTTP/1.1 (6 in Chrome, counted per profile rather than per tab), so a
/// client opening one stream per event kind starves its own ordinary requests.
pub async fn combined(
    Query(query): Query<SseQuery>,
    State(app_state): State<AppState>,
) -> Result<SseResponse, CCError> {
    let selected = parse_substreams(query.events.as_deref())?;
    Ok(sse_response(&app_state, &selected))
}

/// Rejects an unknown token rather than ignoring it, so a typo surfaces as a 400 instead of a
/// stream that never delivers.
fn parse_substreams(events: Option<&str>) -> Result<Vec<Substream>, CCError> {
    let Some(events) = events else {
        return Ok(Substream::ALL.to_vec());
    };
    if events.trim().is_empty() {
        return Err(CCError::UserError {
            msg: "The 'events' parameter must name at least one event stream".to_string(),
        });
    }
    let mut selected = Vec::with_capacity(Substream::ALL.len());
    for token in events.split(',').map(str::trim) {
        let substream = Substream::parse(token).ok_or_else(|| CCError::UserError {
            msg: format!(
                "Unknown SSE event stream: '{token}'. \
                 Valid values: status, health, logs, modes, alerts, notifications, system, \
                 amd-gpu-overdrive"
            ),
        })?;
        if selected.contains(&substream).not() {
            selected.push(substream);
        }
    }
    debug_assert!(
        selected.is_empty().not(),
        "a non-empty events= yields a stream"
    );
    Ok(selected)
}

fn sse_response(app_state: &AppState, selected: &[Substream]) -> SseResponse {
    debug_assert!(selected.is_empty().not(), "a substream must be selected");
    let mut streams: Vec<EventStream> = Vec::with_capacity(selected.len());
    for substream in selected {
        streams.push(match substream {
            Substream::Status => status_stream(&app_state.status_handle),
            Substream::Health => health_stream(&app_state.device_health_handle),
            Substream::Logs => log_stream(&app_state.log_buf_handle),
            Substream::Modes => mode_stream(&app_state.mode_handle),
            Substream::Alerts => alert_stream(&app_state.alert_handle),
            Substream::Notifications => notification_stream(&app_state.notification_handle),
            Substream::System => system_stream(&app_state.system_event_handle),
            Substream::AmdGpuOverdrive => {
                amd_gpu_overdrive_stream(&app_state.amd_gpu_overdrive_handle)
            }
        });
    }
    NoApi(Sse::new(select_all(streams)).keep_alive(
        KeepAlive::new().interval(Duration::from_secs(DEFAULT_KEEP_ALIVE_INTERVAL_SECONDS)),
    ))
}

fn log_stream(log_buf_handle: &LogBufHandle) -> EventStream {
    let stream = log_lines(log_buf_handle).map(|log| Ok(SseEvent::Log(log).into()));
    Box::pin(stream)
}

/// Bursts arrive pre-coalesced (multi-line) from the log-buffer actor. A lagged subscriber
/// skips missed lines instead of receiving empty events; recent history remains available
/// via GET /logs.
fn log_lines(log_buf_handle: &LogBufHandle) -> impl Stream<Item = String> + use<> {
    let cancel_token = log_buf_handle.cancel_token();
    BroadcastStream::new(log_buf_handle.broadcaster().subscribe())
        .take_until(async move { cancel_token.cancelled().await })
        .filter_map(|result| async { result.ok() })
}

fn status_stream(status_handle: &StatusHandle) -> EventStream {
    let cancel_token = status_handle.cancel_token();
    let stream = status_events(status_handle.broadcaster().subscribe())
        .take_until(async move { cancel_token.cancelled().await });
    Box::pin(stream)
}

/// One `status` event per broadcast tick. A lagged subscriber gets an empty tick, the visible signal
/// of a missed status delivery (the UI logs it as an error).
fn status_events(
    receiver: broadcast::Receiver<Arc<[DeviceStatusDto]>>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    // Kept across ticks: each frame is about as long as the last.
    let mut buffer = Vec::new();
    BroadcastStream::new(receiver).map(move |status| {
        let event = SseEvent::Status(SharedStatusResponse {
            devices: status.unwrap_or_else(|_| Arc::from([])),
        });
        Ok(event.into_event_with(&mut buffer))
    })
}

fn health_stream(device_health_handle: &DeviceHealthHandle) -> EventStream {
    let cancel_token = device_health_handle.cancel_token();
    let subscription = device_health_handle.broadcaster().subscribe();
    let handle = device_health_handle.clone();
    let stream = BroadcastStream::new(subscription)
        .take_until(async move { cancel_token.cancelled().await })
        .then(move |event| {
            let health_handle = handle.clone();
            async move {
                let event = match event {
                    Ok(event) => health_event_to_sse(event),
                    // This consumer missed transitions; resync it with the full
                    // current snapshot instead of leaving it permanently stale.
                    Err(BroadcastStreamRecvError::Lagged(_)) => {
                        health_snapshot_to_sse(health_handle.get_all().await)
                    }
                };
                Ok(event)
            }
        });
    Box::pin(stream)
}

fn health_event_to_sse(event: HealthEvent) -> Event {
    match event {
        HealthEvent::Missing(deltas) => SseEvent::Missing(deltas).into(),
        HealthEvent::StaleSource(deltas) => SseEvent::StaleSource(deltas).into(),
        HealthEvent::Failsafe(deltas) => SseEvent::Failsafe(deltas).into(),
        HealthEvent::Unreachable(deltas) => SseEvent::Unreachable(deltas).into(),
    }
}

fn health_snapshot_to_sse(snapshot: DeviceHealthDto) -> Event {
    SseEvent::Health(snapshot).into()
}

fn mode_stream(mode_handle: &ModeHandle) -> EventStream {
    let cancel_token = mode_handle.cancel_token();
    let stream = BroadcastStream::new(mode_handle.broadcaster().subscribe())
        .take_until(async move { cancel_token.cancelled().await })
        .map(|mode_activated| Ok(SseEvent::Mode(mode_activated.unwrap_or_default()).into()));
    Box::pin(stream)
}

fn alert_stream(alert_handle: &AlertHandle) -> EventStream {
    let cancel_token = alert_handle.cancel_token();
    let handle = alert_handle.clone();
    let stream = BroadcastStream::new(alert_handle.broadcaster().subscribe())
        .take_until(async move { cancel_token.cancelled().await })
        .filter_map(move |alert_log| {
            let alert_log = alert_log.map_err(|BroadcastStreamRecvError::Lagged(_)| handle.clone());
            async move {
                let event = match alert_log {
                    Ok(log) => SseEvent::Alert(log),
                    // No later event repeats the dropped changes, so resync this consumer
                    // with every alert. The read fails only when the daemon is stopping.
                    Err(alert_handle) => {
                        SseEvent::Alerts(AlertsDto::from(alert_handle.get_all().await.ok()?))
                    }
                };
                Some(Ok(event.into()))
            }
        });
    Box::pin(stream)
}

fn notification_stream(notification_handle: &NotificationHandle) -> EventStream {
    let cancel_token = notification_handle.cancel_token();
    let stream = BroadcastStream::new(notification_handle.broadcaster().subscribe())
        .take_until(async move { cancel_token.cancelled().await })
        .filter_map(|result| async { result.ok() })
        .map(|notification| Ok(SseEvent::Notification(notification).into()));
    Box::pin(stream)
}

fn amd_gpu_overdrive_stream(handle: &AmdGpuOverdriveHandle) -> EventStream {
    let cancel_token = handle.cancel_token();
    let stream = BroadcastStream::new(handle.broadcaster().subscribe())
        .take_until(async move { cancel_token.cancelled().await })
        .filter_map(|result| async { result.ok() })
        .map(|status| Ok(SseEvent::AmdGpuOverdrive(status).into()));
    Box::pin(stream)
}

fn system_stream(system_event_handle: &SystemEventHandle) -> EventStream {
    let cancel_token = system_event_handle.cancel_token();
    let stream = BroadcastStream::new(system_event_handle.broadcaster().subscribe())
        .take_until(async move { cancel_token.cancelled().await })
        .filter_map(|result| async { result.ok() })
        .map(|event| Ok(SseEvent::System(event).into()));
    Box::pin(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::AlertController;
    use crate::api::actor::ALERT_BROADCAST_CAPACITY;
    use crate::events::amd_gpu_overdrive::OverdriveState;
    use crate::events::notifier::NotificationIcon;
    use crate::events::system_event::SystemEventKind;

    use futures_util::FutureExt;
    use std::collections::HashMap;
    use std::rc::Rc;
    use tokio_util::sync::CancellationToken;

    /// The match is exhaustive on purpose: a new `SseEvent` variant fails to compile here
    /// until it is added, which keeps the checks below total.
    fn sample_of_every_variant() -> Vec<SseEvent> {
        let all = vec![
            SseEvent::Status(SharedStatusResponse {
                devices: Arc::from([]),
            }),
            SseEvent::Missing(Vec::new()),
            SseEvent::StaleSource(Vec::new()),
            SseEvent::Failsafe(Vec::new()),
            SseEvent::Unreachable(Vec::new()),
            SseEvent::Health(DeviceHealthDto {
                failsafe: Vec::new(),
                unreachable: Vec::new(),
                missing: Vec::new(),
                stale_source: Vec::new(),
                firmware_overrides: Vec::new(),
                channel_capabilities: Vec::new(),
                system_findings: Vec::new(),
            }),
            SseEvent::Log("a log line\n".to_string()),
            SseEvent::Mode(ActiveMode::default()),
            SseEvent::Alert(AlertLog::default()),
            SseEvent::Alerts(AlertsDto::from((Vec::new(), Vec::new()))),
            SseEvent::Notification(DesktopNotification {
                title: "t".to_string(),
                body: "b".to_string(),
                icon: NotificationIcon::Info,
                audio: false,
                urgency: 1,
            }),
            SseEvent::System(SystemEvent {
                kind: SystemEventKind::PowerProfile,
                value: "balanced".to_string(),
                previous: None,
            }),
            SseEvent::AmdGpuOverdrive(AmdGpuOverdriveStatus {
                state: OverdriveState::Applying,
                tool: None,
                manual_command: None,
                error: None,
                rebuild_skipped: false,
                action: None,
                removable: false,
            }),
        ];
        for event in &all {
            match event {
                SseEvent::Status(_)
                | SseEvent::Missing(_)
                | SseEvent::StaleSource(_)
                | SseEvent::Failsafe(_)
                | SseEvent::Unreachable(_)
                | SseEvent::Health(_)
                | SseEvent::Log(_)
                | SseEvent::Mode(_)
                | SseEvent::Alert(_)
                | SseEvent::Alerts(_)
                | SseEvent::Notification(_)
                | SseEvent::System(_)
                | SseEvent::AmdGpuOverdrive(_) => {}
            }
        }
        all
    }

    fn wire_event_name(event: SseEvent) -> String {
        let frame = format!("{:?}", Event::from(event));
        let start = frame.find("event:").expect("every frame names its event") + "event:".len();
        let rest = &frame[start..];
        let end = rest
            .find("\\n")
            .expect("the event field is newline terminated");
        rest[..end].trim().to_string()
    }

    // The names come from two places (the `into_event_with` match and serde's rename_all); a
    // rename in only one would silently publish an event no client is listening for.
    #[test]
    fn sse_event_names_match_serde_tags() {
        for event in sample_of_every_variant() {
            let tag = serde_json::to_value(&event).expect("the DTO serializes")["event"]
                .as_str()
                .expect("the tag is a string")
                .to_string();
            let wire = wire_event_name(event);
            assert_eq!(wire, tag, "wire event name and serde tag diverged");
        }
    }

    // Both clients match on these literals (`DeviceStore.ts` dispatch and the Qt `SseParser`
    // handler), so a rename is a breaking change that must be a deliberate edit here.
    #[test]
    fn sse_event_names_are_stable() {
        let names: Vec<String> = sample_of_every_variant()
            .into_iter()
            .map(wire_event_name)
            .collect();
        assert_eq!(
            names,
            vec![
                "status",
                "missing",
                "stale-source",
                "failsafe",
                "unreachable",
                "health",
                "log",
                "mode",
                "alert",
                "alerts",
                "notification",
                "system",
                "amd-gpu-overdrive",
            ]
        );
    }

    // Wrapping the log line in quotes would break both clients' log handling.
    #[test]
    fn log_event_carries_raw_text() {
        let frame = format!("{:?}", Event::from(SseEvent::Log("plain text".to_string())));
        assert!(frame.contains("plain text"), "{frame}");
        assert!(
            frame.contains("\\\"plain text\\\"").not(),
            "the log line must not be JSON encoded: {frame}"
        );
    }

    #[test]
    fn absent_events_selects_every_substream() {
        let selected = parse_substreams(None).expect("absent is valid");
        assert_eq!(selected, Substream::ALL.to_vec());
    }

    #[test]
    fn each_token_selects_only_its_substream() {
        let cases = [
            ("status", Substream::Status),
            ("health", Substream::Health),
            ("logs", Substream::Logs),
            ("modes", Substream::Modes),
            ("alerts", Substream::Alerts),
            ("notifications", Substream::Notifications),
            ("system", Substream::System),
            ("amd-gpu-overdrive", Substream::AmdGpuOverdrive),
        ];
        assert_eq!(
            cases.len(),
            Substream::ALL.len(),
            "every substream needs a token case here"
        );
        for (token, expected) in cases {
            let selected = parse_substreams(Some(token)).expect("token is valid");
            assert_eq!(selected, vec![expected], "token '{token}' mis-mapped");
        }
    }

    #[test]
    fn multiple_tokens_parse_in_order_without_duplicates() {
        let selected = parse_substreams(Some("status, health ,status")).expect("valid");
        assert_eq!(selected, vec![Substream::Status, Substream::Health]);
    }

    #[test]
    fn unknown_token_is_rejected_and_named() {
        let err = parse_substreams(Some("status,bogus")).expect_err("bogus is invalid");
        let CCError::UserError { msg } = err else {
            panic!("an unknown token must be a UserError, which maps to 400");
        };
        assert!(
            msg.contains("bogus"),
            "the message must name the token: {msg}"
        );
    }

    #[test]
    fn empty_events_is_rejected() {
        for empty in ["", "  "] {
            let err = parse_substreams(Some(empty)).expect_err("empty is invalid");
            assert!(matches!(err, CCError::UserError { .. }));
        }
    }

    // Only the two substreams that can be built without a full AppState are merged.
    #[test]
    fn merged_substreams_deliver_both_event_kinds() {
        crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            let log_handle = LogBufHandle::new(cancel_token.clone());
            let notification_handle = NotificationHandle::new(cancel_token);
            let mut merged = std::pin::pin!(select_all(vec![
                log_stream(&log_handle),
                notification_stream(&notification_handle),
            ]));
            log_handle
                .broadcaster()
                .send("a log line\n".to_string())
                .expect("subscriber exists");
            notification_handle
                .broadcaster()
                .send(DesktopNotification {
                    title: "t".to_string(),
                    body: "b".to_string(),
                    icon: NotificationIcon::Info,
                    audio: false,
                    urgency: 1,
                })
                .expect("subscriber exists");
            let mut seen = Vec::with_capacity(2);
            for _ in 0..2 {
                let event = merged.next().await.expect("an event is pending");
                let event = event.expect("the substreams are Infallible");
                // Event has no accessors, so read the wire form it will serialize to.
                seen.push(format!("{event:?}"));
            }
            let wire = seen.join("");
            assert!(
                wire.contains("log"),
                "the log substream must deliver: {wire}"
            );
            assert!(
                wire.contains("notification"),
                "the notification substream must deliver: {wire}"
            );
        });
    }

    // Sends far past the channel capacity, so the subscriber lags.
    #[test]
    fn lagged_subscriber_skips_missed_lines() {
        crate::rt::test_runtime(async {
            let handle = LogBufHandle::new(CancellationToken::new());
            let mut lines = std::pin::pin!(log_lines(&handle));
            let sent_count = 40;
            for i in 0..sent_count {
                handle
                    .broadcaster()
                    .send(format!("line {i}\n"))
                    .expect("subscriber exists");
            }
            let last_line = format!("line {}\n", sent_count - 1);
            let mut received = Vec::new();
            for _ in 0..sent_count {
                let Some(line) = lines.next().await else {
                    break;
                };
                let is_last = line == last_line;
                received.push(line);
                if is_last {
                    break;
                }
            }
            assert!(received.len() < sent_count, "lag must have skipped lines");
            assert!(received.iter().all(|line| line.starts_with("line ")));
            assert_eq!(received.last(), Some(&last_line));
        });
    }

    fn status_tick(device_count: usize) -> Arc<[DeviceStatusDto]> {
        let status = crate::device::Status {
            temps: vec![crate::device::TempStatus {
                name: "temp1".to_string(),
                temp: 40.0,
            }],
            ..Default::default()
        };
        (0..device_count)
            .map(|index| DeviceStatusDto {
                d_type: crate::device::DeviceType::Hwmon,
                type_index: u8::try_from(index + 1).expect("test device counts fit a u8"),
                uid: format!("device-{index}"),
                status_history: crate::device::StatusSnapshot::from_statuses(std::slice::from_ref(
                    &status,
                )),
            })
            .collect()
    }

    fn wire(events: Vec<Event>) -> String {
        let stream = futures_util::stream::iter(events.into_iter().map(Ok::<_, Infallible>));
        crate::rt::test_runtime(async {
            let body = axum::response::IntoResponse::into_response(Sse::new(stream)).into_body();
            let bytes = axum::body::to_bytes(body, usize::MAX)
                .await
                .expect("a finite body");
            String::from_utf8(bytes.to_vec()).expect("SSE frames are UTF-8")
        })
    }

    #[test]
    fn status_events_frame_each_tick_as_event_from_does() {
        // Reusing the serialization buffer must change no byte on the wire, from one tick to
        // the next, nor for a lagged subscriber.
        let (sender, receiver) = broadcast::channel(2);
        let mut events = std::pin::pin!(status_events(receiver));
        let (large, small) = (status_tick(3), status_tick(1));
        let mut received = Vec::new();
        for tick in [&large, &small] {
            sender.send(Arc::clone(tick)).expect("a subscriber exists");
            received.push(
                events
                    .next()
                    .now_or_never()
                    .flatten()
                    .expect("a tick")
                    .unwrap(),
            );
        }
        for _ in 0..3 {
            sender
                .send(Arc::clone(&small))
                .expect("a subscriber exists");
        }
        received.push(
            events
                .next()
                .now_or_never()
                .flatten()
                .expect("a lag")
                .unwrap(),
        );

        let expected = [large, small, Arc::from([])]
            .map(|devices| Event::from(SseEvent::Status(SharedStatusResponse { devices })));
        assert_eq!(wire(received), wire(expected.into()));
        assert!(wire(Vec::new()).is_empty());
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_status_event_allocates_the_same_for_any_device_count() {
        // A status event costs a few allocations for the frame, none per device. The first
        // tick warms the buffer.
        let allocations_for = |device_count| {
            let (sender, receiver) = broadcast::channel(2);
            let mut events = std::pin::pin!(status_events(receiver));
            let devices = status_tick(device_count);
            sender
                .send(Arc::clone(&devices))
                .expect("a subscriber exists");
            assert!(events.next().now_or_never().flatten().is_some());
            sender.send(devices).expect("a subscriber exists");
            let (event, allocations) =
                crate::alloc_count::count_allocations(|| events.next().now_or_never().flatten());
            assert!(event.is_some());
            allocations
        };

        let one_device = allocations_for(1);
        let twenty_devices = allocations_for(20);

        assert_eq!(one_device, twenty_devices);
        // All of them are axum growing the frame's own buffer, which it cannot be given.
        assert!(twenty_devices <= 5, "{twenty_devices} allocations");
    }

    fn alert_states(controller: &AlertController) -> HashMap<String, String> {
        controller
            .get_all()
            .0
            .into_iter()
            .map(|alert| {
                let state = serde_json::to_value(alert.state).expect("a state serializes");
                (alert.uid, state.as_str().expect("a string").to_string())
            })
            .collect()
    }

    fn frame_field<'a>(frame: &'a str, field: &str) -> &'a str {
        frame
            .lines()
            .find_map(|line| line.strip_prefix(field)?.strip_prefix(": "))
            .unwrap_or_else(|| panic!("a frame names its {field}: {frame}"))
    }

    /// Applies alert frames as a client does, from the states it loaded before them.
    fn client_alert_states(
        mut states: HashMap<String, String>,
        wire: &str,
    ) -> HashMap<String, String> {
        let text = |value: &serde_json::Value| value.as_str().expect("a string").to_string();
        for frame in wire.split("\n\n").filter(|frame| frame.is_empty().not()) {
            let data: serde_json::Value =
                serde_json::from_str(frame_field(frame, "data")).expect("alert data is JSON");
            match frame_field(frame, "event") {
                "alert" => {
                    states.insert(text(&data["uid"]), text(&data["state"]));
                }
                "alerts" => {
                    for alert in data["alerts"].as_array().expect("a snapshot lists alerts") {
                        states.insert(text(&alert["uid"]), text(&alert["state"]));
                    }
                }
                other => panic!("not an alert event: {other}"),
            }
        }
        states
    }

    struct AlertTick {
        event_names: Vec<String>,
        client: HashMap<String, String>,
        daemon: HashMap<String, String>,
    }

    /// What a subscriber received and knows of each alert after one tick, and the daemon's truth.
    fn client_view_after_one_tick(alert_count: usize) -> AlertTick {
        let controller = Rc::new(AlertController::for_test_resolving(alert_count));
        let before = alert_states(&controller);
        let events = crate::rt::test_runtime(async {
            let cancel_token = CancellationToken::new();
            let mut events = Vec::new();
            moro_local::async_scope!(|scope| -> anyhow::Result<()> {
                let handle = AlertHandle::new(Rc::clone(&controller), cancel_token.clone(), scope);
                let mut stream = alert_stream(&handle);
                controller.process_alerts();
                // A resync is a round trip to the alert actor, which runs only while this yields.
                for _ in 0..10 {
                    while let Some(Some(event)) = stream.next().now_or_never() {
                        events.push(event.expect("the substream is Infallible"));
                    }
                    tokio::task::yield_now().await;
                }
                cancel_token.cancel();
                Ok(())
            })
            .await
            .expect("the scope ends cleanly");
            events
        });
        let wire = wire(events);
        AlertTick {
            event_names: wire
                .split("\n\n")
                .filter(|frame| frame.is_empty().not())
                .map(|frame| frame_field(frame, "event").to_string())
                .collect(),
            client: client_alert_states(before, &wire),
            daemon: alert_states(&controller),
        }
    }

    // Three alerts recovered in one failsafe tick, and a connected client kept one Active.
    #[test]
    fn a_subscriber_sees_every_alert_resolved_in_one_tick() {
        let tick = client_view_after_one_tick(3);
        assert_eq!(tick.daemon.len(), 3);
        assert!(
            tick.daemon.values().all(|state| state == "Inactive"),
            "{:?}",
            tick.daemon
        );
        assert_eq!(tick.client, tick.daemon);
    }

    #[test]
    fn a_tick_that_fills_the_alert_broadcast_needs_no_resync() {
        let tick = client_view_after_one_tick(ALERT_BROADCAST_CAPACITY);
        assert_eq!(tick.event_names, vec!["alert"; ALERT_BROADCAST_CAPACITY]);
        assert_eq!(tick.client, tick.daemon);
    }

    #[test]
    fn a_subscriber_that_lags_the_alert_broadcast_is_resynced() {
        let tick = client_view_after_one_tick(ALERT_BROADCAST_CAPACITY + 1);
        assert_eq!(tick.event_names.first().map(String::as_str), Some("alerts"));
        assert_eq!(tick.daemon.len(), ALERT_BROADCAST_CAPACITY + 1);
        assert_eq!(tick.client, tick.daemon);
    }

    #[test]
    fn every_sse_event_variant_has_a_unique_title() {
        let spec = serde_json::to_value(crate::api::openapi_spec()).expect("the spec serializes");
        let branches = spec["components"]["schemas"]["SseEvent"]["oneOf"]
            .as_array()
            .expect("SseEvent is a oneOf")
            .clone();
        assert_eq!(branches.len(), sample_of_every_variant().len());
        let mut titles = std::collections::HashSet::new();
        for branch in &branches {
            let title = branch["title"].as_str().expect("every branch has a title");
            assert!(title.starts_with("Sse"), "{title}");
            assert!(title.ends_with("Event"), "{title}");
            assert!(titles.insert(title.to_string()), "duplicate title {title}");
        }
    }
}

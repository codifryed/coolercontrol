// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Requests to the daemon.

use crate::connection::Connection;
use crate::sse::EventReader;
use crate::tls::{DaemonTlsConnector, UntrustedCertificate};
use crate::ui_settings::UiSettings;
use chrono::{DateTime, FixedOffset, Utc};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::Deserialize;
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, BufReader};
use std::time::Duration;
use ureq::http::{Response, StatusCode};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::{Connector, TcpConnector};
use ureq::{Agent, Body};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// The daemon sends a keep-alive every 30 s, so two missed ones mean the connection is dead. A
/// machine that slept through the daemon's goodbye would wait forever otherwise.
const EVENT_IDLE_TIMEOUT: Duration = Duration::from_secs(75);
/// An hour of history for many devices is tens of megabytes of JSON.
const BODY_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// No access token, or one the daemon does not accept.
    Unauthorized,
    UntrustedCertificate,
    /// The daemon answered, but turned the request down.
    Refused(u16),
    Unreachable(String),
    InvalidBody(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unauthorized => f.write_str("the daemon did not accept the access token"),
            Self::UntrustedCertificate => UntrustedCertificate.fmt(f),
            Self::Refused(status) => write!(f, "the daemon answered with status {status}"),
            Self::Unreachable(reason) => write!(f, "could not reach the daemon: {reason}"),
            Self::InvalidBody(reason) => write!(f, "unexpected answer from the daemon: {reason}"),
        }
    }
}

impl std::error::Error for ApiError {}

impl From<ureq::Error> for ApiError {
    fn from(err: ureq::Error) -> Self {
        match err {
            ureq::Error::Other(cause) if cause.is::<UntrustedCertificate>() => {
                Self::UntrustedCertificate
            }
            err => Self::Unreachable(err.to_string()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Health {
    pub details: HealthDetails,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct HealthDetails {
    pub version: String,
    pub errors: usize,
    pub warnings: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Mode {
    pub uid: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Alert {
    pub state: AlertState,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub silenced_until: Option<DateTime<FixedOffset>>,
}

fn enabled() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum AlertState {
    Active,
    Error,
    #[serde(other)]
    Inactive,
}

impl Alert {
    /// The web UI's rule for its alert badge (`alertNeedsAttention` in `SettingsStore.ts`).
    pub fn needs_attention(&self, now: DateTime<Utc>) -> bool {
        self.enabled
            && self.state != AlertState::Inactive
            && self.silenced_until.is_none_or(|until| until <= now)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DeviceStatus {
    pub uid: String,
    /// Oldest first.
    pub status_history: Vec<Status>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub timestamp: DateTime<FixedOffset>,
    #[serde(default)]
    pub temps: Vec<TempStatus>,
    #[serde(default)]
    pub channels: Vec<ChannelStatus>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct TempStatus {
    pub name: String,
    pub temp: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ChannelStatus {
    pub name: String,
    pub rpm: Option<u32>,
    pub duty: Option<f64>,
    pub freq: Option<u32>,
    pub watts: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Device {
    pub uid: String,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub type_index: u32,
    pub info: Option<DeviceInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct DeviceInfo {
    pub model: Option<String>,
    pub channels: BTreeMap<String, ChannelInfo>,
    pub temps: BTreeMap<String, TempInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ChannelInfo {
    pub label: Option<String>,
    pub speed_options: Option<IgnoredAny>,
    pub lighting_modes: Vec<IgnoredAny>,
    pub lcd_modes: Vec<IgnoredAny>,
    pub lcd_info: Option<IgnoredAny>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct TempInfo {
    pub label: String,
}

/// The names the user gave. Devices and channels without one are absent.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct NameOverrides {
    pub devices: BTreeMap<String, DeviceNameOverrides>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct DeviceNameOverrides {
    pub name: Option<String>,
    pub channels: BTreeMap<String, ChannelNameOverrides>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct ChannelNameOverrides {
    /// The label the hardware reports.
    pub channel_label: Option<String>,
    pub label: Option<String>,
}

/// What the daemon has seen of one device since it started.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct DeviceStats {
    pub uid: String,
    pub temps: BTreeMap<String, Stats>,
    pub channels: BTreeMap<String, ChannelStats>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "UPPERCASE", default)]
pub struct ChannelStats {
    pub duty: Stats,
    pub rpm: Stats,
    pub freq: Stats,
    pub watts: Stats,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Stats {
    pub min: f64,
    pub max: f64,
    pub avg: f64,
    pub count: u64,
}

#[derive(Deserialize)]
struct PollRate {
    poll_rate: f64,
}

#[derive(Deserialize)]
struct AllStats {
    devices: Vec<DeviceStats>,
}

#[derive(Deserialize)]
struct Modes {
    modes: Vec<Mode>,
}

#[derive(Deserialize)]
struct ActiveModes {
    current_mode_uid: Option<String>,
}

#[derive(Deserialize)]
struct Alerts {
    alerts: Vec<Alert>,
}

#[derive(Deserialize)]
struct Statuses {
    devices: Vec<DeviceStatus>,
}

#[derive(Deserialize)]
struct Devices {
    devices: Vec<Device>,
}

/// A clone shares the connections, so ending the event stream of one ends it for all.
#[derive(Debug, Clone)]
pub struct DaemonClient {
    agent: Agent,
    base_url: String,
    token: Option<String>,
}

impl DaemonClient {
    pub fn new(connection: &Connection, tls_pin: Option<String>, token: Option<String>) -> Self {
        let config = Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            // An environment proxy is meant for the internet, not for this machine's network.
            .proxy(None)
            .user_agent(concat!("coolercontrol-desktop/", env!("CARGO_PKG_VERSION")))
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build();
        let connector = TcpConnector::default().chain(DaemonTlsConnector::new(connection, tls_pin));
        Self {
            agent: Agent::with_parts(config, connector, DefaultResolver::default()),
            base_url: connection.base_url(),
            token,
        }
    }

    pub fn health(&self) -> Result<Health, ApiError> {
        self.get("/health")
    }

    pub fn modes(&self) -> Result<Vec<Mode>, ApiError> {
        self.get("/modes").map(|answer: Modes| answer.modes)
    }

    pub fn active_mode(&self) -> Result<Option<String>, ApiError> {
        self.get("/modes-active")
            .map(|answer: ActiveModes| answer.current_mode_uid)
    }

    pub fn activate_mode(&self, uid: &str) -> Result<(), ApiError> {
        self.post(&format!("/modes-active/{uid}")).map(drop)
    }

    pub fn alerts(&self) -> Result<Vec<Alert>, ApiError> {
        self.get("/alerts").map(|answer: Alerts| answer.alerts)
    }

    /// The latest reading of every device.
    pub fn latest_status(&self) -> Result<Vec<DeviceStatus>, ApiError> {
        self.get("/status").map(|answer: Statuses| answer.devices)
    }

    pub fn status_since(
        &self,
        since: DateTime<FixedOffset>,
    ) -> Result<Vec<DeviceStatus>, ApiError> {
        let request = self.agent.post(format!("{}/status", self.base_url));
        let body = json!({ "since": since.to_rfc3339() }).to_string();
        let response = self
            .authorized(request)
            .content_type("application/json")
            .send(body)?;
        parsed(response).map(|answer: Statuses| answer.devices)
    }

    pub fn devices(&self) -> Result<Vec<Device>, ApiError> {
        self.get("/devices").map(|answer: Devices| answer.devices)
    }

    pub fn name_overrides(&self) -> Result<NameOverrides, ApiError> {
        self.get("/settings/overrides")
    }

    pub fn ui_settings(&self) -> Result<UiSettings, ApiError> {
        let request = self.agent.get(format!("{}/settings/ui", self.base_url));
        let body = body(self.authorized(request).call()?)?;
        // What the daemon answers until the web UI has saved any.
        if body.is_empty() {
            return Ok(UiSettings::default());
        }
        from_json(&body)
    }

    /// Seconds between two readings.
    pub fn poll_rate(&self) -> Result<f64, ApiError> {
        self.get("/settings")
            .map(|answer: PollRate| answer.poll_rate)
    }

    pub fn stats(&self) -> Result<Vec<DeviceStats>, ApiError> {
        self.get("/stats").map(|answer: AllStats| answer.devices)
    }

    /// Blocks its caller between events. `disconnect` ends it.
    pub fn events(&self, kinds: &str) -> Result<EventReader<impl BufRead + use<>>, ApiError> {
        let request = self
            .agent
            .get(format!("{}/sse?events={kinds}", self.base_url))
            .config()
            .timeout_global(None)
            .timeout_connect(Some(REQUEST_TIMEOUT))
            .timeout_recv_response(Some(REQUEST_TIMEOUT))
            .timeout_per_read(Some(EVENT_IDLE_TIMEOUT))
            .build();
        let response = checked(self.authorized(request).call()?)?;
        Ok(EventReader::new(BufReader::new(
            response.into_body().into_reader(),
        )))
    }

    /// Ends every request in progress, on all clones.
    pub fn disconnect(self) {
        self.agent.shutdown();
    }

    fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ApiError> {
        let request = self.agent.get(format!("{}{path}", self.base_url));
        parsed(self.authorized(request).call()?)
    }

    fn post(&self, path: &str) -> Result<Response<Body>, ApiError> {
        let request = self.agent.post(format!("{}{path}", self.base_url));
        checked(self.authorized(request).send_empty()?)
    }

    fn authorized<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        match &self.token {
            Some(token) => request.header("Authorization", format!("Bearer {token}")),
            None => request,
        }
    }
}

fn parsed<T: DeserializeOwned>(response: Response<Body>) -> Result<T, ApiError> {
    from_json(&body(response)?)
}

fn body(response: Response<Body>) -> Result<Vec<u8>, ApiError> {
    Ok(checked(response)?
        .body_mut()
        .with_config()
        .limit(BODY_LIMIT)
        .read_to_vec()?)
}

fn from_json<T: DeserializeOwned>(body: &[u8]) -> Result<T, ApiError> {
    serde_json::from_slice(body).map_err(|err| ApiError::InvalidBody(err.to_string()))
}

fn checked(response: Response<Body>) -> Result<Response<Body>, ApiError> {
    match response.status() {
        StatusCode::UNAUTHORIZED => Err(ApiError::Unauthorized),
        status if status.is_success() => Ok(response),
        status => Err(ApiError::Refused(status.as_u16())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn alert(json: &str) -> Alert {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn only_loud_enabled_alerts_need_attention() {
        let now = Utc::now();
        let later = (now + TimeDelta::minutes(5)).to_rfc3339();
        let earlier = (now - TimeDelta::minutes(5)).to_rfc3339();
        for (json, expected) in [
            (r#"{"state":"Active"}"#.to_owned(), true),
            (r#"{"state":"Error","enabled":true}"#.to_owned(), true),
            (r#"{"state":"Inactive"}"#.to_owned(), false),
            (r#"{"state":"SomethingNew"}"#.to_owned(), false),
            (r#"{"state":"Active","enabled":false}"#.to_owned(), false),
            (
                format!(r#"{{"state":"Active","silenced_until":"{later}"}}"#),
                false,
            ),
            (
                format!(r#"{{"state":"Active","silenced_until":"{earlier}"}}"#),
                true,
            ),
        ] {
            assert_eq!(alert(&json).needs_attention(now), expected, "{json}");
        }
    }
}

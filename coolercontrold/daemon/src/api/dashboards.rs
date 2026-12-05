// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Saving one Dashboard for a client that holds an access token.
//!
//! Dashboards live in the UI settings document, which belongs to the UI and which a token
//! cannot write: one careless write would wipe every other UI setting. This endpoint changes
//! the one Dashboard it is given and leaves the rest of the document as it found it.

use std::ops::Not;

use anyhow::{anyhow, Context, Result};
use axum::extract::State;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::api::Json;
use crate::api::{handle_error, validate_name_string, AppState, CCError};
use crate::device::{ChannelName, DeviceUID, UID};

/// Field names of the UI settings document, as the UI writes them.
pub const KEY_DASHBOARDS: &str = "dashboards";
const KEY_HOME_DASHBOARD: &str = "homeDashboard";
const KEY_UID: &str = "uid";
const KEY_NAME: &str = "name";
const KEY_DATA_TYPES: &str = "dataTypes";
const KEY_CHANNELS: &str = "deviceChannelNames";

const CHANNELS_MAX: usize = 256;
/// In characters, as `maxLength` counts. A device uid is a sha256 in hex, 64 characters: twice
/// that leaves room to grow.
const DEVICE_UID_LEN_MAX: usize = 128;
/// In characters. Kernel channel names are a few characters and a custom sensor id is at most 50.
/// Plugins name their own channels, so the room is generous.
const CHANNEL_NAME_LEN_MAX: usize = 256;
/// One of each `DashboardDataType`.
const DATA_TYPES_MAX: usize = 6;
/// Far more than a person keeps. Stops a looping client from growing the document forever.
const DASHBOARDS_MAX: usize = 100;

/// The kinds of reading a Dashboard draws. Serialized as the UI names them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum DashboardDataType {
    Temp,
    Duty,
    Load,
    RPM,
    Freq,
    Watts,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DashboardChannelDto {
    #[schemars(length(min = 1, max = DEVICE_UID_LEN_MAX))]
    pub device_uid: DeviceUID,
    /// The internal name of a temp or a channel. NOT the label.
    #[schemars(length(min = 1, max = CHANNEL_NAME_LEN_MAX))]
    pub channel_name: ChannelName,
}

/// Body for `POST /dashboards`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DashboardSaveRequest {
    /// A Dashboard with this name is replaced, and keeps its uid.
    #[schemars(
        length(min = 1, max = crate::api::MAX_NAME_CHARS),
        pattern(crate::api::NAME_PATTERN)
    )]
    pub name: String,
    /// The temps and channels to show.
    #[schemars(length(min = 1, max = CHANNELS_MAX))]
    pub channels: Vec<DashboardChannelDto>,
    /// The kinds of reading to draw. Empty draws every kind.
    #[serde(default)]
    #[schemars(length(max = DATA_TYPES_MAX))]
    pub data_types: Vec<DashboardDataType>,
    /// Make this the Dashboard shown on the Home page.
    #[serde(default)]
    pub home: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DashboardSaveResponse {
    pub uid: UID,
}

pub async fn save(
    State(AppState { setting_handle, .. }): State<AppState>,
    Json(request): Json<DashboardSaveRequest>,
) -> Result<Json<DashboardSaveResponse>, CCError> {
    validate(&request)?;
    let uid = setting_handle
        .save_dashboard(request)
        .await
        .map_err(handle_error)?;
    Ok(Json(DashboardSaveResponse { uid }))
}

fn validate(request: &DashboardSaveRequest) -> Result<(), CCError> {
    validate_name_string(&request.name)?;
    if request.channels.is_empty() || request.channels.len() > CHANNELS_MAX {
        return Err(CCError::UserError {
            msg: format!("channels must hold 1 to {CHANNELS_MAX} entries"),
        });
    }
    let has_blank = request
        .channels
        .iter()
        .any(|channel| channel.device_uid.is_empty() || channel.channel_name.is_empty());
    if has_blank {
        return Err(CCError::UserError {
            msg: "device_uid and channel_name cannot be empty".to_string(),
        });
    }
    // The document is read whole on every save, so nothing in it may grow without bound.
    let has_long_uid = request
        .channels
        .iter()
        .any(|channel| channel.device_uid.chars().count() > DEVICE_UID_LEN_MAX);
    if has_long_uid {
        return Err(CCError::UserError {
            msg: format!("device_uid cannot be longer than {DEVICE_UID_LEN_MAX} characters"),
        });
    }
    let has_long_name = request
        .channels
        .iter()
        .any(|channel| channel.channel_name.chars().count() > CHANNEL_NAME_LEN_MAX);
    if has_long_name {
        return Err(CCError::UserError {
            msg: format!("channel_name cannot be longer than {CHANNEL_NAME_LEN_MAX} characters"),
        });
    }
    if request.data_types.len() > DATA_TYPES_MAX {
        return Err(CCError::UserError {
            msg: format!("data_types cannot hold more than {DATA_TYPES_MAX} entries"),
        });
    }
    Ok(())
}

/// Returns the UI settings document with the Dashboard saved into it, and the Dashboard's uid.
///
/// An empty `document` is a daemon whose UI has never saved: the result then holds the
/// Dashboard alone. The UI fills every other setting with its default, but not the list of
/// Dashboards: a list that is not empty replaces the UI's built-in one, so the saved Dashboard
/// is then the only one.
pub fn save_into(document: &str, request: &DashboardSaveRequest) -> Result<(String, UID)> {
    let mut root: Map<String, Value> = if document.trim().is_empty() {
        Map::new()
    } else {
        serde_json::from_str(document).context("UI settings are not a JSON object")?
    };
    let dashboards = root
        .entry(KEY_DASHBOARDS)
        .or_insert_with(|| Value::Array(Vec::new()))
        .as_array_mut()
        .ok_or_else(|| anyhow!("UI settings hold no list of dashboards"))?;
    let same_name = dashboards
        .iter_mut()
        .find(|dashboard| dashboard.get(KEY_NAME).and_then(Value::as_str) == Some(&request.name));
    let channels: Vec<Value> = request
        .channels
        .iter()
        .map(
            |channel| json!({"deviceUID": channel.device_uid, "channelName": channel.channel_name}),
        )
        .collect();
    let uid = if let Some(Value::Object(existing)) = same_name {
        // Only what the request names changes: the user's chart options on it stay.
        existing.insert(KEY_DATA_TYPES.to_string(), json!(request.data_types));
        existing.insert(KEY_CHANNELS.to_string(), Value::Array(channels));
        existing
            .get(KEY_UID)
            .and_then(Value::as_str)
            // The document is written by clients: an empty uid is as unusable as none.
            .filter(|uid| uid.is_empty().not())
            .map(ToString::to_string)
            .ok_or_else(|| anyhow!("the saved dashboard has no uid"))?
    } else {
        if dashboards.len() >= DASHBOARDS_MAX {
            return Err(CCError::UserError {
                msg: format!("no more than {DASHBOARDS_MAX} dashboards can be saved"),
            }
            .into());
        }
        let uid = Uuid::new_v4().to_string();
        // Every field left out takes the UI's default when it loads the document.
        dashboards.push(json!({
            KEY_UID: uid,
            KEY_NAME: request.name,
            KEY_DATA_TYPES: request.data_types,
            KEY_CHANNELS: channels,
        }));
        uid
    };
    assert!(uid.is_empty().not());
    if request.home {
        root.insert(KEY_HOME_DASHBOARD.to_string(), json!(uid));
    }
    let saved = serde_json::to_string(&root).context("serializing UI settings")?;
    Ok((saved, uid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(name: &str, home: bool) -> DashboardSaveRequest {
        DashboardSaveRequest {
            name: name.to_string(),
            channels: vec![DashboardChannelDto {
                device_uid: "dev1".to_string(),
                channel_name: "fan1".to_string(),
            }],
            data_types: vec![DashboardDataType::Temp, DashboardDataType::RPM],
            home,
        }
    }

    fn parse(document: &str) -> Value {
        serde_json::from_str(document).expect("valid JSON")
    }

    /// Goal: the reason this endpoint exists is that every other UI setting survives a save.
    /// Method: save into a document with other settings and another dashboard, then compare.
    #[test]
    fn save_leaves_the_rest_of_the_document_alone() {
        let before = r#"{"themeMode":"dark","homeDashboard":"u1",
            "dashboards":[{"uid":"u1","name":"System","timeRangeSeconds":300}]}"#;
        let (after, uid) = save_into(before, &request("Cooling", false)).unwrap();
        let after = parse(&after);
        assert_eq!(after["themeMode"], "dark");
        assert_eq!(after["homeDashboard"], "u1");
        assert_eq!(after["dashboards"][0], parse(before)["dashboards"][0]);
        assert_eq!(after["dashboards"][1]["uid"], uid.as_str());
        assert_eq!(after["dashboards"][1]["name"], "Cooling");
        assert_eq!(after["dashboards"][1]["dataTypes"], json!(["Temp", "RPM"]));
        assert_eq!(
            after["dashboards"][1]["deviceChannelNames"],
            json!([{"deviceUID": "dev1", "channelName": "fan1"}])
        );
    }

    /// Goal: a client that runs twice must not pile up copies, and a dashboard the user has
    /// since adjusted keeps its uid and chart options.
    /// Method: save over a dashboard of the same name that carries an extra option.
    #[test]
    fn save_replaces_a_dashboard_of_the_same_name() {
        let before = r#"{"dashboards":[{"uid":"u7","name":"Cooling","timeRangeSeconds":300,
            "deviceChannelNames":[]}]}"#;
        let (after, uid) = save_into(before, &request("Cooling", true)).unwrap();
        let after = parse(&after);
        assert_eq!(uid, "u7");
        assert_eq!(after["dashboards"].as_array().unwrap().len(), 1);
        assert_eq!(after["dashboards"][0]["timeRangeSeconds"], 300);
        assert_eq!(
            after["dashboards"][0]["deviceChannelNames"][0]["channelName"],
            "fan1"
        );
        assert_eq!(after["homeDashboard"], "u7");
    }

    /// Goal: a first setup can happen before the UI ever saved its settings.
    /// Method: save into an empty document.
    #[test]
    fn save_into_an_empty_document_creates_it() {
        let (after, uid) = save_into("", &request("Cooling", true)).unwrap();
        let after = parse(&after);
        assert_eq!(after["dashboards"][0]["uid"], uid.as_str());
        assert_eq!(after["homeDashboard"], uid.as_str());
    }

    /// Goal: a document this code does not understand is refused, never overwritten.
    /// Method: save into text that is not JSON, and into one whose dashboards are no list.
    #[test]
    fn save_refuses_a_document_it_cannot_read() {
        assert!(save_into("not json", &request("Cooling", false)).is_err());
        assert!(save_into(r#"{"dashboards":7}"#, &request("Cooling", false)).is_err());
    }

    /// Goal: a same-name dashboard whose stored uid is unusable is refused with an error, not
    /// a panic in the settings actor.
    /// Method: save over dashboards with an empty, a missing and a non-string uid.
    #[test]
    fn save_refuses_a_dashboard_without_a_usable_uid() {
        for stored in [
            r#"{"dashboards":[{"uid":"","name":"Cooling"}]}"#,
            r#"{"dashboards":[{"name":"Cooling"}]}"#,
            r#"{"dashboards":[{"uid":7,"name":"Cooling"}]}"#,
        ] {
            let result = save_into(stored, &request("Cooling", true));
            assert!(result.is_err(), "{stored}");
        }
    }

    /// Goal: bad requests stop before anything is read or written.
    /// Method: validate a request with no channels and one with a blank channel name.
    #[test]
    fn validate_rejects_empty_channels() {
        let mut empty = request("Cooling", false);
        empty.channels.clear();
        assert!(validate(&empty).is_err());
        let mut blank = request("Cooling", false);
        blank.channels[0].channel_name.clear();
        assert!(validate(&blank).is_err());
        assert!(validate(&request("Cooling", false)).is_ok());
    }

    /// Goal: no field of a request can grow the saved document without bound.
    /// Method: validate each bounded field at its limit and one past it.
    #[test]
    fn validate_bounds_every_field() {
        let mut uid = request("Cooling", false);
        uid.channels[0].device_uid = "a".repeat(DEVICE_UID_LEN_MAX);
        assert!(validate(&uid).is_ok());
        uid.channels[0].device_uid.push('a');
        assert!(validate(&uid).is_err());

        let mut name = request("Cooling", false);
        name.channels[0].channel_name = "a".repeat(CHANNEL_NAME_LEN_MAX);
        assert!(validate(&name).is_ok());
        name.channels[0].channel_name.push('a');
        assert!(validate(&name).is_err());
        // Characters, as the spec's maxLength counts, not bytes.
        name.channels[0].channel_name = "é".repeat(CHANNEL_NAME_LEN_MAX);
        assert!(validate(&name).is_ok());

        let mut data_types = request("Cooling", false);
        data_types.data_types = vec![DashboardDataType::Temp; DATA_TYPES_MAX];
        assert!(validate(&data_types).is_ok());
        data_types.data_types.push(DashboardDataType::Temp);
        assert!(validate(&data_types).is_err());

        let mut channels = request("Cooling", false);
        let channel = channels.channels[0].clone();
        channels.channels = vec![channel.clone(); CHANNELS_MAX];
        assert!(validate(&channels).is_ok());
        channels.channels.push(channel);
        assert!(validate(&channels).is_err());
    }
}

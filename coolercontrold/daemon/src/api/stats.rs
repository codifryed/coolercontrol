// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::AppState;
use crate::api::Json;
use crate::device::{ChannelDataType, ChannelName, ChannelStats, TempName, UID};
use axum::extract::State;
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::HashMap;

/// Top-level response for `GET /stats` and `DELETE /stats`. One entry per
/// known device. Channels/temps are only present once they have been
/// observed at least once since daemon start (or last reset).
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct StatsResponse {
    pub devices: Vec<DeviceStatsDto>,
    /// Wall time in milliseconds of one tick's poll of every device, start to last device
    /// finished. A zero `count` means no tick has finished yet.
    pub poll_time_ms: ChannelStats,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DeviceStatsDto {
    pub uid: UID,
    /// Wall time in milliseconds of one status poll of this device. A zero `count` means it
    /// has not been polled yet, or is not polled at all.
    pub poll_time_ms: ChannelStats,
    /// Wall time in milliseconds of one write to this device, from sending it until the
    /// device answered. A zero `count` means no write was timed.
    pub write_time_ms: ChannelStats,
    pub temps: HashMap<TempName, ChannelStats>,
    pub channels: HashMap<ChannelName, HashMap<ChannelDataType, ChannelStats>>,
}

pub async fn get_all(State(AppState { stats_handle, .. }): State<AppState>) -> Json<StatsResponse> {
    Json(stats_handle.all().await)
}

pub async fn delete_all(
    State(AppState { stats_handle, .. }): State<AppState>,
) -> Json<StatsResponse> {
    Json(stats_handle.reset_all().await)
}

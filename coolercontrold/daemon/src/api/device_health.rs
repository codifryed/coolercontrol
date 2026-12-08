// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::AppState;
use crate::api::Json;
use crate::device::health::DeviceHealthDto;
use axum::extract::State;

/// Fetched once at startup; changes arrive as the `failsafe` and `missing` events on the
/// status SSE stream.
pub async fn get_all(
    State(AppState {
        device_health_handle,
        ..
    }): State<AppState>,
) -> Json<DeviceHealthDto> {
    Json(device_health_handle.get_all().await)
}

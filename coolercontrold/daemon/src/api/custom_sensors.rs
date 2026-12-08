// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::Json;
use crate::api::{handle_error, AppState, CCError};
use crate::setting::{
    CustomSensor, CustomSensorId, CustomSensorKind, SensorSource, CUSTOM_SENSOR_SOURCES_MAX,
    TIME_WINDOW_SECONDS_MAX,
};
use axum::extract::{Path, State};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::ops::Not;

use super::validate_name_string;

pub async fn get_all(
    State(AppState {
        custom_sensor_handle,
        ..
    }): State<AppState>,
) -> Result<Json<CustomSensorsDto>, CCError> {
    custom_sensor_handle
        .get_all()
        .await
        .map(|custom_sensors| Json(CustomSensorsDto { custom_sensors }))
        .map_err(handle_error)
}

pub async fn get(
    Path(path): Path<CSPath>,
    State(AppState {
        custom_sensor_handle,
        ..
    }): State<AppState>,
) -> Result<Json<CustomSensor>, CCError> {
    custom_sensor_handle
        .get(path.custom_sensor_id)
        .await
        .map(Json)
        .map_err(handle_error)
}

pub async fn create(
    State(AppState {
        custom_sensor_handle,
        ..
    }): State<AppState>,
    Json(custom_sensor): Json<CustomSensor>,
) -> Result<(), CCError> {
    validate_custom_sensor(&custom_sensor)?;
    custom_sensor_handle
        .create(custom_sensor)
        .await
        .map_err(handle_error)
}

pub async fn update(
    State(AppState {
        custom_sensor_handle,
        ..
    }): State<AppState>,
    Json(custom_sensor): Json<CustomSensor>,
) -> Result<(), CCError> {
    validate_custom_sensor(&custom_sensor)?;
    custom_sensor_handle
        .update(custom_sensor)
        .await
        .map_err(handle_error)
}

pub async fn delete(
    Path(path): Path<CSPath>,
    State(AppState {
        custom_sensor_handle,
        ..
    }): State<AppState>,
) -> Result<(), CCError> {
    custom_sensor_handle
        .delete(path.custom_sensor_id)
        .await
        .map_err(handle_error)
}

fn validate_custom_sensor(custom_sensor: &CustomSensor) -> Result<(), CCError> {
    validate_name_string(&custom_sensor.id)?;
    // The enum already enforces that each variant carries exactly its own fields (file_path
    // for File, offset for Offset, time_window_seconds for the smoothing variants), so only
    // the value ranges and source cardinality the type cannot express remain here.
    match &custom_sensor.kind {
        CustomSensorKind::Mix { sources, .. } => {
            // An empty Mix can only ever report its failsafe.
            if sources.is_empty() {
                return Err(CCError::UserError {
                    msg: "Custom Sensor Mix type must have at least 1 source".to_string(),
                });
            }
            validate_custom_sensor_sources(sources)
        }
        CustomSensorKind::File { .. } => Ok(()),
        CustomSensorKind::Offset {
            offset, sources, ..
        } => {
            validate_single_source(sources)?;
            let limit = custom_sensor.metric.offset_limit();
            // A NaN offset is in no range, so it is refused here too.
            if (-limit..=limit).contains(offset) {
                Ok(())
            } else {
                Err(CCError::UserError {
                    msg: format!(
                        "Custom Sensor Offset type offset must be between -{limit} and {limit}"
                    ),
                })
            }
        }
        CustomSensorKind::TimeAverage {
            time_window_seconds,
            sources,
        }
        | CustomSensorKind::ExponentialMovingAvg {
            time_window_seconds,
            sources,
        } => {
            validate_single_source(sources)?;
            if (1..=TIME_WINDOW_SECONDS_MAX).contains(time_window_seconds) {
                Ok(())
            } else {
                Err(CCError::UserError {
                    msg: format!(
                        "Custom Sensor time_window_seconds must be between 1 and \
                         {TIME_WINDOW_SECONDS_MAX}"
                    ),
                })
            }
        }
    }
}

fn validate_custom_sensor_sources(sources: &[SensorSource]) -> Result<(), CCError> {
    if sources.len() > CUSTOM_SENSOR_SOURCES_MAX {
        return Err(CCError::UserError {
            msg: format!(
                "a Custom Sensor cannot have more than {CUSTOM_SENSOR_SOURCES_MAX} sources"
            ),
        });
    }
    for source in sources {
        // A weight of 0 would divide the weighted average by zero.
        if (1..=254).contains(&source.weight).not() {
            return Err(CCError::UserError {
                msg: "sources must have a weight between 1 and 254".to_string(),
            });
        }
        if source.device_uid.is_empty() {
            return Err(CCError::UserError {
                msg: "sources cannot have an empty device UID".to_string(),
            });
        }
        if source.name.is_empty() {
            return Err(CCError::UserError {
                msg: "sources cannot have an empty temp or channel name".to_string(),
            });
        }
    }
    Ok(())
}

fn validate_single_source(sources: &[SensorSource]) -> Result<(), CCError> {
    if sources.len() != 1 {
        return Err(CCError::UserError {
            msg: "Custom Sensor must have exactly 1 source".to_string(),
        });
    }
    validate_custom_sensor_sources(sources)
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CustomSensorsDto {
    custom_sensors: Vec<CustomSensor>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CSPath {
    custom_sensor_id: CustomSensorId,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::setting::{CustomSensorMetric, CustomSensorMixFunctionType, Scale};

    fn source() -> SensorSource {
        SensorSource {
            device_uid: "device-uid".to_string(),
            name: "cpu_temp".to_string(),
            weight: 1,
        }
    }

    fn weighted(weight: u8) -> SensorSource {
        SensorSource { weight, ..source() }
    }

    fn mix(sources: Vec<SensorSource>) -> CustomSensor {
        CustomSensor {
            id: "mix".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::Mix {
                mix_function: CustomSensorMixFunctionType::WeightedAvg,
                sources,
            },
            children: Vec::new(),
            parents: Vec::new(),
        }
    }

    fn time_average(time_window_seconds: u16, sources: Vec<SensorSource>) -> CustomSensor {
        CustomSensor {
            id: "ta".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::TimeAverage {
                time_window_seconds,
                sources,
            },
            children: Vec::new(),
            parents: Vec::new(),
        }
    }

    fn ema(time_window_seconds: u16, sources: Vec<SensorSource>) -> CustomSensor {
        CustomSensor {
            id: "ema".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::ExponentialMovingAvg {
                time_window_seconds,
                sources,
            },
            children: Vec::new(),
            parents: Vec::new(),
        }
    }

    #[test]
    fn accepts_every_metric() {
        for metric in [
            CustomSensorMetric::Temp,
            CustomSensorMetric::Duty,
            CustomSensorMetric::RPM,
            CustomSensorMetric::Freq,
            CustomSensorMetric::Watts,
        ] {
            let mut sensor = mix(vec![source()]);
            sensor.metric = metric;
            assert!(validate_custom_sensor(&sensor).is_ok(), "{metric}");
            sensor.metric = metric;
            sensor.sources_mut().unwrap().clear();
            assert!(validate_custom_sensor(&sensor).is_err(), "{metric}");
        }
    }

    // 100.1 is just past a temperature's bound and inside the wider one.
    #[test]
    fn offset_range_for_channel_metrics() {
        for metric in [
            CustomSensorMetric::Duty,
            CustomSensorMetric::RPM,
            CustomSensorMetric::Freq,
            CustomSensorMetric::Watts,
        ] {
            for valid in [-1_000_000., -100.1, 0.5, 100.1, 1_000_000.] {
                let mut sensor = scale_offset(valid);
                sensor.metric = metric;
                assert!(validate_custom_sensor(&sensor).is_ok(), "{metric} {valid}");
            }
            for invalid in [-1_000_000.1, 1_000_000.1, f64::NAN] {
                let mut sensor = scale_offset(invalid);
                sensor.metric = metric;
                assert!(
                    validate_custom_sensor(&sensor).is_err(),
                    "{metric} {invalid}"
                );
            }
        }
    }

    fn scale_offset(offset: f64) -> CustomSensor {
        CustomSensor {
            id: "scaled".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::Offset {
                scale: Scale::default(),
                offset,
                sources: vec![source()],
            },
            children: Vec::new(),
            parents: Vec::new(),
        }
    }

    #[test]
    fn offset_range_for_temperature() {
        for valid in [-100., -0.5, 0., 99.9, 100.] {
            assert!(
                validate_custom_sensor(&scale_offset(valid)).is_ok(),
                "{valid}"
            );
        }
        for invalid in [-100.1, 100.1, 1000., f64::NAN, f64::INFINITY] {
            assert!(
                validate_custom_sensor(&scale_offset(invalid)).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn mix_accepts_weight_bounds() {
        assert!(validate_custom_sensor(&mix(vec![weighted(1), weighted(254)])).is_ok());
    }

    #[test]
    fn mix_rejects_zero_weight() {
        assert!(validate_custom_sensor(&mix(vec![weighted(1), weighted(0)])).is_err());
    }

    #[test]
    fn mix_rejects_zero_sources() {
        assert!(validate_custom_sensor(&mix(vec![])).is_err());
        assert!(validate_custom_sensor(&mix(vec![source()])).is_ok());
    }

    #[test]
    fn mix_rejects_weight_above_254() {
        assert!(validate_custom_sensor(&mix(vec![weighted(255)])).is_err());
    }

    #[test]
    fn time_average_valid_passes() {
        assert!(validate_custom_sensor(&time_average(10, vec![source()])).is_ok());
    }

    #[test]
    fn time_average_rejects_zero_window() {
        assert!(validate_custom_sensor(&time_average(0, vec![source()])).is_err());
    }

    #[test]
    fn time_average_accepts_window_300() {
        assert!(validate_custom_sensor(&time_average(300, vec![source()])).is_ok());
    }

    #[test]
    fn time_average_rejects_window_above_300() {
        assert!(validate_custom_sensor(&time_average(301, vec![source()])).is_err());
    }

    #[test]
    fn time_average_rejects_zero_sources() {
        assert!(validate_custom_sensor(&time_average(10, vec![])).is_err());
    }

    #[test]
    fn time_average_rejects_two_sources() {
        assert!(validate_custom_sensor(&time_average(10, vec![source(), source()])).is_err());
    }

    #[test]
    fn ema_valid_passes() {
        assert!(validate_custom_sensor(&ema(10, vec![source()])).is_ok());
    }

    #[test]
    fn ema_rejects_zero_window() {
        assert!(validate_custom_sensor(&ema(0, vec![source()])).is_err());
    }

    #[test]
    fn ema_accepts_window_300() {
        assert!(validate_custom_sensor(&ema(300, vec![source()])).is_ok());
    }

    #[test]
    fn ema_rejects_window_above_300() {
        assert!(validate_custom_sensor(&ema(301, vec![source()])).is_err());
    }

    #[test]
    fn ema_rejects_zero_sources() {
        assert!(validate_custom_sensor(&ema(10, vec![])).is_err());
    }

    #[test]
    fn ema_rejects_two_sources() {
        assert!(validate_custom_sensor(&ema(10, vec![source(), source()])).is_err());
    }
}

// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::Json;
use crate::api::{handle_error, validate_name_string, AppState, CCError};
use crate::setting::{Profile, ProfileKind, ProfileType, ProfileUID};
use axum::extract::{Path, State};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ops::Not;

pub async fn get_all(
    State(AppState { profile_handle, .. }): State<AppState>,
) -> Result<Json<ProfilesDto>, CCError> {
    profile_handle
        .get_all()
        .await
        .map(|profiles| Json(ProfilesDto { profiles }))
        .map_err(handle_error)
}

pub async fn save_order(
    State(AppState { profile_handle, .. }): State<AppState>,
    Json(profiles_dto): Json<ProfilesDto>,
) -> Result<(), CCError> {
    profile_handle
        .save_order(profiles_dto.profiles)
        .await
        .map_err(handle_error)
}

pub async fn create(
    State(AppState { profile_handle, .. }): State<AppState>,
    Json(profile): Json<Profile>,
) -> Result<(), CCError> {
    validate_profile(&profile)?;
    profile_handle.create(profile).await.map_err(handle_error)
}

pub async fn update(
    State(AppState { profile_handle, .. }): State<AppState>,
    Json(profile): Json<Profile>,
) -> Result<(), CCError> {
    validate_profile(&profile)?;
    profile_handle.update(profile).await.map_err(handle_error)
}

pub async fn delete(
    Path(path): Path<ProfilePath>,
    State(AppState { profile_handle, .. }): State<AppState>,
) -> Result<(), CCError> {
    profile_handle
        .delete(path.profile_uid)
        .await
        .map_err(handle_error)
}

pub fn validate_profile(profile: &Profile) -> Result<(), CCError> {
    validate_name_string(&profile.name)?;
    if profile.uid.is_empty() {
        return Err(CCError::UserError {
            msg: "Invalid Profile UID, cannot be empty".to_string(),
        });
    }
    if profile.p_type() == ProfileType::Fixed {
        let Some(speed_fixed) = profile.speed_fixed() else {
            return Err(CCError::UserError {
                msg: "A Fixed profile must have a fixed speed".to_string(),
            });
        };
        if speed_fixed > 100 {
            return Err(CCError::UserError {
                msg: "A Fixed profile must have a fixed speed of 100 or less".to_string(),
            });
        }
    } else if profile.p_type() == ProfileType::Mix {
        if profile.member_profile_uids().is_empty() {
            return Err(CCError::UserError {
                msg: "A Mix profile must have at least one member profile".to_string(),
            });
        }
        if let Some(repeated_uid) = first_repeat(profile.member_profile_uids()) {
            return Err(CCError::UserError {
                msg: format!(
                    "A Mix profile lists the member profile {repeated_uid} more than once"
                ),
            });
        }
        if profile.mix_function_type().is_none() {
            return Err(CCError::UserError {
                msg: "A Mix profile must have a mix function set".to_string(),
            });
        }
    } else if profile.p_type() == ProfileType::Graph {
        validate_graph(profile)?;
    } else if profile.p_type() == ProfileType::Overlay {
        validate_overlay(profile)?;
    }
    Ok(())
}

/// The engine resolves each listed member once, so a repeat is reported missing when the Mix is
/// applied.
fn first_repeat(member_profile_uids: &[ProfileUID]) -> Option<&ProfileUID> {
    let mut seen = HashSet::with_capacity(member_profile_uids.len());
    member_profile_uids
        .iter()
        .find(|member_uid| seen.insert(*member_uid).not())
}

fn validate_graph(profile: &Profile) -> Result<(), CCError> {
    if profile.function_uid.is_empty() {
        // Only presence here; the actor's `verify_graph_profile` checks that it exists.
        return Err(CCError::UserError {
            msg: "A Graph profile must have a Function".to_string(),
        });
    }
    if profile.temp_source().is_none() {
        // Only presence here; the actor's `verify_graph_profile` checks that it exists.
        return Err(CCError::UserError {
            msg: "A Graph profile must have a Temp Source".to_string(),
        });
    }
    if profile.temp_source().unwrap().temp_name.is_empty() {
        return Err(CCError::UserError {
            msg: "A Graph profile must have a valid Temp Source Name".to_string(),
        });
    }
    if profile.temp_source().unwrap().device_uid.is_empty() {
        return Err(CCError::UserError {
            msg: "A Graph profile must have a valid Temp Source DeviceUID".to_string(),
        });
    }
    let Some(speed_profile) = profile.speed_profile() else {
        return Err(CCError::UserError {
            msg: "A Graph profile must have a Speed Profile set".to_string(),
        });
    };
    if speed_profile.is_empty() {
        return Err(CCError::UserError {
            msg: "A Graph profile must have a Speed Profile with values".to_string(),
        });
    }
    // Firmware curves take the steps as sent, without the engine's normalizing.
    if let Some(&(temp, duty)) = speed_profile.iter().find(|&&(_, duty)| duty > 100) {
        return Err(CCError::UserError {
            msg: format!("A Graph profile duty must be 100 or less, not {duty} at {temp}"),
        });
    }
    // The chart's axis bounds. The config loader clamps to these ranges, so a value outside
    // them would change on the next start.
    if let ProfileKind::Graph {
        temp_min, temp_max, ..
    } = &profile.kind
    {
        if temp_min.is_some_and(|temp| (0.0..=100.0).contains(&temp).not()) {
            return Err(CCError::UserError {
                msg: "A Graph profile temp_min must be from 0 to 100".to_string(),
            });
        }
        if temp_max.is_some_and(|temp| (0.0..=200.0).contains(&temp).not()) {
            return Err(CCError::UserError {
                msg: "A Graph profile temp_max must be from 0 to 200".to_string(),
            });
        }
        if let (Some(min), Some(max)) = (temp_min, temp_max) {
            if min >= max {
                return Err(CCError::UserError {
                    msg: "A Graph profile temp_min must be below temp_max".to_string(),
                });
            }
        }
    }
    Ok(())
}

fn validate_overlay(profile: &Profile) -> Result<(), CCError> {
    if profile.member_profile_uids().is_empty() {
        return Err(CCError::UserError {
            msg: "An Overlay profile must have at least one member profile".to_string(),
        });
    }
    let Some(offset_profile) = profile.offset_profile() else {
        return Err(CCError::UserError {
            msg: "An Overlay profile must have an Offset Profile set".to_string(),
        });
    };
    if offset_profile.is_empty() {
        return Err(CCError::UserError {
            msg: "An Overlay profile must have an Offset Profile with values".to_string(),
        });
    }
    // The config loader clamps to these ranges, so a value outside them would change on
    // the next start.
    if let Some(&(duty, offset)) = offset_profile
        .iter()
        .find(|&&(duty, offset)| duty > 100 || (-100..=100).contains(&offset).not())
    {
        return Err(CCError::UserError {
            msg: format!(
                "An Overlay profile needs duties of 100 or less and offsets from -100 to \
                 100, not offset {offset} at duty {duty}"
            ),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProfilesDto {
    profiles: Vec<Profile>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProfilePath {
    profile_uid: ProfileUID,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_profile(speed_fixed: Option<u8>) -> Profile {
        Profile {
            uid: "prof-1".to_string(),
            name: "Fixed".to_string(),
            function_uid: "fn-1".to_string(),
            kind: ProfileKind::Fixed { speed_fixed },
        }
    }

    #[test]
    fn a_fixed_speed_from_0_to_100_is_valid() {
        assert!(validate_profile(&fixed_profile(Some(0))).is_ok());
        assert!(validate_profile(&fixed_profile(Some(100))).is_ok());
    }

    #[test]
    fn a_fixed_speed_above_100_is_rejected() {
        assert!(validate_profile(&fixed_profile(Some(101))).is_err());
        assert!(validate_profile(&fixed_profile(Some(u8::MAX))).is_err());
    }

    #[test]
    fn a_fixed_profile_without_a_speed_is_rejected() {
        assert!(validate_profile(&fixed_profile(None)).is_err());
    }

    fn graph_profile(speed_profile: Vec<(f64, u8)>) -> Profile {
        Profile {
            uid: "prof-1".to_string(),
            name: "Graph".to_string(),
            function_uid: "fn-1".to_string(),
            kind: ProfileKind::Graph {
                speed_profile: Some(speed_profile),
                temp_source: Some(crate::setting::TempSource {
                    temp_name: "temp1".to_string(),
                    device_uid: "dev-1".to_string(),
                }),
                temp_min: None,
                temp_max: None,
            },
        }
    }

    #[test]
    fn a_graph_duty_above_100_is_rejected() {
        assert!(validate_profile(&graph_profile(vec![(20.0, 0), (60.0, 100)])).is_ok());
        assert!(matches!(
            validate_profile(&graph_profile(vec![(20.0, 50), (60.0, 101)])),
            Err(CCError::UserError { .. })
        ));
    }

    #[test]
    fn graph_axis_bounds_must_survive_a_restart() {
        let with_bounds = |min: f64, max: f64| {
            let mut profile = graph_profile(vec![(20.0, 50)]);
            if let ProfileKind::Graph {
                temp_min, temp_max, ..
            } = &mut profile.kind
            {
                *temp_min = Some(min);
                *temp_max = Some(max);
            }
            validate_profile(&profile)
        };
        assert!(with_bounds(0.0, 200.0).is_ok());
        assert!(with_bounds(-1.0, 100.0).is_err());
        assert!(with_bounds(101.0, 150.0).is_err());
        assert!(with_bounds(0.0, 201.0).is_err());
    }

    #[test]
    fn validate_graph_rejects_an_inverted_axis() {
        let with_bounds = |min: f64, max: f64| {
            let mut profile = graph_profile(vec![(20.0, 50)]);
            if let ProfileKind::Graph {
                temp_min, temp_max, ..
            } = &mut profile.kind
            {
                *temp_min = Some(min);
                *temp_max = Some(max);
            }
            validate_profile(&profile)
        };
        assert!(with_bounds(20.0, 90.0).is_ok());
        assert!(matches!(
            with_bounds(90.0, 50.0),
            Err(CCError::UserError { .. })
        ));
        assert!(with_bounds(50.0, 50.0).is_err());
    }

    #[test]
    fn overlay_offsets_must_survive_a_restart() {
        let with_offsets = |offset_profile: Vec<(u8, i8)>| {
            validate_profile(&Profile {
                uid: "prof-1".to_string(),
                name: "Overlay".to_string(),
                function_uid: "fn-1".to_string(),
                kind: ProfileKind::Overlay {
                    member_profile_uids: vec!["prof-2".to_string()],
                    offset_profile: Some(offset_profile),
                },
            })
        };
        assert!(with_offsets(vec![(0, -100), (100, 100)]).is_ok());
        assert!(with_offsets(vec![(0, -101)]).is_err());
        assert!(with_offsets(vec![(50, 101)]).is_err());
        assert!(with_offsets(vec![(101, 0)]).is_err());
    }

    #[test]
    fn a_mix_listing_a_member_twice_is_refused() {
        let mix = |member_profile_uids: &[&str]| Profile {
            uid: "prof-1".to_string(),
            name: "Case Airflow (Silent)".to_string(),
            function_uid: "fn-1".to_string(),
            kind: ProfileKind::Mix {
                member_profile_uids: member_profile_uids
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                mix_function_type: Some(crate::setting::ProfileMixFunctionType::Max),
            },
        };
        assert!(validate_profile(&mix(&["prof-2"])).is_ok());
        assert!(validate_profile(&mix(&["prof-2", "prof-3"])).is_ok());
        assert!(matches!(
            validate_profile(&mix(&["prof-2", "prof-2"])),
            Err(CCError::UserError { .. })
        ));
        assert!(matches!(
            validate_profile(&mix(&["prof-2", "prof-3", "prof-2"])),
            Err(CCError::UserError { .. })
        ));
    }
}

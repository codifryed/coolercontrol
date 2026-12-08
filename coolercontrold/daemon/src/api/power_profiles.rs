// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::Json;
use crate::api::{handle_error, AppState, CCError};
use crate::device::UID;
use crate::listeners::power_profile::PowerProfileSnapshot;
use axum::extract::State;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ops::Not;

/// Upper bound on mapped profiles. `power-profiles-daemon` offers three; the cap only exists so
/// a hand-crafted request cannot grow the config file without limit.
const MAX_MAPPED_PROFILES: usize = 32;
const MAX_PROFILE_NAME_LENGTH: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PowerProfileModesDto {
    /// Power profile name to Mode UID. Profiles left out are unmapped and are ignored when the
    /// system switches to them.
    #[schemars(extend(
        "maxProperties" = MAX_MAPPED_PROFILES,
        "propertyNames" = {
            "maxLength": MAX_PROFILE_NAME_LENGTH,
            "pattern": crate::api::NOT_BLANK_PATTERN,
        },
        "additionalProperties" = { "type": "string", "pattern": crate::api::NOT_BLANK_PATTERN },
    ))]
    pub modes: HashMap<String, UID>,
}

/// `available` is empty when no power profile daemon is reachable, which is how a client decides
/// whether to offer the feature at all.
pub async fn get(
    State(AppState { power_profiles, .. }): State<AppState>,
) -> Json<PowerProfileSnapshot> {
    Json(power_profiles.snapshot())
}

/// Every referenced Mode is verified to exist first, and `ModeController::delete_mode` prunes
/// any mapping that pointed at a deleted Mode, so a mapping can never point at a Mode that is
/// gone and silently do nothing when the profile changes.
pub async fn update_modes(
    State(AppState {
        power_profiles,
        mode_handle,
        setting_handle,
        ..
    }): State<AppState>,
    Json(dto): Json<PowerProfileModesDto>,
) -> Result<(), CCError> {
    validate_shape(&dto.modes)?;
    let known: HashSet<UID> = mode_handle
        .get_all()
        .await
        .map_err(handle_error)?
        .into_iter()
        .map(|mode| mode.uid)
        .collect();
    for (profile, mode_uid) in &dto.modes {
        if known.contains(mode_uid).not() {
            return Err(CCError::NotFound {
                msg: format!("Mode {mode_uid} mapped to power profile '{profile}' not found"),
            });
        }
    }
    setting_handle
        .set_power_profile_modes(dto.modes.clone())
        .await
        .map_err(handle_error)?;
    // Only after the write succeeds, so a failed save cannot leave the listener acting on a
    // mapping that was never persisted.
    power_profiles.set_modes(dto.modes);
    Ok(())
}

fn validate_shape(modes: &HashMap<String, UID>) -> Result<(), CCError> {
    if modes.len() > MAX_MAPPED_PROFILES {
        return Err(CCError::UserError {
            msg: format!("At most {MAX_MAPPED_PROFILES} power profiles can be mapped."),
        });
    }
    for (profile, mode_uid) in modes {
        if profile.trim().is_empty() {
            return Err(CCError::UserError {
                msg: "A power profile name cannot be empty.".to_string(),
            });
        }
        if profile.chars().count() > MAX_PROFILE_NAME_LENGTH {
            return Err(CCError::UserError {
                msg: format!(
                    "Power profile names cannot be longer than {MAX_PROFILE_NAME_LENGTH} \
                     characters."
                ),
            });
        }
        if mode_uid.trim().is_empty() {
            return Err(CCError::UserError {
                msg: format!("The Mode UID for power profile '{profile}' cannot be empty."),
            });
        }
    }
    debug_assert!(modes.len() <= MAX_MAPPED_PROFILES);
    debug_assert!(modes.keys().all(|profile| profile.trim().is_empty().not()));
    debug_assert!(modes
        .values()
        .all(|mode_uid| mode_uid.trim().is_empty().not()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_normal_mapping_passes_validation() {
        let modes = HashMap::from([
            ("power-saver".to_string(), "uid-1".to_string()),
            ("balanced".to_string(), "uid-2".to_string()),
            ("performance".to_string(), "uid-3".to_string()),
        ]);

        assert!(validate_shape(&modes).is_ok());
    }

    /// An empty mapping is how a client clears the feature.
    #[test]
    fn an_empty_mapping_passes_validation() {
        assert!(validate_shape(&HashMap::new()).is_ok());
    }

    /// Written to the config, a blank name or UID would be silently skipped on the next read.
    #[test]
    fn blank_names_and_uids_are_rejected() {
        let blank_profile = HashMap::from([("   ".to_string(), "uid-1".to_string())]);
        assert!(
            validate_shape(&blank_profile).is_err(),
            "blank profile name"
        );

        let blank_uid = HashMap::from([("balanced".to_string(), String::new())]);
        assert!(validate_shape(&blank_uid).is_err(), "blank mode uid");
    }

    #[test]
    fn an_oversized_mapping_is_rejected() {
        let at_cap: HashMap<String, UID> = (0..MAX_MAPPED_PROFILES)
            .map(|i| (format!("profile-{i}"), format!("uid-{i}")))
            .collect();
        assert!(validate_shape(&at_cap).is_ok(), "the cap itself is allowed");

        let over_cap: HashMap<String, UID> = (0..=MAX_MAPPED_PROFILES)
            .map(|i| (format!("profile-{i}"), format!("uid-{i}")))
            .collect();
        assert!(validate_shape(&over_cap).is_err());
    }

    #[test]
    fn an_overlong_profile_name_is_rejected() {
        let long = "p".repeat(MAX_PROFILE_NAME_LENGTH + 1);
        let modes = HashMap::from([(long, "uid-1".to_string())]);

        assert!(validate_shape(&modes).is_err());
    }

    /// The limit counts characters, as the spec's `maxLength` does, not bytes.
    #[test]
    fn profile_name_limit_counts_characters() {
        let multibyte = "é".repeat(MAX_PROFILE_NAME_LENGTH);
        let modes = HashMap::from([(multibyte, "uid-1".to_string())]);

        assert!(validate_shape(&modes).is_ok());
    }

    // Random inputs differ per run, so these run in CI only, not in distro builds.
    #[cfg(feature = "gated-tests")]
    mod not_blank_pattern_properties {
        use super::*;
        use proptest::prelude::*;
        use regex::Regex;
        use std::sync::LazyLock;

        static NOT_BLANK: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(crate::api::NOT_BLANK_PATTERN).unwrap());

        /// Short strings rich in whitespace that some regex engines' `\s` disagrees on.
        fn any_blankish() -> impl Strategy<Value = String> {
            let interesting = prop::sample::select(vec![
                ' ', '\t', '\n', '\u{b}', '\u{c}', '\r', '\u{1c}', '\u{1f}', '\u{85}', '\u{a0}',
                '\u{1680}', '\u{2000}', '\u{200a}', '\u{200b}', '\u{2028}', '\u{2029}', '\u{202f}',
                '\u{205f}', '\u{3000}', '\u{feff}', 'a',
            ]);
            prop::collection::vec(prop_oneof![4 => interesting, 1 => any::<char>()], 0..8)
                .prop_map(|chars| chars.into_iter().collect())
        }

        proptest! {
            #![proptest_config(crate::property::config())]

            #[test]
            fn not_blank_pattern_matches_trim(value in any_blankish()) {
                prop_assert_eq!(NOT_BLANK.is_match(&value), value.trim().is_empty().not());
                let as_name = HashMap::from([(value.clone(), "uid-1".to_string())]);
                prop_assert_eq!(NOT_BLANK.is_match(&value), validate_shape(&as_name).is_ok());
                let as_uid = HashMap::from([("balanced".to_string(), value.clone())]);
                prop_assert_eq!(NOT_BLANK.is_match(&value), validate_shape(&as_uid).is_ok());
            }
        }
    }
}

// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cmp::Ordering;
use std::collections::VecDeque;

use crate::device::{Duty, Temp};
use crate::setting::Offset;

/// Sort, cleanup, and set safety levels for the given profile[(temp, duty)].
/// This will ensure that:
///   - the profile is a monotonically increasing function
///   - the profile is sorted
///   - a (`critical_temp`, 100%) failsafe is enforced
///   - only the first profile step with duty=100% is kept
#[allow(clippy::float_cmp)]
pub fn normalize_profile(
    profile: &[(Temp, Duty)],
    critical_temp: Temp,
    max_duty_value: Duty,
) -> Vec<(Temp, Duty)> {
    // Every step is capped, the first included: the loop below only compares later steps.
    let mut sorted_profile: VecDeque<(Temp, Duty)> = profile
        .iter()
        .map(|&(temp, duty)| (temp, duty.min(max_duty_value)))
        .collect();
    sorted_profile.push_back((critical_temp, max_duty_value));
    sorted_profile
        .make_contiguous()
        .sort_by(|(temp_a, duty_a), (temp_b, duty_b)|
            // reverse ordering for duty so that the largest given duty value is used
            temp_a.partial_cmp(temp_b).unwrap_or(Ordering::Equal).then(duty_b.cmp(duty_a)));
    let mut normalized_profile = Vec::with_capacity(sorted_profile.len());
    normalized_profile.push(sorted_profile.pop_front().unwrap());
    let (mut previous_temp, mut previous_duty) = normalized_profile[0];
    for (temp, duty) in sorted_profile {
        // strict comparison should be fine here, as we're comparing its own previous value:
        if temp == previous_temp {
            continue; // skip duplicate temps
        }
        // Following duties are not allowed to decrease.
        let adjusted_duty = duty.max(previous_duty);
        normalized_profile.push((temp, adjusted_duty));
        if adjusted_duty == max_duty_value {
            break;
        }
        previous_temp = temp;
        previous_duty = adjusted_duty;
    }
    debug_assert!(
        !normalized_profile.is_empty(),
        "normalized profile must not be empty"
    );
    debug_assert!(
        normalized_profile.windows(2).all(|w| w[0].1 <= w[1].1),
        "normalized profile duty must be monotonically increasing"
    );
    normalized_profile
}
/// This will ensure that:
///   - the profile duty is a monotonically increasing function
///   - the profile is sorted
///   - offset profile offsets may go up or down, so no failsafe is enforced
pub fn normalize_offset_profile(profile: &[(Duty, Offset)]) -> Vec<(Duty, Offset)> {
    let mut sorted_profile: VecDeque<(Duty, Offset)> = profile.iter().copied().collect();
    sorted_profile
        .make_contiguous()
        .sort_by(|(duty_a, offset_a), (duty_b, offset_b)|
            // reverse ordering for offset so that the largest given offset value is used
            duty_a.partial_cmp(duty_b).unwrap_or(Ordering::Equal).then(offset_b.cmp(offset_a)));
    for (_, offset) in &mut sorted_profile {
        // clamp offsets to limits
        *offset = *(offset.clamp(&mut -100, &mut 100));
    }
    let mut normalized_profile = Vec::with_capacity(sorted_profile.len());
    normalized_profile.push(sorted_profile.pop_front().unwrap());
    let mut previous_duty = normalized_profile[0].0;
    for (duty, offset) in sorted_profile {
        if duty == previous_duty {
            continue; // skip duplicate duties
        }
        normalized_profile.push((duty, offset));
        if duty == 100 {
            break;
        }
        previous_duty = duty;
    }
    normalized_profile
}

/// Interpolate duty for a given temp and profile(temp, duty).
/// profile must be normalized first for this function to work as expected (Temp always increasing).
/// Returned duty is rounded to the nearest integer.
///
/// This is a custom interpolation function that is designed for our use case.
/// Uses binary search for O(log n) lookup instead of linear scan.
#[allow(
    clippy::float_cmp,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub fn interpolate_profile(normalized_profile: &[(Temp, Duty)], temp: Temp) -> Duty {
    // Handle edge cases
    if normalized_profile.is_empty() {
        return 0;
    }
    if normalized_profile.len() == 1 {
        return normalized_profile[0].1;
    }

    // Binary search for the insertion point
    let idx = normalized_profile
        .binary_search_by(|(t, _)| t.partial_cmp(&temp).unwrap_or(Ordering::Equal))
        .unwrap_or_else(|i| i);

    // Clamp to valid range
    if idx == 0 {
        return normalized_profile[0].1;
    }
    if idx >= normalized_profile.len() {
        return normalized_profile.last().unwrap().1;
    }

    // Interpolate between idx-1 and idx
    let (step_below_temp, step_below_duty) = normalized_profile[idx - 1];
    let (step_above_temp, step_above_duty) = normalized_profile[idx];

    if step_below_temp == step_above_temp {
        return step_below_duty; // temp matches exactly, no duty calculation needed
    }

    let step_below_duty = f64::from(step_below_duty);
    let step_above_duty = f64::from(step_above_duty);
    (step_below_duty
        + (temp - step_below_temp) / (step_above_temp - step_below_temp)
            * (step_above_duty - step_below_duty))
        .round() as u8
}

/// Interpolate offset for a given duty and profile(duty, offset).
/// profile must be normalized first for this function to work as expected.
/// Returned offset is rounded to the nearest integer.
///
/// This is a custom interpolation function that is designed for our use case.
/// Uses binary search for O(log n) lookup instead of linear scan.
#[allow(clippy::cast_possible_truncation)]
pub fn interpolate_offset_profile(normalized_profile: &[(Duty, Offset)], duty: Duty) -> Offset {
    // Handle edge cases
    if normalized_profile.is_empty() {
        return 0;
    }
    if normalized_profile.len() == 1 {
        return normalized_profile[0].1;
    }

    // Binary search for the insertion point
    let idx = normalized_profile
        .binary_search_by(|(d, _)| d.cmp(&duty))
        .unwrap_or_else(|i| i);

    // Clamp to valid range
    if idx == 0 {
        return normalized_profile[0].1;
    }
    if idx >= normalized_profile.len() {
        return normalized_profile.last().unwrap().1;
    }

    // Interpolate between idx-1 and idx
    let (step_below_duty, step_below_offset) = normalized_profile[idx - 1];
    let (step_above_duty, step_above_offset) = normalized_profile[idx];

    if step_below_duty == step_above_duty {
        return step_below_offset; // duty matches exactly, no offset calculation needed
    }

    let step_below_duty = f64::from(step_below_duty);
    let step_below_offset = f64::from(step_below_offset);
    let step_above_duty = f64::from(step_above_duty);
    let step_above_offset = f64::from(step_above_offset);
    (step_below_offset
        + (f64::from(duty) - step_below_duty) / (step_above_duty - step_below_duty)
            * (step_above_offset - step_below_offset))
        .round() as Offset
}

#[cfg(test)]
mod tests {
    use crate::engine::utils::{
        interpolate_offset_profile, interpolate_profile, normalize_offset_profile,
        normalize_profile,
    };

    #[test]
    fn test_normalize_profile() {
        let given_expected = vec![
            (
                (
                    vec![
                        (30f64, 40u8),
                        (25.0, 25),
                        (35.0, 30),
                        (40.0, 35),
                        (40.0, 80),
                    ],
                    60f64,
                    100,
                ),
                vec![
                    (25f64, 25u8),
                    (30.0, 40),
                    (35.0, 40),
                    (40.0, 80),
                    (60.0, 100),
                ],
            ),
            (
                (
                    vec![(30.0, 40), (25.0, 25), (35.0, 30), (40.0, 100)],
                    60.0,
                    100,
                ),
                vec![(25.0, 25), (30.0, 40), (35.0, 40), (40.0, 100)],
            ),
            (
                (
                    vec![(30.0, 40), (25.0, 25), (35.0, 100), (40.0, 100)],
                    60.0,
                    100,
                ),
                vec![(25.0, 25), (30.0, 40), (35.0, 100)],
            ),
            ((vec![(25.0, 30)], 60.0, 100), vec![(25.0, 30), (60.0, 100)]),
            ((vec![], 60.0, 100), vec![(60.0, 100)]),
            ((vec![], 60.0, 200), vec![(60.0, 200)]),
        ];

        for (given, expected) in given_expected {
            assert_eq!(normalize_profile(&given.0, given.1, given.2), expected);
        }
    }

    #[test]
    fn test_interpolate_profile() {
        let given_expected = vec![
            ((vec![(20f64, 50u8), (50.0, 70), (60.0, 100)], 33.), 59u8),
            ((vec![(20.0, 50), (50.0, 70)], 19.), 50),
            ((vec![(20.0, 50), (50.0, 70)], 51.), 70),
        ];
        for (given, expected) in given_expected {
            assert_eq!(interpolate_profile(&given.0, given.1), expected);
        }
    }

    #[test]
    fn test_interpolate_negative_profile() {
        let given_expected = vec![
            ((vec![(20f64, 50u8), (50.0, 70), (60.0, 20)], 33.), 59u8),
            ((vec![(10.0, 50), (20.0, 30), (30.0, 80)], 20.), 30),
            ((vec![(20.0, 50), (50.0, 30)], 51.), 30),
        ];
        for (given, expected) in given_expected {
            assert_eq!(interpolate_profile(&given.0, given.1), expected);
        }
    }

    #[test]
    fn test_interpolate_single_profile() {
        let given_expected = vec![
            ((vec![(20.0, 50)], 20.), 50),
            ((vec![(20.0, 50)], 0.), 50),
            ((vec![(20.0, 50)], 80.), 50),
            ((vec![(20.0, 70)], 80.), 70),
            ((vec![(20.0, 10)], 80.), 10),
        ];
        for (given, expected) in given_expected {
            assert_eq!(interpolate_profile(&given.0, given.1), expected);
        }
    }

    #[test]
    fn test_normalize_offset_profile() {
        let given_expected = vec![
            (
                // can go back down and up, and double duty values are handled
                vec![(30u8, 40i8), (25, 25), (35, 30), (40, 35), (40, 80)],
                vec![(25u8, 25i8), (30, 40), (35, 30), (40, 80)],
            ),
            (
                vec![(30, 40), (25, 25), (35, 30), (40, 100)],
                vec![(25, 25), (30, 40), (35, 30), (40, 100)],
            ),
            (
                vec![(30, 40), (25, 25), (35, 100), (40, 100)],
                vec![(25, 25), (30, 40), (35, 100), (40, 100)],
            ),
            (
                // make sure offsets are clamped
                vec![(30, 40), (25, -120), (35, 120), (40, i8::MAX)],
                vec![(25, -100), (30, 40), (35, 100), (40, 100)],
            ),
            (vec![(25, 30)], vec![(25, 30)]),
        ];

        for (given, expected) in given_expected {
            assert_eq!(normalize_offset_profile(&given), expected);
        }
    }

    #[test]
    fn test_interpolate_offset_profile() {
        let given_expected = vec![
            ((vec![(20u8, 50i8), (50, 70), (60, 100)], 33), 59i8),
            ((vec![(20, 50), (50, 70)], 19), 50),
            ((vec![(20, 50), (50, 70)], 51), 70),
        ];
        for (given, expected) in given_expected {
            assert_eq!(interpolate_offset_profile(&given.0, given.1), expected);
        }
    }

    #[test]
    fn test_interpolate_negative_offset_profile() {
        let given_expected = vec![
            ((vec![(20u8, 50i8), (50, 70), (60, 20)], 33), 59i8),
            ((vec![(10, 50), (20, 30), (30, 80)], 20), 30),
            ((vec![(20, 50), (50, 30)], 51), 30),
        ];
        for (given, expected) in given_expected {
            assert_eq!(interpolate_offset_profile(&given.0, given.1), expected);
        }
    }

    #[test]
    fn test_interpolate_single_offset_profile() {
        let given_expected = vec![
            ((vec![(20, 50)], 20), 50),
            ((vec![(20, 50)], 0), 50),
            ((vec![(20, 50)], 80), 50),
            ((vec![(20, 70)], 80), 70),
            ((vec![(20, 10)], 80), 10),
        ];
        for (given, expected) in given_expected {
            assert_eq!(interpolate_offset_profile(&given.0, given.1), expected);
        }
    }

    /// Properties for any curve a client can send: the API takes a Graph Profile's steps as
    /// any temperatures and any `u8` duties.
    // Random inputs differ per run, so these run in CI only, not in distro builds.
    #[cfg(feature = "gated-tests")]
    mod properties {
        use super::*;
        use proptest::prelude::*;
        use std::ops::Not;

        fn any_curve() -> impl Strategy<Value = Vec<(f64, u8)>> {
            prop::collection::vec((-50.0..150.0_f64, any::<u8>()), 1..16)
        }

        proptest! {
            #![proptest_config(crate::property::config())]

            /// Goal: whatever the steps, the curve the engine runs is sorted, never lowers the
            /// duty as temperature rises, never asks more than the device's maximum, and ends at
            /// that maximum, the failsafe at the critical temperature.
            #[test]
            fn normalized_curves_are_safe(
                curve in any_curve(),
                critical in 50.0..120.0_f64,
                max_duty in 1..=100_u8,
            ) {
                let normalized = normalize_profile(&curve, critical, max_duty);

                prop_assert!(normalized.is_empty().not());
                prop_assert!(normalized.windows(2).all(|pair| pair[0].0 < pair[1].0));
                prop_assert!(normalized.windows(2).all(|pair| pair[0].1 <= pair[1].1));
                prop_assert!(
                    normalized.iter().all(|&(_, duty)| duty <= max_duty),
                    "{normalized:?}"
                );
                prop_assert_eq!(normalized.last().map(|&(_, duty)| duty), Some(max_duty));
            }

            /// Goal: the duty for any temperature stays within the curve, and a hotter reading
            /// never gets a lower duty.
            #[test]
            fn interpolated_duty_is_bounded_and_monotonic(
                curve in any_curve(),
                critical in 50.0..120.0_f64,
                max_duty in 1..=100_u8,
                temp_a in -100.0..200.0_f64,
                temp_b in -100.0..200.0_f64,
            ) {
                let normalized = normalize_profile(&curve, critical, max_duty);
                let (cool, hot) = if temp_a <= temp_b {
                    (temp_a, temp_b)
                } else {
                    (temp_b, temp_a)
                };

                let cool_duty = interpolate_profile(&normalized, cool);
                let hot_duty = interpolate_profile(&normalized, hot);

                prop_assert!(hot_duty <= max_duty, "{hot_duty} over {max_duty}");
                prop_assert!(cool_duty >= normalized[0].1);
                prop_assert!(cool_duty <= hot_duty, "{cool} C: {cool_duty}, {hot} C: {hot_duty}");
            }

            /// Goal: an Overlay's offset stays within -100 to 100 for any offset curve and duty.
            #[test]
            fn interpolated_offset_is_bounded(
                curve in prop::collection::vec((any::<u8>(), any::<i8>()), 1..16),
                duty in any::<u8>(),
            ) {
                let offset = interpolate_offset_profile(&normalize_offset_profile(&curve), duty);

                prop_assert!((-100..=100).contains(&offset), "{offset}");
            }
        }
    }

    // #[bench]
    // fn bench_interpolate_profile(b: &mut test::Bencher) {
    //     let given = (
    //         vec![(20f64, 50u8), (50.0, 70), (60.0, 100)],
    //         33.,
    //     );
    //     b.iter(|| black_box(interpolate_profile(&given.0, given.1)));
    // }
}

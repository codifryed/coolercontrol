// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// One definition, because the profile editor and the new-profile wizard both
// open on it and must agree about what a new profile is.

const PREFERRED_POINTS = 5

/** The editors' default temp axis, which is what a placeholder curve spans. */
const PLACEHOLDER_TEMP_MIN = 0
const PLACEHOLDER_TEMP_MAX = 100

const round = (value: number, precision: number): number => {
    const multiplier = Math.pow(10, precision)
    return Math.round(value * multiplier) / multiplier
}

function lineSpace(
    startValue: number,
    stopValue: number,
    cardinality: number,
    precision: number,
): Array<number> {
    const values: Array<number> = []
    const step = (stopValue - startValue) / (cardinality - 1)
    for (let index = 0; index < cardinality; index++) {
        values.push(round(startValue + step * index, precision))
    }
    return values
}

/** `tempMin`/`tempMax` arrive already clamped to the axis the caller draws. */
export function defaultGraphCurve(
    tempMin: number,
    tempMax: number,
    profileMinLength: number,
    profileMaxLength: number,
): Array<[number, number]> {
    const points =
        profileMinLength <= PREFERRED_POINTS && profileMaxLength >= PREFERRED_POINTS
            ? PREFERRED_POINTS
            : profileMaxLength
    const temps = lineSpace(tempMin, tempMax, points, 1)
    const duties = lineSpace(0, 100, points, 0)
    return temps.map((temp, index): [number, number] => [temp, duties[index]])
}

/**
 * Before a temp source is chosen no device has named a range or a point limit,
 * so the ramp spans the axis the editor opens with.
 */
export function placeholderGraphCurve(): Array<[number, number]> {
    return defaultGraphCurve(
        PLACEHOLDER_TEMP_MIN,
        PLACEHOLDER_TEMP_MAX,
        PREFERRED_POINTS,
        PREFERRED_POINTS,
    )
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Kept apart from the plugins so pure helpers can name a scale without importing uPlot,
// which needs a browser to load.
export const SCALE_KEY_PERCENT = '%' as const
export const SCALE_KEY_RPM = 'rpm' as const
export const SCALE_KEY_WATTS = 'W' as const

export type ScaleKey = typeof SCALE_KEY_PERCENT | typeof SCALE_KEY_RPM | typeof SCALE_KEY_WATTS

const STEP_MULTIPLIERS = [1, 2, 2.5, 5]
// More decades than any reading the daemon can send spans.
const STEP_DECADES_MAX = 12

// uPlot takes the first step whose ticks have room and draws no ticks when none has, so the
// list has to reach the scale: a fan input can carry a pressure in the hundreds of thousands.
export const tickSteps = (base: number, scaleMax: number): number[] => {
    const steps: number[] = []
    let unit = base
    for (let decade = 0; decade < STEP_DECADES_MAX; decade++) {
        for (const multiplier of STEP_MULTIPLIERS) steps.push(unit * multiplier)
        unit *= 10
        if (unit > scaleMax) break
    }
    steps.push(unit)
    return steps
}

const UNIT_TICKS_MAX = 10

// Label-unit readings are whole numbers of any size, so the steps are whole and leave about
// ten ticks whatever the scale.
export const unitTickSteps = (scaleMax: number): number[] =>
    tickSteps(1, scaleMax).filter(
        (step) => Number.isInteger(step) && step * UNIT_TICKS_MAX >= scaleMax,
    )

export const sharedAxisUnit = (units: Array<string | undefined>): string | undefined => {
    const first = units[0]
    return units.every((unit) => unit === first) ? first : undefined
}

// Tailwind's text-sm, matching the stats legend, so every chart's axis text agrees.
export const CHART_TEXT_REM = 0.875

// Chart markers show live readings, read often, so they keep the 1rem of the points tables.
export const MARKER_TEXT_REM = 1.0

// A marker that shows only a reading takes the numeric face, like every other live value.
export const readingLabelFont = (fonts: {
    getREMSize(rem: number): number
    getNumericFontFamily(): string
}): { fontSize: number; fontFamily: string } => ({
    fontSize: fonts.getREMSize(MARKER_TEXT_REM),
    fontFamily: fonts.getNumericFontFamily(),
})

// uPlot scales axis fonts by matching /(\d+)px/, so a fractional size such as 14.875px
// would scale only its digits after the point and the text would ignore zoom.
export const axisFontOf = (sizePx: number, fontFamily: string): string =>
    `${Math.round(sizePx)}px ${fontFamily}`

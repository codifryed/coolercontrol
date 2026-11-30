// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { Status } from '@/models/Status.ts'
import type { Calibration } from '@/models/Calibration.ts'
import { DataType } from '@/models/Dashboard.ts'
import {
    DATA_TYPE_STATS,
    isSyntheticStatus,
    toDisplayUnits,
    type SampleRange,
} from '@/components/chartStats.ts'

// The stats panel's measured behaviour rows: time in range for every line, direction changes
// for duty, stopped time and stalls for speed. Time in range covers the whole recorded history,
// the others the chart's current window.

export const BANDS_MAX = 5
// The share of readings cut from each end before sizing the bands, so a brief spike does not
// widen them.
const CORE_TRIM = 0.05
// Bounds the 1-2-5 search: 20 decades above the minimum width.
const WIDTH_STEPS_MAX = 60
// Keeps a reading on a band edge out of the band below (0.7 / 0.1 is 6.999...).
const EDGE_EPSILON = 1e-9

export const STALL_DUTY_MIN = 30
export const STALL_POLLS_MIN = 5

export interface TimeInRangeBand {
    // Display units. The band is [from, to).
    from: number
    to: number
    share: number
    // Holds the channel's current value.
    current: boolean
}

export interface TimeInRange {
    // Adjacent bands, lowest first. A band between two visited ones can hold no reading.
    bands: Array<TimeInRangeBand>
    // Share of the readings outside the bands.
    rest: number
    width: number
    // How many readings the shares are of.
    readings: number
}

export interface StallCount {
    count: number
    seconds: number
}

export interface LineDetail {
    // Duty lines only.
    directionChanges: number | null
    directionChangesPerMinute: number | null
    // Speed lines only.
    stoppedShare: number | null
    // Speed lines of channels that also report a duty.
    stalls: StallCount | null
    timeInRange: TimeInRange | null
}

export interface DetailOptions {
    precision: number
    pollSeconds: number
    stallDutyMin: number
}

// The statuses whose timestamps (in seconds) fall inside [tMin, tMax], oldest first. History is
// in time order, so the scan runs from the newest status and stops at the first one before tMin.
export function statusesInWindow(
    history: ReadonlyArray<Status>,
    tMin: number,
    tMax: number,
): Array<Status> {
    const statuses: Array<Status> = []
    for (let i = history.length - 1; i >= 0; i--) {
        const time = new Date(history[i].timestamp).getTime() / 1000
        if (time < tMin) break
        if (time <= tMax) statuses.push(history[i])
    }
    return statuses.reverse()
}

function valueOf(status: Status, channelName: string, dataType: DataType): number | undefined {
    const field = DATA_TYPE_STATS[dataType].statusField
    if (field === 'temp') {
        return status.temps.find((temp) => temp.name === channelName)?.temp
    }
    return status.channels.find((c) => c.name === channelName)?.[field]
}

// One line's raw values across the statuses, NaN where there is no reading: the daemon's
// zero-fill, or a status without the value. A NaN breaks every pair that would span it.
export function windowValues(
    statuses: ReadonlyArray<Status>,
    channelName: string,
    dataType: DataType,
): Float64Array {
    const values = new Float64Array(statuses.length)
    for (const [index, status] of statuses.entries()) {
        const value = isSyntheticStatus(status) ? undefined : valueOf(status, channelName, dataType)
        values[index] = value ?? Number.NaN
    }
    return values
}

// How often the line turned from rising to falling or back. Flat stretches do not reset the
// direction, so a duty that holds between two steps up is not a change.
export function directionChanges(values: ArrayLike<number>): number {
    let changes = 0
    let previous = Number.NaN
    let lastSign = 0
    for (let i = 0; i < values.length; i++) {
        const value = values[i]
        if (Number.isNaN(value)) {
            previous = Number.NaN
            lastSign = 0
            continue
        }
        const delta = value - previous
        if (delta !== 0 && !Number.isNaN(delta)) {
            const sign = Math.sign(delta)
            if (lastSign !== 0 && sign !== lastSign) changes++
            lastSign = sign
        }
        previous = value
    }
    return changes
}

function readingCount(values: ArrayLike<number>): number {
    let count = 0
    for (let i = 0; i < values.length; i++) {
        if (!Number.isNaN(values[i])) count++
    }
    return count
}

// Share of the readings at 0 rpm, or null without readings.
export function stoppedShare(rpm: ArrayLike<number>): number | null {
    let readings = 0
    let stopped = 0
    for (let i = 0; i < rpm.length; i++) {
        if (Number.isNaN(rpm[i])) continue
        readings++
        if (rpm[i] === 0) stopped++
    }
    return readings === 0 ? null : stopped / readings
}

// Runs of at least STALL_POLLS_MIN polls at 0 rpm while the fan was told to spin. A speed
// reading answers the duty set one poll earlier, so each rpm pairs with the previous duty. Null
// when no such pair exists (the channel reports no duty).
export function stalls(
    duty: ArrayLike<number>,
    rpm: ArrayLike<number>,
    dutyMin: number,
    pollSeconds: number,
): StallCount | null {
    let paired = false
    let count = 0
    let stalledPolls = 0
    let run = 0
    const closeRun = (): void => {
        if (run >= STALL_POLLS_MIN) {
            count++
            stalledPolls += run
        }
        run = 0
    }
    for (let i = 1; i < rpm.length; i++) {
        const speed = rpm[i]
        const commanded = duty[i - 1]
        if (Number.isNaN(speed) || Number.isNaN(commanded)) {
            closeRun()
            continue
        }
        paired = true
        if (speed === 0 && commanded >= dutyMin) {
            run++
        } else {
            closeRun()
        }
    }
    closeRun()
    return paired ? { count, seconds: stalledPolls * pollSeconds } : null
}

// The duty from which a fan must be turning. Calibrated smooth channels report true duty, where
// anything above 0 spins (the dispatcher kicks the fan from off). Stepped channels pass the
// device duty through, which starts the fan from its calibrated start duty.
export function stallDutyMinOf(calibration: Calibration | undefined): number {
    if (calibration == null) return STALL_DUTY_MIN
    if (calibration.curve_kind === 'Smooth') return 1
    return Math.max(1, calibration.min_start_duty)
}

export function minBandWidthFor(dataType: DataType, precision: number): number {
    return DATA_TYPE_STATS[dataType].minBandWidth(precision)
}

const bandIndex = (value: number, width: number): number => Math.floor(value / width + EDGE_EPSILON)

// The smallest 1-2-5 step, never below minWidth, whose bands aligned to multiples of it cover
// low to high in at most BANDS_MAX.
export function bandWidthFor(low: number, high: number, minWidth: number): number {
    const magnitude = 10 ** Math.floor(Math.log10(minWidth))
    let width = minWidth
    for (let i = 0; i < WIDTH_STEPS_MAX; i++) {
        const step = [1, 2, 5][i % 3] * magnitude * 10 ** Math.floor(i / 3)
        if (step < minWidth) continue
        width = step
        if (bandIndex(high, width) - bandIndex(low, width) < BANDS_MAX) break
    }
    return width
}

// Decimals needed to print a band edge: none for whole steps, otherwise as many as the step has.
export function edgeDecimals(width: number): number {
    if (Number.isInteger(width)) return 0
    return Math.min(3, Math.max(0, Math.ceil(-Math.log10(width))))
}

// Sizes the bands on the central 90% of the readings, then counts every reading into bands
// aligned to multiples of the width, so the edges read as round numbers. Spare bands go to the
// visited neighbours, the busier side first. Null without readings.
export function timeInRange(
    values: ArrayLike<number>,
    minWidth: number,
    current: number | null,
): TimeInRange | null {
    const readings = Float64Array.from(values)
        .filter((value) => !Number.isNaN(value))
        .sort()
    const total = readings.length
    if (total === 0) return null
    const coreLow = readings[Math.floor((total - 1) * CORE_TRIM)]
    const coreHigh = readings[Math.ceil((total - 1) * (1 - CORE_TRIM))]
    const width = bandWidthFor(coreLow, coreHigh, minWidth)
    const counts = new Map<number, number>()
    for (const value of readings) {
        const index = bandIndex(value, width)
        counts.set(index, (counts.get(index) ?? 0) + 1)
    }
    let first = bandIndex(coreLow, width)
    let last = bandIndex(coreHigh, width)
    while (last - first + 1 < BANDS_MAX) {
        const below = counts.get(first - 1) ?? 0
        const above = counts.get(last + 1) ?? 0
        if (below === 0 && above === 0) break
        if (above > below) last++
        else first--
    }
    const currentIndex = current == null ? null : bandIndex(current, width)
    const bands: Array<TimeInRangeBand> = []
    let shown = 0
    // The width search can run out on an extreme reading. Bands past the cap count as the rest.
    const bandCount = Math.min(last - first + 1, BANDS_MAX)
    for (let index = first; index < first + bandCount; index++) {
        const count = counts.get(index) ?? 0
        shown += count
        bands.push({
            from: index * width,
            to: (index + 1) * width,
            share: count / total,
            current: index === currentIndex,
        })
    }
    return { bands, rest: (total - shown) / total, width, readings: total }
}

// The history without the daemon's zero-fill. The fill is always the oldest run, so every status
// after the first real one is a reading, a poll where everything read 0 included.
function recordedStatuses(history: ReadonlyArray<Status>): ReadonlyArray<Status> {
    const first = history.findIndex((status) => !isSyntheticStatus(status))
    return first === -1 ? [] : history.slice(first)
}

// One line's values across recorded statuses in display units, NaN where a status lacks the
// value.
function recordedValues(
    recorded: ReadonlyArray<Status>,
    channelName: string,
    dataType: DataType,
    precision: number,
): Float64Array {
    const values = new Float64Array(recorded.length)
    for (const [index, status] of recorded.entries()) {
        const value = valueOf(status, channelName, dataType) ?? Number.NaN
        values[index] = toDisplayUnits(value, dataType, precision)
    }
    return values
}

// Pads half a poll around the chart's samples: devices stamp one tick a few ms apart.
export function channelDetail(
    history: ReadonlyArray<Status>,
    channelName: string,
    dataTypes: ReadonlyArray<DataType>,
    samples: SampleRange | null,
    options: DetailOptions,
): Map<DataType, LineDetail> {
    const pad = options.pollSeconds / 2
    const statuses =
        samples == null ? [] : statusesInWindow(history, samples.first - pad, samples.last + pad)
    const recorded = recordedStatuses(history)
    const details = new Map<DataType, LineDetail>()
    for (const dataType of dataTypes) {
        const values = windowValues(statuses, channelName, dataType)
        const detail: LineDetail = {
            directionChanges: null,
            directionChangesPerMinute: null,
            stoppedShare: null,
            stalls: null,
            timeInRange: null,
        }
        if (dataType === DataType.DUTY) {
            const readings = readingCount(values)
            detail.directionChanges = readings === 0 ? null : directionChanges(values)
            const minutes = (readings * options.pollSeconds) / 60
            detail.directionChangesPerMinute =
                detail.directionChanges == null || readings < 2
                    ? null
                    : detail.directionChanges / minutes
        }
        if (dataType === DataType.RPM) {
            detail.stoppedShare = stoppedShare(values)
            const duty = windowValues(statuses, channelName, DataType.DUTY)
            detail.stalls = stalls(duty, values, options.stallDutyMin, options.pollSeconds)
        }
        const allValues = recordedValues(recorded, channelName, dataType, options.precision)
        const current = allValues[allValues.length - 1]
        detail.timeInRange = timeInRange(
            allValues,
            minBandWidthFor(dataType, options.precision),
            current == null || Number.isNaN(current) ? null : current,
        )
        details.set(dataType, detail)
    }
    return details
}

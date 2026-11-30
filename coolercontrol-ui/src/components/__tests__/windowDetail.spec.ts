// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Dashboard.ts carries class-transformer decorators, which need the polyfill.
import 'reflect-metadata'
import { describe, expect, it } from 'vitest'
import {
    channelDetail,
    directionChanges,
    bandWidthFor,
    edgeDecimals,
    minBandWidthFor,
    stallDutyMinOf,
    stalls,
    statusesInWindow,
    stoppedShare,
    STALL_DUTY_MIN,
    timeInRange,
    windowValues,
} from '@/components/windowDetail.ts'
import { sampleRange } from '@/components/chartStats.ts'
import { ChannelStatus, Status, TempStatus } from '@/models/Status.ts'
import { DataType } from '@/models/Dashboard.ts'
import type { Calibration } from '@/models/Calibration.ts'

const T0 = Date.parse('2026-09-29T12:00:00Z') / 1000
const status = (second: number, temp: number, duty?: number, rpm?: number): Status =>
    new Status(
        new Date((T0 + second) * 1000).toISOString(),
        [new TempStatus('temp1', temp)],
        [new ChannelStatus('fan1', rpm, duty)],
    )
const N = Number.NaN

describe('statusesInWindow', () => {
    it('keeps the statuses inside the window, oldest first', () => {
        const history = [0, 1, 2, 3, 4].map((s) => status(s, 40 + s))
        const window = statusesInWindow(history, T0 + 1, T0 + 3)
        expect(window.map((s) => s.temps[0].temp)).toEqual([41, 42, 43])
        expect(statusesInWindow(history, T0 + 10, T0 + 20)).toEqual([])
    })
})

describe('windowValues', () => {
    it('marks the zero-fill and missing values as NaN', () => {
        const statuses = [status(0, 0, 0, 0), status(1, 40, 30), status(2, 41, 35, 900)]
        expect(Array.from(windowValues(statuses, 'fan1', DataType.RPM))).toEqual([N, N, 900])
        expect(Array.from(windowValues(statuses, 'fan1', DataType.DUTY))).toEqual([N, 30, 35])
        expect(Array.from(windowValues(statuses, 'fan1', DataType.LOAD))).toEqual([N, 30, 35])
        expect(Array.from(windowValues(statuses, 'temp1', DataType.TEMP))).toEqual([N, 40, 41])
        expect(Array.from(windowValues(statuses, 'missing', DataType.TEMP))).toEqual([N, N, N])
    })
})

describe('directionChanges', () => {
    it('counts turns between rising and falling', () => {
        expect(directionChanges([30, 35, 40, 35, 30, 35])).toBe(2)
        expect(directionChanges([30, 35, 40, 45])).toBe(0)
        expect(directionChanges([])).toBe(0)
    })

    it('skips flat stretches without resetting the direction', () => {
        expect(directionChanges([30, 35, 35, 35, 40])).toBe(0)
        expect(directionChanges([30, 35, 35, 30])).toBe(1)
    })

    it('does not pair readings across a gap', () => {
        expect(directionChanges([30, 35, N, 30, 25])).toBe(0)
    })
})

describe('stoppedShare', () => {
    it('is the share of readings at 0 rpm', () => {
        expect(stoppedShare([0, 0, 900, 950])).toBe(0.5)
        expect(stoppedShare([0, N, N, 900])).toBe(0.5)
        expect(stoppedShare([N, N])).toBeNull()
    })
})

describe('stalls', () => {
    const run = (length: number, value: number): Array<number> => new Array(length).fill(value)

    it('counts 0 rpm runs of 5 polls or more while the duty is high enough', () => {
        const duty = [...run(8, 40), ...run(3, 40), ...run(6, 40)]
        const rpm = [900, ...run(6, 0), 900, ...run(3, 0), 900, ...run(5, 0)]
        // Runs: 6 polls (a stall), 3 polls (too short), 5 polls (a stall).
        expect(stalls(duty, rpm, 30, 1)).toEqual({ count: 2, seconds: 11 })
        expect(stalls(duty, rpm, 30, 2)).toEqual({ count: 2, seconds: 22 })
    })

    it('ignores a fan stopped at low duty, such as a zero RPM mode', () => {
        expect(stalls(run(10, 0), run(10, 0), 30, 1)).toEqual({ count: 0, seconds: 0 })
        expect(stalls(run(10, 20), run(10, 0), 30, 1)).toEqual({ count: 0, seconds: 0 })
    })

    it('pairs each speed reading with the duty set a poll earlier', () => {
        // The duty drops to 0 at index 5; the fan still read 0 at index 5 under the old duty.
        const duty = [...run(5, 40), ...run(5, 0)]
        const rpm = [900, ...run(9, 0)]
        expect(stalls(duty, rpm, 30, 1)).toEqual({ count: 1, seconds: 5 })
        // Spin-up: the duty rises at index 0, the rpm follows a poll later.
        expect(stalls([40, 40, 40], [0, 900, 900], 30, 1)).toEqual({ count: 0, seconds: 0 })
    })

    it('breaks a run at a gap and is null without a duty', () => {
        const duty = run(12, 40)
        const rpm = [900, 0, 0, 0, N, 0, 0, 0, 0, 900, 900, 900]
        expect(stalls(duty, rpm, 30, 1)).toEqual({ count: 0, seconds: 0 })
        expect(stalls(run(8, N), run(8, 0), 30, 1)).toBeNull()
    })
})

describe('stallDutyMinOf', () => {
    const calibration = (curveKind: 'Smooth' | 'Stepped', minStart: number): Calibration =>
        ({ curve_kind: curveKind, min_start_duty: minStart }) as Calibration

    it('uses the calibrated start duty where it is known', () => {
        expect(stallDutyMinOf(undefined)).toBe(STALL_DUTY_MIN)
        expect(stallDutyMinOf(calibration('Smooth', 25))).toBe(1)
        expect(stallDutyMinOf(calibration('Stepped', 25))).toBe(25)
        expect(stallDutyMinOf(calibration('Stepped', 0))).toBe(1)
    })
})

describe('band widths', () => {
    it('picks the smallest 1-2-5 step that covers the spread in five bands', () => {
        expect(bandWidthFor(33, 41, 1)).toBe(2)
        expect(bandWidthFor(30, 70, 1)).toBe(10)
        expect(bandWidthFor(38, 41, 1)).toBe(1)
        expect(bandWidthFor(800, 2100, 10)).toBe(500)
        expect(bandWidthFor(50, 50, 1)).toBe(1)
        expect(bandWidthFor(4.2, 4.6, 0.01)).toBeCloseTo(0.1)
    })

    it('aligns the bands before counting them', () => {
        // 5 wide would need 28-33 up to 48-53: six bands.
        expect(bandWidthFor(29, 51, 1)).toBe(10)
    })

    it('never goes below what the sensor resolves', () => {
        expect(minBandWidthFor(DataType.TEMP, 1)).toBe(1)
        expect(minBandWidthFor(DataType.RPM, 1000)).toBe(10)
        expect(minBandWidthFor(DataType.FREQ, 1)).toBe(10)
        expect(minBandWidthFor(DataType.FREQ, 1000)).toBe(0.01)
    })

    it('prints as many decimals as the step has', () => {
        expect(edgeDecimals(5)).toBe(0)
        expect(edgeDecimals(0.5)).toBe(1)
        expect(edgeDecimals(0.05)).toBe(2)
    })
})

describe('timeInRange', () => {
    it('lists adjacent bands in value order', () => {
        // Noise between 33 and 41 reads as five 2 °C bands.
        const values = [33, 33, 34, 35, 36, 38, 38, 39, 39, 39, 39, 40, 41]
        const result = timeInRange(values, 1, 39)!
        expect(result.width).toBe(2)
        expect(result.bands.map((b) => b.from)).toEqual([32, 34, 36, 38, 40])
        expect(result.bands[3]).toEqual({ from: 38, to: 40, share: 6 / 13, current: true })
        expect(result.bands.filter((b) => b.current)).toHaveLength(1)
        expect(result.rest).toBe(0)
    })

    it('sizes the bands on the central readings and sums outliers as the rest', () => {
        // 98 readings around 800 rpm, two spikes.
        const values = Array.from({ length: 98 }, (_, i) => 780 + (i % 5) * 10)
        const result = timeInRange([...values, 2000, 2100], 10, null)!
        expect(result.width).toBe(10)
        expect(result.bands.map((b) => b.from)).toEqual([780, 790, 800, 810, 820])
        expect(result.rest).toBeCloseTo(0.02)
    })

    it('keeps an empty band between two visited ones', () => {
        const result = timeInRange([40, 40, 40, 42, 42, 42], 1, null)!
        expect(result.bands.map((b) => [b.from, b.share])).toEqual([
            [40, 0.5],
            [41, 0],
            [42, 0.5],
        ])
    })

    it('gives spare bands to the visited neighbours, the busier side first', () => {
        // The core is 50 to 52; 49 and 53 hold one reading each, 47 is not adjacent.
        const core = [...Array(10).fill(50), ...Array(10).fill(51), ...Array(10).fill(52)]
        const result = timeInRange([47, 49, ...core, 53], 1, null)!
        expect(result.bands.map((b) => b.from)).toEqual([49, 50, 51, 52, 53])
        expect(result.rest).toBeCloseTo(1 / 33)
    })

    it('skips missing readings and flags no band for a value outside the window', () => {
        const result = timeInRange([N, 50, 50, N, 51], 1, 70)!
        expect(result.bands.map((b) => [b.from, b.share])).toEqual([
            [50, 2 / 3],
            [51, 1 / 3],
        ])
        expect(result.bands.some((b) => b.current)).toBe(false)
        expect(result.rest).toBe(0)
        expect(timeInRange([N, N], 1, null)).toBeNull()
    })

    it('caps the bands when no width covers the spread', () => {
        const values = [...Array(10).fill(40), ...Array(10).fill(1e30)]
        const result = timeInRange(values, 1, null)!
        expect(result.bands).toHaveLength(5)
        expect(result.bands[0].share).toBe(0.5)
        expect(result.rest).toBe(0.5)
    })

    it('puts a reading on a decimal edge in the band it starts', () => {
        const result = timeInRange([0.7, 0.8, 1.1], 0.01, null)!
        expect(result.width).toBeCloseTo(0.1)
        expect(result.bands.find((b) => Math.abs(b.from - 0.7) < 1e-9)?.share).toBeCloseTo(1 / 3)
    })
})

describe('channelDetail', () => {
    const options = { precision: 1, pollSeconds: 1, stallDutyMin: 30 }

    it('fills the rows each line type has', () => {
        const history = [
            status(0, 0, 0, 0),
            status(1, 40, 30, 900),
            status(2, 41, 35, 950),
            status(3, 42, 30, 900),
        ]
        const detail = channelDetail(
            history,
            'fan1',
            [DataType.DUTY, DataType.RPM],
            { first: T0, last: T0 + 3 },
            options,
        )
        const duty = detail.get(DataType.DUTY)!
        expect(duty.directionChanges).toBe(1)
        expect(duty.directionChangesPerMinute).toBeCloseTo(20)
        expect(duty.stoppedShare).toBeNull()
        expect(duty.timeInRange?.bands.find((b) => b.current)?.from).toBe(30)
        const rpm = detail.get(DataType.RPM)!
        expect(rpm.directionChanges).toBeNull()
        expect(rpm.stoppedShare).toBe(0)
        expect(rpm.stalls).toEqual({ count: 0, seconds: 0 })

        const temp = channelDetail(
            history,
            'temp1',
            [DataType.TEMP],
            { first: T0, last: T0 + 3 },
            options,
        )
        expect(temp.get(DataType.TEMP)?.stalls).toBeNull()
        expect(temp.get(DataType.TEMP)?.timeInRange?.bands).toHaveLength(3)
    })

    it('counts time in range over the whole history, without the zero-fill', () => {
        const history = [
            status(0, 0, 0, 0),
            status(1, 0, 0, 0),
            status(2, 40, 30, 900),
            status(3, 41, 30, 900),
            status(4, 42, 30, 900),
            status(5, 43, 30, 900),
        ]
        // The window holds only the last two readings.
        const samples = { first: T0 + 4, last: T0 + 5 }
        const detail = channelDetail(history, 'temp1', [DataType.TEMP], samples, options)
        const result = detail.get(DataType.TEMP)!.timeInRange!
        expect(result.bands.map((b) => [b.from, b.share])).toEqual([
            [40, 0.25],
            [41, 0.25],
            [42, 0.25],
            [43, 0.25],
        ])
        expect(result.rest).toBe(0)
        expect(result.readings).toBe(4)
    })

    it('counts all-stopped polls after the zero-fill as readings', () => {
        // A fan hub without temps: a stopped poll looks like the fill.
        const hub = (second: number, rpm: number): Status =>
            new Status(
                new Date((T0 + second) * 1000).toISOString(),
                [],
                [new ChannelStatus('fan1', rpm, rpm === 0 ? 0 : 30)],
            )
        const history = [hub(0, 0), hub(1, 0), hub(2, 900), hub(3, 0), hub(4, 0)]
        const samples = { first: T0, last: T0 + 4 }
        const detail = channelDetail(history, 'fan1', [DataType.RPM], samples, options)
        const result = detail.get(DataType.RPM)!.timeInRange!
        expect(result.readings).toBe(3)
        expect(result.bands[0]).toEqual({ from: 0, to: 200, share: 2 / 3, current: true })
    })

    it('keeps readings stamped within half a poll of the first and last samples', () => {
        const history = [
            status(-0.4, 40, 50),
            status(1, 40, 30),
            status(2, 40, 40),
            status(3.04, 40, 35),
            status(3.6, 40, 50),
        ]
        const samples = { first: T0, last: T0 + 3 }
        const detail = channelDetail(history, 'fan1', [DataType.DUTY], samples, options)
        // 50, 30, 40, 35: the edge readings add both turns, the one past half a poll stays out.
        expect(detail.get(DataType.DUTY)?.directionChanges).toBe(2)
    })

    it('leaves out the polls a window edge cuts off the chart', () => {
        // The charted device stamps each poll 40 ms after the device the time row comes from.
        const history = [30, 40, 35, 45, 30].map((duty, s) => status(s + 0.04, 40, duty))
        const time = [0, 1, 2, 3, 4].map((s) => T0 + s)
        // Both edges sit less than half a poll from a sample the chart leaves out.
        const samples = sampleRange(time, T0 + 0.3, T0 + 3.7)
        expect(samples).toEqual({ first: T0 + 1, last: T0 + 3 })
        const detail = channelDetail(history, 'fan1', [DataType.DUTY], samples, options)
        // 40, 35, 45: one turn. The cut polls would add two more.
        expect(detail.get(DataType.DUTY)?.directionChanges).toBe(1)
    })

    it('has no window rows when the window holds no sample', () => {
        const history = [0, 1, 2].map((s) => status(s, 40 + s, 30, 900))
        const detail = channelDetail(history, 'fan1', [DataType.DUTY, DataType.RPM], null, options)
        expect(detail.get(DataType.DUTY)).toEqual({
            directionChanges: null,
            directionChangesPerMinute: null,
            stoppedShare: null,
            stalls: null,
            timeInRange: expect.objectContaining({ rest: 0 }),
        })
        expect(detail.get(DataType.RPM)?.stoppedShare).toBeNull()
    })

    it('bins frequencies in display units', () => {
        const history = [4200, 4250, 4800].map(
            (freq, s) =>
                new Status(
                    new Date((T0 + s) * 1000).toISOString(),
                    [],
                    [new ChannelStatus('CPU Freq', undefined, undefined, freq)],
                ),
        )
        const samples = { first: T0, last: T0 + 2 }
        const detail = channelDetail(history, 'CPU Freq', [DataType.FREQ], samples, {
            ...options,
            precision: 1000,
        })
        const result = detail.get(DataType.FREQ)!.timeInRange!
        expect(result.width).toBeCloseTo(0.2)
        expect(result.bands.find((b) => b.current)?.from).toBeCloseTo(4.8)
    })
})

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import type { ChannelStats, DeviceStatsDTO, StatsResponseDTO } from '@/models/Stats.ts'
import { formatMilliseconds, pollTimeOf, pollTimeRows } from '@/shell/devices/pollTimes.ts'

const stats = (avg: number, count = 5): ChannelStats => ({ min: avg, max: avg * 2, avg, count })
const unmeasured: ChannelStats = { min: 0, max: 0, avg: 0, count: 0 }

function device(uid: string, poll?: ChannelStats, write?: ChannelStats): DeviceStatsDTO {
    return {
        uid,
        temps: {},
        channels: {},
        poll_time_ms: poll,
        write_time_ms: write,
    }
}

function response(devices: DeviceStatsDTO[]): StatsResponseDTO {
    return { devices }
}

describe('pollTimeRows', () => {
    it('lists the slowest average first', () => {
        const rows = pollTimeRows(
            response([
                device('fast', stats(0.02)),
                device('slow', stats(2)),
                device('mid', stats(0.3)),
            ]),
        )
        expect(rows.map((row) => row.uid)).toEqual(['slow', 'mid', 'fast'])
    })

    it('leaves out a device that was never polled', () => {
        const rows = pollTimeRows(
            response([device('custom', unmeasured), device('real', stats(1))]),
        )
        expect(rows.map((row) => row.uid)).toEqual(['real'])
    })

    it('leaves out every device of a daemon that sends no poll times', () => {
        expect(pollTimeRows(response([device('old')]))).toEqual([])
    })
})

describe('write times', () => {
    it('are reported only for a device that was written', () => {
        const rows = pollTimeRows(
            response([
                device('fans', stats(2), stats(0.5, 7)),
                device('sensor', stats(1), unmeasured),
            ]),
        )
        expect(rows[0].writeTime?.count).toBe(7)
        expect(rows[1].writeTime).toBeUndefined()
    })
})

describe('pollTimeOf', () => {
    it('finds one device and nothing for an unknown one', () => {
        const all = response([device('a', stats(1)), device('b', stats(2))])
        expect(pollTimeOf(all, 'b')?.pollTime.avg).toBe(2)
        expect(pollTimeOf(all, 'c')).toBeUndefined()
    })
})

describe('formatMilliseconds', () => {
    it('keeps about three significant digits across the range', () => {
        expect(formatMilliseconds(0.0042)).toBe('0.004')
        expect(formatMilliseconds(1.971)).toBe('1.97')
        expect(formatMilliseconds(27.34)).toBe('27.3')
        expect(formatMilliseconds(1500.4)).toBe('1500')
    })
})

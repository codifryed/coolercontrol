// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// How long the daemon's status polls take, per device, from `/stats`. Shown on
// request only: a device that is slow but working is not a fault to flag.

import type { UID } from '@/models/Device.ts'
import type { ChannelStats, StatsResponseDTO } from '@/models/Stats.ts'

export interface PollTimeRow {
    uid: UID
    pollTime: ChannelStats
    // Absent for a device that was not written, or whose writes are not timed. Its count
    // is the number of writes.
    writeTime?: ChannelStats
}

// A zero count means nothing was measured. An older daemon sends no field at all.
export function measured(stats: ChannelStats | undefined): ChannelStats | undefined {
    return stats != null && stats.count > 0 ? stats : undefined
}

// Every polled device, the slowest average first.
export function pollTimeRows(stats: StatsResponseDTO): PollTimeRow[] {
    const rows: PollTimeRow[] = []
    for (const device of stats.devices) {
        const pollTime = measured(device.poll_time_ms)
        if (pollTime == null) continue
        rows.push({
            uid: device.uid,
            pollTime,
            writeTime: measured(device.write_time_ms),
        })
    }
    return rows.sort((a, b) => b.pollTime.avg - a.pollTime.avg)
}

export function pollTimeOf(stats: StatsResponseDTO, uid: UID): PollTimeRow | undefined {
    return pollTimeRows(stats).find((row) => row.uid === uid)
}

// Three significant digits or so: polls range from microseconds to seconds.
export function formatMilliseconds(milliseconds: number): string {
    if (milliseconds >= 100) return milliseconds.toFixed(0)
    if (milliseconds >= 10) return milliseconds.toFixed(1)
    if (milliseconds >= 1) return milliseconds.toFixed(2)
    return milliseconds.toFixed(3)
}

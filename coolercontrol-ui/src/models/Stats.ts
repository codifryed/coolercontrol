// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { UID } from '@/models/Device'

export interface ChannelStats {
    min: number
    max: number
    avg: number
    count: number
}

// Wire discriminator from the daemon's ChannelDataType (SCREAMING_SNAKE_CASE).
// Temps are tracked separately under `temps` and so are not represented here.
export type ChannelStatField = 'DUTY' | 'RPM' | 'FREQ' | 'WATTS'

export interface DeviceStatsDTO {
    uid: UID
    // Milliseconds of wall time per status poll and per write. A zero count means not
    // measured. Absent from an older daemon.
    poll_time_ms?: ChannelStats
    write_time_ms?: ChannelStats
    temps: Record<string, ChannelStats>
    channels: Record<string, Partial<Record<ChannelStatField, ChannelStats>>>
}

export interface StatsResponseDTO {
    devices: DeviceStatsDTO[]
    // One tick's poll of every device, start to last device finished.
    poll_time_ms?: ChannelStats
}

export function defaultStatsResponse(): StatsResponseDTO {
    return { devices: [] }
}

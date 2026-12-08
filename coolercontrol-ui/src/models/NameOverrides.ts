// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { UID } from '@/models/Device'

/** Sparse, like overrides.toml: devices and channels without an override are absent. */
export interface NameOverrides {
    devices: Record<UID, DeviceNameOverrides>
}

export interface DeviceNameOverrides {
    /** Daemon-written detected-name hint for hand-editors. */
    device_name?: string
    name?: string
    channels?: Record<string, ChannelNameOverrides>
}

export interface ChannelNameOverrides {
    /** Daemon-written detected-label hint (what a reset returns to). */
    channel_label?: string
    label?: string
}

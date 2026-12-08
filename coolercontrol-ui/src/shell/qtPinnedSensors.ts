// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Qt cannot ask the SPA for values once the window is in the tray (the renderer is
// discarded), so the SPA pushes only the identity and label of each pin and Qt fetches
// the readings itself.
//
// `pinnedIds` also holds dashboard UIDs. Sensor pins are told apart by matching the
// known sensor set rather than by guessing at the id format.
//
// Colour, route, and speed unit are resolved here rather than in Qt: duplicating those
// rules in C++ would let the tray drift away from the rest of the UI.

import type { Device, UID } from '@/models/Device'
import type { ChannelUnitOf } from '@/shell/channelUnit.ts'
import { monitoringSensors } from '@/shell/monitoring/sensors.ts'
import { pinId } from '@/shell/cooling/channels.ts'

// No cap: the tray moves a long list into a submenu, and readings cost one bulk
// request per poll however many are pinned.

export interface QtPinnedSensor {
    deviceUid: UID
    channelName: string
    label: string
    isTemp: boolean
    color: string
    route: string
    /** Absent means rpm. */
    unit?: string
}

export function buildPinnedSensors(
    devices: Iterable<Device>,
    pinnedIds: string[],
    label: (deviceUid: UID, channelName: string) => string,
    color: (deviceUid: UID, channelName: string) => string,
    route: (deviceUid: UID, channelName: string) => string,
    unit: ChannelUnitOf,
): QtPinnedSensor[] {
    const known = new Map<string, { deviceUID: UID; channelName: string; isTemp: boolean }>()
    for (const group of monitoringSensors(devices)) {
        for (const sensor of group.sensors) {
            known.set(pinId(sensor.deviceUID, sensor.channelName), sensor)
        }
    }
    // pinnedIds order is the user's chosen order.
    return pinnedIds
        .map((id) => known.get(id))
        .filter((s): s is NonNullable<typeof s> => s != null)
        .map((s) => ({
            deviceUid: s.deviceUID,
            channelName: s.channelName,
            label: label(s.deviceUID, s.channelName),
            isTemp: s.isTemp,
            color: color(s.deviceUID, s.channelName),
            route: route(s.deviceUID, s.channelName),
            unit: s.isTemp ? undefined : unit(s.deviceUID, s.channelName),
        }))
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { RouteLocationRaw } from 'vue-router'
import type { ChannelInfo } from '@/models/ChannelInfo.ts'
import { type Device, DeviceType, type UID } from '@/models/Device.ts'
import { isFanChannel, type ChannelUnitOf } from '@/shell/channelUnit.ts'

// Entity-first: one target per channel no matter which section links to it. Fan
// channels go to Cooling, which embeds the same chart.
export function channelRoute(
    devices: Iterable<Device>,
    deviceUID: UID,
    channelName: string,
    unitOf: ChannelUnitOf,
): RouteLocationRaw {
    for (const device of devices) {
        if (device.uid !== deviceUID) continue
        if (device.type === DeviceType.CUSTOM_SENSORS) {
            return { name: 'device-custom-sensor', params: { customSensorID: channelName } }
        }
        if (isFanChannel(device, channelName, unitOf)) {
            return { name: 'cooling-channel', params: { deviceUID, channelName } }
        }
        break
    }
    return { name: 'monitoring-sensor', params: { deviceUID, channelName } }
}

// For rows inside the Monitoring section: fans and custom sensors stay on their
// chart so the section and its panel stay in step; DashboardView links to their
// control page. Shortcut surfaces (pinned rows, the Home panel) use `channelRoute`.
export function monitoringChannelRoute(
    devices: Iterable<Device>,
    deviceUID: UID,
    channelName: string,
    unitOf: ChannelUnitOf,
): RouteLocationRaw {
    for (const device of devices) {
        if (device.uid !== deviceUID) continue
        if (
            device.type === DeviceType.CUSTOM_SENSORS ||
            device.info?.channels.get(channelName)?.speed_options != null
        ) {
            return { name: 'monitoring-sensor', params: { deviceUID, channelName } }
        }
        break
    }
    return channelRoute(devices, deviceUID, channelName, unitOf)
}

// Lighting and LCD channels have no sensor chart, so the canonical route would
// send them to an empty Monitoring page.
export function controlChannelRoute(
    channelInfo: ChannelInfo,
    deviceUID: UID,
    channelName: string,
): RouteLocationRaw {
    const params = { deviceUID, channelName }
    if (channelInfo.speed_options != null) return { name: 'cooling-channel', params }
    if (channelInfo.lighting_modes.length > 0) return { name: 'device-lighting', params }
    if (channelInfo.lcd_info != null) return { name: 'device-lcd', params }
    return { name: 'monitoring-sensor', params }
}

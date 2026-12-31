// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { readFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import { plainToInstance } from 'class-transformer'
import { describe, expect, it } from 'vitest'
import { Device, DeviceType } from '@/models/Device'
import { Status } from '@/models/Status'
import { DeviceUISettings } from '@/models/UISettings'
import setDefaultSensorAndChannelColors from '@/stores/DeviceColorCreator'

interface Reference {
    devices: Array<{ uid: string; name: string; type: DeviceType; type_index: number }>
    statuses: Array<{ uid: string; status_history: Array<object> }>
    colors: Record<string, Record<string, string>>
}

const REFERENCE = join(
    dirname(fileURLToPath(import.meta.url)),
    '../../../../coolercontrol-desktop/mini/tests/default_colors.json',
)

// As the device store orders them.
const deviceOrder = (device: Reference['devices'][number]): number =>
    Object.values(DeviceType).indexOf(device.type) * 1000 + device.type_index

const defaultColors = ({ devices, statuses }: Reference): Reference['colors'] => {
    const sorted = [...devices].sort((a, b) => deviceOrder(a) - deviceOrder(b))
    const settings = new Map(sorted.map((device) => [device.uid, new DeviceUISettings()]))
    setDefaultSensorAndChannelColors(
        sorted.map(({ uid, name, type, type_index }) => {
            const history = statuses.find((status) => status.uid === uid)!.status_history
            const status = plainToInstance(Status, history)
            return new Device(uid, name, type, type_index, undefined, undefined, status)
        }),
        settings,
    )
    return Object.fromEntries(
        [...settings].map(([uid, { sensorsAndChannels }]) => [
            uid,
            Object.fromEntries(
                [...sensorsAndChannels].map(([name, channel]) => [name, channel.defaultColor]),
            ),
        ]),
    )
}

describe('default sensor colors', () => {
    // The Mini Monitor computes the same colors in default_colors.rs. After a change here,
    // change them there too, and put the new colors in the file.
    it('match the colors of the Mini Monitor', () => {
        const reference: Reference = JSON.parse(readFileSync(REFERENCE, 'utf8'))
        expect(defaultColors(reference)).toEqual(reference.colors)
    })
})

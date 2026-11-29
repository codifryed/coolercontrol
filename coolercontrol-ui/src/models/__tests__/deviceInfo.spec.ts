// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { describe, expect, it } from 'vitest'
import { plainToInstance } from 'class-transformer'
import {
    DeviceDetail,
    DeviceDetailKey,
    DeviceInfo,
    getDeviceDetailLabel,
} from '@/models/DeviceInfo.ts'

describe('getDeviceDetailLabel', () => {
    // A key without a case in the switch shows as the raw key, and a case
    // whose locale entry is missing shows as the key path. Neither is a label.
    it('has a translated label for every detail key', () => {
        const keys = Object.values(DeviceDetailKey)
        expect(keys.length).toBeGreaterThan(10)
        for (const key of keys) {
            const label = getDeviceDetailLabel(key)
            expect(label, key).not.toBe(key)
            expect(label, key).not.toContain('models.deviceDetail')
        }
    })

    // A newer daemon can send a kind this client was not built with.
    it('shows an unknown key as it is', () => {
        expect(getDeviceDetailLabel('RADIO_BAND' as DeviceDetailKey)).toBe('RADIO_BAND')
    })
})

describe('DeviceInfo details', () => {
    const info = (plain: object): DeviceInfo =>
        plainToInstance(DeviceInfo, { channels: {}, temps: {}, driver_info: {}, ...plain })

    it('reads the details the daemon sends, in order', () => {
        const details = info({
            details: [
                { key: 'MANUFACTURER', value: 'Aqua Computer GmbH & Co. KG' },
                { key: 'FIRMWARE_VERSION', value: '1.A67' },
            ],
        }).details

        expect(details).toHaveLength(2)
        expect(details[0]).toBeInstanceOf(DeviceDetail)
        expect(details[0].key).toBe(DeviceDetailKey.MANUFACTURER)
        expect(details[1].value).toBe('1.A67')
    })

    // The daemon leaves the field out when it has nothing to add, and an
    // older daemon never sends it.
    it('has no details when the daemon sends none', () => {
        expect(info({}).details).toEqual([])
    })
})

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import { createMemoryHistory, createRouter } from 'vue-router'
import { isSameTarget } from '../routeActive.ts'

const at = (name: string, params: Record<string, string> = {}) => ({ name, params })

describe('isSameTarget', () => {
    it('matches the same record and params', () => {
        const target = at('cooling-channel', { deviceUID: 'dev-1', channelName: 'fan1' })
        expect(isSameTarget(target, target)).toBe(true)
    })

    // Two channels on one device share a route record and differ only in a
    // param, which a name-only check would get wrong.
    it('separates rows that differ only by a param', () => {
        expect(
            isSameTarget(
                at('cooling-channel', { deviceUID: 'dev-1', channelName: 'fan1' }),
                at('cooling-channel', { deviceUID: 'dev-1', channelName: 'fan2' }),
            ),
        ).toBe(false)
        expect(
            isSameTarget(
                at('cooling-channel', { deviceUID: 'dev-1', channelName: 'fan1' }),
                at('cooling-channel', { deviceUID: 'dev-2', channelName: 'fan1' }),
            ),
        ).toBe(false)
    })

    it('rejects a different route record', () => {
        expect(
            isSameTarget(
                at('monitoring-sensor', { deviceUID: 'dev-1', channelName: 'fan1' }),
                at('cooling-channel', { deviceUID: 'dev-1', channelName: 'fan1' }),
            ),
        ).toBe(false)
    })

    // A row with no route must stay unhighlighted rather than match the first
    // nameless page.
    it('rejects a target with no name', () => {
        expect(isSameTarget(at('cooling-channel'), { params: {} })).toBe(false)
        expect(isSameTarget(at('cooling-channel'), { name: null, params: {} })).toBe(false)
    })

    // As vue-router's exact-active does, so a row keeps its highlight when a
    // page writes state into the query.
    it('ignores query, matching exact-active semantics', () => {
        const router = createRouter({
            history: createMemoryHistory(),
            routes: [{ path: '/sensor/:deviceUID', name: 'monitoring-sensor', component: {} }],
        })
        const current = router.resolve('/sensor/dev-1?tab=2')
        const target = router.resolve('/sensor/dev-1')
        expect(current.query).not.toEqual(target.query)
        expect(isSameTarget(current, target)).toBe(true)
    })

    // A route resolve can hand params back as numbers, while rows build them
    // from strings.
    it('compares params by value, not type', () => {
        expect(
            isSameTarget(
                { name: 'plugin-page', params: { pluginId: '3' } },
                { name: 'plugin-page', params: { pluginId: 3 as unknown as string } },
            ),
        ).toBe(true)
    })
})

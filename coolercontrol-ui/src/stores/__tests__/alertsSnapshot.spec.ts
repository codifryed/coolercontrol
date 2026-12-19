// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { mount } from '@vue/test-utils'
import { plainToInstance } from 'class-transformer'
import { createPinia } from 'pinia'
import { defineComponent, h } from 'vue'
import { createI18n } from 'vue-i18n'
import { AlertsDTO, AlertState } from '@/models/Alert.ts'
import { useSettingsStore } from '../SettingsStore.ts'

// The router pulls in every page of the app, which the store does not need here.
vi.mock('@/router', () => ({ default: {} }))

/** The `alerts` SSE payload, shaped as the daemon sends it. */
const snapshot = (states: Record<string, AlertState>): AlertsDTO =>
    plainToInstance(AlertsDTO, {
        alerts: Object.entries(states).map(([uid, state]) => ({
            uid,
            name: `Alert ${uid}`,
            channel_sources: [],
            min: 0,
            max: 100,
            warmup_duration: 0,
            enabled: true,
            state,
        })),
        logs: Object.entries(states).map(([uid, state]) => ({
            uid,
            name: `Alert ${uid}`,
            state,
            message: 'changed',
            timestamp: '2026-12-19T12:00:00+01:00',
        })),
    })

describe('alerts snapshot', () => {
    const cleanups: Array<() => void> = []

    /** Runs in a component setup, as the pages do: the store needs one. */
    const settingsStore = (): ReturnType<typeof useSettingsStore> => {
        let store!: ReturnType<typeof useSettingsStore>
        const Host = defineComponent({
            setup() {
                store = useSettingsStore()
                return () => h('div')
            },
        })
        const i18n = createI18n({ legacy: false, locale: 'en', missingWarn: false })
        const host = mount(Host, { global: { plugins: [createPinia(), i18n] } })
        cleanups.push(() => host.unmount())
        return store
    }

    afterEach(() => {
        for (const cleanup of cleanups.splice(0)) cleanup()
        vi.restoreAllMocks()
    })

    // A snapshot overrides states from changes the client missed.
    it('clears an alert the client still showed as Active', () => {
        const store = settingsStore()
        store.applyAlertsSnapshot(
            snapshot({ a: AlertState.Active, b: AlertState.Active, c: AlertState.Error }),
        )
        expect(store.anyActiveUnsilencedAlert).toBe(true)

        store.applyAlertsSnapshot(
            snapshot({ a: AlertState.Inactive, b: AlertState.Active, c: AlertState.Inactive }),
        )

        expect(store.alertsActive).toEqual(['b'])
        expect(store.alertsError).toEqual([])
        expect(store.alerts.map((alert) => [alert.uid, alert.state])).toEqual([
            ['a', AlertState.Inactive],
            ['b', AlertState.Active],
            ['c', AlertState.Inactive],
        ])
        expect(store.alertsNeedingAttention.map((alert) => alert.uid)).toEqual(['b'])
    })

    it('replaces the alert log rather than appending to it', () => {
        const store = settingsStore()
        store.applyAlertsSnapshot(snapshot({ a: AlertState.Active }))

        store.applyAlertsSnapshot(snapshot({ a: AlertState.Inactive, b: AlertState.Error }))

        expect(store.alertLogs.map((log) => [log.uid, log.state])).toEqual([
            ['a', AlertState.Inactive],
            ['b', AlertState.Error],
        ])
        expect(store.alertsError).toEqual(['b'])
    })
})

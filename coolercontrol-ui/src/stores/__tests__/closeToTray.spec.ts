// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { mount } from '@vue/test-utils'
import { createPinia } from 'pinia'
import { defineComponent, h, nextTick } from 'vue'
import { createI18n } from 'vue-i18n'
import DaemonClient from '../DaemonClient.ts'
import { useSettingsStore } from '../SettingsStore.ts'

// The router pulls in every page of the app, which the store does not need here.
vi.mock('@/router', () => ({ default: {} }))

describe('close to tray', () => {
    const cleanups: Array<() => void> = []

    /** Runs in a component setup, as App.vue does: the store needs one. */
    const settingsStore = (): ReturnType<typeof useSettingsStore> => {
        let store!: ReturnType<typeof useSettingsStore>
        const Host = defineComponent({
            setup() {
                store = useSettingsStore()
                return () => h('div')
            },
        })
        const i18n = createI18n({ legacy: false, locale: 'en', missingWarn: false })
        const host = mount(Host, {
            global: { plugins: [createPinia(), i18n], provide: { emitter: { emit: () => {} } } },
        })
        cleanups.push(() => host.unmount())
        return store
    }

    /** The desktop app's bridge, with the setting off. */
    const desktopApp = () => {
        const ipc = {
            getStartInTray: async () => false,
            getStartupDelay: async () => 0,
            getCloseToTray: async () => false,
            getZoomFactor: async () => 1,
            setModes: vi.fn(),
            setStartInTray: vi.fn(),
            setStartupDelay: vi.fn(),
            setCloseToTray: vi.fn(),
            setZoomFactor: vi.fn(),
        }
        vi.stubGlobal('ipc', ipc)
        vi.stubGlobal('matchMedia', () => ({ matches: false }))
        return ipc
    }

    const withoutDaemon = () => {
        vi.spyOn(console, 'error').mockImplementation(() => {})
        vi.spyOn(DaemonClient.prototype as any, 'getClient').mockReturnValue({
            get: () => Promise.reject(new Error('no daemon')),
        })
        // The store refuses to start without the default entries.
        vi.spyOn(DaemonClient.prototype, 'loadFunctions').mockResolvedValue({
            functions: [{ uid: '0' }],
        } as any)
        vi.spyOn(DaemonClient.prototype, 'loadProfiles').mockResolvedValue({
            profiles: [{ uid: '0' }],
        } as any)
        vi.spyOn(DaemonClient.prototype, 'saveUISettings').mockResolvedValue(undefined as any)
    }

    afterEach(() => {
        for (const cleanup of cleanups.splice(0)) cleanup()
        vi.useRealTimers()
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
    })

    it('keeps the answer to the close prompt when other settings are saved', async () => {
        withoutDaemon()
        let answered!: (closeToTray: boolean) => void
        const ipc = Object.assign(desktopApp(), {
            closeToTrayChanged: { connect: (slot: typeof answered) => (answered = slot) },
        })
        const store = settingsStore()
        await store.initializeSettings([].values())
        vi.useFakeTimers()

        answered(true)
        store.time24 = !store.time24
        await nextTick()
        await vi.advanceTimersByTimeAsync(1000)

        expect(ipc.setCloseToTray.mock.calls).toEqual([[true]])
    })

    it('loads the settings of an app without the signal', async () => {
        withoutDaemon()
        desktopApp().getStartupDelay = async () => 5
        const store = settingsStore()
        await store.initializeSettings([].values())
        expect(store.desktopStartupDelay).toBe(5)
        expect(console.error).not.toHaveBeenCalledWith(
            'Failed to get desktop setting: ',
            expect.anything(),
        )
    })
})

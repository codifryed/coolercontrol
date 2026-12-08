// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Each object URL pins a Blob of the whole log until it is revoked, and the Qt app keeps one
// document for its whole life. So the page holds at most one, whatever the daemon logs.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { defineComponent, h, nextTick, reactive } from 'vue'
import { mount } from '@vue/test-utils'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'
import LogsPage from '@/shell/home/LogsPage.vue'

const state = vi.hoisted(() => ({
    deviceStore: undefined as unknown as { logLines: Array<{ raw: string; html: string }> },
}))

vi.mock('vue-router', () => ({ useRoute: () => ({ query: {} }) }))
vi.mock('@/shell/toast', () => ({ useToast: () => ({ add: () => {} }) }))
vi.mock('@/stores/DeviceStore.ts', () => ({ useDeviceStore: () => state.deviceStore }))
vi.mock('@/stores/DaemonState.ts', () => ({
    DaemonStatus: { OK: 'Ok' },
    useDaemonState: () => ({
        status: 'Ok',
        debugLogging: false,
        healthCheck: { current_timestamp: '', details: { uptime: '', log_to_journal: false } },
        acknowledgeLogIssues: () => {},
    }),
}))

const i18n = createI18n({ legacy: false, locale: 'en', messages: { en } })
const passThrough = defineComponent({
    setup:
        (_, { slots }) =>
        () =>
            h('span', slots.default?.()),
})

const live = new Set<string>()
let created = 0

const line = (raw: string) => ({ raw, html: raw })

beforeEach(() => {
    live.clear()
    created = 0
    state.deviceStore = reactive({ logLines: [line('first')] })
    URL.createObjectURL = vi.fn(() => {
        const url = `blob:log-${created++}`
        live.add(url)
        return url
    })
    URL.revokeObjectURL = vi.fn((url: string) => {
        live.delete(url)
    })
})

afterEach(() => {
    vi.restoreAllMocks()
})

describe('LogsPage download link', () => {
    it('holds at most one log Blob URL and releases it on unmount', async () => {
        const wrapper = mount(LogsPage, {
            global: {
                plugins: [i18n],
                stubs: { UiButton: passThrough, UiToggleGroup: passThrough, SvgIcon: true },
            },
        })
        const download = wrapper.find('a[download]')

        state.deviceStore.logLines = [line('first'), line('second')]
        await nextTick()
        state.deviceStore.logLines = [line('first'), line('second'), line('third')]
        await nextTick()
        expect(live.size).toBeLessThanOrEqual(1)

        await download.trigger('click')
        await download.trigger('click')
        expect(live.size).toBeLessThanOrEqual(1)
        expect(created).toBeGreaterThan(0)

        wrapper.unmount()
        expect(live.size).toBe(0)
    })

    it('builds one Blob per log state across the events of one press', async () => {
        const wrapper = mount(LogsPage, {
            global: {
                plugins: [i18n],
                stubs: { UiButton: passThrough, UiToggleGroup: passThrough, SvgIcon: true },
            },
        })
        const download = wrapper.find('a[download]')

        await download.trigger('pointerdown')
        await download.trigger('click')
        expect(created).toBe(1)
        expect(download.attributes('href')).toBe('blob:log-0')

        state.deviceStore.logLines = [line('first'), line('second')]
        await nextTick()
        await download.trigger('click')
        expect(created).toBe(2)
        expect(download.attributes('href')).toBe('blob:log-1')
        expect(live.size).toBe(1)
        wrapper.unmount()
    })

    it.each(['pointerdown', 'contextmenu'])(
        'points the link at the log on %s, before any click',
        async (event) => {
            const wrapper = mount(LogsPage, {
                global: {
                    plugins: [i18n],
                    stubs: { UiButton: passThrough, UiToggleGroup: passThrough, SvgIcon: true },
                },
            })
            const download = wrapper.find('a[download]')

            await download.trigger(event)

            expect(download.attributes('href')).toMatch(/^blob:log-/)
            expect(live.size).toBe(1)
            wrapper.unmount()
        },
    )
})

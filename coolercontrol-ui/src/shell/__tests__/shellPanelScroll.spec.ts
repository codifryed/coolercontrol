// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The app loads reflect-metadata via an injected script, tests must import it themselves.
import 'reflect-metadata'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils'
import { createMemoryHistory, createRouter, type Router } from 'vue-router'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'

// Section panels pull in stores; only the shared scroll area matters here.
const panelStub = vi.hoisted(() => ({ render: () => null }))
vi.mock('@/shell/home/HomePanel.vue', () => ({ default: panelStub }))
vi.mock('@/shell/cooling/CoolingPanel.vue', () => ({ default: panelStub }))
vi.mock('@/shell/monitoring/MonitoringPanel.vue', () => ({ default: panelStub }))
vi.mock('@/shell/devices/DevicesPanel.vue', () => ({ default: panelStub }))
vi.mock('@/shell/plugins/PluginsPanel.vue', () => ({ default: panelStub }))
vi.mock('@/shell/settings/SettingsPanel.vue', () => ({ default: panelStub }))

const i18n = createI18n({ legacy: false, locale: 'en', messages: { en } })
const page = { render: () => null }

let router: Router
let wrapper: VueWrapper

// jsdom does no layout, so scrollTop is a plain stored number: what the panel
// writes is exactly what it reads back, and the reveal never moves anything.
const viewport = (): HTMLElement =>
    wrapper.get('[data-reka-scroll-area-viewport]').element as HTMLElement

const go = async (path: string): Promise<void> => {
    await router.push(path)
    await flushPromises()
}

beforeEach(async () => {
    router = createRouter({
        history: createMemoryHistory(),
        routes: [
            { path: '/cooling', component: page, meta: { section: 'cooling' } },
            {
                path: '/cooling/:deviceUID/:channelName',
                component: page,
                meta: { section: 'cooling' },
            },
            { path: '/monitoring', component: page, meta: { section: 'monitoring' } },
            { path: '/devices', component: page, meta: { section: 'devices' } },
            { path: '/elsewhere', component: page },
        ],
    })
    await router.push('/cooling')
    await router.isReady()
    const { default: ShellPanel } = await import('@/shell/ShellPanel.vue')
    wrapper = mount(ShellPanel, { global: { plugins: [router, i18n] } })
    await flushPromises()
})

afterEach(() => wrapper.unmount())

describe('ShellPanel scroll position', () => {
    it('opens a section not visited before at the top', async () => {
        viewport().scrollTop = 300
        await go('/monitoring')
        expect(viewport().scrollTop).toBe(0)
    })

    it('restores each section to where it was left', async () => {
        viewport().scrollTop = 300
        await go('/monitoring')
        viewport().scrollTop = 120
        await go('/devices')
        viewport().scrollTop = 40

        await go('/cooling')
        expect(viewport().scrollTop).toBe(300)
        await go('/monitoring')
        expect(viewport().scrollTop).toBe(120)
        await go('/devices')
        expect(viewport().scrollTop).toBe(40)
    })

    it('leaves the panel alone when navigating within a section', async () => {
        viewport().scrollTop = 300
        const write = vi.spyOn(viewport(), 'scrollTop', 'set')
        await go('/cooling/dev-1/fan1')
        expect(write).not.toHaveBeenCalled()
        expect(viewport().scrollTop).toBe(300)
    })

    it('keeps the offset across a page that belongs to no section', async () => {
        viewport().scrollTop = 300
        await go('/elsewhere')
        await go('/cooling')
        expect(viewport().scrollTop).toBe(300)
    })
})

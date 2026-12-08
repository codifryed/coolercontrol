// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// A plugin config save reports one outcome: a refused save must not also claim success.

import { beforeEach, describe, expect, it, vi } from 'vitest'
import { defineComponent, h, markRaw } from 'vue'
import { mount } from '@vue/test-utils'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'
import { ErrorResponse } from '@/models/ErrorResponse.ts'
import { usePluginIframe } from '@/composables/usePluginIframe.ts'

const state = vi.hoisted(() => ({
    saveResult: undefined as unknown,
    toasts: [] as Array<{ severity: string }>,
}))

vi.mock('@/shell/toast', () => ({
    useToast: () => ({ add: (toast: { severity: string }) => state.toasts.push(toast) }),
}))
vi.mock('@/shell/confirm', () => ({ useConfirm: () => ({ require: () => {} }) }))
vi.mock('@/composables/usePluginLinks.ts', () => ({
    usePluginLinks: () => ({ requestLink: () => {} }),
    frameClickOf: () => undefined,
}))
vi.mock('@/stores/SettingsStore.ts', () => ({ useSettingsStore: () => ({}) }))
vi.mock('@/stores/DeviceStore.ts', () => ({
    useDeviceStore: () => ({
        daemonClient: {
            daemonURL: 'http://localhost:11987/',
            savePluginConfig: async (): Promise<unknown> => state.saveResult,
        },
    }),
}))

const i18n = createI18n({ legacy: false, locale: 'en', messages: { en } })

type Handler = (event: unknown) => Promise<void>

// jsdom marks dispatched events untrusted, so the test calls the registered handler directly.
function mountPlugin(): { handler: Handler; posted: unknown[] } {
    const posted: unknown[] = []
    const frameWindow = { postMessage: (message: unknown) => posted.push(message) }
    let handler!: Handler
    const addEventListener = vi
        .spyOn(window, 'addEventListener')
        .mockImplementation((type: string, listener: unknown) => {
            if (type === 'message') handler = listener as Handler
        })
    mount(
        defineComponent({
            setup() {
                const { iframeRef } = usePluginIframe('plugin', 'full_page')
                // Raw, as a real element is: a reactive proxy would fail the source check.
                iframeRef.value = markRaw({
                    contentWindow: frameWindow,
                }) as unknown as HTMLIFrameElement
                return () => h('div')
            },
        }),
        { global: { plugins: [i18n] } },
    )
    addEventListener.mockRestore()
    const send: Handler = (data) =>
        handler({ isTrusted: true, origin: 'null', source: frameWindow, data })
    return { handler: send, posted }
}

beforeEach(() => {
    state.saveResult = undefined
    state.toasts = []
})

describe('usePluginIframe saveConfig', () => {
    it('shows only the error toast when the save is refused', async () => {
        state.saveResult = new ErrorResponse('refused')
        const { handler, posted } = mountPlugin()

        await handler({ type: 'saveConfig', body: { key: 'value' } })

        expect(state.toasts.map((toast) => toast.severity)).toEqual(['error'])
        expect(posted).toEqual([{ type: 'configSaved', body: null }])
    })

    it('shows the success toast when the save goes through', async () => {
        const { handler, posted } = mountPlugin()

        await handler({ type: 'saveConfig', body: { key: 'value' } })

        expect(state.toasts.map((toast) => toast.severity)).toEqual(['success'])
        expect(posted).toEqual([{ type: 'configSaved', body: { key: 'value' } }])
    })
})

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { nextTick } from 'vue'
import { config, shallowMount } from '@vue/test-utils'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'
import { LightingMode } from '@/models/LightingMode.ts'
import CCColorPicker from '@/components/CCColorPicker.vue'
import LightingView from '@/views/LightingView.vue'

const UID = 'device-uid'
const CHANNEL = 'led1'

const state = vi.hoisted(() => ({
    leaveGuard: undefined as undefined | (() => boolean | Promise<boolean>),
    confirms: 0,
}))

vi.mock('vue-router', () => ({
    onBeforeRouteLeave: (guard: () => boolean | Promise<boolean>) => (state.leaveGuard = guard),
    onBeforeRouteUpdate: () => {},
}))
vi.mock('@/shell/confirm', () => ({
    useConfirm: () => ({ require: () => state.confirms++ }),
}))
vi.mock('@/stores/DeviceStore', () => ({
    useDeviceStore: () => ({
        allDevices: () => [
            {
                uid: UID,
                info: {
                    channels: new Map([
                        [
                            CHANNEL,
                            {
                                lighting_modes: [
                                    new LightingMode('fixed', 'Fixed', 1, 1, false, false),
                                ],
                            },
                        ],
                    ]),
                    lighting_speeds: [],
                },
            },
        ],
        toTitleCase: (text: string) => text,
        getREMSize: (rem: number) => rem * 16,
    }),
}))
vi.mock('@/stores/SettingsStore', () => ({
    useSettingsStore: () => ({
        allUIDeviceSettings: new Map(),
        allDaemonDeviceSettings: new Map([
            [
                UID,
                {
                    settings: new Map([
                        [CHANNEL, { lighting: { mode: 'fixed', colors: [[255, 0, 0]] } }],
                    ]),
                },
            ],
        ]),
        defaultChannelLabel: () => CHANNEL,
    }),
}))

const i18n = createI18n({ legacy: false, locale: 'en', messages: { en } })

// The color pickers sit inside the stubbed scroll area.
beforeEach(() => (config.global.renderStubDefaultSlot = true))
afterEach(() => (config.global.renderStubDefaultSlot = false))

describe('LightingView unsaved changes', () => {
    it('asks before leaving after only a color changed', async () => {
        const wrapper = shallowMount(LightingView, {
            props: { deviceUID: UID, channelName: CHANNEL },
            global: {
                plugins: [i18n],
                provide: { emitter: { emit: () => {} } },
                directives: { tooltip: {} },
            },
        })
        await nextTick()
        expect(await state.leaveGuard!()).toBe(true)

        wrapper.findComponent(CCColorPicker).vm.$emit('update:modelValue', 'rgb(0, 0, 255)')
        await nextTick()

        void state.leaveGuard!()
        expect(state.confirms).toBe(1)
        wrapper.unmount()
    })
})

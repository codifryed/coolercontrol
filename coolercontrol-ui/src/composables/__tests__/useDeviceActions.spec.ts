// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { defineComponent, h } from 'vue'
import { mount } from '@vue/test-utils'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'
import { CoolerControlDeviceSettingsDTO } from '@/models/CCSettings.ts'
import type { FanControlToggle } from '@/models/DeviceInfo.ts'
import { ErrorResponse } from '@/models/ErrorResponse.ts'
import { useDeviceActions } from '@/composables/useDeviceActions.ts'

const UID = 'cpu-uid'
const MAC_UID = 'mac-uid'
const THINKPAD_UID = 'thinkpad-uid'
const state = vi.hoisted(() => ({
    accepts: true,
    saveResult: true as unknown,
    saved: [] as Array<boolean>,
    shutdowns: 0,
    settings: new Map<string, unknown>(),
    confirms: 0,
    toggleResult: undefined as unknown,
    toggleRequests: [] as Array<[string, boolean]>,
    confirmMessage: '',
    toasts: [] as Array<{ severity: string; detail: string }>,
    liveDevices: [] as Array<unknown>,
    settingsReloads: [] as Array<string>,
    settingsStore: {
        fanControlToggles: new Map<string, FanControlToggle>(),
        loadDaemonDeviceSettings: async (_deviceUID: string): Promise<void> => {},
        ccDeviceSettings: undefined as unknown,
    },
}))

vi.mock('@/shell/confirm', () => ({
    useConfirm: () => ({
        require: (options: { message: string; accept: () => unknown; reject?: () => void }) => {
            state.confirms++
            state.confirmMessage = options.message
            return state.accepts ? options.accept() : options.reject?.()
        },
    }),
}))
vi.mock('@/shell/toast', () => ({
    useToast: () => ({
        add: (toast: { severity: string; detail: string }) => state.toasts.push(toast),
    }),
}))
vi.mock('@/stores/DeviceStore.ts', () => ({
    useDeviceStore: () => ({
        daemonClient: {
            saveCCDeviceSettings: async (
                _uid: string,
                setting: CoolerControlDeviceSettingsDTO,
            ): Promise<unknown> => {
                state.saved.push(setting.extensions.per_thread_freq)
                return state.saveResult
            },
            setFanControlToggle: async (deviceUID: string, enable: boolean): Promise<unknown> => {
                state.toggleRequests.push([deviceUID, enable])
                return state.toggleResult
            },
            requestDevices: async (): Promise<unknown> => ({ devices: state.liveDevices }),
            shutdownDaemon: async (): Promise<void> => {
                state.shutdowns++
            },
        },
        waitAndReload: async (): Promise<void> => {},
    }),
}))
vi.mock('@/stores/SettingsStore.ts', () => ({
    useSettingsStore: () => state.settingsStore,
}))

const i18n = createI18n({ legacy: false, locale: 'en', messages: { en } })

// The composable reads stores, so it only runs inside a component setup.
function deviceActions(): ReturnType<typeof useDeviceActions> {
    let captured!: ReturnType<typeof useDeviceActions>
    mount(
        defineComponent({
            setup() {
                captured = useDeviceActions()
                return () => h('div')
            },
        }),
        { global: { plugins: [i18n] } },
    )
    return captured
}

function storedSetting(): CoolerControlDeviceSettingsDTO {
    return state.settings.get(UID) as CoolerControlDeviceSettingsDTO
}

const fanControlToggle = (module: string, needs_daemon_restart: boolean): FanControlToggle => ({
    module,
    is_on: false,
    needs_daemon_restart,
})

const settle = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 0))

beforeEach(() => {
    state.accepts = true
    state.saveResult = true
    state.saved = []
    state.shutdowns = 0
    state.settings = new Map([[UID, new CoolerControlDeviceSettingsDTO(UID, 'CPU')]])
    state.confirms = 0
    state.toggleResult = undefined
    state.toggleRequests = []
    state.toasts = []
    state.confirmMessage = ''
    state.liveDevices = []
    state.settingsReloads = []
    state.settingsStore = {
        fanControlToggles: new Map([
            [MAC_UID, fanControlToggle('macsmc_hwmon', true)],
            [THINKPAD_UID, fanControlToggle('thinkpad_acpi', false)],
        ]),
        loadDaemonDeviceSettings: async (deviceUID: string): Promise<void> => {
            state.settingsReloads.push(deviceUID)
        },
        ccDeviceSettings: state.settings,
    }
})

describe('setPerThreadFreq', () => {
    it('saves the new value and restarts the daemon', async () => {
        const onReject = vi.fn()

        deviceActions().setPerThreadFreq(UID, true, onReject)
        await settle()

        expect(state.saved).toEqual([true])
        expect(storedSetting().extensions.per_thread_freq).toBe(true)
        expect(state.shutdowns).toBe(1)
        expect(onReject).not.toHaveBeenCalled()
    })

    it('puts the stored value back when the daemon refuses the save', async () => {
        state.saveResult = new ErrorResponse('refused')
        const onReject = vi.fn()

        deviceActions().setPerThreadFreq(UID, true, onReject)
        await settle()

        expect(state.saved).toEqual([true])
        expect(storedSetting().extensions.per_thread_freq).toBe(false)
        expect(state.shutdowns).toBe(0)
        expect(onReject).toHaveBeenCalledOnce()
    })

    it('saves nothing when the restart is declined', async () => {
        state.accepts = false
        const onReject = vi.fn()

        deviceActions().setPerThreadFreq(UID, true, onReject)
        await settle()

        expect(state.saved).toEqual([])
        expect(storedSetting().extensions.per_thread_freq).toBe(false)
        expect(onReject).toHaveBeenCalledOnce()
    })
})

describe('switchToHwmon', () => {
    it('re-enables the device when the daemon refuses the save', async () => {
        state.saveResult = new ErrorResponse('refused')
        const onReject = vi.fn()

        deviceActions().switchToHwmon(UID, onReject)
        await settle()

        expect(storedSetting().disable).toBe(false)
        expect(state.shutdowns).toBe(0)
        expect(onReject).toHaveBeenCalledOnce()
    })
})

describe('setFanControlToggle on a Mac', () => {
    it.each([true, false])('applies %s after a confirmation and restarts', async (enable) => {
        deviceActions().setFanControlToggle(MAC_UID, enable)
        await settle()

        expect(state.confirms).toBe(1)
        expect(state.toggleRequests).toEqual([[MAC_UID, enable]])
        expect(state.shutdowns).toBe(1)
    })

    it('shows the daemon error and does not restart when the change is refused', async () => {
        state.toggleResult = new ErrorResponse('fan 1 could not be handed back')

        deviceActions().setFanControlToggle(MAC_UID, false)
        await settle()

        expect(state.toasts).toMatchObject([
            { severity: 'error', detail: 'fan 1 could not be handed back' },
        ])
        expect(state.shutdowns).toBe(0)
    })

    it('requests nothing when the dialog is declined', async () => {
        state.accepts = false

        deviceActions().setFanControlToggle(MAC_UID, true)
        await settle()

        expect(state.toggleRequests).toEqual([])
        expect(state.shutdowns).toBe(0)
    })
})

describe('setFanControlToggle on a ThinkPad', () => {
    it('applies at once, without a dialog or a restart', async () => {
        deviceActions().setFanControlToggle(THINKPAD_UID, true)
        await settle()

        expect(state.confirms).toBe(0)
        expect(state.toggleRequests).toEqual([[THINKPAD_UID, true]])
        expect(state.settingsStore.fanControlToggles.get(THINKPAD_UID)!.is_on).toBe(true)
        expect(state.toasts).toMatchObject([{ severity: 'success' }])
        expect(state.shutdowns).toBe(0)
    })

    it('reads the fan settings again, which turning it off removes', async () => {
        deviceActions().setFanControlToggle(THINKPAD_UID, false)
        await settle()

        expect(state.settingsReloads).toEqual([THINKPAD_UID])
    })

    it('keeps the live value and shows the error when the change is refused', async () => {
        state.toggleResult = new ErrorResponse('refused')

        deviceActions().setFanControlToggle(THINKPAD_UID, true)
        await settle()

        expect(state.settingsStore.fanControlToggles.get(THINKPAD_UID)!.is_on).toBe(false)
        expect(state.toasts).toMatchObject([{ severity: 'error', detail: 'refused' }])
    })
})

describe('setFanControlToggle on a driver without texts of its own', () => {
    it('asks with the general restart text', async () => {
        state.settingsStore.fanControlToggles.set(UID, fanControlToggle('other_laptop', true))

        deviceActions().setFanControlToggle(UID, true)
        await settle()

        expect(state.confirmMessage).toBe(en.layout.settings.applySettingAndRestart)
        expect(state.toggleRequests).toEqual([[UID, true]])
        expect(state.shutdowns).toBe(1)
    })
})

describe('setFanControlToggle after a change that failed part way', () => {
    it.each([MAC_UID, THINKPAD_UID])('reads the live value of %s again', async (deviceUID) => {
        state.toggleResult = new ErrorResponse('is on, but the change is not complete')
        const live = { ...state.settingsStore.fanControlToggles.get(deviceUID)!, is_on: true }
        state.liveDevices = [
            { uid: 'without-info' },
            { uid: deviceUID, info: { fan_control_toggle: live } },
            { uid: UID, info: { fan_control_toggle: null } },
        ]

        deviceActions().setFanControlToggle(deviceUID, true)
        await settle()

        const toggles = [...state.settingsStore.fanControlToggles]
        expect(toggles.map(([uid, { is_on }]) => [uid, is_on])).toEqual([
            [MAC_UID, deviceUID === MAC_UID],
            [THINKPAD_UID, deviceUID === THINKPAD_UID],
        ])
        expect(state.settingsReloads).toEqual([deviceUID])
        expect(state.toasts).toMatchObject([{ severity: 'error' }])
        expect(state.shutdowns).toBe(0)
    })
})

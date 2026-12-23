// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { reactive } from 'vue'
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'
import { Device, DeviceType } from '@/models/Device.ts'
import { DeviceInfo, type FanControlToggle } from '@/models/DeviceInfo.ts'
import { ErrorResponse } from '@/models/ErrorResponse.ts'
import { currentConfirm } from '@/shell/confirm'
import DevicePage from '@/shell/devices/DevicePage.vue'
import { defaultStatsResponse } from '@/models/Stats.ts'
import { Status } from '@/models/Status.ts'

const UID = 'hwmon-uid'
const daemonClient = {
    getStats: async () => defaultStatsResponse(),
    setFanControlToggle: vi.fn(),
    requestDevices: vi.fn(),
    shutdownDaemon: vi.fn(),
}
let device: Device
const settingsStore = reactive({
    ccDeviceSettings: new Map(),
    allUIDeviceSettings: new Map(),
    ccSettings: { thinkpad_full_speed: false },
    fanControlToggles: new Map<string, FanControlToggle>(),
    loadDaemonDeviceSettings: async () => {},
    defaultDeviceName: () => 'device',
    channelUnit: () => '',
    menuOrder: [],
})

vi.mock('vue-router', () => ({ useRouter: () => ({ push: () => {} }) }))
vi.mock('@/stores/DeviceStore.ts', () => ({
    useDeviceStore: () => ({
        allDevices: () => [device],
        daemonClient,
        waitAndReload: async () => {},
    }),
}))
vi.mock('@/stores/SettingsStore.ts', () => ({ useSettingsStore: () => settingsStore }))
vi.mock('@/stores/ThemeColorsStore.ts', () => ({
    useThemeColorsStore: () => ({ themeColors: { text_color: '0 0 0' } }),
}))

const i18n = createI18n({ legacy: false, locale: 'en', messages: { en } })

const macToggle = (is_on: boolean): FanControlToggle => ({
    module: 'macsmc_hwmon',
    is_on,
    needs_daemon_restart: true,
})

function mountPage(fanControlToggle?: FanControlToggle): VueWrapper {
    settingsStore.fanControlToggles.clear()
    if (fanControlToggle != null) settingsStore.fanControlToggles.set(UID, fanControlToggle)
    const deviceInfo = Object.assign(new DeviceInfo(), { fan_control_toggle: fanControlToggle })
    device = new Device(UID, 'laptop', DeviceType.HWMON, 1, undefined, deviceInfo, [new Status('')])
    return mount(DevicePage, {
        props: { deviceUID: UID },
        global: {
            plugins: [i18n],
            stubs: { CCColorPicker: true, EntityTitleRename: true, HelpIcon: true },
        },
    })
}

const switchStates = (page: VueWrapper): Array<string | undefined> =>
    page.findAll('[role="switch"]').map((element) => element.attributes('aria-checked'))

beforeEach(() => {
    currentConfirm.value = null
    daemonClient.setFanControlToggle.mockReset().mockResolvedValue(undefined)
    daemonClient.requestDevices.mockReset().mockImplementation(async () => ({ devices: [device] }))
    daemonClient.shutdownDaemon.mockReset()
})

describe('DevicePage fan control toggle', () => {
    it('shows the live Mac option, off included, and nothing when it is absent', () => {
        expect(switchStates(mountPage(macToggle(true)))).toEqual(['true'])
        expect(switchStates(mountPage(macToggle(false)))).toEqual(['false'])
        expect(switchStates(mountPage())).toEqual([])
    })

    it('shows the toggle of a driver without texts of its own', () => {
        const page = mountPage({
            module: 'other_laptop',
            is_on: false,
            needs_daemon_restart: false,
        })

        expect(switchStates(page)).toEqual(['false'])
        expect(page.get('help-icon-stub').attributes('text')).toBe(
            en.components.deviceExtensionSettings.fanControlDesc,
        )
    })

    it('stays at the live value when the dialog is declined', async () => {
        const page = mountPage(macToggle(false))

        await page.get('[role="switch"]').trigger('click')
        currentConfirm.value!.reject?.()
        await flushPromises()

        expect(daemonClient.setFanControlToggle).not.toHaveBeenCalled()
        expect(switchStates(page)).toEqual(['false'])
    })

    it('stays at the live value when the daemon refuses, and can be tried again', async () => {
        daemonClient.setFanControlToggle.mockResolvedValue(new ErrorResponse('refused'))
        const page = mountPage(macToggle(true))

        for (const attempt of [1, 2]) {
            await page.get('[role="switch"]').trigger('click')
            currentConfirm.value!.accept?.()
            await flushPromises()

            expect(daemonClient.setFanControlToggle).toHaveBeenCalledTimes(attempt)
            expect(daemonClient.setFanControlToggle).toHaveBeenLastCalledWith(UID, false)
            expect(switchStates(page)).toEqual(['true'])
        }
        expect(daemonClient.shutdownDaemon).not.toHaveBeenCalled()
    })

    it('turns off an option that a failed change turned on', async () => {
        daemonClient.setFanControlToggle.mockResolvedValue(new ErrorResponse('not complete'))
        const page = mountPage(macToggle(false))
        const info = { fan_control_toggle: macToggle(true) }
        daemonClient.requestDevices.mockResolvedValue({ devices: [{ uid: UID, info }] })

        await page.get('[role="switch"]').trigger('click')
        currentConfirm.value!.accept?.()
        await flushPromises()
        expect(switchStates(page)).toEqual(['true'])

        await page.get('[role="switch"]').trigger('click')
        currentConfirm.value!.accept?.()
        await flushPromises()
        expect(daemonClient.setFanControlToggle).toHaveBeenLastCalledWith(UID, false)
    })

    it('moves the ThinkPad switch once the daemon has applied the change', async () => {
        const page = mountPage({
            module: 'thinkpad_acpi',
            is_on: false,
            needs_daemon_restart: false,
        })
        const [fanControl] = page.findAll('[role="switch"]')

        await fanControl.trigger('click')
        await flushPromises()

        expect(currentConfirm.value).toBeNull()
        expect(daemonClient.setFanControlToggle).toHaveBeenCalledWith(UID, true)
        expect(switchStates(page)).toEqual(['true', 'false'])
    })
})

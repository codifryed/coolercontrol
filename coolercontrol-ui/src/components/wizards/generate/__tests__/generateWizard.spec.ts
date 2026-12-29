// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { flushPromises, mount } from '@vue/test-utils'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { ref } from 'vue'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'

const waitAndReload = vi.fn()
const saveAssignment = vi.fn()
const generateProfiles = vi.fn()

const DEVICE = 'dev1'
const devices = [
    {
        uid: DEVICE,
        type: 'Hwmon',
        status: { temps: [] },
        info: {
            channels: new Map([['fan1', { speed_options: { fixed_enabled: true } }]]),
        },
    },
]

vi.mock('@/stores/DeviceStore.ts', () => ({
    useDeviceStore: () => ({
        allDevices: () => devices,
        getREMSize: () => 16,
        daemonClient: { generateProfiles },
        waitAndReload,
    }),
}))
vi.mock('@/stores/SettingsStore.ts', () => ({
    useSettingsStore: () => ({
        allUIDeviceSettings: new Map([[DEVICE, { name: 'Board', sensorsAndChannels: new Map() }]]),
        allDaemonDeviceSettings: new Map(),
        profiles: [{ uid: 'existing', name: 'Existing' }],
        functions: [],
        saveDaemonDeviceSettingProfile: saveAssignment,
    }),
}))

const { default: GenerateWizard } = await import('../GenerateWizard.vue')
const text = en.components.wizards.generate

// Every profile is reused, so nothing is listed as "will be created".
const reusedOnly = {
    profiles: [],
    functions: [],
    custom_sensors: [],
    assignments: [{ device_uid: DEVICE, channel_name: 'fan1', profile_uid: 'existing' }],
}

const mountPreview = async () => {
    const wrapper = mount(GenerateWizard, {
        global: {
            plugins: [createI18n({ legacy: false, locale: 'en', messages: { en } })],
            provide: { dialogRef: ref({ data: undefined, close: vi.fn() }) },
            stubs: {
                SvgIcon: true,
                UiScrollArea: { template: '<div><slot /></div>' },
                UiSelect: true,
                UiGroupedSelect: true,
                UiToggleGroup: true,
            },
        },
    })
    wrapper.findComponent({ name: 'UiSelect' }).vm.$emit('update:model-value', 'CpuCooler')
    await flushPromises()
    for (let i = 0; i < 3; i++) await clickForward(wrapper)
    return wrapper
}

const clickForward = async (wrapper: ReturnType<typeof mount>) => {
    await wrapper.findAll('button').at(-1)!.trigger('click')
    await flushPromises()
}

beforeEach(() => {
    vi.clearAllMocks()
    generateProfiles.mockResolvedValue(reusedOnly)
    saveAssignment.mockResolvedValue(true)
})

describe('auto-create tuning notice', () => {
    it('warns in the preview even when every profile is reused', async () => {
        const wrapper = await mountPreview()
        expect(wrapper.text()).toContain(text.startingPointNote)
    })

    it('stays on screen after creation and reloads only once the wizard closes', async () => {
        const wrapper = await mountPreview()
        await clickForward(wrapper)
        expect(saveAssignment).toHaveBeenCalledTimes(1)
        expect(wrapper.text()).toContain(text.created)
        expect(wrapper.text()).toContain(text.tuneTitle)
        expect(waitAndReload).not.toHaveBeenCalled()

        wrapper.unmount()
        await flushPromises()
        expect(waitAndReload).toHaveBeenCalledTimes(1)
    })

    it('reloads after the apply when the wizard was closed while it ran', async () => {
        let finishSaving = (_successful: boolean): void => {}
        saveAssignment.mockReturnValue(new Promise<boolean>((resolve) => (finishSaving = resolve)))
        const wrapper = await mountPreview()
        await clickForward(wrapper)
        wrapper.unmount()
        expect(waitAndReload).not.toHaveBeenCalled()

        finishSaving(true)
        await flushPromises()
        expect(waitAndReload).toHaveBeenCalledTimes(1)
    })

    it('names the fans whose assignment failed instead of claiming success', async () => {
        generateProfiles.mockResolvedValue({
            ...reusedOnly,
            assignments: ['fan1', 'fan2'].map((channel_name) => ({
                device_uid: DEVICE,
                channel_name,
                profile_uid: 'existing',
            })),
        })
        saveAssignment.mockResolvedValueOnce(true).mockResolvedValueOnce(false)
        const wrapper = await mountPreview()
        await clickForward(wrapper)
        expect(wrapper.text()).not.toContain(text.created)
        expect(wrapper.text()).toContain(en.common.toast.settingsError)
        expect(wrapper.text()).toContain('fan2')
        expect(wrapper.text()).not.toContain('fan1')
        expect(wrapper.text()).toContain(text.tuneTitle)

        wrapper.unmount()
        await flushPromises()
        expect(waitAndReload).toHaveBeenCalledTimes(1)
    })

    it('does not reload when nothing was created', async () => {
        const wrapper = await mountPreview()
        wrapper.unmount()
        await flushPromises()
        expect(waitAndReload).not.toHaveBeenCalled()
    })
})

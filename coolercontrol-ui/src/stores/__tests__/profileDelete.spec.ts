// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { mount } from '@vue/test-utils'
import { createPinia } from 'pinia'
import { defineComponent, h } from 'vue'
import { createI18n } from 'vue-i18n'
import { ErrorResponse } from '@/models/ErrorResponse.ts'
import { ModesDTO } from '@/models/Mode.ts'
import { Profile, ProfilesDTO, ProfileType } from '@/models/Profile.ts'
import { activeToasts, useToast } from '@/shell/toast'
import DaemonClient from '../DaemonClient.ts'
import { useSettingsStore } from '../SettingsStore.ts'

// The router pulls in every page of the app, which the store does not need here.
vi.mock('@/router', () => ({ default: {} }))

const profiles = (...uids: Array<string>): ProfilesDTO => {
    const dto = new ProfilesDTO()
    dto.profiles = uids.map((uid) => {
        const profile = new Profile(uid, ProfileType.Default)
        profile.uid = uid
        return profile
    })
    return dto
}

describe('profile delete', () => {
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
        useToast().removeAll()
        vi.restoreAllMocks()
    })

    it('shows why the daemon refused', async () => {
        const refusal = 'In use by an Overlay Profile. Please remove from the overlay profile first'
        vi.spyOn(DaemonClient.prototype, 'deleteProfile').mockResolvedValue(
            new ErrorResponse(refusal),
        )
        vi.spyOn(DaemonClient.prototype, 'loadProfiles').mockResolvedValue(profiles('0', 'p1'))
        vi.spyOn(DaemonClient.prototype, 'getModes').mockResolvedValue(new ModesDTO())
        const store = settingsStore()

        await store.deleteProfile('p1')

        expect(activeToasts.map((toast) => [toast.severity, toast.detail])).toEqual([
            ['error', refusal],
        ])
    })

    it('confirms and reloads the profiles once deleted', async () => {
        vi.spyOn(DaemonClient.prototype, 'deleteProfile').mockResolvedValue(undefined)
        vi.spyOn(DaemonClient.prototype, 'loadProfiles').mockResolvedValue(profiles('0'))
        vi.spyOn(DaemonClient.prototype, 'getModes').mockResolvedValue(new ModesDTO())
        const store = settingsStore()
        store.profiles = profiles('0', 'p1').profiles

        await store.deleteProfile('p1')

        expect(activeToasts.map((toast) => toast.severity)).toEqual(['success'])
        expect(store.profiles.map((profile) => profile.uid)).toEqual(['0'])
    })
})

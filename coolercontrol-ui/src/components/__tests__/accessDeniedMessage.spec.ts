// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import { mount } from '@vue/test-utils'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'
import AccessDeniedMessage from '@/components/AccessDeniedMessage.vue'

const i18n = createI18n({ legacy: false, locale: 'en', messages: { en } })

const REASON = '/etc/coolercontrol/.passwd cannot be read, so logins are refused.'

function mountWith(reason: string) {
    return mount(AccessDeniedMessage, {
        props: { reason },
        global: { plugins: [i18n], directives: { tooltip: {} } },
    })
}

describe('AccessDeniedMessage', () => {
    it('gives a refusal its reason and the reset commands instead of a password hint', () => {
        const wrapper = mountWith(REASON)

        expect(wrapper.text()).toContain(REASON)
        expect(wrapper.text()).not.toContain(en.views.error.accessDeniedMessage)
        expect(wrapper.findAll('code').map((code) => code.text())).toEqual([
            'sudo coolercontrold --reset-password',
            'sudo docker exec coolercontrold coolercontrold --reset-password',
            'sudo podman exec coolercontrold coolercontrold --reset-password',
        ])
        wrapper.unmount()
    })

    it('blames the password when there is no reason', () => {
        const wrapper = mountWith('')

        expect(wrapper.text()).toBe(en.views.error.accessDeniedMessage)
        expect(wrapper.findAll('code')).toHaveLength(0)
        wrapper.unmount()
    })
})

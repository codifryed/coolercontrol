// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { defineComponent, h, nextTick, reactive } from 'vue'
import { mount } from '@vue/test-utils'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'
import TagPopover from '@/shell/monitoring/TagPopover.vue'

const state = vi.hoisted(() => ({
    store: undefined as unknown as {
        tags: Map<string, { name: string; color: string }>
        created: string[]
        renamed: Array<[string, string]>
    },
}))

vi.mock('@/stores/SettingsStore.ts', () => ({
    useSettingsStore: () => ({
        get tags() {
            return state.store.tags
        },
        getChannelTags: () => [],
        createTag: (name: string) => state.store.created.push(name),
        assignTagToChannel: () => {},
        renameTag: (oldName: string, newName: string) =>
            state.store.renamed.push([oldName, newName]),
        updateTagColor: () => {},
        reorderTags: () => {},
    }),
}))
vi.mock('@/stores/ThemeColorsStore.ts', () => ({
    useThemeColorsStore: () => ({ rgbToHex: () => '#000000' }),
}))

const passThrough = defineComponent({
    setup:
        (_, { slots }) =>
        () =>
            h('div', slots.default?.()),
})
const i18n = createI18n({ legacy: false, locale: 'en', messages: { en } })

const mountPopover = () =>
    mount(TagPopover, {
        props: { deviceUID: 'device', channelName: 'fan1' },
        global: {
            plugins: [i18n],
            stubs: {
                PopoverRoot: passThrough,
                PopoverTrigger: true,
                PopoverPortal: passThrough,
                PopoverContent: passThrough,
                VueDraggable: passThrough,
                CCColorPicker: true,
                SvgIcon: true,
            },
            directives: { tooltip: {} },
        },
    })

beforeEach(() => {
    state.store = reactive({
        tags: new Map([
            ['gpu', { name: 'gpu', color: 'rgb(0, 0, 0)' }],
            ['case', { name: 'case', color: 'rgb(0, 0, 0)' }],
        ]),
        created: [],
        renamed: [],
    })
})

describe('TagPopover', () => {
    it('accepts a name of the full 15 characters from the button and Enter', async () => {
        const wrapper = mountPopover()
        const input = wrapper.find('input[placeholder="Tag name"]')
        const add = wrapper.findAll('button').at(-1)!

        await input.setValue('a'.repeat(15))
        expect(add.attributes('disabled')).toBeUndefined()
        await input.trigger('keydown', { key: 'Enter' })
        expect(state.store.created).toEqual(['a'.repeat(15)])
    })

    it('refuses a name past 15 characters from Enter too', async () => {
        const wrapper = mountPopover()
        const input = wrapper.find('input[placeholder="Tag name"]')

        await input.setValue('a'.repeat(16))
        await input.trigger('keydown', { key: 'Enter' })
        expect(state.store.created).toEqual([])
    })

    it('keeps editing and says why when renaming to a taken name', async () => {
        const wrapper = mountPopover()
        // Each tag row has toggle, edit and delete buttons; the first row is gpu.
        await wrapper.findAll('button')[1].trigger('click')
        await nextTick()
        const editInput = wrapper.find('input:not([placeholder])')

        await editInput.setValue('case')
        await editInput.trigger('keydown', { key: 'Enter' })

        expect(state.store.renamed).toEqual([])
        expect(wrapper.find('input:not([placeholder])').exists()).toBe(true)
        expect(wrapper.text()).toContain(en.components.menuTagAssign.nameTaken)

        await editInput.setValue('fans')
        expect(wrapper.text()).not.toContain(en.components.menuTagAssign.nameTaken)
        await editInput.trigger('keydown', { key: 'Enter' })
        expect(state.store.renamed).toEqual([['gpu', 'fans']])
    })
})

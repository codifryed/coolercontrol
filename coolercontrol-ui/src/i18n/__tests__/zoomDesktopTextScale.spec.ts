// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'
import zh from '@/i18n/locales/zh.ts'
import ja from '@/i18n/locales/ja.ts'
import zhTw from '@/i18n/locales/zh-tw.ts'
import ru from '@/i18n/locales/ru.ts'
import de from '@/i18n/locales/de.ts'
import fr from '@/i18n/locales/fr.ts'
import es from '@/i18n/locales/es.ts'
import ar from '@/i18n/locales/ar.ts'
import pt from '@/i18n/locales/pt.ts'
import hi from '@/i18n/locales/hi.ts'
import ko from '@/i18n/locales/ko.ts'

const messages = { en, zh, 'zh-tw': zhTw, ja, ru, de, fr, es, ar, pt, hi, ko }
const UNSPACED = new Set(['zh', 'zh-tw', 'ja'])

describe('zoom desktop text scale note', () => {
    it.each(Object.keys(messages))('joins the zoom description in %s', (locale) => {
        const i18n = createI18n({ legacy: false, locale, messages, missingWarn: false })
        const t = i18n.global.t
        const description = t('layout.settings.tooltips.zoom')
        const note = t('layout.settings.tooltips.zoomDesktopTextScale', {
            factor: 1.25,
            total: 125,
        })

        expect(note).not.toContain('@')
        expect(note).toContain('1.25')
        expect(note).toContain('125')
        expect(note.startsWith(description)).toBe(true)
        const separator = note.charAt(description.length)
        expect(separator === ' ').toBe(!UNSPACED.has(locale))
    })

    it('renders the english note', () => {
        const i18n = createI18n({ legacy: false, locale: 'en', messages })
        expect(
            i18n.global.t('layout.settings.tooltips.zoomDesktopTextScale', {
                factor: 1.25,
                total: 125,
            }),
        ).toBe(
            'Manually set the UI Zoom level. Multiplied by your desktop text size (×1.25): 125% in total.',
        )
    })
})

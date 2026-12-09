// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import en from '@/i18n/locales/en.ts'

const localeFiles = import.meta.glob('../locales/*.ts', { eager: true }) as Record<
    string,
    { default: any }
>

const LOCALE_COUNT = 12
const KEYS = [
    'components.wizards.generate.caseFans',
    'views.lighting.unsavedChanges',
    'views.lighting.unsavedChangesHeader',
    'views.lcd.selectImagesDirectory',
    'components.menuTagAssign.nameTaken',
]

const lookup = (root: any, key: string): unknown =>
    key.split('.').reduce((node: any, part) => node?.[part], root)

describe('view strings', () => {
    it('are translated in every locale', () => {
        const locales = Object.entries(localeFiles).filter(([path]) => !path.endsWith('.d.ts'))
        expect(locales).toHaveLength(LOCALE_COUNT)

        const untranslated: string[] = []
        for (const [path, module] of locales) {
            for (const key of KEYS) {
                const text = lookup(module.default, key)
                const english = path.endsWith('/en.ts')
                if (typeof text !== 'string' || (!english && text === lookup(en, key))) {
                    untranslated.push(`${path}: ${key}`)
                }
            }
        }
        expect(untranslated).toEqual([])
    })
})

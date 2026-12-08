// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import {
    INSTALLED_THEMES,
    installedTheme,
    surfaceHoverFor,
    THEME_CSS_VAR_NAMES,
    themeCssVars,
    type ThemeTokens,
} from '../themes.ts'

const HEX = /^#[0-9a-f]{6}$/

const channel = (c: number): number => {
    const s = c / 255
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4
}
const luminance = (hex: string): number =>
    0.2126 * channel(Number.parseInt(hex.slice(1, 3), 16)) +
    0.7152 * channel(Number.parseInt(hex.slice(3, 5), 16)) +
    0.0722 * channel(Number.parseInt(hex.slice(5, 7), 16))
const contrast = (a: string, b: string): number => {
    const la = luminance(a)
    const lb = luminance(b)
    return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05)
}

// WCAG's "clearly perceivable" line, the same bar used for large text and UI
// components. Full 4.5 body-text contrast is not reachable without distorting
// the upstream palettes, and the shipped dark theme's own error color sits at
// 4.15 against bg-two, so this is the honest floor to hold new themes to.
const MIN_CONTRAST = 3.0

const FOREGROUND_KEYS = [
    'success',
    'warning',
    'error',
    'info',
    'accent',
    'textColor',
    'textColorSecondary',
] as const satisfies readonly (keyof ThemeTokens)[]

describe('installed themes', () => {
    it('defines every token as a 6-digit hex color', () => {
        for (const theme of INSTALLED_THEMES) {
            for (const [key, value] of Object.entries(theme.tokens)) {
                expect(value, `${theme.id}.${key}`).toMatch(HEX)
            }
        }
    })

    // The id is what gets persisted as the theme mode.
    it('has unique ids', () => {
        const ids = INSTALLED_THEMES.map((theme) => theme.id)
        expect(new Set(ids).size).toBe(ids.length)
    })

    // Washed-out status colors once made warnings invisible on light backgrounds.
    it('keeps every foreground readable on both surfaces', () => {
        for (const theme of INSTALLED_THEMES) {
            for (const key of FOREGROUND_KEYS) {
                const color = theme.tokens[key]
                for (const surface of ['bgOne', 'bgTwo'] as const) {
                    const ratio = contrast(color, theme.tokens[surface])
                    expect(
                        ratio,
                        `${theme.id} ${key} on ${surface} is ${ratio.toFixed(2)}:1`,
                    ).toBeGreaterThanOrEqual(MIN_CONTRAST)
                }
            }
        }
    })

    // The gradient end only paints a rail indicator, a pill border and a small
    // dot, so it gets the non-text bar. A theme opts out by setting it equal to
    // the accent, which the accent's own check covers.
    it('keeps the gradient end visible on both surfaces', () => {
        for (const theme of INSTALLED_THEMES) {
            const { accent, accentGradientTo } = theme.tokens
            if (accentGradientTo === accent) continue
            for (const surface of ['bgOne', 'bgTwo'] as const) {
                const ratio = contrast(accentGradientTo, theme.tokens[surface])
                expect(
                    ratio,
                    `${theme.id} accentGradientTo on ${surface} is ${ratio.toFixed(2)}:1`,
                ).toBeGreaterThanOrEqual(MIN_CONTRAST)
            }
        }
    })

    it('separates the two surfaces', () => {
        for (const theme of INSTALLED_THEMES) {
            expect(theme.tokens.bgTwo, theme.id).not.toBe(theme.tokens.bgOne)
        }
    })

    it('derives the hover tint from the variant', () => {
        for (const theme of INSTALLED_THEMES) {
            const expected = theme.variant === 'dark' ? '255 255 255' : '0 0 0'
            expect(surfaceHoverFor(theme), theme.id).toBe(expected)
        }
    })

    // The variables carry `r g b` triplets; hex would make every utility an invalid color.
    it('emits rgb triplets for every variable', () => {
        const vars = new Map(themeCssVars(installedTheme('dracula')!))
        expect(vars.get('--colors-accent')).toBe('189 147 249')
        expect(vars.get('--colors-bg-one')).toBe('40 42 54')
        expect(vars.get('--colors-surface-hover')).toBe('255 255 255')
        expect(vars.size).toBe(THEME_CSS_VAR_NAMES.length)
        for (const value of vars.values()) {
            expect(value).toMatch(/^\d{1,3} \d{1,3} \d{1,3}$/)
        }
    })

    it('looks themes up by id', () => {
        expect(installedTheme('dracula')?.name).toBe('Dracula')
        expect(installedTheme('not-a-theme')).toBeUndefined()
    })
})

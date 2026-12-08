// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import { decodeThemeCode, encodeThemeCode, type ThemeHexTokens } from '../themeCode.ts'
import { INSTALLED_THEMES, THEME_TOKEN_KEYS } from '../themes.ts'

const dracula = INSTALLED_THEMES.find((theme) => theme.id === 'dracula')!
const tokens: ThemeHexTokens = { ...dracula.tokens }

describe('theme code wire order', () => {
    // cct1 slots are positional: a token inserted ahead of them repaints old shared codes.
    it('keeps the first six tokens frozen for cct1 codes', () => {
        expect(THEME_TOKEN_KEYS.slice(0, 6)).toEqual([
            'accent',
            'bgOne',
            'bgTwo',
            'borderOne',
            'textColor',
            'textColorSecondary',
        ])
    })

    it('appends newer tokens after the cct1 block', () => {
        expect(THEME_TOKEN_KEYS.slice(6)).toEqual([
            'success',
            'warning',
            'error',
            'info',
            'accentGradientTo',
        ])
    })
})

describe('encodeThemeCode', () => {
    it('emits a prefixed body of one rgb triple per token, plus a crc', () => {
        const code = encodeThemeCode(tokens)
        expect(code.startsWith('cct2:')).toBe(true)
        expect(code.slice('cct2:'.length)).toHaveLength(THEME_TOKEN_KEYS.length * 6 + 2)
        expect(code).toMatch(/^cct2:[0-9a-f]+$/)
    })

    // bd93f9 is Dracula's accent, the first key in THEME_TOKEN_KEYS.
    it('writes tokens in THEME_TOKEN_KEYS order', () => {
        expect(encodeThemeCode(tokens).slice(5, 11)).toBe('bd93f9')
    })
})

describe('decodeThemeCode', () => {
    it('round-trips every token', () => {
        expect(decodeThemeCode(encodeThemeCode(tokens))).toEqual(tokens)
    })

    // Codes retyped by hand without the checksum worked before it existed.
    it('accepts a body with no checksum', () => {
        const code = encodeThemeCode(tokens)
        expect(decodeThemeCode(code.slice(0, -2))).toEqual(tokens)
    })

    it('rejects a body whose checksum does not match', () => {
        const code = encodeThemeCode(tokens)
        const corrupted = code.slice(0, 5) + 'ffffff' + code.slice(11)
        expect(decodeThemeCode(corrupted)).toBeNull()
    })

    // Partial so the caller fills the missing tokens from its own defaults.
    it('decodes a legacy cct1 code as a partial theme', () => {
        const body = ['bd93f9', '282a36', '343746', '44475a', 'f8f8f2', '8b9bd4'].join('')
        const decoded = decodeThemeCode('cct1:' + body)
        expect(decoded).toEqual({
            accent: '#bd93f9',
            bgOne: '#282a36',
            bgTwo: '#343746',
            borderOne: '#44475a',
            textColor: '#f8f8f2',
            textColorSecondary: '#8b9bd4',
        })
        expect(decoded).not.toHaveProperty('accentGradientTo')
    })

    it('rejects malformed input', () => {
        expect(decodeThemeCode('')).toBeNull()
        expect(decodeThemeCode('nope')).toBeNull()
        expect(decodeThemeCode('cct2:')).toBeNull()
        expect(decodeThemeCode('cct2:zzz')).toBeNull()
        // A cct2 body that is one token short of the current format.
        expect(decodeThemeCode('cct2:' + 'ab'.repeat(30))).toBeNull()
    })

    it('rejects a body one character off the expected length', () => {
        const body = encodeThemeCode(tokens).slice('cct2:'.length, -2)
        expect(decodeThemeCode('cct2:' + body + 'a')).toBeNull()
        expect(decodeThemeCode('cct2:' + body.slice(0, -1))).toBeNull()
    })

    it('rejects a full-length body holding a non-hex character', () => {
        const code = encodeThemeCode(tokens)
        const body = code.slice('cct2:'.length, -2)
        expect(decodeThemeCode('cct2:' + body.slice(0, -1) + 'g')).toBeNull()
        expect(decodeThemeCode('cct2:' + body.slice(0, -1) + 'g' + code.slice(-2))).toBeNull()
    })

    it('normalizes case and surrounding whitespace', () => {
        const code = encodeThemeCode(tokens)
        expect(decodeThemeCode(`  ${code.toUpperCase()}  `)).toEqual(tokens)
    })
})

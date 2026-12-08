// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The Qt app looks strings up by key from a cache the UI fills over IPC. Nothing at
// compile time connects the two sides, so a renamed or dropped key would surface as an
// English string in a translated UI, silently. These lock the contract from both ends.

import { describe, expect, it } from 'vitest'
import { readFileSync, readdirSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'
import en from '@/i18n/locales/en.ts'
import { QT_STRING_KEYS, buildQtStrings } from '@/shell/qtStrings.ts'

// The Qt sources sit outside this package, so import.meta.glob cannot reach them.
const qtDir = join(dirname(fileURLToPath(import.meta.url)), '../../../../coolercontrol')
const readQtSources = (): string =>
    readdirSync(qtDir)
        .filter((f) => f.endsWith('.cpp'))
        .map((f) => readFileSync(join(qtDir, f), 'utf8'))
        .join('\n')

const resolve = (root: any, key: string): boolean => {
    let node = root
    for (const part of key.split('.')) {
        if (node == null || typeof node !== 'object' || !(part in node)) return false
        node = node[part]
    }
    return typeof node === 'string'
}

describe('qt string bridge', () => {
    it('builds a value for every declared key', () => {
        const built = buildQtStrings((k) => `translated:${k}`)
        expect(Object.keys(built).sort()).toEqual([...QT_STRING_KEYS].sort())
        expect(Object.values(built).every((v) => v.startsWith('translated:'))).toBe(true)
    })

    it('resolves every pushed key in the english locale', () => {
        const missing = Object.keys(buildQtStrings((k) => k))
            .map((k) => `desktop.${k}`)
            .filter((k) => !resolve(en, k))
        expect(missing).toEqual([])
    })

    // Unlike most strings, these leave the SPA entirely, so a locale missing one shows
    // English inside an otherwise translated dialog.
    it('defines every desktop key in every locale', () => {
        const locales = import.meta.glob('../../i18n/locales/*.ts', { eager: true }) as Record<
            string,
            { default: any }
        >
        const entries = Object.entries(locales).filter(([p]) => !p.endsWith('index.d.ts'))
        expect(entries).toHaveLength(12)

        const flatten = (obj: any, prefix = ''): [string, string][] =>
            Object.entries(obj).flatMap(([k, v]) =>
                typeof v === 'object' && v !== null
                    ? flatten(v, `${prefix}${k}.`)
                    : ([[`${prefix}${k}`, String(v)]] as [string, string][]),
            )
        const expected = flatten((en as any).desktop)
            .map(([k]) => k)
            .sort()

        const problems: string[] = []
        for (const [path, mod] of entries) {
            const name = path.split('/').pop()
            const desktop = mod.default?.desktop
            if (desktop == null) {
                problems.push(`${name}: no desktop section`)
                continue
            }
            const flat = flatten(desktop)
            const keys = flat.map(([k]) => k).sort()
            for (const k of expected) {
                if (!keys.includes(k)) problems.push(`${name}: missing ${k}`)
            }
            for (const [k, v] of flat) {
                if (v.trim() === '') problems.push(`${name}: empty ${k}`)
            }
            // Qt substitutes these with QString::arg, so a translation that drops them
            // silently loses the version numbers or the docs link.
            const byKey = Object.fromEntries(flat)
            for (const key of [
                'wizard.introDocs',
                'wizard.errorNotDaemon',
                'cert.body',
                'cert.changedBody',
            ]) {
                if (!byKey[key]?.includes('%1')) problems.push(`${name}: ${key} lost %1`)
            }
            const mismatch = byKey['versionMismatch.text'] ?? ''
            if (!mismatch.includes('%1') || !mismatch.includes('%2')) {
                problems.push(`${name}: versionMismatch.text lost %1/%2`)
            }
        }
        expect(problems).toEqual([])
    })

    // Guards the half of the contract TypeScript cannot see: Qt asks for these by
    // string literal, so a key dropped here becomes a silent English fallback there.
    it('pushes every key the Qt app looks up', () => {
        const cpp = readQtSources()
        expect(cpp.length).toBeGreaterThan(0)
        const looked = [...cpp.matchAll(/uiString\(\s*"([a-zA-Z0-9._-]+)"/g)].map((m) => m[1])
        expect(looked.length).toBeGreaterThan(0)
        const pushed = new Set(QT_STRING_KEYS as readonly string[])
        expect([...new Set(looked)].filter((k) => !pushed.has(k))).toEqual([])
    })
})

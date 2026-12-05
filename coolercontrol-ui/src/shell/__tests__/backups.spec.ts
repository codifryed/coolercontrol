// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import { reasonKey, reasonSeverity, restoreCommand, shellWord } from '@/shell/backups'
import en from '@/i18n/locales/en'

const resolve = (key: string): unknown =>
    key.split('.').reduce<any>((node, part) => node?.[part], en)

describe('backups', () => {
    it('leaves a plain path unquoted', () => {
        expect(restoreCommand('/etc/coolercontrol/backups/auto/2026-12-04T12-00-00-01')).toBe(
            'sudo coolercontrold restore /etc/coolercontrol/backups/auto/2026-12-04T12-00-00-01',
        )
    })

    it('quotes a path the shell would split or expand', () => {
        expect(shellWord('/srv/cc config/backups')).toBe(`'/srv/cc config/backups'`)
        expect(shellWord('/srv/$HOME')).toBe(`'/srv/$HOME'`)
        expect(shellWord(`/srv/it's`)).toBe(`'/srv/it'\\''s'`)
    })

    it('names every reason, and an unreadable one, in english', () => {
        const reasons = ['manual', 'startup', 'upgrade', 'change', 'pre-restore', null] as const
        for (const reason of reasons) {
            expect(typeof resolve(reasonKey(reason))).toBe('string')
        }
        expect(reasonKey(null)).toBe('views.backups.reasons.unknown')
    })

    it('tells manual, automatic, upgrade and unreadable backups apart by color', () => {
        expect(reasonSeverity('manual')).toBe('success')
        for (const reason of ['startup', 'change', 'pre-restore'] as const) {
            expect(reasonSeverity(reason)).toBe('info')
        }
        expect(reasonSeverity('upgrade')).toBe('warn')
        expect(reasonSeverity(null)).toBe('secondary')
    })
})

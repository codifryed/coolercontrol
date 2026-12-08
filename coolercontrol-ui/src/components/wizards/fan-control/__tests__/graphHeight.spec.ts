// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import { wizardGraphHeight } from '@/components/wizards/fan-control/graphHeight.ts'

describe('wizardGraphHeight', () => {
    it('does not depend on the height the graph already has', () => {
        const rowsPx = 120
        const small = wizardGraphHeight(300 + rowsPx, 300)
        const tall = wizardGraphHeight(900 + rowsPx, 900)

        expect(tall).toBe(small)
        expect(small).toBe('max(calc(80vh - (120px + 4.5rem)), 20rem)')
    })

    it('falls back before the rows below the graph have rendered', () => {
        expect(wizardGraphHeight(300, 300)).toBe('max(calc(80vh - 10rem), 20rem)')
    })
})

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import type { ConfigProblem } from '@/models/HealthCheck.ts'
import {
    blockingProblems,
    fixCommands,
    hasBlockingProblem,
    problemClassKey,
} from '@/shell/configProblems.ts'

const problem = (name: string, problemClass: ConfigProblem['class']): ConfigProblem => ({
    name,
    path: `/etc/coolercontrol/${name}`,
    class: problemClass,
    error: 'broken',
})

describe('configProblems', () => {
    it('labels each class with its own key', () => {
        expect(problemClassKey('control')).toBe('views.configHealth.classControl')
        expect(problemClassKey('feature')).toBe('views.configHealth.classFeature')
        expect(problemClassKey('notice')).toBe('views.configHealth.classNotice')
    })

    it('does not count a notice as blocking', () => {
        const problems = [problem('alerts.json', 'feature'), problem('calibrations.json', 'notice')]
        expect(blockingProblems(problems).map((p) => p.name)).toEqual(['alerts.json'])
        expect(hasBlockingProblem(problems, 'alerts.json')).toBe(true)
        expect(hasBlockingProblem(problems, 'calibrations.json')).toBe(false)
        expect(hasBlockingProblem(problems, 'modes.json')).toBe(false)
    })

    it('offers a move-aside command for each blocking file only', () => {
        const problems = [problem('config.toml', 'control'), problem('calibrations.json', 'notice')]
        const moveAside = fixCommands(problems).find(
            (step) => step.labelKey === 'views.configHealth.fixMoveAside',
        )
        expect(moveAside?.commands).toEqual([
            'sudo mv /etc/coolercontrol/config.toml /etc/coolercontrol/config.toml.bad',
        ])
    })

    it('quotes a path the shell would split', () => {
        const problems = [
            { ...problem('config.toml', 'control'), path: "/opt/cc config/it's.toml" },
        ]
        const moveAside = fixCommands(problems).find(
            (step) => step.labelKey === 'views.configHealth.fixMoveAside',
        )
        expect(moveAside?.commands).toEqual([
            `sudo mv '/opt/cc config/it'\\''s.toml' '/opt/cc config/it'\\''s.toml.bad'`,
        ])
    })

    it('leaves the move-aside step out when only notices exist', () => {
        const steps = fixCommands([problem('calibrations.json', 'notice')])
        const keys = steps.map((step) => step.labelKey)
        expect(keys).toEqual([
            'views.configHealth.fixRepair',
            'views.configHealth.fixRestore',
            'views.configHealth.fixRestart',
        ])
    })
})

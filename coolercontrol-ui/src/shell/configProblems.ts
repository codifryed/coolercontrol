// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { ConfigProblem, ConfigProblemClass } from '@/models/HealthCheck.ts'
import { shellWord } from '@/shell/backups.ts'

export const CONFIG_FILES_DOCS_URL = 'https://docs.coolercontrol.org/daemon/config-files.html'

export interface FixStep {
    labelKey: string
    commands: Array<string>
}

export function problemClassKey(problemClass: ConfigProblemClass): string {
    switch (problemClass) {
        case 'control':
            return 'views.configHealth.classControl'
        case 'feature':
            return 'views.configHealth.classFeature'
        default:
            return 'views.configHealth.classNotice'
    }
}

/** A notice names a file that is in use, so it switches nothing off. */
export function blockingProblems(problems: Array<ConfigProblem>): Array<ConfigProblem> {
    return problems.filter((problem) => problem.class !== 'notice')
}

export function hasBlockingProblem(problems: Array<ConfigProblem>, name: string): boolean {
    return blockingProblems(problems).some((problem) => problem.name === name)
}

export function fixCommands(problems: Array<ConfigProblem>): Array<FixStep> {
    const moveAside = blockingProblems(problems).map(
        (problem) => `sudo mv ${shellWord(problem.path)} ${shellWord(`${problem.path}.bad`)}`,
    )
    const steps: Array<FixStep> = [
        { labelKey: 'views.configHealth.fixRepair', commands: ['sudo coolercontrold check'] },
        {
            labelKey: 'views.configHealth.fixRestore',
            commands: ['sudo coolercontrold list', 'sudo coolercontrold restore'],
        },
    ]
    if (moveAside.length > 0) {
        steps.push({ labelKey: 'views.configHealth.fixMoveAside', commands: moveAside })
    }
    steps.push({
        labelKey: 'views.configHealth.fixRestart',
        commands: ['sudo systemctl restart coolercontrold', 'docker restart <container>'],
    })
    return steps
}

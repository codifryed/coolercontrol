// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// What the UI derives from the daemon's config file problems. Kept out of the
// components so it is testable without mounting one.

import type { ConfigProblem, ConfigProblemClass } from '@/models/HealthCheck.ts'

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

/** The problems that switch something off. A notice names a file that is in use. */
export function blockingProblems(problems: Array<ConfigProblem>): Array<ConfigProblem> {
    return problems.filter((problem) => problem.class !== 'notice')
}

export function hasBlockingProblem(problems: Array<ConfigProblem>, name: string): boolean {
    return blockingProblems(problems).some((problem) => problem.name === name)
}

/** The repair options, with one move-aside command per file that needs one. */
export function fixCommands(problems: Array<ConfigProblem>): Array<FixStep> {
    const moveAside = blockingProblems(problems).map(
        (problem) => `sudo mv ${problem.path} ${problem.path}.bad`,
    )
    const steps: Array<FixStep> = [
        { labelKey: 'views.configHealth.fixRepair', commands: ['sudo coolercontrold check'] },
        {
            labelKey: 'views.configHealth.fixRestore',
            commands: [
                'sudo coolercontrold list',
                'sudo systemctl stop coolercontrold',
                'sudo coolercontrold restore',
            ],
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

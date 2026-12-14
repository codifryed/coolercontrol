// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import _ from 'lodash'
import { watch } from 'vue'
import { useRemPx } from '@/composables/useRemPx.ts'

interface OptionTarget {
    setOption(option: object): void
}

interface SizedSeries {
    id: string
}

interface SizedOption {
    series?: Array<SizedSeries>
}

/**
 * Merges `sized` into `option` and returns the part the live chart can take. Series match by
 * id, as ECharts does; one `option` does not hold is left out, since ECharts would add it.
 */
function mergeSized(option: object, sized: SizedOption): object {
    const { series, ...rest } = sized
    _.merge(option, rest)
    if (series == null) return rest
    const held: Array<{ id?: unknown }> =
        (option as { series?: Array<{ id?: unknown }> }).series ?? []
    const present = series.filter((entry) => {
        const target = held.find((s) => s.id === entry.id)
        if (target != null) _.merge(target, entry)
        return target != null
    })
    return present.length > 0 ? { ...rest, series: present } : rest
}

/**
 * Merges the rem-sized parts of an ECharts option into it now and again whenever the root
 * font size changes. A chart editor holds state a remount would lose, so the change is
 * merged into the live chart instead. The parts also go into `option` itself, as editors
 * re-apply the whole option later.
 */
export function useRemSizedOption(
    option: object,
    build: () => SizedOption & object,
    chart: () => OptionTarget | null | undefined,
): void {
    mergeSized(option, build())
    watch(useRemPx(), () => {
        chart()?.setOption(mergeSized(option, build()))
    })
}

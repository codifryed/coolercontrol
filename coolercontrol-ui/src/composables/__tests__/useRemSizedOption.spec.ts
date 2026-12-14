// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { effectScope, nextTick } from 'vue'
import { useRemSizedOption } from '@/composables/useRemSizedOption.ts'

let notifyResize: () => void = () => {}

class ResizeObserverStub {
    constructor(callback: () => void) {
        notifyResize = callback
    }
    observe(): void {}
    disconnect(): void {}
}

const remPx = (): number => parseFloat(document.documentElement.style.fontSize)

describe('useRemSizedOption', () => {
    beforeEach(() => {
        vi.stubGlobal('ResizeObserver', ResizeObserverStub)
        document.documentElement.style.fontSize = '14px'
    })

    afterEach(() => {
        document.documentElement.style.fontSize = ''
        vi.unstubAllGlobals()
    })

    it('sizes the option at once and merges a root font change into chart and option', async () => {
        const option = { xAxis: { min: 0, axisLabel: { color: 'grey' } } }
        const setOption = vi.fn()
        const scope = effectScope()
        scope.run(() =>
            useRemSizedOption(
                option,
                () => ({ xAxis: { axisLabel: { fontSize: remPx() * 0.875 } } }),
                () => ({ setOption }),
            ),
        )
        expect(option).toEqual({ xAxis: { min: 0, axisLabel: { color: 'grey', fontSize: 12.25 } } })
        expect(setOption).not.toHaveBeenCalled()

        document.documentElement.style.fontSize = '16px'
        notifyResize()
        await nextTick()
        // Only the sized parts reach the live chart, so its other state is kept.
        expect(setOption).toHaveBeenCalledExactlyOnceWith({
            xAxis: { axisLabel: { fontSize: 14 } },
        })
        // An editor that re-applies the whole option keeps the new size.
        expect(option.xAxis.axisLabel).toEqual({ color: 'grey', fontSize: 14 })
        scope.stop()
    })

    it('sizes series by id and leaves out series the chart does not hold', async () => {
        const option = {
            series: [
                { id: 'curve', smooth: 0.1 },
                { id: 'tempLine', markPoint: { label: { color: 'green', fontSize: 14 } } },
            ],
        }
        const setOption = vi.fn()
        const scope = effectScope()
        scope.run(() =>
            useRemSizedOption(
                option,
                () => ({
                    series: [
                        { id: 'tempLine', markPoint: { label: { fontSize: remPx() } } },
                        { id: 'actualDutyLine', markPoint: { label: { fontSize: remPx() } } },
                    ],
                }),
                () => ({ setOption }),
            ),
        )

        document.documentElement.style.fontSize = '16px'
        notifyResize()
        await nextTick()
        // An unknown id would make ECharts add a series, so it never reaches the chart.
        expect(setOption).toHaveBeenCalledExactlyOnceWith({
            series: [{ id: 'tempLine', markPoint: { label: { fontSize: 16 } } }],
        })
        expect(option.series).toEqual([
            { id: 'curve', smooth: 0.1 },
            { id: 'tempLine', markPoint: { label: { color: 'green', fontSize: 16 } } },
        ])
        scope.stop()
    })
})

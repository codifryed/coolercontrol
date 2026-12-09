// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from 'vitest'
import type uPlot from 'uplot'
import { mouseWheelZoomPlugin } from '@/components/u-plot-plugins.ts'

// uPlot reads matchMedia at import, which jsdom lacks.
vi.mock('uplot', () => ({ default: {} }))

const fakePlot = (width: number) => {
    const over = document.createElement('div')
    let overWidth = width
    Object.defineProperty(over, 'clientWidth', { get: () => overWidth })
    const scales = { x: { min: 2000, max: 6000 } }
    const setScales: Array<{ min: number; max: number }> = []
    const plot = {
        over,
        data: [[0, 10000]],
        scales,
        cursor: { left: 0 },
        posToVal: (left: number) =>
            scales.x.min + (left / overWidth) * (scales.x.max - scales.x.min),
        batch: (fn: () => void) => fn(),
        setScale: (_key: string, range: { min: number; max: number }) => setScales.push(range),
    }
    return { plot, setScales, resize: (newWidth: number) => (overWidth = newWidth) }
}

describe('mouseWheelZoomPlugin', () => {
    it('keeps the cursor at the same fraction after the plot widens', () => {
        const { plot, setScales, resize } = fakePlot(800)
        mouseWheelZoomPlugin().hooks.ready(plot as unknown as uPlot)

        resize(1200)
        plot.cursor.left = 900
        plot.over.dispatchEvent(new WheelEvent('wheel', { ctrlKey: true, deltaY: -1 }))

        // 900 of 1200 px is 75%: the cursor sits on 5000 and the 3000 wide window keeps it at 75%.
        expect(setScales).toEqual([{ min: 2750, max: 5750 }])
    })

    it('leaves a plain wheel to scroll the page', () => {
        const { plot, setScales } = fakePlot(800)
        mouseWheelZoomPlugin().hooks.ready(plot as unknown as uPlot)

        plot.cursor.left = 400
        plot.over.dispatchEvent(new WheelEvent('wheel', { deltaY: -1 }))

        expect(setScales).toEqual([])
    })
})

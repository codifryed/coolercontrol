// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { flushPromises, mount, type VueWrapper } from '@vue/test-utils'
import type { Dashboard } from '@/models/Dashboard.ts'
import TimeChart from '@/components/TimeChart.vue'

const DEVICE = { uid: 'dev1', type: 'Hwmon', type_index: 1, status_history: [] }

vi.mock('@/stores/DeviceStore', () => ({
    useDeviceStore: () => ({
        allDevices: () => [DEVICE].values(),
        getREMSize: (rem: number): number => rem * 16,
        getFontFamily: (): string => 'sans-serif',
        isSafariWebKit: (): boolean => false,
        $onAction: (): void => {},
    }),
}))
vi.mock('@/stores/SettingsStore', () => ({
    useSettingsStore: () => ({
        allUIDeviceSettings: new Map([[DEVICE.uid, { sensorsAndChannels: new Map() }]]),
        ccSettings: { poll_rate: 1 },
        time24: true,
        eyeCandy: false,
        frequencyPrecision: 1,
        chartLineScale: 1,
        channelUnit: (): undefined => undefined,
    }),
}))
vi.mock('@/stores/ThemeColorsStore', () => ({
    useThemeColorsStore: () => ({ themeColors: {} }),
}))
vi.mock(import('vue-i18n'), async (importOriginal) => ({
    ...(await importOriginal()),
    useI18n: (() => ({ t: (key: string): string => key })) as never,
}))
vi.mock('uplot', () => ({
    default: class {
        scales = {}
        setSize(): void {}
        setData(): void {}
        redraw(): void {}
        setSeries(): void {}
        destroy(): void {}
    },
}))

// Fires every observer: the useRemPx probe's and the chart's own resize observer.
const resizeCallbacks: Array<() => void> = []

class ResizeObserverStub {
    constructor(callback: () => void) {
        resizeCallbacks.push(callback)
    }
    observe(): void {}
    disconnect(): void {}
}

class IntersectionObserverStub {
    observe(): void {}
    disconnect(): void {}
}

const DASHBOARD = {
    dataTypes: [],
    deviceChannelNames: [],
    timeRangeSeconds: 60,
} as unknown as Dashboard

const setRootFontSize = (size: string): void => {
    document.documentElement.style.fontSize = size
    for (const callback of resizeCallbacks) callback()
}

describe('TimeChart remount on root font size change', () => {
    let wrapper: VueWrapper | null = null

    beforeEach(() => {
        vi.stubGlobal('ResizeObserver', ResizeObserverStub)
        vi.stubGlobal('IntersectionObserver', IntersectionObserverStub)
        vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockReturnValue(null)
        vi.spyOn(console, 'info').mockImplementation(() => {})
        document.documentElement.style.fontSize = '14px'
    })

    afterEach(() => {
        wrapper?.unmount()
        wrapper = null
        resizeCallbacks.length = 0
        document.documentElement.style.fontSize = ''
        vi.restoreAllMocks()
        vi.unstubAllGlobals()
    })

    it('requests one remount for a burst of font size changes', async () => {
        wrapper = mount(TimeChart, {
            props: { dashboard: DASHBOARD },
            attachTo: document.body,
        })
        await flushPromises()
        expect(wrapper.emitted('remount')).toBeUndefined()

        // The Qt app raises its default font to follow the desktop text size (#660).
        setRootFontSize('14.875px')
        await flushPromises()
        expect(wrapper.emitted('remount')).toHaveLength(1)

        setRootFontSize('16px')
        await flushPromises()
        expect(wrapper.emitted('remount')).toHaveLength(1)
    })
})

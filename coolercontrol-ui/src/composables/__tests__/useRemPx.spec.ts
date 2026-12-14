// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { effectScope } from 'vue'
import { useRemPx } from '@/composables/useRemPx.ts'

let notifyResize: () => void = () => {}
let observersLive: number = 0

class ResizeObserverStub {
    constructor(callback: () => void) {
        notifyResize = callback
        observersLive++
    }
    observe(): void {}
    disconnect(): void {
        observersLive--
    }
}

const probeCount = (): number => document.body.querySelectorAll('[aria-hidden="true"]').length

describe('useRemPx', () => {
    beforeEach(() => {
        vi.stubGlobal('ResizeObserver', ResizeObserverStub)
        document.documentElement.style.fontSize = '14px'
    })

    afterEach(() => {
        document.documentElement.style.fontSize = ''
        vi.unstubAllGlobals()
    })

    it('follows the root font size when the probe resizes', () => {
        const scope = effectScope()
        const remPx = scope.run(() => useRemPx())!
        expect(remPx.value).toBe(14)

        // The Qt app raises its default font to follow the desktop text size (#660).
        document.documentElement.style.fontSize = '14.875px'
        notifyResize()
        expect(remPx.value).toBe(14.875)
        scope.stop()
    })

    it('shares one probe and removes it with its last user', () => {
        const first = effectScope()
        const second = effectScope()
        first.run(() => useRemPx())
        second.run(() => useRemPx())
        expect(observersLive).toBe(1)
        expect(probeCount()).toBe(1)

        first.stop()
        expect(observersLive).toBe(1)
        second.stop()
        expect(observersLive).toBe(0)
        expect(probeCount()).toBe(0)
    })
})

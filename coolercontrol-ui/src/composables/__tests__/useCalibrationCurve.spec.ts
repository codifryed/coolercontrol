// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The daemon remaps every Smooth curve, warnings or not, and passes Stepped ones through. The
// badge has to agree, or it tells the user a working calibration is not applied.

import { beforeEach, describe, expect, it, vi } from 'vitest'
import { defineComponent, h } from 'vue'
import { mount } from '@vue/test-utils'
import { createI18n } from 'vue-i18n'
import en from '@/i18n/locales/en.ts'
import type { Calibration, CalibrationWarning } from '@/models/Calibration.ts'
import { useCalibrationCurve } from '@/composables/useCalibrationCurve.ts'

const state = vi.hoisted(() => ({ status: undefined as unknown }))

vi.mock('@/shell/dialog', () => ({ useDialog: () => ({ open: () => {} }) }))
vi.mock('@/stores/CalibrationStore.ts', () => ({
    useCalibrationStore: () => ({ statusFor: () => state.status }),
}))

const i18n = createI18n({ legacy: false, locale: 'en', messages: { en } })

function completed(curveKind: Calibration['curve_kind'], warnings: CalibrationWarning[]): void {
    const calibration: Calibration = {
        up_curve: [],
        down_curve: [],
        kick_duration_ms: 0,
        min_start_duty: 20,
        min_sustain_duty: 15,
        min_stable_duty: 15,
        max_eff_duty: 90,
        rpm_max: 1800,
        curve_kind: curveKind,
        warnings,
    } as Calibration
    state.status = { phase: 'completed', calibration }
}

// The composable reads stores, so it only runs inside a component setup.
function curve(): ReturnType<typeof useCalibrationCurve> {
    let captured!: ReturnType<typeof useCalibrationCurve>
    mount(
        defineComponent({
            setup() {
                captured = useCalibrationCurve('device-uid', 'fan1')
                return () => h('div')
            },
        }),
        { global: { plugins: [i18n] } },
    )
    return captured
}

beforeEach(() => {
    state.status = undefined
})

describe('useCalibrationCurve', () => {
    it('counts a Smooth curve with a warning as mapped', () => {
        completed('Smooth', [{ kind: 'limited_range', rpm_span: 300, rpm_max: 1800 }])

        const { mapped, degraded } = curve()

        expect(mapped.value).toBe(true)
        expect(degraded.value).toBe(false)
    })

    it('counts a Stepped curve as degraded', () => {
        completed('Stepped', [{ kind: 'no_tachometer' }])

        const { mapped, degraded } = curve()

        expect(mapped.value).toBe(false)
        expect(degraded.value).toBe(true)
    })
})

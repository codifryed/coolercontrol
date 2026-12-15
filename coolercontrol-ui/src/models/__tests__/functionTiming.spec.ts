// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { describe, expect, it } from 'vitest'
import { instanceToPlain, plainToInstance } from 'class-transformer'
import {
    applyFunctionTiming,
    Function,
    functionTimingMode,
    FunctionTimingMode,
    FunctionType,
    type FunctionTiming,
} from '../Profile.ts'

// What goes over the wire: undefined members are dropped, as JSON does.
const wire = (value: unknown): Record<string, unknown> =>
    JSON.parse(JSON.stringify(instanceToPlain(value)))

const timing = (overrides: Partial<FunctionTiming>): FunctionTiming => ({
    mode: FunctionTimingMode.Hysteresis,
    responseDelay: 0,
    deviance: 0,
    onlyDownward: false,
    windowUp: 0,
    windowDown: 0,
    ...overrides,
})

const timedFunction = (overrides: Partial<FunctionTiming>): Record<string, unknown> => {
    const fun = new Function('test', FunctionType.Standard, 2, 100, 5, 2, true)
    fun.stabilization_window_up = 3
    applyFunctionTiming(fun, timing(overrides))
    return wire(fun)
}

describe('applyFunctionTiming', () => {
    it('saves all-off timing as Identity with no timing keys', () => {
        const saved = timedFunction({ mode: FunctionTimingMode.StabilizationWindow })

        expect(saved.f_type).toBe(FunctionType.Identity)
        for (const key of [
            'response_delay',
            'deviance',
            'only_downward',
            'stabilization_window_up',
            'stabilization_window_down',
        ]) {
            expect(saved).not.toHaveProperty(key)
        }
    })

    it('saves a window as Standard with hysteresis zeroed', () => {
        const saved = timedFunction({
            mode: FunctionTimingMode.StabilizationWindow,
            responseDelay: 5,
            deviance: 2,
            onlyDownward: true,
            windowUp: 3,
            windowDown: 60,
        })

        expect(saved).toMatchObject({
            f_type: FunctionType.Standard,
            response_delay: 0,
            deviance: 0,
            only_downward: false,
            stabilization_window_up: 3,
            stabilization_window_down: 60,
        })
    })

    it('saves hysteresis as Standard with both windows off', () => {
        const saved = timedFunction({
            responseDelay: 5,
            deviance: 2,
            onlyDownward: true,
            windowUp: 3,
            windowDown: 60,
        })

        expect(saved).toMatchObject({
            f_type: FunctionType.Standard,
            response_delay: 5,
            deviance: 2,
            only_downward: true,
            stabilization_window_up: 0,
            stabilization_window_down: 0,
        })
    })
})

describe('functionTimingMode', () => {
    const fromWire = (plain: Record<string, unknown>): Function =>
        plainToInstance(Function, { uid: 'f1', name: 'f1', duty_minimum: 2, ...plain })

    it('opens a Function with any hysteresis value on hysteresis', () => {
        for (const hysteresis of [
            { response_delay: 5, deviance: 0, only_downward: false },
            { response_delay: 0, deviance: 2, only_downward: false },
            { response_delay: 0, deviance: 0, only_downward: true },
        ]) {
            expect(functionTimingMode(fromWire({ f_type: 'Standard', ...hysteresis }))).toBe(
                FunctionTimingMode.Hysteresis,
            )
        }
    })

    it('opens a windowed Function on its window', () => {
        expect(
            functionTimingMode(
                fromWire({
                    f_type: 'Standard',
                    response_delay: 0,
                    deviance: 0,
                    only_downward: false,
                    stabilization_window_down: 60,
                }),
            ),
        ).toBe(FunctionTimingMode.StabilizationWindow)
    })

    it('opens a new or unsmoothed Function on the window side', () => {
        expect(functionTimingMode(new Function('new'))).toBe(FunctionTimingMode.StabilizationWindow)
        expect(functionTimingMode(fromWire({ f_type: 'Identity' }))).toBe(
            FunctionTimingMode.StabilizationWindow,
        )
    })
})

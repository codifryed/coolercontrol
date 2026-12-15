// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Transform, Type } from 'class-transformer'
import type { UID } from '@/models/Device'
// @ts-ignore
import { v4 as uuidV4 } from 'uuid'
import i18n from '@/i18n'

export class ProfileTempSource {
    constructor(
        /** The internal name, not the frontend_name or external_name. */
        readonly temp_name: string,
        readonly device_uid: UID,
    ) {}
}

export class Profile {
    uid: UID = uuidV4()

    p_type: ProfileType = ProfileType.Default

    name: string

    speed_fixed?: number

    /** (temp, duty) points. */
    @Transform(({ value }) => {
        const profile: Array<[number, number]> | undefined = value
        if (profile != null) {
            for (const point of profile) {
                point[0] = Math.round(point[0] * 10) / 10
                point[1] = Math.round(point[1])
            }
        }
        return profile
    })
    speed_profile: Array<[number, number]> = []

    @Type(() => ProfileTempSource)
    temp_source?: ProfileTempSource

    temp_min?: number

    temp_max?: number

    function_uid: UID = '0'

    member_profile_uids: Array<UID> = []

    mix_function_type?: ProfileMixFunctionType

    /** (duty, offset) points; a single pair is a static offset. */
    @Transform(({ value }) => {
        const profile: Array<[number, number]> | undefined = value
        if (profile != null) {
            for (const point of profile) {
                point[0] = Math.round(point[0])
                point[1] = Math.round(point[1])
            }
        }
        return profile
    })
    offset_profile: Array<[number, number]> = []

    constructor(
        name: string,
        type: ProfileType,
        speed_fixed?: number,
        temp_source?: ProfileTempSource,
        speed_profile: Array<[number, number]> = [],
        member_profile_uids: Array<UID> = [],
        mix_function_type: ProfileMixFunctionType | undefined = undefined,
        offset_profile: Array<[number, number]> = [],
    ) {
        this.name = name
        this.p_type = type
        this.speed_fixed = speed_fixed
        this.speed_profile = speed_profile
        this.temp_source = temp_source
        this.member_profile_uids = member_profile_uids
        this.mix_function_type = mix_function_type
        this.offset_profile = offset_profile
    }

    static createDefault(): Profile {
        const profile = new Profile('Unmanaged', ProfileType.Default)
        profile.uid = '0' // '0' marks the permanent, undeletable default profile
        return profile
    }
}

/** The default profile is always localized, whatever name the daemon persisted. */
export function getProfileDisplayName(profile: { uid: UID; name: string }): string {
    if (profile.uid === '0') return i18n.global.t('common.unmanaged')
    return profile.name
}

export enum ProfileType {
    Default = 'Default',
    Fixed = 'Fixed',
    Graph = 'Graph',
    Mix = 'Mix',
    Overlay = 'Overlay',
}

export function getProfileTypeDisplayName(type: ProfileType): string {
    const t = i18n.global.t
    switch (type) {
        case ProfileType.Default:
            return t('models.profile.profileType.default')
        case ProfileType.Fixed:
            return t('models.profile.profileType.fixed')
        case ProfileType.Graph:
            return t('models.profile.profileType.graph')
        case ProfileType.Mix:
            return t('models.profile.profileType.mix')
        case ProfileType.Overlay:
            return t('models.profile.profileType.overlay')
        default:
            return type
    }
}

export class ProfilesDTO {
    @Type(() => Profile)
    profiles: Array<Profile> = []
}

export enum FunctionType {
    Identity = 'Identity',
    Standard = 'Standard',
}

export class Function {
    uid: UID = uuidV4()

    name: string

    f_type: FunctionType = FunctionType.Identity

    /** Minimum duty change per step, not a duty floor. */
    duty_minimum: number

    /** Maximum duty change per step; 0 means a fixed step of `duty_minimum`. */
    duty_maximum: number

    /** 0 means decreasing steps mirror `duty_minimum` and `duty_maximum`. */
    step_size_min_decreasing: number = 0

    /** 0 means a fixed decreasing step of `step_size_min_decreasing`. */
    step_size_max_decreasing: number = 0

    /** Seconds. */
    response_delay?: number

    /** Degrees. */
    deviance?: number

    only_downward?: boolean

    /** Seconds; 0 is off. Exclusive with the hysteresis fields, which must then be off. */
    stabilization_window_up?: number

    /** Seconds; 0 is off. Exclusive with the hysteresis fields, which must then be off. */
    stabilization_window_down?: number

    /** Bypasses thresholds after 30+ seconds without a speed change, to reach the curve target. */
    threshold_hopping: boolean = true

    bypass_min_at_extremes: boolean = false

    constructor(
        name: string,
        f_type: FunctionType = FunctionType.Identity,
        duty_minimum: number = 2,
        duty_maximum: number = 100,
        response_delay: number | undefined = undefined,
        deviance: number | undefined = undefined,
        only_downward: boolean | undefined = undefined,
    ) {
        this.name = name
        this.f_type = f_type
        this.duty_minimum = duty_minimum
        this.duty_maximum = duty_maximum
        this.response_delay = response_delay
        this.deviance = deviance
        this.only_downward = only_downward
    }

    static createDefault(): Function {
        return new Function('Identity')
    }
}

export const STABILIZATION_WINDOW_UP_SECONDS_MAX = 30
export const STABILIZATION_WINDOW_DOWN_SECONDS_MAX = 300

export enum FunctionTimingMode {
    Hysteresis = 'hysteresis',
    StabilizationWindow = 'stabilizationWindow',
}

export interface FunctionTiming {
    mode: FunctionTimingMode
    responseDelay: number
    deviance: number
    onlyDownward: boolean
    windowUp: number
    windowDown: number
}

/**
 * A Function without timing opens on the window side: it is the recommended method, and
 * hysteresis stays one click away for those who know it.
 */
export function functionTimingMode(fun: Function): FunctionTimingMode {
    const hasHysteresis =
        (fun.response_delay ?? 0) > 0 || (fun.deviance ?? 0) > 0 || fun.only_downward === true
    return hasHysteresis ? FunctionTimingMode.Hysteresis : FunctionTimingMode.StabilizationWindow
}

/**
 * Writes the timing onto the Function as the daemon expects it. Only the selected mode is kept:
 * the daemon rejects hysteresis and a window together. All off is Identity, the engine's no-op
 * fast path; the type is a wire encoding and the UI presents a single Function concept. A window
 * rides on Standard, whose hysteresis fields the engine requires to be present.
 */
export function applyFunctionTiming(fun: Function, timing: FunctionTiming): void {
    const windowSelected = timing.mode === FunctionTimingMode.StabilizationWindow
    const windowUp = windowSelected ? timing.windowUp : 0
    const windowDown = windowSelected ? timing.windowDown : 0
    const responseDelay = windowSelected ? 0 : timing.responseDelay
    const deviance = windowSelected ? 0 : timing.deviance
    const onlyDownward = windowSelected ? false : timing.onlyDownward
    const windowOn = windowUp > 0 || windowDown > 0
    const hysteresisOn = responseDelay > 0 || deviance > 0 || onlyDownward
    if (!windowOn && !hysteresisOn) {
        fun.f_type = FunctionType.Identity
        fun.response_delay = undefined
        fun.deviance = undefined
        fun.only_downward = undefined
        fun.stabilization_window_up = undefined
        fun.stabilization_window_down = undefined
        return
    }
    fun.f_type = FunctionType.Standard
    fun.response_delay = responseDelay
    fun.deviance = deviance
    fun.only_downward = onlyDownward
    fun.stabilization_window_up = windowUp
    fun.stabilization_window_down = windowDown
}

export class FunctionsDTO {
    @Type(() => Function)
    functions: Array<Function> = []
}

export enum ProfileMixFunctionType {
    Min = 'Min',
    Max = 'Max',
    Avg = 'Avg',
    Diff = 'Diff',
    Sum = 'Sum',
}

export function getProfileMixFunctionTypeDisplayName(type: ProfileMixFunctionType): string {
    const t = i18n.global.t
    switch (type) {
        case ProfileMixFunctionType.Min:
            return t('models.profile.mixFunctionType.min')
        case ProfileMixFunctionType.Max:
            return t('models.profile.mixFunctionType.max')
        case ProfileMixFunctionType.Avg:
            return t('models.profile.mixFunctionType.avg')
        case ProfileMixFunctionType.Diff:
            return t('models.profile.mixFunctionType.diff')
        case ProfileMixFunctionType.Sum:
            return t('models.profile.mixFunctionType.sum')
        default:
            return type
    }
}

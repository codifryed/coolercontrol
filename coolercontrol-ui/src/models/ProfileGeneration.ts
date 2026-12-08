// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Type } from 'class-transformer'
import type { UID } from '@/models/Device'
import { ProfileTempSource, Profile, Function } from '@/models/Profile'
import { CustomSensor } from '@/models/CustomSensor'

/**
 * Mirrors the daemon's `api::profile_generation` types. The string values MUST match the
 * daemon's PascalCase serialization exactly.
 */

/** Assigned explicitly by the user. */
export enum FanKind {
    CpuCooler = 'CpuCooler',
    GpuFan = 'GpuFan',
    AioRadiator = 'AioRadiator',
    AioPump = 'AioPump',
    CaseIntake = 'CaseIntake',
    CaseExhaust = 'CaseExhaust',
    LaptopFan = 'LaptopFan',
}

export enum Preset {
    Silent = 'Silent',
    Balanced = 'Balanced',
    Performance = 'Performance',
}

/** Label only: it affects generated names, not the curve. */
export enum FanPosition {
    Top = 'Top',
    Front = 'Front',
    Back = 'Back',
    Bottom = 'Bottom',
}

/** Honored only when the kind is `LaptopFan`. */
export enum LaptopTempStrategy {
    EmaCpu = 'EmaCpu',
    ThinkpadSensor = 'ThinkpadSensor',
    MixCpuGpu = 'MixCpuGpu',
}

/** Skipped fans are omitted from the request. */
export class FanAssignment {
    device_uid: UID
    channel_name: string
    kind: FanKind
    position?: FanPosition
    laptop_temp_strategy?: LaptopTempStrategy

    constructor(
        device_uid: UID,
        channel_name: string,
        kind: FanKind,
        position?: FanPosition,
        laptop_temp_strategy?: LaptopTempStrategy,
    ) {
        this.device_uid = device_uid
        this.channel_name = channel_name
        this.kind = kind
        this.position = position
        this.laptop_temp_strategy = laptop_temp_strategy
    }
}

export class KeyTemps {
    cpu?: ProfileTempSource
    gpu?: ProfileTempSource
    liquid?: ProfileTempSource
    ambient?: ProfileTempSource
}

export class PresetOverride {
    kind: FanKind
    preset: Preset

    constructor(kind: FanKind, preset: Preset) {
        this.kind = kind
        this.preset = preset
    }
}

export class GenerateProfilesRequest {
    @Type(() => FanAssignment)
    assignments: Array<FanAssignment> = []

    @Type(() => KeyTemps)
    key_temps: KeyTemps = new KeyTemps()

    global_preset: Preset = Preset.Balanced

    @Type(() => PresetOverride)
    preset_overrides: Array<PresetOverride> = []
}

export class ChannelAssignment {
    device_uid: UID = ''
    channel_name: string = ''
    profile_uid: UID = ''

    /** Set when the channel already has a non-default profile that Create & Apply would replace. */
    replaces_profile_name?: string
}

/** Nothing here is persisted until the user confirms. */
export class GenerateProfilesResponse {
    @Type(() => CustomSensor)
    custom_sensors: Array<CustomSensor> = []

    @Type(() => Function)
    functions: Array<Function> = []

    @Type(() => Profile)
    profiles: Array<Profile> = []

    @Type(() => ChannelAssignment)
    assignments: Array<ChannelAssignment> = []
}

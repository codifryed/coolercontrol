// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Transform, Type } from 'class-transformer'
import type { UID } from '@/models/Device'

export class TempSource {
    /** The internal name, not the frontend_name or external_name. */
    temp_name: string

    device_uid: UID

    constructor(deviceUid: UID, tempName: string) {
        this.device_uid = deviceUid
        this.temp_name = tempName
    }
}

export class LightingSettings {
    mode: string

    speed?: string

    backward?: boolean

    colors: Array<[number, number, number]> = []

    constructor(mode: string) {
        this.mode = mode
    }
}

export class DeviceSettingWriteLightingDTO extends LightingSettings {}

export class LcdCarouselSettings {
    /** Seconds, 2-900. */
    interval: number

    /** Absolute directory path. Its images are read only when the setting is applied. */
    images_path?: string

    constructor(interval: number, images_path?: string) {
        this.interval = interval
        this.images_path = images_path
    }
}

export class LcdSettings {
    mode: string

    /** 0-100. */
    brightness?: number

    /** 0, 90, 180 or 270. */
    orientation?: number

    image_file_src?: string

    image_file_processed?: string

    @Type(() => LcdCarouselSettings)
    carousel?: LcdCarouselSettings

    colors: Array<[number, number, number]> = []

    @Type(() => TempSource)
    temp_source?: TempSource

    constructor(mode: string) {
        this.mode = mode
    }
}

export class DeviceSettingWriteLcdDTO extends LcdSettings {}

export class DaemonDeviceSettings {
    settings: Map<string, DeviceSettingReadDTO> = new Map()
}

export type AllDaemonDeviceSettings = Map<UID, DaemonDeviceSettings>

export class DeviceSettingsReadDTO {
    @Type(() => DeviceSettingReadDTO)
    settings: Array<DeviceSettingReadDTO> = []
}

export class DeviceSettingReadDTO {
    channel_name: string

    @Transform(({ value }) => (value != null ? Math.round(value) : value))
    speed_fixed?: number

    profile_uid?: UID

    @Type(() => LightingSettings)
    lighting?: LightingSettings

    @Type(() => LcdSettings)
    lcd?: LcdSettings

    pwm_mode?: number

    /** Hands the channel back to the device's own automatic control. */
    reset_to_default?: boolean

    constructor(channelName: string) {
        this.channel_name = channelName
    }
}

export class DeviceSettingWriteManualDTO {
    speed_fixed: number

    constructor(speed_fixed: number) {
        this.speed_fixed = speed_fixed
    }
}

export class DeviceSettingWriteProfileDTO {
    profile_uid: UID

    constructor(profile_uid: UID) {
        this.profile_uid = profile_uid
    }
}

export class DeviceSettingWritePWMModeDTO {
    pwm_mode: number

    constructor(pwm_mode: number) {
        this.pwm_mode = pwm_mode
    }
}

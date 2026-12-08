// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Transform, Type } from 'class-transformer'

export class TempStatus {
    readonly name: string
    readonly temp: number

    constructor(name: string, temp: number) {
        this.name = name
        this.temp = temp
    }
}

export class ChannelStatus {
    readonly name: string
    readonly rpm?: number
    // The daemon sends float duties from its raw-to-percent conversion; the UI shows and
    // writes integers.
    @Transform(({ value }) => (value != null ? Math.round(value) : value))
    readonly duty?: number
    readonly freq?: number
    readonly watts?: number
    readonly pwm_mode?: number

    constructor(
        name: string,
        rpm?: number,
        duty?: number,
        freq?: number,
        watts?: number,
        pwm_mode?: number,
    ) {
        this.name = name
        this.rpm = rpm
        this.duty = duty
        this.freq = freq
        this.watts = watts
        this.pwm_mode = pwm_mode
    }
}

export class Status {
    readonly timestamp: string

    @Type(() => TempStatus)
    readonly temps: Array<TempStatus> = []

    @Type(() => ChannelStatus)
    readonly channels: Array<ChannelStatus> = []

    constructor(
        timestamp: string,
        temps: Array<TempStatus> = [],
        channels: Array<ChannelStatus> = [],
    ) {
        this.channels = channels
        this.temps = temps
        this.timestamp = timestamp
    }
}

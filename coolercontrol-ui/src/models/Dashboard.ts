// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { UID } from '@/models/Device.ts'
import { v4 as uuidV4 } from 'uuid'
import { Type } from 'class-transformer'
import i18n from '@/i18n'

export enum ChartType {
    TIME_CHART = 'Time Chart',
    TABLE = 'Table',
}

// A saved chart type this version cannot draw (a removed one, or one from a newer version)
// reads as Time Chart, so the dashboard never renders without a chart.
export function knownChartType(saved: string): ChartType {
    const known: ReadonlyArray<string> = Object.values(ChartType)
    return known.includes(saved) ? (saved as ChartType) : ChartType.TIME_CHART
}

export function getLocalizedChartType(type: ChartType): string {
    const { t } = i18n.global
    switch (type) {
        case ChartType.TIME_CHART:
            return t('models.chartType.timeChart')
        case ChartType.TABLE:
            return t('models.chartType.table')
        default:
            return type
    }
}

export enum DataType {
    TEMP = 'Temp',
    DUTY = 'Duty',
    LOAD = 'Load',
    RPM = 'RPM',
    FREQ = 'Freq',
    WATTS = 'Watts',
}

export function getLocalizedDataType(type: DataType): string {
    const { t } = i18n.global
    switch (type) {
        case DataType.TEMP:
            return t('models.dataType.temp')
        case DataType.DUTY:
            return t('models.dataType.duty')
        case DataType.LOAD:
            return t('models.dataType.load')
        case DataType.RPM:
            return t('models.dataType.rpm')
        case DataType.FREQ:
            return t('models.dataType.freq')
        case DataType.WATTS:
            return t('models.dataType.watts')
        default:
            return type
    }
}

export class DashboardDeviceChannel {
    deviceUID: UID
    channelName: string

    constructor(deviceUID: UID, channelName: string) {
        this.deviceUID = deviceUID
        this.channelName = channelName
    }
}

export class Dashboard {
    uid: UID = uuidV4()
    name: string

    chartType: ChartType = ChartType.TIME_CHART

    timeRangeSeconds: number = 60

    // Degree Scale: the left-side duty/temp axis. Frequency Scale: the right-side rpm/mhz axis.

    autoScaleDegree: boolean = false
    autoScaleFrequency: boolean = true
    autoScaleWatts: boolean = true

    degreeMax: number = 100
    degreeMin: number = 0

    // Mhz/rpm units, unaffected by frequency precision.
    frequencyMax: number = 10_000
    frequencyMin: number = 0

    wattsMax: number = 800
    wattsMin: number = 0

    // Time Chart only.
    showStatsLegend: boolean = false

    // Individual channel charts only.
    showLimitLines: boolean = true

    dataTypes: Array<DataType> = []

    // Resolved to channels at runtime.
    selectedTags: Array<string> = []

    // Raw names, not user-level names.
    @Type(() => DashboardDeviceChannel)
    deviceChannelNames: Array<DashboardDeviceChannel> = []

    constructor(dashboardName: string) {
        this.name = dashboardName
    }

    static default(): Array<Dashboard> {
        const newDashboard = new Dashboard('System')
        // Filtered so the first-run dashboard is not overloaded.
        newDashboard.dataTypes = [DataType.TEMP, DataType.DUTY, DataType.LOAD]
        return [newDashboard]
    }
}

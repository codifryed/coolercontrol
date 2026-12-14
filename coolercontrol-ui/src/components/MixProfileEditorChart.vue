<!--
  SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import * as echarts from 'echarts/core'
import {
    DataZoomComponent,
    GraphicComponent,
    GridComponent,
    MarkPointComponent,
} from 'echarts/components'
import { LineChart } from 'echarts/charts'
import { UniversalTransition } from 'echarts/features'
import VChart from 'vue-echarts'
import { CHART_TEXT_REM, MARKER_TEXT_REM, readingLabelFont } from '@/components/chartScales.ts'
import { useRemSizedOption } from '@/composables/useRemSizedOption.ts'
import { CanvasRenderer } from 'echarts/renderers'
import { useDeviceStore } from '@/stores/DeviceStore'
import { useSettingsStore } from '@/stores/SettingsStore'
import { useThemeColorsStore } from '@/stores/ThemeColorsStore'
import { ref, toRaw, watch } from 'vue'
import { ProfileMixFunctionType, Profile, ProfileType, FunctionType } from '@/models/Profile'
import { useI18n } from 'vue-i18n'

echarts.use([
    GridComponent,
    LineChart,
    CanvasRenderer,
    UniversalTransition,
    GraphicComponent,
    DataZoomComponent,
    MarkPointComponent,
])

interface Props {
    profiles: Array<Profile>
    mixFunctionType: ProfileMixFunctionType
    // Set on a channel page, to draw the fan's actual duty against the
    // pre-Function Target.
    channelDeviceUID?: string
    channelName?: string
}

const props = defineProps<Props>()

const deviceStore = useDeviceStore()
// The pinia reactive proxy does not react to changes from Vue's shallowRef and
// triggerRef, so watch the raw state.
const rawStore = toRaw(deviceStore.$state)
const settingsStore = useSettingsStore()
const colors = useThemeColorsStore()
const { t } = useI18n()

const graphProfiles: Array<Profile> = props.profiles.flatMap((profile) => {
    if (profile.p_type === ProfileType.Mix) {
        return settingsStore.profiles.filter((p) => profile.member_profile_uids.includes(p.uid))
    }
    return [profile]
})

// Graph is completely redrawn on profile-member change
let currentAxisTempMin = 0
let currentAxisTempMax = 100
let profileTempMin = 50
let profileTempMax = 50
for (const profile of graphProfiles) {
    for (const device of deviceStore.allDevices()) {
        if (device.uid === profile.temp_source?.device_uid) {
            if (device.info == null) {
                break
            }
            currentAxisTempMin = Math.min(currentAxisTempMin, device.info!.temp_min)
            currentAxisTempMax = Math.max(currentAxisTempMax, device.info!.temp_max)
        }
    }
    if (profile.temp_min != null) {
        profileTempMin = Math.min(profileTempMin, profile.temp_min)
    }
    if (profile.temp_max != null) {
        profileTempMax = Math.max(profileTempMax, profile.temp_max)
    }
}
if (profileTempMax > 50 && currentAxisTempMax > 100) {
    currentAxisTempMax = Math.min(currentAxisTempMax, profileTempMax)
} else if (profileTempMax == 50 && currentAxisTempMax > 100) {
    currentAxisTempMax = 100
}
const axisXTempMin: number = currentAxisTempMin
const axisXTempMax: number = currentAxisTempMax

// Keeps the live temp line and its label at the nearest edge instead of off-chart.
const clampTemp = (temp: number): number => Math.min(Math.max(temp, axisXTempMin), axisXTempMax)

const dutyMin: number = 0
const dutyMax: number = 100

interface LineData {
    value: number[]
}

// each member profile will have a tempLine and a GraphLine with the same array index
// @ts-ignore
const tempLineData: [[LineData, LineData]] = []
const graphLineData: Array<Array<LineData>> = []
for (let i = 0; i < graphProfiles.length; i++) {
    tempLineData.push([{ value: [] }, { value: [] }])
    graphLineData.push([])
}
const calculatedDutyLineData: [LineData, LineData] = [{ value: [] }, { value: [] }]
const actualDutyLineData: [LineData, LineData] = [{ value: [] }, { value: [] }]

const getTempLineColor = (profileIndex: number): string => {
    const profile = graphProfiles[profileIndex]
    if (profile.temp_source == null) {
        return colors.themeColors.yellow
    }
    return (
        settingsStore.allUIDeviceSettings
            .get(profile.temp_source.device_uid)
            ?.sensorsAndChannels.get(profile.temp_source.temp_name)!.color ??
        colors.themeColors.accent
    )
}
const calcSmoothness = (profileIndex: number): number => {
    const profile = graphProfiles[profileIndex]
    const fun = settingsStore.functions.find((f) => f.uid === profile.function_uid)
    if (fun == null || fun.f_type === FunctionType.Identity) {
        return 0.0
    } else {
        return 0.1
    }
}
const calcLineShadowColor = (profileIndex: number): string => {
    const profile = graphProfiles[profileIndex]
    const fun = settingsStore.functions.find((f) => f.uid === profile.function_uid)
    if (fun == null || fun.f_type === FunctionType.Identity) {
        return colors.themeColors.bg_one
    } else {
        return colors.themeColors.accent
    }
}
const calcLineShadowSize = (profileIndex: number): number => {
    const profile = graphProfiles[profileIndex]
    const fun = settingsStore.functions.find((f) => f.uid === profile.function_uid)
    if (fun == null || fun.f_type === FunctionType.Identity) {
        return 10
    } else {
        return 20
    }
}

const option = {
    grid: {
        show: false,
        left: 0,
        bottom: 0,
        outerBoundsMode: 'same',
    },
    xAxis: {
        min: axisXTempMin,
        max: axisXTempMax,
        type: 'value',
        splitNumber: 10,
        axisLabel: {
            color: colors.themeColors.text_color_secondary,
            formatter: (value: any): string => `${value}${t('common.tempUnit')} `,
        },
        axisLine: {
            lineStyle: {
                color: colors.themeColors.text_color,
                width: 1,
            },
        },
        splitLine: {
            lineStyle: {
                color: colors.themeColors.border,
                width: 0.5,
                type: 'dotted',
            },
        },
    },
    yAxis: {
        min: dutyMin,
        max: dutyMax,
        type: 'value',
        splitNumber: 10,
        axisLabel: {
            color: colors.themeColors.text_color_secondary,
            formatter: (value: any): string => `${value}${t('common.percentUnit')}`,
        },
        axisLine: {
            lineStyle: {
                color: colors.themeColors.text_color,
                width: 1,
            },
        },
        splitLine: {
            lineStyle: {
                color: colors.themeColors.border,
                width: 0.5,
                type: 'dotted',
            },
        },
    },
    dataZoom: [
        {
            type: 'inside',
            xAxisIndex: 0,
            filterMode: 'none',
            preventDefaultMouseMove: false,
            zoomOnMouseWheel: 'ctrl',
            moveOnMouseWheel: false,
            throttle: 25,
        },
    ],
    series: [],
    animation: true,
    animationDuration: 300,
    animationDurationUpdate: 300,
}
useRemSizedOption(
    option,
    () => ({
        textStyle: { fontFamily: deviceStore.getFontFamily() },
        grid: { top: deviceStore.getREMSize(0.75), right: deviceStore.getREMSize(1.2) },
        xAxis: { axisLabel: { fontSize: deviceStore.getREMSize(CHART_TEXT_REM) } },
        yAxis: { axisLabel: { fontSize: deviceStore.getREMSize(CHART_TEXT_REM) } },
        series: [
            ...graphProfiles.map((_profile, i) => ({
                id: 'tempLine' + i,
                markPoint: { label: readingLabelFont(deviceStore) },
            })),
            ...['calculatedDutyLine', 'actualDutyLine'].map((id) => ({
                id,
                markPoint: { label: { fontSize: deviceStore.getREMSize(MARKER_TEXT_REM) } },
            })),
        ],
    }),
    () => mixGraph.value,
)

const getTemp = (profileIndex: number): number => {
    const profile = graphProfiles[profileIndex]
    if (profile.temp_source == null) {
        return 0
    }
    const tempValue = deviceStore.currentDeviceStatus
        .get(profile.temp_source.device_uid)
        ?.get(profile.temp_source.temp_name)?.temp
    if (tempValue == null) {
        return 0
    }
    return Number(tempValue)
}

const getTempForProfile = (profile: Profile): number => {
    if (profile.temp_source == null) return 0
    const tempValue = deviceStore.currentDeviceStatus
        .get(profile.temp_source.device_uid)
        ?.get(profile.temp_source.temp_name)?.temp
    return tempValue != null ? Number(tempValue) : 0
}

const applyMixFunction = (duties: number[], functionType: ProfileMixFunctionType): number => {
    if (duties.length === 0) return 0
    switch (functionType) {
        case ProfileMixFunctionType.Avg:
            return duties.reduce((a, b) => a + b, 0) / duties.length
        case ProfileMixFunctionType.Max:
            return Math.max(...duties)
        case ProfileMixFunctionType.Min:
            return Math.min(...duties)
        case ProfileMixFunctionType.Diff:
            return Math.max(
                Math.min(
                    duties.reduce((a, b) => a - b),
                    100,
                ),
                0,
            )
        case ProfileMixFunctionType.Sum:
            return Math.min(
                duties.reduce((a, b) => a + b, 0),
                100,
            )
    }
}

/**
 * Ignores function settings. A Mix member's own mix function applies to its Graph
 * sub-members first.
 */
const calculateDuty = (): number => {
    const allDuties: number[] = []
    for (const member of props.profiles) {
        if (member.p_type === ProfileType.Mix && member.mix_function_type != null) {
            const childDuties: number[] = []
            for (const subUid of member.member_profile_uids) {
                const subProfile = settingsStore.profiles.find((p) => p.uid === subUid)
                if (subProfile == null) continue
                if (subProfile.p_type === ProfileType.Fixed) {
                    childDuties.push(subProfile.speed_fixed ?? 0)
                } else {
                    const temp = getTempForProfile(subProfile)
                    childDuties.push(interpolate_profile(subProfile.speed_profile, temp))
                }
            }
            if (childDuties.length > 0) {
                allDuties.push(applyMixFunction(childDuties, member.mix_function_type))
            }
        } else if (member.p_type === ProfileType.Fixed) {
            allDuties.push(member.speed_fixed ?? 0)
        } else {
            const temp = getTempForProfile(member)
            allDuties.push(interpolate_profile(member.speed_profile, temp))
        }
    }
    return applyMixFunction(allDuties, props.mixFunctionType)
}

/**
 * A direct port of the daemon's Rust function.
 */
const interpolate_profile = (speed_profile: [number, number][], temp: number): number => {
    let step_below = speed_profile[0]
    let step_above = speed_profile[speed_profile.length - 1]
    for (const step of speed_profile) {
        if (step[0] <= temp) {
            step_below = step
        }
        if (step[0] >= temp) {
            step_above = step
            break
        }
    }
    if (step_below[0] === step_above[0]) {
        return step_below[1]
    }
    const step_below_temp = step_below[0]
    const step_below_duty = step_below[1]
    const step_above_temp = step_above[0]
    const step_above_duty = step_above[1]
    return Math.round(
        step_below_duty +
            ((temp - step_below_temp) / (step_above_temp - step_below_temp)) *
                (step_above_duty - step_below_duty),
    )
}

const getDutyPosition = (duty: number): string => {
    return duty < 91 ? 'top' : 'bottom'
}

for (let i = 0; i < graphProfiles.length; i++) {
    option.series.push(
        // @ts-ignore
        {
            id: 'tempLine' + i,
            type: 'line',
            smooth: false,
            symbol: 'none',
            lineStyle: {
                color: getTempLineColor(i),
                width: deviceStore.getREMSize(0.1),
                type: 'dashed',
                shadowColor: colors.themeColors.bg_one,
                shadowBlur: 5,
                shadowOffsetX: 0,
                shadowOffsetY: 0,
            },
            emphasis: {
                disabled: true,
            },
            data: tempLineData[i],
            markPoint: {
                symbolSize: 0,
                label: {
                    position: 'top',
                    ...readingLabelFont(deviceStore),
                    color: getTempLineColor(i),
                    rotate: 90,
                    offset: [0, -2],
                    formatter: (params: any): string => {
                        if (params.value == null) return ''
                        return Number(params.value).toFixed(1) + '°'
                    },
                    shadowColor: colors.themeColors.bg_one,
                    shadowBlur: 10,
                },
                data:
                    graphProfiles[i].p_type === ProfileType.Fixed
                        ? []
                        : [{ coord: [clampTemp(getTemp(i)), 95], value: getTemp(i) }],
            },
            z: 10,
            silent: true,
        },
        {
            id: 'graphLine' + i,
            type: 'line',
            smooth: calcSmoothness(i),
            symbol: 'circle',
            itemStyle: {
                color: getTempLineColor(i),
                borderColor: getTempLineColor(i),
                borderWidth: 3,
            },
            lineStyle: {
                color: getTempLineColor(i),
                width: 2,
                type: 'solid',
                cap: 'round',
                shadowColor: calcLineShadowColor(i),
                shadowBlur: calcLineShadowSize(i),
            },
            areaStyle: {
                color: new echarts.graphic.LinearGradient(0, 0, 0, 1, [
                    {
                        offset: 0,
                        color: colors.convertColorToRGBA(getTempLineColor(i), 0.2),
                    },
                    {
                        offset: 1,
                        color: colors.convertColorToRGBA(getTempLineColor(i), 0.0),
                    },
                ]),
                opacity: 1.0,
            },
            emphasis: {
                disabled: true,
            },
            data: graphLineData[i],
            z: 1,
            silent: true,
        },
    )
}
// The Target line is the pre-Function mix result; dashed and labeled so it does
// not read as the fan's real output, which the channel's Function shapes.
// @ts-ignore
option.series.push({
    id: 'calculatedDutyLine',
    type: 'line',
    smooth: false,
    symbol: 'none',
    lineStyle: {
        color: `${colors.themeColors.accent}`,
        width: 3,
        type: 'dashed',
    },
    emphasis: {
        disabled: true,
    },
    data: calculatedDutyLineData,
    markPoint: {
        symbolSize: 0,
        label: {
            position: getDutyPosition(calculateDuty()),
            align: 'left',
            fontSize: deviceStore.getREMSize(MARKER_TEXT_REM),
            color: colors.themeColors.accent,
            formatter: (params: any): string => {
                if (params.value == null) return ''
                return t('views.profiles.targetDuty') + ' ' + Number(params.value).toFixed(0) + '%'
            },
            shadowColor: colors.themeColors.bg_one,
            shadowBlur: 10,
        },
        data: [
            {
                coord: [5, calculateDuty()],
                value: calculateDuty(),
            },
        ],
    },
    areaStyle: {
        color: new echarts.graphic.LinearGradient(0, 0, 0, 1, [
            {
                offset: 0,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.3),
            },
            {
                offset: 1,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.0),
            },
        ]),
        opacity: 1.0,
    },
    z: 100,
    silent: true,
})

const hasChannelContext = props.channelDeviceUID != null && props.channelName != null

const actualDutyColor = (): string =>
    (hasChannelContext
        ? settingsStore.allUIDeviceSettings
              .get(props.channelDeviceUID!)
              ?.sensorsAndChannels.get(props.channelName!)?.color
        : undefined) || colors.themeColors.text_color

const getActualDuty = (): number | undefined => {
    if (!hasChannelContext) return undefined
    const duty = deviceStore.currentDeviceStatus
        .get(props.channelDeviceUID!)
        ?.get(props.channelName!)?.duty
    if (duty == null) return undefined
    const value = Number.parseFloat(duty)
    return Number.isNaN(value) ? undefined : value
}

const setActualDutyLine = (): number | undefined => {
    const duty = getActualDuty()
    if (duty == null) {
        actualDutyLineData[0].value = []
        actualDutyLineData[1].value = []
        return undefined
    }
    actualDutyLineData[0].value = [axisXTempMin, duty]
    actualDutyLineData[1].value = [axisXTempMax, duty]
    return duty
}

const actualDutyMarkData = (duty: number | undefined): Array<object> =>
    duty == null ? [] : [{ coord: [axisXTempMax - 5, duty], value: duty }]

if (hasChannelContext) {
    const initialActualDuty = setActualDutyLine()
    // @ts-ignore
    option.series.push({
        id: 'actualDutyLine',
        type: 'line',
        smooth: false,
        symbol: 'none',
        lineStyle: {
            color: actualDutyColor(),
            width: 2,
            type: 'solid',
        },
        emphasis: {
            disabled: true,
        },
        data: actualDutyLineData,
        markPoint: {
            symbolSize: 0,
            label: {
                position: getDutyPosition(initialActualDuty ?? 0),
                align: 'right',
                fontSize: deviceStore.getREMSize(MARKER_TEXT_REM),
                color: actualDutyColor(),
                formatter: (params: any): string => {
                    if (params.value == null) return ''
                    return (
                        t('views.profiles.actualDuty') + ' ' + Number(params.value).toFixed(0) + '%'
                    )
                },
                shadowColor: colors.themeColors.bg_one,
                shadowBlur: 10,
            },
            data: actualDutyMarkData(initialActualDuty),
        },
        z: 101,
        silent: true,
    })
}

const setGraphData = (profileIndex: number) => {
    const profile = graphProfiles[profileIndex]
    if (profile.p_type === ProfileType.Fixed) {
        graphLineData[profileIndex].length = 0
        const duty = profile.speed_fixed ?? 0
        graphLineData[profileIndex].push({ value: [axisXTempMin, duty] })
        graphLineData[profileIndex].push({ value: [axisXTempMax, duty] })
        return
    }
    const temp = getTemp(profileIndex)
    const clampedTemp = clampTemp(temp)
    tempLineData[profileIndex][0].value = [clampedTemp, dutyMin]
    tempLineData[profileIndex][1].value = [clampedTemp, dutyMax]
    graphLineData[profileIndex].length = 0
    if (profile.speed_profile.length > 1) {
        const firstPoint = profile.speed_profile[0]
        if (firstPoint[0] > axisXTempMin) {
            graphLineData[profileIndex].push({ value: [axisXTempMin, firstPoint[1]] })
        }
        for (const point of profile.speed_profile) {
            graphLineData[profileIndex].push({ value: point })
        }
        const lastPoint = profile.speed_profile[profile.speed_profile.length - 1]
        if (lastPoint[0] < axisXTempMax) {
            graphLineData[profileIndex].push({ value: [axisXTempMax, lastPoint[1]] })
        }
    }
}
for (let i = 0; i < graphProfiles.length; i++) {
    setGraphData(i)
}

const setCalculatedDutyLine = (): number => {
    const duty = calculateDuty()
    calculatedDutyLineData[0].value = [axisXTempMin, duty]
    calculatedDutyLineData[1].value = [axisXTempMax, duty]
    return duty
}
setCalculatedDutyLine()

const mixGraph = ref<InstanceType<typeof VChart> | null>(null)

watch(rawStore.currentDeviceStatus, () => {
    const duty = setCalculatedDutyLine()
    mixGraph.value?.setOption({
        series: [
            {
                id: 'calculatedDutyLine',
                data: calculatedDutyLineData,
                markPoint: {
                    data: [{ coord: [5, duty], value: duty }],
                    label: { position: getDutyPosition(duty) },
                },
            },
        ],
    })
    if (hasChannelContext) {
        const actualDuty = setActualDutyLine()
        mixGraph.value?.setOption({
            series: [
                {
                    id: 'actualDutyLine',
                    data: actualDutyLineData,
                    markPoint: {
                        data: actualDutyMarkData(actualDuty),
                        label: { position: getDutyPosition(actualDuty ?? 0) },
                    },
                },
            ],
        })
    }
    for (let i = 0; i < graphProfiles.length; i++) {
        if (graphProfiles[i].p_type === ProfileType.Fixed) continue
        const temp = getTemp(i)
        const clampedTemp = clampTemp(temp)
        tempLineData[i][0].value = [clampedTemp, dutyMin]
        tempLineData[i][1].value = [clampedTemp, dutyMax]
        mixGraph.value?.setOption({
            series: [
                {
                    id: 'tempLine' + i,
                    data: tempLineData[i],
                    markPoint: { data: [{ coord: [clampedTemp, 95], value: temp }] },
                },
            ],
        })
    }
})

watch(settingsStore.allUIDeviceSettings, () => {
    for (let i = 0; i < graphProfiles.length; i++) {
        const tempLineColor = getTempLineColor(i)
        // @ts-ignore
        option.series[i * 2].lineStyle.color = tempLineColor
        // @ts-ignore
        option.series[i * 2].markPoint.label.color = tempLineColor
        // @ts-ignore
        option.series[i * 2 + 1].lineStyle.color = tempLineColor
        mixGraph.value?.setOption({
            series: [
                {
                    id: 'tempLine' + i,
                    lineStyle: { color: tempLineColor },
                    markPoint: { label: { color: tempLineColor } },
                },
                {
                    id: 'graphLine' + i,
                    lineStyle: { color: tempLineColor },
                    itemStyle: {
                        color: tempLineColor,
                        borderColor: tempLineColor,
                    },
                    areaStyle: {
                        color: new echarts.graphic.LinearGradient(0, 0, 0, 1, [
                            {
                                offset: 0,
                                color: colors.convertColorToRGBA(tempLineColor, 0.2),
                            },
                            {
                                offset: 1,
                                color: colors.convertColorToRGBA(tempLineColor, 0.0),
                            },
                        ]),
                    },
                },
            ],
        })
    }
})
</script>

<template>
    <div class="relative h-full w-full">
        <v-chart
            id="control-graph"
            class="pt-6 pr-11 pl-4 pb-6"
            ref="mixGraph"
            :option="option"
            :autoresize="true"
            :manual-update="true"
        />
    </div>
</template>

<style scoped lang="scss">
#control-graph {
    height: max(95vh, 20rem);
}
</style>

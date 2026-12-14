<!--
  SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon'
import {
    mdiArrowExpand,
    mdiArrowLeft,
    mdiMinus,
    mdiPlus,
    mdiPlusCircleOutline,
    mdiTrashCanOutline,
} from '@mdi/js'
import {
    Function,
    FunctionType,
    Profile,
    ProfileTempSource,
    ProfileType,
} from '@/models/Profile.ts'
import { useI18n } from 'vue-i18n'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import type { OverlayPosition } from '@/models/UISettings.ts'
import * as echarts from 'echarts/core'
import {
    DataZoomComponent,
    GraphicComponent,
    GridComponent,
    MarkAreaComponent,
    MarkPointComponent,
    TooltipComponent,
    TitleComponent,
} from 'echarts/components'
import { LineChart } from 'echarts/charts'
import { UniversalTransition } from 'echarts/features'
import { CanvasRenderer } from 'echarts/renderers'
import VChart from 'vue-echarts'
import { CHART_TEXT_REM, readingLabelFont } from '@/components/chartScales.ts'
import { useRemSizedOption } from '@/composables/useRemSizedOption.ts'
import { wizardGraphHeight } from '@/components/wizards/fan-control/graphHeight.ts'
import type { GraphicComponentLooseOption } from 'echarts/types/dist/shared.d.ts'
import { useThemeColorsStore } from '@/stores/ThemeColorsStore.ts'
import { computed, onMounted, onUnmounted, ref, Ref, toRaw, watch, type WatchStopHandle } from 'vue'
import _ from 'lodash'
import UiButton from '@/shell/ui/UiButton.vue'
import UiNumberInput from '@/shell/ui/UiNumberInput.vue'
import { useProfileLimitInfo, type LimitInfo } from '@/composables/useProfileLimitInfo.ts'
import { defaultGraphCurve, placeholderGraphCurve } from '@/shell/cooling/defaultCurve.ts'
import HelpIcon from '@/components/info/HelpIcon.vue'

echarts.use([
    GridComponent,
    LineChart,
    CanvasRenderer,
    UniversalTransition,
    TooltipComponent,
    GraphicComponent,
    MarkAreaComponent,
    MarkPointComponent,
    DataZoomComponent,
    TitleComponent,
])

interface Props {
    name: string
    tempSource: ProfileTempSource
    speedProfile: Array<[number, number]>
    tempMin?: number
    tempMax?: number
}

const props = defineProps<Props>()
const emit = defineEmits<{
    (e: 'nextStep', step: number): void
    (e: 'speedProfile', speedProfile: Array<[number, number]>): void
    (e: 'tempMin', tempMin: number): void
    (e: 'tempMax', tempMax: number): void
}>()

const { t } = useI18n()
const { getLimitInfo } = useProfileLimitInfo()
const deviceStore = useDeviceStore()
// Watch the raw state: the pinia reactive proxy does not react to changes from Vue's
// shallowRef and triggerRef.
const rawStore = toRaw(deviceStore.$state)
const settingsStore = useSettingsStore()
const colors = useThemeColorsStore()

interface AvailableTemp {
    deviceUID: string
    tempName: string
    tempFrontendName: string
    lineColor: string
    temp: string
    limitInfo: LimitInfo | null
}

interface AvailableTempSources {
    deviceUID: string
    deviceName: string
    profileMinLength: number
    profileMaxLength: number
    amdGpuOverdrive?: boolean
    tempMin: number
    tempMax: number
    temps: Array<AvailableTemp>
}

interface CurrentTempSource {
    deviceUID: string
    deviceName: string
    profileMinLength: number
    profileMaxLength: number
    amdGpuOverdrive?: boolean
    tempMin: number
    tempMax: number
    tempName: string
    tempFrontendName: string
    color: string
}

const currentProfile: Ref<Profile> = ref(new Profile(props.name, ProfileType.Graph))
currentProfile.value.temp_source = props.tempSource
currentProfile.value.speed_profile = props.speedProfile

const tempSources: Ref<Array<AvailableTempSources>> = ref([])
const fillTempSources = () => {
    tempSources.value.length = 0
    for (const device of deviceStore.allDevices()) {
        if (
            device.status.temps.length === 0 ||
            device.info == null ||
            device.uid !== props.tempSource.device_uid
        ) {
            continue
        }
        const deviceSettings = settingsStore.allUIDeviceSettings.get(device.uid)!
        const deviceSource: AvailableTempSources = {
            deviceUID: device.uid,
            deviceName: deviceSettings.name,
            profileMinLength: device.info.profile_min_length,
            profileMaxLength: device.info.profile_max_length,
            amdGpuOverdrive: device.info.amd_gpu_overdrive,
            tempMin: device.info.temp_min,
            tempMax: device.info.temp_max,
            temps: [],
        }
        for (const temp of device.status.temps) {
            deviceSource.temps.push({
                deviceUID: device.uid,
                tempName: temp.name,
                tempFrontendName: deviceSettings.sensorsAndChannels.get(temp.name)!.name,
                lineColor: deviceSettings.sensorsAndChannels.get(temp.name)!.color,
                temp: temp.temp.toFixed(1),
                limitInfo: getLimitInfo({
                    profileMaxLength: deviceSource.profileMaxLength,
                    amdGpuOverdrive: deviceSource.amdGpuOverdrive,
                    tempName: temp.name,
                }),
            })
        }
        if (deviceSource.temps.length === 0) {
            continue
        }
        tempSources.value.push(deviceSource)
    }
}
fillTempSources()
const getCurrentTempSource = (
    deviceUID: string | undefined,
    tempName: string | undefined,
): CurrentTempSource | undefined => {
    if (deviceUID == null || tempName == null) {
        return undefined
    }
    const tmpDevice = tempSources.value.find((ts) => ts.deviceUID === deviceUID)
    const tmpTemp = tmpDevice?.temps.find((temp) => temp.tempName === tempName)
    if (tmpDevice != null && tmpTemp != null) {
        return {
            deviceUID: tmpDevice.deviceUID,
            deviceName: tmpDevice.deviceName,
            profileMinLength: tmpDevice.profileMinLength,
            profileMaxLength: tmpDevice.profileMaxLength,
            amdGpuOverdrive: tmpDevice.amdGpuOverdrive,
            tempMin: tmpDevice.tempMin,
            tempMax: tmpDevice.tempMax,
            tempName: tmpTemp.tempName,
            tempFrontendName: tmpTemp.tempFrontendName,
            color: tmpTemp.lineColor,
        }
    }
    return undefined
}
let selectedTempSource: CurrentTempSource | undefined = getCurrentTempSource(
    currentProfile.value.temp_source?.device_uid,
    currentProfile.value.temp_source?.temp_name,
)
const selectedLimitInfo = computed<LimitInfo | null>(() => {
    const deviceSource = tempSources.value.find(
        (ts) => ts.deviceUID === props.tempSource.device_uid,
    )
    if (deviceSource == null) return null
    const temp = deviceSource.temps.find((t) => t.tempName === props.tempSource.temp_name)
    return temp?.limitInfo ?? null
})

const chosenFunction: Ref<Function> = ref(
    settingsStore.functions.find((f) => f.uid === currentProfile.value.function_uid)!,
)
const selectedTemp: Ref<number | undefined> = ref()
const selectedDuty: Ref<number | undefined> = ref()
const selectedPointIndex: Ref<number | undefined> = ref()
const selectedTempSourceTemp: Ref<number | undefined> = ref()
const tableDataKey: Ref<number> = ref(0)

const defaultSymbolSize: number = deviceStore.getREMSize(1.0)
const defaultSymbolColor: string = colors.themeColors.bg_two
const selectedSymbolSize: number = deviceStore.getREMSize(1.25)
const selectedSymbolColor: string = colors.themeColors.accent
const graphTempMinLimit: number = 0
const graphTempMaxLimit: number = 150
const MIN_TEMP_SEPARATION: number = 1.0
const axisXTempMin: Ref<number> = ref(props.tempMin ?? currentProfile.value.temp_min ?? 0)
const axisXTempMax: Ref<number> = ref(props.tempMax ?? currentProfile.value.temp_max ?? 100)
const dutyMin: number = 0
const dutyMax: number = 100

// Clamp the live temp indicator to the visible axis range so the line and its
// label stay pinned to the nearest edge instead of disappearing off-chart.
const clampTemp = (temp: number | undefined): number | undefined =>
    temp == null ? temp : Math.min(Math.max(temp, axisXTempMin.value), axisXTempMax.value)
let firstTimeChoosingTemp: boolean = true

interface PointData {
    value: [number, number]
    symbolSize: number
    itemStyle: {
        color: string
    }
}

const defaultDataValues = (): Array<PointData> => {
    const result: Array<PointData> = []
    if (selectedTempSource != null) {
        const curve = defaultGraphCurve(
            Math.max(selectedTempSource.tempMin, axisXTempMin.value),
            Math.min(selectedTempSource.tempMax, axisXTempMax.value),
            selectedTempSource.profileMinLength,
            selectedTempSource.profileMaxLength,
        )
        for (const [temp, duty] of curve) {
            result.push({
                value: [temp, duty],
                symbolSize: defaultSymbolSize,
                itemStyle: {
                    color: defaultSymbolColor,
                },
            })
        }
    } else {
        for (const [temp, duty] of placeholderGraphCurve()) {
            result.push({
                value: [temp, duty],
                symbolSize: defaultSymbolSize,
                itemStyle: {
                    color: defaultSymbolColor,
                },
            })
        }
    }
    return result
}

const data: Array<PointData> = []
const initSeriesData = () => {
    data.length = 0
    if (currentProfile.value.speed_profile.length > 1 && selectedTempSource != null) {
        for (const point of currentProfile.value.speed_profile) {
            data.push({
                value: [point[0], point[1]],
                symbolSize: defaultSymbolSize,
                itemStyle: {
                    color: defaultSymbolColor,
                },
            })
        }
    } else {
        data.push(...defaultDataValues())
    }
}
initSeriesData()

const markAreaData: [
    {
        xAxis: number
    }[],
    {
        xAxis: number
    }[],
] = [
    [{ xAxis: axisXTempMin.value }, { xAxis: axisXTempMin.value }],
    [{ xAxis: axisXTempMax.value }, { xAxis: axisXTempMax.value }],
]

const graphicData: GraphicComponentLooseOption[] = []

const tempLineData: [
    {
        value: number[]
    },
    {
        value: number[]
    },
] = [{ value: [] }, { value: [] }]

const setTempSourceTemp = (): void => {
    if (selectedTempSource == null) {
        return
    }
    const tempValue: string | undefined = deviceStore.currentDeviceStatus
        .get(selectedTempSource.deviceUID)
        ?.get(selectedTempSource.tempName)?.temp
    if (tempValue == null) {
        return
    }
    selectedTempSourceTemp.value = Number(tempValue)
}
setTempSourceTemp()

const option = {
    title: {
        show: false,
    },
    tooltip: {
        position: 'top',
        appendTo: 'body',
        triggerOn: 'none',
        borderWidth: 2,
        borderColor: colors.themeColors.border,
        backgroundColor: colors.themeColors.bg_two,
        textStyle: {
            color: colors.themeColors.text_color,
            fontSize: deviceStore.getREMSize(1.0),
        },
        padding: [0, 5, 1, 7],
        transitionDuration: 0.0,
        formatter: function (params: any) {
            return (
                params.data.value[0].toFixed(1) +
                t('common.tempUnit') +
                ' ' +
                params.data.value[1].toFixed(0) +
                t('common.percentUnit')
            )
        },
    },
    grid: {
        show: false,
        left: 0,
        bottom: 0,
        outerBoundsMode: 'same',
    },
    xAxis: {
        min: axisXTempMin.value,
        max: axisXTempMax.value,
        type: 'value',
        splitNumber: 10,
        axisLabel: {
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
        cursor: 'no-drop',
        axisLabel: {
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
    // @ts-ignore
    series: [
        {
            id: 'a',
            type: 'line',
            smooth: 0.0,
            symbol: 'circle',
            symbolSize: defaultSymbolSize,
            itemStyle: {
                color: colors.themeColors.bg_two,
                borderColor: colors.themeColors.accent,
                borderWidth: 2,
            },
            lineStyle: {
                color: colors.themeColors.accent,
                width: 6,
                type: 'solid',
                shadowColor: undefined,
                shadowBlur: 20,
            },
            emphasis: {
                disabled: true, // won't work anyway with our draggable graphics that lay on top
            },
            markArea: {
                silent: true,
                itemStyle: {
                    color: new echarts.graphic.LinearGradient(0, 0, 0, 1, [
                        {
                            offset: 0,
                            color: colors.convertColorToRGBA(colors.themeColors.red, 0.2),
                        },
                        {
                            offset: 1,
                            color: colors.convertColorToRGBA(colors.themeColors.red, 0.0),
                        },
                    ]),
                },
                emphasis: {
                    disabled: true,
                },
                data: markAreaData,
                animation: true,
                animationDuration: 300,
                animationDurationUpdate: 100,
            },
            // Only the last point has no draggable graphic over its symbol.
            cursor: 'no-drop',
            data: data,
        },
        {
            // Nearly-invisible wide line for easier click hit detection
            id: 'hit-area',
            type: 'line',
            smooth: 0.0,
            symbol: 'none',
            lineStyle: {
                color: 'rgba(0, 0, 0, 0.01)',
                width: 12,
            },
            emphasis: {
                disabled: true,
            },
            silent: false,
            z: 5,
            data: data,
        },
        {
            id: 'tempLine',
            type: 'line',
            smooth: false,
            symbol: 'none',
            lineStyle: {
                color: colors.themeColors.accent,
                width: 1,
                type: 'dashed',
            },
            emphasis: {
                disabled: true,
            },
            data: tempLineData,
            markPoint: {
                symbolSize: 0,
                label: {
                    position: 'top',
                    ...readingLabelFont(deviceStore),
                    color: selectedTempSource?.color,
                    rotate: 90,
                    offset: [0, -2],
                    formatter: (params: any): string => {
                        if (params.value == null) return ''
                        return Number(params.value).toFixed(1) + '°'
                    },
                },
                data: [
                    {
                        coord: [clampTemp(selectedTempSourceTemp.value), 95],
                        value: selectedTempSourceTemp.value,
                    },
                ],
            },
            z: 1,
            silent: true,
        },
        {
            id: 'line-area',
            type: 'line',
            smooth: 0.0,
            symbol: 'none',
            lineStyle: {
                color: 'transparent',
                width: 0,
            },
            emphasis: {
                disabled: true,
            },
            areaStyle: {
                color: new echarts.graphic.LinearGradient(0, 0, 0, 1, [
                    {
                        offset: 0,
                        color: colors.convertColorToRGBA(colors.themeColors.accent, 0.5),
                    },
                    {
                        offset: 1,
                        color: colors.convertColorToRGBA(colors.themeColors.accent, 0.0),
                    },
                ]),
                opacity: 1.0,
            },
            silent: true,
            z: 0,
            data: data,
        },
    ],
    animation: true,
    animationDuration: 200,
    animationDurationUpdate: 200,
}
useRemSizedOption(
    option,
    () => ({
        textStyle: { fontFamily: deviceStore.getFontFamily() },
        grid: { top: deviceStore.getREMSize(0.7), right: deviceStore.getREMSize(1.2) },
        xAxis: { axisLabel: { fontSize: deviceStore.getREMSize(CHART_TEXT_REM) } },
        yAxis: { axisLabel: { fontSize: deviceStore.getREMSize(CHART_TEXT_REM) } },
        series: [{ id: 'tempLine', markPoint: { label: readingLabelFont(deviceStore) } }],
    }),
    () => controlGraph.value,
)

const setGraphData = () => {
    if (selectedTempSource == null) {
        return
    }
    if (firstTimeChoosingTemp) {
        initSeriesData()
        firstTimeChoosingTemp = false
    } else {
        data[0].value[0] = Math.max(selectedTempSource!.tempMin, axisXTempMin.value)
        data[data.length - 1].value[0] = Math.min(selectedTempSource!.tempMax, axisXTempMax.value)
        for (let i = 1; i < data.length - 1; i++) {
            controlPointMotionForTempX(data[i].value[0], i)
        }
    }
    if (
        currentProfile.value.temp_min == null &&
        selectedTempSource!.tempMin > axisXTempMin.value + 5
    ) {
        axisXTempMin.value = selectedTempSource!.tempMin - 5
        option.xAxis.min = selectedTempSource!.tempMin - 5
    } else if (
        currentProfile.value.temp_min == null &&
        currentProfile.value.speed_profile.length > 0
    ) {
        axisXTempMin.value = currentProfile.value.speed_profile[0][0]
        option.xAxis.min = currentProfile.value.speed_profile[0][0]
    } else if (currentProfile.value.temp_min != null) {
        const minTemp = Math.max(currentProfile.value.temp_min, graphTempMinLimit)
        option.xAxis.min = minTemp
        axisXTempMin.value = minTemp
    }
    if (
        currentProfile.value.temp_max == null &&
        selectedTempSource!.tempMax < axisXTempMax.value - 5
    ) {
        const maxTemp = Math.min(selectedTempSource!.tempMax + 5, graphTempMaxLimit)
        axisXTempMax.value = maxTemp
        option.xAxis.max = maxTemp
    } else if (
        currentProfile.value.temp_max == null &&
        currentProfile.value.speed_profile.length > 0
    ) {
        const maxTemp = Math.min(
            currentProfile.value.speed_profile[currentProfile.value.speed_profile.length - 1][0] +
                5,
            graphTempMaxLimit,
        )
        axisXTempMax.value = maxTemp
        option.xAxis.max = maxTemp
    } else if (currentProfile.value.temp_max != null) {
        const maxTemp = Math.min(currentProfile.value.temp_max, graphTempMaxLimit)
        option.xAxis.max = maxTemp
        axisXTempMax.value = maxTemp
    }
    markAreaData[0] = [{ xAxis: axisXTempMin.value }, { xAxis: selectedTempSource!.tempMin }]
    markAreaData[1] = [{ xAxis: selectedTempSource!.tempMax }, { xAxis: axisXTempMax.value }]
    setTempSourceTemp()
    // @ts-ignore
    option.series[2].lineStyle.color = selectedTempSource.color
    // @ts-ignore
    option.series[2].markPoint.label.color = selectedTempSource.color
    // @ts-ignore
    option.series[2].markPoint.data[0].coord[0] = clampTemp(selectedTempSourceTemp.value)
    // @ts-ignore
    option.series[2].markPoint.data[0].value = selectedTempSourceTemp.value
    tempLineData[0].value = [clampTemp(selectedTempSourceTemp.value)!, dutyMin]
    tempLineData[1].value = [clampTemp(selectedTempSourceTemp.value)!, dutyMax]
}
const setFunctionGraphData = (): void => {
    if (chosenFunction.value.f_type === FunctionType.Identity) {
        option.series[0].smooth = 0.0
        option.series[1].smooth = 0.0
        option.series[3].smooth = 0.0
        // @ts-ignore
        option.series[0].lineStyle.shadowColor = colors.themeColors.bg_one
        option.series[0].lineStyle.shadowBlur = 10
    } else {
        option.series[0].smooth = 0.1
        option.series[1].smooth = 0.1
        option.series[3].smooth = 0.1
        // @ts-ignore
        option.series[0].lineStyle.shadowColor = colors.themeColors.accent
        option.series[0].lineStyle.shadowBlur = 20
    }
}
setGraphData()
setFunctionGraphData()

const updateTemps = () => {
    for (const tempDevice of tempSources.value) {
        for (const availableTemp of tempDevice.temps) {
            availableTemp.temp =
                deviceStore.currentDeviceStatus
                    .get(availableTemp.deviceUID)!
                    .get(availableTemp.tempName)!.temp || '0.0'
        }
    }
}
watch(rawStore.currentDeviceStatus, () => {
    updateTemps()
    if (selectedTempSource == null) {
        return
    }
    setTempSourceTemp()
    tempLineData[0].value = [clampTemp(selectedTempSourceTemp.value)!, dutyMin]
    tempLineData[1].value = [clampTemp(selectedTempSourceTemp.value)!, dutyMax]
    controlGraph.value?.setOption({
        series: {
            id: 'tempLine',
            data: tempLineData,
            markPoint: {
                data: [
                    {
                        coord: [clampTemp(selectedTempSourceTemp.value), 95],
                        value: selectedTempSourceTemp.value!,
                    },
                ],
            },
        },
    })
})

watch(settingsStore.allUIDeviceSettings, () => {
    fillTempSources()
    selectedTempSource = getCurrentTempSource(
        props.tempSource?.device_uid,
        props.tempSource?.temp_name,
    )
    if (selectedTempSource == null) {
        return
    }
    // @ts-ignore
    option.series[2].lineStyle.color = selectedTempSource.color
    controlGraph.value?.setOption({
        series: {
            id: 'tempLine',
            lineStyle: { color: selectedTempSource?.color },
            markPoint: { label: { color: selectedTempSource?.color } },
        },
    })
})

const controlPointMotionForTempX = (posX: number, selectedPointIndex: number): void => {
    // Points sit a whole degree apart, so an index difference is a degree difference.
    const minActivePosition =
        Math.max(selectedTempSource!.tempMin, axisXTempMin.value) + selectedPointIndex
    const maxActivePosition =
        Math.min(selectedTempSource!.tempMax, axisXTempMax.value) -
        (data.length - (selectedPointIndex + 1))
    if (selectedPointIndex === 0) {
        posX = minActivePosition
    } else if (selectedPointIndex === data.length - 1) {
        posX = maxActivePosition
    }
    if (posX < minActivePosition) {
        posX = minActivePosition
    } else if (posX > maxActivePosition) {
        posX = maxActivePosition
    }
    data[selectedPointIndex].value[0] = posX
    for (let i = selectedPointIndex + 1; i < data.length; i++) {
        const indexDiff = i - selectedPointIndex
        const comparisonLimit = posX + indexDiff
        if (data[i].value[0] <= comparisonLimit) {
            data[i].value[0] = comparisonLimit
        }
    }
    for (let i = 0; i < selectedPointIndex; i++) {
        const indexDiff = selectedPointIndex - i
        const comparisonLimit = posX - indexDiff
        if (data[i].value[0] >= comparisonLimit) {
            data[i].value[0] = comparisonLimit
        }
    }
}

const controlPointMotionForDutyY = (posY: number, selectedPointIndex: number): void => {
    if (selectedPointIndex === data.length - 1) {
        return
    }
    if (posY < dutyMin) {
        posY = dutyMin
    } else if (posY > dutyMax) {
        posY = dutyMax
    }
    data[selectedPointIndex].value[1] = posY
    for (let i = selectedPointIndex + 1; i < data.length; i++) {
        if (data[i].value[1] < posY) {
            data[i].value[1] = posY
        }
    }
    for (let i = 0; i < selectedPointIndex; i++) {
        if (data[i].value[1] > posY) {
            data[i].value[1] = posY
        }
    }
}

const controlGraph = ref<InstanceType<typeof VChart> | null>(null)
const wizardPanel = ref<HTMLElement | null>(null)
const profileDisplay = ref<HTMLElement | null>(null)

const setTempAndDutyValues = (dataIndex: number): void => {
    selectedTemp.value = deviceStore.round(data[dataIndex].value[0], 1)
    selectedDuty.value = deviceStore.round(data[dataIndex].value[1])
}

const onPointDragging = (dataIndex: number, posXY: [number, number]): void => {
    // Constraints apply on drag end so dragging stays fast.
    data[dataIndex].value = posXY
    controlGraph.value?.setOption({
        series: [
            { id: 'a', data: data },
            { id: 'hit-area', data: data },
            { id: 'line-area', data: data },
        ],
    })
}

const afterPointDragging = (dataIndex: number, posXY: [number, number]): void => {
    controlPointMotionForTempX(posXY[0], dataIndex)
    controlPointMotionForDutyY(posXY[1], dataIndex)
    controlGraph.value?.setOption({
        series: [
            { id: 'a', data: data, markArea: { data: markAreaData } },
            { id: 'hit-area', data: data },
            { id: 'line-area', data: data },
        ],
        graphic: data.slice(0, data.length - 1).map((item, dataIndex) => ({
            id: dataIndex,
            type: 'circle',
            position: controlGraph.value?.convertToPixel('grid', item.value),
        })),
        xAxis: { min: axisXTempMin.value, max: axisXTempMax.value },
    })
    tableDataKey.value++
}

const showTooltip = (dataIndex: number): void => {
    controlGraph.value?.dispatchAction({
        type: 'showTip',
        seriesIndex: 0,
        dataIndex: dataIndex,
    })
}

const hideTooltip = (): void => {
    controlGraph.value?.dispatchAction({
        type: 'hideTip',
    })
}

const createWatcherOfTempDutyText = (): WatchStopHandle =>
    watch(
        [selectedTemp, selectedDuty],
        (newTempAndDuty) => {
            if (selectedPointIndex.value == null) {
                return
            }
            controlPointMotionForTempX(newTempAndDuty[0]!, selectedPointIndex.value)
            controlPointMotionForDutyY(newTempAndDuty[1]!, selectedPointIndex.value)
            data.slice(0, data.length - 1).forEach(
                (pointData, dataIndex) =>
                    // @ts-ignore
                    (graphicData[dataIndex].position = controlGraph.value?.convertToPixel(
                        'grid',
                        pointData.value,
                    )),
            )
            controlGraph.value?.setOption({
                series: [
                    { id: 'a', data: data },
                    { id: 'hit-area', data: data },
                    { id: 'line-area', data: data },
                ],
                graphic: graphicData,
            })
        },
        { flush: 'post' },
    )
let tempDutyTextWatchStopper = createWatcherOfTempDutyText()

const createGraphicDataFromPointData = () => {
    const createGraphicDataForPoint = (dataIndex: number, posXY: [number, number]) => {
        return {
            id: dataIndex,
            type: 'circle',
            position: controlGraph.value?.convertToPixel('grid', posXY),
            shape: {
                cx: 0,
                cy: 0,
                r: selectedSymbolSize / 2 + 3, // a little extra space to make it easier to click
            },
            cursor: 'grab',
            silent: false,
            invisible: true,
            draggable: true,
            ondrag: function (eChartEvent: any) {
                if (eChartEvent?.event?.buttons !== 1) {
                    return
                }
                const posXY = (controlGraph.value?.convertFromPixel('grid', [
                    (this as any).x,
                    (this as any).y,
                ]) as [number, number]) ?? [0, 0]
                onPointDragging(dataIndex, posXY)
                showTooltip(dataIndex)
                this.cursor = 'grabbing'
            },
            onmouseup: function () {
                // We use 'onmouseup' instead of 'ondragend' here because onmouseup is only triggered in ECharts by the release
                // of the left mouse button, and ondragend is triggered by both left and right mouse buttons,
                // causing undesired behavior when deleting a selected point.
                // NOTE: the button number returned in both functions is 0 (none)
                const posXY = (controlGraph.value?.convertFromPixel('grid', [
                    (this as any).x,
                    (this as any).y,
                ]) as [number, number]) ?? [0, 0]
                afterPointDragging(dataIndex, posXY)
                setTempAndDutyValues(dataIndex)
                this.cursor = 'grab'
            },
            ondragend: function () {
                // the only real benefit of ondragend, is that it works even when the point has moved out of scope of the graph
                const [posX, posY] = (controlGraph.value?.convertFromPixel('grid', [
                    (this as any).x,
                    (this as any).y,
                ]) as [number, number]) ?? [0, 0]
                if (
                    posX < axisXTempMin.value ||
                    posX > axisXTempMax.value ||
                    posY < dutyMin ||
                    posY > dutyMax
                ) {
                    afterPointDragging(dataIndex, [posX, posY])
                    setTempAndDutyValues(dataIndex)
                    this.cursor = 'grab'
                }
            },
            onmouseover: function (eChartEvent: any) {
                if (eChartEvent?.event?.buttons !== 0) {
                    // EChart button numbers are different. 0=None, 1=Left, 2=Right
                    return // only react when no buttons are pressed (better drag UX)
                }
                tempDutyTextWatchStopper()
                setTempAndDutyValues(dataIndex)
                selectedPointIndex.value = dataIndex
                showTooltip(dataIndex)
                this.cursor = 'grab'
            },
            onmouseout: function (eChartEvent: any) {
                if (eChartEvent?.event?.buttons !== 0) {
                    return // only react when no buttons are pressed (better drag UX)
                }
                tempDutyTextWatchStopper() // stop the old watcher before replacing its handle
                tempDutyTextWatchStopper = createWatcherOfTempDutyText()
                hideTooltip()
            },
            z: 100,
        }
    }
    graphicData.length = 0
    graphicData.push(
        ...data
            .slice(0, data.length - 1)
            .map((item, dataIndex) => createGraphicDataForPoint(dataIndex, item.value)),
    )
}

const createDraggableGraphics = (): void => {
    createGraphicDataFromPointData()
    controlGraph.value?.setOption({ graphic: graphicData })
    graphicsCreated = true
}

const addPointToLine = (params: any) => {
    if (params.target?.type !== 'ec-polyline') {
        return
    }
    if (data.length >= selectedTempSource!.profileMaxLength) {
        return
    }
    selectedPointIndex.value = undefined
    const posXY = (controlGraph.value?.convertFromPixel('grid', [
        params.offsetX,
        params.offsetY,
    ]) as [number, number]) ?? [0, 0]
    // Hi-res graphs can convert a click to a duty past the bounds.
    posXY[1] = Math.min(Math.max(posXY[1], dutyMin), dutyMax)
    let indexToInsertAt = 1
    for (const [i, point] of data.entries()) {
        if (point.value[0] > posXY[0]) {
            indexToInsertAt = i
            break
        }
    }

    const prevPoint = data[indexToInsertAt - 1]
    const nextPoint = data[indexToInsertAt]
    posXY[1] = Math.max(posXY[1], prevPoint.value[1])
    posXY[1] = Math.min(posXY[1], nextPoint.value[1])

    let lowerMinTemp: number
    if (indexToInsertAt - 1 === 0) {
        lowerMinTemp = Math.max(selectedTempSource!.tempMin, axisXTempMin.value)
    } else {
        lowerMinTemp = data[indexToInsertAt - 2].value[0] + MIN_TEMP_SEPARATION
    }
    const lowerRoom = Math.max(0, prevPoint.value[0] - lowerMinTemp)

    let upperMaxTemp: number
    if (indexToInsertAt === data.length - 1) {
        upperMaxTemp = Math.min(selectedTempSource!.tempMax, axisXTempMax.value)
    } else {
        upperMaxTemp = data[indexToInsertAt + 1].value[0] - MIN_TEMP_SEPARATION
    }
    const upperRoom = Math.max(0, upperMaxTemp - nextPoint.value[0])

    const minValidPos = prevPoint.value[0] + MIN_TEMP_SEPARATION - lowerRoom
    const maxValidPos = nextPoint.value[0] - MIN_TEMP_SEPARATION + upperRoom

    if (minValidPos > maxValidPos) return

    posXY[0] = Math.max(minValidPos, Math.min(maxValidPos, posXY[0]))

    const gapToPrev = posXY[0] - prevPoint.value[0]
    const gapToNext = nextPoint.value[0] - posXY[0]

    if (gapToPrev < MIN_TEMP_SEPARATION) {
        prevPoint.value[0] = posXY[0] - MIN_TEMP_SEPARATION
    }
    if (gapToNext < MIN_TEMP_SEPARATION) {
        nextPoint.value[0] = posXY[0] + MIN_TEMP_SEPARATION
    }

    data.splice(indexToInsertAt, 0, {
        value: posXY,
        symbolSize: selectedSymbolSize,
        itemStyle: {
            color: selectedSymbolColor,
        },
    })
    createGraphicDataFromPointData()
    // @ts-ignore
    option.series[0].data = data
    // @ts-ignore
    option.graphic = graphicData
    controlGraph.value?.setOption(option)
    tempDutyTextWatchStopper()
    setTempAndDutyValues(indexToInsertAt)
    // The graph needs time to refresh before the selection applies. A fixed delay absorbs
    // rendering timing differences across systems and components.
    setTimeout(() => (selectedPointIndex.value = indexToInsertAt), 50)
    setTimeout(() => showTooltip(indexToInsertAt), 350) // wait until point animation is complete before showing tooltip
    tableDataKey.value++
}

const deletePointFromLine = (params: any) => {
    if (params.componentType !== 'graphic' || params.event?.target?.id == null) {
        if (params.stop) {
            params.stop() // this stops any context menu from appearing in the graph
        }
        return
    }
    params.event.stop()
    if (data.length <= selectedTempSource!.profileMinLength) {
        return
    }
    const dataIndexToRemove: number = Number(params.event!.target!.id)
    if (dataIndexToRemove === 0 || dataIndexToRemove === data.length - 1) {
        return
    }
    data.splice(dataIndexToRemove, 1)
    selectedPointIndex.value = undefined
    hideTooltip()
    createGraphicDataFromPointData()
    // needed to properly remove the graphic from the graph instance:
    // @ts-ignore
    option.series[0].data = data
    // @ts-ignore
    option.graphic = graphicData
    controlGraph.value?.setOption(option, { replaceMerge: ['series', 'graphic'], silent: true })
    tableDataKey.value++
}

// The wizard's profile has no UID yet, so its table position cannot be keyed to one: it opens at
// the default and a move lasts for this wizard run.
const tablePosition: Ref<OverlayPosition> = ref('bottom-right')

const tablePositionClasses = computed(() => ({
    'top-16 left-[5.5rem]': tablePosition.value === 'top-left',
    'bottom-16 right-[7rem]': tablePosition.value === 'bottom-right',
}))

const cycleTablePosition = () => {
    tablePosition.value = tablePosition.value === 'top-left' ? 'bottom-right' : 'top-left'
}

const selectPointFromTable = (idx: number): void => {
    if (idx === data.length - 1) return
    tempDutyTextWatchStopper()
    selectedPointIndex.value = idx
    setTempAndDutyValues(idx)
}

const getPointTempMin = (idx: number): number => {
    if (selectedTempSource == null) return axisXTempMin.value
    return Math.max(selectedTempSource.tempMin, axisXTempMin.value) + idx
}

const getPointTempMax = (idx: number): number => {
    if (selectedTempSource == null) return axisXTempMax.value
    if (idx === 0) return Math.max(selectedTempSource.tempMin, axisXTempMin.value)
    if (idx === data.length - 1) return Math.min(selectedTempSource.tempMax, axisXTempMax.value)
    return Math.min(selectedTempSource.tempMax, axisXTempMax.value) - (data.length - 1 - idx)
}

const updatePointFromTable = (idx: number, newTemp: number, newDuty: number): void => {
    selectPointFromTable(idx)
    controlPointMotionForTempX(newTemp, idx)
    controlPointMotionForDutyY(newDuty, idx)
    refreshGraphAfterTableEdit(idx)
}

const refreshGraphAfterTableEdit = (_idx?: number): void => {
    createGraphicDataFromPointData()
    controlGraph.value?.setOption({
        series: [
            { id: 'a', data: data },
            { id: 'hit-area', data: data },
            { id: 'line-area', data: data },
        ],
        graphic: graphicData,
    })
    tableDataKey.value++
}

const incrementPointTemp = (idx: number): void => {
    const newTemp = Math.min(data[idx].value[0] + 0.1, getPointTempMax(idx))
    updatePointFromTable(idx, newTemp, data[idx].value[1])
}

const decrementPointTemp = (idx: number): void => {
    const newTemp = Math.max(data[idx].value[0] - 0.1, getPointTempMin(idx))
    updatePointFromTable(idx, newTemp, data[idx].value[1])
}

const incrementPointDuty = (idx: number): void => {
    if (idx === data.length - 1) return
    const newDuty = Math.min(data[idx].value[1] + 1, dutyMax)
    updatePointFromTable(idx, data[idx].value[0], newDuty)
}

const decrementPointDuty = (idx: number): void => {
    if (idx === data.length - 1) return
    const newDuty = Math.max(data[idx].value[1] - 1, dutyMin)
    updatePointFromTable(idx, data[idx].value[0], newDuty)
}

const handleTempScroll = (event: WheelEvent, idx: number): void => {
    event.preventDefault()
    if (event.deltaY < 0) incrementPointTemp(idx)
    else decrementPointTemp(idx)
}

const handleDutyScroll = (event: WheelEvent, idx: number): void => {
    event.preventDefault()
    if (event.deltaY < 0) incrementPointDuty(idx)
    else decrementPointDuty(idx)
}

const handleTempInput = (idx: number, value: number | null): void => {
    if (value == null || Number.isNaN(value) || idx === 0 || idx === data.length - 1) return
    const clampedTemp = Math.max(getPointTempMin(idx), Math.min(value, getPointTempMax(idx)))
    updatePointFromTable(idx, clampedTemp, data[idx].value[1])
}

const handleDutyInput = (idx: number, value: number | null): void => {
    if (value == null || Number.isNaN(value) || idx === data.length - 1) return
    const clampedDuty = Math.max(dutyMin, Math.min(value, dutyMax))
    updatePointFromTable(idx, data[idx].value[0], clampedDuty)
}

let repeatTimeout: ReturnType<typeof setTimeout> | null = null
let repeatInterval: ReturnType<typeof setInterval> | null = null
const REPEAT_DELAY = 400 // ms
const REPEAT_RATE = 75 // ms

const startRepeat = (action: () => void): void => {
    stopRepeat()
    action()
    repeatTimeout = setTimeout(() => {
        repeatInterval = setInterval(action, REPEAT_RATE)
    }, REPEAT_DELAY)
}

const stopRepeat = (): void => {
    if (repeatTimeout) {
        clearTimeout(repeatTimeout)
        repeatTimeout = null
    }
    if (repeatInterval) {
        clearInterval(repeatInterval)
        repeatInterval = null
    }
}

const addPointFromTable = (afterIdx: number): void => {
    if (data.length >= selectedTempSource!.profileMaxLength) return
    if (afterIdx >= data.length - 1) return

    const currentPoint = data[afterIdx].value
    const nextPoint = data[afterIdx + 1].value

    const tempGap = nextPoint[0] - currentPoint[0]
    const requiredGap = MIN_TEMP_SEPARATION * 2

    if (tempGap < requiredGap) {
        const deficit = requiredGap - tempGap

        let lowerMinTemp: number
        if (afterIdx === 0) {
            lowerMinTemp = Math.max(selectedTempSource!.tempMin, axisXTempMin.value)
        } else {
            lowerMinTemp = data[afterIdx - 1].value[0] + MIN_TEMP_SEPARATION
        }
        const lowerRoom = Math.max(0, currentPoint[0] - lowerMinTemp)

        let upperMaxTemp: number
        if (afterIdx + 1 === data.length - 1) {
            upperMaxTemp = Math.min(selectedTempSource!.tempMax, axisXTempMax.value)
        } else {
            upperMaxTemp = data[afterIdx + 2].value[0] - MIN_TEMP_SEPARATION
        }
        const upperRoom = Math.max(0, upperMaxTemp - nextPoint[0])

        if (lowerRoom + upperRoom < deficit) return

        const lowerMove = Math.min(lowerRoom, deficit)
        const upperMove = deficit - lowerMove
        if (lowerMove > 0) currentPoint[0] -= lowerMove
        if (upperMove > 0) nextPoint[0] += upperMove
    }

    const newTemp = (currentPoint[0] + nextPoint[0]) / 2
    const newDuty = Math.min(
        Math.max((currentPoint[1] + nextPoint[1]) / 2, currentPoint[1]),
        nextPoint[1],
    )

    data.splice(afterIdx + 1, 0, {
        value: [newTemp, newDuty],
        symbolSize: selectedSymbolSize,
        itemStyle: { color: selectedSymbolColor },
    })

    createGraphicDataFromPointData()
    // @ts-ignore
    option.series[0].data = data
    // @ts-ignore
    option.graphic = graphicData
    controlGraph.value?.setOption(option)

    selectedPointIndex.value = afterIdx + 1
    setTempAndDutyValues(afterIdx + 1)
    tableDataKey.value++
}

const removePointFromTable = (idx: number): void => {
    if (data.length <= selectedTempSource!.profileMinLength) return
    if (idx === 0 || idx === data.length - 1) return

    data.splice(idx, 1)
    selectedPointIndex.value = undefined
    hideTooltip()
    createGraphicDataFromPointData()
    // @ts-ignore
    option.series[0].data = data
    // @ts-ignore
    option.graphic = graphicData
    controlGraph.value?.setOption(option, { replaceMerge: ['series', 'graphic'], silent: true })
    tableDataKey.value++
}

const canRemovePoint = (idx: number): boolean => {
    return (
        data.length > selectedTempSource!.profileMinLength && idx !== 0 && idx !== data.length - 1
    )
}

const canAddPointAfter = (idx: number): boolean => {
    if (data.length >= selectedTempSource!.profileMaxLength) return false
    if (idx >= data.length - 1) return false

    const currentPoint = data[idx].value
    const nextPoint = data[idx + 1].value
    const tempGap = nextPoint[0] - currentPoint[0]
    const requiredGap = MIN_TEMP_SEPARATION * 2

    if (tempGap >= requiredGap) return true

    const deficit = requiredGap - tempGap

    let lowerMinTemp: number
    if (idx === 0) {
        lowerMinTemp = Math.max(selectedTempSource!.tempMin, axisXTempMin.value)
    } else {
        lowerMinTemp = data[idx - 1].value[0] + MIN_TEMP_SEPARATION
    }
    const lowerRoom = Math.max(0, currentPoint[0] - lowerMinTemp)

    let upperMaxTemp: number
    if (idx + 1 === data.length - 1) {
        upperMaxTemp = Math.min(selectedTempSource!.tempMax, axisXTempMax.value)
    } else {
        upperMaxTemp = data[idx + 2].value[0] - MIN_TEMP_SEPARATION
    }
    const upperRoom = Math.max(0, upperMaxTemp - nextPoint[0])

    return lowerRoom + upperRoom >= deficit
}

// Held at module scope so onUnmounted can reach them. The observer is created inside a
// delayed timeout, so unmounting before it fires would otherwise strand an observer that
// nothing can ever disconnect.
let resizeObserver: ResizeObserver | null = null
let debouncedUpdatePosition: _.DebouncedFunc<() => void> | null = null
// The drag circles only exist once createDraggableGraphics has run. A
// position-only update before that asks ECharts to create a graphic with no
// type, which throws and leaves the layer broken. The shell swaps its whole
// tree at 768px, so a narrow drag remounts this view and lands in that window
// on every resize event until the circles are back.
let graphicsCreated = false
let graphicsTimeout: ReturnType<typeof setTimeout> | null = null

graphicsTimeout = setTimeout(() => {
    // debounce because we need to wait for the graph to be rendered
    debouncedUpdatePosition = _.debounce(updatePosition, 200, { leading: false })
    resizeObserver = new ResizeObserver(debouncedUpdatePosition)
    resizeObserver.observe(controlGraph.value?.$el)
    createDraggableGraphics() // we need to create AFTER the element is visible and rendered
}, 500) // absorbs graph resizing and rendering timing differences across systems

const inputNumberTempMin = computed((): number => {
    if (selectedTempSource == null) {
        return axisXTempMin.value
    }
    // one degree of separation between points
    return (
        Math.max(selectedTempSource.tempMin, axisXTempMin.value) + (selectedPointIndex.value ?? 0)
    )
})

const inputNumberTempMax = computed((): number => {
    if (selectedTempSource == null) {
        return axisXTempMax.value
    }
    if (selectedPointIndex.value === 0) {
        return Math.max(selectedTempSource.tempMin, axisXTempMin.value)
    } else if (selectedPointIndex.value === data.length - 1) {
        return Math.min(selectedTempSource.tempMax, axisXTempMax.value)
    }
    return (
        Math.min(selectedTempSource.tempMax, axisXTempMax.value) -
        (data.length - 1 - (selectedPointIndex.value ?? 0))
    )
})

const inputAxisMinNumberMin = computed((): number => {
    return graphTempMinLimit
})

const inputAxisMinNumberMax = computed((): number => {
    return Math.min(graphTempMaxLimit, axisXTempMax.value - 20)
})

const inputAxisMaxNumberMin = computed((): number => {
    return Math.max(graphTempMinLimit, axisXTempMin.value + 20)
})

const inputAxisMaxNumberMax = computed((): number => {
    return graphTempMaxLimit
})

const tempScrolled = (event: WheelEvent): void => {
    if (selectedTemp.value == null) return
    if (event.deltaY < 0) {
        if (selectedTemp.value < inputNumberTempMax.value) selectedTemp.value += 1
    } else {
        if (selectedTemp.value > inputNumberTempMin.value) selectedTemp.value -= 1
    }
}
const dutyScrolled = (event: WheelEvent): void => {
    if (selectedDuty.value == null) return
    if (event.deltaY < 0) {
        if (selectedDuty.value < dutyMax) selectedDuty.value += 1
    } else {
        if (selectedDuty.value > dutyMin) selectedDuty.value -= 1
    }
}

const addScrollEventListeners = (): void => {
    // @ts-ignore
    document?.querySelector('.temp-input')?.addEventListener('wheel', tempScrolled)
    // @ts-ignore
    document?.querySelector('#selected-duty')?.addEventListener('wheel', dutyScrolled)
}

const updateResponsiveGraphHeight = (): void => {
    const graphEl = controlGraph.value?.$el as HTMLElement | undefined
    if (graphEl == null || wizardPanel.value == null || profileDisplay.value == null) return
    graphEl.style.height = wizardGraphHeight(
        wizardPanel.value.getBoundingClientRect().height,
        profileDisplay.value.getBoundingClientRect().height,
    )
}
const updatePosition = (): void => {
    if (!graphicsCreated) {
        return
    }
    controlGraph.value?.setOption({
        graphic: data.slice(0, data.length - 1).map((item, dataIndex) => ({
            id: dataIndex,
            position: controlGraph.value?.convertToPixel('grid', item.value),
        })),
    })
}

onMounted(async () => {
    watch(selectedPointIndex, (dataIndex) => {
        for (const [index, pointData] of data.entries()) {
            if (index === dataIndex) {
                pointData.symbolSize = selectedSymbolSize
                pointData.itemStyle.color = selectedSymbolColor
            } else {
                pointData.symbolSize = defaultSymbolSize
                pointData.itemStyle.color = defaultSymbolColor
            }
        }
        controlGraph.value?.setOption({
            series: [{ id: 'a', data: data }],
        })
    })
    window.addEventListener('resize', updateResponsiveGraphHeight)
    setTimeout(updateResponsiveGraphHeight)

    controlGraph.value?.chart?.on('dataZoom', updatePosition)
    window.addEventListener('resize', updatePosition)
    addScrollEventListeners()

    watch(axisXTempMin, (newValue: number) => {
        option.xAxis.min = newValue
        markAreaData[0] = [{ xAxis: newValue }, { xAxis: selectedTempSource!.tempMin }]
        afterPointDragging(0, [Math.max(selectedTempSource!.tempMin, newValue), data[0].value[1]])
        if (selectedPointIndex.value != null) {
            setTempAndDutyValues(selectedPointIndex.value)
        }
        // Graphic positions are computed before the axis updates, so refresh them here.
        // Updating the axis first animates less smoothly.
        controlGraph.value?.setOption({
            graphic: data.slice(0, data.length - 1).map((item, dataIndex) => ({
                id: dataIndex,
                type: 'circle',
                position: controlGraph.value?.convertToPixel('grid', item.value),
            })),
        })
    })
    watch(axisXTempMax, (newValue: number) => {
        option.xAxis.max = newValue
        markAreaData[1] = [{ xAxis: selectedTempSource!.tempMax }, { xAxis: newValue }]
        afterPointDragging(data.length - 1, [
            Math.min(selectedTempSource!.tempMax, newValue),
            data[data.length - 1].value[1],
        ])
        if (selectedPointIndex.value != null) {
            setTempAndDutyValues(selectedPointIndex.value)
        }
        // Graphic positions are computed before the axis updates, so refresh them here.
        // Updating the axis first animates less smoothly.
        controlGraph.value?.setOption({
            graphic: data.slice(0, data.length - 1).map((item, dataIndex) => ({
                id: dataIndex,
                type: 'circle',
                position: controlGraph.value?.convertToPixel('grid', item.value),
            })),
        })
    })
})
onUnmounted(() => {
    window.removeEventListener('resize', updateResponsiveGraphHeight)
    window.removeEventListener('resize', updatePosition)
    if (graphicsTimeout !== null) {
        clearTimeout(graphicsTimeout)
        graphicsTimeout = null
    }
    resizeObserver?.disconnect()
    resizeObserver = null
    debouncedUpdatePosition?.cancel()
    debouncedUpdatePosition = null
    graphicsCreated = false
})

const nextStep = () => {
    const speedProfile: Array<[number, number]> = []
    for (const pointData of data) {
        speedProfile.push(pointData.value)
    }
    emit('speedProfile', speedProfile)
    emit('tempMin', axisXTempMin.value)
    emit('tempMax', axisXTempMax.value)
    emit('nextStep', 10)
}
</script>

<template>
    <div ref="wizardPanel" class="flex flex-col w-[87vw]">
        <div ref="profileDisplay" class="bg-bg-one rounded-lg relative">
            <v-chart
                class="p-3"
                ref="controlGraph"
                :option="option"
                :autoresize="true"
                :manual-update="true"
                @contextmenu="deletePointFromLine"
                @zr:click="addPointToLine"
                @zr:contextmenu="deletePointFromLine"
            />
            <div
                class="absolute z-10 bg-bg-two/90 border border-border-one rounded-lg shadow-lg max-h-[calc(100vh-6rem)] overflow-y-auto"
                :class="tablePositionClasses"
            >
                <div
                    class="flex justify-between items-center px-2 py-1 border-b border-border-one sticky top-0 bg-bg-two/95"
                >
                    <span class="font-semibold text-text-color cursor-default">{{
                        t('views.profiles.points')
                    }}</span>
                    <UiButton
                        variant="ghost"
                        size="icon"
                        class="!h-7 !w-7 !p-0"
                        v-tooltip.top="t('views.profiles.moveTable')"
                        @click="cycleTablePosition"
                    >
                        <svg-icon type="mdi" :path="mdiArrowExpand" :size="16" class="rotate-90" />
                    </UiButton>
                </div>
                <table class="w-full">
                    <thead class="sticky top-7 bg-bg-two/95 cursor-default">
                        <tr class="text-text-color-secondary">
                            <th class="px-2 py-1 text-left">#</th>
                            <th class="px-1 py-1 text-center">{{ t('common.temperature') }}</th>
                            <th class="px-1 py-1 text-center">{{ t('common.duty') }}</th>
                            <th class="px-1 py-1 w-6"></th>
                        </tr>
                    </thead>
                    <tbody :key="tableDataKey">
                        <tr
                            v-for="(point, idx) in data"
                            :key="`${tableDataKey}-${idx}`"
                            class="group cursor-pointer"
                            :class="{
                                'bg-accent/30': idx === selectedPointIndex,
                                'hover:bg-bg-one/20':
                                    idx !== selectedPointIndex && idx !== data.length - 1,
                            }"
                            @click="selectPointFromTable(idx)"
                        >
                            <td class="px-2 py-0.5 text-text-color-secondary">
                                {{ idx + 1 }}
                            </td>

                            <td class="pr-2 py-1">
                                <div
                                    class="flex items-center justify-center gap-0.5"
                                    @wheel.prevent="
                                        idx !== 0 &&
                                        idx !== data.length - 1 &&
                                        handleTempScroll($event, idx)
                                    "
                                >
                                    <UiButton
                                        variant="ghost"
                                        size="icon"
                                        class="!h-5 !w-5 !p-0"
                                        :disabled="
                                            idx === 0 ||
                                            idx === data.length - 1 ||
                                            data[idx].value[0] <= getPointTempMin(idx)
                                        "
                                        @pointerdown.stop="
                                            startRepeat(() => decrementPointTemp(idx))
                                        "
                                        @pointerup.stop="stopRepeat"
                                        @pointerleave="stopRepeat"
                                    >
                                        <svg-icon type="mdi" :path="mdiMinus" :size="10" />
                                    </UiButton>
                                    <input
                                        type="number"
                                        class="table-input h-6 w-[3.75rem] rounded bg-transparent px-0.5 text-center text-text-color outline-none focus:bg-bg-one disabled:opacity-60"
                                        :value="point.value[0].toFixed(1)"
                                        :min="getPointTempMin(idx)"
                                        :max="getPointTempMax(idx)"
                                        step="0.1"
                                        :disabled="idx === 0 || idx === data.length - 1"
                                        @change="
                                            handleTempInput(
                                                idx,
                                                ($event.target as HTMLInputElement).valueAsNumber,
                                            )
                                        "
                                        @focus="selectPointFromTable(idx)"
                                    />
                                    <UiButton
                                        variant="ghost"
                                        size="icon"
                                        class="!h-5 !w-5 !p-0"
                                        :disabled="
                                            idx === 0 ||
                                            idx === data.length - 1 ||
                                            data[idx].value[0] >= getPointTempMax(idx)
                                        "
                                        @pointerdown.stop="
                                            startRepeat(() => incrementPointTemp(idx))
                                        "
                                        @pointerup.stop="stopRepeat"
                                        @pointerleave="stopRepeat"
                                    >
                                        <svg-icon type="mdi" :path="mdiPlus" :size="10" />
                                    </UiButton>
                                </div>
                            </td>

                            <td class="pr-2 py-1">
                                <div
                                    class="flex items-center justify-center gap-0.5"
                                    @wheel.prevent="
                                        idx !== data.length - 1 && handleDutyScroll($event, idx)
                                    "
                                >
                                    <UiButton
                                        variant="ghost"
                                        size="icon"
                                        class="!h-5 !w-5 !p-0"
                                        :disabled="
                                            idx === data.length - 1 || data[idx].value[1] <= dutyMin
                                        "
                                        @pointerdown.stop="
                                            startRepeat(() => decrementPointDuty(idx))
                                        "
                                        @pointerup.stop="stopRepeat"
                                        @pointerleave="stopRepeat"
                                    >
                                        <svg-icon type="mdi" :path="mdiMinus" :size="10" />
                                    </UiButton>
                                    <input
                                        type="number"
                                        class="table-input h-6 w-[3rem] rounded bg-transparent px-0.5 text-center text-text-color outline-none focus:bg-bg-one disabled:opacity-60"
                                        :value="point.value[1]"
                                        :min="dutyMin"
                                        :max="dutyMax"
                                        step="1"
                                        :disabled="idx === data.length - 1"
                                        @change="
                                            handleDutyInput(
                                                idx,
                                                ($event.target as HTMLInputElement).valueAsNumber,
                                            )
                                        "
                                        @focus="selectPointFromTable(idx)"
                                    />
                                    <UiButton
                                        variant="ghost"
                                        size="icon"
                                        class="!h-5 !w-5 !p-0"
                                        :disabled="
                                            idx === data.length - 1 || data[idx].value[1] >= dutyMax
                                        "
                                        @pointerdown.stop="
                                            startRepeat(() => incrementPointDuty(idx))
                                        "
                                        @pointerup.stop="stopRepeat"
                                        @pointerleave="stopRepeat"
                                    >
                                        <svg-icon type="mdi" :path="mdiPlus" :size="10" />
                                    </UiButton>
                                </div>
                            </td>

                            <td class="px-1 py-0.5">
                                <div class="flex gap-0.5 opacity-0 group-hover:opacity-100">
                                    <UiButton
                                        v-if="canAddPointAfter(idx)"
                                        variant="ghost"
                                        size="icon"
                                        class="!h-6 !w-6 !p-0 !text-success"
                                        v-tooltip.top="t('views.profiles.addPointAfter')"
                                        @click.stop="addPointFromTable(idx)"
                                    >
                                        <svg-icon
                                            type="mdi"
                                            :path="mdiPlusCircleOutline"
                                            :size="16"
                                        />
                                    </UiButton>
                                    <UiButton
                                        v-if="canRemovePoint(idx)"
                                        variant="ghost"
                                        size="icon"
                                        class="!h-6 !w-6 !p-0 !text-error"
                                        v-tooltip.top="t('views.profiles.removePoint')"
                                        @click.stop="removePointFromTable(idx)"
                                    >
                                        <svg-icon
                                            type="mdi"
                                            :path="mdiTrashCanOutline"
                                            :size="16"
                                        />
                                    </UiButton>
                                </div>
                            </td>
                        </tr>
                    </tbody>
                </table>
            </div>
        </div>
        <div class="flex flex-row justify-between mt-4">
            <UiNumberInput
                v-model="axisXTempMin"
                class="mx-4"
                :suffix="` ${t('common.tempUnit')}`"
                :min="inputAxisMinNumberMin"
                :max="inputAxisMinNumberMax"
                :step="5"
                :disabled="selectedTempSource == null"
                v-tooltip.top="t('views.profiles.minProfileTemp')"
            />
            <div class="flex flex-row items-center">
                <HelpIcon
                    class="p-2 mx-4"
                    :label="t('common.mouseActions')"
                    :text="t('views.profiles.graphProfileMouseActions')"
                />
                <span v-if="selectedLimitInfo != null" class="text-sm opacity-70">
                    {{ selectedLimitInfo.message }}
                </span>
            </div>
            <UiNumberInput
                v-model="axisXTempMax"
                class="mx-4"
                :suffix="` ${t('common.tempUnit')}`"
                :min="inputAxisMaxNumberMin"
                :max="inputAxisMaxNumberMax"
                :step="5"
                :disabled="selectedTempSource == null"
                v-tooltip.top="t('views.profiles.maxProfileTemp')"
            />
        </div>
        <div class="flex flex-row justify-between mt-4">
            <UiButton variant="ghost" class="w-24 bg-bg-one" @click="emit('nextStep', 8)">
                <svg-icon
                    class="outline-0"
                    type="mdi"
                    :path="mdiArrowLeft"
                    :size="deviceStore.getREMSize(1.5)"
                />
            </UiButton>
            <UiButton variant="ghost" class="w-24 bg-bg-one" @click="nextStep">
                {{ t('common.next') }}
            </UiButton>
        </div>
    </div>
</template>

<style scoped lang="scss">
.table-input::-webkit-outer-spin-button,
.table-input::-webkit-inner-spin-button {
    -webkit-appearance: none;
    margin: 0;
}
.table-input[type='number'] {
    -moz-appearance: textfield;
    appearance: textfield;
}
</style>

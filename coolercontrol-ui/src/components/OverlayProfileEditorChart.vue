<!--
  SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon'
import VChart from 'vue-echarts'
import { CHART_TEXT_REM, MARKER_TEXT_REM } from '@/components/chartScales.ts'
import { useRemSizedOption } from '@/composables/useRemSizedOption.ts'
import {
    mdiArrowTopRightBottomLeft,
    mdiDeleteOutline,
    mdiMinus,
    mdiPlus,
    mdiPlusCircleOutline,
} from '@mdi/js'
import UiButton from '@/shell/ui/UiButton.vue'
import { computed, onMounted, onUnmounted, ref, Ref, toRaw, watch, type WatchStopHandle } from 'vue'
import * as echarts from 'echarts/core'
import {
    DataZoomComponent,
    GraphicComponent,
    GridComponent,
    MarkAreaComponent,
    MarkPointComponent,
    TitleComponent,
    TooltipComponent,
} from 'echarts/components'
import { LineChart } from 'echarts/charts'
import { CanvasRenderer } from 'echarts/renderers'
import { UniversalTransition } from 'echarts/features'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { currentProfileDuty, interpolateOffsetProfile } from '@/shell/cooling/profileCurve.ts'
import { useThemeColorsStore } from '@/stores/ThemeColorsStore.ts'
import { useI18n } from 'vue-i18n'
import type { GraphicComponentLooseOption } from 'echarts/types/dist/shared'
import _ from 'lodash'
import { UID } from '@/models/Device.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import type { OverlayPosition } from '@/models/UISettings.ts'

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

const props = defineProps<{
    profileUID: UID
    // Set on a channel page, to compare the fan's live Actual duty with this overlay's output.
    channelDeviceUID?: string
    channelName?: string
}>()
const emit = defineEmits<{
    (e: 'changed', points: Array<[number, number]>): void
}>()

const deviceStore = useDeviceStore()
// The pinia proxy does not react to the shallowRef the status stream publishes with triggerRef.
const rawStore = toRaw(deviceStore.$state)
const settingsStore = useSettingsStore()
const colors = useThemeColorsStore()
const { t } = useI18n()

const currentProfile = computed(() =>
    settingsStore.profiles.find((profile) => profile.uid === props.profileUID)!,
)

const selectedDuty: Ref<number | undefined> = ref()
const selectedOffset: Ref<number | undefined> = ref()
const selectedPointIndex: Ref<number | undefined> = ref()
const tableDataKey: Ref<number> = ref(0)

const defaultSymbolSize: number = deviceStore.getREMSize(1.0)
const defaultSymbolColor: string = colors.themeColors.bg_two
const selectedSymbolSize: number = deviceStore.getREMSize(1.25)
const selectedSymbolColor: string = colors.themeColors.accent
const dutyMin: number = 0
const dutyMax: number = 100
const offsetMin: number = -100
const offsetMax: number = 100
const profileMinLength: number = 2
const profileMaxLength: number = 12
const defaultProfileLength = 2

interface PointData {
    value: [number, number]
    symbolSize: number
    itemStyle: {
        color: string
    }
}

const lineSpace = (
    startValue: number,
    stopValue: number,
    cardinality: number,
    precision: number,
): Array<number> => {
    const arr = []
    const step = (stopValue - startValue) / (cardinality - 1)
    for (let i = 0; i < cardinality; i++) {
        const value = startValue + step * i
        arr.push(deviceStore.round(value, precision))
    }
    return arr
}

const defaultDataValues = (): Array<PointData> => {
    const result: Array<PointData> = []
    const duties = lineSpace(dutyMin, dutyMax, defaultProfileLength, 0)
    const offsets = lineSpace(0, 0, defaultProfileLength, 0)
    for (const [index, duty] of duties.entries()) {
        result.push({
            value: [duty, offsets[index]],
            symbolSize: defaultSymbolSize,
            itemStyle: {
                color: defaultSymbolColor,
            },
        })
    }
    return result
}

const data: Array<PointData> = []
const initSeriesData = () => {
    data.length = 0
    if (
        currentProfile.value.offset_profile != null &&
        currentProfile.value.offset_profile.length > 1
    ) {
        for (const point of currentProfile.value.offset_profile) {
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

const collectPoints = (): Array<[number, number]> => {
    const points: Array<[number, number]> = []
    for (const pointData of data) {
        points.push(pointData.value)
    }
    return points
}

const graphicData: GraphicComponentLooseOption[] = []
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
            const duty = params.data.value[0].toFixed(0)
            const offsetValue = Math.round(params.data.value[1])
            const prefix = offsetValue >= 0 ? '+' : ''
            return (
                duty +
                t('common.percentUnit') +
                ' ' +
                prefix +
                offsetValue.toFixed(0) +
                t('common.percentUnit')
            )
        },
    },
    grid: {
        show: false,
        outerBoundsMode: 'same',
    },
    xAxis: {
        name: t('views.profiles.profileOutputDuty'),
        nameLocation: 'middle',
        nameTextStyle: {
            color: colors.themeColors.text_color_secondary,
        },
        min: dutyMin,
        max: dutyMax,
        type: 'value',
        splitNumber: 10,
        axisLabel: {
            color: colors.themeColors.text_color_secondary,
            formatter: (value: any): string => `${value}${t('common.percentUnit')}`,
        },
        axisLine: {
            onZero: false,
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
        name: t('views.profiles.offsetDuty'),
        nameLocation: 'middle',
        nameTextStyle: {
            color: colors.themeColors.text_color_secondary,
        },
        min: offsetMin,
        max: offsetMax,
        type: 'value',
        splitNumber: 10,
        cursor: 'no-drop',
        axisLabel: {
            color: colors.themeColors.text_color_secondary,
            formatter: (value: any): string => {
                const prefix = value > 0 ? '+' : ''
                return `${prefix}${value}${t('common.percentUnit')}`
            },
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
            yAxisIndex: 0,
            filterMode: 'none',
            preventDefaultMouseMove: false,
            zoomOnMouseWheel: 'ctrl',
            moveOnMouseWheel: false,
            minValueSpan: 20,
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
                disabled: true, // the draggable graphics on top block it
            },
            cursor: 'no-drop',
            data: data,
        },
        {
            id: 'hit-area',
            type: 'line',
            smooth: 0.0,
            symbol: 'none',
            lineStyle: {
                color: 'transparent',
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
                color: new echarts.graphic.LinearGradient(
                    0,
                    1,
                    0,
                    0, // set once the graph is rendered
                    [
                        {
                            offset: 0,
                            color: colors.convertColorToRGBA(colors.themeColors.accent, 0.8),
                        },
                        {
                            offset: 0.5,
                            color: colors.convertColorToRGBA(colors.themeColors.accent, 0.2),
                        },
                        {
                            offset: 1,
                            color: colors.convertColorToRGBA(colors.themeColors.accent, 0.8),
                        },
                    ],
                    true,
                ),
                origin: 0,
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
        grid: {
            top: deviceStore.getREMSize(0.7),
            left: deviceStore.getREMSize(1.5),
            right: deviceStore.getREMSize(1.2),
            bottom: deviceStore.getREMSize(1.7),
        },
        xAxis: {
            nameGap: deviceStore.getREMSize(1.0),
            nameTextStyle: { fontSize: deviceStore.getREMSize(CHART_TEXT_REM) },
            axisLabel: { fontSize: deviceStore.getREMSize(CHART_TEXT_REM) },
        },
        yAxis: {
            nameGap: deviceStore.getREMSize(2.0),
            nameTextStyle: { fontSize: deviceStore.getREMSize(CHART_TEXT_REM) },
            axisLabel: { fontSize: deviceStore.getREMSize(CHART_TEXT_REM) },
        },
        series: ['targetDutyLine', 'actualDutyLine'].map((id) => ({
            id,
            markPoint: { label: { fontSize: deviceStore.getREMSize(MARKER_TEXT_REM) } },
        })),
    }),
    () => controlGraph.value,
)

const controlPointMotionForDutyX = (posX: number, selectedPointIndex: number): void => {
    // Points stay at least 1% duty apart, so the index bounds each point's range.
    const minActivePosition = dutyMin + selectedPointIndex
    const maxActivePosition = dutyMax - (data.length - (selectedPointIndex + 1))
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
    emit('changed', collectPoints())
}

const controlPointMotionForOffsetY = (posY: number, selectedPointIndex: number): void => {
    if (posY < offsetMin) {
        posY = offsetMin
    } else if (posY > offsetMax) {
        posY = offsetMax
    }
    data[selectedPointIndex].value[1] = posY
    emit('changed', collectPoints())
}

// The base duty is not drawn: a third live line made the chart too busy to read.

interface LineValue {
    value: Array<number>
}
const targetDutyLineData: [LineValue, LineValue] = [{ value: [] }, { value: [] }]
const actualDutyLineData: [LineValue, LineValue] = [{ value: [] }, { value: [] }]

const hasChannelContext = props.channelDeviceUID != null && props.channelName != null

const tempOf = (tempSource?: { device_uid: string; temp_name: string }): number | undefined => {
    if (tempSource == null) return undefined
    const temp = deviceStore.currentDeviceStatus
        .get(tempSource.device_uid)
        ?.get(tempSource.temp_name)?.temp
    return temp != null ? Number(temp) : undefined
}

const liveBaseDuty = (): number | undefined => {
    const baseUID = currentProfile.value?.member_profile_uids[0]
    if (baseUID == null) return undefined
    const base = settingsStore.profiles.find((profile) => profile.uid === baseUID)
    if (base == null) return undefined
    return currentProfileDuty(base, settingsStore.profiles, tempOf)
}

// Reads the chart's points, not the saved profile, so the line follows an unsaved edit.
const liveTargetDuty = (baseDuty: number | undefined): number | undefined => {
    if (baseDuty == null) return undefined
    const offsetPoints = data.map((point): [number, number] => [point.value[0], point.value[1]])
    if (offsetPoints.length === 0) return undefined
    const offset = interpolateOffsetProfile(offsetPoints, baseDuty)
    return Math.min(dutyMax, Math.max(dutyMin, baseDuty + offset))
}

const liveActualDuty = (): number | undefined => {
    if (!hasChannelContext) return undefined
    const duty = deviceStore.currentDeviceStatus
        .get(props.channelDeviceUID!)
        ?.get(props.channelName!)?.duty
    if (duty == null) return undefined
    const value = Number.parseFloat(String(duty))
    return Number.isNaN(value) ? undefined : value
}

const actualDutyColor = (): string =>
    (hasChannelContext
        ? settingsStore.allUIDeviceSettings
              .get(props.channelDeviceUID!)
              ?.sensorsAndChannels.get(props.channelName!)?.color
        : undefined) || colors.themeColors.text_color

const setVerticalLine = (line: [LineValue, LineValue], duty: number | undefined): void => {
    if (duty == null) {
        line[0].value = []
        line[1].value = []
        return
    }
    line[0].value = [duty, offsetMin]
    line[1].value = [duty, offsetMax]
}

const markData = (duty: number | undefined, offset: number): Array<object> =>
    duty == null ? [] : [{ coord: [duty, offset], value: duty }]

// Mirrored near the offset axis ends: clear of the axis lines and of the curve around zero.
const TARGET_LABEL_OFFSET = 80
const ACTUAL_LABEL_OFFSET = -80

const dutyLabel = (key: string) => ({
    position: 'top' as const,
    fontSize: deviceStore.getREMSize(MARKER_TEXT_REM),
    rotate: 90,
    offset: [0, -2],
    formatter: (params: any): string =>
        params.value == null ? '' : `${t(key)} ${Number(params.value).toFixed(0)}%`,
    shadowColor: colors.themeColors.bg_one,
    shadowBlur: 10,
})

const currentLiveDuties = (): { target: number | undefined; actual: number | undefined } => {
    const target = liveTargetDuty(liveBaseDuty())
    const actual = liveActualDuty()
    setVerticalLine(targetDutyLineData, target)
    setVerticalLine(actualDutyLineData, actual)
    return { target, actual }
}

// The series share these arrays, so a full setOption elsewhere also redraws the current values.
const updateLiveLines = (): void => {
    const { target: targetDuty, actual: actualDuty } = currentLiveDuties()
    controlGraph.value?.setOption({
        series: [
            {
                id: 'targetDutyLine',
                data: targetDutyLineData,
                markPoint: { data: markData(targetDuty, TARGET_LABEL_OFFSET) },
            },
            {
                id: 'actualDutyLine',
                data: actualDutyLineData,
                markPoint: { data: markData(actualDuty, ACTUAL_LABEL_OFFSET) },
            },
        ],
    })
}

// Seeded with the current duties so the lines show on first paint: until vue-echarts commits
// this option, a setOption has no series to find.
const initialDuties = currentLiveDuties()
for (const line of [
    {
        id: 'targetDutyLine',
        data: targetDutyLineData,
        color: colors.themeColors.accent,
        type: 'dashed' as const,
        labelKey: 'views.profiles.targetDuty',
        duty: initialDuties.target,
        labelOffset: TARGET_LABEL_OFFSET,
    },
    {
        id: 'actualDutyLine',
        data: actualDutyLineData,
        color: actualDutyColor(),
        type: 'dotted' as const,
        labelKey: 'views.profiles.actualDuty',
        duty: initialDuties.actual,
        labelOffset: ACTUAL_LABEL_OFFSET,
    },
]) {
    // The option literal types its series from the editor's own point series, so a live line
    // pushed here does not fit that shape.
    ;(option.series as Array<any>).push({
        id: line.id,
        type: 'line',
        smooth: false,
        symbol: 'none',
        lineStyle: { color: line.color, width: 2, type: line.type },
        emphasis: { disabled: true },
        data: line.data,
        markPoint: {
            symbolSize: 0,
            label: { ...dutyLabel(line.labelKey), color: line.color },
            data: markData(line.duty, line.labelOffset),
        },
        z: 100,
        silent: true,
    })
}

const controlGraph = ref<InstanceType<typeof VChart> | null>(null)

const setDutyAndOffsetValues = (dataIndex: number): void => {
    selectedDuty.value = deviceStore.round(data[dataIndex].value[0])
    selectedOffset.value = deviceStore.round(data[dataIndex].value[1])
}

const onPointDragging = (dataIndex: number, posXY: [number, number]): void => {
    // Kept cheap: points snap to their allowed positions on drag end.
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
    controlPointMotionForDutyX(posXY[0], dataIndex)
    controlPointMotionForOffsetY(posXY[1], dataIndex)
    controlGraph.value?.setOption({
        series: [
            { id: 'a', data: data },
            { id: 'hit-area', data: data },
            { id: 'line-area', data: data },
        ],
        graphic: data.map((item, dataIndex) => ({
            id: dataIndex,
            type: 'circle',
            position: controlGraph.value?.convertToPixel('grid', item.value),
        })),
    })
    updateLiveLines()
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

const createWatcherOfDutyOffsetText = (): WatchStopHandle =>
    watch(
        [selectedDuty, selectedOffset],
        (newDutyAndOffset) => {
            if (selectedPointIndex.value == null) {
                return
            }
            controlPointMotionForDutyX(newDutyAndOffset[0]!, selectedPointIndex.value)
            controlPointMotionForOffsetY(newDutyAndOffset[1]!, selectedPointIndex.value)
            data.forEach(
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
            updateLiveLines()
        },
        { flush: 'post' },
    )
let dutyOffsetTextWatchStopper = createWatcherOfDutyOffsetText()

const createGraphicDataFromPointData = () => {
    const createGraphicDataForPoint = (dataIndex: number, posXY: [number, number]) => {
        return {
            id: dataIndex,
            type: 'circle',
            position: controlGraph.value?.convertToPixel('grid', posXY),
            shape: {
                cx: 0,
                cy: 0,
                r: selectedSymbolSize / 2 + 3, // margin to ease clicking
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
                // Not ondragend: ECharts fires it for the right button too, which broke deleting a
                // selected point. Neither handler reports the button (both give 0).
                const posXY = (controlGraph.value?.convertFromPixel('grid', [
                    (this as any).x,
                    (this as any).y,
                ]) as [number, number]) ?? [0, 0]
                afterPointDragging(dataIndex, posXY)
                setDutyAndOffsetValues(dataIndex)
                this.cursor = 'grab'
            },
            ondragend: function () {
                // Only ondragend fires when the point is dragged outside the graph.
                const [posX, posY] = (controlGraph.value?.convertFromPixel('grid', [
                    (this as any).x,
                    (this as any).y,
                ]) as [number, number]) ?? [0, 0]
                if (posX < dutyMin || posX > dutyMax || posY < offsetMin || posY > offsetMax) {
                    afterPointDragging(dataIndex, [posX, posY])
                    setDutyAndOffsetValues(dataIndex)
                    this.cursor = 'grab'
                }
            },
            onmouseover: function (eChartEvent: any) {
                if (eChartEvent?.event?.buttons !== 0) {
                    // buttons: 0=None, 1=Left, 2=Right
                    return
                }
                dutyOffsetTextWatchStopper()
                setDutyAndOffsetValues(dataIndex)
                selectedPointIndex.value = dataIndex
                showTooltip(dataIndex)
                this.cursor = 'grab'
            },
            onmouseout: function (eChartEvent: any) {
                if (eChartEvent?.event?.buttons !== 0) {
                    return
                }
                dutyOffsetTextWatchStopper()
                dutyOffsetTextWatchStopper = createWatcherOfDutyOffsetText()
                hideTooltip()
            },
            z: 100,
        }
    }
    graphicData.length = 0
    graphicData.push(
        ...data.map((item, dataIndex) => createGraphicDataForPoint(dataIndex, item.value)),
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
    if (data.length >= profileMaxLength) {
        return
    }
    selectedPointIndex.value = undefined
    const posXY = (controlGraph.value?.convertFromPixel('grid', [
        params.offsetX,
        params.offsetY,
    ]) as [number, number]) ?? [0, 0]
    // On hi-res graphs the converted offset can land past the axis bounds.
    posXY[1] = Math.min(Math.max(posXY[1], offsetMin), offsetMax)
    let indexToInsertAt = 1
    for (const [i, point] of data.entries()) {
        if (point.value[0] > posXY[0]) {
            indexToInsertAt = i
            break
        }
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
    // @ts-ignore
    option.series[2].areaStyle.color = new echarts.graphic.LinearGradient(
        0,
        0,
        0,
        controlGraph.value?.convertToPixel('grid', [0, -100])[1] ?? 100,
        [
            {
                offset: 0,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.8),
            },
            {
                offset: 0.5,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.3),
            },
            {
                offset: 1,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.8),
            },
        ],
        true,
    )
    controlGraph.value?.setOption(option)
    dutyOffsetTextWatchStopper()
    setDutyAndOffsetValues(indexToInsertAt)
    // Deferred until the graph has refreshed, or the selection does not take.
    setTimeout(() => (selectedPointIndex.value = indexToInsertAt), 50)
    setTimeout(() => showTooltip(indexToInsertAt), 350) // after the point animation
    updateLiveLines()
    tableDataKey.value++
    emit('changed', collectPoints())
}

const deletePointFromLine = (params: any) => {
    if (params.componentType !== 'graphic' || params.event?.target?.id == null) {
        if (params.stop) {
            params.stop() // suppresses the context menu
        }
        return
    }
    params.event.stop()
    if (data.length <= profileMinLength) {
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
    // Needed to remove the deleted point's graphic from the chart instance.
    // @ts-ignore
    option.series[0].data = data
    // @ts-ignore
    option.graphic = graphicData
    // @ts-ignore
    option.series[2].areaStyle.color = new echarts.graphic.LinearGradient(
        0,
        0,
        0,
        controlGraph.value?.convertToPixel('grid', [0, -100])[1] ?? 100,
        [
            {
                offset: 0,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.8),
            },
            {
                offset: 0.5,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.3),
            },
            {
                offset: 1,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.8),
            },
        ],
        true,
    )
    controlGraph.value?.setOption(option, { replaceMerge: ['series', 'graphic'], silent: true })
    updateLiveLines()
    tableDataKey.value++
    emit('changed', collectPoints())
}

const MIN_DUTY_SEPARATION = 1

// Persisted per profile: where the table sits out of the way depends on that profile's curve.
const tablePosition = computed({
    get: () => settingsStore.pointsTablePosition(props.profileUID),
    set: (position: OverlayPosition) =>
        settingsStore.setPointsTablePosition(props.profileUID, position),
})

const cycleTablePosition = () => {
    tablePosition.value = tablePosition.value === 'top-left' ? 'bottom-right' : 'top-left'
}

const selectPointFromTable = (idx: number): void => {
    dutyOffsetTextWatchStopper()
    selectedPointIndex.value = idx
    setDutyAndOffsetValues(idx)
}

const getPointDutyMin = (idx: number): number => {
    return dutyMin + idx
}

const getPointDutyMax = (idx: number): number => {
    if (idx === 0) return dutyMin
    if (idx === data.length - 1) return dutyMax
    return dutyMax - (data.length - 1 - idx)
}

const updatePointFromTable = (idx: number, newDuty: number, newOffset: number): void => {
    selectPointFromTable(idx)
    controlPointMotionForDutyX(newDuty, idx)
    controlPointMotionForOffsetY(newOffset, idx)
    refreshGraphAfterTableEdit()
}

const refreshGraphAfterTableEdit = (): void => {
    createGraphicDataFromPointData()
    controlGraph.value?.setOption({
        series: [
            { id: 'a', data: data },
            { id: 'hit-area', data: data },
            { id: 'line-area', data: data },
        ],
        graphic: graphicData,
    })
    updateLiveLines()
    tableDataKey.value++
}

const incrementPointDuty = (idx: number): void => {
    const newDuty = Math.min(data[idx].value[0] + 1, getPointDutyMax(idx))
    updatePointFromTable(idx, newDuty, data[idx].value[1])
}

const decrementPointDuty = (idx: number): void => {
    const newDuty = Math.max(data[idx].value[0] - 1, getPointDutyMin(idx))
    updatePointFromTable(idx, newDuty, data[idx].value[1])
}

const incrementPointOffset = (idx: number): void => {
    const newOffset = Math.min(data[idx].value[1] + 1, offsetMax)
    updatePointFromTable(idx, data[idx].value[0], newOffset)
}

const decrementPointOffset = (idx: number): void => {
    const newOffset = Math.max(data[idx].value[1] - 1, offsetMin)
    updatePointFromTable(idx, data[idx].value[0], newOffset)
}

const handleDutyTableScroll = (event: WheelEvent, idx: number): void => {
    event.preventDefault()
    if (event.deltaY < 0) incrementPointDuty(idx)
    else decrementPointDuty(idx)
}

const handleOffsetTableScroll = (event: WheelEvent, idx: number): void => {
    event.preventDefault()
    if (event.deltaY < 0) incrementPointOffset(idx)
    else decrementPointOffset(idx)
}

const handleDutyTableInput = (idx: number, value: number | null): void => {
    if (value == null || Number.isNaN(value) || idx === 0 || idx === data.length - 1) return
    const clampedDuty = Math.max(getPointDutyMin(idx), Math.min(value, getPointDutyMax(idx)))
    updatePointFromTable(idx, clampedDuty, data[idx].value[1])
}

const handleOffsetTableInput = (idx: number, value: number | null): void => {
    if (value == null || Number.isNaN(value)) return
    const clampedOffset = Math.max(offsetMin, Math.min(value, offsetMax))
    updatePointFromTable(idx, data[idx].value[0], clampedOffset)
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
    if (data.length >= profileMaxLength) return
    if (afterIdx >= data.length - 1) return

    const currentPoint = data[afterIdx].value
    const nextPoint = data[afterIdx + 1].value

    const dutyGap = nextPoint[0] - currentPoint[0]
    const requiredGap = MIN_DUTY_SEPARATION * 2

    if (dutyGap < requiredGap) {
        const deficit = requiredGap - dutyGap

        let lowerMinDuty: number
        if (afterIdx === 0) {
            lowerMinDuty = dutyMin
        } else {
            lowerMinDuty = data[afterIdx - 1].value[0] + MIN_DUTY_SEPARATION
        }
        const lowerRoom = Math.max(0, currentPoint[0] - lowerMinDuty)

        let upperMaxDuty: number
        if (afterIdx + 1 === data.length - 1) {
            upperMaxDuty = dutyMax
        } else {
            upperMaxDuty = data[afterIdx + 2].value[0] - MIN_DUTY_SEPARATION
        }
        const upperRoom = Math.max(0, upperMaxDuty - nextPoint[0])

        if (lowerRoom + upperRoom < deficit) return

        const lowerMove = Math.min(lowerRoom, deficit)
        const upperMove = deficit - lowerMove
        if (lowerMove > 0) currentPoint[0] -= lowerMove
        if (upperMove > 0) nextPoint[0] += upperMove
    }

    const newDuty = (currentPoint[0] + nextPoint[0]) / 2
    const newOffset = (currentPoint[1] + nextPoint[1]) / 2

    data.splice(afterIdx + 1, 0, {
        value: [newDuty, newOffset],
        symbolSize: selectedSymbolSize,
        itemStyle: { color: selectedSymbolColor },
    })

    createGraphicDataFromPointData()
    // @ts-ignore
    option.series[0].data = data
    // @ts-ignore
    option.graphic = graphicData
    // @ts-ignore
    option.series[2].areaStyle.color = new echarts.graphic.LinearGradient(
        0,
        0,
        0,
        controlGraph.value?.convertToPixel('grid', [0, -100])[1] ?? 100,
        [
            {
                offset: 0,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.8),
            },
            {
                offset: 0.5,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.3),
            },
            {
                offset: 1,
                color: colors.convertColorToRGBA(colors.themeColors.accent, 0.8),
            },
        ],
        true,
    )
    controlGraph.value?.setOption(option)

    selectedPointIndex.value = afterIdx + 1
    setDutyAndOffsetValues(afterIdx + 1)
    updateLiveLines()
    tableDataKey.value++
    emit('changed', collectPoints())
}

const removePointFromTable = (idx: number): void => {
    if (data.length <= profileMinLength) return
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
    updateLiveLines()
    tableDataKey.value++
    emit('changed', collectPoints())
}

const canRemovePoint = (idx: number): boolean => {
    return data.length > profileMinLength && idx !== 0 && idx !== data.length - 1
}

const canAddPointAfter = (idx: number): boolean => {
    if (data.length >= profileMaxLength) return false
    if (idx >= data.length - 1) return false

    const currentPoint = data[idx].value
    const nextPoint = data[idx + 1].value
    const dutyGap = nextPoint[0] - currentPoint[0]
    const requiredGap = MIN_DUTY_SEPARATION * 2

    if (dutyGap >= requiredGap) return true

    const deficit = requiredGap - dutyGap
    let lowerMinDuty: number
    if (idx === 0) {
        lowerMinDuty = dutyMin
    } else {
        lowerMinDuty = data[idx - 1].value[0] + MIN_DUTY_SEPARATION
    }
    const lowerRoom = Math.max(0, currentPoint[0] - lowerMinDuty)

    let upperMaxDuty: number
    if (idx + 1 === data.length - 1) {
        upperMaxDuty = dutyMax
    } else {
        upperMaxDuty = data[idx + 2].value[0] - MIN_DUTY_SEPARATION
    }
    const upperRoom = Math.max(0, upperMaxDuty - nextPoint[0])

    return lowerRoom + upperRoom >= deficit
}

const dutyScrolled = (event: WheelEvent): void => {
    if (selectedDuty.value == null) return
    if (event.deltaY < 0) {
        if (selectedDuty.value < dutyMax) selectedDuty.value += 1
    } else {
        if (selectedDuty.value > dutyMin) selectedDuty.value -= 1
    }
}
const offsetScrolled = (event: WheelEvent): void => {
    if (selectedOffset.value == null) return
    if (event.deltaY < 0) {
        if (selectedOffset.value < offsetMax) selectedOffset.value += 1
    } else {
        if (selectedOffset.value > offsetMin) selectedOffset.value -= 1
    }
}
const updateResponsiveGraphHeight = (): void => {
    const graphEl = document.getElementById('control-graph')
    const controlPanel = document.getElementById('control-panel')
    if (graphEl != null && controlPanel != null) {
        const panelHeight = controlPanel.getBoundingClientRect().height
        // 56 px is one row of controls; taller means the panel wrapped.
        if (panelHeight > 56) {
            graphEl.style.height = `max(calc(100vh - (${panelHeight}px + 4.5rem)), 20rem)`
        } else {
            // 4rem panel height + 4rem for duty/temp bar
            graphEl.style.height = 'max(calc(100vh - 8rem), 20rem)'
        }
        controlGraph.value?.setOption({
            series: [
                {
                    id: 'line-area',
                    areaStyle: {
                        color: new echarts.graphic.LinearGradient(
                            0,
                            0,
                            0,
                            controlGraph.value?.convertToPixel('grid', [0, -100])[1],
                            [
                                {
                                    offset: 0,
                                    color: colors.convertColorToRGBA(
                                        colors.themeColors.accent,
                                        0.8,
                                    ),
                                },
                                {
                                    offset: 0.5,
                                    color: colors.convertColorToRGBA(
                                        colors.themeColors.accent,
                                        0.3,
                                    ),
                                },
                                {
                                    offset: 1,
                                    color: colors.convertColorToRGBA(
                                        colors.themeColors.accent,
                                        0.8,
                                    ),
                                },
                            ],
                            true,
                        ),
                    },
                },
            ],
        })
    }
}
const updatePosition = (): void => {
    if (!graphicsCreated) {
        return
    }
    controlGraph.value?.setOption({
        graphic: data.map((item, dataIndex) => ({
            id: dataIndex,
            position: controlGraph.value?.convertToPixel('grid', item.value),
        })),
    })
}

// Measured against the rendered grid; insets stay constant (fixed tick format, rem-scaled fonts
// and paddings).
const tablePositionClasses = computed(() => ({
    'left-[8.75rem] top-[3.25rem]': tablePosition.value === 'top-left',
    // Clears the x-axis name and the last duty label below and right of the plot area.
    'bottom-[7rem] right-[7rem]': tablePosition.value === 'bottom-right',
}))

const addScrollEventListeners = (): void => {
    // @ts-ignore
    document?.querySelector('.duty-input')?.addEventListener('wheel', dutyScrolled)
    // @ts-ignore
    document?.querySelector('.offset-input')?.addEventListener('wheel', offsetScrolled)
}

// Module scope so onUnmounted can reach them: the observer is created in a delayed timeout, and
// unmounting before it fires would strand an observer nothing can disconnect.
let resizeObserver: ResizeObserver | null = null
let debouncedUpdatePosition: _.DebouncedFunc<() => void> | null = null
// A position-only update before createDraggableGraphics asks ECharts to create a graphic with no
// type, which throws and leaves the layer broken. The shell swaps its whole tree at 768px, so a
// narrow drag remounts this view and hits that window on every resize until the circles are back.
let graphicsCreated = false
let graphicsTimeout: ReturnType<typeof setTimeout> | null = null

onMounted(async () => {
    // First values are already in the option, so nothing is drawn here.
    watch(rawStore.currentDeviceStatus, () => updateLiveLines())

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

    graphicsTimeout = setTimeout(() => {
        // Debounced: positions are only valid once the graph has rendered.
        debouncedUpdatePosition = _.debounce(updatePosition, 200, { leading: false })
        resizeObserver = new ResizeObserver(debouncedUpdatePosition)
        resizeObserver.observe(controlGraph.value?.$el)
        createDraggableGraphics() // needs the element visible and rendered
    }, 500) // the graph resizes after mount, so creation needs a long delay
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
</script>

<template>
    <div id="profile-display" class="flex flex-col h-full relative">
        <div class="relative">
            <v-chart
                id="control-graph"
                class="pt-6 pr-11 pl-4 pb-6"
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
                        class="!h-7 !w-7"
                        v-tooltip.top="t('views.profiles.moveTable')"
                        @click="cycleTablePosition"
                    >
                        <svg-icon type="mdi" :path="mdiArrowTopRightBottomLeft" :size="14" />
                    </UiButton>
                </div>
                <table class="w-full">
                    <thead class="sticky top-7 bg-bg-two/95 cursor-default">
                        <tr class="text-text-color-secondary">
                            <th class="px-2 py-1 text-left">#</th>
                            <th class="px-1 py-1 text-center">{{ t('common.duty') }}</th>
                            <th class="px-1 py-1 text-center">{{ t('common.offset') }}</th>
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
                                'hover:bg-bg-one/20': idx !== selectedPointIndex,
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
                                        handleDutyTableScroll($event, idx)
                                    "
                                >
                                    <UiButton
                                        variant="ghost"
                                        size="icon"
                                        class="!h-5 !w-5"
                                        :disabled="
                                            idx === 0 ||
                                            idx === data.length - 1 ||
                                            data[idx].value[0] <= getPointDutyMin(idx)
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
                                        :value="point.value[0].toFixed(0)"
                                        :min="getPointDutyMin(idx)"
                                        :max="getPointDutyMax(idx)"
                                        step="1"
                                        :disabled="idx === 0 || idx === data.length - 1"
                                        @change="
                                            handleDutyTableInput(
                                                idx,
                                                ($event.target as HTMLInputElement).valueAsNumber,
                                            )
                                        "
                                        @focus="selectPointFromTable(idx)"
                                    />
                                    <UiButton
                                        variant="ghost"
                                        size="icon"
                                        class="!h-5 !w-5"
                                        :disabled="
                                            idx === 0 ||
                                            idx === data.length - 1 ||
                                            data[idx].value[0] >= getPointDutyMax(idx)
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

                            <td class="pr-2 py-1">
                                <div
                                    class="flex items-center justify-center gap-0.5"
                                    @wheel.prevent="handleOffsetTableScroll($event, idx)"
                                >
                                    <UiButton
                                        variant="ghost"
                                        size="icon"
                                        class="!h-5 !w-5"
                                        :disabled="data[idx].value[1] <= offsetMin"
                                        @pointerdown.stop="
                                            startRepeat(() => decrementPointOffset(idx))
                                        "
                                        @pointerup.stop="stopRepeat"
                                        @pointerleave="stopRepeat"
                                    >
                                        <svg-icon type="mdi" :path="mdiMinus" :size="10" />
                                    </UiButton>
                                    <input
                                        type="number"
                                        class="table-input h-6 w-[3.5rem] rounded bg-transparent px-0.5 text-center text-text-color outline-none focus:bg-bg-one disabled:opacity-60"
                                        :value="(Math.round(point.value[1]) || 0).toFixed(0)"
                                        :min="offsetMin"
                                        :max="offsetMax"
                                        step="1"
                                        @change="
                                            handleOffsetTableInput(
                                                idx,
                                                ($event.target as HTMLInputElement).valueAsNumber,
                                            )
                                        "
                                        @focus="selectPointFromTable(idx)"
                                    />
                                    <UiButton
                                        variant="ghost"
                                        size="icon"
                                        class="!h-5 !w-5"
                                        :disabled="data[idx].value[1] >= offsetMax"
                                        @pointerdown.stop="
                                            startRepeat(() => incrementPointOffset(idx))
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
                                        class="!h-6 !w-6 !text-success"
                                        v-tooltip.top="t('views.profiles.addPointAfter')"
                                        @click.stop="addPointFromTable(idx)"
                                    >
                                        <svg-icon
                                            type="mdi"
                                            :path="mdiPlusCircleOutline"
                                            :size="14"
                                        />
                                    </UiButton>
                                    <UiButton
                                        v-if="canRemovePoint(idx)"
                                        variant="ghost"
                                        size="icon"
                                        class="!h-6 !w-6 !text-error"
                                        v-tooltip.top="t('views.profiles.removePoint')"
                                        @click.stop="removePointFromTable(idx)"
                                    >
                                        <svg-icon type="mdi" :path="mdiDeleteOutline" :size="14" />
                                    </UiButton>
                                </div>
                            </td>
                        </tr>
                    </tbody>
                </table>
            </div>
        </div>
    </div>
</template>

<style scoped lang="scss">
#control-graph {
    overflow: hidden;
    // Initial value: updateResponsiveGraphHeight overrides it.
    height: max(calc(100vh - 8rem), 20rem);
}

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

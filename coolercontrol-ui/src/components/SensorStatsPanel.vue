<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import { mdiArrowTopRightBottomLeft, mdiClose, mdiRefresh } from '@mdi/js'
import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { DataType, getLocalizedDataType } from '@/models/Dashboard.ts'
import type { UID } from '@/models/Device.ts'
import type { ChannelAttribute } from '@/models/ChannelAttributes.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { useCalibrationStore } from '@/stores/CalibrationStore.ts'
import { useLifetimeStats } from '@/composables/useLifetimeStats.ts'
import { useStatFormat } from '@/composables/useStatFormat.ts'
import {
    formatSpan,
    type WindowLineStats,
    type WindowStatsPayload,
} from '@/components/chartStats.ts'
import {
    attributeLabel,
    formatAttributeValue,
    limitColor,
    type LimitLine,
} from '@/components/channelAttributes.ts'
import {
    channelDetail,
    edgeDecimals,
    STALL_POLLS_MIN,
    stallDutyMinOf,
    type LineDetail,
    type TimeInRange,
    type TimeInRangeBand,
} from '@/components/windowDetail.ts'
import { useThemeColorsStore } from '@/stores/ThemeColorsStore.ts'
import { groupDigits } from '@/shell/digitGroups.ts'
import HelpIcon from '@/components/info/HelpIcon.vue'
import UiButton from '@/shell/ui/UiButton.vue'
import UiToggleGroup, { type UiToggleOption } from '@/shell/ui/UiToggleGroup.vue'

interface Props {
    payload: WindowStatsPayload | null
    rangeMinutes: number
    attributes: Array<ChannelAttribute>
    // The limits drawn on the chart, matched to their rows by sysfs name.
    limitLines: Array<LimitLine>
}

const props = defineProps<Props>()
const emit = defineEmits<{ (e: 'refreshAttributes'): void }>()
const settingsStore = useSettingsStore()
const deviceStore = useDeviceStore()
const { t } = useI18n()
const { displayOf } = useLifetimeStats()
const { formatStat, formatJitter, unitSuffix, windowLabelOf } = useStatFormat()

const lines = computed((): Array<WindowLineStats> => props.payload?.lines ?? [])
// The unit an rpm line's label names, undefined for a speed and for the other lines.
const unitOf = (line: WindowLineStats): string | undefined =>
    line.dataType === DataType.RPM
        ? settingsStore.channelUnit(line.deviceUID, line.channelName)
        : undefined
// The panel is for one channel, so its driver limits are in that channel's unit.
const fanUnit = computed((): string | undefined =>
    lines.value.length === 0
        ? undefined
        : settingsStore.channelUnit(lines.value[0].deviceUID, lines.value[0].channelName),
)
const colors = useThemeColorsStore()

interface AttributeMark {
    // The line colour when the attribute is drawn and on the chart.
    color: string | null
    // Drawn, but outside the scale's current range (a 110 °C limit on a 0 to 100 axis).
    offChart: boolean
}
const attributeMarks = computed((): Map<string, AttributeMark> => {
    const marks = new Map<string, AttributeMark>()
    for (const line of props.limitLines) {
        const range = props.payload?.scaleRanges[line.scale]
        const offChart = range != null && (line.value < range[0] || line.value > range[1])
        marks.set(line.name, {
            color: offChart ? null : limitColor(line.severity, colors.themeColors),
            offChart,
        })
    }
    return marks
})
const positionClasses = computed((): string =>
    settingsStore.sensorStatsPanelPosition === 'top-left'
        ? 'top-4 left-[4.5rem]'
        : 'bottom-12 right-[6rem]',
)
const windowLabel = computed((): string => windowLabelOf(props.payload, props.rangeMinutes))

const statRows = [
    { key: 'min', label: 'components.chartStats.min' },
    { key: 'max', label: 'components.chartStats.max' },
    { key: 'avg', label: 'components.chartStats.avg' },
] as const

const calibrationStore = useCalibrationStore()
const stallDutyMin = (deviceUID: UID, channelName: string): number => {
    const status = calibrationStore.statusFor(deviceUID, channelName)
    return stallDutyMinOf(status?.phase === 'completed' ? status.calibration : undefined)
}

// The behaviour rows, keyed by line name. They read the device's status history over the same
// window as the other stats, so they follow the time range and zoom. Time in range is the
// exception: it covers the whole history.
const details = computed((): Map<string, LineDetail> => {
    const result = new Map<string, LineDetail>()
    const payload = props.payload
    if (payload == null) return result
    const channels = new Map<string, Array<WindowLineStats>>()
    for (const line of payload.lines) {
        const key = `${line.deviceUID}::${line.channelName}`
        const channelLines = channels.get(key)
        if (channelLines == null) {
            channels.set(key, [line])
        } else {
            channelLines.push(line)
        }
    }
    const devices = [...deviceStore.allDevices()]
    for (const channelLines of channels.values()) {
        const { deviceUID, channelName } = channelLines[0]
        const device = devices.find((d) => d.uid === deviceUID)
        if (device == null) continue
        const byType = channelDetail(
            device.status_history,
            channelName,
            channelLines.map((line) => line.dataType),
            payload.sampleRange,
            {
                precision: settingsStore.frequencyPrecision,
                pollSeconds: settingsStore.ccSettings.poll_rate,
                stallDutyMin: stallDutyMin(deviceUID, channelName),
            },
        )
        for (const line of channelLines) {
            const detail = byType.get(line.dataType)
            if (detail != null) result.set(line.lineName, detail)
        }
    }
    return result
})

const formatShare = (share: number | null | undefined): string => {
    if (share == null) return '-'
    const percent = Math.round(share * 100)
    const unit = t('common.percentUnit')
    return percent === 0 && share > 0 ? `<1${unit}` : `${percent}${unit}`
}
const formatChanges = (detail: LineDetail | undefined): string => {
    if (detail?.directionChanges == null) return '-'
    if (detail.directionChangesPerMinute == null) return String(detail.directionChanges)
    return t('components.statsPanel.changesValue', {
        count: detail.directionChanges,
        rate: detail.directionChangesPerMinute.toFixed(1),
    })
}
const formatStalls = (detail: LineDetail | undefined): string => {
    const stalls = detail?.stalls
    if (stalls == null) return '-'
    if (stalls.count === 0) return t('components.statsPanel.stallsNone')
    return t('components.statsPanel.stallsValue', {
        count: stalls.count,
        duration: formatSpan(stalls.seconds),
    })
}

// The panel shows one line at a time, which keeps a fan's list short; fans start on their speed.
const selectedLineName = ref<string>('')
const activeLine = computed(
    (): WindowLineStats | undefined =>
        lines.value.find((line) => line.lineName === selectedLineName.value) ??
        lines.value.find((line) => line.dataType === DataType.RPM) ??
        lines.value[0],
)
const shownLines = computed((): Array<WindowLineStats> =>
    activeLine.value == null ? [] : [activeLine.value],
)
const lineOptions = computed((): Array<UiToggleOption> =>
    lines.value.map((line) => ({
        label: unitOf(line) ?? getLocalizedDataType(line.dataType),
        value: line.lineName,
    })),
)
interface DetailRow {
    key: string
    label: string
    help: string
    value: string
    warn: boolean
}
// Window-only rows for the active line; their since-start cell stays empty.
const detailRows = computed((): Array<DetailRow> => {
    const line = activeLine.value
    if (line == null) return []
    const detail = details.value.get(line.lineName)
    const rows: Array<DetailRow> = [
        {
            key: 'jitter',
            label: t('components.statsPanel.jitter'),
            help: t('components.statsPanel.jitterHelp'),
            value: formatJitter(line.stats?.jitter, line),
            warn: false,
        },
    ]
    if (line.dataType === DataType.DUTY) {
        rows.push({
            key: 'directionChanges',
            label: t('components.statsPanel.directionChanges'),
            help: t('components.statsPanel.directionChangesHelp'),
            value: formatChanges(detail),
            warn: false,
        })
    }
    // Stopped and stalled are a fan's states: a flow or a pressure has neither.
    const isFan = !settingsStore.isUnitSensor(line.deviceUID, line.channelName)
    if (line.dataType === DataType.RPM && isFan) {
        rows.push({
            key: 'stopped',
            label: t('components.statsPanel.stopped'),
            help: t('components.statsPanel.stoppedHelp'),
            value: formatShare(detail?.stoppedShare),
            warn: false,
        })
        if (detail?.stalls != null) {
            rows.push({
                key: 'stalls',
                label: t('components.statsPanel.stalls'),
                help: t('components.statsPanel.stallsHelp', {
                    polls: STALL_POLLS_MIN,
                    duty: stallDutyMin(line.deviceUID, line.channelName),
                }),
                value: formatStalls(detail),
                warn: detail.stalls.count > 0,
            })
        }
    }
    return rows
})
const activeTimeInRange = computed((): TimeInRange | null =>
    activeLine.value == null
        ? null
        : (details.value.get(activeLine.value.lineName)?.timeInRange ?? null),
)
// How much history the bars cover: less than the full hour after a start or a wake.
const timeInRangeLabel = computed((): string => {
    const readings = activeTimeInRange.value?.readings ?? 0
    const minutes = Math.round((readings * settingsStore.ccSettings.poll_rate) / 60)
    return t('components.chartStats.lastMinutes', { minutes: Math.max(1, minutes) })
})
// The longest bar's share. At least one band holds a reading, so it is above zero.
const peakShare = computed((): number =>
    Math.max(...(activeTimeInRange.value?.bands ?? []).map((band) => band.share)),
)
const formatBand = (band: TimeInRangeBand, width: number, line: WindowLineStats): string => {
    const decimals = edgeDecimals(width)
    const range = t('components.statsPanel.band', {
        from: groupDigits(band.from.toFixed(decimals)),
        to: groupDigits(band.to.toFixed(decimals)),
    })
    return range + unitSuffix(line)
}

const movePanel = (): void => {
    settingsStore.sensorStatsPanelPosition =
        settingsStore.sensorStatsPanelPosition === 'top-left' ? 'bottom-right' : 'top-left'
}
</script>

<template>
    <div
        class="absolute z-10 max-h-[calc(100%-2rem)] w-[21rem] max-w-[calc(100%-6rem)] overflow-y-auto rounded-lg border border-border-one bg-bg-two text-sm shadow-lg"
        :class="positionClasses"
    >
        <div
            class="sticky top-0 z-10 flex items-center gap-1 border-b border-border-one bg-bg-two py-1 pl-3 pr-1"
        >
            <span class="flex-1 font-semibold">{{ t('components.chartStats.title') }}</span>
            <UiToggleGroup
                v-if="activeLine != null && lineOptions.length > 1"
                size="sm"
                class="mr-1"
                :aria-label="t('components.statsPanel.line')"
                :model-value="activeLine.lineName"
                :options="lineOptions"
                @update:model-value="selectedLineName = $event"
            />
            <UiButton
                variant="ghost"
                size="icon"
                class="!h-7 !w-7"
                :aria-label="t('components.statsPanel.moveCorner')"
                v-tooltip.top="t('components.statsPanel.moveCorner')"
                @click="movePanel"
            >
                <svg-icon
                    type="mdi"
                    :path="mdiArrowTopRightBottomLeft"
                    :size="deviceStore.getREMSize(1)"
                />
            </UiButton>
            <UiButton
                variant="ghost"
                size="icon"
                class="!h-7 !w-7"
                :aria-label="t('components.statsPanel.hide')"
                v-tooltip.top="t('components.statsPanel.hide')"
                @click="settingsStore.sensorStatsPanelVisible = false"
            >
                <svg-icon type="mdi" :path="mdiClose" :size="deviceStore.getREMSize(1)" />
            </UiButton>
        </div>
        <table class="w-full tabular-nums">
            <thead>
                <tr class="text-xs text-text-color-secondary">
                    <th class="w-[40%] pb-0.5 pl-3 pr-2 pt-1.5"></th>
                    <th class="px-2 pb-0.5 pt-1.5 text-right font-medium">{{ windowLabel }}</th>
                    <th class="pl-2 pr-3 pb-0.5 pt-1.5 text-right font-medium">
                        <span class="inline-flex items-center gap-1">
                            {{ t('components.chartStats.sinceStart') }}
                            <HelpIcon
                                :text="t('components.chartStats.sinceStartHelp')"
                                :size="0.9"
                            />
                        </span>
                    </th>
                </tr>
            </thead>
            <tbody v-for="line in shownLines" :key="line.lineName">
                <tr>
                    <th
                        class="hyphens-auto pl-3 pr-2 py-0.5 text-left font-normal text-text-color-secondary"
                    >
                        {{ t('components.chartStats.now') }}
                    </th>
                    <td colspan="2" class="px-3 py-0.5 text-center font-semibold">
                        {{ formatStat(line.latest, line) }}
                    </td>
                </tr>
                <tr v-for="row in statRows" :key="row.key">
                    <th
                        class="hyphens-auto pl-3 pr-2 py-0.5 text-left font-normal text-text-color-secondary"
                    >
                        {{ t(row.label) }}
                    </th>
                    <td class="whitespace-nowrap px-2 py-0.5 text-right">
                        {{ formatStat(line.stats?.[row.key], line) }}
                    </td>
                    <td class="whitespace-nowrap pl-2 pr-3 py-0.5 text-right">
                        {{ formatStat(displayOf(line)?.[row.key], line) }}
                    </td>
                </tr>
                <tr v-for="row in detailRows" :key="row.key">
                    <th
                        class="hyphens-auto pl-3 pr-2 py-0.5 text-left font-normal text-text-color-secondary"
                    >
                        <span class="inline-flex items-center gap-1">
                            {{ row.label }}
                            <HelpIcon :text="row.help" :size="0.9" />
                        </span>
                    </th>
                    <td
                        class="whitespace-nowrap px-2 py-0.5 text-right"
                        :class="{ 'font-semibold text-warning': row.warn }"
                    >
                        {{ row.value }}
                    </td>
                    <td
                        class="whitespace-nowrap pl-2 pr-3 py-0.5 text-right text-text-color-secondary"
                    >
                        -
                    </td>
                </tr>
            </tbody>
        </table>
        <div v-if="activeLine != null" class="mt-1 border-t border-border-one">
            <div class="flex items-center gap-1 py-1 pl-3 pr-1">
                <span class="font-semibold">{{ t('components.statsPanel.timeInRange') }}</span>
                <HelpIcon :text="t('components.statsPanel.timeInRangeHelp')" :size="0.9" />
                <span
                    v-if="activeTimeInRange != null"
                    class="ml-auto pr-2 text-text-color-secondary"
                >
                    {{ timeInRangeLabel }}
                </span>
            </div>
            <div
                v-if="activeTimeInRange != null"
                class="grid grid-cols-[max-content_1fr_max-content] items-center gap-x-2 gap-y-0.5 px-3 pb-2 tabular-nums"
            >
                <template v-for="band in activeTimeInRange.bands" :key="band.from">
                    <span class="whitespace-nowrap" :class="{ 'font-semibold': band.current }">
                        {{ formatBand(band, activeTimeInRange.width, activeLine) }}
                    </span>
                    <span
                        class="h-2 rounded-r-sm"
                        :class="{ 'min-w-0.5': band.share > 0 }"
                        :style="{
                            width: `${(band.share / peakShare) * 100}%`,
                            backgroundColor: activeLine.color,
                            opacity: band.current ? 1 : 0.45,
                        }"
                    ></span>
                    <span class="text-right" :class="{ 'font-semibold': band.current }">
                        {{ formatShare(band.share) }}
                    </span>
                </template>
                <template v-if="activeTimeInRange.rest >= 0.005">
                    <span class="text-text-color-secondary">
                        {{ t('components.statsPanel.otherBands') }}
                    </span>
                    <span></span>
                    <span class="text-right text-text-color-secondary">
                        {{ formatShare(activeTimeInRange.rest) }}
                    </span>
                </template>
            </div>
            <p v-else class="px-3 pb-2 text-text-color-secondary">
                {{ t('components.statsPanel.noReadings') }}
            </p>
        </div>
        <div class="mt-1 border-t border-border-one">
            <div class="flex items-center gap-1 py-1 pl-3 pr-1">
                <span class="font-semibold">{{ t('components.channelAttributes.title') }}</span>
                <HelpIcon :text="t('components.channelAttributes.help')" :size="0.9" />
                <span class="flex-1"></span>
                <UiButton
                    variant="ghost"
                    size="icon"
                    class="!h-7 !w-7"
                    :aria-label="t('components.channelAttributes.refresh')"
                    v-tooltip.top="t('components.channelAttributes.refresh')"
                    @click="emit('refreshAttributes')"
                >
                    <svg-icon type="mdi" :path="mdiRefresh" :size="deviceStore.getREMSize(1)" />
                </UiButton>
            </div>
            <table v-if="attributes.length > 0" class="mb-1.5 w-full tabular-nums">
                <tbody>
                    <tr v-for="attribute in attributes" :key="attribute.name">
                        <th class="px-3 py-0.5 text-left align-top font-normal leading-tight">
                            <div>{{ attributeLabel(attribute.kind, t) }}</div>
                            <code class="text-xs text-text-color-secondary">{{
                                attribute.name
                            }}</code>
                        </th>
                        <td class="px-3 py-0.5 text-right align-top leading-tight">
                            <div class="whitespace-nowrap">
                                <span
                                    v-if="attributeMarks.get(attribute.name)?.color"
                                    class="mr-1.5 inline-block w-3.5 border-t-2 border-dashed align-middle"
                                    :style="{
                                        borderColor: attributeMarks.get(attribute.name)!.color!,
                                    }"
                                ></span>
                                {{ formatAttributeValue(attribute, t, fanUnit) }}
                            </div>
                            <span
                                v-if="attributeMarks.get(attribute.name)?.offChart"
                                class="rounded border border-border-one px-1 text-xs text-text-color-secondary"
                                >{{ t('components.channelAttributes.offChart') }}</span
                            >
                        </td>
                    </tr>
                </tbody>
            </table>
            <p v-else class="px-3 pb-2 text-text-color-secondary">
                {{ t('components.channelAttributes.empty') }}
            </p>
        </div>
    </div>
</template>

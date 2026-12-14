<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { RouterLink, type RouteLocationRaw } from 'vue-router'
import type { UID } from '@/models/Device.ts'
import type { StatsLegendScope } from '@/models/UISettings.ts'
import type { ChannelStats } from '@/models/Stats.ts'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import { monitoringChannelRoute } from '@/shell/channelRoute.ts'
import { useLifetimeStats } from '@/composables/useLifetimeStats.ts'
import { useStatFormat } from '@/composables/useStatFormat.ts'
import {
    lineDash,
    type WindowLineStats,
    type WindowStats,
    type WindowStatsPayload,
} from '@/components/chartStats.ts'
import HelpIcon from '@/components/info/HelpIcon.vue'
import UiToggleGroup, { type UiToggleOption } from '@/shell/ui/UiToggleGroup.vue'

interface Props {
    payload: WindowStatsPayload | null
    rangeMinutes: number
}

const props = defineProps<Props>()
const emit = defineEmits<{ (e: 'focusLine', seriesIndex: number | null): void }>()
const settingsStore = useSettingsStore()
const { t } = useI18n()

const { formatStat, windowLabelOf } = useStatFormat()
const windowLabel = computed((): string => windowLabelOf(props.payload, props.rangeMinutes))

const { displayOf } = useLifetimeStats()
const scope = computed<string>({
    get: () => settingsStore.statsLegendScope,
    set: (value) => (settingsStore.statsLegendScope = value as StatsLegendScope),
})
const scopeOptions = computed((): Array<UiToggleOption> => [
    { label: windowLabel.value, value: 'window' },
    { label: t('components.chartStats.sinceStart'), value: 'since-start' },
])

interface LegendRow {
    line: WindowLineStats
    stats: WindowStats | ChannelStats | null
}
const rows = computed((): Array<LegendRow> =>
    (props.payload?.lines ?? []).map((line) => ({
        line,
        stats: settingsStore.statsLegendScope === 'since-start' ? displayOf(line) : line.stats,
    })),
)

const deviceName = (deviceUID: UID): string =>
    settingsStore.allUIDeviceSettings.get(deviceUID)?.name ?? ''

const deviceStore = useDeviceStore()
const sensorRoute = (line: WindowLineStats): RouteLocationRaw =>
    monitoringChannelRoute(
        deviceStore.allDevices(),
        line.deviceUID,
        line.channelName,
        settingsStore.channelUnit,
    )
</script>

<template>
    <div class="flex h-full flex-col">
        <div
            class="flex shrink-0 flex-wrap items-center justify-between gap-x-3 gap-y-1 px-4 pb-1 pt-2"
        >
            <span class="font-semibold">{{ t('components.chartStats.title') }}</span>
            <span class="inline-flex items-center gap-1.5">
                <UiToggleGroup
                    v-model="scope"
                    size="sm"
                    :aria-label="t('components.chartStats.scope')"
                    :options="scopeOptions"
                />
                <HelpIcon :text="t('components.chartStats.sinceStartHelp')" :size="0.9" />
            </span>
        </div>
        <div class="min-h-0 flex-1 overflow-auto px-2 pb-2">
            <table class="w-full min-w-[32rem] border-collapse text-sm tabular-nums">
                <thead>
                    <tr class="text-text-color-secondary">
                        <th class="legend-head text-left">
                            {{ t('components.chartStats.series') }}
                        </th>
                        <th class="legend-head">{{ t('components.chartStats.now') }}</th>
                        <th class="legend-head">{{ t('components.chartStats.min') }}</th>
                        <th class="legend-head">{{ t('components.chartStats.max') }}</th>
                        <th class="legend-head">{{ t('components.chartStats.avg') }}</th>
                    </tr>
                </thead>
                <tbody @mouseleave="emit('focusLine', null)">
                    <tr
                        v-for="{ line, stats } in rows"
                        :key="line.lineName"
                        class="hover:bg-surface-hover"
                        @mouseenter="emit('focusLine', line.seriesIndex)"
                    >
                        <td class="legend-cell text-left">
                            <RouterLink
                                :to="sensorRoute(line)"
                                class="flex min-w-0 items-center gap-2 rounded outline-none hover:underline focus-visible:ring-2 focus-visible:ring-accent"
                            >
                                <svg width="22" height="8" class="shrink-0" aria-hidden="true">
                                    <line
                                        x1="1"
                                        y1="4"
                                        x2="21"
                                        y2="4"
                                        :stroke="line.color"
                                        stroke-width="2"
                                        :stroke-dasharray="lineDash(line).join(' ')"
                                    />
                                </svg>
                                <span class="truncate">{{ line.label }}</span>
                                <span class="truncate text-xs text-text-color-secondary">{{
                                    deviceName(line.deviceUID)
                                }}</span>
                            </RouterLink>
                        </td>
                        <td class="legend-cell font-numeric tabular-nums font-semibold">
                            {{ formatStat(line.latest, line) }}
                        </td>
                        <td class="legend-cell font-numeric tabular-nums">
                            {{ formatStat(stats?.min, line) }}
                        </td>
                        <td class="legend-cell font-numeric tabular-nums">
                            {{ formatStat(stats?.max, line) }}
                        </td>
                        <td class="legend-cell font-numeric tabular-nums">
                            {{ formatStat(stats?.avg, line) }}
                        </td>
                    </tr>
                </tbody>
            </table>
        </div>
    </div>
</template>

<style scoped>
.legend-head {
    position: sticky;
    top: 0;
    z-index: 1;
    padding: 0.375rem 0.5rem;
    text-align: right;
    font-weight: 500;
    white-space: nowrap;
    background-color: rgb(var(--colors-bg-one));
    border-bottom: 1px solid rgb(var(--colors-border-one));
}
.legend-head.text-left {
    text-align: left;
}
.legend-cell {
    padding: 0.25rem 0.5rem;
    text-align: right;
    white-space: nowrap;
    border-bottom: 1px solid rgb(var(--colors-border-one) / 0.5);
}
.legend-cell.text-left {
    text-align: left;
    white-space: normal;
}
</style>

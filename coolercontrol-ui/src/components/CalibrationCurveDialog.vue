<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import { mdiUndo } from '@mdi/js'
import * as echarts from 'echarts/core'
import { GridComponent, LegendComponent, TooltipComponent } from 'echarts/components'
import { LineChart } from 'echarts/charts'
import { CanvasRenderer } from 'echarts/renderers'
import VChart from 'vue-echarts'
import { CHART_TEXT_REM } from '@/components/chartScales.ts'
import { useRemPx } from '@/composables/useRemPx.ts'
import { computed, inject, onMounted, ref, watch, type Ref } from 'vue'
import type { DynamicDialogInstance } from '@/shell/dialog'
import UiButton from '@/shell/ui/UiButton.vue'
import UiSelect from '@/shell/ui/UiSelect.vue'
import UiSwitch from '@/shell/ui/UiSwitch.vue'
import { useToast } from '@/shell/toast'
import { useI18n } from 'vue-i18n'
import _ from 'lodash'
import { useDeviceStore } from '@/stores/DeviceStore'
import { useThemeColorsStore } from '@/stores/ThemeColorsStore'
import { useCalibrationStore } from '@/stores/CalibrationStore'
import { useSettingsStore } from '@/stores/SettingsStore'
import { useCalibrationActions } from '@/composables/useCalibrationActions.ts'
import { useCalibrationStatusText } from '@/composables/useCalibrationStatusText.ts'
import UiProgressBar from '@/shell/ui/UiProgressBar.vue'
import { ErrorResponse } from '@/models/ErrorResponse'
import type { Calibration } from '@/models/Calibration'
import type { UID } from '@/models/Device'

echarts.use([CanvasRenderer, LineChart, GridComponent, LegendComponent, TooltipComponent])

const dialogRef: Ref<DynamicDialogInstance> = inject('dialogRef')!
const { t } = useI18n()
const deviceStore = useDeviceStore()
const colors = useThemeColorsStore()
const calibrationStore = useCalibrationStore()
const settingsStore = useSettingsStore()
const { completedStatusText, stageLabel } = useCalibrationStatusText()
const toast = useToast()

const deviceUID: UID = dialogRef.value.data.deviceUID
const channelName: string = dialogRef.value.data.channelName
const initialCalibration: Calibration | undefined = dialogRef.value.data.calibration

const calibration: Ref<Calibration | undefined> = ref(initialCalibration)
const loading: Ref<boolean> = ref(initialCalibration == null)
const loadError: Ref<string | undefined> = ref()

type BoostMode = 'auto' | 'on' | 'off'
const boostMode: Ref<BoostMode> = ref('auto')
const durationOverride: Ref<number | null> = ref(null)
// The daemon defaults the override to None (walk enabled).
const walkAfterKick: Ref<boolean> = ref(true)
const saving: Ref<boolean> = ref(false)
// Without this, syncing the refs from a fresh calibration (initial load, post-save
// echo) would fire the watchers and re-PATCH the same values.
let syncing = false

const boostOptions: Array<{ label: string; value: BoostMode }> = [
    { label: t('components.calibrationCurve.kickBoostAuto'), value: 'auto' },
    { label: t('components.calibrationCurve.kickBoostOn'), value: 'on' },
    { label: t('components.calibrationCurve.kickBoostOff'), value: 'off' },
]

// UiSelect models a plain string; bridge it to the narrower BoostMode ref.
const boostModeModel = computed<string | undefined>({
    get: () => boostMode.value,
    set: (value) => {
        if (value === 'auto' || value === 'on' || value === 'off') boostMode.value = value
    },
})

// The override is nullable (null = use the daemon default), so drive a native
// input directly: empty clears the override, otherwise clamp to the range.
const onDurationInput = (event: Event): void => {
    const raw = (event.target as HTMLInputElement).value
    if (raw === '') {
        durationOverride.value = null
        return
    }
    const parsed = Number(raw)
    if (Number.isNaN(parsed)) return
    durationOverride.value = Math.min(60000, Math.max(100, parsed))
}

const syncOverridesFrom = (cal: Calibration): void => {
    syncing = true
    boostMode.value =
        cal.kick_boost_override === true ? 'on' : cal.kick_boost_override === false ? 'off' : 'auto'
    durationOverride.value = cal.kick_duration_override_ms ?? null
    walkAfterKick.value = cal.walk_after_kick_override !== false
    // Release the suppression on the next microtask so the watchers
    // observe the assignment as "settled".
    void Promise.resolve().then(() => {
        syncing = false
    })
}

// The dialog owns the sweep it starts, so the fresh curve is drawn in place
// when the daemon finishes.
const {
    status: calibrationStatus,
    phase,
    blockingAlert,
    start,
    cancel,
    clear,
} = useCalibrationActions(deviceUID, channelName)
const busy: Ref<boolean> = ref(false)
const inProgress = computed(() => phase.value === 'in_progress')
const channelLabel = computed(
    () =>
        settingsStore.allUIDeviceSettings.get(deviceUID)?.sensorsAndChannels.get(channelName)
            ?.name ?? channelName,
)
const resultText = computed(() =>
    calibration.value != null ? completedStatusText(calibration.value) : '',
)
const hasWarnings = computed(() => (calibration.value?.warnings?.length ?? 0) > 0)
const progressPercent = computed(() =>
    calibrationStatus.value?.phase === 'in_progress' ? calibrationStatus.value.percent : 0,
)
const progressStage = computed(() => {
    const status = calibrationStatus.value
    if (status?.phase !== 'in_progress') return ''
    return stageLabel(status.stage)
})
const failureText = computed(() =>
    calibrationStatus.value?.phase === 'failed'
        ? t('components.channelExtensionSettings.calibration.statusFailed', {
              message: calibrationStatus.value.message,
          })
        : '',
)

// A finished sweep replaces the record the dialog opened with, so pull the new
// one in rather than leaving the previous curve on screen.
watch(
    () => calibrationStatus.value?.phase,
    async (next, previous) => {
        if (next !== 'completed' || previous !== 'in_progress') return
        const stored = await calibrationStore.getStored(deviceUID, channelName)
        if (stored == null) return
        calibration.value = stored
        syncOverridesFrom(stored)
    },
)

const onRecalibrate = async (): Promise<void> => {
    busy.value = true
    const started = await start()
    busy.value = false
    if (started) calibrationStore.ensurePolling(deviceUID, channelName).catch(() => {})
}

const onCancelSweep = async (): Promise<void> => {
    busy.value = true
    await cancel()
    busy.value = false
}

const onClear = async (): Promise<void> => {
    busy.value = true
    const cleared = await clear(channelLabel.value)
    busy.value = false
    if (cleared) dialogRef.value.close()
}

onMounted(async () => {
    calibrationStore.ensurePolling(deviceUID, channelName).catch(() => {})
    if (calibration.value != null) {
        syncOverridesFrom(calibration.value)
        return
    }
    try {
        const stored = await calibrationStore.getStored(deviceUID, channelName)
        if (stored == null) {
            loadError.value = t('components.calibrationCurve.notFound')
        } else {
            calibration.value = stored
            syncOverridesFrom(stored)
        }
    } catch {
        loadError.value = t('components.calibrationCurve.loadError')
    } finally {
        loading.value = false
    }
})

const overridesFromMode = (mode: BoostMode): boolean | null => {
    return mode === 'on' ? true : mode === 'off' ? false : null
}

const saveOverrides = async (): Promise<void> => {
    if (calibration.value == null) return
    saving.value = true
    const result = await calibrationStore.updateOverrides(deviceUID, channelName, {
        kick_boost_override: overridesFromMode(boostMode.value),
        kick_duration_override_ms: durationOverride.value,
        // Only an opt-out is persisted; the daemon's None default covers the
        // on case and keeps stored payloads minimal.
        walk_after_kick_override: walkAfterKick.value ? null : false,
    })
    saving.value = false
    if (result instanceof ErrorResponse || result == null) {
        toast.add({
            severity: 'error',
            summary: t('components.calibrationCurve.overridesSaveFailed'),
            detail: result instanceof ErrorResponse ? result.error : undefined,
            life: 5000,
        })
        if (calibration.value != null) syncOverridesFrom(calibration.value)
        return
    }
    calibration.value = result
}

const saveBoost = () => {
    if (syncing) return
    void saveOverrides()
}
const saveDuration = _.debounce(() => {
    if (syncing) return
    void saveOverrides()
}, 500)
const saveWalk = () => {
    if (syncing) return
    void saveOverrides()
}

watch(boostMode, saveBoost)
watch(durationOverride, saveDuration)
watch(walkAfterKick, saveWalk)

const formatTimestamp = (iso: string): string => {
    const date = new Date(iso)
    if (Number.isNaN(date.getTime())) return iso
    return date.toLocaleString()
}

const curveKindLabel = (kind: 'Smooth' | 'Stepped'): string => {
    return kind === 'Smooth'
        ? t('components.calibrationCurve.curveKindSmooth')
        : t('components.calibrationCurve.curveKindStepped')
}

// Read in the render, so the chart rebuilds when the root font size changes.
const remPx = useRemPx()
const rem = (size: number): number => remPx.value * size

const chartOption = (cal: Calibration) => {
    const upData = cal.up_curve.map((s) => ({ value: [s.duty, s.rpm] }))
    const downData = cal.down_curve.map((s) => ({ value: [s.duty, s.rpm] }))
    const allRpms = [
        cal.rpm_max,
        ...cal.up_curve.map((s) => s.rpm),
        ...cal.down_curve.map((s) => s.rpm),
        1,
    ]
    const maxRpm = Math.max(...allRpms)
    const upLabel = t('components.calibrationCurve.legendUp')
    const downLabel = t('components.calibrationCurve.legendDown')
    const upColor = colors.themeColors.accent
    const downColor = colors.themeColors.text_color_secondary
    return {
        backgroundColor: colors.themeColors.bg_one,
        textStyle: { fontFamily: deviceStore.getFontFamily() },
        grid: {
            show: false,
            top: rem(2.5),
            left: rem(2.0),
            right: rem(1.5),
            bottom: rem(2.5),
            outerBoundsMode: 'same',
        },
        tooltip: {
            trigger: 'axis',
            backgroundColor: colors.themeColors.bg_two,
            borderColor: colors.themeColors.border,
            textStyle: { color: colors.themeColors.text_color },
            valueFormatter: (value: any): string => {
                if (Array.isArray(value)) return `${Math.round(Number(value[1]))} RPM`
                return `${Math.round(Number(value))} RPM`
            },
        },
        legend: {
            data: [upLabel, downLabel],
            selected: { [upLabel]: true, [downLabel]: true },
            textStyle: { color: colors.themeColors.text_color },
            top: 0,
            icon: 'roundRect',
        },
        xAxis: {
            min: 0,
            max: 100,
            type: 'value',
            splitNumber: 10,
            name: t('components.calibrationCurve.axisDuty'),
            nameLocation: 'middle',
            nameGap: rem(2.0),
            nameTextStyle: {
                color: colors.themeColors.text_color_secondary,
                fontSize: rem(CHART_TEXT_REM),
            },
            axisLabel: {
                fontSize: rem(CHART_TEXT_REM),
                color: colors.themeColors.text_color_secondary,
                formatter: (value: any): string => `${value}${t('common.percentUnit')}`,
            },
            axisLine: { lineStyle: { color: colors.themeColors.text_color, width: 1 } },
            splitLine: {
                lineStyle: { color: colors.themeColors.border, width: 0.5, type: 'dotted' },
            },
        },
        yAxis: {
            min: 0,
            max: Math.ceil(maxRpm / 100) * 100,
            type: 'value',
            name: t('components.calibrationCurve.axisRpm'),
            nameLocation: 'middle',
            nameGap: rem(3.2),
            nameTextStyle: {
                color: colors.themeColors.text_color_secondary,
                fontSize: rem(CHART_TEXT_REM),
            },
            axisLabel: {
                fontSize: rem(CHART_TEXT_REM),
                color: colors.themeColors.text_color_secondary,
            },
            axisLine: { lineStyle: { color: colors.themeColors.text_color, width: 1 } },
            splitLine: {
                lineStyle: { color: colors.themeColors.border, width: 0.5, type: 'dotted' },
            },
        },
        // @ts-ignore
        series: [
            {
                id: 'upCurve',
                name: upLabel,
                type: 'line',
                smooth: 0.0,
                showSymbol: true,
                symbol: 'circle',
                symbolSize: 8,
                lineStyle: {
                    color: upColor,
                    width: 3,
                    type: 'solid',
                },
                itemStyle: {
                    color: upColor,
                    borderColor: upColor,
                    borderWidth: 2,
                },
                emphasis: { disabled: true },
                connectNulls: true,
                data: upData,
                z: 10,
                // A firmware-kick fan oscillates above min_sustain_duty, and
                // the dispatcher clamps post-kick sustain to min_stable_duty.
                // Healthy fans have both equal, so no line.
                ...(cal.min_stable_duty > cal.min_sustain_duty
                    ? {
                          markLine: {
                              silent: true,
                              symbol: 'none',
                              label: {
                                  color: colors.themeColors.yellow,
                                  fontSize: rem(0.8),
                                  formatter: t('components.calibrationCurve.markerStable'),
                                  position: 'insideEndTop',
                              },
                              lineStyle: {
                                  color: colors.themeColors.yellow,
                                  width: 1.5,
                                  type: 'dashed',
                                  opacity: 0.8,
                              },
                              data: [{ xAxis: cal.min_stable_duty }],
                          },
                      }
                    : {}),
            },
            {
                id: 'downCurve',
                name: downLabel,
                type: 'line',
                smooth: 0.0,
                showSymbol: true,
                symbol: 'circle',
                symbolSize: 6,
                lineStyle: {
                    color: downColor,
                    width: 2,
                    type: 'dashed',
                },
                itemStyle: {
                    color: downColor,
                    borderColor: downColor,
                    borderWidth: 2,
                },
                emphasis: { disabled: true },
                connectNulls: true,
                data: downData,
                z: 5,
            },
        ],
        animationDuration: 200,
    }
}
</script>

<template>
    <div class="flex grow shrink-0 flex-col gap-3 text-text-color">
        <div v-if="loading" class="py-10 text-center text-text-color-secondary">
            {{ t('components.calibrationCurve.loading') }}
        </div>
        <div v-else-if="loadError" class="py-10 text-center text-error">
            {{ loadError }}
        </div>
        <template v-else-if="calibration != null">
            <div v-if="inProgress" class="calibration-curve-chart flex flex-col justify-center">
                <div class="mx-auto w-full max-w-md">
                    <div class="mb-2 flex items-baseline justify-between text-sm">
                        <span class="font-medium">{{ progressStage }}</span>
                        <span class="font-numeric tabular-nums text-text-color-secondary">
                            {{ progressPercent }}%
                        </span>
                    </div>
                    <UiProgressBar :value="progressPercent" />
                </div>
            </div>
            <v-chart
                v-else
                class="calibration-curve-chart"
                :option="chartOption(calibration)"
                :autoresize="true"
            />
            <div :class="['text-sm', hasWarnings ? 'text-warning' : 'text-text-color-secondary']">
                {{ resultText }}
            </div>
            <div v-if="failureText" class="text-sm text-error">{{ failureText }}</div>
            <div v-if="blockingAlert != null" class="text-sm text-warning">
                {{
                    t('components.channelExtensionSettings.calibration.blockedByAlert', {
                        name: blockingAlert,
                    })
                }}
            </div>
            <div class="flex flex-wrap gap-2">
                <UiButton
                    v-if="inProgress"
                    variant="outline"
                    :disabled="busy"
                    @click="onCancelSweep"
                >
                    {{ t('components.channelExtensionSettings.calibration.buttonCancel') }}
                </UiButton>
                <UiButton
                    v-else
                    variant="outline"
                    :disabled="busy || blockingAlert != null"
                    @click="onRecalibrate"
                >
                    {{ t('components.channelExtensionSettings.calibration.buttonRecalibrate') }}
                </UiButton>
                <UiButton variant="outline" :disabled="busy || inProgress" @click="onClear">
                    {{ t('components.channelExtensionSettings.calibration.buttonClear') }}
                </UiButton>
            </div>
            <div
                class="grid grid-cols-2 md:grid-cols-3 gap-x-6 gap-y-1.5 text-sm border-t border-border-one pt-3"
            >
                <div
                    v-tooltip.top="t('components.calibrationCurve.fieldCurveKindTooltip')"
                    class="flex justify-between md:block cursor-help"
                >
                    <span class="text-text-color-secondary mr-2">
                        {{ t('components.calibrationCurve.fieldCurveKind') }}:
                    </span>
                    <span class="font-medium">{{ curveKindLabel(calibration.curve_kind) }}</span>
                </div>
                <div
                    v-tooltip.top="t('components.calibrationCurve.fieldRpmMaxTooltip')"
                    class="flex justify-between md:block cursor-help"
                >
                    <span class="text-text-color-secondary mr-2">
                        {{ t('components.calibrationCurve.fieldRpmMax') }}:
                    </span>
                    <span class="font-medium">{{ calibration.rpm_max }} RPM</span>
                </div>
                <div
                    v-tooltip.top="t('components.calibrationCurve.fieldKickTooltip')"
                    class="flex justify-between md:block cursor-help"
                >
                    <span class="text-text-color-secondary mr-2">
                        {{ t('components.calibrationCurve.fieldKick') }}:
                    </span>
                    <span class="font-medium">{{ calibration.kick_duration_ms }} ms</span>
                </div>
                <div
                    v-tooltip.top="t('components.calibrationCurve.fieldStartTooltip')"
                    class="flex justify-between md:block cursor-help"
                >
                    <span class="text-text-color-secondary mr-2">
                        {{ t('components.calibrationCurve.fieldStart') }}:
                    </span>
                    <span class="font-medium">
                        {{ calibration.min_start_duty }}{{ t('common.percentUnit') }}
                    </span>
                </div>
                <div
                    v-tooltip.top="t('components.calibrationCurve.fieldSustainTooltip')"
                    class="flex justify-between md:block cursor-help"
                >
                    <span class="text-text-color-secondary mr-2">
                        {{ t('components.calibrationCurve.fieldSustain') }}:
                    </span>
                    <span class="font-medium">
                        {{ calibration.min_sustain_duty }}{{ t('common.percentUnit') }}
                    </span>
                </div>
                <div
                    v-if="calibration.min_stable_duty > calibration.min_sustain_duty"
                    v-tooltip.top="t('components.calibrationCurve.fieldStableTooltip')"
                    class="flex justify-between md:block cursor-help"
                >
                    <span class="text-text-color-secondary mr-2">
                        {{ t('components.calibrationCurve.fieldStable') }}:
                    </span>
                    <span class="font-medium">
                        {{ calibration.min_stable_duty }}{{ t('common.percentUnit') }}
                    </span>
                </div>
                <div
                    v-tooltip.top="t('components.calibrationCurve.fieldSaturateTooltip')"
                    class="flex justify-between md:block cursor-help"
                >
                    <span class="text-text-color-secondary mr-2">
                        {{ t('components.calibrationCurve.fieldSaturate') }}:
                    </span>
                    <span class="font-medium">
                        {{ calibration.max_eff_duty }}{{ t('common.percentUnit') }}
                    </span>
                </div>
            </div>
            <div
                class="grid grid-cols-1 md:grid-cols-2 gap-x-6 gap-y-3 text-sm border-t border-border-one pt-3"
            >
                <div class="md:col-span-2 text-text-color-secondary font-medium">
                    {{ t('components.calibrationCurve.overridesHeading') }}
                </div>
                <div class="flex items-center gap-3">
                    <label
                        v-tooltip.top="
                            t('components.calibrationCurve.fieldKickBoostOverrideTooltip')
                        "
                        class="text-text-color-secondary cursor-help shrink-0"
                    >
                        {{ t('components.calibrationCurve.fieldKickBoostOverride') }}:
                    </label>
                    <UiSelect
                        v-model="boostModeModel"
                        :options="boostOptions"
                        :disabled="saving"
                        class="w-44"
                    />
                    <span
                        class="text-xs px-2 py-0.5 rounded"
                        :class="
                            calibration.kick_boost_active
                                ? 'text-accent bg-accent/15'
                                : 'text-text-color-secondary bg-bg-two'
                        "
                    >
                        {{
                            calibration.kick_boost_active
                                ? t('components.calibrationCurve.kickBoostCurrentlyOn')
                                : t('components.calibrationCurve.kickBoostCurrentlyOff')
                        }}
                    </span>
                </div>
                <div class="flex items-center gap-3">
                    <label
                        v-tooltip.top="
                            t('components.calibrationCurve.fieldKickDurationOverrideTooltip')
                        "
                        class="text-text-color-secondary cursor-help shrink-0"
                    >
                        {{ t('components.calibrationCurve.fieldKickDurationOverride') }}:
                    </label>
                    <span
                        class="inline-flex h-10 w-44 items-center overflow-hidden rounded-lg border border-border-one bg-bg-one px-3"
                        :class="{ 'pointer-events-none opacity-50': saving }"
                    >
                        <input
                            type="number"
                            :value="durationOverride ?? ''"
                            :placeholder="`${t('components.calibrationCurve.kickDurationDefault')}: ${calibration.kick_duration_ms} ms`"
                            :min="100"
                            :max="60000"
                            :step="100"
                            :disabled="saving"
                            class="duration-input w-full min-w-0 bg-transparent text-base text-text-color outline-none placeholder:text-text-color-secondary"
                            @change="onDurationInput"
                        />
                        <span
                            v-if="durationOverride != null"
                            class="pl-1 text-sm text-text-color-secondary"
                        >
                            ms
                        </span>
                    </span>
                    <UiButton
                        v-tooltip.top="t('components.calibrationCurve.kickDurationReset')"
                        variant="ghost"
                        size="icon"
                        class="!h-10 !w-10 rounded-full"
                        :disabled="saving || durationOverride === null"
                        :aria-label="t('components.calibrationCurve.kickDurationReset')"
                        @click="durationOverride = null"
                    >
                        <svg-icon type="mdi" :path="mdiUndo" :size="16" />
                    </UiButton>
                </div>
                <div class="flex items-center gap-3">
                    <label
                        v-tooltip.top="t('components.calibrationCurve.fieldWalkAfterKickTooltip')"
                        class="text-text-color-secondary cursor-help shrink-0"
                    >
                        {{ t('components.calibrationCurve.fieldWalkAfterKick') }}:
                    </label>
                    <UiSwitch v-model="walkAfterKick" :disabled="saving" />
                </div>
            </div>
            <div class="text-xs text-text-color-secondary text-right">
                {{ t('components.calibrationCurve.fieldTimestamp') }}:
                {{ formatTimestamp(calibration.timestamp) }}
            </div>
        </template>
    </div>
</template>

<style scoped lang="scss">
.calibration-curve-chart {
    width: 100%;
    flex: 1 1 20rem;
    min-height: 20rem;
}
.duration-input::-webkit-outer-spin-button,
.duration-input::-webkit-inner-spin-button {
    -webkit-appearance: none;
    margin: 0;
}
.duration-input[type='number'] {
    -moz-appearance: textfield;
    appearance: textfield;
}
</style>

<!--
  SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon'
import {
    applyFunctionTiming,
    Function,
    functionTimingMode,
    FunctionTimingMode,
    STABILIZATION_WINDOW_DOWN_SECONDS_MAX,
    STABILIZATION_WINDOW_UP_SECONDS_MAX,
} from '@/models/Profile'
import { type UID } from '@/models/Device.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import { computed, inject, onMounted, ref, type Ref, watch } from 'vue'
import { useToast } from '@/shell/toast'
import {
    mdiAlertOutline,
    mdiChartMultiple,
    mdiContentDuplicate,
    mdiContentSaveOutline,
    mdiDeleteOutline,
    mdiExportVariant,
} from '@mdi/js'
import { ScrollAreaRoot, ScrollAreaScrollbar, ScrollAreaThumb, ScrollAreaViewport } from 'reka-ui'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { onBeforeRouteLeave, onBeforeRouteUpdate, useRouter } from 'vue-router'
import { useConfirm } from '@/shell/confirm'
import UiButton from '@/shell/ui/UiButton.vue'
import UiNumberInput from '@/shell/ui/UiNumberInput.vue'
import UiSettingRow from '@/shell/ui/UiSettingRow.vue'
import UiSettingsCard from '@/shell/ui/UiSettingsCard.vue'
import { useToolWizards } from '@/composables/useToolWizards.ts'
import { useI18n } from 'vue-i18n'
import EntityTitleRename from '@/components/EntityTitleRename.vue'
import EntityPageHeader from '@/components/EntityPageHeader.vue'
import UiSwitch from '@/shell/ui/UiSwitch.vue'
import UiToggleGroup from '@/shell/ui/UiToggleGroup.vue'
import { Emitter, EventType } from 'mitt'

interface Props {
    functionUID: UID
}

const props = defineProps<Props>()
const emitter: Emitter<Record<EventType, any>> = inject('emitter')!
const settingsStore = useSettingsStore()
const deviceStore = useDeviceStore()
const toast = useToast()
const confirm = useConfirm()
const { t } = useI18n()

const contextIsDirty: Ref<boolean> = ref(false)

const dutyMin: number = 1
const dutyMax: number = 100
const devianceMin: number = 0
const devianceMax: number = 100
const delayMin: number = 0
const delayMax: number = 30

const currentFunction = computed(() =>
    settingsStore.functions.find((fun) => fun.uid === props.functionUID)!,
)
// All-off hysteresis values (0/0/false) are the Identity type on the wire.
let startingDelay = currentFunction.value.response_delay ?? 0
let startingDeviance = currentFunction.value.deviance ?? 0
let startingOnlyDownward = currentFunction.value.only_downward ?? false

const chosenFixedStepSize: Ref<boolean> = ref(currentFunction.value.duty_maximum === 0)
const chosenAsymmetric: Ref<boolean> = ref(currentFunction.value.step_size_min_decreasing > 0)
const chosenStepDutyMinimum: Ref<number> = ref(currentFunction.value.duty_minimum)
const chosenStepDutyMaximum: Ref<number> = ref(currentFunction.value.duty_maximum)
const chosenStepSizeMinDecreasing: Ref<number> = ref(currentFunction.value.step_size_min_decreasing)
const chosenStepSizeMaxDecreasing: Ref<number> = ref(currentFunction.value.step_size_max_decreasing)
const chosenDelay: Ref<number> = ref(startingDelay)
const chosenDeviance: Ref<number> = ref(startingDeviance)
const chosenOnlyDownward: Ref<boolean> = ref(startingOnlyDownward)
const chosenTimingMode: Ref<FunctionTimingMode> = ref(functionTimingMode(currentFunction.value))
const chosenWindowUp: Ref<number> = ref(currentFunction.value.stabilization_window_up ?? 0)
const chosenWindowDown: Ref<number> = ref(currentFunction.value.stabilization_window_down ?? 0)
const timingModeOptions = computed(() => [
    { label: t('views.functions.timingHysteresis'), value: FunctionTimingMode.Hysteresis },
    {
        label: t('views.functions.timingStabilizationWindow'),
        value: FunctionTimingMode.StabilizationWindow,
    },
])
const chosenThresholdHopping: Ref<boolean> = ref(currentFunction.value.threshold_hopping)
const chosenBypassMinAtExtremes: Ref<boolean> = ref(currentFunction.value.bypass_min_at_extremes)

const saveFunctionState = async () => {
    if (currentFunction.value.uid === '0') {
        console.error('Changing of the default Function is not allowed.')
        return
    }
    currentFunction.value.duty_minimum = chosenStepDutyMinimum.value
    currentFunction.value.duty_maximum = chosenStepDutyMaximum.value
    currentFunction.value.step_size_min_decreasing = chosenStepSizeMinDecreasing.value
    currentFunction.value.step_size_max_decreasing = chosenStepSizeMaxDecreasing.value
    if (!chosenAsymmetric.value) {
        // 0 encodes symmetric steps.
        currentFunction.value.step_size_min_decreasing = 0
        currentFunction.value.step_size_max_decreasing = 0
    }
    if (chosenFixedStepSize.value) {
        // 0 encodes a fixed step: only the min values apply.
        currentFunction.value.duty_maximum = 0
        currentFunction.value.step_size_max_decreasing = 0
    }
    applyFunctionTiming(currentFunction.value, {
        mode: chosenTimingMode.value,
        responseDelay: chosenDelay.value,
        deviance: chosenDeviance.value,
        onlyDownward: chosenOnlyDownward.value,
        windowUp: chosenWindowUp.value,
        windowDown: chosenWindowDown.value,
    })
    currentFunction.value.threshold_hopping = chosenThresholdHopping.value
    currentFunction.value.bypass_min_at_extremes = chosenBypassMinAtExtremes.value
    const successful = await settingsStore.updateFunction(currentFunction.value.uid)
    if (successful) {
        contextIsDirty.value = false
        toast.add({
            severity: 'success',
            summary: t('common.success'),
            detail: t('views.functions.saveFunction'),
            life: 3000,
        })
    } else {
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: t('views.functions.functionError'),
            life: 3000,
        })
    }
}
const saveNameFunction = async (newName: string): Promise<boolean> => {
    if (newName.length > 0) {
        const oldName = currentFunction.value.name
        currentFunction.value.name = newName
        const successful = await settingsStore.updateFunction(currentFunction.value.uid)
        if (successful) {
            emitter.emit('function-name-update', {
                functionUID: currentFunction.value.uid,
                name: newName,
            })
            return true
        } else {
            currentFunction.value.name = oldName
            return false
        }
    }
    return false
}

const updateFixedStepSize = () => {
    if (!chosenFixedStepSize.value) {
        if (chosenStepDutyMaximum.value < chosenStepDutyMinimum.value) {
            chosenStepDutyMaximum.value = chosenStepDutyMinimum.value
        }
        if (chosenStepSizeMaxDecreasing.value < chosenStepSizeMinDecreasing.value) {
            chosenStepSizeMaxDecreasing.value = chosenStepSizeMinDecreasing.value
        }
    }
}
const updateSymmetricStepSize = () => {
    if (chosenAsymmetric.value) {
        if (chosenStepDutyMaximum.value < chosenStepDutyMinimum.value) {
            chosenStepDutyMaximum.value = chosenStepDutyMinimum.value
        }
        if (chosenStepSizeMinDecreasing.value === 0) chosenStepSizeMinDecreasing.value = 2
        if (chosenStepSizeMaxDecreasing.value === 0) chosenStepSizeMaxDecreasing.value = dutyMax
    }
}

const checkForUnsavedChanges = (): boolean | Promise<boolean> => {
    if (!contextIsDirty.value) {
        return true
    }
    return new Promise<boolean>((resolve) => {
        confirm.require({
            message: t('views.functions.unsavedChanges'),
            header: t('views.functions.unsavedChangesHeader'),
            icon: mdiAlertOutline,
            defaultFocus: 'accept',
            rejectLabel: t('common.stay'),
            acceptLabel: t('common.discard'),
            accept: () => {
                contextIsDirty.value = false
                resolve(true)
            },
            reject: () => resolve(false),
        })
    })
}

const router = useRouter()

const duplicateFunction = async (): Promise<void> => {
    const source = currentFunction.value
    const newFunction = new Function(
        `${source.name} ${t('common.copy')}`,
        source.f_type,
        source.duty_minimum,
        source.duty_maximum,
        source.response_delay,
        source.deviance,
        source.only_downward,
    )
    // Not constructor args, so they have to be carried over explicitly or the copy
    // silently reverts to the defaults (threshold_hopping back on, steps symmetric).
    newFunction.step_size_min_decreasing = source.step_size_min_decreasing
    newFunction.step_size_max_decreasing = source.step_size_max_decreasing
    newFunction.stabilization_window_up = source.stabilization_window_up
    newFunction.stabilization_window_down = source.stabilization_window_down
    newFunction.threshold_hopping = source.threshold_hopping
    newFunction.bypass_min_at_extremes = source.bypass_min_at_extremes
    // saveFunction looks its subject up in the store, so the copy has to be pushed before
    // it can be persisted. Take it back out when the save fails: a phantom entry would
    // otherwise sit in the sidebar until a reload, and editing it would call
    // updateFunction against a UID the daemon has never seen.
    settingsStore.functions.push(newFunction)
    if (!(await settingsStore.saveFunction(newFunction.uid))) {
        const index = settingsStore.functions.findIndex((fn) => fn.uid === newFunction.uid)
        if (index >= 0) settingsStore.functions.splice(index, 1)
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: t('views.functions.functionError'),
            life: 3000,
        })
        return
    }
    toast.add({
        severity: 'success',
        summary: t('common.success'),
        detail: t('views.functions.functionDuplicated'),
        life: 3000,
    })
    await router.push({ name: 'functions', params: { functionUID: newFunction.uid } })
}

const deleteFunction = (): void => {
    if (currentFunction.value.uid === '0') return // can't delete default
    const associatedProfiles = settingsStore.profiles.filter(
        (p) => p.function_uid === currentFunction.value.uid,
    )
    const deleteMessage: string =
        associatedProfiles.length === 0
            ? t('views.functions.deleteFunctionConfirm', { name: currentFunction.value.name })
            : t('views.functions.deleteFunctionWithProfilesConfirm', {
                  name: currentFunction.value.name,
                  profiles: associatedProfiles.map((p) => p.name).join(', '),
              })
    confirm.require({
        message: deleteMessage,
        header: t('views.functions.deleteFunction'),
        icon: mdiAlertOutline,
        accept: async () => {
            contextIsDirty.value = false
            const functionIndex = settingsStore.functions.findIndex(
                (fun) => fun.uid === currentFunction.value.uid,
            )
            await settingsStore.deleteFunction(currentFunction.value.uid)
            if (functionIndex !== -1) settingsStore.functions.splice(functionIndex, 1)
            toast.add({
                severity: 'success',
                summary: t('common.success'),
                detail: t('views.functions.functionDeleted'),
                life: 3000,
            })
            await router.push({ name: 'section-cooling' })
        },
    })
}

const { openFunctionApplyWizard } = useToolWizards()

const usedByProfiles = computed((): Array<{ uid: string; name: string }> =>
    settingsStore.profiles
        .filter((profile) => profile.function_uid === currentFunction.value.uid)
        .map((profile) => ({ uid: profile.uid, name: profile.name })),
)

onMounted(async () => {
    watch(
        [
            chosenFixedStepSize,
            chosenAsymmetric,
            chosenStepDutyMinimum,
            chosenStepDutyMaximum,
            chosenStepSizeMinDecreasing,
            chosenStepSizeMaxDecreasing,
            chosenDeviance,
            chosenDelay,
            chosenOnlyDownward,
            chosenTimingMode,
            chosenWindowUp,
            chosenWindowDown,
            chosenThresholdHopping,
            chosenBypassMinAtExtremes,
        ],
        () => {
            contextIsDirty.value = true
        },
    )
    onBeforeRouteUpdate(checkForUnsavedChanges)
    onBeforeRouteLeave(checkForUnsavedChanges)
})
</script>

<template>
    <div class="flex h-full flex-col">
        <entity-page-header>
            <template #title>
                <entity-title-rename
                    :current-name="currentFunction.name"
                    :save-name-function="saveNameFunction"
                />
            </template>
            <template #actions>
                <UiButton
                    variant="ghost"
                    size="icon"
                    v-tooltip.top="t('components.wizards.functionApply.applyFunction')"
                    @click="openFunctionApplyWizard(currentFunction.uid)"
                >
                    <svg-icon
                        type="mdi"
                        :path="mdiExportVariant"
                        :size="deviceStore.getREMSize(1.25)"
                    />
                </UiButton>
                <UiButton
                    variant="ghost"
                    size="icon"
                    v-tooltip.top="t('layout.menu.tooltips.duplicate')"
                    @click="duplicateFunction"
                >
                    <svg-icon
                        type="mdi"
                        :path="mdiContentDuplicate"
                        :size="deviceStore.getREMSize(1.25)"
                    />
                </UiButton>
                <UiButton
                    v-if="currentFunction.uid !== '0'"
                    variant="ghost"
                    size="icon"
                    v-tooltip.top="t('views.functions.deleteFunction')"
                    @click="deleteFunction"
                >
                    <svg-icon
                        type="mdi"
                        :path="mdiDeleteOutline"
                        :size="deviceStore.getREMSize(1.25)"
                    />
                </UiButton>
                <div class="p-2">
                    <UiButton
                        class="w-32"
                        :class="{ 'animate-pulse-fast': contextIsDirty }"
                        v-tooltip.top="t('views.functions.saveFunction')"
                        @click="saveFunctionState"
                    >
                        <svg-icon
                            class="outline-0"
                            type="mdi"
                            :path="mdiContentSaveOutline"
                            :size="deviceStore.getREMSize(1.5)"
                        />
                    </UiButton>
                </div>
            </template>
            <div
                v-if="usedByProfiles.length > 0"
                class="w-full mx-4 mb-2 flex flex-wrap items-center gap-x-1 gap-y-0.5 text-sm text-text-color-secondary"
            >
                <span>{{ t('views.functions.usedBy') }}:</span>
                <span
                    v-for="(profile, index) in usedByProfiles"
                    :key="profile.uid"
                    class="whitespace-nowrap"
                >
                    <RouterLink
                        :to="{ name: 'profiles', params: { profileUID: profile.uid } }"
                        class="inline-flex items-center gap-1 rounded align-middle text-accent outline-none hover:underline focus-visible:ring-2 focus-visible:ring-accent"
                    >
                        <svg-icon
                            type="mdi"
                            :path="mdiChartMultiple"
                            :size="14"
                            class="shrink-0 text-text-color-secondary"
                        />
                        {{ profile.name }}
                    </RouterLink>
                    <span v-if="index < usedByProfiles.length - 1">,</span>
                </span>
            </div>
        </entity-page-header>
        <ScrollAreaRoot class="min-h-0 flex-1" style="--scrollbar-size: 10px">
            <ScrollAreaViewport class="p-4 h-full w-full">
                <div class="grid w-full max-w-4xl grid-cols-1 items-start gap-4 xl:grid-cols-2">
                    <UiSettingsCard :title="t('views.functions.stepSizeTitle')">
                        <UiSettingRow
                            v-tooltip.top="t('views.functions.fixedStepSizeTooltip')"
                            :label="t('views.functions.fixedStepSize')"
                        >
                            <UiSwitch
                                v-model="chosenFixedStepSize"
                                @update:model-value="updateFixedStepSize"
                            />
                        </UiSettingRow>
                        <UiSettingRow
                            v-tooltip.top="t('views.functions.asymmetricTooltip')"
                            :label="t('views.functions.asymmetric')"
                        >
                            <UiSwitch
                                v-model="chosenAsymmetric"
                                @update:model-value="updateSymmetricStepSize"
                            />
                        </UiSettingRow>
                        <UiSettingRow
                            v-tooltip.top="
                                chosenFixedStepSize
                                    ? chosenAsymmetric
                                        ? t('views.functions.stepSizeFixedIncreasingTooltip')
                                        : t('views.functions.stepSizeFixedTooltip')
                                    : chosenAsymmetric
                                      ? t('views.functions.stepSizeMinIncreasingTooltip')
                                      : t('views.functions.stepSizeMinTooltip')
                            "
                            :label="
                                chosenFixedStepSize
                                    ? chosenAsymmetric
                                        ? t('views.functions.stepSizeFixedIncreasing')
                                        : t('views.functions.stepSizeFixed')
                                    : chosenAsymmetric
                                      ? t('views.functions.stepSizeMinIncreasing')
                                      : t('views.functions.stepSizeMin')
                            "
                        >
                            <UiNumberInput
                                v-model="chosenStepDutyMinimum"
                                :min="dutyMin"
                                :max="chosenFixedStepSize ? dutyMax : chosenStepDutyMaximum"
                                :suffix="t('common.percentUnit')"
                            />
                        </UiSettingRow>
                        <UiSettingRow
                            v-if="!chosenFixedStepSize"
                            v-tooltip.top="
                                chosenAsymmetric
                                    ? t('views.functions.stepSizeMaxIncreasingTooltip')
                                    : t('views.functions.stepSizeMaxTooltip')
                            "
                            :label="
                                chosenAsymmetric
                                    ? t('views.functions.stepSizeMaxIncreasing')
                                    : t('views.functions.stepSizeMax')
                            "
                        >
                            <UiNumberInput
                                v-model="chosenStepDutyMaximum"
                                :min="chosenStepDutyMinimum"
                                :max="dutyMax"
                                :suffix="t('common.percentUnit')"
                            />
                        </UiSettingRow>
                        <UiSettingRow
                            v-if="chosenAsymmetric"
                            v-tooltip.top="
                                chosenFixedStepSize
                                    ? t('views.functions.stepSizeFixedDecreasingTooltip')
                                    : t('views.functions.stepSizeMinDecreasingTooltip')
                            "
                            :label="
                                chosenFixedStepSize
                                    ? t('views.functions.stepSizeFixedDecreasing')
                                    : t('views.functions.stepSizeMinDecreasing')
                            "
                        >
                            <UiNumberInput
                                v-model="chosenStepSizeMinDecreasing"
                                :min="dutyMin"
                                :max="chosenFixedStepSize ? dutyMax : chosenStepSizeMaxDecreasing"
                                :suffix="t('common.percentUnit')"
                            />
                        </UiSettingRow>
                        <UiSettingRow
                            v-if="chosenAsymmetric && !chosenFixedStepSize"
                            v-tooltip.top="t('views.functions.stepSizeMaxDecreasingTooltip')"
                            :label="t('views.functions.stepSizeMaxDecreasing')"
                        >
                            <UiNumberInput
                                v-model="chosenStepSizeMaxDecreasing"
                                :min="Math.max(dutyMin, chosenStepSizeMinDecreasing)"
                                :max="dutyMax"
                                :suffix="t('common.percentUnit')"
                            />
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard :title="t('views.functions.stepOverrides')">
                        <UiSettingRow
                            v-tooltip.top="t('views.functions.thresholdHoppingTooltip')"
                            :label="t('views.functions.thresholdHopping')"
                        >
                            <UiSwitch v-model="chosenThresholdHopping" />
                        </UiSettingRow>
                        <UiSettingRow
                            v-tooltip.top="t('views.functions.bypassMinAtExtremesTooltip')"
                            :label="t('views.functions.bypassMinAtExtremes')"
                        >
                            <UiSwitch v-model="chosenBypassMinAtExtremes" />
                        </UiSettingRow>
                    </UiSettingsCard>
                    <UiSettingsCard :title="t('views.functions.responseTiming')">
                        <UiSettingRow
                            v-tooltip.top="t('views.functions.timingModeTooltip')"
                            :label="t('views.functions.timingMode')"
                        >
                            <UiToggleGroup
                                v-model="chosenTimingMode"
                                :options="timingModeOptions"
                                size="sm"
                            />
                        </UiSettingRow>
                        <template
                            v-if="chosenTimingMode === FunctionTimingMode.StabilizationWindow"
                        >
                            <UiSettingRow
                                v-tooltip.top="t('views.functions.windowUpTooltip')"
                                :label="t('views.functions.windowUp')"
                            >
                                <UiNumberInput
                                    v-model="chosenWindowUp"
                                    :min="0"
                                    :max="STABILIZATION_WINDOW_UP_SECONDS_MAX"
                                    :suffix="t('common.secondAbbr')"
                                />
                            </UiSettingRow>
                            <UiSettingRow
                                v-tooltip.top="t('views.functions.windowDownTooltip')"
                                :label="t('views.functions.windowDown')"
                            >
                                <UiNumberInput
                                    v-model="chosenWindowDown"
                                    :min="0"
                                    :max="STABILIZATION_WINDOW_DOWN_SECONDS_MAX"
                                    :suffix="t('common.secondAbbr')"
                                />
                            </UiSettingRow>
                        </template>
                        <template v-if="chosenTimingMode === FunctionTimingMode.Hysteresis">
                            <UiSettingRow
                                v-tooltip.top="t('views.functions.hysteresisThresholdTooltip')"
                                :label="t('views.functions.hysteresisThreshold')"
                            >
                                <UiNumberInput
                                    v-model="chosenDeviance"
                                    :min="devianceMin"
                                    :max="devianceMax"
                                    :step="0.1"
                                    :suffix="t('common.tempUnit')"
                                />
                            </UiSettingRow>
                            <UiSettingRow
                                v-tooltip.top="t('views.functions.hysteresisDelayTooltip')"
                                :label="t('views.functions.hysteresisDelay')"
                            >
                                <UiNumberInput
                                    v-model="chosenDelay"
                                    :min="delayMin"
                                    :max="delayMax"
                                    :suffix="t('common.secondAbbr')"
                                />
                            </UiSettingRow>
                            <UiSettingRow
                                v-tooltip.top="t('views.functions.onlyDownwardTooltip')"
                                :label="t('views.functions.onlyDownward')"
                            >
                                <UiSwitch v-model="chosenOnlyDownward" />
                            </UiSettingRow>
                        </template>
                    </UiSettingsCard>
                </div>
            </ScrollAreaViewport>
            <ScrollAreaScrollbar
                class="flex select-none touch-none p-0.5 bg-transparent transition-colors duration-[120ms] ease-out data-[orientation=vertical]:w-2.5"
                orientation="vertical"
            >
                <ScrollAreaThumb
                    class="flex-1 bg-border-one opacity-80 rounded-lg relative before:content-[''] before:absolute before:top-1/2 before:left-1/2 before:-translate-x-1/2 before:-translate-y-1/2 before:w-full before:h-full before:min-w-[44px] before:min-h-[44px]"
                />
            </ScrollAreaScrollbar>
        </ScrollAreaRoot>
    </div>
</template>

<style scoped lang="scss"></style>

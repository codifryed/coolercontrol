<!--
  SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { mdiAlertOutline, mdiCogs } from '@mdi/js'
import HelpIcon from '@/components/info/HelpIcon.vue'
import { PopoverContent, PopoverPortal, PopoverRoot, PopoverTrigger } from 'reka-ui'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import ChannelCalibrationPanel from '@/components/ChannelCalibrationPanel.vue'
import { computed, nextTick, ref, Ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { UID } from '@/models/Device.ts'
import { ChannelExtensionNames } from '@/models/SpeedOptions.ts'
import { Profile } from '@/models/Profile.ts'
import { firmwareCurveApplicable } from '@/shell/cooling/firmwareCurve.ts'
import { CCChannelSettings, ChannelExtensions } from '@/models/CCSettings.ts'
import { ErrorResponse } from '@/models/ErrorResponse.ts'
import UiSwitch from '@/shell/ui/UiSwitch.vue'
import { useToast } from '@/shell/toast'

const props = defineProps<{
    deviceUID: UID
    channelName: string
    chosenProfile?: Profile
}>()
const emit = defineEmits<{
    (e: 'change'): void
}>()
const deviceStore = useDeviceStore()
const settingsStore = useSettingsStore()
const toast = useToast()
const { t } = useI18n()
const isPopupOpen = ref(false)
const hwFanCurve: Ref<boolean> = ref(false)
const currentChannelExtension: Ref<ChannelExtensionNames | undefined> = ref()

const calibrationEligible = computed((): boolean => {
    for (const device of deviceStore.allDevices()) {
        if (device.uid !== props.deviceUID) continue
        const channelInfo = device.info?.channels.get(props.channelName)
        if (channelInfo?.speed_options?.fixed_enabled) {
            return true
        }
    }
    return false
})

for (const device of deviceStore.allDevices()) {
    if (device.uid === props.deviceUID && device.info != null) {
        const channelInfo = device.info.channels.get(props.channelName)
        if (channelInfo?.speed_options?.extension != null) {
            const channelExtensionSettings = settingsStore.ccDeviceSettings
                .get(props.deviceUID)
                ?.channel_settings.get(props.channelName)?.extension
            switch (channelInfo.speed_options.extension) {
                case ChannelExtensionNames.AmdRdnaGpu:
                    currentChannelExtension.value = ChannelExtensionNames.AmdRdnaGpu
                    if (channelExtensionSettings?.hw_fan_curve_enabled != null) {
                        hwFanCurve.value = channelExtensionSettings.hw_fan_curve_enabled
                    }
                    break
                case ChannelExtensionNames.AutoHWCurve:
                    currentChannelExtension.value = ChannelExtensionNames.AutoHWCurve
                    if (channelExtensionSettings?.auto_hw_curve_enabled != null) {
                        hwFanCurve.value = channelExtensionSettings.auto_hw_curve_enabled
                    }
                    break
                default:
                    break
            }
        }
    }
}
const hwFanCurveIsApplicable = computed((): boolean => {
    const isApplicable = firmwareCurveApplicable(
        props.chosenProfile,
        props.deviceUID,
        currentChannelExtension.value,
    )
    if (!isApplicable) {
        nextTick(() => {
            hwFanCurve.value = false
        })
    }
    return isApplicable
})

const saveChannelExtensionSettings = async () => {
    if (currentChannelExtension.value == null || !hwFanCurveIsApplicable.value) return
    let newExtensionSettings: ChannelExtensions | undefined = undefined
    if (currentChannelExtension.value === ChannelExtensionNames.AmdRdnaGpu && hwFanCurve.value) {
        newExtensionSettings = {
            hw_fan_curve_enabled: true,
        }
    } else if (
        currentChannelExtension.value === ChannelExtensionNames.AutoHWCurve &&
        hwFanCurve.value
    ) {
        newExtensionSettings = {
            auto_hw_curve_enabled: true,
        }
    }
    const deviceSettings = settingsStore.ccDeviceSettings.get(props.deviceUID)!
    if (newExtensionSettings === undefined) {
        const ccChannelSettings = deviceSettings.channel_settings.get(props.channelName)
        if (ccChannelSettings == null) {
            return
        }
        const changed = ccChannelSettings.extension != null
        ccChannelSettings.extension = undefined
        if (changed) {
            const result = await deviceStore.daemonClient.saveCCDeviceSettings(
                props.deviceUID,
                deviceSettings,
            )
            if (result instanceof ErrorResponse) {
                toast.add({
                    severity: 'error',
                    summary: t('common.error'),
                    detail: result.error || t('components.channelExtensionSettings.saveError'),
                    life: 6000,
                })
            }
        }
        return
    }
    let ccChannelSettings =
        deviceSettings.channel_settings.get(props.channelName) ?? new CCChannelSettings()
    ccChannelSettings.extension = newExtensionSettings
    deviceSettings.channel_settings.set(props.channelName, ccChannelSettings)
    const result = await deviceStore.daemonClient.saveCCDeviceSettings(
        props.deviceUID,
        deviceSettings,
    )
    if (result instanceof ErrorResponse) {
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: result.error || t('components.channelExtensionSettings.saveError'),
            life: 6000,
        })
    }
}
defineExpose({
    saveChannelExtensionSettings,
})
</script>

<template>
    <div
        v-tooltip.top="{
            value: t('components.channelExtensionSettings.title'),
            disabled: isPopupOpen,
        }"
    >
        <popover-root v-model:open="isPopupOpen">
            <popover-trigger
                class="h-[2.375rem] gap-1.5 rounded-lg border-2 border-border-one bg-control !py-1.5 !px-2.5 text-text-color outline-0 text-center justify-center items-center flex !m-0 hover:bg-surface-hover"
            >
                <svg-icon
                    class="outline-0"
                    type="mdi"
                    :path="mdiCogs"
                    :size="deviceStore.getREMSize(1.35)"
                />
                <span>{{ t('layout.topbar.settings') }}</span>
            </popover-trigger>
            <popover-portal>
                <popover-content
                    side="bottom"
                    class="z-[1300] max-w-[var(--reka-popover-content-available-width)]"
                >
                    <div
                        class="w-full bg-bg-two border border-border-one p-2 rounded-lg text-text-color pb-4 shadow-overlay-lg"
                    >
                        <div class="font-semibold pb-2.5 pt-1 text-center">
                            {{ t('components.channelExtensionSettings.title') }}
                        </div>
                        <table v-if="currentChannelExtension != null">
                            <tbody>
                                <tr>
                                    <td class="w-24 text-end pl-4">
                                        <div class="flex flex-row leading-none items-center">
                                            <HelpIcon
                                                class="mr-2"
                                                :text="
                                                    t(
                                                        'components.channelExtensionSettings.firmwareControlledProfileDesc',
                                                    )
                                                "
                                            />
                                            {{
                                                t(
                                                    'components.channelExtensionSettings.firmwareControlledProfile',
                                                )
                                            }}
                                            <div
                                                class="ml-2 w-2"
                                                v-tooltip.top="
                                                    t(
                                                        'components.channelExtensionSettings.firmwareControlDisabled',
                                                    )
                                                "
                                            >
                                                <svg-icon
                                                    v-if="!hwFanCurveIsApplicable"
                                                    type="mdi"
                                                    :path="mdiAlertOutline"
                                                    :size="deviceStore.getREMSize(1.25)"
                                                    style="color: rgb(var(--colors-red))"
                                                />
                                            </div>
                                        </div>
                                    </td>
                                    <td class="w-24 px-2 text-center">
                                        <UiSwitch
                                            v-model="hwFanCurve"
                                            :disabled="!hwFanCurveIsApplicable"
                                            @update:model-value="emit('change')"
                                        />
                                    </td>
                                </tr>
                            </tbody>
                        </table>
                        <div
                            v-if="calibrationEligible"
                            :class="[
                                'px-2',
                                currentChannelExtension != null
                                    ? 'mt-3 pt-3 border-t border-border-one'
                                    : 'pt-1',
                            ]"
                        >
                            <channel-calibration-panel
                                :device-u-i-d="deviceUID"
                                :channel-name="channelName"
                                @request-close="isPopupOpen = false"
                            />
                        </div>
                    </div>
                </popover-content>
            </popover-portal>
        </popover-root>
    </div>
</template>

<style scoped lang="scss"></style>

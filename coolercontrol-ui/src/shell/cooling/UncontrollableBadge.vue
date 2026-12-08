<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// Silent for working hardware: there is nothing to tell a user about a fan that
// already does what they ask.
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import { mdiFanOff } from '@mdi/js'
import { computed } from 'vue'
import { useI18n } from 'vue-i18n'
import { ChannelVerdict } from '@/models/DeviceHealth.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import UiTooltip from '@/shell/ui/UiTooltip.vue'
import type { UID } from '@/models/Device.ts'

const props = withDefaults(defineProps<{ deviceUID: UID; channelName: string; size?: number }>(), {
    size: 14,
})

const { t } = useI18n()
const settingsStore = useSettingsStore()

const verdictRef = computed(() => settingsStore.channelVerdict(props.deviceUID, props.channelName))

// Static keys per verdict: a template-literal key is invisible to the i18n
// sweep and an unused-key prune has deleted that kind of key here before.
const tooltip = computed<string>(() => {
    switch (verdictRef.value?.verdict) {
        case ChannelVerdict.FirmwareOverride:
            return t('layout.shell.coolingPage.verdictFirmwareOverride')
        case ChannelVerdict.FamilyMayNeedOutOfTree:
            return t('layout.shell.coolingPage.verdictFamilyMayNeedOutOfTree')
        case ChannelVerdict.NotSupportedByDriver:
            return t('layout.shell.coolingPage.verdictNotSupportedByDriver')
        case ChannelVerdict.NoPwm:
            return t('layout.shell.coolingPage.verdictNoPwm')
        case ChannelVerdict.PwmReadOnly:
            return t('layout.shell.coolingPage.verdictPwmReadOnly')
        case ChannelVerdict.IgnoresDuty:
            return t('layout.shell.coolingPage.verdictIgnoresDuty')
        case ChannelVerdict.Unverifiable:
            return t('layout.shell.coolingPage.verdictUnverifiable')
        default:
            return t('layout.shell.coolingPage.notControllable')
    }
})

// Unverifiable is not a failure to drive the fan, only a failure to prove it
// responded, so it must not be badged as uncontrollable.
const active = computed(
    () =>
        verdictRef.value != null &&
        verdictRef.value.verdict !== ChannelVerdict.Controllable &&
        verdictRef.value.verdict !== ChannelVerdict.Unverifiable,
)
</script>

<template>
    <UiTooltip v-if="active" :text="tooltip">
        <svg-icon
            type="mdi"
            :path="mdiFanOff"
            :size="size"
            class="shrink-0 text-text-color-secondary"
        />
    </UiTooltip>
</template>

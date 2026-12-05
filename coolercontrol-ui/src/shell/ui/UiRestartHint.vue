<!--
  SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// Tag beside a setting's label whose change only takes effect after a daemon
// restart. Goes in the row's label slot, warning-colored.
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import { mdiRestart } from '@mdi/js'
import { useI18n } from 'vue-i18n'

const { t } = useI18n()
</script>

<template>
    <span
        class="inline-flex shrink-0 items-center gap-1 rounded-full border border-warning/40 px-2 text-xs font-medium text-warning"
    >
        <svg-icon type="mdi" :path="mdiRestart" :size="12" aria-hidden="true" />
        {{ t('layout.settings.restartRequired') }}
    </span>
</template>

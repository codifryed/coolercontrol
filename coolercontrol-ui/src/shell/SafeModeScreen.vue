<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<!-- Shown instead of the shell while the daemon is in safe mode: a config file
     that device control depends on is invalid, so there is nothing to operate. -->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import { mdiAlertOutline, mdiBackupRestore, mdiSync } from '@mdi/js'
import { useI18n } from 'vue-i18n'
import { useDaemonState } from '@/stores/DaemonState.ts'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { useSystemActions } from '@/composables/useSystemActions.ts'
import ConfigProblems from '@/shell/ConfigProblems.vue'
import UiButton from '@/shell/ui/UiButton.vue'

const { t } = useI18n()
const daemonState = useDaemonState()
const deviceStore = useDeviceStore()
const { restartDaemonAndUI } = useSystemActions()
</script>

<template>
    <div class="h-screen w-full overflow-y-auto bg-bg-one text-text-color">
        <div class="mx-auto flex max-w-3xl flex-col gap-5 px-6 py-10">
            <!-- Only what is announced is in the alert, not the controls below it. -->
            <div class="flex flex-col gap-5" role="alert">
                <h1 class="flex items-center gap-3 text-3xl">
                    <svg-icon type="mdi" :path="mdiAlertOutline" :size="32" class="text-warning" />
                    {{ t('views.configHealth.safeModeTitle') }}
                </h1>
                <p class="text-base leading-relaxed text-text-color-secondary">
                    {{ t('views.configHealth.safeModeIntro') }}
                </p>
            </div>
            <ConfigProblems :problems="daemonState.healthCheck.details.config_problems" />
            <div class="flex flex-wrap justify-end gap-2">
                <UiButton variant="outline" class="gap-1" @click="deviceStore.showConfigBackups()">
                    <svg-icon type="mdi" :path="mdiBackupRestore" :size="18" />
                    {{ t('views.backups.restoreBackup') }}
                </UiButton>
                <UiButton class="gap-1" @click="restartDaemonAndUI">
                    <svg-icon type="mdi" :path="mdiSync" :size="18" />
                    {{ t('layout.topbar.restartDaemonAndUI') }}
                </UiButton>
            </div>
        </div>
    </div>
</template>

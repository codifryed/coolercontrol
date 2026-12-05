<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
import { onMounted, ref, type Ref } from 'vue'
import { useDeviceStore } from '@/stores/DeviceStore'
import { useSettingsStore } from '@/stores/SettingsStore'
import { useToast } from '@/shell/toast'
import { useConfirm } from '@/shell/confirm'
import { useSystemActions } from '@/composables/useSystemActions.ts'
import { useI18n } from 'vue-i18n'
import { ErrorResponse } from '@/models/ErrorResponse'
import type { BackupInfo } from '@/models/Backup'
import { reasonKey, reasonSeverity, restoreCommand } from '@/shell/backups'
import { copyText } from '@/shell/clipboard'
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import {
    mdiAlertOutline,
    mdiBackupRestore,
    mdiContentCopy,
    mdiContentSaveOutline,
    mdiSync,
} from '@mdi/js'
import UiButton from '@/shell/ui/UiButton.vue'
import UiTable from '@/shell/ui/UiTable.vue'
import UiTag from '@/shell/ui/UiTag.vue'

const deviceStore = useDeviceStore()
const settingsStore = useSettingsStore()
const toast = useToast()
const confirm = useConfirm()
const { restartNow } = useSystemActions()
const { t } = useI18n()

const backups: Ref<BackupInfo[]> = ref([])
const directory: Ref<string> = ref('')
const loading: Ref<boolean> = ref(false)
const creating: Ref<boolean> = ref(false)
const restorePending: Ref<boolean> = ref(false)
const restoring: Ref<boolean> = ref(false)
// Fixed for the page's life: a restart reloads it. The daemon refuses a backup in
// safe mode, and takes none of the invalid config before a restore.
const safeMode: boolean = deviceStore.daemonClient.safeMode

async function loadBackups(): Promise<void> {
    loading.value = true
    const result = await deviceStore.daemonClient.listBackups()
    loading.value = false
    if (result instanceof ErrorResponse) {
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: result.error || t('views.backups.loadError'),
        })
        return
    }
    backups.value = result.backups
    directory.value = result.directory
    restorePending.value = result.restore_pending
}

async function backUpNow(): Promise<void> {
    creating.value = true
    const result = await deviceStore.daemonClient.createBackup()
    creating.value = false
    if (result instanceof ErrorResponse) {
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: result.error || t('views.backups.createError'),
        })
        return
    }
    toast.add({
        severity: 'success',
        summary: t('common.success'),
        detail: t('views.backups.created'),
    })
    await loadBackups()
}

async function copyRestoreCommand(backup: BackupInfo): Promise<void> {
    await copyText(restoreCommand(backup.path))
    toast.add({ severity: 'info', summary: t('views.backups.commandCopied'), life: 2000 })
}

function confirmRestore(backup: BackupInfo): void {
    confirm.require({
        header: t('views.backups.restoreConfirmHeader'),
        message: t(
            safeMode ? 'views.backups.restoreConfirmSafeMode' : 'views.backups.restoreConfirm',
            { taken: formatDate(backup) },
        ),
        icon: mdiAlertOutline,
        defaultFocus: 'reject',
        accept: () => restore(backup),
    })
}

async function restore(backup: BackupInfo): Promise<void> {
    restoring.value = true
    const result = await deviceStore.daemonClient.restoreBackup(backup.name)
    if (result instanceof ErrorResponse) {
        restoring.value = false
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: result.error || t('views.backups.restoreError'),
        })
        return
    }
    restorePending.value = true
    // Reloads the UI once the daemon is back, with the restored config.
    await restartNow()
    restoring.value = false
}

async function cancelRestore(): Promise<void> {
    const result = await deviceStore.daemonClient.cancelBackupRestore()
    if (result instanceof ErrorResponse) {
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: result.error || t('views.backups.cancelError'),
        })
        return
    }
    restorePending.value = false
}

function formatDate(backup: BackupInfo): string {
    if (backup.created == null) return backup.name
    const options: Intl.DateTimeFormatOptions = settingsStore.time24 ? { hour12: false } : {}
    return new Date(backup.created).toLocaleString(undefined, options)
}

onMounted(loadBackups)
</script>

<template>
    <div class="flex max-w-[56rem] flex-col gap-4">
        <p class="text-text-color-secondary">{{ t('views.backups.description') }}</p>
        <div
            v-if="restorePending"
            role="status"
            class="flex flex-wrap items-center justify-between gap-3 rounded-lg border border-border-one bg-bg-two p-3"
        >
            <span>{{ t('views.backups.restorePending') }}</span>
            <div class="flex gap-2">
                <UiButton variant="outline" :disabled="restoring" @click="cancelRestore">
                    {{ t('views.backups.cancelRestore') }}
                </UiButton>
                <UiButton class="gap-1" :disabled="restoring" @click="restartNow">
                    <svg-icon type="mdi" :path="mdiSync" :size="18" />
                    {{ t('views.backups.restartNow') }}
                </UiButton>
            </div>
        </div>
        <div v-if="!safeMode" class="flex items-center gap-3">
            <UiButton class="gap-1" :disabled="creating" @click="backUpNow">
                <svg-icon type="mdi" :path="mdiContentSaveOutline" :size="18" />
                {{ t('views.backups.backUpNow') }}
            </UiButton>
        </div>
        <UiTable bordered>
            <template #head>
                <tr>
                    <th>{{ t('views.backups.taken') }}</th>
                    <th>{{ t('views.backups.reason') }}</th>
                    <th>{{ t('views.backups.version') }}</th>
                    <th>{{ t('views.backups.files') }}</th>
                    <th class="w-24">{{ t('views.backups.restore') }}</th>
                </tr>
            </template>
            <tr v-if="loading && backups.length === 0">
                <td colspan="5" class="text-center text-text-color-secondary">
                    {{ t('common.loading') }}
                </td>
            </tr>
            <tr v-else-if="backups.length === 0">
                <td colspan="5" class="text-center text-text-color-secondary">
                    {{ t('views.backups.none') }}
                </td>
            </tr>
            <tr v-for="backup in backups" v-else :key="backup.name">
                <td v-tooltip.top="backup.name">{{ formatDate(backup) }}</td>
                <td>
                    <UiTag
                        :value="t(reasonKey(backup.reason))"
                        :severity="reasonSeverity(backup.reason)"
                    />
                </td>
                <td>{{ backup.daemon_version ?? t('views.backups.reasons.unknown') }}</td>
                <td v-tooltip.top="backup.files.join(', ')">{{ backup.files.length }}</td>
                <td class="whitespace-nowrap">
                    <UiButton
                        variant="ghost"
                        size="icon"
                        :disabled="restoring"
                        :aria-label="t('views.backups.restoreThis')"
                        v-tooltip.top="t('views.backups.restoreThis')"
                        @click="confirmRestore(backup)"
                    >
                        <svg-icon type="mdi" :path="mdiBackupRestore" :size="18" />
                    </UiButton>
                    <UiButton
                        variant="ghost"
                        size="icon"
                        :aria-label="t('views.backups.copyCommand')"
                        v-tooltip.top="t('views.backups.copyCommand')"
                        @click="copyRestoreCommand(backup)"
                    >
                        <svg-icon type="mdi" :path="mdiContentCopy" :size="18" />
                    </UiButton>
                </td>
            </tr>
        </UiTable>
        <p class="text-sm text-text-color-secondary">
            {{ t('views.backups.restoreHint') }}
        </p>
        <p v-if="directory" class="text-sm text-text-color-secondary">
            {{ t('views.backups.directory') }} <code>{{ directory }}</code>
        </p>
    </div>
</template>

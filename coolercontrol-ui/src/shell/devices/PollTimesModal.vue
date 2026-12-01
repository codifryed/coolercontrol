<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// Every device's poll time in one table, slowest first, so the expensive ones
// stand out. A modal because the list grows with the machine. Loaded when
// opened and on request, never polled.
import { computed, ref, watch } from 'vue'
import { useI18n } from 'vue-i18n'
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon'
import { mdiLoading } from '@mdi/js'
import UiButton from '@/shell/ui/UiButton.vue'
import UiModal from '@/shell/ui/UiModal.vue'
import UiTable from '@/shell/ui/UiTable.vue'
import { defaultStatsResponse, type StatsResponseDTO } from '@/models/Stats.ts'
import { formatMilliseconds, measured, pollTimeRows } from '@/shell/devices/pollTimes.ts'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'

const open = defineModel<boolean>('open', { required: true })
const { t } = useI18n()
const deviceStore = useDeviceStore()
const settingsStore = useSettingsStore()

const stats = ref<StatsResponseDTO>(defaultStatsResponse())
const loading = ref(false)

async function load(): Promise<void> {
    // Guarded here and not by disabling the button, which would flash on every refresh.
    if (loading.value) return
    loading.value = true
    stats.value = await deviceStore.daemonClient.getStats()
    loading.value = false
}

watch(open, (isOpen) => {
    if (isOpen) void load()
})

const rows = computed(() => pollTimeRows(stats.value))
const allDevices = computed(() => measured(stats.value.poll_time_ms))
const deviceName = (uid: string): string => settingsStore.allUIDeviceSettings.get(uid)?.name ?? uid
const numberCell = '!text-right tabular-nums'
// Shown where nothing was measured, which is not the same as zero.
const NOT_MEASURED = '-'
const cell = (milliseconds: number | undefined): string =>
    milliseconds != null ? formatMilliseconds(milliseconds) : NOT_MEASURED
</script>

<template>
    <UiModal
        v-model:open="open"
        :title="t('views.appInfo.pollTimes')"
        :description="t('views.appInfo.pollTimesDescription')"
        :content-style="{ width: '75vw' }"
    >
        <div class="flex flex-col gap-3">
            <p class="text-base text-text-color-secondary">
                {{ t('views.appInfo.pollTimesDescription') }}
            </p>
            <div class="flex flex-wrap items-center gap-4 text-base text-text-color">
                <span v-if="allDevices != null">
                    <span class="text-text-color-secondary">
                        {{ t('views.appInfo.pollTimesAllDevices') }}
                    </span>
                    {{
                        t('components.deviceInfo.pollTimeValue', {
                            avg: formatMilliseconds(allDevices.avg),
                            max: formatMilliseconds(allDevices.max),
                        })
                    }}
                </span>
                <UiButton class="ml-auto" @click="load">
                    {{ t('views.appInfo.pollTimesRefresh') }}
                </UiButton>
            </div>
            <div
                v-if="loading && rows.length === 0"
                class="flex items-center gap-2 p-3 text-base text-text-color-secondary"
            >
                <svg-icon type="mdi" :path="mdiLoading" :size="20" class="animate-spin" />
                {{ t('common.loading') }}
            </div>
            <div v-else-if="rows.length === 0" class="p-3 text-base text-text-color-secondary">
                {{ t('views.appInfo.pollTimesEmpty') }}
            </div>
            <div v-else class="max-h-[60vh] overflow-auto">
                <UiTable bordered>
                    <template #head>
                        <tr>
                            <th rowspan="2">{{ t('components.sensorTable.device') }}</th>
                            <th colspan="2" :class="numberCell">
                                {{ t('views.appInfo.pollTimeMs') }}
                            </th>
                            <th colspan="2" :class="numberCell">
                                {{ t('views.appInfo.writeTimeMs') }}
                            </th>
                        </tr>
                        <tr>
                            <template v-for="pair in 2" :key="pair">
                                <th :class="numberCell">{{ t('components.chartStats.avg') }}</th>
                                <th :class="numberCell">{{ t('components.chartStats.max') }}</th>
                            </template>
                        </tr>
                    </template>
                    <tr v-for="row in rows" :key="row.uid">
                        <td>
                            <RouterLink
                                :to="{ name: 'devices-device', params: { deviceUID: row.uid } }"
                                class="rounded outline-none hover:underline focus-visible:ring-2 focus-visible:ring-accent"
                                @click="open = false"
                            >
                                {{ deviceName(row.uid) }}
                            </RouterLink>
                        </td>
                        <td :class="numberCell">{{ cell(row.pollTime.avg) }}</td>
                        <td :class="numberCell">{{ cell(row.pollTime.max) }}</td>
                        <td :class="numberCell">{{ cell(row.writeTime?.avg) }}</td>
                        <td :class="numberCell">{{ cell(row.writeTime?.max) }}</td>
                    </tr>
                </UiTable>
            </div>
        </div>
    </UiModal>
</template>

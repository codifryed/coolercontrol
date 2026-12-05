<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import {
    mdiBackupRestore,
    mdiBugOutline,
    mdiMonitor,
    mdiPaletteOutline,
    mdiRadar,
    mdiRocketLaunchOutline,
    mdiSpeedometer,
    mdiTuneVariant,
    mdiWater,
} from '@mdi/js'
import { computed } from 'vue'
import { useRoute } from 'vue-router'
import { useI18n } from 'vue-i18n'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import PanelHeader from '@/shell/PanelHeader.vue'

const { t } = useI18n()
const route = useRoute()
const deviceStore = useDeviceStore()

interface PanelEntry {
    tab: string
    labelKey: string
    icon: string
}

// Anchor params match AppSettings' section and card ids (single scrolling
// page), in the page's order.
const interfaceEntries = computed((): PanelEntry[] => {
    const entries = [
        { tab: 'general', labelKey: 'layout.settings.general', icon: mdiTuneVariant },
        { tab: 'appearance', labelKey: 'layout.settings.appearance', icon: mdiPaletteOutline },
    ]
    if (deviceStore.isQtApp()) {
        entries.push({ tab: 'desktop', labelKey: 'layout.settings.desktop', icon: mdiMonitor })
    }
    return entries
})
const DAEMON_ENTRIES: readonly PanelEntry[] = [
    { tab: 'startup', labelKey: 'layout.settings.groups.startup', icon: mdiRocketLaunchOutline },
    { tab: 'performance', labelKey: 'layout.settings.groups.performance', icon: mdiSpeedometer },
    { tab: 'devices', labelKey: 'layout.settings.groups.devices', icon: mdiRadar },
    { tab: 'liquidctl', labelKey: 'layout.settings.groups.liquidctl', icon: mdiWater },
    { tab: 'logging', labelKey: 'layout.settings.groups.logging', icon: mdiBugOutline },
    { tab: 'backups', labelKey: 'layout.settings.groups.backups', icon: mdiBackupRestore },
]
const groups = computed(() => [
    {
        tab: 'interface',
        labelKey: 'layout.settings.scopes.interface',
        entries: interfaceEntries.value,
    },
    { tab: 'daemon', labelKey: 'views.daemon.title', entries: DAEMON_ENTRIES },
])

// Legacy numeric params still arrive from old links (startup page etc.), and a
// section param marks its first card.
const ALIASES: Record<string, string> = {
    '0': 'general',
    '1': 'startup',
    '2': 'desktop',
    interface: 'general',
    theme: 'appearance',
    daemon: 'startup',
}
const isActive = (tab: string): boolean => {
    if (route.name !== 'settings') return false
    const param = (route.params.tabNumber as string) ?? 'general'
    return (ALIASES[param] ?? param) === tab
}
</script>

<template>
    <div class="flex flex-col gap-3 p-2 pb-24 text-base">
        <div v-for="group in groups" :key="group.tab" class="flex flex-col gap-0.5">
            <PanelHeader
                :label="t(group.labelKey)"
                :to="{ name: 'settings', params: { tabNumber: group.tab } }"
            />
            <RouterLink
                v-for="entry in group.entries"
                :key="entry.tab"
                :to="{ name: 'settings', params: { tabNumber: entry.tab } }"
                class="flex items-center gap-2 rounded-lg px-2 py-1.5 outline-none hover:bg-surface-hover focus-visible:ring-2 focus-visible:ring-accent"
                :class="isActive(entry.tab) ? 'bg-surface-hover text-accent' : 'text-text-color'"
            >
                <svg-icon
                    type="mdi"
                    :path="entry.icon"
                    :size="18"
                    class="shrink-0 text-text-color-secondary"
                />
                {{ t(entry.labelKey) }}
            </RouterLink>
        </div>
    </div>
</template>

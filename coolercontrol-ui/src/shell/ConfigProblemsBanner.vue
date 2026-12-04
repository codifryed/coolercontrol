<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<!-- A strip across the shell for as long as a config file is invalid. It cannot
     be dismissed: the feature behind the file is off until the next start. -->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import { mdiAlertOutline } from '@mdi/js'
import { computed, ref } from 'vue'
import { useI18n } from 'vue-i18n'
import { useDaemonState } from '@/stores/DaemonState.ts'
import ConfigProblems from '@/shell/ConfigProblems.vue'
import UiModal from '@/shell/ui/UiModal.vue'

const { t } = useI18n()
const daemonState = useDaemonState()
const problems = computed(() => daemonState.healthCheck.details.config_problems)
const fileNames = computed(() => problems.value.map((problem) => problem.name).join(', '))
const detailsOpen = ref(false)
</script>

<template>
    <!-- The alert role wraps the button: on the button it would replace the button role. -->
    <div v-if="problems.length > 0" role="alert">
        <button
            type="button"
            class="mb-2 flex w-full items-center gap-2 rounded-lg border border-warning bg-bg-one px-3 py-1.5 text-left text-sm text-text-color outline-0"
            @click="detailsOpen = true"
        >
            <svg-icon type="mdi" :path="mdiAlertOutline" :size="18" class="shrink-0 text-warning" />
            <span class="min-w-0 flex-1 truncate">
                {{ t('views.configHealth.bannerText', { files: fileNames }) }}
            </span>
            <span class="shrink-0 text-accent">{{ t('views.configHealth.details') }}</span>
        </button>
    </div>
    <UiModal
        v-model:open="detailsOpen"
        :title="t('views.configHealth.problemsTitle')"
        :content-style="{ width: 'min(90vw, 44rem)' }"
    >
        <ConfigProblems :problems="problems" />
    </UiModal>
</template>

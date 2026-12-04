<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<!-- The invalid config files the daemon found at startup, and how to fix one.
     Read-only: the user repairs the file by hand, the daemon never rewrites it. -->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import { mdiOpenInNew } from '@mdi/js'
import { useI18n } from 'vue-i18n'
import type { ConfigProblem } from '@/models/HealthCheck.ts'
import { CONFIG_FILES_DOCS_URL, fixCommands, problemClassKey } from '@/shell/configProblems.ts'

defineProps<{ problems: Array<ConfigProblem> }>()
const { t } = useI18n()
</script>

<template>
    <div class="flex flex-col gap-4 text-left">
        <ul class="flex flex-col gap-3">
            <li
                v-for="problem in problems"
                :key="problem.path"
                class="rounded-lg border border-border-one bg-bg-two p-3"
            >
                <div class="flex flex-wrap items-baseline justify-between gap-2">
                    <code class="select-all break-all text-text-color">{{ problem.path }}</code>
                    <span class="text-sm text-text-color-secondary">
                        {{ t(problemClassKey(problem.class)) }}
                    </span>
                </div>
                <p class="mt-2 whitespace-pre-wrap break-words font-mono text-sm text-error">
                    {{ problem.error }}
                </p>
            </li>
        </ul>
        <div class="text-sm text-text-color-secondary">
            <h3 class="mb-2 text-base text-text-color">{{ t('views.configHealth.fixTitle') }}</h3>
            <p class="mb-3">{{ t('views.configHealth.neverOverwritten') }}</p>
            <div
                v-for="step in fixCommands(problems)"
                :key="step.labelKey"
                class="mb-3 flex flex-col gap-1"
            >
                <span>{{ t(step.labelKey) }}</span>
                <code
                    v-for="command in step.commands"
                    :key="command"
                    class="select-all break-all rounded bg-bg-two px-2 py-1 text-text-color"
                    >{{ command }}</code
                >
            </div>
            <a
                target="_blank"
                :href="CONFIG_FILES_DOCS_URL"
                class="flex w-fit items-center gap-2 text-accent outline-0"
            >
                <svg-icon type="mdi" :path="mdiOpenInNew" :size="16" />
                {{ t('views.configHealth.docsLink') }}
            </a>
        </div>
    </div>
</template>

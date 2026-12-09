<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
import { useI18n } from 'vue-i18n'
import PasswordResetCommands from '@/components/PasswordResetCommands.vue'

// A reason means the daemon refuses every login, so no password was checked and only a reset
// lets anyone in.
defineProps<{ reason: string }>()

const { t } = useI18n()
</script>

<template>
    <div v-if="reason" class="flex flex-col gap-2">
        <p class="break-words">{{ reason }}</p>
        <PasswordResetCommands />
    </div>
    <p v-else>
        {{ t('views.error.accessDeniedMessage') }}
    </p>
</template>

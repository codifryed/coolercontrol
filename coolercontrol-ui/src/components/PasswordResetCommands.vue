<!--
  SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
import { copyText } from '@/shell/clipboard'
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon/lib/svg-icon.vue'
import { mdiContentCopy } from '@mdi/js'
import UiButton from '@/shell/ui/UiButton.vue'
import { useI18n } from 'vue-i18n'
import { useToast } from '@/shell/toast'

const { t } = useI18n()
const toast = useToast()

const RESET_COMMANDS: ReadonlyArray<{ labelKey: string; command: string }> = [
    {
        labelKey: 'components.password.forgotPasswordPackageLabel',
        command: 'sudo coolercontrold --reset-password',
    },
    {
        labelKey: 'components.password.forgotPasswordDockerLabel',
        command: 'sudo docker exec coolercontrold coolercontrold --reset-password',
    },
    {
        labelKey: 'components.password.forgotPasswordPodmanLabel',
        command: 'sudo podman exec coolercontrold coolercontrold --reset-password',
    },
]

const copyResetCommand = async (command: string): Promise<void> => {
    // A refused copy says nothing: the command is still visible for manual selection.
    if (!(await copyText(command))) return
    toast.add({
        severity: 'success',
        summary: t('components.password.forgotPasswordCommandCopied'),
        life: 1500,
    })
}
</script>

<template>
    <div v-for="reset in RESET_COMMANDS" :key="reset.command">
        <p class="text-text-color-secondary text-xs mb-1">
            {{ t(reset.labelKey) }}
        </p>
        <div class="flex items-center gap-2 bg-bg-two border border-border-one rounded px-2 py-1">
            <code class="flex-1 font-mono text-sm select-all break-words">{{ reset.command }}</code>
            <UiButton
                variant="ghost"
                size="icon"
                :aria-label="t('components.password.forgotPasswordCopyCommand')"
                v-tooltip.top="t('components.password.forgotPasswordCopyCommand')"
                @click="copyResetCommand(reset.command)"
            >
                <svg-icon type="mdi" :path="mdiContentCopy" :size="18" />
            </UiButton>
        </div>
    </div>
    <p class="text-text-color-secondary text-xs">
        {{ t('components.password.forgotPasswordContainerNote') }}
    </p>
</template>

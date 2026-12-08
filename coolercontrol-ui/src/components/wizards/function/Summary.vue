<!--
  SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon'
import { Function } from '@/models/Profile.ts'
import { useI18n } from 'vue-i18n'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import { mdiArrowLeft, mdiContentSaveOutline } from '@mdi/js'
import UiButton from '@/shell/ui/UiButton.vue'
import { v4 as uuidV4 } from 'uuid'
import { useToast } from '@/shell/toast'
import { useRouter } from 'vue-router'

interface Props {
    newFunction: Function
}

const props = defineProps<Props>()
const emit = defineEmits<{
    (e: 'nextStep', step: number): void
    (e: 'close'): void
}>()

const { t } = useI18n()
const deviceStore = useDeviceStore()
const settingsStore = useSettingsStore()
const toast = useToast()
const router = useRouter()

const removeLocallyCreatedFunction = (): void => {
    const functionIndex: number = settingsStore.functions.findIndex(
        (fun) => fun.uid === props.newFunction!.uid,
    )
    if (functionIndex === -1) {
        console.error('Function not found for removal: ' + props.newFunction.name)
        return
    }
    if (props.newFunction!.uid === '0') {
        return
    }
    settingsStore.functions.splice(functionIndex, 1)
}
const saveFunction = async (): Promise<void> => {
    settingsStore.functions.push(props.newFunction)
    const functionSuccess = await settingsStore.saveFunction(props.newFunction.uid)
    if (functionSuccess) {
    } else {
        removeLocallyCreatedFunction()
        console.error('Function could not be saved.')
        return
    }
    toast.add({
        severity: 'success',
        summary: t('common.success'),
        detail: t('views.functions.createFunction'),
        life: 3000,
    })
    emit('close')
    await router.push({
        name: 'functions',
        params: { functionUID: props.newFunction.uid },
        query: { key: uuidV4() },
    })
}
</script>

<template>
    <div class="flex flex-col justify-between min-w-96 w-[40vw] min-h-max h-[40vh]">
        <div class="flex flex-col gap-y-4">
            <span class="text-xl text-center underline">{{
                t('components.wizards.fanControl.summary')
            }}</span>
            <div class="w-full text-lg">
                <p>
                    {{ t('views.functions.newFunction') }}:
                    <span class="font-bold">{{ props.newFunction.name }}</span>
                    <br />
                    {{ t('components.wizards.profile.willCreated') }}
                </p>
            </div>
        </div>
        <div class="flex flex-row justify-between mt-4">
            <UiButton variant="ghost" class="w-24 bg-bg-one" @click="emit('nextStep', 11)">
                <svg-icon
                    class="outline-0"
                    type="mdi"
                    :path="mdiArrowLeft"
                    :size="deviceStore.getREMSize(1.5)"
                />
            </UiButton>
            <UiButton
                variant="solid"
                class="w-32"
                v-tooltip.top="t('views.speed.applySetting')"
                @click="saveFunction"
            >
                <svg-icon
                    class="outline-0"
                    type="mdi"
                    :path="mdiContentSaveOutline"
                    :size="deviceStore.getREMSize(1.5)"
                />
            </UiButton>
        </div>
    </div>
</template>

<style scoped lang="scss"></style>

<!--
  SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
  SPDX-License-Identifier: GPL-3.0-or-later
-->

<script setup lang="ts">
// @ts-ignore
import SvgIcon from '@jamescoyle/vue-icon'
import { Profile, ProfileTempSource, ProfileType, Function } from '@/models/Profile.ts'
import { UID } from '@/models/Device.ts'
import { useI18n } from 'vue-i18n'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import { mdiArrowLeft, mdiContentSaveOutline } from '@mdi/js'
import UiButton from '@/shell/ui/UiButton.vue'
import { DeviceSettingWriteProfileDTO } from '@/models/DaemonSettings.ts'
import { v4 as uuidV4 } from 'uuid'
import { useToast } from '@/shell/toast'
import { useRouter } from 'vue-router'

interface Props {
    deviceUID: UID
    channelName: string
    name: string
    type: ProfileType
    tempSource?: ProfileTempSource
    speedProfile: Array<[number, number]>
    tempMin?: number
    tempMax?: number
    functionUID: UID
    newFunction: Function | undefined
    memberProfileIds: Array<UID>
    offsetProfile: Array<[number, number]>
    isControlFlowView?: boolean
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

const channelLabel =
    settingsStore.allUIDeviceSettings
        .get(props.deviceUID)
        ?.sensorsAndChannels.get(props.channelName)?.name ?? props.channelName

const createNewFunction: boolean = props.newFunction != null
const functionName: string = createNewFunction
    ? props.newFunction!.name
    : (settingsStore.functions.find((fun) => fun.uid === props.functionUID)?.name ?? 'Unknown')

const removeLocallyCreatedFunction = (): void => {
    const functionIndex: number = settingsStore.functions.findIndex(
        (fun) => fun.uid === props.newFunction!.uid,
    )
    if (functionIndex === -1) {
        console.error('Function not found for removal: ' + functionName)
        return
    }
    if (props.newFunction!.uid === '0') {
        return
    }
    settingsStore.functions.splice(functionIndex, 1)
}

const backStep = (): void => {
    const nextStep = props.type === ProfileType.Overlay ? 3 : 10
    emit('nextStep', nextStep)
}

const createNewProfile = (): Profile => {
    if (props.type === ProfileType.Overlay) {
        const newProfile = new Profile(props.name, ProfileType.Overlay)
        newProfile.member_profile_uids = props.memberProfileIds
        newProfile.offset_profile = props.offsetProfile
        return newProfile
    } else if (props.type === ProfileType.Graph) {
        const newProfile = new Profile(props.name, ProfileType.Graph)
        newProfile.temp_source = props.tempSource!
        newProfile.speed_profile = props.speedProfile
        newProfile.temp_min = props.tempMin
        newProfile.temp_max = props.tempMax
        newProfile.function_uid = createNewFunction ? props.newFunction!.uid : props.functionUID
        return newProfile
    } else {
        throw new Error('Unsupported profile type: ' + props.type)
    }
}
const saveProfileAndFunction = async (): Promise<void> => {
    if (createNewFunction) {
        if (props.newFunction == null) {
            console.error("Missing newFunction. This shouldn't happen.")
            return
        }
        settingsStore.functions.push(props.newFunction)
        const functionSuccess = await settingsStore.saveFunction(props.newFunction.uid)
        if (functionSuccess) {
        } else {
            removeLocallyCreatedFunction()
            console.error('Function could not be saved. Cannot Save Wizard Entities.')
            return
        }
    }

    const newProfile = createNewProfile()
    settingsStore.profiles.push(newProfile)
    const profileSuccess = await settingsStore.saveProfile(newProfile.uid)
    if (!profileSuccess) {
        console.error('Profile could not be created')
        if (createNewFunction) {
            removeLocallyCreatedFunction()
            await settingsStore.deleteFunction(props.newFunction!.uid)
        }
        return
    }
    const setting = new DeviceSettingWriteProfileDTO(newProfile.uid)
    await settingsStore.saveDaemonDeviceSettingProfile(props.deviceUID, props.channelName, setting)
    toast.add({
        severity: 'success',
        summary: t('common.success'),
        detail: t('components.wizards.fanControl.profileCreatedApplied'),
        life: 3000,
    })
    emit('close')
    if (!props.isControlFlowView) {
        await router.push({
            name: 'device-speed',
            params: { deviceUID: props.deviceUID, channelName: props.channelName },
            query: { key: uuidV4() },
        })
    }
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
                    {{ t('components.wizards.fanControl.aNewProfile') }}:
                    <span class="font-bold">{{ props.name }}</span>
                    <br /><br />
                    <span v-if="props.type === ProfileType.Graph">
                        {{ t('components.wizards.fanControl.andFunction') }}:
                        <span class="font-bold">{{ functionName }}</span>
                        <br /><br />
                    </span>
                    {{ t('components.wizards.fanControl.willCreatedAndAppliedTo') }}
                    <span class="font-bold">{{ channelLabel }}</span
                    >.
                </p>
            </div>
        </div>
        <div class="flex flex-row justify-between mt-4">
            <UiButton variant="ghost" class="w-24 bg-bg-one" @click="backStep">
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
                @click="saveProfileAndFunction"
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

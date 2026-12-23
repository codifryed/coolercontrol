// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useConfirm } from '@/shell/confirm'
import { useDialog } from '@/shell/dialog'
import { useToast } from '@/shell/toast'
import { useI18n } from 'vue-i18n'
import { mdiAlertOutline } from '@mdi/js'
import type { UID } from '@/models/Device.ts'
import { CCChannelSettings, CoolerControlDeviceSettingsDTO } from '@/models/CCSettings.ts'
import { ErrorResponse } from '@/models/ErrorResponse.ts'
import { fanControlToggleRestartTexts } from '@/models/fanControlToggleTexts.ts'
import {
    AmdGpuOverdriveStatus,
    type OverdriveAction,
    overdriveOutcomeToast,
    overdriveResponseIsOutcome,
    responseIsCurrent,
} from '@/models/AmdGpuOverdrive.ts'
import { useDeviceStore } from '@/stores/DeviceStore.ts'
import { useSettingsStore } from '@/stores/SettingsStore.ts'
import OverdrivePlanDialog from '@/shell/devices/OverdrivePlanDialog.vue'

// 'cancelled' is the user backing out of the restart confirm, which must not be
// treated as a failure: only 'failed' means the daemon refused the change.
export type SensorChangeOutcome = 'saved' | 'failed' | 'cancelled'

export function useDeviceActions() {
    const confirm = useConfirm()
    const dialog = useDialog()
    const toast = useToast()
    const { t } = useI18n()
    const deviceStore = useDeviceStore()
    const settingsStore = useSettingsStore()

    const toastSuccessAndRestart = async (): Promise<void> => {
        toast.add({
            severity: 'success',
            summary: t('layout.settings.success'),
            detail: t('layout.settings.successDetail'),
            life: 6000,
        })
        await deviceStore.daemonClient.shutdownDaemon()
        await deviceStore.waitAndReload()
    }

    const saveAndRestart = async (ccSetting: CoolerControlDeviceSettingsDTO): Promise<boolean> => {
        const result = await deviceStore.daemonClient.saveCCDeviceSettings(ccSetting.uid, ccSetting)
        if (result === true) {
            await toastSuccessAndRestart()
            return true
        }
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: result.error || t('layout.settings.devices.unknownError'),
            life: 6000,
        })
        return false
    }

    const confirmRestart = (
        accept: () => void | Promise<void>,
        reject?: () => void,
        {
            header = t('layout.settings.restartHeader'),
            message = t('layout.settings.applySettingAndRestart'),
            defaultFocus = 'accept',
        }: { header?: string; message?: string; defaultFocus?: 'accept' | 'reject' } = {},
    ): void => {
        confirm.require({
            header,
            message,
            icon: mdiAlertOutline,
            defaultFocus,
            acceptLabel: t('common.yes'),
            rejectLabel: t('common.no'),
            accept,
            reject,
        })
    }

    // A rejected save has to put the store back. The caller compares its control against
    // this value to decide what is pending, so leaving the refused value in place both
    // strands the control in its new position and lets the next successful save from any
    // surface persist the change silently.
    const setDirectAccess = (deviceUID: UID, value: boolean, onReject: () => void): void => {
        confirmRestart(async () => {
            const ccSetting = settingsStore.ccDeviceSettings.get(deviceUID)!
            const previous = ccSetting.extensions.direct_access
            ccSetting.extensions.direct_access = value
            if (!(await saveAndRestart(ccSetting))) {
                ccSetting.extensions.direct_access = previous
                onReject()
            }
        }, onReject)
    }

    const setDelayMillis = (deviceUID: UID, value: number, onReject: () => void): void => {
        confirmRestart(async () => {
            const ccSetting = settingsStore.ccDeviceSettings.get(deviceUID)!
            const previous = ccSetting.extensions.delay_millis
            ccSetting.extensions.delay_millis = value
            if (!(await saveAndRestart(ccSetting))) {
                ccSetting.extensions.delay_millis = previous
                onReject()
            }
        }, onReject)
    }

    const setPerThreadFreq = (deviceUID: UID, value: boolean, onReject: () => void): void => {
        confirmRestart(async () => {
            const ccSetting = settingsStore.ccDeviceSettings.get(deviceUID)!
            const previous = ccSetting.extensions.per_thread_freq
            ccSetting.extensions.per_thread_freq = value
            if (!(await saveAndRestart(ccSetting))) {
                ccSetting.extensions.per_thread_freq = previous
                onReject()
            }
        }, onReject)
    }

    // Disables the liquidctl device so the kernel hwmon driver takes over.
    const switchToHwmon = (deviceUID: UID, onReject: () => void): void => {
        confirm.require({
            header: t('components.deviceExtensionSettings.disableDevice'),
            message: t('components.deviceExtensionSettings.disableInfo'),
            icon: mdiAlertOutline,
            defaultFocus: 'accept',
            acceptLabel: t('common.yes'),
            rejectLabel: t('common.no'),
            accept: async () => {
                const ccSetting = settingsStore.ccDeviceSettings.get(deviceUID)!
                const previous = ccSetting.disable
                ccSetting.disable = true
                if (!(await saveAndRestart(ccSetting))) {
                    ccSetting.disable = previous
                    onReject()
                }
            },
            reject: onReject,
        })
    }

    const toastDaemonError = (result: ErrorResponse): void => {
        toast.add({
            severity: 'error',
            summary: t('common.error'),
            detail: result.error ?? t('layout.settings.devices.unknownError'),
            life: 6000,
        })
    }

    // A request that finished at once gets its toast here. A background run gets its toast from
    // the event that ends it, which may also overtake this response.
    const applyOverdriveResponse = (
        atRequest: AmdGpuOverdriveStatus | undefined,
        result: AmdGpuOverdriveStatus | ErrorResponse,
    ): void => {
        if (result instanceof ErrorResponse) {
            toastDaemonError(result)
            return
        }
        if (overdriveResponseIsOutcome(atRequest, result)) {
            const decision = overdriveOutcomeToast(result)
            if (decision != null) deviceStore.showAmdGpuOverdriveToast(decision)
        }
        if (responseIsCurrent(atRequest, deviceStore.amdGpuOverdrive)) {
            deviceStore.applyAmdGpuOverdrive(result)
        }
    }

    const requestAmdOverdrive = async (rebuild: boolean): Promise<void> => {
        const atRequest = deviceStore.amdGpuOverdrive
        applyOverdriveResponse(
            atRequest,
            await deviceStore.daemonClient.amdGpuOverdriveEnable(rebuild),
        )
    }

    const requestAmdOverdriveDisable = async (): Promise<void> => {
        const atRequest = deviceStore.amdGpuOverdrive
        applyOverdriveResponse(atRequest, await deviceStore.daemonClient.amdGpuOverdriveDisable())
    }

    // Both directions write system files and rebuild every kernel's boot image, so the user
    // sees the exact command first.
    const openOverdrivePlan = async (
        action: OverdriveAction,
        proceed: (rebuild: boolean) => Promise<void>,
    ): Promise<void> => {
        const plan = await deviceStore.daemonClient.getAmdGpuOverdrivePlan(action)
        if (plan instanceof ErrorResponse) {
            toastDaemonError(plan)
            return
        }
        const header =
            action === 'enable'
                ? t('components.deviceExtensionSettings.overdriveConfirmHeader')
                : t('components.deviceExtensionSettings.overdriveDisableHeader')
        return new Promise((resolve) => {
            dialog.open(OverdrivePlanDialog, {
                props: { header, position: 'center', modal: true },
                data: { plan, action },
                onClose: async (options) => {
                    if (options.data != null) await proceed(options.data.rebuild)
                    resolve()
                },
            })
        })
    }

    const enableAmdOverdrive = (): Promise<void> => openOverdrivePlan('enable', requestAmdOverdrive)

    const disableAmdOverdrive = (): Promise<void> =>
        openOverdrivePlan('disable', requestAmdOverdriveDisable)

    // A change that failed may still have taken effect.
    const refreshFanControlToggle = async (deviceUID: UID): Promise<void> => {
        const { devices } = await deviceStore.daemonClient.requestDevices()
        for (const device of devices) {
            const live = device.info?.fan_control_toggle
            if (live != null) settingsStore.fanControlToggles.set(device.uid, live)
        }
        await settingsStore.loadDaemonDeviceSettings(deviceUID)
    }

    const requestFanControlToggle = async (deviceUID: UID, enable: boolean): Promise<void> => {
        const result = await deviceStore.daemonClient.setFanControlToggle(deviceUID, enable)
        if (result instanceof ErrorResponse) {
            toastDaemonError(result)
            await refreshFanControlToggle(deviceUID)
            return
        }
        const fanControlToggle = settingsStore.fanControlToggles.get(deviceUID)!
        if (fanControlToggle.needs_daemon_restart) {
            await toastSuccessAndRestart()
            return
        }
        fanControlToggle.is_on = enable
        // Turning it off set the device's fans to Unmanaged.
        await settingsStore.loadDaemonDeviceSettings(deviceUID)
        toast.add({
            severity: 'success',
            summary: t('common.success'),
            detail: t('common.toast.fanControlApplied'),
            life: 3000,
        })
    }

    // No reject callback: the switch is bound to the live value, which a declined dialog leaves as
    // it was and a failed request reads again.
    const setFanControlToggle = (deviceUID: UID, enable: boolean): void => {
        const { module, needs_daemon_restart } = settingsStore.fanControlToggles.get(deviceUID)!
        if (!needs_daemon_restart) {
            requestFanControlToggle(deviceUID, enable)
            return
        }
        const { header, message } = fanControlToggleRestartTexts(module, enable)
        confirmRestart(() => requestFanControlToggle(deviceUID, enable), undefined, {
            header: t(header),
            message: t(message),
            defaultFocus: enable ? 'reject' : 'accept',
        })
    }

    // No names are written: the daemon stamps device and channel detection memos
    // itself and ignores client-supplied ones.
    const writeDeviceEnableState = (
        deviceUID: UID,
        deviceEnabled: boolean,
        channelStates: Map<string, boolean>,
    ): CoolerControlDeviceSettingsDTO | null => {
        const ccSetting = settingsStore.ccDeviceSettings.get(deviceUID)
        if (ccSetting == null) {
            console.error(`CCDeviceSetting not found for this device: ${deviceUID}`)
            return null
        }
        ccSetting.disable = !deviceEnabled
        if (deviceEnabled) {
            for (const [channelName, enabled] of channelStates) {
                let channelSettings = ccSetting.channel_settings.get(channelName)
                if (channelSettings == null) {
                    // Enabled channels with no settings are not persisted.
                    if (enabled) continue
                    channelSettings = new CCChannelSettings()
                    ccSetting.channel_settings.set(channelName, channelSettings)
                }
                channelSettings.disabled = !enabled
            }
        }
        return ccSetting
    }

    // What one device's enable state looked like before `writeDeviceEnableState` touched
    // it, so an edit the daemon refuses can be taken back out of the store.
    type DeviceEnableSnapshot = {
        deviceUID: UID
        disable: boolean
        channelDisabled: Map<string, boolean>
    }

    const snapshotDeviceEnableState = (deviceUID: UID): DeviceEnableSnapshot | null => {
        const ccSetting = settingsStore.ccDeviceSettings.get(deviceUID)
        if (ccSetting == null) return null
        const channelDisabled = new Map<string, boolean>()
        for (const [channelName, channelSettings] of ccSetting.channel_settings) {
            channelDisabled.set(channelName, channelSettings.disabled)
        }
        return { deviceUID, disable: ccSetting.disable, channelDisabled }
    }

    const restoreDeviceEnableState = (snapshot: DeviceEnableSnapshot): void => {
        const ccSetting = settingsStore.ccDeviceSettings.get(snapshot.deviceUID)
        if (ccSetting == null) return
        ccSetting.disable = snapshot.disable
        for (const channelName of [...ccSetting.channel_settings.keys()]) {
            // Entries writeDeviceEnableState created for this attempt were not persisted
            // before, so they go rather than being reset.
            if (!snapshot.channelDisabled.has(channelName)) {
                ccSetting.channel_settings.delete(channelName)
            }
        }
        for (const [channelName, disabled] of snapshot.channelDisabled) {
            const channelSettings = ccSetting.channel_settings.get(channelName)
            if (channelSettings != null) channelSettings.disabled = disabled
        }
    }

    // A daemon rejection is shown verbatim because it names the blocking
    // dependency.
    const applySensorChangesBatch = (
        edits: Map<UID, { deviceEnabled: boolean; channelStates: Map<string, boolean> }>,
        onDone: (outcome: SensorChangeOutcome) => void,
    ): void => {
        confirm.require({
            message: t('layout.settings.devices.toggleRequiresRestart'),
            header: t('layout.settings.devices.enableDevices'),
            icon: mdiAlertOutline,
            accept: async () => {
                const settingsToSave: CoolerControlDeviceSettingsDTO[] = []
                // Snapshots stay in step with settingsToSave, so a failure at index i
                // knows exactly which devices were never persisted.
                const snapshots: DeviceEnableSnapshot[] = []
                for (const [deviceUID, edit] of edits) {
                    const snapshot = snapshotDeviceEnableState(deviceUID)
                    const ccSetting = writeDeviceEnableState(
                        deviceUID,
                        edit.deviceEnabled,
                        edit.channelStates,
                    )
                    if (ccSetting != null && snapshot != null) {
                        settingsToSave.push(ccSetting)
                        snapshots.push(snapshot)
                    }
                }
                if (settingsToSave.length === 0) {
                    onDone('failed')
                    return
                }
                for (const [index, ccSetting] of settingsToSave.entries()) {
                    const result = await deviceStore.daemonClient.saveCCDeviceSettings(
                        ccSetting.uid,
                        ccSetting,
                    )
                    if (result instanceof ErrorResponse) {
                        // Only what was not persisted goes back: the devices saved before
                        // this one are live in the daemon. Without this the caller re-seeds
                        // from a store holding refused edits and computes no pending changes.
                        for (const stale of snapshots.slice(index)) {
                            restoreDeviceEnableState(stale)
                        }
                        toast.add({
                            severity: 'error',
                            summary: t('common.error'),
                            detail: result.error || t('layout.settings.devices.unknownError'),
                            life: 0,
                        })
                        onDone('failed')
                        return
                    }
                }
                onDone('saved')
                await deviceStore.daemonClient.shutdownDaemon()
                await deviceStore.waitAndReload()
            },
            reject: () => onDone('cancelled'),
        })
    }

    const applySensorChanges = (
        deviceUID: UID,
        deviceEnabled: boolean,
        channelStates: Map<string, boolean>,
        onDone: (outcome: SensorChangeOutcome) => void,
    ): void => {
        applySensorChangesBatch(new Map([[deviceUID, { deviceEnabled, channelStates }]]), onDone)
    }

    return {
        setDirectAccess,
        setDelayMillis,
        setPerThreadFreq,
        switchToHwmon,
        enableAmdOverdrive,
        disableAmdOverdrive,
        setFanControlToggle,
        applySensorChanges,
        applySensorChangesBatch,
    }
}

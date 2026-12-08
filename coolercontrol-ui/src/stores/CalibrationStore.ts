// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Calibration has no SSE feed: status is polled while a diagnosis runs.

import { defineStore } from 'pinia'
import { reactive, ref } from 'vue'
import { mdiRefresh } from '@mdi/js'
import { useConfirm } from '@/shell/confirm'
import { useI18n } from 'vue-i18n'
import { useDeviceStore } from '@/stores/DeviceStore'
import { useSettingsStore } from '@/stores/SettingsStore'
import { ErrorResponse } from '@/models/ErrorResponse'
import type { Calibration, CalibrationBatchStatus, CalibrationStatus } from '@/models/Calibration'
import type { UID } from '@/models/Device'
import type { SpeedOptions } from '@/models/SpeedOptions'

const POLL_INTERVAL_MS = 1000

type ChannelKey = string

function channelKey(deviceUid: UID, channelName: string): ChannelKey {
    return `${deviceUid}::${channelName}`
}

/**
 * `rpm_only_*`: the daemon backfilled (or, on clear, will reset) the
 * status_history duty values, so the chart needs a remount to add or
 * remove the duty series. `duty_range_*`: the manual-duty slider bounds
 * need to refresh from `device.info`.
 */
type PendingPromptKind =
    'rpm_only_completed' | 'rpm_only_cleared' | 'duty_range_completed' | 'duty_range_cleared'

interface PendingPromptEntry {
    channelName: string
    kind: PendingPromptKind
}

export const useCalibrationStore = defineStore('calibration', () => {
    const deviceStore = useDeviceStore()
    const settingsStore = useSettingsStore()
    const confirm = useConfirm()
    const { t } = useI18n()

    const statuses = reactive(new Map<ChannelKey, CalibrationStatus>())

    // Non-reactive: components react to the status `phase`, not to poller liveness.
    const pollers = new Map<ChannelKey, ReturnType<typeof setInterval>>()

    // Bundled so several calibrations in a row end in one prompt, once every
    // diagnosis has settled.
    const pendingPrompts = new Map<ChannelKey, PendingPromptEntry>()

    // The daemon owns the batch queue, so a run outlives the wizard; polling is
    // how the UI follows it and re-attaches after a reload.
    const batchStatus = ref<CalibrationBatchStatus | null>(null)
    let batchPoller: ReturnType<typeof setInterval> | null = null

    function getChannelDisplayName(uid: UID, channelName: string): string {
        return (
            settingsStore.allUIDeviceSettings.get(uid)?.sensorsAndChannels.get(channelName)?.name ??
            channelName
        )
    }

    function getSpeedOptions(uid: UID, channelName: string): SpeedOptions | undefined {
        for (const device of deviceStore.allDevices()) {
            if (device.uid === uid) {
                return device.info?.channels.get(channelName)?.speed_options
            }
        }
        return undefined
    }

    /**
     * `was_rpm_only` wins: the chart needs a remount regardless of slider
     * bounds. A default 0..=100 range never prompts, so normal hardware is
     * not nagged.
     */
    function classifyPromptKind(
        uid: UID,
        channelName: string,
        calibration: Calibration,
        eventKind: 'completed' | 'cleared',
    ): PendingPromptKind | undefined {
        if (calibration.was_rpm_only === true) {
            return eventKind === 'completed' ? 'rpm_only_completed' : 'rpm_only_cleared'
        }
        const opts = getSpeedOptions(uid, channelName)
        if (opts != null && (opts.min_duty !== 0 || opts.max_duty !== 100)) {
            return eventKind === 'completed' ? 'duty_range_completed' : 'duty_range_cleared'
        }
        return undefined
    }

    function anyInProgress(): boolean {
        for (const status of statuses.values()) {
            if (status.phase === 'in_progress') return true
        }
        return false
    }

    function queuePromptEntry(uid: UID, channelName: string, kind: PendingPromptKind): void {
        pendingPrompts.set(channelKey(uid, channelName), {
            channelName: getChannelDisplayName(uid, channelName),
            kind,
        })
        maybeFlushBundle()
    }

    function maybeFlushBundle(): void {
        if (pendingPrompts.size === 0) return
        if (anyInProgress()) return
        const entries = Array.from(pendingPrompts.values())
        pendingPrompts.clear()
        showBundlePrompt(entries)
    }

    function composePromptMessage(entries: PendingPromptEntry[]): string {
        const names = entries.map((e) => e.channelName)
        const list = names.join(', ')
        const single = names[0]
        const kinds = new Set(entries.map((e) => e.kind))
        if (kinds.size === 1) {
            const kind = entries[0].kind
            const suffix = entries.length === 1 ? 'Single' : 'Multi'
            const key = `components.channelExtensionSettings.calibration.reload_${kind}_${suffix.toLowerCase()}`
            return t(key, { channelName: single, channelList: list })
        }
        return t('components.channelExtensionSettings.calibration.reload_mixed_multi', {
            channelList: list,
        })
    }

    function showBundlePrompt(entries: PendingPromptEntry[]): void {
        confirm.require({
            header: t('components.channelExtensionSettings.calibration.reloadHeader'),
            message: composePromptMessage(entries),
            icon: mdiRefresh,
            defaultFocus: 'reject',
            acceptLabel: t('components.channelExtensionSettings.calibration.reloadAccept'),
            rejectLabel: t('components.channelExtensionSettings.calibration.reloadReject'),
            accept: () => {
                deviceStore.reloadUI(true)
            },
        })
    }

    function statusFor(uid: UID, channelName: string): CalibrationStatus | undefined {
        return statuses.get(channelKey(uid, channelName))
    }

    function isPolling(uid: UID, channelName: string): boolean {
        return pollers.has(channelKey(uid, channelName))
    }

    async function refreshStatus(uid: UID, channelName: string): Promise<void> {
        const status = await deviceStore.daemonClient.getCalibrationStatus(uid, channelName)
        if (status === undefined) {
            // Only a transport error yields undefined (no status yet is a
            // 200 `NotStarted`): keep the last-known entry.
            return
        }
        const key = channelKey(uid, channelName)
        const previous = statuses.get(key)
        statuses.set(key, status)
        if (status.phase === 'completed' && previous?.phase !== 'completed') {
            const kind = classifyPromptKind(uid, channelName, status.calibration, 'completed')
            if (kind !== undefined) {
                queuePromptEntry(uid, channelName, kind)
            } else {
                // Leaving in_progress may unblock a bundle queued by others.
                maybeFlushBundle()
            }
        } else if (status.phase === 'failed' && previous?.phase === 'in_progress') {
            // Failing also leaves in_progress; flush any bundle it blocked.
            maybeFlushBundle()
        }
    }

    /** For component mount: recovers a running diagnosis after a page reload. */
    async function ensurePolling(uid: UID, channelName: string): Promise<void> {
        await refreshStatus(uid, channelName)
        const current = statuses.get(channelKey(uid, channelName))
        if (current?.phase === 'in_progress' && !isPolling(uid, channelName)) {
            startPolling(uid, channelName)
        }
    }

    function startPolling(uid: UID, channelName: string): void {
        const key = channelKey(uid, channelName)
        if (pollers.has(key)) {
            return
        }
        refreshStatus(uid, channelName).catch(() => {})
        const intervalId = setInterval(async () => {
            await refreshStatus(uid, channelName)
            const current = statuses.get(key)
            if (!current || current.phase !== 'in_progress') {
                stopPolling(uid, channelName)
            }
        }, POLL_INTERVAL_MS)
        pollers.set(key, intervalId)
    }

    function stopPolling(uid: UID, channelName: string): void {
        const key = channelKey(uid, channelName)
        const intervalId = pollers.get(key)
        if (intervalId !== undefined) {
            clearInterval(intervalId)
            pollers.delete(key)
        }
    }

    async function startCalibration(
        uid: UID,
        channelName: string,
    ): Promise<boolean | ErrorResponse> {
        const result = await deviceStore.daemonClient.startCalibration(uid, channelName)
        if (result === true) {
            startPolling(uid, channelName)
        }
        return result
    }

    /** Leaves the poller running so the UI sees the `user_cancelled` failure. */
    async function cancelCalibration(
        uid: UID,
        channelName: string,
    ): Promise<boolean | ErrorResponse> {
        return deviceStore.daemonClient.cancelCalibration(uid, channelName)
    }

    /** Snapshots the calibration before the delete clears it: the prompt needs `was_rpm_only`. */
    async function deleteCalibration(
        uid: UID,
        channelName: string,
    ): Promise<boolean | ErrorResponse> {
        const key = channelKey(uid, channelName)
        const previous = statuses.get(key)
        const priorCalibration = previous?.phase === 'completed' ? previous.calibration : undefined
        const result = await deviceStore.daemonClient.deleteCalibration(uid, channelName)
        if (result === true || result === false) {
            stopPolling(uid, channelName)
            statuses.delete(key)
            if (priorCalibration !== undefined) {
                const kind = classifyPromptKind(uid, channelName, priorCalibration, 'cleared')
                if (kind !== undefined) {
                    queuePromptEntry(uid, channelName, kind)
                } else {
                    maybeFlushBundle()
                }
            } else {
                maybeFlushBundle()
            }
        }
        return result
    }

    async function getStored(uid: UID, channelName: string): Promise<Calibration | undefined> {
        return deviceStore.daemonClient.getCalibration(uid, channelName)
    }

    /** `null` clears an override. */
    async function updateOverrides(
        uid: UID,
        channelName: string,
        overrides: {
            kick_boost_override: boolean | null
            kick_duration_override_ms: number | null
            walk_after_kick_override: boolean | null
        },
    ): Promise<Calibration | undefined | ErrorResponse> {
        const result = await deviceStore.daemonClient.patchCalibrationOverrides(
            uid,
            channelName,
            overrides,
        )
        if (result && !(result instanceof ErrorResponse)) {
            const key = channelKey(uid, channelName)
            const existing = statuses.get(key)
            if (existing?.phase === 'completed') {
                statuses.set(key, { ...existing, calibration: result })
            }
        }
        return result
    }

    /**
     * Synthesises `completed` statuses from one bulk request so the tree
     * menu's calibrated pills need no request per channel.
     */
    async function refreshAllStatuses(): Promise<void> {
        const entries = await deviceStore.daemonClient.getAllCalibrations()
        for (const entry of entries) {
            const key = channelKey(entry.device_uid, entry.channel_name)
            const existing = statuses.get(key)
            if (existing?.phase === 'in_progress') continue
            statuses.set(key, {
                phase: 'completed',
                device_uid: entry.device_uid,
                channel_name: entry.channel_name,
                completed_at: entry.calibration.timestamp,
                calibration: entry.calibration,
            })
        }
    }

    async function startBatch(
        channels: Array<{ device_uid: UID; channel_name: string }>,
        concurrency: number,
    ): Promise<boolean | ErrorResponse> {
        const result = await deviceStore.daemonClient.startCalibrationBatch(channels, concurrency)
        if (result === true) {
            await refreshBatchStatus()
            startBatchPolling()
        }
        return result
    }

    /** Leaves the poller running to observe the terminal state. */
    async function cancelBatch(): Promise<boolean | ErrorResponse> {
        return deviceStore.daemonClient.cancelCalibrationBatch()
    }

    async function refreshBatchStatus(): Promise<void> {
        const status = await deviceStore.daemonClient.getCalibrationBatchStatus()
        if (status === undefined) return // transport error: keep the last-known value
        const wasActive = batchStatus.value?.active === true
        batchStatus.value = status
        if (status !== null && !status.active && wasActive) {
            stopBatchPolling()
            await refreshAllStatuses()
            promptBatchReloadIfNeeded(status)
        }
    }

    function startBatchPolling(): void {
        if (batchPoller !== null) return
        refreshBatchStatus().catch(() => {})
        batchPoller = setInterval(async () => {
            await refreshBatchStatus()
            if (batchStatus.value === null || !batchStatus.value.active) {
                stopBatchPolling()
            }
        }, POLL_INTERVAL_MS)
    }

    function stopBatchPolling(): void {
        if (batchPoller !== null) {
            clearInterval(batchPoller)
            batchPoller = null
        }
    }

    async function ensureBatchPolling(): Promise<boolean> {
        await refreshBatchStatus()
        if (batchStatus.value?.active === true) {
            startBatchPolling()
            return true
        }
        return false
    }

    function promptBatchReloadIfNeeded(status: CalibrationBatchStatus): void {
        const calibrated = status.entries.filter((entry) => entry.phase === 'done').length
        if (calibrated === 0) return
        confirm.require({
            header: t('components.channelExtensionSettings.calibration.reloadHeader'),
            message: t('components.wizards.calibration.reloadBatch', { count: calibrated }),
            icon: mdiRefresh,
            defaultFocus: 'reject',
            acceptLabel: t('components.channelExtensionSettings.calibration.reloadAccept'),
            rejectLabel: t('components.channelExtensionSettings.calibration.reloadReject'),
            accept: () => {
                deviceStore.reloadUI(true)
            },
        })
    }

    return {
        batchStatus,
        startBatch,
        cancelBatch,
        refreshBatchStatus,
        ensureBatchPolling,
        statusFor,
        isPolling,
        refreshStatus,
        ensurePolling,
        startPolling,
        stopPolling,
        startCalibration,
        cancelCalibration,
        deleteCalibration,
        getStored,
        updateOverrides,
        refreshAllStatuses,
    }
})

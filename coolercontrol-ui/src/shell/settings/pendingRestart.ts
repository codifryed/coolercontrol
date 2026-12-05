// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Daemon settings that only take effect after a daemon restart. They save at
// once like every other setting; Settings then offers one restart for all of
// them instead of a prompt per change.
//
// The baseline is what the values were when Settings first opened in this UI
// session. The daemon cannot say which saved values are running, so a reload
// without a restart forgets what was pending.

import type { CoolerControlSettingsDTO } from '@/models/CCSettings.ts'

export const RESTART_SETTING_KEYS = [
    'poll_rate',
    'compress',
    'sensors_auto_detect',
    'sensors_conf_enabled',
    'device_listener_enabled',
    'drivetemp_suspend',
    'liquidctl_integration',
    'hide_duplicate_devices',
    'debug_logging',
] as const satisfies ReadonlyArray<keyof CoolerControlSettingsDTO>

export type RestartSettingKey = (typeof RESTART_SETTING_KEYS)[number]
export type RestartSettings = Pick<CoolerControlSettingsDTO, RestartSettingKey>

export const snapshotRestartSettings = (settings: RestartSettings): RestartSettings =>
    Object.fromEntries(RESTART_SETTING_KEYS.map((key) => [key, settings[key]])) as RestartSettings

/** Keys whose value differs from the baseline, in RESTART_SETTING_KEYS order. */
export const changedRestartSettings = (
    baseline: RestartSettings,
    current: RestartSettings,
): RestartSettingKey[] => RESTART_SETTING_KEYS.filter((key) => current[key] !== baseline[key])

/** Puts every changed key back to its baseline value. */
export const revertRestartSettings = (
    baseline: RestartSettings,
    current: RestartSettings,
): void => {
    const restore = <K extends RestartSettingKey>(key: K): void => {
        current[key] = baseline[key]
    }
    changedRestartSettings(baseline, current).forEach(restore)
}

let sessionBaseline: RestartSettings | null = null

/** The session's baseline, snapshotted from `current` on first call. */
export const restartBaseline = (current: RestartSettings): RestartSettings => {
    sessionBaseline ??= snapshotRestartSettings(current)
    return sessionBaseline
}

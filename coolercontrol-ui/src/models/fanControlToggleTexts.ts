// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The locale keys that explain a device's fan control toggle. A kernel module without texts of its
// own gets general ones, so the daemon can offer the toggle for another driver without a change here.

export const THINKPAD_MODULE = 'thinkpad_acpi'
const MAC_MODULE = 'macsmc_hwmon'

export function fanControlToggleDescription(module: string): string {
    switch (module) {
        case THINKPAD_MODULE:
            return 'components.deviceExtensionSettings.thinkPadFanControlDesc'
        case MAC_MODULE:
            return 'components.deviceExtensionSettings.macSmcFanControlDesc'
        default:
            return 'components.deviceExtensionSettings.fanControlDesc'
    }
}

/** What the user confirms before a change that restarts the daemon. */
export function fanControlToggleRestartTexts(
    module: string,
    enable: boolean,
): { header: string; message: string } {
    if (module !== MAC_MODULE) {
        return {
            header: 'layout.settings.restartHeader',
            message: 'layout.settings.applySettingAndRestart',
        }
    }
    return enable
        ? {
              header: 'components.deviceExtensionSettings.macSmcFanControlEnableHeader',
              message: 'components.deviceExtensionSettings.macSmcFanControlEnableInfo',
          }
        : {
              header: 'components.deviceExtensionSettings.macSmcFanControlDisableHeader',
              message: 'components.deviceExtensionSettings.macSmcFanControlDisableInfo',
          }
}

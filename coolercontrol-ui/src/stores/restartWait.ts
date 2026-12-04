// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/** How long a restarting daemon is waited for before the UI reloads anyway. */
export const RESTART_WAIT_SECS_MAX = 60

export interface RestartWait {
    /** The daemon is given this long to go down before it is asked whether it is back. */
    waitSecs: number
    isConnected: () => boolean
    /**
     * Asks the daemon itself. For a UI that keeps no connection state, as in safe mode,
     * where no status stream is loaded and `isConnected` never turns true.
     */
    probe?: () => Promise<boolean>
    sleep: (ms: number) => Promise<unknown>
}

/** Resolves once the daemon is back, or after `RESTART_WAIT_SECS_MAX` at the latest. */
export async function waitForDaemon(wait: RestartWait): Promise<void> {
    const deadline = Date.now() + RESTART_WAIT_SECS_MAX * 1_000
    let s = 0
    while (s < RESTART_WAIT_SECS_MAX) {
        s++
        if (s > wait.waitSecs) {
            if (wait.isConnected()) {
                break
            }
            if (wait.probe !== undefined) {
                if (await wait.probe()) {
                    break
                }
                // A probe retries on its own, so it can outlast many of these rounds.
                if (Date.now() >= deadline) {
                    break
                }
            }
        }
        await wait.sleep(1_000)
    }
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from 'vitest'
import { RESTART_WAIT_SECS_MAX, waitForDaemon } from '@/stores/restartWait.ts'

// Counts the seconds waited without spending them.
const fakeSleep = () => vi.fn(async (_ms: number) => undefined)

describe('waitForDaemon', () => {
    it('waits the full time when the daemon never reconnects and is not probed', async () => {
        const sleep = fakeSleep()
        await waitForDaemon({ waitSecs: 3, isConnected: () => false, sleep })
        expect(sleep).toHaveBeenCalledTimes(RESTART_WAIT_SECS_MAX)
    })

    it('stops at the first connected check after the wait', async () => {
        const sleep = fakeSleep()
        await waitForDaemon({ waitSecs: 3, isConnected: () => true, sleep })
        expect(sleep).toHaveBeenCalledTimes(3)
    })

    it('stops when the probe reaches the daemon, though never connected', async () => {
        const sleep = fakeSleep()
        const probe = vi
            .fn<() => Promise<boolean>>()
            .mockResolvedValueOnce(false)
            .mockResolvedValueOnce(true)
        await waitForDaemon({ waitSecs: 3, isConnected: () => false, probe, sleep })
        expect(probe).toHaveBeenCalledTimes(2)
        expect(sleep).toHaveBeenCalledTimes(4)
    })

    it('does not probe before the wait is over, nor when connected', async () => {
        const sleep = fakeSleep()
        const probe = vi.fn(async () => true)
        await waitForDaemon({ waitSecs: 5, isConnected: () => true, probe, sleep })
        expect(probe).not.toHaveBeenCalled()
        expect(sleep).toHaveBeenCalledTimes(5)
    })

    it('gives up on a probe that never succeeds', async () => {
        const sleep = fakeSleep()
        const probe = vi.fn(async () => false)
        await waitForDaemon({ waitSecs: 3, isConnected: () => false, probe, sleep })
        expect(probe).toHaveBeenCalledTimes(RESTART_WAIT_SECS_MAX - 3)
    })
})

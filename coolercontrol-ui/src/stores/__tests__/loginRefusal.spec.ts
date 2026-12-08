// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from 'vitest'
import { ErrorResponse } from '@/models/ErrorResponse.ts'
import { loginRefusalReason } from '@/stores/loginRefusal.ts'

function response(status: number | undefined, error: string): ErrorResponse {
    const result = new ErrorResponse(error)
    result.status = status
    return result
}

// The daemon answers 503 when it refuses every login, such as for an unreadable password file.
// Its message names the file and the fix, so it is shown below the access denied text.
describe('loginRefusalReason', () => {
    it('is the daemon message when it refuses every login', () => {
        const message = '/etc/coolercontrol/.passwd cannot be read, so logins are refused.'
        expect(loginRefusalReason(response(503, message))).toBe(message)
    })

    it('is nothing for a wrong password, a throttle, or no answer', () => {
        expect(loginRefusalReason(response(401, 'Invalid Credentials'))).toBeUndefined()
        expect(loginRefusalReason(response(429, 'Too many attempts'))).toBeUndefined()
        expect(loginRefusalReason(response(undefined, 'Unknown Cause'))).toBeUndefined()
    })
})

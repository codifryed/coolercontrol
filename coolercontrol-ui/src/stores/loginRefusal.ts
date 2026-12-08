// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { ErrorResponse } from '@/models/ErrorResponse.ts'

/**
 * The daemon's reason when it refuses every login, whatever the password: a 503 for a config
 * file it cannot use, such as an unreadable password file. A password prompt cannot help then.
 */
export function loginRefusalReason(result: ErrorResponse): string | undefined {
    return result.status === 503 ? result.error : undefined
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { BackupReason } from '@/models/Backup.ts'

// Characters a POSIX shell takes literally, so a path made only of them needs no quotes.
const SHELL_LITERAL = /^[\w@%+=:,./-]+$/

/** `value` as one shell word: as it is when that is safe, else single-quoted. */
export function shellWord(value: string): string {
    if (SHELL_LITERAL.test(value)) return value
    return `'${value.replaceAll("'", `'\\''`)}'`
}

/** The command that restores the backup at `path`. A restart then applies it. */
export function restoreCommand(path: string): string {
    return `sudo coolercontrold restore ${shellWord(path)}`
}

export type ReasonSeverity = 'success' | 'secondary' | 'info' | 'warn'

interface ReasonStyle {
    key: string
    severity: ReasonSeverity
}

// Status colors only: the accent follows the theme and can match `info`, as the
// default theme's blue does, which would draw manual and automatic alike.
const REASONS: Record<BackupReason, ReasonStyle> = {
    manual: { key: 'views.backups.reasons.manual', severity: 'success' },
    startup: { key: 'views.backups.reasons.startup', severity: 'info' },
    upgrade: { key: 'views.backups.reasons.upgrade', severity: 'warn' },
    change: { key: 'views.backups.reasons.change', severity: 'info' },
    'pre-restore': { key: 'views.backups.reasons.preRestore', severity: 'info' },
}

const UNKNOWN_REASON: ReasonStyle = { key: 'views.backups.reasons.unknown', severity: 'secondary' }

/** How a reason is shown; null when the backup's manifest was unreadable. */
function reasonStyle(reason: BackupReason | null): ReasonStyle {
    if (reason == null) return UNKNOWN_REASON
    return REASONS[reason] ?? UNKNOWN_REASON
}

/** The label key for why a backup was taken. */
export function reasonKey(reason: BackupReason | null): string {
    return reasonStyle(reason).key
}

/** The tag color for why a backup was taken. */
export function reasonSeverity(reason: BackupReason | null): ReasonSeverity {
    return reasonStyle(reason).severity
}

/*
 * SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

/** Why a backup was taken. */
export type BackupReason = 'manual' | 'startup' | 'upgrade' | 'change' | 'pre-restore'

/** A config backup, as `GET /backups` lists it. */
export interface BackupInfo {
    /** The time it was taken, under `auto/` for an automatic backup. */
    name: string
    /** The full path, as `coolercontrold restore <path>` takes it. */
    path: string
    automatic: boolean
    /** Null, as are `created` and `daemon_version`, when its manifest is unreadable. */
    reason: BackupReason | null
    /** RFC 3339. */
    created: string | null
    daemon_version: string | null
    files: string[]
    includes_secrets: boolean
    size_bytes: number
}

export interface BackupList {
    directory: string
    /** Newest first. */
    backups: BackupInfo[]
    /** A backup is restored when the daemon next starts. */
    restore_pending: boolean
}

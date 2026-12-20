// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { UID } from '@/models/Device.ts'
import { Type } from 'class-transformer'
import { ChannelSource } from '@/models/ChannelSource.ts'
import { v4 as uuidV4 } from 'uuid'
import i18n from '@/i18n'
import { mdiAlertCircle, mdiBellOutline, mdiBellRingOutline, mdiHelp } from '@mdi/js'

export class Alert {
    uid: UID = uuidV4()
    name: string
    /** Every entry shares the same ChannelMetric. */
    channel_sources: Array<ChannelSource> = []
    min: number
    max: number
    warmup_duration: number
    /** Seconds the value must stay back in range before an Active alert clears. */
    cooldown_duration: number = 0
    /** Seconds between repeated notifications while Active; 0 disables. */
    repeat_interval: number = 0
    /** A disabled alert is not evaluated at all. */
    enabled: boolean = true
    /** While set to a future time, notifications and shutdown are suppressed. */
    silenced_until?: string
    desktop_notify: boolean = true
    desktop_notify_recovery: boolean = true
    desktop_notify_audio: boolean = false
    shutdown_on_activation: boolean = false
    state?: AlertState
    /** Per-source states, parallel to channel_sources. Output-only. */
    source_states: Array<SourceState> = []

    constructor(
        name: string,
        channel_sources: Array<ChannelSource>,
        min: number,
        max: number,
        warmup_duration: number,
    ) {
        this.name = name
        // class-transformer instantiates with no arguments and assigns the
        // payload fields afterwards, so every argument may be undefined here.
        this.channel_sources = channel_sources ?? []
        this.min = min
        this.max = max
        this.warmup_duration = warmup_duration
    }
}

export interface SourceState {
    channel_source: ChannelSource
    state: AlertState
}

export function alertIsSilenced(alert: Alert): boolean {
    return alertIsSilencedAt(alert, Date.now())
}

// Takes the moment to compare against, so a caller inside a computed can depend on a
// clock it controls. Reading the wall clock directly makes an expiring silence
// invisible to Vue: nothing reactive changes when the timestamp simply passes.
export function alertIsSilencedAt(alert: Alert, nowMillis: number): boolean {
    return alert.silenced_until != null && new Date(alert.silenced_until).getTime() > nowMillis
}

export enum AlertState {
    Active = 'Active',
    Inactive = 'Inactive',
    Error = 'Error',
}

export function getAlertStateDisplayName(state?: AlertState): string {
    const { t } = i18n.global
    switch (state ?? AlertState.Inactive) {
        case AlertState.Active:
            return t('models.alertState.active')
        case AlertState.Inactive:
            return t('models.alertState.inactive')
        case AlertState.Error:
            return t('models.alertState.error')
        default:
            return String(state)
    }
}

/** The one colour per state every alert surface shares. */
export function getAlertStateClass(state?: AlertState): string {
    switch (state ?? AlertState.Inactive) {
        case AlertState.Active:
            return 'text-error'
        case AlertState.Inactive:
            return 'text-success'
        case AlertState.Error:
            return 'text-warning'
        default:
            return ''
    }
}

export function getAlertStateIcon(state?: AlertState): string {
    switch (state ?? AlertState.Inactive) {
        case AlertState.Active:
            return mdiBellRingOutline
        case AlertState.Inactive:
            return mdiBellOutline
        case AlertState.Error:
            return mdiAlertCircle
        default:
            return mdiHelp
    }
}

/** `state` is the worst of all sources, so it cannot say which machine moved:
 *  a trigger beside an Error is `state: Error` too. */
export enum AlertLogKind {
    Triggered = 'triggered',
    StillActive = 'stillActive',
    Resolved = 'resolved',
    Error = 'error',
    ErrorResolved = 'errorResolved',
    /** Written before this field existed; fall back to `state`. */
    Unknown = 'unknown',
}

export class AlertLog {
    uid: UID
    name: string
    state: AlertState
    message: string
    timestamp: string
    /** The change happened while silenced; update state but raise no toast. */
    silenced: boolean = false
    /** What happened, independent of whether it interrupts the user. */
    kind: AlertLogKind = AlertLogKind.Unknown
    /** A per-source detail, not an alert-level change: record, do not toast. */
    quiet: boolean = false

    constructor(uid: UID, name: string, state: AlertState, message: string, timestamp: string) {
        this.uid = uid
        this.name = name
        this.state = state
        this.message = message
        this.timestamp = timestamp
    }
}

export interface AlertToast {
    severity: 'error' | 'warn' | 'info'
    summaryKey: string
    life: number
}

export function alertToast(log: AlertLog): AlertToast | null {
    if (log.silenced || log.quiet) return null
    const triggered: AlertToast = {
        severity: 'error',
        summaryKey: 'views.alerts.alertTriggered',
        life: 5000,
    }
    const errored: AlertToast = {
        severity: 'warn',
        summaryKey: 'views.alerts.alertError',
        life: 5000,
    }
    const recovered: AlertToast = {
        severity: 'info',
        summaryKey: 'views.alerts.alertRecovered',
        life: 3000,
    }
    switch (log.kind) {
        case AlertLogKind.Triggered:
        case AlertLogKind.StillActive:
            return triggered
        case AlertLogKind.Error:
            return errored
        case AlertLogKind.ErrorResolved:
            return {
                severity: 'info',
                summaryKey: 'views.alerts.alertSensorsReadable',
                life: 3000,
            }
        case AlertLogKind.Resolved:
            return recovered
        default:
            // Written before `kind` existed; the aggregate is all we have.
            if (log.state === AlertState.Error) return errored
            if (log.state === AlertState.Active) return triggered
            return recovered
    }
}

export class AlertsDTO {
    @Type(() => Alert)
    alerts: Array<Alert> = []
    @Type(() => AlertLog)
    logs: Array<AlertLog> = []
}

export function sameAlertLog(a: AlertLog, b: AlertLog): boolean {
    return (
        a.uid === b.uid &&
        a.timestamp === b.timestamp &&
        a.state === b.state &&
        a.kind === b.kind &&
        a.message === b.message
    )
}

export function unseenAlertLogs(
    known: Array<AlertLog>,
    incoming: Array<AlertLog>,
): Array<AlertLog> {
    return incoming.filter((log) => !known.some((seen) => sameAlertLog(seen, log)))
}

export function takeAlertLog(pending: Array<AlertLog>, log: AlertLog): boolean {
    const index = pending.findIndex((entry) => sameAlertLog(entry, log))
    if (index === -1) return false
    pending.splice(index, 1)
    return true
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import 'reflect-metadata'
import { describe, expect, it } from 'vitest'
import { plainToInstance } from 'class-transformer'
import {
    alertIsSilenced,
    alertIsSilencedAt,
    AlertLog,
    AlertLogKind,
    AlertsDTO,
    AlertState,
    alertToast,
    sameAlertLog,
    takeAlertLog,
    unseenAlertLogs,
} from '../Alert.ts'

// class-transformer instantiates classes with NO constructor arguments and
// assigns the payload fields afterwards; the Alert constructor must tolerate
// that (a daemon payload once crashed on channel_sources[0] of undefined).
const daemonPayload = {
    alerts: [
        {
            uid: 'uid-1',
            name: 'Pump RPM',
            channel_sources: [
                { device_uid: 'dev-1', channel_name: 'pump', channel_metric: 'RPM' },
                { device_uid: 'dev-1', channel_name: 'fan2', channel_metric: 'RPM' },
            ],
            min: 500,
            max: 10000,
            state: 'Inactive',
            source_states: [
                {
                    channel_source: {
                        device_uid: 'dev-1',
                        channel_name: 'pump',
                        channel_metric: 'RPM',
                    },
                    state: 'Inactive',
                },
                {
                    channel_source: {
                        device_uid: 'dev-1',
                        channel_name: 'fan2',
                        channel_metric: 'RPM',
                    },
                    state: 'Active',
                },
            ],
            warmup_duration: 1.0,
            cooldown_duration: 5.0,
            repeat_interval: 60.0,
            enabled: true,
            silenced_until: null,
            desktop_notify: true,
            desktop_notify_recovery: true,
            desktop_notify_audio: false,
            shutdown_on_activation: false,
        },
    ],
    logs: [
        {
            uid: 'uid-1',
            name: 'Pump RPM',
            state: 'Active',
            message: 'fan2: 0 is less than allowed minimum: 500',
            timestamp: '2026-07-17T00:00:00+00:00',
            silenced: true,
        },
    ],
}

describe('Alert deserialization', () => {
    it('deserializes a full daemon payload', () => {
        const dto = plainToInstance(AlertsDTO, daemonPayload as object)
        expect(dto.alerts).toHaveLength(1)
        const alert = dto.alerts[0]
        expect(alert.name).toBe('Pump RPM')
        expect(alert.channel_sources).toHaveLength(2)
        expect(alert.channel_sources[0].channel_name).toBe('pump')
        expect(alert.source_states[1].state).toBe(AlertState.Active)
        expect(alert.cooldown_duration).toBe(5.0)
        expect(alert.repeat_interval).toBe(60.0)
        expect(alert.enabled).toBe(true)
        expect(dto.logs[0].silenced).toBe(true)
    })

    it('fills defaults for fields a payload omits', () => {
        const sparse = {
            alerts: [
                {
                    uid: 'uid-2',
                    name: 'CPU Temp',
                    channel_sources: [
                        { device_uid: 'dev-1', channel_name: 'temp1', channel_metric: 'Temp' },
                    ],
                    min: 0,
                    max: 90,
                    state: 'Inactive',
                    warmup_duration: 1.0,
                    desktop_notify: true,
                    desktop_notify_recovery: true,
                    desktop_notify_audio: false,
                    shutdown_on_activation: false,
                },
            ],
            logs: [],
        }
        const dto = plainToInstance(AlertsDTO, sparse as object)
        const alert = dto.alerts[0]
        expect(alert.enabled).toBe(true)
        expect(alert.cooldown_duration).toBe(0)
        expect(alert.repeat_interval).toBe(0)
        expect(alertIsSilenced(alert)).toBe(false)
        expect(alert.channel_sources).toHaveLength(1)
        expect(alert.channel_sources[0].channel_name).toBe('temp1')
    })

    it('reports silenced only while the timestamp is in the future', () => {
        const dto = plainToInstance(AlertsDTO, daemonPayload as object)
        const alert = dto.alerts[0]
        expect(alertIsSilenced(alert)).toBe(false)
        alert.silenced_until = new Date(Date.now() + 60_000).toISOString()
        expect(alertIsSilenced(alert)).toBe(true)
        alert.silenced_until = new Date(Date.now() - 60_000).toISOString()
        expect(alertIsSilenced(alert)).toBe(false)
    })

    it('compares against a caller-supplied clock', () => {
        const dto = plainToInstance(AlertsDTO, daemonPayload as object)
        const alert = dto.alerts[0]
        const silencedUntil = Date.now() + 60_000
        alert.silenced_until = new Date(silencedUntil).toISOString()
        expect(alertIsSilencedAt(alert, silencedUntil - 1)).toBe(true)
        expect(alertIsSilencedAt(alert, silencedUntil)).toBe(false)
        expect(alertIsSilencedAt(alert, silencedUntil + 1)).toBe(false)
    })
})

describe('alertToast', () => {
    const log = (fields: Partial<AlertLog>): AlertLog =>
        plainToInstance(AlertLog, {
            uid: 'uid-1',
            name: 'Hot Tamale',
            state: AlertState.Active,
            message: 'temp1: too hot',
            timestamp: new Date().toISOString(),
            silenced: false,
            quiet: false,
            kind: AlertLogKind.Triggered,
            ...fields,
        } as object)

    it('withholds the toast for quiet and silenced entries', () => {
        expect(alertToast(log({ quiet: true }))).toBeNull()
        expect(alertToast(log({ silenced: true }))).toBeNull()
    })

    it('reads the kind, not the aggregate state', () => {
        // A second sensor going unreadable while the first still fires.
        const errored = log({ kind: AlertLogKind.Error, state: AlertState.Error })
        expect(alertToast(errored)?.summaryKey).toBe('views.alerts.alertError')
        // Same state; reading only `state` would call this an error.
        const triggered = log({ kind: AlertLogKind.Triggered, state: AlertState.Error })
        expect(alertToast(triggered)?.summaryKey).toBe('views.alerts.alertTriggered')
    })

    it('announces sensors becoming readable while the alert still fires', () => {
        const readable = log({ kind: AlertLogKind.ErrorResolved, state: AlertState.Active })
        expect(alertToast(readable)).toEqual({
            severity: 'info',
            summaryKey: 'views.alerts.alertSensorsReadable',
            life: 3000,
        })
    })

    it('recovers only on the alert-level clearing edge', () => {
        const recovered = log({ kind: AlertLogKind.Resolved, state: AlertState.Inactive })
        expect(alertToast(recovered)?.summaryKey).toBe('views.alerts.alertRecovered')
    })

    it('falls back to the aggregate for entries written before kind existed', () => {
        const legacy = log({ kind: AlertLogKind.Unknown, state: AlertState.Inactive })
        expect(alertToast(legacy)?.summaryKey).toBe('views.alerts.alertRecovered')
        const legacyActive = log({ kind: AlertLogKind.Unknown, state: AlertState.Active })
        expect(alertToast(legacyActive)?.summaryKey).toBe('views.alerts.alertTriggered')
    })
})

describe('alert log identity across a resync', () => {
    const at = '2026-12-19T23:59:00.123456789+01:00'
    const entry = (uid: string, fields: Partial<AlertLog> = {}): AlertLog =>
        plainToInstance(AlertLog, {
            uid,
            name: `Alert ${uid}`,
            state: AlertState.Active,
            message: 'temp1: too hot',
            timestamp: at,
            kind: AlertLogKind.Triggered,
            ...fields,
        } as object)

    it('matches the same change parsed from the snapshot and from its event', () => {
        expect(sameAlertLog(entry('a'), entry('a'))).toBe(true)
    })

    it('tells apart changes of one alert', () => {
        expect(sameAlertLog(entry('a'), entry('a', { timestamp: `${at}x` }))).toBe(false)
        expect(sameAlertLog(entry('a'), entry('a', { state: AlertState.Inactive }))).toBe(false)
        expect(sameAlertLog(entry('a'), entry('a', { kind: AlertLogKind.StillActive }))).toBe(false)
        expect(sameAlertLog(entry('a'), entry('a', { message: 'temp2: too hot' }))).toBe(false)
        expect(sameAlertLog(entry('a'), entry('b'))).toBe(false)
    })

    it('finds the changes a lag dropped, in snapshot order', () => {
        const known = [entry('a'), entry('b')]
        const snapshot = [entry('a'), entry('b'), entry('c'), entry('d')]
        expect(unseenAlertLogs(known, snapshot).map((log) => log.uid)).toEqual(['c', 'd'])
    })

    it('finds nothing when the client saw every change', () => {
        const known = [entry('a'), entry('b')]
        expect(unseenAlertLogs(known, [entry('b')])).toEqual([])
    })

    it('consumes each kept change the snapshot already applied once', () => {
        const pending = [entry('a'), entry('b')]
        expect(takeAlertLog(pending, entry('b'))).toBe(true)
        expect(takeAlertLog(pending, entry('b'))).toBe(false)
        expect(pending.map((log) => log.uid)).toEqual(['a'])
    })

    it('keeps a live change that no snapshot applied', () => {
        expect(takeAlertLog([], entry('a'))).toBe(false)
    })
})

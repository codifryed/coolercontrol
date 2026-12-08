// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { UID } from '@/models/Device'

/**
 * Duty values are not regularly spaced: 2% steps around the kick-in
 * zone, 5% steps elsewhere.
 */
export interface DutySample {
    duty: number
    rpm: number
}

export interface CalibrationEntry {
    device_uid: UID
    channel_name: string
    calibration: Calibration
}

/**
 * `Stepped` channels have discrete RPM plateaus, so the dispatcher
 * passes duty through. `Smooth` channels get the RPM-normalized
 * true-duty mapping.
 */
export interface Calibration {
    /** Sorted by duty ascending. */
    up_curve: DutySample[]
    /** Sorted by duty ascending. */
    down_curve: DutySample[]
    kick_duration_ms: number
    /** Multiple of 5. */
    min_start_duty: number
    /** Multiple of 5. */
    min_sustain_duty: number
    /**
     * Excludes firmware-kick oscillation; equals `min_sustain_duty` on
     * healthy fans. 0 on calibrations persisted before this field,
     * which makes the dispatcher's clamp a no-op.
     */
    min_stable_duty: number
    /** Lowest duty where the fan hits its saturation plateau. */
    max_eff_duty: number
    rpm_max: number
    curve_kind: 'Smooth' | 'Stepped'
    warnings: CalibrationWarning[]
    /**
     * Set when the daemon backfilled `duty: None` history with
     * calibration-derived duty. On completion the UI prompts a reload so
     * chart series rebuild; on delete the daemon clears those derived
     * values. Optional: older calibrations lack it.
     */
    was_rpm_only?: boolean
    /** `null` defers to the daemon heuristic. */
    kick_boost_override: boolean | null
    /** `null` uses the calibrated `kick_duration_ms`. */
    kick_duration_override_ms: number | null
    /**
     * `null` walks down from kick to sustain in small steps. `false`
     * jumps straight to sustain, removing the visible 1-22 second ramp
     * on hardware that tolerates an abrupt drop. Optional: older
     * calibrations lack it.
     */
    walk_after_kick_override?: boolean | null
    /**
     * Override or heuristic, resolved by the daemon on every read so
     * the UI can show what `Auto` resolves to per fan.
     */
    kick_boost_active: boolean
    /** ISO 8601, when the diagnosis finished. */
    timestamp: string
}

export type CalibrationWarning =
    | { kind: 'no_tachometer' }
    | { kind: 'not_controllable' }
    | { kind: 'limited_range'; rpm_span: number; rpm_max: number }
    | { kind: 'oscillating'; lower_duty: number; upper_duty: number }
    | { kind: 'implausible_curve' }

/** Wire values of the daemon's `calibration::DiagnosisPhase`. */
export type CalibrationStage = 'preflight' | 'up_sweep' | 'down_sweep' | 'finalizing'

/**
 * A terminal phase stays until the next diagnosis on the channel.
 * `not_started` means no snapshot and no persisted calibration, so the
 * polling endpoint always returns 200.
 */
export type CalibrationStatus =
    | CalibrationStatusNotStarted
    | CalibrationStatusInProgress
    | CalibrationStatusCompleted
    | CalibrationStatusFailed

export interface CalibrationStatusNotStarted {
    phase: 'not_started'
    device_uid: UID
    channel_name: string
}

export interface CalibrationStatusInProgress {
    phase: 'in_progress'
    device_uid: UID
    channel_name: string
    stage: CalibrationStage
    percent: number
    current_duty: number | null
    current_rpm: number | null
    updated_at: string
}

export interface CalibrationStatusCompleted {
    phase: 'completed'
    device_uid: UID
    channel_name: string
    completed_at: string
    calibration: Calibration
}

export interface CalibrationStatusFailed {
    phase: 'failed'
    device_uid: UID
    channel_name: string
    failed_at: string
    /** A `calibration::DiagnosisFailure` variant in snake_case. */
    reason: string
    message: string
}

/**
 * The daemon owns `phase`, so the UI renders it directly instead of
 * disambiguating a fan's sticky prior calibration. `percent` and
 * `stage` are set only while running, `message` only when failed.
 */
export interface CalibrationBatchEntry {
    device_uid: UID
    channel_name: string
    phase: 'queued' | 'running' | 'done' | 'failed' | 'cancelled'
    percent: number | null
    stage: CalibrationStage | null
    message: string | null
}

/**
 * The single active or most recent batch. The daemon owns the queue,
 * so the UI polls this and re-attaches after a reload.
 */
export interface CalibrationBatchStatus {
    active: boolean
    started_at: string
    entries: CalibrationBatchEntry[]
}

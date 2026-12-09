// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Lines are escaped and highlighted once on arrival, not per render. The cap
// mirrors the daemon's own log buffer so the UI state always looks like a
// fresh /logs fetch.

export const LOG_LINE_CAP = 500

export interface LogLine {
    raw: string
    html: string
}

export type LogLevel = 'ERROR' | 'WARN' | 'INFO' | 'DEBUG' | 'TRACE'
export type LogLevelFilter = 'all' | 'warn' | 'error'

const LEVEL_CLASSES: Record<LogLevel, string> = {
    ERROR: 'text-error',
    WARN: 'text-warning',
    INFO: 'text-success',
    DEBUG: 'text-info',
    TRACE: 'text-pink',
}

// Only the token after the stamp is the level: a message may quote ERROR or WARN at any level.
// Matches the daemon's UTC stamp and the localized one, which has a space inside.
const LEVEL_TOKEN = /^(\[\S+(?: \d{2}:\d{2}:\d{2}(?:\.\d+)?)? )(ERROR|WARN|INFO|DEBUG|TRACE)\b/

export function logLineLevel(raw: string): LogLevel | undefined {
    return LEVEL_TOKEN.exec(raw)?.[2] as LogLevel | undefined
}

export function filterLogLines(lines: LogLine[], filter: LogLevelFilter): LogLine[] {
    if (filter === 'all') return lines
    return lines.filter((line) => {
        const level = logLineLevel(line.raw)
        return level === 'ERROR' || (filter === 'warn' && level === 'WARN')
    })
}

export function chunkIssueLevel(chunk: string): 'ERROR' | 'WARN' | undefined {
    const levels = chunk.split('\n').map(logLineLevel)
    if (levels.includes('ERROR')) return 'ERROR'
    if (levels.includes('WARN')) return 'WARN'
    return undefined
}

const escapeHtml = (text: string): string =>
    text.replaceAll('&', '&amp;').replaceAll('<', '&lt;').replaceAll('>', '&gt;')

export function highlightLogLine(raw: string): string {
    const match = LEVEL_TOKEN.exec(raw)
    if (match === null) return escapeHtml(raw)
    const [token, prefix, level] = match
    const span = `<span class="${LEVEL_CLASSES[level as LogLevel]}">${level}</span>`
    return escapeHtml(prefix) + span + escapeHtml(raw.slice(token.length))
}

// The daemon stamps lines in UTC: `[2026-11-08T17:21:40Z` or `[...40.123Z`.
const UTC_STAMP = /^\[(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})(\.\d+)?Z(?=[ \]])/

const pad2 = (value: number): string => String(value).padStart(2, '0')

// Local `2026-11-08 18:21:40`, so lines match the journal's clock without
// depending on locale.
export function localizeLogStamp(raw: string): string {
    const match = UTC_STAMP.exec(raw)
    if (match === null) return raw
    const [stamp, year, month, day, hour, minute, second, fraction = ''] = match
    const date = new Date(Date.UTC(+year, +month - 1, +day, +hour, +minute, +second))
    // Date.UTC rolls over out of range parts (month 13); reject those.
    const roundTrip = date.toISOString().slice(0, 19)
    if (roundTrip !== `${year}-${month}-${day}T${hour}:${minute}:${second}`) return raw
    // Offsets are whole minutes, so the fraction carries over verbatim.
    const local =
        `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())} ` +
        `${pad2(date.getHours())}:${pad2(date.getMinutes())}:${pad2(date.getSeconds())}`
    return `[${local}${fraction}${raw.slice(stamp.length)}`
}

export function toLogLines(chunk: string): LogLine[] {
    return chunk
        .split('\n')
        .filter((line) => line.length > 0)
        .map((line) => {
            const raw = localizeLogStamp(line)
            return { raw, html: highlightLogLine(raw) }
        })
}

export function appendLogChunk(lines: LogLine[], chunk: string): LogLine[] {
    const appended = [...lines, ...toLogLines(chunk)]
    return appended.length > LOG_LINE_CAP
        ? appended.slice(appended.length - LOG_LINE_CAP)
        : appended
}

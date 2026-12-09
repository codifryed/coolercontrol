// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterAll, beforeAll, describe, expect, it } from 'vitest'
import {
    appendLogChunk,
    chunkIssueLevel,
    filterLogLines,
    highlightLogLine,
    localizeLogStamp,
    LOG_LINE_CAP,
    logLineLevel,
    toLogLines,
} from '../logLines.ts'

// Pin the zone so local times do not depend on the machine. Berlin is +01:00
// in November and leaves DST at 2026-10-25T01:00:00Z.
const savedTz = process.env.TZ
beforeAll(() => {
    process.env.TZ = 'Europe/Berlin'
})
afterAll(() => {
    if (savedTz === undefined) delete process.env.TZ
    else process.env.TZ = savedTz
})

describe('localizeLogStamp', () => {
    it('converts a seconds stamp to local time', () => {
        expect(localizeLogStamp('[2026-11-08T17:21:40Z INFO  coolercontrold::logger] up')).toBe(
            '[2026-11-08 18:21:40 INFO  coolercontrold::logger] up',
        )
    })

    it('keeps milliseconds', () => {
        expect(localizeLogStamp('[2026-11-08T17:21:40.123Z DEBUG coolercontrold::x] m')).toBe(
            '[2026-11-08 18:21:40.123 DEBUG coolercontrold::x] m',
        )
    })

    it('rolls the date over at local midnight', () => {
        expect(localizeLogStamp('[2026-12-31T23:30:00Z WARN  x] m')).toBe(
            '[2027-01-01 00:30:00 WARN  x] m',
        )
    })

    it('follows the offset across a DST change', () => {
        expect(localizeLogStamp('[2026-10-25T00:59:59Z INFO  x] m')).toBe(
            '[2026-10-25 02:59:59 INFO  x] m',
        )
        expect(localizeLogStamp('[2026-10-25T01:00:00Z INFO  x] m')).toBe(
            '[2026-10-25 02:00:00 INFO  x] m',
        )
    })

    it('leaves continuation lines unchanged', () => {
        expect(localizeLogStamp('    at some::frame')).toBe('    at some::frame')
        expect(localizeLogStamp('')).toBe('')
    })

    it('changes only the leading stamp', () => {
        expect(localizeLogStamp('[2026-11-08T17:21:40Z INFO  x] since 2026-11-08T10:00:00Z')).toBe(
            '[2026-11-08 18:21:40 INFO  x] since 2026-11-08T10:00:00Z',
        )
        expect(localizeLogStamp('note [2026-11-08T17:21:40Z INFO  x]')).toBe(
            'note [2026-11-08T17:21:40Z INFO  x]',
        )
    })

    it('leaves invalid or non UTC stamps unchanged', () => {
        for (const line of [
            '[2026-13-08T17:21:40Z INFO  x] m',
            '[2026-02-30T17:21:40Z INFO  x] m',
            '[2026-11-08T25:21:40Z INFO  x] m',
            '[2026-11-08T17:21:40+01:00 INFO  x] m',
            '[2026-11-08T17:21:40Zoops INFO  x] m',
        ]) {
            expect(localizeLogStamp(line)).toBe(line)
        }
    })
})

describe('highlightLogLine', () => {
    it('escapes html and wraps the log level', () => {
        const html = highlightLogLine('[2026-11-08T17:21:40Z WARN  x] <bad> & done')
        expect(html).toBe(
            '[2026-11-08T17:21:40Z <span class="text-warning">WARN</span>  x] &lt;bad&gt; &amp; done',
        )
    })

    it('escapes injected spans so they stay inert', () => {
        const html = highlightLogLine('[2026-11-08T17:21:40Z INFO  x] <span>ERROR</span>')
        expect(html).toBe(
            '[2026-11-08T17:21:40Z <span class="text-success">INFO</span>  x] ' +
                '&lt;span&gt;ERROR&lt;/span&gt;',
        )
    })

    it('leaves level words in the message alone', () => {
        expect(highlightLogLine('WARN without a stamp')).toBe('WARN without a stamp')
        expect(highlightLogLine('[2026-11-08 18:21:40 DEBUG x] read ERROR register')).toBe(
            '[2026-11-08 18:21:40 <span class="text-info">DEBUG</span> x] read ERROR register',
        )
    })
})

describe('logLineLevel', () => {
    it('reads the level after a UTC or localized stamp', () => {
        expect(logLineLevel('[2026-11-08T17:21:40Z ERROR x] m')).toBe('ERROR')
        expect(logLineLevel('[2026-11-08T17:21:40.123Z WARN  x] m')).toBe('WARN')
        expect(logLineLevel('[2026-11-08 18:21:40 INFO  x] m')).toBe('INFO')
        expect(logLineLevel('[2026-11-08 18:21:40.123 TRACE x] m')).toBe('TRACE')
    })

    it('ignores level words outside the level token', () => {
        expect(logLineLevel('[2026-11-08 18:21:40 INFO  x] read ERROR register')).toBe('INFO')
        expect(logLineLevel('    ERROR in a continuation line')).toBeUndefined()
        expect(logLineLevel('[2026-11-08 18:21:40 INFOS x] m')).toBeUndefined()
    })
})

describe('filterLogLines', () => {
    const lines = toLogLines(
        [
            '[2026-11-08T17:21:40Z INFO  x] read ERROR register',
            '[2026-11-08T17:21:41Z DEBUG x] device WARN-1 found',
            '[2026-11-08T17:21:42Z WARN  x] overdrive: ==> ERROR: mkinitcpio failed',
            '[2026-11-08T17:21:43Z ERROR x] write failed',
        ].join('\n'),
    )
    const messages = (filtered: typeof lines) => filtered.map((line) => line.raw.split('] ')[1])

    it('keeps every line for all', () => {
        expect(filterLogLines(lines, 'all')).toBe(lines)
    })

    it('matches the level token, not the message text', () => {
        expect(messages(filterLogLines(lines, 'error'))).toEqual(['write failed'])
        expect(messages(filterLogLines(lines, 'warn'))).toEqual([
            'overdrive: ==> ERROR: mkinitcpio failed',
            'write failed',
        ])
    })
})

describe('chunkIssueLevel', () => {
    it('reports the highest level token in a chunk', () => {
        const info = '[2026-11-08T17:21:40Z INFO  x] read ERROR register\n'
        const warn = '[2026-11-08T17:21:41Z WARN  x] overdrive: ==> ERROR: failed\n'
        const error = '[2026-11-08T17:21:42Z ERROR x] write failed\n'
        expect(chunkIssueLevel(info)).toBeUndefined()
        expect(chunkIssueLevel(info + warn)).toBe('WARN')
        expect(chunkIssueLevel(warn + error + info)).toBe('ERROR')
    })
})

describe('toLogLines', () => {
    it('splits multi-line events and drops empty lines', () => {
        const lines = toLogLines('one\ntwo\n\nthree\n')
        expect(lines.map((line) => line.raw)).toEqual(['one', 'two', 'three'])
        expect(lines[0].html).toBe('one')
    })

    it('localizes raw before highlighting so raw and html agree', () => {
        const [line] = toLogLines('[2026-11-08T17:21:40Z ERROR coolercontrold::x] bad\n')
        expect(line.raw).toBe('[2026-11-08 18:21:40 ERROR coolercontrold::x] bad')
        expect(line.raw.includes('ERROR')).toBe(true)
        expect(line.html).toBe(
            '[2026-11-08 18:21:40 <span class="text-error">ERROR</span> coolercontrold::x] bad',
        )
    })
})

describe('appendLogChunk', () => {
    it('appends chunks in order', () => {
        let lines = appendLogChunk([], 'a\nb\n')
        lines = appendLogChunk(lines, 'c\n')
        expect(lines.map((line) => line.raw)).toEqual(['a', 'b', 'c'])
    })

    it('drops the oldest lines past the cap', () => {
        const initial = appendLogChunk(
            [],
            Array.from({ length: LOG_LINE_CAP }, (_, i) => `line${i}`).join('\n'),
        )
        expect(initial).toHaveLength(LOG_LINE_CAP)
        const appended = appendLogChunk(initial, 'newest\n')
        expect(appended).toHaveLength(LOG_LINE_CAP)
        expect(appended[0].raw).toBe('line1')
        expect(appended[appended.length - 1].raw).toBe('newest')
    })
})

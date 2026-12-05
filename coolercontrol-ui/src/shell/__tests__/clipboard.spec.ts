// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from 'vitest'
import { copyText } from '@/shell/clipboard'

describe('copyText', () => {
    let copied: string | null = null
    let host: Element | null = null

    // The textarea fallback, through `execCommand`, which jsdom lacks. Records what was
    // copied and where the textarea was.
    function stubFallback(succeeds: boolean = true): ReturnType<typeof vi.fn> {
        const execCommand = vi.fn((command: string): boolean => {
            const textarea = document.querySelector('textarea')
            host = textarea?.parentElement ?? null
            if (command === 'copy' && succeeds) copied = textarea?.value ?? null
            return succeeds
        })
        Object.defineProperty(document, 'execCommand', { value: execCommand, configurable: true })
        return execCommand
    }

    afterEach(() => {
        vi.unstubAllGlobals()
        vi.restoreAllMocks()
        document.body.replaceChildren()
        copied = null
        host = null
    })

    it('uses the Clipboard API where there is one', async () => {
        const writeText = vi.fn(async (_text: string): Promise<void> => {})
        vi.stubGlobal('navigator', { clipboard: { writeText } })
        const execCommand = stubFallback()

        expect(await copyText('sudo coolercontrold restore')).toBe(true)
        expect(writeText).toHaveBeenCalledWith('sudo coolercontrold restore')
        expect(execCommand).not.toHaveBeenCalled()
    })

    it('falls back off a secure origin, where there is no Clipboard API', async () => {
        vi.stubGlobal('navigator', {})
        stubFallback()

        expect(await copyText('a token')).toBe(true)
        expect(copied).toBe('a token')
        expect(host).toBe(document.body)
        expect(document.querySelector('textarea')).toBeNull()
    })

    it('falls back when the Clipboard API refuses', async () => {
        const writeText = vi.fn(async (_text: string): Promise<void> => {
            throw new Error('not allowed')
        })
        vi.stubGlobal('navigator', { clipboard: { writeText } })
        stubFallback()

        expect(await copyText('a command')).toBe(true)
        expect(copied).toBe('a command')
    })

    it('says when neither way copied', async () => {
        vi.stubGlobal('navigator', {})
        stubFallback(false)

        expect(await copyText('a command')).toBe(false)
        expect(copied).toBeNull()
        expect(document.querySelector('textarea')).toBeNull()
    })

    it('copies from inside an open dialog and gives focus back without scrolling', async () => {
        vi.stubGlobal('navigator', {})
        stubFallback()
        const dialog = document.createElement('div')
        dialog.setAttribute('role', 'dialog')
        const button = document.createElement('button')
        dialog.appendChild(button)
        document.body.appendChild(dialog)
        button.focus()
        const focus = vi.spyOn(HTMLElement.prototype, 'focus')

        expect(await copyText('a token')).toBe(true)
        expect(copied).toBe('a token')
        expect(host).toBe(dialog)
        expect(document.activeElement).toBe(button)
        // To the textarea and back, neither scrolling the dialog.
        expect(focus).toHaveBeenCalledTimes(2)
        for (const call of focus.mock.calls) expect(call).toEqual([{ preventScroll: true }])
    })
})

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * Copies `text` to the clipboard, and says whether it did. The Clipboard API exists
 * only on a secure origin, so over plain HTTP from another host this falls back to a
 * hidden textarea.
 */
export async function copyText(text: string): Promise<boolean> {
    try {
        await navigator.clipboard.writeText(text)
        return true
    } catch {
        return copyWithTextarea(text)
    }
}

// Inside the open dialog, if any: its focus trap would pull focus off a textarea on
// <body> and drop the selection. A dialog's transform makes `fixed` scroll with it, so
// focus moves without scrolling, or a long dialog jumps to the textarea and back.
function copyWithTextarea(text: string): boolean {
    const previous = document.activeElement
    const host = previous?.closest('[role="dialog"]') ?? document.body
    const textarea = document.createElement('textarea')
    textarea.value = text
    textarea.style.position = 'fixed'
    textarea.style.opacity = '0'
    host.appendChild(textarea)
    textarea.focus({ preventScroll: true })
    textarea.select()
    try {
        return document.execCommand('copy')
    } catch {
        return false
    } finally {
        textarea.remove()
        if (previous instanceof HTMLElement) previous.focus({ preventScroll: true })
    }
}

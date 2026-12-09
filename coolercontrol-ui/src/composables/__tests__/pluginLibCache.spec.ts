// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterAll, beforeEach, describe, expect, it, vi } from 'vitest'

const LIBRARY_PATH = resolve(
    __dirname,
    '../../../../coolercontrold/daemon/resources/lib/cc-plugin-lib.js',
)

interface PluginLib {
    getPluginConfig: (force?: boolean) => Promise<Record<string, unknown>>
    getStatus: () => Promise<unknown>
    _processMessages: (event: unknown) => void
}

const replies: Record<string, { type: string; body: unknown }> = {
    loadConfig: { type: 'config', body: { name: 'fan' } },
    status: { type: 'status', body: new Map([['device-1', { temps: [] }]]) },
}
// jsdom's own postMessage sets no origin, so the parent's reply is handed to the handler as the
// trusted same-origin event a browser would deliver.
const postMessage = vi.fn((message: { type: string }) => {
    setTimeout(() =>
        lib._processMessages({
            isTrusted: true,
            origin: document.location.origin,
            data: replies[message.type],
        }),
    )
})
const realParent = Object.getOwnPropertyDescriptor(window, 'parent')!

let lib: PluginLib

beforeEach(() => {
    Object.defineProperty(window, 'parent', { value: { postMessage }, configurable: true })
    postMessage.mockClear()
    lib = new Function(
        `${readFileSync(LIBRARY_PATH, 'utf8')}\nreturn { getPluginConfig, getStatus, _processMessages }`,
    )()
})
afterAll(() => {
    Object.defineProperty(window, 'parent', realParent)
})

describe('cc-plugin-lib cached getters', () => {
    it('asks for the plugin config once and then serves it from the cache', async () => {
        expect(await lib.getPluginConfig()).toEqual({ name: 'fan' })
        expect(await lib.getPluginConfig()).toEqual({ name: 'fan' })

        expect(postMessage).toHaveBeenCalledOnce()
    })

    it('asks for the plugin config again when forced', async () => {
        await lib.getPluginConfig()
        await lib.getPluginConfig(true)

        expect(postMessage).toHaveBeenCalledTimes(2)
    })

    it('asks for the status on every call', async () => {
        expect(await lib.getStatus()).toEqual(new Map([['device-1', { temps: [] }]]))
        await lib.getStatus()

        expect(postMessage).toHaveBeenCalledTimes(2)
    })
})

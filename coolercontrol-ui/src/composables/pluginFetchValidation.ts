// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

const PLUGIN_PATH_RE = /^\/[A-Za-z0-9._~/-]*(\?[A-Za-z0-9._~=&%/-]*)?(#[A-Za-z0-9._~/-]*)?$/

/**
 * The strict allowlist bounds the input so the resulting URL cannot redirect off-origin.
 */
export function validatePluginFetchPath(path: string): string | null {
    if (typeof path !== 'string' || !PLUGIN_PATH_RE.test(path)) {
        return null
    }
    if (path.startsWith('//')) {
        return null
    }
    const pathPart = path.split(/[?#]/, 1)[0]
    const segments = pathPart.split('/')
    for (const segment of segments) {
        if (segment === '..' || segment === '.') {
            return null
        }
    }
    return path
}

const ALLOWED_METHODS = new Set(['GET', 'POST'])
// The daemon's data proxy needs the session cookie and forwards Authorization to the plugin's
// own server (api/plugins.rs proxy_plugin_data).
const ALLOWED_HEADER_NAMES = new Set(['content-type', 'authorization'])

export function buildSafeOptions(options: unknown): RequestInit {
    const safeOptions: RequestInit = { credentials: 'include' }
    if (options == null || typeof options !== 'object') {
        return safeOptions
    }
    const opts = options as Record<string, unknown>

    if (typeof opts.method === 'string' && ALLOWED_METHODS.has(opts.method.toUpperCase())) {
        safeOptions.method = opts.method.toUpperCase()
    }

    if (safeOptions.method === 'POST' && typeof opts.body === 'string') {
        safeOptions.body = opts.body
    }

    if (opts.headers != null && typeof opts.headers === 'object' && !Array.isArray(opts.headers)) {
        const rawHeaders = opts.headers as Record<string, unknown>
        const safeHeaders: Record<string, string> = {}
        for (const [key, value] of Object.entries(rawHeaders)) {
            if (typeof value === 'string' && ALLOWED_HEADER_NAMES.has(key.toLowerCase())) {
                safeHeaders[key] = value
            }
        }
        if (Object.keys(safeHeaders).length > 0) {
            safeOptions.headers = safeHeaders
        }
    }

    return safeOptions
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

/**
 * `exact-active-class` cannot style a whole entity row: its RouterLink is only
 * the left half, and the live value and hover actions are siblings inside the
 * row wrapper.
 */

import {
    useRoute,
    useRouter,
    type RouteLocationRaw,
    type RouteParams,
    type RouteRecordName,
} from 'vue-router'

interface Target {
    name?: RouteRecordName | null
    params: RouteParams
}

const sameParam = (a: RouteParams[string], b: RouteParams[string]): boolean =>
    Array.isArray(a) || Array.isArray(b)
        ? JSON.stringify(a) === JSON.stringify(b)
        : String(a) === String(b)

/** Mirrors vue-router's exact-active match: query is ignored, as it is there. */
export function isSameTarget(current: Target, target: Target): boolean {
    if (target.name == null || current.name !== target.name) return false
    for (const key of Object.keys(target.params)) {
        if (!sameParam(current.params[key], target.params[key])) return false
    }
    return true
}

export function useRouteActive(): (to: RouteLocationRaw) => boolean {
    const route = useRoute()
    const router = useRouter()
    return (to: RouteLocationRaw): boolean => isSameTarget(route, router.resolve(to))
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { RouteLocationRaw } from 'vue-router'
import type { ActionId } from '@/shell/search/actionCatalog.ts'

// Order breaks ties between equal scores.
export const SEARCH_KINDS = [
    'fan',
    'sensor',
    'device',
    'lighting',
    'lcd',
    'profile',
    'function',
    'mode',
    'dashboard',
    'alert',
    'customSensor',
    'plugin',
    'setting',
    'action',
    'page',
] as const

export type SearchKind = (typeof SEARCH_KINDS)[number]

export function kindRank(kind: SearchKind): number {
    return SEARCH_KINDS.indexOf(kind)
}

// An unused-key sweep cannot see keys held in a record, so catalogs.spec walks
// this map.
export const KIND_LABEL_KEYS: Readonly<Record<SearchKind, string>> = Object.freeze({
    fan: 'layout.shell.search.kindFan',
    sensor: 'layout.shell.search.kindSensor',
    device: 'layout.shell.devices',
    lighting: 'layout.shell.sensorDest.lighting',
    lcd: 'layout.shell.sensorDest.lcd',
    profile: 'layout.shell.coolingPanel.profiles',
    function: 'layout.shell.coolingPanel.functions',
    mode: 'layout.shell.modes',
    dashboard: 'layout.menu.dashboards',
    alert: 'layout.menu.alerts',
    customSensor: 'layout.menu.customSensors',
    plugin: 'layout.shell.plugins',
    setting: 'layout.shell.settings',
    action: 'layout.shell.search.kindAction',
    page: 'layout.shell.search.kindPage',
})

// Nothing in the palette mutates device state on its own: an action hands off
// to the dialog or wizard that already owns the change.
export type SearchTarget = { route: RouteLocationRaw } | { action: ActionId }

export interface SearchEntry {
    /** Stable across rebuilds; recents are stored by this. */
    id: string
    kind: SearchKind
    label: string
    labelEn?: string
    /** Deliberately plain strings, not i18n keys. */
    keywords?: readonly string[]
    /** Outermost first. */
    breadcrumb: string[]
    target: SearchTarget
}

export interface SearchGroup {
    kind: SearchKind
    entries: SearchEntry[]
    hidden: SearchEntry[]
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { onScopeDispose, readonly, ref, type Ref } from 'vue'

const remPx: Ref<number> = ref(0)
let probe: HTMLElement | null = null
let observer: ResizeObserver | null = null
let users: number = 0

const readRemPx = (): number => parseFloat(getComputedStyle(document.documentElement).fontSize)

// The Qt app changes the root font size at runtime to follow the desktop text size, and no
// event announces it. A probe one rem wide resizes with it, while zoom leaves it alone because
// zoom does not change CSS pixels. Call it from a component's setup: the probe lives while
// any caller's scope does.
export function useRemPx(): Readonly<Ref<number>> {
    if (users === 0) {
        remPx.value = readRemPx()
        probe = document.createElement('div')
        probe.setAttribute('aria-hidden', 'true')
        probe.style.cssText =
            'position:fixed;top:0;left:0;width:1rem;height:0;visibility:hidden;pointer-events:none'
        document.body.appendChild(probe)
        observer = new ResizeObserver(() => {
            remPx.value = readRemPx()
        })
        observer.observe(probe)
    }
    users++
    onScopeDispose(() => {
        users--
        if (users > 0) return
        observer?.disconnect()
        observer = null
        probe?.remove()
        probe = null
    })
    return readonly(remPx)
}

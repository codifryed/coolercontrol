// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// CCSettings.ts carries class-transformer decorators, which need the polyfill.
import 'reflect-metadata'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { CoolerControlSettingsDTO } from '@/models/CCSettings.ts'
import {
    changedRestartSettings,
    RESTART_SETTING_KEYS,
    revertRestartSettings,
    snapshotRestartSettings,
} from '../settings/pendingRestart.ts'

const appSettings = Object.values(
    import.meta.glob('../../layout/AppSettings.vue', {
        query: '?raw',
        import: 'default',
        eager: true,
    }) as Record<string, string>,
)[0]

describe('pending restart settings', () => {
    let current: CoolerControlSettingsDTO

    beforeEach(() => {
        current = new CoolerControlSettingsDTO()
    })

    it('reports nothing before a change', () => {
        const baseline = snapshotRestartSettings(current)
        expect(changedRestartSettings(baseline, current)).toEqual([])
    })

    it('snapshots by value, not by reference', () => {
        const baseline = snapshotRestartSettings(current)
        current.poll_rate = 2.5
        expect(baseline.poll_rate).toBe(1.0)
    })

    it('lists changed keys in declaration order', () => {
        const baseline = snapshotRestartSettings(current)
        current.debug_logging = !current.debug_logging
        current.poll_rate = 2.0
        expect(changedRestartSettings(baseline, current)).toEqual(['poll_rate', 'debug_logging'])
    })

    it('drops a key that is changed back', () => {
        const baseline = snapshotRestartSettings(current)
        current.compress = !current.compress
        current.compress = !current.compress
        expect(changedRestartSettings(baseline, current)).toEqual([])
    })

    it('ignores settings that apply without a restart', () => {
        const baseline = snapshotRestartSettings(current)
        current.apply_on_boot = !current.apply_on_boot
        current.startup_delay = 10
        current.no_init = !current.no_init
        expect(changedRestartSettings(baseline, current)).toEqual([])
    })

    it('reverts only the pending keys', () => {
        const baseline = snapshotRestartSettings(current)
        current.poll_rate = 3.0
        current.liquidctl_integration = !current.liquidctl_integration
        current.apply_on_boot = !current.apply_on_boot
        const applyOnBoot = current.apply_on_boot

        revertRestartSettings(baseline, current)

        expect(changedRestartSettings(baseline, current)).toEqual([])
        expect(current.poll_rate).toBe(1.0)
        expect(current.apply_on_boot).toBe(applyOnBoot)
    })

    it('keeps the first baseline for the whole session', async () => {
        vi.resetModules()
        const { restartBaseline } = await import('../settings/pendingRestart.ts')
        const first = restartBaseline(current)
        current.poll_rate = 4.0
        expect(restartBaseline(current)).toBe(first)
        expect(restartBaseline(current).poll_rate).toBe(1.0)
    })

    // Each tagged row must be tracked, or its change would never reach the bar.
    it('tags exactly one Settings row per restart setting', () => {
        const tags = appSettings.match(/<UiRestartHint\s*\/>/g) ?? []
        expect(tags).toHaveLength(RESTART_SETTING_KEYS.length)
    })
})

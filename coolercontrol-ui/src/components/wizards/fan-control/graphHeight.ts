// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The wizard graph fills 80vh less the rows below it. Those rows are the panel minus the graph's
// own display, so the height the graph was last given never feeds back into the next one.
export function wizardGraphHeight(panelPx: number, profileDisplayPx: number): string {
    const rowsPx = panelPx - profileDisplayPx
    // The two control rows below the graph take about 112 px once laid out, so 56 px or less
    // means they have not rendered yet.
    if (rowsPx > 56) {
        return `max(calc(80vh - (${rowsPx}px + 4.5rem)), 20rem)`
    }
    return 'max(calc(80vh - 10rem), 20rem)'
}

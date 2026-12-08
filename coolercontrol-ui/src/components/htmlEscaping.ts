// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { Color } from '@/models/Device.ts'

// Markup built for innerHTML interpolates labels from hwmon, liquidctl devices, service
// plugins or user name overrides, none of which are trusted to be markup-free.
export function escapeHtml(text: string | undefined): string {
    return (text ?? '')
        .replaceAll('&', '&amp;')
        .replaceAll('<', '&lt;')
        .replaceAll('>', '&gt;')
        .replaceAll('"', '&quot;')
}

// Escaping is not enough inside a style declaration: a value that is not a colour could
// still close it. Only the forms the picker produces are allowed through.
const COLOR_PATTERN = /^(#[0-9a-f]{3,8}|rgba?\([0-9.,\s%]+\)|hsla?\([0-9.,\s%deg]+\))$/i

export function safeColor(color: Color | undefined): string {
    return color != null && COLOR_PATTERN.test(color) ? color : 'currentColor'
}

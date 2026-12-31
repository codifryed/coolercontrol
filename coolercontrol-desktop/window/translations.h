// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef TRANSLATIONS_H
#define TRANSLATIONS_H

#include <QString>

/*
  This window's dialogs, the tray menu and the Mini Monitor have no translation pipeline,
  so their strings would be English-only while the SPA ships twelve locales. Rather than
  maintain a second Linguist catalogue that translators would have to keep in sync, the
  SPA pushes the strings they need in the active locale and they are cached here.

  Caching is not an optimization: the tray and the Mini Monitor run without the UI, and
  the connection wizard runs when it could not load at all.
*/

/// `translationsJson` is a flat key to string map. An empty payload is ignored rather
/// than dropping what is already cached.
void cacheUiStrings(const QString& translationsJson);

/// Cached string for `key`, or `fallback` when the UI has not pushed one yet. That
/// happens on first launch, after a settings reset, and whenever the daemon is
/// unreachable, so every call site needs a sensible English fallback.
QString uiString(const QString& key, const QString& fallback);

#endif  // TRANSLATIONS_H

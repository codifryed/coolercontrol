// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef SHOW_WINDOW_H
#define SHOW_WINDOW_H

#include <QWidget>

inline void showAndActivate(QWidget* window) {
  const auto hasToken = [] { return qEnvironmentVariableIsSet("XDG_ACTIVATION_TOKEN"); };
  const auto hadToken = hasToken();
  window->showNormal();
  window->raise();
  // Since 6.8 Qt uses the launcher's focus token as the window appears. Asking again would
  // replace it with a weaker one of Qt's own.
  const auto tokenUsed = hadToken && !hasToken();
  if (!tokenUsed) {
    window->activateWindow();
  }
}

#endif  // SHOW_WINDOW_H

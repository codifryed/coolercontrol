// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef LOOK_H
#define LOOK_H

#include <QColor>
#include <QFont>
#include <QIcon>
#include <QPalette>
#include <QString>

#include "coolercontrol-mini/src/bridge.rs.h"

namespace mini {

/* The web UI's theme, fonts and sizes. */
class Look {
 public:
  Look(const Colors& colors, double rem);

  QColor accent;
  QColor onAccent;
  QColor background;
  QColor surface;
  QColor border;
  QColor text;
  QColor textSecondary;
  // The web UI's base font size. Every size there is a multiple of it.
  double rem;

  QFont font(double rems, bool bold = false) const;

  /* For live values. */
  QFont numericFont(double rems) const;

  /* A Material Design icon, given as its SVG path. */
  QIcon icon(const char* path, const QColor& color) const;

  QPalette palette() const;

  QString styleSheet() const;

 private:
  QColor hover() const;

  bool m_dark;
  bool m_systemFonts;
};

inline QString toQString(const rust::String& text) {
  return QString::fromUtf8(text.data(), static_cast<qsizetype>(text.size()));
}

}  // namespace mini

#endif  // LOOK_H

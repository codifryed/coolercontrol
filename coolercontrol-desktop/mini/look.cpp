// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "look.h"

#include <QFontDatabase>
#include <QGuiApplication>
#include <QPixmap>
#include <cmath>

namespace mini {

namespace {

constexpr auto SANS = "IBM Plex Sans";
constexpr auto MONO = "IBM Plex Mono";
// Drawn larger than shown, so a scaled display stays sharp.
constexpr int ICON_PX = 96;

QString css(const QColor& color) {
  return QStringLiteral("rgba(%1, %2, %3, %4)")
      .arg(color.red())
      .arg(color.green())
      .arg(color.blue())
      .arg(color.alpha());
}

QFont sized(QFont font, const char* family, const bool systemFonts, const double px,
            const bool bold) {
  if (!systemFonts && QFontDatabase::hasFamily(family)) {
    // The desktop's font stays behind it for scripts these files do not carry.
    font.setFamilies({family, font.family()});
  }
  font.setPixelSize(static_cast<int>(std::lround(px)));
  font.setWeight(bold ? QFont::DemiBold : QFont::Normal);
  return font;
}

}  // namespace

Look::Look(const Colors& colors, const double rem)
    : accent(QColor::fromRgba(colors.accent)),
      onAccent(QColor::fromRgba(colors.on_accent)),
      background(QColor::fromRgba(colors.background)),
      surface(QColor::fromRgba(colors.surface)),
      border(QColor::fromRgba(colors.border)),
      text(QColor::fromRgba(colors.text)),
      textSecondary(QColor::fromRgba(colors.text_secondary)),
      rem(rem),
      m_dark(colors.dark),
      m_systemFonts(colors.system_fonts) {}

QFont Look::font(const double rems, const bool bold) const {
  return sized(QGuiApplication::font(), SANS, m_systemFonts, rems * rem, bold);
}

QFont Look::numericFont(const double rems) const {
  return sized(QGuiApplication::font(), MONO, m_systemFonts, rems * rem, false);
}

QIcon Look::icon(const char* path, const QColor& color) const {
  const auto svg = QStringLiteral(
                       "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"%1\" height=\"%1\" "
                       "viewBox=\"0 0 24 24\"><path fill=\"%2\" d=\"%3\"/></svg>")
                       .arg(ICON_PX)
                       .arg(color.name(), QLatin1String(path));
  QPixmap pixmap;
  pixmap.loadFromData(svg.toUtf8(), "SVG");
  return QIcon(pixmap);
}

QColor Look::hover() const { return m_dark ? QColor(255, 255, 255, 13) : QColor(0, 0, 0, 13); }

QPalette Look::palette() const {
  QPalette palette(surface, background);
  palette.setColor(QPalette::Window, background);
  palette.setColor(QPalette::Base, background);
  palette.setColor(QPalette::Button, surface);
  palette.setColor(QPalette::WindowText, text);
  palette.setColor(QPalette::Text, text);
  palette.setColor(QPalette::ButtonText, text);
  palette.setColor(QPalette::PlaceholderText, textSecondary);
  palette.setColor(QPalette::Highlight, accent);
  palette.setColor(QPalette::HighlightedText, onAccent);
  palette.setColor(QPalette::ToolTipBase, surface);
  palette.setColor(QPalette::ToolTipText, text);
  return palette;
}

QString Look::styleSheet() const {
  auto sheet = QStringLiteral(R"(
#toolbar { background: @surface; border-bottom: 1px solid @border; }
QLabel { color: @text; }
QPushButton { background: @background; color: @text; border: 1px solid @border;
  border-radius: @radius; padding: 0 @gap; min-height: @control; }
QPushButton:hover { background: @hovered; }
QPushButton:focus, QComboBox:focus { border: 2px solid @accent; }
QPushButton#swap { padding: 0; }
QPushButton#primary { background: @accent; color: @onAccent; border: none; }
QComboBox { background: @background; color: @text; border: 1px solid @border;
  border-radius: @radius; padding: 0 @gap; min-height: @control; combobox-popup: 0; }
QComboBox:hover { background: @hovered; }
QComboBox::drop-down { border: none; width: @gap; }
QComboBox::down-arrow { image: none; }
QComboBox QAbstractItemView { background: @surface; color: @text; border: 1px solid @border;
  outline: none; padding: 4px; selection-background-color: @hovered; selection-color: @text; }
QComboBox QAbstractItemView::item { min-height: @item; border-radius: 6px; padding: 0 6px; }
QComboBox QAbstractItemView::item:hover, QComboBox QAbstractItemView::item:selected {
  background: @hovered; color: @text; }
QTableView { background: @background; color: @text; border: none; outline: none; }
QTableView::item { border-bottom: 1px solid @border; padding: 0 @gap; }
QHeaderView { background: @surface; border: none; }
QHeaderView::section { background: @surface; color: @text; border: none;
  border-bottom: 1px solid @border; padding: @half @gap; font-weight: 600; }
QScrollBar:vertical { background: transparent; width: 10px; }
QScrollBar::handle:vertical { background: @border; border-radius: 4px; margin: 1px;
  min-height: 24px; }
QScrollBar::add-line, QScrollBar::sub-line { height: 0; }
QToolTip { background: @surface; color: @text; border: 1px solid @border; }
)");
  const auto px = [this](const double rems) {
    return QStringLiteral("%1px").arg(std::lround(rems * rem));
  };
  // Mixed here: Qt draws a translucent background over whatever the native style left there.
  const auto over = hover();
  const auto mix = [&over](const int base, const int top) {
    return base + (top - base) * over.alpha() / 255;
  };
  const QColor hovered(mix(surface.red(), over.red()), mix(surface.green(), over.green()),
                       mix(surface.blue(), over.blue()));
  const std::pair<const char*, QString> values[] = {
      {"@onAccent", css(onAccent)}, {"@accent", css(accent)},   {"@background", css(background)},
      {"@surface", css(surface)},   {"@hovered", css(hovered)}, {"@border", css(border)},
      {"@text", css(text)},         {"@radius", px(0.5)},       {"@gap", px(0.75)},
      {"@half", px(0.6)},           {"@control", px(2.0)},      {"@item", px(2.0)},
  };
  for (const auto& [name, value] : values) {
    sheet.replace(QLatin1String(name), value);
  }
  return sheet;
}

}  // namespace mini

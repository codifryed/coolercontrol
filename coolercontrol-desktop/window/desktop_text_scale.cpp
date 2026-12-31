// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "desktop_text_scale.h"

#include <QEvent>
#include <QFont>
#include <QGuiApplication>
#include <QScreen>
#include <QWidget>
#include <cmath>

#include "portal_settings.h"

namespace desktop_text_scale {

namespace {

constexpr auto GNOME_INTERFACE_NS = "org.gnome.desktop.interface";
constexpr double POINTS_PER_INCH = 72.0;
constexpr double CSS_DPI = 96.0;
constexpr int WEBENGINE_DEFAULT_FONT_PX = 16;
// style.css sets the root to 87.5% of WebEngine's default, so 16px renders 14px.
constexpr double UI_ROOT_RATIO = 0.875;
// The quantized GTK factor lands the GTK font on a whole point (Omarchy picks
// 15pt/11pt for 16px), so a folded Qt font is within rounding of the product.
constexpr double FOLDED_TOLERANCE_PX = 0.5 * CSS_DPI / POINTS_PER_INCH;

/*
  Qt's generic Unix theme answers with this font when no platform theme is
  loaded (qgenericunixthemes.cpp). It says nothing about the desktop, so the UI
  keeps its own size rather than shrinking to 12px.
*/
bool isQtFallbackFont(const Inputs& inputs) {
  return inputs.qtFontFamily == QLatin1String("Sans Serif") && inputs.qtFontPointSize == 9.0;
}

std::optional<double> qtFontPx(const Inputs& inputs) {
  if (isQtFallbackFont(inputs)) {
    return std::nullopt;
  }
  if (inputs.qtFontPointSize > 0.0 && inputs.logicalDpi > 0.0) {
    return inputs.qtFontPointSize * inputs.logicalDpi / POINTS_PER_INCH;
  }
  if (inputs.qtFontPixelSize > 0) {
    return inputs.qtFontPixelSize;
  }
  return std::nullopt;
}

/* A Pango description ends in its size: "Adwaita Sans 11". */
std::optional<double> parsePangoPointSize(const QString& description) {
  const auto size = description.section(QLatin1Char(' '), -1);
  auto ok = false;
  const auto points = size.toDouble(&ok);
  if (!ok || points <= 0.0) {
    return std::nullopt;
  }
  return points;
}

std::optional<double> readTextScalingFactor() {
  const auto value = portal_settings::read(QLatin1String(GNOME_INTERFACE_NS),
                                           QStringLiteral("text-scaling-factor"));
  auto ok = false;
  const auto factor = value.toDouble(&ok);
  if (!ok) {
    return std::nullopt;
  }
  return factor;
}

std::optional<double> readGtkFontPointSize() {
  const auto value =
      portal_settings::read(QLatin1String(GNOME_INTERFACE_NS), QStringLiteral("font-name"));
  if (!value.isValid()) {
    return std::nullopt;
  }
  return parsePangoPointSize(value.toString());
}

}  // namespace

Scale compute(const Inputs& inputs) {
  const auto desktopPx = qtFontPx(inputs);
  const auto defaultFontSizePx = desktopPx.has_value()
                                     ? static_cast<int>(std::lround(*desktopPx / UI_ROOT_RATIO))
                                     : WEBENGINE_DEFAULT_FONT_PX;

  const auto factor = inputs.textScalingFactor.value_or(1.0);
  if (!std::isfinite(factor) || factor <= 0.0) {
    return {defaultFontSizePx, 1.0};
  }
  // A Qt theme that already carries the factor in its font has priority. Zooming
  // as well would scale the text twice.
  if (desktopPx.has_value() && inputs.gtkFontPointSize.has_value()) {
    const auto scaledGtkPx = *inputs.gtkFontPointSize * CSS_DPI / POINTS_PER_INCH * factor;
    if (std::abs(*desktopPx - scaledGtkPx) <= FOLDED_TOLERANCE_PX) {
      return {defaultFontSizePx, 1.0};
    }
  }
  return {defaultFontSizePx, factor};
}

Scale read() {
  const auto font = QGuiApplication::font();
  const auto* screen = QGuiApplication::primaryScreen();
  // GNOME on X11 hands the factor to Qt through Xft.dpi, which Qt already applies
  // as the device pixel ratio (120 gives 1.25), so zooming too would scale twice.
  // X11 is left to that and to the UI zoom setting.
  const auto onX11 = QGuiApplication::platformName() == QLatin1String("xcb");
  return compute({
      font.family(),
      font.pointSizeF(),
      font.pixelSize(),
      screen != nullptr ? screen->logicalDotsPerInchY() : CSS_DPI,
      readGtkFontPointSize(),
      onX11 ? std::optional<double>() : readTextScalingFactor(),
  });
}

Watcher::Watcher(QWidget* window) : QObject(window) {
  window->installEventFilter(this);
  portal_settings::connectChanged(this,
                                  SLOT(onPortalSettingChanged(QString, QString, QDBusVariant)));
}

bool Watcher::eventFilter(QObject* watched, QEvent* event) {
  if (watched == parent() && event->type() == QEvent::ApplicationFontChange) {
    emit changed();
  }
  return QObject::eventFilter(watched, event);
}

void Watcher::onPortalSettingChanged(const QString& nameSpace, const QString& key,
                                     const QDBusVariant& value) {
  Q_UNUSED(value)
  if (nameSpace == QLatin1String(GNOME_INTERFACE_NS) &&
      (key == QLatin1String("text-scaling-factor") || key == QLatin1String("font-name"))) {
    emit changed();
  }
}

}  // namespace desktop_text_scale

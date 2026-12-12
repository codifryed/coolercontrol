// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef DESKTOP_TEXT_SCALE_H
#define DESKTOP_TEXT_SCALE_H

#include <QDBusVariant>
#include <QObject>
#include <QString>
#include <optional>

class QWidget;

/*
  QtWebEngine follows neither way a desktop publishes its text size, so the page
  is told here. KDE and Qt platform themes hand Qt an app font, which sets the
  page's base text size. GNOME and Omarchy publish text-scaling-factor, which on
  Wayland zooms the whole page the way Chromium's GTK integration does in Electron.
*/
namespace desktop_text_scale {

struct Inputs {
  QString qtFontFamily;
  // Negative when the font is sized in pixels.
  double qtFontPointSize;
  int qtFontPixelSize;
  double logicalDpi;
  std::optional<double> gtkFontPointSize;
  std::optional<double> textScalingFactor;
};

struct Scale {
  int defaultFontSizePx;
  // Applied on top of the zoom the user picks in the UI.
  double zoomFactor;

  bool operator==(const Scale& other) const {
    return defaultFontSizePx == other.defaultFontSizePx && zoomFactor == other.zoomFactor;
  }
  bool operator!=(const Scale& other) const { return !(*this == other); }
};

Scale compute(const Inputs& inputs);

Scale read();

/*
  QApplication sends ApplicationFontChange to every widget when a platform theme
  changes the app font (kdeglobals, qtengine's config), so watching one window
  avoids filtering every event in the app.
*/
class Watcher final : public QObject {
  Q_OBJECT

 public:
  explicit Watcher(QWidget* window);

  bool eventFilter(QObject* watched, QEvent* event) override;

 signals:
  void changed();

 private slots:
  void onPortalSettingChanged(const QString& nameSpace, const QString& key,
                              const QDBusVariant& value);
};

}  // namespace desktop_text_scale

#endif  // DESKTOP_TEXT_SCALE_H

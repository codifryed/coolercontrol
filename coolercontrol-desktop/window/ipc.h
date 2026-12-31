// SPDX-FileCopyrightText: 2025 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef IPC_H
#define IPC_H

#include <QSettings>

#include "main_window.h"

class MainWindow;

// Published over the QWebChannel as "ipc": member names are the UI's API.
class IPC final : public QObject {
  Q_OBJECT

 public:
  explicit IPC(QObject* parent = nullptr);

  Q_INVOKABLE [[nodiscard]] bool getStartInTray() const;

  Q_INVOKABLE [[nodiscard]] int getStartupDelay() const;

  Q_INVOKABLE [[nodiscard]] bool getCloseToTray() const;

  Q_INVOKABLE [[nodiscard]] bool getIsFullScreen() const;

  Q_INVOKABLE [[nodiscard]] double getZoomFactor() const;

  Q_INVOKABLE [[nodiscard]] QByteArray getWindowGeometry() const;

  Q_INVOKABLE [[nodiscard]] QString filePathDialog(const QString& title) const;

  Q_INVOKABLE [[nodiscard]] QString directoryPathDialog(const QString& title) const;

  // Empty when the desktop exposes no colors. Pulled once on load; later changes arrive
  // through systemPaletteChanged.
  Q_INVOKABLE [[nodiscard]] QString getSystemPalette() const;

  // The desktop text scale zoom applied on top of getZoomFactor(), 1.0 when none.
  // Later changes arrive through desktopZoomFactorChanged.
  Q_INVOKABLE [[nodiscard]] double getDesktopZoomFactor() const;

  // Whether the user chose the Mini Monitor over this window. The tray keeps the choice,
  // so there is none without it.
  // Later changes arrive through useMiniMonitorChanged.
  Q_INVOKABLE [[nodiscard]] QVariant getUseMiniMonitor() const;

 public slots:
  void setStartInTray(bool startInTray) const;

  void setStartupDelay(int startupDelay) const;

  void setCloseToTray(bool closeToTray) const;

  void setZoomFactor(double zoomFactor) const;

  void setFullScreen(bool fullScreen) const;

  void setModes(const QString& modesJson) const;

  void saveWindowGeometry(const QByteArray& geometry) const;

  void acknowledgeDaemonIssues() const;

  void setAlertsActive(bool active) const;

  // JSON map of the strings the desktop programs render themselves, in the UI's active
  // locale. Cached, because they are also needed while no UI is loaded.
  void setTranslations(const QString& translationsJson) const;

  // Identity and label of the sensors pinned in the UI. Values are not sent: the tray
  // fetches them when its menu opens, with or without this window.
  void setPinnedSensors(const QString& sensorsJson) const;

  void setUseMiniMonitor(bool useMiniMonitor) const;

  void forceQuit() const;

  void forceRefresh() const;

  void syncSettings() const;

  void loadFinished() const { emit webLoadFinished(); }

  void forceShow() const { emit forceWindowShow(); }

 signals:
  void sendText(const QString& text);

  void webLoadFinished() const;

  void forceWindowShow() const;

  void fullScreenToggled(bool fullScreen) const;

  void systemPaletteChanged(const QString& paletteJson) const;

  void desktopZoomFactorChanged(double zoomFactor) const;

  void useMiniMonitorChanged(bool useMiniMonitor) const;

  // Only for the answer to the close prompt. Echoing the page's own saves could undo a
  // newer change there.
  void closeToTrayChanged(bool closeToTray) const;

 private:
  QSettings* m_settings;
  MainWindow* m_mainWindow;
};

#endif  // IPC_H

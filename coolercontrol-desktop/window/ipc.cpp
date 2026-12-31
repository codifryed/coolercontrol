// SPDX-FileCopyrightText: 2025 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "ipc.h"

#include <QFileDialog>

#include "constants.h"
#include "main_window.h"

IPC::IPC(QObject* parent)
    : QObject(parent),
      m_settings(new QSettings(this)),
      m_mainWindow(qobject_cast<MainWindow*>(parent)) {
  // Queued so each slot runs after the page's QWebChannel call returns; direct calls from
  // inside it led to recursive calls.
  connect(m_mainWindow, &MainWindow::setZoomFactorSignal, m_mainWindow, &MainWindow::setZoomFactor,
          Qt::QueuedConnection);
  connect(m_mainWindow, &MainWindow::setFullScreenSignal, m_mainWindow, &MainWindow::setFullScreen,
          Qt::QueuedConnection);
  connect(m_mainWindow, &MainWindow::tellTraySignal, m_mainWindow, &MainWindow::tellTray,
          Qt::QueuedConnection);
  connect(m_mainWindow, &MainWindow::setTranslationsSignal, m_mainWindow,
          &MainWindow::setTranslations, Qt::QueuedConnection);
  connect(m_mainWindow, &MainWindow::setPinnedSensorsSignal, m_mainWindow,
          &MainWindow::setPinnedSensors, Qt::QueuedConnection);
  connect(m_mainWindow, &MainWindow::forceQuitSignal, m_mainWindow, &MainWindow::forceQuit,
          Qt::QueuedConnection);
  connect(m_mainWindow, &MainWindow::forceRefreshSignal, m_mainWindow, &MainWindow::forceRefresh,
          Qt::QueuedConnection);
}

bool IPC::getStartInTray() const {
  return m_settings->value(SETTING_START_IN_TRAY.data(), false).toBool();
}

int IPC::getStartupDelay() const {
  return m_settings->value(SETTING_STARTUP_DELAY.data(), 0).toInt();
}

bool IPC::getCloseToTray() const {
  return m_settings->value(SETTING_CLOSE_TO_TRAY.data(), false).toBool();
}

bool IPC::getIsFullScreen() const { return m_mainWindow->isFullScreen(); }

double IPC::getZoomFactor() const {
  return m_settings->value(SETTING_ZOOM_FACTOR.data(), 1.0).toDouble();
}

QByteArray IPC::getWindowGeometry() const {
  return m_settings->value(SETTING_WINDOW_GEOMETRY.data(), 0).toByteArray();
}

QString IPC::filePathDialog(const QString& title) const {
  return QFileDialog::getOpenFileName(m_mainWindow, title, QDir::homePath());
}

QString IPC::directoryPathDialog(const QString& title) const {
  return QFileDialog::getExistingDirectory(m_mainWindow, title, QDir::homePath(),
                                           QFileDialog::ShowDirsOnly);
}

QString IPC::getSystemPalette() const { return m_mainWindow->systemPaletteJson(); }

double IPC::getDesktopZoomFactor() const { return m_mainWindow->desktopZoomFactor(); }

QVariant IPC::getUseMiniMonitor() const { return m_mainWindow->useMiniMonitor(); }

void IPC::setStartInTray(const bool startInTray) const {
  m_settings->setValue(SETTING_START_IN_TRAY.data(), startInTray);
}

void IPC::setStartupDelay(const int startupDelay) const {
  m_settings->setValue(SETTING_STARTUP_DELAY.data(), startupDelay);
}

void IPC::setCloseToTray(const bool closeToTray) const {
  // The UI sends every setting on each save.
  if (closeToTray == getCloseToTray()) {
    return;
  }
  m_settings->setValue(SETTING_CLOSE_TO_TRAY.data(), closeToTray);
  m_settings->sync();  // the tray reads the file, to know what closing the Mini Monitor means
  emit m_mainWindow->tellTraySignal(QStringLiteral("settings-changed"));
}

void IPC::setZoomFactor(const double zoomFactor) const {
  m_settings->setValue(SETTING_ZOOM_FACTOR.data(), zoomFactor);
  emit m_mainWindow->setZoomFactorSignal(zoomFactor);
}

void IPC::setModes(const QString& /*modesJson*/) const {
  emit m_mainWindow->tellTraySignal(QStringLiteral("modes-changed"));
}

void IPC::setFullScreen(const bool fullScreen) const {
  emit m_mainWindow->setFullScreenSignal(fullScreen);
}

void IPC::saveWindowGeometry(const QByteArray& geometry) const {
  m_settings->setValue(SETTING_WINDOW_GEOMETRY.data(), geometry);
}

void IPC::acknowledgeDaemonIssues() const {
  emit m_mainWindow->tellTraySignal(QStringLiteral("issues-acknowledged"));
}

void IPC::setAlertsActive(const bool active) const {
  emit m_mainWindow->tellTraySignal(active ? QStringLiteral("alerts-active true")
                                           : QStringLiteral("alerts-active false"));
}

void IPC::setTranslations(const QString& translationsJson) const {
  emit m_mainWindow->setTranslationsSignal(translationsJson);
}

void IPC::setPinnedSensors(const QString& sensorsJson) const {
  emit m_mainWindow->setPinnedSensorsSignal(sensorsJson);
}

void IPC::setUseMiniMonitor(const bool useMiniMonitor) const {
  emit m_mainWindow->tellTraySignal(useMiniMonitor ? QStringLiteral("use-mini true")
                                                   : QStringLiteral("use-mini false"));
}

void IPC::syncSettings() const { m_settings->sync(); }

void IPC::forceQuit() const { emit m_mainWindow->forceQuitSignal(); }

void IPC::forceRefresh() const { emit m_mainWindow->forceRefreshSignal(); }

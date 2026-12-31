// SPDX-FileCopyrightText: 2025 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef MAINWINDOW_H
#define MAINWINDOW_H

#include <QCloseEvent>
#include <QMainWindow>
#include <QNetworkAccessManager>
#include <QSslCertificate>
#include <QWebChannel>
#include <QWebEngineCertificateError>
#include <QWebEngineProfile>
#include <QWebEngineView>

#include "address_wizard.h"
#include "connections.h"
#include "desktop_text_scale.h"
#include "ipc.h"
#include "origin_filter.h"
#include "tray_link.h"

class IPC;

class MainWindow final : public QMainWindow {
  Q_OBJECT

 public:
  explicit MainWindow(TrayLink* link, QWidget* parent = nullptr);

  // For a start without the tray, which otherwise says what to show.
  void openStandalone();

  void setQuitWhenHidden(bool enabled);

  static void delay(int millisecondsWait);

 public slots:
  // Ends the tray too.
  void forceQuit();

  void forceRefresh() const;

  void tryDaemonConnection();

  void setZoomFactor(double zoomFactor);

  // The window state is the one fullscreen truth.
  void setFullScreen(bool fullScreen);

  void tellTray(const QString& message) const;

  void setTranslations(const QString& translationsJson) const;

  void setPinnedSensors(const QString& sensorsJson) const;

 signals:
  void forceQuitSignal();

  void forceRefreshSignal();

  void setZoomFactorSignal(double zoomFactor) const;

  void setFullScreenSignal(bool fullScreen) const;

  void tellTraySignal(const QString& message) const;

  void setTranslationsSignal(const QString& translationsJson) const;

  void setPinnedSensorsSignal(const QString& sensorsJson) const;

 protected:
  void closeEvent(QCloseEvent* event) override;

  void hideEvent(QHideEvent* event) override;

  void showEvent(QShowEvent* event) override;

 private:
  TrayLink* m_link;
  QWebEngineView* m_view;
  QWebEngineProfile* m_profile;
  QWebEnginePage* m_page;
  QWebChannel* m_channel;
  IPC* m_ipc;

 public:
  [[nodiscard]] QString systemPaletteJson() const { return m_systemPaletteJson; }

  [[nodiscard]] QVariant useMiniMonitor() const;

  [[nodiscard]] double desktopZoomFactor() const { return m_desktopTextScale.zoomFactor; }

 private:
  double m_userZoomFactor{1.0};
  // No read yields a 0px font, so the first refresh always applies.
  desktop_text_scale::Scale m_desktopTextScale{0, 1.0};
  // Last palette pushed to the UI, kept so a repeat read does not re-emit.
  QString m_systemPaletteJson;
  QWizard* m_wizard;
  IntroPage* m_introPage;
  AddressPage* m_addressPage;
  // Cleared on a good connection so a hand-opened dialog never blames a problem that is
  // already over.
  mutable QString m_lastConnectionError;
  QNetworkAccessManager* m_manager;
  OriginFilter* m_originFilter;
  QTimer* m_retryTimer;
  // Delays the end, so a quick hide/show toggle never pays a new start.
  QTimer* m_quitTimer;
  QTimer* m_uiBridgeTimer;
  bool m_quitWhenHidden{true};
  bool m_useMiniMonitor{false};
  // Set when the daemon came back while the window was hidden.
  bool m_reloadOnShow{false};
  bool m_loadRequested{false};
  // The page to open once the UI can.
  QString m_startRoute;
  mutable bool m_forceQuit{false};
  mutable bool m_startup{true};
  mutable bool m_webLoadFinished{false};
  mutable bool m_loginWindowShown{false};
  mutable bool m_uiLoadingStopped{false};
  mutable bool m_uiBridgeWarned{false};
  // The retry timer fires every two seconds while the request allows eight.
  mutable bool m_healthProbeInFlight{false};
  int m_uiLoadRetryCount{0};
  static constexpr int MAX_UI_LOAD_RETRIES = 3;

  // Bearer token this app owns, which the tray uses.
  // Empty until provisioned from a valid session; cleared on 401.
  mutable QByteArray m_accessToken{QByteArray()};

  void initWizard();

  void initWebUI();

  void handleTrayMessage(const QString& command, const QString& argument);

  // Ends this process only.
  void quitWindow();

  void quitHidden();

  void showWindow();

  void hideToTray();

  void openPage(const QString& route);

  void loadDaemonPage();

  // Makes the tray read the settings again.
  void notifySettingsChanged() const;

  static QUrl getDaemonUrl(bool forceHttp = false);

  static QUrl getEndpointUrl(const QString& endpoint, bool forceHttp = false);

  void applyAuth(QNetworkRequest& request) const;

  void loadAccessToken() const;

  void provisionAccessToken() const;

  void clearAccessToken() const;

  void deleteAccessToken(const QString& tokenId) const;

  void refreshSystemPalette();

  void refreshDesktopTextScale();

  void applyZoomFactor() const;

  // Switches only when the connection addresses a different daemon than the live one.
  void applyDaemonConnection(const connections::Connection& connection);

  void resetPerDaemonState();

  void displayAddressWizard() const;

  // Confirms the configured address answers as a CoolerControl daemon, then loads it.
  // Guards the two places an unverified address can first be rendered: startup, and
  // applying a new address from the wizard.
  void loadVerifiedDaemonUi();

  void refuseDaemonCertificate(const QString& reason);

  static QString describeReplyError(const QNetworkReply* reply);

  // `silent` suppresses the trust-on-first-use prompt for background requests, which
  // must not pop dialogs; those simply fail until a page load establishes the pin.
  bool confirmCertificate(const QString& host, int port, const QSslCertificate& leaf, bool silent);

  void applyTlsPolicy(QNetworkReply* reply) const;

  QString daemonSettingsKey() const;

  // Asks on every close until an answer is remembered, correcting the belief that closing
  // the window stops cooling control. Returns true to carry on quitting, false if the user
  // chose the tray.
  bool offerCloseToTray() const;

  void checkUiBridge() const;

  void showVersionMismatchDialog(const QString& daemonVersion);
};
#endif  // MAINWINDOW_H

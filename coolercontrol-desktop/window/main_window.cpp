// SPDX-FileCopyrightText: 2025 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "main_window.h"

#include <QtWebEngineCore/qtwebenginecoreglobal.h>

#include <QApplication>
#include <QCheckBox>
#include <QDebug>
#include <QDesktopServices>
#include <QDir>
#include <QFile>
#include <QFileDialog>
#include <QJsonDocument>
#include <QJsonObject>
#include <QMessageBox>
#include <QNetworkCookieJar>
#include <QNetworkReply>
#include <QRegularExpression>
#include <QSettings>
#include <QShortcut>
#include <QStringBuilder>
#include <QTimer>
#include <QVersionNumber>
#include <QWebEngineCookieStore>
#include <QWebEngineDownloadRequest>
#include <QWebEngineFullScreenRequest>
#include <QWebEngineNewWindowRequest>
#include <QWebEngineSettings>
#include <QWebEngineView>
#include <QWizardPage>
#include <memory>
#include <utility>

#include "connections.h"
#include "constants.h"
#include "origin_filter.h"
#include "show_window.h"
#include "system_palette.h"
#include "tls_trust.h"
#include "translations.h"

QString accessTokenKey(const QString& daemonKey) {
  return QString(SETTING_GROUP_ACCESS_TOKENS.data()) % "/" % daemonKey;
}

QString accessTokenIdKey(const QString& daemonKey) {
  return QString(SETTING_GROUP_ACCESS_TOKEN_IDS.data()) % "/" % daemonKey;
}

/*
  Qt has no API for the settings file's mode, and QSettings creates it 0644. It preserves
  the mode across later atomic rewrites (verified on Qt 6.11); this runs on each
  credential write so a recreated file cannot silently regress. The file holds the
  session cookie and the access token, which does not expire and carries write access.
*/
void restrictSettingsFilePermissions(const QSettings& settings) {
  if (!QFile::setPermissions(settings.fileName(),
                             QFileDevice::ReadOwner | QFileDevice::WriteOwner)) {
    qWarning() << "Could not restrict permissions on" << settings.fileName();
  }
}

class PersistentCookieJar final : public QNetworkCookieJar {
 public:
  explicit PersistentCookieJar(QObject* parent = nullptr) : QNetworkCookieJar(parent) { load(); }

  bool insertCookie(const QNetworkCookie& cookie) override {
    if (QNetworkCookieJar::insertCookie(cookie)) {
      save();
      return true;
    }
    return false;
  }

  bool deleteCookie(const QNetworkCookie& cookie) override {
    if (QNetworkCookieJar::deleteCookie(cookie)) {
      save();
      return true;
    }
    return false;
  }

 private:
  void save() const {
    QSettings settings;
    QByteArray cookieData;
    for (const auto& cookie : allCookies()) {
      cookieData.append(cookie.toRawForm());
      cookieData.append("\n");
    }
    settings.setValue("networkCookies", cookieData);
    settings.sync();
    restrictSettingsFilePermissions(settings);
  }

  void load() {
    const QSettings settings;
    const auto cookieData = settings.value("networkCookies").toByteArray();
    if (cookieData.isEmpty()) return;
    const auto cookies = QNetworkCookie::parseCookies(cookieData);
    for (const auto& cookie : cookies) {
      QNetworkCookieJar::insertCookie(cookie);
    }
    qDebug() << "Loaded" << cookies.size() << "persisted cookies for QNetworkAccessManager";
  }
};

MainWindow::MainWindow(TrayLink* link, QWidget* parent)
    : QMainWindow(parent),
      m_link(link),
      m_view(new QWebEngineView(parent)),
      m_profile(new QWebEngineProfile(WEBENGINE_PROFILE_NAME.c_str(), m_view)),
      m_page(new QWebEnginePage(m_profile)),
      m_channel(new QWebChannel(m_page)),
      m_ipc(new IPC(this)),
      m_wizard(new QWizard(parent)),
      m_introPage(new IntroPage(m_wizard)),
      m_addressPage(new AddressPage(m_wizard)),
      m_manager(new QNetworkAccessManager(parent)),
      m_originFilter(new OriginFilter(this)),
      m_retryTimer(new QTimer(parent)),
      m_quitTimer(new QTimer(parent)),
      m_uiBridgeTimer(new QTimer(parent)) {
  setCentralWidget(m_view);
  m_profile->settings()->setAttribute(QWebEngineSettings::Accelerated2dCanvasEnabled, true);
  m_profile->settings()->setAttribute(QWebEngineSettings::FullScreenSupportEnabled, true);
  m_profile->settings()->setAttribute(QWebEngineSettings::ScreenCaptureEnabled, false);
  m_profile->settings()->setAttribute(QWebEngineSettings::PluginsEnabled, false);
  m_profile->settings()->setAttribute(QWebEngineSettings::JavascriptCanAccessClipboard, true);
  m_profile->settings()->setAttribute(QWebEngineSettings::PdfViewerEnabled, false);
  m_profile->settings()->setAttribute(QWebEngineSettings::LocalStorageEnabled, true);
  m_profile->setPersistentCookiesPolicy(
      QWebEngineProfile::PersistentCookiesPolicy::ForcePersistentCookies);
  connect(m_profile, &QWebEngineProfile::downloadRequested,
          [this](QWebEngineDownloadRequest* download) {
            Q_ASSERT(download && download->state() == QWebEngineDownloadRequest::DownloadRequested);
            if (download->isSavePageDownload()) {
              qInfo() << "Saving web pages is disabled.";
              return;
            }
            const QString path = QFileDialog::getSaveFileName(
                this, tr("Save as"),
                QDir(download->downloadDirectory()).filePath(download->downloadFileName()));
            if (path.isEmpty()) return;

            download->setDownloadDirectory(QFileInfo(path).path());
            download->setDownloadFileName(QFileInfo(path).fileName());
            download->accept();
          });
  m_channel->registerObject("ipc", m_ipc);
  m_page->setWebChannel(m_channel);
  // Read once up front so the first page load can pull it, then follow changes.
  refreshSystemPalette();
  const auto paletteWatcher = new system_palette::Watcher(this);
  connect(paletteWatcher, &system_palette::Watcher::changed, this,
          &MainWindow::refreshSystemPalette);
  refreshDesktopTextScale();
  const auto textScaleWatcher = new desktop_text_scale::Watcher(this);
  connect(textScaleWatcher, &desktop_text_scale::Watcher::changed, this,
          &MainWindow::refreshDesktopTextScale);
  // Web links only: any other scheme would be handed to whatever local handler is
  // registered for it.
  connect(m_page, &QWebEnginePage::newWindowRequested,
          [](QWebEngineNewWindowRequest const& request) {
            const QUrl url = request.requestedUrl();
            const QString scheme = url.scheme();
            if (scheme != QLatin1String("http") && scheme != QLatin1String("https")) {
              qWarning() << "Blocked a new window for a non-web link:" << url.toDisplayString();
              return;
            }
            QDesktopServices::openUrl(url);
          });
  connect(m_page, &QWebEnginePage::fullScreenRequested,
          [this](QWebEngineFullScreenRequest request) {
            // Follow toggleOn() rather than flipping the window: the page and F11 track
            // fullscreen separately, so a flip inverts the window once they disagree.
            qDebug() << "FullScreen request: " << request.toggleOn();
            request.accept();
            setFullScreen(request.toggleOn());
          });
  // Confine the engine to the configured daemon before anything is loaded.
  m_originFilter->setDaemonUrl(getDaemonUrl());
  m_profile->setUrlRequestInterceptor(m_originFilter);
  m_view->setPage(m_page);
  // Creates the web view's render widget. Added to a visible window, it makes Qt replace that
  // window, and the launcher's focus token is lost with the old one.
  m_page->runJavaScript(QString());
  m_manager->setCookieJar(new PersistentCookieJar(m_manager));
  const auto cookieStore = m_profile->cookieStore();
  connect(cookieStore, &QWebEngineCookieStore::cookieAdded,
          [this](const QNetworkCookie& cookie) { m_manager->cookieJar()->insertCookie(cookie); });
  connect(cookieStore, &QWebEngineCookieStore::cookieRemoved,
          [this](const QNetworkCookie& cookie) { m_manager->cookieJar()->deleteCookie(cookie); });
  cookieStore->loadAllCookies();
  loadAccessToken();

  m_retryTimer->setInterval(DEFAULT_CONNECTION_RETRY_INTERVAL_MS);
  connect(m_retryTimer, &QTimer::timeout, this, &MainWindow::tryDaemonConnection);
  m_quitTimer->setSingleShot(true);
  m_quitTimer->setInterval(HIDDEN_QUIT_DELAY_MS);
  connect(m_quitTimer, &QTimer::timeout, this, &MainWindow::quitHidden);
  m_uiBridgeTimer->setSingleShot(true);
  m_uiBridgeTimer->setInterval(UI_BRIDGE_CHECK_DELAY_MS);
  connect(m_uiBridgeTimer, &QTimer::timeout, this, &MainWindow::checkUiBridge);
  connect(m_ipc, &IPC::forceWindowShow, this, [this]() {
    // The UI asks for this when password input is required.
    showWindow();
    qInfo() << "Force UI Window to show.";
  });

  connect(m_ipc, &IPC::webLoadFinished, this, [this]() {
    m_webLoadFinished = true;
    // Asked for while the page was loading already.
    if (!m_startRoute.isEmpty()) {
      openPage(std::exchange(m_startRoute, {}));
    }
  });
  connect(m_link, &TrayLink::received, this, &MainWindow::handleTrayMessage);
  connect(m_link, &TrayLink::closed, this, [this]() {
    qInfo() << "The tray has ended, and the window with it.";
    quitWindow();
  });

  resize(1600, 900);
  restoreGeometry(m_ipc->getWindowGeometry());
  setZoomFactor(m_ipc->getZoomFactor());
  initWizard();
  initWebUI();

  const auto fullscreenKeyToggle = new QShortcut(this);
  fullscreenKeyToggle->setKey(Qt::Key_F11);
  connect(fullscreenKeyToggle, &QShortcut::activated, [this]() {
    qDebug() << "FullScreen Key Triggered";
    setFullScreen(!isFullScreen());
  });
}

void MainWindow::setFullScreen(const bool fullScreen) {
  setWindowState(fullScreen ? windowState() | Qt::WindowFullScreen
                            : windowState() & ~Qt::WindowFullScreen);
  emit m_ipc->fullScreenToggled(isFullScreen());
}

void MainWindow::initWizard() {
  m_wizard->setWindowTitle(uiString("wizard.windowTitle", tr("Daemon Connection Error")));
  m_wizard->setOption(QWizard::IndependentPages, true);
  m_wizard->setButtonText(QWizard::WizardButton::FinishButton,
                          uiString("wizard.apply", tr("&Apply")));
  m_wizard->setOption(QWizard::CancelButtonOnLeft, true);
  m_wizard->setButtonText(QWizard::CustomButton1, uiString("wizard.retry", tr("&Retry")));
  m_wizard->setOption(QWizard::HaveCustomButton1, true);
  m_wizard->setButtonText(QWizard::HelpButton, uiString("wizard.quitApp", tr("&Quit App")));
  m_wizard->setOption(QWizard::HaveHelpButton, true);
  m_wizard->addPage(m_introPage);
  m_wizard->addPage(m_addressPage);
  m_wizard->setMinimumSize(640, 480);
  connect(m_wizard, &QWizard::helpRequested, this, &MainWindow::forceQuit, Qt::QueuedConnection);
  connect(m_wizard, &QWizard::customButtonClicked, [this](const int which) {
    if (which == 6) {  // Retry CustomButton1
      delay(500);
      m_uiLoadingStopped = false;
      loadVerifiedDaemonUi();
      m_wizard->hide();
    }
  });
  connect(m_wizard, &QDialog::accepted,
          [this]() { applyDaemonConnection(m_addressPage->commit()); });
  // Removing an entry never reaches applyDaemonConnection, so the tray is told on the way out
  // whatever the user did in there.
  connect(m_wizard, &QDialog::finished, this, &MainWindow::notifySettingsChanged);
}

void MainWindow::initWebUI() {
  connect(m_page, &QWebEnginePage::certificateError, this,
          [this](const QWebEngineCertificateError& error) {
            const auto chain = error.certificateChain();
            const auto host = error.url().host();
            const auto port = error.url().port(DEFAULT_DAEMON_PORT);
            const auto leaf = chain.isEmpty() ? QSslCertificate() : chain.first();
            qDebug() << "Certificate error from" << error.url().toDisplayString() << ":"
                     << error.description();
            // A page load is the one moment a prompt makes sense, so this is where trust
            // on first use is established. Every other request consults the pin it leaves
            // behind rather than asking again.
            if (confirmCertificate(host, port, leaf, false)) {
              auto accepted = error;
              accepted.acceptCertificate();
            } else {
              auto rejected = error;
              rejected.rejectCertificate();
            }
          });
  connect(m_view, &QWebEngineView::loadFinished, [this](const bool pageLoadedSuccessfully) {
    // Only a loaded daemon UI is checked: an error or blank page would warn falsely.
    m_uiBridgeTimer->stop();
    if (!pageLoadedSuccessfully) {
      if (m_uiLoadRetryCount < MAX_UI_LOAD_RETRIES) {
        m_uiLoadRetryCount++;
        qDebug() << "UI load failed, retrying..." << m_uiLoadRetryCount << "/"
                 << MAX_UI_LOAD_RETRIES;
        QTimer::singleShot(1500, this, &MainWindow::loadDaemonPage);
        return;
      }
      m_uiLoadingStopped = true;
      m_uiLoadRetryCount = 0;
      displayAddressWizard();
    } else {
      // Blanking the page is deliberate, and that load reports success. Treating it as a
      // loaded UI would clear the stop flag a refused certificate just set and restart the
      // retry timer, leaving m_startup set and closeEvent ignoring every close.
      if (m_view->url().toString() == QStringLiteral("about:blank")) {
        return;
      }
      m_uiLoadingStopped = false;
      m_uiLoadRetryCount = 0;
      qInfo() << "Successfully loaded UI at: " << getDaemonUrl().url();
      m_uiBridgeTimer->start();
      if (m_startup) {  // don't do this for Wizard retries
        m_retryTimer->start();
      }
    }
  });
}

/*
  A page loaded earlier keeps its own connections, and the web engine remembers the
  exception it was already granted, so leaving it on screen would let it carry on talking
  to a daemon the user just declined. Only trust refusals do this: a daemon that is merely
  unreachable should keep its page and reconnect.
*/
void MainWindow::refuseDaemonCertificate(const QString& reason) {
  m_lastConnectionError = reason;
  m_uiLoadRetryCount = 0;
  m_uiLoadingStopped = true;
  m_view->load(QUrl(QStringLiteral("about:blank")));
  displayAddressWizard();
}

/*
  The address is user-configurable, so without this a typo can point an embedded browser
  at an arbitrary site. /handshake is unauthenticated, so the check works before login.

  This proves "responds like a daemon", not "is trustworthy": any server can return that
  JSON. It is a guard against misconfiguration; TLS pinning is what guards against an
  attacker.
*/
void MainWindow::loadVerifiedDaemonUi() {
  m_loadRequested = true;
  /*
    Force a fresh handshake. Qt pools connections, and a pooled one is reused without
    renegotiating, so QNetworkReply::sslErrors never fires again for the life of that
    connection. Measured: request 1 ignoring errors succeeds, request 2 refusing them
    still succeeds because the policy is never asked, and only after clearing the cache
    does it get consulted. Without this, turning certificate validation on has no effect
    until the app is restarted.
  */
  m_manager->clearConnectionCache();
  QNetworkRequest handshakeRequest;
  handshakeRequest.setTransferTimeout(DEFAULT_CONNECTION_TIMEOUT_MS);
  handshakeRequest.setUrl(getEndpointUrl(ENDPOINT_HANDSHAKE.data()));
  const auto reply = m_manager->get(handshakeRequest);
  // Captured here so `finished` can tell "could not connect" apart from "this
  // certificate has never been confirmed", which look identical from the outside.
  const auto pendingLeaf = std::make_shared<QSslCertificate>();
  connect(reply, &QNetworkReply::sslErrors, reply,
          [reply, pendingLeaf, this](const QList<QSslError>&) {
            const auto chain = reply->sslConfiguration().peerCertificateChain();
            if (!chain.isEmpty()) {
              *pendingLeaf = chain.first();
            }
            const auto url = reply->url();
            // Silent: a dialog must not run inside the TLS callback. If this needs a
            // decision, `finished` asks once the request has unwound.
            if (confirmCertificate(url.host(), url.port(DEFAULT_DAEMON_PORT), *pendingLeaf, true)) {
              reply->ignoreSslErrors();
            }
          });
  connect(reply, &QNetworkReply::finished, [reply, pendingLeaf, this]() {
    const auto status = reply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
    const auto shook =
        status == 200 &&
        QJsonDocument::fromJson(reply->readAll()).object().value("shake").toBool(false);
    reply->deleteLater();
    if (shook) {
      m_uiLoadRetryCount = 0;
      m_lastConnectionError.clear();
      loadDaemonPage();
      return;
    }
    const auto failure = describeReplyError(reply);
    /*
      The probe may have failed only because this certificate has never been confirmed.
      Asking has to happen here: the page load is the other place that can prompt, and it
      never runs until this succeeds. Doing it any earlier would mean a modal dialog
      inside a TLS callback.
    */
    if (!pendingLeaf->isNull()) {
      const auto url = getDaemonUrl();
      const auto host = url.host();
      const auto port = url.port(DEFAULT_DAEMON_PORT);
      const auto decision = tls_trust::decide(host, port, *pendingLeaf, false);
      if (decision == tls_trust::Decision::AskFirstUse ||
          decision == tls_trust::Decision::AskChanged) {
        if (confirmCertificate(host, port, *pendingLeaf, false)) {
          m_uiLoadRetryCount = 0;
          loadVerifiedDaemonUi();  // pinned now, so this pass gets through
          return;
        }
        qWarning() << "Not loading" << host << ": its certificate was not trusted.";
        refuseDaemonCertificate(
            uiString("wizard.errorCertUntrusted", tr("The daemon's certificate was not trusted.")));
        return;
      }
      if (decision == tls_trust::Decision::Reject) {
        // Strict validation turned this down. Retrying cannot change the answer, so go
        // straight to the dialog instead of burning the retry budget first.
        qWarning() << "Refusing" << host << ": its certificate does not validate and"
                   << "certificate validation is enabled.";
        refuseDaemonCertificate(
            uiString("wizard.errorCertInvalid",
                     tr("The daemon's certificate does not validate, and certificate "
                        "validation is enabled.")));
        return;
      }
    }
    // A daemon that is merely slow to start looks identical to a wrong address here, so
    // reuse the same retry budget the page load itself uses before bothering the user.
    if (m_uiLoadRetryCount < MAX_UI_LOAD_RETRIES) {
      m_uiLoadRetryCount++;
      qDebug() << "Daemon handshake failed (status" << status << "), retrying" << m_uiLoadRetryCount
               << "/" << MAX_UI_LOAD_RETRIES;
      QTimer::singleShot(1500, this, [this]() { loadVerifiedDaemonUi(); });
      return;
    }
    m_uiLoadRetryCount = 0;
    m_uiLoadingStopped = true;
    m_lastConnectionError = failure;
    qWarning() << "Not loading" << getDaemonUrl().toDisplayString()
               << ": it did not respond as a CoolerControl daemon." << failure;
    displayAddressWizard();
  });
}

void MainWindow::forceQuit() {
  qDebug() << "Force Quit Triggered";
  m_link->send(QStringLiteral("quit"));
  quitWindow();
}

void MainWindow::quitWindow() {
  if (m_forceQuit) {
    return;  // ending already: the tray asks and then closes the connection too
  }
  m_forceQuit = true;
  close();
}

void MainWindow::hideToTray() {
  m_ipc->saveWindowGeometry(saveGeometry());
  hide();
}

/*
  The web engine is by far the largest part of this app's footprint, and nothing is looking at
  it while the window sits in the tray. The next click starts the window again, on the page
  handed over here.
*/
void MainWindow::quitHidden() {
  if (isVisible() || m_wizard->isVisible() || !m_link->isOpen()) {
    return;
  }
  // quitWindow() passes closeEvent's guard against ending while the UI initializes.
  if (m_startup && !m_uiLoadingStopped && !m_webLoadFinished) {
    m_quitTimer->start();
    return;
  }
  qInfo() << "Hidden for a while, so the window ends.";
  if (const auto route = m_view->url().fragment(QUrl::FullyEncoded); !route.isEmpty()) {
    m_link->send(QStringLiteral("last-page #") % route);
  }
  quitWindow();
}

void MainWindow::setQuitWhenHidden(const bool enabled) { m_quitWhenHidden = enabled; }

void MainWindow::handleTrayMessage(const QString& command, const QString& argument) {
  if (m_forceQuit) {
    return;  // unanswered, so the tray starts a new window for it
  }
  qDebug() << "From the tray:" << command;
  if (command == "activation-token") {
    qputenv("XDG_ACTIVATION_TOKEN", argument.toUtf8());  // Qt uses it for the next activation
  } else if (command == "show") {
    showWindow();
  } else if (command == "hide") {
    hideToTray();
  } else if (command == "open") {
    openPage(argument);
    showWindow();
  } else if (command == "connections") {
    showWindow();
    displayAddressWizard();
  } else if (command == "connect") {
    showWindow();
    for (const auto& connection : connections::all()) {
      if (tls_trust::hostPort(connection.host, connection.port) == argument) {
        applyDaemonConnection(connection);
        break;
      }
    }
  } else if (command == "reconnected") {
    // A window nobody looks at is not refreshed until it is shown again.
    m_reloadOnShow = isHidden();
    if (!m_reloadOnShow) {
      m_retryTimer->start();
    }
  } else if (command == "login-needed") {
    // The probe replaces the token, but the last good one stopped its timer. While starting,
    // the page load starts it.
    if (!m_startup && !m_retryTimer->isActive()) {
      m_retryTimer->start();
    }
  } else if (command == "use-mini") {
    m_useMiniMonitor = argument == "true";
    emit m_ipc->useMiniMonitorChanged(m_useMiniMonitor);
  } else if (command == "quit") {
    quitWindow();
  } else {
    qWarning() << "Unknown message from the tray:" << command;
  }
  // Not before the first message: it may name the page to open.
  if (!m_loadRequested && !m_forceQuit) {
    loadVerifiedDaemonUi();
  }
}

/*
  The route arrives already resolved and percent-encoded from the UI. It is still
  validated here: it crosses a process boundary and embeds channel names, and one branch
  below hands it to runJavaScript.
*/
void MainWindow::openPage(const QString& route) {
  static const QRegularExpression safeRoute(QStringLiteral("^#?/[A-Za-z0-9/_.~%-]*$"));
  if (!safeRoute.match(route).hasMatch()) {
    qWarning() << "Ignoring a tray route that is not a plain path:" << route;
    return;
  }
  const auto fragment = route.startsWith('#') ? route : QStringLiteral("#") % route;
  if (m_webLoadFinished) {
    m_page->runJavaScript(QStringLiteral("location.hash = '%1'").arg(fragment));
  } else {
    m_startRoute = fragment;
  }
}

void MainWindow::tellTray(const QString& message) const { m_link->send(message); }

void MainWindow::notifySettingsChanged() const {
  QSettings settings;
  settings.sync();  // the tray reads the file
  m_link->send(QStringLiteral("settings-changed"));
}

void MainWindow::forceRefresh() const {
  qInfo() << "Forced UI refresh";
  // Not clearHttpCache(): it can interfere with QWebEngineProfile's cookie state, losing
  // session cookies on reload. The daemon's cache headers already handle asset freshness
  // (no-cache for index.html, immutable for hashed assets).
  m_uiLoadingStopped = false;
  m_view->load(getDaemonUrl());
}

void MainWindow::loadDaemonPage() {
  auto url = getDaemonUrl();
  if (!m_startRoute.isEmpty()) {
    url = QUrl(url.toString() % "/" % m_startRoute);
  }
  m_view->load(url);
}

/*
  A hidden Wayland window has no surface, so the web engine cannot free its OpenGL resources and
  warns. The process ends right after, which frees them.
*/
static void dropCleanupWarning() {
  static const auto defaultHandler = qInstallMessageHandler(nullptr);
  qInstallMessageHandler([](const QtMsgType type, const QMessageLogContext& context,
                            const QString& message) {
    if (!message.startsWith(QLatin1String("Failed to make OpenGL context current for clean-up"))) {
      defaultHandler(type, context, message);
    }
  });
}

void MainWindow::closeEvent(QCloseEvent* event) {
  if (!m_forceQuit && m_startup && !m_uiLoadingStopped && !m_webLoadFinished) {
    // Killing the app during initialization can cause a crash
    event->ignore();
    return;
  }
  // Without a tray to come back from, closing always quits.
  if (!m_forceQuit && m_link->isOpen()) {
    // Choosing the tray hides the window whether or not the choice is to be remembered,
    // otherwise the window would simply refuse to close.
    if (m_ipc->getCloseToTray() || !offerCloseToTray()) {
      delay(100);
      hideToTray();
      event->ignore();
      return;
    }
    m_link->send(QStringLiteral("quit"));
    m_forceQuit = true;
  }
  if (isVisible()) {
    m_ipc->saveWindowGeometry(saveGeometry());
  }
  m_retryTimer->stop();
  m_ipc->syncSettings();
  m_link->flush();
  event->accept();
  dropCleanupWarning();
  m_page->deleteLater();
  delay(200);
  QApplication::quit();
}

/*
  Users leave the window open because they believe closing it stops cooling control. It
  does not: coolercontrold runs as its own service either way. Correcting that at the
  moment it matters is what makes the tray worth entering.
*/
bool MainWindow::offerCloseToTray() const {
  QSettings settings;
  if (settings.value(SETTING_CLOSE_PROMPT_SHOWN.data(), false).toBool()) {
    return true;  // the remembered answer is to quit, as closeToTray is off
  }
  QMessageBox dialog;
  dialog.setWindowTitle(uiString("closePrompt.title", tr("Close to System Tray?")));
  dialog.setIcon(QMessageBox::Question);
  dialog.setText(uiString("closePrompt.title", tr("Close to System Tray?")));
  dialog.setInformativeText(
      uiString("closePrompt.body",
               tr("The CoolerControl daemon keeps running in the background either way, so "
                  "your cooling settings stay active. Keep the UI in the system tray for "
                  "quick access and desktop notifications, or quit it entirely.")));
  const auto trayButton = dialog.addButton(uiString("closePrompt.keepInTray", tr("Keep in Tray")),
                                           QMessageBox::AcceptRole);
  dialog.addButton(uiString("closePrompt.quit", tr("Quit")), QMessageBox::RejectRole);
  dialog.setDefaultButton(trayButton);
  QCheckBox remember(uiString("closePrompt.remember", tr("Remember my choice")));
  remember.setChecked(true);
  dialog.setCheckBox(&remember);
  dialog.exec();

  const auto keepInTray = dialog.clickedButton() == trayButton;
  if (remember.isChecked()) {
    settings.setValue(SETTING_CLOSE_PROMPT_SHOWN.data(), true);
    m_ipc->setCloseToTray(keepInTray);
    // The page sends every setting on each save, so it would write its old value back.
    emit m_ipc->closeToTrayChanged(keepInTray);
  }
  return !keepInTray;
}

void MainWindow::setTranslations(const QString& translationsJson) const {
  cacheUiStrings(translationsJson);
  notifySettingsChanged();
}

QString MainWindow::daemonSettingsKey() const {
  const auto url = getDaemonUrl();
  return tls_trust::hostPort(url.host(), url.port(DEFAULT_DAEMON_PORT));
}

/*
  Stored per daemon, because the UI that pushes this list is served by the daemon itself.
  A daemon running an older UI never calls this at all, and even a current one cannot
  call it until its page has loaded, so a single shared value leaves whichever machine
  was connected last showing its sensors under the new connection. Measured against a
  4.3.1 daemon, whose bundle has no setPinnedSensors: twenty rows from another machine,
  none of which resolve to anything here.
*/
void MainWindow::setPinnedSensors(const QString& sensorsJson) const {
  QSettings settings;
  settings.remove(SETTING_PINNED_SENSORS_LEGACY.data());  // pre-4.4 shared value
  settings.beginGroup(SETTING_GROUP_PINNED_SENSORS.data());
  settings.setValue(daemonSettingsKey(), sensorsJson);
  settings.endGroup();
  qDebug() << "Cached pinned sensors for" << daemonSettingsKey();
  notifySettingsChanged();
}

QVariant MainWindow::useMiniMonitor() const {
  return m_link->isOpen() ? QVariant(m_useMiniMonitor) : QVariant();
}

/*
  The daemon is self-signed by default, so refusing everything unsigned by a CA would
  break every install. Loopback is accepted silently; a remote daemon is pinned on first
  use after the user confirms, and a pin that later stops matching asks again with
  different wording, because that is the case worth interrupting for.
*/
bool MainWindow::confirmCertificate(const QString& host, const int port,
                                    const QSslCertificate& leaf, const bool silent) {
  const auto decision = tls_trust::decide(host, port, leaf, false);
  if (decision == tls_trust::Decision::Accept) {
    return true;
  }
  if (decision == tls_trust::Decision::Reject) {
    qWarning() << "Refusing the certificate for" << host << "(strict TLS is enabled)";
    return false;
  }
  if (silent) {
    return false;
  }
  const auto changed = decision == tls_trust::Decision::AskChanged;
  const auto print = tls_trust::fingerprint(leaf);
  QMessageBox dialog;
  dialog.setIcon(changed ? QMessageBox::Warning : QMessageBox::Question);
  dialog.setWindowTitle(changed ? uiString("cert.changedTitle", tr("Certificate Changed"))
                                : uiString("cert.title", tr("Unverified Daemon Certificate")));
  dialog.setText(changed ? uiString("cert.changedTitle", tr("Certificate Changed"))
                         : uiString("cert.title", tr("Unverified Daemon Certificate")));
  const auto body =
      changed
          ? uiString("cert.changedBody",
                     tr("The certificate for %1 is not the one previously trusted. This "
                        "can mean the daemon was reinstalled, or that something is "
                        "intercepting the connection."))
          : uiString("cert.body", tr("%1 uses a self-signed certificate, which cannot be verified "
                                     "automatically. Continue only if you recognise this daemon."));
  dialog.setInformativeText(body.arg(host) % "\n\n" %
                            uiString("cert.fingerprint", tr("Fingerprint (SHA-256):")) % "\n" %
                            print);
  const auto trustButton = dialog.addButton(uiString("cert.trust", tr("Trust This Certificate")),
                                            QMessageBox::AcceptRole);
  dialog.addButton(uiString("cert.cancel", tr("Cancel")), QMessageBox::RejectRole);
  dialog.setDefaultButton(changed ? nullptr : trustButton);
  dialog.exec();
  if (dialog.clickedButton() != trustButton) {
    qWarning() << "User declined the certificate for" << host;
    return false;
  }
  tls_trust::storePin(host, port, print);
  notifySettingsChanged();
  qInfo() << "Pinned the daemon certificate for" << host;
  return true;
}

/*
  Background requests carry the session cookie and the access token, so they consult the
  same policy as the page load, silently: a background request cannot raise a dialog, so
  it fails until a page load has pinned the certificate.
*/
void MainWindow::applyTlsPolicy(QNetworkReply* reply) const {
  connect(reply, &QNetworkReply::sslErrors, reply, [reply, this](const QList<QSslError>& errors) {
    const auto chain = reply->sslConfiguration().peerCertificateChain();
    const auto leaf = chain.isEmpty() ? QSslCertificate() : chain.first();
    const auto url = reply->url();
    if (const_cast<MainWindow*>(this)->confirmCertificate(url.host(), url.port(DEFAULT_DAEMON_PORT),
                                                          leaf, true)) {
      reply->ignoreSslErrors();
      return;
    }
    qWarning() << "Refusing" << url.toDisplayString() << "over an unverified"
               << "connection:" << errors.size() << "TLS error(s)";
  });
}

void MainWindow::hideEvent(QHideEvent* event) {
  if (!event->spontaneous()) {  // not when the desktop minimizes it
    m_link->send(QStringLiteral("hidden"));
    if (m_quitWhenHidden) {
      m_quitTimer->start();
    }
  }
  event->accept();
}

void MainWindow::showEvent(QShowEvent* event) {
  m_quitTimer->stop();
  if (!event->spontaneous()) {
    m_link->send(QStringLiteral("shown"));
  }
  if (m_reloadOnShow) {
    m_reloadOnShow = false;
    m_uiLoadingStopped = false;
    m_view->load(getDaemonUrl());
    m_retryTimer->start();
  }
  event->accept();
}

QUrl MainWindow::getDaemonUrl(const bool forceHttp) {
  const auto connection = connections::current();
  // Not tr(): a translated URL scheme would break every request this app makes.
  const auto scheme =
      (forceHttp || !connection.sslEnabled) ? QStringLiteral("http") : QStringLiteral("https");
  QUrl url;
  url.setScheme(scheme);
  url.setHost(connection.host);
  url.setPort(connection.port);
  return url;
}

QUrl MainWindow::getEndpointUrl(const QString& endpoint, const bool forceHttp) {
  auto url = getDaemonUrl(forceHttp);
  url.setPath(endpoint);
  return url;
}

void MainWindow::applyDaemonConnection(const connections::Connection& connection) {
  connections::upsert(connection);  // the live daemon is always a saved one
  if (connections::sameConnection(connection, connections::current())) {
    notifySettingsChanged();  // re-selection changes nothing, a rename does
    return;
  }
  qInfo() << "Switching to daemon" << connections::displayName(connection);
  connections::setCurrent(connection);
  notifySettingsChanged();
  m_retryTimer->stop();
  resetPerDaemonState();
  m_view->load(QUrl(QStringLiteral("about:blank")));
  showWindow();
  m_originFilter->setDaemonUrl(getDaemonUrl());
  loadVerifiedDaemonUi();
}

/*
  Sent rather than pulled because the accent and the light/dark preference can change
  while the app is running, and compared first because the portal announces every
  appearance key, most of which are not colors.
*/
void MainWindow::refreshSystemPalette() {
  const auto palette = system_palette::readAsJson();
  if (palette == m_systemPaletteJson) {
    return;
  }
  m_systemPaletteJson = palette;
  emit m_ipc->systemPaletteChanged(palette);
}

void MainWindow::refreshDesktopTextScale() {
  const auto scale = desktop_text_scale::read();
  if (scale == m_desktopTextScale) {
    return;
  }
  const auto zoomChanged = scale.zoomFactor != m_desktopTextScale.zoomFactor;
  m_desktopTextScale = scale;
  qInfo() << "Desktop text scale: base font" << scale.defaultFontSizePx << "px, zoom"
          << scale.zoomFactor;
  m_profile->settings()->setFontSize(QWebEngineSettings::DefaultFontSize, scale.defaultFontSizePx);
  applyZoomFactor();
  if (zoomChanged) {
    emit m_ipc->desktopZoomFactorChanged(scale.zoomFactor);
  }
}

void MainWindow::resetPerDaemonState() {
  m_accessToken.clear();
  loadAccessToken();
  m_loginWindowShown = false;
  m_uiLoadRetryCount = 0;
  m_lastConnectionError.clear();
  m_uiLoadingStopped = false;
  m_uiBridgeTimer->stop();  // the old daemon's check must not judge the new page
  m_uiBridgeWarned = false;
  m_reloadOnShow = false;
  m_startup = true;
  // Re-arming m_startup without this leaves the guards that pair the two dead for the new
  // daemon's load: quitHidden and closeEvent both test m_startup && !m_webLoadFinished, and
  // the flag is only ever set true once the first page finishes.
  m_webLoadFinished = false;
  m_startRoute.clear();
}

void MainWindow::displayAddressWizard() const {
  if (m_wizard->isVisible()) {
    return;
  }
  m_addressPage->reload();
  m_introPage->setError(m_lastConnectionError);
  m_addressPage->setError(m_lastConnectionError);
  // Opened from the tray with nothing wrong, "Error" is simply untrue.
  m_wizard->setWindowTitle(m_lastConnectionError.isEmpty()
                               ? uiString("wizard.windowTitleOk", tr("Daemon Connection"))
                               : uiString("wizard.windowTitle", tr("Daemon Connection Error")));
  m_wizard->open();
}

QString MainWindow::describeReplyError(const QNetworkReply* reply) {
  if (reply->error() != QNetworkReply::NoError) {
    return reply->errorString();
  }
  const auto status = reply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
  return uiString("wizard.errorNotDaemon",
                  tr("The address answered, but not as a CoolerControl daemon (HTTP %1)."))
      .arg(status);
}

void MainWindow::openStandalone() {
  showWindow();
  loadVerifiedDaemonUi();
}

void MainWindow::showWindow() {
  // show() on a visible window does not raise it on some compositors (KWin, Wayland).
  if (isVisible() && !isActiveWindow() && !qEnvironmentVariableIsSet("XDG_ACTIVATION_TOKEN")) {
    hide();
  }
  showAndActivate(this);
}

void MainWindow::checkUiBridge() const {
  if (m_uiBridgeWarned || m_page->lifecycleState() != QWebEnginePage::LifecycleState::Active) {
    return;
  }
  m_page->runJavaScript(QStringLiteral("'ipc' in window"), [this](const QVariant& connected) {
    // Invalid when the page navigated or was discarded meanwhile: only a definite no counts.
    if (!connected.isValid() || connected.toBool() || m_uiBridgeWarned) {
      return;
    }
    m_uiBridgeWarned = true;
    const auto version = QString::fromLatin1(qWebEngineVersion());
    auto message = QStringLiteral(
                       "The daemon's UI loaded but never connected to this app (Qt WebEngine "
                       "%1), so the tray and app settings will not work.")
                       .arg(version);
    // 6.140 stopped remote pages loading qrc, which older daemon UIs need for the bridge.
    if (QVersionNumber::fromString(version) >= QVersionNumber(6, 140)) {
      message +=
          QStringLiteral(" Daemons older than this app cannot connect to it: update the daemon.");
    }
    qWarning().noquote() << message;
  });
}

void MainWindow::setZoomFactor(const double zoomFactor) {
  m_userZoomFactor = zoomFactor;
  applyZoomFactor();
}

void MainWindow::applyZoomFactor() const {
  // The range QWebEnginePage documents as valid; the product of two factors can leave it.
  constexpr double MIN_ZOOM = 0.25;
  constexpr double MAX_ZOOM = 5.0;
  m_view->setZoomFactor(
      qBound(MIN_ZOOM, m_userZoomFactor * m_desktopTextScale.zoomFactor, MAX_ZOOM));
}

void MainWindow::delay(const int millisecondsWait) {
  QEventLoop loop;
  QTimer t;
  connect(&t, &QTimer::timeout, &loop, &QEventLoop::quit);
  t.start(millisecondsWait);
  loop.exec();
}

void MainWindow::showVersionMismatchDialog(const QString& daemonVersion) {
  const auto appVersion = QString::fromStdString(COOLER_CONTROL_VERSION);
  QMessageBox dialog;
  dialog.setWindowTitle(uiString("versionMismatch.title", tr("Version Mismatch")));
  dialog.setIcon(QMessageBox::Warning);
  dialog.setText(
      uiString("versionMismatch.text", tr("The desktop app version (%1) does not match the daemon "
                                          "version (%2)."))
          .arg(appVersion, daemonVersion));
  dialog.setInformativeText(
      uiString("versionMismatch.informative",
               tr("Please restart the desktop app to load the correct interface version.")));
  const auto quitButton = dialog.addButton(uiString("versionMismatch.quitApp", tr("&Quit App")),
                                           QMessageBox::AcceptRole);
  dialog.addButton(uiString("versionMismatch.continueAnyway", tr("Continue Anyway")),
                   QMessageBox::RejectRole);
  dialog.setDefaultButton(quitButton);
  dialog.exec();
  if (dialog.clickedButton() == quitButton) {
    forceQuit();
  }
}

void MainWindow::loadAccessToken() const {
  const auto daemonKey = daemonSettingsKey();
  QSettings settings;
  m_accessToken = settings.value(accessTokenKey(daemonKey)).toByteArray();
  if (m_accessToken.isEmpty()) {
    // Pre-4.4 kept one token for whichever daemon was configured. Adopt it for that
    // daemon and drop the old keys in the same breath: with them gone this cannot fire
    // again later and hand one daemon's token to another.
    if (const auto legacy = settings.value(SETTING_ACCESS_TOKEN.data()).toByteArray();
        !legacy.isEmpty()) {
      m_accessToken = legacy;
      settings.setValue(accessTokenKey(daemonKey), legacy);
      settings.setValue(accessTokenIdKey(daemonKey),
                        settings.value(SETTING_ACCESS_TOKEN_ID.data()).toString());
      settings.remove(SETTING_ACCESS_TOKEN.data());
      settings.remove(SETTING_ACCESS_TOKEN_ID.data());
      settings.sync();
      restrictSettingsFilePermissions(settings);
      notifySettingsChanged();
      qInfo() << "Adopted the stored access token for" << daemonKey;
    }
  }
  if (!m_accessToken.isEmpty()) {
    qInfo() << "Loaded stored daemon access token.";
  }
}

void MainWindow::applyAuth(QNetworkRequest& request) const {
  if (m_accessToken.isEmpty()) {
    return;  // fall back to the session cookie synced from the web engine
  }
  request.setRawHeader("Authorization", "Bearer " + m_accessToken);
}

void MainWindow::clearAccessToken() const {
  if (m_accessToken.isEmpty()) {
    return;
  }
  qWarning() << "Daemon rejected the stored access token. Clearing it.";
  m_accessToken.clear();
  QSettings settings;
  settings.remove(accessTokenKey(daemonSettingsKey()));
  // The id is deliberately kept so the next provision can delete the dead token
  // server-side. Deleting it here is not possible: /tokens is session-only, and a
  // rejected token usually means there is no valid session to delete it with either.
  settings.sync();
  restrictSettingsFilePermissions(settings);  // the cookie is still in this file
  notifySettingsChanged();
}

// /tokens is session-only, so this must run while the session cookie is valid and must
// not carry the bearer header.
void MainWindow::deleteAccessToken(const QString& tokenId) const {
  if (tokenId.isEmpty()) {
    return;
  }
  QNetworkRequest deleteRequest;
  deleteRequest.setTransferTimeout(DEFAULT_CONNECTION_TIMEOUT_MS);
  auto url = getEndpointUrl(ENDPOINT_TOKENS.data());
  url.setPath(url.path() + "/" + tokenId);
  deleteRequest.setUrl(url);
  const auto deleteReply = m_manager->deleteResource(deleteRequest);
  applyTlsPolicy(deleteReply);
  connect(deleteReply, &QNetworkReply::finished, [deleteReply, tokenId]() {
    const auto status = deleteReply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
    // A 404 is fine and expected when the user already revoked it in the UI.
    qDebug() << "Removed superseded desktop access token" << tokenId << "status:" << status;
    deleteReply->deleteLater();
  });
}

/*
  The app's own bearer token. The tray and the Mini Monitor are programs of their own that
  run without this window, so they cannot rely on its session cookie.
*/
void MainWindow::provisionAccessToken() const {
  if (!m_accessToken.isEmpty()) {
    return;
  }
  // Captured by value: a switch mid-flight must not file this token under whichever
  // daemon happens to be live when the reply lands.
  const auto daemonKey = daemonSettingsKey();
  // Left behind by a previous token this daemon rejected. Deleted once the replacement
  // exists, so a revoke-and-reconnect cycle cannot accumulate dead entries.
  const auto supersededId = QSettings().value(accessTokenIdKey(daemonKey)).toString();
  QNetworkRequest tokenRequest;
  tokenRequest.setTransferTimeout(DEFAULT_CONNECTION_TIMEOUT_MS);
  tokenRequest.setUrl(getEndpointUrl(ENDPOINT_TOKENS.data()));
  tokenRequest.setHeader(QNetworkRequest::ContentTypeHeader, "application/json");
  QJsonObject body;
  body.insert("label", QString::fromStdString(ACCESS_TOKEN_LABEL));
  body.insert("write_access", true);  // the tray activates Modes
  const auto tokenReply =
      m_manager->post(tokenRequest, QJsonDocument(body).toJson(QJsonDocument::Compact));
  applyTlsPolicy(tokenReply);
  connect(tokenReply, &QNetworkReply::finished, [tokenReply, supersededId, daemonKey, this]() {
    const auto status = tokenReply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
    if (status >= 300) {
      // Not fatal: the session cookie still works while the renderer is alive, and
      // this is retried on the next successful connection.
      qWarning() << "Could not create a desktop access token. Status: " << status;
      tokenReply->deleteLater();
      return;
    }
    const QJsonObject rootObj = QJsonDocument::fromJson(tokenReply->readAll()).object();
    const auto token = rootObj.value("token").toString();
    if (token.isEmpty()) {
      qWarning() << "Access token response contained no token.";
      tokenReply->deleteLater();
      return;
    }
    m_accessToken = token.toUtf8();
    QSettings settings;
    settings.setValue(accessTokenKey(daemonKey), m_accessToken);
    settings.setValue(accessTokenIdKey(daemonKey), rootObj.value("id").toString());
    settings.sync();
    restrictSettingsFilePermissions(settings);
    notifySettingsChanged();
    qInfo() << "Created a desktop access token for daemon requests.";
    if (supersededId != rootObj.value("id").toString()) {
      deleteAccessToken(supersededId);
    }
    tokenReply->deleteLater();
  });
}

void MainWindow::tryDaemonConnection() {
  if (m_healthProbeInFlight) {
    // A probe outlives the retry interval on a slow link, and two that succeed would show
    // the version dialog twice.
    return;
  }
  m_healthProbeInFlight = true;
  QNetworkRequest healthRequest;
  healthRequest.setTransferTimeout(DEFAULT_CONNECTION_TIMEOUT_MS);
  healthRequest.setUrl(getEndpointUrl(ENDPOINT_HEALTH.data()));
  applyAuth(healthRequest);
  const auto healthReply = m_manager->get(healthRequest);
  applyTlsPolicy(healthReply);
  qDebug() << "Attempting to establish connection to the daemon...";
  connect(healthReply, &QNetworkReply::finished, [this, healthReply]() {
    m_healthProbeInFlight = false;
    const auto status = healthReply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
    if (status == 401) {
      // A stored token the daemon no longer accepts (revoked, or its config was
      // reset) must not keep us stuck: drop it and let the session flow take over.
      // The next successful connection provisions a fresh one.
      clearAccessToken();
      qDebug() << "Daemon connection returned 401 - waiting for authentication...";
      if (!m_loginWindowShown) {
        showWindow();
        m_loginWindowShown = true;
      }
      healthReply->deleteLater();
      return;
    }
    if (healthReply->error() != QNetworkReply::NoError || status != 200) {
      // finished also fires when the request failed, which must not stop the retry timer.
      m_lastConnectionError = describeReplyError(healthReply);
      qDebug() << "Daemon connection attempt failed:" << m_lastConnectionError;
      healthReply->deleteLater();
      return;
    }
    m_lastConnectionError.clear();
    m_retryTimer->stop();
    provisionAccessToken();
    m_startup = false;
    m_loginWindowShown = false;
    const auto version = QJsonDocument::fromJson(healthReply->readAll())
                             .object()
                             .value("details")
                             .toObject()
                             .value("version")
                             .toString();
    qInfo() << "Connected to the daemon, version" << version;
    healthReply->deleteLater();
    if (!version.isEmpty() && version != QString::fromStdString(COOLER_CONTROL_VERSION)) {
      showVersionMismatchDialog(version);
    }
  });
  connect(healthReply, &QNetworkReply::errorOccurred,
          [healthReply](const QNetworkReply::NetworkError code) {
            const auto status =
                healthReply->attribute(QNetworkRequest::HttpStatusCodeAttribute).toInt();
            qDebug() << "Error occurred establishing connection to Daemon. Status: " << status
                     << " QtErrorCode: " << code;
            // finished always follows, and it owns the cleanup.
          });
}

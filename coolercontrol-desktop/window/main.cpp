// SPDX-FileCopyrightText: 2025 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include <QApplication>
#include <QCommandLineParser>
#include <QDir>
#include <QLibraryInfo>
#include <QLocale>
#include <QLockFile>
#include <QLoggingCategory>
#include <QStandardPaths>
#include <QTranslator>
#include <optional>

#include "connections.h"
#include "constants.h"
#include "main_window.h"
#include "tray_link.h"

void setChromiumFlags(const bool debugOrFullDebug, const bool disableGpu,
                      const QString& extraFlags) {
  QByteArray chromiumFlags;
  if (debugOrFullDebug) {
    chromiumFlags = disableGpu ? "--enable-logging --log-level=0 --disable-gpu"
                               : "--enable-logging --log-level=0";
  } else {
    chromiumFlags = disableGpu ? "--enable-logging --log-level=3 --disable-gpu"
                               : "--enable-logging --log-level=3";
  }
  if (!extraFlags.isEmpty()) {
    chromiumFlags.append(' ');
    chromiumFlags.append(extraFlags.toUtf8());
  }
  qputenv("QTWEBENGINE_CHROMIUM_FLAGS", chromiumFlags);
}

void setEnvVars(const bool debugOrFullDebug, const bool disableGpu) {
  if (debugOrFullDebug) {
    qputenv("QTWEBENGINE_REMOTE_DEBUGGING", QByteArray::number(9000));
  }
  if (disableGpu) {
    qputenv("QT_OPENGL", "software");
  }
}

void setLogFilters(const bool debug, const bool fullDebug) {
  if (debug) {
    QLoggingCategory::setFilterRules(
        "default.debug=true\n"
        "qt.webenginecontext.debug=true");
  } else if (fullDebug) {
    QLoggingCategory::setFilterRules(
        "*.debug=true\n"
        "qt.webenginecontext.debug=true");
  } else {
    QLoggingCategory::setFilterRules(
        "*.debug=false\n"
        "js.warning=false");
  }
}

void handleCmdOptions(const bool debug, const bool fullDebug, const bool disableGpu,
                      const QString& extraChromiumFlags) {
  setChromiumFlags(debug || fullDebug, disableGpu, extraChromiumFlags);
  setEnvVars(debug || fullDebug, disableGpu);
  setLogFilters(debug, fullDebug);
}

bool g_quitWhenHidden = true;
bool g_startedByTray = false;

std::optional<int> parseCLIOptions(const QApplication& a) {
  QCommandLineParser parser;
  parser.setApplicationDescription(
      "The window of the CoolerControl desktop app. Start the app with: coolercontrol");
  parser.addHelpOption();
  parser.addVersionOption();
  const QCommandLineOption debugOption(QStringList() << "d"
                                                     << "debug",
                                       "Enable debug output.");
  parser.addOption(debugOption);
  const QCommandLineOption fullDebugOption(QStringList() << "full-debug",
                                           "Enable full debug output. This outputs a lot of data.");
  parser.addOption(fullDebugOption);
  const QCommandLineOption gpuOption(QStringList() << "disable-gpu",
                                     "Disable GPU hardware acceleration.");
  parser.addOption(gpuOption);
  const QCommandLineOption chromiumFlagsOption(
      "chromium-flags",
      "Additional Chromium flags to pass to the WebEngine (e.g. \"--ozone-platform=wayland\").",
      "flags");
  parser.addOption(chromiumFlagsOption);
  const QCommandLineOption clearCacheOption("clear-cache",
                                            "Clear the browser HTTP cache and exit.");
  parser.addOption(clearCacheOption);
  const QCommandLineOption noDiscardOption(
      "no-discard",
      "Keep running while the window is closed to the system tray. "
      "Uses considerably more memory.");
  parser.addOption(noDiscardOption);
  QCommandLineOption trayLinkOption("tray-link", "Standard input is the tray's socket.");
  trayLinkOption.setFlags(QCommandLineOption::HiddenFromHelp);
  parser.addOption(trayLinkOption);
  parser.process(a);
  g_quitWhenHidden = !parser.isSet(noDiscardOption);
  g_startedByTray = parser.isSet(trayLinkOption);
  if (parser.isSet(clearCacheOption)) {
    const QString cachePath = QStandardPaths::writableLocation(QStandardPaths::CacheLocation) +
                              "/QtWebEngine/" + WEBENGINE_PROFILE_NAME.c_str();
    QDir cacheDir(cachePath);
    if (!cacheDir.exists()) {
      qInfo() << "Browser cache directory does not exist, nothing to clear.";
      return 0;
    }
    if (cacheDir.removeRecursively()) {
      qInfo() << "Browser cache cleared:" << cachePath;
      return 0;
    }
    qWarning() << "Failed to clear browser cache at:" << cachePath;
    return 1;
  }
  handleCmdOptions(parser.isSet(debugOption), parser.isSet(fullDebugOption),
                   parser.isSet(gpuOption), parser.value(chromiumFlagsOption));
  return std::nullopt;
}

int main(int argc, char* argv[]) {
  qputenv("QT_MESSAGE_PATTERN",
          "%{time} coolercontrol "
          "%{if-debug}\033[0;34mDEBUG%{endif}%{if-info}\033[0;32mINFO%{endif}%{if-warning}\033[0;"
          "33mWARN%{endif}%{if-critical}\033[0;31mCRIT%{endif}%{if-fatal}\033[0;31mFATAL%{endif}"
          "\033[0m [%{category}]: %{message}");
  // Before the application: Qt registers this ID with the desktop portal as it starts, and the
  // portal refuses it once we have read a setting there.
  QApplication::setDesktopFileName(APP_ID.data());
  const QApplication a(argc, argv);

  // Without this catalogue Qt's own dialog buttons stay English next to our translated
  // text. It follows the system locale, not the UI's language: the UI has not loaded yet,
  // and Qt only reads this at startup.
  QTranslator qtTranslator;
  if (qtTranslator.load(QLocale(), "qtbase", "_",
                        QLibraryInfo::path(QLibraryInfo::TranslationsPath))) {
    QCoreApplication::installTranslator(&qtTranslator);
  }

  // Colour icon, not symbolic: the symbolic one is drawn for 16px trays and
  // reads as coarse in a task switcher.
  QApplication::setWindowIcon(
      QIcon::fromTheme(APP_ID.data(), QIcon(":/icons/org.coolercontrol.CoolerControl.svg")));
  QCoreApplication::setOrganizationName(APP_ID.data());
  QApplication::setApplicationName("CoolerControl");
  QApplication::setApplicationVersion(COOLER_CONTROL_VERSION.data());
  QApplication::setQuitOnLastWindowClosed(false);
  if (const auto exitCode = parseCLIOptions(a); exitCode.has_value()) {
    return exitCode.value();
  }
  TrayLink link;
  if (g_startedByTray && !link.open()) {
    return 1;
  }
  // Two processes must not share the web engine's profile. The tray may start this one while
  // the last is still ending.
  QLockFile lock(QStandardPaths::writableLocation(QStandardPaths::RuntimeLocation) +
                 "/coolercontrol-window.lock");
  lock.setStaleLockTime(0);
  if (!lock.tryLock(WINDOW_LOCK_TIMEOUT_MS)) {
    qCritical() << "Another CoolerControl window is running.";
    return 1;
  }

  // Before MainWindow: its member initialisers build the address wizard, which reads the
  // saved list in its own constructor.
  connections::ensureMigrated();

  MainWindow w(&link);
  w.setQuitWhenHidden(g_quitWhenHidden);
  w.setWindowTitle("CoolerControl");
  w.setMinimumSize(400, 400);
  if (!g_startedByTray) {
    w.openStandalone();
  }
  return QApplication::exec();
}

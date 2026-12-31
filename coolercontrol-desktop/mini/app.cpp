// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "app.h"

#include <QApplication>
#include <QFontDatabase>
#include <QIcon>
#include <QLibraryInfo>
#include <QLocale>
#include <QProxyStyle>
#include <QTranslator>
#include <mutex>

#include "constants.h"
#include "coolercontrol-mini/src/bridge.rs.h"
#include "mini_window.h"
#include "tray_link.h"

namespace mini {

namespace {

// The daemon threads outlive the window, so they may only reach it under this lock.
std::mutex g_windowMutex;
MiniWindow* g_window = nullptr;

// Fusion, because what the stylesheet leaves out then takes our palette too.
class Style final : public QProxyStyle {
 public:
  Style() : QProxyStyle("Fusion") {}

  int styleHint(const StyleHint hint, const QStyleOption* option, const QWidget* widget,
                QStyleHintReturn* returnData) const override {
    // As soon as in the web UI (UiTooltip.vue).
    return hint == SH_ToolTip_WakeUpDelay
               ? 300
               : QProxyStyle::styleHint(hint, option, widget, returnData);
  }
};

void setWindow(MiniWindow* window) {
  const std::lock_guard<std::mutex> lock(g_windowMutex);
  g_window = window;
}

}  // namespace

void wake() {
  const std::lock_guard<std::mutex> lock(g_windowMutex);
  if (g_window != nullptr) {
    QMetaObject::invokeMethod(g_window, &MiniWindow::refresh, Qt::QueuedConnection);
  }
}

std::int32_t run(rust::Box<Monitor> monitor, const bool trayLink) {
  qputenv("QT_MESSAGE_PATTERN",
          "%{time} coolercontrol %{if-debug}DEBUG%{endif}%{if-info}INFO%{endif}"
          "%{if-warning}WARN%{endif}%{if-critical}CRIT%{endif}%{if-fatal}FATAL%{endif} "
          "[%{category}]: %{message}");
  QApplication::setStyle(new Style);
  auto argc = 1;
  char name[] = "coolercontrol-mini";
  char* argv[] = {name, nullptr};
  // Before the application: Qt registers this ID with the desktop portal as it starts, and the
  // portal refuses it once we have read a setting there.
  QApplication::setDesktopFileName(APP_ID.data());
  const QApplication app(argc, argv);

  QTranslator qtTranslator;
  if (qtTranslator.load(QLocale(), "qtbase", "_",
                        QLibraryInfo::path(QLibraryInfo::TranslationsPath))) {
    QCoreApplication::installTranslator(&qtTranslator);
  }
  QApplication::setWindowIcon(
      QIcon::fromTheme(APP_ID.data(), QIcon(":/icons/org.coolercontrol.CoolerControl.svg")));
  QApplication::setApplicationName("CoolerControl");
  for (const auto* font : {"sans-400", "sans-600", "mono-400"}) {
    // Fails where Qt was built without WOFF2, which leaves the desktop's font.
    QFontDatabase::addApplicationFont(QStringLiteral(":/fonts/%1.woff2").arg(font));
  }

  TrayLink link;
  if (trayLink && !link.open()) {
    return 1;
  }
  MiniWindow window(std::move(monitor), &link);
  setWindow(&window);
  window.refresh();
  if (!trayLink) {
    window.show();  // otherwise the tray asks for it, with the focus token
  }
  const auto exitCode = QApplication::exec();
  setWindow(nullptr);
  return exitCode;
}

}  // namespace mini

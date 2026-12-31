// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "mini_window.h"

#include <QAccessible>
#include <QApplication>
#include <QCloseEvent>
#include <QHBoxLayout>
#include <QJsonDocument>
#include <QJsonObject>
#include <QPainter>
#include <QShowEvent>
#include <QSignalBlocker>
#include <QStyleOptionComboBox>
#include <QVBoxLayout>

#include "chart_widget.h"
#include "desktop_text_scale.h"
#include "portal_settings.h"
#include "show_window.h"
#include "system_palette.h"
#include "table_widget.h"
#include "tray_link.h"

namespace mini {

namespace {

// style.css sets the page's base font to 87.5% of the browser's.
constexpr double UI_ROOT_RATIO = 0.875;
constexpr unsigned HIGH_CONTRAST = 1;

// The header of the full window, so that its logo and buttons are in the same place there.
constexpr double HEADER_HEIGHT = 3.0;
constexpr double HEADER_CONTROL = 2.5;
constexpr double HEADER_GAP = 0.625;
constexpr double HEADER_END = 1.25;
constexpr double LOGO_START = 1.8125;
constexpr double LOGO_SIZE = 2.0;

constexpr auto ICON_UNFOLD =
    "M12,18.17L8.83,15L7.42,16.41L12,21L16.59,16.41L15.17,15M12,5.83L15.17,9L16.58,7.59L12,3L7.41,"
    "7.59L8.83,9L12,5.83Z";
constexpr auto ICON_EXPAND =
    "M10,21V19H6.41L10.91,14.5L9.5,13.09L5,17.59V14H3V21H10M14.5,10.91L19,6.41V10H21V3H14V5H17."
    "59L13.09,9.5L14.5,10.91Z";

class Logo final : public QWidget {
 public:
  using QWidget::QWidget;

 protected:
  void paintEvent(QPaintEvent* event) override {
    Q_UNUSED(event)
    QPainter painter(this);
    m_icon.paint(&painter, rect());
  }

 private:
  QIcon m_icon{":/icons/logo.svg"};
};

double readRem() {
  const auto scale = desktop_text_scale::read();
  return scale.defaultFontSizePx * UI_ROOT_RATIO * scale.zoomFactor;
}

/* The desktop's colours, with Qt's own idea of light and dark where the portal has none. */
QString readPalette() {
  auto palette = QJsonDocument::fromJson(system_palette::readAsJson().toUtf8()).object();
  if (!palette.contains("variant")) {
    const auto window = QApplication::palette().color(QPalette::Window);
    palette.insert("variant", window.lightnessF() < 0.5 ? "dark" : "light");
  }
  return QString::fromUtf8(QJsonDocument(palette).toJson(QJsonDocument::Compact));
}

rust::Str toStr(const QByteArray& text) {
  return {text.constData(), static_cast<std::size_t>(text.size())};
}

}  // namespace

Picker::Picker(const Look& look, QWidget* parent) : QComboBox(parent), m_look(look) {
  setSizeAdjustPolicy(AdjustToMinimumContentsLengthWithIcon);
  setMinimumContentsLength(12);
  // The focus ring is for the keyboard, as in the web UI.
  setFocusPolicy(Qt::TabFocus);
}

void Picker::show(const rust::Vec<rust::String>& names, const int current) {
  QStringList items;
  for (const auto& name : names) {
    items << toQString(name);
  }
  QStringList shown;
  for (auto i = 0; i < count(); ++i) {
    shown << itemText(i);
  }
  const QSignalBlocker blocker(this);
  if (items != shown) {
    clear();
    addItems(items);
  }
  setCurrentIndex(current);
}

void Picker::paintEvent(QPaintEvent* event) {
  QComboBox::paintEvent(event);
  const auto size = qRound(1.15 * m_look.rem);
  const auto margin = qRound(0.5 * m_look.rem);
  QPainter painter(this);
  m_look.icon(ICON_UNFOLD, m_look.text)
      .paint(&painter, isRightToLeft() ? margin : width() - margin - size, (height() - size) / 2,
             size, size);
}

MiniWindow::MiniWindow(rust::Box<Monitor> monitor, TrayLink* link)
    : m_monitor(std::move(monitor)),
      m_link(link),
      m_colors(m_monitor->colors()),
      m_look(m_colors, readRem()),
      m_toolbar(new QWidget(this)),
      m_logo(new Logo(m_toolbar)),
      m_dashboards(new Picker(m_look, m_toolbar)),
      m_modes(new Picker(m_look, m_toolbar)),
      m_full(new QPushButton(m_toolbar)),
      m_pages(new QStackedWidget(this)),
      m_chart(new ChartWidget(*m_monitor, m_look, m_pages)),
      m_table(new TableWidget(*m_monitor, m_look, m_pages)),
      m_notice(new QWidget(m_pages)),
      m_message(new QLabel(m_notice)),
      m_open(new QPushButton(m_notice)) {
  const auto text = [this](const char* key, const char* fallback) {
    return toQString(m_monitor->text(key, fallback));
  };
  setWindowTitle(text("title", "Mini Monitor"));
  m_toolbar->setObjectName("toolbar");
  m_toolbar->setAttribute(Qt::WA_StyledBackground);
  for (auto* button : {m_full, m_open}) {
    button->setFocusPolicy(Qt::TabFocus);
  }
  const auto name = [](QWidget* widget, const QString& label) {
    widget->setToolTip(label);
    widget->setAccessibleName(label);
  };
  name(m_dashboards, text("dashboard", "Dashboard"));
  name(m_modes, text("modes", "Modes"));
  m_full->setObjectName("swap");
  name(m_full, text("useFullWindow", "Use the full window"));
  m_modes->setPlaceholderText(text("noMode", "No active mode"));
  m_open->setText(text("openFullWindow", "Open the full window"));
  m_open->setObjectName("primary");
  m_message->setAlignment(Qt::AlignCenter);
  m_message->setWordWrap(true);

  auto* bar = new QHBoxLayout(m_toolbar);
  bar->addWidget(m_logo);
  bar->addStretch();
  bar->addWidget(m_dashboards);
  bar->addWidget(m_modes);
  bar->addWidget(m_full);
  auto* notice = new QVBoxLayout(m_notice);
  notice->addStretch();
  notice->addWidget(m_message);
  notice->addWidget(m_open, 0, Qt::AlignHCenter);
  notice->addStretch();
  m_pages->addWidget(m_chart);
  m_pages->addWidget(m_table);
  m_pages->addWidget(m_notice);
  auto* column = new QVBoxLayout(this);
  column->setContentsMargins(0, 0, 0, 0);
  column->setSpacing(0);
  column->addWidget(m_toolbar);
  column->addWidget(m_pages, 1);

  // Without the tray there is nobody to open the full window.
  const auto hasTray = m_link->isOpen();
  m_full->setVisible(hasTray);
  m_open->setVisible(hasTray);
  connect(m_open, &QPushButton::clicked, this, [this]() { m_link->send("open-full #/"); });
  connect(m_full, &QPushButton::clicked, this, [this]() { m_link->send("use-mini false"); });
  connect(m_dashboards, QOverload<int>::of(&QComboBox::activated), this, [this](const int index) {
    m_monitor->select_dashboard(index);
    refresh();
  });
  connect(m_modes, QOverload<int>::of(&QComboBox::activated), this,
          [this](const int index) { m_monitor->activate_mode(index); });
  connect(m_link, &TrayLink::received, this, &MiniWindow::handleTrayMessage);
  connect(m_link, &TrayLink::closed, this, &MiniWindow::leave);

  auto* palette = new system_palette::Watcher(this);
  connect(palette, &system_palette::Watcher::changed, this, [this]() {
    readDesktop();
    refresh();
  });
  auto* scale = new desktop_text_scale::Watcher(this);
  connect(scale, &desktop_text_scale::Watcher::changed, this, [this]() {
    m_look = Look(m_colors, readRem());
    applyLook();
    refresh();
  });
  readDesktop();
  m_colors = m_monitor->colors();
  m_look = Look(m_colors, readRem());
  applyLook();
  setFocusPolicy(Qt::ClickFocus);
  setFocus();
  const auto size = m_monitor->window_size();
  resize(size.width, size.height);
}

void MiniWindow::readDesktop() {
  const auto contrast = portal_settings::read("org.freedesktop.appearance", "contrast").toUInt();
  m_monitor->set_system_palette(toStr(readPalette().toUtf8()), contrast == HIGH_CONTRAST);
}

void MiniWindow::applyLook() {
  setFont(m_look.font(1.0));
  setPalette(m_look.palette());
  setStyleSheet(m_look.styleSheet());
  const auto px = [this](const double rems) { return qRound(rems * m_look.rem); };
  m_toolbar->setFixedHeight(px(HEADER_HEIGHT));
  m_toolbar->layout()->setContentsMargins(px(LOGO_START), 0, px(HEADER_END), 0);
  m_toolbar->layout()->setSpacing(px(HEADER_GAP));
  m_logo->setFixedSize(px(LOGO_SIZE), px(LOGO_SIZE));
  m_dashboards->setFixedHeight(px(HEADER_CONTROL));
  m_modes->setFixedHeight(px(HEADER_CONTROL));
  m_full->setFixedSize(px(HEADER_CONTROL), px(HEADER_CONTROL));
  m_full->setIcon(m_look.icon(ICON_EXPAND, m_look.text));
  m_full->setIconSize({px(1.25), px(1.25)});
  m_notice->layout()->setSpacing(px(1.0));
  m_table->applyLook();
}

void MiniWindow::refresh() {
  if (const auto colors = m_monitor->colors(); !(colors == m_colors)) {
    m_colors = colors;
    m_look = Look(m_colors, m_look.rem);
    applyLook();
  }
  const auto overview = m_monitor->overview();
  m_dashboards->show(overview.dashboards, overview.dashboard);
  m_dashboards->setVisible(!overview.dashboards.empty());
  m_modes->show(overview.modes, overview.mode);
  m_modes->setVisible(!overview.modes.empty());
  if (!overview.message.empty()) {
    m_message->setText(toQString(overview.message));
    m_pages->setCurrentWidget(m_notice);
  } else if (overview.is_table) {
    m_table->refresh();
    m_pages->setCurrentWidget(m_table);
  } else {
    m_chart->refresh(overview.line_width);
    if (QAccessible::isActive()) {
      describeChart();
    }
    m_pages->setCurrentWidget(m_chart);
  }
}

/* A screen reader gets the latest readings in place of the picture. */
void MiniWindow::describeChart() {
  QStringList readings;
  for (const auto& row : m_monitor->hover(1.0, 0.0, true).rows) {
    readings << toQString(row.label) + " " + toQString(row.value);
  }
  m_chart->setAccessibleName(m_dashboards->currentText());
  m_chart->setAccessibleDescription(readings.join(", "));
}

void MiniWindow::leave() {
  m_leaving = true;
  close();
}

void MiniWindow::handleTrayMessage(const QString& command, const QString& argument) {
  if (m_leaving) {
    return;  // unanswered, so the tray starts a new window for it
  }
  if (command == "activation-token") {
    qputenv("XDG_ACTIVATION_TOKEN", argument.toUtf8());  // Qt uses it for the next activation
  } else if (command == "show") {
    showAndActivate(this);
  } else if (command == "hide" || command == "quit") {
    leave();
  }
}

void MiniWindow::showEvent(QShowEvent* event) {
  if (!event->spontaneous()) {
    m_link->send("shown");
  }
  QWidget::showEvent(event);
}

void MiniWindow::closeEvent(QCloseEvent* event) {
  m_monitor->save_window_size({width(), height()});
  if (!m_leaving) {
    m_leaving = true;
    m_link->send("closed");
    m_link->flush();
  }
  QWidget::closeEvent(event);
}

}  // namespace mini

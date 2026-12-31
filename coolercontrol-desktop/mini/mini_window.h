// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef MINI_WINDOW_H
#define MINI_WINDOW_H

#include <QComboBox>
#include <QLabel>
#include <QPushButton>
#include <QStackedWidget>
#include <QWidget>

#include "coolercontrol-mini/src/bridge.rs.h"
#include "look.h"

class TrayLink;

namespace mini {

class ChartWidget;
class TableWidget;

/* A list to pick from, drawn like the web UI's. */
class Picker final : public QComboBox {
  Q_OBJECT

 public:
  explicit Picker(const Look& look, QWidget* parent);

  /* Without telling anyone that the pick has changed. */
  void show(const rust::Vec<rust::String>& names, int current);

 protected:
  void paintEvent(QPaintEvent* event) override;

 private:
  const Look& m_look;
};

class MiniWindow final : public QWidget {
  Q_OBJECT

 public:
  MiniWindow(rust::Box<Monitor> monitor, TrayLink* link);

  /* Shows what the daemon threads have changed. */
  void refresh();

 protected:
  void closeEvent(QCloseEvent* event) override;
  void showEvent(QShowEvent* event) override;

 private:
  void readDesktop();
  void applyLook();
  void describeChart();
  /* Ends the program for another reason than the user closing the window. */
  void leave();
  void handleTrayMessage(const QString& command, const QString& argument);

  rust::Box<Monitor> m_monitor;
  TrayLink* m_link;
  Colors m_colors;
  Look m_look;
  QWidget* m_toolbar;
  QWidget* m_logo;
  Picker* m_dashboards;
  Picker* m_modes;
  QPushButton* m_full;
  QStackedWidget* m_pages;
  ChartWidget* m_chart;
  TableWidget* m_table;
  QWidget* m_notice;
  QLabel* m_message;
  QPushButton* m_open;
  bool m_leaving{false};
};

}  // namespace mini

#endif  // MINI_WINDOW_H

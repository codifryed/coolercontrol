// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef TABLE_WIDGET_H
#define TABLE_WIDGET_H

#include <QTableWidget>

#include "coolercontrol-mini/src/bridge.rs.h"
#include "look.h"

namespace mini {

/* A dashboard as a table of readings. */
class TableWidget final : public QTableWidget {
  Q_OBJECT

 public:
  TableWidget(const Monitor& monitor, const Look& look, QWidget* parent);

  void refresh();
  void applyLook();

 private:
  void setCell(int row, int column, const QString& text);

  const Monitor& m_monitor;
  const Look& m_look;
};

}  // namespace mini

#endif  // TABLE_WIDGET_H

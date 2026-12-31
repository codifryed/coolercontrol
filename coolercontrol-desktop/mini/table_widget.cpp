// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "table_widget.h"

#include <QHeaderView>
#include <QPainter>

namespace mini {

namespace {

enum Column { CHANNEL, CURRENT, RANGE, AVERAGE, COLUMN_COUNT };

QPixmap marker(const QColor& color, const double rem, const double ratio) {
  const QSizeF size(rem, rem);
  QPixmap pixmap((size * ratio).toSize());
  pixmap.setDevicePixelRatio(ratio);
  pixmap.fill(Qt::transparent);
  QPainter painter(&pixmap);
  painter.fillRect(QRectF(0.0, rem * 0.4, rem * 0.85, rem * 0.2), color);
  return pixmap;
}

}  // namespace

TableWidget::TableWidget(const Monitor& monitor, const Look& look, QWidget* parent)
    : QTableWidget(0, COLUMN_COUNT, parent), m_monitor(monitor), m_look(look) {
  setHorizontalHeaderLabels(
      {toQString(monitor.text("channel", "Channel")), toQString(monitor.text("current", "Current")),
       toQString(monitor.text("range", "Range")), toQString(monitor.text("average", "Average"))});
  setEditTriggers(NoEditTriggers);
  setSelectionMode(NoSelection);
  setFocusPolicy(Qt::NoFocus);
  setShowGrid(false);
  setWordWrap(false);
  setVerticalScrollMode(ScrollPerPixel);
  setHorizontalScrollBarPolicy(Qt::ScrollBarAlwaysOff);
  verticalHeader()->hide();
  horizontalHeader()->setSectionsClickable(false);
  horizontalHeader()->setDefaultAlignment(Qt::AlignLeft | Qt::AlignVCenter);
  horizontalHeader()->setSectionResizeMode(QHeaderView::ResizeToContents);
  horizontalHeader()->setSectionResizeMode(CHANNEL, QHeaderView::Stretch);
}

void TableWidget::applyLook() {
  // Built again by the next refresh, in the new colours.
  setRowCount(0);
}

void TableWidget::setCell(const int row, const int column, const QString& text) {
  auto* cell = item(row, column);
  if (cell == nullptr) {
    cell = new QTableWidgetItem;
    if (column == CURRENT) {
      cell->setFont(m_look.font(1.0, true));
    } else if (column == RANGE) {
      cell->setFont(m_look.numericFont(1.0));
    }
    setItem(row, column, cell);
  }
  if (cell->text() != text) {
    cell->setText(text);
  }
}

void TableWidget::refresh() {
  const auto rows = m_monitor.table();
  auto count = static_cast<int>(rows.size());
  for (const auto& row : rows) {
    count += row.device.empty() ? 0 : 1;
  }
  if (rowCount() != count) {
    // Another set of rows. Between two readings only the texts change.
    clearSpans();
    clearContents();
    setRowCount(count);
  }
  const auto rowHeight = qRound(2.5 * m_look.rem);
  auto index = 0;
  for (const auto& row : rows) {
    if (!row.device.empty()) {
      setCell(index, CHANNEL, toQString(row.device));
      auto* title = item(index, CHANNEL);
      title->setFont(m_look.font(1.125, true));
      title->setForeground(row.device_color == 0 ? m_look.text
                                                 : QColor::fromRgba(row.device_color));
      title->setTextAlignment(Qt::AlignLeft | Qt::AlignBottom);
      setSpan(index, CHANNEL, 1, COLUMN_COUNT);
      setRowHeight(index, qRound(3.25 * m_look.rem));
      ++index;
    }
    const auto unit = " " + toQString(row.unit);
    const auto label = toQString(row.label);
    setCell(index, CHANNEL, label);
    if (!label.isEmpty()) {
      item(index, CHANNEL)
          ->setIcon(marker(QColor::fromRgba(row.color), m_look.rem, devicePixelRatioF()));
    }
    setCell(index, CURRENT, toQString(row.current) + unit);
    setCell(index, RANGE, toQString(row.min) + " - " + toQString(row.max) + unit);
    setCell(index, AVERAGE, toQString(row.average) + unit);
    setRowHeight(index, rowHeight);
    ++index;
  }
}

}  // namespace mini

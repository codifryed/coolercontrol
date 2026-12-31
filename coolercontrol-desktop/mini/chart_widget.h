// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef CHART_WIDGET_H
#define CHART_WIDGET_H

#include <QPixmap>
#include <QPointF>
#include <QWidget>
#include <optional>

#include "coolercontrol-mini/src/bridge.rs.h"
#include "look.h"

namespace mini {

/* A dashboard's time chart, with the values near the pointer. */
class ChartWidget final : public QWidget {
  Q_OBJECT

 public:
  ChartWidget(const Monitor& monitor, const Look& look, QWidget* parent);

  /* After new readings, another dashboard or another theme. */
  void refresh(double lineWidth);

 protected:
  void paintEvent(QPaintEvent* event) override;
  void resizeEvent(QResizeEvent* event) override;
  void mouseMoveEvent(QMouseEvent* event) override;
  void mousePressEvent(QMouseEvent* event) override;
  void leaveEvent(QEvent* event) override;

 private:
  void drawChart(QPainter& painter);
  void drawCurves(QPainter& painter, const Chart& chart) const;
  void drawTimeAxis(QPainter& painter) const;
  double axisWidth(const Axis& axis, double titleRems) const;
  void drawValueAxis(QPainter& painter, const Axis& axis, double x, bool left, double width) const;
  void drawColumn(QPainter& painter, const Hover& hover) const;
  void drawValues(QPainter& painter, const rust::Vec<HoverRow>& rows) const;

  const Monitor& m_monitor;
  const Look& m_look;
  double m_lineWidth;
  // Only while the pointer is on the chart. It takes as much memory as the window itself.
  QPixmap m_chart;
  QRectF m_plot;
  std::optional<QPointF> m_pointer;
  bool m_showAll;
};

}  // namespace mini

#endif  // CHART_WIDGET_H

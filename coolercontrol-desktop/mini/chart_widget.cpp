// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "chart_widget.h"

#include <QFontMetricsF>
#include <QLineF>
#include <QList>
#include <QMouseEvent>
#include <QPainter>
#include <QPolygonF>
#include <algorithm>
#include <cmath>
#include <numeric>
#include <optional>

namespace mini {

namespace {

// Sizes from the web UI's chart, in its base font size.
constexpr double AXIS_TEXT = 0.875;
constexpr double AXIS_SIZE = 2.5;
constexpr double PERCENT_TITLE = 1.4;
constexpr double FREQUENCY_TITLE = 2.9;
constexpr double WATTS_TITLE = 1.4;
constexpr double TIME_AXIS_SIZE = 2.0;
constexpr double MARGIN = 0.5;
constexpr double TICK_PX = 5.0;
constexpr double TICK_GAP_PX = 3.0;
constexpr double POINTER_GAP_PX = 10.0;
constexpr double COLUMN_MIN_PX = 5.0;
// Half of a line at the plot's edge is outside of it, and should still be easy to point at.
constexpr double EDGE_REACH_PX = 5.0;

/* The part of a line between two heights, or nothing. */
std::optional<QLineF> clipped(const QLineF& line, const double top, const double bottom) {
  auto from = 0.0;
  auto to = 1.0;
  if (line.dy() == 0.0) {
    to = line.y1() >= top && line.y1() <= bottom ? 1.0 : 0.0;
  } else {
    // How far along the line it crosses each height, as a fraction of its length.
    const auto atTop = (top - line.y1()) / line.dy();
    const auto atBottom = (bottom - line.y1()) / line.dy();
    from = std::max(from, std::min(atTop, atBottom));
    to = std::min(to, std::max(atTop, atBottom));
  }
  if (!(from < to)) {
    return std::nullopt;
  }
  return QLineF(line.pointAt(from), line.pointAt(to));
}

/* The pieces of a line to draw between two heights, for dash and gap lengths in the line's own
 * units.
 *
 * Qt can dash and join a whole line itself, but it then smooths the line as one large shape. With a
 * full chart on a 4K display that took a tenth of a CPU core. It has a much faster way to draw
 * separate pieces. */
QList<QLineF> pieces(const QPolygonF& line, const rust::Vec<double>& dash, const double top,
                     const double bottom) {
  QList<QLineF> result;
  const auto pattern = std::accumulate(dash.begin(), dash.end(), 0.0);
  auto travelled = 0.0;  // along the line, so that the dashes go on around its corners
  for (qsizetype i = 0; i + 1 < line.size(); ++i) {
    const QLineF whole(line[i], line[i + 1]);
    const auto before = travelled;
    travelled += whole.length();
    // A reading far off the scale would otherwise leave a great many dashes outside the chart.
    const auto part = clipped(whole, top, bottom);
    if (!part.has_value()) {
      continue;
    }
    if (dash.empty()) {
      result << *part;
      continue;
    }
    const auto length = part->length();
    // Negative by how far into the pattern this part begins.
    auto start = -std::fmod(before + QLineF(whole.p1(), part->p1()).length(), pattern);
    for (std::size_t index = 0; start < length; index = (index + 1) % dash.size()) {
      const auto end = start + dash[index];
      // Even entries are dashes, odd ones gaps.
      if (index % 2 == 0 && end > 0.0) {
        result << QLineF(part->pointAt(std::max(start, 0.0) / length),
                         part->pointAt(std::min(end, length) / length));
      }
      start = end;
    }
  }
  return result;
}

}  // namespace

ChartWidget::ChartWidget(const Monitor& monitor, const Look& look, QWidget* parent)
    : QWidget(parent), m_monitor(monitor), m_look(look), m_lineWidth(1.0), m_showAll(false) {
  setMouseTracking(true);
  // paintEvent fills the whole widget, so Qt need not paint the windows behind it first.
  setAttribute(Qt::WA_OpaquePaintEvent);
}

void ChartWidget::refresh(const double lineWidth) {
  m_lineWidth = lineWidth;
  m_chart = {};
  update();
}

void ChartWidget::resizeEvent(QResizeEvent* event) {
  m_chart = {};
  QWidget::resizeEvent(event);
}

void ChartWidget::mouseMoveEvent(QMouseEvent* event) {
  m_pointer = event->position();
  update();
}

void ChartWidget::mousePressEvent(QMouseEvent* event) {
  // As in the web UI, Ctrl and a click switch between the lines at the pointer and all of them.
  if (event->button() == Qt::LeftButton && event->modifiers().testFlag(Qt::ControlModifier)) {
    m_showAll = !m_showAll;
    update();
  }
}

void ChartWidget::leaveEvent(QEvent* event) {
  m_pointer.reset();
  update();
  QWidget::leaveEvent(event);
}

void ChartWidget::paintEvent(QPaintEvent* event) {
  Q_UNUSED(event)
  QPainter painter(this);
  painter.fillRect(rect(), m_look.background);
  if (!m_pointer.has_value()) {
    m_chart = {};
    drawChart(painter);
    return;
  }
  // The pointer moves far more often than readings arrive, so then the chart is kept.
  if (m_chart.isNull() || m_chart.devicePixelRatio() != devicePixelRatioF()) {
    m_chart = QPixmap((QSizeF(size()) * devicePixelRatioF()).toSize());
    m_chart.setDevicePixelRatio(devicePixelRatioF());
    m_chart.fill(Qt::transparent);
    QPainter chartPainter(&m_chart);
    drawChart(chartPainter);
  }
  if (!m_plot.adjusted(0.0, -EDGE_REACH_PX, 0.0, EDGE_REACH_PX).contains(*m_pointer)) {
    painter.drawPixmap(0, 0, m_chart);
    return;
  }
  const auto hover = m_monitor.hover((m_pointer->x() - m_plot.left()) / m_plot.width(),
                                     (m_pointer->y() - m_plot.top()) / m_plot.height(), m_showAll);
  drawColumn(painter, hover);
  painter.drawPixmap(0, 0, m_chart);
  drawValues(painter, hover.rows);
}

void ChartWidget::drawChart(QPainter& painter) {
  const auto rem = m_look.rem;
  const auto margin = MARGIN * rem;
  const auto top = margin + AXIS_TEXT * rem / 2.0;
  const auto bottom = height() - margin - TIME_AXIS_SIZE * rem;
  if (bottom - top < rem) {
    m_plot = {};
    return;
  }
  const auto chart = m_monitor.chart(bottom - top);
  const auto percentWidth = axisWidth(chart.percent, PERCENT_TITLE);
  const auto frequencyWidth = axisWidth(chart.frequency, FREQUENCY_TITLE);
  const auto wattsWidth = axisWidth(chart.watts, WATTS_TITLE);
  // Room for half a time label where there is no axis.
  const auto edge = [rem](const double width) { return width > 0.0 ? width : 1.5 * rem; };
  m_plot = QRectF(QPointF(margin + edge(percentWidth), top),
                  QPointF(width() - margin - edge(frequencyWidth + wattsWidth), bottom));
  if (m_plot.width() < rem) {
    return;
  }
  painter.setFont(m_look.font(AXIS_TEXT));
  const auto& gridAxis = chart.percent.shown     ? chart.percent
                         : chart.frequency.shown ? chart.frequency
                                                 : chart.watts;
  QPen grid(m_look.border, 1.0);
  grid.setDashPattern({1.0, 2.0});
  grid.setCapStyle(Qt::FlatCap);
  painter.setPen(grid);
  for (const auto& tick : gridAxis.ticks) {
    const auto y = m_plot.top() + tick.at * m_plot.height();
    painter.drawLine(QPointF(m_plot.left(), y), QPointF(m_plot.right(), y));
  }
  drawTimeAxis(painter);
  drawCurves(painter, chart);
  drawValueAxis(painter, chart.percent, m_plot.left(), true, percentWidth);
  drawValueAxis(painter, chart.frequency, m_plot.right(), false, frequencyWidth);
  drawValueAxis(painter, chart.watts, m_plot.right() + frequencyWidth, false, wattsWidth);
}

void ChartWidget::drawCurves(QPainter& painter, const Chart& chart) const {
  painter.save();
  // Half a line more, or a line at the plot's edge would look thinner than the others.
  painter.setClipRect(m_plot.adjusted(0.0, -m_lineWidth / 2.0, 0.0, m_lineWidth / 2.0));
  painter.setRenderHint(QPainter::Antialiasing);
  for (const auto& curve : chart.curves) {
    QPolygonF line;
    line.reserve(static_cast<qsizetype>(curve.points.size() / 2));
    for (std::size_t i = 0; i + 1 < curve.points.size(); i += 2) {
      line << QPointF(m_plot.left() + curve.points[i] * m_plot.width(),
                      m_plot.top() + curve.points[i + 1] * m_plot.height());
    }
    QPen pen(QColor::fromRgba(curve.color), m_lineWidth);
    // Square ends close the corners of a solid line. They would fill the gaps of a dashed one.
    pen.setCapStyle(curve.dash.empty() ? Qt::SquareCap : Qt::FlatCap);
    painter.setPen(pen);
    painter.drawLines(
        pieces(line, curve.dash, m_plot.top() - m_lineWidth, m_plot.bottom() + m_lineWidth));
  }
  painter.restore();
}

void ChartWidget::drawTimeAxis(QPainter& painter) const {
  const auto grid = painter.pen();
  const auto textHeight = QFontMetricsF(painter.font()).height();
  for (const auto& tick : m_monitor.time_ticks(m_plot.width(), m_look.rem)) {
    const auto x = m_plot.left() + tick.at * m_plot.width();
    painter.setPen(grid);
    painter.drawLine(QPointF(x, m_plot.top()), QPointF(x, m_plot.bottom()));
    painter.setPen(m_look.text);
    painter.drawLine(QPointF(x, m_plot.bottom()), QPointF(x, m_plot.bottom() + TICK_PX));
    const auto half = 4.0 * m_look.rem;
    painter.drawText(
        QRectF(x - half, m_plot.bottom() + TICK_PX + TICK_GAP_PX, half * 2.0, textHeight),
        Qt::AlignHCenter | Qt::AlignTop, toQString(tick.label));
  }
  painter.setPen(m_look.textSecondary);
  painter.drawLine(m_plot.bottomLeft(), m_plot.bottomRight());
}

double ChartWidget::axisWidth(const Axis& axis, const double titleRems) const {
  if (!axis.shown) {
    return 0.0;
  }
  // Sized for four digits. Longer labels widen it.
  const QFontMetricsF metrics(m_look.font(AXIS_TEXT));
  auto widest = metrics.horizontalAdvance("0000");
  const auto usual = widest;
  for (const auto& tick : axis.ticks) {
    widest = std::max(widest, metrics.horizontalAdvance(toQString(tick.label)));
  }
  return std::ceil((AXIS_SIZE + titleRems) * m_look.rem + widest - usual);
}

void ChartWidget::drawValueAxis(QPainter& painter, const Axis& axis, const double x,
                                const bool left, const double width) const {
  if (!axis.shown) {
    return;
  }
  const auto outward = left ? -1.0 : 1.0;
  const auto textHeight = QFontMetricsF(painter.font()).height();
  painter.setPen(m_look.textSecondary);
  painter.drawLine(QPointF(x, m_plot.top()), QPointF(x, m_plot.bottom()));
  for (const auto& tick : axis.ticks) {
    const auto y = m_plot.top() + tick.at * m_plot.height();
    painter.setPen(m_look.textSecondary);
    painter.drawLine(QPointF(x, y), QPointF(x + outward * TICK_PX, y));
    painter.setPen(m_look.text);
    const auto start = x + outward * (TICK_PX + TICK_GAP_PX);
    const QRectF label(left ? start - width : start, y - textHeight / 2.0, width, textHeight);
    painter.drawText(label, (left ? Qt::AlignRight : Qt::AlignLeft) | Qt::AlignVCenter,
                     toQString(tick.label));
  }
  painter.save();
  painter.translate(x + outward * (width - textHeight / 2.0), m_plot.center().y());
  painter.rotate(outward * 90.0);
  painter.drawText(QRectF(-m_plot.height() / 2.0, -textHeight / 2.0, m_plot.height(), textHeight),
                   Qt::AlignCenter, toQString(axis.title));
  painter.restore();
}

/* The reading at the pointer, and in it the part whose lines are listed. Behind the lines, with the
 * web UI's sizes and shades. */
void ChartWidget::drawColumn(QPainter& painter, const Hover& hover) const {
  const auto width = std::round(std::max(hover.column_width * m_plot.width(), COLUMN_MIN_PX));
  const auto left = std::round(m_plot.left() + hover.column * m_plot.width() - width / 2.0);
  const QRectF column(left, m_plot.top(), width, m_plot.height());
  const QRectF target(left, m_plot.top() + hover.target_top * m_plot.height(), width,
                      hover.target_height * m_plot.height());
  auto color = m_look.accent;
  color.setAlphaF(0.1F);
  painter.fillRect(column.intersected(m_plot), color);
  color.setAlphaF(0.3F);
  painter.fillRect(target.intersected(m_plot), color);
}

void ChartWidget::drawValues(QPainter& painter, const rust::Vec<HoverRow>& rows) const {
  if (rows.empty()) {
    return;
  }
  painter.setRenderHint(QPainter::Antialiasing);
  painter.setFont(m_look.font(1.0));
  const QFontMetricsF metrics(painter.font());
  const auto padding = 0.5 * m_look.rem;
  const auto marker = 1.25 * m_look.rem;
  auto labelWidth = 0.0;
  auto valueWidth = 0.0;
  for (const auto& row : rows) {
    labelWidth = std::max(labelWidth, metrics.horizontalAdvance(toQString(row.label)));
    valueWidth = std::max(valueWidth, metrics.horizontalAdvance(toQString(row.value)));
  }
  labelWidth += padding;
  const auto rowHeight = metrics.height();
  const QSizeF size(marker + labelWidth + valueWidth + 2.0 * padding,
                    rowHeight * static_cast<double>(rows.size()) + 2.0 * padding);
  // Beside the pointer, on the side that has room, and never past the widget's edges.
  const auto place = [](const double at, const double length, const double end) {
    const auto after = at + POINTER_GAP_PX;
    const auto start = after + length <= end ? after : at - POINTER_GAP_PX - length;
    return std::max(0.0, std::min(start, end - length));
  };
  const QRectF box(QPointF(place(m_pointer->x(), size.width(), width()),
                           place(m_pointer->y(), size.height(), height())),
                   size);
  auto background = m_look.background;
  background.setAlphaF(0.94F);
  painter.setPen(m_look.border);
  painter.setBrush(background);
  painter.drawRoundedRect(box.adjusted(0.5, 0.5, -0.5, -0.5), padding, padding);
  auto y = box.top() + padding;
  for (const auto& row : rows) {
    const auto x = box.left() + padding;
    painter.setPen(QPen(QColor::fromRgba(row.color), 2.0));
    painter.drawLine(QPointF(x, y + rowHeight / 2.0),
                     QPointF(x + marker - padding, y + rowHeight / 2.0));
    painter.setPen(m_look.text);
    painter.drawText(QPointF(x + marker, y + metrics.ascent()), toQString(row.label));
    painter.drawText(QPointF(x + marker + labelWidth, y + metrics.ascent()), toQString(row.value));
    y += rowHeight;
  }
}

}  // namespace mini

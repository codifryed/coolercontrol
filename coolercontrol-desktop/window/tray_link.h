// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef TRAY_LINK_H
#define TRAY_LINK_H

#include <QLocalSocket>
#include <QObject>

/*
  The window's side of its connection to the tray, one message per line. The messages are
  listed in client/src/link.rs. The connection is this process's standard input, and its end
  means that the tray is gone.
*/
class TrayLink final : public QObject {
  Q_OBJECT

 public:
  explicit TrayLink(QObject* parent = nullptr);

  // Takes over standard input. Call before the web engine starts its child processes, which
  // would inherit it and keep the connection open after this process ends.
  bool open();

  [[nodiscard]] bool isOpen() const;

  void send(const QString& message);

  // Hands over what is still queued, for the last message before the process ends.
  void flush();

 signals:
  void received(const QString& command, const QString& argument);

  void closed();

 private:
  QLocalSocket* m_socket;
};

#endif  // TRAY_LINK_H

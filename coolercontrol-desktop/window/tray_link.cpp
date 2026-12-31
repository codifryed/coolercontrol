// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "tray_link.h"

#include <fcntl.h>
#include <unistd.h>

#include <QDebug>
#include <algorithm>

TrayLink::TrayLink(QObject* parent) : QObject(parent), m_socket(new QLocalSocket(this)) {
  connect(m_socket, &QLocalSocket::readyRead, this, [this]() {
    while (m_socket->canReadLine()) {
      const auto line = QString::fromUtf8(m_socket->readLine()).trimmed();
      const auto space = line.indexOf(' ');
      emit received(space < 0 ? line : line.left(space),
                    space < 0 ? QString() : line.mid(space + 1));
    }
  });
  connect(m_socket, &QLocalSocket::disconnected, this, &TrayLink::closed);
}

bool TrayLink::open() {
  const auto fd = fcntl(STDIN_FILENO, F_DUPFD_CLOEXEC, STDERR_FILENO + 1);
  const auto null = ::open("/dev/null", O_RDONLY | O_CLOEXEC);
  if (fd < 0 || null < 0 || dup2(null, STDIN_FILENO) < 0) {
    qCritical() << "Could not take over the connection to the tray.";
    return false;
  }
  ::close(null);
  if (!m_socket->setSocketDescriptor(fd)) {
    qCritical() << "Standard input is not the tray's socket:" << m_socket->errorString();
    return false;
  }
  return true;
}

bool TrayLink::isOpen() const { return m_socket->state() == QLocalSocket::ConnectedState; }

void TrayLink::send(const QString& message) {
  if (!isOpen()) {
    return;
  }
  // A line break in a name from the daemon would smuggle in a second message.
  if (std::any_of(message.begin(), message.end(),
                  [](const QChar c) { return c.category() == QChar::Other_Control; })) {
    qWarning() << "Not passing on a message with control characters.";
    return;
  }
  m_socket->write(message.toUtf8() + '\n');
}

void TrayLink::flush() {
  if (isOpen()) {
    m_socket->waitForBytesWritten(1000);
  }
}

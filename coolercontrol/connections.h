// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef CONNECTIONS_H
#define CONNECTIONS_H

#include <QList>
#include <QString>

#include "constants.h"

/*
  Which daemon is live is deliberately not stored here. It stays in the flat
  daemonAddress/daemonPort/daemonSSLEnabled/tlsStrict keys, and currentIndex() is the
  saved entry addressing that daemon. So every getDaemonUrl() caller is untouched, there
  is no index to repair when the list is reordered or shortened, and an older build
  still reads the flat keys and works.

  Entries are identified by host:port, the same identity tls_trust and the tray's pinned
  sensors key on. That is why a duplicate host:port is refused: two entries would
  otherwise share one machine's pins, sensors and token.
*/
namespace connections {

struct Connection {
  QString name;  // empty means "show host:port"
  QString host;
  int port{DEFAULT_DAEMON_PORT};
  bool sslEnabled{DEFAULT_DAEMON_SSL_ENABLED};
  bool tlsStrict{false};
};

/// Names are not compared: renaming an entry must not cost a reconnect.
bool sameConnection(const Connection& lhs, const Connection& rhs);

/// Never empty once ensureMigrated() has run.
QList<Connection> all();

/// Drops entries with no host and any duplicate host:port.
void saveAll(const QList<Connection>& list);

void upsert(const Connection& connection);

Connection current();

/// Index into all() of the live connection, or -1 when it is not saved.
int currentIndex();

/// The caller owns the reload.
void setCurrent(const Connection& connection);

QString displayName(const Connection& connection);

/// Folds the flat keys into a one-entry list on first run. Idempotent, and must run
/// before anything reads the list.
void ensureMigrated();

}  // namespace connections

#endif  // CONNECTIONS_H

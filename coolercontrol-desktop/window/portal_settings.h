// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef PORTAL_SETTINGS_H
#define PORTAL_SETTINGS_H

#include <QString>
#include <QVariant>

class QObject;

namespace portal_settings {

// An invalid QVariant when the portal or the key is missing.
QVariant read(const QString& nameSpace, const QString& key);

// `slot` must take (QString nameSpace, QString key, QDBusVariant value).
void connectChanged(QObject* receiver, const char* slot);

}  // namespace portal_settings

#endif  // PORTAL_SETTINGS_H

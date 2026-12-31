// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "portal_settings.h"

#include <QDBusConnection>
#include <QDBusInterface>
#include <QDBusReply>
#include <QDBusVariant>

namespace portal_settings {

namespace {

constexpr auto PORTAL_SERVICE = "org.freedesktop.portal.Desktop";
constexpr auto PORTAL_PATH = "/org/freedesktop/portal/desktop";
constexpr auto PORTAL_SETTINGS = "org.freedesktop.portal.Settings";

}  // namespace

/*
  ReadOne arrived with Settings version 2. Older portals only have Read, which wraps
  its answer in a second variant, so both shapes are unwrapped here rather than
  assuming a version.
*/
QVariant read(const QString& nameSpace, const QString& key) {
  QDBusInterface portal(PORTAL_SERVICE, PORTAL_PATH, PORTAL_SETTINGS,
                        QDBusConnection::sessionBus());
  if (!portal.isValid()) {
    return {};
  }
  const QDBusReply<QDBusVariant> one = portal.call("ReadOne", nameSpace, key);
  if (one.isValid()) {
    return one.value().variant();
  }
  const QDBusReply<QDBusVariant> legacy = portal.call("Read", nameSpace, key);
  if (!legacy.isValid()) {
    return {};
  }
  const auto inner = legacy.value().variant();
  return inner.canConvert<QDBusVariant>() ? inner.value<QDBusVariant>().variant() : inner;
}

void connectChanged(QObject* receiver, const char* slot) {
  QDBusConnection::sessionBus().connect(QLatin1String(PORTAL_SERVICE), QLatin1String(PORTAL_PATH),
                                        QLatin1String(PORTAL_SETTINGS),
                                        QStringLiteral("SettingChanged"), receiver, slot);
}

}  // namespace portal_settings

// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#include "notifier.h"

#include <QDBusArgument>
#include <QDBusConnection>
#include <QDBusMessage>
#include <QDebug>
#include <QImage>

static const QString APP_NAME = QStringLiteral("CoolerControl");
static const QString APP_ID = QStringLiteral("org.coolercontrol.CoolerControl");
static const QString DBUS_SERVICE = QStringLiteral("org.freedesktop.Notifications");
static const QString DBUS_PATH = QStringLiteral("/org/freedesktop/Notifications");
static const QString DBUS_INTERFACE = QStringLiteral("org.freedesktop.Notifications");

static const QString ICON_RESOURCE_TRIGGERED = QStringLiteral(":/icons/alert-triggered.png");
static const QString ICON_RESOURCE_RESOLVED = QStringLiteral(":/icons/alert-resolved.png");
static const QString ICON_RESOURCE_ERROR = QStringLiteral(":/icons/alert-error.png");
static const QString ICON_RESOURCE_INFO = QStringLiteral(":/icons/information.png");
static const QString ICON_RESOURCE_SHUTDOWN = QStringLiteral(":/icons/shutdown.png");

static QString iconResourcePath(int icon) {
  switch (icon) {
    case 1:
      return ICON_RESOURCE_TRIGGERED;
    case 2:
      return ICON_RESOURCE_RESOLVED;
    case 3:
      return ICON_RESOURCE_ERROR;
    case 5:
      return ICON_RESOURCE_SHUTDOWN;
    default:
      return ICON_RESOURCE_INFO;
  }
}

// Freedesktop "image-data" hint, a (iiibiiay) struct: width, height, rowstride, has_alpha,
// bits_per_sample, channels, row-major RGBA8888 pixels. Inline pixels need no icon theme or
// file path lookup on the notification server.
static QVariant buildImageData(int icon) {
  const QImage img(iconResourcePath(icon));
  if (img.isNull()) {
    qWarning() << "Failed to load notification icon resource for icon:" << icon;
    return {};
  }
  const QImage rgba = img.convertToFormat(QImage::Format_RGBA8888);
  const int width = rgba.width();
  const int height = rgba.height();
  const int channels = 4;
  const int bitsPerSample = 8;
  const bool hasAlpha = true;
  const int rowstride = width * channels;
  const QByteArray pixelData(reinterpret_cast<const char*>(rgba.constBits()), rgba.sizeInBytes());

  QDBusArgument arg;
  arg.beginStructure();
  arg << width << height << rowstride << hasAlpha << bitsPerSample << channels << pixelData;
  arg.endStructure();
  return QVariant::fromValue(arg);
}

static bool isGnome() {
  const QString desktop = qEnvironmentVariable("XDG_CURRENT_DESKTOP").toLower();
  return desktop.contains(QLatin1String("gnome"));
}

// Notify(app_name, replaces_id, app_icon, summary, body, actions, hints, expire_timeout),
// signature susssasa{sv}i, per the Freedesktop Notifications spec.
void Notifier::send(const QString& summary, const QString& body, int icon, bool audio,
                    int urgency) {
  QDBusMessage msg = QDBusMessage::createMethodCall(DBUS_SERVICE, DBUS_PATH, DBUS_INTERFACE,
                                                    QStringLiteral("Notify"));
  const uint replaceId = 0;
  const QStringList actions;
  QVariantMap hints;

  if (!isGnome()) {
    // GNOME misbehaves when desktop-entry is set; KDE needs it to persist notifications.
    hints[QStringLiteral("desktop-entry")] = APP_ID;
  }
  // KDE keeps a notification in its history only with this hint.
  hints[QStringLiteral("resident")] = true;

  if (icon >= 1 && icon <= 5) {
    const QVariant imageData = buildImageData(icon);
    if (imageData.isValid()) {
      hints[QStringLiteral("image-data")] = imageData;
    }
  } else {
    hints[QStringLiteral("image-path")] = APP_ID;
  }

  if (audio) {
    hints[QStringLiteral("sound-name")] = QStringLiteral("alarm-clock-elapsed");
  }
  // Freedesktop urgency hint is a single byte: 0=low, 1=normal, 2=critical.
  hints[QStringLiteral("urgency")] = static_cast<uchar>(qBound(0, urgency, 2));

  const int expireTimeout = -1;
  // Notification servers parse limited HTML markup in the body (fd.o spec).
  // Escape it so user-defined names cannot inject markup. The summary is
  // plain text per spec and stays unescaped.
  msg << APP_NAME << replaceId << APP_ID << summary << body.toHtmlEscaped() << actions << hints
      << expireTimeout;

  const QDBusMessage reply = QDBusConnection::sessionBus().call(msg, QDBus::NoBlock);
  if (reply.type() == QDBusMessage::ErrorMessage) {
    qWarning() << "D-Bus notification failed:" << reply.errorMessage();
  }
}

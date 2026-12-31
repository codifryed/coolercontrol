// SPDX-FileCopyrightText: 2025 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

#ifndef CONSTANTS_H
#define CONSTANTS_H

#include <string>

const std::string COOLER_CONTROL_VERSION = "5.2.1";
const std::string APP_ID = "org.coolercontrol.CoolerControl";
const std::string SETTING_DAEMON_ADDRESS = "daemonAddress";
const std::string SETTING_DAEMON_PORT = "daemonPort";
const std::string SETTING_DAEMON_SSL_ENABLED = "daemonSSLEnabled";
const std::string SETTING_START_IN_TRAY = "startInTray";
const std::string SETTING_STARTUP_DELAY = "startupDelay";
const std::string SETTING_CLOSE_TO_TRAY = "closeToTray";
const std::string SETTING_ZOOM_FACTOR = "zoomFactor";
const std::string SETTING_WINDOW_GEOMETRY = "windowGeometry";
// Pre-4.4 single-daemon keys. Read once on upgrade, then removed: see loadAccessToken.
const std::string SETTING_ACCESS_TOKEN = "accessToken";
const std::string SETTING_ACCESS_TOKEN_ID = "accessTokenId";
// A token belongs to the daemon that minted it, so both are kept per host:port. Two
// groups rather than one nested pair, so neither name is a prefix of the other and a
// QSettings::remove of either cannot take the other's subtree with it.
const std::string SETTING_GROUP_ACCESS_TOKENS = "daemonAccessTokens";
const std::string SETTING_GROUP_ACCESS_TOKEN_IDS = "daemonAccessTokenIds";
// Strings the UI pushes over IPC for the tray and for Qt-rendered dialogs.
const std::string SETTING_GROUP_TRANSLATIONS = "translations";
// Set only once an answer is remembered, not each time the prompt is shown.
const std::string SETTING_CLOSE_PROMPT_SHOWN = "closePromptShown";
// Pinned sensors belong to one daemon, so they are stored per host:port under this
// group. The name differs from the legacy key below on purpose: QSettings::remove takes
// a whole subtree, so sharing the name would wipe every other daemon on each write.
const std::string SETTING_GROUP_PINNED_SENSORS = "trayPinnedSensors";
const std::string SETTING_PINNED_SENSORS_LEGACY = "pinnedSensors";
// Off by default: the daemon ships a self-signed certificate and the common case is a
// loopback connection.
const std::string SETTING_TLS_STRICT = "tlsStrict";
const std::string SETTING_GROUP_TLS_PINS = "tlsPins";
// Which entry is live is not stored here: see connections.h.
const std::string SETTING_GROUP_CONNECTIONS = "daemonConnections";
const std::string DEFAULT_DAEMON_ADDRESS = "localhost";
constexpr int DEFAULT_DAEMON_PORT = 11987;
constexpr bool DEFAULT_DAEMON_SSL_ENABLED = true;
constexpr int DEFAULT_CONNECTION_TIMEOUT_MS = 8000;
// Spaced so startup does not hit the daemon with many requests at once alongside the UI.
constexpr int DEFAULT_CONNECTION_RETRY_INTERVAL_MS = 2000;
// How long the window stays hidden before its process ends. Above the UI's own 7s
// stale-history threshold, so a quick return never sees old history.
constexpr int HIDDEN_QUIT_DELAY_MS = 10000;
constexpr int WINDOW_LOCK_TIMEOUT_MS = 10000;
// How long after a UI load the desktop bridge must be up. The UI connects it on mount,
// before any login, so this only trips when the bridge failed outright.
constexpr int UI_BRIDGE_CHECK_DELAY_MS = 15000;
const std::string WEBENGINE_PROFILE_NAME = "coolercontrol";
const std::string ENDPOINT_HEALTH = "/health";
// Unauthenticated, and answers {"shake": true}. Used to confirm the configured address
// really is a CoolerControl daemon before rendering whatever is there.
const std::string ENDPOINT_HANDSHAKE = "/handshake";
const std::string ENDPOINT_TOKENS = "/tokens";
// Shown in the UI's token list. Kept stable so a re-provision replaces the old entry
// rather than accumulating one per launch.
const std::string ACCESS_TOKEN_LABEL = "CoolerControl Desktop";

#endif  // CONSTANTS_H

// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the desktop programs share: the settings the window saves, the connection to the daemon,
//! and the socket between the tray and the window it starts.

pub mod api;
pub mod connection;
mod ini;
pub mod json_file;
pub mod link;
pub mod logger;
pub mod settings;
pub mod sse;
pub mod tls;
pub mod ui_settings;

pub const APP_ID: &str = "org.coolercontrol.CoolerControl";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

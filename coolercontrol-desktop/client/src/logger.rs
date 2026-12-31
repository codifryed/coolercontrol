// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use chrono::Local;
use log::{Level, LevelFilter, Log, Metadata, Record};
use std::ops::Not;

struct StderrLogger;

/// The same line format as the window, whose output lands in the same place.
impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        // Not ureq's: at debug level it logs request headers, and with them the access token.
        let target = metadata.target();
        target.starts_with("coolercontrol") || target.starts_with("ksni")
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()).not() {
            return;
        }
        let color = match record.level() {
            Level::Error => 31,
            Level::Warn => 33,
            Level::Info => 32,
            Level::Debug | Level::Trace => 34,
        };
        eprintln!(
            "{} coolercontrol \x1b[0;{color}m{}\x1b[0m [{}]: {}",
            Local::now().format("%H:%M:%S"),
            record.level(),
            record.target(),
            record.args()
        );
    }

    fn flush(&self) {}
}

pub fn init(level: LevelFilter) {
    if log::set_logger(&StderrLogger).is_ok() {
        log::set_max_level(level);
    }
}

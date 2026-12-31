// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Small files a program keeps for itself. None is worth failing over, so problems are only logged.

use log::warn;
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::path::Path;
use std::{fs, io};

/// The defaults when there is no file, or none that can be read.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    match fs::read(path) {
        Ok(json) => serde_json::from_slice(&json).unwrap_or_else(|err| {
            warn!("Ignoring the unreadable {}: {err}", path.display());
            T::default()
        }),
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                warn!("Could not read {}: {err}", path.display());
            }
            T::default()
        }
    }
}

pub fn save<T: Serialize>(path: &Path, value: &T) {
    if let Err(err) = write(path, value) {
        warn!("Could not save {}: {err}", path.display());
    }
}

/// Replaced in one step, so a crash cannot leave half a file.
fn write<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let new = path.with_extension("json.new");
    fs::write(&new, serde_json::to_vec_pretty(value)?)?;
    fs::rename(&new, path)
}

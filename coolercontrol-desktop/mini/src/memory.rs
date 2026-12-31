// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What this program remembers between runs, in a file of its own: the window is the only writer
//! of the shared settings.

use coolercontrol_client::json_file;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const FILE: &str = "mini.json";
const MIN_SIZE: i32 = 200;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    #[serde(skip)]
    path: PathBuf,
    /// The dashboard last picked, by the daemon's `host:port`.
    pub dashboards: BTreeMap<String, String>,
    pub width: i32,
    pub height: i32,
}

impl Default for Memory {
    fn default() -> Self {
        Self {
            path: PathBuf::new(),
            dashboards: BTreeMap::new(),
            width: 720,
            height: 420,
        }
    }
}

impl Memory {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join(FILE);
        let memory: Self = json_file::load(&path);
        Self {
            path,
            width: memory.width.max(MIN_SIZE),
            height: memory.height.max(MIN_SIZE),
            ..memory
        }
    }

    pub fn save(&self) {
        json_file::save(&self.path, self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn remembers_across_runs() {
        let dir = tempfile::tempdir().unwrap();
        let mut memory = Memory::load(&dir.path().join("new"));
        assert_eq!((memory.width, memory.height), (720, 420));
        memory
            .dashboards
            .insert("localhost:11987".to_owned(), "a".to_owned());
        memory.width = 900;
        memory.save();
        assert_eq!(Memory::load(&dir.path().join("new")), memory);
    }

    #[test]
    fn a_broken_file_means_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(FILE), "{\"width\":").unwrap();
        assert_eq!(Memory::load(dir.path()).width, 720);
        fs::write(dir.path().join(FILE), r#"{"width":-5}"#).unwrap();
        assert_eq!(Memory::load(dir.path()).width, MIN_SIZE);
    }
}

// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The user's choice between the two windows. The tray keeps it in a file of its own, because the
//! full window is the only writer of the settings file.

use coolercontrol_client::json_file;
use coolercontrol_client::settings::config_dir;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Choice {
    use_mini: bool,
}

fn path() -> PathBuf {
    config_dir().join("tray.json")
}

pub fn use_mini() -> bool {
    json_file::load::<Choice>(&path()).use_mini
}

pub fn save_use_mini(use_mini: bool) {
    json_file::save(&path(), &Choice { use_mini });
}

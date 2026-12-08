// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Sync `std::fs` wrappers, except `set_permissions`: call them sparingly. They are quick and
//! skip the path clone tokio needs to cross threads.

use anyhow::Result;
use std::fs::{Metadata, Permissions};
use std::path::{Path, PathBuf};

pub fn canonicalize(path: impl AsRef<Path>) -> Result<PathBuf> {
    Ok(std::fs::canonicalize(path)?)
}

pub fn metadata(path: impl AsRef<Path>) -> Result<Metadata> {
    Ok(std::fs::metadata(path)?)
}

pub fn exists(path: impl AsRef<Path>) -> bool {
    std::fs::exists(path).is_ok_and(|b| b)
}

pub async fn set_permissions(path: impl AsRef<Path>, perm: Permissions) -> Result<()> {
    Ok(tokio::fs::set_permissions(path, perm).await?)
}

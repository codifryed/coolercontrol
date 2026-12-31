// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Ties the tray to the desktop session. A program without windows would otherwise outlive a
//! logout, and stand in the way of the tray the next login starts.

use log::info;
use std::io::{ErrorKind, Read};
use std::ops::Not;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::{env, thread};
use x11rb::connection::Connection as _;

/// Calls `ended` when the display goes away. An error means there is none to begin with.
pub fn watch(ended: impl FnOnce() + Send + 'static) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(path) = wayland_socket() {
        // A client that never speaks is fine for a compositor, and reading waits for its end.
        let mut socket = UnixStream::connect(path)?;
        thread::spawn(move || {
            loop {
                match socket.read(&mut [0; 64]) {
                    Ok(1..) => {}
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Ok(0) | Err(_) => break,
                }
            }
            info!("The Wayland session ended.");
            ended();
        });
    } else {
        let (connection, _) = x11rb::connect(None)?;
        thread::spawn(move || {
            while connection.wait_for_event().is_ok() {}
            info!("The X11 session ended.");
            ended();
        });
    }
    Ok(())
}

fn wayland_socket() -> Option<PathBuf> {
    let name = env::var_os("WAYLAND_DISPLAY").filter(|name| name.is_empty().not())?;
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR").unwrap_or_default();
    // An absolute name replaces the folder it is joined to, as the Wayland protocol asks.
    Some(PathBuf::from(runtime_dir).join(name))
}

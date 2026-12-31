// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Keeps the app to one per session. Starting it again shows the running one.

use log::{info, warn};
use zbus::blocking::Connection;
use zbus::fdo::RequestNameFlags;

const NAME: &str = "org.coolercontrol.CoolerControl.SingleInstance";
const PATH: &str = "/";

struct SingleInstance {
    show: Box<dyn Fn(Option<String>) + Send + Sync>,
}

#[zbus::interface(name = "org.coolercontrol.CoolerControl.SingleInstance")]
impl SingleInstance {
    #[zbus(name = "showInstance")]
    fn show_instance(&self) {
        info!("Another start of the app asked to show the window.");
        (self.show)(None);
    }

    /// The token lets the window take the focus on Wayland.
    #[zbus(name = "activateInstance")]
    fn activate_instance(&self, token: String) {
        info!("Another start of the app asked to show the window.");
        (self.show)(Some(token));
    }
}

/// False when the app already runs, which then has been asked to show itself.
pub fn claim(
    bus: &Connection,
    show: impl Fn(Option<String>) + Send + Sync + 'static,
    token: Option<String>,
) -> zbus::Result<bool> {
    let show = Box::new(show);
    bus.object_server().at(PATH, SingleInstance { show })?;
    match bus.request_name_with_flags(NAME, RequestNameFlags::DoNotQueue.into()) {
        Ok(_) => Ok(true),
        Err(zbus::Error::NameTaken) => {
            show_running(bus, token);
            Ok(false)
        }
        Err(err) => Err(err),
    }
}

fn show_running(bus: &Connection, token: Option<String>) {
    let call = |method: &str, token: Option<String>| match token {
        Some(token) => bus.call_method(Some(NAME), PATH, Some(NAME), method, &(token,)),
        None => bus.call_method(Some(NAME), PATH, Some(NAME), method, &()),
    };
    // The running one may be from before an update and not know the first method.
    let shown = match token {
        Some(token) => {
            call("activateInstance", Some(token)).or_else(|_| call("showInstance", None))
        }
        None => call("showInstance", None),
    };
    if let Err(err) = shown {
        warn!("Could not show the running app: {err}");
    }
}

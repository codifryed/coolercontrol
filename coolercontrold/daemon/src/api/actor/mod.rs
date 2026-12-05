// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Nearly every async Web Framework out there is designed for multithreaded work-stealing
//! asynchronous runtimes. But our use case is different and requires a different approach.
//! This Actor module contains actor models to handle our application state and communicate
//! with the Web Framework over channels. This enables easy integration into those frameworks
//! which require Send + Sync, while keeping our internal logic and state !Send + !Sync.
//!
//! Note: we may want to use more Actors in the future in other parts of the application,
//! but shared state is sometimes preferred.

mod auth;
mod backup;

use log::trace;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
mod alert;
mod calibration;
mod custom_sensor;
mod detect;
mod device;
mod device_health;
mod function;
mod hardware_report;
mod health;
mod mode;
mod plugin;
mod profile;
mod setting;
mod stats;
mod status;
mod stress_test;
mod token;

pub use self::alert::*;
pub use self::auth::*;
pub use self::backup::*;
pub use self::calibration::*;
pub use self::custom_sensor::*;
pub use self::detect::*;
pub use self::device::*;
pub use self::device_health::*;
pub use self::function::*;
pub use self::hardware_report::*;
pub use self::health::*;
pub use self::mode::*;
pub use self::plugin::*;
pub use self::profile::*;
pub use self::setting::*;
pub use self::stats::*;
pub use self::status::*;
pub use self::stress_test::*;
pub use self::token::*;

pub trait ApiActor<M> {
    fn name(&self) -> &str;
    fn receiver(&mut self) -> &mut mpsc::Receiver<M>;
    async fn handle_message(&mut self, msg: M);
}

/// This is the async function to run any `ApiActor` in its own spawned task.
async fn run_api_actor<M>(mut api_actor: impl ApiActor<M>, cancel_token: CancellationToken) {
    loop {
        tokio::select! {
            // This *might* be unnecessary, but guarantees that this task is shut down.
            () = cancel_token.cancelled() => {
                break;
            }
            Some(msg) = api_actor.receiver().recv() => {
                api_actor.handle_message(msg).await;
            }
            else => break,
        }
    }
    trace!("{} is shutting down", api_actor.name());
}

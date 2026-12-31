// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Runs the daemon requests on threads of their own.

use crate::core::{Answer, Event, Request, Target};
use coolercontrol_client::api::DaemonClient;
use std::sync::mpsc::{self, Sender};
use std::thread;

const EVENT_KINDS: &str = "logs,modes,notifications,alerts";

/// Answers carry the number of the connection they came from, so what arrives late from a daemon
/// that is no longer the chosen one can be told apart.
pub struct Daemon<S> {
    client: Option<DaemonClient>,
    generation: u64,
    requests: Sender<(u64, DaemonClient, Request)>,
    answers: S,
}

impl<S: Fn(Event) + Clone + Send + 'static> Daemon<S> {
    pub fn new(answers: S) -> Self {
        let (requests, queue) = mpsc::channel::<(u64, DaemonClient, Request)>();
        let reply = answers.clone();
        thread::spawn(move || {
            for (generation, client, request) in queue {
                reply(Event::Answer(generation, run(&client, &request)));
            }
        });
        Self {
            client: None,
            generation: 0,
            requests,
            answers,
        }
    }

    pub fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    pub fn connect(&mut self, target: Target) {
        self.disconnect();
        self.generation += 1;
        self.client = Some(DaemonClient::new(
            &target.connection,
            target.tls_pin,
            target.token,
        ));
    }

    pub fn disconnect(&mut self) {
        if let Some(client) = self.client.take() {
            client.disconnect();
        }
    }

    pub fn request(&self, request: Request) {
        if let Some(client) = &self.client {
            let _ = self
                .requests
                .send((self.generation, client.clone(), request));
        }
    }

    pub fn open_stream(&self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let generation = self.generation;
        let answers = self.answers.clone();
        thread::spawn(move || {
            let send = |answer| answers(Event::Answer(generation, answer));
            let mut events = match client.events(EVENT_KINDS) {
                Ok(events) => events,
                Err(err) => {
                    send(Answer::StreamEnded(Some(err)));
                    return;
                }
            };
            while let Ok(Some(event)) = events.next_event() {
                send(Answer::Stream(event));
            }
            send(Answer::StreamEnded(None));
        });
    }
}

fn run(client: &DaemonClient, request: &Request) -> Answer {
    match request {
        Request::Health => Answer::Health(client.health()),
        Request::Modes => Answer::Modes(client.modes()),
        Request::ActiveMode => Answer::ActiveMode(client.active_mode()),
        Request::ActivateMode(uid) => Answer::ModeActivated(client.activate_mode(uid)),
        Request::Alerts => Answer::Alerts(client.alerts()),
        Request::Status => Answer::Status(client.latest_status()),
    }
}

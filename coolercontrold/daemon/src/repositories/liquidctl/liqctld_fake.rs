// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc as std_mpsc, Arc};
use std::thread;
use std::time::Duration;

use crate::repositories::liquidctl::liqctld_http::Endpoint;

const STATUS_BODY: &str = r#"{"status": [["Liquid temperature", "31.5", "°C"]]}"#;
const FAILURE_BODY: &str = "Unexpected Device communication error: operation timed out";
pub const EVENT_WAIT: Duration = Duration::from_secs(5);

pub enum Action {
    Reply,
    ReplyWith(&'static str),
    ReplyAndClose,
    /// Never answers, and keeps the connection open.
    Hold,
    Fail,
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Accepted,
    Request { line: String, body: String },
    Closed,
}

impl Event {
    pub fn request(line: &str, body: &str) -> Self {
        Self::Request {
            line: line.to_owned(),
            body: body.to_owned(),
        }
    }
}

type Handler = dyn Fn(usize) -> Action + Send + Sync;

/// `handler` picks the action by request number.
pub struct FakeLiqctld {
    _dir: tempfile::TempDir,
    socket_path: PathBuf,
    pub events: std_mpsc::Receiver<Event>,
}

impl FakeLiqctld {
    pub fn start(handler: impl Fn(usize) -> Action + Send + Sync + 'static) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = socket_in(dir.path());
        let events = listen(&socket_path, Arc::new(handler));
        Self {
            _dir: dir,
            socket_path,
            events,
        }
    }

    pub fn endpoint(&self, io_timeout: Duration) -> Endpoint {
        test_endpoint(self.socket_path.clone(), 2, io_timeout)
    }

    pub fn next_event(&self) -> Event {
        self.events.recv_timeout(EVENT_WAIT).unwrap()
    }

    pub fn requests(&self) -> Vec<Event> {
        self.events
            .try_iter()
            .filter(|event| matches!(event, Event::Request { .. }))
            .collect()
    }
}

pub fn socket_in(dir: &Path) -> PathBuf {
    dir.join("liqctld.sock")
}

pub fn test_endpoint(socket_path: PathBuf, connect_tries: usize, io_timeout: Duration) -> Endpoint {
    Endpoint {
        socket_path,
        connect_tries,
        connect_pause: Duration::from_millis(10),
        io_timeout,
    }
}

/// Serves until the test process exits.
pub fn listen(socket_path: &Path, handler: Arc<Handler>) -> std_mpsc::Receiver<Event> {
    let listener = UnixListener::bind(socket_path).unwrap();
    let (events_tx, events) = std_mpsc::channel();
    let served = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let _ = events_tx.send(Event::Accepted);
            let (handler, served, events_tx) =
                (Arc::clone(&handler), Arc::clone(&served), events_tx.clone());
            thread::spawn(move || serve_connection(stream, &*handler, &served, &events_tx));
        }
    });
    events
}

fn serve_connection(
    stream: UnixStream,
    handler: &Handler,
    served: &AtomicUsize,
    events: &std_mpsc::Sender<Event>,
) {
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    while let Some((line, body)) = read_request(&mut reader) {
        let _ = events.send(Event::Request { line, body });
        match handler(served.fetch_add(1, Ordering::SeqCst)) {
            Action::Reply => write_reply(&mut writer, STATUS_BODY),
            Action::ReplyWith(body) => write_reply(&mut writer, body),
            Action::ReplyAndClose => {
                write_reply(&mut writer, STATUS_BODY);
                return;
            }
            Action::Hold => {}
            Action::Fail => write_failure(&mut writer),
        }
    }
    let _ = events.send(Event::Closed);
}

fn read_request(reader: &mut BufReader<UnixStream>) -> Option<(String, String)> {
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let mut content_length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).ok()?;
    Some((
        request_line.trim_end().to_owned(),
        String::from_utf8(body).unwrap(),
    ))
}

fn write_reply(writer: &mut UnixStream, body: &str) {
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
        body.len()
    );
    let _ = writer.write_all(reply.as_bytes());
}

fn write_failure(writer: &mut UnixStream) {
    let reply = format!(
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n\
         {FAILURE_BODY}",
        FAILURE_BODY.len()
    );
    let _ = writer.write_all(reply.as_bytes());
}

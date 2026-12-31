// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The daemon's event stream.

use std::io::{self, BufRead, Read};

/// Far above any event the daemon sends. The stream itself has no end, so nothing else keeps a
/// hostile server from filling the memory.
const FRAME_LIMIT: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub name: String,
    pub data: String,
}

pub struct EventReader<R> {
    reader: R,
}

impl<R: BufRead> EventReader<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }

    /// The next event, or None once the daemon has closed the stream. A frame cut off by that is
    /// dropped, as the SSE standard asks. One that never ends is an error.
    pub fn next_event(&mut self) -> io::Result<Option<Event>> {
        let mut name = String::new();
        let mut data: Option<String> = None;
        let mut line = String::new();
        let mut left = FRAME_LIMIT;
        loop {
            line.clear();
            let read = self.reader.by_ref().take(left).read_line(&mut line)?;
            if read == 0 {
                return Ok(None);
            }
            left -= read as u64;
            if left == 0 {
                return Err(io::Error::other("an event of the daemon is too large"));
            }
            let text = line.trim_end_matches(['\n', '\r']);
            if text.is_empty() {
                if let Some(data) = data.take() {
                    return Ok(Some(Event { name, data }));
                }
                name.clear();
                left = FRAME_LIMIT;
                continue;
            }
            // No field name before the colon is a comment, which is what a keep-alive is.
            let (field, value) = text.split_once(':').unwrap_or((text, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "event" => value.clone_into(&mut name),
                "data" => match &mut data {
                    Some(data) => {
                        data.push('\n');
                        data.push_str(value);
                    }
                    None => data = Some(value.to_owned()),
                },
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(stream: &str) -> Vec<(String, String)> {
        let mut reader = EventReader::new(stream.as_bytes());
        std::iter::from_fn(|| reader.next_event().unwrap())
            .map(|event| (event.name, event.data))
            .collect()
    }

    #[test]
    fn reads_named_events_between_keep_alives() {
        let stream = ":\n\nevent: mode\ndata: {\"uid\":\"a\"}\n\n:\n\nevent:log\r\ndata:one\r\ndata:two\r\n\r\n";
        assert_eq!(
            events(stream),
            [
                ("mode".to_owned(), "{\"uid\":\"a\"}".to_owned()),
                ("log".to_owned(), "one\ntwo".to_owned()),
            ]
        );
    }

    #[test]
    fn a_name_without_data_does_not_leak_into_the_next_event() {
        assert_eq!(
            events("event: mode\n\ndata: x\n\n"),
            [(String::new(), "x".to_owned())]
        );
    }

    #[test]
    fn an_event_without_an_end_is_an_error() {
        // Twice the limit: without one, this ends as a stream that was cut off.
        let size = 2 * FRAME_LIMIT;
        let line = io::BufReader::new(io::repeat(b'x').take(size));
        assert!(EventReader::new(line).next_event().is_err());
        let field = "data: x\n";
        let lines = field.repeat(usize::try_from(size).unwrap() / field.len());
        assert!(EventReader::new(lines.as_bytes()).next_event().is_err());
    }

    #[test]
    fn a_long_stream_of_ordinary_events_is_not_cut() {
        let data = "x".repeat(1024 * 1024);
        let keep_alives = ":\n\n".repeat(usize::try_from(FRAME_LIMIT).unwrap() / 2);
        let stream = format!("data: {data}\n\n").repeat(20) + &keep_alives + "data: last\n\n";
        let events = events(&stream);
        assert_eq!(events.len(), 21);
        assert_eq!(events[20].1, "last");
    }

    #[test]
    fn a_cut_off_event_is_dropped() {
        assert!(events("event: mode\ndata: half").is_empty());
    }
}

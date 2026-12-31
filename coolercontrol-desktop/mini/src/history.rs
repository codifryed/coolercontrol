// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The readings behind one time chart.

use crate::catalog::{LineId, Selection};
use coolercontrol_client::api::DeviceStatus;
use std::collections::VecDeque;
use std::ops::Not;

#[derive(Debug, Default)]
pub struct History {
    samples_max: usize,
    /// Unix seconds.
    times: VecDeque<f64>,
    lines: Vec<HistoryLine>,
}

/// One value for each of the history's times, NaN where there was none.
#[derive(Debug)]
pub struct HistoryLine {
    pub id: LineId,
    pub values: VecDeque<f32>,
}

impl History {
    pub fn new(samples_max: usize) -> Self {
        Self {
            samples_max,
            ..Self::default()
        }
    }

    /// The daemon polls all devices at once, so their histories line up at the newest reading.
    pub fn load(samples_max: usize, selection: &Selection, devices: &[DeviceStatus]) -> Self {
        let mut history = Self::new(samples_max);
        let longest = devices
            .iter()
            .map(|device| device.status_history.len())
            .max()
            .unwrap_or(0);
        for from_end in (1..=longest.min(samples_max)).rev() {
            let statuses = devices.iter().filter_map(|device| {
                let index = device.status_history.len().checked_sub(from_end)?;
                Some((device, &device.status_history[index]))
            });
            let mut time = None;
            let mut readings = Vec::new();
            for (device, status) in statuses {
                time.get_or_insert(seconds(status.timestamp));
                readings.extend(selection.device_readings(&device.uid, status));
            }
            history.push(time.unwrap_or_default(), readings);
        }
        history
    }

    pub fn push_latest(&mut self, selection: &Selection, devices: &[DeviceStatus]) {
        let newest = devices
            .iter()
            .find_map(|device| device.status_history.last());
        if let Some(status) = newest {
            self.push(seconds(status.timestamp), selection.readings(devices));
        }
    }

    fn push(&mut self, time: f64, readings: Vec<(LineId, f64)>) {
        self.times.push_back(time);
        for line in &mut self.lines {
            line.values.push_back(f32::NAN);
        }
        for (id, value) in readings {
            // Readings are at most a few digits, which f32 holds exactly enough to draw.
            #[allow(clippy::cast_possible_truncation)]
            let value = value as f32;
            // Too large for f32, so not a reading that a chart could show.
            let value = if value.is_finite() { value } else { f32::NAN };
            if let Some(line) = self.lines.iter_mut().find(|line| line.id == id) {
                if let Some(last) = line.values.back_mut() {
                    *last = value;
                }
            } else {
                let mut values = VecDeque::from(vec![f32::NAN; self.times.len() - 1]);
                values.push_back(value);
                self.lines.push(HistoryLine { id, values });
            }
        }
        while self.times.len() > self.samples_max {
            self.times.pop_front();
            for line in &mut self.lines {
                line.values.pop_front();
            }
        }
    }

    /// Adds what arrived while this history was on its way.
    pub fn continue_with(&mut self, live: &Self) {
        let loaded_until = self.times.back().copied().unwrap_or(f64::NEG_INFINITY);
        for (index, time) in live.times.iter().enumerate() {
            if *time > loaded_until {
                let readings = live
                    .lines
                    .iter()
                    .filter(|line| line.values[index].is_nan().not())
                    .map(|line| (line.id.clone(), f64::from(line.values[index])))
                    .collect();
                self.push(*time, readings);
            }
        }
    }

    pub fn times(&self) -> &VecDeque<f64> {
        &self.times
    }

    pub fn lines(&self) -> &[HistoryLine] {
        &self.lines
    }

    pub fn sort_lines(&mut self, compare: impl Fn(&LineId, &LineId) -> std::cmp::Ordering) {
        self.lines.sort_by(|a, b| compare(&a.id, &b.id));
    }
}

fn seconds(time: chrono::DateTime<chrono::FixedOffset>) -> f64 {
    // Microseconds of any date fit a double's 53 bits.
    #[allow(clippy::cast_precision_loss)]
    let micros = time.timestamp_micros() as f64;
    micros / 1e6
}

#[cfg(test)]
mod tests {
    use super::*;
    use coolercontrol_client::ui_settings::{Dashboard, DataType, UiSettings};

    fn all() -> Selection {
        Selection::new(&Dashboard::default(), &UiSettings::default())
    }

    /// One temperature per second, starting at `from`.
    fn device(uid: &str, from: u32, temps: &[u32]) -> DeviceStatus {
        let statuses: Vec<String> = (from..)
            .zip(temps)
            .map(|(second, temp)| {
                format!(
                    r#"{{"timestamp":"1970-01-01T00:00:{second:02}Z",
                        "temps":[{{"name":"t","temp":{temp}}}]}}"#
                )
            })
            .collect();
        serde_json::from_str(&format!(
            r#"{{"uid":"{uid}","status_history":[{}]}}"#,
            statuses.join(",")
        ))
        .unwrap()
    }

    fn values(history: &History) -> Vec<String> {
        history
            .lines()
            .iter()
            .map(|line| format!("{} {:?}", line.id.device_uid, line.values))
            .collect()
    }

    #[test]
    fn histories_line_up_at_the_newest_reading() {
        let devices = [device("a", 1, &[1, 2, 3]), device("b", 2, &[8, 9])];
        let history = History::load(60, &all(), &devices);
        assert_eq!(*history.times(), [1.0, 2.0, 3.0]);
        assert_eq!(values(&history), ["a [1.0, 2.0, 3.0]", "b [NaN, 8.0, 9.0]"]);
    }

    #[test]
    fn a_reading_too_large_to_draw_is_left_out() {
        let mut history = History::new(60);
        let id = LineId {
            device_uid: "a".to_owned(),
            channel: "t".to_owned(),
            kind: DataType::Temp,
        };
        history.push(1.0, vec![(id, 1e300)]);
        assert_eq!(values(&history), ["a [NaN]"]);
    }

    #[test]
    fn keeps_only_the_newest_samples() {
        let mut history = History::load(2, &all(), &[device("a", 1, &[1, 2, 3])]);
        assert_eq!(values(&history), ["a [2.0, 3.0]"]);
        history.push_latest(&all(), &[device("a", 4, &[4])]);
        assert_eq!(*history.times(), [3.0, 4.0]);
        assert_eq!(values(&history), ["a [3.0, 4.0]"]);
    }

    #[test]
    fn a_silent_line_has_a_gap_and_a_new_one_starts_late() {
        let mut history = History::load(9, &all(), &[device("a", 1, &[1])]);
        history.push_latest(&all(), &[device("b", 2, &[5])]);
        assert_eq!(values(&history), ["a [1.0, NaN]", "b [NaN, 5.0]"]);
    }

    #[test]
    fn readings_that_arrived_during_the_load_are_kept_once() {
        let mut live = History::new(9);
        for second in 3..=5 {
            live.push_latest(&all(), &[device("a", second, &[second])]);
        }
        let mut loaded = History::load(9, &all(), &[device("a", 1, &[1, 2, 3, 4])]);
        loaded.continue_with(&live);
        assert_eq!(values(&loaded), ["a [1.0, 2.0, 3.0, 4.0, 5.0]"]);
    }
}

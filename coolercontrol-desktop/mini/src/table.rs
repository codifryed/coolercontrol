// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A dashboard as a table, by the rules of the web UI's (`SensorTable.vue`).

use crate::bridge::ffi::TableRow;
use crate::catalog::{Catalog, LineId, Selection};
use crate::color::Color;
use crate::format::{number, Texts};
use coolercontrol_client::api::{ChannelStats, DeviceStats, DeviceStatus, Stats};
use coolercontrol_client::ui_settings::DataType;
use std::collections::HashMap;

/// The latest reading of each line, and what the daemon has seen of it since it started.
#[derive(Debug, Default)]
pub struct Totals {
    lines: HashMap<LineId, (f64, Stats)>,
}

impl Totals {
    pub fn load(selection: &Selection, latest: &[DeviceStatus], stats: &[DeviceStats]) -> Self {
        let lines = selection
            .readings(latest)
            .into_iter()
            .map(|(line, value)| {
                let seen = stats
                    .iter()
                    .find(|device| device.uid == line.device_uid)
                    .and_then(|device| find(device, &line))
                    .unwrap_or_default();
                (line, (value, seen))
            })
            .collect();
        Self { lines }
    }

    /// Counts a reading the way the daemon does, which saves asking for its totals every time.
    pub fn push(&mut self, selection: &Selection, latest: &[DeviceStatus]) {
        for (line, value) in selection.readings(latest) {
            let (current, stats) = self.lines.entry(line).or_default();
            *current = value;
            fold(stats, value);
        }
    }

    pub fn rows(&self, catalog: &Catalog, precision: f64, texts: &Texts) -> Vec<TableRow> {
        let mut lines: Vec<_> = self
            .lines
            .iter()
            .filter(|(line, _)| catalog.in_tables(line))
            .collect();
        lines.sort_by(|(a, _), (b, _)| catalog.compare(a, b));
        let mut rows: Vec<TableRow> = Vec::with_capacity(lines.len());
        let mut previous: Option<&LineId> = None;
        for (line, (value, stats)) in lines {
            let new_device = previous.is_none_or(|last| last.device_uid != line.device_uid);
            let new_channel =
                new_device || previous.is_none_or(|last| last.channel != line.channel);
            let device = catalog.device(&line.device_uid).filter(|_| new_device);
            let text = |value| number(line.kind, value, precision);
            let total = |value| {
                if stats.count == 0 {
                    "-".to_owned()
                } else {
                    text(value)
                }
            };
            rows.push(TableRow {
                device: device.map(|device| device.name.clone()).unwrap_or_default(),
                device_color: device
                    .and_then(|device| device.color)
                    .map_or(0, Color::argb),
                label: if new_channel {
                    catalog.label(line)
                } else {
                    String::new()
                },
                color: catalog.color(line).argb(),
                unit: texts
                    .unit(line.kind, precision, catalog.unit(line))
                    .to_owned(),
                current: text(*value),
                min: total(stats.min),
                max: total(stats.max),
                average: total(stats.avg),
            });
            previous = Some(line);
        }
        rows
    }
}

fn find(device: &DeviceStats, line: &LineId) -> Option<Stats> {
    if line.kind == DataType::Temp {
        return device.temps.get(&line.channel).copied();
    }
    let ChannelStats {
        duty,
        rpm,
        freq,
        watts,
    } = device.channels.get(&line.channel)?;
    Some(*match line.kind {
        DataType::Rpm => rpm,
        DataType::Freq => freq,
        DataType::Watts => watts,
        _ => duty,
    })
}

fn fold(stats: &mut Stats, value: f64) {
    if stats.count == 0 {
        (stats.min, stats.max) = (value, value);
    }
    stats.min = stats.min.min(value);
    stats.max = stats.max.max(value);
    // The running mean, without keeping a sum that grows forever.
    #[allow(clippy::cast_precision_loss)]
    let seen = stats.count as f64;
    stats.avg = (stats.avg * seen + value) / (seen + 1.0);
    stats.count += 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use coolercontrol_client::api::NameOverrides;
    use coolercontrol_client::ui_settings::{Dashboard, UiSettings};

    fn latest(rpm: u32) -> Vec<DeviceStatus> {
        serde_json::from_str(&format!(
            r#"[{{"uid":"d","status_history":[{{"temps":[{{"name":"t","temp":30.5}}],
            "channels":[{{"name":"fan","duty":40,"rpm":{rpm}}},{{"name":"led","duty":1}}]}}]}}]"#
        ))
        .unwrap()
    }

    #[test]
    fn rows_group_by_device_and_channel() {
        let catalog = Catalog::new(
            serde_json::from_str(
                r#"[{"uid":"d","name":"Board (x)","type":"Hwmon","info":{
                "temps":{"t":{"label":"Water"}},"channels":{
                    "fan":{"label":"Front","speed_options":{}},
                    "led":{"lighting_modes":[{}]}}}}]"#,
            )
            .unwrap(),
            &UiSettings::default(),
            &NameOverrides::default(),
            &[],
        );
        let selection = Selection::new(&Dashboard::default(), &UiSettings::default());
        let stats: Vec<DeviceStats> = serde_json::from_str(
            r#"[{"uid":"d","channels":{"fan":{"RPM":{"min":800,"max":1000,"avg":900,"count":3}}}}]"#,
        )
        .unwrap();
        let mut totals = Totals::load(&selection, &latest(1000), &stats);
        totals.push(&selection, &latest(1300));
        let rows: Vec<String> = totals
            .rows(&catalog, 1.0, &Texts::default())
            .iter()
            .map(|row| {
                format!(
                    "{}|{}|{} {}|{}-{}|{}",
                    row.device, row.label, row.current, row.unit, row.min, row.max, row.average
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                "Board|Water|30.5 °C|30.5-30.5|30.5",
                "|Front|40 %|40-40|40",
                "||1300 rpm|800-1300|1000",
            ]
        );
    }

    #[test]
    fn a_line_the_daemon_has_no_totals_for_shows_a_dash() {
        let selection = Selection::new(&Dashboard::default(), &UiSettings::default());
        let totals = Totals::load(&selection, &latest(1), &[]);
        let line = totals.lines.values().next().unwrap();
        assert_eq!(line.1.count, 0);
    }
}

// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use coolercontrol_client::api::{DeviceStatus, Status};
use coolercontrol_client::settings::PinnedSensor;
use std::ops::Not;

/// None when the daemon has no reading for this sensor. A fan reports rpm and duty, a power rail
/// only watts, a temperature only its value, so nothing is assumed.
pub fn format_reading(sensor: &PinnedSensor, devices: &[DeviceStatus]) -> Option<String> {
    let status = devices
        .iter()
        .find(|device| device.uid == sensor.device_uid)?
        .status_history
        .last()?;
    let parts = reading_parts(sensor, status);
    parts.is_empty().not().then(|| parts.join("  "))
}

fn reading_parts(sensor: &PinnedSensor, status: &Status) -> Vec<String> {
    let mut parts: Vec<String> = status
        .temps
        .iter()
        .filter(|temp| temp.name == sensor.channel_name)
        .map(|temp| format!("{:.1} °C", temp.temp))
        .collect();
    let channels = status
        .channels
        .iter()
        .filter(|channel| channel.name == sensor.channel_name);
    for channel in channels {
        // The daemon reports every speed as rpm. The web UI knows from the label what it really is.
        let unit = match sensor.unit.as_str() {
            "" => "RPM",
            unit => unit,
        };
        parts.extend(channel.rpm.map(|rpm| format!("{rpm} {unit}")));
        parts.extend(channel.duty.map(|duty| format!("{duty:.0}%")));
        parts.extend(channel.watts.map(|watts| format!("{watts:.1} W")));
        parts.extend(channel.freq.map(|freq| format!("{freq} MHz")));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sensor(channel: &str, unit: &str) -> PinnedSensor {
        PinnedSensor {
            device_uid: "d1".to_owned(),
            channel_name: channel.to_owned(),
            label: String::new(),
            color: String::new(),
            route: String::new(),
            unit: unit.to_owned(),
        }
    }

    #[test]
    fn shows_only_what_a_channel_reports() {
        let devices: Vec<DeviceStatus> = serde_json::from_str(
            r#"[{"uid":"d1","status_history":[
                {"temps":[{"name":"t1","temp":1.0}],"channels":[]},
                {"temps":[{"name":"t1","temp":45.25}],"channels":[
                    {"name":"fan1","rpm":1200,"duty":39.6},
                    {"name":"flow","rpm":95},
                    {"name":"power","watts":61.04},
                    {"name":"clock","freq":5100}]}]}]"#,
        )
        .unwrap();
        for (channel, unit, expected) in [
            ("t1", "", Some("45.2 °C")),
            ("fan1", "", Some("1200 RPM  40%")),
            ("flow", "l/h", Some("95 l/h")),
            ("power", "", Some("61.0 W")),
            ("clock", "", Some("5100 MHz")),
            ("gone", "", None),
        ] {
            let reading = format_reading(&sensor(channel, unit), &devices);
            assert_eq!(reading.as_deref(), expected, "{channel}");
        }
    }
}

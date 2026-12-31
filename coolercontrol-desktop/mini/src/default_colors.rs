// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The colours the web UI gives to sensors the user has not coloured: `DeviceColorCreator.ts` and the
//! parts of D3 it uses. `tests/default_colors.json` holds both to the same result.

use crate::catalog::{natural_cmp, DEVICE_KINDS};
use crate::color::{unit_to_byte, Color};
use coolercontrol_client::api::{Device, DeviceStatus, Status};
use coolercontrol_client::ui_settings::DeviceChannel;
use std::collections::HashMap;
use std::ops::Not;

const THREAD_FREQ_PREFIX: &str = "CPU Freq Thread ";
/// Hue in degrees, saturation and lightness in percent, from the first to the last thread.
const THREAD_FREQ_HSL: [[f64; 3]; 2] = [[268.0, 70.0, 60.0], [292.0, 70.0, 50.0]];

/// D3's `schemeReds[9]` and `schemeBuGn[9]`.
const REDS: &str = "fff5f0fee0d2fcbba1fc9272fb6a4aef3b2ccb181da50f1567000d";
const BU_GN: &str = "f7fcfde5f5f9ccece699d8c966c2a441ae76238b45006d2c00441b";
/// D3's `interpolatePlasma` has 256 steps, of which only the last 77 are used.
const PLASMA_STEPS: f64 = 256.0;
const PLASMA_FIRST: usize = 179;
const PLASMA: &str = "\
    f2844bf3854bf3874af48849f48948f58b47f58c46f68d45f68f44f79044f79143f79342f89441f89540\
    f9973ff9983ef99a3efa9b3dfa9c3cfa9e3bfb9f3afba139fba238fca338fca537fca636fca835fca934\
    fdab33fdac33fdae32fdaf31fdb130fdb22ffdb42ffdb52efeb72dfeb82cfeba2cfebb2bfebd2afebe2a\
    fec029fdc229fdc328fdc527fdc627fdc827fdca26fdcb26fccd25fcce25fcd025fcd225fbd324fbd524\
    fbd724fad824fada24f9dc24f9dd25f8df25f8e125f7e225f7e425f6e626f6e826f5e926f5eb27f4ed27\
    f3ee27f3f027f2f227f1f426f1f525f0f724f0f921";
/// Hue in degrees, saturation and lightness, from D3's `interpolateCool` and `interpolateWarm`.
const COOL: [[f64; 3]; 2] = [[260.0, 0.75, 0.35], [80.0, 1.5, 0.8]];
const WARM: [[f64; 3]; 2] = [[-100.0, 0.75, 0.35], [80.0, 1.5, 0.8]];

/// The kinds of devices that share a scale, the scale, and the part of it they use.
const SCALES: [(&[&str], Scale, [f64; 2]); 5] = [
    (&["CPU"], Scale::Spline(REDS), [0.55, 0.9]),
    (&["GPU"], Scale::Plasma, [0.7, 1.0]),
    (&["Liquidctl", "Hwmon"], Scale::Cubehelix(COOL), [0.0, 0.8]),
    (&["CustomSensors"], Scale::Spline(BU_GN), [0.7, 1.0]),
    (&["ServicePlugin"], Scale::Cubehelix(WARM), [0.15, 0.45]),
];

#[derive(Clone, Copy)]
enum Scale {
    Spline(&'static str),
    Plasma,
    Cubehelix([[f64; 3]; 2]),
}

/// A colour depends on how many sensors share its scale, so this needs every device's reading.
pub fn default_colors(
    devices: &[Device],
    latest: &[DeviceStatus],
) -> HashMap<DeviceChannel, Color> {
    let mut devices: Vec<&Device> = devices.iter().collect();
    devices.sort_by_key(|device| {
        let kind = DEVICE_KINDS.iter().position(|kind| *kind == device.kind);
        (kind, device.type_index)
    });
    let sensors: Vec<(&Device, &str)> = devices
        .iter()
        .filter_map(|device| {
            let readings = latest.iter().find(|status| status.uid == device.uid)?;
            Some((*device, readings.status_history.last()?))
        })
        .flat_map(|(device, status)| names(status).map(move |name| (device, name)))
        .collect();
    let is_thread = |(device, name): &(&Device, &str)| {
        device.kind == "CPU" && name.starts_with(THREAD_FREQ_PREFIX)
    };
    let id = |(device, name): &(&Device, &str)| DeviceChannel {
        device_uid: device.uid.clone(),
        channel_name: (*name).to_owned(),
    };

    let mut colors = HashMap::new();
    for (kinds, scale, [start, end]) in SCALES {
        let on_scale: Vec<_> = sensors
            .iter()
            .filter(|sensor| kinds.contains(&sensor.0.kind.as_str()) && is_thread(sensor).not())
            .collect();
        for (index, sensor) in on_scale.iter().enumerate() {
            // The end of the range stays unused, as in the web UI.
            let position = mix(start, end, ratio(index, on_scale.len()));
            colors.insert(id(sensor), scale.at(position));
        }
    }
    let threads: Vec<_> = sensors.iter().filter(|sensor| is_thread(sensor)).collect();
    for (index, sensor) in threads.iter().enumerate() {
        let position = ratio(index, (threads.len() - 1).max(1));
        colors.insert(id(sensor), thread_freq(position));
    }
    colors
}

/// Channels, then temperatures, each by name.
fn names(status: &Status) -> impl Iterator<Item = &str> {
    let mut channels: Vec<&str> = status.channels.iter().map(|c| c.name.as_str()).collect();
    let mut temps: Vec<&str> = status.temps.iter().map(|t| t.name.as_str()).collect();
    channels.sort_by(|a, b| natural_cmp(a, b));
    temps.sort_by(|a, b| natural_cmp(a, b));
    channels.into_iter().chain(temps)
}

impl Scale {
    /// `t` runs from 0 to 1.
    fn at(self, t: f64) -> Color {
        match self {
            Self::Spline(colors) => spline(&palette(colors), t),
            Self::Plasma => {
                let step = floor_index(t * PLASMA_STEPS);
                let colors = palette(PLASMA);
                colors[step.saturating_sub(PLASMA_FIRST).min(colors.len() - 1)]
            }
            Self::Cubehelix([start, end]) => {
                cubehelix(std::array::from_fn(|i| start[i] + t * (end[i] - start[i])))
            }
        }
    }
}

fn palette(hex: &str) -> Vec<Color> {
    hex.as_bytes()
        .chunks(6)
        .filter_map(|color| Color::parse_hex(std::str::from_utf8(color).ok()?))
        .collect()
}

/// D3's `interpolateRgbBasis`: a uniform cubic B-spline through the colours, for `t` below 1.
fn spline(colors: &[Color], t: f64) -> Color {
    let segments = colors.len() - 1;
    let scaled = t * ratio(segments, 1);
    let i = floor_index(scaled).min(segments - 1);
    let t = scaled - ratio(i, 1);
    let channel = |of: fn(Color) -> u8| {
        let value = |index: usize| f64::from(of(colors[index]));
        let (v1, v2) = (value(i), value(i + 1));
        // The ends continue in a straight line.
        let v0 = if i > 0 { value(i - 1) } else { 2.0 * v1 - v2 };
        let v3 = if i + 2 < colors.len() {
            value(i + 2)
        } else {
            2.0 * v2 - v1
        };
        let (t2, t3) = (t * t, t * t * t);
        let sum = (1.0 - 3.0 * t + 3.0 * t2 - t3) * v0
            + (4.0 - 6.0 * t2 + 3.0 * t3) * v1
            + (1.0 + 3.0 * t + 3.0 * t2 - 3.0 * t3) * v2
            + t3 * v3;
        unit_to_byte(sum / 6.0 / 255.0)
    };
    Color::rgb(channel(|c| c.r), channel(|c| c.g), channel(|c| c.b))
}

/// D3's conversion of Dave Green's cubehelix colours to RGB.
fn cubehelix([hue, saturation, lightness]: [f64; 3]) -> Color {
    let (sin, cos) = (hue + 120.0).to_radians().sin_cos();
    let amplitude = saturation * lightness * (1.0 - lightness);
    let channel = |of_cos: f64, of_sin: f64| {
        unit_to_byte(lightness + amplitude * (of_cos * cos + of_sin * sin))
    };
    Color::rgb(
        channel(-0.14861, 1.78277),
        channel(-0.29227, -0.90649),
        channel(1.97294, 0.0),
    )
}

/// HSL to RGB, in the web UI's order of steps, so that both round alike.
fn thread_freq(t: f64) -> Color {
    let [start, end] = THREAD_FREQ_HSL;
    let [hue, saturation, lightness] = std::array::from_fn(|i| start[i] + t * (end[i] - start[i]));
    let chroma = (1.0 - (2.0 * lightness / 100.0 - 1.0).abs()) * (saturation / 100.0);
    let channel = |offset: f64| {
        let k = (offset + hue / 30.0) % 12.0;
        unit_to_byte(lightness / 100.0 - chroma / 2.0 * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0))
    };
    Color::rgb(channel(0.0), channel(8.0), channel(4.0))
}

fn mix(start: f64, end: f64, t: f64) -> f64 {
    start * (1.0 - t) + end * t
}

// Counts of sensors are far below f64's exact range.
#[allow(clippy::cast_precision_loss)]
fn ratio(part: usize, whole: usize) -> f64 {
    part as f64 / whole as f64
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn floor_index(value: f64) -> usize {
    value as usize
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(serde::Deserialize)]
    struct Reference {
        devices: Vec<Device>,
        statuses: Vec<DeviceStatus>,
        colors: BTreeMap<String, BTreeMap<String, String>>,
    }

    /// `defaultColors.spec.ts` checks the web UI against the same file.
    #[test]
    fn colours_match_the_web_ui() {
        let reference: Reference =
            serde_json::from_str(include_str!("../tests/default_colors.json")).unwrap();
        let mut colors = default_colors(&reference.devices, &reference.statuses);
        for (device_uid, channels) in reference.colors {
            for (channel_name, expected) in channels {
                let sensor = DeviceChannel {
                    device_uid: device_uid.clone(),
                    channel_name,
                };
                assert_eq!(
                    colors.remove(&sensor),
                    Color::parse(&expected),
                    "{sensor:?}"
                );
            }
        }
        assert!(colors.is_empty(), "not in the web UI: {colors:?}");
    }
}

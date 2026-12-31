// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The devices as the web UI presents them: its names, order, colours, tags and units.

use crate::color::Color;
use crate::default_colors::default_colors;
use coolercontrol_client::api::{
    ChannelInfo, ChannelNameOverrides, Device, DeviceStatus, NameOverrides, Status,
};
use coolercontrol_client::ui_settings::{Dashboard, DataType, DeviceChannel, UiSettings};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ops::Not;

/// The order of the web UI's device list.
pub const DEVICE_KINDS: [&str; 6] = [
    "CustomSensors",
    "CPU",
    "GPU",
    "Liquidctl",
    "Hwmon",
    "ServicePlugin",
];
/// Longer bracket text in a label is a description, not a unit.
const UNIT_LEN_MAX: usize = 10;

/// One line of a chart, or one row of a table.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LineId {
    pub device_uid: String,
    pub channel: String,
    pub kind: DataType,
}

#[derive(Debug, Default)]
pub struct Catalog {
    devices: Vec<CatalogDevice>,
}

#[derive(Debug)]
pub struct CatalogDevice {
    pub uid: String,
    pub name: String,
    pub color: Option<Color>,
    channels: HashMap<String, Channel>,
}

#[derive(Debug)]
struct Channel {
    label: String,
    unit: Option<String>,
    color: Color,
    rank: Rank,
    in_tables: bool,
}

/// Temperatures come first, and the user's menu order wins over the default one.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    menu: usize,
    group: u8,
}

impl Catalog {
    pub fn new(
        mut devices: Vec<Device>,
        ui: &UiSettings,
        overrides: &NameOverrides,
        latest: &[DeviceStatus],
    ) -> Self {
        let default_colors = default_colors(&devices, latest);
        devices.sort_by_cached_key(|device| {
            let menu = ui.menu_order.iter().position(|item| item.id == device.uid);
            let kind = DEVICE_KINDS.iter().position(|kind| *kind == device.kind);
            (
                menu.unwrap_or(usize::MAX),
                kind.unwrap_or(usize::MAX),
                device.type_index,
            )
        });
        Self {
            devices: devices
                .iter()
                .map(|device| CatalogDevice::new(device, ui, overrides, &default_colors))
                .collect(),
        }
    }

    pub fn device(&self, uid: &str) -> Option<&CatalogDevice> {
        self.devices.iter().find(|device| device.uid == uid)
    }

    fn channel(&self, line: &LineId) -> Option<&Channel> {
        self.device(&line.device_uid)?.channels.get(&line.channel)
    }

    pub fn label(&self, line: &LineId) -> String {
        self.channel(line).map_or_else(
            || title_case(&line.channel),
            |channel| channel.label.clone(),
        )
    }

    pub fn color(&self, line: &LineId) -> Color {
        self.channel(line)
            .map_or(Color::UNKNOWN_SENSOR, |channel| channel.color)
    }

    /// What an rpm value really is, when the label says so.
    pub fn unit(&self, line: &LineId) -> Option<&str> {
        if line.kind != DataType::Rpm {
            return None;
        }
        self.channel(line)?.unit.as_deref()
    }

    /// Tables leave out lighting and LCD channels.
    pub fn in_tables(&self, line: &LineId) -> bool {
        self.channel(line).is_some_and(|channel| channel.in_tables)
    }

    pub fn compare(&self, a: &LineId, b: &LineId) -> Ordering {
        let device = |line: &LineId| {
            self.devices
                .iter()
                .position(|device| device.uid == line.device_uid)
                .unwrap_or(usize::MAX)
        };
        device(a)
            .cmp(&device(b))
            .then_with(|| match (self.channel(a), self.channel(b)) {
                (Some(a), Some(b)) => a.rank.cmp(&b.rank),
                (a, b) => b.is_some().cmp(&a.is_some()),
            })
            .then_with(|| natural_cmp(&a.channel, &b.channel))
            .then_with(|| a.kind.cmp(&b.kind))
    }
}

impl CatalogDevice {
    fn new(
        device: &Device,
        ui: &UiSettings,
        overrides: &NameOverrides,
        default_colors: &HashMap<DeviceChannel, Color>,
    ) -> Self {
        let given = overrides.devices.get(&device.uid);
        let saved = ui
            .devices
            .iter()
            .position(|uid| *uid == device.uid)
            .and_then(|index| ui.device_settings.get(index));
        let menu = ui
            .menu_order
            .iter()
            .find(|item| item.id == device.uid)
            .map(|item| item.children.as_slice())
            .unwrap_or_default();
        let info = device.info.clone().unwrap_or_default();

        let color_of = |name: &str| {
            let user = saved.and_then(|saved| {
                let index = saved.names.iter().position(|saved| saved == name)?;
                let settings = saved.sensor_and_channel_settings.get(index)?;
                Color::parse(settings.user_color.as_deref()?)
            });
            let id = DeviceChannel {
                device_uid: device.uid.clone(),
                channel_name: name.to_owned(),
            };
            user.or_else(|| default_colors.get(&id).copied())
                .unwrap_or(Color::UNKNOWN_SENSOR)
        };
        let menu_rank = |name: &str| {
            let child = format!("{}_{name}", device.uid);
            menu.iter()
                .position(|item| *item == child)
                .unwrap_or(usize::MAX)
        };
        let names = |name: &str| given.and_then(|device| device.channels.get(name));

        let temps = info.temps.iter().map(|(name, temp)| {
            let channel = Channel {
                label: temp.label.clone(),
                unit: None,
                color: color_of(name),
                rank: Rank {
                    menu: menu_rank(name),
                    group: 0,
                },
                in_tables: true,
            };
            (name.clone(), channel)
        });
        let mut channels: HashMap<_, _> = temps.collect();
        for (name, channel) in &info.channels {
            let label = channel_label(name, channel);
            channels.insert(
                name.clone(),
                Channel {
                    unit: unit(&label, names(name)),
                    label,
                    color: color_of(name),
                    rank: Rank {
                        menu: menu_rank(name),
                        group: group(channel),
                    },
                    in_tables: channel.lcd_info.is_none() && channel.lighting_modes.is_empty(),
                },
            );
        }
        let given_name = given.and_then(|device| device.name.clone());
        Self {
            uid: device.uid.clone(),
            name: given_name
                .or_else(|| info.model.filter(|model| model.is_empty().not()))
                .unwrap_or_else(|| short_name(&device.name)),
            color: saved.and_then(|saved| Color::parse(saved.user_color.as_deref()?)),
            channels,
        }
    }
}

/// `amdgpu (0000:03:00.0)` is `amdgpu` in the web UI.
fn short_name(name: &str) -> String {
    name.split(" (").next().unwrap_or(name).to_owned()
}

/// The daemon already serves the user's label in place of the detected one.
fn channel_label(name: &str, info: &ChannelInfo) -> String {
    let served = info.label.clone().unwrap_or_else(|| title_case(name));
    if info.speed_options.is_some() {
        served
    } else if info.lighting_modes.is_empty().not() {
        title_case(name)
    } else if info.lcd_modes.is_empty().not() {
        name.to_uppercase()
    } else {
        served
    }
}

/// The web UI's default channel order (`getChannelPrio` in `DeviceStore.ts`), after temperatures.
fn group(info: &ChannelInfo) -> u8 {
    let label = info.label.as_deref().unwrap_or_default().to_lowercase();
    if info.speed_options.is_some() {
        11
    } else if info.lighting_modes.is_empty().not() {
        12
    } else if info.lcd_info.is_some() {
        13
    } else if label.contains("freq") {
        1
    } else if label.contains("power") {
        2
    } else if label.contains("load") {
        3
    } else {
        14
    }
}

/// The web UI's rule (`channelUnit.ts`): the user's label first, so that a user's `[rpm]` resets a
/// unit the driver named.
fn unit(label: &str, names: Option<&ChannelNameOverrides>) -> Option<String> {
    let detected = names
        .filter(|names| names.label.is_some())
        .and_then(|names| names.channel_label.as_deref());
    [Some(label), detected]
        .into_iter()
        .flatten()
        .find_map(label_unit)
        .filter(|unit| unit.eq_ignore_ascii_case("rpm").not())
        .map(str::to_owned)
}

/// `Flow [dL/h]` names its unit in the trailing bracket.
fn label_unit(label: &str) -> Option<&str> {
    let (_, unit) = label.trim_end().strip_suffix(']')?.rsplit_once('[')?;
    let is_unit = unit.is_empty().not()
        && unit.chars().count() <= UNIT_LEN_MAX
        && unit.contains(|c: char| c.is_whitespace() || c == ']').not();
    is_unit.then_some(unit)
}

fn title_case(name: &str) -> String {
    let mut in_word = false;
    name.chars()
        .map(|c| {
            let starts = in_word.not() && (c.is_ascii_alphanumeric() || c == '_');
            in_word = (in_word || starts) && c.is_whitespace().not();
            match (starts, in_word) {
                (true, _) => c.to_ascii_uppercase(),
                (false, true) => c.to_ascii_lowercase(),
                (false, false) => c,
            }
        })
        .collect()
}

/// `fan2` before `fan10`.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut rest_a, mut rest_b) = (a.as_str(), b.as_str());
    loop {
        let (Some(first_a), Some(first_b)) = (rest_a.chars().next(), rest_b.chars().next()) else {
            return rest_a.len().cmp(&rest_b.len());
        };
        let order = if first_a.is_ascii_digit() && first_b.is_ascii_digit() {
            let (number_a, after_a) = leading_number(rest_a);
            let (number_b, after_b) = leading_number(rest_b);
            (rest_a, rest_b) = (after_a, after_b);
            // Without leading zeros the longer number is the larger one.
            (number_a.len(), number_a).cmp(&(number_b.len(), number_b))
        } else {
            rest_a = &rest_a[first_a.len_utf8()..];
            rest_b = &rest_b[first_b.len_utf8()..];
            first_a.cmp(&first_b)
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

fn leading_number(text: &str) -> (&str, &str) {
    let end = text
        .find(|c: char| c.is_ascii_digit().not())
        .unwrap_or(text.len());
    let (number, rest) = text.split_at(end);
    (number.trim_start_matches('0'), rest)
}

/// The channels and kinds of data one dashboard shows.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// Empty means all.
    kinds: Vec<DataType>,
    /// Empty means all.
    channels: HashSet<DeviceChannel>,
}

impl Selection {
    pub fn new(dashboard: &Dashboard, ui: &UiSettings) -> Self {
        let tags: Vec<&String> = dashboard
            .selected_tags
            .iter()
            .filter(|tag| ui.tag_names.contains(tag))
            .collect();
        let tagged = ui
            .devices
            .iter()
            .zip(&ui.device_settings)
            .flat_map(|(device_uid, device)| {
                device
                    .names
                    .iter()
                    .zip(&device.sensor_and_channel_settings)
                    .filter(|(_, channel)| channel.tags.iter().any(|tag| tags.contains(&tag)))
                    .map(|(name, _)| DeviceChannel {
                        device_uid: device_uid.clone(),
                        channel_name: name.clone(),
                    })
            });
        Self {
            kinds: dashboard.data_types.clone(),
            channels: tagged
                .chain(dashboard.device_channel_names.iter().cloned())
                .collect(),
        }
    }

    /// What this dashboard shows of one reading.
    pub fn readings(&self, devices: &[DeviceStatus]) -> Vec<(LineId, f64)> {
        devices
            .iter()
            .filter_map(|device| Some((device, device.status_history.last()?)))
            .flat_map(|(device, status)| self.device_readings(&device.uid, status))
            .collect()
    }

    pub fn device_readings(&self, uid: &str, status: &Status) -> Vec<(LineId, f64)> {
        let temps = status
            .temps
            .iter()
            .map(|temp| (&temp.name, DataType::Temp, temp.temp));
        let channels = status.channels.iter().flat_map(|channel| {
            let duty_kind = if channel.name.ends_with("Load") {
                DataType::Load
            } else {
                DataType::Duty
            };
            [
                // The daemon sends fractions from its PWM conversion. The web UI rounds them too.
                (duty_kind, channel.duty.map(f64::round)),
                (DataType::Rpm, channel.rpm.map(f64::from)),
                (DataType::Freq, channel.freq.map(f64::from)),
                (DataType::Watts, channel.watts),
            ]
            .into_iter()
            .filter_map(|(kind, value)| Some((&channel.name, kind, value?)))
        });
        temps
            .chain(channels)
            .filter(|(_, kind, _)| self.kinds.is_empty() || self.kinds.contains(kind))
            .map(|(name, kind, value)| {
                let line = LineId {
                    device_uid: uid.to_owned(),
                    channel: name.clone(),
                    kind,
                };
                (line, value)
            })
            .filter(|(line, _)| self.includes(line))
            .collect()
    }

    fn includes(&self, line: &LineId) -> bool {
        self.channels.is_empty()
            || self.channels.contains(&DeviceChannel {
                device_uid: line.device_uid.clone(),
                channel_name: line.channel.clone(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> Vec<Device> {
        serde_json::from_str(
            r#"[
            {"uid":"h","name":"nct6799 (isa)","type":"Hwmon","type_index":1,"info":{
                "channels":{
                    "fan10":{"label":"CPU","speed_options":{}},
                    "fan2":{"speed_options":{}},
                    "flow":{"label":"Loop [dL/h]"},
                    "ring":{"lighting_modes":[{"name":"off"}]}},
                "temps":{"temp1":{"label":"Board"}}}},
            {"uid":"c","name":"cpu","type":"CPU","type_index":1,"info":{
                "model":"Ryzen 9","channels":{"CPU Load":{"label":"CPU Load"}},"temps":{}}}]"#,
        )
        .unwrap()
    }

    fn ui(json: &str) -> UiSettings {
        serde_json::from_str(json).unwrap()
    }

    fn catalog(ui: &UiSettings, overrides: &str) -> Catalog {
        Catalog::new(
            devices(),
            ui,
            &serde_json::from_str(overrides).unwrap(),
            &[],
        )
    }

    fn line(device: &str, channel: &str, kind: DataType) -> LineId {
        LineId {
            device_uid: device.to_owned(),
            channel: channel.to_owned(),
            kind,
        }
    }

    #[test]
    fn names_follow_the_web_ui() {
        let catalog = catalog(
            &UiSettings::default(),
            r#"{"devices":{"c":{"name":"My CPU"}}}"#,
        );
        assert_eq!(catalog.device("h").unwrap().name, "nct6799");
        assert_eq!(catalog.device("c").unwrap().name, "My CPU");
        assert_eq!(catalog.label(&line("h", "temp1", DataType::Temp)), "Board");
        assert_eq!(catalog.label(&line("h", "fan2", DataType::Rpm)), "Fan2");
        assert_eq!(
            catalog.label(&line("h", "gone fan", DataType::Rpm)),
            "Gone Fan"
        );
    }

    #[test]
    fn a_label_can_name_another_unit_for_rpm() {
        let flow = line("h", "flow", DataType::Rpm);
        let detected = catalog(&UiSettings::default(), "{}");
        assert_eq!(detected.unit(&flow), Some("dL/h"));
        assert_eq!(detected.unit(&line("h", "flow", DataType::Duty)), None);
        for (label, names, expected) in [
            (
                "Loop",
                r#"{"label":"Loop","channel_label":"x [l/h]"}"#,
                Some("l/h"),
            ),
            (
                "Loop [rpm]",
                r#"{"label":"Loop [rpm]","channel_label":"x [l/h]"}"#,
                None,
            ),
            ("Loop [front of case]", "{}", None),
            ("Loop []", "{}", None),
        ] {
            let names: ChannelNameOverrides = serde_json::from_str(names).unwrap();
            assert_eq!(unit(label, Some(&names)).as_deref(), expected, "{label}");
        }
    }

    #[test]
    fn lines_sort_like_the_web_ui() {
        let mut lines = vec![
            line("h", "ring", DataType::Duty),
            line("h", "fan10", DataType::Rpm),
            line("h", "fan2", DataType::Rpm),
            line("h", "fan2", DataType::Duty),
            line("h", "temp1", DataType::Temp),
            line("c", "CPU Load", DataType::Load),
        ];
        let sorted = |catalog: &Catalog, lines: &mut Vec<LineId>| -> Vec<String> {
            lines.sort_by(|a, b| catalog.compare(a, b));
            lines
                .iter()
                .map(|line| format!("{}{:?}", line.channel, line.kind))
                .collect()
        };
        assert_eq!(
            sorted(&catalog(&UiSettings::default(), "{}"), &mut lines),
            [
                "CPU LoadLoad",
                "temp1Temp",
                "fan2Duty",
                "fan2Rpm",
                "fan10Rpm",
                "ringDuty"
            ]
        );
        let menu = ui(r#"{"menuOrder":[{"id":"h","children":["h_fan10","h_temp1"]}]}"#);
        assert_eq!(
            sorted(&catalog(&menu, "{}"), &mut lines),
            [
                "fan10Rpm",
                "temp1Temp",
                "fan2Duty",
                "fan2Rpm",
                "ringDuty",
                "CPU LoadLoad"
            ]
        );
    }

    #[test]
    fn the_users_colour_wins_over_the_default_one() {
        let ui = ui(r##"{"devices":["h"],"deviceSettings":[{"names":["fan2"],
                "sensorAndChannelSettings":[{"userColor":"#010203"}]}]}"##);
        let latest: Vec<DeviceStatus> = serde_json::from_str(
            r#"[{"uid":"h","status_history":[{"channels":[{"name":"fan2"},{"name":"fan10"}]}]}]"#,
        )
        .unwrap();
        let catalog = Catalog::new(devices(), &ui, &NameOverrides::default(), &latest);
        assert_eq!(
            catalog.color(&line("h", "fan2", DataType::Rpm)),
            Color::rgb(1, 2, 3)
        );
        assert_eq!(
            catalog.color(&line("h", "fan10", DataType::Rpm)),
            default_colors(&devices(), &latest)[&DeviceChannel {
                device_uid: "h".to_owned(),
                channel_name: "fan10".to_owned(),
            }]
        );
    }

    #[test]
    fn only_lighting_and_lcd_channels_stay_out_of_tables() {
        let catalog = catalog(&UiSettings::default(), "{}");
        assert!(catalog.in_tables(&line("h", "fan2", DataType::Duty)));
        assert!(catalog.in_tables(&line("h", "ring", DataType::Duty)).not());
    }

    const TAGGED: &str = r#"{"tagNames":["quiet"],"devices":["h"],"deviceSettings":[{
        "names":["fan2","temp1"],
        "sensorAndChannelSettings":[{"tags":["quiet"]},{"tags":["old"]}]}]}"#;

    fn shown(dashboard: &str) -> Vec<String> {
        let status: Vec<DeviceStatus> = serde_json::from_str(
            r#"[{"uid":"h","status_history":[{"temps":[{"name":"temp1","temp":30}],
                "channels":[{"name":"fan2","duty":40,"rpm":900},{"name":"fan10","rpm":0}]}]},
                {"uid":"c","status_history":[{"channels":[{"name":"CPU Load","duty":7}]}]}]"#,
        )
        .unwrap();
        let dashboard: Dashboard = serde_json::from_str(dashboard).unwrap();
        Selection::new(&dashboard, &ui(TAGGED))
            .readings(&status)
            .into_iter()
            .map(|(line, value)| format!("{} {:?} {value}", line.channel, line.kind))
            .collect()
    }

    #[test]
    fn a_dashboard_without_filters_shows_everything() {
        assert_eq!(
            shown("{}"),
            [
                "temp1 Temp 30",
                "fan2 Duty 40",
                "fan2 Rpm 900",
                "fan10 Rpm 0",
                "CPU Load Load 7"
            ]
        );
    }

    /// 127 and 128 are neighbouring PWM values, so a pump at 50% flickers between them.
    #[test]
    fn duties_are_whole_percents_and_temps_and_watts_are_not() {
        let device: DeviceStatus = serde_json::from_str(
            r#"{"uid":"h","status_history":[{"temps":[{"name":"liquid","temp":30.4}],
                "channels":[{"name":"pump","duty":49.80392156862745},
                    {"name":"fan","duty":50.19607843137255},
                    {"name":"CPU Load","duty":7.6},{"name":"power","watts":36.7}]}]}"#,
        )
        .unwrap();

        let readings = Selection::new(&Dashboard::default(), &UiSettings::default())
            .readings(&[device])
            .into_iter()
            .map(|(_, value)| value)
            .collect::<Vec<_>>();

        assert_eq!(readings, [30.4, 50.0, 50.0, 8.0, 36.7]);
    }

    #[test]
    fn data_types_tags_and_channels_filter() {
        assert_eq!(shown(r#"{"dataTypes":["Load"]}"#), ["CPU Load Load 7"]);
        assert_eq!(
            shown(r#"{"dataTypes":["RPM"],"selectedTags":["quiet"]}"#),
            ["fan2 Rpm 900"]
        );
        assert_eq!(
            shown(
                r#"{"dataTypes":["RPM","Temp"],"selectedTags":["quiet"],
                "deviceChannelNames":[{"deviceUID":"h","channelName":"temp1"}]}"#
            ),
            ["temp1 Temp 30", "fan2 Rpm 900"]
        );
    }

    #[test]
    fn a_deleted_tag_does_not_filter() {
        assert_eq!(
            shown(r#"{"dataTypes":["Temp"],"selectedTags":["old"]}"#),
            ["temp1 Temp 30"]
        );
    }
}

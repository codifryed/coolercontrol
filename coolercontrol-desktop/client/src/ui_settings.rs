// SPDX-FileCopyrightText: 2026 Guy Boldon and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The web UI's own settings, which the daemon stores for it. Read only: the page replaces the
//! whole block when it saves, so a second writer would lose changes.

use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UiSettings {
    pub devices: Vec<String>,
    /// One for each of `devices`.
    pub device_settings: Vec<DeviceUiSettings>,
    pub dashboards: Vec<Dashboard>,
    pub home_dashboard: Option<String>,
    pub theme_mode: String,
    /// Theme token to a `r g b` or `r g b a` value.
    pub custom_theme: BTreeMap<String, String>,
    pub chart_line_scale: f64,
    pub time24: bool,
    pub menu_order: Vec<MenuOrderItem>,
    /// 1 shows rpm and MHz, 1000 krpm and GHz.
    pub frequency_precision: f64,
    pub interface_font: String,
    pub tag_names: Vec<String>,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            devices: Vec::new(),
            device_settings: Vec::new(),
            dashboards: Vec::new(),
            home_dashboard: None,
            theme_mode: "system".to_owned(),
            custom_theme: BTreeMap::new(),
            chart_line_scale: 1.5,
            time24: false,
            menu_order: Vec::new(),
            frequency_precision: 1.0,
            interface_font: "bundled".to_owned(),
            tag_names: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceUiSettings {
    pub user_color: Option<String>,
    pub names: Vec<String>,
    /// One for each of `names`.
    pub sensor_and_channel_settings: Vec<ChannelUiSettings>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChannelUiSettings {
    pub user_color: Option<String>,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct MenuOrderItem {
    pub id: String,
    /// `<device uid>_<channel name>` each.
    pub children: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Dashboard {
    pub uid: String,
    pub name: String,
    pub chart_type: ChartType,
    pub time_range_seconds: u32,
    pub auto_scale_degree: bool,
    pub auto_scale_frequency: bool,
    pub auto_scale_watts: bool,
    pub degree_max: f64,
    pub degree_min: f64,
    pub frequency_max: f64,
    pub frequency_min: f64,
    pub watts_max: f64,
    pub watts_min: f64,
    /// Empty means all.
    pub data_types: Vec<DataType>,
    pub selected_tags: Vec<String>,
    /// Empty means all, unless a tag picks channels.
    pub device_channel_names: Vec<DeviceChannel>,
}

impl Default for Dashboard {
    fn default() -> Self {
        Self {
            uid: String::new(),
            name: String::new(),
            chart_type: ChartType::TimeChart,
            time_range_seconds: 60,
            auto_scale_degree: false,
            auto_scale_frequency: true,
            auto_scale_watts: true,
            degree_max: 100.0,
            degree_min: 0.0,
            frequency_max: 10_000.0,
            frequency_min: 0.0,
            watts_max: 800.0,
            watts_min: 0.0,
            data_types: Vec::new(),
            selected_tags: Vec::new(),
            device_channel_names: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub enum ChartType {
    Table,
    #[default]
    #[serde(rename = "Time Chart", other)]
    TimeChart,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
pub enum DataType {
    Temp,
    Duty,
    Load,
    #[serde(rename = "RPM")]
    Rpm,
    Freq,
    Watts,
    /// From a newer daemon.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Deserialize)]
#[serde(default)]
pub struct DeviceChannel {
    #[serde(rename = "deviceUID")]
    pub device_uid: String,
    #[serde(rename = "channelName")]
    pub channel_name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_saved_dashboard_and_fills_in_the_rest() {
        let settings: UiSettings = serde_json::from_str(
            r#"{"dashboards":[{"uid":"a","name":"Fans","chartType":"Table",
                "dataTypes":["RPM","Duty","Sparkles"],"showLimitLines":true,
                "deviceChannelNames":[{"deviceUID":"d1","channelName":"fan1"}]},
                {"uid":"b","chartType":"Pie"}],
                "somethingNew":{"x":1}}"#,
        )
        .unwrap();
        let [fans, other] = settings.dashboards.as_slice() else {
            panic!("two dashboards");
        };
        assert_eq!(fans.chart_type, ChartType::Table);
        assert_eq!(
            fans.data_types,
            [DataType::Rpm, DataType::Duty, DataType::Unknown]
        );
        assert_eq!(fans.device_channel_names[0].channel_name, "fan1");
        assert_eq!(fans.time_range_seconds, 60);
        assert_eq!(other.chart_type, ChartType::TimeChart);
        assert_eq!(settings.theme_mode, "system");
    }
}

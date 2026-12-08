// SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;

use crate::device::{
    ChannelInfo, ChannelKind, DeviceInfo, DriverInfo, DriverType, LightingMode, SpeedOptions,
    StatusRefill,
};
use crate::repositories::liquidctl::base_driver::BaseDriver;
use crate::repositories::liquidctl::liqctld_schema::DeviceResponse;
use crate::repositories::liquidctl::supported_devices::device_support::{
    ColorMode, DeviceSupport, StatusMap,
};

#[derive(Debug)]
pub struct MpgCoolerSupport;
// msi.py

impl MpgCoolerSupport {
    pub fn new() -> Self {
        Self {}
    }
}

impl DeviceSupport for MpgCoolerSupport {
    fn supported_driver(&self) -> BaseDriver {
        BaseDriver::MpgCooler
    }

    #[allow(clippy::too_many_lines)]
    fn extract_info(&self, device_response: &DeviceResponse) -> DeviceInfo {
        let mut channels = HashMap::new();
        channels.insert(
            "pump".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    min_duty: 60,
                    max_duty: 100,
                    fixed_enabled: true,
                    extension: None,
                }),
            },
        );
        channels.insert(
            "waterblock-fan".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    min_duty: 0,
                    max_duty: 100,
                    fixed_enabled: true,
                    extension: None,
                }),
            },
        );
        channels.insert(
            "fan1".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    min_duty: 20,
                    max_duty: 100,
                    fixed_enabled: true,
                    extension: None,
                }),
            },
        );
        channels.insert(
            "fan2".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    min_duty: 20,
                    max_duty: 100,
                    fixed_enabled: true,
                    extension: None,
                }),
            },
        );
        channels.insert(
            "fan3".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    min_duty: 20,
                    max_duty: 100,
                    fixed_enabled: true,
                    extension: None,
                }),
            },
        );

        let lighting_speeds = vec!["0".to_string(), "1".to_string(), "2".to_string()];
        let lighting_modes = self.get_color_channel_modes(None);
        channels.insert(
            "sync".to_string(),
            ChannelInfo {
                label: None,
                kind: ChannelKind::Lighting(lighting_modes),
            },
        );

        DeviceInfo {
            channels,
            lighting_speeds,
            temp_min: 0,
            temp_max: 100,
            driver_info: DriverInfo {
                drv_type: DriverType::Liquidctl,
                name: Some(self.supported_driver().to_string()),
                version: device_response.liquidctl_version.clone(),
                locations: self.collect_driver_locations(device_response),
            },
            ..Default::default()
        }
    }

    fn get_color_channel_modes(&self, _channel_name: Option<&str>) -> Vec<LightingMode> {
        let color_modes = vec![
            // A min of 0 with a max above 0 marks a mode with a "rainbow" option, used when no
            // colors are given.
            ColorMode::new("disable", 0, 0, false, false),
            ColorMode::new("steady", 1, 1, false, false),
            ColorMode::new("breathing", 1, 1, true, false),
            ColorMode::new("clock", 0, 2, true, false),
            ColorMode::new("color ring", 0, 0, true, false),
            ColorMode::new("color ring double flashing", 0, 0, true, false),
            ColorMode::new("color ring flashing", 0, 0, true, false),
            ColorMode::new("color shift", 0, 0, true, false),
            ColorMode::new("color wave", 0, 2, true, false),
            ColorMode::new("disable2", 0, 0, false, false),
            ColorMode::new("double flashing", 0, 1, true, false),
            ColorMode::new("double meteor", 0, 0, true, false),
            ColorMode::new("energy", 0, 0, true, false),
            ColorMode::new("fire", 1, 2, true, false),
            ColorMode::new("flashing", 0, 1, true, false),
            ColorMode::new("lightning", 1, 1, true, false),
            ColorMode::new("marquee", 1, 1, true, false),
            ColorMode::new("meteor", 0, 1, true, false),
            ColorMode::new("msi marquee", 0, 1, true, false),
            ColorMode::new("planetary", 0, 0, true, false),
            ColorMode::new("rainbow double flashing", 0, 0, true, false),
            ColorMode::new("rainbow flashing", 0, 0, true, false),
            ColorMode::new("rainbow wave", 0, 0, true, false),
            ColorMode::new("random", 0, 0, true, false),
            ColorMode::new("stack", 0, 1, true, false),
            ColorMode::new("visor", 0, 2, true, false),
            ColorMode::new("water drop", 0, 1, true, false),
        ];
        self.convert_to_channel_lighting_modes(color_modes)
    }

    fn refill_temperatures(&self, _status_map: &StatusMap, _refill: &mut StatusRefill<'_>) {}

    fn refill_channel_statuses(
        &self,
        status_map: &StatusMap,
        _device_index: u8,
        refill: &mut StatusRefill<'_>,
    ) {
        self.add_multiple_fans_status(status_map, refill);
        self.add_single_pump_status(status_map, refill);
        self.add_single_water_block_status(status_map, refill);
        refill
            .channels_mut()
            .sort_unstable_by(|s1, s2| s1.name.cmp(&s2.name));
    }
}

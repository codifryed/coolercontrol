// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::ops::Not;
use std::path::PathBuf;
use std::time::Duration;
use strum::{Display, EnumString};
use thiserror::Error;

use crate::device::ChannelName;
use crate::device::ChannelSample;
use crate::device::Device;
use crate::device::DeviceName;
use crate::device::DeviceUID;
use crate::device::Duty;
use crate::device::Temp;
use crate::device::TempName;
use crate::device::UID;

pub type ProfileUID = UID;
pub type FunctionUID = UID;
/// A Custom Sensor's id. It names the sensor's temp or, for any other metric, its
/// channel on the Custom Sensors device.
pub type CustomSensorId = String;
pub type R = u8;
pub type G = u8;
pub type B = u8;
type Weight = u8;
pub type Offset = i8;

pub const DEFAULT_PROFILE_UID: &str = "0";
pub const DEFAULT_FUNCTION_UID: &str = "0";

/// Setting is used to store applied Settings to a device channel.
/// These are the general core settings that apply to a wide range of device and channel types.
/// Specialized settings are stored in `DeviceExtensions` and `ChannelExtensions`.
/// Only one specific lighting or speed setting is applied to a specific channel at a time.
///
/// The kind of setting is enforced at the type level via `SettingKind`. The serialized
/// shape is preserved (flat fields under the channel object) for backwards compatibility
/// with both the persisted TOML config and existing REST clients.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Setting {
    pub channel_name: ChannelName,

    #[serde(flatten)]
    pub kind: SettingKind,
}

/// The variant of a channel `Setting`. Exactly one variant applies to a channel at a time.
///
/// Serialization uses `#[serde(untagged)]` with each variant carrying a single field
/// whose name matches the legacy flat shape. Combined with `#[serde(flatten)]` on
/// `Setting::kind`, the on-the-wire form is identical to the old flat struct.
///
/// The variant declaration order is the deliberate dispatch precedence: when a malformed
/// payload contains keys from more than one variant, the first declared variant wins.
/// This order matches the engine dispatch in `engine::main` so the read path and apply
/// path agree on the same precedence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SettingKind {
    /// Reset the channel to its hardware default. Only `true` is meaningful;
    /// `false` is treated as a no-op by the engine. This variant is never persisted
    /// to the TOML config (it is only used as an in-flight command).
    Reset { reset_to_default: bool },

    /// Apply a fixed duty speed to the channel. eg: 20 (%)
    SpeedFixed { speed_fixed: Duty },

    /// Apply the named profile to the channel.
    Profile { profile_uid: ProfileUID },

    /// Apply lighting settings to the channel.
    Lighting { lighting: LightingSettings },

    /// Apply LCD settings to the channel.
    Lcd { lcd: LcdSettings },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LightingSettings {
    /// The lighting mode name
    pub mode: String,

    /// The speed to set
    pub speed: Option<String>,

    /// run backwards or not
    pub backward: Option<bool>,

    /// a list of RGB tuple values, eg [(20,20,120), (0,0,255)]
    pub colors: Vec<(R, G, B)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TempSource {
    /// The internal name for this Temperature Source. NOT the `TempInfo` Label.
    pub temp_name: TempName,

    /// The associated device uid containing current temp values
    pub device_uid: DeviceUID,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Display, EnumString, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum LcdModeName {
    None,
    Liquid,
    Image,
    Temp,
    Carousel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LcdSettings {
    /// The LCD brightness (0-100%).
    pub brightness: Option<u8>,

    /// The LCD orientation (0, 90, 180, 270). Applies across modes, so it stays shared.
    pub orientation: Option<u16>,

    /// The mode and its mode-specific fields. Flattened so `mode` and the payload stay flat
    /// siblings of the shared fields on the wire (the legacy shape).
    #[serde(flatten)]
    pub mode: LcdModeKind,
}

/// LCD mode and its mode-specific fields, internally tagged on the `mode` discriminator
/// (lowercase, as before). Named `LcdModeKind` to avoid colliding with `device::LcdMode`, the
/// device-capability struct. The per-mode fields stay `Option` for now: the enum already makes
/// a mode structurally unable to carry another mode's field; requiredness is still enforced by
/// the existing apply-time validation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum LcdModeKind {
    None,
    Liquid,
    Image {
        /// Processed (preprocessed) image file path location.
        image_file_processed: Option<String>,
    },
    Temp {
        temp_source: Option<TempSource>,
    },
    Carousel {
        carousel: Option<LcdCarouselSettings>,
    },
}

impl LcdSettings {
    pub fn mode_name(&self) -> LcdModeName {
        match self.mode {
            LcdModeKind::None => LcdModeName::None,
            LcdModeKind::Liquid => LcdModeName::Liquid,
            LcdModeKind::Image { .. } => LcdModeName::Image,
            LcdModeKind::Temp { .. } => LcdModeName::Temp,
            LcdModeKind::Carousel { .. } => LcdModeName::Carousel,
        }
    }

    pub fn image_file_processed(&self) -> Option<&String> {
        match &self.mode {
            LcdModeKind::Image {
                image_file_processed,
            } => image_file_processed.as_ref(),
            _ => None,
        }
    }

    pub fn temp_source(&self) -> Option<&TempSource> {
        match &self.mode {
            LcdModeKind::Temp { temp_source } => temp_source.as_ref(),
            _ => None,
        }
    }

    /// The device is part of the match: devices name their temps alike.
    pub fn shows_temp(&self, device_uid: &str, temp_name: &str) -> bool {
        self.temp_source()
            .is_some_and(|source| source.device_uid == device_uid && source.temp_name == temp_name)
    }

    pub fn carousel(&self) -> Option<&LcdCarouselSettings> {
        match &self.mode {
            LcdModeKind::Carousel { carousel } => carousel.as_ref(),
            _ => None,
        }
    }
}

impl std::fmt::Display for LcdModeKind {
    /// Matches the serialized `mode` tag.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            LcdModeKind::None => "none",
            LcdModeKind::Liquid => "liquid",
            LcdModeKind::Image { .. } => "image",
            LcdModeKind::Temp { .. } => "temp",
            LcdModeKind::Carousel { .. } => "carousel",
        };
        f.write_str(name)
    }
}

impl LcdModeKind {
    /// Fields of the other modes are dropped: apply never read them.
    pub fn from_name(
        mode: LcdModeName,
        image_file_processed: Option<String>,
        temp_source: Option<TempSource>,
        carousel: Option<LcdCarouselSettings>,
    ) -> Self {
        match mode {
            LcdModeName::None => LcdModeKind::None,
            LcdModeName::Liquid => LcdModeKind::Liquid,
            LcdModeName::Image => LcdModeKind::Image {
                image_file_processed,
            },
            LcdModeName::Temp => LcdModeKind::Temp { temp_source },
            LcdModeName::Carousel => LcdModeKind::Carousel { carousel },
        }
    }
}

/// Settings for the LCD Carousel.
///
/// This can be used to have a carousel of images (static or gif), of sensor data,
/// or a combination of both.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct LcdCarouselSettings {
    /// The absolute path directory location for images for the carousel. All applicable images
    /// present are processed when the setting is applied.
    pub images_path: Option<String>,

    /// The interval in seconds (2-900) in which to change images in the carousel.
    pub interval: u64,
}

impl Default for LcdCarouselSettings {
    fn default() -> Self {
        Self {
            images_path: None,
            interval: 4,
        }
    }
}

/// Generous: some systems need a long wait before their hardware answers.
pub const STARTUP_DELAY_SECONDS_MAX: u16 = 120;

/// The engine sizes its stabilization window buffer from this floor.
pub const POLL_RATE_SECONDS_MIN: f64 = 0.5;
pub const POLL_RATE_SECONDS_MAX: f64 = 5.0;

/// Clamps to the supported range and rounds to the nearest half second.
pub fn clamp_poll_rate(poll_rate: f64) -> f64 {
    (poll_rate.clamp(POLL_RATE_SECONDS_MIN, POLL_RATE_SECONDS_MAX) * 2.).round() / 2.
}

/// Opt-in: each event triggers liquidctl scans, extra load on systems with frequent USB plug
/// events, for a small benefit.
pub const DEVICE_LISTENER_ENABLED_DEFAULT: bool = false;

/// General Settings for `CoolerControl`
#[allow(clippy::struct_excessive_bools)]
#[derive(Default, Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CoolerControlSettings {
    pub apply_on_boot: bool,
    pub no_init: bool,
    pub startup_delay: Duration,
    pub thinkpad_full_speed: bool,
    pub hide_duplicate_devices: bool,
    pub liquidctl_integration: bool,
    pub port: Option<u16>,
    pub ipv4_address: Option<String>,
    pub ipv6_address: Option<String>,
    pub compress: bool,
    pub poll_rate: f64,
    pub drivetemp_suspend: bool,
    pub tls_enabled: bool,
    pub tls_cert_path: Option<String>,
    pub tls_key_path: Option<String>,
    /// Custom origins to allow in CORS (for reverse proxy setups)
    pub origins: Vec<String>,
    /// Custom parent sources that may embed the `CoolerControl` UI
    pub frame_ancestors: Vec<String>,
    /// Allow unencrypted HTTP connections from non-localhost addresses
    pub allow_unencrypted: bool,
    /// Header to check for proxy client protocol (e.g., "X-Forwarded-Proto")
    pub protocol_header: Option<String>,
    /// Reverse proxies, as addresses or CIDR ranges, whose `X-Forwarded-For` names the client
    pub trusted_proxies: Vec<String>,
    /// Whether to auto-detect Super-I/O sensors and load kernel modules at startup
    pub sensors_auto_detect: bool,
    /// Whether to listen for kernel device add/remove events at startup
    pub device_listener_enabled: bool,
    /// Whether to apply the `label` and `ignore` statements from the lm-sensors configuration
    pub sensors_conf_enabled: bool,
    /// Whether outbound device-service TLS connections require a fingerprint the user
    /// pinned in advance, instead of trusting the peer on first contact.
    pub tls_strict: bool,
    /// Whether to log at DEBUG level. Read at startup, so a change applies after a restart.
    pub debug_logging: bool,
}

/// Device Specific settings that generally apply to how the application deals with the device.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct CCDeviceSettings {
    /// The last-detected device name, stamped by the daemon. Names disabled
    /// (blacklisted) devices and keeps the config file hand-navigable.
    /// Deprecated as a writable field: client-supplied values are ignored.
    /// User-defined names belong in the name overrides (overrides.toml).
    /// On read it carries the resolved display name.
    pub name: DeviceName,

    /// All communication with this device will be avoided if disabled
    pub disable: bool,

    /// Specialized settings (extensions) that apply to a specific device.
    pub extensions: DeviceExtensions,

    /// A list of channels specific settings, including disable and extension settings.
    pub channel_settings: HashMap<ChannelName, CCChannelSettings>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct CCChannelSettings {
    /// The last-detected channel label, stamped by the daemon. Names disabled
    /// channels. Deprecated as a writable field: client-supplied values are
    /// ignored. User-defined labels belong in the name overrides
    /// (overrides.toml). On read it carries the resolved display label.
    pub label: Option<String>,

    pub disabled: bool,

    /// Specialized settings (extensions) that apply to a specific device channel.
    pub extension: Option<ChannelExtensions>,
}

impl CCDeviceSettings {
    pub fn get_disabled_channels(&self) -> Vec<ChannelName> {
        self.channel_settings
            .iter()
            .filter_map(|(channel_name, channel_settings)| {
                channel_settings.disabled.then_some(channel_name)
            })
            .cloned()
            .collect()
    }
}

/// Device specific extension settings
/// This is used to store specialized settings (extensions) that apply to a specific device.
/// More than one of these settings can be applied at a time.
#[derive(Debug, Default, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeviceExtensions {
    /// Whether to enable Direct Access for the liquidctl driver,
    /// which will cause liquidctl to ignore the `HWMon` kernel driver
    pub direct_access: bool,

    /// The delay in milliseconds to force between applying settings to this device.
    /// This is to help with communication issues with some devices that may not handle
    /// multiple settings applied in quick succession. (The driver does not always handle this)
    pub delay_millis: u16,

    /// Whether a CPU device gets a frequency channel for each of its threads. Off by default:
    /// every channel keeps an hour of history.
    #[serde(default)]
    pub per_thread_freq: bool,
}

/// A save of `CoolerControl` settings for a specific Device. Extensions it leaves out keep their
/// saved values, so a client that predates one does not reset it.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct CCDeviceSettingsUpdate {
    /// Ignored: the daemon stamps the last-detected device name.
    pub name: DeviceName,

    /// All communication with this device will be avoided if disabled
    pub disable: bool,

    /// Specialized settings (extensions) that apply to a specific device.
    #[serde(default)]
    pub extensions: DeviceExtensionsUpdate,

    /// A list of channels specific settings, including disable and extension settings.
    pub channel_settings: HashMap<ChannelName, CCChannelSettings>,
}

/// Device extensions in a save. Each one left out keeps its saved value.
#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
pub struct DeviceExtensionsUpdate {
    /// See `DeviceExtensions.direct_access`.
    pub direct_access: Option<bool>,

    /// See `DeviceExtensions.delay_millis`.
    pub delay_millis: Option<u16>,

    /// See `DeviceExtensions.per_thread_freq`.
    pub per_thread_freq: Option<bool>,
}

impl CCDeviceSettingsUpdate {
    pub fn merged_onto(self, saved: &DeviceExtensions) -> CCDeviceSettings {
        let extensions = self.extensions;
        CCDeviceSettings {
            name: self.name,
            disable: self.disable,
            extensions: DeviceExtensions {
                direct_access: extensions.direct_access.unwrap_or(saved.direct_access),
                delay_millis: extensions.delay_millis.unwrap_or(saved.delay_millis),
                per_thread_freq: extensions.per_thread_freq.unwrap_or(saved.per_thread_freq),
            },
            channel_settings: self.channel_settings,
        }
    }
}

/// Device Channel specific settings
/// This is used to store specialized settings (extensions) that apply to a specific device channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum ChannelExtensions {
    /// Whether to use the device channel's internal hardware fan curve functionality.
    AutoHWCurve { auto_hw_curve_enabled: bool },

    /// Whether to use the AMDGPU RDNA3/4 features.
    /// It allows the device to run at zero RPM when the temperature is below a certain threshold.
    AmdRdnaGpu {
        /// Whether to use the internal HW Curve feature, instead of setting regular
        /// flat curves. Using this reduces functionality.
        hw_fan_curve_enabled: bool,
    },
}

/// Profile Settings
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Profile {
    #[schemars(length(min = 1))]
    pub uid: ProfileUID,

    #[schemars(
        length(min = 1, max = crate::api::MAX_NAME_CHARS),
        pattern(crate::api::NAME_PATTERN)
    )]
    pub name: String,

    /// The function uid to apply to this profile.
    pub function_uid: FunctionUID,

    /// The profile type and its type-specific fields. Flattened to keep the wire shape
    /// (`p_type` plus the active fields at the top level) identical to the pre-enum struct.
    #[serde(flatten)]
    pub kind: ProfileKind,
}

/// The profile type discriminator (`p_type`) and the fields valid for that type. Mutual
/// exclusivity is enforced by the type; per-variant fields stay `Option` so requiredness is left to
/// apply-time validation, keeping the input wire contract backward-compatible.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "p_type")]
pub enum ProfileKind {
    Default,
    Fixed {
        /// The fixed duty speed to set. eg: 20 (%)
        speed_fixed: Option<Duty>,
    },
    Graph {
        /// The profile temp/duty speeds to set. eg: [(20.0, 50), (25.7, 80)]
        speed_profile: Option<Vec<(Temp, Duty)>>,
        temp_source: Option<TempSource>,
        temp_min: Option<Temp>,
        temp_max: Option<Temp>,
    },
    Mix {
        member_profile_uids: Vec<ProfileUID>,
        mix_function_type: Option<ProfileMixFunctionType>,
    },
    Overlay {
        member_profile_uids: Vec<ProfileUID>,
        /// The graph offset to apply to the associated member profile. Can also be a static
        /// offset when there is only one duty/offset pair.
        offset_profile: Option<Vec<(Duty, Offset)>>,
    },
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            uid: DEFAULT_PROFILE_UID.to_string(),
            name: "Unmanaged".to_string(),
            function_uid: DEFAULT_FUNCTION_UID.to_string(),
            kind: ProfileKind::Default,
        }
    }
}

impl Profile {
    pub fn p_type(&self) -> ProfileType {
        match self.kind {
            ProfileKind::Default => ProfileType::Default,
            ProfileKind::Fixed { .. } => ProfileType::Fixed,
            ProfileKind::Graph { .. } => ProfileType::Graph,
            ProfileKind::Mix { .. } => ProfileType::Mix,
            ProfileKind::Overlay { .. } => ProfileType::Overlay,
        }
    }

    pub fn speed_fixed(&self) -> Option<Duty> {
        match &self.kind {
            ProfileKind::Fixed { speed_fixed } => *speed_fixed,
            _ => None,
        }
    }

    pub fn speed_profile(&self) -> Option<&Vec<(Temp, Duty)>> {
        match &self.kind {
            ProfileKind::Graph { speed_profile, .. } => speed_profile.as_ref(),
            _ => None,
        }
    }

    pub fn temp_source(&self) -> Option<&TempSource> {
        match &self.kind {
            ProfileKind::Graph { temp_source, .. } => temp_source.as_ref(),
            _ => None,
        }
    }

    pub fn member_profile_uids(&self) -> &[ProfileUID] {
        match &self.kind {
            ProfileKind::Mix {
                member_profile_uids,
                ..
            }
            | ProfileKind::Overlay {
                member_profile_uids,
                ..
            } => member_profile_uids,
            _ => &[],
        }
    }

    pub fn member_profile_uids_mut(&mut self) -> Option<&mut Vec<ProfileUID>> {
        match &mut self.kind {
            ProfileKind::Mix {
                member_profile_uids,
                ..
            }
            | ProfileKind::Overlay {
                member_profile_uids,
                ..
            } => Some(member_profile_uids),
            _ => None,
        }
    }

    pub fn mix_function_type(&self) -> Option<ProfileMixFunctionType> {
        match &self.kind {
            ProfileKind::Mix {
                mix_function_type, ..
            } => *mix_function_type,
            _ => None,
        }
    }

    pub fn offset_profile(&self) -> Option<&Vec<(Duty, Offset)>> {
        match &self.kind {
            ProfileKind::Overlay { offset_profile, .. } => offset_profile.as_ref(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Display, EnumString, Serialize, Deserialize, JsonSchema)]
pub enum ProfileType {
    Default,
    Fixed,
    Graph,
    Mix,
    Overlay,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Function {
    /// The Unique identifier for this function
    #[schemars(length(min = 1))]
    pub uid: FunctionUID,

    /// The user given name for this function
    #[schemars(
        length(min = 1, max = crate::api::MAX_NAME_CHARS),
        pattern(crate::api::NAME_PATTERN)
    )]
    pub name: String,

    /// The minimum duty change (step size) to apply
    /// Previously `duty_minimum`.
    #[serde(rename = "duty_minimum")]
    #[schemars(range(min = 1, max = 100))]
    pub step_size_min: Duty,

    /// The maximum duty change (step size) to apply
    /// A duty maximum of `0` indicates a fixed step size. Use `duty_minimum` to set the step size.
    /// Previously `duty_maximum`.
    #[serde(rename = "duty_maximum")]
    #[schemars(range(max = 100))]
    pub step_size_max: Duty,

    /// The minimum step size to apply when decreasing.
    /// A value of `0` indicates a symmetric step size. Use `duty_minimum` to set the step size.
    #[schemars(range(max = 100))]
    pub step_size_min_decreasing: Duty,

    /// The maximum step size to apply when decreasing.
    /// A value of `0` indicates a fixed step size.
    /// Use `step_size_min_decreasing` to set the step size.
    #[schemars(range(max = 100))]
    pub step_size_max_decreasing: Duty,

    /// Whether to temporarily bypass thresholds when fan speed remains unchanged for 30+ seconds to meet curve target.
    pub threshold_hopping: bool,

    /// Whether to bypass the minimum step size when the target duty is exactly 0% or 100%.
    /// Useful for ensuring fans fully stop or reach max RPM even when the change is below the
    /// minimum step size. The maximum step size is still respected. Disabled by default.
    #[serde(default)]
    pub bypass_min_at_extremes: bool,

    /// The function type and its type-specific fields. Flattened to keep the wire shape (`f_type`
    /// plus the active fields at the top level) identical to the pre-enum struct.
    #[serde(flatten)]
    pub kind: FunctionKind,
}

impl Default for Function {
    fn default() -> Self {
        Self {
            uid: DEFAULT_FUNCTION_UID.to_string(),
            name: "Default Function".to_string(),
            step_size_min: 2,
            step_size_max: 100,
            step_size_min_decreasing: 0,
            step_size_max_decreasing: 0,
            threshold_hopping: true,
            bypass_min_at_extremes: false,
            kind: FunctionKind::Identity,
        }
    }
}

impl Function {
    pub fn f_type(&self) -> FunctionType {
        match self.kind {
            FunctionKind::Identity => FunctionType::Identity,
            FunctionKind::Standard { .. } => FunctionType::Standard,
        }
    }

    pub fn deviance(&self) -> Option<Temp> {
        match &self.kind {
            FunctionKind::Standard { deviance, .. } => *deviance,
            FunctionKind::Identity => None,
        }
    }

    pub fn only_downward(&self) -> Option<bool> {
        match &self.kind {
            FunctionKind::Standard { only_downward, .. } => *only_downward,
            FunctionKind::Identity => None,
        }
    }

    pub fn response_delay(&self) -> Option<u8> {
        match &self.kind {
            FunctionKind::Standard { response_delay, .. } => *response_delay,
            FunctionKind::Identity => None,
        }
    }

    pub fn stabilization_window_up(&self) -> u8 {
        match &self.kind {
            FunctionKind::Standard {
                stabilization_window_up,
                ..
            } => *stabilization_window_up,
            FunctionKind::Identity => 0,
        }
    }

    pub fn stabilization_window_down(&self) -> u16 {
        match &self.kind {
            FunctionKind::Standard {
                stabilization_window_down,
                ..
            } => *stabilization_window_down,
            FunctionKind::Identity => 0,
        }
    }

    pub fn has_stabilization_window(&self) -> bool {
        self.stabilization_window_up() > 0 || self.stabilization_window_down() > 0
    }

    /// True when any hysteresis setting would hold the duty back. Hysteresis and stabilization
    /// windows are exclusive, so a Function may have this or a window, never both.
    pub fn has_hysteresis(&self) -> bool {
        self.deviance().is_some_and(|deviance| deviance > 0.0)
            || self.response_delay().is_some_and(|delay| delay > 0)
            || self.only_downward().unwrap_or(false)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Display, EnumString, Serialize, Deserialize, JsonSchema)]
pub enum FunctionType {
    Identity,
    Standard,
}

/// The function type discriminator (`f_type`) and the fields valid for that type. Most `Function`
/// fields (the step-size/hysteresis and safety-latch config) apply to every type and stay on
/// `Function`; only these are type-specific. Per-variant fields stay `Option` so requiredness is left
/// to apply-time validation, keeping the input wire contract backward-compatible.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "f_type")]
pub enum FunctionKind {
    Identity,
    Standard {
        /// The temperature deviance threshold in degrees
        deviance: Option<Temp>,

        /// Whether to apply settings only on the way down
        only_downward: Option<bool>,

        /// The response delay in seconds
        response_delay: Option<u8>,

        /// Seconds a rise in the target duty must persist before the fan follows it: the duty
        /// never rises above the lowest target seen in this window. `0` disables it. Exclusive
        /// with `deviance`, `response_delay` and `only_downward`, which must then be off.
        #[serde(default)]
        #[schemars(range(max = STABILIZATION_WINDOW_UP_SECONDS_MAX))]
        stabilization_window_up: u8,

        /// Seconds a drop in the target duty must persist before the fan follows it: the duty
        /// never drops below the highest target seen in this window. `0` disables it. Exclusive
        /// with `deviance`, `response_delay` and `only_downward`, which must then be off.
        #[serde(default)]
        #[schemars(range(max = STABILIZATION_WINDOW_DOWN_SECONDS_MAX))]
        stabilization_window_down: u16,
    },
}

pub const STABILIZATION_WINDOW_UP_SECONDS_MAX: u8 = 30;
pub const STABILIZATION_WINDOW_DOWN_SECONDS_MAX: u16 = 300;

#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Display,
    EnumString,
    Serialize,
    Deserialize,
    JsonSchema,
)]
pub enum ProfileMixFunctionType {
    Min,
    #[default]
    Max,
    Avg,
    Diff,
    Sum,
}

#[derive(Debug, Clone, PartialEq, Eq, Display, EnumString, Serialize, Deserialize, JsonSchema)]
pub enum CustomSensorType {
    Mix,
    File,
    Offset,
    TimeAverage,
    ExponentialMovingAvg,
}

#[derive(Debug, Clone, PartialEq, Eq, Display, EnumString, Serialize, Deserialize, JsonSchema)]
pub enum CustomSensorMixFunctionType {
    Min,
    Max,
    Delta,
    Avg,
    WeightedAvg,
    Sum,
}

/// The channel metric a Custom Sensor reads and reports. All of its sources share it.
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Display,
    EnumString,
    Serialize,
    Deserialize,
    JsonSchema,
)]
pub enum CustomSensorMetric {
    #[default]
    Temp,
    Duty,
    RPM,
    Freq,
    Watts,
}

impl CustomSensorMetric {
    pub fn is_temp(self) -> bool {
        self == Self::Temp
    }

    /// `index` 0 is the oldest history entry.
    pub fn read_at(self, device: &Device, index: usize, name: &str) -> Option<f64> {
        match self {
            Self::Temp => device.temp_at(index, name),
            Self::Duty | Self::RPM | Self::Freq | Self::Watts => {
                self.of_channel(device.channel_at(index, name)?)
            }
        }
    }

    pub fn read_latest(self, device: &Device, name: &str) -> Option<f64> {
        let index = device.history_len().checked_sub(1)?;
        self.read_at(device, index, name)
    }

    pub fn of_channel(self, sample: ChannelSample) -> Option<f64> {
        match self {
            Self::Temp => None,
            Self::Duty => sample.duty,
            Self::RPM => sample.rpm.map(f64::from),
            Self::Freq => sample.freq.map(f64::from),
            Self::Watts => sample.watts,
        }
    }

    /// Temperatures keep their range; the other metrics span far wider values.
    pub fn offset_limit(self) -> f64 {
        match self {
            Self::Temp => 100.,
            Self::Duty | Self::RPM | Self::Freq | Self::Watts => 1_000_000.,
        }
    }
}

/// The factor of a Scale & Offset sensor: finite, and with a magnitude inside
/// `SCALE_MAGNITUDE_MIN..=SCALE_MAGNITUDE_MAX`, which excludes 0. Negative inverts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub struct Scale(f64);

pub const SCALE_MAGNITUDE_MIN: f64 = 0.000_001;
pub const SCALE_MAGNITUDE_MAX: f64 = 1_000_000.;

impl Scale {
    pub fn get(self) -> f64 {
        self.0
    }

    /// Exactly 1: the value passes through unchanged.
    #[allow(clippy::float_cmp)]
    pub fn is_identity(self) -> bool {
        self.0 == 1.
    }
}

impl Default for Scale {
    fn default() -> Self {
        Self(1.)
    }
}

#[derive(Debug, Clone, Error, PartialEq)]
pub enum CustomSensorError {
    #[error("scale must be a finite number")]
    ScaleNotFinite,

    #[error(
        "scale must be non-zero with a magnitude between {} and {}",
        SCALE_MAGNITUDE_MIN,
        SCALE_MAGNITUDE_MAX
    )]
    ScaleOutOfRange,

    #[error("A {metric} Custom Sensor takes channel_source sources, not temp_source")]
    TempSourceOnChannelMetric { metric: CustomSensorMetric },

    #[error("A Temp Custom Sensor takes temp_source sources, not channel_source")]
    ChannelSourceOnTemp,
}

impl TryFrom<f64> for Scale {
    type Error = CustomSensorError;

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        if value.is_finite().not() {
            return Err(CustomSensorError::ScaleNotFinite);
        }
        if (SCALE_MAGNITUDE_MIN..=SCALE_MAGNITUDE_MAX)
            .contains(&value.abs())
            .not()
        {
            return Err(CustomSensorError::ScaleOutOfRange);
        }
        Ok(Self(value))
    }
}

impl From<Scale> for f64 {
    fn from(scale: Scale) -> Self {
        scale.0
    }
}

/// The sensor's metric says whether `name` is a temp or a channel of the device.
#[derive(Debug, Clone, PartialEq)]
pub struct SensorSource {
    pub device_uid: DeviceUID,

    /// The internal name, NOT the label.
    pub name: String,

    pub weight: Weight,
}

/// NOTE: serde and `JsonSchema` are bridged through the private [`CustomSensorWire`], which
/// keeps the source keys that clients and stored configs use. The runtime works on
/// [`SensorSource`] alone.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "CustomSensorWire", into = "CustomSensorWire")]
pub struct CustomSensor {
    /// Unique among the Custom Sensors, see [`CustomSensorId`].
    pub id: CustomSensorId,

    pub metric: CustomSensorMetric,

    pub kind: CustomSensorKind,

    /// Filled internally, see [`CustomSensorWire`].
    pub children: Vec<CustomSensorId>,

    pub parents: Vec<CustomSensorId>,
}

/// Not a hard limit, just protects the API.
pub const CUSTOM_SENSOR_SOURCES_MAX: usize = 50;
pub const TIME_WINDOW_SECONDS_MAX: u16 = 300;

/// Variant-specific payload of a `CustomSensor`, internally tagged on `cs_type`. Exactly one
/// variant is valid per sensor. Constraints the type cannot express (single source for
/// `Offset`/`TimeAverage`/`ExponentialMovingAvg`, `offset` within the metric's limit,
/// `time_window_seconds` in `1..=300`) are enforced at the API boundary in
/// `validate_custom_sensor`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "cs_type")]
pub enum CustomSensorKind<S = SensorSource> {
    Mix {
        mix_function: CustomSensorMixFunctionType,
        #[schemars(length(min = 1, max = CUSTOM_SENSOR_SOURCES_MAX))]
        sources: Vec<S>,
    },
    File {
        file_path: PathBuf,
    },
    /// Scale & Offset: `source * scale + offset`.
    Offset {
        /// 1 when absent.
        #[serde(default)]
        #[schemars(with = "f64")]
        scale: Scale,
        offset: f64,
        #[schemars(length(min = 1, max = 1))]
        sources: Vec<S>,
    },
    TimeAverage {
        #[schemars(range(min = 1, max = TIME_WINDOW_SECONDS_MAX))]
        time_window_seconds: u16,
        #[schemars(length(min = 1, max = 1))]
        sources: Vec<S>,
    },
    ExponentialMovingAvg {
        #[schemars(range(min = 1, max = TIME_WINDOW_SECONDS_MAX))]
        time_window_seconds: u16,
        #[schemars(length(min = 1, max = 1))]
        sources: Vec<S>,
    },
}

impl<S> CustomSensorKind<S> {
    fn try_map_sources<T, E>(
        self,
        convert: impl FnMut(S) -> Result<T, E>,
    ) -> Result<CustomSensorKind<T>, E> {
        let kind = match self {
            Self::Mix {
                mix_function,
                sources,
            } => CustomSensorKind::Mix {
                mix_function,
                sources: sources.into_iter().map(convert).collect::<Result<_, E>>()?,
            },
            Self::File { file_path } => CustomSensorKind::File { file_path },
            Self::Offset {
                scale,
                offset,
                sources,
            } => CustomSensorKind::Offset {
                scale,
                offset,
                sources: sources.into_iter().map(convert).collect::<Result<_, E>>()?,
            },
            Self::TimeAverage {
                time_window_seconds,
                sources,
            } => CustomSensorKind::TimeAverage {
                time_window_seconds,
                sources: sources.into_iter().map(convert).collect::<Result<_, E>>()?,
            },
            Self::ExponentialMovingAvg {
                time_window_seconds,
                sources,
            } => CustomSensorKind::ExponentialMovingAvg {
                time_window_seconds,
                sources: sources.into_iter().map(convert).collect::<Result<_, E>>()?,
            },
        };
        Ok(kind)
    }

    fn map_sources<T>(self, mut convert: impl FnMut(S) -> T) -> CustomSensorKind<T> {
        match self.try_map_sources(|source| Ok::<T, Infallible>(convert(source))) {
            Ok(kind) => kind,
            Err(never) => match never {},
        }
    }
}

impl CustomSensor {
    pub fn sources(&self) -> &[SensorSource] {
        match &self.kind {
            CustomSensorKind::Mix { sources, .. }
            | CustomSensorKind::Offset { sources, .. }
            | CustomSensorKind::TimeAverage { sources, .. }
            | CustomSensorKind::ExponentialMovingAvg { sources, .. } => sources,
            CustomSensorKind::File { .. } => &[],
        }
    }

    pub fn sources_mut(&mut self) -> Option<&mut Vec<SensorSource>> {
        match &mut self.kind {
            CustomSensorKind::Mix { sources, .. }
            | CustomSensorKind::Offset { sources, .. }
            | CustomSensorKind::TimeAverage { sources, .. }
            | CustomSensorKind::ExponentialMovingAvg { sources, .. } => Some(sources),
            CustomSensorKind::File { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct CustomSensorWire {
    /// The ID MUST be unique: it names the sensor's temp or, for any other metric, its channel
    /// on the Custom Sensors device.
    #[schemars(
        length(min = 1, max = crate::api::MAX_NAME_CHARS),
        pattern(crate::api::NAME_PATTERN)
    )]
    id: CustomSensorId,

    /// The channel metric the sensor reads and reports, `Temp` when absent. All sources
    /// share it: a `Temp` sensor's sources are `temp_source`, any other metric's are
    /// `channel_source`. It cannot change once the sensor exists.
    #[serde(default)]
    metric: CustomSensorMetric,

    /// Variant payload, flattened so its fields and the `cs_type` discriminator stay flat
    /// siblings of `id` on the wire (the legacy shape).
    #[serde(flatten)]
    kind: CustomSensorKind<SensorSourceWire>,

    /// The Custom Sensor's children, if any.
    ///
    /// Each Custom Sensor is either a child, parent, or standalone, not a combination of those.
    /// Custom Sensors are limited to 1 level of hierarchy. This removes the possibility
    /// of circular references.
    ///
    /// The children and parents vectors are managed and filled internally. For GET endpoints,
    /// they provide this information for clients. For POST or PUT endpoints,
    /// any values here are essentially ignored.
    #[serde(default)]
    children: Vec<CustomSensorId>,

    /// The Custom Sensor's parents, if any. See `children` for more details.
    #[serde(default)]
    parents: Vec<CustomSensorId>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "CustomSensorSource")]
struct SensorSourceWire {
    #[serde(flatten)]
    node: SourceNodeWire,
    weight: Weight,
}

// Temp is declared first, so it wins when a payload carries both keys.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
enum SourceNodeWire {
    Temp {
        temp_source: TempSource,
    },
    Channel {
        channel_source: CustomSensorChannelSource,
    },
}

/// A channel a non-temperature Custom Sensor reads. The sensor's metric says which of the
/// channel's values.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
struct CustomSensorChannelSource {
    /// The associated device uid containing current values
    device_uid: DeviceUID,

    /// The internal name for this channel. NOT the Label.
    channel_name: ChannelName,
}

impl SensorSource {
    pub fn from_temp(temp_source: TempSource, weight: Weight) -> Self {
        Self {
            device_uid: temp_source.device_uid,
            name: temp_source.temp_name,
            weight,
        }
    }

    pub fn temp_source(&self) -> TempSource {
        TempSource {
            temp_name: self.name.clone(),
            device_uid: self.device_uid.clone(),
        }
    }
}

impl SensorSourceWire {
    fn of(metric: CustomSensorMetric, source: SensorSource) -> Self {
        let weight = source.weight;
        let node = if metric.is_temp() {
            SourceNodeWire::Temp {
                temp_source: TempSource {
                    temp_name: source.name,
                    device_uid: source.device_uid,
                },
            }
        } else {
            SourceNodeWire::Channel {
                channel_source: CustomSensorChannelSource {
                    device_uid: source.device_uid,
                    channel_name: source.name,
                },
            }
        };
        Self { node, weight }
    }

    fn into_source(self, metric: CustomSensorMetric) -> Result<SensorSource, CustomSensorError> {
        match self.node {
            SourceNodeWire::Temp { temp_source } => {
                if metric.is_temp().not() {
                    return Err(CustomSensorError::TempSourceOnChannelMetric { metric });
                }
                Ok(SensorSource::from_temp(temp_source, self.weight))
            }
            SourceNodeWire::Channel { channel_source } => {
                if metric.is_temp() {
                    return Err(CustomSensorError::ChannelSourceOnTemp);
                }
                Ok(SensorSource {
                    device_uid: channel_source.device_uid,
                    name: channel_source.channel_name,
                    weight: self.weight,
                })
            }
        }
    }
}

impl TryFrom<CustomSensorWire> for CustomSensor {
    type Error = CustomSensorError;

    fn try_from(wire: CustomSensorWire) -> Result<Self, Self::Error> {
        let metric = wire.metric;
        Ok(Self {
            id: wire.id,
            metric,
            kind: wire
                .kind
                .try_map_sources(|source| source.into_source(metric))?,
            children: wire.children,
            parents: wire.parents,
        })
    }
}

impl From<CustomSensor> for CustomSensorWire {
    fn from(sensor: CustomSensor) -> Self {
        let metric = sensor.metric;
        Self {
            id: sensor.id,
            metric,
            kind: sensor
                .kind
                .map_sources(|source| SensorSourceWire::of(metric, source)),
            children: sensor.children,
            parents: sensor.parents,
        }
    }
}

impl JsonSchema for CustomSensor {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("CustomSensor")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        CustomSensorWire::json_schema(generator)
    }
}

/// A source for displaying sensor data that is related to a particular channel.
/// This is like `TempSource` but not limited to temperature sensors. (Load, Duty, etc.)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ChannelSource {
    /// The associated device uid containing current values
    pub device_uid: DeviceUID,

    /// The internal name for this channel source. NOT the Label.
    pub channel_name: ChannelName,

    pub channel_metric: ChannelMetric,
}

#[derive(Debug, Clone, PartialEq, Eq, Display, EnumString, Serialize, Deserialize, JsonSchema)]
pub enum ChannelMetric {
    Temp,
    Duty,
    Load,
    RPM,
    Freq,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    #[test]
    fn poll_rate_clamps_to_its_range_in_half_seconds() {
        assert_eq!(clamp_poll_rate(0.1), POLL_RATE_SECONDS_MIN);
        assert_eq!(clamp_poll_rate(9.0), POLL_RATE_SECONDS_MAX);
        assert_eq!(clamp_poll_rate(1.2), 1.0);
        assert_eq!(clamp_poll_rate(1.3), 1.5);
    }

    #[test]
    fn device_extensions_without_per_thread_freq_deserialize() {
        let mut settings = json!({
            "name": "CPU",
            "disable": false,
            "extensions": { "direct_access": false, "delay_millis": 0 },
            "channel_settings": {},
        });
        let parsed: CCDeviceSettings = serde_json::from_value(settings.clone()).unwrap();
        assert!(parsed.extensions.per_thread_freq.not());

        settings["extensions"]["per_thread_freq"] = json!(true);
        let parsed: CCDeviceSettings = serde_json::from_value(settings).unwrap();
        assert!(parsed.extensions.per_thread_freq);
    }

    fn saved_extensions() -> DeviceExtensions {
        DeviceExtensions {
            direct_access: true,
            delay_millis: 50,
            per_thread_freq: true,
        }
    }

    fn update_from(value: Value) -> CCDeviceSettingsUpdate {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn a_save_keeps_the_extensions_it_omits() {
        let base = json!({ "name": "Device", "disable": false, "channel_settings": {} });

        let mut no_extensions = base.clone();
        no_extensions["extensions"] = json!({});
        for update in [base.clone(), no_extensions] {
            let merged = update_from(update).merged_onto(&saved_extensions());
            assert!(merged.extensions.direct_access);
            assert_eq!(merged.extensions.delay_millis, 50);
            assert!(merged.extensions.per_thread_freq);
        }

        let mut partial = base;
        partial["extensions"] = json!({ "delay_millis": 20 });
        let merged = update_from(partial).merged_onto(&saved_extensions());
        assert!(merged.extensions.direct_access);
        assert_eq!(merged.extensions.delay_millis, 20);
        assert!(merged.extensions.per_thread_freq);
    }

    #[test]
    fn a_save_sets_the_extensions_it_sends() {
        let update = update_from(json!({
            "name": "Device",
            "disable": true,
            "extensions": { "direct_access": false, "delay_millis": 0, "per_thread_freq": false },
            "channel_settings": { "fan1": { "disabled": true } },
        }));

        let merged = update.merged_onto(&saved_extensions());

        assert!(merged.extensions.direct_access.not());
        assert_eq!(merged.extensions.delay_millis, 0);
        assert!(merged.extensions.per_thread_freq.not());
        assert!(merged.disable);
        assert_eq!(merged.name, "Device");
        assert!(merged.channel_settings["fan1"].disabled);
    }

    fn fan_channel() -> String {
        "fan1".to_string()
    }

    #[test]
    fn speed_fixed_json_round_trip() {
        let setting = Setting {
            channel_name: fan_channel(),
            kind: SettingKind::SpeedFixed { speed_fixed: 50 },
        };
        let serialized: Value = serde_json::to_value(&setting).unwrap();
        assert_eq!(
            serialized,
            json!({ "channel_name": "fan1", "speed_fixed": 50 })
        );
        let parsed: Setting = serde_json::from_value(serialized).unwrap();
        assert_eq!(parsed, setting);
    }

    #[test]
    fn profile_json_round_trip() {
        let setting = Setting {
            channel_name: fan_channel(),
            kind: SettingKind::Profile {
                profile_uid: "abc-123".to_string(),
            },
        };
        let serialized: Value = serde_json::to_value(&setting).unwrap();
        assert_eq!(
            serialized,
            json!({ "channel_name": "fan1", "profile_uid": "abc-123" })
        );
        let parsed: Setting = serde_json::from_value(serialized).unwrap();
        assert_eq!(parsed, setting);
    }

    #[test]
    fn lighting_json_round_trip() {
        let setting = Setting {
            channel_name: "logo".to_string(),
            kind: SettingKind::Lighting {
                lighting: LightingSettings {
                    mode: "fixed".to_string(),
                    speed: None,
                    backward: None,
                    colors: vec![(0, 255, 255)],
                },
            },
        };
        let serialized: Value = serde_json::to_value(&setting).unwrap();
        assert_eq!(
            serialized,
            json!({
                "channel_name": "logo",
                "lighting": {
                    "mode": "fixed",
                    "speed": null,
                    "backward": null,
                    "colors": [[0, 255, 255]],
                }
            })
        );
        let parsed: Setting = serde_json::from_value(serialized).unwrap();
        assert_eq!(parsed, setting);
    }

    #[test]
    fn lcd_json_round_trip() {
        let setting = Setting {
            channel_name: "screen".to_string(),
            kind: SettingKind::Lcd {
                lcd: LcdSettings {
                    brightness: Some(80),
                    orientation: None,
                    mode: LcdModeKind::Liquid,
                },
            },
        };
        let serialized: Value = serde_json::to_value(&setting).unwrap();
        let parsed: Setting = serde_json::from_value(serialized).unwrap();
        assert_eq!(parsed, setting);
    }

    fn lcd(mode: LcdModeKind) -> LcdSettings {
        LcdSettings {
            brightness: Some(80),
            orientation: None,
            mode,
        }
    }

    fn lcd_temp_source() -> TempSource {
        TempSource {
            temp_name: "Temp1".to_string(),
            device_uid: "dev-1".to_string(),
        }
    }

    #[test]
    fn lcd_image_mode_round_trip() {
        let lcd_settings = lcd(LcdModeKind::Image {
            image_file_processed: Some("/tmp/img.png".to_string()),
        });
        let v = serde_json::to_value(&lcd_settings).unwrap();
        assert_eq!(v["mode"], json!("image"));
        assert_eq!(v["image_file_processed"], json!("/tmp/img.png"));
        assert!(v.get("temp_source").is_none());
        assert!(v.get("carousel").is_none());
        assert!(v.get("brightness").is_some());

        let parsed: LcdSettings = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed.mode, LcdModeKind::Image { .. }));
    }

    #[test]
    fn lcd_temp_mode_round_trip() {
        let lcd_settings = lcd(LcdModeKind::Temp {
            temp_source: Some(lcd_temp_source()),
        });
        let v = serde_json::to_value(&lcd_settings).unwrap();
        assert_eq!(v["mode"], json!("temp"));
        assert!(v.get("temp_source").is_some());
        assert!(v.get("image_file_processed").is_none());
        assert!(v.get("carousel").is_none());

        let parsed: LcdSettings = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed.mode, LcdModeKind::Temp { .. }));
    }

    #[test]
    fn lcd_shows_temp_matches_device_and_name() {
        let showing = lcd(LcdModeKind::Temp {
            temp_source: Some(lcd_temp_source()),
        });
        let unset = lcd(LcdModeKind::Temp { temp_source: None });

        assert!(showing.shows_temp("dev-1", "Temp1"));
        assert!(showing.shows_temp("dev-2", "Temp1").not());
        assert!(showing.shows_temp("dev-1", "Temp2").not());
        assert!(unset.shows_temp("dev-1", "Temp1").not());
        assert!(lcd(LcdModeKind::Liquid).shows_temp("dev-1", "Temp1").not());
    }

    #[test]
    fn lcd_carousel_mode_round_trip() {
        let lcd_settings = lcd(LcdModeKind::Carousel {
            carousel: Some(LcdCarouselSettings::default()),
        });
        let v = serde_json::to_value(&lcd_settings).unwrap();
        assert_eq!(v["mode"], json!("carousel"));
        assert!(v.get("carousel").is_some());
        assert!(v.get("temp_source").is_none());

        let parsed: LcdSettings = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed.mode, LcdModeKind::Carousel { .. }));
    }

    #[test]
    fn lcd_none_mode_serializes_tag_only() {
        let v = serde_json::to_value(lcd(LcdModeKind::None)).unwrap();
        assert_eq!(v["mode"], json!("none"));
        assert!(v.get("image_file_processed").is_none());
        assert!(v.get("temp_source").is_none());
        assert!(v.get("carousel").is_none());

        let parsed: LcdSettings = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed.mode, LcdModeKind::None));
    }

    // Configs and clients from before the mode enum still send the other modes' fields.
    #[test]
    fn lcd_reads_legacy_dead_fields() {
        let legacy = json!({
            "mode": "image",
            "brightness": 80,
            "orientation": null,
            "colors": [],
            "image_file_processed": "/tmp/img.png",
            "temp_source": null,
            "carousel": null
        });
        let parsed: LcdSettings = serde_json::from_value(legacy).unwrap();
        assert!(matches!(parsed.mode, LcdModeKind::Image { .. }));
    }

    #[test]
    fn lcd_serializes_without_colors() {
        let serialized = serde_json::to_value(lcd(LcdModeKind::Liquid)).unwrap();
        assert!(serialized.get("colors").is_none());
        assert_eq!(serialized["mode"], json!("liquid"));
    }

    fn profile(kind: ProfileKind) -> Profile {
        Profile {
            uid: "prof-1".to_string(),
            name: "Test".to_string(),
            function_uid: "fn-1".to_string(),
            kind,
        }
    }

    fn graph_temp_source() -> TempSource {
        TempSource {
            temp_name: "Temp1".to_string(),
            device_uid: "dev-1".to_string(),
        }
    }

    // Omitting the other types' fields, once null or empty, is intended.
    #[test]
    fn profile_fixed_round_trip() {
        let p = profile(ProfileKind::Fixed {
            speed_fixed: Some(42),
        });
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["p_type"], json!("Fixed"));
        assert_eq!(v["speed_fixed"], json!(42));
        assert_eq!(v["uid"], json!("prof-1"));
        assert_eq!(v["function_uid"], json!("fn-1"));
        assert!(v.get("speed_profile").is_none());
        assert!(v.get("member_profile_uids").is_none());
        assert!(v.get("offset_profile").is_none());

        let parsed: Profile = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.kind, p.kind);
    }

    #[test]
    fn profile_graph_round_trip() {
        let p = profile(ProfileKind::Graph {
            speed_profile: Some(vec![(20.0, 30), (50.0, 80)]),
            temp_source: Some(graph_temp_source()),
            temp_min: Some(20.0),
            temp_max: Some(80.0),
        });
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["p_type"], json!("Graph"));
        assert!(v.get("speed_profile").is_some());
        assert!(v.get("temp_source").is_some());
        assert!(v.get("temp_min").is_some());
        assert!(v.get("temp_max").is_some());
        assert!(v.get("speed_fixed").is_none());
        assert!(v.get("member_profile_uids").is_none());

        let parsed: Profile = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.kind, p.kind);
    }

    #[test]
    fn profile_mix_round_trip() {
        let p = profile(ProfileKind::Mix {
            member_profile_uids: vec!["a".to_string(), "b".to_string()],
            mix_function_type: Some(ProfileMixFunctionType::Max),
        });
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["p_type"], json!("Mix"));
        assert_eq!(v["member_profile_uids"], json!(["a", "b"]));
        assert!(v.get("mix_function_type").is_some());
        assert!(v.get("speed_fixed").is_none());
        assert!(v.get("offset_profile").is_none());

        let parsed: Profile = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.kind, p.kind);
    }

    #[test]
    fn profile_overlay_round_trip() {
        let p = profile(ProfileKind::Overlay {
            member_profile_uids: vec!["a".to_string()],
            offset_profile: Some(vec![(50, -5)]),
        });
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(v["p_type"], json!("Overlay"));
        assert_eq!(v["member_profile_uids"], json!(["a"]));
        assert!(v.get("offset_profile").is_some());
        assert!(v.get("mix_function_type").is_none());

        let parsed: Profile = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.kind, p.kind);
    }

    #[test]
    fn profile_default_serializes_tag_only() {
        let v = serde_json::to_value(profile(ProfileKind::Default)).unwrap();
        assert_eq!(v["p_type"], json!("Default"));
        assert!(v.get("speed_fixed").is_none());
        assert!(v.get("speed_profile").is_none());
        assert!(v.get("member_profile_uids").is_none());

        let parsed: Profile = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed.kind, ProfileKind::Default));
    }

    // Configs and clients from before the kind enum still send the other types' fields.
    #[test]
    fn profile_reads_legacy_dead_fields() {
        let legacy = json!({
            "uid": "prof-1",
            "name": "Test",
            "function_uid": "fn-1",
            "p_type": "Fixed",
            "speed_fixed": 42,
            "speed_profile": null,
            "temp_source": null,
            "temp_min": null,
            "temp_max": null,
            "member_profile_uids": [],
            "mix_function_type": null,
            "offset_profile": null
        });
        let parsed: Profile = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            parsed.kind,
            ProfileKind::Fixed {
                speed_fixed: Some(42)
            }
        );
    }

    fn function(kind: FunctionKind) -> Function {
        Function {
            uid: "fn-1".to_string(),
            name: "Test".to_string(),
            step_size_min: 2,
            step_size_max: 100,
            step_size_min_decreasing: 0,
            step_size_max_decreasing: 0,
            threshold_hopping: true,
            bypass_min_at_extremes: false,
            kind,
        }
    }

    #[test]
    fn function_standard_round_trip() {
        let f = function(FunctionKind::Standard {
            deviance: Some(2.0),
            only_downward: Some(true),
            response_delay: Some(5),
            stabilization_window_up: 0,
            stabilization_window_down: 0,
        });
        let v = serde_json::to_value(&f).unwrap();
        assert_eq!(v["f_type"], json!("Standard"));
        assert_eq!(v["deviance"], json!(2.0));
        assert_eq!(v["only_downward"], json!(true));
        assert_eq!(v["response_delay"], json!(5));
        assert_eq!(v["duty_minimum"], json!(2));
        assert!(v.get("sample_window").is_none());

        let parsed: Function = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.kind, f.kind);
    }

    // Config files convert the removed EMA type in the TOML parser; REST clients get an error.
    #[test]
    fn function_removed_ema_type_rejected() {
        let payload = json!({
            "uid": "fn-1",
            "name": "Test",
            "f_type": "ExponentialMovingAvg",
            "duty_minimum": 2,
            "duty_maximum": 100,
            "sample_window": 8,
        });
        let result: Result<Function, _> = serde_json::from_value(payload);
        assert!(result.is_err());
    }

    #[test]
    fn function_identity_serializes_tag_only() {
        let v = serde_json::to_value(function(FunctionKind::Identity)).unwrap();
        assert_eq!(v["f_type"], json!("Identity"));
        assert!(v.get("deviance").is_none());
        assert!(v.get("only_downward").is_none());
        assert!(v.get("response_delay").is_none());
        assert!(v.get("sample_window").is_none());

        let parsed: Function = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed.kind, FunctionKind::Identity));
    }

    // Configs and clients from before the EMA removal still send `sample_window`.
    #[test]
    fn function_reads_legacy_dead_fields() {
        let legacy = json!({
            "uid": "fn-1",
            "name": "Test",
            "f_type": "Standard",
            "duty_minimum": 2,
            "duty_maximum": 100,
            "step_size_min_decreasing": 0,
            "step_size_max_decreasing": 0,
            "response_delay": 5,
            "deviance": 2.0,
            "only_downward": false,
            "sample_window": 8,
            "threshold_hopping": true,
            "bypass_min_at_extremes": false
        });
        let parsed: Function = serde_json::from_value(legacy).unwrap();
        assert_eq!(
            parsed.kind,
            FunctionKind::Standard {
                deviance: Some(2.0),
                only_downward: Some(false),
                response_delay: Some(5),
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            }
        );
    }

    #[test]
    fn function_missing_f_type_rejected() {
        let payload = json!({ "uid": "x", "name": "x", "duty_minimum": 2 });
        let result: Result<Function, _> = serde_json::from_value(payload);
        assert!(result.is_err());
    }

    #[test]
    fn function_f_type_accessor() {
        assert_eq!(
            function(FunctionKind::Identity).f_type(),
            FunctionType::Identity
        );
        assert_eq!(
            function(FunctionKind::Standard {
                deviance: None,
                only_downward: None,
                response_delay: None,
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            })
            .f_type(),
            FunctionType::Standard
        );
    }

    fn windowed(up: u8, down: u16) -> Function {
        function(FunctionKind::Standard {
            deviance: Some(0.0),
            only_downward: Some(false),
            response_delay: Some(0),
            stabilization_window_up: up,
            stabilization_window_down: down,
        })
    }

    #[test]
    fn function_stabilization_windows_are_top_level_keys() {
        let f = windowed(3, 300);
        let v = serde_json::to_value(&f).unwrap();
        assert_eq!(v["f_type"], json!("Standard"));
        assert_eq!(v["stabilization_window_up"], json!(3));
        assert_eq!(v["stabilization_window_down"], json!(300));

        let parsed: Function = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.kind, f.kind);
        assert_eq!(parsed.stabilization_window_up(), 3);
        assert_eq!(parsed.stabilization_window_down(), 300);
    }

    #[test]
    fn function_identity_never_carries_a_window() {
        let v = serde_json::to_value(function(FunctionKind::Identity)).unwrap();
        assert!(v.get("stabilization_window_up").is_none());
        assert!(v.get("stabilization_window_down").is_none());

        let with_window_keys = json!({
            "uid": "fn-1",
            "name": "Test",
            "f_type": "Identity",
            "duty_minimum": 2,
            "duty_maximum": 100,
            "step_size_min_decreasing": 0,
            "step_size_max_decreasing": 0,
            "threshold_hopping": true,
            "stabilization_window_down": 60
        });
        let parsed: Function = serde_json::from_value(with_window_keys).unwrap();
        assert!(matches!(parsed.kind, FunctionKind::Identity));
        assert!(parsed.has_stabilization_window().not());
    }

    #[test]
    fn function_hysteresis_and_window_flags() {
        assert!(windowed(0, 0).has_stabilization_window().not());
        assert!(windowed(0, 0).has_hysteresis().not());
        assert!(windowed(1, 0).has_stabilization_window());
        assert!(windowed(0, 1).has_stabilization_window());
        assert!(function(FunctionKind::Identity).has_hysteresis().not());
        let hysteresis = |deviance, only_downward, response_delay| {
            function(FunctionKind::Standard {
                deviance,
                only_downward,
                response_delay,
                stabilization_window_up: 0,
                stabilization_window_down: 0,
            })
            .has_hysteresis()
        };
        assert!(hysteresis(Some(0.5), Some(false), Some(0)));
        assert!(hysteresis(Some(0.0), Some(true), Some(0)));
        assert!(hysteresis(Some(0.0), Some(false), Some(1)));
        assert!(hysteresis(None, None, None).not());
    }

    // Service plugins and older clients emit this shape.
    #[test]
    fn reset_true_json_round_trip() {
        let setting = Setting {
            channel_name: fan_channel(),
            kind: SettingKind::Reset {
                reset_to_default: true,
            },
        };
        let serialized: Value = serde_json::to_value(&setting).unwrap();
        assert_eq!(
            serialized,
            json!({ "channel_name": "fan1", "reset_to_default": true })
        );
        let parsed: Setting = serde_json::from_value(serialized).unwrap();
        assert_eq!(parsed, setting);
    }

    // `false` is an engine no-op but must survive, so misconfigured input is not silently
    // dropped.
    #[test]
    fn reset_false_json_round_trip() {
        let setting = Setting {
            channel_name: fan_channel(),
            kind: SettingKind::Reset {
                reset_to_default: false,
            },
        };
        let serialized: Value = serde_json::to_value(&setting).unwrap();
        let parsed: Setting = serde_json::from_value(serialized).unwrap();
        assert_eq!(parsed, setting);
    }

    // Reset is declared first, so a payload carrying both keys is a reset, matching the engine
    // dispatch order in `engine/main.rs`.
    #[test]
    fn multi_key_input_picks_first_declared_variant() {
        let payload = json!({
            "channel_name": "fan1",
            "reset_to_default": true,
            "speed_fixed": 50,
        });
        let setting: Setting = serde_json::from_value(payload).unwrap();
        assert!(matches!(
            setting.kind,
            SettingKind::Reset {
                reset_to_default: true
            }
        ));
    }

    // Rejected at parse, so a kind-less setting cannot reach the engine.
    #[test]
    fn empty_kind_rejected() {
        let payload = json!({ "channel_name": "fan1" });
        let result: Result<Setting, _> = serde_json::from_value(payload);
        assert!(result.is_err());
    }

    fn sample_source() -> SensorSource {
        SensorSource {
            name: "Temp1".to_string(),
            device_uid: "dev-1".to_string(),
            weight: 1,
        }
    }

    #[test]
    fn custom_sensor_source_keeps_its_wire_shape() {
        let sensor = CustomSensor {
            id: "mix1".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::Mix {
                mix_function: CustomSensorMixFunctionType::Avg,
                sources: vec![sample_source()],
            },
            children: Vec::new(),
            parents: Vec::new(),
        };
        let v = serde_json::to_value(&sensor).unwrap();
        assert_eq!(
            v["sources"],
            json!([{
                "temp_source": { "temp_name": "Temp1", "device_uid": "dev-1" },
                "weight": 1
            }])
        );

        let parsed: CustomSensor = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.sources(), &[sample_source()]);
    }

    // Clients that predate the metric send none.
    #[test]
    fn custom_sensor_metric_defaults_to_temp() {
        let payload = json!({
            "id": "mix1",
            "cs_type": "Mix",
            "mix_function": "Avg",
            "sources": [{
                "temp_source": { "temp_name": "Temp1", "device_uid": "dev-1" },
                "weight": 1
            }]
        });
        let parsed: CustomSensor = serde_json::from_value(payload).unwrap();
        assert_eq!(parsed.metric, CustomSensorMetric::Temp);
        assert_eq!(parsed.sources(), &[sample_source()]);

        let v = serde_json::to_value(&parsed).unwrap();
        assert_eq!(v["metric"], json!("Temp"));
    }

    #[test]
    fn custom_sensor_channel_source_round_trip() {
        let sensor = CustomSensor {
            id: "mix1".to_string(),
            metric: CustomSensorMetric::RPM,
            kind: CustomSensorKind::Mix {
                mix_function: CustomSensorMixFunctionType::Avg,
                sources: vec![SensorSource {
                    device_uid: "dev-1".to_string(),
                    name: "fan1".to_string(),
                    weight: 2,
                }],
            },
            children: Vec::new(),
            parents: Vec::new(),
        };
        let v = serde_json::to_value(&sensor).unwrap();
        assert_eq!(v["metric"], json!("RPM"));
        assert_eq!(
            v["sources"],
            json!([{
                "channel_source": { "device_uid": "dev-1", "channel_name": "fan1" },
                "weight": 2
            }])
        );

        let parsed: CustomSensor = serde_json::from_value(v).unwrap();
        assert_eq!(parsed.metric, CustomSensorMetric::RPM);
        assert_eq!(parsed.sources(), sensor.sources());
    }

    #[test]
    fn custom_sensor_source_key_must_match_the_metric() {
        let temp_source = json!({
            "temp_source": { "temp_name": "Temp1", "device_uid": "dev-1" }, "weight": 1
        });
        let channel_source = json!({
            "channel_source": { "device_uid": "dev-1", "channel_name": "fan1" }, "weight": 1
        });
        let payload = |metric: &str, source: &Value| {
            json!({
                "id": "x", "metric": metric, "cs_type": "Mix", "mix_function": "Avg",
                "sources": [source]
            })
        };

        let valid: Result<CustomSensor, _> =
            serde_json::from_value(payload("Watts", &channel_source));
        assert!(valid.is_ok());
        let rpm_with_temp: Result<CustomSensor, _> =
            serde_json::from_value(payload("RPM", &temp_source));
        assert!(rpm_with_temp.is_err());
        let temp_with_channel: Result<CustomSensor, _> =
            serde_json::from_value(payload("Temp", &channel_source));
        assert!(temp_with_channel.is_err());
        let unknown_metric: Result<CustomSensor, _> =
            serde_json::from_value(payload("Volts", &channel_source));
        assert!(unknown_metric.is_err());
    }

    #[test]
    fn custom_sensor_mix_round_trip() {
        let sensor = CustomSensor {
            id: "mix1".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::Mix {
                mix_function: CustomSensorMixFunctionType::Avg,
                sources: vec![sample_source()],
            },
            children: Vec::new(),
            parents: Vec::new(),
        };
        let v = serde_json::to_value(&sensor).unwrap();
        assert_eq!(v["cs_type"], json!("Mix"));
        assert_eq!(v["mix_function"], json!("Avg"));
        assert!(v.get("sources").is_some());
        assert!(v.get("file_path").is_none());
        assert!(v.get("offset").is_none());
        assert!(v.get("time_window_seconds").is_none());

        let parsed: CustomSensor = serde_json::from_value(v).unwrap();
        assert!(matches!(
            parsed.kind,
            CustomSensorKind::Mix { mix_function, .. } if mix_function == CustomSensorMixFunctionType::Avg
        ));
    }

    // `mix_function` was always present on the old flat struct; its absence is a wire change.
    #[test]
    fn custom_sensor_file_round_trip() {
        let sensor = CustomSensor {
            id: "file1".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::File {
                file_path: PathBuf::from("/tmp/temp"),
            },
            children: Vec::new(),
            parents: Vec::new(),
        };
        let v = serde_json::to_value(&sensor).unwrap();
        assert_eq!(v["cs_type"], json!("File"));
        assert_eq!(v["file_path"], json!("/tmp/temp"));
        assert!(v.get("mix_function").is_none());
        assert!(v.get("sources").is_none());
        assert!(v.get("offset").is_none());
        assert!(v.get("time_window_seconds").is_none());

        let parsed: CustomSensor = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed.kind, CustomSensorKind::File { .. }));
    }

    #[test]
    fn custom_sensor_offset_round_trip() {
        let sensor = CustomSensor {
            id: "off1".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::Offset {
                scale: Scale::default(),
                offset: -7.,
                sources: vec![sample_source()],
            },
            children: Vec::new(),
            parents: Vec::new(),
        };
        let v = serde_json::to_value(&sensor).unwrap();
        assert_eq!(v["cs_type"], json!("Offset"));
        assert_eq!(v["offset"], json!(-7.0));
        assert_eq!(v["scale"], json!(1.0));
        assert!(v.get("sources").is_some());
        assert!(v.get("mix_function").is_none());
        assert!(v.get("file_path").is_none());
        assert!(v.get("time_window_seconds").is_none());

        let parsed: CustomSensor = serde_json::from_value(v).unwrap();
        assert!(matches!(parsed.kind, CustomSensorKind::Offset { offset, .. } if offset == -7.));
    }

    #[test]
    fn scale_takes_only_usable_factors() {
        for valid in [
            1.,
            -1.,
            0.001,
            SCALE_MAGNITUDE_MIN,
            -SCALE_MAGNITUDE_MIN,
            SCALE_MAGNITUDE_MAX,
            -SCALE_MAGNITUDE_MAX,
        ] {
            assert_eq!(Scale::try_from(valid).map(Scale::get), Ok(valid));
        }
        for invalid in [
            0.,
            -0.,
            0.000_000_9,
            1_000_001.,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert!(Scale::try_from(invalid).is_err(), "{invalid}");
        }
        assert!(Scale::default().is_identity());
        assert!(Scale::try_from(1.000_001).unwrap().is_identity().not());
    }

    // The API and the config loader report these messages verbatim.
    #[test]
    fn custom_sensor_errors_keep_their_messages() {
        assert_eq!(
            Scale::try_from(f64::NAN).unwrap_err().to_string(),
            "scale must be a finite number"
        );
        assert_eq!(
            Scale::try_from(0.).unwrap_err().to_string(),
            "scale must be non-zero with a magnitude between 0.000001 and 1000000"
        );
        assert_eq!(
            CustomSensorError::TempSourceOnChannelMetric {
                metric: CustomSensorMetric::RPM
            }
            .to_string(),
            "A RPM Custom Sensor takes channel_source sources, not temp_source"
        );
        assert_eq!(
            CustomSensorError::ChannelSourceOnTemp.to_string(),
            "A Temp Custom Sensor takes temp_source sources, not channel_source"
        );
    }

    #[test]
    fn metric_reads_its_own_value() {
        use crate::device::{ChannelStatus, DeviceInfo, DeviceType, Status, TempStatus};

        let status = Status {
            temps: vec![TempStatus {
                name: "temp1".to_string(),
                temp: 42.5,
            }],
            channels: vec![
                ChannelStatus {
                    name: "fan1".to_string(),
                    rpm: Some(1200),
                    duty: Some(40.),
                    ..Default::default()
                },
                ChannelStatus {
                    name: "cpu".to_string(),
                    freq: Some(3600),
                    watts: Some(65.5),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let mut device = Device::new(
            "device".to_string(),
            DeviceType::Hwmon,
            1,
            None,
            DeviceInfo::default(),
            None,
            1.0,
        );
        device.initialize_status_history_with(status, 1.0);
        let read = |metric: CustomSensorMetric, name: &str| metric.read_latest(&device, name);

        assert_eq!(read(CustomSensorMetric::Temp, "temp1"), Some(42.5));
        assert_eq!(read(CustomSensorMetric::RPM, "fan1"), Some(1200.));
        assert_eq!(read(CustomSensorMetric::Duty, "fan1"), Some(40.));
        assert_eq!(read(CustomSensorMetric::Freq, "cpu"), Some(3600.));
        assert_eq!(read(CustomSensorMetric::Watts, "cpu"), Some(65.5));

        assert_eq!(read(CustomSensorMetric::Watts, "fan1"), None);
        assert_eq!(read(CustomSensorMetric::RPM, "cpu"), None);
        assert_eq!(read(CustomSensorMetric::Temp, "fan1"), None);
        assert_eq!(read(CustomSensorMetric::Duty, "temp1"), None);
        assert_eq!(read(CustomSensorMetric::RPM, "missing"), None);
    }

    #[test]
    fn offset_limit_follows_the_metric() {
        assert_eq!(CustomSensorMetric::Temp.offset_limit(), 100.);
        for metric in [
            CustomSensorMetric::Duty,
            CustomSensorMetric::RPM,
            CustomSensorMetric::Freq,
            CustomSensorMetric::Watts,
        ] {
            assert_eq!(metric.offset_limit(), 1_000_000.);
        }
    }

    // Payloads from before the scale carry a whole offset and no scale.
    #[test]
    fn custom_sensor_offset_scale_defaults_to_one() {
        let payload = |extra: Value| {
            let mut payload = json!({
                "id": "off1",
                "cs_type": "Offset",
                "sources": [{
                    "temp_source": { "temp_name": "Temp1", "device_uid": "dev-1" },
                    "weight": 1
                }]
            });
            for (key, value) in extra.as_object().unwrap() {
                payload[key] = value.clone();
            }
            payload
        };

        let legacy: CustomSensor =
            serde_json::from_value(payload(json!({ "offset": -7 }))).unwrap();
        assert!(matches!(
            legacy.kind,
            CustomSensorKind::Offset { scale, offset, .. } if scale.is_identity() && offset == -7.
        ));

        let scaled: CustomSensor =
            serde_json::from_value(payload(json!({ "scale": 0.001, "offset": 0.5 }))).unwrap();
        let v = serde_json::to_value(&scaled).unwrap();
        assert_eq!(v["scale"], json!(0.001));
        assert_eq!(v["offset"], json!(0.5));

        let zero_scale: Result<CustomSensor, _> =
            serde_json::from_value(payload(json!({ "scale": 0, "offset": 1 })));
        assert!(zero_scale.is_err());
    }

    #[test]
    fn custom_sensor_time_average_round_trip() {
        let sensor = CustomSensor {
            id: "ta1".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::TimeAverage {
                time_window_seconds: 30,
                sources: vec![sample_source()],
            },
            children: Vec::new(),
            parents: Vec::new(),
        };
        let v = serde_json::to_value(&sensor).unwrap();
        assert_eq!(v["cs_type"], json!("TimeAverage"));
        assert_eq!(v["time_window_seconds"], json!(30));
        assert!(v.get("sources").is_some());
        assert!(v.get("mix_function").is_none());
        assert!(v.get("file_path").is_none());
        assert!(v.get("offset").is_none());

        let parsed: CustomSensor = serde_json::from_value(v).unwrap();
        assert!(matches!(
            parsed.kind,
            CustomSensorKind::TimeAverage { time_window_seconds, .. } if time_window_seconds == 30
        ));
    }

    #[test]
    fn custom_sensor_ema_round_trip() {
        let sensor = CustomSensor {
            id: "ema1".to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::ExponentialMovingAvg {
                time_window_seconds: 15,
                sources: vec![sample_source()],
            },
            children: Vec::new(),
            parents: Vec::new(),
        };
        let v = serde_json::to_value(&sensor).unwrap();
        assert_eq!(v["cs_type"], json!("ExponentialMovingAvg"));
        assert_eq!(v["time_window_seconds"], json!(15));
        assert!(v.get("mix_function").is_none());

        let parsed: CustomSensor = serde_json::from_value(v).unwrap();
        assert!(matches!(
            parsed.kind,
            CustomSensorKind::ExponentialMovingAvg { .. }
        ));
    }

    // Persisted File rows from before the kind enum carry the other variants' fields.
    #[test]
    fn custom_sensor_reads_legacy_payload_with_dead_fields() {
        let legacy = json!({
            "id": "legacy-file",
            "cs_type": "File",
            "file_path": "/tmp/legacy",
            "mix_function": "Min",
            "sources": [],
            "offset": null,
            "time_window_seconds": null,
            "children": [],
            "parents": []
        });
        let parsed: CustomSensor = serde_json::from_value(legacy).unwrap();
        assert!(matches!(parsed.kind, CustomSensorKind::File { .. }));
    }

    #[test]
    fn custom_sensor_missing_cs_type_rejected() {
        let payload = json!({ "id": "x", "mix_function": "Avg", "sources": [] });
        let result: Result<CustomSensor, _> = serde_json::from_value(payload);
        assert!(result.is_err());
    }

    #[test]
    fn custom_sensor_mix_without_mix_function_rejected() {
        let payload = json!({ "id": "x", "cs_type": "Mix", "sources": [] });
        let result: Result<CustomSensor, _> = serde_json::from_value(payload);
        assert!(result.is_err());
    }

    #[test]
    fn custom_sensor_time_average_without_window_rejected() {
        let payload = json!({ "id": "x", "cs_type": "TimeAverage", "sources": [] });
        let result: Result<CustomSensor, _> = serde_json::from_value(payload);
        assert!(result.is_err());
    }
}

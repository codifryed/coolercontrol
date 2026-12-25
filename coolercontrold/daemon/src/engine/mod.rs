// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::cell::Cell;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::rc::Rc;

use crate::device::{ChannelName, DeviceUID, Duty, Temp};
use crate::engine::processors::functions::{
    calc_ideal_stack_size, calc_stabilization_window_samples,
};
use crate::setting::{Function, ProfileUID, TempSource};

mod commanders;
pub mod main;
pub mod processors;
mod tests;
pub mod utils;

/// A scheduled channel, shared so a tick's duty writes hold it across their awaits without
/// copying its names. They also learn that way when its schedule has ended.
#[derive(Debug, Clone)]
pub struct ScheduledChannel(Rc<ScheduleEntry>);

#[derive(Debug)]
struct ScheduleEntry {
    channel: DeviceChannelProfileSetting,
    has_ended: Cell<bool>,
}

impl ScheduledChannel {
    pub fn new(channel: DeviceChannelProfileSetting) -> Self {
        Self(Rc::new(ScheduleEntry {
            channel,
            has_ended: Cell::new(false),
        }))
    }

    /// Whether something else drives the channel now, so a duty still held for it is void.
    pub fn has_ended(&self) -> bool {
        self.0.has_ended.get()
    }
}

/// The only way to take a channel out of a schedule, so a duty already collected for it is never
/// written.
pub fn end_schedule(
    scheduled_channels: &mut HashSet<ScheduledChannel>,
    channel: &DeviceChannelProfileSetting,
) {
    if let Some(ended) = scheduled_channels.take(channel) {
        ended.0.has_ended.set(true);
    }
}

impl Deref for ScheduledChannel {
    type Target = DeviceChannelProfileSetting;

    fn deref(&self) -> &Self::Target {
        &self.0.channel
    }
}

/// Found in a schedule by the channel alone, so it is equal and hashed as the channel is.
impl Borrow<DeviceChannelProfileSetting> for ScheduledChannel {
    fn borrow(&self) -> &DeviceChannelProfileSetting {
        self
    }
}

impl PartialEq for ScheduledChannel {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl Eq for ScheduledChannel {}

impl Hash for ScheduledChannel {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (**self).hash(state);
    }
}

pub type ChannelDuty = (ScheduledChannel, Duty);

#[derive(Debug, Clone)]
pub enum DeviceChannelProfileSetting {
    Mix {
        device_uid: DeviceUID,
        channel_name: ChannelName,
    },
    Graph {
        device_uid: DeviceUID,
        channel_name: ChannelName,
    },
    Overlay {
        device_uid: DeviceUID,
        channel_name: ChannelName,
    },
}

impl DeviceChannelProfileSetting {
    /// Finds whatever is scheduled on the channel: the variant takes no part in equality or hash.
    pub fn key(device_uid: &DeviceUID, channel_name: &str) -> Self {
        Self::Graph {
            device_uid: device_uid.clone(),
            channel_name: channel_name.to_string(),
        }
    }

    pub fn device_uid(&self) -> &DeviceUID {
        match self {
            DeviceChannelProfileSetting::Mix { device_uid, .. }
            | DeviceChannelProfileSetting::Graph { device_uid, .. }
            | DeviceChannelProfileSetting::Overlay { device_uid, .. } => device_uid,
        }
    }

    pub fn channel_name(&self) -> &ChannelName {
        match self {
            DeviceChannelProfileSetting::Mix { channel_name, .. }
            | DeviceChannelProfileSetting::Graph { channel_name, .. }
            | DeviceChannelProfileSetting::Overlay { channel_name, .. } => channel_name,
        }
    }
}

/// Equality and hashing ignore the enum variant: only one Profile-setting may exist per
/// `device_uid` and `channel_name` combination, and this lets it key a `HashMap`.
impl PartialEq for DeviceChannelProfileSetting {
    fn eq(&self, other: &Self) -> bool {
        self.device_uid() == other.device_uid() && self.channel_name() == other.channel_name()
    }
}

impl Eq for DeviceChannelProfileSetting {}

impl Hash for DeviceChannelProfileSetting {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.device_uid().hash(state);
        self.channel_name().hash(state);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NormalizedGraphProfile {
    profile_uid: ProfileUID,
    profile_name: String,
    speed_profile: Vec<(Temp, Duty)>,
    temp_source: TempSource,
    function: Function,
    poll_rate: f64,
    /// The depth of the Function's hysteresis temp stack, in poll cycles. Derived
    /// here so it is rebuilt with the rest of the Profile on every schedule.
    ideal_stack_size: usize,
    /// The target duties each stabilization window covers, derived like `ideal_stack_size`.
    stabilization_window_up_samples: usize,
    stabilization_window_down_samples: usize,
}

impl Default for NormalizedGraphProfile {
    fn default() -> Self {
        Self {
            profile_uid: String::default(),
            profile_name: String::default(),
            speed_profile: Vec::new(),
            temp_source: TempSource {
                temp_name: String::default(),
                device_uid: String::default(),
            },
            function: Function::default(),
            poll_rate: 1.0,
            ideal_stack_size: calc_ideal_stack_size(&Function::default(), 1.0),
            stabilization_window_up_samples: calc_stabilization_window_samples(0, 1.0),
            stabilization_window_down_samples: calc_stabilization_window_samples(0, 1.0),
        }
    }
}

impl PartialEq for NormalizedGraphProfile {
    /// Only the `ProfileUID` is compared, which allows us to update the Profile settings easily.
    fn eq(&self, other: &Self) -> bool {
        self.profile_uid == other.profile_uid
    }
}

impl Eq for NormalizedGraphProfile {}

impl Hash for NormalizedGraphProfile {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.profile_uid.hash(state);
    }
}

trait Processor {
    fn is_applicable(&self, data: &SpeedProfileData) -> bool;
    fn init_state(&self, profile_uid: &ProfileUID);
    fn clear_state(&self, profile_uid: &ProfileUID);
    fn process<'a>(&'a self, data: &'a mut SpeedProfileData) -> &'a mut SpeedProfileData;
}

#[derive(Debug, Clone)]
struct SpeedProfileData {
    temp: Option<Temp>,
    duty: Option<Duty>,
    profile: Rc<NormalizedGraphProfile>,
    processing_started: bool,
    /// When this is triggered by the `SafetyLatchProcessor`, all subsequent processors
    /// MUST return a temp or duty value
    safety_latch_triggered: bool,
}

impl SpeedProfileData {
    fn apply<'a>(&'a mut self, processor: &'a dyn Processor) -> &'a mut Self {
        if processor.is_applicable(self) {
            processor.process(self)
        } else {
            self
        }
    }

    fn return_processed_duty(&self) -> Option<u8> {
        self.duty
    }
}

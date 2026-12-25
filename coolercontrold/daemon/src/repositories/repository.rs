// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use chrono::{DateTime, Local};
use std::cell::RefCell;
use std::rc::Rc;

use crate::device::health::{FailsafeRef, UnreachableRef};
use crate::device::{ChannelAttribute, DeviceType, Duty, FanControlToggle, TimeStats, UID};
use crate::setting::{LcdSettings, LightingSettings, TempSource};
use crate::Device;
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use thiserror::Error;

pub type DeviceLock = Rc<RefCell<Device>>;
pub type DeviceList = Vec<DeviceLock>;

/// Wake requires it: the history is no longer sequential.
pub fn zero_device_status_histories(devices: &DeviceList, poll_rate: f64) {
    // Stamped now, since the next real snapshot lands about one interval later.
    let timestamp = Local::now();
    for device in devices {
        device
            .borrow_mut()
            .zero_status_history(timestamp, poll_rate);
    }
}

/// How an attempt to switch fan control ended. A failed one may already have handed fans back, so
/// the live state is known either way.
#[derive(Debug)]
pub struct FanControlToggleChange {
    pub toggle: FanControlToggle,
    pub result: Result<()>,
}

/// Never reached the device. A Profile takes it quietly, as the user asked for the newer change,
/// but no caller may save the speed as applied.
#[derive(Debug, Error)]
#[error("The speed was not applied: a newer change to the fan replaced it")]
pub struct VoidedWrite;

#[async_trait(?Send)]
pub trait Repository {
    fn device_type(&self) -> DeviceType;

    async fn initialize_devices(&mut self) -> Result<()>;

    async fn devices(&self) -> DeviceList;

    /// Call before `update_statuses`. It needs no write lock on the devices, so all repos preload
    /// in parallel and a client request mid-update never sees an inconsistent status.
    async fn preload_statuses(self: Rc<Self>);

    /// Call after `preload_statuses`. `timestamp` is one instant for the whole tick, shared by
    /// every device.
    fn update_statuses(&self, timestamp: DateTime<Local>) -> Result<()>;

    /// Aborts in-flight or queued work so the main loop's moro scope can exit promptly on
    /// shutdown. `shutdown` still runs afterwards for the final hardware resets.
    async fn abort_pending(&self) {}

    async fn shutdown(&self) -> Result<()>;

    async fn apply_setting_reset(&self, device_uid: &UID, channel_name: &str) -> Result<()>;

    async fn apply_setting_manual_control(
        &self,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<()>;

    async fn apply_setting_speed_fixed(
        &self,
        device_uid: &UID,
        channel_name: &str,
        speed_fixed: u8,
    ) -> Result<()>;

    /// For device-internal profiles only, such as some AIOs: the temp source must belong to the
    /// device itself.
    async fn apply_setting_speed_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        temp_source: &TempSource,
        speed_profile: &[(f64, u8)],
    ) -> Result<()>;
    async fn apply_setting_lighting(
        &self,
        device_uid: &UID,
        channel_name: &str,
        lighting: &LightingSettings,
    ) -> Result<()>;
    async fn apply_setting_lcd(
        &self,
        device_uid: &UID,
        channel_name: &str,
        lcd: &LcdSettings,
    ) -> Result<()>;
    async fn apply_setting_pwm_mode(
        &self,
        device_uid: &UID,
        channel_name: &str,
        pwm_mode: u8,
    ) -> Result<()>;

    async fn prepare_for_sleep(&self) {}

    /// Restores device state the system's sleep may have lost. Runs on every wake, whether or
    /// not settings are re-applied.
    async fn restore_after_sleep(&self) {}

    /// Needed after waking from sleep.
    async fn reinitialize_devices(&self);

    /// Turns the device's `fan_control_toggle` on or off. An `Err` means that no fan was touched.
    async fn set_fan_control_toggle(
        &self,
        _device_uid: &UID,
        _enable: bool,
    ) -> Result<FanControlToggleChange> {
        Err(anyhow!(
            "{:?} devices have no fan control toggle",
            self.device_type()
        ))
    }

    /// Zero histories through this method, not `Device::zero_status_history`, so a repository
    /// that derives state from history age can reset it alongside.
    async fn zero_status_histories(&self, poll_rate: f64) {
        zero_device_status_histories(&self.devices().await, poll_rate);
    }

    fn failsafing(&self) -> Vec<FailsafeRef> {
        Vec::new()
    }

    /// Devices of this repository whose driver has stopped answering, so neither reads nor writes
    /// reach them. Distinct from failsafing, which describes a live device with stale readings.
    ///
    /// Only repositories that isolate their device IO can report this; the rest cannot tell a
    /// wedged device from a slow one, so they report nothing.
    fn unreachable_devices(&self) -> Vec<UnreachableRef> {
        Vec::new()
    }

    /// Lowest non-zero duty an `apply_setting_speed_fixed` write can
    /// actually reach on this channel. Anything in `1..floor` is clamped
    /// up by the driver, so a calibration sweep of that band measures
    /// one operating point repeatedly. `0` means no clamping beyond what
    /// `SpeedOptions::min_duty` already reports; only repositories that
    /// clamp behind the daemon's back override this.
    fn duty_floor(&self, _device_uid: &UID, _channel_name: &str) -> Duty {
        0
    }

    /// Read on demand. Unset or unreadable attributes are left out.
    async fn channel_attributes(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
    ) -> Result<Vec<ChannelAttribute>> {
        Ok(Vec::new())
    }
}

#[derive(Default)]
pub struct RepositoriesBuilder {
    pub cpu: Option<Rc<dyn Repository>>,
    pub gpu: Option<Rc<dyn Repository>>,
    pub liquidctl: Option<Rc<dyn Repository>>,
    pub hwmon: Option<Rc<dyn Repository>>,
    pub external: Option<Rc<dyn Repository>>,
    pub custom_sensors: Option<Rc<dyn Repository>>,
}

impl RepositoriesBuilder {
    pub fn iter(&self) -> impl Iterator<Item = &Rc<dyn Repository>> {
        [
            // liquidctl device can take the longest, so they should be first
            &self.liquidctl,
            &self.cpu,
            &self.gpu,
            &self.hwmon,
            &self.external,
            // custom sensors should always be last
            &self.custom_sensors,
        ]
        .into_iter()
        .flatten()
    }

    #[must_use]
    pub fn build(self) -> Repositories {
        let present: Box<[Rc<dyn Repository>]> = self.iter().map(Rc::clone).collect();
        debug_assert!(present.len() <= 6, "one repo per slot at most");
        Repositories {
            present,
            poll_time: TimeStats::default(),
        }
    }
}

#[derive(Default)]
pub struct Repositories {
    /// In poll order: liquidctl first, as it can take the longest, and custom sensors last, as
    /// they read the other devices. A slice, so iterating knows its length, and a collection
    /// built from it, such as `join_all`'s, is sized once.
    present: Box<[Rc<dyn Repository>]>,
    /// How long one tick's poll of every device takes, start to last device finished.
    pub poll_time: TimeStats,
}

impl Repositories {
    #[must_use]
    pub fn get_by_type(&self, device_type: DeviceType) -> Option<Rc<dyn Repository>> {
        self.iter()
            .find(|repo| repo.device_type() == device_type)
            .map(Rc::clone)
    }

    pub fn iter(&self) -> std::slice::Iter<'_, Rc<dyn Repository>> {
        self.present.iter()
    }
}

#[cfg(test)]
pub struct StubRepo {
    pub device_type: DeviceType,
    pub meeting: Option<Rc<tokio::sync::Barrier>>,
    pub finished: Rc<std::cell::Cell<u8>>,
    pub failing_writes: Rc<std::cell::Cell<bool>>,
    pub voiding_writes: Rc<std::cell::Cell<bool>>,
    pub write_meeting: Option<Rc<tokio::sync::Barrier>>,
    pub written: Rc<std::cell::Cell<u8>>,
    pub last_duty: Rc<std::cell::Cell<Option<u8>>>,
    pub manual_controls: Rc<std::cell::Cell<u8>>,
    pub failing_manual_controls: Rc<std::cell::Cell<bool>>,
    pub failing_duties: Rc<std::cell::Cell<bool>>,
    pub failing_resets: Rc<std::cell::Cell<bool>>,
    /// How many of the next firmware curves are refused.
    pub failing_curves: Rc<std::cell::Cell<u8>>,
    /// The refused ones too.
    pub curves: Rc<std::cell::RefCell<Vec<Vec<(f64, u8)>>>>,
    pub resets: Rc<std::cell::Cell<u8>>,
    pub on_prepare: Option<Rc<dyn Fn()>>,
    pub prepared: Rc<std::cell::Cell<u8>>,
    pub zeroed: Rc<std::cell::Cell<u8>>,
    pub restored: Rc<std::cell::Cell<u8>>,
    /// The state before a change. Without one, every change is refused.
    pub fan_control_toggle: Option<FanControlToggle>,
    /// The option stays as it is, and the change reports a failure.
    pub is_fan_control_toggle_stuck: bool,
}

#[cfg(test)]
impl StubRepo {
    pub fn new(device_type: DeviceType) -> Self {
        Self {
            device_type,
            meeting: None,
            finished: Rc::default(),
            failing_writes: Rc::default(),
            voiding_writes: Rc::default(),
            write_meeting: None,
            written: Rc::default(),
            last_duty: Rc::default(),
            manual_controls: Rc::default(),
            failing_manual_controls: Rc::default(),
            failing_duties: Rc::default(),
            failing_resets: Rc::default(),
            failing_curves: Rc::default(),
            curves: Rc::default(),
            resets: Rc::default(),
            on_prepare: None,
            prepared: Rc::default(),
            zeroed: Rc::default(),
            restored: Rc::default(),
            fan_control_toggle: None,
            is_fan_control_toggle_stuck: false,
        }
    }
}

#[cfg(test)]
#[async_trait(?Send)]
impl Repository for StubRepo {
    fn device_type(&self) -> DeviceType {
        self.device_type
    }

    async fn initialize_devices(&mut self) -> Result<()> {
        Ok(())
    }

    async fn devices(&self) -> DeviceList {
        Vec::new()
    }

    async fn preload_statuses(self: Rc<Self>) {
        if let Some(meeting) = &self.meeting {
            meeting.wait().await;
        }
        self.finished.set(self.finished.get() + 1);
    }

    fn update_statuses(&self, _timestamp: DateTime<Local>) -> Result<()> {
        Ok(())
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn prepare_for_sleep(&self) {
        if let Some(on_prepare) = &self.on_prepare {
            on_prepare();
        }
        self.prepared.set(self.prepared.get() + 1);
    }

    async fn restore_after_sleep(&self) {
        self.restored.set(self.restored.get() + 1);
    }

    async fn set_fan_control_toggle(
        &self,
        _: &UID,
        enable: bool,
    ) -> Result<FanControlToggleChange> {
        let mut toggle = self
            .fan_control_toggle
            .clone()
            .ok_or_else(|| anyhow!("simulated failure"))?;
        if self.is_fan_control_toggle_stuck {
            let result = Err(anyhow!("simulated failure"));
            return Ok(FanControlToggleChange { toggle, result });
        }
        toggle.is_on = enable;
        Ok(FanControlToggleChange {
            toggle,
            result: Ok(()),
        })
    }

    async fn zero_status_histories(&self, _poll_rate: f64) {
        self.zeroed.set(self.zeroed.get() + 1);
    }

    async fn apply_setting_reset(&self, _: &UID, _: &str) -> Result<()> {
        if self.failing_resets.get() {
            return Err(anyhow!("simulated failure"));
        }
        self.resets.set(self.resets.get() + 1);
        Ok(())
    }

    async fn apply_setting_manual_control(&self, _: &UID, _: &str) -> Result<()> {
        if self.failing_writes.get() || self.failing_manual_controls.get() {
            return Err(anyhow!("simulated failure"));
        }
        self.manual_controls.set(self.manual_controls.get() + 1);
        Ok(())
    }

    async fn apply_setting_speed_fixed(&self, _: &UID, _: &str, duty: u8) -> Result<()> {
        if let Some(write_meeting) = &self.write_meeting {
            write_meeting.wait().await;
        }
        if self.failing_writes.get() || self.failing_duties.get() {
            return Err(anyhow::anyhow!("simulated failure"));
        }
        if self.voiding_writes.get() {
            return Err(VoidedWrite.into());
        }
        self.written.set(self.written.get() + 1);
        self.last_duty.set(Some(duty));
        Ok(())
    }

    async fn apply_setting_speed_profile(
        &self,
        _: &UID,
        _: &str,
        _: &TempSource,
        curve: &[(f64, u8)],
    ) -> Result<()> {
        self.curves.borrow_mut().push(curve.to_vec());
        let failing_count = self.failing_curves.get();
        if failing_count > 0 {
            self.failing_curves.set(failing_count - 1);
            return Err(anyhow!("simulated failure"));
        }
        Ok(())
    }

    async fn apply_setting_lighting(&self, _: &UID, _: &str, _: &LightingSettings) -> Result<()> {
        Ok(())
    }

    async fn apply_setting_lcd(&self, _: &UID, _: &str, _: &LcdSettings) -> Result<()> {
        Ok(())
    }

    async fn apply_setting_pwm_mode(&self, _: &UID, _: &str, _: u8) -> Result<()> {
        Ok(())
    }

    async fn reinitialize_devices(&self) {}
}

#[derive(Debug, Clone, Error, PartialEq)]
pub enum InitError {
    #[error("Liquidctl Integration is Disabled")]
    LiqctldDisabled,

    #[error("Python Environment Error: {msg}")]
    PythonEnv { msg: String },

    #[error("Connection Error: {msg}")]
    Connection { msg: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub(device_type: DeviceType) -> Option<Rc<dyn Repository>> {
        Some(Rc::new(StubRepo::new(device_type)))
    }

    fn all_repos() -> RepositoriesBuilder {
        RepositoriesBuilder {
            cpu: stub(DeviceType::CPU),
            gpu: stub(DeviceType::GPU),
            liquidctl: stub(DeviceType::Liquidctl),
            hwmon: stub(DeviceType::Hwmon),
            external: stub(DeviceType::ServicePlugin),
            custom_sensors: stub(DeviceType::CustomSensors),
        }
    }

    #[test]
    fn liquidctl_comes_first_and_custom_sensors_last() {
        let types: Vec<DeviceType> = all_repos()
            .build()
            .iter()
            .map(|repo| repo.device_type())
            .collect();
        assert_eq!(
            types,
            [
                DeviceType::Liquidctl,
                DeviceType::CPU,
                DeviceType::GPU,
                DeviceType::Hwmon,
                DeviceType::ServicePlugin,
                DeviceType::CustomSensors,
            ]
        );
    }

    #[test]
    fn a_missing_repo_is_skipped() {
        let repos = RepositoriesBuilder {
            gpu: None,
            ..all_repos()
        }
        .build();
        assert!(repos
            .iter()
            .all(|repo| repo.device_type() != DeviceType::GPU));
        assert_eq!(repos.iter().count(), 5);
    }

    #[test]
    fn a_repo_is_found_by_its_type_only_when_present() {
        let repos = RepositoriesBuilder {
            liquidctl: None,
            ..all_repos()
        }
        .build();
        let hwmon = repos.get_by_type(DeviceType::Hwmon);
        assert_eq!(
            hwmon.map(|repo| repo.device_type()),
            Some(DeviceType::Hwmon)
        );
        assert!(repos.get_by_type(DeviceType::Liquidctl).is_none());
    }

    #[test]
    fn the_iterator_knows_how_many_repos_are_left() {
        let with_gaps = RepositoriesBuilder {
            liquidctl: None,
            hwmon: None,
            ..all_repos()
        }
        .build();
        for (repos, count) in [
            (all_repos().build(), 6),
            (with_gaps, 4),
            (Repositories::default(), 0),
        ] {
            let mut iter = repos.iter();
            for left in (0..=count).rev() {
                assert_eq!(iter.len(), left);
                assert_eq!(iter.size_hint(), (left, Some(left)));
                assert_eq!(iter.next().is_some(), left > 0);
            }
        }
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn iterating_allocates_nothing() {
        let repos = all_repos().build();
        let (count, allocations) = crate::alloc_count::count_allocations(|| repos.iter().count());
        assert_eq!(count, 6);
        assert_eq!(allocations, 0);
    }
}

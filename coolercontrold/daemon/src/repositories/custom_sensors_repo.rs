// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use anyhow::{Error, Result};
use async_trait::async_trait;
use heck::ToTitleCase;
use log::{debug, error, info, trace, warn};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::string::ToString;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use futures_util::future::join_all;
use tokio_util::sync::CancellationToken;

use crate::api::CCError;
use crate::config::Config;
use crate::device::health::{FailsafeKind, FailsafeRef};
use crate::device::{
    ChannelInfo, ChannelKind, ChannelName, ChannelSample, Device, DeviceInfo, DeviceType,
    DriverInfo, DriverType, StatusWriter, TempInfo, TempName, UID,
};
use crate::overrides::OverridesController;
use crate::repositories::failsafe::{
    MISSING_DUTY_FAILSAFE, MISSING_FREQ_FAILSAFE, MISSING_RPM_FAILSAFE, MISSING_STATUS_THRESHOLD,
    MISSING_TEMP_FAILSAFE, MISSING_WATTS_FAILSAFE,
};
use crate::repositories::hwmon::attributes::{MICROWATTS_MAX, MICROWATTS_PER_WATT};
use crate::repositories::hwmon::device_io::{
    self as device_io, reply_timeout_for, DeviceHealth, DeviceIo, WorkerLiveness,
    UNREACHABLE_PROBE_INTERVAL,
};
use crate::repositories::hwmon::fans::pwm_value_to_duty;
use crate::repositories::repository::{
    zero_device_status_histories, DeviceList, DeviceLock, Repository,
};
use crate::setting::{
    CustomSensor, CustomSensorId, CustomSensorKind, CustomSensorMetric,
    CustomSensorMixFunctionType, LcdSettings, LightingSettings, Scale, SensorSource, TempSource,
};
use crate::{cc_fs, VERSION};

const MAX_CUSTOM_SENSOR_FILE_SIZE_BYTES: usize = 15;
const FILE_MILLIDEGREES_MAX: i64 = 120_000;
const FILE_PWM_MAX: i64 = u8::MAX as i64;
const FILE_RPM_MAX: i64 = u32::MAX as i64;
/// What a status can carry as whole megahertz.
const FILE_HERTZ_MAX: i64 = u32::MAX as i64 * 1_000_000;
const HERTZ_PER_MEGAHERTZ: f64 = 1_000_000.;
const MILLIDEGREES_PER_DEGREE: f64 = 1000.;
// Every integer up to 2^53 converts to f64 exactly, and so must every accepted value.
const _: () = assert!(FILE_HERTZ_MAX <= 1 << 53);
const _: () = assert!(MICROWATTS_MAX <= 1 << 53);
/// Upper bound on window slots: the max `time_window_seconds` (300) at the fastest
/// `poll_rate` (0.5 s).
const SAMPLE_WINDOW_MAX_SLOTS: usize = 600;
/// Retired check workers still running at once, each parked in the kernel on a file that has
/// not answered. Past this a check fails at once, so a client repeating a check of a file that
/// blocks cannot park threads without bound. A worker whose read returns exits and frees its
/// place, so checks that were only slow never lock checks out.
const CHECK_WORKERS_MAX: usize = 8;

type CustomSensors = RefCell<Vec<CustomSensor>>;
type Relationships = RefCell<HashMap<ChildId, Vec<ParentId>>>;
type ChildId = CustomSensorId;
type ParentId = CustomSensorId;

/// One slot per tick, oldest first; `None` when the source had no reading that tick. The
/// `None` is window bookkeeping, not a data-plane sentinel: the folds skip those slots.
struct SampleWindow {
    samples: VecDeque<Option<f64>>,
    /// Window size this state was built for. A mismatch (sensor setting change) forces a
    /// reseed from history.
    sample_count: usize,
}

impl SampleWindow {
    fn push(&mut self, sample: Option<f64>) {
        debug_assert!(self.sample_count >= 1);
        debug_assert!(self.sample_count <= SAMPLE_WINDOW_MAX_SLOTS);
        if self.samples.len() == self.sample_count {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        debug_assert!(self.samples.len() <= self.sample_count);
    }
}

pub struct CustomSensorsRepo {
    config: Rc<Config>,
    custom_sensor_device: Option<DeviceLock>,
    device_uid: UID,
    all_devices: HashMap<UID, DeviceLock>,
    sensors: CustomSensors,
    relationships: Relationships,
    /// `poll_rate` is fixed at runtime, so a copy taken at construction is enough. Windowed
    /// sensors count samples as `time_window_seconds / poll_rate`, avoiding wall-clock
    /// comparisons.
    poll_rate: f64,
    overrides: Rc<OverridesController>,
    /// Sensors currently emitting their metric's failsafe, mapped to the reason they entered
    /// it. Membership drives once-per-occurrence entry and recovery logging, so a flaky or
    /// misconfigured source does not flood the log every poll; the reason is surfaced via
    /// `failsafing()`.
    failsafing_sensors: RefCell<HashMap<CustomSensorId, String>>,
    /// Lets each tick fetch only the current source sample instead of rescanning up to
    /// `SAMPLE_WINDOW_MAX_SLOTS` history entries per sensor.
    sample_windows: RefCell<HashMap<CustomSensorId, SampleWindow>>,
    /// Ticks since startup or the last history zeroing. Every device starts reading on the
    /// same tick then, so each source history holds this many readings and, before them, the
    /// zeros startup and wake pad it with, which the windowed sensors must not average.
    reading_count_since_reset: Cell<usize>,
    file_read_state: RefCell<HashMap<CustomSensorId, FileReadState>>,
    /// Every sensor's value this tick, in processing order, kept across ticks so each id is
    /// written over the last tick's in place.
    tick_values: RefCell<Vec<SensorValue>>,
    /// One Mix or Scale & Offset sensor's source values, reused by each in turn.
    source_data: RefCell<Vec<SourceData>>,
    /// Every File sensor's source, rebuilt whenever the sensors change. A read pass keeps the
    /// list it started with, so a pass that outlives a change can tell and drops its results.
    file_sources: RefCell<Rc<[FileSource]>>,
    /// Inline until `with_isolated_file_reads`.
    io: DeviceIo,
    /// Whether `io` was last announced unreachable, so going and coming back log once each.
    file_io_unreachable: Cell<bool>,
    /// Set while a read pass is in flight, so a file that has not answered skips the next pass
    /// instead of queueing a second read behind the first.
    file_pass_in_flight: Cell<bool>,
    /// Where create and update checks read, apart from `io`. Started on the first check, and
    /// again after a check that got no answer.
    check_worker: RefCell<Option<DeviceIo>>,
    /// Check workers retired after a check got no answer, kept until their threads exit. At most
    /// `CHECK_WORKERS_MAX`.
    retired_check_workers: RefCell<Vec<WorkerLiveness>>,
    /// A field so tests can count starts without a thread.
    start_check_worker: fn(&str, Duration) -> Result<DeviceIo>,
    /// Cancelled by `abort_pending`, so an in-flight read pass cannot hold the main loop's
    /// scope open at shutdown.
    abort_token: CancellationToken,
}

/// The held value is emitted for up to `MISSING_STATUS_THRESHOLD` consecutive failures, so one
/// unlucky read does not slam a fan curve to the failsafe. A sensor that never read
/// successfully has nothing to hold and failsafes at once.
#[derive(Default)]
struct FileReadState {
    consecutive_failures: u16,
    last_good_value: Option<f64>,
    /// The newest read to land since the last snapshot, which takes it. A failed read leaves
    /// nothing, and nothing counts as a failure.
    fresh: Option<f64>,
}

struct FileSource {
    id: CustomSensorId,
    metric: CustomSensorMetric,
    path: PathBuf,
}

/// Clears `file_pass_in_flight` however the pass ends, so a cancelled pass cannot leave every
/// later one skipped.
struct FilePassGuard<'a>(&'a Cell<bool>);

impl Drop for FilePassGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// One Custom Sensor's value for a tick, already bounded for its metric, so a parent sensor
/// reads exactly what the status reports.
struct SensorValue {
    id: CustomSensorId,
    metric: CustomSensorMetric,
    value: f64,
}

/// A File sensor's read state, created on its first use, so a sensor already tracked costs no
/// copy of its id.
fn file_read_state_of<'a>(
    states: &'a mut HashMap<CustomSensorId, FileReadState>,
    id: &CustomSensorId,
) -> &'a mut FileReadState {
    if states.contains_key(id).not() {
        states.insert(id.clone(), FileReadState::default());
    }
    states.get_mut(id).expect("inserted above when absent")
}

impl CustomSensorsRepo {
    pub fn new(
        config: Rc<Config>,
        all_other_devices: DeviceList,
        overrides: Rc<OverridesController>,
    ) -> Result<Self> {
        let poll_rate = config.get_settings()?.poll_rate;
        let mut all_devices = HashMap::new();
        for device in all_other_devices {
            let uid = device.borrow().uid.clone();
            all_devices.insert(uid, device);
        }
        Ok(Self {
            config,
            custom_sensor_device: None,
            device_uid: String::default(),
            all_devices,
            sensors: RefCell::new(Vec::new()),
            relationships: RefCell::new(HashMap::new()),
            poll_rate,
            overrides,
            failsafing_sensors: RefCell::new(HashMap::new()),
            file_read_state: RefCell::new(HashMap::new()),
            tick_values: RefCell::new(Vec::new()),
            source_data: RefCell::new(Vec::new()),
            file_sources: RefCell::new(Rc::new([])),
            io: DeviceIo::default(),
            file_io_unreachable: Cell::new(false),
            file_pass_in_flight: Cell::new(false),
            check_worker: RefCell::new(None),
            retired_check_workers: RefCell::new(Vec::with_capacity(CHECK_WORKERS_MAX)),
            start_check_worker: DeviceIo::threaded,
            abort_token: CancellationToken::new(),
            sample_windows: RefCell::new(HashMap::new()),
            reading_count_since_reset: Cell::new(0),
        })
    }

    /// Reads File sources on a thread of their own, so a file that blocks in its read (a FIFO,
    /// a hung network mount, a driver attribute) parks that thread instead of the main loop.
    /// Every File sensor shares the one thread, so a wedged file fails safe all of them. The
    /// thread's stall warnings come from here, where the File sensors can be named.
    #[must_use]
    pub fn with_isolated_file_reads(mut self) -> Self {
        self.io = DeviceIo::isolated_or_inline("custom-sensors", reply_timeout_for(self.poll_rate))
            .owner_announces_health();
        self
    }

    pub fn get_device_uid(&self) -> UID {
        self.custom_sensor_device
            .as_ref()
            .expect("Custom Sensor Device should always be present after initialization")
            .borrow()
            .uid
            .clone()
    }

    pub fn get_custom_sensor(&self, custom_sensor_id: &str) -> Result<CustomSensor> {
        self.sensors
            .borrow()
            .iter()
            .find(|cs| cs.id == custom_sensor_id)
            .cloned()
            .ok_or_else(|| {
                CCError::NotFound {
                    msg: "Custom Sensor not found".to_string(),
                }
                .into()
            })
    }

    pub fn get_custom_sensors(&self) -> Vec<CustomSensor> {
        self.sensors.borrow().clone()
    }

    pub async fn set_custom_sensor(&self, custom_sensor: CustomSensor) -> Result<()> {
        self.verify_sensor_relationships(&custom_sensor)?;
        // Before the backfill, which would leave a second entry in every history slot.
        self.verify_sensor_id_is_new(&custom_sensor.id)?;
        let window = self
            .fill_status_history_for_new_sensor(&custom_sensor)
            .await
            .inspect_err(|err| {
                error!(
                    "Failed to fill status history for new Custom Sensor {}: {err}",
                    self.sensor_log_name(&custom_sensor.id)
                );
            })?;
        self.config.set_custom_sensor(custom_sensor.clone())?;
        // After the config write, so a failed one leaves no window behind.
        if let Some(window) = window {
            debug_assert!(window.samples.len() <= window.sample_count);
            let replaced = self
                .sample_windows
                .borrow_mut()
                .insert(custom_sensor.id.clone(), window);
            // verify_sensor_id_is_new leaves no window to replace.
            debug_assert!(replaced.is_none());
        }
        self.sensors.borrow_mut().push(custom_sensor);
        self.update_device_info();
        self.reconstruct_relationships();
        self.refresh_file_sources();
        Ok(())
    }

    pub async fn update_custom_sensor(&self, custom_sensor: CustomSensor) -> Result<()> {
        self.verify_metric_is_unchanged(&custom_sensor)?;
        self.verify_sensor_relationships(&custom_sensor)?;
        let file_value = match &custom_sensor.kind {
            CustomSensorKind::File { file_path } => Some(
                self.check_file_value(custom_sensor.metric, file_path)
                    .await?,
            ),
            _ => None,
        };
        // A reconfigured sensor starts fresh: drop any prior failsafing state so the
        // first tick after the update logs a transition cleanly if it failsafes again.
        self.failsafing_sensors
            .borrow_mut()
            .remove(&custom_sensor.id);
        // The window or source may have changed; the next tick reseeds from history.
        self.sample_windows.borrow_mut().remove(&custom_sensor.id);
        // A repointed File sensor must not ride out failures on the old file's value. It holds
        // the new file's checked value instead, so it reports before its first read pass lands.
        self.file_read_state.borrow_mut().remove(&custom_sensor.id);
        if let Some(raw) = file_value {
            self.seed_file_read(&custom_sensor.id, custom_sensor.metric, raw);
        }
        self.config.update_custom_sensor(custom_sensor.clone())?;
        {
            let mut sensors = self.sensors.borrow_mut();
            // find check is done in the config update
            let pos = sensors
                .iter()
                .position(|s| s.id == custom_sensor.id)
                .expect("Custom Sensor not found");
            sensors[pos] = custom_sensor;
        }
        self.reconstruct_relationships();
        self.refresh_file_sources();
        Ok(())
    }

    /// The sensors that read `custom_sensor_id` and nothing else, each named for the user.
    /// Deleting it would leave them without a source, so they refuse the delete.
    pub fn sensors_reading_only(&self, custom_sensor_id: &str) -> Vec<String> {
        self.parents_left_without_source(custom_sensor_id)
            .iter()
            .map(|parent_id| format!("Custom Sensor \"{}\"", self.sensor_label(parent_id)))
            .collect()
    }

    fn parents_left_without_source(&self, child_id: &str) -> Vec<ParentId> {
        let relationships = self.relationships.borrow();
        let Some(parents) = relationships.get(child_id) else {
            return Vec::new();
        };
        let sensors = self.sensors.borrow();
        parents
            .iter()
            .filter(|parent_id| {
                let Some(parent) = sensors.iter().find(|s| &s.id == *parent_id) else {
                    debug_assert!(false, "a relationship names a parent that does not exist");
                    return false;
                };
                parent
                    .sources()
                    .iter()
                    .all(|s| s.device_uid == self.device_uid && s.name == child_id)
            })
            .cloned()
            .collect()
    }

    /// Deletes the sensor and strips it from the parents that read other sources too. The
    /// caller has asked everything that may use the sensor, [`Self::sensors_reading_only`]
    /// included, and refused the delete if anything does.
    pub fn delete_custom_sensor(&self, custom_sensor_id: &str) -> Result<()> {
        // Checked here too: a parent left without a source would failsafe on every tick.
        let stranded = self.sensors_reading_only(custom_sensor_id);
        if stranded.is_empty().not() {
            return Err(CCError::UserError {
                msg: format!(
                    "Custom Sensor \"{}\" is the only source of: {}",
                    self.sensor_label(custom_sensor_id),
                    stranded.join(", ")
                ),
            }
            .into());
        }
        let parents = self
            .relationships
            .borrow()
            .get(custom_sensor_id)
            .cloned()
            .unwrap_or_default();
        // Persist before mutating: a failed config write must not leave the in-memory
        // parents already stripped, which would report a different value until restart.
        let parents_stripped = self.parents_without_child(&parents, custom_sensor_id);
        self.config.delete_custom_sensor(custom_sensor_id)?;
        // The config must lose the source too, or a restart reloads a parent reading a
        // sensor that no longer exists, which failsafes on every tick.
        for parent in &parents_stripped {
            self.config.update_custom_sensor(parent.clone())?;
        }
        self.replace_sensors(parents_stripped);
        Self::remove_status_history_for_sensor(self, custom_sensor_id);
        self.sensors
            .borrow_mut()
            .retain(|cs| cs.id != custom_sensor_id);
        // Drop any failsafing state for the deleted sensor so a future sensor reusing the
        // same id (rare but legal) does not silently inherit "currently failsafing".
        self.failsafing_sensors
            .borrow_mut()
            .remove(custom_sensor_id);
        self.sample_windows.borrow_mut().remove(custom_sensor_id);
        self.file_read_state.borrow_mut().remove(custom_sensor_id);
        self.update_device_info();
        self.reconstruct_relationships();
        self.refresh_file_sources();
        Ok(())
    }

    /// Every parent as it is once `child_id` is gone. Only reached once no parent is left
    /// without a source, so each one is found and keeps one.
    fn parents_without_child(&self, parents: &[ParentId], child_id: &str) -> Vec<CustomSensor> {
        let sensors = self.sensors.borrow();
        let mut parents_stripped = Vec::with_capacity(parents.len());
        for parent_id in parents {
            let Some(parent) = sensors.iter().find(|s| &s.id == parent_id) else {
                debug_assert!(false, "parent vanished between validation and mutation");
                continue;
            };
            let mut parent = parent.clone();
            parent.children.retain(|c| c != child_id);
            if let Some(sources) = parent.sources_mut() {
                // Only the deleted child goes: both halves must match for a source to be
                // the one being removed. Every custom-sensor source shares `device_uid`,
                // so requiring both to differ stripped the parent's other children too.
                sources.retain(|s| s.device_uid != self.device_uid || s.name != child_id);
            }
            debug_assert!(parent.sources().is_empty().not());
            parents_stripped.push(parent);
        }
        parents_stripped
    }

    fn replace_sensors(&self, replacements: Vec<CustomSensor>) {
        let mut sensors = self.sensors.borrow_mut();
        for replacement in replacements {
            let Some(sensor) = sensors.iter_mut().find(|s| s.id == replacement.id) else {
                debug_assert!(false, "replaced sensor vanished");
                continue;
            };
            *sensor = replacement;
        }
    }

    fn update_device_info(&self) {
        let (temps, channels) = Self::sensor_infos(&self.sensors.borrow());
        let mut device = self.custom_sensor_device.as_ref().unwrap().borrow_mut();
        device.info.temps = temps;
        device.info.channels = channels;
    }

    #[allow(clippy::cast_possible_truncation)]
    fn sensor_infos(
        sensors: &[CustomSensor],
    ) -> (
        HashMap<TempName, TempInfo>,
        HashMap<ChannelName, ChannelInfo>,
    ) {
        let mut temps = HashMap::with_capacity(sensors.len());
        let mut channels = HashMap::with_capacity(sensors.len());
        for (index, sensor) in sensors.iter().enumerate() {
            let label = sensor.id.to_title_case();
            if sensor.metric.is_temp() {
                let number = index as u8 + 1;
                temps.insert(sensor.id.clone(), TempInfo { label, number });
            } else {
                let info = ChannelInfo {
                    label: Some(label),
                    kind: ChannelKind::InfoOnly,
                };
                channels.insert(sensor.id.clone(), info);
            }
        }
        debug_assert_eq!(temps.len() + channels.len(), sensors.len());
        (temps, channels)
    }

    /// Adds a new sensor's values to every entry of the custom sensor device's status
    /// history, so its chart starts with real values wherever its sources have them.
    ///
    /// An entry whose sources lack a value holds the last computed value for up to
    /// `MISSING_STATUS_THRESHOLD` such entries in a row, then reports the metric's failsafe,
    /// and reports the failsafe at once when there is nothing to hold. Unlike a live Mix or
    /// Offset tick, one missing source does not fail safe at once.
    ///
    /// Returns a windowed sensor's window, which then ends at the newest entry: it is the live
    /// window the first tick pushes onto, so that tick need not reseed one.
    async fn fill_status_history_for_new_sensor(
        &self,
        sensor: &CustomSensor,
    ) -> Result<Option<SampleWindow>> {
        // A File sensor is read once: that checks the file and gives the newest entry its
        // value. Older entries are placeholder zeros, as a file has no history (not a
        // failsafe substitution).
        let file_value = match &sensor.kind {
            CustomSensorKind::File { file_path } => {
                Some(self.check_file_value(sensor.metric, file_path).await?)
            }
            _ => None,
        };
        self.verify_sources_report_now(sensor)?;
        // Computed before the device is borrowed mutably: a parent's backfill reads its
        // children's history on the same device.
        let history_len = self
            .custom_sensor_device
            .as_ref()
            .unwrap()
            .borrow()
            .history_len();
        let newest_index = history_len.saturating_sub(1);
        let mut values = Vec::with_capacity(history_len);
        let mut held: Option<f64> = None;
        let mut misses: usize = 0;
        let mut window: Option<SampleWindow> = None;
        for index in 0..history_len {
            let raw = match file_value {
                Some(value) if index == newest_index => Some(value),
                Some(_) => Some(0.),
                None => self.backfill_value(sensor, index, &mut window),
            };
            let value = if let Some(raw) = raw {
                let value = Self::reported_value(sensor.metric, raw).unwrap_or(0.);
                held = Some(value);
                misses = 0;
                value
            } else {
                misses += 1;
                match held {
                    Some(value) if misses <= MISSING_STATUS_THRESHOLD => value,
                    _ => Self::failsafe_value(sensor.metric),
                }
            };
            values.push(value);
        }
        let window = window.filter(|_| self.backfill_window_is_live(sensor, history_len));
        let mut device = self.custom_sensor_device.as_ref().unwrap().borrow_mut();
        if sensor.metric.is_temp() {
            device.add_temp_column(&sensor.id, &values);
        } else {
            let samples: Vec<ChannelSample> = values
                .iter()
                .map(|value| Self::channel_sample(sensor.metric, *value))
                .collect();
            device.add_channel_column(&sensor.id, &samples);
        }
        drop(device);
        // The check read is the sensor's first good read. Held, it lets the first snapshot
        // report before the sensor's first read pass lands.
        if let Some(raw) = file_value {
            self.seed_file_read(&sensor.id, sensor.metric, raw);
        }
        Ok(window)
    }

    /// A Mix or Scale & Offset sensor's present source devices must report its value now:
    /// a source that does not is no source, and the live sensor would only ever failsafe.
    /// Older entries may lack it; the backfill holds or failsafes those.
    fn verify_sources_report_now(&self, sensor: &CustomSensor) -> Result<()> {
        let sources = match &sensor.kind {
            CustomSensorKind::Mix { sources, .. } | CustomSensorKind::Offset { sources, .. } => {
                sources
            }
            CustomSensorKind::TimeAverage { .. }
            | CustomSensorKind::ExponentialMovingAvg { .. }
            | CustomSensorKind::File { .. } => return Ok(()),
        };
        for source in sources {
            let Some(source_device) = self.backfill_source_device(source) else {
                continue;
            };
            if sensor
                .metric
                .read_latest(&source_device.borrow(), &source.name)
                .is_none()
            {
                let msg = format!(
                    "Source not found for Custom Sensor: \"{}\" has no {} value",
                    self.source_label(source),
                    sensor.metric
                );
                return Err(CCError::UserError { msg }.into());
            }
        }
        Ok(())
    }

    /// The backfill's window ends at the source's newest entry only when the source's history
    /// is as long as this device's, as lockstep polling keeps it. Otherwise the first tick
    /// reseeds.
    fn backfill_window_is_live(&self, sensor: &CustomSensor, history_len: usize) -> bool {
        sensor
            .sources()
            .first()
            .and_then(|source| self.backfill_source_device(source))
            .is_some_and(|source_device| source_device.borrow().history_len() == history_len)
    }

    /// The device a new sensor's source is read from: the Custom Sensors device itself for a
    /// child, which already has a history, else the source's own device.
    fn backfill_source_device(&self, source: &SensorSource) -> Option<&DeviceLock> {
        if source.device_uid == self.device_uid {
            self.custom_sensor_device.as_ref()
        } else {
            self.all_devices.get(&source.device_uid)
        }
    }

    /// `reported_value` left rpm and freq whole and inside the u32 range.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn channel_sample(metric: CustomSensorMetric, value: f64) -> ChannelSample {
        match metric {
            CustomSensorMetric::Temp => unreachable!("a temp sensor reports no channel"),
            CustomSensorMetric::Duty => ChannelSample {
                duty: Some(value),
                ..Default::default()
            },
            CustomSensorMetric::RPM => ChannelSample {
                rpm: Some(value as u32),
                ..Default::default()
            },
            CustomSensorMetric::Freq => ChannelSample {
                freq: Some(value as u32),
                ..Default::default()
            },
            CustomSensorMetric::Watts => ChannelSample {
                watts: Some(value),
                ..Default::default()
            },
        }
    }

    /// `None` when a present source has no value at `index`. `window` carries a windowed
    /// sensor's samples from one index to the next.
    fn backfill_value(
        &self,
        sensor: &CustomSensor,
        index: usize,
        window: &mut Option<SampleWindow>,
    ) -> Option<f64> {
        let metric = sensor.metric;
        match &sensor.kind {
            CustomSensorKind::Mix {
                mix_function,
                sources,
            } => self.process_reduced_indexed(sensor, sources, index, |data| {
                Self::process_mix(metric, mix_function, data)
            }),
            CustomSensorKind::Offset {
                scale,
                offset,
                sources,
            } => self.process_reduced_indexed(sensor, sources, index, |data| {
                Self::process_scale_offset(metric, *scale, *offset, data)
            }),
            CustomSensorKind::TimeAverage {
                time_window_seconds,
                sources,
            } => self.backfill_windowed(
                metric,
                &sources[0],
                *time_window_seconds,
                index,
                false,
                window,
            ),
            CustomSensorKind::ExponentialMovingAvg {
                time_window_seconds,
                sources,
            } => self.backfill_windowed(
                metric,
                &sources[0],
                *time_window_seconds,
                index,
                true,
                window,
            ),
            // Read once by the caller.
            CustomSensorKind::File { .. } => Some(0.),
        }
    }

    /// `None` when the window ending at `index` holds no reading. Called for every index in
    /// order, with `window` sliding along: each entry reads one new sample instead of
    /// rescanning its window.
    fn backfill_windowed(
        &self,
        metric: CustomSensorMetric,
        source: &SensorSource,
        window_seconds: u16,
        index: usize,
        is_ema: bool,
        window: &mut Option<SampleWindow>,
    ) -> Option<f64> {
        let Some(source_device) = self.backfill_source_device(source) else {
            // No such device: the placeholder zero, as for an absent Mix source.
            return Some(0.);
        };
        let device = source_device.borrow();
        // Between ticks, so the Custom Sensors device holds as many readings as any source.
        let reading_count = self.reading_count_since_reset.get();
        let first_reading = device.history_len().saturating_sub(reading_count);
        if index < first_reading {
            // The source shows placeholder zeros here, so this sensor does too. Not a
            // missing reading, which would failsafe.
            return Some(0.);
        }
        let sample_count = Self::window_sample_count(window_seconds, self.poll_rate);
        let window = window.get_or_insert_with(|| SampleWindow {
            samples: VecDeque::with_capacity(sample_count),
            sample_count,
        });
        debug_assert_eq!(window.sample_count, sample_count);
        // Past the source's history the slot is `None`.
        window.push(metric.read_at(&device, index, &source.name));
        // In-order calls keep the slots on the newest entries from `first_reading` to `index`.
        debug_assert_eq!(
            window.samples.len(),
            (index + 1 - first_reading).min(sample_count)
        );
        let samples = window.samples.iter().flatten().copied();
        if is_ema {
            Self::compute_ema_iter(samples, sample_count)
        } else {
            Self::compute_time_average_iter(samples)
        }
    }

    /// A source whose device is absent is skipped; if none resolve, the data is zero-filled
    /// so the chart shows a value rather than aborting the fill. `None` when a present
    /// device lacks the value at `index`.
    fn process_reduced_indexed(
        &self,
        sensor: &CustomSensor,
        sources: &[SensorSource],
        index: usize,
        reduce: impl Fn(&[SourceData]) -> f64,
    ) -> Option<f64> {
        let mut source_data = Vec::with_capacity(sources.len());
        for source in sources {
            let Some(source_device) = self.backfill_source_device(source) else {
                continue;
            };
            let value = sensor
                .metric
                .read_at(&source_device.borrow(), index, &source.name)?;
            source_data.push(SourceData {
                value,
                weight: f64::from(source.weight),
            });
        }
        if source_data.is_empty() {
            source_data.push(SourceData {
                value: 0.,
                weight: 1.,
            });
            debug!(
                "No source data found for Custom Sensor: {}. Filling with zeros",
                self.sensor_log_name(&sensor.id)
            );
        }
        Some(reduce(&source_data))
    }

    /// A structurally absent source (device removed, temp or channel renamed, child not yet
    /// processed this tick), or no source data, short-circuits to the metric's failsafe, so a
    /// fan curve driven by this sensor reacts to the missing reading rather than a fake-cool
    /// value.
    fn process_reduced_current(
        &self,
        sensor: &CustomSensor,
        sources: &[SensorSource],
        values: &[SensorValue],
        reduce: impl Fn(&[SourceData]) -> f64,
    ) -> f64 {
        let mut source_data = self.source_data.borrow_mut();
        source_data.clear();
        for source in sources {
            let Some(value) = self.source_value(sensor.metric, source, values) else {
                return self.emit_source_missing_failsafe(sensor, source);
            };
            source_data.push(SourceData {
                value,
                weight: f64::from(source.weight),
            });
        }
        if source_data.is_empty() {
            // Validation forbids this for Mix, but defensively failsafe rather than emitting a
            // misleading cool value if a malformed sensor ever slips through.
            return self.emit_failsafe(&sensor.id, sensor.metric, "no sources configured");
        }
        self.emit_real(&sensor.id, sensor.metric, reduce(&source_data))
    }

    /// `values` holds the sensors processed before this one. Parents are never `File`.
    fn process_live_sensor(&self, sensor: &CustomSensor, values: &[SensorValue]) -> f64 {
        let metric = sensor.metric;
        let value = match &sensor.kind {
            CustomSensorKind::Mix {
                mix_function,
                sources,
            } => self.process_reduced_current(sensor, sources, values, |data| {
                Self::process_mix(metric, mix_function, data)
            }),
            CustomSensorKind::Offset {
                scale,
                offset,
                sources,
            } => self.process_reduced_current(sensor, sources, values, |data| {
                Self::process_scale_offset(metric, *scale, *offset, data)
            }),
            CustomSensorKind::File { .. } => self.process_file_current(&sensor.id, metric),
            CustomSensorKind::TimeAverage {
                time_window_seconds,
                sources,
            } => self.process_windowed_current(
                sensor,
                &sources[0],
                *time_window_seconds,
                values,
                false,
            ),
            CustomSensorKind::ExponentialMovingAvg {
                time_window_seconds,
                sources,
            } => self.process_windowed_current(
                sensor,
                &sources[0],
                *time_window_seconds,
                values,
                true,
            ),
        };
        debug_assert!(value.is_finite());
        value
    }

    /// Writes `sensor`'s value into `values` at `index`, over the entry the same position held
    /// last tick, so an unchanged sensor order keeps every id.
    fn refill_value(
        values: &mut Vec<SensorValue>,
        index: usize,
        sensor: &CustomSensor,
        value: f64,
    ) {
        debug_assert!(index <= values.len());
        match values.get_mut(index) {
            Some(entry) => {
                if entry.id != sensor.id {
                    entry.id.clone_from(&sensor.id);
                }
                entry.metric = sensor.metric;
                entry.value = value;
            }
            None => values.push(SensorValue {
                id: sensor.id.clone(),
                metric: sensor.metric,
                value,
            }),
        }
        debug_assert_eq!(values[index].id, sensor.id);
    }

    /// Keeps a rolling per-sensor sample window so each tick fetches only the current source
    /// sample instead of rescanning up to `SAMPLE_WINDOW_MAX_SLOTS` history entries. Missing
    /// or size-mismatched window state (first tick, setting change, wake from sleep, restart)
    /// reseeds from the source's history readings, skipping the placeholder zeros a startup
    /// or wake fills it with.
    fn process_windowed_current(
        &self,
        sensor: &CustomSensor,
        source: &SensorSource,
        window_seconds: u16,
        values: &[SensorValue],
        is_ema: bool,
    ) -> f64 {
        let id = &sensor.id;
        let metric = sensor.metric;
        if window_seconds == 0 {
            // Invariant break (validation enforces 1..=300, and window_sample_count
            // debug_asserts >= 1). Failsafe rather than emit a value from a degenerate window.
            return self.emit_failsafe(id, metric, "invalid zero time_window_seconds");
        }
        let sample_count = Self::window_sample_count(window_seconds, self.poll_rate);
        let is_child_source = source.device_uid == self.device_uid;
        if is_child_source.not() && self.all_devices.contains_key(&source.device_uid).not() {
            // A removed source device failsafes immediately. Dropping the window prevents
            // averaging stale samples if the device ever returns.
            self.sample_windows.borrow_mut().remove(id);
            return self.emit_failsafe(id, metric, "no source samples available");
        }
        let mut windows = self.sample_windows.borrow_mut();
        if windows
            .get(id)
            .is_none_or(|window| window.sample_count != sample_count)
        {
            let seeded = self.seed_sample_window(metric, source, values, sample_count);
            windows.insert(id.clone(), seeded);
        } else if let Some(window) = windows.get_mut(id) {
            window.push(self.source_value(metric, source, values));
        }
        let computed = windows.get(id).and_then(|window| {
            if is_ema {
                Self::compute_ema_iter(window.samples.iter().flatten().copied(), sample_count)
            } else {
                // Newest-first fold to bit-match the pre-window summation order.
                Self::compute_time_average_iter(window.samples.iter().rev().flatten().copied())
            }
        });
        drop(windows);
        match computed {
            Some(raw) => self.emit_real(id, metric, raw),
            None => self.emit_failsafe(id, metric, "no source samples available"),
        }
    }

    /// A child sensor's value comes from this tick's `values`, any other source from its
    /// device's newest status (source repos update before this one). `None` when the device,
    /// the temp or channel, or the metric's value on it is absent.
    fn source_value(
        &self,
        metric: CustomSensorMetric,
        source: &SensorSource,
        values: &[SensorValue],
    ) -> Option<f64> {
        if source.device_uid == self.device_uid {
            return Self::child_value(metric, &source.name, values);
        }
        let source_device = self.all_devices.get(&source.device_uid)?;
        metric.read_latest(&source_device.borrow(), &source.name)
    }

    /// A child of another metric is no source.
    fn child_value(
        metric: CustomSensorMetric,
        child_id: &str,
        values: &[SensorValue],
    ) -> Option<f64> {
        let child = values.iter().find(|value| value.id == child_id)?;
        (child.metric == metric).then_some(child.value)
    }

    /// Builds a fresh window from the source's history, one slot per visited entry (`None`
    /// when the value was absent). Only entries holding readings are visited: the zeros a
    /// startup or wake pads the history with would drag the window toward zero, so a
    /// window seeded then starts short and fills as ticks arrive. Child sources take the
    /// current tick from `values` plus `sample_count - 1` own-history entries; a child
    /// missing from `values` gets a `None` slot.
    fn seed_sample_window(
        &self,
        metric: CustomSensorMetric,
        source: &SensorSource,
        values: &[SensorValue],
        sample_count: usize,
    ) -> SampleWindow {
        debug_assert!(sample_count >= 1);
        let mut samples: VecDeque<Option<f64>> = VecDeque::with_capacity(sample_count);
        // Mid-tick: every source has this tick's reading, but the Custom Sensors device
        // writes its own only after the sensors are processed.
        let reading_count = self.reading_count_since_reset.get();
        debug_assert!(reading_count >= 1);
        // Collected newest-first, then reversed into window order.
        let push_newest = |samples: &mut VecDeque<Option<f64>>, device: &Device, count: usize| {
            let len = device.history_len();
            for index in (len.saturating_sub(count)..len).rev() {
                samples.push_back(metric.read_at(device, index, &source.name));
            }
        };
        if source.device_uid == self.device_uid {
            samples.push_back(Self::child_value(metric, &source.name, values));
            if let Some(cs_device) = self.custom_sensor_device.as_ref() {
                let count = (sample_count - 1).min(reading_count - 1);
                push_newest(&mut samples, &cs_device.borrow(), count);
            }
        } else if let Some(source_device) = self.all_devices.get(&source.device_uid) {
            push_newest(
                &mut samples,
                &source_device.borrow(),
                sample_count.min(reading_count),
            );
        }
        samples.make_contiguous().reverse();
        SampleWindow {
            samples,
            sample_count,
        }
    }

    /// The API caps `window_seconds` at 300 and clamps `poll_rate` to 0.5, which is exactly
    /// `SAMPLE_WINDOW_MAX_SLOTS`. A hand-edited config.toml reaches this without passing
    /// either check, so the ceiling is enforced here too rather than only by the
    /// `debug_assert!` on `SampleWindow`, which compiles out of a release build.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn window_sample_count(window_seconds: u16, poll_rate: f64) -> usize {
        debug_assert!(window_seconds >= 1);
        debug_assert!(poll_rate > 0.0);
        let count = (f64::from(window_seconds) / poll_rate).ceil() as usize;
        count.clamp(1, SAMPLE_WINDOW_MAX_SLOTS)
    }

    #[allow(clippy::cast_precision_loss)]
    fn compute_time_average_iter(samples: impl Iterator<Item = f64>) -> Option<f64> {
        let mut sum: f64 = 0.0;
        let mut count: usize = 0;
        for sample in samples {
            sum += sample;
            count += 1;
        }
        if count == 0 {
            return None;
        }
        Some(sum / count as f64)
    }

    #[cfg(test)]
    fn compute_time_average(samples: &[f64]) -> Option<f64> {
        Self::compute_time_average_iter(samples.iter().copied())
    }

    /// `alpha = 2 / (period + 1)`, the standard EMA smoothing factor for an equivalent
    /// simple-moving-average window of `period` samples. Samples are oldest first.
    #[allow(clippy::cast_precision_loss)]
    fn compute_ema_iter(samples: impl Iterator<Item = f64>, period: usize) -> Option<f64> {
        debug_assert!(period >= 1);
        let alpha = 2.0 / (period as f64 + 1.0);
        debug_assert!(alpha > 0.0);
        debug_assert!(alpha <= 1.0);
        let mut ema: Option<f64> = None;
        for value in samples {
            ema = Some(match ema {
                Some(previous) => (value - previous).mul_add(alpha, previous),
                None => value,
            });
        }
        ema
    }

    #[cfg(test)]
    fn compute_ema(samples: &[f64], period: usize) -> Option<f64> {
        Self::compute_ema_iter(samples.iter().copied(), period)
    }

    fn process_mix(
        metric: CustomSensorMetric,
        mix_function: &CustomSensorMixFunctionType,
        source_data: &[SourceData],
    ) -> f64 {
        match mix_function {
            CustomSensorMixFunctionType::Min => Self::process_mix_min(source_data),
            CustomSensorMixFunctionType::Max => Self::process_mix_max(source_data),
            CustomSensorMixFunctionType::Delta => Self::process_mix_delta(source_data),
            CustomSensorMixFunctionType::Avg => Self::process_mix_avg(source_data),
            CustomSensorMixFunctionType::WeightedAvg => Self::process_mix_weighted_avg(source_data),
            CustomSensorMixFunctionType::Sum => {
                Self::readable_temp(metric, Self::process_mix_sum(source_data))
            }
        }
    }

    /// Sum and Scale & Offset can leave the readable temp range of 0 to 150, so a
    /// temperature result is kept inside it. The other metrics are bounded when reported.
    fn readable_temp(metric: CustomSensorMetric, value: f64) -> f64 {
        if metric.is_temp() {
            value.clamp(0.0, 150.0)
        } else {
            value
        }
    }

    // The folds start from the sources themselves: a fixed seed is only neutral inside
    // the range it was picked for.
    fn process_mix_min(source_data: &[SourceData]) -> f64 {
        if source_data.is_empty() {
            return 0.;
        }
        source_data
            .iter()
            .fold(f64::INFINITY, |acc, data| data.value.min(acc))
    }

    fn process_mix_max(source_data: &[SourceData]) -> f64 {
        if source_data.is_empty() {
            return 0.;
        }
        source_data
            .iter()
            .fold(f64::NEG_INFINITY, |acc, data| data.value.max(acc))
    }

    fn process_mix_delta(source_data: &[SourceData]) -> f64 {
        if source_data.is_empty() {
            return 0.;
        }
        let delta = Self::process_mix_max(source_data) - Self::process_mix_min(source_data);
        debug_assert!(delta >= 0.);
        delta
    }

    #[allow(clippy::cast_precision_loss)]
    fn process_mix_avg(source_data: &[SourceData]) -> f64 {
        if source_data.is_empty() {
            return 0.;
        }
        source_data.iter().fold(0., |acc, data| acc + data.value) / source_data.len() as f64
    }

    fn process_mix_sum(source_data: &[SourceData]) -> f64 {
        source_data.iter().fold(0., |acc, data| acc + data.value)
    }

    fn process_mix_weighted_avg(source_data: &[SourceData]) -> f64 {
        if source_data.is_empty() {
            return 0.;
        }
        source_data
            .iter()
            .fold(
                SourceData {
                    value: 0.,
                    weight: 0.,
                },
                |mut acc, data| {
                    let total_weight = acc.weight + data.weight;
                    acc.value = (acc.value * acc.weight + data.value * data.weight) / total_weight;
                    acc.weight = total_weight;
                    acc
                },
            )
            .value
    }

    fn process_scale_offset(
        metric: CustomSensorMetric,
        scale: Scale,
        offset: f64,
        source_data: &[SourceData],
    ) -> f64 {
        if source_data.is_empty() {
            return 0.;
        }
        Self::readable_temp(metric, source_data[0].value * scale.get() + offset)
    }

    /// An unreadable or malformed file, or a read that has not landed, holds the last good
    /// value for `MISSING_STATUS_THRESHOLD` consecutive failures, then emits the metric's
    /// failsafe: a fan curve rides out a writer caught mid-truncate, or a slow read, but still
    /// reacts to a genuinely lost source. Live-tick path only; backfill reads
    /// `check_file_value` directly so it does not interact with the failsafing-state set.
    fn process_file_current(&self, id: &CustomSensorId, metric: CustomSensorMetric) -> f64 {
        let fresh = self
            .file_read_state
            .borrow_mut()
            .get_mut(id)
            .and_then(|state| state.fresh.take());
        debug_assert!(fresh.is_none_or(f64::is_finite));
        let value = match fresh {
            Some(raw) => {
                let value = self.emit_real(id, metric, raw);
                // Held as reported, so a held value equals the one it stands in for.
                self.record_file_read_success(id, value);
                value
            }
            None => match self.tolerate_file_read_failure(id) {
                Some(value) => value,
                None => self.emit_failsafe(id, metric, "file unreadable"),
            },
        };
        debug_assert!(value.is_finite());
        value
    }

    fn record_file_read_success(&self, id: &CustomSensorId, value: f64) {
        let mut states = self.file_read_state.borrow_mut();
        let state = file_read_state_of(&mut states, id);
        state.consecutive_failures = 0;
        state.last_good_value = Some(value);
    }

    fn tolerate_file_read_failure(&self, id: &CustomSensorId) -> Option<f64> {
        let mut states = self.file_read_state.borrow_mut();
        let state = file_read_state_of(&mut states, id);
        state.consecutive_failures = state.consecutive_failures.saturating_add(1);
        if usize::from(state.consecutive_failures) > MISSING_STATUS_THRESHOLD {
            return None;
        }
        state.last_good_value
    }

    /// Holds a checked File value as the sensor's last good one, so it reports before its first
    /// read pass lands.
    fn seed_file_read(&self, id: &CustomSensorId, metric: CustomSensorMetric, raw: f64) {
        debug_assert!(raw.is_finite());
        debug_assert!(raw >= 0.);
        let state = FileReadState {
            last_good_value: Self::reported_value(metric, raw),
            ..Default::default()
        };
        debug_assert!(state.last_good_value.is_some());
        self.file_read_state.borrow_mut().insert(id.clone(), state);
    }

    /// Called wherever the sensor set changes, beside `reconstruct_relationships`.
    fn refresh_file_sources(&self) {
        let sources: Rc<[FileSource]> = self
            .sensors
            .borrow()
            .iter()
            .filter_map(|sensor| match &sensor.kind {
                CustomSensorKind::File { file_path } => Some(FileSource {
                    id: sensor.id.clone(),
                    metric: sensor.metric,
                    path: file_path.clone(),
                }),
                _ => None,
            })
            .collect();
        debug_assert!(sources.len() <= self.sensors.borrow().len());
        debug_assert!(sources
            .iter()
            .enumerate()
            .all(|(i, source)| sources[..i].iter().all(|other| other.id != source.id)));
        *self.file_sources.borrow_mut() = sources;
    }

    /// Skipped while the previous pass is still in flight: another read queued behind a file
    /// that has not answered is a read nobody waits for. A skipped pass leaves nothing fresh,
    /// which the snapshot counts as a failure.
    async fn read_file_sources(&self) {
        if self.file_pass_in_flight.replace(true) {
            return;
        }
        let _in_flight = FilePassGuard(&self.file_pass_in_flight);
        debug_assert!(self.file_pass_in_flight.get());
        let sources = Rc::clone(&self.file_sources.borrow());
        if sources.is_empty() {
            return;
        }
        // One shared worker serializes the reads anyway, so a join queues them all at once for
        // one allocation where a scope costs about nine.
        let pass_sources = &sources;
        let pass = join_all(pass_sources.iter().map(|source| async move {
            debug_assert!(self.file_pass_in_flight.get());
            let read = self.io.read_value(&source.path).await;
            let value = Self::parse_file_value(source.metric, read);
            self.store_file_read(pass_sources, &source.id, value);
        }));
        tokio::select! {
            () = self.abort_token.cancelled() => {}
            _ = pass => self.announce_file_io_health(&sources),
        }
    }

    /// The worker leaves the announcement to us, as only we can name the File sensors it
    /// reads.
    fn announce_file_io_health(&self, sources: &[FileSource]) {
        let timeouts = match self.io.health() {
            DeviceHealth::Unreachable {
                consecutive_timeouts,
            } => Some(consecutive_timeouts),
            DeviceHealth::Healthy | DeviceHealth::Degraded { .. } => None,
        };
        let unreachable = timeouts.is_some();
        if self.file_io_unreachable.replace(unreachable) == unreachable {
            return;
        }
        debug_assert!(sources.is_empty().not());
        let sensors = sources
            .iter()
            .map(|source| self.sensor_log_name(&source.id))
            .collect::<Vec<_>>()
            .join(", ");
        match timeouts {
            Some(timeouts) => warn!(
                "Custom Sensor File reads stopped answering after {timeouts} timed out requests. \
                 Failing safe until a read succeeds: {sensors}. Retrying every {} seconds.",
                UNREACHABLE_PROBE_INTERVAL.as_secs()
            ),
            None => info!("Custom Sensor File reads are answering again: {sensors}"),
        }
    }

    /// Leaves a landed read for the next snapshot, unless the sensors changed since its pass
    /// began: the read may then be of a file the sensor no longer names, or of a sensor that is
    /// gone.
    fn store_file_read(
        &self,
        pass_sources: &Rc<[FileSource]>,
        id: &CustomSensorId,
        read: Result<f64>,
    ) {
        debug_assert!(pass_sources.iter().any(|source| &source.id == id));
        if Rc::ptr_eq(pass_sources, &self.file_sources.borrow()).not() {
            return;
        }
        let fresh = read.ok();
        debug_assert!(fresh.is_none_or(f64::is_finite));
        let mut states = self.file_read_state.borrow_mut();
        // Looked up before inserting, so the id is cloned once per sensor rather than per read.
        if let Some(state) = states.get_mut(id) {
            state.fresh = fresh;
            return;
        }
        let state = FileReadState {
            fresh,
            ..Default::default()
        };
        states.insert(id.clone(), state);
    }

    /// The File worker serves every File sensor's tick read, so a new file that blocks (a FIFO
    /// with no writer) would fail them all; on the check worker it costs only the request. A
    /// check that gets no answer retires the worker, parked in the kernel, for a fresh one.
    async fn check_file_value(&self, metric: CustomSensorMetric, file_path: &Path) -> Result<f64> {
        let io = self.check_io()?;
        let read = io.read_value(file_path).await;
        if read.as_ref().is_err_and(device_io::is_unanswered) {
            self.retire_check_worker(&io);
        }
        Self::parse_file_value(metric, read)
    }

    /// Inline when File reads are, as in tests.
    ///
    /// # Errors
    ///
    /// While `CHECK_WORKERS_MAX` retired workers are still parked, or when the OS refuses the
    /// thread. A check never falls back to reading on the main thread.
    fn check_io(&self) -> Result<DeviceIo> {
        if matches!(self.io, DeviceIo::Inline(_)) {
            return Ok(DeviceIo::default());
        }
        let mut worker = self.check_worker.borrow_mut();
        if let Some(io) = worker.as_ref() {
            return Ok(io.clone());
        }
        let parked = self.parked_check_workers();
        if parked >= CHECK_WORKERS_MAX {
            return Err(CCError::UserError {
                msg: format!(
                    "File checks are paused: {parked} earlier checks are still waiting on files \
                     that have not answered. Checks resume as those reads return."
                ),
            }
            .into());
        }
        let io =
            (self.start_check_worker)("custom-sensor-check", reply_timeout_for(self.poll_rate))?;
        *worker = Some(io.clone());
        Ok(io)
    }

    fn parked_check_workers(&self) -> usize {
        let mut retired = self.retired_check_workers.borrow_mut();
        retired.retain(WorkerLiveness::is_running);
        debug_assert!(retired.len() <= CHECK_WORKERS_MAX);
        retired.len()
    }

    /// Checks that stalled together on one worker retire it once, so the next check starts
    /// one worker, not one per stall.
    fn retire_check_worker(&self, stalled: &DeviceIo) {
        let mut worker = self.check_worker.borrow_mut();
        let is_current = match (worker.as_ref(), stalled) {
            (Some(DeviceIo::Threaded(current)), DeviceIo::Threaded(stalled)) => {
                Rc::ptr_eq(current, stalled)
            }
            _ => false,
        };
        if is_current.not() {
            return;
        }
        *worker = None;
        if let Some(liveness) = stalled.liveness() {
            let mut retired = self.retired_check_workers.borrow_mut();
            // A worker starts only below the cap, and each one is retired at most once.
            debug_assert!(retired.len() < CHECK_WORKERS_MAX);
            retired.push(liveness);
        }
    }

    #[cfg(test)]
    async fn read_file_value(
        io: &DeviceIo,
        metric: CustomSensorMetric,
        file_path: &Path,
    ) -> Result<f64> {
        Self::parse_file_value(metric, io.read_value(file_path).await)
    }

    fn parse_file_value(
        metric: CustomSensorMetric,
        read: Result<cc_fs::SysfsValue>,
    ) -> Result<f64> {
        read.map_err(Self::verify_file_readable)
            .and_then(Self::verify_file_size)
            .and_then(Self::verify_i64)
            .and_then(|raw| Self::convert_file_value(metric, raw))
    }

    /// The user names the file, so a path that cannot be opened is theirs to fix. Other
    /// failures, such as a read that gets no answer, stay internal.
    fn verify_file_readable(err: Error) -> Error {
        use std::io::ErrorKind;
        for cause in err.chain() {
            let Some(io_err) = cause.downcast_ref::<std::io::Error>() else {
                continue;
            };
            let msg = match io_err.kind() {
                ErrorKind::NotFound => "File not found".to_string(),
                // A NUL in the path is InvalidInput.
                ErrorKind::PermissionDenied
                | ErrorKind::InvalidInput
                | ErrorKind::InvalidFilename
                | ErrorKind::NotADirectory
                | ErrorKind::IsADirectory => format!("File cannot be read: {io_err}"),
                _ => continue,
            };
            return CCError::UserError { msg }.into();
        }
        err
    }

    fn verify_file_size(value: cc_fs::SysfsValue) -> Result<cc_fs::SysfsValue> {
        // A file beyond the read buffer reports the buffer length here, not its true
        // size. Same error class; the limit is far below the buffer.
        if value.len() > MAX_CUSTOM_SENSOR_FILE_SIZE_BYTES {
            Err(CCError::UserError {
                msg: format!(
                    "File size too large: {:?} bytes. Max allowed: {:?} bytes",
                    value.len(),
                    MAX_CUSTOM_SENSOR_FILE_SIZE_BYTES
                ),
            }
            .into())
        } else {
            Ok(value)
        }
    }

    // Bypasses SysfsValue::parse's full-buffer truncation guard; that is safe only
    // because verify_file_size (15 byte limit, far below the 64 byte read buffer) runs
    // first in the chain. Keep that ordering.
    #[allow(clippy::needless_pass_by_value)]
    fn verify_i64(value: cc_fs::SysfsValue) -> Result<i64> {
        let user_error = |msg: String| CCError::UserError { msg }.into();
        value
            .trimmed_str()
            .map_err(|err| user_error(format!("{err}")))
            .and_then(|content| {
                content
                    .parse::<i64>()
                    .map_err(|err| user_error(format!("{err}")))
            })
    }

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    fn convert_file_value(metric: CustomSensorMetric, raw: i64) -> Result<f64> {
        let (raw_max, description) = match metric {
            CustomSensorMetric::Temp => (FILE_MILLIDEGREES_MAX, "temperature"),
            CustomSensorMetric::Duty => (FILE_PWM_MAX, "pwm value"),
            CustomSensorMetric::RPM => (FILE_RPM_MAX, "rpm value"),
            CustomSensorMetric::Freq => (FILE_HERTZ_MAX, "frequency in hertz"),
            CustomSensorMetric::Watts => (MICROWATTS_MAX, "power in microwatts"),
        };
        if (0..=raw_max).contains(&raw).not() {
            return Err(CCError::UserError {
                msg: format!("File does not contain a reasonable {description}: {raw}"),
            }
            .into());
        }
        // The range check keeps every cast below exact.
        let value = match metric {
            CustomSensorMetric::Temp => raw as f64 / MILLIDEGREES_PER_DEGREE,
            CustomSensorMetric::Duty => pwm_value_to_duty(raw as u8),
            CustomSensorMetric::RPM => raw as f64,
            CustomSensorMetric::Freq => raw as f64 / HERTZ_PER_MEGAHERTZ,
            CustomSensorMetric::Watts => raw as f64 / MICROWATTS_PER_WATT,
        };
        debug_assert!(value >= 0.);
        Ok(value)
    }

    fn remove_status_history_for_sensor(&self, sensor_id: &str) {
        self.custom_sensor_device
            .as_ref()
            .unwrap()
            .borrow_mut()
            .remove_status_name(sensor_id);
    }

    /// Keeps the hierarchy one level deep, so relationships cannot be cyclic.
    fn verify_sensor_relationships(&self, custom_sensor: &CustomSensor) -> Result<()> {
        // `children` is not necessarily filled at this point, so the sources are checked
        // directly.
        for source in custom_sensor.sources() {
            if source.device_uid != self.device_uid {
                continue;
            }
            if source.name == custom_sensor.id {
                return Err(CCError::UserError {
                    msg: format!(
                        "Custom Sensor \"{}\" cannot have itself as a child",
                        self.sensor_label(&custom_sensor.id)
                    ),
                }
                .into());
            }
            self.verify_child_shares_metric(custom_sensor, &source.name)?;
            for (child_id, parents) in self.relationships.borrow().iter() {
                if &custom_sensor.id == child_id {
                    return Err(CCError::UserError {
                        msg: format!(
                            "The Custom Sensor \"{}\" is already a child of {} and cannot \
                            become a parent",
                            self.sensor_label(&custom_sensor.id),
                            self.quoted_sensor_labels(parents)
                        ),
                    }
                    .into());
                }
                if parents.contains(&source.name) {
                    return Err(CCError::UserError {
                        msg: format!(
                            "Child Custom Sensor \"{}\" is already a parent and cannot be \
                            a child of this Custom Sensor \"{}\"",
                            self.sensor_label(&source.name),
                            self.sensor_label(&custom_sensor.id)
                        ),
                    }
                    .into());
                }
            }
        }
        Ok(())
    }

    /// A parent reads its child's value as its own metric, so the two must share it. A child
    /// that does not exist is left to the source lookup, which reports it as missing.
    fn verify_child_shares_metric(&self, parent: &CustomSensor, child_id: &str) -> Result<()> {
        let sensors = self.sensors.borrow();
        let Some(child) = sensors.iter().find(|sensor| sensor.id == child_id) else {
            return Ok(());
        };
        if child.metric != parent.metric {
            return Err(CCError::UserError {
                msg: format!(
                    "Child Custom Sensor \"{}\" is a {} sensor and cannot be a source of \
                    the {} Custom Sensor \"{}\"",
                    self.sensor_label(child_id),
                    child.metric,
                    parent.metric,
                    self.sensor_label(&parent.id)
                ),
            }
            .into());
        }
        Ok(())
    }

    /// The metric decides whether a sensor is a temp or a channel of the device, under the
    /// same id. Changing it would orphan everything that refers to the sensor, so an
    /// update must keep it. An unknown sensor is left to the update itself to report.
    fn verify_metric_is_unchanged(&self, custom_sensor: &CustomSensor) -> Result<()> {
        let sensors = self.sensors.borrow();
        let Some(existing) = sensors.iter().find(|sensor| sensor.id == custom_sensor.id) else {
            return Ok(());
        };
        if existing.metric != custom_sensor.metric {
            return Err(CCError::UserError {
                msg: format!(
                    "The metric of a Custom Sensor cannot be changed: \"{}\" is a {} sensor",
                    self.sensor_label(&existing.id),
                    existing.metric
                ),
            }
            .into());
        }
        Ok(())
    }

    fn verify_sensor_id_is_new(&self, sensor_id: &str) -> Result<()> {
        let id_is_taken = self
            .sensors
            .borrow()
            .iter()
            .any(|sensor| sensor.id == sensor_id);
        if id_is_taken {
            return Err(CCError::UserError {
                msg: "Custom Sensor already exists. Use the update operation to update it."
                    .to_string(),
            }
            .into());
        }
        Ok(())
    }

    fn reconstruct_relationships(&self) {
        self.relationships.borrow_mut().clear();
        for sensor in self.sensors.borrow_mut().iter_mut() {
            sensor.children.clear();
            sensor.parents.clear();
            // Collected first so the borrow of the sources is released before
            // `sensor.children` is mutated.
            let child_ids: Vec<ChildId> = sensor
                .sources()
                .iter()
                .filter(|data| data.device_uid == self.device_uid)
                .map(|data| data.name.clone())
                .collect();
            for child_id in child_ids {
                sensor.children.push(child_id.clone());
                self.relationships
                    .borrow_mut()
                    .entry(child_id)
                    .or_default()
                    .push(sensor.id.clone());
            }
        }
        for (child_id, parents) in self.relationships.borrow().iter() {
            if let Some(child_sensor) = self
                .sensors
                .borrow_mut()
                .iter_mut()
                .find(|s| &s.id == child_id)
            {
                child_sensor.parents.extend(parents.iter().cloned());
            } else {
                error!(
                    "Custom Sensor Child: {} not found!",
                    self.sensor_log_name(child_id)
                );
            }
        }
    }

    /// `true` on the first entry, when the caller should warn. The reason is fixed at entry
    /// so the reported reason always matches the logged transition.
    fn note_failsafing_sensor(&self, sensor_id: &str, reason: &str) -> bool {
        let mut failsafing = self.failsafing_sensors.borrow_mut();
        if failsafing.contains_key(sensor_id) {
            return false;
        }
        failsafing.insert(sensor_id.to_string(), reason.to_string());
        true
    }

    fn clear_failsafing_sensor(&self, sensor_id: &str) -> bool {
        self.failsafing_sensors
            .borrow_mut()
            .remove(sensor_id)
            .is_some()
    }

    /// A source's device as the driver names it: live devices first, then the config
    /// `devices` list, which retains devices no longer detected.
    fn source_device_name(&self, source: &SensorSource) -> Option<String> {
        if let Some(device) = self.all_devices.get(&source.device_uid) {
            return Some(device.borrow().name.clone());
        }
        self.config.device_name(&source.device_uid)
    }

    /// A source in the user's names, as the UI composes them: `Device | Channel`, or the
    /// channel alone when nothing names the device. For text shown to the user.
    fn source_label(&self, source: &SensorSource) -> String {
        let raw_device_name = self
            .source_device_name(source)
            .or_else(|| self.overrides.known_device_name(&source.device_uid));
        match raw_device_name {
            Some(raw_device_name) => self.overrides.resolve_device_channel(
                &source.device_uid,
                &raw_device_name,
                &source.name,
            ),
            None => self
                .overrides
                .resolve_channel_label(&source.device_uid, &source.name, None),
        }
    }

    /// A source for a log line, which keeps the names the config file uses:
    /// `Device (raw) | Channel (raw)`.
    fn source_log_name(&self, source: &SensorSource) -> String {
        let Some(raw_device_name) = self.source_device_name(source) else {
            return self
                .overrides
                .log_device_channel(&source.device_uid, &source.name);
        };
        format!(
            "{} | {}",
            self.overrides
                .log_device_name(&source.device_uid, &raw_device_name),
            self.overrides
                .log_channel_name(&source.device_uid, &source.name)
        )
    }

    /// A sensor in the name the user gave it, for text shown to them. Its id until they
    /// name it.
    fn sensor_label(&self, sensor_id: &str) -> String {
        self.overrides
            .resolve_channel_label(&self.device_uid, sensor_id, None)
    }

    /// A sensor for a log line, which keeps the id the config file uses: `Label (id)`.
    fn sensor_log_name(&self, sensor_id: &str) -> String {
        self.overrides.log_channel_name(&self.device_uid, sensor_id)
    }

    fn quoted_sensor_labels(&self, sensor_ids: &[ParentId]) -> String {
        sensor_ids
            .iter()
            .map(|sensor_id| format!("\"{}\"", self.sensor_label(sensor_id)))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// What a sensor reports when its source is lost: a critical temperature, so a fan curve
    /// reacts, and zero for every other metric, as the repositories report a lost channel.
    fn failsafe_value(metric: CustomSensorMetric) -> f64 {
        match metric {
            CustomSensorMetric::Temp => MISSING_TEMP_FAILSAFE,
            CustomSensorMetric::Duty => MISSING_DUTY_FAILSAFE,
            CustomSensorMetric::RPM => f64::from(MISSING_RPM_FAILSAFE),
            CustomSensorMetric::Freq => f64::from(MISSING_FREQ_FAILSAFE),
            CustomSensorMetric::Watts => MISSING_WATTS_FAILSAFE,
        }
    }

    /// Bounded to what the status can carry. `None` when the computation left the numbers.
    fn reported_value(metric: CustomSensorMetric, raw: f64) -> Option<f64> {
        if raw.is_finite().not() {
            return None;
        }
        let value = match metric {
            CustomSensorMetric::Temp => raw,
            CustomSensorMetric::Duty => raw.clamp(0., 100.),
            CustomSensorMetric::RPM | CustomSensorMetric::Freq => {
                raw.round().clamp(0., f64::from(u32::MAX))
            }
            CustomSensorMetric::Watts => raw.max(0.),
        };
        debug_assert!(value.is_finite());
        Some(value)
    }

    fn write_value(writer: &mut StatusWriter<'_>, sensor_value: &SensorValue) {
        let SensorValue { id, metric, value } = sensor_value;
        debug_assert!(value.is_finite());
        if metric.is_temp() {
            writer.temp(id, *value);
        } else {
            writer.channel(id, Self::channel_sample(*metric, *value));
        }
    }

    /// The reason names the source, for the user by its labels and for the log with its raw
    /// keys. Both are built on entry only: this runs on every tick for as long as the source
    /// stays missing.
    fn emit_source_missing_failsafe(&self, sensor: &CustomSensor, source: &SensorSource) -> f64 {
        if self.failsafing_sensors.borrow().contains_key(&sensor.id) {
            return Self::failsafe_value(sensor.metric);
        }
        let reason = format!("source missing: {}", self.source_label(source));
        let log_reason = format!("source missing: {}", self.source_log_name(source));
        self.emit_failsafe_logged(&sensor.id, sensor.metric, &reason, &log_reason)
    }

    fn emit_failsafe(&self, sensor_id: &str, metric: CustomSensorMetric, reason: &str) -> f64 {
        self.emit_failsafe_logged(sensor_id, metric, reason, reason)
    }

    /// As [`Self::emit_failsafe`], for a reason the log words differently than the UI.
    fn emit_failsafe_logged(
        &self,
        sensor_id: &str,
        metric: CustomSensorMetric,
        reason: &str,
        log_reason: &str,
    ) -> f64 {
        let value = Self::failsafe_value(metric);
        if self.note_failsafing_sensor(sensor_id, reason) {
            let unit = if metric.is_temp() { "°C" } else { "" };
            warn!(
                "Custom Sensor {} entering failsafe ({value}{unit}): {log_reason}",
                self.sensor_log_name(sensor_id)
            );
        }
        value
    }

    fn write_tick(&self, timestamp: DateTime<Local>) {
        let Some(device_cell) = self.custom_sensor_device.as_ref() else {
            return;
        };
        // Saturates: past the history length the count no longer limits anything.
        let reading_count = self.reading_count_since_reset.get().saturating_add(1);
        self.reading_count_since_reset.set(reading_count);
        let start_update = Instant::now();
        let sensors = self.sensors.borrow();
        let mut values = self.tick_values.borrow_mut();
        // Children and standalone sensors first, so parents can read child values this tick.
        let not_parents = sensors.iter().filter(|s| s.children.is_empty());
        let parents = sensors.iter().filter(|s| s.children.is_empty().not());
        let mut count = 0;
        for sensor in not_parents.chain(parents) {
            let value = self.process_live_sensor(sensor, &values[..count]);
            Self::refill_value(&mut values, count, sensor, value);
            count += 1;
        }
        values.truncate(count);
        debug_assert_eq!(values.len(), sensors.len());
        drop(sensors);
        let mut device = device_cell.borrow_mut();
        let mut writer = device.write_status(timestamp);
        for value in values.iter() {
            Self::write_value(&mut writer, value);
        }
        drop(device);
        trace!(
            "STATUS SNAPSHOT Time taken for CUSTOM_SENSORS device: {:?}",
            start_update.elapsed()
        );
    }

    /// Cheap to call on every successful tick: `HashMap::remove` returns `None` when the id
    /// is absent. A result that is not a number is no reading, so it failsafes instead.
    fn emit_real(&self, sensor_id: &str, metric: CustomSensorMetric, raw: f64) -> f64 {
        let Some(value) = Self::reported_value(metric, raw) else {
            return self.emit_failsafe(sensor_id, metric, "result is not a number");
        };
        if self.clear_failsafing_sensor(sensor_id) {
            info!(
                "Custom Sensor {} recovered from failsafe",
                self.sensor_log_name(sensor_id)
            );
        }
        value
    }
}

#[async_trait(?Send)]
impl Repository for CustomSensorsRepo {
    fn device_type(&self) -> DeviceType {
        DeviceType::CustomSensors
    }

    fn failsafing(&self) -> Vec<FailsafeRef> {
        let failsafing = self.failsafing_sensors.borrow();
        if failsafing.is_empty() {
            return Vec::new();
        }
        let device_uid = self.get_device_uid();
        let sensors = self.sensors.borrow();
        failsafing
            .iter()
            .map(|(sensor_id, reason)| {
                let is_channel = sensors
                    .iter()
                    .find(|sensor| &sensor.id == sensor_id)
                    .is_some_and(|sensor| sensor.metric.is_temp().not());
                FailsafeRef {
                    device_uid: device_uid.clone(),
                    name: sensor_id.clone(),
                    kind: if is_channel {
                        FailsafeKind::Channel
                    } else {
                        FailsafeKind::Temp
                    },
                    reason: reason.clone(),
                }
            })
            .collect()
    }

    async fn initialize_devices(&mut self) -> Result<()> {
        debug!("Starting Device Initialization");
        let start_initialization = Instant::now();
        let poll_rate = self.poll_rate;
        let custom_sensors = self.config.get_custom_sensors()?;
        let (temp_infos, channel_infos) = Self::sensor_infos(&custom_sensors);
        let custom_sensor_device = Device::new(
            "Custom Sensors".to_string(),
            DeviceType::CustomSensors,
            1,
            None,
            DeviceInfo {
                temps: temp_infos,
                channels: channel_infos,
                temp_min: 0,
                temp_max: 150,
                // One point per 5 C over 0 to 100.
                profile_max_length: 21,
                driver_info: DriverInfo {
                    drv_type: DriverType::CoolerControl,
                    name: Some("CustomSensors".to_string()),
                    version: Some(VERSION.to_string()),
                    locations: Vec::new(),
                },
                ..Default::default()
            },
            None,
            poll_rate,
        );
        self.sensors.borrow_mut().extend(custom_sensors);
        self.device_uid.clone_from(&custom_sensor_device.uid);
        self.reconstruct_relationships();
        self.refresh_file_sources();
        // not allowed to blacklist this device, otherwise things can get strange
        self.custom_sensor_device = Some(Rc::new(RefCell::new(custom_sensor_device)));
        // The first status needs File values too, and no tick has preloaded them yet.
        self.read_file_sources().await;
        self.update_statuses(Local::now())?;
        self.custom_sensor_device
            .as_ref()
            .unwrap()
            .borrow_mut()
            .initialize_status_history_from_latest(poll_rate);
        if log::max_level() == log::LevelFilter::Debug {
            info!(
                "Initialized Custom Sensors Device: {:?}",
                self.custom_sensor_device.as_ref().unwrap().borrow()
            );
        } else {
            info!(
                "Initialized Custom Sensors: {:?}",
                self.sensors
                    .borrow()
                    .iter()
                    .map(|sensor| self.sensor_log_name(&sensor.id))
                    .collect::<Vec<String>>()
            );
        }
        trace!(
            "Time taken to initialize CUSTOM_SENSORS device: {:?}",
            start_initialization.elapsed()
        );
        debug!("CUSTOM_SENSOR Repository initialized");
        Ok(())
    }

    async fn devices(&self) -> DeviceList {
        if let Some(device) = self.custom_sensor_device.as_ref() {
            vec![device.clone()]
        } else {
            Vec::new()
        }
    }

    /// Reads the File sources, the one source this repository reads itself. Every other source
    /// is a device status the other repositories have already updated.
    async fn preload_statuses(self: Rc<Self>) {
        self.read_file_sources().await;
    }

    async fn abort_pending(&self) {
        self.abort_token.cancel();
    }

    /// Zeroing every history makes the held samples stale and the reading count wrong, so both
    /// restart here and the next reseed starts from the first reading after it.
    async fn zero_status_histories(&self, poll_rate: f64) {
        zero_device_status_histories(&self.devices().await, poll_rate);
        self.sample_windows.borrow_mut().clear();
        self.reading_count_since_reset.set(0);
    }

    fn update_statuses(&self, timestamp: DateTime<Local>) -> Result<()> {
        self.write_tick(timestamp);
        Ok(())
    }

    async fn shutdown(&self) -> Result<()> {
        info!("CUSTOM_SENSORS Repository shutdown");
        Ok(())
    }

    async fn apply_setting_reset(&self, _device_uid: &UID, _channel_name: &str) -> Result<()> {
        Ok(())
    }

    async fn apply_setting_manual_control(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings is not supported for CUSTOMER_SENSORS devices".to_string(),
        }
        .into())
    }

    async fn apply_setting_speed_fixed(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _speed_fixed: u8,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings Speed Fixed is not supported for CUSTOMER_SENSORS devices"
                .to_string(),
        }
        .into())
    }
    async fn apply_setting_speed_profile(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _temp_source: &TempSource,
        _speed_profile: &[(f64, u8)],
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings Speed Profile is not supported for CUSTOMER_SENSORS devices"
                .to_string(),
        }
        .into())
    }
    async fn apply_setting_lighting(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _lighting: &LightingSettings,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings Lighting is not supported for CUSTOMER_SENSORS devices"
                .to_string(),
        }
        .into())
    }
    async fn apply_setting_lcd(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _lcd: &LcdSettings,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings LCD is not supported for CUSTOMER_SENSORS devices".to_string(),
        }
        .into())
    }
    async fn apply_setting_pwm_mode(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _pwm_mode: u8,
    ) -> Result<()> {
        Err(CCError::UserError {
            msg: "Applying settings pwm_mode is not supported for CUSTOMER_SENSORS devices"
                .to_string(),
        }
        .into())
    }

    async fn reinitialize_devices(&self) {
        error!("Reinitializing Devices is not supported for this Repository");
    }
}

struct SourceData {
    value: f64,
    weight: f64,
}

#[cfg(test)]
mod tests {
    use crate::api::CCError;
    use crate::cc_fs;
    use crate::config::Config;
    use crate::device::health::FailsafeKind;
    use crate::device::{
        ChannelKind, ChannelStatus, Device, DeviceInfo, DeviceType, Status, TempInfo, TempName,
        TempStatus, UID,
    };
    use crate::overrides::OverridesController;
    use crate::repositories::custom_sensors_repo::{
        CustomSensorsRepo, FileReadState, SampleWindow, SourceData, CHECK_WORKERS_MAX,
        SAMPLE_WINDOW_MAX_SLOTS,
    };
    use crate::repositories::failsafe::{MISSING_STATUS_THRESHOLD, MISSING_TEMP_FAILSAFE};
    #[cfg(feature = "gated-tests")]
    use crate::repositories::hwmon::device_io::DeviceHealth;
    use crate::repositories::hwmon::device_io::{DeviceIo, Request, UNREACHABLE_AFTER_TIMEOUTS};
    use crate::repositories::repository::{DeviceLock, Repository};
    use crate::setting::{
        CustomSensor, CustomSensorKind, CustomSensorMetric, CustomSensorMixFunctionType, Scale,
        SensorSource,
    };
    use chrono::Local;
    use serial_test::serial;
    use std::cell::RefCell;
    use std::collections::{HashMap, VecDeque};
    use std::future::Future;
    use std::ops::Not;
    use std::path::{Path, PathBuf};
    use std::pin::{pin, Pin};
    use std::rc::Rc;
    use std::sync::Arc;
    use std::task::Poll;
    use std::time::Duration;
    use tokio::sync::mpsc;

    fn file_sensor(id: &str, file_path: PathBuf) -> CustomSensor {
        CustomSensor {
            id: id.to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::File { file_path },
            children: Vec::new(),
            parents: Vec::new(),
        }
    }

    fn test_overrides() -> Rc<OverridesController> {
        Rc::new(OverridesController::empty())
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn test_calculate_delta() {
        let source_data = vec![
            SourceData {
                value: 10.0,
                weight: 1.0,
            },
            SourceData {
                value: 5.0,
                weight: 1.0,
            },
            SourceData {
                value: 8.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_delta(&source_data);
        assert_eq!(result, 5.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn test_absolute_value() {
        let source_data = vec![
            SourceData {
                value: 10.0,
                weight: 1.0,
            },
            SourceData {
                value: 5.0,
                weight: 1.0,
            },
            SourceData {
                value: 8.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_delta(&source_data);
        assert_eq!(result.abs(), result);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn test_empty_vector() {
        let source_data = vec![];
        let result = CustomSensorsRepo::process_mix_delta(&source_data);
        assert_eq!(result, 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn test_same_temperatures() {
        let source_data = vec![
            SourceData {
                value: 10.0,
                weight: 1.0,
            },
            SourceData {
                value: 10.0,
                weight: 1.0,
            },
            SourceData {
                value: 10.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_delta(&source_data);
        assert_eq!(result, 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn test_two_elements() {
        let source_data = vec![
            SourceData {
                value: 10.0,
                weight: 1.0,
            },
            SourceData {
                value: 5.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_delta(&source_data);
        assert_eq!(result, 5.0);
    }

    fn values(values: &[f64]) -> Vec<SourceData> {
        values
            .iter()
            .map(|&temp| SourceData {
                value: temp,
                weight: 1.0,
            })
            .collect()
    }

    // The folds must hold outside the old seed range of 0 to 254: every value above
    // the old minimum seed, and every value below the old maximum seed of 0.
    #[test]
    #[allow(clippy::float_cmp)]
    fn mix_min_and_max_hold_outside_the_old_seed_range() {
        let high = values(&[1200.0, 1500.0, 900.0]);
        assert_eq!(CustomSensorsRepo::process_mix_min(&high), 900.0);
        assert_eq!(CustomSensorsRepo::process_mix_max(&high), 1500.0);
        let sub_zero = values(&[-5.0, -3.0, -12.5]);
        assert_eq!(CustomSensorsRepo::process_mix_min(&sub_zero), -12.5);
        assert_eq!(CustomSensorsRepo::process_mix_max(&sub_zero), -3.0);
    }

    // Delta is the spread of the sources alone. The old seeds widened it whenever every
    // source sat above 105 or below 0.
    #[test]
    #[allow(clippy::float_cmp)]
    fn mix_delta_holds_outside_the_old_seed_range() {
        assert_eq!(
            CustomSensorsRepo::process_mix_delta(&values(&[110.0, 112.0])),
            2.0
        );
        assert_eq!(
            CustomSensorsRepo::process_mix_delta(&values(&[-5.0, -3.0])),
            2.0
        );
        assert_eq!(
            CustomSensorsRepo::process_mix_delta(&values(&[1500.0])),
            0.0
        );
    }

    // Bit-identical to the plain offset the sensor applied before the scale existed.
    #[test]
    fn scale_offset_with_identity_scale_matches_the_plain_offset() {
        for temp in [0., 0.1, 33.3, 59.999, 100., 149.9_f64] {
            for offset in [-100., -7., 0., 0.5, 25., 100.] {
                let expected = (temp + offset).clamp(0., 150.);
                let result = CustomSensorsRepo::process_scale_offset(
                    CustomSensorMetric::Temp,
                    Scale::default(),
                    offset,
                    &values(&[temp]),
                );
                assert_eq!(result.to_bits(), expected.to_bits(), "{temp} + {offset}");
            }
        }
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn scale_offset_scales_then_offsets() {
        let apply = |scale: f64, offset: f64, temp: f64| {
            CustomSensorsRepo::process_scale_offset(
                CustomSensorMetric::Temp,
                Scale::try_from(scale).unwrap(),
                offset,
                &values(&[temp]),
            )
        };
        assert_eq!(apply(0.5, 10., 60.), 40.);
        assert_eq!(apply(-1., 100., 60.), 40.);
        assert_eq!(apply(10., 0., 60.), 150.);
        assert_eq!(apply(-1., 0., 60.), 0.);
        assert_eq!(
            CustomSensorsRepo::process_scale_offset(
                CustomSensorMetric::Temp,
                Scale::default(),
                5.,
                &[]
            ),
            0.
        );
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn mix_sum_adds_the_sources() {
        let weighted = vec![
            SourceData {
                value: 20.5,
                weight: 3.0,
            },
            SourceData {
                value: 30.0,
                weight: 1.0,
            },
        ];
        assert_eq!(CustomSensorsRepo::process_mix_sum(&weighted), 50.5);
        assert_eq!(CustomSensorsRepo::process_mix_sum(&[]), 0.0);

        let sum = |temps: &[f64]| {
            CustomSensorsRepo::process_mix(
                CustomSensorMetric::Temp,
                &CustomSensorMixFunctionType::Sum,
                &values(temps),
            )
        };
        assert_eq!(sum(&[20.5, 30.0]), 50.5);
        assert_eq!(sum(&[90.0, 80.0]), 150.0);
        assert_eq!(sum(&[-5.0, 2.0]), 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn mix_folds_return_zero_without_data() {
        assert_eq!(CustomSensorsRepo::process_mix_min(&[]), 0.0);
        assert_eq!(CustomSensorsRepo::process_mix_max(&[]), 0.0);
        assert_eq!(CustomSensorsRepo::process_mix_delta(&[]), 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_minimum_temperature() {
        let source_data = vec![
            SourceData {
                value: 25.0,
                weight: 1.0,
            },
            SourceData {
                value: 20.0,
                weight: 1.0,
            },
            SourceData {
                value: 30.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_min(&source_data);
        assert_eq!(result, 20.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_zero_when_all_temperatures_are_zero() {
        let source_data = vec![
            SourceData {
                value: 0.0,
                weight: 1.0,
            },
            SourceData {
                value: 0.0,
                weight: 1.0,
            },
            SourceData {
                value: 0.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_min(&source_data);
        assert_eq!(result, 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_single_temperature_when_only_one_temperature() {
        let source_data = vec![SourceData {
            value: 25.0,
            weight: 1.0,
        }];
        let result = CustomSensorsRepo::process_mix_min(&source_data);
        assert_eq!(result, 25.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_minimum_temperature_with_multiple_same_temperatures() {
        let source_data = vec![
            SourceData {
                value: 25.0,
                weight: 1.0,
            },
            SourceData {
                value: 20.0,
                weight: 1.0,
            },
            SourceData {
                value: 20.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_min(&source_data);
        assert_eq!(result, 20.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_max_temp_from_positive_values() {
        let source_data = vec![
            SourceData {
                value: 25.0,
                weight: 1.0,
            },
            SourceData {
                value: 30.0,
                weight: 1.0,
            },
            SourceData {
                value: 28.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_max(&source_data);
        assert_eq!(result, 30.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_0_when_all_temps_are_0() {
        let source_data = vec![
            SourceData {
                value: 0.0,
                weight: 1.0,
            },
            SourceData {
                value: 0.0,
                weight: 1.0,
            },
            SourceData {
                value: 0.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_max(&source_data);
        assert_eq!(result, 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_max_temp_when_all_temps_are_same() {
        let source_data = vec![
            SourceData {
                value: 25.0,
                weight: 1.0,
            },
            SourceData {
                value: 25.0,
                weight: 1.0,
            },
            SourceData {
                value: 25.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_max(&source_data);
        assert_eq!(result, 25.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_0_when_vector_is_empty() {
        let source_data: Vec<SourceData> = vec![];
        let result = CustomSensorsRepo::process_mix_max(&source_data);
        assert_eq!(result, 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_max_temp_when_vector_has_one_element() {
        let source_data = vec![SourceData {
            value: 30.0,
            weight: 1.0,
        }];
        let result = CustomSensorsRepo::process_mix_max(&source_data);
        assert_eq!(result, 30.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_max_temp_when_vector_has_two_elements_with_different_temps() {
        let source_data = vec![
            SourceData {
                value: 25.0,
                weight: 1.0,
            },
            SourceData {
                value: 30.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_max(&source_data);
        assert_eq!(result, 30.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn calculates_weighted_average() {
        let source_data = vec![
            SourceData {
                value: 10.0,
                weight: 2.0,
            },
            SourceData {
                value: 20.0,
                weight: 3.0,
            },
            SourceData {
                value: 30.0,
                weight: 4.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_weighted_avg(&source_data);
        assert_eq!(result, 22.222_222_222_222_22);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_correct_weighted_average() {
        let source_data = vec![
            SourceData {
                value: 5.0,
                weight: 1.0,
            },
            SourceData {
                value: 10.0,
                weight: 2.0,
            },
            SourceData {
                value: 15.0,
                weight: 3.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_weighted_avg(&source_data);
        assert_eq!(result, 11.666_666_666_666_666);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_zero_for_empty_list() {
        let source_data = vec![];
        let result = CustomSensorsRepo::process_mix_weighted_avg(&source_data);
        assert_eq!(result, 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn calculates_average_temperature_correctly() {
        let source_data = vec![
            SourceData {
                value: 10.0,
                weight: 1.0,
            },
            SourceData {
                value: 20.0,
                weight: 1.0,
            },
            SourceData {
                value: 30.0,
                weight: 1.0,
            },
        ];
        let result = CustomSensorsRepo::process_mix_avg(&source_data);
        assert_eq!(result, 20.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_zero_for_empty_vector() {
        let source_data = vec![];
        let result = CustomSensorsRepo::process_mix_avg(&source_data);
        assert_eq!(result, 0.0);
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_single_value_for_vector_of_length_one() {
        let source_data = vec![SourceData {
            value: 15.0,
            weight: 1.0,
        }];
        let result = CustomSensorsRepo::process_mix_avg(&source_data);
        assert_eq!(result, 15.0);
    }

    #[test]
    #[serial]
    #[allow(clippy::float_cmp)]
    fn test_file_temp_status_valid() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"30000".to_vec()).await.unwrap();
            let cs_name = "test_sensor1".to_string();
            let repo = repo_with(vec![]).await;
            repo.set_custom_sensor(file_sensor(&cs_name, test_file))
                .await
                .unwrap();

            tick(&repo).await;

            assert_eq!(current_temp_for(&repo, &cs_name), 30.);
        });
    }

    // With nothing held, a failed read emits MISSING_TEMP_FAILSAFE, not 0, so a fan curve
    // reacts to the lost source. The read is planted as the pass would leave it, so no file
    // is involved.
    #[test]
    #[serial]
    fn test_file_temp_status_invalid() {
        cc_fs::test_runtime(async {
            let cs_name = "test_sensor1".to_string();
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            let failed = FileReadState::default();
            repo.file_read_state
                .borrow_mut()
                .insert(cs_name.clone(), failed);

            let temp = repo.process_file_current(&cs_name, CustomSensorMetric::Temp);

            assert!((temp - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
            assert_eq!(
                repo.failsafing_sensors.borrow()[cs_name.as_str()],
                "file unreadable"
            );
        });
    }

    #[test]
    #[serial]
    #[allow(clippy::float_cmp)]
    fn test_file_temp_valid() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"30000".to_vec()).await.unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_ok());
            let temp = temp_result.unwrap();
            assert_eq!(temp, 30.);
        });
    }

    #[test]
    #[serial]
    #[allow(clippy::float_cmp)]
    fn test_file_temp_valid_with_return() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b" 30000\n\r".to_vec())
                .await
                .unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_ok());
            let temp = temp_result.unwrap();
            assert_eq!(temp, 30.);
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn test_file_temp_not_exist() {
        cc_fs::test_runtime(async {
            let test_file = Path::new("/tmp/does_not_exist").to_path_buf();

            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err.to_string().contains("File not found"))
                .unwrap_err());
        });
    }

    /// A path that cannot be opened is the client's mistake: answered 400, not 500.
    #[test]
    #[serial]
    fn unreadable_file_paths_are_user_errors() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let too_long = dir.path().join("x".repeat(300));
            let with_nul = dir.path().join("a\0b");
            for path in [too_long.as_path(), dir.path(), with_nul.as_path()] {
                let result = CustomSensorsRepo::read_file_value(
                    &DeviceIo::default(),
                    CustomSensorMetric::Temp,
                    path,
                )
                .await;
                assert!(
                    matches!(
                        result.unwrap_err().downcast_ref::<CCError>(),
                        Some(CCError::UserError { .. })
                    ),
                    "{}",
                    path.display()
                );
            }
        });
    }

    #[test]
    #[serial]
    fn test_file_temp_invalid_out_of_range_1() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"-1000".to_vec()).await.unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err
                    .to_string()
                    .contains("File does not contain a reasonable temperature"))
                .unwrap_err());
        });
    }

    #[test]
    #[serial]
    fn test_file_temp_invalid_out_of_range_2() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"1000000".to_vec()).await.unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err
                    .to_string()
                    .contains("File does not contain a reasonable temperature"))
                .unwrap_err());
        });
    }

    #[test]
    #[serial]
    fn test_file_temp_invalid_format() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"asdf".to_vec()).await.unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err.to_string().contains("invalid digit"))
                .unwrap_err());
        });
    }

    // A number past 32 bits parses, as power values need it, so a temperature is refused by
    // its range instead of by the parse.
    #[test]
    #[serial]
    fn test_file_temp_invalid_beyond_32_bits() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write_string(&test_file, (i64::from(i32::MAX) + 1).to_string())
                .await
                .unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err
                    .to_string()
                    .contains("File does not contain a reasonable temperature"))
                .unwrap_err());
        });
    }

    #[test]
    #[serial]
    fn test_file_temp_invalid_file_size_too_large() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(
                &test_file,
                b"100000000000000000000000000000000000000000000000000000000000000000000000000"
                    .to_vec(),
            )
            .await
            .unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err.to_string().contains("File size too large"))
                .unwrap_err());
        });
    }

    #[test]
    #[serial]
    fn test_file_temp_invalid_number_format() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"32.5".to_vec()).await.unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err.to_string().contains("invalid digit"))
                .unwrap_err());
        });
    }

    #[test]
    #[serial]
    fn test_file_temp_invalid_empty() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"".to_vec()).await.unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err.to_string().contains("empty string"))
                .unwrap_err());
        });
    }

    #[test]
    #[serial]
    fn test_file_temp_invalid_blank() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b" ".to_vec()).await.unwrap();
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err.to_string().contains("empty string"))
                .unwrap_err());
        });
    }

    #[test]
    #[serial]
    fn test_verify_relationship_no_parents_of_parents() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"80000".to_vec()).await.unwrap();
            let child_sensor = file_sensor("child_sensor", test_file);
            let parent_sensor = mix_sensor(
                "parent_sensor",
                vec![SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "child_sensor".to_string(),
                }],
            );
            let grandparent_sensor = mix_sensor(
                "grandparent_sensor",
                vec![SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "parent_sensor".to_string(),
                }],
            );

            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(parent_sensor)
                .await
                .expect("Failed to set parent sensor");
            let result = repo.set_custom_sensor(grandparent_sensor).await;

            assert!(result.is_err());
            assert!(result
                .map_err(|err| err.to_string().contains("already a parent"))
                .unwrap_err());
        });
    }

    #[test]
    #[serial]
    fn test_verify_relationship_no_children_of_children() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"80000".to_vec()).await.unwrap();
            let mut child_sensor = mix_sensor("child_sensor", vec![]);
            let parent_sensor = mix_sensor(
                "parent_sensor",
                vec![SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "child_sensor".to_string(),
                }],
            );
            let standalone_sensor = file_sensor("standalone_sensor", test_file);

            repo.set_custom_sensor(child_sensor.clone())
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(parent_sensor)
                .await
                .expect("Failed to set parent sensor");
            repo.set_custom_sensor(standalone_sensor)
                .await
                .expect("Failed to set standalone sensor");
            child_sensor
                .sources_mut()
                .expect("mix sensor has sources")
                .push(SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "standalone_sensor".to_string(),
                });
            let result = repo.update_custom_sensor(child_sensor).await;

            // The refusal names the sensor that reads the child, not the child twice.
            let message = result.unwrap_err().to_string();
            assert!(message.contains("cannot become a parent"), "{message}");
            assert!(
                message.contains("a child of \"parent_sensor\""),
                "{message}"
            );
        });
    }

    #[test]
    #[serial]
    fn test_verify_relationship_parent_multiple_children() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"80000".to_vec()).await.unwrap();
            let child_sensor = file_sensor("child_sensor", test_file.clone());
            let second_child_sensor = file_sensor("second_child_sensor", test_file);
            let parent_sensor = mix_sensor(
                "parent_sensor",
                vec![
                    SensorSource {
                        weight: 1,
                        device_uid: repo.device_uid.clone(),
                        name: "child_sensor".to_string(),
                    },
                    SensorSource {
                        weight: 1,
                        device_uid: repo.device_uid.clone(),
                        name: "second_child_sensor".to_string(),
                    },
                ],
            );

            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(second_child_sensor)
                .await
                .expect("Failed to set child sensor");
            let result = repo.set_custom_sensor(parent_sensor).await;

            assert!(result.is_ok());
        });
    }

    #[test]
    #[serial]
    fn delete_rejected_by_one_parent_leaves_the_others_untouched() {
        // The config write never ran, so the in-memory set must still match what is on disk.
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"80000".to_vec()).await.unwrap();
            repo.set_custom_sensor(file_sensor("shared_child", test_file.clone()))
                .await
                .expect("Failed to set shared child");
            repo.set_custom_sensor(file_sensor("other_child", test_file))
                .await
                .expect("Failed to set other child");
            repo.set_custom_sensor(mix_sensor(
                "sparing_parent",
                vec![
                    temp_source(&repo.device_uid.clone(), "shared_child"),
                    temp_source(&repo.device_uid.clone(), "other_child"),
                ],
            ))
            .await
            .expect("Failed to set sparing parent");
            repo.set_custom_sensor(mix_sensor(
                "only_child_parent",
                vec![temp_source(&repo.device_uid.clone(), "shared_child")],
            ))
            .await
            .expect("Failed to set only-child parent");

            let result = repo.delete_custom_sensor("shared_child");

            assert!(
                result.is_err(),
                "the only-child parent must reject the delete"
            );
            let sensors = repo.sensors.borrow();
            let sparing = sensors
                .iter()
                .find(|s| s.id == "sparing_parent")
                .expect("sparing parent still exists");
            assert_eq!(
                sparing.children.len(),
                2,
                "a rejected delete stripped a child from an unrelated parent"
            );
            assert_eq!(
                sparing.sources().len(),
                2,
                "a rejected delete stripped a source from an unrelated parent"
            );
            assert!(sensors.iter().any(|s| s.id == "shared_child"));
        });
    }

    #[test]
    #[serial]
    fn test_verify_relationship_child_multiple_parents() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"80000".to_vec()).await.unwrap();
            let child_sensor = file_sensor("child_sensor", test_file);
            let parent_sensor = mix_sensor(
                "parent_sensor",
                vec![SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "child_sensor".to_string(),
                }],
            );
            let second_parent_sensor = mix_sensor(
                "second_parent_sensor",
                vec![SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "child_sensor".to_string(),
                }],
            );

            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(parent_sensor)
                .await
                .expect("Failed to set parent sensor");
            let result = repo.set_custom_sensor(second_parent_sensor).await;

            assert!(
                result.is_ok(),
                "Failed to set second parent sensor: {}",
                result.unwrap_err()
            );
        });
    }

    #[test]
    #[serial]
    fn test_delete_removes_child_from_parent() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(Rc::clone(&test_config), vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"80000".to_vec()).await.unwrap();
            let child_sensor = file_sensor("child_sensor", test_file.clone());
            let second_child_sensor = file_sensor("second_child_sensor", test_file);
            let parent_sensor = mix_sensor(
                "parent_sensor",
                vec![
                    SensorSource {
                        weight: 1,
                        device_uid: repo.device_uid.clone(),
                        name: "child_sensor".to_string(),
                    },
                    SensorSource {
                        weight: 1,
                        device_uid: repo.device_uid.clone(),
                        name: "second_child_sensor".to_string(),
                    },
                ],
            );

            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(second_child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(parent_sensor)
                .await
                .expect("Failed to set parent sensor");
            let result = repo.delete_custom_sensor("child_sensor");

            assert!(
                result.is_ok(),
                "Failed to delete child sensor: {}",
                result.unwrap_err()
            );
            assert_eq!(
                repo.sensors.borrow().len(),
                2,
                "Unexpected number of sensors left"
            );
            assert!(
                repo.sensors
                    .borrow()
                    .iter()
                    .any(|sensor| sensor.id == "child_sensor")
                    .not(),
                "Child sensor still exists"
            );
            assert!(
                repo.sensors
                    .borrow()
                    .iter()
                    .any(|sensor| sensor.id == "parent_sensor"
                        && sensor
                            .sources()
                            .iter()
                            .any(|s| s.name == "child_sensor")
                            .not()),
                "Parent sensor still has child sensor"
            );
            assert!(
                repo.sensors
                    .borrow()
                    .iter()
                    .any(|sensor| sensor.id == "parent_sensor"
                        && sensor
                            .sources()
                            .iter()
                            .any(|s| s.name == "second_child_sensor")),
                "Parent sensor lost its surviving child's source"
            );
            // A restart loads the config, so it must hold the stripped parent too.
            let saved_sensors = test_config.get_custom_sensors().unwrap();
            let saved_parent = saved_sensors
                .iter()
                .find(|sensor| sensor.id == "parent_sensor")
                .expect("Parent sensor missing from the config");
            let saved_source_names: Vec<&str> = saved_parent
                .sources()
                .iter()
                .map(|s| s.name.as_str())
                .collect();
            assert_eq!(saved_source_names, ["second_child_sensor"]);
        });
    }

    #[test]
    #[serial]
    fn test_delete_cannot_if_only_child() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"80000".to_vec()).await.unwrap();
            let child_sensor = file_sensor("child_sensor", test_file);
            let parent_sensor = mix_sensor(
                "parent_sensor",
                vec![SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "child_sensor".to_string(),
                }],
            );

            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(parent_sensor)
                .await
                .expect("Failed to set parent sensor");
            let result = repo.delete_custom_sensor("child_sensor");

            assert_eq!(
                result.unwrap_err().to_string(),
                "Custom Sensor \"child_sensor\" is the only source of: \
                Custom Sensor \"parent_sensor\""
            );
        });
    }

    #[test]
    #[serial]
    #[allow(clippy::float_cmp)]
    fn test_update_children_first() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"80000".to_vec()).await.unwrap();
            let child_sensor = file_sensor("child_sensor", test_file);
            let parent_sensor = mix_sensor(
                "parent_sensor",
                vec![SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "child_sensor".to_string(),
                }],
            );
            let second_test_file = dir.path().join("second-sensor");
            cc_fs::write(&second_test_file, b"90000".to_vec())
                .await
                .unwrap();
            let second_child_sensor = file_sensor("second_child_sensor", second_test_file);
            let second_parent_sensor = mix_sensor(
                "second_parent_sensor",
                vec![SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "second_child_sensor".to_string(),
                }],
            );

            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(parent_sensor)
                .await
                .expect("Failed to set parent sensor");
            repo.set_custom_sensor(second_child_sensor)
                .await
                .expect("Failed to set second child sensor");
            repo.set_custom_sensor(second_parent_sensor)
                .await
                .expect("Failed to set second parent sensor");
            repo.sensors.borrow_mut().reverse(); // put the parents first, to be sure.
            repo.read_file_sources().await;
            let result = repo.update_statuses(Local::now());

            assert!(result.is_ok());
            let all_status_temps = repo
                .custom_sensor_device
                .unwrap()
                .borrow()
                .latest_status()
                .unwrap()
                .temps;
            assert!(all_status_temps
                .iter()
                .any(|t| &t.name == "child_sensor" && t.temp == 80.0),);
            assert!(all_status_temps
                .iter()
                .any(|t| &t.name == "parent_sensor" && t.temp == 80.0),);
            assert!(all_status_temps
                .iter()
                .any(|t| &t.name == "second_child_sensor" && t.temp == 90.0),);
            assert!(all_status_temps
                .iter()
                .any(|t| &t.name == "second_parent_sensor" && t.temp == 90.0),);
        });
    }

    #[test]
    #[serial]
    #[allow(clippy::float_cmp)]
    fn test_parent_cannot_be_its_own_child() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let mut sensor = mix_sensor("sensor", vec![]);

            repo.set_custom_sensor(sensor.clone())
                .await
                .expect("Failed to set child sensor");
            sensor
                .sources_mut()
                .expect("mix sensor has sources")
                .push(SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    name: "sensor".to_string(),
                });
            let result = repo.update_custom_sensor(sensor).await;

            assert!(result.is_err());
            assert!(result
                .map_err(|err| err.to_string().contains("cannot have itself as a child"))
                .unwrap_err());
        });
    }

    // A backfill before the refusal would leave a second entry for the id in every history
    // slot.
    #[test]
    #[serial]
    fn test_duplicate_id_is_rejected_before_backfill() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");
            repo.set_custom_sensor(mix_sensor("sensor", vec![]))
                .await
                .expect("Failed to set sensor");

            let result = repo.set_custom_sensor(mix_sensor("sensor", vec![])).await;

            assert!(result.is_err());
            assert_eq!(repo.sensors.borrow().len(), 1);
            let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
            assert!(device.history_len() > 0);
            for status in device.history_statuses().iter() {
                let entry_count = status.temps.iter().filter(|t| t.name == "sensor").count();
                assert_eq!(entry_count, 1);
            }
        });
    }

    #[test]
    fn time_average_compute_empty_returns_none() {
        let samples: Vec<f64> = Vec::new();
        assert!(CustomSensorsRepo::compute_time_average(&samples).is_none());
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn time_average_compute_basic_mean() {
        let samples = vec![10.0, 20.0, 30.0, 40.0];
        assert_eq!(
            CustomSensorsRepo::compute_time_average(&samples),
            Some(25.0)
        );
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn time_average_compute_single_sample() {
        let samples = vec![42.0];
        assert_eq!(
            CustomSensorsRepo::compute_time_average(&samples),
            Some(42.0)
        );
    }

    #[test]
    fn time_average_window_sample_count_basic() {
        assert_eq!(CustomSensorsRepo::window_sample_count(10, 1.0), 10);
    }

    // 10 / 0.3 = 33.33, rounded up.
    #[test]
    fn time_average_window_sample_count_ceiling() {
        assert_eq!(CustomSensorsRepo::window_sample_count(10, 0.3), 34);
    }

    #[test]
    fn time_average_window_sample_count_min_one() {
        assert_eq!(CustomSensorsRepo::window_sample_count(1, 10.0), 1);
    }

    #[test]
    fn time_average_window_sample_count_max_window() {
        assert_eq!(CustomSensorsRepo::window_sample_count(300, 1.0), 300);
    }

    // 300 s at the fastest allowed poll rate, 0.5 s, is exactly 600 slots.
    #[test]
    fn time_average_window_sample_count_api_maximum_is_the_ceiling() {
        assert_eq!(
            CustomSensorsRepo::window_sample_count(300, 0.5),
            SAMPLE_WINDOW_MAX_SLOTS
        );
    }

    // A hand-edited config.toml bypasses the API's 1..=300 check; unclamped, a u16 window
    // would allocate ~131k slots per sensor.
    #[test]
    fn time_average_window_sample_count_clamps_beyond_the_api_range() {
        assert_eq!(
            CustomSensorsRepo::window_sample_count(u16::MAX, 0.5),
            SAMPLE_WINDOW_MAX_SLOTS
        );
        assert_eq!(
            CustomSensorsRepo::window_sample_count(3600, 1.0),
            SAMPLE_WINDOW_MAX_SLOTS
        );
    }

    #[test]
    fn ema_compute_empty_returns_none() {
        let samples: Vec<f64> = Vec::new();
        assert!(CustomSensorsRepo::compute_ema(&samples, 8).is_none());
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn ema_compute_single_sample() {
        let samples = vec![42.0];
        assert_eq!(CustomSensorsRepo::compute_ema(&samples, 8), Some(42.0));
    }

    #[test]
    #[allow(clippy::float_cmp)]
    fn ema_compute_constant_input_returns_constant() {
        let samples = vec![50.0; 20];
        assert_eq!(CustomSensorsRepo::compute_ema(&samples, 10), Some(50.0));
    }

    // A single EMA converges toward a bounded input without overshooting it. Catches sign or
    // operand-order flips in the mul_add update.
    #[test]
    fn ema_compute_step_input_converges_below_target() {
        let mut samples = vec![0.0; 50];
        samples.extend(std::iter::repeat_n(100.0, 50));
        let result = CustomSensorsRepo::compute_ema(&samples, 5).unwrap();
        assert!(
            result > 95.0,
            "EMA should converge close to 100, got {result}"
        );
        assert!(
            result < 100.0,
            "single EMA must not overshoot input, got {result}"
        );
    }

    // Period 1 gives alpha = 1: no smoothing.
    #[test]
    #[allow(clippy::float_cmp)]
    fn ema_compute_period_one_is_latest_sample() {
        let samples = vec![10.0, 20.0, 30.0, 40.0];
        assert_eq!(CustomSensorsRepo::compute_ema(&samples, 1), Some(40.0));
    }

    #[test]
    fn ema_compute_is_order_dependent() {
        let ascending = vec![10.0, 20.0, 30.0, 40.0, 50.0];
        let descending: Vec<f64> = ascending.iter().rev().copied().collect();
        let ema_ascending = CustomSensorsRepo::compute_ema(&ascending, 5).unwrap();
        let ema_descending = CustomSensorsRepo::compute_ema(&descending, 5).unwrap();
        assert!(
            (ema_ascending - ema_descending).abs() > 1.0,
            "EMA must be order-dependent: {ema_ascending} vs {ema_descending}"
        );
        // The EMA pulls toward the most recent sample: the highest when ascending.
        assert!(ema_ascending > ema_descending);
    }

    // A repeat must not overwrite the stored reason: the reported reason stays the one from
    // the logged transition.
    #[test]
    #[serial]
    fn note_failsafing_returns_true_only_first_time() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            assert!(repo.note_failsafing_sensor("sensor1", "file unreadable"));
            assert!(repo.note_failsafing_sensor("sensor1", "other reason").not());
            assert!(repo.note_failsafing_sensor("sensor1", "other reason").not());
            assert!(repo.note_failsafing_sensor("sensor2", "file unreadable"));
            let failsafing = repo.failsafing_sensors.borrow();
            assert_eq!(failsafing["sensor1"], "file unreadable");
            assert_eq!(failsafing["sensor2"], "file unreadable");
        });
    }

    #[test]
    #[serial]
    fn clear_failsafing_returns_true_only_when_was_failsafing() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            assert!(repo.clear_failsafing_sensor("sensor1").not());
            repo.note_failsafing_sensor("sensor1", "file unreadable");
            assert!(repo.clear_failsafing_sensor("sensor1"));
            assert!(repo.clear_failsafing_sensor("sensor1").not());
        });
    }

    /// The history is as long as the repo's: zeroed copies of `temps`, with the real values
    /// in the newest entry.
    fn make_mock_source_device(temps: Vec<TempStatus>) -> (UID, DeviceLock) {
        make_mock_source_device_at(temps, 1.0)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn make_mock_source_device_at(temps: Vec<TempStatus>, poll_rate: f64) -> (UID, DeviceLock) {
        let temp_infos: HashMap<TempName, TempInfo> = temps
            .iter()
            .enumerate()
            .map(|(i, t)| {
                (
                    t.name.clone(),
                    TempInfo {
                        label: t.name.clone(),
                        number: (i + 1) as u8,
                    },
                )
            })
            .collect();
        let mut device = Device::new(
            "MockSource".to_string(),
            DeviceType::Hwmon,
            1,
            None,
            DeviceInfo {
                temps: temp_infos,
                temp_min: 0,
                temp_max: 150,
                ..Default::default()
            },
            None,
            poll_rate,
        );
        let uid = device.uid.clone();
        // At 1.0, match the repo's history length so backfill can read every tick.
        device.initialize_status_history_with(
            Status {
                temps,
                ..Default::default()
            },
            poll_rate,
        );
        (uid, Rc::new(RefCell::new(device)))
    }

    /// One poll as the main loop runs it: the File read pass, then the snapshot.
    async fn tick(repo: &CustomSensorsRepo) {
        repo.read_file_sources().await;
        repo.update_statuses(Local::now()).unwrap();
    }

    fn current_temp_for(repo: &CustomSensorsRepo, cs_id: &str) -> f64 {
        let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
        let status = device.latest_status().unwrap();
        status
            .temps
            .iter()
            .find(|t| t.name == cs_id)
            .unwrap_or_else(|| panic!("temp '{cs_id}' not found in current status"))
            .temp
    }

    fn mix_sensor(id: &str, sources: Vec<SensorSource>) -> CustomSensor {
        CustomSensor {
            id: id.to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::Mix {
                mix_function: CustomSensorMixFunctionType::Max,
                sources,
            },
            children: Vec::new(),
            parents: Vec::new(),
        }
    }

    fn temp_source(uid: &str, name: &str) -> SensorSource {
        SensorSource {
            weight: 1,
            device_uid: uid.to_string(),
            name: name.to_string(),
        }
    }

    // The main loop takes one instant for every device; an entry must not carry the moment
    // this repository happened to run.
    #[test]
    #[serial]
    fn update_stamps_the_entry_with_the_tick_timestamp() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            repo.set_custom_sensor(mix_sensor(
                "mix1",
                vec![temp_source("nonexistent_device_uid", "any_temp")],
            ))
            .await
            .unwrap();
            let tick = Local::now() - chrono::TimeDelta::milliseconds(1_234);

            repo.update_statuses(tick).unwrap();

            let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
            assert_eq!(device.latest_timestamp(), Some(tick));
        });
    }

    // The source device is missing rather than its temp: creation refuses a present device
    // that lacks the temp.
    #[test]
    #[serial]
    fn mix_sensor_with_missing_source_emits_failsafe_on_live_tick() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = mix_sensor(
                "mix1",
                vec![temp_source("nonexistent_device_uid", "any_temp")],
            );

            // Backfill skips a missing source device, so the create succeeds.
            repo.set_custom_sensor(sensor).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();

            assert!((current_temp_for(&repo, "mix1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("mix1"));
        });
    }

    /// The values and their ids are kept across ticks, and each sensor's sources are gathered
    /// into a kept buffer. Two ticks warm them.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_warm_tick_allocates_nothing() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![
                TempStatus {
                    name: "cpu".to_string(),
                    temp: 70.0,
                },
                TempStatus {
                    name: "gpu".to_string(),
                    temp: 60.0,
                },
            ]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sources = || {
                vec![
                    temp_source(&source_uid, "cpu"),
                    temp_source(&source_uid, "gpu"),
                ]
            };
            repo.set_custom_sensor(mix_sensor("mix1", sources()))
                .await
                .unwrap();
            repo.set_custom_sensor(mix_sensor("mix2", sources()))
                .await
                .unwrap();
            repo.write_tick(Local::now());
            repo.write_tick(Local::now());
            let tick = Local::now();

            let ((), allocations) = crate::alloc_count::count_allocations(|| repo.write_tick(tick));

            assert_eq!(allocations, 0);
            assert!((current_temp_for(&repo, "mix1") - 70.0).abs() < f64::EPSILON);
            assert!((current_temp_for(&repo, "mix2") - 70.0).abs() < f64::EPSILON);
        });
    }

    /// The first tick pushes onto the handed-over backfill window instead of reseeding one,
    /// so it allocates nothing.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn the_first_tick_after_a_windowed_backfill_allocates_nothing() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            let cs_uid = repo.get_device_uid();
            repo.set_custom_sensor(mix_sensor("mix1", vec![temp_source(&source_uid, "cpu")]))
                .await
                .unwrap();
            for temp in [71.5, 69.2, 75.0, 74.3, 73.1, 72.8] {
                push_source_tick(&source_dev, "cpu", Some(temp));
                repo.update_statuses(Local::now()).unwrap();
            }
            let external = temp_source(&source_uid, "cpu");
            repo.set_custom_sensor(ema_sensor("ema", 4, external))
                .await
                .unwrap();
            repo.set_custom_sensor(time_average_sensor(
                "avg_child",
                4,
                temp_source(&cs_uid, "mix1"),
            ))
            .await
            .unwrap();
            assert_eq!(repo.sample_windows.borrow().len(), 2);
            // A new sensor's first tick also grows the value buffer and adds its stats key;
            // warm, a tick only refills them.
            let cs_device = repo.custom_sensor_device.as_ref().unwrap();
            cs_device.borrow_mut().reset_stats();
            let sensors = repo.sensors.borrow();
            let mut values = repo.tick_values.borrow_mut();
            let not_parents = sensors.iter().filter(|s| s.children.is_empty());
            let parents = sensors.iter().filter(|s| s.children.is_empty().not());
            for (index, sensor) in not_parents.chain(parents).enumerate() {
                CustomSensorsRepo::refill_value(&mut values, index, sensor, 0.0);
            }
            drop(values);
            drop(sensors);
            push_source_tick(&source_dev, "cpu", Some(70.4));
            let tick = Local::now();

            let ((), allocations) = crate::alloc_count::count_allocations(|| repo.write_tick(tick));

            assert_eq!(allocations, 0);
            for id in ["ema", "avg_child"] {
                assert_eq!(repo.sample_windows.borrow()[id].samples.len(), 4, "{id}");
            }
        });
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn tracked_file_reads_copy_no_id() {
        let test_config = Rc::new(Config::init_default_config().unwrap());
        let repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
        let id = "file1".to_string();
        repo.record_file_read_success(&id, 40.0);

        let (held, allocations) = crate::alloc_count::count_allocations(|| {
            repo.record_file_read_success(&id, 41.0);
            repo.tolerate_file_read_failure(&id)
        });

        assert_eq!(allocations, 0);
        assert_eq!(held, Some(41.0));
    }

    #[test]
    #[serial]
    fn mix_sensor_with_all_sources_present_emits_real_value() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![
                TempStatus {
                    name: "cpu".to_string(),
                    temp: 70.0,
                },
                TempStatus {
                    name: "gpu".to_string(),
                    temp: 60.0,
                },
            ]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = mix_sensor(
                "mix1",
                vec![
                    temp_source(&source_uid, "cpu"),
                    temp_source(&source_uid, "gpu"),
                ],
            );

            repo.set_custom_sensor(sensor).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();

            assert!((current_temp_for(&repo, "mix1") - 70.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("mix1").not());
        });
    }

    fn push_source_ticks(source_dev: &DeviceLock, count: usize, cpu: Option<f64>) {
        for _ in 0..count {
            let mut temps = vec![TempStatus {
                name: "gpu".to_string(),
                temp: 60.0,
            }];
            if let Some(temp) = cpu {
                temps.push(TempStatus {
                    name: "cpu".to_string(),
                    temp,
                });
            }
            source_dev.borrow_mut().set_status(Status {
                timestamp: Local::now(),
                temps,
                channels: Vec::new(),
            });
        }
    }

    /// The values a new sensor was backfilled with, oldest first.
    fn backfilled_temps(repo: &CustomSensorsRepo, cs_id: &str) -> Vec<f64> {
        let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
        device
            .history_statuses()
            .iter()
            .map(|status| {
                status
                    .temps
                    .iter()
                    .find(|temp| temp.name == cs_id)
                    .map(|temp| temp.temp)
                    .expect("every entry carries the new sensor")
            })
            .collect()
    }

    #[test]
    #[serial]
    fn backfill_holds_then_failsafes_a_source_that_went_missing() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 40.0,
            }]);
            push_source_ticks(&source_dev, MISSING_STATUS_THRESHOLD + 2, None);
            push_source_ticks(&source_dev, 3, Some(50.0));
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();

            repo.set_custom_sensor(mix_sensor("mix1", vec![temp_source(&source_uid, "cpu")]))
                .await
                .unwrap();

            let values = backfilled_temps(&repo, "mix1");
            let tail = &values[values.len() - (MISSING_STATUS_THRESHOLD + 2 + 3 + 1)..];
            let mut expected = vec![40.0];
            expected.extend([40.0; MISSING_STATUS_THRESHOLD]);
            expected.extend([MISSING_TEMP_FAILSAFE; 2]);
            expected.extend([50.0; 3]);
            assert_eq!(tail, expected.as_slice());
            assert!(repo.failsafing_sensors.borrow().contains_key("mix1").not());
        });
    }

    // Entries from before the source existed have nothing to hold, so they carry the
    // failsafe, as a live tick would.
    #[test]
    #[serial]
    fn backfill_failsafes_entries_before_a_source_first_reported() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "gpu".to_string(),
                temp: 60.0,
            }]);
            push_source_ticks(&source_dev, 5, Some(55.0));
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();

            repo.set_custom_sensor(mix_sensor("mix1", vec![temp_source(&source_uid, "cpu")]))
                .await
                .unwrap();

            let values = backfilled_temps(&repo, "mix1");
            let (before, after) = values.split_at(values.len() - 5);
            assert!(before.iter().all(|temp| *temp == MISSING_TEMP_FAILSAFE));
            assert_eq!(after, [55.0; 5].as_slice());
        });
    }

    // Delta over the one remaining source would silently be 0. The second source uses a
    // non-existent device_uid so backfill skips it rather than refusing a present device with
    // an unknown temp.
    #[test]
    #[serial]
    fn mix_delta_with_one_source_missing_emits_failsafe() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = CustomSensor {
                id: "delta1".to_string(),
                metric: CustomSensorMetric::Temp,
                kind: CustomSensorKind::Mix {
                    mix_function: CustomSensorMixFunctionType::Delta,
                    sources: vec![
                        temp_source(&source_uid, "cpu"),
                        temp_source("nonexistent_device_uid", "anything"),
                    ],
                },
                children: Vec::new(),
                parents: Vec::new(),
            };

            repo.set_custom_sensor(sensor).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();

            assert!(
                (current_temp_for(&repo, "delta1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON
            );
            assert!(repo.failsafing_sensors.borrow().contains_key("delta1"));
        });
    }

    // Offsetting a substituted failsafe would emit 75, not MISSING_TEMP_FAILSAFE: the
    // short-circuit must bypass the arithmetic.
    #[test]
    #[serial]
    fn offset_sensor_with_source_missing_emits_failsafe() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = CustomSensor {
                id: "off1".to_string(),
                metric: CustomSensorMetric::Temp,
                kind: CustomSensorKind::Offset {
                    scale: Scale::default(),
                    offset: -25.,
                    sources: vec![temp_source("nonexistent_device_uid", "any_temp")],
                },
                children: Vec::new(),
                parents: Vec::new(),
            };

            repo.set_custom_sensor(sensor).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();

            assert!((current_temp_for(&repo, "off1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("off1"));
        });
    }

    #[test]
    #[serial]
    fn time_average_with_no_samples_emits_failsafe() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "actual".to_string(),
                temp: 50.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = CustomSensor {
                id: "ta1".to_string(),
                metric: CustomSensorMetric::Temp,
                kind: CustomSensorKind::TimeAverage {
                    time_window_seconds: 5,
                    sources: vec![temp_source(&source_uid, "missing")],
                },
                children: Vec::new(),
                parents: Vec::new(),
            };

            repo.set_custom_sensor(sensor).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();

            assert!((current_temp_for(&repo, "ta1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("ta1"));
        });
    }

    #[test]
    #[serial]
    fn ema_with_no_samples_emits_failsafe() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "actual".to_string(),
                temp: 50.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = CustomSensor {
                id: "ema1".to_string(),
                metric: CustomSensorMetric::Temp,
                kind: CustomSensorKind::ExponentialMovingAvg {
                    time_window_seconds: 5,
                    sources: vec![temp_source(&source_uid, "missing")],
                },
                children: Vec::new(),
                parents: Vec::new(),
            };

            repo.set_custom_sensor(sensor).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();

            assert!((current_temp_for(&repo, "ema1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("ema1"));
        });
    }

    // Injected directly: the set_custom_sensor backfill would debug_assert on the zero
    // window.
    #[test]
    #[serial]
    fn ema_with_window_zero_emits_failsafe() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "actual".to_string(),
                temp: 50.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = CustomSensor {
                id: "ema_bad".to_string(),
                metric: CustomSensorMetric::Temp,
                kind: CustomSensorKind::ExponentialMovingAvg {
                    time_window_seconds: 0,
                    sources: vec![temp_source(&source_uid, "actual")],
                },
                children: Vec::new(),
                parents: Vec::new(),
            };
            repo.sensors.borrow_mut().push(sensor);

            repo.update_statuses(Local::now()).unwrap();

            assert!(
                (current_temp_for(&repo, "ema_bad") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON
            );
            assert!(repo.failsafing_sensors.borrow().contains_key("ema_bad"));
        });
    }

    #[test]
    #[serial]
    fn ema_with_present_source_emits_real_value() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = CustomSensor {
                id: "ema_ok".to_string(),
                metric: CustomSensorMetric::Temp,
                kind: CustomSensorKind::ExponentialMovingAvg {
                    time_window_seconds: 10,
                    sources: vec![temp_source(&source_uid, "cpu")],
                },
                children: Vec::new(),
                parents: Vec::new(),
            };

            repo.set_custom_sensor(sensor).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();

            let temp = current_temp_for(&repo, "ema_ok");
            assert!(
                (temp - MISSING_TEMP_FAILSAFE).abs() > f64::EPSILON,
                "EMA must not failsafe on a present source, got {temp}"
            );
            assert!(
                (0.0..=70.0).contains(&temp),
                "EMA must be bounded by input range, got {temp}"
            );
            assert!(repo
                .failsafing_sensors
                .borrow()
                .contains_key("ema_ok")
                .not());
        });
    }

    // Injected directly: set_custom_sensor's debug_assert on window_seconds >= 1 would panic
    // on 0.
    #[test]
    #[serial]
    fn time_average_with_window_zero_emits_failsafe() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "actual".to_string(),
                temp: 50.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = CustomSensor {
                id: "ta_bad".to_string(),
                metric: CustomSensorMetric::Temp,
                kind: CustomSensorKind::TimeAverage {
                    time_window_seconds: 0,
                    sources: vec![temp_source(&source_uid, "actual")],
                },
                children: Vec::new(),
                parents: Vec::new(),
            };
            repo.sensors.borrow_mut().push(sensor);

            repo.update_statuses(Local::now()).unwrap();

            assert!(
                (current_temp_for(&repo, "ta_bad") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON
            );
            assert!(repo.failsafing_sensors.borrow().contains_key("ta_bad"));
        });
    }

    #[test]
    #[serial]
    fn file_sensor_recovers_from_failsafe() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"45000".to_vec()).await.unwrap();

            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = file_sensor("file1", test_file.clone());
            repo.set_custom_sensor(sensor).await.unwrap();

            tick(&repo).await;
            assert!((current_temp_for(&repo, "file1") - 45.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("file1").not());

            // Inside the tolerance window the last good value is held, rather than
            // commanding a fan curve to 100 C on one unlucky read.
            cc_fs::remove_file(&test_file).await.ok();
            for _ in 0..MISSING_STATUS_THRESHOLD {
                tick(&repo).await;
                assert!((current_temp_for(&repo, "file1") - 45.0).abs() < f64::EPSILON);
                assert!(repo.failsafing_sensors.borrow().contains_key("file1").not());
            }

            // One more failure passes the threshold; the reported reason is the one from the
            // entry transition.
            tick(&repo).await;
            assert!(
                (current_temp_for(&repo, "file1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON
            );
            assert!(repo.failsafing_sensors.borrow().contains_key("file1"));
            let refs = repo.failsafing();
            assert_eq!(refs.len(), 1);
            assert_eq!(refs[0].name, "file1");
            assert_eq!(refs[0].reason, "file unreadable");

            cc_fs::write(&test_file, b"55000".to_vec()).await.unwrap();
            tick(&repo).await;
            assert!((current_temp_for(&repo, "file1") - 55.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("file1").not());
        });
    }

    // The reporter's symptom: their script rewrites the file, so reads land mid-truncate and
    // each one used to command 100 C for a tick.
    #[test]
    #[serial]
    fn file_sensor_holds_last_good_value_on_transient_failure() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"45000".to_vec()).await.unwrap();
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            repo.set_custom_sensor(file_sensor("file1", test_file.clone()))
                .await
                .unwrap();
            tick(&repo).await;

            // A truncated file reads as unparseable, exactly like the mid-write race.
            cc_fs::write(&test_file, Vec::new()).await.unwrap();
            tick(&repo).await;

            assert!((current_temp_for(&repo, "file1") - 45.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("file1").not());
        });
    }

    // A sensor that has never read successfully has nothing to hold. Adding a sensor reads
    // its file, so only a stored sensor can start without a good read.
    #[test]
    #[serial]
    fn file_sensor_failsafes_immediately_when_never_read_successfully() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_config = Rc::new(Config::init_default_config().unwrap());
            test_config
                .set_custom_sensor(file_sensor("file1", dir.path().join("absent")))
                .unwrap();
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();

            repo.initialize_devices().await.unwrap();

            assert!(
                (current_temp_for(&repo, "file1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON
            );
            assert!(repo.failsafing_sensors.borrow().contains_key("file1"));
        });
    }

    #[test]
    #[serial]
    fn stored_file_sensor_reports_its_value_on_startup() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"45000".to_vec()).await.unwrap();
            let test_config = Rc::new(Config::init_default_config().unwrap());
            test_config
                .set_custom_sensor(file_sensor("file1", test_file))
                .unwrap();
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();

            repo.initialize_devices().await.unwrap();

            assert!((current_temp_for(&repo, "file1") - 45.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().is_empty());
        });
    }

    // The window is a run of consecutive failures, not a lifetime budget: a flapping writer
    // must not eventually exhaust it.
    #[test]
    #[serial]
    fn file_sensor_failure_run_resets_after_a_good_read() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"45000".to_vec()).await.unwrap();
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            repo.set_custom_sensor(file_sensor("file1", test_file.clone()))
                .await
                .unwrap();
            tick(&repo).await;

            for _ in 0..MISSING_STATUS_THRESHOLD {
                cc_fs::write(&test_file, Vec::new()).await.unwrap();
                tick(&repo).await;
            }
            cc_fs::write(&test_file, b"55000".to_vec()).await.unwrap();
            tick(&repo).await;
            assert!((current_temp_for(&repo, "file1") - 55.0).abs() < f64::EPSILON);

            // The very next failure is therefore the first of a fresh run, not the ninth.
            cc_fs::write(&test_file, Vec::new()).await.unwrap();
            tick(&repo).await;
            assert!((current_temp_for(&repo, "file1") - 55.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("file1").not());
        });
    }

    #[test]
    #[serial]
    fn delete_custom_sensor_clears_failsafing_state() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"45000".to_vec()).await.unwrap();
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = file_sensor("to_delete", test_file);
            repo.set_custom_sensor(sensor).await.unwrap();
            repo.note_failsafing_sensor("to_delete", "file unreadable");
            assert!(repo.failsafing_sensors.borrow().contains_key("to_delete"));

            repo.delete_custom_sensor("to_delete").unwrap();

            assert!(repo
                .failsafing_sensors
                .borrow()
                .contains_key("to_delete")
                .not());
        });
    }

    #[test]
    #[serial]
    fn update_custom_sensor_clears_failsafing_state() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"45000".to_vec()).await.unwrap();
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = file_sensor("to_update", test_file.clone());
            repo.set_custom_sensor(sensor.clone()).await.unwrap();
            repo.note_failsafing_sensor("to_update", "file unreadable");
            assert!(repo.failsafing_sensors.borrow().contains_key("to_update"));

            repo.update_custom_sensor(sensor).await.unwrap();

            assert!(repo
                .failsafing_sensors
                .borrow()
                .contains_key("to_update")
                .not());
        });
    }

    // Failsafe in backfilled history would draw phantom 100 C spikes on charts at sensor
    // creation. A non-existent device_uid makes backfill skip the source; a present device
    // missing the temp would be refused.
    #[test]
    #[serial]
    fn backfill_with_missing_source_uses_zero_not_failsafe() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            let sensor = mix_sensor(
                "mix_bf",
                vec![temp_source("nonexistent_device_uid", "any_temp")],
            );

            // No update_statuses: the live path is never exercised.
            repo.set_custom_sensor(sensor).await.unwrap();

            let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
            for status in device.history_statuses().iter() {
                let entry = status
                    .temps
                    .iter()
                    .find(|t| t.name == "mix_bf")
                    .expect("mix_bf temp absent from history");
                assert!(
                    entry.temp.abs() < f64::EPSILON,
                    "backfill must emit 0., got {}",
                    entry.temp
                );
            }
            assert!(repo
                .failsafing_sensors
                .borrow()
                .contains_key("mix_bf")
                .not());
        });
    }

    fn time_average_sensor(id: &str, window_seconds: u16, source: SensorSource) -> CustomSensor {
        CustomSensor {
            id: id.to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::TimeAverage {
                time_window_seconds: window_seconds,
                sources: vec![source],
            },
            children: Vec::new(),
            parents: Vec::new(),
        }
    }

    fn ema_sensor(id: &str, window_seconds: u16, source: SensorSource) -> CustomSensor {
        CustomSensor {
            id: id.to_string(),
            metric: CustomSensorMetric::Temp,
            kind: CustomSensorKind::ExponentialMovingAvg {
                time_window_seconds: window_seconds,
                sources: vec![source],
            },
            children: Vec::new(),
            parents: Vec::new(),
        }
    }

    /// `None` publishes a status without the temp (a gap tick).
    fn push_source_tick(source_dev: &DeviceLock, temp_name: &str, temp: Option<f64>) {
        let temps = temp.map_or_else(Vec::new, |t| {
            vec![TempStatus {
                name: temp_name.to_string(),
                temp: t,
            }]
        });
        source_dev.borrow_mut().set_status(Status {
            temps,
            ..Default::default()
        });
    }

    /// The pre-window algorithm, the bit-exact reference the rolling windows must reproduce:
    /// a full newest-first rescan over at most the newest `reading_count` entries. The caller
    /// counts the readings it pushed since init, so the init padding stays out of the window.
    fn reference_windowed(
        device: &DeviceLock,
        temp_name: &str,
        sample_count: usize,
        reading_count: usize,
        is_ema: bool,
    ) -> Option<f64> {
        let device = device.borrow();
        let mut temps: Vec<f64> = device
            .history_statuses()
            .iter()
            .rev()
            .take(sample_count.min(reading_count))
            .filter_map(|status| {
                status
                    .temps
                    .iter()
                    .find(|t| t.name == temp_name)
                    .map(|t| t.temp)
            })
            .collect();
        if is_ema {
            temps.reverse();
            CustomSensorsRepo::compute_ema(&temps, sample_count)
        } else {
            CustomSensorsRepo::compute_time_average(&temps)
        }
    }

    // Poll rate 1.0, so sample_count == window_seconds. Child sources go through a Mix child
    // so the windowed parents read this tick's values; their reference is the Custom Sensors
    // device's own history, whose newest entry is the current tick.
    #[test]
    #[serial]
    fn windowed_output_matches_from_scratch_reference() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            let cs_uid = repo.get_device_uid();
            let windows: [(&str, u16); 3] = [("w1", 1), ("w5", 5), ("w300", 300)];
            for (label, window) in windows {
                repo.set_custom_sensor(time_average_sensor(
                    &format!("avg_{label}"),
                    window,
                    temp_source(&source_uid, "cpu"),
                ))
                .await
                .unwrap();
                repo.set_custom_sensor(ema_sensor(
                    &format!("ema_{label}"),
                    window,
                    temp_source(&source_uid, "cpu"),
                ))
                .await
                .unwrap();
            }
            repo.set_custom_sensor(mix_sensor("mix1", vec![temp_source(&source_uid, "cpu")]))
                .await
                .unwrap();
            repo.set_custom_sensor(time_average_sensor(
                "avg_child",
                4,
                temp_source(&cs_uid, "mix1"),
            ))
            .await
            .unwrap();
            repo.set_custom_sensor(ema_sensor("ema_child", 4, temp_source(&cs_uid, "mix1")))
                .await
                .unwrap();
            let stream = [
                70.0, 71.5, 69.2, 75.0, 74.3, 73.1, 72.8, 70.4, 76.9, 74.2, 68.0, 71.1,
            ];
            for (tick, temp) in stream.into_iter().enumerate() {
                push_source_tick(&source_dev, "cpu", Some(temp));
                repo.update_statuses(Local::now()).unwrap();
                // The init reading plus this and every earlier tick, on both devices.
                let reading_count = tick + 2;
                for (label, window) in windows {
                    let sample_count = usize::from(window);
                    let avg_ref =
                        reference_windowed(&source_dev, "cpu", sample_count, reading_count, false)
                            .unwrap();
                    let ema_ref =
                        reference_windowed(&source_dev, "cpu", sample_count, reading_count, true)
                            .unwrap();
                    assert_eq!(
                        current_temp_for(&repo, &format!("avg_{label}")).to_bits(),
                        avg_ref.to_bits(),
                        "TimeAverage {label} diverged from reference"
                    );
                    assert_eq!(
                        current_temp_for(&repo, &format!("ema_{label}")).to_bits(),
                        ema_ref.to_bits(),
                        "EMA {label} diverged from reference"
                    );
                }
                let cs_device = repo.custom_sensor_device.as_ref().unwrap();
                let child_avg_ref =
                    reference_windowed(cs_device, "mix1", 4, reading_count, false).unwrap();
                let child_ema_ref =
                    reference_windowed(cs_device, "mix1", 4, reading_count, true).unwrap();
                assert_eq!(
                    current_temp_for(&repo, "avg_child").to_bits(),
                    child_avg_ref.to_bits(),
                    "child-source TimeAverage diverged from reference"
                );
                assert_eq!(
                    current_temp_for(&repo, "ema_child").to_bits(),
                    child_ema_ref.to_bits(),
                    "child-source EMA diverged from reference"
                );
            }
        });
    }

    #[test]
    #[serial]
    fn gap_ticks_are_holes_not_sentinels() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            repo.set_custom_sensor(time_average_sensor(
                "avg",
                5,
                temp_source(&source_uid, "cpu"),
            ))
            .await
            .unwrap();
            repo.set_custom_sensor(ema_sensor("ema", 5, temp_source(&source_uid, "cpu")))
                .await
                .unwrap();
            let stream = [
                Some(70.0),
                Some(71.5),
                None,
                Some(75.0),
                None,
                None,
                Some(72.0),
            ];
            for (tick, temp) in stream.into_iter().enumerate() {
                push_source_tick(&source_dev, "cpu", temp);
                repo.update_statuses(Local::now()).unwrap();
                // A gap tick is still an entry the window spans.
                let reading_count = tick + 2;
                let avg_ref =
                    reference_windowed(&source_dev, "cpu", 5, reading_count, false).unwrap();
                let ema_ref =
                    reference_windowed(&source_dev, "cpu", 5, reading_count, true).unwrap();
                assert_eq!(current_temp_for(&repo, "avg").to_bits(), avg_ref.to_bits());
                assert_eq!(current_temp_for(&repo, "ema").to_bits(), ema_ref.to_bits());
            }
            for _ in 0..5 {
                push_source_tick(&source_dev, "cpu", None);
                repo.update_statuses(Local::now()).unwrap();
            }
            for id in ["avg", "ema"] {
                assert!(
                    (current_temp_for(&repo, id) - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON,
                    "{id} must failsafe on an all-gap window"
                );
                assert_eq!(
                    repo.failsafing_sensors.borrow().get(id).map(String::as_str),
                    Some("no source samples available")
                );
            }
        });
    }

    #[test]
    #[serial]
    fn window_change_reseeds_from_history() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            repo.set_custom_sensor(time_average_sensor(
                "avg",
                5,
                temp_source(&source_uid, "cpu"),
            ))
            .await
            .unwrap();
            for temp in [70.0, 72.0, 74.0, 76.0] {
                push_source_tick(&source_dev, "cpu", Some(temp));
                repo.update_statuses(Local::now()).unwrap();
            }
            repo.update_custom_sensor(time_average_sensor(
                "avg",
                3,
                temp_source(&source_uid, "cpu"),
            ))
            .await
            .unwrap();
            assert!(repo.sample_windows.borrow().contains_key("avg").not());
            push_source_tick(&source_dev, "cpu", Some(78.0));
            repo.update_statuses(Local::now()).unwrap();
            // The init reading plus five ticks.
            let avg_ref = reference_windowed(&source_dev, "cpu", 3, 6, false).unwrap();
            assert_eq!(current_temp_for(&repo, "avg").to_bits(), avg_ref.to_bits());
            assert_eq!(
                repo.sample_windows
                    .borrow()
                    .get("avg")
                    .map(|w| w.sample_count),
                Some(3)
            );
        });
    }

    #[test]
    #[serial]
    fn removed_source_device_failsafes_immediately_and_drops_state() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            repo.set_custom_sensor(time_average_sensor(
                "avg",
                5,
                temp_source("nonexistent_device_uid", "any_temp"),
            ))
            .await
            .unwrap();
            // Pre-plant stale state to prove the removal branch drops it.
            repo.sample_windows.borrow_mut().insert(
                "avg".to_string(),
                SampleWindow {
                    samples: VecDeque::from([Some(50.0)]),
                    sample_count: 5,
                },
            );
            repo.update_statuses(Local::now()).unwrap();
            assert!((current_temp_for(&repo, "avg") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
            assert!(repo.sample_windows.borrow().contains_key("avg").not());
            assert!(repo.failsafing_sensors.borrow().contains_key("avg"));
        });
    }

    #[test]
    #[serial]
    fn seed_equals_steady_state() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            repo.set_custom_sensor(ema_sensor("ema", 5, temp_source(&source_uid, "cpu")))
                .await
                .unwrap();
            for temp in [70.0, 71.0, 72.0, 73.0, 74.0, 75.0] {
                push_source_tick(&source_dev, "cpu", Some(temp));
                repo.update_statuses(Local::now()).unwrap();
            }
            repo.sample_windows.borrow_mut().clear();
            push_source_tick(&source_dev, "cpu", Some(69.5));
            repo.update_statuses(Local::now()).unwrap();
            // The init reading plus seven ticks.
            let ema_ref = reference_windowed(&source_dev, "cpu", 5, 8, true).unwrap();
            assert_eq!(current_temp_for(&repo, "ema").to_bits(), ema_ref.to_bits());
        });
    }

    // Wake can zero the histories without a sleep ever being seen, such as a daemon started
    // mid-sleep.
    #[test]
    #[serial]
    fn zeroing_histories_resets_windows_and_reading_count() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            repo.set_custom_sensor(time_average_sensor(
                "avg",
                5,
                temp_source(&source_uid, "cpu"),
            ))
            .await
            .unwrap();
            push_source_tick(&source_dev, "cpu", Some(70.0));
            repo.update_statuses(Local::now()).unwrap();
            assert!(repo.sample_windows.borrow().is_empty().not());
            assert!(repo.reading_count_since_reset.get() > 0);
            repo.zero_status_histories(1.0).await;
            assert!(repo.sample_windows.borrow().is_empty());
            assert_eq!(repo.reading_count_since_reset.get(), 0);
        });
    }

    // At startup every source history is init padding plus one reading; windowed sensors
    // must not average the padding and climb from zero.
    #[test]
    #[serial]
    fn windowed_sensors_start_from_the_first_reading() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "water".to_string(),
                temp: 40.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let source = temp_source(&source_uid, "water");
            test_config
                .set_custom_sensor(ema_sensor("ema", 10, source.clone()))
                .unwrap();
            test_config
                .set_custom_sensor(time_average_sensor("avg", 10, source))
                .unwrap();
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            for tick in 0..12 {
                if tick > 0 {
                    push_source_tick(&source_dev, "water", Some(40.0));
                    repo.update_statuses(Local::now()).unwrap();
                }
                for id in ["ema", "avg"] {
                    let temp = current_temp_for(&repo, id);
                    assert!(
                        (temp - 40.0).abs() < f64::EPSILON,
                        "{id} tick {tick}: {temp}"
                    );
                }
            }
        });
    }

    // Wake zeroes every history, the Custom Sensors device's included, so the reseed after
    // wake must skip that padding too.
    #[test]
    #[serial]
    fn windowed_sensors_restart_from_the_first_reading_after_wake() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "water".to_string(),
                temp: 40.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            let cs_uid = repo.get_device_uid();
            let source = temp_source(&source_uid, "water");
            repo.set_custom_sensor(ema_sensor("ema", 10, source.clone()))
                .await
                .unwrap();
            repo.set_custom_sensor(time_average_sensor("avg", 10, source.clone()))
                .await
                .unwrap();
            repo.set_custom_sensor(mix_sensor("mix1", vec![source]))
                .await
                .unwrap();
            repo.set_custom_sensor(ema_sensor("ema_child", 10, temp_source(&cs_uid, "mix1")))
                .await
                .unwrap();
            for _ in 0..3 {
                push_source_tick(&source_dev, "water", Some(40.0));
                repo.update_statuses(Local::now()).unwrap();
            }

            source_dev
                .borrow_mut()
                .zero_status_history(Local::now(), 1.0);
            repo.zero_status_histories(1.0).await;
            push_source_tick(&source_dev, "water", Some(55.0));
            repo.update_statuses(Local::now()).unwrap();

            for id in ["ema", "avg", "ema_child"] {
                let temp = current_temp_for(&repo, id);
                assert!(
                    (temp - 55.0).abs() < f64::EPSILON,
                    "{id} after wake: {temp}"
                );
            }
            assert!(repo.failsafing_sensors.borrow().is_empty());
        });
    }

    // Over the source's init padding a new windowed sensor shows the same placeholder zero,
    // not the failsafe a window with no readings would give.
    #[test]
    #[serial]
    fn backfill_over_init_padding_is_a_placeholder_zero() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "water".to_string(),
                temp: 40.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();

            repo.set_custom_sensor(ema_sensor("ema", 10, temp_source(&source_uid, "water")))
                .await
                .unwrap();

            let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
            let newest = device.history_len() - 1;
            assert!(newest > 0);
            assert_eq!(device.temp_at(0, "ema"), Some(0.0));
            assert_eq!(device.temp_at(newest - 1, "ema"), Some(0.0));
            assert_eq!(device.temp_at(newest, "ema"), Some(40.0));
        });
    }

    /// A from-scratch rescan of the window ending at `index`: the placeholder zero over init
    /// padding (before `first_reading`), else the TimeAverage or EMA of its readings.
    fn rescan_expected(
        readings: &[Option<f64>],
        first_reading: usize,
        index: usize,
        sample_count: usize,
        is_ema: bool,
    ) -> f64 {
        if index < first_reading {
            return 0.0;
        }
        let start = (index + 1).saturating_sub(sample_count).max(first_reading);
        let samples: Vec<f64> = readings[start..=index].iter().flatten().copied().collect();
        if is_ema {
            CustomSensorsRepo::compute_ema(&samples, sample_count)
        } else {
            CustomSensorsRepo::compute_time_average(&samples)
        }
        .unwrap()
    }

    // The stream's gaps are shorter than the window.
    #[test]
    #[serial]
    fn windowed_backfill_matches_a_rescan_of_each_window() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            let stream = [
                Some(71.5),
                Some(69.2),
                None,
                Some(75.0),
                Some(74.3),
                None,
                None,
                Some(73.1),
                Some(72.8),
                Some(70.4),
                Some(76.9),
                None,
                Some(74.2),
                Some(68.0),
            ];
            for temp in stream {
                push_source_tick(&source_dev, "cpu", temp);
                repo.update_statuses(Local::now()).unwrap();
            }
            let window: u16 = 4;
            let sample_count = usize::from(window);
            let source = temp_source(&source_uid, "cpu");
            repo.set_custom_sensor(time_average_sensor("avg", window, source.clone()))
                .await
                .unwrap();
            repo.set_custom_sensor(ema_sensor("ema", window, source))
                .await
                .unwrap();

            let readings: Vec<Option<f64>> = source_dev
                .borrow()
                .history_statuses()
                .iter()
                .map(|status| {
                    status
                        .temps
                        .iter()
                        .find(|temp| temp.name == "cpu")
                        .map(|temp| temp.temp)
                })
                .collect();
            // The init reading plus the stream.
            let first_reading = readings.len() - (stream.len() + 1);
            for (id, is_ema) in [("avg", false), ("ema", true)] {
                let backfilled = backfilled_temps(&repo, id);
                assert_eq!(backfilled.len(), readings.len());
                for (index, value) in backfilled.iter().enumerate() {
                    let expected =
                        rescan_expected(&readings, first_reading, index, sample_count, is_ema);
                    assert_eq!(value.to_bits(), expected.to_bits(), "{id} at {index}");
                }
            }
        });
    }

    #[test]
    #[serial]
    fn new_windowed_sensor_hands_its_backfill_window_to_the_first_tick() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            let cs_uid = repo.get_device_uid();
            repo.set_custom_sensor(mix_sensor("mix1", vec![temp_source(&source_uid, "cpu")]))
                .await
                .unwrap();
            let stream = [71.5, 69.2, 75.0, 74.3, 73.1, 72.8];
            for temp in stream {
                push_source_tick(&source_dev, "cpu", Some(temp));
                repo.update_statuses(Local::now()).unwrap();
            }
            let window: u16 = 4;
            let sample_count = usize::from(window);
            let external = temp_source(&source_uid, "cpu");
            let child = temp_source(&cs_uid, "mix1");
            repo.set_custom_sensor(time_average_sensor("avg", window, external.clone()))
                .await
                .unwrap();
            repo.set_custom_sensor(ema_sensor("ema", window, external))
                .await
                .unwrap();
            repo.set_custom_sensor(time_average_sensor("avg_child", window, child.clone()))
                .await
                .unwrap();
            repo.set_custom_sensor(ema_sensor("ema_child", window, child))
                .await
                .unwrap();
            for id in ["avg", "ema", "avg_child", "ema_child"] {
                let windows = repo.sample_windows.borrow();
                let held = windows.get(id).expect("the backfill hands its window over");
                assert_eq!(held.sample_count, sample_count);
                assert_eq!(held.samples.len(), sample_count);
            }

            push_source_tick(&source_dev, "cpu", Some(70.4));
            repo.update_statuses(Local::now()).unwrap();
            // The init reading, the stream, and this tick.
            let reading_count = stream.len() + 2;
            let cs_device = repo.custom_sensor_device.as_ref().unwrap();
            let cases = [
                ("avg", &source_dev, "cpu", false),
                ("ema", &source_dev, "cpu", true),
                ("avg_child", cs_device, "mix1", false),
                ("ema_child", cs_device, "mix1", true),
            ];
            for (id, device, name, is_ema) in cases {
                let expected =
                    reference_windowed(device, name, sample_count, reading_count, is_ema).unwrap();
                assert_eq!(
                    current_temp_for(&repo, id).to_bits(),
                    expected.to_bits(),
                    "{id}"
                );
            }
        });
    }

    // A source sized for a 2.0 poll rate has a shorter history than the Custom Sensors
    // device.
    #[test]
    #[serial]
    fn backfill_window_of_a_shorter_source_history_is_not_handed_over() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device_at(
                vec![TempStatus {
                    name: "cpu".to_string(),
                    temp: 70.0,
                }],
                2.0,
            );
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            let cs_len = repo
                .custom_sensor_device
                .as_ref()
                .unwrap()
                .borrow()
                .history_len();
            assert!(source_dev.borrow().history_len() < cs_len);

            repo.set_custom_sensor(ema_sensor("ema", 4, temp_source(&source_uid, "cpu")))
                .await
                .unwrap();

            assert!(repo.sample_windows.borrow().contains_key("ema").not());
            push_source_tick(&source_dev, "cpu", Some(72.0));
            repo.update_statuses(Local::now()).unwrap();
            // The init reading and this tick.
            let expected = reference_windowed(&source_dev, "cpu", 4, 2, true).unwrap();
            assert_eq!(current_temp_for(&repo, "ema").to_bits(), expected.to_bits());
        });
    }

    #[test]
    #[serial]
    fn window_len_never_exceeds_sample_count() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 70.0,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![source_dev.clone()], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            repo.set_custom_sensor(time_average_sensor(
                "avg",
                5,
                temp_source(&source_uid, "cpu"),
            ))
            .await
            .unwrap();
            for tick in 0..15 {
                push_source_tick(&source_dev, "cpu", Some(70.0 + f64::from(tick)));
                repo.update_statuses(Local::now()).unwrap();
                let windows = repo.sample_windows.borrow();
                let window = windows.get("avg").unwrap();
                assert!(window.samples.len() <= window.sample_count);
            }
        });
    }

    /// Its history is as long as the repo's, so a backfill can read every entry.
    fn make_mock_channel_device(type_index: u8, channels: Vec<ChannelStatus>) -> (UID, DeviceLock) {
        let mut device = Device::new(
            "MockChannels".to_string(),
            DeviceType::Hwmon,
            type_index,
            None,
            DeviceInfo::default(),
            None,
            1.0,
        );
        let uid = device.uid.clone();
        device.initialize_status_history_with(
            Status {
                channels,
                ..Default::default()
            },
            1.0,
        );
        (uid, Rc::new(RefCell::new(device)))
    }

    fn channel_tick(rpm: u32, duty: f64, freq: u32, watts: f64) -> Vec<ChannelStatus> {
        vec![
            ChannelStatus {
                name: "fan1".to_string(),
                rpm: Some(rpm),
                duty: Some(duty),
                ..Default::default()
            },
            ChannelStatus {
                name: "freq1".to_string(),
                freq: Some(freq),
                ..Default::default()
            },
            ChannelStatus {
                name: "power1".to_string(),
                watts: Some(watts),
                ..Default::default()
            },
        ]
    }

    fn push_channel_tick(source_dev: &DeviceLock, channels: Vec<ChannelStatus>) {
        source_dev.borrow_mut().set_status(Status {
            channels,
            ..Default::default()
        });
    }

    fn sensor_of(id: &str, metric: CustomSensorMetric, kind: CustomSensorKind) -> CustomSensor {
        CustomSensor {
            id: id.to_string(),
            metric,
            kind,
            children: Vec::new(),
            parents: Vec::new(),
        }
    }

    fn max_of(id: &str, metric: CustomSensorMetric, sources: Vec<SensorSource>) -> CustomSensor {
        sensor_of(
            id,
            metric,
            CustomSensorKind::Mix {
                mix_function: CustomSensorMixFunctionType::Max,
                sources,
            },
        )
    }

    fn scaled(
        id: &str,
        metric: CustomSensorMetric,
        scale: f64,
        offset: f64,
        source: SensorSource,
    ) -> CustomSensor {
        sensor_of(
            id,
            metric,
            CustomSensorKind::Offset {
                scale: Scale::try_from(scale).unwrap(),
                offset,
                sources: vec![source],
            },
        )
    }

    fn current_channel_for(repo: &CustomSensorsRepo, cs_id: &str) -> ChannelStatus {
        let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
        let status = device.latest_status().unwrap();
        assert!(status.temps.iter().all(|temp| temp.name != cs_id));
        status
            .channels
            .iter()
            .find(|channel| channel.name == cs_id)
            .unwrap_or_else(|| panic!("channel '{cs_id}' not found in current status"))
            .clone()
    }

    async fn repo_with(devices: Vec<DeviceLock>) -> CustomSensorsRepo {
        let test_config = Rc::new(Config::init_default_config().unwrap());
        let mut repo = CustomSensorsRepo::new(test_config, devices, test_overrides()).unwrap();
        repo.initialize_devices().await.unwrap();
        repo
    }

    // The ticket's example: a pressure in microbar on a fan input, scaled by 0.001, reads
    // 438.
    #[test]
    #[serial]
    fn scale_offset_on_rpm_reports_a_channel() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(438_000, 40., 3600, 65.5));
            let repo = repo_with(vec![dev]).await;
            let source = temp_source(&uid, "fan1");
            repo.set_custom_sensor(scaled(
                "pressure",
                CustomSensorMetric::RPM,
                0.001,
                0.,
                source,
            ))
            .await
            .unwrap();
            repo.update_statuses(Local::now()).unwrap();

            let channel = current_channel_for(&repo, "pressure");
            assert_eq!(channel.rpm, Some(438));
            assert_eq!(channel.duty, None);
            assert_eq!(channel.freq, None);
            assert_eq!(channel.watts, None);
            let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
            assert!(device.info.temps.contains_key("pressure").not());
            let info = &device.info.channels["pressure"];
            assert_eq!(info.label.as_deref(), Some("Pressure"));
            assert_eq!(info.kind, ChannelKind::InfoOnly);
        });
    }

    #[test]
    #[serial]
    fn each_metric_reads_and_reports_its_own_field() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(1200, 40., 3600, 65.5));
            let repo = repo_with(vec![dev]).await;
            for (id, metric, channel_name) in [
                ("duty", CustomSensorMetric::Duty, "fan1"),
                ("rpm", CustomSensorMetric::RPM, "fan1"),
                ("freq", CustomSensorMetric::Freq, "freq1"),
                ("watts", CustomSensorMetric::Watts, "power1"),
            ] {
                let sources = vec![temp_source(&uid, channel_name)];
                repo.set_custom_sensor(max_of(id, metric, sources))
                    .await
                    .unwrap();
            }
            repo.update_statuses(Local::now()).unwrap();

            let blank = |name: &str| ChannelStatus {
                name: name.to_string(),
                ..Default::default()
            };
            assert_eq!(
                current_channel_for(&repo, "duty"),
                ChannelStatus {
                    duty: Some(40.),
                    ..blank("duty")
                }
            );
            assert_eq!(
                current_channel_for(&repo, "rpm"),
                ChannelStatus {
                    rpm: Some(1200),
                    ..blank("rpm")
                }
            );
            assert_eq!(
                current_channel_for(&repo, "freq"),
                ChannelStatus {
                    freq: Some(3600),
                    ..blank("freq")
                }
            );
            assert_eq!(
                current_channel_for(&repo, "watts"),
                ChannelStatus {
                    watts: Some(65.5),
                    ..blank("watts")
                }
            );
        });
    }

    // A sum of a non-temperature metric is not held to the temperature range.
    #[test]
    #[serial]
    fn sum_of_power_channels_across_devices() {
        cc_fs::test_runtime(async {
            let (cpu_uid, cpu) = make_mock_channel_device(1, channel_tick(0, 0., 0, 95.5));
            let (gpu_uid, gpu) = make_mock_channel_device(2, channel_tick(0, 0., 0, 250.25));
            assert_ne!(cpu_uid, gpu_uid);
            let repo = repo_with(vec![cpu, gpu]).await;
            let total = sensor_of(
                "total",
                CustomSensorMetric::Watts,
                CustomSensorKind::Mix {
                    mix_function: CustomSensorMixFunctionType::Sum,
                    sources: vec![
                        temp_source(&cpu_uid, "power1"),
                        temp_source(&gpu_uid, "power1"),
                    ],
                },
            );
            repo.set_custom_sensor(total).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();

            assert_eq!(current_channel_for(&repo, "total").watts, Some(345.75));
        });
    }

    // Halves round away from zero.
    #[test]
    #[serial]
    fn channel_results_are_bounded_and_rounded() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(1001, 40., 3600, 65.5));
            let repo = repo_with(vec![dev]).await;
            let fan = || temp_source(&uid, "fan1");
            let power = || temp_source(&uid, "power1");
            for sensor in [
                scaled("duty_high", CustomSensorMetric::Duty, 3., 0., fan()),
                scaled("duty_low", CustomSensorMetric::Duty, -1., 0., fan()),
                scaled("rpm_half", CustomSensorMetric::RPM, 0.5, 0., fan()),
                scaled("rpm_low", CustomSensorMetric::RPM, -1., 0., fan()),
                scaled("watts_low", CustomSensorMetric::Watts, 1., -100., power()),
            ] {
                repo.set_custom_sensor(sensor).await.unwrap();
            }
            repo.update_statuses(Local::now()).unwrap();

            assert_eq!(current_channel_for(&repo, "duty_high").duty, Some(100.));
            assert_eq!(current_channel_for(&repo, "duty_low").duty, Some(0.));
            // 1001 * 0.5 = 500.5
            assert_eq!(current_channel_for(&repo, "rpm_half").rpm, Some(501));
            assert_eq!(current_channel_for(&repo, "rpm_low").rpm, Some(0));
            assert_eq!(current_channel_for(&repo, "watts_low").watts, Some(0.));
        });
    }

    #[test]
    fn reported_value_bounds_each_metric() {
        let reported = CustomSensorsRepo::reported_value;
        assert_eq!(reported(CustomSensorMetric::Temp, -12.5), Some(-12.5));
        assert_eq!(reported(CustomSensorMetric::Temp, 300.), Some(300.));
        assert_eq!(reported(CustomSensorMetric::Duty, 100.1), Some(100.));
        assert_eq!(reported(CustomSensorMetric::RPM, 437.5), Some(438.));
        assert_eq!(
            reported(CustomSensorMetric::RPM, 1e12),
            Some(f64::from(u32::MAX))
        );
        assert_eq!(reported(CustomSensorMetric::Freq, -0.4), Some(0.));
        assert_eq!(reported(CustomSensorMetric::Watts, -0.1), Some(0.));
        for metric in [CustomSensorMetric::Temp, CustomSensorMetric::Watts] {
            assert_eq!(reported(metric, f64::NAN), None);
            assert_eq!(reported(metric, f64::INFINITY), None);
        }
    }

    #[test]
    #[serial]
    fn missing_channel_source_reports_the_zero_failsafe() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(1200, 40., 3600, 65.5));
            let repo = repo_with(vec![dev.clone()]).await;
            let source = temp_source(&uid, "fan1");
            repo.set_custom_sensor(scaled("rpm", CustomSensorMetric::RPM, 1., 50., source))
                .await
                .unwrap();
            repo.update_statuses(Local::now()).unwrap();
            assert_eq!(current_channel_for(&repo, "rpm").rpm, Some(1250));

            // The fan channel is gone from the source's newest status.
            push_channel_tick(&dev, Vec::new());
            repo.update_statuses(Local::now()).unwrap();
            assert_eq!(current_channel_for(&repo, "rpm").rpm, Some(0));
            assert!(repo.failsafing_sensors.borrow().contains_key("rpm"));

            push_channel_tick(&dev, channel_tick(900, 40., 3600, 65.5));
            repo.update_statuses(Local::now()).unwrap();
            assert_eq!(current_channel_for(&repo, "rpm").rpm, Some(950));
            assert!(repo.failsafing_sensors.borrow().is_empty());
        });
    }

    #[test]
    #[serial]
    fn creating_a_sensor_on_a_channel_without_the_metric_is_refused() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(1200, 40., 3600, 65.5));
            let repo = repo_with(vec![dev]).await;
            let sources = vec![temp_source(&uid, "fan1")];

            let result = repo
                .set_custom_sensor(max_of("watts", CustomSensorMetric::Watts, sources))
                .await;

            assert!(result.is_err());
            assert!(repo.sensors.borrow().is_empty());
            let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
            assert!(device.info.channels.is_empty());
            assert!(device
                .history_statuses()
                .iter()
                .all(|status| status.channels.is_empty()));
        });
    }

    #[test]
    #[serial]
    fn windowed_sensors_smooth_a_channel_metric() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(1000, 40., 3600, 65.5));
            let repo = repo_with(vec![dev.clone()]).await;
            let window = |id: &str, is_ema: bool| {
                let sources = vec![temp_source(&uid, "fan1")];
                let kind = if is_ema {
                    CustomSensorKind::ExponentialMovingAvg {
                        time_window_seconds: 3,
                        sources,
                    }
                } else {
                    CustomSensorKind::TimeAverage {
                        time_window_seconds: 3,
                        sources,
                    }
                };
                sensor_of(id, CustomSensorMetric::RPM, kind)
            };
            repo.set_custom_sensor(window("avg", false)).await.unwrap();
            repo.set_custom_sensor(window("ema", true)).await.unwrap();
            for rpm in [1000, 1100, 1300] {
                push_channel_tick(&dev, channel_tick(rpm, 40., 3600, 65.5));
                repo.update_statuses(Local::now()).unwrap();
            }

            // (1000 + 1100 + 1300) / 3 = 1133.33
            assert_eq!(current_channel_for(&repo, "avg").rpm, Some(1133));
            // alpha 0.5: 1000, then 1050, then 1175
            assert_eq!(current_channel_for(&repo, "ema").rpm, Some(1175));
        });
    }

    #[test]
    #[serial]
    fn parent_reads_a_child_channel_sensor() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(438_400, 40., 3600, 65.5));
            let repo = repo_with(vec![dev]).await;
            let fan = temp_source(&uid, "fan1");
            repo.set_custom_sensor(scaled("child", CustomSensorMetric::RPM, 0.001, 0., fan))
                .await
                .unwrap();
            let child = || temp_source(&repo.device_uid, "child");
            repo.set_custom_sensor(scaled("parent", CustomSensorMetric::RPM, 10., 0., child()))
                .await
                .unwrap();
            repo.update_statuses(Local::now()).unwrap();

            // The child reports 438, not 438.4, and that is what the parent scales.
            assert_eq!(current_channel_for(&repo, "child").rpm, Some(438));
            assert_eq!(current_channel_for(&repo, "parent").rpm, Some(4380));

            let mismatched = scaled("as_temp", CustomSensorMetric::Temp, 1., 0., child());
            assert!(repo.set_custom_sensor(mismatched).await.is_err());
        });
    }

    #[test]
    #[serial]
    fn backfill_and_delete_cover_channel_sensors() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(1200, 40., 3600, 65.5));
            let (temp_uid, temp_dev) = make_mock_source_device(vec![TempStatus {
                name: "cpu".to_string(),
                temp: 55.0,
            }]);
            let repo = repo_with(vec![dev, temp_dev]).await;
            let fan = vec![temp_source(&uid, "fan1")];
            repo.set_custom_sensor(max_of("rpm", CustomSensorMetric::RPM, fan))
                .await
                .unwrap();
            repo.set_custom_sensor(mix_sensor("temp", vec![temp_source(&temp_uid, "cpu")]))
                .await
                .unwrap();
            {
                let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
                assert!(device.history_len() > 0);
                for status in device.history_statuses().iter() {
                    assert_eq!(status.channels.len(), 1);
                    assert_eq!(status.channels[0].name, "rpm");
                    assert_eq!(status.temps.len(), 1);
                    assert_eq!(status.temps[0].name, "temp");
                }
                let newest = device.latest_status().unwrap();
                assert_eq!(newest.channels[0].rpm, Some(1200));
                assert_eq!(device.info.channels.len(), 1);
                assert_eq!(device.info.temps.len(), 1);
            }

            repo.delete_custom_sensor("rpm").unwrap();

            let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
            assert!(device.info.channels.is_empty());
            assert_eq!(device.info.temps.len(), 1);
            for status in device.history_statuses().iter() {
                assert!(status.channels.is_empty());
                assert_eq!(status.temps.len(), 1);
            }
        });
    }

    #[test]
    #[serial]
    fn initialize_devices_restores_channel_sensors() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(1200, 40., 3600, 65.5));
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let sources = vec![temp_source(&uid, "power1")];
            test_config
                .set_custom_sensor(max_of("watts", CustomSensorMetric::Watts, sources))
                .unwrap();
            let mut repo =
                CustomSensorsRepo::new(test_config, vec![dev], test_overrides()).unwrap();

            repo.initialize_devices().await.unwrap();

            assert_eq!(current_channel_for(&repo, "watts").watts, Some(65.5));
            let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
            assert!(device.info.temps.is_empty());
            assert!(device.info.channels.contains_key("watts"));
            assert!(device.history_len() > 1);
            for status in device.history_statuses().iter() {
                assert_eq!(status.channels.len(), 1);
                assert!(status.channels[0].watts.is_some());
            }
        });
    }

    #[test]
    #[serial]
    fn failsafing_reports_the_kind_of_each_sensor() {
        cc_fs::test_runtime(async {
            let repo = repo_with(vec![]).await;
            let gone = || temp_source("gone_device_uid", "any");
            repo.set_custom_sensor(mix_sensor("temp", vec![gone()]))
                .await
                .unwrap();
            repo.set_custom_sensor(scaled("rpm", CustomSensorMetric::RPM, 1., 0., gone()))
                .await
                .unwrap();
            repo.update_statuses(Local::now()).unwrap();

            let failsafing = repo.failsafing();
            assert_eq!(failsafing.len(), 2);
            let kind_of = |name: &str| {
                failsafing
                    .iter()
                    .find(|reference| reference.name == name)
                    .map(|reference| reference.kind)
            };
            assert_eq!(kind_of("temp"), Some(FailsafeKind::Temp));
            assert_eq!(kind_of("rpm"), Some(FailsafeKind::Channel));
        });
    }

    #[test]
    #[serial]
    fn update_cannot_change_the_metric() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(1200, 40., 3600, 65.5));
            let repo = repo_with(vec![dev]).await;
            let fan = || temp_source(&uid, "fan1");
            repo.set_custom_sensor(scaled("fan", CustomSensorMetric::RPM, 1., 0., fan()))
                .await
                .unwrap();

            let as_duty = scaled("fan", CustomSensorMetric::Duty, 1., 0., fan());
            let result = repo.update_custom_sensor(as_duty).await;

            assert!(result.is_err());
            assert_eq!(repo.sensors.borrow()[0].metric, CustomSensorMetric::RPM);
            {
                let device = repo.custom_sensor_device.as_ref().unwrap().borrow();
                assert!(device.info.channels.contains_key("fan"));
            }

            let rescaled = scaled("fan", CustomSensorMetric::RPM, 2., 0., fan());
            repo.update_custom_sensor(rescaled).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();
            assert_eq!(current_channel_for(&repo, "fan").rpm, Some(2400));
        });
    }

    // The creation backfill would not have caught an update pointing a sensor at a child of
    // another metric.
    #[test]
    #[serial]
    fn update_cannot_take_a_child_of_another_metric() {
        cc_fs::test_runtime(async {
            let (uid, dev) = make_mock_channel_device(1, channel_tick(1200, 40., 3600, 65.5));
            let repo = repo_with(vec![dev]).await;
            let fan = || temp_source(&uid, "fan1");
            let child = |id: &str| temp_source(&repo.device_uid, id);
            repo.set_custom_sensor(scaled("rpm_child", CustomSensorMetric::RPM, 1., 0., fan()))
                .await
                .unwrap();
            repo.set_custom_sensor(scaled(
                "duty_child",
                CustomSensorMetric::Duty,
                1.,
                0.,
                fan(),
            ))
            .await
            .unwrap();
            let parent =
                |child_id: &str| scaled("parent", CustomSensorMetric::RPM, 1., 0., child(child_id));
            repo.set_custom_sensor(parent("rpm_child")).await.unwrap();

            let result = repo.update_custom_sensor(parent("duty_child")).await;

            assert!(result.is_err());
            assert_eq!(repo.sensors.borrow()[2].children, vec!["rpm_child"]);
        });
    }

    /// A repo over `devices` whose overrides are kept in `dir`, so a test can name things.
    async fn named_repo(
        dir: &tempfile::TempDir,
        devices: Vec<DeviceLock>,
    ) -> (CustomSensorsRepo, Rc<OverridesController>) {
        let overrides =
            Rc::new(OverridesController::init_from(dir.path().join("overrides.toml")).await);
        let test_config = Rc::new(Config::init_default_config().unwrap());
        let mut repo = CustomSensorsRepo::new(test_config, devices, Rc::clone(&overrides)).unwrap();
        repo.initialize_devices().await.unwrap();
        (repo, overrides)
    }

    async fn name_channel(
        overrides: &OverridesController,
        device_uid: &UID,
        channel_name: &str,
        label: &str,
    ) {
        overrides
            .set_channel_label(
                device_uid,
                "hint",
                &channel_name.to_string(),
                None,
                Some(label),
            )
            .await
            .unwrap();
    }

    #[test]
    #[serial]
    fn a_refused_change_names_sensors_by_their_labels() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (repo, overrides) = named_repo(&dir, vec![]).await;
            let uid = repo.device_uid.clone();
            for id in ["child", "other"] {
                repo.set_custom_sensor(mix_sensor(id, vec![]))
                    .await
                    .unwrap();
            }
            repo.set_custom_sensor(mix_sensor("parent", vec![temp_source(&uid, "child")]))
                .await
                .unwrap();
            name_channel(&overrides, &uid, "child", "Liquid").await;
            name_channel(&overrides, &uid, "parent", "Liquid Smooth").await;

            let reading_other = mix_sensor("child", vec![temp_source(&uid, "other")]);
            let result = repo.update_custom_sensor(reading_other).await;

            assert_eq!(
                result.unwrap_err().to_string(),
                "The Custom Sensor \"Liquid\" is already a child of \"Liquid Smooth\" and \
                cannot become a parent"
            );
        });
    }

    #[test]
    #[serial]
    fn a_source_without_a_value_is_refused_in_the_users_names() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "temp1".to_string(),
                temp: 40.,
            }]);
            let dir = tempfile::tempdir().unwrap();
            let (repo, overrides) = named_repo(&dir, vec![source_dev]).await;
            overrides
                .set_device_name(&source_uid, "hint", Some("Radiator Hub"))
                .await
                .unwrap();

            let on_absent_temp = mix_sensor("mix1", vec![temp_source(&source_uid, "temp9")]);
            let result = repo.set_custom_sensor(on_absent_temp).await;

            assert_eq!(
                result.unwrap_err().to_string(),
                "Source not found for Custom Sensor: \"Radiator Hub | temp9\" has no Temp value"
            );
        });
    }

    #[test]
    #[serial]
    fn a_missing_source_is_reported_in_the_users_names() {
        // The failsafe reason is shown in the UI.
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "temp1".to_string(),
                temp: 40.,
            }]);
            let dir = tempfile::tempdir().unwrap();
            let (repo, overrides) = named_repo(&dir, vec![Rc::clone(&source_dev)]).await;
            repo.set_custom_sensor(mix_sensor("mix1", vec![temp_source(&source_uid, "temp1")]))
                .await
                .unwrap();
            overrides
                .set_device_name(&source_uid, "hint", Some("Radiator Hub"))
                .await
                .unwrap();
            name_channel(&overrides, &source_uid, "temp1", "Coolant").await;
            source_dev.borrow_mut().set_status(Status::default());

            repo.update_statuses(Local::now()).unwrap();

            let failsafing = repo.failsafing();
            assert_eq!(failsafing.len(), 1);
            assert_eq!(
                failsafing[0].reason,
                "source missing: Radiator Hub | Coolant"
            );
        });
    }

    #[test]
    #[serial]
    fn a_log_line_names_a_source_by_labels_and_raw_names() {
        // The log keeps the names the config file holds beside the user's own.
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "temp1".to_string(),
                temp: 40.,
            }]);
            let dir = tempfile::tempdir().unwrap();
            let (repo, overrides) = named_repo(&dir, vec![source_dev]).await;
            let source = temp_source(&source_uid, "temp1");
            assert_eq!(repo.source_log_name(&source), "MockSource | temp1");

            overrides
                .set_device_name(&source_uid, "hint", Some("Radiator Hub"))
                .await
                .unwrap();
            name_channel(&overrides, &source_uid, "temp1", "Coolant").await;

            assert_eq!(
                repo.source_log_name(&source),
                "Radiator Hub (MockSource) | Coolant (temp1)"
            );
            assert_eq!(
                repo.source_log_name(&temp_source("gone-device", "temp2")),
                "unknown device (gone-device) | temp2"
            );
        });
    }

    #[test]
    #[serial]
    fn a_log_line_names_a_sensor_by_label_and_id() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (repo, overrides) = named_repo(&dir, vec![]).await;
            name_channel(&overrides, &repo.device_uid, "sensor_1a2b3c4d", "Liquid").await;

            assert_eq!(
                repo.sensor_log_name("sensor_1a2b3c4d"),
                "Liquid (sensor_1a2b3c4d)"
            );
            assert_eq!(repo.sensor_log_name("sensor_5e6f7a8b"), "sensor_5e6f7a8b");
        });
    }

    #[test]
    #[serial]
    fn sensors_reading_only_names_the_parents_a_delete_would_strand() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "temp1".to_string(),
                temp: 40.,
            }]);
            let dir = tempfile::tempdir().unwrap();
            let (repo, overrides) = named_repo(&dir, vec![source_dev]).await;
            let uid = repo.device_uid.clone();
            let on_device = || temp_source(&source_uid, "temp1");
            let on_child = || temp_source(&uid, "child");
            for sensor in [
                mix_sensor("child", vec![on_device()]),
                mix_sensor("alone", vec![on_child()]),
                mix_sensor("shared", vec![on_device(), on_child()]),
            ] {
                repo.set_custom_sensor(sensor).await.unwrap();
            }
            name_channel(&overrides, &uid, "alone", "Liquid Smooth").await;

            assert_eq!(
                repo.sensors_reading_only("child"),
                ["Custom Sensor \"Liquid Smooth\""]
            );
            assert!(repo.sensors_reading_only("alone").is_empty());
        });
    }

    #[test]
    #[serial]
    #[allow(clippy::float_cmp)]
    fn delete_leaves_a_parent_its_device_source() {
        cc_fs::test_runtime(async {
            let (source_uid, source_dev) = make_mock_source_device(vec![TempStatus {
                name: "temp1".to_string(),
                temp: 40.,
            }]);
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo =
                CustomSensorsRepo::new(Rc::clone(&test_config), vec![source_dev], test_overrides())
                    .unwrap();
            repo.initialize_devices().await.unwrap();
            let on_device = || temp_source(&source_uid, "temp1");
            repo.set_custom_sensor(mix_sensor("child", vec![on_device()]))
                .await
                .unwrap();
            let on_child = temp_source(&repo.device_uid, "child");
            repo.set_custom_sensor(mix_sensor("parent", vec![on_device(), on_child]))
                .await
                .unwrap();

            repo.delete_custom_sensor("child").unwrap();

            let source_names = |sensors: &[CustomSensor]| -> Vec<String> {
                let parent = sensors.iter().find(|s| s.id == "parent").unwrap();
                parent.sources().iter().map(|s| s.name.clone()).collect()
            };
            assert_eq!(source_names(&repo.sensors.borrow()), ["temp1"]);
            assert_eq!(
                source_names(&test_config.get_custom_sensors().unwrap()),
                ["temp1"]
            );
            repo.update_statuses(Local::now()).unwrap();
            assert_eq!(current_temp_for(&repo, "parent"), 40.);
        });
    }

    #[test]
    fn convert_file_value_converts_each_hwmon_unit() {
        let convert = |metric, raw| CustomSensorsRepo::convert_file_value(metric, raw).unwrap();
        assert_eq!(convert(CustomSensorMetric::Temp, 30_500), 30.5);
        assert_eq!(convert(CustomSensorMetric::Duty, 0), 0.);
        assert_eq!(convert(CustomSensorMetric::Duty, 128), 50.);
        assert_eq!(convert(CustomSensorMetric::Duty, 255), 100.);
        assert_eq!(convert(CustomSensorMetric::RPM, 438_000), 438_000.);
        assert_eq!(
            convert(CustomSensorMetric::RPM, i64::from(u32::MAX)),
            f64::from(u32::MAX)
        );
        assert_eq!(convert(CustomSensorMetric::Freq, 3_600_000_000), 3600.);
        assert_eq!(convert(CustomSensorMetric::Freq, 499_999), 0.499_999);
        assert_eq!(convert(CustomSensorMetric::Watts, 65_500_000), 65.5);
        assert_eq!(
            convert(CustomSensorMetric::Watts, 100_000_000_000),
            100_000.
        );
    }

    #[test]
    fn convert_file_value_rejects_out_of_range_numbers() {
        for (metric, past_max) in [
            (CustomSensorMetric::Temp, 120_001),
            (CustomSensorMetric::Duty, 256),
            (CustomSensorMetric::RPM, i64::from(u32::MAX) + 1),
            (
                CustomSensorMetric::Freq,
                i64::from(u32::MAX) * 1_000_000 + 1,
            ),
            (CustomSensorMetric::Watts, 100_000_000_001),
        ] {
            assert!(CustomSensorsRepo::convert_file_value(metric, past_max).is_err());
            assert!(CustomSensorsRepo::convert_file_value(metric, past_max - 1).is_ok());
            assert!(CustomSensorsRepo::convert_file_value(metric, -1).is_err());
            assert!(CustomSensorsRepo::convert_file_value(metric, 0).is_ok());
        }
    }

    // The largest power value has 12 digits and must fit the file size cap, which a
    // 32-bit parse would have refused.
    #[test]
    #[serial]
    fn file_value_reads_a_number_beyond_32_bits() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"100000000000\n".to_vec())
                .await
                .unwrap();

            let watts = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Watts,
                &test_file,
            )
            .await;
            let as_temp = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            assert_eq!(watts.unwrap(), 100_000.);
            assert!(as_temp.is_err());
        });
    }

    // A frequency in hertz rounds to whole megahertz: 3600.5 reports 3601.
    #[test]
    #[serial]
    fn file_sensor_reports_holds_and_failsafes_a_channel_metric() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"3600500000".to_vec())
                .await
                .unwrap();
            let repo = repo_with(vec![]).await;
            let sensor = sensor_of(
                "freq",
                CustomSensorMetric::Freq,
                CustomSensorKind::File {
                    file_path: test_file.clone(),
                },
            );
            repo.set_custom_sensor(sensor).await.unwrap();
            tick(&repo).await;
            assert_eq!(current_channel_for(&repo, "freq").freq, Some(3601));

            cc_fs::remove_file(&test_file).await.unwrap();
            for _ in 0..MISSING_STATUS_THRESHOLD {
                tick(&repo).await;
                assert_eq!(current_channel_for(&repo, "freq").freq, Some(3601));
            }
            assert!(repo.failsafing_sensors.borrow().is_empty());

            tick(&repo).await;
            assert_eq!(current_channel_for(&repo, "freq").freq, Some(0));
            assert!(repo.failsafing_sensors.borrow().contains_key("freq"));
        });
    }

    // 1200 is past the pwm range of a duty sensor, though a fine rpm.
    #[test]
    #[serial]
    fn file_sensor_is_checked_against_its_metric_on_create() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"1200".to_vec()).await.unwrap();
            let repo = repo_with(vec![]).await;
            let file = |id: &str, metric| {
                sensor_of(
                    id,
                    metric,
                    CustomSensorKind::File {
                        file_path: test_file.clone(),
                    },
                )
            };

            let as_duty = repo
                .set_custom_sensor(file("duty", CustomSensorMetric::Duty))
                .await;
            assert!(as_duty.is_err());
            repo.set_custom_sensor(file("rpm", CustomSensorMetric::RPM))
                .await
                .unwrap();
            tick(&repo).await;
            assert_eq!(current_channel_for(&repo, "rpm").rpm, Some(1200));
        });
    }

    async fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        let mut future = Some(future);
        std::future::poll_fn(|cx| Poll::Ready(future.take().unwrap().poll(cx))).await
    }

    /// A started repository with one File sensor, "file1", that has read `contents` once.
    /// From then on its reads never land: nothing drains the returned queue, so a read pass
    /// stays in flight for as long as the caller keeps the receiver.
    async fn repo_with_wedged_file(
        dir: &Path,
        contents: &str,
    ) -> (CustomSensorsRepo, mpsc::Receiver<Request>) {
        let test_file = dir.join("sensor");
        std::fs::write(&test_file, contents).unwrap();
        let mut repo = repo_with(vec![]).await;
        repo.set_custom_sensor(file_sensor("file1", test_file))
            .await
            .unwrap();
        tick(&repo).await;
        let (io, rx) = DeviceIo::wedged_for_test(Duration::from_secs(60));
        repo.io = io;
        (repo, rx)
    }

    // A file that blocks in a check must cost only that request, never the File sensors
    // already ticking on the shared worker. Gated: the check worker is a real thread.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn create_and_update_check_reads_skip_the_file_worker() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut repo, _first_rx) = repo_with_wedged_file(dir.path(), "45000").await;
            let (io, mut rx) = DeviceIo::wedged_for_test(Duration::from_millis(20));
            repo.io = io;
            let repointed = dir.path().join("repointed");
            let created = dir.path().join("created");
            std::fs::write(&repointed, "46000").unwrap();
            std::fs::write(&created, "47000").unwrap();

            let update = repo
                .update_custom_sensor(file_sensor("file1", repointed))
                .await;
            let create = repo.set_custom_sensor(file_sensor("file2", created)).await;

            assert!(update.is_ok(), "{update:?}");
            assert!(create.is_ok(), "{create:?}");
            assert!(
                rx.try_recv().is_err(),
                "a check read reached the File worker"
            );
            assert_eq!(repo.get_custom_sensors().len(), 2);
        });
    }

    thread_local! {
        /// The queue and the running token of each check worker `start_wedged_check_worker`
        /// started, kept so each worker stays wedged and running rather than gone or exited.
        static CHECK_QUEUES: RefCell<Vec<(mpsc::Receiver<Request>, Option<Arc<()>>)>> =
            const { RefCell::new(Vec::new()) };
    }

    fn start_wedged_check_worker(_name: &str, _timeout: Duration) -> anyhow::Result<DeviceIo> {
        let (io, rx, running) = DeviceIo::wedged_running_for_test(Duration::from_millis(10));
        CHECK_QUEUES.with_borrow_mut(|queues| queues.push((rx, Some(running))));
        Ok(io)
    }

    /// The check reads that reached any wedged check worker, drained.
    fn check_reads_queued() -> usize {
        CHECK_QUEUES.with_borrow_mut(|queues| {
            queues
                .iter_mut()
                .map(|(rx, _)| std::iter::from_fn(|| rx.try_recv().ok()).count())
                .sum()
        })
    }

    fn check_workers_started() -> usize {
        CHECK_QUEUES.with_borrow(Vec::len)
    }

    async fn repo_with_wedged_checks(dir: &Path) -> (CustomSensorsRepo, mpsc::Receiver<Request>) {
        CHECK_QUEUES.with_borrow_mut(Vec::clear);
        let (mut repo, rx) = repo_with_wedged_file(dir, "45000").await;
        repo.start_check_worker = start_wedged_check_worker;
        (repo, rx)
    }

    #[test]
    #[serial]
    fn stalled_checks_start_at_most_the_cap_of_workers() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (repo, _rx) = repo_with_wedged_checks(dir.path()).await;
            let file = dir.path().join("blocking");
            std::fs::write(&file, "46000").unwrap();

            for _ in 0..CHECK_WORKERS_MAX {
                let check = repo
                    .set_custom_sensor(file_sensor("file2", file.clone()))
                    .await;
                assert!(check.is_err());
            }
            assert_eq!(check_reads_queued(), CHECK_WORKERS_MAX);
            let refused = repo.set_custom_sensor(file_sensor("file2", file)).await;

            assert!(refused.unwrap_err().to_string().contains("paused"));
            assert_eq!(check_workers_started(), CHECK_WORKERS_MAX);
            assert_eq!(repo.retired_check_workers.borrow().len(), CHECK_WORKERS_MAX);
            assert_eq!(check_reads_queued(), 0, "a check read past the cap");
        });
    }

    // The cap counts workers still parked, not workers ever started, so checks that were only
    // slow cannot lock checks out until a restart.
    #[test]
    #[serial]
    fn a_parked_check_worker_that_exits_frees_its_place() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (repo, _rx) = repo_with_wedged_checks(dir.path()).await;
            let file = dir.path().join("slow");
            std::fs::write(&file, "46000").unwrap();
            for _ in 0..CHECK_WORKERS_MAX {
                let check = repo
                    .set_custom_sensor(file_sensor("file2", file.clone()))
                    .await;
                assert!(check.is_err());
            }
            assert!(repo
                .set_custom_sensor(file_sensor("file2", file.clone()))
                .await
                .is_err_and(|err| err.to_string().contains("paused")));
            let _ = check_reads_queued();

            CHECK_QUEUES.with_borrow_mut(|queues| queues[0].1 = None);
            let resumed = repo.set_custom_sensor(file_sensor("file2", file)).await;

            assert!(
                resumed.is_err_and(|err| err.to_string().contains("paused").not()),
                "the check must run again, here to time out on a wedged worker"
            );
            assert_eq!(check_workers_started(), CHECK_WORKERS_MAX + 1);
            assert_eq!(check_reads_queued(), 1);
            assert_eq!(repo.retired_check_workers.borrow().len(), CHECK_WORKERS_MAX);
        });
    }

    #[test]
    #[serial]
    fn concurrent_stalled_checks_replace_the_worker_once() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (repo, _rx) = repo_with_wedged_checks(dir.path()).await;
            let file = dir.path().join("blocking");
            std::fs::write(&file, "46000").unwrap();
            let checks =
                (0..4).map(|n| repo.set_custom_sensor(file_sensor(&format!("c{n}"), file.clone())));

            let results = futures_util::future::join_all(checks).await;
            assert!(results.iter().all(Result::is_err));
            assert_eq!(check_workers_started(), 1);
            assert_eq!(repo.retired_check_workers.borrow().len(), 1);
            assert!(repo.check_worker.borrow().is_none());
            let next = repo.set_custom_sensor(file_sensor("c4", file)).await;

            assert!(next.is_err());
            assert_eq!(check_workers_started(), 2);
            assert_eq!(repo.retired_check_workers.borrow().len(), 2);
        });
    }

    fn refuse_check_worker(_name: &str, _timeout: Duration) -> anyhow::Result<DeviceIo> {
        Err(anyhow::anyhow!("thread refused"))
    }

    // A check never falls back to reading on the main thread.
    #[test]
    #[serial]
    fn a_refused_check_worker_fails_the_check() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut repo, _rx) = repo_with_wedged_file(dir.path(), "45000").await;
            repo.start_check_worker = refuse_check_worker;
            let valid = dir.path().join("valid");
            std::fs::write(&valid, "46000").unwrap();

            let create = repo.set_custom_sensor(file_sensor("file2", valid)).await;

            assert!(create.is_err(), "{create:?}");
            assert!(repo.retired_check_workers.borrow().is_empty());
            assert!(repo.check_worker.borrow().is_none());
            assert_eq!(repo.get_custom_sensors().len(), 1);
        });
    }

    #[test]
    #[serial]
    fn a_read_not_landed_holds_then_failsafes() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (repo, _rx) = repo_with_wedged_file(dir.path(), "45000").await;
            let mut pass = pin!(repo.read_file_sources());
            assert!(poll_once(pass.as_mut()).await.is_pending());

            for _ in 0..MISSING_STATUS_THRESHOLD {
                repo.update_statuses(Local::now()).unwrap();
                assert!((current_temp_for(&repo, "file1") - 45.0).abs() < f64::EPSILON);
            }
            assert!(repo.failsafing_sensors.borrow().is_empty());
            repo.update_statuses(Local::now()).unwrap();

            assert!(
                (current_temp_for(&repo, "file1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON
            );
            assert_eq!(repo.failsafing_sensors.borrow()["file1"], "file unreadable");
        });
    }

    #[test]
    #[serial]
    fn an_in_flight_pass_enqueues_nothing() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (repo, mut rx) = repo_with_wedged_file(dir.path(), "45000").await;
            let mut first = pin!(repo.read_file_sources());
            assert!(poll_once(first.as_mut()).await.is_pending());

            repo.read_file_sources().await;

            assert!(
                rx.try_recv().is_ok(),
                "the first pass did not queue its read"
            );
            assert!(rx.try_recv().is_err(), "the second pass queued a read");
        });
    }

    // Shutdown must not wait out a read that never lands, or the main loop's scope stays
    // open past liqctld's grace window.
    #[test]
    #[serial]
    fn abort_pending_ends_an_in_flight_pass() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (repo, _rx) = repo_with_wedged_file(dir.path(), "45000").await;
            let mut pass = pin!(repo.read_file_sources());
            assert!(poll_once(pass.as_mut()).await.is_pending());

            repo.abort_pending().await;

            assert!(poll_once(pass.as_mut()).await.is_ready());
            assert!(repo.file_pass_in_flight.get().not());
        });
    }

    #[test]
    #[serial]
    fn the_file_worker_announces_each_transition_once() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let (mut repo, _first_rx) = repo_with_wedged_file(dir.path(), "45000").await;
            let (io, mut rx) = DeviceIo::wedged_for_test(Duration::from_millis(100));
            repo.io = io.owner_announces_health();

            for _ in 1..UNREACHABLE_AFTER_TIMEOUTS {
                repo.read_file_sources().await;
                assert!(repo.file_io_unreachable.get().not());
            }
            repo.read_file_sources().await;
            assert!(repo.file_io_unreachable.get());
            repo.read_file_sources().await;
            assert!(repo.file_io_unreachable.get());

            repo.io.allow_probe_now();
            let mut probe = pin!(repo.read_file_sources());
            assert!(poll_once(probe.as_mut()).await.is_pending());
            // Every read before the probe timed out, so only the probe's reply is waited for.
            while let Ok(request) = rx.try_recv() {
                if let Request::Read { reply, .. } = request {
                    reply.send(Ok(cc_fs::SysfsValue::from_bytes(b"47000")));
                }
            }
            probe.await;

            assert!(repo.file_io_unreachable.get().not());
            let fresh = repo.file_read_state.borrow()["file1"].fresh;
            assert!(fresh.is_some_and(|value| (value - 47.0).abs() < f64::EPSILON));
        });
    }

    #[test]
    #[serial]
    fn a_new_or_repointed_sensor_reports_on_its_first_snapshot() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let first_file = dir.path().join("first");
            let second_file = dir.path().join("second");
            std::fs::write(&first_file, "45000").unwrap();
            std::fs::write(&second_file, "61000").unwrap();
            let repo = repo_with(vec![]).await;

            repo.set_custom_sensor(file_sensor("file1", first_file))
                .await
                .unwrap();
            repo.update_statuses(Local::now()).unwrap();
            assert!((current_temp_for(&repo, "file1") - 45.0).abs() < f64::EPSILON);

            repo.update_custom_sensor(file_sensor("file1", second_file))
                .await
                .unwrap();
            repo.update_statuses(Local::now()).unwrap();
            assert!((current_temp_for(&repo, "file1") - 61.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().is_empty());
        });
    }

    #[test]
    #[serial]
    fn a_pass_that_outlives_a_sensor_change_is_dropped() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            std::fs::write(&test_file, "45000").unwrap();
            let repo = repo_with(vec![]).await;
            repo.set_custom_sensor(file_sensor("file1", test_file.clone()))
                .await
                .unwrap();
            let id = "file1".to_string();
            let stale = Rc::clone(&repo.file_sources.borrow());
            repo.set_custom_sensor(file_sensor("file2", test_file))
                .await
                .unwrap();

            repo.store_file_read(&stale, &id, Ok(99.));
            assert!(repo.file_read_state.borrow()[&id].fresh.is_none());

            let current = Rc::clone(&repo.file_sources.borrow());
            repo.store_file_read(&current, &id, Ok(99.));
            assert!(repo.file_read_state.borrow()[&id].fresh.is_some());
        });
    }

    #[cfg(feature = "gated-tests")]
    async fn isolated_repo() -> CustomSensorsRepo {
        let test_config = Rc::new(Config::init_default_config().unwrap());
        let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides())
            .unwrap()
            .with_isolated_file_reads();
        assert!(matches!(repo.io, DeviceIo::Threaded(_)));
        repo.initialize_devices().await.unwrap();
        repo
    }

    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_rewritten_file_is_read_on_the_next_poll() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            std::fs::write(&test_file, "45000").unwrap();
            let repo = isolated_repo().await;
            repo.set_custom_sensor(file_sensor("file1", test_file.clone()))
                .await
                .unwrap();

            std::fs::write(&test_file, "52000").unwrap();
            tick(&repo).await;

            assert!((current_temp_for(&repo, "file1") - 52.0).abs() < f64::EPSILON);
            assert_eq!(repo.io.health(), DeviceHealth::Healthy);
        });
    }

    // Editors and scripts replace a file by rename: File sources are read uncached, never
    // through a held descriptor.
    #[test]
    #[serial]
    #[cfg(feature = "gated-tests")]
    fn a_file_replaced_by_rename_is_read_on_the_next_poll() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            let replacement = dir.path().join("sensor.new");
            std::fs::write(&test_file, "45000").unwrap();
            let repo = isolated_repo().await;
            repo.set_custom_sensor(file_sensor("file1", test_file.clone()))
                .await
                .unwrap();

            std::fs::write(&replacement, "58000").unwrap();
            std::fs::rename(&replacement, &test_file).unwrap();
            tick(&repo).await;

            assert!((current_temp_for(&repo, "file1") - 58.0).abs() < f64::EPSILON);
        });
    }
}

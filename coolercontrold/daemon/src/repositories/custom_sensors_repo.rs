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
// The largest value a File sensor takes, in the hwmon unit of its metric.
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

/// Rolling per-tick source-sample window for one `TimeAverage`/`ExponentialMovingAvg`
/// sensor. One slot per tick, oldest first; `None` when the source had no reading that
/// tick, mirroring how the old full-history collection skipped absent entries. The `None`
/// is window bookkeeping, not a data-plane sentinel: the folds skip those slots.
struct SampleWindow {
    /// Oldest first, bounded by `sample_count`.
    samples: VecDeque<Option<f64>>,
    /// Window size this state was built for. A mismatch (sensor setting change) forces a
    /// reseed from history.
    sample_count: usize,
}

impl SampleWindow {
    /// Appends the current tick's sample, evicting the oldest once the window is full.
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

/// A Repository for Custom Sensors defined by the user
pub struct CustomSensorsRepo {
    config: Rc<Config>,
    custom_sensor_device: Option<DeviceLock>,
    device_uid: UID,
    all_devices: HashMap<UID, DeviceLock>,
    sensors: CustomSensors,
    relationships: Relationships,
    /// Captured from the Config at construction. `TimeAverage` derives the number of history
    /// samples from `time_window_seconds / poll_rate`, avoiding any wall-clock comparisons.
    /// `poll_rate` is fixed at runtime, so a plain `f64` is enough.
    poll_rate: f64,
    overrides: Rc<OverridesController>,
    /// Sensor IDs currently emitting their metric's failsafe because their source is
    /// structurally absent (device removed, source renamed, history empty, child not yet
    /// processed), mapped to the reason they entered failsafe. Membership drives
    /// once-per-occurrence entry / recovery logging so a flaky or misconfigured source
    /// does not flood the log every poll; the reason is surfaced via `failsafing()`.
    failsafing_sensors: RefCell<HashMap<CustomSensorId, String>>,
    /// Rolling sample windows for `TimeAverage`/`ExponentialMovingAvg` sensors, keyed by
    /// sensor id. Lets each tick fetch only the current source sample instead of
    /// rescanning up to `SAMPLE_WINDOW_MAX_SLOTS` history entries per sensor.
    sample_windows: RefCell<HashMap<CustomSensorId, SampleWindow>>,
    /// Ticks since startup or the last history zeroing. Every device starts reading on the
    /// same tick then, so each source history holds this many readings and, before them, the
    /// zeros startup and wake pad it with, which the windowed sensors must not average.
    reading_count_since_reset: Cell<usize>,
    /// Transient read state for `File` sensors. See [`FileReadState`].
    file_read_state: RefCell<HashMap<CustomSensorId, FileReadState>>,
    /// Every sensor's value this tick, in processing order, kept across ticks so each id is
    /// written over the last tick's in place.
    tick_values: RefCell<Vec<SensorValue>>,
    /// One Mix or Scale & Offset sensor's source values, reused by each in turn.
    source_data: RefCell<Vec<SourceData>>,
    /// Every File sensor's source, rebuilt whenever the sensors change. A read pass keeps the
    /// list it started with, so a pass that outlives a change can tell and drops its results.
    file_sources: RefCell<Rc<[FileSource]>>,
    /// Where File sources are read during preload. Inline until `with_isolated_file_reads`.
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
    /// Starts a check worker. A field so tests can count starts without a thread.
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

/// One File sensor's source, as the read pass needs it.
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
            // Make sure the file exists and its value is properly formatted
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

    /// The parents whose every source is `child_id`.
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

    /// Swaps each given sensor in for the stored one with its id.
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

    /// A temperature sensor is a temp of the device, a sensor of any other metric an
    /// info-only channel. Both are named after their id and numbered by their place.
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
        // A windowed sensor's samples, oldest index first.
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

    /// A channel sensor's value as the channel the device reports. `reported_value` left
    /// rpm and freq whole and inside the u32 range.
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

    /// A new sensor's computed value at history `index`, from its sources' values there.
    /// `None` when a present source has no value there.
    /// `window` carries a windowed sensor's samples from one index to the next.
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

    /// A new `TimeAverage` or `ExponentialMovingAvg` sensor's value at history `index`, over
    /// the source readings in the window ending there. `None` when the window holds none.
    /// Called for every index in order, with `window` sliding along: each entry reads one
    /// new sample instead of rescanning its window.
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
        // Past the source's history the slot is `None`, as the rescan skipped those entries.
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

    /// Reduces a Mix or Scale & Offset sensor's sources at history `index` with `reduce`. A
    /// source whose device is absent is skipped; if none resolve, the data is zero-filled
    /// (prior back-fill behavior) so the chart shows a value rather than aborting the fill.
    /// `None` when a present device lacks the value at `index`.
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

    /// Computes the current-tick value of a Mix or Scale & Offset Custom Sensor by reducing
    /// the collected source data with `reduce`. If any source is structurally absent (device
    /// removed, temp or channel renamed, child not yet processed this tick), or there is no
    /// source data, short-circuits to the metric's failsafe so a fan curve driven by this
    /// sensor reacts to the missing reading rather than silently reporting a fake-cool value.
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

    /// Computes one sensor's current-tick value from the sensors processed before it, in
    /// `values`. Shared by the children-first and parents passes of `update_statuses`; parents
    /// are never `File`, so that arm is inert for them.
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

    /// Current-tick processing for the windowed sensors: `TimeAverage` (the arithmetic mean
    /// over the window) and `ExponentialMovingAvg` (a single EMA over it, oldest first).
    /// Maintains a rolling per-sensor sample window so each tick fetches only the current
    /// source sample instead of rescanning up to `SAMPLE_WINDOW_MAX_SLOTS` history entries.
    /// Missing or size-mismatched window state (first tick, setting change, wake from sleep,
    /// restart) reseeds from the source's history readings, skipping the placeholder zeros
    /// a startup or wake fills it with. If the source is structurally absent, emits the
    /// metric's failsafe so downstream control reacts to the missing reading.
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

    /// The current value of `source` for a sensor of `metric`: a child sensor's value from
    /// this tick's `values`, any other source from its device's newest status (source repos
    /// update before this one). `None` when the device, the temp or channel, or the metric's
    /// value on it is absent.
    fn source_value(
        &self,
        metric: CustomSensorMetric,
        source: &SensorSource,
        values: &[SensorValue],
    ) -> Option<f64> {
        if source.device_uid == self.device_uid {
            // parents get the child's value from the recent push to values
            return Self::child_value(metric, &source.name, values);
        }
        let source_device = self.all_devices.get(&source.device_uid)?;
        metric.read_latest(&source_device.borrow(), &source.name)
    }

    /// A child sensor's value this tick. A child of another metric is no source.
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
        // Collect newest-first as the old walk did, then reverse into window order.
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

    /// How many samples fit in `window_seconds` at the current `poll_rate`. Always at least
    /// 1 and never more than `SAMPLE_WINDOW_MAX_SLOTS`. Pure helper so it's directly
    /// testable without setting up a Repo.
    ///
    /// The API caps `window_seconds` at 300 and clamps `poll_rate` to 0.5, which is exactly
    /// the maximum. A hand-edited config.toml reaches this without passing either check, so
    /// the ceiling is enforced here too rather than only by the `debug_assert!` on
    /// `SampleWindow`, which compiles out of a release build.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn window_sample_count(window_seconds: u16, poll_rate: f64) -> usize {
        debug_assert!(window_seconds >= 1);
        debug_assert!(poll_rate > 0.0);
        let count = (f64::from(window_seconds) / poll_rate).ceil() as usize;
        count.clamp(1, SAMPLE_WINDOW_MAX_SLOTS)
    }

    /// Returns the arithmetic mean of the samples in iteration order, or `None` if empty.
    /// Pure function — callers compose their own sample collection.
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

    /// Slice form of `compute_time_average_iter`, for tests.
    #[cfg(test)]
    fn compute_time_average(samples: &[f64]) -> Option<f64> {
        Self::compute_time_average_iter(samples.iter().copied())
    }

    /// Computes a single Exponential Moving Average over the samples (oldest first, newest
    /// last). `alpha = 2 / (period + 1)`, the standard EMA smoothing factor for an
    /// equivalent simple-moving-average window of `period` samples. The EMA is initialized
    /// with the first sample and iteratively updated. Returns `None` if `samples` is empty.
    /// Pure function — callers compose their own sample collection and ordering.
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

    /// Slice form of `compute_ema_iter`, for tests.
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

    /// Returns the first source's value scaled, then offset, or 0 if there is no source
    /// data. A scale of 1 leaves the value untouched, so a temperature result is the same as
    /// before the scale existed.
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

    /// Takes a File-type Custom Sensor's newest read from the preload pass. An unreadable or
    /// malformed file, or a read that has not landed, holds the last good value for
    /// `MISSING_STATUS_THRESHOLD` consecutive failures, then emits the metric's failsafe (and a
    /// once-per-occurrence warn log): a fan curve rides out a writer caught mid-truncate, or a
    /// slow read, but still reacts to a genuinely lost source. Live-tick path only; backfill
    /// reads `check_file_value` directly so it does not interact with the failsafing-state set.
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

    /// Clears the failure run and holds `value` as the value to emit if the next reads fail.
    fn record_file_read_success(&self, id: &CustomSensorId, value: f64) {
        let mut states = self.file_read_state.borrow_mut();
        let state = file_read_state_of(&mut states, id);
        state.consecutive_failures = 0;
        state.last_good_value = Some(value);
    }

    /// Returns the held value while inside the tolerance window, or `None` once the run
    /// of failures passes `MISSING_STATUS_THRESHOLD` and the caller must failsafe.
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

    /// Rebuilds the File source list from the sensors. Called wherever the sensor set changes,
    /// beside `reconstruct_relationships`.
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

    /// Reads every File source through `io`, all queued at once, and leaves each result for the
    /// next snapshot as it lands.
    ///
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

    /// Logs the File worker going unreachable and answering again, once each, naming the File
    /// sensors it reads. The worker leaves this to us, as only we know them.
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

    /// Reads a File sensor's value for a create or update check, on the check worker.
    ///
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

    /// The check worker, started if there is none. Inline when File reads are, as in tests.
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

    /// Retired check workers still parked, after letting go of those whose read has returned.
    fn parked_check_workers(&self) -> usize {
        let mut retired = self.retired_check_workers.borrow_mut();
        retired.retain(WorkerLiveness::is_running);
        debug_assert!(retired.len() <= CHECK_WORKERS_MAX);
        retired.len()
    }

    /// Drops `stalled` as the check worker. Checks that stalled together on one worker retire it
    /// once, so the next check starts one worker, not one per stall.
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

    /// Reads a File sensor's value through `io`: a whole number in the hwmon unit of the sensor's
    /// metric.
    #[cfg(test)]
    async fn read_file_value(
        io: &DeviceIo,
        metric: CustomSensorMetric,
        file_path: &Path,
    ) -> Result<f64> {
        Self::parse_file_value(metric, io.read_value(file_path).await)
    }

    /// Checks a File sensor's read and converts it, whichever path read it.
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

    /// Converts a file's whole number from the hwmon unit of `metric` to the status unit:
    /// millidegrees to degrees, rpm as is, pwm (0 to 255) to a duty percentage, microwatts
    /// to watts, hertz to megahertz. A negative or out-of-range number is no reading.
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

    /// Verifies that the sensor is not already a child of another sensor
    /// and that any sensor children are not already parents
    /// This makes sure we maintain a 1-level hierarchy and don't end up with cyclic relationships.
    fn verify_sensor_relationships(&self, custom_sensor: &CustomSensor) -> Result<()> {
        // Variant-specific source cardinality (File has none, Offset/TimeAverage/EMA have
        // exactly one) is now enforced by the type, the API validator, and the config reader,
        // so this function only verifies the parent-child hierarchy.
        // The children vector is not necessarily filled at this point, so we check directly.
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

    /// This constructs the parent-child relationships between custom sensors.
    fn reconstruct_relationships(&self) {
        // clear relationships on start, as this may be called on any sensor change
        self.relationships.borrow_mut().clear();
        // add children and relationships
        for sensor in self.sensors.borrow_mut().iter_mut() {
            sensor.children.clear();
            sensor.parents.clear();
            // Collect first so the borrow of the sources is released before we mutate
            // sensor.children. Only sources on the Custom Sensors device create relationships.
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
        // add parent relationships to children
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

    /// Records `sensor_id` as failsafing with its entry reason. Returns `true` if this is
    /// the first time this sensor entered failsafe (caller should emit a `warn!` line);
    /// `false` if it was already failsafing on a previous tick. The reason is fixed at
    /// entry so the reported reason always matches the logged transition.
    fn note_failsafing_sensor(&self, sensor_id: &str, reason: &str) -> bool {
        let mut failsafing = self.failsafing_sensors.borrow_mut();
        if failsafing.contains_key(sensor_id) {
            return false;
        }
        failsafing.insert(sensor_id.to_string(), reason.to_string());
        true
    }

    /// Removes `sensor_id` from the failsafing-sensors map. Returns `true` if it was present
    /// (caller should emit a recovery `info!` line); `false` if it was not failsafing.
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

    /// Several sensors by label, each quoted, for a message that lists them.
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

    /// The value a sensor of `metric` reports for a computed `raw`, bounded to what the
    /// status can carry: duty stays a percentage, rpm and frequency are whole and
    /// non-negative, power is non-negative. A temperature passes as computed. `None` when
    /// the computation left the numbers.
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

    /// Writes a sensor's value into `writer`'s entry: a temperature among the temps, any other
    /// metric as a channel carrying that one value.
    fn write_value(writer: &mut StatusWriter<'_>, sensor_value: &SensorValue) {
        let SensorValue { id, metric, value } = sensor_value;
        debug_assert!(value.is_finite());
        if metric.is_temp() {
            writer.temp(id, *value);
        } else {
            writer.channel(id, Self::channel_sample(*metric, *value));
        }
    }

    /// Failsafes a sensor whose source is gone. The reason names the source, for the user
    /// by its labels and for the log with its raw keys. Both are built on entry only: this
    /// runs on every tick for as long as the source stays missing.
    fn emit_source_missing_failsafe(&self, sensor: &CustomSensor, source: &SensorSource) -> f64 {
        if self.failsafing_sensors.borrow().contains_key(&sensor.id) {
            return Self::failsafe_value(sensor.metric);
        }
        let reason = format!("source missing: {}", self.source_label(source));
        let log_reason = format!("source missing: {}", self.source_log_name(source));
        self.emit_failsafe_logged(&sensor.id, sensor.metric, &reason, &log_reason)
    }

    /// Builds the failsafe value and emits the entry log line on the first occurrence.
    /// `reason` is included in the log so a future operator can tell the cs_type-specific
    /// cause apart (for example "all sources missing" vs "file unreadable").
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

    /// Computes every sensor's value for this tick and writes them into the device's history,
    /// stamped `timestamp`.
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

    /// Wraps a computed value as the sensor reports it and emits the recovery log line on the
    /// first non-failsafing tick after a failsafe state. Cheap to call on every successful
    /// tick: `HashMap::remove` returns `None` when the id is absent. A result that is not a
    /// number is no reading, so it failsafes instead.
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
                // A sensor is a temp of the device or one of its channels, by its metric.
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

    // Calculates the delta between the minimum and maximum temperature values in the given
    // vector of SourceData.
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

    // Returns the absolute value of the delta.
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

    // Returns 0.0 if the given vector of SourceData is empty.
    #[test]
    #[allow(clippy::float_cmp)]
    fn test_empty_vector() {
        let source_data = vec![];
        let result = CustomSensorsRepo::process_mix_delta(&source_data);
        assert_eq!(result, 0.0);
    }

    // Returns 0.0 if all temperature values in the given vector of SourceData are the same.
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

    // Returns the difference between the only two temperature values in the given vector of
    // SourceData if it contains exactly two elements.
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

    // A scale of 1 must leave temperature results bit-identical to the plain offset the
    // sensor applied before the scale existed. Method: compare bits over a sweep.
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

    // The scale applies before the offset, a negative scale inverts, and the result stays
    // inside the readable temperature range.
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

    // Sum adds every source and ignores the weights. As a temperature it is clamped to
    // the readable range, on both ends.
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

    // No data is 0 for every fold, as it already was for Delta, Avg and Max.
    #[test]
    #[allow(clippy::float_cmp)]
    fn mix_folds_return_zero_without_data() {
        assert_eq!(CustomSensorsRepo::process_mix_min(&[]), 0.0);
        assert_eq!(CustomSensorsRepo::process_mix_max(&[]), 0.0);
        assert_eq!(CustomSensorsRepo::process_mix_delta(&[]), 0.0);
    }

    // Returns the minimum temperature from a vector of temperature data.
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

    // Returns 0 when all temperatures in the vector are 0.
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

    // Returns the only temperature in the vector when there is only one temperature.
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

    // Returns the minimum temperature when there are multiple temperatures in the vector that are the same.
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

    // Returns the maximum temperature value from a vector of SourceData structs with positive
    // values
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

    // Returns 0 when all temperature values in the vector are 0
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

    // Returns the maximum temperature value when all temperature values in the vector are the same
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

    // Returns 0 when the vector is empty
    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_0_when_vector_is_empty() {
        let source_data: Vec<SourceData> = vec![];
        let result = CustomSensorsRepo::process_mix_max(&source_data);
        assert_eq!(result, 0.0);
    }

    // Returns the maximum temperature value when the vector has only one element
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

    // Returns the maximum temperature value when the vector has two elements with different
    // temperature values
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

    // Calculates the weighted average of a list of temperature data with weights.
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

    // Returns the correct weighted average for a list of temperature data with weights.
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

    // Returns 0 when given an empty list of temperature data.
    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_zero_for_empty_list() {
        let source_data = vec![];
        let result = CustomSensorsRepo::process_mix_weighted_avg(&source_data);
        assert_eq!(result, 0.0);
    }

    // Calculates the average temperature correctly when given a vector of valid temperature data.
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

    // Returns 0 when given an empty vector of temperature data.
    #[test]
    #[allow(clippy::float_cmp)]
    fn returns_zero_for_empty_vector() {
        let source_data = vec![];
        let result = CustomSensorsRepo::process_mix_avg(&source_data);
        assert_eq!(result, 0.0);
    }

    // Returns the only temperature value in the vector when given a vector of length 1.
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(
                &test_file,
                b"30000".to_vec(), // millidegree temp
            )
            .await
            .unwrap();
            let cs_name = "test_sensor1".to_string();
            let repo = repo_with(vec![]).await;
            repo.set_custom_sensor(file_sensor(&cs_name, test_file))
                .await
                .unwrap();

            // when:
            tick(&repo).await;

            // then:
            assert_eq!(current_temp_for(&repo, &cs_name), 30.);
        });
    }

    // A failed read emits MISSING_TEMP_FAILSAFE (not 0.) when nothing is held, so a fan curve
    // driven by this sensor reacts to the lost source rather than a fake-cool value. The
    // sensor is also recorded in the failsafing-sensors set so the once-per-occurrence warn
    // fires. The read is planted as the pass would leave it, so no file is involved.
    #[test]
    #[serial]
    fn test_file_temp_status_invalid() {
        cc_fs::test_runtime(async {
            // given:
            let cs_name = "test_sensor1".to_string();
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            let failed = FileReadState::default();
            repo.file_read_state
                .borrow_mut()
                .insert(cs_name.clone(), failed);

            // when:
            let temp = repo.process_file_current(&cs_name, CustomSensorMetric::Temp);

            // then:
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(
                &test_file,
                b"30000".to_vec(), // millidegree temp
            )
            .await
            .unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b" 30000\n\r".to_vec())
                .await
                .unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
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
            // given:
            let test_file = Path::new("/tmp/does_not_exist").to_path_buf();

            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err.to_string().contains("File not found"))
                .unwrap_err());
        });
    }

    /// Goal: a File sensor path that cannot be opened is the client's mistake, answered 400,
    /// not 500. Method: read a name past the filesystem's limit, and a directory.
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(
                &test_file,
                b"-1000".to_vec(), // millidegree temp
            )
            .await
            .unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(
                &test_file,
                b"1000000".to_vec(), // millidegree temp
            )
            .await
            .unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"asdf".to_vec()).await.unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
            assert!(temp_result.is_err());
            assert!(temp_result
                .map_err(|err| err.to_string().contains("invalid digit"))
                .unwrap_err());
        });
    }

    // A number past 32 bits parses now that power values need it, and is refused as a
    // temperature by its range instead of by the parse.
    #[test]
    #[serial]
    fn test_file_temp_invalid_beyond_32_bits() {
        cc_fs::test_runtime(async {
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write_string(&test_file, (i64::from(i32::MAX) + 1).to_string())
                .await
                .unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(
                &test_file,
                b"100000000000000000000000000000000000000000000000000000000000000000000000000"
                    .to_vec(),
            )
            .await
            .unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
            // println!("{temp_result:?}");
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"32.5".to_vec()).await.unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b"".to_vec()).await.unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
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
            // given:
            let dir = tempfile::tempdir().unwrap();
            let test_file = dir.path().join("sensor");
            cc_fs::write(&test_file, b" ".to_vec()).await.unwrap();
            // when:
            let temp_result = CustomSensorsRepo::read_file_value(
                &DeviceIo::default(),
                CustomSensorMetric::Temp,
                &test_file,
            )
            .await;

            // then:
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
            // given:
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

            // when:
            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(parent_sensor)
                .await
                .expect("Failed to set parent sensor");
            let result = repo.set_custom_sensor(grandparent_sensor).await;

            // then:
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
            // given:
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

            // when: A child tries to become a parent/add a child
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

            // then: the refusal names the sensor that reads the child, not the child twice.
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
            // given:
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

            // when:
            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(second_child_sensor)
                .await
                .expect("Failed to set child sensor");
            let result = repo.set_custom_sensor(parent_sensor).await;

            // then:
            assert!(result.is_ok());
        });
    }

    #[test]
    #[serial]
    fn delete_rejected_by_one_parent_leaves_the_others_untouched() {
        // Goal: a delete that a later parent rejects must not have already stripped an
        // earlier one. Method: give the shared child two parents, one that can spare it
        // (two children) and one that cannot (only child). The delete must fail and the
        // two-child parent must still hold both children and both sources, because the
        // config write never ran and the in-memory set must match what is on disk.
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
            // given:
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

            // when:
            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(parent_sensor)
                .await
                .expect("Failed to set parent sensor");
            let result = repo.set_custom_sensor(second_parent_sensor).await;

            // then:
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
            // given:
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

            // when:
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

            // then:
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
            // given:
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

            // when:
            repo.set_custom_sensor(child_sensor)
                .await
                .expect("Failed to set child sensor");
            repo.set_custom_sensor(parent_sensor)
                .await
                .expect("Failed to set parent sensor");
            let result = repo.delete_custom_sensor("child_sensor");

            // then:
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
            // given:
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

            // when:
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

            // then:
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
            // given:
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");

            let mut sensor = mix_sensor("sensor", vec![]);

            // when:
            repo.set_custom_sensor(sensor.clone())
                .await
                .expect("Failed to set child sensor");
            sensor
                .sources_mut()
                .expect("mix sensor has sources")
                .push(SensorSource {
                    weight: 1,
                    device_uid: repo.device_uid.clone(),
                    // itself:
                    name: "sensor".to_string(),
                });
            let result = repo.update_custom_sensor(sensor).await;

            // then:
            assert!(result.is_err());
            assert!(result
                .map_err(|err| err.to_string().contains("cannot have itself as a child"))
                .unwrap_err());
        });
    }

    // Creating a sensor under an id that is already in use is refused, and the refused
    // attempt must not backfill: every history slot keeps exactly one entry for the id.
    #[test]
    #[serial]
    fn test_duplicate_id_is_rejected_before_backfill() {
        cc_fs::test_runtime(async {
            // given:
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices()
                .await
                .expect("Failed to initialize devices");
            repo.set_custom_sensor(mix_sensor("sensor", vec![]))
                .await
                .expect("Failed to set sensor");

            // when:
            let result = repo.set_custom_sensor(mix_sensor("sensor", vec![])).await;

            // then:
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

    // ==================== TimeAverage helper tests ====================

    // Empty slice => None. The caller treats this as a fallback case (emit 0, since the source
    // device is gone). When the source device exists, the slice is always non-empty because
    // status_history is guaranteed filled.
    #[test]
    fn time_average_compute_empty_returns_none() {
        let samples: Vec<f64> = Vec::new();
        assert!(CustomSensorsRepo::compute_time_average(&samples).is_none());
    }

    // Basic arithmetic mean across multiple samples.
    #[test]
    #[allow(clippy::float_cmp)]
    fn time_average_compute_basic_mean() {
        let samples = vec![10.0, 20.0, 30.0, 40.0];
        assert_eq!(
            CustomSensorsRepo::compute_time_average(&samples),
            Some(25.0)
        );
    }

    // Single sample => the sample itself (degenerate but must work, e.g. the very first tick
    // where N=1 makes sense conceptually).
    #[test]
    #[allow(clippy::float_cmp)]
    fn time_average_compute_single_sample() {
        let samples = vec![42.0];
        assert_eq!(
            CustomSensorsRepo::compute_time_average(&samples),
            Some(42.0)
        );
    }

    // window_sample_count: 10s window @ 1s poll = 10 samples.
    #[test]
    fn time_average_window_sample_count_basic() {
        assert_eq!(CustomSensorsRepo::window_sample_count(10, 1.0), 10);
    }

    // window_sample_count: ceiling division — 10s @ 0.3s poll = 34 samples (33.33 rounded up).
    #[test]
    fn time_average_window_sample_count_ceiling() {
        assert_eq!(CustomSensorsRepo::window_sample_count(10, 0.3), 34);
    }

    // window_sample_count never returns 0 — guards against division-by-zero in mean computation
    // even at extreme poll rates (e.g. a 1s window with a 10s poll rate would round down to 0).
    #[test]
    fn time_average_window_sample_count_min_one() {
        assert_eq!(CustomSensorsRepo::window_sample_count(1, 10.0), 1);
    }

    // 300s window @ 1s poll = 300 samples — the upper-bound case the validator allows.
    #[test]
    fn time_average_window_sample_count_max_window() {
        assert_eq!(CustomSensorsRepo::window_sample_count(300, 1.0), 300);
    }

    // The API's own limits meet exactly at the declared ceiling: a 300s window at the
    // fastest allowed 0.5s poll rate is 600 slots, no more.
    #[test]
    fn time_average_window_sample_count_api_maximum_is_the_ceiling() {
        assert_eq!(
            CustomSensorsRepo::window_sample_count(300, 0.5),
            SAMPLE_WINDOW_MAX_SLOTS
        );
    }

    // A hand-edited config.toml bypasses the API's 1..=300 check, so the ceiling has to
    // hold here too: the `debug_assert!` on SampleWindow compiles out of a release build,
    // which would otherwise allocate ~131k slots per sensor for a u16 window.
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

    // ==================== EMA helper tests ====================

    // Empty slice => None. Mirrors compute_time_average's empty contract: callers compose
    // their own collection; an empty result signals "no samples available" and routes to
    // failsafe at the call site.
    #[test]
    fn ema_compute_empty_returns_none() {
        let samples: Vec<f64> = Vec::new();
        assert!(CustomSensorsRepo::compute_ema(&samples, 8).is_none());
    }

    // Single sample => the sample itself (degenerate but must work, e.g. the very first
    // tick where no prior history exists).
    #[test]
    #[allow(clippy::float_cmp)]
    fn ema_compute_single_sample() {
        let samples = vec![42.0];
        assert_eq!(CustomSensorsRepo::compute_ema(&samples, 8), Some(42.0));
    }

    // Constant-value input => the EMA collapses to that constant exactly. Verifies the
    // recurrence is idempotent on a flat signal regardless of period.
    #[test]
    #[allow(clippy::float_cmp)]
    fn ema_compute_constant_input_returns_constant() {
        let samples = vec![50.0; 20];
        assert_eq!(CustomSensorsRepo::compute_ema(&samples, 10), Some(50.0));
    }

    // Step input from 0 to 100 over a long history: the EMA must converge upward toward
    // 100 but stay strictly below the latest sample (the recurrence is asymptotic, not
    // overshooting). Catches sign or operand-order flips in the mul_add update.
    #[test]
    fn ema_compute_step_input_converges_below_target() {
        let mut samples = vec![0.0; 50];
        samples.extend(std::iter::repeat_n(100.0, 50));
        let result = CustomSensorsRepo::compute_ema(&samples, 5).unwrap();
        // After 50 samples of "100" with period 5, EMA should be very close to 100 but not
        // exceed it — single EMA cannot overshoot a bounded input.
        assert!(
            result > 95.0,
            "EMA should converge close to 100, got {result}"
        );
        assert!(
            result < 100.0,
            "single EMA must not overshoot input, got {result}"
        );
    }

    // Period 1 => alpha = 1.0 => the EMA is the most recent sample with no smoothing at
    // all. This is the upper-alpha edge of the recurrence and a useful regression check
    // that the algorithm reduces to identity at period 1.
    #[test]
    #[allow(clippy::float_cmp)]
    fn ema_compute_period_one_is_latest_sample() {
        let samples = vec![10.0, 20.0, 30.0, 40.0];
        assert_eq!(CustomSensorsRepo::compute_ema(&samples, 1), Some(40.0));
    }

    // Order matters: reversing the sample order produces a different EMA because recent
    // samples weigh more. Guards against accidental order-invariance refactors that would
    // make EMA behave like TimeAverage.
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
        // Ascending data: most recent sample is the highest, EMA pulls up toward it.
        // Descending data: most recent sample is the lowest, EMA pulls down toward it.
        assert!(ema_ascending > ema_descending);
    }

    // ==================== failsafe state tracking helpers ====================

    // note_failsafing_sensor returns true only on the first insert per sensor id.
    // Subsequent inserts of an existing key return false and must NOT overwrite the
    // stored reason: the reported reason stays the one from the logged transition.
    // The bool is what gates the once-per-occurrence warn log so the caller can
    // distinguish "newly entered failsafe" from "already failsafing".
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

    // clear_failsafing_sensor returns true only when the sensor was actually in the
    // failsafing set. Calling clear on a sensor that is not failsafing is a no-op
    // and returns false, which is the gate the caller uses to skip the recovery
    // info log on the common (already-fine) path.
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

    // ==================== integration tests: failsafe substitution ====================

    /// Builds a mock source device whose `status_history` is filled with as many ticks as
    /// the repo's poll-rate-derived stack size: older positions are zeroed copies of the
    /// given temps (matching `Device::initialize_status_history_with`'s semantics) and the
    /// most recent tick carries the real values. Returns `(uid, device_lock)` ready to pass
    /// into `CustomSensorsRepo::new`'s `all_other_devices` argument.
    fn make_mock_source_device(temps: Vec<TempStatus>) -> (UID, DeviceLock) {
        make_mock_source_device_at(temps, 1.0)
    }

    /// `make_mock_source_device` with a history sized for `poll_rate`.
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

    /// Reads the latest temp the Custom Sensors device is reporting for `cs_id`.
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

    // A tick's entry carries the tick's timestamp, the one instant the main loop takes for
    // every device, rather than the moment this repository happened to run.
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

    // Mix sensor pointing at a non-existent source device short-circuits to
    // MISSING_TEMP_FAILSAFE on the live tick (any-miss-fails-the-sensor per Q6c) and is
    // recorded in the failsafing-sensors set so the once-per-occurrence warn fires.
    // A missing source DEVICE is what production-relevant cases look like (device removed
    // mid-session); a present-device-with-missing-temp_name is rejected at backfill time
    // by process_custom_sensor_data_indexed and so cannot reach the live path.
    #[test]
    #[serial]
    fn mix_sensor_with_missing_source_emits_failsafe_on_live_tick() {
        cc_fs::test_runtime(async {
            let test_config = Rc::new(Config::init_default_config().unwrap());
            let mut repo = CustomSensorsRepo::new(test_config, vec![], test_overrides()).unwrap();
            repo.initialize_devices().await.unwrap();
            // No source device registered; the device_uid here is unknown to the repo.
            let sensor = mix_sensor(
                "mix1",
                vec![temp_source("nonexistent_device_uid", "any_temp")],
            );

            // Backfill skips a missing source device and falls through to the empty
            // source_data dummy (0); set_custom_sensor therefore succeeds.
            repo.set_custom_sensor(sensor).await.unwrap();
            repo.update_statuses(Local::now()).unwrap();

            assert!((current_temp_for(&repo, "mix1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("mix1"));
        });
    }

    /// Goal: once warm, a tick of Mix sensors allocates nothing: the values and their ids are
    /// kept across ticks, and each sensor's sources are gathered into a kept buffer. Method: two
    /// Mix sensors over a source device's temps, ticked twice to warm, then a third counted.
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

    /// Goal: the first tick after a windowed sensor is created pushes onto the handed-over
    /// backfill window instead of reseeding one, so it allocates nothing. Method: windowed
    /// sensors over an external and a child source created partway through a run, the tick's
    /// value buffer and the device's stats keys warmed as a warm tick leaves them, then that
    /// first tick counted.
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

    /// Goal: a File sensor's read bookkeeping copies its id only when the sensor is first
    /// tracked. Method: record a good read, then count a second one and a tolerated failure.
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

    // Mix sensor with all sources present emits the real Max value and does not enter the
    // failsafing set. Regression check that the happy path is unaffected by the refactor.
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

            // Max(70, 60) = 70
            assert!((current_temp_for(&repo, "mix1") - 70.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("mix1").not());
        });
    }

    /// Pushes `count` source entries, with `cpu` at `temp` or without it.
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

    // A source that stops reporting partway through the history is backfilled as the live
    // sensor would have reported it: the last value held for `MISSING_STATUS_THRESHOLD`
    // entries, then the failsafe, then real values again once the source returns.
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

    // A source first reported recently no longer refuses the sensor. Entries from before it
    // existed have nothing to hold, so they carry the failsafe, as a live tick would.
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

    // Mix-Delta with one missing source: today's old behavior would silently emit 0 (delta
    // over a one-element [70] = 0). The refactor short-circuits to failsafe so the
    // delta-driven control logic reacts. This is the case Q6c was specifically built for.
    // The second source uses a non-existent device_uid so backfill skips it (rather than
    // erroring on a present device with an unknown temp_name).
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

    // Offset sensor with source missing: arithmetic substitution would emit
    // (100 + offset).clamp(0, 150) which is *not* the failsafe value. Short-circuit
    // ensures the actual MISSING_TEMP_FAILSAFE reaches the consuming control logic.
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

            // -25 offset on the failsafe would have been 75 under arithmetic substitution;
            // short-circuit must produce exactly MISSING_TEMP_FAILSAFE.
            assert!((current_temp_for(&repo, "off1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("off1"));
        });
    }

    // TimeAverage with no collectible samples (source's history has no matching temp_name):
    // process_time_average_current's compute_time_average returns None and emits failsafe.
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

    // EMA with no collectible samples (source's history has no matching temp_name):
    // process_ema_current's compute_ema returns None and emits failsafe — same contract as
    // TimeAverage so a missing source produces a single warning rather than a misleading
    // value drifting through the EMA recurrence.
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

    // EMA with window_seconds == 0 is an invariant break (validator enforces 1..=300), but
    // the live path defensively emits failsafe and logs error per tick. Direct injection
    // bypasses the set_custom_sensor backfill which would also debug_assert on the zero.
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

    // EMA with present source emits a bounded real value and does not enter failsafe.
    // make_mock_source_device's history is zeros except the most recent tick (carries the
    // 70.0); the EMA over those last 10 samples is therefore < 70 but > 0. Exact-value
    // correctness is covered by the compute_ema unit tests; this test only verifies the
    // live integration path runs cleanly on a healthy source.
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

    // TimeAverage with window_seconds == 0 is an invariant break (validator enforces
    // 1..=300), but the live path defensively emits failsafe and logs error per tick.
    // Bypasses set_custom_sensor because that path's debug_assert on window_seconds >= 1
    // would panic on 0; we inject the sensor directly to exercise the live defensive path.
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
            // Direct injection bypasses validation and backfill; we only exercise the live
            // path here.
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

    // File sensor entering failsafe and recovering: write valid file, run a live tick,
    // delete the file, exhaust the tolerance window (the held value is emitted until the
    // failure run passes MISSING_STATUS_THRESHOLD), then confirm failsafe + set entry, and
    // finally restore the file with a new value and confirm recovery.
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

            // Tick 1: file readable, real value
            tick(&repo).await;
            assert!((current_temp_for(&repo, "file1") - 45.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("file1").not());

            // Remove the file. Reads inside the tolerance window hold the last good value
            // rather than commanding a fan curve to 100 C on one unlucky read.
            cc_fs::remove_file(&test_file).await.ok();
            for _ in 0..MISSING_STATUS_THRESHOLD {
                tick(&repo).await;
                assert!((current_temp_for(&repo, "file1") - 45.0).abs() < f64::EPSILON);
                assert!(repo.failsafing_sensors.borrow().contains_key("file1").not());
            }

            // One more failure passes the threshold: now it failsafes, and the repository
            // must report the ref with the reason from the entry transition.
            tick(&repo).await;
            assert!(
                (current_temp_for(&repo, "file1") - MISSING_TEMP_FAILSAFE).abs() < f64::EPSILON
            );
            assert!(repo.failsafing_sensors.borrow().contains_key("file1"));
            let refs = repo.failsafing();
            assert_eq!(refs.len(), 1);
            assert_eq!(refs[0].name, "file1");
            assert_eq!(refs[0].reason, "file unreadable");

            // Restore the file with a new value: next tick recovers.
            cc_fs::write(&test_file, b"55000".to_vec()).await.unwrap();
            tick(&repo).await;
            assert!((current_temp_for(&repo, "file1") - 55.0).abs() < f64::EPSILON);
            assert!(repo.failsafing_sensors.borrow().contains_key("file1").not());
        });
    }

    // Goal: the reporter's actual symptom. Their script rewrites the file, so reads land
    // mid-truncate and each one used to command 100 C for a tick. Method: one good tick,
    // one failed read, assert the held value is emitted and no failsafe is entered.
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

    // Goal: negative space for the tolerance window. A sensor that has never read
    // successfully has nothing to hold, so it must failsafe on its first failed tick
    // instead of reporting a stale-but-plausible value it never had. Adding a sensor reads
    // its file, so only a stored sensor can start without a good read. Method: store a
    // sensor whose file is absent, then start the repository.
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

    // Goal: a stored File sensor whose file is readable reports its value in the first
    // status after startup, before any tick has read it. Method: store a sensor whose file
    // exists, then start the repository.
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

    // Goal: the window is a run of CONSECUTIVE failures, not a lifetime budget. A flapping
    // writer must not eventually exhaust it. Method: fail almost to the threshold, succeed
    // once, then fail again and assert the held value is still emitted.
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
            // A good read clears the run.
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

    // delete_custom_sensor must drop the sensor's id from failsafing_sensors so a future
    // sensor reusing the same id starts fresh and its first failsafe entry logs cleanly.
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
            // Plant a failsafing-state entry directly to simulate the sensor having entered
            // failsafe at some prior point.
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

    // update_custom_sensor must drop the prior failsafing-state entry so a reconfigured
    // sensor starts fresh; if it failsafes on the next tick the warn log fires for the
    // newly configured cause rather than being suppressed by the stale flag.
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

            // Update with the same content; the cleanup hook must drop the failsafing entry.
            repo.update_custom_sensor(sensor).await.unwrap();

            assert!(repo
                .failsafing_sensors
                .borrow()
                .contains_key("to_update")
                .not());
        });
    }

    // Backfill of a brand-new Mix sensor with a missing source must keep emitting 0 in
    // status_history (the historical placeholder), not MISSING_TEMP_FAILSAFE. Backfill is
    // out of scope for the safety contract (Q2a) and substituting failsafe in history would
    // create phantom 100°C spikes at sensor-creation time on charts. Uses a non-existent
    // device_uid so backfill skips the source and falls through to the empty-source_data
    // dummy push (0); a present-device-with-missing-temp_name would error at backfill.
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

            // set_custom_sensor only does backfill via process_custom_sensor_data_indexed.
            // We do NOT call update_statuses here, so the live path is never exercised.
            repo.set_custom_sensor(sensor).await.unwrap();

            // status_history entries for mix_bf (all backfilled) must be 0, not failsafe.
            // The sensor must NOT be in the failsafing set: backfill bypasses emit_failsafe.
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

    // ============== integration tests: windowed sensors (TimeAverage / EMA) ==============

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

    /// Pushes one new tick onto the mock source device: `Some` publishes the temp, `None`
    /// publishes a status without it (a gap tick).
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

    /// The pre-window algorithm: a full newest-first rescan of the device's history, over
    /// at most its newest `reading_count` entries. Used as the bit-exact reference the
    /// rolling windows must reproduce every tick. The caller counts the readings it pushed
    /// since init, so the init padding before them stays out of the window.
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

    // The rolling windows must reproduce the old full-rescan outputs bit-for-bit, for
    // external and child sources alike. Drives ticks with a varied temp stream at window
    // sizes 1, 5, and 300 (poll rate 1.0, so sample_count == window_seconds) and compares
    // every tick's TimeAverage and EMA emissions, via to_bits, against the pre-window
    // algorithm re-run over the same history. Child sources go through a Mix child so the
    // parent windowed sensors read this tick's custom_temps; their post-tick reference is
    // the Custom Sensors device's own history, whose newest entry is the current tick.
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

    // A tick where the source publishes no reading must shrink the effective window
    // (matching the old skip-absent walk), never inject a sentinel; a fully absent window
    // must failsafe. Interleaves gap ticks with real ones asserting reference equality,
    // then drains the window with gaps and asserts MISSING_TEMP_FAILSAFE plus the recorded
    // reason.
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
            // Drain the whole window with gaps: all-None slots must failsafe.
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

    // Changing a sensor's window must rebuild its state from history so the next tick is
    // output-identical to a from-scratch computation at the new size.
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

    // A removed (unknown) source device must failsafe immediately and drop any window
    // state, so a returning device reseeds instead of averaging stale samples.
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

    // Invalidation must always be output-safe: clearing all window state mid-stream and
    // continuing must still match the from-scratch reference on the very next tick.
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
    // mid-sleep. Warms a window, zeroes histories with no prepare_for_sleep call, then checks
    // the windows and the reading count restart with the history.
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

    // At startup every source history is init padding plus one reading. Windowed sensors
    // must start from that reading, not average the padding and climb from zero. Loads an
    // EMA and a TimeAverage from config as the daemon does, then holds the source steady
    // through a full window and checks both report the source on every tick.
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
    // wake must skip that padding too. Warms external and child-source windowed sensors at
    // 40, zeroes histories as the engine does on wake with no sleep seen, then checks the
    // first tick after reports the new 55.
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

    // A windowed sensor created soon after startup back-fills the hour of history. Over the
    // source's init padding it must show the same placeholder zero, not the failsafe a
    // window with no readings would give. Creates an EMA right after init and reads its
    // back-filled column at the oldest and newest entries.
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

    // A new windowed sensor's backfill slides one window down the history, so every entry
    // must match a fresh rescan of the window ending there: the placeholder zero over init
    // padding, then the TimeAverage or EMA of the readings in the window. Pushes a varied
    // stream with gaps shorter than the window, creates both sensors, and compares each
    // back-filled entry bit for bit with the rescan.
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

    // The backfill's window ends at the newest entry, so it becomes the live window instead
    // of the first tick reseeding one. Creates windowed sensors over an external and a child
    // source partway through a run, checks each window was handed over full, then ticks and
    // compares the outputs bit for bit with the from-scratch rescan.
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

    // A source whose history is not as long as the Custom Sensors device's does not end the
    // backfill's window at its newest entry, so the window is not handed over and the first
    // tick reseeds from the source's newest readings. Uses a source sized for a 2.0 poll rate.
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

    // The window length is bounded by its sample_count on every tick of a long run
    // (backstop for the push/evict logic; the code also debug_asserts it).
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

    // ==================== Channel metric tests ====================

    /// A source device with a fan (rpm and duty), a frequency and a power channel. Its
    /// history is as long as the repo's, so a backfill can read every entry.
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

    /// The channel the Custom Sensors device currently reports for `cs_id`.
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
    // 438. The sensor is a channel of the device carrying only rpm, with an info-only
    // channel info, and is no temp anywhere.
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

    // Each metric reads its own value of the source channel and reports it in its own field:
    // duty and rpm come off the same fan channel without mixing.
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

    // Total power: a Sum over the power channels of two devices. A sum of a non-temperature
    // metric is not held to the temperature range.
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

    // Results are bounded to what the status can carry: a duty stays a percentage, rpm is
    // whole and never negative, power never negative. Halves round away from zero.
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

    // The pure bounds, including a result that left the numbers: no reading at all.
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

    // A lost source reports the metric's failsafe, zero for every non-temperature metric,
    // and the sensor is recorded as failsafing. A later reading recovers it.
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

    // A channel that does not report the sensor's metric is no source: creating a power
    // sensor on a fan channel is refused, and leaves no trace on the device.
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

    // The windowed sensors average a channel metric like a temperature: the mean of the
    // window for Time Average, an EMA for the other, each reported as a whole rpm.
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

    // A parent reads its child's value of this tick as the status reports it. A child of
    // another metric is no source, so such a parent cannot be created.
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

    // A new channel sensor gets exactly one entry in every history slot, a temperature
    // sensor beside it stays among the temps, and deleting the channel sensor removes it
    // from the history and the device info.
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

    // A stored channel sensor comes back on startup as a channel of the device, with its
    // history shaped for it from the first status on.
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

    // The health registry is told what kind of node is failsafing: a temperature sensor is a
    // temp of the device, a sensor of any other metric one of its channels.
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

    // A sensor's metric is fixed: an update naming another metric is refused before
    // anything changes, and an update keeping it goes through.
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

    // A parent and its child share a metric. An update cannot point a sensor at a child of
    // another metric, which the creation backfill would not have caught.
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

    // ==================== label tests ====================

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
        // Goal: a refusal tells the user which sensors it is about in the names they gave
        // them, as an id means nothing to them. Method: name a parent and its child, ask
        // the child to take a source of its own, read the refusal.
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
        // Goal: creating a sensor on a source that reports no such value says which source,
        // by the device name the user set and not by its uid. Method: rename a device, ask
        // for a temp it does not have.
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
        // Goal: the failsafe reason is shown in the UI, so it names the lost source as the
        // user named it. Method: a sensor on a renamed temp of a renamed device, the temp
        // stops reporting, read the reason after a tick.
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
        // Goal: a log line about a lost source keeps the device and channel names the
        // config file holds beside the user's own. Method: rename a device and its temp,
        // read the source's log name, then that of a source on a device nothing knows.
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
        // Goal: a log line names a sensor as the user does and keeps the id, which is what
        // the config file holds. Method: name one of two sensors, read both log names.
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
        // Goal: only a parent with no other source stands in the way of a delete, and the
        // user is told which one by its label. Method: one child under a parent that reads
        // it alone and under one that reads a device temp too; then a sensor nothing reads.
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
        // Goal: a parent that reads a device besides the deleted sensor keeps working on
        // the device alone, in memory and in the config. Method: a parent on a device temp
        // and one child, delete the child, read the parent's sources and its next value.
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

    // ==================== File per metric tests ====================

    // Each metric's file holds a whole number in its hwmon unit and converts to the status
    // unit: millidegrees, pwm, rpm, hertz and microwatts.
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

    // A negative number, or one past the metric's range, is no reading for any metric.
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

    // A File sensor of a channel metric reports its file's value as a channel: a frequency
    // in hertz rounds to whole megahertz. When the file goes away the last value is held for
    // the tolerance window, then the zero failsafe takes over.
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

    // A File sensor is checked against its own metric when created: a pwm file holding a
    // number past 255 is refused for a duty sensor, though it is a fine rpm.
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

    /// Polls `future` once, leaving it where it stopped.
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

    // Goal: the check reads on create and update run on a worker of their own, not the shared
    // File worker, so a file that blocks costs only that request and never the File sensors
    // already ticking. Method: wedge the File worker, then repoint a sensor and create one, and
    // require both to succeed with nothing reaching the wedged worker's queue. Gated: the check
    // worker is a real thread.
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

    /// Check workers `start_wedged_check_worker` started.
    fn check_workers_started() -> usize {
        CHECK_QUEUES.with_borrow(Vec::len)
    }

    /// A started repository whose File reads and check reads are both on wedged workers.
    async fn repo_with_wedged_checks(dir: &Path) -> (CustomSensorsRepo, mpsc::Receiver<Request>) {
        CHECK_QUEUES.with_borrow_mut(Vec::clear);
        let (mut repo, rx) = repo_with_wedged_file(dir, "45000").await;
        repo.start_check_worker = start_wedged_check_worker;
        (repo, rx)
    }

    // Goal: repeated checks of a file that never answers park at most `CHECK_WORKERS_MAX`
    // workers, and past that a check fails without a read. Method: wedge every check worker,
    // run checks past the cap, and count the workers started and the reads queued.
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

    // Goal: the cap counts workers still parked, not workers ever started, so checks that were
    // only slow cannot lock checks out until a restart. Method: park workers up to the cap, let
    // one of them exit as a worker whose read returned does, and check again.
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

    // Goal: checks that stall together on one worker replace it once, not once each. Method:
    // run several checks at once on a wedged check worker, then one more, and count starts.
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

    // Goal: when the check worker cannot start, the check fails rather than reading on the
    // main thread. Method: refuse every check worker, create a File sensor over a readable,
    // valid file, and require the create to fail with no worker counted or kept.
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

    // Goal: a read that has not landed by the snapshot is a miss like a failed read: held for
    // the tolerance window, then the failsafe. Method: one good tick, then keep a read pass in
    // flight on a queue nobody drains and take snapshots past the threshold.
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

    // Goal: while a pass is in flight, the next one must not queue a second read behind the
    // file that has not answered. Method: keep one pass in flight on a queue nobody drains,
    // run another to its end, and count what reached the queue.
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

    // Goal: shutdown must not wait out a read that never lands, or the main loop's scope stays
    // open past liqctld's grace window. Method: keep a pass in flight on a queue nobody
    // drains, abort, and poll the pass again.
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

    // Goal: the File worker going unreachable and answering again must each be announced once,
    // not on every pass. Method: time a wedged worker out to the threshold one pass at a time,
    // run a pass it refuses, then let a probe through and answer it.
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

    // Goal: a sensor added or repointed between ticks must report its file on its first
    // snapshot, before any read pass included it, instead of failsafing. Method: add a sensor
    // and take a snapshot with no read pass, then repoint it at another file and do the same.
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

    // Goal: a read pass that began before the sensors changed must not deliver into the new
    // set, as its read may be of a file the sensor no longer names. Method: keep the list a
    // pass would hold, change the sensors, then deliver a read against the old and new lists.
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

    /// A started repository whose File sources are read on a worker thread.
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

    // Goal: on the worker thread, each poll reads the file as it is now. Method: start a
    // repository with isolated reads, add a File sensor, rewrite the file in place and poll.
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

    // Goal: a file replaced by rename, as editors and scripts write it, must be read on the
    // next poll: File sources are read uncached, never through a held descriptor. Method:
    // start a repository with isolated reads, add a File sensor, rename a new file over it
    // and poll.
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

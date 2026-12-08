// SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::config::Config;
use crate::device::health::FailsafeRef;
use crate::device::{
    ChannelExtensionNames, ChannelKind, ChannelStatus, DeviceInfo, DeviceType, DeviceUID, Status,
    StatusWriter, TempStatus, UID,
};
use crate::diagnostics::support::HardwareSupportController;
use crate::grpc_api::device_service::v1::health_response;
use crate::overrides::OverridesController;
use crate::repositories::device_summary;
use crate::repositories::failsafe::{self, FailsafeStatusData};
use crate::repositories::repository::{DeviceList, DeviceLock, Repository};
use crate::repositories::service_plugin::client;
use crate::repositories::service_plugin::client_proxy::DeviceServiceClientHandle;
use crate::repositories::service_plugin::plugin_controller::{
    remove_runtime_services, remove_service, secure_plugin_files,
};
use crate::repositories::service_plugin::service_management::manager::{
    Manager, ServiceDefinition, ServiceManager, ServiceStatus,
};
use crate::repositories::service_plugin::service_management::{
    delete_plugin_user, ServiceId, ServiceIdExt,
};
use crate::repositories::service_plugin::service_manifest::{EnvVar, ServiceManifest, ServiceType};
use crate::repositories::utils::apply_device_command_delay;
use crate::rt::{sleep, sleep_until};
use crate::setting::{CCDeviceSettings, LcdSettings, LightingSettings, TempSource};
use crate::{cc_fs, ENV_CC_LOG};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use chrono::{DateTime, Local};
use futures_util::future::join_all;
use log::{debug, error, info, trace, warn, LevelFilter};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::ops::Not;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use toml_edit::DocumentMut;

pub type ServiceDeviceID = String;

use crate::paths;
pub const SERVICE_MANIFEST_FILE_NAME: &str = "manifest.toml";
pub const CC_PLUGIN_USER: &str = "cc-plugin-user";
const TIMEOUT_SERVICE_START_SECONDS: usize = 5;
const TIMEOUT_SERVICE_CONNECTION_SECONDS: usize = 10;
const TIMEOUT_API_UP_SECONDS: u64 = 60; // We have a 30-second max startup delay
/// Spacing between health attempts while a plugin comes up, so that
/// `TIMEOUT_SERVICE_START_SECONDS` attempts really do span that many seconds.
const HEALTH_RETRY_DELAY: Duration = Duration::from_secs(1);
// The give-up message names seconds, so any other spacing puts it at odds with the
// attempt count.
const _: () = assert!(HEALTH_RETRY_DELAY.as_secs() == 1);

/// What all plugin LCD calls share once the daemon is stopping, so that the shutdown images of
/// silent plugins cannot run the stop past `TimeoutStopSec`, which would cost the fans their reset.
/// The first such call starts the clock, so that time spent on other repositories' images is not
/// charged to the plugins.
const LCD_STOP_BUDGET: Duration = Duration::from_secs(2);
const _: () = assert!(LCD_STOP_BUDGET.as_secs() == 2);

#[derive(Debug)]
struct DeviceServiceConnection {
    id: ServiceId,
    version: String,
    client: DeviceServiceClientHandle,
}

pub struct ServicePluginRepo {
    config: Rc<Config>,
    overrides: Rc<OverridesController>,
    service_manager: Manager,
    api_up_token: CancellationToken,
    reset_plugin_user: bool,
    services: HashMap<ServiceId, (Option<Rc<DeviceServiceConnection>>, ServiceManifest)>,
    /// Filled by the plugin controller with the plugins it finds after startup, and those
    /// whose manifest gained a service since. `services` knows neither.
    runtime_plugins: Rc<RefCell<Vec<ServiceManifest>>>,
    devices: HashMap<DeviceUID, (DeviceLock, Rc<DeviceServiceConnection>)>,
    /// Registry the channel verdicts are published to.
    hardware_support: Option<Rc<HardwareSupportController>>,
    preloaded_statuses: RefCell<HashMap<DeviceUID, PreloadData>>,
    failsafe_statuses: RefCell<HashMap<DeviceUID, FailsafeStatusData>>,
    disabled_channels: HashMap<DeviceUID, HashSet<String>>,
    /// Cached per-device command delay in milliseconds. Loaded at startup from config.
    device_delays: HashMap<DeviceUID, u16>,
    /// Cancelled by `abort_pending`, so a call to a silent plugin cannot hold the main loop's
    /// scope open: no repository shuts down until that scope ends.
    abort_token: CancellationToken,
    /// When `LCD_STOP_BUDGET` runs out. Set by the first LCD call to see the abort.
    lcd_stop_deadline: Cell<Option<Instant>>,
}

/// The last preloaded status per device, kept as an upsert cache so a sensor
/// missing from one poll keeps its last-known-good value (the per-channel
/// staleness path substitutes a failsafe only after the threshold). Vec-backed
/// because `tick_per_channel_staleness` operates on `&mut Vec`.
#[derive(Debug, Default)]
struct PreloadData {
    channels: Vec<ChannelStatus>,
    temps: Vec<TempStatus>,
}

impl PreloadData {
    /// Writes every cached value into `writer`'s entry.
    fn write_to(&self, writer: &mut StatusWriter<'_>) {
        writer.write_all(&self.temps, &self.channels);
    }
}

/// Times a write the plugin answered. A failed one only says how long the daemon waited.
fn record_write_time<T, E>(
    device_lock: &DeviceLock,
    write_started: Instant,
    result: &Result<T, E>,
) {
    if result.is_ok() {
        let write_time = write_started.elapsed();
        device_lock.borrow().write_time.record(write_time);
    }
}

/// Replace-or-append a fresh channel reading into the upsert cache.
fn upsert_channel(channels: &mut Vec<ChannelStatus>, fresh: ChannelStatus) {
    if let Some(entry) = channels.iter_mut().find(|c| c.name == fresh.name) {
        *entry = fresh;
    } else {
        channels.push(fresh);
    }
}

/// Mirror of `upsert_channel` for temps.
fn upsert_temp(temps: &mut Vec<TempStatus>, fresh: TempStatus) {
    if let Some(entry) = temps.iter_mut().find(|t| t.name == fresh.name) {
        *entry = fresh;
    } else {
        temps.push(fresh);
    }
}

/// Emits the one-shot logs at the per-channel failsafe engage / recover edges.
/// `device_name` is called only for a transition: formatting the name allocates, and most ticks
/// have none.
fn log_failsafe_transition(
    device_name: impl Fn() -> String,
    newly_failsafing: bool,
    just_recovered: bool,
) {
    if newly_failsafing {
        error!(
            "Significant issue retrieving status for device: {}. \
             Substituting failsafe values for stale sensors.",
            device_name()
        );
    }
    if just_recovered {
        info!(
            "Recovered from failsafe for device: {}. \
             Resuming normal status reads.",
            device_name()
        );
    }
}

/// Builds the failsafe seed for a device from its full declared sensor set.
///
/// The Monitoring panel lists sensors from `info`, and a plugin may declare a
/// sensor in `info` yet omit it from a status read, so seeding from the initial
/// read alone (as this repo once did) leaves such sensors unprotected. Here the
/// real initial readings win for field shape, and every remaining `info` temp
/// and value channel is filled with a stub so all of them get a failsafe entry.
///
/// Lighting and LCD channels carry no readable metric and are excluded, matching
/// what the panel monitors. A value channel's metric shape (rpm/duty/freq/watts)
/// is only known from a real read, so a channel absent from the initial read
/// seeds a name-only stub rather than inventing a wrong metric.
fn synthesize_failsafe_seed(
    info: &DeviceInfo,
    channel_statuses: &[ChannelStatus],
    temp_statuses: &[TempStatus],
) -> (Vec<ChannelStatus>, Vec<TempStatus>) {
    let mut channels = channel_statuses.to_vec();
    for (name, channel_info) in &info.channels {
        match channel_info.kind {
            ChannelKind::Lighting(_) | ChannelKind::Lcd { .. } => continue,
            ChannelKind::Speed(_) | ChannelKind::InfoOnly => {}
        }
        if channels.iter().any(|c| &c.name == name) {
            continue;
        }
        channels.push(ChannelStatus {
            name: name.clone(),
            ..Default::default()
        });
    }
    let mut temps = temp_statuses.to_vec();
    for name in info.temps.keys() {
        if temps.iter().any(|t| &t.name == name) {
            continue;
        }
        temps.push(TempStatus {
            name: name.clone(),
            temp: 0.0,
        });
    }
    (channels, temps)
}

impl ServicePluginRepo {
    pub fn new(
        config: Rc<Config>,
        api_up_token: CancellationToken,
        reset_plugin_user: bool,
        overrides: Rc<OverridesController>,
    ) -> Result<Self> {
        let service_manager = Manager::detect()?;
        Ok(Self {
            config,
            overrides,
            service_manager,
            api_up_token,
            reset_plugin_user,
            services: HashMap::new(),
            runtime_plugins: Rc::new(RefCell::new(Vec::new())),
            devices: HashMap::new(),
            hardware_support: None,
            preloaded_statuses: RefCell::new(HashMap::new()),
            failsafe_statuses: RefCell::new(HashMap::new()),
            disabled_channels: HashMap::new(),
            device_delays: HashMap::new(),
            abort_token: CancellationToken::new(),
            lcd_stop_deadline: Cell::new(None),
        })
    }

    /// Attaches the hardware-support registry. `None` in tests, which simply
    /// skips publishing.
    #[must_use]
    pub fn with_hardware_support(
        mut self,
        hardware_support: Rc<HardwareSupportController>,
    ) -> Self {
        self.hardware_support = Some(hardware_support);
        self
    }

    /// Publishes whether each channel can be driven. This repository has no
    /// sysfs-level evidence, so the verdict carries none: an unexplained
    /// "not controllable" is honest, invented measurements are not.
    fn publish_channel_drivability(&self) {
        let Some(hardware_support) = self.hardware_support.as_ref() else {
            return;
        };
        for (device_uid, (device_lock, _)) in &self.devices {
            let device = device_lock.borrow();
            hardware_support.record_device_channels(device_uid, &device.info);
            // Enabled by construction: a disabled device never reaches this map.
            hardware_support.record_device_summary(
                device_uid,
                crate::diagnostics::report::DeviceSummary::from_device(&device, true),
            );
        }
    }

    fn load_device_delays(&mut self) {
        for uid in self.devices.keys() {
            let delay_millis = self
                .config
                .get_cc_settings_for_device(uid)
                .ok()
                .flatten()
                .map_or(0, |s| s.extensions.delay_millis);
            if delay_millis > 0 {
                self.device_delays.insert(uid.clone(), delay_millis);
            }
        }
    }

    /// Log form of a device name with the user override applied; the UID
    /// stands in when the device is not (yet) registered.
    fn log_device_name(&self, device_uid: &UID) -> String {
        let raw_name = self.devices.get(device_uid).map_or_else(
            || device_uid.clone(),
            |(device, _)| device.borrow().name.clone(),
        );
        self.overrides.log_device_name(device_uid, &raw_name)
    }

    fn device_delay(&self, device_uid: &UID) -> u16 {
        self.device_delays.get(device_uid).copied().unwrap_or(0)
    }

    async fn find_service_manifests() -> HashMap<ServiceId, ServiceManifest> {
        if let Err(err) = paths::ensure_plugins_dir().await {
            error!("Error setting up plugins directory: {err}");
            return HashMap::new();
        }
        Self::find_service_manifests_in(paths::plugins_dir()).await
    }

    /// Every manifest under `plugins_dir` that reads, parses and validates.
    ///
    /// A plugin that fails any of those is logged with its path and the reason, and then
    /// skipped. One bad manifest must never keep the others from loading: plugins are
    /// independent of each other, and the daemon's own fan control depends on none of
    /// them. The directory is a parameter so this rule can be tested without touching the
    /// real plugins directory.
    pub async fn find_service_manifests_in(
        plugins_dir: &Path,
    ) -> HashMap<ServiceId, ServiceManifest> {
        let (services, problems) = Self::scan_service_manifests_in(plugins_dir).await;
        for problem in &problems {
            error!("{problem}");
        }
        services
    }

    /// As `find_service_manifests_in`, but hands back why each skipped plugin was skipped
    /// instead of logging it: a caller that scans again and again knows which are news.
    pub async fn scan_service_manifests_in(
        plugins_dir: &Path,
    ) -> (HashMap<ServiceId, ServiceManifest>, Vec<String>) {
        let mut services = HashMap::new();
        let mut problems = Vec::new();
        let Ok(dir_entries) = cc_fs::read_dir(plugins_dir) else {
            problems.push(format!(
                "Error reading plugins directory: {}",
                plugins_dir.display()
            ));
            return (services, problems);
        };
        // cycle through subdirectories looking for a manifest.toml file
        for entry in dir_entries {
            let Ok(dir_entry) = entry else {
                continue;
            };
            let path = dir_entry.path();
            if path.is_dir().not() {
                continue;
            }
            if path.join(SERVICE_MANIFEST_FILE_NAME).exists().not() {
                continue;
            }
            let manifest = match Self::read_manifest(&path).await {
                Ok(manifest) => manifest,
                Err(err) => {
                    problems.push(format!("{err:#}"));
                    continue;
                }
            };
            if services.contains_key(&manifest.id) {
                problems.push(format!(
                    "Service Name {} already registered. Skipping {}",
                    manifest.id,
                    path.display()
                ));
                continue;
            }
            services.insert(manifest.id.clone(), manifest);
        }
        (services, problems)
    }

    /// The manifest in one plugin folder, or why it cannot be used.
    ///
    /// Each error names the file and keeps its cause: a permission problem, a syntax error
    /// with its line and column, and a rejected value all need different fixes.
    pub async fn read_manifest(plugin_dir: &Path) -> Result<ServiceManifest> {
        let manifest_file = plugin_dir.join(SERVICE_MANIFEST_FILE_NAME);
        let content = cc_fs::read_txt(&manifest_file).await.with_context(|| {
            format!("Error reading plugin manifest {}", manifest_file.display())
        })?;
        let document = content.parse::<DocumentMut>().with_context(|| {
            format!(
                "Error parsing TOML manifest file {}, check the syntax",
                manifest_file.display()
            )
        })?;
        ServiceManifest::from_document(&document, plugin_dir.to_path_buf()).with_context(|| {
            format!(
                "Error parsing service manifest file {}",
                manifest_file.display()
            )
        })
    }

    /// The service definition for a plugin, or `None` when its manifest names no
    /// executable and there is therefore nothing to manage.
    ///
    /// Shared so that a plugin enabled while the daemon runs is installed exactly as one
    /// installed at startup. Building this in two places is how the two drift apart.
    pub fn service_definition(
        service_id: &ServiceId,
        service_manifest: &ServiceManifest,
    ) -> Option<ServiceDefinition> {
        let executable = service_manifest.executable.clone()?;
        let username = service_manifest
            .privileged
            .not()
            .then_some(CC_PLUGIN_USER.to_string());
        let mut envs = Self::env_log_level();
        envs.append(&mut service_manifest.envs.clone());
        Some(ServiceDefinition {
            service_id: service_id.clone(),
            executable,
            args: service_manifest.args.clone(),
            username,
            wrk_dir: None,
            envs: Some(envs),
            disable_restart_on_failure: false,
        })
    }

    fn env_log_level() -> Vec<EnvVar> {
        let level = log::max_level().to_string().to_uppercase();
        // ENV_CC_LOG is a compile-time constant that already satisfies the env name rules,
        // so construction cannot fail.
        vec![EnvVar::new(ENV_CC_LOG, &level).expect("ENV_CC_LOG is a valid env name")]
    }

    #[allow(clippy::too_many_lines)]
    async fn initialize_service(
        service_id: ServiceId,
        service_manifest: ServiceManifest,
        service_manager: Rc<Manager>,
        services: Rc<
            RefCell<HashMap<ServiceId, (Option<Rc<DeviceServiceConnection>>, ServiceManifest)>>,
        >,
        devices: Rc<RefCell<HashMap<DeviceUID, (DeviceLock, Rc<DeviceServiceConnection>)>>>,
        poll_rate: f64,
        tls_strict: bool,
        api_up_token: CancellationToken,
    ) {
        // The definition is overwritten in place rather than removed and re-added. Removing
        // it stops the service and unlinks its script, and under OpenRC a stop that has not
        // finished leaves a supervised process the missing script can no longer address, so
        // the start below would add a second one. `restart` further down applies the new
        // definition to a service that is already up.
        if let Some(definition) = Self::service_definition(&service_id, &service_manifest) {
            if let Err(e) = service_manager.add(definition).await {
                error!(
                    "Error adding plugin service. This service {service_id} will be skipped: {e}"
                );
                return;
            }
            let owner = (service_manager.is_systemd() || service_manager.is_open_rc()).then_some(
                if service_manifest.privileged {
                    "root"
                } else {
                    CC_PLUGIN_USER
                },
            );
            secure_plugin_files(&service_manifest, owner).await;
        }
        match service_manifest.service_type {
            ServiceType::Integration => {
                if service_manifest.is_managed() {
                    Self::start_integration_service(&service_id, &service_manager, api_up_token);
                }
                // Integration services may not have client connection, but are possibly still managed
                services
                    .borrow_mut()
                    .insert(service_id, (None, service_manifest));
                return; // Integration service startup queued, no other action required
            }
            ServiceType::Device => {
                if service_manifest.is_managed() {
                    if let Err(err) = service_manager.restart(&service_id).await {
                        error!(
                            "Error starting plugin service. This service {service_id} will be skipped: {err}"
                        );
                        let _ = service_manager.remove(&service_id).await;
                        return;
                    }
                }
            }
        }
        if service_manifest.is_managed() {
            let mut wait_secs = 0;
            while wait_secs < TIMEOUT_SERVICE_START_SECONDS {
                // It takes a moment for the status to come up, also for service crashing.
                sleep(Duration::from_secs(1)).await;
                match service_manager.status(&service_id).await {
                    Ok(ServiceStatus::Running) => {
                        info!(
                            "Plugin service {} is running.",
                            service_id.to_service_name()
                        );
                        break;
                    }
                    Ok(status) => debug!(
                        "Service {service_id} not yet running after {}s: {status:?}",
                        wait_secs + 1
                    ),
                    Err(err) => debug!(
                        "Service {service_id} status check failed after {}s: {err}",
                        wait_secs + 1
                    ),
                }
                wait_secs += 1;
            }
            if wait_secs == TIMEOUT_SERVICE_START_SECONDS {
                let final_status = service_manager.status(&service_id).await;
                error!(
                    "Service {service_id} did not start within {TIMEOUT_SERVICE_START_SECONDS} \
                     seconds (final status: {final_status:?}). This service will be skipped."
                );
                let _ = service_manager.remove(&service_id).await;
                return;
            }
        }
        let mut connect_wait_secs = 0;
        'connection: loop {
            match DeviceServiceClientHandle::connect(&service_manifest, poll_rate, tls_strict).await
            {
                Ok(client) => {
                    let Some(device_service_conn) =
                        Self::register_device_service(&service_id, client, &devices).await
                    else {
                        if service_manifest.is_managed() {
                            let _ = service_manager.remove(&service_id).await;
                        }
                        return;
                    };
                    services
                        .borrow_mut()
                        .insert(service_id, (Some(device_service_conn), service_manifest));
                    break 'connection;
                }
                Err(err) => {
                    connect_wait_secs += 1;
                    if connect_wait_secs < TIMEOUT_SERVICE_CONNECTION_SECONDS {
                        info!(
                            "Could not establish a connection to the plugin service: {service_id}. Retrying..."
                        );
                        sleep(Duration::from_secs(1)).await;
                    } else {
                        error!(
                            "Could not establish a connection to the plugin service: {service_id} \
                             Make sure it is running and the socket: {:?} is accessible - {err:?}",
                            service_manifest.address
                        );
                        if service_manifest.is_managed() {
                            let _ = service_manager.remove(&service_id).await;
                        }
                        info!("Plugin Service {} stopped.", service_id.to_service_name());
                        break 'connection;
                    }
                }
            }
        }
    }

    /// Checks the service's health, then lists and registers its devices. None when the
    /// service is unusable; the caller removes a managed one so it cannot outlive the daemon.
    async fn register_device_service(
        service_id: &ServiceId,
        client: DeviceServiceClientHandle,
        devices: &RefCell<HashMap<DeviceUID, (DeviceLock, Rc<DeviceServiceConnection>)>>,
    ) -> Option<Rc<DeviceServiceConnection>> {
        assert!(service_id.is_empty().not());
        let version = Self::await_service_health(service_id, &client).await?;
        let devices_response = match client.list_devices().await {
            Ok(devices_response) => devices_response,
            Err(err) => {
                error!("Error listing devices for {service_id}: {err}");
                return None;
            }
        };
        let device_ids = devices_response
            .iter()
            .map(|(service_device_id, device)| (device.uid.clone(), service_device_id.clone()))
            .collect();
        client.with_device_ids(device_ids).await;
        let device_service_conn = Rc::new(DeviceServiceConnection {
            id: service_id.clone(),
            version,
            client,
        });
        for (_, device) in devices_response {
            devices.borrow_mut().insert(
                device.uid.clone(),
                (
                    Rc::new(RefCell::new(device)),
                    Rc::clone(&device_service_conn),
                ),
            );
        }
        info!(
            "Plugin Service {} v{} successfully connected.",
            service_id.to_service_name(),
            device_service_conn.version
        );
        Some(device_service_conn)
    }

    /// The service's version once it reports healthy. None when it never does.
    async fn await_service_health(
        service_id: &ServiceId,
        client: &DeviceServiceClientHandle,
    ) -> Option<String> {
        let mut retries = 0;
        while retries < TIMEOUT_SERVICE_START_SECONDS {
            match client.health().await {
                Ok(response) => {
                    match response.status() {
                        health_response::Status::Ok => {
                            debug!("Service {} is healthy", response.name);
                        }
                        health_response::Status::Warning => {
                            warn!("Service {} has warnings", response.name);
                        }
                        health_response::Status::Error => {
                            error!("Service {} has errors", response.name);
                        }
                        _ => {
                            error!(
                                "Service {service_id} has unknown status. Shutting Service down."
                            );
                            if let Err(status) = client.shutdown().await {
                                error!(
                                    "Error shutting down plugin service: {service_id} - {status}"
                                );
                            }
                            return None;
                        }
                    }
                    return Some(response.version);
                }
                Err(err) => {
                    // Retrying a refusal only buries it under the startup
                    // timeout below, so this is reported and abandoned here.
                    if let Some(reason) = client::credential_refusal(&err) {
                        error!("Plugin service {service_id} will not be used: {reason}");
                        return None;
                    }
                    debug!("Health request returned status: {err:#}, retrying...");
                    retries += 1;
                    assert!(retries <= TIMEOUT_SERVICE_START_SECONDS);
                    // Spaced so the count really is a count of seconds.
                    sleep(HEALTH_RETRY_DELAY).await;
                }
            }
        }
        assert_eq!(retries, TIMEOUT_SERVICE_START_SECONDS);
        error!("Service {service_id} did not start within {TIMEOUT_SERVICE_START_SECONDS} seconds");
        None
    }

    /// Starts an integration service in a detached task.
    /// This is used to start integration services after the daemon's API is up.
    fn start_integration_service(
        service_id: &ServiceId,
        service_manager: &Manager,
        api_up_token: CancellationToken,
    ) {
        let service_id = service_id.clone();
        let service_manager = service_manager.clone();
        crate::rt::spawn(async move {
            tokio::select! {
                // The api_up_token will be canceld once the daemon's API is up, making sure
                // that integration services connect at the proper time.
                () = sleep(Duration::from_secs(TIMEOUT_API_UP_SECONDS)) => warn!("Timeout waiting for the daemon's API to come up. Will start integration services anyway."),
                () = api_up_token.cancelled() => info!("API startup complete, starting integration service: {service_id}"),
            }
            if let Err(err) = service_manager.restart(&service_id).await {
                error!("Error starting plugin service: {err}");
                return;
            }
            let mut wait_secs = 0;
            while wait_secs < TIMEOUT_SERVICE_START_SECONDS {
                sleep(Duration::from_secs(1)).await;
                match service_manager.status(&service_id).await {
                    Ok(ServiceStatus::Running) => {
                        info!(
                            "Integration service {} is running.",
                            service_id.to_service_name()
                        );
                        break;
                    }
                    Ok(status) => debug!(
                        "Integration service {service_id} not yet running after {}s: {status:?}",
                        wait_secs + 1
                    ),
                    Err(err) => debug!(
                        "Integration service {service_id} status check failed after {}s: {err}",
                        wait_secs + 1
                    ),
                }
                wait_secs += 1;
            }
            if wait_secs == TIMEOUT_SERVICE_START_SECONDS {
                let final_status = service_manager.status(&service_id).await;
                error!(
                    "Integration service {service_id} did not start within \
                     {TIMEOUT_SERVICE_START_SECONDS} seconds (final status: {final_status:?})"
                );
            }
        });
    }

    #[allow(clippy::await_holding_refcell_ref)]
    async fn init_devices_concurrently(
        &self,
        devices: &Rc<RefCell<HashMap<DeviceUID, (DeviceLock, Rc<DeviceServiceConnection>)>>>,
        devices_to_remove: &Rc<RefCell<Vec<DeviceUID>>>,
        preloaded_statuses: &Rc<RefCell<HashMap<DeviceUID, PreloadData>>>,
        failsafe_statuses: &Rc<RefCell<HashMap<DeviceUID, FailsafeStatusData>>>,
        poll_rate: f64,
    ) {
        // This is ok for initialization:
        let devices_lock = devices.borrow();
        moro_local::async_scope!(|device_init_scope| {
            for (device_uid, (device, service)) in devices_lock.iter() {
                let devices_to_remove = Rc::clone(devices_to_remove);
                let preloaded_statuses = Rc::clone(preloaded_statuses);
                let failsafe_statuses = Rc::clone(failsafe_statuses);
                let cc_device_setting = self
                    .config
                    .get_cc_settings_for_device(device_uid)
                    .ok()
                    .flatten();
                if cc_device_setting.as_ref().is_some_and(|s| s.disable) {
                    info!(
                        "Skipping disabled device: {} with UID: {device_uid}",
                        device.borrow().name
                    );
                    devices_to_remove.borrow_mut().push(device_uid.clone());
                    continue;
                }
                device_init_scope.spawn(Self::init_single_device(
                    device_uid,
                    device,
                    service,
                    devices_to_remove,
                    preloaded_statuses,
                    failsafe_statuses,
                    cc_device_setting,
                    poll_rate,
                ));
            }
        })
        .await;
    }

    /// Used to concurrently initialize device data for a single device
    async fn init_single_device(
        device_uid: &DeviceUID,
        device: &DeviceLock,
        service: &Rc<DeviceServiceConnection>,
        devices_to_remove: Rc<RefCell<Vec<DeviceUID>>>,
        preloaded_statuses: Rc<RefCell<HashMap<DeviceUID, PreloadData>>>,
        failsafe_statuses: Rc<RefCell<HashMap<DeviceUID, FailsafeStatusData>>>,
        cc_device_setting: Option<CCDeviceSettings>,
        poll_rate: f64,
    ) {
        let delay = cc_device_setting
            .as_ref()
            .map_or(0, |s| s.extensions.delay_millis);
        if let Err(err) = service.client.initialize_device(device_uid).await {
            error!(
                "Error initializing device {device_uid} from Service {}. Skipping. - {err}",
                service.id
            );
            devices_to_remove.borrow_mut().push(device_uid.clone());
            return;
        }
        apply_device_command_delay(delay).await;
        let Ok((mut channel_statuses, mut temp_statuses)) = service.client.status(device_uid).await
        else {
            error!(
                "Error getting device status for {device_uid} from Service {}. Skipping.",
                service.id
            );
            devices_to_remove.borrow_mut().push(device_uid.clone());
            return;
        };
        apply_device_command_delay(delay).await;
        if device.borrow().info.channels.is_empty()
            && channel_statuses.is_empty()
            && temp_statuses.is_empty()
        {
            // If no fan, temp, lighting, or lcd channels, then no need to bother connecting and polling
            debug!(
                "Device {device_uid} from Service {} has no channels or temps. Skipping.",
                service.id
            );
            devices_to_remove.borrow_mut().push(device_uid.clone());
            return;
        }
        let disabled_channels =
            cc_device_setting.map_or_else(Vec::new, |setting| setting.get_disabled_channels());
        channel_statuses.retain(|s| disabled_channels.contains(&s.name).not());
        temp_statuses.retain(|s| disabled_channels.contains(&s.name).not());
        {
            let mut device_lock = device.borrow_mut();
            device_lock
                .info
                .channels
                .retain(|name, _info| disabled_channels.contains(name).not());
            device_lock
                .info
                .temps
                .retain(|name, _info| disabled_channels.contains(name).not());
        }

        // Seed failsafes from the full declared sensor set (info), not just the
        // sensors this initial read returned, so a plugin sensor missing from a
        // later poll still resolves to a failsafe value instead of vanishing.
        let (seed_channels, seed_temps) =
            synthesize_failsafe_seed(&device.borrow().info, &channel_statuses, &temp_statuses);
        let (channel_failsafes, temp_failsafes) =
            failsafe::create_failsafe_data(&seed_channels, &seed_temps);
        if let Some(fsd) = FailsafeStatusData::new(channel_failsafes, temp_failsafes) {
            failsafe_statuses
                .borrow_mut()
                .insert(device_uid.clone(), fsd);
        }
        let preload_data = PreloadData {
            channels: channel_statuses.clone(),
            temps: temp_statuses.clone(),
        };
        preloaded_statuses
            .borrow_mut()
            .insert(device_uid.clone(), preload_data);
        let status = Status {
            channels: channel_statuses,
            temps: temp_statuses,
            ..Default::default()
        };
        device
            .borrow_mut()
            .initialize_status_history_with(status, poll_rate);
    }

    /// Records a whole-device read failure: marks nothing fresh this tick and
    /// advances the per-channel staleness path so every sensor moves toward its
    /// failsafe. The preload cache is left intact, so last-known-good values are
    /// served during the grace window before the threshold.
    fn note_status_failure(&self, device_uid: &DeviceUID) {
        let mut failsafe_lock = self.failsafe_statuses.borrow_mut();
        let Some(fsd) = failsafe_lock.get_mut(device_uid) else {
            return;
        };
        let mut preload_lock = self.preloaded_statuses.borrow_mut();
        let Some(cache) = preload_lock.get_mut(device_uid) else {
            return;
        };
        fsd.reset_fresh_this_tick();
        let (newly_failsafing, just_recovered) =
            fsd.tick_per_channel_staleness(&mut cache.channels, &mut cache.temps);
        log_failsafe_transition(
            || self.log_device_name(device_uid),
            newly_failsafing,
            just_recovered,
        );
    }

    /// Waits for `call` until `abort_pending`, for the calls the main loop's scope runs, and
    /// returns `None` if the abort came first. The request itself stays on the sidecar, which
    /// drops it on exit: this only stops the scope waiting. Not for the calls of the stop itself,
    /// which come after the abort: LCD has `within_lcd_stop_budget` and Shutdown its own timeout.
    async fn until_aborted<T>(&self, call: impl Future<Output = Result<T>>) -> Option<Result<T>> {
        tokio::select! {
            () = self.abort_token.cancelled() => None,
            result = call => Some(result),
        }
    }

    /// Waits for an LCD `call` until `LCD_STOP_BUDGET` runs out. Before the abort this changes
    /// nothing, so that a slow panel keeps the full deadline. The abort still lets the shutdown
    /// images go out, and the budget also ends one already in flight on the main loop's scope.
    /// Returns `None` if the budget ran out first.
    async fn within_lcd_stop_budget(
        &self,
        call: impl Future<Output = Result<()>>,
    ) -> Option<Result<()>> {
        tokio::select! {
            // First, so that a call past the deadline never sends its request.
            biased;
            () = self.lcd_stop_budget_spent() => None,
            result = call => Some(result),
        }
    }

    async fn lcd_stop_budget_spent(&self) {
        self.abort_token.cancelled().await;
        let deadline = self
            .lcd_stop_deadline
            .get()
            .unwrap_or_else(|| Instant::now() + LCD_STOP_BUDGET);
        self.lcd_stop_deadline.set(Some(deadline));
        if Instant::now() < deadline {
            sleep_until(deadline).await;
        }
    }

    async fn preload_device_status(
        &self,
        device_uid: &DeviceUID,
        service: &Rc<DeviceServiceConnection>,
    ) {
        let delay = self.device_delay(device_uid);
        let read_started = Instant::now();
        let status = self.until_aborted(service.client.status(device_uid)).await;
        if let Some((device_lock, _)) = self.devices.get(device_uid) {
            device_lock
                .borrow()
                .poll_time
                .record(read_started.elapsed());
        }
        let Some(Ok((mut channel_statuses, mut temp_statuses))) = status else {
            self.note_status_failure(device_uid);
            apply_device_command_delay(delay).await;
            return;
        };
        let disabled_channels_for_device = self.disabled_channels.get(device_uid);
        channel_statuses
            .retain(|s| Self::retain_enabled_channels(&s.name, disabled_channels_for_device));
        temp_statuses
            .retain(|s| Self::retain_enabled_channels(&s.name, disabled_channels_for_device));
        self.record_fresh_statuses(device_uid, channel_statuses, temp_statuses);
        apply_device_command_delay(delay).await;
    }

    /// Folds a successful read into the upsert cache and advances per-channel
    /// staleness: fresh sensors reset and refresh their cached value, sensors
    /// missing from this read tick toward their failsafe. Holds no borrow
    /// across an await.
    fn record_fresh_statuses(
        &self,
        device_uid: &DeviceUID,
        channel_statuses: Vec<ChannelStatus>,
        temp_statuses: Vec<TempStatus>,
    ) {
        let mut failsafe_lock = self.failsafe_statuses.borrow_mut();
        let Some(fsd) = failsafe_lock.get_mut(device_uid) else {
            // No failsafe seed (device declared no seedable sensors): serve the
            // read as-is so the device still reports something.
            self.preloaded_statuses.borrow_mut().insert(
                device_uid.clone(),
                PreloadData {
                    channels: channel_statuses,
                    temps: temp_statuses,
                },
            );
            return;
        };
        let mut preload_lock = self.preloaded_statuses.borrow_mut();
        let Some(cache) = preload_lock.get_mut(device_uid) else {
            return; // A seeded device always has a preload entry (set at init).
        };
        fsd.reset_fresh_this_tick();
        for status in channel_statuses {
            fsd.mark_channel_fresh(&status.name);
            upsert_channel(&mut cache.channels, status);
        }
        for status in temp_statuses {
            fsd.mark_temp_fresh(&status.name);
            upsert_temp(&mut cache.temps, status);
        }
        let (newly_failsafing, just_recovered) =
            fsd.tick_per_channel_staleness(&mut cache.channels, &mut cache.temps);
        log_failsafe_transition(
            || self.log_device_name(device_uid),
            newly_failsafing,
            just_recovered,
        );
    }

    fn retain_enabled_channels(
        channel_name: &str,
        disabled_channels_for_device: Option<&HashSet<String>>,
    ) -> bool {
        disabled_channels_for_device
            .is_none_or(|disabled_channels| disabled_channels.contains(channel_name).not())
    }

    pub fn is_systemd(&self) -> bool {
        self.service_manager.is_systemd()
    }

    pub fn is_open_rc(&self) -> bool {
        self.service_manager.is_open_rc()
    }

    /// Returns a clone of the service manager for use by the plugin controller.
    pub fn service_manager(&self) -> Manager {
        self.service_manager.clone()
    }

    pub fn runtime_plugins(&self) -> Rc<RefCell<Vec<ServiceManifest>>> {
        Rc::clone(&self.runtime_plugins)
    }

    /// Returns a copy of the plugins information, used by the plugin controller.
    pub fn get_plugins(&self) -> HashMap<ServiceId, ServiceManifest> {
        let mut plugins = HashMap::new();
        for (service_id, (_, service_manifest)) in &self.services {
            plugins.insert(service_id.clone(), service_manifest.clone());
        }
        plugins
    }
}

#[async_trait(?Send)]
impl Repository for ServicePluginRepo {
    fn device_type(&self) -> DeviceType {
        DeviceType::ServicePlugin
    }

    fn failsafing(&self) -> Vec<FailsafeRef> {
        let mut out = Vec::new();
        for (device_uid, fsd) in self.failsafe_statuses.borrow().iter() {
            out.extend(fsd.per_channel_failsafe_refs(device_uid));
        }
        out
    }

    #[allow(clippy::too_many_lines)]
    async fn initialize_devices(&mut self) -> Result<()> {
        debug!("Starting Device Service Plugins Initialization");
        let start_initialization = Instant::now();
        // We use Rc to load things concurrently, then move them into the main struct
        let service_manager = Rc::new(self.service_manager.clone());
        let services = Rc::new(RefCell::new(HashMap::new()));
        let devices = Rc::new(RefCell::new(HashMap::new()));
        let preloaded_statuses = Rc::new(RefCell::new(HashMap::new()));
        let failsafe_statuses = Rc::new(RefCell::new(HashMap::new()));
        let settings = self.config.get_settings()?;
        let poll_rate = settings.poll_rate;
        let tls_strict = settings.tls_strict;
        if self.reset_plugin_user {
            info!("Resetting plugin user '{CC_PLUGIN_USER}' as requested");
            if let Err(err) = delete_plugin_user(CC_PLUGIN_USER).await {
                warn!("Failed to delete plugin user '{CC_PLUGIN_USER}': {err}");
            }
        }
        let disabled_plugins: HashSet<String> =
            self.config.get_disabled_plugins().into_iter().collect();
        moro_local::async_scope!(|service_init_scope| {
            for (service_id, service_manifest) in Self::find_service_manifests().await {
                if disabled_plugins.contains(&service_id) {
                    info!("Skipping disabled plugin: {service_id}");
                    services
                        .borrow_mut()
                        .insert(service_id, (None, service_manifest));
                    continue;
                }
                let service_manager = Rc::clone(&service_manager);
                let services = Rc::clone(&services);
                let devices = Rc::clone(&devices);
                let api_up_token = self.api_up_token.clone();
                service_init_scope.spawn(async move {
                    Self::initialize_service(
                        service_id,
                        service_manifest,
                        service_manager,
                        services,
                        devices,
                        poll_rate,
                        tls_strict,
                        api_up_token,
                    )
                    .await;
                });
            }
        })
        .await;

        let devices_to_remove = Rc::new(RefCell::new(Vec::new()));
        self.init_devices_concurrently(
            &devices,
            &devices_to_remove,
            &preloaded_statuses,
            &failsafe_statuses,
            poll_rate,
        )
        .await;
        for device_uid in devices_to_remove.borrow().iter() {
            devices.borrow_mut().remove(device_uid);
        }

        self.services = Rc::into_inner(services)
            .expect("All services references should be gone")
            .into_inner();
        self.devices = Rc::into_inner(devices)
            .expect("All devices references should be gone")
            .into_inner();
        self.preloaded_statuses =
            Rc::into_inner(preloaded_statuses).expect("All status references should be gone");
        self.failsafe_statuses = Rc::into_inner(failsafe_statuses)
            .expect("All failsafe_statuses references should be gone");
        if let Ok(cc_device_settings) = self.config.get_all_cc_devices_settings() {
            // get_all_cc_device_settings only returns devices that have settings
            for (device_uid, cc_device_settings) in cc_device_settings {
                self.disabled_channels.insert(
                    device_uid,
                    cc_device_settings
                        .get_disabled_channels()
                        .into_iter()
                        .collect(),
                );
            }
        }

        let mut init_devices = HashMap::new();
        for (uid, (device, hwmon_info)) in &self.devices {
            init_devices.insert(uid.clone(), (device.borrow().clone(), hwmon_info.clone()));
        }
        if log::max_level() == LevelFilter::Debug {
            info!("Initialized Service Plugin Devices: {init_devices:?}");
        } else {
            info!(
                "Initialized Service Plugin Devices: {}",
                device_summary::summarize_devices(init_devices.values().map(|(device, _)| device))
            );
        }
        trace!(
            "Time taken to initialize Service Plugin devices: {:?}",
            start_initialization.elapsed()
        );
        self.load_device_delays();
        self.publish_channel_drivability();
        debug!("Service Plugin Repository initialized");
        Ok(())
    }

    async fn devices(&self) -> DeviceList {
        self.devices
            .values()
            .map(|(device, _)| device.clone())
            .collect()
    }

    async fn preload_statuses(self: Rc<Self>) {
        let start_update = Instant::now();
        join_all(
            self.devices
                .iter()
                .map(|(device_uid, (_device_lock, service))| {
                    self.preload_device_status(device_uid, service)
                }),
        )
        .await;
        trace!(
            "STATUS PRELOAD Time taken for all Device Service devices: {:?}",
            start_update.elapsed()
        );
    }

    fn update_statuses(&self, timestamp: DateTime<Local>) -> Result<()> {
        let preloaded_statuses = self.preloaded_statuses.borrow();
        for (device_uid, (device_lock, _)) in &self.devices {
            let data = preloaded_statuses
                .get(device_uid)
                .expect("Preloaded Data should always be present");
            let mut device = device_lock.borrow_mut();
            trace!(
                "Device Service device: {} status was updated with: {:?} {:?}",
                device.name,
                data.temps,
                data.channels
            );
            data.write_to(&mut device.write_status(timestamp));
        }
        Ok(())
    }

    async fn abort_pending(&self) {
        self.abort_token.cancel();
    }

    async fn shutdown(&self) -> Result<()> {
        moro_local::async_scope!(|scope| {
            for (service_id, (optional_service_connection, service_manifest)) in &self.services {
                scope.spawn(async move {
                    if let Some(service) = optional_service_connection {
                        if let Err(status) = service.client.shutdown().await {
                            error!("Error shutting down plugin service: {service_id} - {status}");
                        }
                        debug!("Plugin Service {service_id} internal shutdown complete");
                    }
                    if service_manifest.is_managed() {
                        remove_service(&self.service_manager, service_id).await;
                    }
                });
            }
        })
        .await;
        // Cloned, so that no borrow is held across the awaits.
        let runtime_plugins = self.runtime_plugins.borrow().clone();
        remove_runtime_services(&self.service_manager, &runtime_plugins).await;
        info!("Service Plugins Repository shutdown");
        Ok(())
    }

    async fn apply_setting_reset(&self, device_uid: &UID, channel_name: &str) -> Result<()> {
        let (device_lock, device_service) = self
            .devices
            .get(device_uid)
            .with_context(|| format!("Device UID not found! {device_uid}"))?;
        debug!(
            "Applying Device Service Plugin: {} device: {device_uid} channel: {channel_name}; \
            Resetting to Original fan control mode",
            device_service.id,
        );
        let write_started = Instant::now();
        let result = device_service
            .client
            .reset_channel(device_uid, channel_name)
            .await
            .map_err(|status| anyhow!("Error resetting device channel: {status}"));
        record_write_time(device_lock, write_started, &result);
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    async fn apply_setting_manual_control(
        &self,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<()> {
        let (device_lock, device_service) = self
            .devices
            .get(device_uid)
            .with_context(|| format!("Device UID not found! {device_uid}"))?;
        {
            let device = device_lock.borrow();
            let channel_info = device
                .info
                .channels
                .get(channel_name)
                .with_context(|| format!("Searching for channel name: {channel_name}"))?;
            if channel_info
                .speed_options()
                .is_some_and(|opt| opt.fixed_enabled)
                .not()
            {
                return Err(anyhow!(
                    "Channel: {channel_name} does not support manual control"
                ));
            }
        }
        let write_started = Instant::now();
        let result = device_service
            .client
            .enable_manual_fan_control(device_uid, channel_name)
            .await
            .map_err(|status| {
                anyhow!("Error enabling manual control for device channel: {status}")
            });
        record_write_time(device_lock, write_started, &result);
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    async fn apply_setting_speed_fixed(
        &self,
        device_uid: &UID,
        channel_name: &str,
        speed_fixed: u8,
    ) -> Result<()> {
        if speed_fixed > 100 {
            return Err(anyhow!("Invalid fixed_speed: {speed_fixed}"));
        }
        let (device_lock, device_service) = self
            .devices
            .get(device_uid)
            .with_context(|| format!("Device UID not found! {device_uid}"))?;
        {
            let device = device_lock.borrow();
            let channel_info = device
                .info
                .channels
                .get(channel_name)
                .with_context(|| format!("Searching for channel name: {channel_name}"))?;
            if channel_info
                .speed_options()
                .is_some_and(|opt| opt.fixed_enabled)
                .not()
            {
                return Err(anyhow!(
                    "Channel: {channel_name} does not support setting fixed speeds"
                ));
            }
        }
        debug!(
            "Applying Service Plugin device: {device_uid} channel: {channel_name}; \
             Device Duty: {speed_fixed}%"
        );
        let write = device_service
            .client
            .fixed_duty(device_uid, channel_name, speed_fixed);
        let write_started = Instant::now();
        let Some(result) = self.until_aborted(write).await else {
            // A normal stop, with nothing for the user to act on.
            debug!("Stopped waiting for device: {device_uid} channel: {channel_name} duty write");
            return Ok(());
        };
        record_write_time(device_lock, write_started, &result);
        let result = result
            .map_err(|status| anyhow!("Error applying fixed speed for device channel: {status}"));
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    async fn apply_setting_speed_profile(
        &self,
        device_uid: &UID,
        channel_name: &str,
        temp_source: &TempSource,
        speed_profile: &[(f64, u8)],
    ) -> Result<()> {
        let (device_lock, device_service) = self
            .devices
            .get(device_uid)
            .with_context(|| format!("Device UID not found! {device_uid}"))?;
        {
            let device = device_lock.borrow();
            let channel_info = device
                .info
                .channels
                .get(channel_name)
                .with_context(|| format!("Searching for channel name: {channel_name}"))?;
            if channel_info
                .speed_options()
                .is_some_and(|opt| {
                    opt.extension
                        .as_ref()
                        .is_some_and(|ext| ext == &ChannelExtensionNames::AutoHWCurve)
                })
                .not()
            {
                return Err(anyhow!(
                    "Channel: {channel_name} does not support firmware profiles"
                ));
            }
            if &temp_source.device_uid != device_uid {
                return Err(anyhow!(
                    "Applying Internal Profile Error: temp_source device_uid: {} does not match this device. \
                    Auto curves temperature sources must be internal to the device.",
                    temp_source.device_uid
                ));
            }
            if self
                .failsafe_statuses
                .borrow()
                .get(device_uid)
                .is_some_and(|d| d.temp_failsafes.contains_key(&temp_source.temp_name))
                .not()
            {
                return Err(anyhow!(
                    "Applying Internal Profile Error: temp_source channel: {} does not match a \
                    channel on this device. Auto curves temperature sources must be internal \
                    to the device.",
                    temp_source.temp_name
                ));
            }
        }
        debug!(
            "Applying Service Plugin device: {device_uid} channel: {channel_name}; \
             Speed Profile (device duty): {speed_profile:?}"
        );
        let write_started = Instant::now();
        let result = device_service
            .client
            .speed_profile(device_uid, channel_name, temp_source, speed_profile)
            .await
            .map_err(|status| anyhow!("Error applying speed profile for device channel: {status}"));
        record_write_time(device_lock, write_started, &result);
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    async fn apply_setting_lighting(
        &self,
        device_uid: &UID,
        channel_name: &str,
        lighting: &LightingSettings,
    ) -> Result<()> {
        let (device_lock, device_service) = self
            .devices
            .get(device_uid)
            .with_context(|| format!("Device UID not found! {device_uid}"))?;
        {
            let device = device_lock.borrow();
            let channel_info = device
                .info
                .channels
                .get(channel_name)
                .with_context(|| format!("Searching for channel name: {channel_name}"))?;
            if channel_info.lighting_modes().is_empty() {
                return Err(anyhow!(
                    "Channel: {channel_name} does not support lighting modes"
                ));
            }
        }
        debug!(
            "Applying Service Plugin device: {device_uid} channel: {channel_name}; Lighting: {lighting:?}"
        );
        let write_started = Instant::now();
        let result = device_service
            .client
            .lighting(device_uid, channel_name, lighting)
            .await
            .map_err(|status| {
                anyhow!("Error applying lighting settings for device channel: {status}")
            });
        record_write_time(device_lock, write_started, &result);
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    async fn apply_setting_lcd(
        &self,
        device_uid: &UID,
        channel_name: &str,
        lcd: &LcdSettings,
    ) -> Result<()> {
        let (device_lock, device_service) = self
            .devices
            .get(device_uid)
            .with_context(|| format!("Device UID not found! {device_uid}"))?;
        {
            let device = device_lock.borrow();
            let channel_info = device
                .info
                .channels
                .get(channel_name)
                .with_context(|| format!("Searching for channel name: {channel_name}"))?;
            if channel_info.lcd_modes().is_empty() {
                return Err(anyhow!(
                    "Channel: {channel_name} does not support LCD modes"
                ));
            }
        }
        debug!(
            "Applying Service Plugin device: {device_uid} channel: {channel_name}; LCD: {lcd:?}"
        );
        let in_flight_at_abort = self.abort_token.is_cancelled().not();
        let call = device_service.client.lcd(device_uid, channel_name, lcd);
        let write_started = Instant::now();
        let Some(result) = self.within_lcd_stop_budget(call).await else {
            if in_flight_at_abort {
                // A normal stop, with nothing for the user to act on.
                debug!("Stopped waiting for device: {device_uid} channel: {channel_name} LCD");
                return Ok(());
            }
            // A call that started after the abort is worth reporting.
            return Err(anyhow!("The stop's LCD budget ran out"));
        };
        let result = result.map_err(|status| {
            anyhow!("Error applying lighting settings for device channel: {status}")
        });
        record_write_time(device_lock, write_started, &result);
        apply_device_command_delay(self.device_delay(device_uid)).await;
        result
    }

    async fn apply_setting_pwm_mode(
        &self,
        _device_uid: &UID,
        _channel_name: &str,
        _pwm_mode: u8,
    ) -> Result<()> {
        Err(anyhow!(
            "Applying pwm_mode setting is not supported for Service Plugin devices"
        ))
    }

    async fn reinitialize_devices(&self) {
        moro_local::async_scope!(|device_init_scope| {
            for (device_uid, (_device_lock, service)) in &self.devices {
                let delay = self.device_delay(device_uid);
                device_init_scope.spawn(async move {
                    if let Err(err) = service.client.initialize_device(device_uid).await {
                        warn!(
                            "Error initializing device {device_uid} from Service {} - {err}",
                            service.id
                        );
                    }
                    apply_device_command_delay(delay).await;
                });
            }
        })
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        log_failsafe_transition, synthesize_failsafe_seed, upsert_channel, upsert_temp,
        ServicePluginRepo, SERVICE_MANIFEST_FILE_NAME,
    };
    use crate::device::{
        ChannelInfo, ChannelKind, ChannelStatus, DeviceInfo, SpeedOptions, TempInfo, TempStatus,
    };
    use crate::repositories::failsafe::{self, MISSING_TEMP_FAILSAFE};
    use std::ops::Not;
    use std::path::Path;

    mod abort {
        use super::super::{DeviceServiceConnection, ServicePluginRepo, LCD_STOP_BUDGET};
        use crate::config::Config;
        use crate::device::{
            ChannelInfo, ChannelKind, Device, DeviceInfo, DeviceType, DeviceUID, LcdMode,
            LcdModeType, SpeedOptions,
        };
        use crate::overrides::OverridesController;
        use crate::repositories::repository::Repository;
        use crate::repositories::service_plugin::client_proxy::{
            DeviceServiceClientHandle, DeviceServiceRequest,
        };
        use crate::repositories::service_plugin::service_management::manager::Manager;
        use crate::repositories::service_plugin::service_manifest::{
            ConnectionType, ServiceManifest, ServiceType,
        };
        use crate::rt::{sleep, sleep_until};
        use crate::setting::{LcdModeKind, LcdSettings};
        use anyhow::anyhow;
        use futures_util::future::poll_immediate;
        use std::cell::{Cell, RefCell};
        use std::collections::HashMap;
        use std::path::PathBuf;
        use std::pin::pin;
        use std::rc::Rc;
        use std::time::{Duration, Instant};
        use tokio::sync::mpsc;
        use tokio_util::sync::CancellationToken;

        const FAN: &str = "fan1";
        const LCD: &str = "lcd";
        const SHORT_DEADLINE: Duration = Duration::from_millis(20);

        fn speed_channel() -> ChannelInfo {
            ChannelInfo {
                label: None,
                kind: ChannelKind::Speed(SpeedOptions {
                    fixed_enabled: true,
                    ..SpeedOptions::default()
                }),
            }
        }

        fn lcd_channel() -> ChannelInfo {
            let mode = LcdMode {
                name: "image".to_string(),
                frontend_name: "Image".to_string(),
                brightness: false,
                orientation: false,
                image: true,
                colors_min: 0,
                colors_max: 0,
                type_: LcdModeType::None,
            };
            ChannelInfo {
                label: None,
                kind: ChannelKind::Lcd {
                    modes: vec![mode],
                    info: None,
                },
            }
        }

        fn lcd_settings() -> LcdSettings {
            LcdSettings {
                brightness: None,
                orientation: None,
                colors: Vec::new(),
                mode: LcdModeKind::None,
            }
        }

        fn manifest() -> ServiceManifest {
            ServiceManifest {
                id: "silent".to_string(),
                service_type: ServiceType::Device,
                description: None,
                version: None,
                url: None,
                executable: None,
                args: Vec::new(),
                envs: Vec::new(),
                address: ConnectionType::Tcp("10.0.0.1:11987".to_string()),
                tls: None,
                privileged: false,
                proxy: None,
                path: PathBuf::new(),
            }
        }

        /// A repo with one plugin device. The receiver takes the plugin's requests and answers
        /// none, which is how a silent peer looks from the main thread.
        fn repo_with_silent_device() -> (
            ServicePluginRepo,
            DeviceUID,
            mpsc::Receiver<DeviceServiceRequest>,
        ) {
            let (client, requests) = DeviceServiceClientHandle::for_test();
            let manifest = manifest();
            let service = Rc::new(DeviceServiceConnection {
                id: manifest.id.clone(),
                version: "1.0.0".to_string(),
                client,
            });
            let mut info = DeviceInfo::default();
            info.channels.insert(FAN.to_string(), speed_channel());
            info.channels.insert(LCD.to_string(), lcd_channel());
            let device = Device::new(
                "silent device".to_string(),
                DeviceType::ServicePlugin,
                1,
                None,
                info,
                None,
                1.0,
            );
            let device_uid = device.uid.clone();
            let device_entry = (Rc::new(RefCell::new(device)), Rc::clone(&service));
            let repo = ServicePluginRepo {
                config: Rc::new(Config::init_default_config().unwrap()),
                overrides: Rc::new(OverridesController::empty()),
                service_manager: Manager::Disabled,
                api_up_token: CancellationToken::new(),
                reset_plugin_user: false,
                services: HashMap::from([(manifest.id.clone(), (Some(service), manifest))]),
                runtime_plugins: Rc::new(RefCell::new(Vec::new())),
                devices: HashMap::from([(device_uid.clone(), device_entry)]),
                hardware_support: None,
                preloaded_statuses: RefCell::new(HashMap::new()),
                failsafe_statuses: RefCell::new(HashMap::new()),
                disabled_channels: HashMap::new(),
                device_delays: HashMap::new(),
                abort_token: CancellationToken::new(),
                lcd_stop_deadline: Cell::new(None),
            };
            (repo, device_uid, requests)
        }

        // Goal: a status that never lands must not hold the main loop's scope. That scope ends
        // before any repository shuts down, so a stuck preload costs the fans their reset, not
        // only the plugin its notice. Method: leave a preload in flight, abort, poll it again.
        #[test]
        fn abort_pending_ends_a_preload_in_flight() {
            crate::rt::test_runtime(async {
                let (repo, _device_uid, _requests) = repo_with_silent_device();
                let repo = Rc::new(repo);
                let mut preload = pin!(Rc::clone(&repo).preload_statuses());
                assert!(poll_immediate(preload.as_mut()).await.is_none());

                repo.abort_pending().await;

                assert!(poll_immediate(preload.as_mut()).await.is_some());
            });
        }

        // Goal: the same for the other plugin call the main loop's scope runs, the duty writes
        // the engine spawns into it. A stop is no failure of the write, which would warn the
        // user. Method: as above, and the write must end without an error.
        #[test]
        fn abort_pending_ends_a_duty_write_in_flight() {
            crate::rt::test_runtime(async {
                let (repo, device_uid, _requests) = repo_with_silent_device();
                let mut write = pin!(repo.apply_setting_speed_fixed(&device_uid, FAN, 50));
                assert!(poll_immediate(write.as_mut()).await.is_none());

                repo.abort_pending().await;

                let finished = poll_immediate(write.as_mut()).await;
                assert!(finished.expect("the abort ends the write").is_ok());
            });
        }

        // Goal: the negative space. Only the abort reads as nothing to report: an error from the
        // plugin itself still reaches the engine. Method: answer the write with an error.
        #[test]
        fn a_plugin_error_on_a_duty_write_is_still_an_error() {
            crate::rt::test_runtime(async {
                let (repo, device_uid, mut requests) = repo_with_silent_device();
                let mut write = pin!(repo.apply_setting_speed_fixed(&device_uid, FAN, 50));
                assert!(poll_immediate(write.as_mut()).await.is_none());

                let sent = requests.try_recv().expect("the write reaches the plugin");
                let DeviceServiceRequest::FixedDuty { respond_to, .. } = sent else {
                    panic!("expected a fixed duty request");
                };
                let refused = respond_to.send(Err(anyhow!("refused")));
                assert!(refused.is_ok());

                assert!(write.await.is_err());
                assert_eq!(write_count(&repo, &device_uid), 0);
            });
        }

        fn write_count(repo: &ServicePluginRepo, device_uid: &DeviceUID) -> u64 {
            let (device_lock, _) = &repo.devices[device_uid];
            device_lock.borrow().write_time.stats_ms().count
        }

        // Goal: a duty write the plugin answered is timed, so a slow plugin or network shows
        // in the stats. Method: answer the write with success and count the recorded writes.
        #[test]
        fn an_answered_duty_write_is_timed() {
            crate::rt::test_runtime(async {
                let (repo, device_uid, mut requests) = repo_with_silent_device();
                let mut write = pin!(repo.apply_setting_speed_fixed(&device_uid, FAN, 50));
                assert!(poll_immediate(write.as_mut()).await.is_none());
                assert_eq!(write_count(&repo, &device_uid), 0);

                let sent = requests.try_recv().expect("the write reaches the plugin");
                let DeviceServiceRequest::FixedDuty { respond_to, .. } = sent else {
                    panic!("expected a fixed duty request");
                };
                assert!(respond_to.send(Ok(())).is_ok());

                assert!(write.await.is_ok());
                assert_eq!(write_count(&repo, &device_uid), 1);
            });
        }

        // Goal: the negative space. The abort comes before the LCD shutdown images and the
        // repository's shutdown, and neither may be cut off by it. Method: abort first, then
        // start both and require their requests to reach the plugin.
        #[test]
        fn abort_pending_leaves_the_calls_of_the_stop_alone() {
            crate::rt::test_runtime(async {
                let (repo, device_uid, mut requests) = repo_with_silent_device();
                let lcd = lcd_settings();
                repo.abort_pending().await;

                let mut image = pin!(repo.apply_setting_lcd(&device_uid, LCD, &lcd));
                assert!(poll_immediate(image.as_mut()).await.is_none());
                let mut shutdown = pin!(repo.shutdown());
                assert!(poll_immediate(shutdown.as_mut()).await.is_none());

                let sent_image = requests
                    .try_recv()
                    .expect("the LCD image reaches the plugin");
                assert!(matches!(sent_image, DeviceServiceRequest::Lcd { .. }));
                let sent_stop = requests
                    .try_recv()
                    .expect("the shutdown reaches the plugin");
                assert!(matches!(sent_stop, DeviceServiceRequest::Shutdown { .. }));
            });
        }

        // Goal: a silent plugin's shutdown image costs the stop the budget, not the full call
        // deadline. Method: abort, shorten the deadline, then race the call against a timer on
        // that same deadline, with the call polled first. Both are due when the task wakes, so
        // this holds however late it wakes, and a call that outlives the deadline loses.
        #[test]
        fn an_lcd_call_after_the_abort_ends_at_the_deadline() {
            crate::rt::test_runtime(async {
                let (repo, device_uid, _requests) = repo_with_silent_device();
                let lcd = lcd_settings();
                repo.abort_pending().await;
                let deadline = Instant::now() + SHORT_DEADLINE;
                repo.lcd_stop_deadline.set(Some(deadline));

                let finished = tokio::select! {
                    biased;
                    result = repo.apply_setting_lcd(&device_uid, LCD, &lcd) => Some(result),
                    () = sleep_until(deadline) => None,
                };

                assert!(finished.expect("the deadline ends the call").is_err());
                assert!(Instant::now() >= deadline);
            });
        }

        // Goal: time the stop spends elsewhere, such as on another repository's images, is not
        // charged to the plugins, while they still share one clock. Method: abort, let more than
        // the budget pass, then require the first call to send its request and to set the
        // deadline, and a second call to keep that deadline.
        #[test]
        fn the_first_lcd_call_after_the_abort_starts_the_budget() {
            crate::rt::test_runtime(async {
                let (repo, device_uid, mut requests) = repo_with_silent_device();
                let lcd = lcd_settings();
                repo.abort_pending().await;
                sleep(LCD_STOP_BUDGET + SHORT_DEADLINE).await;

                let mut image = pin!(repo.apply_setting_lcd(&device_uid, LCD, &lcd));
                assert!(poll_immediate(image.as_mut()).await.is_none());

                let sent = requests.try_recv().expect("the image reaches the plugin");
                assert!(matches!(sent, DeviceServiceRequest::Lcd { .. }));
                let deadline = repo.lcd_stop_deadline.get();
                assert!(deadline.is_some());

                let mut second = pin!(repo.apply_setting_lcd(&device_uid, LCD, &lcd));
                assert!(poll_immediate(second.as_mut()).await.is_none());
                assert_eq!(repo.lcd_stop_deadline.get(), deadline);
            });
        }

        // Goal: the budget is shared. Once it is spent, further silent channels add nothing.
        // Method: put the deadline in the past, then require the call to fail on its first poll
        // without sending anything.
        #[test]
        fn an_lcd_call_past_the_deadline_returns_at_once() {
            crate::rt::test_runtime(async {
                let (repo, device_uid, mut requests) = repo_with_silent_device();
                let lcd = lcd_settings();
                repo.abort_pending().await;
                repo.lcd_stop_deadline.set(Some(Instant::now()));

                let image = pin!(repo.apply_setting_lcd(&device_uid, LCD, &lcd));
                let finished = poll_immediate(image).await;

                assert!(finished.expect("the call ends at once").is_err());
                assert!(requests.try_recv().is_err());
            });
        }

        // Goal: an LCD update the engine spawned into the main loop's scope cannot hold that
        // scope past the budget, while before the abort it keeps waiting. A stop is no failure of
        // the update, which would warn the user. Method: leave a call in flight, abort, shorten
        // the deadline, race it as above, and the call must end without an error.
        #[test]
        fn an_lcd_call_in_flight_at_the_abort_ends_at_the_deadline() {
            crate::rt::test_runtime(async {
                let (repo, device_uid, _requests) = repo_with_silent_device();
                let lcd = lcd_settings();
                let mut image = pin!(repo.apply_setting_lcd(&device_uid, LCD, &lcd));
                assert!(poll_immediate(image.as_mut()).await.is_none());

                repo.abort_pending().await;
                let deadline = Instant::now() + SHORT_DEADLINE;
                repo.lcd_stop_deadline.set(Some(deadline));

                let finished = tokio::select! {
                    biased;
                    result = image.as_mut() => Some(result),
                    () = sleep_until(deadline) => None,
                };

                assert!(finished.expect("the deadline ends the call").is_ok());
                assert!(Instant::now() >= deadline);
            });
        }

        // Goal: the negative space. Only the budget reads as nothing to report: an error from
        // the plugin itself still reaches the engine after the abort. Method: leave a call in
        // flight, abort, and answer it with an error.
        #[test]
        fn a_plugin_error_on_an_lcd_call_in_flight_at_the_abort_is_still_an_error() {
            crate::rt::test_runtime(async {
                let (repo, device_uid, mut requests) = repo_with_silent_device();
                let lcd = lcd_settings();
                let mut image = pin!(repo.apply_setting_lcd(&device_uid, LCD, &lcd));
                assert!(poll_immediate(image.as_mut()).await.is_none());

                repo.abort_pending().await;
                let sent = requests.try_recv().expect("the update reaches the plugin");
                let DeviceServiceRequest::Lcd { respond_to, .. } = sent else {
                    panic!("expected an LCD request");
                };
                let refused = respond_to.send(Err(anyhow!("refused")));
                assert!(refused.is_ok());

                assert!(image.await.is_err());
            });
        }
    }

    mod register {
        use super::super::ServicePluginRepo;
        use crate::grpc_api::device_service::v1::{health_response, HealthResponse};
        use crate::repositories::service_plugin::client_proxy::{
            DeviceServiceClientHandle, DeviceServiceRequest,
        };
        use anyhow::anyhow;
        use std::cell::RefCell;
        use std::collections::HashMap;

        // Goal: a healthy service whose device listing fails is not registered, so the caller
        // removes it instead of leaving its process running unregistered. Method: answer health
        // with Ok and the listing with an error.
        #[test]
        fn a_failed_device_listing_does_not_register_the_service() {
            crate::rt::test_runtime(async {
                let (client, mut requests) = DeviceServiceClientHandle::for_test();
                let devices = RefCell::new(HashMap::new());
                let plugin = async move {
                    let Some(DeviceServiceRequest::Health { respond_to }) = requests.recv().await
                    else {
                        panic!("expected a health request");
                    };
                    let healthy = HealthResponse {
                        name: "plugin".to_owned(),
                        version: "1.0.0".to_owned(),
                        status: health_response::Status::Ok.into(),
                        uptime_seconds: 1,
                    };
                    assert!(respond_to.send(Ok(healthy)).is_ok());
                    let Some(DeviceServiceRequest::ListDevices { respond_to }) =
                        requests.recv().await
                    else {
                        panic!("expected a list devices request");
                    };
                    assert!(respond_to.send(Err(anyhow!("listing failed"))).is_ok());
                };

                let service_id = "plugin".to_owned();
                let (registered, ()) = tokio::join!(
                    ServicePluginRepo::register_device_service(&service_id, client, &devices),
                    plugin
                );

                assert!(registered.is_none());
                assert!(devices.borrow().is_empty());
            });
        }
    }

    /// Goal: a tick with no failsafe transition never formats the device's name, since every
    /// tick passes through here and the name allocates, while each transition still names it.
    /// Method: with info logs enabled, report a tick with neither transition, then one with
    /// each, through a name builder that counts its calls.
    #[test]
    #[serial_test::serial]
    fn a_device_is_named_only_on_a_failsafe_transition() {
        let level = crate::logger::MaxLevelGuard::set(log::LevelFilter::Info);
        let built = std::cell::Cell::new(0);
        let name = || {
            built.set(built.get() + 1);
            "Remote Device".to_string()
        };

        log_failsafe_transition(name, false, false);
        let built_quiet = built.get();
        log_failsafe_transition(name, true, false);
        let built_failsafing = built.get();
        log_failsafe_transition(name, false, true);
        drop(level);

        assert_eq!(built_quiet, 0);
        assert_eq!(built_failsafing, 1);
        assert_eq!(built.get(), 2);
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn writing_the_preloaded_status_allocates_nothing_once_warm() {
        // Goal: the update pass writes the cached values into the history in place, stamped
        // with the tick's timestamp. Method: one tick warms the stats, then count the
        // allocations of the next.
        use crate::device::{Device, DeviceType};
        let data = super::PreloadData {
            channels: vec![fan("fan1", 1100, 45.0)],
            temps: vec![temp("temp1", 38.0)],
        };
        let mut device = Device::new(
            "plugin device".to_string(),
            DeviceType::ServicePlugin,
            1,
            None,
            DeviceInfo::default(),
            None,
            1.0,
        );
        data.write_to(&mut device.write_status(chrono::Local::now()));
        let tick = chrono::Local::now();

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            data.write_to(&mut device.write_status(tick));
        });

        assert_eq!(allocations, 0);
        assert_eq!(device.latest_timestamp(), Some(tick));
        assert_eq!(device.latest_temp("temp1"), Some(38.0));
        assert_eq!(device.latest_channel("fan1").unwrap().rpm, Some(1100));
    }

    fn device_info_with(channels: Vec<(&str, ChannelKind)>, temps: Vec<&str>) -> DeviceInfo {
        let mut info = DeviceInfo::default();
        for (name, kind) in channels {
            info.channels
                .insert(name.to_string(), ChannelInfo { label: None, kind });
        }
        for name in temps {
            info.temps.insert(name.to_string(), TempInfo::default());
        }
        info
    }

    fn temp(name: &str, value: f64) -> TempStatus {
        TempStatus {
            name: name.to_string(),
            temp: value,
        }
    }

    fn fan(name: &str, rpm: u32, duty: f64) -> ChannelStatus {
        ChannelStatus {
            name: name.to_string(),
            rpm: Some(rpm),
            duty: Some(duty),
            ..Default::default()
        }
    }

    // Goal: an info temp the initial read omitted must still get a seed entry so
    // it is protected. Method: seed with a read that lacks "temp_missing" and
    // assert the synthesized seed contains it while preserving the read temp.
    #[test]
    fn synthesize_seed_covers_info_temps_missing_from_read() {
        let info = device_info_with(vec![], vec!["temp_present", "temp_missing"]);
        let read_temps = vec![temp("temp_present", 42.0)];
        let (_channels, temps) = synthesize_failsafe_seed(&info, &[], &read_temps);
        let names: Vec<&str> = temps.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"temp_present"));
        assert!(names.contains(&"temp_missing"));
        assert_eq!(temps.len(), 2); // the present temp is not duplicated
        let present = temps.iter().find(|t| t.name == "temp_present").unwrap();
        assert_eq!(present.temp, 42.0); // real reading preserved for shape
    }

    // Goal: the end-to-end bug scenario. A plugin temp declared in info but never
    // read once blanked Dashboards because it had no failsafe. Method: feed the
    // synthesized seed into create_failsafe_data and assert the missing temp gets
    // the critical failsafe value.
    #[test]
    fn info_only_temp_gets_critical_failsafe_value() {
        let info = device_info_with(vec![], vec!["temp_missing"]);
        let (seed_channels, seed_temps) = synthesize_failsafe_seed(&info, &[], &[]);
        let (_channel_failsafes, temp_failsafes) =
            failsafe::create_failsafe_data(&seed_channels, &seed_temps);
        let failsafe_value = temp_failsafes
            .get("temp_missing")
            .expect("seeded from info");
        assert_eq!(failsafe_value.temp, MISSING_TEMP_FAILSAFE);
    }

    // Goal: value channels (Speed, InfoOnly) missing from the read seed a
    // name-only stub, while Lighting/Lcd channels carry no metric and are
    // excluded, matching what the panel monitors. Method: one channel of each
    // kind, none present in the read.
    #[test]
    fn synthesize_seed_channels_by_kind() {
        let info = device_info_with(
            vec![
                ("fan", ChannelKind::Speed(SpeedOptions::default())),
                ("power", ChannelKind::InfoOnly),
                ("rgb", ChannelKind::Lighting(vec![])),
                (
                    "screen",
                    ChannelKind::Lcd {
                        modes: vec![],
                        info: None,
                    },
                ),
            ],
            vec![],
        );
        let (channels, _temps) = synthesize_failsafe_seed(&info, &[], &[]);
        let names: Vec<&str> = channels.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"fan"));
        assert!(names.contains(&"power"));
        assert!(names.contains(&"rgb").not()); // lighting excluded
        assert!(names.contains(&"screen").not()); // lcd excluded
                                                  // Stubs carry no metric shape; it is only known from a real read.
        let fan_stub = channels.iter().find(|c| c.name == "fan").unwrap();
        assert!(fan_stub.rpm.is_none());
        assert!(fan_stub.duty.is_none());
    }

    // Goal: a real reading present in the initial read keeps its shape and is not
    // shadowed or duplicated by an info stub. Method: read reports "fan" with
    // rpm/duty; info also declares it as a Speed channel.
    #[test]
    fn synthesize_seed_prefers_real_reading_shape() {
        let info = device_info_with(
            vec![("fan", ChannelKind::Speed(SpeedOptions::default()))],
            vec![],
        );
        let read = vec![fan("fan", 1200, 55.0)];
        let (channels, _temps) = synthesize_failsafe_seed(&info, &read, &[]);
        assert_eq!(channels.len(), 1); // not duplicated by the info stub
        assert_eq!(channels[0].rpm, Some(1200));
        assert_eq!(channels[0].duty, Some(55.0));
    }

    // Goal: the upsert cache replaces an existing sensor in place (last-known-good
    // maintained) and appends a new one, never growing on a repeated name.
    #[test]
    fn upsert_replaces_then_appends() {
        let mut channels = vec![fan("fan", 1000, 40.0)];
        upsert_channel(&mut channels, fan("fan", 1500, 60.0));
        assert_eq!(channels.len(), 1);
        assert_eq!(channels[0].rpm, Some(1500));
        upsert_channel(&mut channels, fan("fan2", 800, 30.0));
        assert_eq!(channels.len(), 2);

        let mut temps = vec![temp("t", 30.0)];
        upsert_temp(&mut temps, temp("t", 45.0));
        assert_eq!(temps.len(), 1);
        assert_eq!(temps[0].temp, 45.0);
        upsert_temp(&mut temps, temp("t2", 50.0));
        assert_eq!(temps.len(), 2);
    }

    /// Writes a plugin directory holding `manifest`, or no manifest file at all when
    /// `manifest` is `None`.
    fn write_plugin(plugins_dir: &Path, dir_name: &str, manifest: Option<&str>) {
        let dir = plugins_dir.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(manifest) = manifest {
            std::fs::write(dir.join(SERVICE_MANIFEST_FILE_NAME), manifest).unwrap();
        }
    }

    /// Goal: one unusable manifest must not cost the others. Plugins are independent, and
    /// the daemon's fan control needs none of them, so the rule is to log the reason and
    /// carry on to the next directory. Every kind of failure is represented here, because
    /// each one takes a different branch: unreadable, bad TOML syntax, and each class of
    /// validation error.
    #[test]
    fn a_bad_manifest_does_not_stop_the_others_loading() {
        crate::rt::test_runtime(async {
            let plugins = tempfile::tempdir().unwrap();
            let root = plugins.path();

            write_plugin(
                root,
                "good_one",
                Some("id = \"good_one\"\ntype = \"device\"\n"),
            );
            write_plugin(
                root,
                "good_two",
                Some(
                    "id = \"good_two\"\ntype = \"device\"\n                     args = [\"--name\", \"My Device\"]\naddress = \"127.0.0.1:11987\"\n",
                ),
            );
            write_plugin(
                root,
                "bad_syntax",
                Some("id = \"bad_syntax\"\ntype = device\n"),
            );
            write_plugin(
                root,
                "bad_address",
                Some("id = \"bad_address\"\ntype = \"device\"\naddress = \"not a hostname\"\n"),
            );
            write_plugin(
                root,
                "bad_args",
                Some("id = \"bad_args\"\ntype = \"device\"\nargs = 42\n"),
            );
            write_plugin(
                root,
                "bad_env",
                Some("id = \"bad_env\"\ntype = \"device\"\nenvs = \"NOEQUALS\"\n"),
            );
            write_plugin(
                root,
                "bad_privileged",
                Some("id = \"bad_privileged\"\ntype = \"device\"\nprivileged = \"true\"\n"),
            );
            write_plugin(root, "bad_proxy", Some(
                "id = \"bad_proxy\"\ntype = \"device\"\nproxy = { enabled = true, port = 80 }\n",
            ));
            write_plugin(
                root,
                "bad_control_char",
                Some("id = \"bad_control_char\"\ntype = \"device\"\nargs = \"--a\\nUser=root\"\n"),
            );
            write_plugin(root, "no_manifest", None);
            // A loose file, which is not a plugin directory at all.
            std::fs::write(root.join("stray.txt"), "ignored").unwrap();

            let found = ServicePluginRepo::find_service_manifests_in(root).await;

            let mut ids: Vec<&str> = found.keys().map(String::as_str).collect();
            ids.sort_unstable();
            assert_eq!(ids, vec!["good_one", "good_two"]);
            assert_eq!(
                found["good_two"].args,
                vec!["--name".to_string(), "My Device".to_string()]
            );
        });
    }

    /// Goal: a duplicate id is skipped rather than silently replacing the first plugin,
    /// and it does not abort the scan either. Which of the two wins depends on directory
    /// order, so only the count is asserted.
    #[test]
    fn a_duplicate_id_keeps_exactly_one_plugin() {
        crate::rt::test_runtime(async {
            let plugins = tempfile::tempdir().unwrap();
            let root = plugins.path();
            let manifest = "id = \"same\"\ntype = \"device\"\n";
            write_plugin(root, "first", Some(manifest));
            write_plugin(root, "second", Some(manifest));
            write_plugin(root, "other", Some("id = \"other\"\ntype = \"device\"\n"));

            let found = ServicePluginRepo::find_service_manifests_in(root).await;

            assert_eq!(found.len(), 2, "{:?}", found.keys());
            assert!(found.contains_key("same"));
            assert!(found.contains_key("other"));
        });
    }

    /// Goal: an empty plugins directory is normal, not an error, and yields nothing.
    #[test]
    fn an_empty_plugins_directory_yields_no_plugins() {
        crate::rt::test_runtime(async {
            let plugins = tempfile::tempdir().unwrap();
            assert!(ServicePluginRepo::find_service_manifests_in(plugins.path())
                .await
                .is_empty());
        });
    }
}

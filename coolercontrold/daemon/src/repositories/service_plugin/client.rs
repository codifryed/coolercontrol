// SPDX-FileCopyrightText: 2025 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::device::{
    ChannelExtensionNames, ChannelInfo, ChannelKind, ChannelStatus, Device, DeviceInfo, DeviceType,
    DeviceUID, DriverInfo, DriverType, Duty, LcdInfo, LcdMode, LcdModeType, LightingMode,
    LightingModeType, SpeedOptions, Temp, TempInfo, TempStatus, UID,
};
use crate::grpc_api::cc_device_service::SERVICE_ID_PREFIX;
use crate::grpc_api::device_service::v1::{
    device_service_client, CustomFunctionOneRequest, EnableManualFanControlRequest,
    FixedDutyRequest, HealthRequest, HealthResponse, InitializeDeviceRequest, LcdRequest,
    LcdSetting, LightingRequest, LightingSetting, ListDevicesRequest, ListDevicesResponse,
    ResetChannelRequest, Rgb, ShutdownRequest, SpeedProfilePoint, SpeedProfileRequest,
    StatusRequest, StatusResponse,
};
use crate::grpc_api::models;
use crate::grpc_api::models::v1::channel_info::Options;
use crate::grpc_api::models::v1::status::Metric;
use crate::grpc_api::models::v1::ChannelExtensionName;
use crate::repositories::service_plugin::service_management::ServiceId;
use crate::repositories::service_plugin::service_manifest::{ConnectionType, ServiceManifest};
use crate::repositories::service_plugin::service_plugin_repo::ServiceDeviceID;
use crate::repositories::service_plugin::transport::PluginChannel;
use crate::repositories::service_plugin::{transport, trust};
use crate::setting::{LcdSettings, LightingSettings, TempSource};
use anyhow::{anyhow, Result};
use log::{debug, error, warn};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::default::Default;
use std::future::Future;
use std::ops::Not;
use std::rc::Rc;
use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::timeout;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::{Code, Request, Status};

use crate::repositories::failsafe::MISSING_STATUS_THRESHOLD;

/// How long a plugin gets to acknowledge the shutdown, lock wait included. Telling it we are
/// leaving is best effort, and the whole stop has to fit in systemd's `TimeoutStopSec` of 10 s.
/// Plugins shut down concurrently, so this does not add up per plugin.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// `MISSING_STATUS_THRESHOLD` is a small `usize` (8), so the cast to `f64` is lossless.
#[allow(clippy::cast_precision_loss)]
fn service_wait_timeout_for(poll_rate: f64) -> Duration {
    debug_assert!(poll_rate >= 0.5);
    debug_assert!(poll_rate <= 5.0);
    Duration::from_secs_f64(poll_rate * MISSING_STATUS_THRESHOLD as f64)
}

/// A refused credential is the one health failure retrying cannot fix. Without this the
/// connection loop exhausts its retries and reports a startup timeout, which sends the user
/// looking for a plugin that is in fact running and answering.
pub fn credential_refusal(err: &anyhow::Error) -> Option<String> {
    let status = err.downcast_ref::<Status>()?;
    let reason = match status.code() {
        // A third-party remote can refuse with nothing to say, and `ExplainRefusals` only
        // rewrites what our own daemon sends.
        Code::Unauthenticated | Code::PermissionDenied if status.message().is_empty() => {
            Some(status.code().to_string())
        }
        Code::Unauthenticated | Code::PermissionDenied => Some(status.message().to_string()),
        _ => None,
    };
    // The caller logs this as the tail of a sentence, so an empty reason would trail off.
    debug_assert!(reason.as_ref().is_none_or(|reason| reason.is_empty().not()));
    reason
}

/// Typed so the bring-up can tell silence apart from an error the plugin returned.
#[derive(Debug, thiserror::Error)]
#[error(
    "TIMEOUT Device Service Plugin {service_id}; waiting to {action}. There may be significant \
     issues handling this device service plugin due to lag."
)]
pub struct NoReply {
    service_id: ServiceId,
    action: String,
}

/// One per `type_index`.
const DEVICES_PER_PLUGIN_MAX: usize = u8::MAX as usize + 1;

/// A device as a plugin listed it.
#[derive(Debug)]
pub struct ListedDevice {
    pub id: ServiceDeviceID,
    /// Earlier daemons saved the device under this name.
    pub sent_name: String,
    pub legacy_uid: UID,
    pub device: Device,
}

type PluginClient = device_service_client::DeviceServiceClient<PluginChannel>;

#[derive(Debug)]
pub struct DeviceServiceClient {
    service_id: ServiceId,

    /// Parsed once at connect time so a malformed token fails where it is read, not on every
    /// request. Absent for a plugin on a Unix socket, a remote that predates authentication, or a
    /// link that cannot carry the token safely.
    credentials: Option<MetadataValue<Ascii>>,

    /// `poll_rate` only changes on daemon restart, so this is computed once in `new`.
    service_wait_timeout: Duration,

    /// `SHUTDOWN_TIMEOUT`, held here so tests can shorten it.
    shutdown_timeout: Duration,

    /// Using a `tokio::Mutex` has the advantage of being able to hold a lock over an await point,
    /// and for the small amount of requests we make, performance is shown to be on par with std.
    service_client: Mutex<PluginClient>,

    /// One cloned client per device, so devices run concurrently. Each sits behind its own
    /// `Mutex`: per-device serialization is essential for hardware safety. The `Rc` lets a caller
    /// clone it out of the map and lock it without holding a `RefCell` borrow across the `.await`.
    device_clients: RefCell<HashMap<DeviceUID, Rc<Mutex<PluginClient>>>>,

    device_ids: RefCell<HashMap<DeviceUID, ServiceDeviceID>>,
}

impl DeviceServiceClient {
    pub async fn connect(
        service_manifest: &ServiceManifest,
        plan: &trust::LinkPlan,
        poll_rate: f64,
        tls_strict: bool,
    ) -> Result<Self> {
        let address = Self::address_from_manifest(service_manifest, plan)?;
        let credentials = Self::outbound_credentials(service_manifest, plan)?;
        let channel = transport::connect(service_manifest, &address, plan, tls_strict).await?;
        let channel = transport::ExplainRefusals::new(channel, service_manifest.id.clone());
        let grpc_client = device_service_client::DeviceServiceClient::new(channel);
        Ok(Self::new(
            service_manifest.id.clone(),
            poll_rate,
            grpc_client,
            credentials,
        ))
    }

    /// Parsed here rather than per request, so a token with characters illegal in a header
    /// refuses the connection. Sending the request anyway would reach the user as the remote
    /// refusing credentials that were never sent.
    fn outbound_credentials(
        service_manifest: &ServiceManifest,
        plan: &trust::LinkPlan,
    ) -> Result<Option<MetadataValue<Ascii>>> {
        let Some(token) = Self::outbound_token(service_manifest, plan) else {
            return Ok(None);
        };
        let value = format!("Bearer {token}").parse().map_err(|err| {
            anyhow!(
                "Device service '{}' has an unusable access token: {err}. Rewrite the '{}' \
                 file in that plugin's directory with the token exactly as the remote \
                 daemon issued it.",
                service_manifest.id,
                trust::TOKEN_FILE_NAME
            )
        })?;
        Ok(Some(value))
    }

    /// `LinkPlan` already ties a token to TLS, but a plugin author can override that with
    /// `tls = false`. The manifest is the plugin's to write and the token is the user's, so the
    /// token is withheld when the link would carry it in the clear off this machine.
    fn outbound_token(
        service_manifest: &ServiceManifest,
        plan: &trust::LinkPlan,
    ) -> Option<String> {
        let token = plan.token()?;
        if Self::link_protects_a_token(service_manifest, plan) {
            return Some(token.to_string());
        }
        error!(
            "Device service '{}' declares an unencrypted connection, so its access token \
             will not be sent. Remove 'tls = false' from that plugin's manifest, or remove \
             the '{}' file if the remote needs no token.",
            service_manifest.id,
            trust::TOKEN_FILE_NAME
        );
        None
    }

    /// Whether a token can travel this link safely: TLS encrypts it, and a link that
    /// never leaves this machine has nothing to eavesdrop on.
    fn link_protects_a_token(service_manifest: &ServiceManifest, plan: &trust::LinkPlan) -> bool {
        if plan.encrypted() {
            return true;
        }
        match &service_manifest.address {
            ConnectionType::Uds(_) => true,
            ConnectionType::Tcp(tcp_address) => {
                trust::is_loopback_host(&transport::host_of(tcp_address))
            }
            ConnectionType::None => false,
        }
    }

    /// `https` exactly when `LinkPlan` says the link is encrypted. Unix sockets stay plain, since
    /// the kernel already scopes them to this machine.
    pub fn address_from_manifest(
        service_manifest: &ServiceManifest,
        plan: &trust::LinkPlan,
    ) -> Result<String> {
        match &service_manifest.address {
            ConnectionType::Uds(uds) => Ok(format!("unix://{}", uds.display())),
            ConnectionType::Tcp(tcp_addr) => {
                let scheme = if plan.encrypted() { "https" } else { "http" };
                Ok(format!("{scheme}://{tcp_addr}"))
            }
            ConnectionType::None => Err(anyhow!("Invalid Connection Type: NONE!")),
        }
    }

    /// Every outbound call goes through here, so a new RPC cannot ship without the token.
    fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        if let Some(credentials) = &self.credentials {
            request
                .metadata_mut()
                .insert("authorization", credentials.clone());
        }
        request
    }

    fn new(
        service_id: ServiceId,
        poll_rate: f64,
        client: PluginClient,
        credentials: Option<MetadataValue<Ascii>>,
    ) -> Self {
        let service_client = Mutex::new(client);
        let service_wait_timeout = service_wait_timeout_for(poll_rate);
        Self {
            service_id,
            credentials,
            service_wait_timeout,
            shutdown_timeout: SHUTDOWN_TIMEOUT,
            service_client,
            device_clients: RefCell::new(HashMap::new()),
            device_ids: RefCell::new(HashMap::new()),
        }
    }

    /// Separate from `new` so a few basic requests can run before the device IDs exist. Runs once
    /// at setup, before any steady-state call, so the `RefCell` borrow never overlaps a read.
    pub async fn with_device_ids(&self, device_ids: Vec<(DeviceUID, ServiceDeviceID)>) {
        let mut device_clients = HashMap::new();
        let mut device_id_map = HashMap::new();
        for (device_uid, service_device_id) in device_ids {
            device_clients.insert(
                device_uid.clone(),
                Rc::new(Mutex::new(self.service_client.lock().await.clone())),
            );
            device_id_map.insert(device_uid, service_device_id);
        }
        *self.device_clients.borrow_mut() = device_clients;
        *self.device_ids.borrow_mut() = device_id_map;
    }

    /// Clones the `Rc<Mutex>`es out of the map so the `RefCell` borrow is not held across the
    /// locks. UID order keeps two service-wide RPCs from each holding a lock the other waits on.
    fn device_clients_in_lock_order(&self) -> Vec<Rc<Mutex<PluginClient>>> {
        let device_clients = self.device_clients.borrow();
        let mut ordered: Vec<_> = device_clients.iter().collect();
        ordered.sort_unstable_by_key(|(device_uid, _)| *device_uid);
        ordered
            .into_iter()
            .map(|(_, device_client)| Rc::clone(device_client))
            .collect()
    }

    /// A service-wide RPC holds every device lock until it returns, so no device RPC overlaps it.
    async fn lock_all_device_clients(
        device_clients: &[Rc<Mutex<PluginClient>>],
    ) -> Vec<MutexGuard<'_, PluginClient>> {
        let mut device_guards = Vec::with_capacity(device_clients.len());
        for device_client in device_clients {
            device_guards.push(device_client.lock().await);
        }
        debug_assert_eq!(device_guards.len(), device_clients.len());
        device_guards
    }

    fn get_device_client(&self, device_uid: &DeviceUID) -> Result<Rc<Mutex<PluginClient>>> {
        self.device_clients
            .borrow()
            .get(device_uid)
            .cloned()
            .ok_or_else(|| anyhow!("Device {device_uid} not found"))
    }

    fn get_service_device_id(&self, device_uid: &DeviceUID) -> Result<ServiceDeviceID> {
        self.device_ids
            .borrow()
            .get(device_uid)
            .cloned()
            .ok_or_else(|| anyhow!("Service Device {device_uid} ID not found"))
    }

    /// Runs `call` within the wait timeout. `call` takes the lock and makes the RPC, and the
    /// deadline has to span both: a silent peer never fails an RPC on its own, it only leaves
    /// the request in the TCP retransmit queue for minutes. `action` finishes the sentence
    /// "waiting to ...", and is only built on a timeout.
    async fn timed<T>(
        &self,
        action: impl FnOnce() -> String,
        call: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        timeout(self.service_wait_timeout, call)
            .await
            .unwrap_or_else(|_| {
                Err(NoReply {
                    service_id: self.service_id.clone(),
                    action: action(),
                }
                .into())
            })
    }

    /// Health is the gate the connection loop retries, so this one carries the `Status`
    /// instead of stringifying it: see [`credential_refusal`].
    pub async fn health(&self) -> Result<HealthResponse> {
        self.timed(|| "get health status".to_owned(), async {
            // Health touches no device, so it skips the wait for the per-device clients.
            let mut service_client = self.service_client.lock().await;
            let request = self.request(HealthRequest {});
            service_client
                .health(request)
                .await
                .map(tonic::Response::into_inner)
                .map_err(|status| anyhow::Error::new(status).context("Failed to get health status"))
        })
        .await
    }

    /// Returns the raw (`Send`) response: `Device` is `!Send`, so the caller maps it on the main
    /// thread via `map_devices`.
    pub async fn list_devices_raw(&self) -> Result<ListDevicesResponse> {
        self.timed(|| "list devices".to_owned(), async {
            let device_clients = self.device_clients_in_lock_order();
            let _device_guards = Self::lock_all_device_clients(&device_clients).await;
            let request = self.request(ListDevicesRequest {});
            let mut service_client = self.service_client.lock().await;
            service_client
                .list_devices(request)
                .await
                .map(tonic::Response::into_inner)
                .map_err(|status| anyhow!("Failed to list devices: {status}"))
        })
        .await
    }

    pub async fn initialize_device(&self, device_uid: &DeviceUID) -> Result<()> {
        self.timed(|| format!("initialize device {device_uid}"), async {
            let device_clients = self.device_clients_in_lock_order();
            let _device_guards = Self::lock_all_device_clients(&device_clients).await;
            let request = self.request(InitializeDeviceRequest {
                device_id: self.get_service_device_id(device_uid)?,
            });
            let mut service_client = self.service_client.lock().await;
            service_client
                .initialize_device(request)
                .await
                .map(|_| ())
                .map_err(|s| anyhow!("Failed to initialize device {device_uid}: {s}"))
        })
        .await
    }

    pub async fn shutdown(&self) -> Result<()> {
        let call = async {
            let device_clients = self.device_clients_in_lock_order();
            let _device_guards = Self::lock_all_device_clients(&device_clients).await;
            let request = self.request(ShutdownRequest {});
            let mut service_client = self.service_client.lock().await;
            match service_client.shutdown(request).await {
                Ok(_) => Ok(()),
                // Service already down (e.g. systemd shut it down before us).
                Err(s) if s.code() == tonic::Code::Unavailable => Ok(()),
                Err(s) => Err(anyhow!("Failed to shutdown service: {s}")),
            }
        };
        // No answer reads like `Unavailable`: an unreachable remote is nothing to act on at stop.
        let Ok(result) = timeout(self.shutdown_timeout, call).await else {
            debug!(
                "Device Service Plugin {} did not acknowledge the shutdown",
                self.service_id
            );
            return Ok(());
        };
        result
    }

    /// Static so the main-side proxy handle can map without the sidecar-resident client: `Device`
    /// is `!Send` and cannot be built on the sidecar and sent back.
    pub fn map_devices(
        service_id: &ServiceId,
        client_address: &str,
        poll_rate: f64,
        mut devices_response: ListDevicesResponse,
    ) -> Vec<ListedDevice> {
        let listed_count = devices_response.devices.len();
        if listed_count > DEVICES_PER_PLUGIN_MAX {
            warn!(
                "Plugin {service_id} lists {listed_count} devices. Only the first \
                 {DEVICES_PER_PLUGIN_MAX} are used."
            );
            devices_response.devices.truncate(DEVICES_PER_PLUGIN_MAX);
        }
        let identifiers = Self::unique_identifiers(service_id, &devices_response.devices);
        let mut devices = Vec::with_capacity(identifiers.len());
        let indexed = (0..=u8::MAX).zip(devices_response.devices);
        for ((index, mut device_res), identifier) in indexed.zip(identifiers) {
            let legacy_uid =
                Device::legacy_plugin_uid(&device_res.name, index, device_res.uid_info.as_deref());
            let sent_name = device_res.name.clone();
            Self::name_linked_device(service_id, &mut device_res);
            let device_info = device_res
                .info
                .map_or_else(DeviceInfo::default, |info_res| {
                    Self::map_device_info(client_address, info_res)
                });
            devices.push(ListedDevice {
                id: device_res.id,
                sent_name,
                legacy_uid,
                device: Device::new(
                    device_res.name,
                    DeviceType::ServicePlugin,
                    index,
                    None,
                    device_info,
                    Some(identifier),
                    poll_rate,
                ),
            });
        }
        devices
    }

    /// A linked daemon leads its device names with its hostname, which can change and may mean
    /// nothing to the user. The plugin ID is the name the user gave that daemon. The model gets
    /// it too, since the UI shows a model in place of the name.
    fn name_linked_device(service_id: &ServiceId, device_res: &mut models::v1::Device) {
        debug_assert!(service_id.is_empty().not());
        let Some(info) = device_res.info.as_mut() else {
            return;
        };
        let Some(driver_info) = info.driver_info.as_ref() else {
            return;
        };
        let Some(own_name) = Self::name_without_hostname(&driver_info.locations, &device_res.name)
        else {
            return;
        };
        device_res.name = format!("{service_id}: {own_name}");
        if let Some(model) = info.model.as_mut().filter(|model| model.is_empty().not()) {
            *model = format!("{service_id}: {model}");
        }
    }

    /// None unless a linked daemon sent the device.
    fn name_without_hostname<'a>(locations: &[String], name: &'a str) -> Option<&'a str> {
        locations
            .iter()
            .filter_map(|location| location.strip_prefix(SERVICE_ID_PREFIX))
            .find_map(|hostname| name.strip_prefix(hostname)?.strip_prefix('-'))
    }

    /// One per device, in list order. Assigned in device ID order, so that devices sharing a
    /// `uid_info` do not swap UIDs when the plugin lists them in another order.
    fn unique_identifiers(service_id: &ServiceId, devices: &[models::v1::Device]) -> Vec<String> {
        assert!(devices.len() <= DEVICES_PER_PLUGIN_MAX);
        let mut positions: Vec<usize> = (0..devices.len()).collect();
        positions.sort_by_key(|position| devices[*position].id.as_str());
        let mut assigned_uids = HashSet::with_capacity(devices.len());
        let mut identifiers = vec![String::new(); devices.len()];
        for position in positions {
            identifiers[position] =
                Self::unique_identifier(service_id, &mut assigned_uids, &devices[position]);
        }
        debug_assert_eq!(assigned_uids.len(), devices.len());
        identifiers
    }

    /// Led by the plugin's ID, since plugins choose the rest without knowing of each other: every
    /// linked daemon sends the same `uid_info` for its Custom Sensors. The `/` cannot be part of a
    /// plugin ID, so no two pairs join to the same identifier.
    fn unique_identifier(
        service_id: &ServiceId,
        assigned_uids: &mut HashSet<UID>,
        device_res: &models::v1::Device,
    ) -> String {
        debug_assert!(service_id.is_empty().not());
        debug_assert!(service_id.contains('/').not());
        let by_id = format!("{service_id}/{}", device_res.id);
        let by_uid_info = device_res
            .uid_info
            .as_deref()
            .filter(|uid_info| uid_info.trim().is_empty().not())
            .map(|uid_info| format!("{service_id}/{uid_info}"));
        let (identifier, _) = Device::assign_unique(
            assigned_uids,
            DeviceType::ServicePlugin,
            &device_res.name,
            by_uid_info.as_deref().unwrap_or(&by_id),
            &[&by_id],
        );
        identifier
    }

    fn map_device_info(client_address: &str, info_res: models::v1::DeviceInfo) -> DeviceInfo {
        DeviceInfo {
            channels: Self::map_device_info_channels(info_res.channels),
            temps: Self::map_device_info_temps(info_res.temps),
            lighting_speeds: info_res.lighting_speeds,
            temp_min: info_res.temp_min.map_or(0, safe_u8_temp),
            // The defaults `device_info.proto` promises plugins that omit these.
            temp_max: info_res.temp_max.map_or(100, safe_u8_temp),
            profile_max_length: info_res
                .profile_max_length
                .map_or(17, |length| safe_u8(length, "profile_max_length")),
            profile_min_length: info_res
                .profile_min_length
                .map_or(2, |length| safe_u8(length, "profile_min_length")),
            model: info_res.model,
            thinkpad_fan_control: None,
            fan_control_toggle: None,
            amd_gpu_overdrive: None,
            per_thread_freq: None,
            details: Vec::new(),
            driver_info: info_res.driver_info.map_or_else(
                || DriverInfo {
                    drv_type: DriverType::External,
                    ..Default::default()
                },
                |d| DriverInfo {
                    drv_type: DriverType::External,
                    name: d.name,
                    version: d.version,
                    locations: Self::add_address_to_locations(client_address, d.locations),
                },
            ),
        }
    }

    fn map_device_info_channels(
        channel_info_res: HashMap<String, models::v1::ChannelInfo>,
    ) -> HashMap<String, ChannelInfo> {
        channel_info_res
            .into_iter()
            .map(|(channel_name, channel_info_res)| {
                (channel_name, Self::map_channel_info(channel_info_res))
            })
            .collect()
    }

    fn map_channel_info(channel_info_res: models::v1::ChannelInfo) -> ChannelInfo {
        let kind = match channel_info_res.options {
            Some(Options::SpeedOptions(speed_options)) => ChannelKind::Speed(SpeedOptions {
                min_duty: safe_u8(speed_options.min_duty, "min_duty"),
                max_duty: safe_u8(speed_options.max_duty, "max_duty"),
                fixed_enabled: speed_options.fixed_enabled,
                extension: Self::map_channel_extension_names(speed_options.extension),
            }),
            Some(Options::LightingModes(lighting_modes)) => ChannelKind::Lighting(
                lighting_modes
                    .lighting_mode
                    .into_iter()
                    .map(|mode| LightingMode {
                        frontend_name: mode.frontend_name.unwrap_or_else(|| mode.name.clone()),
                        name: mode.name,
                        min_colors: safe_u8(mode.min_colors, "min_colors"),
                        max_colors: safe_u8(mode.max_colors, "max_colors"),
                        speed_enabled: mode.speed_enabled,
                        backward_enabled: mode.backward_enabled,
                        type_: LightingModeType::Custom,
                    })
                    .collect(),
            ),
            Some(Options::LcdInfo(lcd_info)) => {
                let modes = lcd_info
                    .lcd_modes
                    .into_iter()
                    .map(|mode| LcdMode {
                        frontend_name: mode.frontend_name.unwrap_or_else(|| mode.name.clone()),
                        name: mode.name,
                        brightness: mode.brightness,
                        orientation: mode.orientation,
                        image: mode.image,
                        colors_min: 0,
                        colors_max: 0,
                        type_: LcdModeType::None,
                    })
                    .collect();
                let info = Some(LcdInfo {
                    screen_width: lcd_info.screen_width,
                    screen_height: lcd_info.screen_height,
                    max_image_size_bytes: lcd_info.max_image_size_bytes,
                    // The plugin protocol carries no gif field, and every screen but one can.
                    gif_supported: true,
                });
                ChannelKind::Lcd { modes, info }
            }
            None => ChannelKind::InfoOnly,
        };
        ChannelInfo {
            label: channel_info_res.label,
            kind,
        }
    }

    fn map_channel_extension_names(extension_res: Option<i32>) -> Option<ChannelExtensionNames> {
        extension_res.and_then(|ext| match ChannelExtensionName::try_from(ext) {
            Ok(ChannelExtensionName::AmdRdnaGpu) => Some(ChannelExtensionNames::AmdRdnaGpu),
            Ok(ChannelExtensionName::AutoHwCurve) => Some(ChannelExtensionNames::AutoHWCurve),
            Ok(ChannelExtensionName::Unspecified) | Err(_) => None,
        })
    }

    fn map_device_info_temps(
        temp_info_res: HashMap<String, models::v1::TempInfo>,
    ) -> HashMap<String, TempInfo> {
        temp_info_res
            .into_iter()
            .map(|(temp_name, temp_info)| {
                (
                    temp_name,
                    TempInfo {
                        label: temp_info.label,
                        number: safe_u8(temp_info.number, "temp number"),
                    },
                )
            })
            .collect()
    }

    fn add_address_to_locations(client_address: &str, mut locations: Vec<String>) -> Vec<String> {
        locations.push(client_address.to_owned());
        locations
    }

    pub async fn status(
        &self,
        device_uid: &DeviceUID,
    ) -> Result<(Vec<ChannelStatus>, Vec<TempStatus>)> {
        let device_client = self.get_device_client(device_uid)?;
        self.timed(|| format!("get device: {device_uid} status"), async {
            let mut device_client = device_client.lock().await;
            let request = self.request(StatusRequest {
                device_id: self.get_service_device_id(device_uid)?,
            });
            device_client
                .status(request)
                .await
                .map(Self::map_status)
                .map_err(|s| anyhow!("Failed to get device: {device_uid} status: {s}"))
        })
        .await
    }

    fn map_status(
        status_response: tonic::Response<StatusResponse>,
    ) -> (Vec<ChannelStatus>, Vec<TempStatus>) {
        let statuses = status_response.into_inner().status;
        // Sized up front, so no push regrows either list.
        let temp_count = statuses
            .iter()
            .filter(|status| matches!(status.metric, Some(Metric::Temp(_))))
            .count();
        let mut channel_status = Vec::with_capacity(statuses.len() - temp_count);
        let mut temp_status = Vec::with_capacity(temp_count);
        for status in statuses {
            let Some(metric) = status.metric else {
                error!("Status Metric is missing for {}", status.id);
                continue;
            };
            match metric {
                Metric::Temp(temp) => {
                    temp_status.push(TempStatus {
                        name: status.id,
                        temp,
                    });
                }
                Metric::Speed(speed) => {
                    channel_status.push(ChannelStatus {
                        name: status.id,
                        rpm: speed.rpm,
                        duty: speed.duty,
                        ..Default::default()
                    });
                }
                Metric::Mhz(freq) => {
                    channel_status.push(ChannelStatus {
                        name: status.id,
                        freq: Some(freq),
                        ..Default::default()
                    });
                }
                Metric::Watts(watts) => {
                    channel_status.push(ChannelStatus {
                        name: status.id,
                        watts: Some(watts),
                        ..Default::default()
                    });
                }
            }
        }
        debug_assert_eq!(temp_status.len(), temp_count);
        (channel_status, temp_status)
    }

    pub async fn reset_channel(&self, device_uid: &DeviceUID, channel_name: &str) -> Result<()> {
        let device_client = self.get_device_client(device_uid)?;
        self.timed(
            || format!("reset device: {device_uid} channel: {channel_name}"),
            async {
                let mut device_client = device_client.lock().await;
                let request = self.request(ResetChannelRequest {
                    device_id: self.get_service_device_id(device_uid)?,
                    channel_id: channel_name.to_owned(),
                });
                device_client
                    .reset_channel(request)
                    .await
                    .map(|_| ())
                    .map_err(|s| {
                        anyhow!("Failed to reset device: {device_uid} channel: {channel_name}: {s}")
                    })
            },
        )
        .await
    }
    pub async fn enable_manual_fan_control(
        &self,
        device_uid: &DeviceUID,
        channel_name: &str,
    ) -> Result<()> {
        let device_client = self.get_device_client(device_uid)?;
        self.timed(
            || {
                format!(
                    "enable manual fan control for device: {device_uid} channel: {channel_name}"
                )
            },
            async {
                let mut device_client = device_client.lock().await;
                let request = self.request(EnableManualFanControlRequest {
                    device_id: self.get_service_device_id(device_uid)?,
                    channel_id: channel_name.to_owned(),
                });
                device_client
                    .enable_manual_fan_control(request)
                    .await
                    .map(|_| ())
                    .map_err(|s| {
                        anyhow!(
                            "Failed to enable manual fan control for device: {device_uid} \
                             channel: {channel_name}: {s}"
                        )
                    })
            },
        )
        .await
    }
    pub async fn fixed_duty(
        &self,
        device_uid: &DeviceUID,
        channel_name: &str,
        duty: Duty,
    ) -> Result<()> {
        let device_client = self.get_device_client(device_uid)?;
        self.timed(
            || format!("set fixed duty for device: {device_uid} channel: {channel_name}"),
            async {
                let mut device_client = device_client.lock().await;
                let request = self.request(FixedDutyRequest {
                    device_id: self.get_service_device_id(device_uid)?,
                    channel_id: channel_name.to_owned(),
                    duty: i32::from(duty),
                });
                device_client
                    .fixed_duty(request)
                    .await
                    .map(|_| ())
                    .map_err(|s| {
                        anyhow!(
                            "Failed to set fixed duty for device: {device_uid} channel: \
                             {channel_name}: {s}"
                        )
                    })
            },
        )
        .await
    }
    pub async fn speed_profile(
        &self,
        device_uid: &DeviceUID,
        channel_name: &str,
        temp_source: &TempSource,
        speed_profile: &[(Temp, Duty)],
    ) -> Result<()> {
        let device_client = self.get_device_client(device_uid)?;
        self.timed(
            || format!("set speed profile for device: {device_uid} channel: {channel_name}"),
            async {
                let mut device_client = device_client.lock().await;
                let mut req_speed_profile = Vec::new();
                for (temp, duty) in speed_profile {
                    req_speed_profile.push(SpeedProfilePoint {
                        temp: *temp,
                        duty: u32::from(*duty),
                    });
                }
                let request = self.request(SpeedProfileRequest {
                    device_id: self.get_service_device_id(device_uid)?,
                    channel_id: channel_name.to_owned(),
                    temp_source_id: Some(temp_source.temp_name.clone()),
                    speed_profile: req_speed_profile,
                });
                device_client
                    .speed_profile(request)
                    .await
                    .map(|_| ())
                    .map_err(|s| {
                        anyhow!(
                            "Failed to set speed profile for device: {device_uid} channel: \
                             {channel_name}: {s}"
                        )
                    })
            },
        )
        .await
    }

    pub async fn lighting(
        &self,
        device_uid: &DeviceUID,
        channel_name: &str,
        lighting: &LightingSettings,
    ) -> Result<()> {
        let device_client = self.get_device_client(device_uid)?;
        self.timed(
            || format!("set lighting for device: {device_uid} channel: {channel_name}"),
            async {
                let mut device_client = device_client.lock().await;
                let mut colors = vec![];
                for (r, g, b) in &lighting.colors {
                    colors.push(Rgb {
                        r: u32::from(*r),
                        g: u32::from(*g),
                        b: u32::from(*b),
                    });
                }
                let lighting_setting = LightingSetting {
                    mode: lighting.mode.clone(),
                    speed: lighting.speed.clone(),
                    backward: lighting.backward,
                    colors,
                };
                let request = self.request(LightingRequest {
                    device_id: self.get_service_device_id(device_uid)?,
                    channel_id: channel_name.to_owned(),
                    setting: Some(lighting_setting),
                });
                device_client
                    .lighting(request)
                    .await
                    .map(|_| ())
                    .map_err(|s| {
                        anyhow!(
                            "Failed to set lighting for device: {device_uid} channel: \
                             {channel_name}: {s}"
                        )
                    })
            },
        )
        .await
    }
    pub async fn lcd(
        &self,
        device_uid: &DeviceUID,
        channel_name: &str,
        lcd: &LcdSettings,
    ) -> Result<()> {
        let device_client = self.get_device_client(device_uid)?;
        self.timed(
            || format!("set LCD for device: {device_uid} channel: {channel_name}"),
            async {
                let mut device_client = device_client.lock().await;
                let lcd_setting = LcdSetting {
                    mode: lcd.mode.to_string(),
                    brightness: lcd.brightness.map(u32::from),
                    orientation: lcd.orientation.map(u32::from),
                    image_path: lcd.image_file_processed().cloned(),
                };
                let request = self.request(LcdRequest {
                    device_id: self.get_service_device_id(device_uid)?,
                    channel_id: channel_name.to_owned(),
                    setting: Some(lcd_setting),
                });
                device_client.lcd(request).await.map(|_| ()).map_err(|s| {
                    anyhow!(
                        "Failed to set LCD for device: {device_uid} channel: \
                             {channel_name}: {s}"
                    )
                })
            },
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn custom_function_one(&self) -> Result<()> {
        self.timed(|| "apply custom function".to_owned(), async {
            let mut service_client = self.service_client.lock().await;
            let request = self.request(CustomFunctionOneRequest {});
            service_client
                .custom_function_one(request)
                .await
                .map(|_| ())
                .map_err(|s| anyhow!("Failed to apply custom function: {s}"))
        })
        .await
    }
}

#[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
fn safe_u8_temp(value: f64) -> u8 {
    if value < 0. {
        error!("Negative f64 temp number from Device Service detected.");
        return 0;
    } else if value > 200. {
        error!("High f64 temp number from Device Service detected.");
        return 200;
    }
    value as u8
}

#[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
fn safe_u8(value: u32, value_name: &str) -> u8 {
    if value > 255 {
        error!("{value_name} of {value} from Device Service is above 255, using 255.");
        return 255;
    }
    value as u8
}

#[cfg(test)]
impl DeviceServiceClient {
    pub fn over_channel(service_id: ServiceId, channel: tonic::transport::Channel) -> Self {
        let channel = transport::ExplainRefusals::new(channel, service_id.clone());
        let grpc_client = device_service_client::DeviceServiceClient::new(channel);
        Self::new(service_id, 1.0, grpc_client, None)
    }
}

#[cfg(test)]
mod wait_timeout_tests {
    use super::*;

    #[test]
    fn wait_timeout_matches_legacy_at_default_poll_rate() {
        assert_eq!(service_wait_timeout_for(1.0), Duration::from_secs(8));
    }

    #[test]
    fn wait_timeout_scales_with_poll_rate() {
        // The wait tracks MISSING_STATUS_THRESHOLD * poll_rate so a stalled service bails just as a
        // remote client is declared unresponsive.
        assert_eq!(service_wait_timeout_for(0.5), Duration::from_secs(4));
        assert_eq!(service_wait_timeout_for(5.0), Duration::from_secs(40));
    }
}

#[cfg(test)]
pub mod credential_tests {
    use super::*;
    use crate::repositories::service_plugin::service_manifest::ServiceType;
    use std::ops::Not;
    use std::path::PathBuf;

    #[cfg(feature = "gated-tests")]
    fn manifest(address: ConnectionType) -> ServiceManifest {
        manifest_in(
            address,
            PathBuf::from("/var/lib/coolercontrol/plugins/test_service"),
        )
    }

    /// A manifest whose directory really exists, so the token file can be created or left
    /// absent and `LinkPlan::resolve` reads the same thing the daemon would.
    pub fn manifest_in(address: ConnectionType, path: PathBuf) -> ServiceManifest {
        ServiceManifest {
            id: "test_service".to_string(),
            service_type: ServiceType::Device,
            description: None,
            version: None,
            url: None,
            executable: None,
            args: Vec::new(),
            envs: Vec::new(),
            address,
            tls: None,
            privileged: false,
            proxy: None,
            path,
        }
    }

    fn write_token(dir: &std::path::Path) {
        std::fs::write(dir.join(trust::TOKEN_FILE_NAME), "cc_secret\n").unwrap();
    }

    async fn plan_for(manifest: &ServiceManifest) -> trust::LinkPlan {
        trust::LinkPlan::resolve(manifest).await
    }

    const REMOTE: &str = "192.168.1.100:11987";

    /// The compatibility rule: an older daemon and every third-party plugin serving plain h2c on
    /// TCP keep working after this daemon is upgraded.
    #[test]
    fn a_tcp_service_without_a_token_stays_plaintext() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let manifest = manifest_in(
                ConnectionType::Tcp(REMOTE.to_string()),
                dir.path().to_path_buf(),
            );
            let plan = plan_for(&manifest).await;
            assert!(plan.encrypted().not());
            assert_eq!(
                DeviceServiceClient::address_from_manifest(&manifest, &plan).unwrap(),
                format!("http://{REMOTE}")
            );
        });
    }

    /// Placing a token says the remote is an upgraded daemon, so it switches the link to `https`:
    /// the token must never cross a network in the clear.
    #[test]
    fn a_token_switches_the_link_to_tls() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            write_token(dir.path());
            let manifest = manifest_in(
                ConnectionType::Tcp(REMOTE.to_string()),
                dir.path().to_path_buf(),
            );
            let plan = plan_for(&manifest).await;
            assert!(plan.encrypted());
            assert_eq!(
                DeviceServiceClient::address_from_manifest(&manifest, &plan).unwrap(),
                format!("https://{REMOTE}")
            );
            assert!(DeviceServiceClient::outbound_token(&manifest, &plan).is_some());
        });
    }

    /// A plugin author knows whether their server terminates TLS, so their declaration overrides
    /// the token-derived default. A remote with `tls_enabled = false` needs this.
    #[test]
    fn the_manifest_tls_field_overrides_the_token() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let mut forced_on = manifest_in(
                ConnectionType::Tcp(REMOTE.to_string()),
                dir.path().to_path_buf(),
            );
            forced_on.tls = Some(true);
            let on_plan = plan_for(&forced_on).await;
            assert!(on_plan.encrypted());
            assert_eq!(
                DeviceServiceClient::address_from_manifest(&forced_on, &on_plan).unwrap(),
                format!("https://{REMOTE}")
            );

            write_token(dir.path());
            let mut forced_off = manifest_in(
                ConnectionType::Tcp(REMOTE.to_string()),
                dir.path().to_path_buf(),
            );
            forced_off.tls = Some(false);
            let off_plan = plan_for(&forced_off).await;
            assert!(off_plan.encrypted().not());
            assert_eq!(
                DeviceServiceClient::address_from_manifest(&forced_off, &off_plan).unwrap(),
                format!("http://{REMOTE}")
            );
        });
    }

    #[test]
    fn a_plaintext_remote_never_receives_the_token() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            write_token(dir.path());
            let mut manifest = manifest_in(
                ConnectionType::Tcp(REMOTE.to_string()),
                dir.path().to_path_buf(),
            );
            manifest.tls = Some(false);
            let plan = plan_for(&manifest).await;
            assert!(DeviceServiceClient::outbound_token(&manifest, &plan).is_none());
        });
    }

    /// A loopback peer and a Unix socket never leave this machine, so there is nothing to
    /// eavesdrop on and a local plugin still gets its token.
    #[test]
    fn a_local_plaintext_link_still_carries_the_token() {
        for address in [
            ConnectionType::Tcp("127.0.0.1:11987".to_string()),
            ConnectionType::Tcp("[::1]:11987".to_string()),
            ConnectionType::Tcp("localhost:11987".to_string()),
            ConnectionType::Uds(PathBuf::from("/run/test.sock")),
        ] {
            let dir = tempfile::tempdir().unwrap();
            write_token(dir.path());
            let mut manifest = manifest_in(address.clone(), dir.path().to_path_buf());
            manifest.tls = Some(false);
            let plan = crate::rt::test_runtime(plan_for(&manifest));
            assert!(
                DeviceServiceClient::outbound_token(&manifest, &plan).is_some(),
                "{address:?} should still carry the token"
            );
        }
    }

    /// Sent unauthenticated, it would earn an `Unauthenticated` that reads to the user as
    /// credentials being refused when none were sent, on every RPC instead of once.
    #[test]
    fn an_unusable_token_refuses_the_connection() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            // Survives the trim in `read_token`, but is illegal in a header value.
            std::fs::write(dir.path().join(trust::TOKEN_FILE_NAME), "cc_\u{7f}bad\n").unwrap();
            let manifest = manifest_in(
                ConnectionType::Tcp(REMOTE.to_string()),
                dir.path().to_path_buf(),
            );
            let plan = plan_for(&manifest).await;
            assert!(plan.token().is_some(), "the token must reach the parser");

            let error = DeviceServiceClient::outbound_credentials(&manifest, &plan)
                .expect_err("an unusable token must refuse the connection");
            let message = error.to_string();
            assert!(message.contains("test_service"), "{message}");
            assert!(message.contains(trust::TOKEN_FILE_NAME), "{message}");
        });
    }

    /// Shows the refusal above is not simply rejecting everything.
    #[test]
    fn a_usable_token_becomes_a_bearer_header() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            write_token(dir.path());
            let manifest = manifest_in(
                ConnectionType::Tcp(REMOTE.to_string()),
                dir.path().to_path_buf(),
            );
            let plan = plan_for(&manifest).await;
            let credentials = DeviceServiceClient::outbound_credentials(&manifest, &plan)
                .unwrap()
                .expect("a token on a TLS link is sent");
            assert_eq!(credentials.to_str().unwrap(), "Bearer cc_secret");
        });
    }

    /// The kernel already scopes Unix sockets to this machine, so TLS would add a certificate to
    /// manage for no gain.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn uds_services_stay_plaintext() {
        crate::rt::test_runtime(async {
            let uds = manifest(ConnectionType::Uds(PathBuf::from("/run/test.sock")));
            let plan = plan_for(&uds).await;
            let address = DeviceServiceClient::address_from_manifest(&uds, &plan).unwrap();
            assert_eq!(address, "unix:///run/test.sock");
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn missing_address_is_an_error() {
        crate::rt::test_runtime(async {
            let none = manifest(ConnectionType::None);
            let plan = plan_for(&none).await;
            assert!(DeviceServiceClient::address_from_manifest(&none, &plan).is_err());
        });
    }

    /// The error exactly as `health` builds it, so these test the shape the connection
    /// loop actually receives.
    fn health_error(status: Status) -> anyhow::Error {
        anyhow::Error::new(status).context("Failed to get health status")
    }

    /// The whole mechanism rests on the downcast reaching past the `context` wrapper `health`
    /// adds. A plain `anyhow!("{status}")` would defeat it silently.
    #[test]
    fn a_refusal_is_recognised_through_the_context() {
        let refused = health_error(Status::unauthenticated("put a token in the 'token' file"));
        assert_eq!(
            credential_refusal(&refused).as_deref(),
            Some("put a token in the 'token' file")
        );

        let scope = health_error(Status::permission_denied("this token cannot read devices"));
        assert_eq!(
            credential_refusal(&scope).as_deref(),
            Some("this token cannot read devices")
        );

        // A status formatted into a message carries no code, so nothing downstream can tell the
        // two apart.
        let stringified = anyhow!(
            "Failed to get health status: {}",
            Status::unauthenticated("x")
        );
        assert_eq!(credential_refusal(&stringified), None);
    }

    #[test]
    fn a_silent_refusal_falls_back_to_the_code() {
        let silent = health_error(Status::unauthenticated(""));
        let reason = credential_refusal(&silent).expect("a refusal is still a refusal");
        assert!(reason.is_empty().not(), "{reason}");
        assert_eq!(reason, Code::Unauthenticated.to_string());
    }

    /// Classifying any of these as a refusal would drop a plugin that is merely still starting up.
    #[test]
    fn other_failures_stay_retryable() {
        for status in [
            Status::unavailable("connection refused"),
            Status::deadline_exceeded("timed out"),
            Status::internal("it broke"),
            Status::unimplemented("no such method"),
            Status::resource_exhausted("too many attempts"),
        ] {
            let code = status.code();
            let err = health_error(status);
            assert_eq!(credential_refusal(&err), None, "{code} must be retryable");
        }

        // The timeout arm of `health` never sees a status at all.
        let timeout = anyhow::Error::new(NoReply {
            service_id: "test_service".to_owned(),
            action: "get health status".to_owned(),
        });
        assert_eq!(credential_refusal(&timeout), None);
    }
}

/// Calls against a stub plugin served from another thread, so the counter on this thread sees
/// only the client's allocations.
#[cfg(test)]
#[cfg(feature = "gated-tests")]
mod stub_plugin_tests {
    use super::*;
    use crate::grpc_api::device_service::v1::device_service_server::{
        DeviceService, DeviceServiceServer,
    };
    use crate::grpc_api::device_service::v1::{
        CustomFunctionOneResponse, EnableManualFanControlResponse, FixedDutyResponse,
        InitializeDeviceResponse, LcdResponse, LightingResponse, ResetChannelResponse,
        ShutdownResponse, SpeedProfileResponse,
    };
    use crate::grpc_api::models::v1::status::FanSpeed;
    use crate::setting::LcdModeKind;
    use std::fmt::Debug;
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::time::timeout;
    use tonic::Response;

    type Reply<T> = std::result::Result<Response<T>, Status>;

    /// Far past every deadline here, so a call that fails on it was never bounded.
    const GUARD: Duration = Duration::from_secs(10);
    const DEADLINE: Duration = Duration::from_millis(100);
    const DEVICE_UID: &str = "device-uid";
    const CHANNEL: &str = "fan1";

    struct StubPlugin {
        /// While set, every call is accepted and never answered: a peer gone silent.
        silent: Arc<AtomicBool>,
    }

    impl StubPlugin {
        async fn stall_while_silent(&self) {
            if self.silent.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
        }

        /// A status of `count` temps followed by `count` fans.
        fn reply(count: usize) -> Response<StatusResponse> {
            let temps = (1..=count).map(|number| models::v1::Status {
                id: format!("temp{number}"),
                metric: Some(Metric::Temp(40.0)),
            });
            let fans = (1..=count).map(|number| models::v1::Status {
                id: format!("fan{number}"),
                metric: Some(Metric::Speed(FanSpeed {
                    duty: Some(50.0),
                    rpm: Some(1200),
                })),
            });
            Response::new(StatusResponse {
                status: temps.chain(fans).collect(),
            })
        }
    }

    fn unsupported<T>() -> Reply<T> {
        Err(Status::unimplemented("stub"))
    }

    #[tonic::async_trait]
    impl DeviceService for StubPlugin {
        async fn health(&self, _: Request<HealthRequest>) -> Reply<HealthResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn list_devices(&self, _: Request<ListDevicesRequest>) -> Reply<ListDevicesResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn initialize_device(
            &self,
            _: Request<InitializeDeviceRequest>,
        ) -> Reply<InitializeDeviceResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn shutdown(&self, _: Request<ShutdownRequest>) -> Reply<ShutdownResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn status(&self, _: Request<StatusRequest>) -> Reply<StatusResponse> {
            self.stall_while_silent().await;
            Ok(Self::reply(2))
        }

        async fn reset_channel(
            &self,
            _: Request<ResetChannelRequest>,
        ) -> Reply<ResetChannelResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn enable_manual_fan_control(
            &self,
            _: Request<EnableManualFanControlRequest>,
        ) -> Reply<EnableManualFanControlResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn fixed_duty(&self, _: Request<FixedDutyRequest>) -> Reply<FixedDutyResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn speed_profile(
            &self,
            _: Request<SpeedProfileRequest>,
        ) -> Reply<SpeedProfileResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn lighting(&self, _: Request<LightingRequest>) -> Reply<LightingResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn lcd(&self, _: Request<LcdRequest>) -> Reply<LcdResponse> {
            self.stall_while_silent().await;
            unsupported()
        }

        async fn custom_function_one(
            &self,
            _: Request<CustomFunctionOneRequest>,
        ) -> Reply<CustomFunctionOneResponse> {
            self.stall_while_silent().await;
            unsupported()
        }
    }

    /// The returned switch silences the stub.
    fn serve_stub(path: &std::path::Path) -> Arc<AtomicBool> {
        let silent = Arc::new(AtomicBool::new(false));
        let plugin = StubPlugin {
            silent: Arc::clone(&silent),
        };
        let listener = std::os::unix::net::UnixListener::bind(path).expect("the socket binds");
        listener
            .set_nonblocking(true)
            .expect("the socket is non-blocking");
        let serve = move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("the stub runtime builds");
            runtime.block_on(async move {
                let listener =
                    tokio::net::UnixListener::from_std(listener).expect("tokio adopts the socket");
                let incoming = futures_util::stream::unfold(listener, |listener| async move {
                    let accepted = listener.accept().await.map(|(stream, _)| stream);
                    Some((accepted, listener))
                });
                let _ = tonic::transport::Server::builder()
                    .add_service(DeviceServiceServer::new(plugin))
                    .serve_with_incoming(incoming)
                    .await;
            });
        };
        std::thread::Builder::new()
            .name("stub-plugin".to_string())
            .spawn(serve)
            .expect("the stub thread starts");
        silent
    }

    async fn connected_client(path: &std::path::Path, device_uid: &str) -> DeviceServiceClient {
        let address = format!("unix://{}", path.display());
        let channel = tonic::transport::Endpoint::try_from(address)
            .expect("a unix address parses")
            .connect()
            .await
            .expect("the stub accepts");
        let client = DeviceServiceClient::over_channel("stub".to_string(), channel);
        client
            .with_device_ids(vec![(device_uid.to_string(), "stub-device".to_string())])
            .await;
        client
    }

    async fn silent_client(path: &std::path::Path) -> DeviceServiceClient {
        let silent = serve_stub(path);
        let mut client = connected_client(path, DEVICE_UID).await;
        client.service_wait_timeout = DEADLINE;
        silent.store(true, Ordering::Relaxed);
        client
    }

    /// Asserts that `call` ends on the client's own deadline, not on `GUARD`.
    async fn assert_times_out<T: Debug>(call: impl Future<Output = Result<T>>) {
        let started = Instant::now();
        let result = timeout(GUARD, call).await;
        let error = result
            .expect("the deadline must end the call")
            .expect_err("a silent plugin answers nothing");
        assert!(error.is::<NoReply>(), "{error}");
        assert!(started.elapsed() >= DEADLINE);
    }

    #[test]
    fn a_silent_plugin_fails_every_device_call_at_the_deadline() {
        // A silent TCP peer leaves the RPC in the retransmit queue for minutes, so the deadline has
        // to span the RPC as well as the wait for the lock. The stub is silenced after connecting,
        // so the locks are free.
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("stub.sock");
        crate::rt::test_runtime(async {
            let client = silent_client(&path).await;
            let device_uid = DEVICE_UID.to_string();
            let temp_source = TempSource {
                temp_name: "temp1".to_string(),
                device_uid: device_uid.clone(),
            };
            let lighting = LightingSettings {
                mode: "static".to_string(),
                speed: None,
                backward: None,
                colors: Vec::new(),
            };
            let lcd = LcdSettings {
                brightness: None,
                orientation: None,
                mode: LcdModeKind::None,
            };
            assert_times_out(client.health()).await;
            assert_times_out(client.list_devices_raw()).await;
            assert_times_out(client.initialize_device(&device_uid)).await;
            assert_times_out(client.status(&device_uid)).await;
            assert_times_out(client.reset_channel(&device_uid, CHANNEL)).await;
            assert_times_out(client.enable_manual_fan_control(&device_uid, CHANNEL)).await;
            assert_times_out(client.fixed_duty(&device_uid, CHANNEL, 50)).await;
            let speed_profile = [(30.0, 50)];
            let call = client.speed_profile(&device_uid, CHANNEL, &temp_source, &speed_profile);
            assert_times_out(call).await;
            assert_times_out(client.lighting(&device_uid, CHANNEL, &lighting)).await;
            assert_times_out(client.lcd(&device_uid, CHANNEL, &lcd)).await;
            assert_times_out(client.custom_function_one()).await;
        });
    }

    #[test]
    fn a_call_queued_behind_a_silent_one_keeps_its_own_deadline() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("stub.sock");
        crate::rt::test_runtime(async {
            let client = silent_client(&path).await;
            let device_uid = DEVICE_UID.to_string();
            let started = Instant::now();
            let calls = futures_util::future::join(
                client.status(&device_uid),
                client.fixed_duty(&device_uid, CHANNEL, 50),
            );
            let (status, write) = timeout(GUARD, calls).await.expect("both calls must end");
            assert!(status.is_err());
            assert!(write.is_err());
            assert!(started.elapsed() >= DEADLINE);
        });
    }

    #[test]
    fn a_plugin_that_comes_back_answers_again() {
        // A timeout abandons one RPC, not the client: the device lock is released and the channel
        // stays usable, so a remote returning from a network drop is picked up by the next poll.
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("stub.sock");
        crate::rt::test_runtime(async {
            let silent = serve_stub(&path);
            let mut client = connected_client(&path, DEVICE_UID).await;
            client.service_wait_timeout = DEADLINE;
            let device_uid = DEVICE_UID.to_string();
            silent.store(true, Ordering::Relaxed);
            assert_times_out(client.status(&device_uid)).await;
            silent.store(false, Ordering::Relaxed);

            client.service_wait_timeout = GUARD;
            let (channels, temps) = client.status(&device_uid).await.expect("it answers again");

            assert_eq!(channels.len(), 2);
            assert_eq!(temps.len(), 2);
        });
    }

    /// Asserts that a shutdown of `client` succeeds once its budget runs out.
    async fn assert_shutdown_gives_up(client: &DeviceServiceClient) {
        let started = Instant::now();
        let result = timeout(GUARD, client.shutdown()).await;
        result
            .expect("the budget must end the shutdown")
            .expect("a peer that cannot be told is not a failure");
        assert!(started.elapsed() >= client.shutdown_timeout);
    }

    #[test]
    fn a_silent_plugin_cannot_hold_up_the_shutdown() {
        // The stop that hit SIGKILL: the network drops with the locks free, so the shutdown RPC
        // itself goes unanswered. A wait timeout past the guard leaves the budget as the only thing
        // that can end the call.
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("stub.sock");
        crate::rt::test_runtime(async {
            let mut client = silent_client(&path).await;
            client.service_wait_timeout = GUARD * 2;
            client.shutdown_timeout = DEADLINE;
            assert_shutdown_gives_up(&client).await;
        });
    }

    #[test]
    fn a_stuck_status_cannot_hold_up_the_shutdown() {
        // The awake shape of the same stop: a status holds the device lock when the stop arrives,
        // so the shutdown waits on the lock and never reaches its RPC. The budget has to cover
        // that wait too.
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("stub.sock");
        crate::rt::test_runtime(async {
            let mut client = silent_client(&path).await;
            client.service_wait_timeout = GUARD * 2;
            client.shutdown_timeout = DEADLINE;
            let device_uid = DEVICE_UID.to_string();
            let mut status = std::pin::pin!(client.status(&device_uid));
            let status_ran = futures_util::future::poll_immediate(status.as_mut()).await;
            assert!(status_ran.is_none(), "the status takes the lock and stalls");
            let shutdown = assert_shutdown_gives_up(&client);
            futures_util::future::select(status, std::pin::pin!(shutdown)).await;
        });
    }

    #[test]
    fn a_service_wide_call_holds_every_device_lock_until_it_returns() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("stub.sock");
        crate::rt::test_runtime(async {
            let mut client = silent_client(&path).await;
            client.service_wait_timeout = GUARD;
            let device_uid = DEVICE_UID.to_string();
            let device_client = client.get_device_client(&device_uid).unwrap();

            let mut list_devices = std::pin::pin!(client.list_devices_raw());
            let listed = futures_util::future::poll_immediate(list_devices.as_mut()).await;
            assert!(listed.is_none(), "the list takes the locks and stalls");

            assert!(device_client.try_lock().is_err());
        });
    }

    #[test]
    fn a_plugin_that_refuses_the_shutdown_is_still_reported() {
        // The stub refuses every call by default, so a timeout would be `Ok` and this `Err`.
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("stub.sock");
        crate::rt::test_runtime(async {
            serve_stub(&path);
            let client = connected_client(&path, DEVICE_UID).await;
            let error = client.shutdown().await.expect_err("the stub refuses it");
            assert!(
                error.to_string().starts_with("Failed to shutdown"),
                "{error}"
            );
        });
    }

    #[test]
    fn a_status_call_allocates_a_bounded_amount() {
        // Two warm-up calls, so the count is of a steady-state call.
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("stub.sock");
        serve_stub(&path);
        let device_uid = "device-uid".to_string();
        let allocations = crate::rt::test_runtime(async {
            let client = connected_client(&path, &device_uid).await;
            for _ in 0..2 {
                assert!(client.status(&device_uid).await.is_ok());
            }
            let (status, allocations) =
                crate::alloc_count::count_allocations_async(client.status(&device_uid)).await;
            let (channels, temps) = status.expect("the stub answers");
            assert_eq!(channels.len(), 2);
            assert_eq!(temps.len(), 2);
            allocations
        });
        // About 35 of these are tonic, hyper, h2 and prost, so a dependency update can move
        // the count. Ours are the device ID and the two lists `map_status` returns.
        assert!(allocations <= 40, "{allocations} allocations");
    }

    #[test]
    fn mapping_a_status_allocates_only_the_two_lists() {
        // 10 temps and 10 fans would regrow a list started empty twice.
        let reply = StubPlugin::reply(10);
        let ((channels, temps), allocations) =
            crate::alloc_count::count_allocations(|| DeviceServiceClient::map_status(reply));
        assert_eq!(channels.len(), 10);
        assert_eq!(temps.len(), 10);
        assert_eq!(allocations, 2);
    }
}

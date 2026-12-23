// SPDX-FileCopyrightText: 2023 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::api::actor::{CalibrationHandle, DeviceHandle};
use crate::api::Json;
use crate::api::{handle_error, AppState, CCError};
use crate::calibration::{effective_speed_options, Calibration, ChannelKey};
use crate::device::{
    ChannelAttribute, ChannelName, DeviceInfo, DeviceType, DeviceUID, LcInfo, UID,
};
use crate::engine::processors::image;
use crate::events::amd_gpu_overdrive::{
    AmdGpuOverdrivePlan, AmdGpuOverdriveStatus, OverdriveAction,
};
use crate::setting::{LcdModeName, LcdSettings, LightingSettings, Setting};
use crate::Device;
use aide::axum::IntoApiResponse;
use aide::generate::GenContext;
use aide::openapi::{Encoding, MediaType, Operation, RequestBody, SchemaObject};
use aide::operation::set_body;
use aide::OperationInput;
use axum::extract::multipart::{Field, MultipartRejection};
use axum::extract::{FromRequest, Multipart, Path, Query, Request, State};
use axum::http::header;
use indexmap::IndexMap;
use log::warn;
use mime::Mime;
use schemars::JsonSchema;
use serde::{de, Deserialize, Deserializer, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::ops::Not;
use std::str::FromStr;

pub async fn get(
    State(AppState {
        device_handle,
        calibration_handle,
        ..
    }): State<AppState>,
) -> Result<Json<DevicesResponse>, CCError> {
    let mut all_devices = device_handle.devices_get().await?;
    let cal_map = build_calibration_map(&calibration_handle).await;
    apply_effective_speed_options(&mut all_devices, &cal_map);
    Ok(Json(DevicesResponse {
        devices: all_devices,
    }))
}

/// Built once per request, so the per-channel adjustment is a map lookup instead of an actor
/// round-trip per channel.
pub async fn build_calibration_map(
    calibration_handle: &CalibrationHandle,
) -> HashMap<ChannelKey, Calibration> {
    let entries = calibration_handle.get_all().await;
    let mut map = HashMap::with_capacity(entries.len());
    for entry in entries {
        map.insert((entry.device_uid, entry.channel_name), entry.calibration);
    }
    map
}

/// Applied at every API serialization boundary, so clients see a calibration-aware range
/// without fetching and merging calibration state themselves.
pub fn apply_effective_speed_options(
    devices: &mut [DeviceDto],
    cal_map: &HashMap<ChannelKey, Calibration>,
) {
    for device in &mut *devices {
        for (channel_name, channel_info) in &mut device.info.channels {
            if let Some(so) = channel_info.speed_options_mut() {
                let key: ChannelKey = (device.uid.clone(), channel_name.clone());
                *so = effective_speed_options(so, cal_map.get(&key));
            }
        }
    }
}

pub async fn device_settings_get(
    Path(path): Path<DevicePath>,
    State(AppState { device_handle, .. }): State<AppState>,
) -> Result<Json<SettingsResponse>, CCError> {
    device_handle
        .device_settings_get(path.device_uid)
        .await
        .map(|settings| Json(SettingsResponse { settings }))
        .map_err(handle_error)
}

pub async fn device_setting_manual_modify(
    Path(path): Path<DeviceChannelPath>,
    State(AppState {
        device_handle,
        calibration_handle,
        ..
    }): State<AppState>,
    Json(manual_request): Json<SettingManualRequest>,
) -> Result<(), CCError> {
    reject_when_calibrating(&calibration_handle, &path).await?;
    device_handle
        .device_setting_manual(
            path.device_uid,
            path.channel_name,
            manual_request.speed_fixed,
        )
        .await
        .map_err(handle_error)
}

pub async fn device_setting_profile_modify(
    Path(path): Path<DeviceChannelPath>,
    State(AppState {
        device_handle,
        calibration_handle,
        ..
    }): State<AppState>,
    Json(profile_uid_json): Json<SettingProfileUID>,
) -> Result<(), CCError> {
    reject_when_calibrating(&calibration_handle, &path).await?;
    device_handle
        .device_setting_profile(
            path.device_uid,
            path.channel_name,
            profile_uid_json.profile_uid,
        )
        .await
        .map_err(handle_error)
}

/// The diagnoser owns the channel during a sweep: manual and profile updates would race its
/// writes and silently no-op in the dispatch path, so they are rejected at the API edge.
async fn reject_when_calibrating(
    calibration_handle: &crate::api::actor::CalibrationHandle,
    path: &DeviceChannelPath,
) -> Result<(), CCError> {
    if calibration_handle
        .in_progress(path.device_uid.clone(), path.channel_name.clone())
        .await
    {
        return Err(CCError::Conflict {
            msg: format!(
                "calibration in progress for channel '{}'; cannot change settings",
                path.channel_name
            ),
        });
    }
    Ok(())
}

pub async fn device_setting_lcd_modify(
    Path(path): Path<DeviceChannelPath>,
    Query(lcd_update_query): Query<LcdUpdateQuery>,
    State(AppState { device_handle, .. }): State<AppState>,
    Json(lcd_settings): Json<LcdSettings>,
) -> Result<(), CCError> {
    let log_success = lcd_update_query.log.unwrap_or(true);
    device_handle
        .device_setting_lcd(
            path.device_uid,
            path.channel_name,
            lcd_settings,
            log_success,
        )
        .await
        .map_err(handle_error)
}

pub async fn device_channel_attributes_get(
    Path(path): Path<DeviceChannelPath>,
    State(AppState { device_handle, .. }): State<AppState>,
) -> Result<Json<ChannelAttributesResponse>, CCError> {
    device_handle
        .device_channel_attributes_get(path.device_uid, path.channel_name)
        .await
        .map(|attributes| Json(ChannelAttributesResponse { attributes }))
        .map_err(handle_error)
}

pub async fn get_device_lcd_image(
    Path(path): Path<DeviceChannelPath>,
    State(AppState { device_handle, .. }): State<AppState>,
) -> Result<impl IntoApiResponse, CCError> {
    let (content_type, image_data) = device_handle
        .device_image_get(path.device_uid, path.channel_name)
        .await?;
    Ok((
        [(header::CONTENT_TYPE, content_type.to_string())],
        image_data,
    ))
}

pub async fn update_device_setting_lcd_image(
    Path(path): Path<DeviceChannelPath>,
    Query(lcd_image_update_query): Query<LcdImageUpdateQuery>,
    State(AppState { device_handle, .. }): State<AppState>,
    LcdImageMultipart(multipart): LcdImageMultipart,
) -> Result<(), CCError> {
    let form = LcdImageForm::parse(multipart).await?;
    let log_success = lcd_image_update_query.log.unwrap_or(true);
    let mode = form.lcd_mode()?;
    device_handle
        .device_image_update(
            path.device_uid,
            path.channel_name,
            mode,
            form.brightness,
            form.orientation,
            form.images,
            log_success,
        )
        .await
        .map_err(handle_error)
}

pub async fn process_device_lcd_images(
    Path(path): Path<DeviceChannelPath>,
    State(AppState { device_handle, .. }): State<AppState>,
    LcdImageMultipart(multipart): LcdImageMultipart,
) -> Result<impl IntoApiResponse, CCError> {
    let form = LcdImageForm::parse(multipart).await?;
    device_handle
        .device_image_process(path.device_uid, path.channel_name, form.images)
        .await
        .map(|(content_type, file_data)| {
            (
                [(header::CONTENT_TYPE, content_type.to_string())],
                file_data,
            )
        })
        .map_err(handle_error)
}

pub async fn set_device_lcd_shutdown_image(
    Path(path): Path<DeviceChannelPath>,
    State(AppState { device_handle, .. }): State<AppState>,
    LcdImageMultipart(multipart): LcdImageMultipart,
) -> Result<(), CCError> {
    let form = LcdImageForm::parse(multipart).await?;
    let mode = form.lcd_mode()?;
    device_handle
        .device_set_lcd_shutdown_image(
            path.device_uid,
            path.channel_name,
            mode,
            form.brightness,
            form.orientation,
            form.images,
        )
        .await
        .map_err(handle_error)
}

pub async fn delete_device_lcd_shutdown_image(
    Path(path): Path<DeviceChannelPath>,
    State(AppState { device_handle, .. }): State<AppState>,
) -> Result<(), CCError> {
    device_handle
        .device_clear_lcd_shutdown_image(path.device_uid, path.channel_name)
        .await
        .map_err(handle_error)
}

pub async fn device_setting_lighting_modify(
    Path(path): Path<DeviceChannelPath>,
    State(AppState { device_handle, .. }): State<AppState>,
    Json(lighting_settings): Json<LightingSettings>,
) -> Result<(), CCError> {
    device_handle
        .device_setting_lighting(path.device_uid, path.channel_name, lighting_settings)
        .await
        .map_err(handle_error)
}

pub async fn device_setting_pwm_mode_modify(
    Path(path): Path<DeviceChannelPath>,
    State(AppState { device_handle, .. }): State<AppState>,
    Json(pwm_mode_json): Json<SettingPWMMode>,
) -> Result<(), CCError> {
    device_handle
        .device_setting_pwm_mode(path.device_uid, path.channel_name, pwm_mode_json.pwm_mode)
        .await
        .map_err(handle_error)
}

pub async fn device_setting_reset(
    Path(path): Path<DeviceChannelPath>,
    State(AppState { device_handle, .. }): State<AppState>,
) -> Result<(), CCError> {
    device_handle
        .device_setting_reset(path.device_uid, path.channel_name)
        .await
        .map_err(handle_error)
}

/// Legacy and modern 690LC coolers share USB ID 2433:b200, so only the user can say which driver
/// applies.
pub async fn asetek_type_update(
    Path(path): Path<DevicePath>,
    State(AppState { device_handle, .. }): State<AppState>,
    Json(asetek690_request): Json<AseTek690Request>,
) -> Result<(), CCError> {
    device_handle
        .device_asetek_type(path.device_uid, asetek690_request.is_legacy690)
        .await
        .map_err(handle_error)
}

pub async fn fan_control_toggle_modify(
    Path(path): Path<DevicePath>,
    State(AppState { device_handle, .. }): State<AppState>,
    Json(toggle_request): Json<FanControlToggleRequest>,
) -> Result<(), CCError> {
    device_handle
        .set_fan_control_toggle(path.device_uid, toggle_request.enable)
        .await
        .map_err(handle_error)
}

// DEPRECATED(added 5.3.0, remove 5.5.0): superseded by `fan_control_toggle_modify`.
pub async fn thinkpad_fan_control_modify(
    State(AppState { device_handle, .. }): State<AppState>,
    Json(fan_control_request): Json<ThinkPadFanControlRequest>,
) -> Result<(), CCError> {
    warn!(
        "PUT /thinkpad-fan-control is deprecated and will be removed in 5.5.0. Use PUT \
         /devices/{{device_uid}}/fan-control-toggle instead."
    );
    let devices = device_handle.devices_get().await.map_err(handle_error)?;
    let device_uid = thinkpad_uid(devices)?;
    device_handle
        .set_fan_control_toggle(device_uid, fan_control_request.enable)
        .await
        .map_err(handle_error)
}

fn thinkpad_uid(devices: Vec<DeviceDto>) -> Result<UID, CCError> {
    devices
        .into_iter()
        .find(|device| device.info.thinkpad_fan_control.is_some())
        .map(|thinkpad| thinkpad.uid)
        .ok_or_else(|| CCError::NotFound {
            msg: "No device uses the thinkpad_acpi driver".to_string(),
        })
}

pub async fn amd_gpu_overdrive_enable(
    State(device_handle): State<DeviceHandle>,
    Json(enable_request): Json<AmdGpuOverdriveEnableRequest>,
) -> Result<Json<AmdGpuOverdriveStatus>, CCError> {
    device_handle
        .amd_gpu_overdrive_enable(enable_request.rebuild)
        .await
        .map(Json)
        .map_err(handle_error)
}

pub async fn amd_gpu_overdrive_disable(
    State(AppState { device_handle, .. }): State<AppState>,
) -> Result<Json<AmdGpuOverdriveStatus>, CCError> {
    device_handle
        .amd_gpu_overdrive_disable()
        .await
        .map(Json)
        .map_err(handle_error)
}

pub async fn amd_gpu_overdrive_plan(
    State(AppState { device_handle, .. }): State<AppState>,
    Query(plan_query): Query<AmdGpuOverdrivePlanQuery>,
) -> Result<Json<AmdGpuOverdrivePlan>, CCError> {
    device_handle
        .amd_gpu_overdrive_plan(plan_query.action.unwrap_or(OverdriveAction::Enable))
        .await
        .map(Json)
        .map_err(handle_error)
}

pub async fn amd_gpu_overdrive_get(
    State(AppState { device_handle, .. }): State<AppState>,
) -> Result<Json<AmdGpuOverdriveStatus>, CCError> {
    device_handle
        .amd_gpu_overdrive_get()
        .await
        .map(Json)
        .map_err(handle_error)
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeviceDto {
    /// The name to show: the user's own name for the device where there is one.
    pub name: String,
    /// The name the device was detected under, which a user's name never replaces.
    pub system_name: String,
    #[serde(rename(serialize = "type"))]
    pub d_type: DeviceType,
    pub type_index: u8,
    pub uid: UID,
    pub lc_info: Option<LcInfo>,
    pub info: DeviceInfo,
}

impl From<&Device> for DeviceDto {
    fn from(device: &Device) -> Self {
        Self {
            name: device.name.clone(),
            system_name: device.name.clone(),
            d_type: device.d_type,
            type_index: device.type_index,
            uid: device.uid.clone(),
            lc_info: device.lc_info.clone(),
            info: device.info.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DevicesResponse {
    devices: Vec<DeviceDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SettingsResponse {
    settings: Vec<Setting>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ChannelAttributesResponse {
    attributes: Vec<ChannelAttribute>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AseTek690Request {
    is_legacy690: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SettingManualRequest {
    speed_fixed: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SettingProfileUID {
    profile_uid: UID,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SettingPWMMode {
    pwm_mode: u8,
}

/// The trailing brackets are what the UI's form serializer emits for a repeated field.
const LCD_IMAGE_FIELD: &str = "images[]";

/// Only a single image is ever applied to a channel, so a second upload is
/// rejected before its body is buffered.
const LCD_IMAGE_COUNT_MAX: usize = 1;

/// Identical to `Multipart` on the wire. It exists so the documented request body is the form
/// `LcdImageForm::parse` reads, instead of aide's untyped `array`, which client generators
/// cannot use.
pub struct LcdImageMultipart(Multipart);

impl<S: Send + Sync> FromRequest<S> for LcdImageMultipart {
    type Rejection = MultipartRejection;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        Multipart::from_request(request, state).await.map(Self)
    }
}

impl OperationInput for LcdImageMultipart {
    fn operation_input(ctx: &mut GenContext, operation: &mut Operation) {
        let json_schema = ctx.schema.subschema_for::<LcdImageFormSchema>();
        let image_types: Vec<String> = image::supported_image_types()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(
            image_types.is_empty().not(),
            "LCD uploads accept some image type"
        );
        let image_encoding = Encoding {
            content_type: Some(image_types.join(", ")),
            ..Default::default()
        };
        let media_type = MediaType {
            schema: Some(SchemaObject {
                json_schema,
                example: None,
                external_docs: None,
            }),
            encoding: IndexMap::from_iter([(LCD_IMAGE_FIELD.to_string(), image_encoding)]),
            ..Default::default()
        };
        set_body(
            ctx,
            operation,
            RequestBody {
                description: Some("Multipart form with one image file.".to_string()),
                content: IndexMap::from_iter([("multipart/form-data".to_string(), media_type)]),
                required: true,
                ..Default::default()
            },
        );
    }
}

/// The multipart form every LCD image endpoint reads.
// Documentation only: the parts are streamed by `LcdImageForm::parse`, never
// deserialized into this. Other parts are ignored, but have no use, so the form lists none.
#[derive(JsonSchema)]
#[schemars(rename = "LcdImageForm", deny_unknown_fields)]
#[expect(dead_code, reason = "only its schema is used")]
struct LcdImageFormSchema {
    /// The LCD mode to apply.
    mode: LcdModeName,
    /// The LCD brightness (0-100%).
    #[schemars(range(max = 100))]
    brightness: Option<u8>,
    /// The LCD orientation (0, 90, 180, 270).
    orientation: Option<u16>,
    /// The image file. Exactly one per request.
    #[schemars(rename = "images[]", schema_with = "binary_file_schema")]
    images: (),
}

fn binary_file_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "string", "format": "binary" })
}

/// Resolved before the field is consumed, because reading a body invalidates the borrowed name.
enum LcdFormField {
    Mode,
    Brightness,
    Orientation,
    Image,
    Unknown,
}

/// Fields are read as they stream in, so an unsupported upload is rejected before it is
/// buffered.
#[derive(Debug)]
struct LcdImageForm {
    mode: String,
    brightness: Option<u8>,
    orientation: Option<u16>,
    images: Vec<(Mime, Vec<u8>)>,
}

impl LcdImageForm {
    async fn parse(mut multipart: Multipart) -> Result<Self, CCError> {
        let mut mode: Option<String> = None;
        let mut brightness = None;
        let mut orientation = None;
        let mut images = Vec::with_capacity(LCD_IMAGE_COUNT_MAX);
        while let Some(field) = multipart.next_field().await? {
            match classify_field(field.name()) {
                LcdFormField::Mode => mode = Some(field.text().await?),
                LcdFormField::Brightness => brightness = parse_number(field, "brightness").await?,
                LcdFormField::Orientation => {
                    orientation = parse_number(field, "orientation").await?;
                }
                LcdFormField::Image => {
                    if images.len() >= LCD_IMAGE_COUNT_MAX {
                        return Err(CCError::UserError {
                            msg: "Only one image is supported at this time".to_string(),
                        });
                    }
                    images.push(read_image(field).await?);
                }
                // Ignored, so an older or newer client can send extras.
                LcdFormField::Unknown => {}
            }
        }
        if images.is_empty() {
            return Err(CCError::UserError {
                msg: "At least one image is required".to_string(),
            });
        }
        assert!(images.len() <= LCD_IMAGE_COUNT_MAX);
        let mode = mode.ok_or_else(|| CCError::UserError {
            msg: "A mode is required".to_string(),
        })?;
        Ok(Self {
            mode,
            brightness,
            orientation,
            images,
        })
    }

    fn lcd_mode(&self) -> Result<LcdModeName, CCError> {
        self.mode.parse().map_err(|_| CCError::UserError {
            msg: format!("Invalid LCD mode name: {}", self.mode),
        })
    }
}

fn classify_field(name: Option<&str>) -> LcdFormField {
    match name {
        Some("mode") => LcdFormField::Mode,
        Some("brightness") => LcdFormField::Brightness,
        Some("orientation") => LcdFormField::Orientation,
        Some(LCD_IMAGE_FIELD) => LcdFormField::Image,
        _ => LcdFormField::Unknown,
    }
}

/// An absent field and a field submitted empty both mean "unset", as the UI
/// omits these entirely when they do not apply.
async fn parse_number<T: FromStr>(field: Field<'_>, name: &str) -> Result<Option<T>, CCError> {
    let text = field.text().await?;
    if text.is_empty() {
        return Ok(None);
    }
    text.parse().map(Some).map_err(|_| CCError::UserError {
        msg: format!("Invalid {name} value: {text}"),
    })
}

/// The content type comes from the part headers and is checked before the body
/// is buffered, so an unsupported upload costs nothing to reject.
async fn read_image(field: Field<'_>) -> Result<(Mime, Vec<u8>), CCError> {
    let content_type = field
        .content_type()
        .and_then(|ct| Mime::from_str(ct).ok())
        // PNG is what the UI produces for a processed image.
        .unwrap_or(mime::IMAGE_PNG);
    if image::supported_image_types().contains(&content_type).not() {
        return Err(CCError::UserError {
            msg: format!(
                "Only image types {:?} are supported. Found:{content_type}",
                image::supported_image_types()
            ),
        });
    }
    let bytes = field.bytes().await?;
    Ok((content_type, bytes.to_vec()))
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FanControlToggleRequest {
    enable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ThinkPadFanControlRequest {
    enable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DevicePath {
    pub device_uid: DeviceUID,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DeviceChannelPath {
    pub device_uid: DeviceUID,
    pub channel_name: ChannelName,
}

// A required body, so that starting a setup always needs a CORS preflight.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AmdGpuOverdriveEnableRequest {
    /// Set to false to only write the module option and leave the boot image rebuild to the
    /// user. Applies where the boot image is rebuilt, not to kernel arguments.
    rebuild: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AmdGpuOverdrivePlanQuery {
    /// What to plan: `enable` (the default) or `disable`.
    #[serde(default)]
    action: Option<OverdriveAction>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LcdUpdateQuery {
    /// Set to false for frequent updates from an external program. The setting is applied
    /// to the device only: it is not saved and does not deactivate the active Mode. Success
    /// is logged at debug level.
    #[serde(default, deserialize_with = "empty_string_as_none")]
    log: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LcdImageUpdateQuery {
    /// Set to false to log a successful apply at debug level.
    #[serde(default, deserialize_with = "empty_string_as_none")]
    log: Option<bool>,
}

fn empty_string_as_none<'de, D, T>(de: D) -> anyhow::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr,
    T::Err: fmt::Display,
{
    let opt = Option::<String>::deserialize(de)?;
    match opt.as_deref() {
        None | Some("") => Ok(None),
        Some(s) => FromStr::from_str(s).map_err(de::Error::custom).map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repositories::hwmon::fan_control_toggle::FanControlToggleDriver;
    use axum::body::Body;
    use axum::extract::FromRequest;
    use axum::http::Request;

    const BOUNDARY: &str = "cc-test-boundary";
    const PNG_BYTES: &str = "fake-png-bytes";

    fn device_with_fan_control_toggle(driver: FanControlToggleDriver) -> DeviceDto {
        let mut info = DeviceInfo::default();
        driver.set_info(&mut info, Some(true));
        DeviceDto {
            name: driver.module_name().to_string(),
            system_name: driver.module_name().to_string(),
            d_type: DeviceType::Hwmon,
            type_index: 1,
            uid: driver.module_name().to_string(),
            lc_info: None,
            info,
        }
    }

    #[test]
    fn only_a_thinkpad_is_found_for_the_deprecated_endpoint() {
        let mac = || device_with_fan_control_toggle(FanControlToggleDriver::MacSmc);
        let thinkpad = device_with_fan_control_toggle(FanControlToggleDriver::ThinkPad);

        let found = thinkpad_uid(vec![mac(), thinkpad]);
        let mac_only = thinkpad_uid(vec![mac()]);
        let no_devices = thinkpad_uid(Vec::new());

        assert_eq!(found.unwrap(), "thinkpad_acpi");
        assert!(matches!(mac_only, Err(CCError::NotFound { .. })));
        assert!(matches!(no_devices, Err(CCError::NotFound { .. })));
    }

    fn text_part(name: &str, value: &str) -> String {
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        )
    }

    fn image_part(content_type: Option<&str>, bytes: &str) -> String {
        let content_type =
            content_type.map_or_else(String::new, |ct| format!("Content-Type: {ct}\r\n"));
        format!(
            "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{LCD_IMAGE_FIELD}\"; \
             filename=\"lcd.png\"\r\n{content_type}\r\n{bytes}\r\n"
        )
    }

    fn png_part() -> String {
        image_part(Some("image/png"), PNG_BYTES)
    }

    /// Through the real axum extractor, so a test covers the path a request takes.
    async fn parse_parts(parts: &[String]) -> Result<LcdImageForm, CCError> {
        let body = format!("{}--{BOUNDARY}--\r\n", parts.concat());
        let request = Request::builder()
            .method("POST")
            .header(
                header::CONTENT_TYPE,
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(Body::from(body))
            .unwrap();
        let multipart = Multipart::from_request(request, &()).await.unwrap();
        LcdImageForm::parse(multipart).await
    }

    #[tokio::test]
    async fn parses_a_complete_form() {
        let form = parse_parts(&[
            text_part("mode", "image"),
            text_part("brightness", "50"),
            text_part("orientation", "90"),
            png_part(),
        ])
        .await
        .unwrap();

        assert_eq!(form.mode, "image");
        assert_eq!(form.brightness, Some(50));
        assert_eq!(form.orientation, Some(90));
        assert_eq!(form.images.len(), 1);
        assert_eq!(form.images[0].0, mime::IMAGE_PNG);
        assert_eq!(form.images[0].1, PNG_BYTES.as_bytes());
    }

    /// The preview path sends only a mode and the file.
    #[tokio::test]
    async fn omitted_optionals_stay_unset() {
        let form = parse_parts(&[text_part("mode", "image"), png_part()])
            .await
            .unwrap();

        assert_eq!(form.brightness, None);
        assert_eq!(form.orientation, None);
    }

    /// A browser submits an untouched control as an empty string.
    #[tokio::test]
    async fn empty_optionals_are_unset() {
        let form = parse_parts(&[
            text_part("mode", "image"),
            text_part("brightness", ""),
            text_part("orientation", ""),
            png_part(),
        ])
        .await
        .unwrap();

        assert_eq!(form.brightness, None);
        assert_eq!(form.orientation, None);
    }

    #[tokio::test]
    async fn rejects_an_unparsable_number() {
        let error = parse_parts(&[
            text_part("mode", "image"),
            text_part("brightness", "bright"),
            png_part(),
        ])
        .await
        .unwrap_err();

        assert!(error.to_string().contains("Invalid brightness value"));
    }

    #[tokio::test]
    async fn rejects_an_out_of_range_number() {
        let error = parse_parts(&[
            text_part("mode", "image"),
            text_part("brightness", "300"),
            png_part(),
        ])
        .await
        .unwrap_err();

        assert!(error.to_string().contains("Invalid brightness value"));
    }

    #[tokio::test]
    async fn requires_an_image() {
        let error = parse_parts(&[text_part("mode", "image")])
            .await
            .unwrap_err();

        assert!(error.to_string().contains("At least one image is required"));
    }

    #[tokio::test]
    async fn requires_a_mode() {
        let error = parse_parts(&[png_part()]).await.unwrap_err();

        assert!(error.to_string().contains("A mode is required"));
    }

    #[tokio::test]
    async fn rejects_a_second_image() {
        let error = parse_parts(&[text_part("mode", "image"), png_part(), png_part()])
            .await
            .unwrap_err();

        assert!(error
            .to_string()
            .contains("Only one image is supported at this time"));
    }

    #[tokio::test]
    async fn rejects_an_unsupported_image_type() {
        let error = parse_parts(&[
            text_part("mode", "image"),
            image_part(Some("text/plain"), "not-an-image"),
        ])
        .await
        .unwrap_err();

        assert!(error.to_string().contains("Only image types"));
    }

    #[tokio::test]
    async fn defaults_a_typeless_part_to_png() {
        let form = parse_parts(&[text_part("mode", "image"), image_part(None, PNG_BYTES)])
            .await
            .unwrap();

        assert_eq!(form.images[0].0, mime::IMAGE_PNG);
    }

    #[tokio::test]
    async fn ignores_unknown_fields() {
        let form = parse_parts(&[
            text_part("mode", "image"),
            text_part("something_else", "ignored"),
            png_part(),
        ])
        .await
        .unwrap();

        assert_eq!(form.mode, "image");
        assert_eq!(form.images.len(), 1);
    }

    #[tokio::test]
    async fn resolves_the_lcd_mode() {
        let form = parse_parts(&[text_part("mode", "carousel"), png_part()])
            .await
            .unwrap();

        assert_eq!(form.lcd_mode().unwrap(), LcdModeName::Carousel);
    }

    #[tokio::test]
    async fn rejects_an_unknown_lcd_mode() {
        let form = parse_parts(&[text_part("mode", "hologram"), png_part()])
            .await
            .unwrap();

        assert!(form
            .lcd_mode()
            .unwrap_err()
            .to_string()
            .contains("Invalid LCD mode name: hologram"));
    }

    /// Generated clients can upload only if the documented file field is the one `parse` accepts.
    #[test]
    fn lcd_image_routes_document_the_form() {
        let spec = serde_json::to_value(crate::api::openapi_spec()).expect("the spec serializes");
        let routes = [
            (
                "/devices/{device_uid}/settings/{channel_name}/lcd/images",
                "post",
            ),
            (
                "/devices/{device_uid}/settings/{channel_name}/lcd/images",
                "put",
            ),
            (
                "/devices/{device_uid}/settings/{channel_name}/lcd/shutdown-image",
                "put",
            ),
        ];
        for (path, method) in routes {
            let body =
                &spec["paths"][path][method]["requestBody"]["content"]["multipart/form-data"];
            assert_eq!(
                body["schema"]["$ref"], "#/components/schemas/LcdImageForm",
                "{path}"
            );
            assert!(
                body["encoding"][LCD_IMAGE_FIELD]["contentType"].is_string(),
                "{path}"
            );
        }
        let form = &spec["components"]["schemas"]["LcdImageForm"];
        assert_eq!(form["properties"][LCD_IMAGE_FIELD]["format"], "binary");
        assert!(
            form["properties"].get("images").is_none(),
            "the field name keeps its []"
        );
        let required = form["required"]
            .as_array()
            .expect("the form lists required fields");
        assert!(required.contains(&serde_json::json!("mode")));
        assert!(required.contains(&serde_json::json!(LCD_IMAGE_FIELD)));
        assert!(required.contains(&serde_json::json!("brightness")).not());
    }
}

// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use log::{debug, error, info, trace, warn};
use toml_edit::{ArrayOfTables, DocumentMut, Formatted, Item, Table, TableLike, Value};

use crate::api::CCError;
use crate::backup::AutoBackups;
use crate::cc_fs;
use crate::config_health::{ConfigHealth, StoreFile};
use crate::device::{ChannelName, DeviceUID, Duty, Temp, UID};
use crate::paths;
use crate::repositories::repository::DeviceLock;
use crate::setting::{
    CCChannelSettings, CCDeviceSettings, ChannelExtensions, CoolerControlSettings, CustomSensor,
    CustomSensorError, CustomSensorKind, CustomSensorMetric, CustomSensorMixFunctionType,
    CustomSensorType, DeviceExtensions, Function, FunctionKind, FunctionType, FunctionUID,
    LcdCarouselSettings, LcdModeKind, LcdModeName, LcdSettings, LightingSettings, Offset, Profile,
    ProfileKind, ProfileMixFunctionType, ProfileType, ProfileUID, Scale, SensorSource, Setting,
    SettingKind, TempSource, DEFAULT_FUNCTION_UID, DEFAULT_PROFILE_UID,
    DEVICE_LISTENER_ENABLED_DEFAULT, STARTUP_DELAY_SECONDS_MAX,
};

const DEFAULT_CONFIG_FILE_BYTES: &[u8] = include_bytes!("../resources/config-default.toml");
/// The `f_type` written by pre-4.4.0 daemons for the removed EMA Function type.
const REMOVED_EMA_FUNCTION_TYPE: &str = "ExponentialMovingAvg";
/// Top-level table mapping a system power profile name to the Mode UID to activate.
const POWER_PROFILE_MODES_KEY: &str = "power_profile_modes";

/// Settings tables in config.toml whose keys are device UIDs. Kept together so the UID
/// migration cannot miss one. `devices` is excluded: it is never pruned, so a migrated
/// drive leaves its old row like any device that stopped being detected.
const UID_KEYED_TABLES: [&str; 4] = [
    "settings",
    "device-settings",
    "legacy690",
    "lcd-shutdown-settings",
];

pub struct Config {
    /// `config.toml`, which every save goes through.
    file: StoreFile,
    /// `config-ui.json`, read at startup only: a client's read does not count, so a
    /// change on disk is refused until the restart that every UI reloads from.
    ui_file: StoreFile,
    document: RefCell<DocumentMut>,
    /// Bumped on every save. Every runtime mutation ends in `save_config_file`,
    /// so consumers can cache config-derived views and re-read only when this
    /// moves.
    generation: Cell<u64>,
    health: Rc<ConfigHealth>,
}

impl Config {
    /// Loads the configuration file data into memory. Every save, of this file and of the
    /// stores built from `auto_backups()`, is backed up first when a backup is due.
    pub async fn load_config_file(
        health: Rc<ConfigHealth>,
        backups: Rc<AutoBackups>,
    ) -> Result<Self> {
        let config_dir = crate::paths::config_dir();
        if !config_dir.exists() {
            info!(
                "config directory doesn't exist. Attempting to create it: {}",
                config_dir.display()
            );
            cc_fs::create_dir_all(config_dir).await?;
        }
        let path = crate::paths::config_file().to_path_buf();
        let path_ui = crate::paths::ui_config_file().to_path_buf();
        Self::load_at(path, path_ui, health, Some(backups)).await
    }

    /// An invalid config file is neither read nor replaced: the daemon runs on the default
    /// settings in memory and every save is refused.
    async fn load_at(
        path: PathBuf,
        path_ui: PathBuf,
        health: Rc<ConfigHealth>,
        backups: Option<Rc<AutoBackups>>,
    ) -> Result<Self> {
        let file = StoreFile::new(&path, &health).with_backups(backups);
        let ui_file = StoreFile::new(&path_ui, &health);
        let config_content = if file.is_usable() {
            let content =
                crate::config_health::read_or_init(&path, DEFAULT_CONFIG_FILE_BYTES).await?;
            file.record_read(&content);
            content
        } else {
            warn!(
                "The configuration file is invalid. Using the default settings in memory, so \
                the API listens on the default address and port without the saved TLS \
                settings. Set CC_HOST_IP4, CC_HOST_IP6, CC_PORT or CC_TLS to change that."
            );
            String::from_utf8(DEFAULT_CONFIG_FILE_BYTES.to_vec())?
        };
        let document = config_content
            .parse::<DocumentMut>()
            .with_context(|| "Parsing configuration file")?;
        trace!("Loaded configuration file: {document}");
        let config = Self {
            file,
            ui_file,
            document: RefCell::new(document),
            generation: Cell::new(0),
            health,
        };
        // Prove every section is readable before handing the config out.
        config
            .check_readable()
            .await
            .inspect_err(|err| error!("Configuration File contains invalid settings: {err}"))?;
        info!("Configuration file check successful");
        config.record_ui_file().await;
        Ok(config)
    }

    /// Reads only `settings.debug_logging` from the config file. It runs before logging is set
    /// up, so any failure reads as off and the full load reports it.
    pub async fn read_debug_logging_setting() -> bool {
        let Ok(content) = cc_fs::read_txt(crate::paths::config_file()).await else {
            return false;
        };
        Self::debug_logging_from_str(&content)
    }

    fn debug_logging_from_str(content: &str) -> bool {
        let Ok(document) = content.parse::<DocumentMut>() else {
            return false;
        };
        document
            .get("settings")
            .and_then(|settings| settings.get("debug_logging"))
            .and_then(Item::as_bool)
            .unwrap_or(false)
    }

    /// Runs every config getter to prove the parsed document is fully readable, and adds
    /// the default profile and function where missing, which saves the file.
    async fn check_readable(&self) -> Result<()> {
        self.check_parses()?;
        self.get_profiles().await?;
        self.get_functions().await?;
        Ok(())
    }

    /// Reads every section without changing or saving anything. A `config.toml` is valid
    /// exactly when this succeeds: the load adds whichever default is missing.
    fn check_parses(&self) -> Result<()> {
        self.legacy690_ids()?;
        self.get_settings()?;
        self.get_all_devices_settings()?;
        self.get_all_cc_devices_settings()?;
        self.get_current_profiles()?;
        self.get_current_functions()?;
        self.get_custom_sensors()?;
        Ok(())
    }

    /// Validates that `content` parses as a fully readable `config.toml`, without
    /// touching disk or creating a default file. Used to check backups and the
    /// live config file.
    pub fn validate_str(content: &str) -> Result<()> {
        let document = content
            .parse::<DocumentMut>()
            .with_context(|| "Parsing configuration file")?;
        let config = Self {
            file: StoreFile::new(Path::new(""), &ConfigHealth::default()),
            ui_file: StoreFile::new(Path::new(""), &ConfigHealth::default()),
            document: RefCell::new(document),
            generation: Cell::new(0),
            health: Rc::default(),
        };
        config.check_parses()
    }

    #[cfg(test)]
    async fn create_new_config_file(path: &PathBuf) -> Result<String> {
        info!("Writing new configuration file");
        cc_fs::write_atomic(&path, DEFAULT_CONFIG_FILE_BYTES.to_vec())
            .await
            .with_context(|| format!("Writing new configuration file: {}", path.display()))?;
        cc_fs::read_txt(&path)
            .await
            .with_context(|| format!("Reading configuration file {}", path.display()))
    }

    /// Loads the default Config, for tests. A save lands in the per-process test sandbox, next
    /// to the sandbox's own config files but never on them.
    #[cfg(test)]
    pub fn init_default_config() -> Result<Self> {
        let path = crate::paths::config_dir().join("default-config.toml");
        let path_ui = crate::paths::config_dir().join("default-config-ui.json");
        let config_content = String::from_utf8(DEFAULT_CONFIG_FILE_BYTES.to_vec())?;
        let document = config_content
            .parse::<DocumentMut>()
            .with_context(|| "Parsing configuration file")?;
        trace!("Loaded configuration file: {document}");
        Ok(Self {
            file: StoreFile::new(&path, &ConfigHealth::default()),
            ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
            document: RefCell::new(document),
            generation: Cell::new(0),
            health: Rc::default(),
        })
    }

    /// The config file problems found at startup.
    pub fn health(&self) -> &ConfigHealth {
        &self.health
    }

    /// What backs the config up before a store's save, for the stores built on this
    /// config. None in tests.
    pub fn auto_backups(&self) -> Option<Rc<AutoBackups>> {
        self.file.backups()
    }

    /// Swaps in the given health, for tests of what an invalid file switches off.
    #[cfg(test)]
    #[must_use]
    pub fn with_health(mut self, health: ConfigHealth) -> Self {
        self.file = StoreFile::new(self.file.path(), &health);
        self.ui_file = StoreFile::new(self.ui_file.path(), &health);
        self.health = Rc::new(health);
        self
    }

    pub fn generation(&self) -> u64 {
        self.generation.get()
    }

    pub fn verify_writeability(&self) -> Result<()> {
        let path = self.file.path();
        cc_fs::metadata(path)
            .inspect_err(|err| {
                error!(
                    "Config file metadata is not readable: {} - {err}",
                    path.display()
                );
            })
            .with_context(|| format!("Verifying Config file writeability: {}", path.display()))
            .and_then(|att| {
                if att.permissions().readonly() {
                    Err(anyhow!("Config file is not writable"))
                } else {
                    Ok(())
                }
            })
    }
    /// Saves any changes to the configuration file - preserving formatting and comments.
    /// Refused when the file changed on disk since it was loaded: see `StoreFile`.
    pub async fn save_config_file(&self) -> Result<()> {
        self.file.ensure_usable()?;
        // The in-memory document was already mutated by the caller, so bump the
        // generation even if the disk write below fails.
        self.generation.set(self.generation.get().wrapping_add(1));
        let document_content = self.document.borrow().to_string();
        if document_content.trim().is_empty() {
            error!("Config Document is empty. Something has gone wrong, saving aborted.");
            return Err(anyhow!("Config Document is empty. Saving aborted."));
        }
        self.file.write(document_content).await
    }

    /// Records the UI file as startup found it, so a later save can tell a change on
    /// disk, such as a restore, from its own last write.
    async fn record_ui_file(&self) {
        if self.ui_file.is_usable().not() {
            return;
        }
        let path = self.ui_file.path();
        match cc_fs::read_txt(path).await {
            Ok(contents) => self.ui_file.record_read(&contents),
            Err(err) if crate::config_health::is_not_found(&err) => self.ui_file.record_missing(),
            // Left unread: saves go through unchecked, as before the guard.
            Err(err) => warn!("Reading UI configuration file {}: {err:#}", path.display()),
        }
    }

    /// Refused when the file changed on disk since startup or the last save: see
    /// `StoreFile`.
    pub async fn save_ui_config_file(&self, ui_settings: String) -> Result<()> {
        self.ui_file.ensure_usable()?;
        if ui_settings.trim().is_empty() {
            return Err(CCError::UserError {
                msg: "UI settings are empty".to_string(),
            }
            .into());
        }
        self.ui_file
            .write(ui_settings)
            .await
            .with_context(|| "Saving UI configuration file")
    }

    /// Fails with `ConfigFileInvalid` when startup found the file invalid, which a client
    /// can tell apart from a missing file (an empty document).
    /// Never records what it read: only startup and saves do.
    pub async fn load_ui_config_file(&self) -> Result<String> {
        self.ui_file.ensure_usable()?;
        let path_ui = self.ui_file.path();
        let ui_result = cc_fs::read_txt(path_ui)
            .await
            .with_context(|| format!("Loading UI configuration file {}", path_ui.display()));
        match ui_result {
            Ok(ui_settings) => Ok(ui_settings),
            Err(err) => {
                for cause in err.chain() {
                    if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
                        if io_err.kind() == std::io::ErrorKind::NotFound {
                            info!(
                                "UI Config file not found - likely first run. Using empty UI Config file."
                            );
                            return Ok(String::new());
                        }
                    }
                }
                error!(
                    "Error reading UI configuration file: {} - {err}",
                    path_ui.display()
                );
                Err(err)
            }
        }
    }

    /// This adds a human-readable device list with UIDs to the config file
    pub fn create_device_list(&self, devices: &Rc<HashMap<UID, DeviceLock>>) {
        for (uid, device) in devices.iter() {
            Self::top_table(&mut self.document.borrow_mut(), "devices")[uid.as_str()] =
                Item::Value(Value::String(Formatted::new(device.borrow().name.clone())));
        }
    }

    /// The persisted name from the `devices` list, which is never pruned, so
    /// devices that are no longer detected still resolve.
    pub fn device_name(&self, device_uid: &str) -> Option<String> {
        self.document
            .borrow()
            .get("devices")
            .and_then(Item::as_table)
            .and_then(|devices| devices.get(device_uid))
            .and_then(Item::as_str)
            .map(str::to_owned)
    }

    /// Every name in the `devices` list. Used to seed name resolution at startup, where the
    /// whole list is wanted at once rather than one lookup at a time.
    pub fn device_names(&self) -> Vec<(UID, String)> {
        let document = self.document.borrow();
        let Some(devices) = document.get("devices").and_then(Item::as_table) else {
            return Vec::new();
        };
        devices
            .iter()
            .filter_map(|(uid, item)| Some((uid.to_owned(), item.as_str()?.to_owned())))
            .collect()
    }

    /// Moves LCD image settings off the single shared image file and onto per-channel paths.
    ///
    /// Earlier daemons wrote every channel's image to one `lcd_image.png` (or `.gif`), so a
    /// second screen overwrote the first and both settings named the same file. Each channel
    /// still pointing at a shared file gets its own copy of it, leaving what every screen
    /// shows today unchanged while making the next upload per channel.
    ///
    /// Returns how many settings moved, so the caller stays silent when nothing did.
    pub async fn migrate_lcd_images_to_per_channel(&self) -> usize {
        let legacy: Vec<String> = paths::legacy_lcd_image_files()
            .iter()
            .filter_map(|path| path.to_str().map(ToString::to_string))
            .collect();
        let mut moved = 0;
        for (device_uid, channel_name, source) in self.channels_on_legacy_lcd_images(&legacy) {
            let extension = if Path::new(&source)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
            {
                "gif"
            } else {
                "png"
            };
            let destination =
                paths::lcd_image_dir().join(format!("{device_uid}-{channel_name}.{extension}"));
            if let Err(err) = Self::copy_legacy_lcd_image(&source, &destination).await {
                warn!("Failed to migrate the LCD image for {device_uid}:{channel_name}: {err}");
                continue;
            }
            let Some(destination) = destination.to_str() else {
                continue;
            };
            self.document.borrow_mut()["device-settings"][&device_uid][&channel_name]["lcd"]
                ["image_file_processed"] =
                Item::Value(Value::String(Formatted::new(destination.to_string())));
            moved += 1;
        }
        moved
    }

    /// Every `device-settings` channel whose LCD image is one of the shared legacy files.
    fn channels_on_legacy_lcd_images(&self, legacy: &[String]) -> Vec<(String, String, String)> {
        let document = self.document.borrow();
        let Some(devices) = document.get("device-settings").and_then(Item::as_table) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for (device_uid, device_item) in devices {
            let Some(channels) = device_item.as_table() else {
                continue;
            };
            for (channel_name, channel_item) in channels {
                let image = channel_item
                    .get("lcd")
                    .and_then(|lcd| lcd.get("image_file_processed"))
                    .and_then(Item::as_str);
                if let Some(image) = image {
                    if legacy.iter().any(|path| path == image) {
                        found.push((
                            device_uid.to_string(),
                            channel_name.to_string(),
                            image.to_string(),
                        ));
                    }
                }
            }
        }
        found
    }

    /// Copies the shared image to its per-channel home. A destination that already exists is
    /// left alone, so a re-run cannot overwrite an image the user has since replaced.
    async fn copy_legacy_lcd_image(source: &str, destination: &Path) -> Result<()> {
        if cc_fs::exists(destination) {
            return Ok(());
        }
        let image = cc_fs::read_image(Path::new(source)).await?;
        cc_fs::create_dir_all(paths::lcd_image_dir()).await?;
        cc_fs::write(destination, image).await
    }

    /// Returns how many sites moved, so the caller stays silent when nothing did. A table
    /// already holding an entry under `current` is left alone: merging would pick a winner.
    pub fn migrate_device_uid(&self, legacy: &str, current: &str) -> usize {
        debug_assert_eq!(legacy.len(), 64);
        debug_assert_eq!(current.len(), 64);
        debug_assert_ne!(legacy, current);
        let mut doc = self.document.borrow_mut();
        let mut rewrites = 0;
        for table_name in UID_KEYED_TABLES {
            rewrites += Self::rename_uid_keyed_entry(&mut doc, table_name, legacy, current);
        }
        rewrites += Self::repoint_profile_temp_sources(&mut doc, legacy, current);
        rewrites += Self::repoint_custom_sensor_sources(&mut doc, legacy, current);
        rewrites += Self::repoint_lcd_temp_sources(&mut doc, legacy, current);
        rewrites
    }

    fn rename_uid_keyed_entry(
        doc: &mut DocumentMut,
        table_name: &str,
        legacy: &str,
        current: &str,
    ) -> usize {
        let Some(table) = doc.get_mut(table_name).and_then(Item::as_table_mut) else {
            return 0;
        };
        if table.contains_key(current) {
            return 0;
        }
        let Some(entry) = table.remove(legacy) else {
            return 0;
        };
        table.insert(current, entry);
        1
    }

    fn repoint_profile_temp_sources(doc: &mut DocumentMut, legacy: &str, current: &str) -> usize {
        let Some(profiles) = doc
            .get_mut("profiles")
            .and_then(Item::as_array_of_tables_mut)
        else {
            return 0;
        };
        let mut rewrites = 0;
        for profile in profiles.iter_mut() {
            rewrites += Self::repoint_temp_source(profile, legacy, current);
        }
        rewrites
    }

    fn repoint_custom_sensor_sources(doc: &mut DocumentMut, legacy: &str, current: &str) -> usize {
        let Some(sensors) = doc
            .get_mut("custom_sensors")
            .and_then(Item::as_array_of_tables_mut)
        else {
            return 0;
        };
        let mut rewrites = 0;
        for sensor in sensors.iter_mut() {
            let Some(sources) = sensor
                .get_mut("sources")
                .and_then(Item::as_array_of_tables_mut)
            else {
                continue;
            };
            for source in sources.iter_mut() {
                rewrites += Self::repoint_source(source, "temp_source", legacy, current);
                rewrites += Self::repoint_source(source, "channel_source", legacy, current);
            }
        }
        rewrites
    }

    /// Repoints `lcd.temp_source.device_uid` under every `device-settings` channel. An LCD on
    /// one device can show another's temp, so the reference outlives that device's own key
    /// rename.
    fn repoint_lcd_temp_sources(doc: &mut DocumentMut, legacy: &str, current: &str) -> usize {
        let Some(device_settings) = doc.get_mut("device-settings").and_then(Item::as_table_mut)
        else {
            return 0;
        };
        let mut rewrites = 0;
        for (_, device_entry) in device_settings.iter_mut() {
            let Some(channels) = device_entry.as_table_like_mut() else {
                continue;
            };
            for (_, channel_entry) in channels.iter_mut() {
                let Some(lcd) = channel_entry
                    .as_table_like_mut()
                    .and_then(|channel| channel.get_mut("lcd"))
                    .and_then(Item::as_table_like_mut)
                else {
                    continue;
                };
                rewrites += Self::repoint_temp_source(lcd, legacy, current);
            }
        }
        rewrites
    }

    /// Rewrites a `temp_source.device_uid` in place when it points at `legacy`. Both tables
    /// are taken as `TableLike` so an inline `temp_source` or a nested `lcd` both work.
    fn repoint_temp_source(table: &mut dyn TableLike, legacy: &str, current: &str) -> usize {
        Self::repoint_source(table, "temp_source", legacy, current)
    }

    /// Rewrites the `device_uid` of the source stored under `key`, when it points at `legacy`.
    fn repoint_source(table: &mut dyn TableLike, key: &str, legacy: &str, current: &str) -> usize {
        let Some(source) = table.get_mut(key).and_then(Item::as_table_like_mut) else {
            return 0;
        };
        let Some(device_uid) = source.get_mut("device_uid") else {
            return 0;
        };
        if device_uid.as_str() != Some(legacy) {
            return 0;
        }
        *device_uid = Item::Value(Value::String(Formatted::new(current.to_owned())));
        1
    }

    pub fn legacy690_ids(&self) -> Result<HashMap<String, bool>> {
        let mut legacy690_ids = HashMap::new();
        let doc = self.document.borrow();
        if let Some(table) = doc.get("legacy690").and_then(Item::as_table) {
            for (key, value) in table {
                legacy690_ids.insert(
                    key.to_string(),
                    value
                        .as_bool()
                        .with_context(|| "Parsing boolean value for legacy690")?,
                );
            }
        }
        Ok(legacy690_ids)
    }

    pub fn set_legacy690_id(&self, device_uid: &str, is_legacy690: bool) {
        Self::top_table(&mut self.document.borrow_mut(), "legacy690")[device_uid] =
            Item::Value(Value::Boolean(Formatted::new(is_legacy690)));
    }

    /// Returns the top-level table `key`, adding it when the file lacks it. Indexing a
    /// missing key would create an inline table instead, which the getters do not read.
    fn top_table<'a>(doc: &'a mut DocumentMut, key: &str) -> &'a mut Item {
        doc[key].or_insert(Item::Table(Table::new()))
    }

    pub fn set_device_setting(&self, device_uid: &str, setting: &Setting) {
        let mut doc = self.document.borrow_mut();
        let device_settings = Self::top_table(&mut doc, "device-settings")[device_uid]
            .or_insert(Item::Table(Table::new()));
        let channel_setting = &mut device_settings[setting.channel_name.as_str()];
        match &setting.kind {
            SettingKind::Reset {
                reset_to_default: true,
            } => {
                *channel_setting = Item::None; // removes channel from settings
            }
            SettingKind::Reset {
                reset_to_default: false,
            } => {
                // No-op marker; reachable only from external JSON. Do not touch the
                // existing entry, since `false` carries no state to persist.
            }
            SettingKind::SpeedFixed { speed_fixed } => {
                Self::set_setting_fixed_speed(channel_setting, *speed_fixed);
            }
            SettingKind::Profile { profile_uid } => {
                Self::set_profile_uid(channel_setting, profile_uid);
            }
            SettingKind::Lighting { lighting } => {
                Self::set_setting_lighting(channel_setting, lighting);
            }
            SettingKind::Lcd { lcd } => {
                Self::set_setting_lcd(channel_setting, lcd);
            }
        }
    }

    pub fn clear_device_settings(&self, device_uid: &str) {
        let mut doc = self.document.borrow_mut();
        // Indexing a missing table here would add it as an inline table.
        let device_tables = doc.get_mut("device-settings").and_then(Item::as_table_mut);
        if let Some(settings_table) = device_tables.and_then(|t| t.get_mut(device_uid)) {
            *settings_table = Item::None;
        }
    }

    /// Persists an LCD shutdown setting for the given device and channel.
    /// The image will be applied to the LCD when the daemon shuts down.
    pub fn set_lcd_shutdown_setting(
        &self,
        device_uid: &str,
        channel_name: &str,
        lcd: &LcdSettings,
    ) {
        let mut doc = self.document.borrow_mut();
        // Ensure the outer table exists before double-indexing (it's not in the default config).
        doc["lcd-shutdown-settings"].or_insert(Item::Table(Table::new()));
        let device_settings =
            doc["lcd-shutdown-settings"][device_uid].or_insert(Item::Table(Table::new()));
        let channel_setting = &mut device_settings[channel_name];
        Self::set_setting_lcd(channel_setting, lcd);
    }

    /// Returns all persisted LCD shutdown settings as `(device_uid, channel_name, LcdSettings)`.
    pub fn get_all_lcd_shutdown_settings(&self) -> Result<Vec<(UID, ChannelName, LcdSettings)>> {
        let mut results = Vec::new();
        // Use get() instead of [] to avoid a panic when the key is absent from the config.
        let doc = self.document.borrow();
        let Some(device_table) = doc
            .as_table()
            .get("lcd-shutdown-settings")
            .and_then(|i| i.as_table())
        else {
            return Ok(results);
        };
        for (device_uid, device_item) in device_table {
            let channel_table = device_item
                .as_table()
                .with_context(|| "lcd-shutdown device setting should be a table")?;
            for (channel_name, base_item) in channel_table {
                let setting_table = base_item
                    .as_inline_table()
                    .with_context(|| "LCD shutdown channel setting should be an inline table")?
                    .clone()
                    .into_table();
                if let Some(lcd) = Self::get_lcd(&setting_table)? {
                    results.push((device_uid.to_string(), channel_name.to_string(), lcd));
                }
            }
        }
        Ok(results)
    }

    /// Removes the LCD shutdown setting for the given device and channel.
    pub fn remove_lcd_shutdown_setting(&self, device_uid: &str, channel_name: &str) {
        let mut doc = self.document.borrow_mut();
        // Use as_table_mut().get_mut() to avoid creating a spurious None entry when absent.
        if let Some(outer) = doc.as_table_mut().get_mut("lcd-shutdown-settings") {
            if let Some(device_settings) = outer.get_mut(device_uid) {
                device_settings[channel_name] = Item::None;
            }
        }
    }

    fn set_setting_fixed_speed(channel_setting: &mut Item, speed_fixed: u8) {
        channel_setting["profile_uid"] = Item::None; // clear profile setting
        channel_setting["speed_fixed"] =
            Item::Value(Value::Integer(Formatted::new(i64::from(speed_fixed))));
    }

    fn set_setting_lighting(channel_setting: &mut Item, lighting: &LightingSettings) {
        channel_setting["lighting"] = Item::None;
        channel_setting["lighting"]["mode"] =
            Item::Value(Value::String(Formatted::new(lighting.mode.clone())));
        if let Some(speed) = &lighting.speed {
            channel_setting["lighting"]["speed"] =
                Item::Value(Value::String(Formatted::new(speed.clone())));
        }
        if lighting.backward.unwrap_or(false) {
            channel_setting["lighting"]["backward"] =
                Item::Value(Value::Boolean(Formatted::new(true)));
        }
        let mut color_array = toml_edit::Array::new();
        for (r, g, b) in lighting.colors.clone() {
            let mut rgb_array = toml_edit::Array::new();
            rgb_array.push(Value::Integer(Formatted::new(i64::from(r))));
            rgb_array.push(Value::Integer(Formatted::new(i64::from(g))));
            rgb_array.push(Value::Integer(Formatted::new(i64::from(b))));
            color_array.push(rgb_array);
        }
        channel_setting["lighting"]["colors"] = Item::Value(Value::Array(color_array));
    }

    #[allow(clippy::cast_possible_wrap)]
    fn set_setting_lcd(channel_setting: &mut Item, lcd: &LcdSettings) {
        channel_setting["lcd"] = Item::None;
        channel_setting["lcd"]["mode"] =
            Item::Value(Value::String(Formatted::new(lcd.mode_name().to_string())));
        if let Some(brightness) = lcd.brightness {
            channel_setting["lcd"]["brightness"] =
                Item::Value(Value::Integer(Formatted::new(i64::from(brightness))));
        }
        if let Some(orientation) = lcd.orientation {
            channel_setting["lcd"]["orientation"] =
                Item::Value(Value::Integer(Formatted::new(i64::from(orientation))));
        }
        if let Some(image_file_processed) = lcd.image_file_processed() {
            channel_setting["lcd"]["image_file_processed"] =
                Item::Value(Value::String(Formatted::new(image_file_processed.clone())));
        }
        if let Some(carousel_settings) = lcd.carousel() {
            channel_setting["lcd"]["carousel"]["interval"] = Item::Value(Value::Integer(
                Formatted::new(carousel_settings.interval as i64),
            ));
            if let Some(images_path) = &carousel_settings.images_path {
                channel_setting["lcd"]["carousel"]["images_path"] =
                    Item::Value(Value::String(Formatted::new(images_path.clone())));
            }
        }
        // Always written even though unused: 4.3.x hard-requires lcd.colors on load, so
        // omitting it breaks a daemon downgrade.
        // DOWNGRADE-COMPAT(added 5.0.0, remove 5.2.0): see DEPRECATIONS.md.
        channel_setting["lcd"]["colors"] = Item::Value(Value::Array(toml_edit::Array::new()));
        if let Some(temp_source) = lcd.temp_source() {
            channel_setting["lcd"]["temp_source"]["temp_name"] =
                Item::Value(Value::String(Formatted::new(temp_source.temp_name.clone())));
            channel_setting["lcd"]["temp_source"]["device_uid"] = Item::Value(Value::String(
                Formatted::new(temp_source.device_uid.clone()),
            ));
        }
    }

    fn set_profile_uid(channel_setting: &mut Item, profile_uid: &UID) {
        channel_setting["speed_fixed"] = Item::None; // clear fixed setting
        channel_setting["profile_uid"] =
            Item::Value(Value::String(Formatted::new(profile_uid.clone())));
    }

    pub fn get_device_channel_settings(
        &self,
        device_uid: &UID,
        channel_name: &str,
    ) -> Result<Setting> {
        let device_settings = self.get_device_settings(device_uid)?;
        for setting in device_settings {
            if setting.channel_name == channel_name {
                return Ok(setting);
            }
        }
        Err(CCError::NotFound {
            msg: "Device Channel Setting".to_string(),
        }
        .into())
    }

    /// Whether `set_device_setting` with this setting would change the saved settings.
    /// Re-applying an identical setting is not a change, so it must not deactivate a Mode.
    /// Unreadable saved settings count as a change, which keeps the previous always-save
    /// behavior.
    pub fn is_device_setting_changed(&self, device_uid: &str, setting: &Setting) -> bool {
        let saved_settings = match self.get_device_settings(device_uid) {
            Ok(saved_settings) => saved_settings,
            Err(err) => {
                warn!("Could not read saved settings for device: {device_uid}: {err}");
                return true;
            }
        };
        let saved_setting = saved_settings
            .into_iter()
            .find(|saved| saved.channel_name == setting.channel_name);
        match &setting.kind {
            // A reset removes the saved entry, so it only changes a channel that has one.
            SettingKind::Reset {
                reset_to_default: true,
            } => saved_setting.is_some(),
            SettingKind::Reset {
                reset_to_default: false,
            } => false,
            _ => saved_setting.as_ref() != Some(setting),
        }
    }

    /// Retrieves the device settings from the config file to our Setting model.
    /// This has to be done defensively, as the user may change the config file.
    pub fn get_device_settings(&self, device_uid: &str) -> Result<Vec<Setting>> {
        let mut settings = Vec::new();
        let doc = self.document.borrow();
        if let Some(table_item) = doc.get("device-settings").and_then(|t| t.get(device_uid)) {
            let table = table_item
                .as_table()
                .with_context(|| "device setting should be a table")?;
            for (channel_name, base_item) in table {
                let setting_table = base_item
                    .as_inline_table()
                    .with_context(|| "Channel Setting should be an inline table")?
                    .clone()
                    .into_table();
                let Some(kind) =
                    Self::resolve_setting_kind(device_uid, channel_name, &setting_table)?
                else {
                    continue;
                };
                settings.push(Setting {
                    channel_name: channel_name.to_string(),
                    kind,
                });
            }
        }
        Ok(settings)
    }

    /// Determines the `SettingKind` from a parsed channel-setting TOML table.
    ///
    /// Returns `Ok(None)` (and logs at debug) if no kind-discriminating field is present so
    /// the caller can skip the entry. When more than one is present (a malformed config), the
    /// first detected wins by deliberate precedence: `SpeedFixed` -> `Profile` -> `Lighting`
    /// -> `Lcd`. `Reset` is omitted because it is never persisted to the config.
    fn resolve_setting_kind(
        device_uid: &str,
        channel_name: &str,
        setting_table: &Table,
    ) -> Result<Option<SettingKind>> {
        let speed_fixed = Self::get_speed_fixed(setting_table)?;
        let profile_uid = Self::get_profile_uid(setting_table)?;
        let lighting = Self::get_lighting(setting_table)?;
        let lcd = Self::get_lcd(setting_table)?;

        let present_count = u8::from(speed_fixed.is_some())
            + u8::from(profile_uid.is_some())
            + u8::from(lighting.is_some())
            + u8::from(lcd.is_some());
        if present_count > 1 {
            debug!(
                "Multiple Setting kinds present for {device_uid} | {channel_name}; \
                keeping first by precedence (speed_fixed, profile_uid, lighting, lcd)."
            );
        }

        if let Some(speed_fixed) = speed_fixed {
            return Ok(Some(SettingKind::SpeedFixed { speed_fixed }));
        }
        if let Some(profile_uid) = profile_uid {
            return Ok(Some(SettingKind::Profile { profile_uid }));
        }
        if let Some(lighting) = lighting {
            return Ok(Some(SettingKind::Lighting { lighting }));
        }
        if let Some(lcd) = lcd {
            return Ok(Some(SettingKind::Lcd { lcd }));
        }

        debug!(
            "Invalid Setting: {device_uid} | {channel_name} | setting has no setting present. \
            This setting will be ignored."
        );
        Ok(None)
    }

    pub fn get_all_devices_settings(&self) -> Result<HashMap<UID, Vec<Setting>>> {
        let mut devices_settings = HashMap::new();
        let doc = self.document.borrow();
        if let Some(device_table) = doc.get("device-settings").and_then(Item::as_table) {
            for (device_uid, _value) in device_table {
                let settings = self.get_device_settings(device_uid)?;
                devices_settings.insert(device_uid.to_string(), settings);
            }
        }
        Ok(devices_settings)
    }

    pub fn get_all_cc_devices_settings(&self) -> Result<HashMap<UID, CCDeviceSettings>> {
        let mut devices_settings = HashMap::new();
        let doc = self.document.borrow();
        if let Some(device_table) = doc.get("settings").and_then(Item::as_table) {
            for (device_uid, _value) in device_table {
                if device_uid.len() == 64 {
                    // there are other settings here, we want only the ones with proper UIDs
                    let settings = self
                        .get_cc_settings_for_device(device_uid)?
                        .with_context(|| "Since the Device ID is present, CC Settings option should always be present")?;
                    devices_settings.insert(device_uid.to_string(), settings);
                }
            }
        }
        Ok(devices_settings)
    }

    fn get_speed_fixed(setting_table: &Table) -> Result<Option<u8>> {
        let speed_fixed = if let Some(speed_value) = setting_table.get("speed_fixed") {
            let speed: u8 = speed_value
                .as_integer()
                .with_context(|| "speed_fixed should be an integer")?
                .try_into()
                .ok()
                .with_context(|| "speed_fixed must be a value between 0-100")?;
            Some(speed.clamp(0, 100))
        } else {
            None
        };
        Ok(speed_fixed)
    }

    fn get_profile_uids(setting_table: &Table) -> Result<Vec<UID>> {
        let profile_uids = if let Some(value) = setting_table.get("member_profile_uids") {
            value
                .as_array()
                .with_context(|| "profile_uids should be an array")?
                .into_iter()
                .map(|value| {
                    value.as_str().map(str::to_string).with_context(|| {
                        format!("member_profile_uids must be strings, not {value}")
                    })
                })
                .collect::<Result<_>>()?
        } else {
            Vec::new()
        };
        Ok(profile_uids)
    }

    fn get_mix_function_type(setting_table: &Table) -> Result<Option<ProfileMixFunctionType>> {
        let mix_function_type = if let Some(value) = setting_table.get("mix_function_type") {
            Some(
                value
                    .as_str()
                    .with_context(|| "mix_function_type must be a valid string")?
                    .try_into()
                    .ok()
                    .with_context(|| {
                        "mix_function_type must be a valid Enum member of ProfileMixFunctionType"
                    })?,
            )
        } else {
            None
        };
        Ok(mix_function_type)
    }

    fn get_offset_profile(setting_table: &Table) -> Result<Option<Vec<(Duty, Offset)>>> {
        let offset_profile = if let Some(value) = setting_table.get("offset_profile") {
            let mut duty_offset_pairs = Vec::new();
            let pairs = value
                .as_array()
                .with_context(|| "pairs should be an array")?;
            for pair_value in pairs {
                let pair_array = pair_value
                    .as_array()
                    .with_context(|| "profile pairs should be an array")?;
                let duty: Duty = pair_array
                    .get(0)
                    .with_context(|| "Graph Offsets must be pairs")?
                    .as_integer()
                    .with_context(|| "Graph Offset Duties must be integers")?
                    .try_into()
                    .ok()
                    .with_context(|| "Graph Offset Duties must be values between 0-100")?;
                let duty = duty.clamp(0, 100);
                let offset: Offset = pair_array
                    .get(1)
                    .with_context(|| "Graph Offsets must be pairs")?
                    .as_integer()
                    .with_context(|| "Graph Offset Offsets must be integers")?
                    .try_into()
                    .ok()
                    .with_context(|| "Graph Offset Offsets must be values between -100 and 100")?;
                let offset = offset.clamp(-100, 100);
                duty_offset_pairs.push((duty, offset));
            }
            Some(duty_offset_pairs)
        } else {
            None
        };
        Ok(offset_profile)
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
    fn get_speed_profile(setting_table: &Table) -> Result<Option<Vec<(f64, u8)>>> {
        let speed_profile = if let Some(value) = setting_table.get("speed_profile") {
            let mut profiles = Vec::new();
            let speeds = value
                .as_array()
                .with_context(|| "profile should be an array")?;
            for profile_pair_value in speeds {
                let profile_pair_array = profile_pair_value
                    .as_array()
                    .with_context(|| "profile pairs should be an array")?;
                let temp_value = profile_pair_array
                    .get(0)
                    .with_context(|| "Speed Profiles must be pairs")?;
                // toml edit can't convert 20 to a float like 20.0. We need to handle integer values:
                let temp: f64 = match temp_value.as_float() {
                    None => {
                        let temp_i64 = temp_value
                            .as_integer()
                            .with_context(|| "Speed Profile Temps must be integers or floats")?;
                        if temp_i64 > f64::MAX as i64 {
                            f64::MAX
                        } else if temp_i64 < f64::MIN as i64 {
                            f64::MIN
                        } else {
                            temp_i64 as f64
                        }
                    }
                    Some(temp_f64) => temp_f64,
                };
                let speed: u8 = profile_pair_array
                    .get(1)
                    .with_context(|| "Speed Profiles must be pairs")?
                    .as_integer()
                    .with_context(|| "Speed Profile Duties must be integers")?
                    .try_into()
                    .ok()
                    .with_context(|| "speed profiles must be values between 0-100")?;
                profiles.push((temp, speed.clamp(0, 100)));
            }
            Some(profiles)
        } else {
            None
        };
        Ok(speed_profile)
    }

    fn get_temp_source(setting_table: &Table) -> Result<Option<TempSource>> {
        let temp_source = if let Some(value) = setting_table.get("temp_source") {
            let temp_source_table = value
                .as_inline_table()
                .with_context(|| "temp_source should be an inline table")?;
            let temp_name = temp_source_table
                .get("temp_name")
                .with_context(|| "temp_source must have temp_name and device_uid set")?
                .as_str()
                .with_context(|| "temp_name should be a String")?
                .to_string();
            let device_uid = temp_source_table
                .get("device_uid")
                .with_context(|| "temp_source must have frontend_temp_name and device_uid set")?
                .as_str()
                .with_context(|| "device_uid should be a String")?
                .to_string();
            Some(TempSource {
                temp_name,
                device_uid,
            })
        } else {
            None
        };
        Ok(temp_source)
    }

    fn get_temp_min(setting_table: &Table) -> Result<Option<f64>> {
        let temp_min = if let Some(temp_value) = setting_table.get("temp_min") {
            let temp: f64 = temp_value
                .as_float()
                .with_context(|| "temp_min should be a float")?;
            Some(temp.clamp(0., 100.))
        } else {
            None
        };
        Ok(temp_min)
    }

    fn get_temp_max(setting_table: &Table) -> Result<Option<f64>> {
        let temp_max = if let Some(temp_value) = setting_table.get("temp_max") {
            let temp: f64 = temp_value
                .as_float()
                .with_context(|| "temp_max should be a float")?;
            Some(temp.clamp(0., 200.))
        } else {
            None
        };
        Ok(temp_max)
    }

    fn get_carousel(setting_table: &Table) -> Result<Option<LcdCarouselSettings>> {
        let carousel = if let Some(value) = setting_table.get("carousel") {
            let carousel_table = value
                .as_inline_table()
                .with_context(|| "carousel should be an inline table")?;
            let images_path = if let Some(images_path_value) = carousel_table.get("images_path") {
                Some(
                    images_path_value
                        .as_str()
                        .with_context(|| "images_path should be a String")?
                        .to_string(),
                )
            } else {
                None
            };
            let interval = if let Some(interval_value) = carousel_table.get("interval") {
                let interval: u64 = interval_value
                    .as_integer()
                    .with_context(|| "interval should be an integer")?
                    .try_into()
                    .ok()
                    .with_context(|| "interval should be a value between 5-900")?;
                interval.clamp(5, 900)
            } else {
                10
            };
            Some(LcdCarouselSettings {
                images_path,
                interval,
            })
        } else {
            None
        };
        Ok(carousel)
    }

    fn get_lighting(setting_table: &Table) -> Result<Option<LightingSettings>> {
        let lighting = if let Some(value) = setting_table.get("lighting") {
            let lighting_table = value
                .as_inline_table()
                .with_context(|| "lighting should be an inline table")?;
            let mode = lighting_table
                .get("mode")
                .with_context(|| "lighting.mode should be present")?
                .as_str()
                .with_context(|| "lighting.mode should be a String")?
                .to_string();
            let speed = if let Some(value) = lighting_table.get("speed") {
                Some(
                    value
                        .as_str()
                        .with_context(|| "lighting.speed should be a String")?
                        .to_string(),
                )
            } else {
                None
            };
            let backward = if let Some(value) = lighting_table.get("backward") {
                Some(
                    value
                        .as_bool()
                        .with_context(|| "lighting.backward should be a boolean")?,
                )
            } else {
                None
            };
            let mut colors = Vec::new();
            let colors_array = lighting_table
                .get("colors")
                .with_context(|| "lighting.colors should always be present")?
                .as_array()
                .with_context(|| "lighting.colors should be an array")?;
            for rgb_value in colors_array {
                let rgb_array = rgb_value
                    .as_array()
                    .with_context(|| "RGB values should be an array")?;
                let r: u8 = rgb_array
                    .get(0)
                    .with_context(|| "RGB values must be in arrays of 3")?
                    .as_integer()
                    .with_context(|| "RGB values must be integers")?
                    .try_into()
                    .ok()
                    .with_context(|| "RGB values must be between 0-255")?;
                let g: u8 = rgb_array
                    .get(1)
                    .with_context(|| "RGB values must be in arrays of 3")?
                    .as_integer()
                    .with_context(|| "RGB values must be integers")?
                    .try_into()
                    .ok()
                    .with_context(|| "RGB values must be between 0-255")?;
                let b: u8 = rgb_array
                    .get(2)
                    .with_context(|| "RGB values must be in arrays of 3")?
                    .as_integer()
                    .with_context(|| "RGB values must be integers")?
                    .try_into()
                    .ok()
                    .with_context(|| "RGB values must be between 0-255")?;
                colors.push((r, g, b));
            }
            Some(LightingSettings {
                mode,
                speed,
                backward,
                colors,
            })
        } else {
            None
        };
        Ok(lighting)
    }

    fn get_lcd(setting_table: &Table) -> Result<Option<LcdSettings>> {
        let lcd = if let Some(value) = setting_table.get("lcd") {
            let lcd_table = value
                .as_inline_table()
                .with_context(|| "lcd should be an inline table")?;
            let mode: LcdModeName = lcd_table
                .get("mode")
                .with_context(|| "lcd.mode should be present")?
                .as_str()
                .with_context(|| "lcd.mode should be a String")?
                .parse()
                .with_context(|| "lcd.mode should be a valid LcdModeName")?;
            let brightness = if let Some(brightness_value) = lcd_table.get("brightness") {
                let brightness_u8: u8 = brightness_value
                    .as_integer()
                    .with_context(|| "brightness should be an integer")?
                    .try_into()
                    .ok()
                    .with_context(|| "brightness should be a value between 0-100")?;
                Some(brightness_u8.clamp(0, 100))
            } else {
                None
            };
            let orientation = if let Some(orientation_value) = lcd_table.get("orientation") {
                let orientation_u16: u16 = orientation_value
                    .as_integer()
                    .with_context(|| "orientation should be an integer")?
                    .try_into()
                    .ok()
                    .with_context(|| "orientation should be a value between 0-270")?;
                Some(orientation_u16.clamp(0, 270))
            } else {
                None
            };
            let image_file_processed =
                if let Some(image_file_processed_value) = lcd_table.get("image_file_processed") {
                    Some(
                        image_file_processed_value
                            .as_str()
                            .with_context(|| "image_file_processed should be a String")?
                            .to_string(),
                    )
                } else {
                    None
                };
            let carousel = Self::get_carousel(&lcd_table.clone().into_table())?;
            let temp_source = Self::get_temp_source(&lcd_table.clone().into_table())?;
            Some(LcdSettings {
                brightness,
                orientation,
                colors: Vec::new(),
                mode: LcdModeKind::from_name(mode, image_file_processed, temp_source, carousel),
            })
        } else {
            None
        };
        Ok(lcd)
    }

    // deprecated
    // fn get_pwm_mode(_setting_table: &Table) -> Result<Option<u8>> {
    // let pwm_mode = if let Some(value) = setting_table.get("pwm_mode") {
    //     let p_mode: u8 = value
    //         .as_integer()
    //         .with_context(|| "pwm_mode should be an integer")?
    //         .try_into()
    //         .ok()
    //         .with_context(|| "pwm_mode should be a value between 0-2")?;
    //     Some(p_mode.clamp(0, 2))
    // } else {
    //     None
    // };
    // Ok(pwm_mode)
    // }

    fn get_profile_uid(setting_table: &Table) -> Result<Option<String>> {
        let profile_uid = if let Some(value) = setting_table.get("profile_uid") {
            let p_uid = value
                .as_str()
                .with_context(|| "profile_uid should be a String")?
                .to_string();
            Some(p_uid)
        } else {
            None
        };
        Ok(profile_uid)
    }

    /// The configured poll rate, or the default 1.0 when the settings can't be read.
    pub fn poll_rate_or_default(&self) -> f64 {
        self.get_settings().map_or_else(
            |err| {
                debug!("Using the default poll rate, the settings could not be read: {err}");
                1.0
            },
            |settings| settings.poll_rate,
        )
    }

    /// Returns `CoolerControl` general settings
    #[allow(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        clippy::too_many_lines
    )]
    pub fn get_settings(&self) -> Result<CoolerControlSettings> {
        if let Some(settings_item) = self.document.borrow().get("settings") {
            let settings = settings_item
                .as_table()
                .with_context(|| "Settings should be a table")?;
            let apply_on_boot = settings
                .get("apply_on_boot")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(true))))
                .as_bool()
                .with_context(|| "apply_on_boot should be a boolean value")?;
            let no_init = settings
                .get("no_init")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(false))))
                .as_bool()
                .with_context(|| "no_init should be a boolean value")?;
            let startup_delay = Duration::from_secs(
                settings
                    .get("startup_delay")
                    .unwrap_or(&Item::Value(Value::Integer(Formatted::new(2))))
                    .as_integer()
                    .with_context(|| "startup_delay should be an integer value")?
                    .clamp(0, i64::from(STARTUP_DELAY_SECONDS_MAX)) as u64,
            );
            let thinkpad_full_speed = settings
                .get("thinkpad_full_speed")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(false))))
                .as_bool()
                .with_context(|| "thinkpad_full_speed should be a boolean value")?;
            let hide_duplicate_devices = settings
                .get("hide_duplicate_devices")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(true))))
                .as_bool()
                .with_context(|| "hide_duplicate_devices should be a boolean value")?;
            let liquidctl_integration = settings
                .get("liquidctl_integration")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(true))))
                .as_bool()
                .with_context(|| "liquidctl_integration should be a boolean value")?;
            let port = if let Some(value) = settings.get("port") {
                let clamped_port = value
                    .as_integer()
                    .with_context(|| "port should be an integer value")?
                    .clamp(80, i64::from(u16::MAX)) as u16;
                Some(clamped_port)
            } else {
                None
            };
            let ipv4_address = if let Some(value) = settings.get("ipv4_address") {
                let ipv4_str = value
                    .as_str()
                    .with_context(|| "ipv4_address should be a string")?
                    .trim()
                    .to_string();
                Some(ipv4_str)
            } else {
                None
            };
            let ipv6_address = if let Some(value) = settings.get("ipv6_address") {
                let ipv6_str = value
                    .as_str()
                    .with_context(|| "ipv6_address should be a string")?
                    .trim()
                    .to_string();
                Some(ipv6_str)
            } else {
                None
            };
            let compress_payload = settings
                .get("compress_payload")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(true))))
                .as_bool()
                .with_context(|| "compress_payload should be a boolean value")?;
            let poll_rate = (settings
                .get("poll_rate")
                .unwrap_or(&Item::Value(Value::Float(Formatted::new(1.0))))
                .as_float()
                .with_context(|| "poll_rate should be an float value")?
                // clamps and rounds to the nearest half-second.
                .clamp(0.5, 5.0)
                * 2.)
                .round()
                / 2.;
            let drivetemp_suspend = settings
                .get("drivetemp_suspend")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(false))))
                .as_bool()
                .with_context(|| "drivetemp_suspend should be a boolean value")?;
            let tls_enabled = settings
                .get("tls_enabled")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(true))))
                .as_bool()
                .with_context(|| "tls_enabled should be a boolean value")?;
            let tls_cert_path = if let Some(value) = settings.get("tls_cert_path") {
                let path_str = value
                    .as_str()
                    .with_context(|| "tls_cert_path should be a string")?
                    .trim()
                    .to_string();
                if path_str.is_empty() {
                    None
                } else {
                    Some(path_str)
                }
            } else {
                None
            };
            let tls_key_path = if let Some(value) = settings.get("tls_key_path") {
                let path_str = value
                    .as_str()
                    .with_context(|| "tls_key_path should be a string")?
                    .trim()
                    .to_string();
                if path_str.is_empty() {
                    None
                } else {
                    Some(path_str)
                }
            } else {
                None
            };
            let origins = if let Some(value) = settings.get("origins") {
                value
                    .as_array()
                    .with_context(|| "origins should be an array")?
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            } else {
                Vec::new()
            };
            let frame_ancestors = if let Some(value) = settings.get("frame_ancestors") {
                value
                    .as_array()
                    .with_context(|| "frame_ancestors should be an array")?
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            } else {
                Vec::new()
            };
            let allow_unencrypted = settings
                .get("allow_unencrypted")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(false))))
                .as_bool()
                .with_context(|| "allow_unencrypted should be a boolean value")?;
            let protocol_header = if let Some(value) = settings.get("protocol_header") {
                let header_str = value
                    .as_str()
                    .with_context(|| "protocol_header should be a string")?
                    .trim()
                    .to_string();
                if header_str.is_empty() {
                    None
                } else {
                    Some(header_str)
                }
            } else {
                None
            };
            let trusted_proxies = read_trusted_proxies(settings)?;
            let sensors_auto_detect = settings
                .get("sensors_auto_detect")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(true))))
                .as_bool()
                .with_context(|| "sensors_auto_detect should be a boolean value")?;
            let device_listener_enabled = settings
                .get("device_listener_enabled")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(
                    DEVICE_LISTENER_ENABLED_DEFAULT,
                ))))
                .as_bool()
                .with_context(|| "device_listener_enabled should be a boolean value")?;
            let sensors_conf_enabled = settings
                .get("sensors_conf_enabled")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(true))))
                .as_bool()
                .with_context(|| "sensors_conf_enabled should be a boolean value")?;
            let tls_strict = settings
                .get("tls_strict")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(false))))
                .as_bool()
                .with_context(|| "tls_strict should be a boolean value")?;
            let debug_logging = settings
                .get("debug_logging")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(false))))
                .as_bool()
                .with_context(|| "debug_logging should be a boolean value")?;
            Ok(CoolerControlSettings {
                apply_on_boot,
                no_init,
                startup_delay,
                thinkpad_full_speed,
                hide_duplicate_devices,
                liquidctl_integration,
                port,
                ipv4_address,
                ipv6_address,
                compress: compress_payload,
                poll_rate,
                drivetemp_suspend,
                tls_enabled,
                tls_cert_path,
                tls_key_path,
                origins,
                frame_ancestors,
                allow_unencrypted,
                protocol_header,
                trusted_proxies,
                sensors_auto_detect,
                device_listener_enabled,
                sensors_conf_enabled,
                tls_strict,
                debug_logging,
            })
        } else {
            Err(anyhow!("Setting table not found in configuration file"))
        }
    }

    /// Reads the power profile to Mode mapping.
    ///
    /// Absent, malformed, and empty all mean "no mapping", since an unmapped system must simply
    /// never switch Modes rather than fail to start.
    pub fn get_power_profile_modes(&self) -> HashMap<String, UID> {
        let document = self.document.borrow();
        let Some(table) = document
            .get(POWER_PROFILE_MODES_KEY)
            .and_then(Item::as_table)
        else {
            return HashMap::new();
        };
        let mut modes = HashMap::with_capacity(table.len());
        for (profile, mode_uid) in table {
            let Some(mode_uid) = mode_uid.as_str() else {
                warn!("Ignoring non-string Mode UID for power profile '{profile}'");
                continue;
            };
            if profile.trim().is_empty() || mode_uid.is_empty() {
                continue;
            }
            modes.insert(profile.to_string(), mode_uid.to_string());
        }
        debug_assert!(
            modes.len() <= table.len(),
            "Reading the mapping must never invent entries"
        );
        modes
    }

    /// Replaces the power profile to Mode mapping. An empty map clears the table entirely so a
    /// cleared mapping does not leave a stale section behind.
    pub fn set_power_profile_modes(&self, modes: &HashMap<String, UID>) {
        debug_assert!(
            modes.keys().all(|profile| profile.trim().is_empty().not()),
            "Blank profile names are rejected at the API boundary"
        );
        debug_assert!(
            modes
                .values()
                .all(|mode_uid| mode_uid.trim().is_empty().not()),
            "Blank Mode UIDs are rejected at the API boundary"
        );
        let mut document = self.document.borrow_mut();
        if modes.is_empty() {
            document.remove(POWER_PROFILE_MODES_KEY);
            debug_assert!(document.get(POWER_PROFILE_MODES_KEY).is_none());
            return;
        }
        let table = document[POWER_PROFILE_MODES_KEY].or_insert(Item::Table(Table::new()));
        // Rebuild rather than merge, so a removed profile does not linger.
        *table = Item::Table(Table::new());
        for (profile, mode_uid) in modes {
            table[profile.as_str()] = Item::Value(Value::String(Formatted::new(mode_uid.clone())));
        }
        debug_assert_eq!(
            table.as_table().map_or(0, Table::len),
            modes.len(),
            "Every submitted mapping must reach the config document"
        );
    }

    /// Sets `CoolerControl` settings
    #[allow(clippy::cast_possible_wrap)]
    pub fn set_settings(&self, cc_settings: &CoolerControlSettings) {
        let mut doc = self.document.borrow_mut();
        let base_settings = doc["settings"].or_insert(Item::Table(Table::new()));
        base_settings["apply_on_boot"] =
            Item::Value(Value::Boolean(Formatted::new(cc_settings.apply_on_boot)));
        base_settings["no_init"] = Item::Value(Value::Boolean(Formatted::new(cc_settings.no_init)));
        base_settings["startup_delay"] = Item::Value(Value::Integer(Formatted::new(
            cc_settings.startup_delay.as_secs() as i64,
        )));
        base_settings["thinkpad_full_speed"] = Item::Value(Value::Boolean(Formatted::new(
            cc_settings.thinkpad_full_speed,
        )));
        base_settings["hide_duplicate_devices"] = Item::Value(Value::Boolean(Formatted::new(
            cc_settings.hide_duplicate_devices,
        )));
        base_settings["liquidctl_integration"] = Item::Value(Value::Boolean(Formatted::new(
            cc_settings.liquidctl_integration,
        )));
        base_settings["compress_payload"] =
            Item::Value(Value::Boolean(Formatted::new(cc_settings.compress)));
        base_settings["poll_rate"] =
            Item::Value(Value::Float(Formatted::new(cc_settings.poll_rate)));
        base_settings["drivetemp_suspend"] = Item::Value(Value::Boolean(Formatted::new(
            cc_settings.drivetemp_suspend,
        )));
        base_settings["tls_enabled"] =
            Item::Value(Value::Boolean(Formatted::new(cc_settings.tls_enabled)));
        if let Some(ref cert_path) = cc_settings.tls_cert_path {
            base_settings["tls_cert_path"] =
                Item::Value(Value::String(Formatted::new(cert_path.clone())));
        }
        if let Some(ref key_path) = cc_settings.tls_key_path {
            base_settings["tls_key_path"] =
                Item::Value(Value::String(Formatted::new(key_path.clone())));
        }
        if cc_settings.origins.is_empty().not() {
            let origins_array: toml_edit::Array = cc_settings
                .origins
                .iter()
                .map(|s| Value::String(Formatted::new(s.clone())))
                .collect();
            base_settings["origins"] = Item::Value(Value::Array(origins_array));
        }
        if cc_settings.frame_ancestors.is_empty().not() {
            let frame_ancestors_array: toml_edit::Array = cc_settings
                .frame_ancestors
                .iter()
                .map(|s| Value::String(Formatted::new(s.clone())))
                .collect();
            base_settings["frame_ancestors"] = Item::Value(Value::Array(frame_ancestors_array));
        }
        base_settings["allow_unencrypted"] = Item::Value(Value::Boolean(Formatted::new(
            cc_settings.allow_unencrypted,
        )));
        if let Some(ref header) = cc_settings.protocol_header {
            base_settings["protocol_header"] =
                Item::Value(Value::String(Formatted::new(header.clone())));
        }
        write_trusted_proxies(base_settings, &cc_settings.trusted_proxies);
        base_settings["sensors_auto_detect"] = Item::Value(Value::Boolean(Formatted::new(
            cc_settings.sensors_auto_detect,
        )));
        base_settings["device_listener_enabled"] = Item::Value(Value::Boolean(Formatted::new(
            cc_settings.device_listener_enabled,
        )));
        base_settings["sensors_conf_enabled"] = Item::Value(Value::Boolean(Formatted::new(
            cc_settings.sensors_conf_enabled,
        )));
        base_settings["tls_strict"] =
            Item::Value(Value::Boolean(Formatted::new(cc_settings.tls_strict)));
        base_settings["debug_logging"] =
            Item::Value(Value::Boolean(Formatted::new(cc_settings.debug_logging)));
    }

    /// Returns the list of disabled plugin IDs from config.
    pub fn get_disabled_plugins(&self) -> Vec<String> {
        let doc = self.document.borrow();
        let Some(settings) = doc.get("settings") else {
            return Vec::new();
        };
        let Some(value) = settings.get("disabled_plugins") else {
            return Vec::new();
        };
        let Some(array) = value.as_array() else {
            warn!("disabled_plugins should be an array");
            return Vec::new();
        };
        array
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
            .filter(|s| s.is_empty().not())
            .collect()
    }

    /// Persists the list of disabled plugin IDs to config.
    pub fn set_disabled_plugins(&self, plugin_ids: &[String]) {
        let mut doc = self.document.borrow_mut();
        let base_settings = doc["settings"].or_insert(Item::Table(Table::new()));
        if plugin_ids.is_empty() {
            base_settings["disabled_plugins"] = Item::None;
        } else {
            let array: toml_edit::Array = plugin_ids
                .iter()
                .map(|s| Value::String(Formatted::new(s.clone())))
                .collect();
            base_settings["disabled_plugins"] = Item::Value(Value::Array(array));
        }
    }

    /// This gets the `CoolerControl` settings for specific devices
    /// This differs from Device Settings, in that these settings are applied in `CoolerControl`,
    /// and not on the devices themselves.
    #[allow(clippy::too_many_lines)]
    pub fn get_cc_settings_for_device(&self, device_uid: &str) -> Result<Option<CCDeviceSettings>> {
        let doc = self.document.borrow();
        if let Some(table_item) = doc.get("settings").and_then(|t| t.get(device_uid)) {
            let device_settings_table = table_item
                .as_table()
                .with_context(|| "CoolerControl device settings should be a table")?;
            let disable = device_settings_table
                .get("disable")
                .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(false))))
                .as_bool()
                .with_context(|| "disable should be a boolean value")?;
            let name = device_settings_table
                .get("name")
                .unwrap_or(&Item::Value(Value::String(Formatted::new(
                    device_uid.to_string(),
                ))))
                .as_str()
                .with_context(|| "name should be a string")?
                .to_string();
            let mut extensions = DeviceExtensions::default();
            if let Some(value) = device_settings_table.get("extensions") {
                let device_ext_table = value
                    .as_inline_table()
                    .with_context(|| "CC Device Extensions should be an inline table")?
                    .clone()
                    .into_table();
                if let Some(value) = device_ext_table.get("direct_access") {
                    extensions.direct_access = value
                        .as_bool()
                        .with_context(|| "direct_access should be a boolean value")?;
                }
                #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
                if let Some(value) = device_ext_table.get("delay_millis") {
                    extensions.delay_millis = (value
                        .as_integer()
                        .with_context(|| "delay_millis should be an integer value")?
                        as u16)
                        .min(250);
                }
                if let Some(value) = device_ext_table.get("per_thread_freq") {
                    extensions.per_thread_freq = value
                        .as_bool()
                        .with_context(|| "per_thread_freq should be a boolean value")?;
                }
            }
            // deprecated(3.0.0). We convert this to the new model for backwards compatibility:
            let disable_channels =
                if let Some(value) = device_settings_table.get("disable_channels") {
                    let mut disable_channels = Vec::new();
                    let channels = value
                        .as_array()
                        .with_context(|| "channels should be an array")?;
                    for channel in channels {
                        let channel_str = channel
                            .as_str()
                            .with_context(|| "channel should be a string")?
                            .to_string();
                        disable_channels.push(channel_str);
                    }
                    disable_channels
                } else {
                    Vec::new()
                };
            let mut channel_settings = HashMap::new();
            if let Some(value) = device_settings_table.get("channel_settings") {
                let channel_settings_table = value
                    .as_table()
                    .with_context(|| "channel_settings should be a table")?;
                for (channel_name, channel_table_item) in channel_settings_table {
                    let setting_table = channel_table_item
                        .as_inline_table()
                        .with_context(|| "CC Channel Setting should be an inline table")?
                        .clone()
                        .into_table();
                    let label = if let Some(value) = setting_table.get("label") {
                        Some(
                            value
                                .as_str()
                                .with_context(|| "label should be a string")?
                                .to_string(),
                        )
                    } else {
                        None
                    };
                    let disabled = setting_table
                        .get("disabled")
                        .unwrap_or(&Item::Value(Value::Boolean(Formatted::new(false))))
                        .as_bool()
                        .with_context(|| "disabled should be a boolean")?;
                    let extension = if let Some(extension_value) = setting_table.get("extension") {
                        let extension_table = extension_value
                            .as_inline_table()
                            .with_context(|| "extension should be an inline table")?;
                        if let Some(value) = extension_table.get("auto_hw_curve_enabled") {
                            Some(ChannelExtensions::AutoHWCurve {
                                auto_hw_curve_enabled: value
                                    .as_bool()
                                    .with_context(|| "auto_hw_curve_enabled should be a boolean")?,
                            })
                        } else if let Some(value) = extension_table.get("hw_fan_curve_enabled") {
                            Some(ChannelExtensions::AmdRdnaGpu {
                                hw_fan_curve_enabled: value
                                    .as_bool()
                                    .with_context(|| "hw_fan_curve_enabled should be a boolean")?,
                            })
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    channel_settings.insert(
                        channel_name.to_owned(),
                        CCChannelSettings {
                            label,
                            disabled,
                            extension,
                        },
                    );
                }
            }
            // IF channel_settings is not present, see if disable_channels is present and convert it to the new model
            if channel_settings.is_empty() {
                for channel_name in disable_channels {
                    channel_settings.insert(
                        channel_name,
                        CCChannelSettings {
                            label: None,
                            disabled: true,
                            extension: None,
                        },
                    );
                }
            }
            Ok(Some(CCDeviceSettings {
                name,
                disable,
                extensions,
                channel_settings,
            }))
        } else {
            Ok(None)
        }
    }

    /// Sets `CoolerControl` device settings
    pub fn set_cc_settings_for_device(
        &self,
        device_uid: &str,
        cc_device_settings: &CCDeviceSettings,
    ) {
        let mut doc = self.document.borrow_mut();
        let device_settings_table =
            Self::top_table(&mut doc, "settings")[device_uid].or_insert(Item::Table(Table::new()));
        device_settings_table["name"] = Item::Value(Value::String(Formatted::new(
            cc_device_settings.name.clone(),
        )));
        device_settings_table["disable"] =
            Item::Value(Value::Boolean(Formatted::new(cc_device_settings.disable)));
        Self::set_device_extensions(device_settings_table, &cc_device_settings.extensions);
        // deprecated (3.0.0). channel_settings is now used instead:
        device_settings_table["disable_channels"] = Item::None;
        let mut channel_settings_table = Item::Table(Table::new());
        for (channel_name, channel_setting) in &cc_device_settings.channel_settings {
            let channel_inline_item = &mut channel_settings_table[channel_name];
            channel_inline_item["label"] = if let Some(label) = channel_setting.label.as_ref() {
                Item::Value(Value::String(Formatted::new(label.clone())))
            } else {
                Item::None
            };
            channel_inline_item["disabled"] =
                Item::Value(Value::Boolean(Formatted::new(channel_setting.disabled)));
            if let Some(extension) = &channel_setting.extension {
                match extension {
                    ChannelExtensions::AutoHWCurve {
                        auto_hw_curve_enabled: hw_curve_enabled,
                    } => {
                        channel_inline_item["extension"]["auto_hw_curve_enabled"] =
                            Item::Value(Value::Boolean(Formatted::new(*hw_curve_enabled)));
                    }
                    ChannelExtensions::AmdRdnaGpu {
                        hw_fan_curve_enabled: hw_curve_enabled,
                    } => {
                        channel_inline_item["extension"]["hw_fan_curve_enabled"] =
                            Item::Value(Value::Boolean(Formatted::new(*hw_curve_enabled)));
                    }
                }
            } else {
                channel_inline_item["extension"] = Item::None;
            }
        }
        device_settings_table["channel_settings"] = channel_settings_table;
    }

    /// Writes only the extensions that differ from their defaults, dropping an empty table.
    fn set_device_extensions(device_settings_table: &mut Item, extensions: &DeviceExtensions) {
        let mut has_device_extension_setting = false;
        device_settings_table["extensions"]["direct_access"] = if extensions.direct_access {
            has_device_extension_setting = true;
            Item::Value(Value::Boolean(Formatted::new(true)))
        } else {
            Item::None
        };
        let delay_millis_clamped = extensions.delay_millis.min(250);
        device_settings_table["extensions"]["delay_millis"] = if delay_millis_clamped > 0 {
            has_device_extension_setting = true;
            Item::Value(Value::Integer(Formatted::new(delay_millis_clamped.into())))
        } else {
            Item::None
        };
        device_settings_table["extensions"]["per_thread_freq"] = if extensions.per_thread_freq {
            has_device_extension_setting = true;
            Item::Value(Value::Boolean(Formatted::new(true)))
        } else {
            Item::None
        };
        if has_device_extension_setting.not() {
            device_settings_table["extensions"] = Item::None;
        }
    }

    /*
     *
     * PROFILES
     *
     */

    /// Loads the current Profile array from the config file.
    /// If there are none setup yet, it returns the initial default Profile,
    /// which should always be present.
    pub async fn get_profiles(&self) -> Result<Vec<Profile>> {
        let mut profiles = self.get_current_profiles()?;
        if profiles.iter().any(|p| p.uid == *DEFAULT_PROFILE_UID).not() {
            // Default Profile not found, probably the first time loading
            profiles.push(Profile::default());
            self.set_profile(Profile::default())?;
            self.save_config_file().await?;
        } else {
            // Migrate legacy default profile name to the user-facing "Unmanaged" label.
            profiles
                .iter_mut()
                .filter(|p| p.uid == *DEFAULT_PROFILE_UID && p.name == *"Default Profile")
                .for_each(|p| p.name = "Unmanaged".to_string());
        }
        Ok(profiles)
    }

    fn get_current_profiles(&self) -> Result<Vec<Profile>> {
        let mut profiles = Vec::new();
        if let Some(profiles_item) = self.document.borrow().get("profiles") {
            let profiles_array = profiles_item
                .as_array_of_tables()
                .with_context(|| "Profiles should be an array of tables")?;
            for profile_table in profiles_array {
                let uid = profile_table
                    .get("uid")
                    .with_context(|| "Profile UID should be present")?
                    .as_str()
                    .with_context(|| "UID should be a string")?
                    .to_owned();
                let name = profile_table
                    .get("name")
                    .with_context(|| "Profile Name should be present")?
                    .as_str()
                    .with_context(|| "Name should be a string")?
                    .to_owned();
                let p_type_str = profile_table
                    .get("p_type")
                    .with_context(|| "Profile type should be present")?
                    .as_str()
                    .with_context(|| "Profile type should be a string")?;
                let p_type = ProfileType::from_str(p_type_str)
                    .with_context(|| "Profile type should be a valid member")?;
                let kind = Self::get_profile_kind(profile_table, &p_type, &uid, &name)?;
                let temp_function_default_uid_value = Item::Value(Value::String(Formatted::new(
                    DEFAULT_FUNCTION_UID.to_string(),
                )));
                let function_uid = profile_table
                    .get("function_uid")
                    .unwrap_or(&temp_function_default_uid_value)
                    .as_str()
                    .with_context(|| "function UID in Profile should be a string")?
                    .to_string();
                let profile = Profile {
                    uid,
                    name,
                    function_uid,
                    kind,
                };
                profiles.push(profile);
            }
        }
        Ok(profiles)
    }

    fn get_profile_kind(
        profile_table: &Table,
        p_type: &ProfileType,
        uid: &str,
        name: &str,
    ) -> Result<ProfileKind> {
        let speed_fixed = Self::get_speed_fixed(profile_table)?;
        let speed_profile = Self::get_speed_profile(profile_table)?;
        let temp_source = Self::get_temp_source(profile_table)?;
        let temp_min = Self::get_temp_min(profile_table)?;
        let temp_max = Self::get_temp_max(profile_table)?;
        let member_profile_uids = Self::get_profile_uids(profile_table)?;
        let mix_function_type = Self::get_mix_function_type(profile_table)?;
        let offset_profile = Self::get_offset_profile(profile_table)?;
        Ok(match p_type {
            ProfileType::Default => ProfileKind::Default,
            ProfileType::Fixed => ProfileKind::Fixed { speed_fixed },
            ProfileType::Graph => {
                if speed_profile.as_ref().is_some_and(Vec::is_empty) {
                    bail!("Graph Profile {name} ({uid}) speed_profile must have points");
                }
                ProfileKind::Graph {
                    speed_profile,
                    temp_source,
                    temp_min,
                    temp_max,
                }
            }
            ProfileType::Mix => ProfileKind::Mix {
                member_profile_uids,
                mix_function_type,
            },
            ProfileType::Overlay => ProfileKind::Overlay {
                member_profile_uids,
                offset_profile,
            },
        })
    }

    /// Sets the order of stored profiles to that of the order of the give vector of profiles.
    /// It uses the UID to match and reuses the existing stored profiles.
    pub fn set_profiles_order(&self, profiles_ordered: &[Profile]) -> Result<()> {
        let mut new_profiles_array_item = Item::ArrayOfTables(ArrayOfTables::new());
        if let Some(profiles_item) = self.document.borrow().get("profiles") {
            let profiles_array = profiles_item
                .as_array_of_tables()
                .with_context(|| "Profiles should be an array of tables")?;
            if profiles_ordered.len() != profiles_array.len() {
                return Err(CCError::UserError {
                    msg: "The number of stored profiles and requested profiles to order \
                    are not equal. Make sure all profiles have been created/deleted"
                        .to_string(),
                }
                .into());
            }
            let new_profiles_array = new_profiles_array_item.as_array_of_tables_mut().unwrap();
            for profile in profiles_ordered {
                new_profiles_array.push(Self::find_profile_in_array(&profile.uid, profiles_array)?);
            }
        } else {
            return Err(anyhow!(
                "There are no stored profiles in the config to order."
            ));
        }
        self.document.borrow_mut()["profiles"] = new_profiles_array_item;
        Ok(())
    }

    /// Sets the given new Profile
    pub fn set_profile(&self, profile: Profile) -> Result<()> {
        let mut doc = self.document.borrow_mut();
        let profiles_array = doc["profiles"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        let profile_already_exists = profiles_array
            .iter()
            .any(|p| p.get("uid").unwrap().as_str().unwrap_or_default() == profile.uid);
        if profile_already_exists {
            return Err(CCError::UserError {
                msg: "Profile already exists. Use the patch operation to update it.".to_string(),
            }
            .into());
        }
        profiles_array.push(Self::create_profile_table_from(profile));
        Ok(())
    }

    pub fn update_profile(&self, profile: Profile) -> Result<()> {
        let mut doc = self.document.borrow_mut();
        let profiles_array = doc["profiles"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        let found_profile = profiles_array
            .iter_mut()
            .find(|p| p.get("uid").unwrap().as_str().unwrap_or_default() == profile.uid);
        match found_profile {
            None => Err(CCError::NotFound {
                msg: format!("Profile to update not found: {}", profile.uid),
            }
            .into()),
            Some(profile_table) => {
                Self::add_profile_properties_to_profile_table(profile, profile_table);
                Ok(())
            }
        }
    }

    pub fn delete_profile(&self, profile_uid: &UID) -> Result<()> {
        let mut doc = self.document.borrow_mut();
        let profiles_array = doc["profiles"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        let index_to_delete = profiles_array
            .iter()
            .position(|p| p.get("uid").unwrap().as_str().unwrap_or_default() == profile_uid);
        match index_to_delete {
            None => Err(CCError::NotFound {
                msg: format!("Profile to delete not found: {profile_uid}"),
            }
            .into()),
            Some(position) => {
                profiles_array.remove(position);
                Ok(())
            }
        }
    }

    fn find_profile_in_array(profile_uid: &UID, profiles_array: &ArrayOfTables) -> Result<Table> {
        for profile_table in profiles_array {
            if profile_table
                .get("uid")
                .with_context(|| "Profile UID should be present")?
                .as_str()
                .with_context(|| "UID should be a string")?
                == profile_uid
            {
                return Ok(profile_table.clone());
            }
        }
        // Only the order request names UIDs here, so an unknown one is the client's mistake.
        Err(CCError::UserError {
            msg: format!("Could not find Profile UID in existing profiles array: {profile_uid}"),
        }
        .into())
    }

    /// Consumes the Profile and returns a new Profile Table
    fn create_profile_table_from(profile: Profile) -> Table {
        let mut new_profile = Table::new();
        Self::add_profile_properties_to_profile_table(profile, &mut new_profile);
        new_profile
    }

    fn add_profile_properties_to_profile_table(profile: Profile, profile_table: &mut Table) {
        let p_type = profile.p_type();
        let Profile {
            uid,
            name,
            function_uid,
            kind,
        } = profile;
        profile_table["uid"] = Item::Value(Value::String(Formatted::new(uid)));
        profile_table["name"] = Item::Value(Value::String(Formatted::new(name)));
        profile_table["p_type"] = Item::Value(Value::String(Formatted::new(p_type.to_string())));
        profile_table["function_uid"] = Item::Value(Value::String(Formatted::new(function_uid)));
        Self::add_profile_kind_to_profile_table(kind, profile_table);
    }

    /// Writes the type-specific Profile fields. Every such key is cleared first so that changing a
    /// Profile's type on re-save cannot leave a stale key from the previous type behind.
    fn add_profile_kind_to_profile_table(kind: ProfileKind, profile_table: &mut Table) {
        for key in [
            "speed_fixed",
            "speed_profile",
            "temp_source",
            "temp_min",
            "temp_max",
            "member_profile_uids",
            "mix_function_type",
            "offset_profile",
        ] {
            profile_table[key] = Item::None;
        }
        match kind {
            ProfileKind::Default => {}
            ProfileKind::Fixed { speed_fixed } => {
                if let Some(speed_fixed) = speed_fixed {
                    profile_table["speed_fixed"] =
                        Item::Value(Value::Integer(Formatted::new(i64::from(speed_fixed))));
                }
            }
            ProfileKind::Graph {
                speed_profile,
                temp_source,
                temp_min,
                temp_max,
            } => {
                if let Some(speed_profile) = speed_profile {
                    profile_table["speed_profile"] = Self::speed_profile_to_item(speed_profile);
                }
                if let Some(temp_source) = temp_source {
                    profile_table["temp_source"]["temp_name"] =
                        Item::Value(Value::String(Formatted::new(temp_source.temp_name)));
                    profile_table["temp_source"]["device_uid"] =
                        Item::Value(Value::String(Formatted::new(temp_source.device_uid)));
                }
                if let Some(temp_min) = temp_min {
                    profile_table["temp_min"] = Item::Value(Value::Float(Formatted::new(temp_min)));
                }
                if let Some(temp_max) = temp_max {
                    profile_table["temp_max"] = Item::Value(Value::Float(Formatted::new(temp_max)));
                }
            }
            ProfileKind::Mix {
                member_profile_uids,
                mix_function_type,
            } => {
                Self::set_member_profile_uids(&member_profile_uids, profile_table);
                if let Some(mix_function_type) = mix_function_type {
                    profile_table["mix_function_type"] =
                        Item::Value(Value::String(Formatted::new(mix_function_type.to_string())));
                }
            }
            ProfileKind::Overlay {
                member_profile_uids,
                offset_profile,
            } => {
                Self::set_member_profile_uids(&member_profile_uids, profile_table);
                if let Some(offset_profile) = offset_profile {
                    profile_table["offset_profile"] = Self::offset_profile_to_item(offset_profile);
                }
            }
        }
    }

    fn set_member_profile_uids(member_profile_uids: &[ProfileUID], profile_table: &mut Table) {
        if member_profile_uids.is_empty() {
            return;
        }
        profile_table["member_profile_uids"] = Item::Value(Value::Array(
            member_profile_uids
                .iter()
                .map(|uid| Value::String(Formatted::new(uid.clone())))
                .collect(),
        ));
    }

    fn speed_profile_to_item(speed_profile: Vec<(Temp, Duty)>) -> Item {
        let mut profile_array = toml_edit::Array::new();
        for (temp, duty) in speed_profile {
            let mut pair_array = toml_edit::Array::new();
            pair_array.push(Value::Float(Formatted::new(temp)));
            pair_array.push(Value::Integer(Formatted::new(i64::from(duty))));
            profile_array.push(pair_array);
        }
        Item::Value(Value::Array(profile_array))
    }

    fn offset_profile_to_item(offset_profile: Vec<(Duty, Offset)>) -> Item {
        let mut array = toml_edit::Array::new();
        for (duty, offset) in offset_profile {
            let mut pair_array = toml_edit::Array::new();
            pair_array.push(Value::Integer(Formatted::new(i64::from(duty))));
            pair_array.push(Value::Integer(Formatted::new(i64::from(offset))));
            array.push(pair_array);
        }
        Item::Value(Value::Array(array))
    }

    /*
     *
     * FUNCTIONS
     *
     */

    /// Loads the current Function array from the config file.
    /// If none are set, it returns the initial default Function,
    /// which should always be present.
    pub async fn get_functions(&self) -> Result<Vec<Function>> {
        let mut functions = self.get_current_functions()?;
        if functions
            .iter()
            .any(|f| f.uid == *DEFAULT_FUNCTION_UID)
            .not()
        {
            // Default Function not found, probably the first time loading
            functions.push(Function::default());
            self.set_function(Function::default())?;
            self.save_config_file().await?;
        } else {
            // update original default function name
            functions
                .iter_mut()
                .filter(|f| f.uid == *DEFAULT_FUNCTION_UID && f.name == *"Identity")
                .for_each(|f| f.name = "Default Function".to_string());
        }
        Ok(functions)
    }

    /// Retrieves the function if present in the config.
    /// This differs from `get_function` in that it should only be used when a specific function
    /// is needed and additionally requires a non-async function.
    pub fn get_function(&self, function_uid: &FunctionUID) -> Result<Function> {
        self.get_current_functions()?
            .into_iter()
            .find_map(|mut f| {
                if &f.uid == function_uid {
                    if f.uid == *DEFAULT_FUNCTION_UID && &f.name == "Identity" {
                        // update original default function name
                        f.name = "Default Function".to_string();
                    }
                    Some(f)
                } else {
                    None
                }
            })
            .ok_or(anyhow!("Function not found"))
    }

    /// Logs a one-time warning for each Function converted from the removed
    /// `ExponentialMovingAvg` type. Called once at startup so the per-channel config reads do
    /// not spam the log; the conversion itself happens silently at parse time and persists
    /// whenever the config is next saved. Inspects the raw document because parsed Functions
    /// are already converted to Identity.
    pub fn log_converted_function_warnings(&self) {
        let document = self.document.borrow();
        let Some(functions_item) = document.get("functions") else {
            return;
        };
        let Some(functions_array) = functions_item.as_array_of_tables() else {
            return;
        };
        for function_table in functions_array {
            let f_type = function_table.get("f_type").and_then(|item| item.as_str());
            if f_type != Some(REMOVED_EMA_FUNCTION_TYPE) {
                continue;
            }
            let name = function_table
                .get("name")
                .and_then(|item| item.as_str())
                .unwrap_or("unknown");
            let uid = function_table
                .get("uid")
                .and_then(|item| item.as_str())
                .unwrap_or("unknown");
            warn!(
                "Function '{name}' ({uid}) uses the removed ExponentialMovingAvg type and has \
                 been converted to Identity. For temperature smoothing, use an EMA Custom \
                 Sensor as the Profile's temperature source."
            );
        }
    }

    #[allow(clippy::too_many_lines)]
    fn get_current_functions(&self) -> Result<Vec<Function>> {
        let mut functions = Vec::new();
        if let Some(functions_item) = self.document.borrow().get("functions") {
            let functions_array = functions_item
                .as_array_of_tables()
                .with_context(|| "Functions should be an array of tables")?;
            for function_table in functions_array {
                let uid = function_table
                    .get("uid")
                    .with_context(|| "Function UID should be present")?
                    .as_str()
                    .with_context(|| "UID should be a string")?
                    .to_owned();
                let name = function_table
                    .get("name")
                    .with_context(|| "Function Name should be present")?
                    .as_str()
                    .with_context(|| "Name should be a string")?
                    .to_owned();
                let f_type_str = function_table
                    .get("f_type")
                    .with_context(|| "Function type should be present")?
                    .as_str()
                    .with_context(|| "Function type should be a string")?;
                // Permanent upgrade migration: the ExponentialMovingAvg Function type was
                // removed in 4.4.0 in favor of the EMA Custom Sensor. Upgrades may skip
                // several releases, so unlike downgrade shims this conversion never expires.
                // `log_converted_function_warnings` reports it once at startup.
                let f_type = if f_type_str == REMOVED_EMA_FUNCTION_TYPE {
                    FunctionType::Identity
                } else {
                    FunctionType::from_str(f_type_str)
                        .with_context(|| "Function type should be a valid member")?
                };
                let duty_minimum: u8 = if let Some(duty_minimum_value) =
                    function_table.get("duty_minimum")
                {
                    let duty_minimum_raw: u8 = duty_minimum_value
                        .as_integer()
                        .with_context(|| "duty_minimum should be an integer")?
                        .try_into()
                        .ok()
                        .with_context(|| "duty_minimum should be an integer between 1 and 100")?;
                    duty_minimum_raw.clamp(1, 100)
                } else {
                    1
                };
                let mut duty_maximum: u8 = if let Some(duty_maximum_value) =
                    function_table.get("duty_maximum")
                {
                    let duty_maximum_raw: u8 = duty_maximum_value
                        .as_integer()
                        .with_context(|| "duty_maximum should be an integer")?
                        .try_into()
                        .ok()
                        .with_context(|| "duty_maximum should be an integer between 0 and 100")?;
                    duty_maximum_raw.clamp(0, 100)
                } else {
                    100
                };
                let step_size_min_decreasing: u8 = if let Some(step_size_min_decreasing_value) =
                    function_table.get("step_size_min_decreasing")
                {
                    let step_size_min_decreasing_raw: u8 = step_size_min_decreasing_value
                        .as_integer()
                        .with_context(|| "step_size_min_decreasing should be an integer")?
                        .try_into()
                        .ok()
                        .with_context(|| {
                            "step_size_min_decreasing should be an integer between 0 and 100"
                        })?;
                    step_size_min_decreasing_raw.clamp(0, 100)
                } else {
                    0
                };
                let mut step_size_max_decreasing: u8 = if let Some(step_size_max_decreasing_value) =
                    function_table.get("step_size_max_decreasing")
                {
                    let step_size_max_decreasing_raw: u8 = step_size_max_decreasing_value
                        .as_integer()
                        .with_context(|| "step_size_max_decreasing should be an integer")?
                        .try_into()
                        .ok()
                        .with_context(|| {
                            "step_size_max_decreasing should be an integer between 0 and 100"
                        })?;
                    step_size_max_decreasing_raw.clamp(0, 100)
                } else {
                    0
                };
                // sanity checks for user input values:
                if duty_minimum >= duty_maximum && duty_maximum != 0 {
                    // if not fixed step size, set reasonable default
                    duty_maximum = duty_minimum;
                }
                if step_size_min_decreasing >= step_size_max_decreasing
                    && step_size_max_decreasing != 0
                {
                    // if not fixed step size, set reasonable default
                    step_size_max_decreasing = step_size_min_decreasing;
                }
                let response_delay = if let Some(delay_value) = function_table.get("response_delay")
                {
                    let delay: u8 = delay_value
                        .as_integer()
                        .with_context(|| "response_delay should be an integer")?
                        .try_into()
                        .ok()
                        .with_context(|| "response_delay must be a value between 0-255")?;
                    Some(delay)
                } else {
                    None
                };
                let deviance = if let Some(deviance_value) = function_table.get("deviance") {
                    let dev: f64 = deviance_value
                        .as_float()
                        .with_context(|| "deviance should be a valid float64 value")?;
                    Some(dev)
                } else {
                    None
                };
                let only_downward =
                    if let Some(downward_value) = function_table.get("only_downward") {
                        let downward: bool = downward_value
                            .as_bool()
                            .with_context(|| "only_downward should be a boolean value")?;
                        Some(downward)
                    } else {
                        None
                    };
                let threshold_hopping = if let Some(threshold_hopping_value) =
                    function_table.get("threshold_hopping")
                {
                    let hop: bool = threshold_hopping_value
                        .as_bool()
                        .with_context(|| "threshold_hopping should be a boolean value")?;
                    hop
                } else {
                    true
                };
                let bypass_min_at_extremes =
                    if let Some(bypass_value) = function_table.get("bypass_min_at_extremes") {
                        bypass_value
                            .as_bool()
                            .with_context(|| "bypass_min_at_extremes should be a boolean value")?
                    } else {
                        false
                    };
                let kind = match f_type {
                    FunctionType::Identity => FunctionKind::Identity,
                    FunctionType::Standard => FunctionKind::Standard {
                        deviance,
                        only_downward,
                        response_delay,
                    },
                };
                let function = Function {
                    uid,
                    name,
                    step_size_min: duty_minimum,
                    step_size_max: duty_maximum,
                    step_size_min_decreasing,
                    step_size_max_decreasing,
                    threshold_hopping,
                    bypass_min_at_extremes,
                    kind,
                };
                functions.push(function);
            }
        }
        Ok(functions)
    }

    /// Sets the order of stored functions to that of the order of the given vector of functions.
    /// It uses the UID to match and reuses the existing stored functions.
    pub fn set_functions_order(&self, functions_ordered: &[Function]) -> Result<()> {
        let mut new_functions_array_item = Item::ArrayOfTables(ArrayOfTables::new());
        if let Some(functions_item) = self.document.borrow().get("functions") {
            let functions_array = functions_item
                .as_array_of_tables()
                .with_context(|| "Functions should be an array of tables")?;
            if functions_ordered.len() != functions_array.len() {
                return Err(CCError::UserError {
                    msg: "The number of stored functions and requested functions to order \
                    are not equal. Make sure all functions have been created/deleted"
                        .to_string(),
                }
                .into());
            }
            let new_functions_array = new_functions_array_item.as_array_of_tables_mut().unwrap();
            for function in functions_ordered {
                new_functions_array.push(Self::find_function_in_array(
                    &function.uid,
                    functions_array,
                )?);
            }
        } else {
            return Err(anyhow!(
                "There are no stored functions in the config to order."
            ));
        }
        self.document.borrow_mut()["functions"] = new_functions_array_item;
        Ok(())
    }

    /// Sets the given new Function
    pub fn set_function(&self, function: Function) -> Result<()> {
        let mut doc = self.document.borrow_mut();
        let functions_array = doc["functions"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        let function_already_exists = functions_array
            .iter()
            .any(|f| f.get("uid").unwrap().as_str().unwrap_or_default() == function.uid);
        if function_already_exists {
            return Err(CCError::UserError {
                msg: "Function already exists. Use the update operation to update it.".to_string(),
            }
            .into());
        }
        functions_array.push(Self::create_function_table_from(function));
        Ok(())
    }

    pub fn update_function(&self, function: Function) -> Result<()> {
        let mut doc = self.document.borrow_mut();
        let functions_array = doc["functions"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        let found_function = functions_array
            .iter_mut()
            .find(|f| f.get("uid").unwrap().as_str().unwrap_or_default() == function.uid);
        match found_function {
            None => Err(CCError::NotFound {
                msg: format!("Function to update not found: {}", function.uid),
            }
            .into()),
            Some(function_table) => {
                Self::add_function_properties_to_function_table(function, function_table);
                Ok(())
            }
        }
    }

    pub fn delete_function(&self, function_uid: &UID) -> Result<()> {
        let mut doc = self.document.borrow_mut();
        let functions_array = doc["functions"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        let index_to_delete = functions_array
            .iter()
            .position(|f| f.get("uid").unwrap().as_str().unwrap_or_default() == function_uid);
        match index_to_delete {
            None => Err(CCError::NotFound {
                msg: format!("Function to delete not found: {function_uid}"),
            }
            .into()),
            Some(position) => {
                functions_array.remove(position);
                Ok(())
            }
        }
    }

    fn find_function_in_array(
        function_uid: &UID,
        functions_array: &ArrayOfTables,
    ) -> Result<Table> {
        for function_table in functions_array {
            if function_table
                .get("uid")
                .with_context(|| "Function UID should be present")?
                .as_str()
                .with_context(|| "UID should be a string")?
                == function_uid
            {
                return Ok(function_table.clone());
            }
        }
        // Only the order request names UIDs here, so an unknown one is the client's mistake.
        Err(CCError::UserError {
            msg: format!("Could not find Function UID in existing functions array: {function_uid}"),
        }
        .into())
    }

    /// Consumes the Function and returns a new Function Table
    fn create_function_table_from(function: Function) -> Table {
        let mut new_function = Table::new();
        Self::add_function_properties_to_function_table(function, &mut new_function);
        new_function
    }

    fn add_function_properties_to_function_table(function: Function, function_table: &mut Table) {
        // Extract the variant-specific values before any field is moved out of `function`.
        let f_type = function.f_type();
        let response_delay = function.response_delay();
        let deviance = function.deviance();
        let only_downward = function.only_downward();
        function_table["uid"] = Item::Value(Value::String(Formatted::new(function.uid)));
        function_table["name"] = Item::Value(Value::String(Formatted::new(function.name)));
        function_table["f_type"] = Item::Value(Value::String(Formatted::new(f_type.to_string())));
        function_table["duty_minimum"] = Item::Value(Value::Integer(Formatted::new(i64::from(
            function.step_size_min,
        ))));
        function_table["duty_maximum"] = Item::Value(Value::Integer(Formatted::new(i64::from(
            function.step_size_max,
        ))));
        function_table["step_size_min_decreasing"] = Item::Value(Value::Integer(Formatted::new(
            i64::from(function.step_size_min_decreasing),
        )));
        function_table["step_size_max_decreasing"] = Item::Value(Value::Integer(Formatted::new(
            i64::from(function.step_size_max_decreasing),
        )));
        if let Some(response_delay) = response_delay {
            function_table["response_delay"] =
                Item::Value(Value::Integer(Formatted::new(i64::from(response_delay))));
        } else {
            function_table["response_delay"] = Item::None;
        }
        if let Some(deviance) = deviance {
            function_table["deviance"] = Item::Value(Value::Float(Formatted::new(deviance)));
        } else {
            function_table["deviance"] = Item::None;
        }
        if let Some(only_downward) = only_downward {
            function_table["only_downward"] =
                Item::Value(Value::Boolean(Formatted::new(only_downward)));
        } else {
            function_table["only_downward"] = Item::None;
        }
        // The removed EMA type leaves a stale sample_window key in tables converted to
        // Identity; clearing it on every write completes the migration.
        function_table["sample_window"] = Item::None;
        function_table["threshold_hopping"] =
            Item::Value(Value::Boolean(Formatted::new(function.threshold_hopping)));
        function_table["bypass_min_at_extremes"] = Item::Value(Value::Boolean(Formatted::new(
            function.bypass_min_at_extremes,
        )));
    }

    /*
     *
     * Custom Sensors
     *
     */

    pub fn get_custom_sensors(&self) -> Result<Vec<CustomSensor>> {
        let mut custom_sensors = Vec::new();
        if let Some(custom_sensors_item) = self.document.borrow().get("custom_sensors") {
            let c_sensors_array = custom_sensors_item
                .as_array_of_tables()
                .with_context(|| "custom_sensors should be an array of tables")?;
            for c_sensor_table in c_sensors_array {
                custom_sensors.push(Self::parse_custom_sensor(c_sensor_table)?);
            }
        }
        let mut ids = Vec::new();
        for custom_sensor in &custom_sensors {
            if ids.contains(&custom_sensor.id) {
                return Err(CCError::InternalError {
                    msg: "Custom Sensor IDs must be unique".to_string(),
                }
                .into());
            }
            ids.push(custom_sensor.id.clone());
        }
        Ok(custom_sensors)
    }

    /// Parses one persisted custom-sensor table, dispatching on the `cs_type` discriminator
    /// so only the active variant's fields are read. The single-source cardinality for
    /// `Offset`/`TimeAverage`/`ExponentialMovingAvg` is checked here because a hand-edited
    /// config could violate what the API boundary enforces for live requests.
    fn parse_custom_sensor(c_sensor_table: &Table) -> Result<CustomSensor> {
        let id = c_sensor_table
            .get("id")
            .with_context(|| "Sensor ID should be present")?
            .as_str()
            .with_context(|| "ID should be a string")?
            .to_owned();
        let cs_type_str = c_sensor_table
            .get("cs_type")
            .with_context(|| "Sensor type should be present")?
            .as_str()
            .with_context(|| "Sensor type should be a string")?;
        let metric = Self::parse_custom_sensor_metric(c_sensor_table)?;
        let kind = match CustomSensorType::from_str(cs_type_str)
            .with_context(|| "Sensor type should be a valid member")?
        {
            CustomSensorType::Mix => CustomSensorKind::Mix {
                mix_function: Self::parse_mix_function(c_sensor_table)?,
                sources: Self::parse_custom_sensor_sources(c_sensor_table, metric)?,
            },
            CustomSensorType::File => CustomSensorKind::File {
                file_path: Self::parse_custom_sensor_file_path(c_sensor_table)?,
            },
            CustomSensorType::Offset => CustomSensorKind::Offset {
                scale: Self::parse_custom_sensor_scale(c_sensor_table)?,
                offset: Self::parse_custom_sensor_offset(c_sensor_table, metric)?
                    .with_context(|| "Offset Custom Sensor must have an offset")?,
                sources: Self::parse_single_source(c_sensor_table, metric, "Offset")?,
            },
            CustomSensorType::TimeAverage => CustomSensorKind::TimeAverage {
                time_window_seconds: Self::parse_time_window_seconds(c_sensor_table)?
                    .with_context(|| "TimeAverage Custom Sensor must have time_window_seconds")?,
                sources: Self::parse_single_source(c_sensor_table, metric, "TimeAverage")?,
            },
            CustomSensorType::ExponentialMovingAvg => CustomSensorKind::ExponentialMovingAvg {
                time_window_seconds: Self::parse_time_window_seconds(c_sensor_table)?
                    .with_context(|| {
                        "ExponentialMovingAvg Custom Sensor must have time_window_seconds"
                    })?,
                sources: Self::parse_single_source(c_sensor_table, metric, "ExponentialMovingAvg")?,
            },
        };
        Ok(CustomSensor {
            id,
            metric,
            kind,
            children: vec![],
            parents: vec![],
        })
    }

    /// An absent `metric` is a temperature sensor, as every sensor was before the key existed.
    fn parse_custom_sensor_metric(c_sensor_table: &Table) -> Result<CustomSensorMetric> {
        let Some(metric_value) = c_sensor_table.get("metric") else {
            return Ok(CustomSensorMetric::Temp);
        };
        let metric_str = metric_value
            .as_str()
            .with_context(|| "metric should be a string")?;
        CustomSensorMetric::from_str(metric_str).with_context(|| "metric should be a valid member")
    }

    fn parse_mix_function(c_sensor_table: &Table) -> Result<CustomSensorMixFunctionType> {
        let mix_function_str = c_sensor_table
            .get("mix_function")
            .with_context(|| "mix_function should be present")?
            .as_str()
            .with_context(|| "mix_function should be a string")?;
        let mix_function = CustomSensorMixFunctionType::from_str(mix_function_str)
            .with_context(|| "mix_function should be a valid member")?;
        Ok(mix_function)
    }

    fn parse_custom_sensor_file_path(c_sensor_table: &Table) -> Result<PathBuf> {
        let file_path_str = c_sensor_table
            .get("file_path")
            .with_context(|| "File Custom Sensor must have a file_path")?
            .as_str()
            .with_context(|| "file_path should be a string")?;
        Ok(Path::new(file_path_str).to_path_buf())
    }

    /// Parses the `sources` array. Any length is accepted here; per-variant cardinality is
    /// applied by callers (`parse_single_source` for the single-source variants). Each source
    /// must sit under the key of the sensor's metric and no other.
    fn parse_custom_sensor_sources(
        c_sensor_table: &Table,
        metric: CustomSensorMetric,
    ) -> Result<Vec<SensorSource>> {
        let mut sources = Vec::new();
        let Some(sources_item) = c_sensor_table.get("sources") else {
            return Ok(sources);
        };
        let sources_array = sources_item
            .as_array_of_tables()
            .with_context(|| "custom_sensors.sources should be an array")?;
        for source_data_table in sources_array {
            let (device_uid, name) = Self::parse_custom_sensor_source(source_data_table, metric)?;
            let weight_raw: u8 = source_data_table
                .get("weight")
                .with_context(|| "weight should be present")?
                .as_integer()
                .with_context(|| "weight should be an integer")?
                .try_into()
                .ok()
                .with_context(|| "weight must be a value between 1-254")?;
            let weight = weight_raw.clamp(1, 254);
            sources.push(SensorSource {
                device_uid,
                name,
                weight,
            });
        }
        Ok(sources)
    }

    /// Reads one source's device uid and name from the key of the sensor's metric:
    /// `temp_source` for temperature, `channel_source` otherwise.
    fn parse_custom_sensor_source(
        source_table: &Table,
        metric: CustomSensorMetric,
    ) -> Result<(DeviceUID, String)> {
        let has_temp_source = source_table.contains_key("temp_source");
        let has_channel_source = source_table.contains_key("channel_source");
        if metric.is_temp() {
            if has_channel_source {
                return Err(CustomSensorError::ChannelSourceOnTemp.into());
            }
            let temp_source = Self::get_temp_source(source_table)?
                .with_context(|| "TempSource should always be present for Custom Sensor Sources")?;
            return Ok((temp_source.device_uid, temp_source.temp_name));
        }
        if has_temp_source {
            return Err(CustomSensorError::TempSourceOnChannelMetric { metric }.into());
        }
        let channel_source_table = source_table
            .get("channel_source")
            .with_context(|| "channel_source should be present for this Custom Sensor's Sources")?
            .as_inline_table()
            .with_context(|| "channel_source should be an inline table")?;
        let device_uid = channel_source_table
            .get("device_uid")
            .with_context(|| "channel_source must have device_uid and channel_name set")?
            .as_str()
            .with_context(|| "device_uid should be a String")?
            .to_string();
        let channel_name = channel_source_table
            .get("channel_name")
            .with_context(|| "channel_source must have device_uid and channel_name set")?
            .as_str()
            .with_context(|| "channel_name should be a String")?
            .to_string();
        Ok((device_uid, channel_name))
    }

    /// Parses `sources` and enforces exactly one element, for the variants derived from a
    /// single source.
    fn parse_single_source(
        c_sensor_table: &Table,
        metric: CustomSensorMetric,
        type_name: &str,
    ) -> Result<Vec<SensorSource>> {
        let sources = Self::parse_custom_sensor_sources(c_sensor_table, metric)?;
        if sources.len() != 1 {
            return Err(CCError::InternalError {
                msg: format!("{type_name} Custom Sensor must have exactly one source"),
            }
            .into());
        }
        Ok(sources)
    }

    /// Sets the given new Custom Sensor
    pub fn set_custom_sensor(&self, custom_sensor: CustomSensor) -> Result<()> {
        let mut doc = self.document.borrow_mut();
        let cs_array = doc["custom_sensors"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        let cs_already_exists = cs_array
            .iter()
            .any(|cs| cs.get("id").unwrap().as_str().unwrap_or_default() == custom_sensor.id);
        if cs_already_exists {
            return Err(CCError::UserError {
                msg: "Custom Sensor already exists. Use the update operation to update it."
                    .to_string(),
            }
            .into());
        }
        cs_array.push(Self::create_custom_sensor_table_from(custom_sensor));
        Ok(())
    }

    pub fn update_custom_sensor(&self, custom_sensor: CustomSensor) -> Result<()> {
        let mut doc = self.document.borrow_mut();
        let cs_array = doc["custom_sensors"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        let found_custom_sensor = cs_array
            .iter_mut()
            .find(|cs| cs.get("id").unwrap().as_str().unwrap_or_default() == custom_sensor.id);
        match found_custom_sensor {
            None => Err(CCError::NotFound {
                msg: format!("Custom Sensor to update not found: {}", custom_sensor.id),
            }
            .into()),
            Some(cs_table) => {
                Self::add_custom_sensor_properties_to_custom_sensor_table(custom_sensor, cs_table);
                Ok(())
            }
        }
    }

    pub fn delete_custom_sensor(&self, custom_sensor_id: &str) -> Result<()> {
        let mut doc = self.document.borrow_mut();
        let cs_array = doc["custom_sensors"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        let index_to_delete = cs_array
            .iter()
            .position(|cs| cs.get("id").unwrap().as_str().unwrap_or_default() == custom_sensor_id);
        match index_to_delete {
            None => Err(CCError::NotFound {
                msg: format!("Custom Sensor to delete not found: {custom_sensor_id}"),
            }
            .into()),
            Some(position) => {
                cs_array.remove(position);
                Ok(())
            }
        }
    }

    /// Consumes the `CustomSensor` and returns a new `CustomSensor` Table
    /// Parses the optional `offset` field from a custom-sensor table: a whole number, as
    /// daemons before the scale wrote it, or a decimal. Clamps to the metric's limit.
    fn parse_custom_sensor_offset(
        c_sensor_table: &Table,
        metric: CustomSensorMetric,
    ) -> Result<Option<f64>> {
        let Some(offset_value) = c_sensor_table.get("offset") else {
            return Ok(None);
        };
        let offset =
            Self::toml_number(offset_value).with_context(|| "offset should be a number")?;
        if offset.is_finite().not() {
            bail!("offset must be a finite number");
        }
        let limit = metric.offset_limit();
        Ok(Some(offset.clamp(-limit, limit)))
    }

    /// An absent `scale` is 1, as every Offset sensor was before the key existed.
    fn parse_custom_sensor_scale(c_sensor_table: &Table) -> Result<Scale> {
        let Some(scale_value) = c_sensor_table.get("scale") else {
            return Ok(Scale::default());
        };
        let scale = Self::toml_number(scale_value).with_context(|| "scale should be a number")?;
        Ok(Scale::try_from(scale)?)
    }

    /// A TOML float or integer as `f64`. Values this large are refused by their range checks.
    #[allow(clippy::cast_precision_loss)]
    fn toml_number(item: &Item) -> Option<f64> {
        item.as_float()
            .or_else(|| item.as_integer().map(|integer| integer as f64))
    }

    /// Parses the optional `time_window_seconds` field from a custom-sensor table. Clamps to the
    /// allowed `1..=300` range; the API layer rejects values outside that range so any clamping
    /// here is purely defensive against hand-edited configs.
    fn parse_time_window_seconds(c_sensor_table: &Table) -> Result<Option<u16>> {
        let Some(window_value) = c_sensor_table.get("time_window_seconds") else {
            return Ok(None);
        };
        let window_raw: u16 = window_value
            .as_integer()
            .with_context(|| "time_window_seconds should be an integer")?
            .try_into()
            .ok()
            .with_context(|| "time_window_seconds must be a value between 1 and 300")?;
        Ok(Some(window_raw.clamp(1, 300)))
    }

    fn create_custom_sensor_table_from(custom_sensor: CustomSensor) -> Table {
        let mut new_custom_sensor = Table::new();
        Self::add_custom_sensor_properties_to_custom_sensor_table(
            custom_sensor,
            &mut new_custom_sensor,
        );
        new_custom_sensor
    }

    /// Scrubs every variant-specific key so a variant change on update (e.g. a File sensor
    /// re-saved as Mix) cannot leave a stale field behind, then writes the metric. The
    /// active variant rewrites only the keys it owns.
    fn reset_custom_sensor_keys(cs_table: &mut Table, metric: CustomSensorMetric) {
        for key in [
            "metric",
            "mix_function",
            "sources",
            "file_path",
            "scale",
            "offset",
            "time_window_seconds",
        ] {
            cs_table.remove(key);
        }
        // Left out for temperature, so a sensor older daemons can run is written as before.
        if metric.is_temp().not() {
            cs_table["metric"] = Item::Value(Value::String(Formatted::new(metric.to_string())));
        }
    }

    fn add_custom_sensor_properties_to_custom_sensor_table(
        custom_sensor: CustomSensor,
        cs_table: &mut Table,
    ) {
        cs_table["id"] = Item::Value(Value::String(Formatted::new(custom_sensor.id)));
        let metric = custom_sensor.metric;
        Self::reset_custom_sensor_keys(cs_table, metric);
        match custom_sensor.kind {
            CustomSensorKind::Mix {
                mix_function,
                sources,
            } => {
                cs_table["cs_type"] = Item::Value(Value::String(Formatted::new("Mix".to_string())));
                cs_table["mix_function"] =
                    Item::Value(Value::String(Formatted::new(mix_function.to_string())));
                Self::write_custom_sensor_sources(cs_table, metric, &sources);
            }
            CustomSensorKind::File { file_path } => {
                cs_table["cs_type"] =
                    Item::Value(Value::String(Formatted::new("File".to_string())));
                cs_table["file_path"] = Item::Value(Value::String(Formatted::new(
                    file_path.to_string_lossy().to_string(),
                )));
            }
            CustomSensorKind::Offset {
                scale,
                offset,
                sources,
            } => {
                cs_table["cs_type"] =
                    Item::Value(Value::String(Formatted::new("Offset".to_string())));
                if scale.is_identity().not() {
                    cs_table["scale"] = Item::Value(Value::Float(Formatted::new(scale.get())));
                }
                cs_table["offset"] = Self::custom_sensor_offset_item(metric, scale, offset);
                Self::write_custom_sensor_sources(cs_table, metric, &sources);
            }
            CustomSensorKind::TimeAverage {
                time_window_seconds,
                sources,
            } => {
                cs_table["cs_type"] =
                    Item::Value(Value::String(Formatted::new("TimeAverage".to_string())));
                cs_table["time_window_seconds"] = Item::Value(Value::Integer(Formatted::new(
                    i64::from(time_window_seconds),
                )));
                Self::write_custom_sensor_sources(cs_table, metric, &sources);
            }
            CustomSensorKind::ExponentialMovingAvg {
                time_window_seconds,
                sources,
            } => {
                cs_table["cs_type"] = Item::Value(Value::String(Formatted::new(
                    "ExponentialMovingAvg".to_string(),
                )));
                cs_table["time_window_seconds"] = Item::Value(Value::Integer(Formatted::new(
                    i64::from(time_window_seconds),
                )));
                Self::write_custom_sensor_sources(cs_table, metric, &sources);
            }
        }
    }

    /// The stored `offset`: a decimal, or the whole number older daemons require.
    // DOWNGRADE-COMPAT(added 5.1.0, remove 5.3.0): 5.0.x reads `offset` as a whole number
    // from -100 to 100 and knows no `scale`. It gets one only where it computes the same
    // value. Any other sensor gets a decimal, which 5.0.x refuses to load instead of running
    // fan curves on an unscaled temperature. No shim covers the rest of what 5.0.x does not
    // know: it refuses the whole config for a `Sum` mix or a `channel_source` source, and
    // ignores `metric`, so it loads a `File` sensor of another metric as a temperature.
    #[allow(clippy::cast_possible_truncation)]
    fn custom_sensor_offset_item(metric: CustomSensorMetric, scale: Scale, offset: f64) -> Item {
        debug_assert!(offset.is_finite());
        let decimal = Item::Value(Value::Float(Formatted::new(offset)));
        if metric.is_temp().not() {
            return decimal;
        }
        if scale.is_identity().not() {
            return decimal;
        }
        if offset.fract() != 0. {
            return decimal;
        }
        if offset.abs() > 100. {
            return decimal;
        }
        Item::Value(Value::Integer(Formatted::new(offset as i64)))
    }

    fn write_custom_sensor_sources(
        cs_table: &mut Table,
        metric: CustomSensorMetric,
        sources: &[SensorSource],
    ) {
        let sources_array = cs_table["sources"]
            .or_insert(Item::ArrayOfTables(ArrayOfTables::new()))
            .as_array_of_tables_mut()
            .unwrap();
        sources_array.clear();
        for source in sources {
            let mut source_table = Table::new();
            let name = Item::Value(Value::String(Formatted::new(source.name.clone())));
            let device_uid = Item::Value(Value::String(Formatted::new(source.device_uid.clone())));
            if metric.is_temp() {
                source_table["temp_source"]["temp_name"] = name;
                source_table["temp_source"]["device_uid"] = device_uid;
            } else {
                source_table["channel_source"]["device_uid"] = device_uid;
                source_table["channel_source"]["channel_name"] = name;
            }
            source_table["weight"] =
                Item::Value(Value::Integer(Formatted::new(i64::from(source.weight))));
            sources_array.push(source_table);
        }
    }
}

/// Reads `trusted_proxies`, skipping non-string entries. An absent key means none.
fn read_trusted_proxies(settings: &Table) -> Result<Vec<String>> {
    let Some(value) = settings.get("trusted_proxies") else {
        return Ok(Vec::new());
    };
    let entries = value
        .as_array()
        .with_context(|| "trusted_proxies should be an array")?
        .iter()
        .filter_map(|entry| {
            let text = entry.as_str();
            if text.is_none() {
                error!("Ignoring a trusted_proxies entry, not a string: {entry}");
            }
            text
        });
    let trusted_proxies = trimmed_entries(entries);
    debug_assert_trimmed_entries(&trusted_proxies);
    Ok(trusted_proxies)
}

/// Entries trimmed, with blank ones dropped, as config.toml stores them.
fn trimmed_entries<'a>(entries: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    entries
        .into_iter()
        .map(str::trim)
        .filter(|entry| entry.is_empty().not())
        .map(str::to_string)
        .collect()
}

fn debug_assert_trimmed_entries(entries: &[String]) {
    for entry in entries {
        debug_assert!(entry.is_empty().not());
        debug_assert_eq!(entry.as_str(), entry.trim());
    }
}

/// Writes `trusted_proxies`, removing the key when there are none so no stale list remains.
fn write_trusted_proxies(base_settings: &mut Item, trusted_proxies: &[String]) {
    if trusted_proxies.is_empty() {
        if let Some(table) = base_settings.as_table_mut() {
            table.remove("trusted_proxies");
        }
        return;
    }
    debug_assert_trimmed_entries(trusted_proxies);
    let proxies: toml_edit::Array = trusted_proxies
        .iter()
        .map(|s| Value::String(Formatted::new(s.clone())))
        .collect();
    base_settings["trusted_proxies"] = Item::Value(Value::Array(proxies));
}

#[cfg(test)]
mod tests {
    use crate::api::CCError;
    use crate::cc_fs;
    use crate::config::{Config, POWER_PROFILE_MODES_KEY};
    use crate::config_health::{ConfigHealth, StoreFile};
    use crate::device::{Device, DeviceInfo, DeviceType};
    use crate::paths;
    use crate::setting::{
        CCDeviceSettings, Function, LcdCarouselSettings, LcdModeKind, LcdSettings,
        LightingSettings, Profile, Setting, SettingKind, TempSource,
    };
    use serial_test::serial;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::ops::Not;
    use std::rc::Rc;
    use toml_edit::{DocumentMut, Item};

    #[test]
    #[serial]
    fn save_config_file_bumps_generation() {
        // Goal: consumers cache config-derived views keyed on the generation,
        // so every save must move it.
        cc_fs::test_runtime(async {
            let config = Config::init_default_config().unwrap();
            let before = config.generation();
            config.save_config_file().await.unwrap();
            assert_eq!(config.generation(), before + 1);
        });
    }

    fn is_not_found(result: anyhow::Result<()>) -> bool {
        matches!(
            result.unwrap_err().downcast_ref::<CCError>(),
            Some(CCError::NotFound { .. })
        )
    }

    fn is_user_error(result: anyhow::Result<()>) -> bool {
        matches!(
            result.unwrap_err().downcast_ref::<CCError>(),
            Some(CCError::UserError { .. })
        )
    }

    #[test]
    #[serial]
    fn unknown_profiles_are_the_clients_mistake() {
        // Goal: a request naming a Profile that is not stored answers 404 or 400, not 500.
        // Method: update, delete and order unknown UIDs on the default config, which holds
        // only the default Profile, and check the variant the API maps to a status.
        let config = Config::init_default_config().unwrap();
        let unknown = Profile {
            uid: "unknown".to_string(),
            ..Profile::default()
        };
        assert!(is_not_found(config.update_profile(unknown.clone())));
        assert!(is_not_found(config.delete_profile(&unknown.uid)));
        assert!(is_user_error(config.set_profiles_order(&[])));
        assert!(is_user_error(config.set_profiles_order(&[unknown])));
        // The stored order itself still saves.
        assert!(config.set_profiles_order(&[Profile::default()]).is_ok());
        // Creating a UID that is already stored is the client's mistake too.
        let created = Profile {
            uid: "created".to_string(),
            ..Profile::default()
        };
        assert!(config.set_profile(created.clone()).is_ok());
        assert!(is_user_error(config.set_profile(created)));
    }

    #[test]
    #[serial]
    fn unknown_functions_are_the_clients_mistake() {
        // Goal: as for Profiles, a request naming a Function that is not stored answers 404
        // or 400. Method: the same calls on the default config, which holds only the default
        // Function.
        let config = Config::init_default_config().unwrap();
        let unknown = Function {
            uid: "unknown".to_string(),
            ..Function::default()
        };
        assert!(is_not_found(config.update_function(unknown.clone())));
        assert!(is_not_found(config.delete_function(&unknown.uid)));
        assert!(is_user_error(config.set_functions_order(&[])));
        assert!(is_user_error(config.set_functions_order(&[unknown])));
        assert!(config.set_functions_order(&[Function::default()]).is_ok());
        let created = Function {
            uid: "created".to_string(),
            ..Function::default()
        };
        assert!(config.set_function(created.clone()).is_ok());
        assert!(is_user_error(config.set_function(created)));
    }

    #[test]
    #[serial]
    fn device_name_resolves_only_listed_devices() {
        // Goal: the `devices` list is the name source for devices no longer
        // detected, so a listed UID resolves and an unknown UID stays None.
        let document = "[devices]\nuid1 = \"NZXT Kraken\"\n"
            .parse::<DocumentMut>()
            .unwrap();
        let config = Config {
            file: StoreFile::new(
                &crate::paths::config_dir().join("config.toml"),
                &ConfigHealth::default(),
            ),
            ui_file: StoreFile::new(
                &crate::paths::config_dir().join("config-ui.json"),
                &ConfigHealth::default(),
            ),
            document: RefCell::new(document),
            generation: Cell::new(0),
            health: Rc::default(),
        };
        assert_eq!(config.device_name("uid1"), Some("NZXT Kraken".to_string()));
        assert_eq!(config.device_name("unknown"), None);
    }

    #[test]
    fn device_list_writes_control_chars_as_toml_1_0_escapes() {
        // Goal: a saved config must still load in older daemons, whose toml_edit reads TOML 1.0
        // only. TOML 1.1 added the `\e` and `\xHH` escapes, so a control character in a
        // hardware-reported name must still be written as a 1.0 `\uXXXX` escape. Method: list a
        // device whose name holds ESC and DEL, check the written line, then parse it back.
        let name = "Fan\u{1b}[0m Hub\u{7f}";
        let info = DeviceInfo::default();
        let device = Device::new(
            name.to_string(),
            DeviceType::Hwmon,
            0,
            None,
            info,
            None,
            1.0,
        );
        let uid = device.uid.clone();
        let devices = Rc::new(HashMap::from([(
            uid.clone(),
            Rc::new(RefCell::new(device)),
        )]));
        let config = config_from("[devices]\n");

        config.create_device_list(&devices);

        let rendered = config.document.borrow().to_string();
        let line = rendered
            .lines()
            .find(|line| line.starts_with(uid.as_str()))
            .unwrap();
        assert!(line.contains(r"\u001B"));
        assert!(line.contains(r"\u007F"));
        assert!(line.contains(r"\e").not());
        assert!(line.contains(r"\x").not());
        let reparsed = rendered.parse::<DocumentMut>().unwrap();
        assert_eq!(reparsed["devices"][uid.as_str()].as_str(), Some(name));
    }

    #[test]
    fn poll_rate_or_default_reads_the_configured_rate() {
        // Goal: a readable poll rate is returned as configured. Method: a document that sets it.
        let config = config_from("[settings]\npoll_rate = 2.5\n");
        assert_eq!(config.poll_rate_or_default(), 2.5);
    }

    #[test]
    fn poll_rate_or_default_falls_back_when_settings_are_unreadable() {
        // Goal: unreadable settings fall back to the default rate instead of failing. Method: a
        // document whose poll rate has the wrong type.
        let config = config_from("[settings]\npoll_rate = \"fast\"\n");
        assert!(config.get_settings().is_err());
        assert_eq!(config.poll_rate_or_default(), 1.0);
    }

    const LEGACY_UID: &str = "8ef08515338cc1f7727415a1d6bc45e84d5a818e94bd2072ac34b9d8d87f4210";
    const CURRENT_UID: &str = "67ada747f6820bb2e4a9b5b639657e0971998a6f5ca5f50480ecf36b46c7ec29";
    const OTHER_UID: &str = "4350edabc2d968f414830277d0062764b9ad664d481e517c1fe47019b750ce7b";

    /// Goal: `per_thread_freq` survives a save and a load, is only written when on, and reads as
    /// off when absent. Method: save device settings with it on, read them back, then save them
    /// with it off, and read a document whose extensions never had it.
    #[test]
    fn per_thread_freq_is_written_only_when_on() {
        let config = config_from("");
        let mut settings = CCDeviceSettings {
            name: "CPU".to_string(),
            ..Default::default()
        };
        settings.extensions.per_thread_freq = true;

        config.set_cc_settings_for_device(CURRENT_UID, &settings);
        assert!(config
            .document
            .borrow()
            .to_string()
            .contains("per_thread_freq = true"));
        let read = config
            .get_cc_settings_for_device(CURRENT_UID)
            .unwrap()
            .unwrap();
        assert!(read.extensions.per_thread_freq);

        settings.extensions.per_thread_freq = false;
        config.set_cc_settings_for_device(CURRENT_UID, &settings);
        let document = config.document.borrow().to_string();
        assert!(document.contains("per_thread_freq").not());
        assert!(document.contains("extensions").not());

        let config = config_from(&format!(
            "[settings.{CURRENT_UID}]\nname = \"CPU\"\nextensions = {{ delay_millis = 20 }}\n"
        ));
        let read = config
            .get_cc_settings_for_device(CURRENT_UID)
            .unwrap()
            .unwrap();
        assert!(read.extensions.per_thread_freq.not());
        assert_eq!(read.extensions.delay_millis, 20);
    }

    fn config_from(document: &str) -> Config {
        Config {
            file: StoreFile::new(
                &crate::paths::config_dir().join("config.toml"),
                &ConfigHealth::default(),
            ),
            ui_file: StoreFile::new(
                &crate::paths::config_dir().join("config-ui.json"),
                &ConfigHealth::default(),
            ),
            document: RefCell::new(document.parse::<DocumentMut>().unwrap()),
            generation: Cell::new(0),
            health: Rc::default(),
        }
    }

    /// The LCD image dir is shared by every test in this sandbox, so each LCD migration
    /// test starts from an empty one instead of inheriting another test's copies.
    async fn reset_lcd_image_dir() {
        let _ = cc_fs::remove_dir_all(paths::lcd_image_dir()).await;
    }

    /// Goal: a hand-edited mapping table must load, and anything unusable in it must be skipped
    /// rather than break startup, since an unmapped system simply never switches Modes.
    /// Methodology: parse a table holding a good entry, a non-string, and an empty value.
    #[test]
    fn power_profile_modes_skip_unusable_entries() {
        let config = config_from(
            "[power_profile_modes]\n\
             performance = \"mode-a\"\n\
             balanced = \"\"\n\
             power-saver = 7\n",
        );

        let modes = config.get_power_profile_modes();

        assert_eq!(modes.get("performance").map(String::as_str), Some("mode-a"));
        assert_eq!(modes.get("balanced"), None, "Empty UID must be skipped");
        assert_eq!(modes.get("power-saver"), None, "Non-string must be skipped");
        assert_eq!(modes.len(), 1);
    }

    /// Goal: an absent table is the default and must read as no mapping.
    /// Methodology: read from a config that has never had the section.
    #[test]
    fn power_profile_modes_absent_table_is_empty() {
        let config = config_from("[settings]\napply_on_boot = true\n");

        assert!(config.get_power_profile_modes().is_empty());
    }

    /// Goal: a written mapping must read back identically, and clearing it must remove the
    /// section rather than leave a stale one behind.
    /// Methodology: write, read back, then write an empty map and confirm the key is gone.
    #[test]
    fn power_profile_modes_round_trip_and_clear() {
        let config = config_from("[settings]\n");
        let written = HashMap::from([
            ("balanced".to_string(), "mode-b".to_string()),
            ("performance".to_string(), "mode-p".to_string()),
        ]);

        config.set_power_profile_modes(&written);
        assert_eq!(config.get_power_profile_modes(), written);

        config.set_power_profile_modes(&HashMap::new());
        assert!(config.get_power_profile_modes().is_empty());
        assert!(
            config
                .document
                .borrow()
                .get(POWER_PROFILE_MODES_KEY)
                .is_none(),
            "Clearing must remove the table, not leave it empty"
        );
    }

    /// Goal: removing one profile from the mapping must not leave the old entry behind, since
    /// the table is rebuilt rather than merged.
    /// Methodology: write two profiles, then write only one.
    #[test]
    fn power_profile_modes_drop_removed_profiles() {
        let config = config_from("[settings]\n");
        config.set_power_profile_modes(&HashMap::from([
            ("balanced".to_string(), "mode-b".to_string()),
            ("performance".to_string(), "mode-p".to_string()),
        ]));

        config.set_power_profile_modes(&HashMap::from([(
            "balanced".to_string(),
            "mode-b".to_string(),
        )]));

        let modes = config.get_power_profile_modes();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes.get("performance"), None);
    }

    /// Mirrors the reporter's config: a per-device settings table, a Graph profile bound
    /// to the drive's temp, and a Mix custom sensor listing it as a source.
    fn migration_document() -> String {
        format!(
            "[settings.{LEGACY_UID}]\nname = \"SSD OS\"\ndisable = false\n\n\
             [settings.{OTHER_UID}]\nname = \"it8728\"\n\n\
             [[profiles]]\nuid = \"p1\"\n\
             temp_source = {{ temp_name = \"temp1\", device_uid = \"{LEGACY_UID}\" }}\n\n\
             [[profiles]]\nuid = \"p2\"\n\
             temp_source = {{ temp_name = \"temp1\", device_uid = \"{OTHER_UID}\" }}\n\n\
             [[custom_sensors]]\nid = \"sensor2\"\n\n\
             [[custom_sensors.sources]]\n\
             temp_source = {{ temp_name = \"temp1\", device_uid = \"{LEGACY_UID}\" }}\n\
             weight = 1\n"
        )
    }

    // Goal: the whole point of the migration. Settings keyed by the old path-derived UID,
    // plus every cross-entity temp_source reference, move to the wwid-derived UID in one
    // pass. Method: build the reporter's config shape and assert all three sites moved.
    #[test]
    fn migrate_device_uid_moves_settings_and_temp_sources() {
        let config = config_from(&migration_document());

        let rewrites = config.migrate_device_uid(LEGACY_UID, CURRENT_UID);

        let doc = config.document.borrow().to_string();
        assert_eq!(
            rewrites, 3,
            "settings table + profile + custom sensor source"
        );
        assert!(doc.contains(LEGACY_UID).not(), "no legacy UID may remain");
        assert!(doc.contains(&format!("[settings.{CURRENT_UID}]")));
        assert!(doc.contains("SSD OS"), "the settings payload must survive");
        assert_eq!(doc.matches(CURRENT_UID).count(), 3);
    }

    // Goal: a non-temperature custom sensor keeps its source across the migration. Its
    // source sits under `channel_source`, which the temp_source repoint does not see.
    #[test]
    fn migrate_device_uid_repoints_custom_sensor_channel_sources() {
        let document = format!(
            "[[custom_sensors]]\nid = \"sensor2\"\nmetric = \"RPM\"\n\n\
             [[custom_sensors.sources]]\n\
             channel_source = {{ device_uid = \"{LEGACY_UID}\", channel_name = \"fan1\" }}\n\
             weight = 1\n\n\
             [[custom_sensors.sources]]\n\
             channel_source = {{ device_uid = \"{OTHER_UID}\", channel_name = \"fan1\" }}\n\
             weight = 1\n"
        );
        let config = config_from(&document);

        let rewrites = config.migrate_device_uid(LEGACY_UID, CURRENT_UID);

        let doc = config.document.borrow().to_string();
        assert_eq!(rewrites, 1);
        assert!(doc.contains(LEGACY_UID).not());
        assert_eq!(doc.matches(CURRENT_UID).count(), 1);
        assert_eq!(doc.matches(OTHER_UID).count(), 1);
    }

    // Goal: an LCD on a DIFFERENT device showing the migrated drive's temp keeps working.
    // That reference does not move with the drive's own entry, so it needs its own repoint.
    #[test]
    fn migrate_device_uid_repoints_lcd_temp_source_on_another_device() {
        let document = format!(
            "[device-settings.{OTHER_UID}.lcd]\n\
             lcd.mode = \"temp\"\n\
             lcd.temp_source = {{ temp_name = \"temp1\", device_uid = \"{LEGACY_UID}\" }}\n"
        );
        let config = config_from(&document);

        let rewrites = config.migrate_device_uid(LEGACY_UID, CURRENT_UID);

        let doc = config.document.borrow().to_string();
        assert_eq!(rewrites, 1, "the LCD temp_source is the only reference");
        assert!(doc.contains(LEGACY_UID).not(), "no legacy UID may remain");
        assert!(doc.contains(CURRENT_UID));
        assert!(
            doc.contains(&format!("[device-settings.{OTHER_UID}.lcd]")),
            "the owning device's own entry must not move"
        );
    }

    // Goal: negative space. Migrating one drive must not retarget an unrelated screen.
    #[test]
    fn migrate_device_uid_leaves_unrelated_lcd_temp_source_alone() {
        let document = format!(
            "[device-settings.{OTHER_UID}.lcd]\n\
             lcd.temp_source = {{ temp_name = \"temp1\", device_uid = \"{OTHER_UID}\" }}\n"
        );
        let config = config_from(&document);

        let rewrites = config.migrate_device_uid(LEGACY_UID, CURRENT_UID);

        let doc = config.document.borrow().to_string();
        assert_eq!(rewrites, 0);
        assert!(doc.contains(CURRENT_UID).not());
    }

    // Goal: negative space. Other devices must be untouched, or a migration for one drive
    // would corrupt every other device's references.
    #[test]
    fn migrate_device_uid_leaves_other_devices_alone() {
        let config = config_from(&migration_document());

        config.migrate_device_uid(LEGACY_UID, CURRENT_UID);

        let doc = config.document.borrow().to_string();
        assert!(doc.contains(&format!("[settings.{OTHER_UID}]")));
        assert_eq!(doc.matches(OTHER_UID).count(), 2, "table key + its profile");
    }

    // Goal: never clobber real settings. If the user already has settings under the new
    // UID, merging would silently pick a winner, so the table entry is left alone.
    #[test]
    fn migrate_device_uid_does_not_clobber_an_existing_entry() {
        let document = format!(
            "[settings.{LEGACY_UID}]\nname = \"old\"\n\n\
             [settings.{CURRENT_UID}]\nname = \"already here\"\n"
        );
        let config = config_from(&document);

        let rewrites = config.migrate_device_uid(LEGACY_UID, CURRENT_UID);

        let doc = config.document.borrow().to_string();
        assert_eq!(rewrites, 0);
        assert!(doc.contains("already here"));
        assert!(
            doc.contains(LEGACY_UID),
            "the legacy entry is left for the user"
        );
    }

    // Goal: the migration re-runs on every boot until the config is saved, so a second
    // pass must be a no-op rather than double-applying or erroring.
    #[test]
    fn migrate_device_uid_is_idempotent() {
        let config = config_from(&migration_document());

        let first = config.migrate_device_uid(LEGACY_UID, CURRENT_UID);
        let second = config.migrate_device_uid(LEGACY_UID, CURRENT_UID);

        assert_eq!(first, 3);
        assert_eq!(second, 0);
    }

    // Goal: a config with none of the UID-keyed tables present (a fresh install) must not
    // panic when the migration runs during first-boot device detection.
    #[test]
    fn migrate_device_uid_on_empty_config_is_a_noop() {
        let config = config_from("[devices]\n");

        let rewrites = config.migrate_device_uid(LEGACY_UID, CURRENT_UID);

        assert_eq!(rewrites, 0);
    }

    /// Goal: the migration's whole point. Two channels sharing one legacy image file each
    /// end up with their own copy, and the config names the new files.
    #[test]
    #[serial]
    fn migrate_lcd_images_gives_each_channel_its_own_file() {
        cc_fs::test_runtime(async {
            reset_lcd_image_dir().await;
            let legacy = paths::config_dir().join("lcd_image.png");
            cc_fs::write(&legacy, b"shared-image".to_vec())
                .await
                .unwrap();
            let legacy = legacy.to_str().unwrap().to_string();
            let config = config_from(&format!(
                "[device-settings.dev1.lcd]\nlcd = {{ mode = \"image\", image_file_processed = \"{legacy}\" }}\n\
                 [device-settings.dev2.lcd]\nlcd = {{ mode = \"image\", image_file_processed = \"{legacy}\" }}\n"
            ));

            let moved = config.migrate_lcd_images_to_per_channel().await;

            assert_eq!(moved, 2, "both channels must move off the shared file");
            let document = config.document.borrow().to_string();
            assert!(
                document.contains(&legacy).not(),
                "no setting may still name the shared file"
            );
            assert!(document.contains("lcd_images/dev1-lcd.png"));
            assert!(document.contains("lcd_images/dev2-lcd.png"));
            for name in ["dev1-lcd.png", "dev2-lcd.png"] {
                let copied = paths::lcd_image_dir().join(name);
                assert_eq!(
                    cc_fs::read_image(&copied).await.unwrap(),
                    b"shared-image",
                    "each copy must carry the image the screen was showing"
                );
            }
        });
    }

    /// Goal: the migration re-runs on every boot until the config is saved, and must not
    /// overwrite an image the user has replaced since the first pass.
    #[test]
    #[serial]
    fn migrate_lcd_images_is_idempotent_and_keeps_a_newer_image() {
        cc_fs::test_runtime(async {
            reset_lcd_image_dir().await;
            let legacy = paths::config_dir().join("lcd_image.png");
            cc_fs::write(&legacy, b"shared-image".to_vec())
                .await
                .unwrap();
            let legacy_str = legacy.to_str().unwrap().to_string();
            let config = config_from(&format!(
                "[device-settings.dev1.lcd]\nlcd = {{ mode = \"image\", image_file_processed = \"{legacy_str}\" }}\n"
            ));

            assert_eq!(config.migrate_lcd_images_to_per_channel().await, 1);
            let migrated = paths::lcd_image_dir().join("dev1-lcd.png");
            cc_fs::write(&migrated, b"user-replaced-it".to_vec())
                .await
                .unwrap();

            assert_eq!(
                config.migrate_lcd_images_to_per_channel().await,
                0,
                "a second pass has nothing left pointing at the shared file"
            );
            assert_eq!(
                cc_fs::read_image(&migrated).await.unwrap(),
                b"user-replaced-it",
                "the newer image must survive"
            );
        });
    }

    /// Goal: negative space. Settings already on per-channel paths, and non-LCD settings,
    /// must be left completely alone.
    #[test]
    #[serial]
    fn migrate_lcd_images_leaves_current_settings_alone() {
        cc_fs::test_runtime(async {
            reset_lcd_image_dir().await;
            let current = paths::lcd_image_dir().join("dev1-lcd.png");
            let current = current.to_str().unwrap().to_string();
            let config = config_from(&format!(
                "[device-settings.dev1.lcd]\nlcd = {{ mode = \"image\", image_file_processed = \"{current}\" }}\n\
                 [device-settings.dev1.fan1]\nspeed_fixed = 50\n"
            ));
            let before = config.document.borrow().to_string();

            let moved = config.migrate_lcd_images_to_per_channel().await;

            assert_eq!(moved, 0);
            assert_eq!(config.document.borrow().to_string(), before);
        });
    }

    // Goal: trusted proxies read back as written, trimmed, with blank and non-string entries
    // dropped, and an absent key means none.
    #[test]
    fn trusted_proxies_are_read_from_settings() {
        let settings = config_from("[settings]\n").get_settings().unwrap();
        assert!(settings.trusted_proxies.is_empty());
        let document =
            "[settings]\ntrusted_proxies = [\" 127.0.0.1 \", \"\", 10, \"10.0.0.0/8\"]\n";
        let settings = config_from(document).get_settings().unwrap();
        assert_eq!(settings.trusted_proxies, ["127.0.0.1", "10.0.0.0/8"]);
    }

    // Goal: trusted proxies survive a write and read, and clearing them removes the key
    // rather than leaving the old list in the file.
    #[test]
    fn trusted_proxies_round_trip_and_clear() {
        let config = config_from("[settings]\n");
        let mut settings = config.get_settings().unwrap();
        settings.trusted_proxies = vec!["127.0.0.1".to_string(), "::1".to_string()];
        config.set_settings(&settings);
        assert_eq!(
            config.get_settings().unwrap().trusted_proxies,
            ["127.0.0.1", "::1"]
        );
        settings.trusted_proxies.clear();
        config.set_settings(&settings);
        assert!(config.get_settings().unwrap().trusted_proxies.is_empty());
        assert!(config.document.borrow()["settings"]
            .get("trusted_proxies")
            .is_none());
    }

    // Goal: the device listener is off unless the config turns it on, and an
    // explicit value is kept either way.
    #[test]
    fn device_listener_is_disabled_unless_set() {
        for (document, expected) in [
            ("[settings]\n", false),
            ("[settings]\ndevice_listener_enabled = true\n", true),
            ("[settings]\ndevice_listener_enabled = false\n", false),
        ] {
            let settings = config_from(document).get_settings().unwrap();
            assert_eq!(settings.device_listener_enabled, expected, "{document}");
        }
    }

    // Goal: debug logging is off unless the config turns it on, and a non-boolean
    // value is a config error rather than a silent default.
    #[test]
    fn debug_logging_is_disabled_unless_set() {
        for (document, expected) in [
            ("[settings]\n", false),
            ("[settings]\ndebug_logging = true\n", true),
            ("[settings]\ndebug_logging = false\n", false),
        ] {
            let settings = config_from(document).get_settings().unwrap();
            assert_eq!(settings.debug_logging, expected, "{document}");
        }
        let invalid = config_from("[settings]\ndebug_logging = \"yes\"\n");
        assert!(invalid.get_settings().is_err());
    }

    // Goal: the pre-logging read of `debug_logging` agrees with the full settings read,
    // and anything unreadable counts as off since no logger exists yet to report it.
    #[test]
    fn debug_logging_early_read_matches_full_read() {
        for (document, expected) in [
            ("[settings]\n", false),
            ("[settings]\ndebug_logging = true\n", true),
            ("[settings]\ndebug_logging = false\n", false),
        ] {
            assert_eq!(Config::debug_logging_from_str(document), expected);
            let settings = config_from(document).get_settings().unwrap();
            assert_eq!(settings.debug_logging, expected, "{document}");
        }
        for unreadable in [
            "",
            "debug_logging = true\n",
            "[settings]\ndebug_logging = \"yes\"\n",
            "[settings\ndebug_logging = true\n",
        ] {
            assert!(
                Config::debug_logging_from_str(unreadable).not(),
                "{unreadable:?}"
            );
        }
    }

    // Goal: a saved `debug_logging` is what both readers see afterwards, so the UI toggle
    // takes effect on the next start. Methodology: write via set_settings, then read back
    // through get_settings and the early reader on the serialized document.
    #[test]
    fn debug_logging_round_trips_through_set_settings() {
        for enabled in [true, false] {
            let config = config_from("[settings]\n");
            let mut settings = config.get_settings().unwrap();
            settings.debug_logging = enabled;
            config.set_settings(&settings);
            assert_eq!(config.get_settings().unwrap().debug_logging, enabled);
            let serialized = config.document.borrow().to_string();
            assert_eq!(Config::debug_logging_from_str(&serialized), enabled);
        }
    }

    // Goal: the startup delay accepts the full documented range and clamps
    // anything past it, so a hand-edited config cannot stall the daemon forever.
    #[test]
    fn startup_delay_clamps_to_max() {
        let max_written = i64::from(crate::setting::STARTUP_DELAY_SECONDS_MAX);
        let max_seconds = u64::from(crate::setting::STARTUP_DELAY_SECONDS_MAX);
        for (written, expected_seconds) in [
            (-5, 0),
            (0, 0),
            (60, 60),
            (max_written, max_seconds),
            (max_written + 1, max_seconds),
        ] {
            let document = format!("[settings]\nstartup_delay = {written}\n")
                .parse::<DocumentMut>()
                .unwrap();
            let config = Config {
                file: StoreFile::new(
                    &crate::paths::config_dir().join("config.toml"),
                    &ConfigHealth::default(),
                ),
                ui_file: StoreFile::new(
                    &crate::paths::config_dir().join("config-ui.json"),
                    &ConfigHealth::default(),
                ),
                document: RefCell::new(document),
                generation: Cell::new(0),
                health: Rc::default(),
            };
            let settings = config.get_settings().unwrap();
            assert_eq!(
                settings.startup_delay.as_secs(),
                expected_seconds,
                "startup_delay = {written}"
            );
        }
    }

    /// Goal: a config.toml without the default profile or function is valid, since the
    /// load adds them, and judging it saves nothing. Method: validate the default file
    /// with its profiles and functions cut out, then load it from disk and check both
    /// defaults are there.
    #[test]
    fn config_without_defaults_is_valid() {
        let mut document = String::from_utf8(super::DEFAULT_CONFIG_FILE_BYTES.to_vec())
            .unwrap()
            .parse::<DocumentMut>()
            .unwrap();
        document.remove("profiles");
        document.remove("functions");
        let trimmed = document.to_string();
        assert!(trimmed.contains("[[profiles]]").not());
        assert!(trimmed.contains("[[functions]]").not());
        Config::validate_str(&trimmed).unwrap();
        // A profile that cannot be read still fails.
        let unreadable = format!("{trimmed}\n[[profiles]]\nname = \"no uid\"\n");
        assert!(Config::validate_str(&unreadable).is_err());

        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            std::fs::write(&path, &trimmed).unwrap();
            let path_ui = tmp.path().join("config-ui.json");
            let config = Config::load_at(path, path_ui, Rc::default(), None)
                .await
                .unwrap();
            let profiles = config.get_current_profiles().unwrap();
            assert!(profiles
                .iter()
                .any(|p| p.uid == *crate::setting::DEFAULT_PROFILE_UID));
            let functions = config.get_current_functions().unwrap();
            assert!(functions
                .iter()
                .any(|f| f.uid == *crate::setting::DEFAULT_FUNCTION_UID));
        });
    }

    /// Goal: a hand-edited non-string `member_profile_uids` entry makes the file invalid, so
    /// the daemon enters safe mode instead of panicking. Method: append a Mix profile whose
    /// member list holds an integer, and a valid one, then validate each.
    #[test]
    fn validate_str_rejects_non_string_member_profile_uid() {
        let default_content = String::from_utf8(super::DEFAULT_CONFIG_FILE_BYTES.to_vec()).unwrap();
        let mix_profile = |members: &str| {
            format!(
                "{default_content}\n[[profiles]]\nuid = \"mix\"\nname = \"Mix\"\n\
                p_type = \"Mix\"\nmember_profile_uids = {members}\n"
            )
        };
        Config::validate_str(&mix_profile("[\"0\"]")).unwrap();
        assert!(Config::validate_str(&mix_profile("[1]")).is_err());
    }

    /// Goal: a Graph profile with an empty `speed_profile` makes the file invalid, as the
    /// REST API already refuses it, while a stale empty key on another profile type stays
    /// valid. Method: append a Graph and a Fixed profile with `speed_profile = []`, and a
    /// Graph profile with one point, then validate each.
    #[test]
    fn validate_str_rejects_empty_graph_speed_profile() {
        let default_content = String::from_utf8(super::DEFAULT_CONFIG_FILE_BYTES.to_vec()).unwrap();
        let profile = |p_type: &str, points: &str| {
            format!(
                "{default_content}\n[[profiles]]\nuid = \"p\"\nname = \"P\"\n\
                p_type = \"{p_type}\"\nspeed_profile = {points}\n"
            )
        };
        Config::validate_str(&profile("Graph", "[[20.0, 50]]")).unwrap();
        Config::validate_str(&profile("Fixed", "[]")).unwrap();
        assert!(Config::validate_str(&profile("Graph", "[]")).is_err());
    }

    /// Goal: config.toml edited by hand while the daemon runs is never overwritten by
    /// a save, though the daemon's own writes during the load, such as adding the
    /// default profile, are not mistaken for an edit. Method: load a file without a
    /// default profile, save a change, edit the file, then save another change.
    #[test]
    fn save_keeps_a_hand_edit_made_while_running() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let mut document = String::from_utf8(super::DEFAULT_CONFIG_FILE_BYTES.to_vec())
                .unwrap()
                .parse::<DocumentMut>()
                .unwrap();
            document.remove("profiles");
            std::fs::write(&path, document.to_string()).unwrap();
            let path_ui = tmp.path().join("config-ui.json");
            let config = Config::load_at(path.clone(), path_ui, Rc::default(), None)
                .await
                .unwrap();
            assert!(std::fs::read_to_string(&path)
                .unwrap()
                .contains("[[profiles]]"));

            let mut settings = config.get_settings().unwrap();
            settings.apply_on_boot = settings.apply_on_boot.not();
            config.set_settings(&settings);
            config.save_config_file().await.unwrap();

            let hand_edit = format!(
                "{}\n# edited by hand\n",
                std::fs::read_to_string(&path).unwrap()
            );
            std::fs::write(&path, &hand_edit).unwrap();
            settings.apply_on_boot = settings.apply_on_boot.not();
            config.set_settings(&settings);
            let generation = config.generation();
            let err = config.save_config_file().await.unwrap_err();
            assert!(crate::config_health::is_changed_on_disk(&err), "{err:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), hand_edit);
            // The change stays in memory, so the generation still moves.
            assert_eq!(config.generation(), generation + 1);
        });
    }

    /// Goal: a config.toml missing a top-level table never panics. Without `[settings]` it
    /// is invalid; without any other table it is valid, reads as empty there, and takes
    /// writes that survive a save. Method: cut each table out of the default file, and try
    /// a file with only `[settings]`; validate and load each, write to every table, save,
    /// load again and read the values back.
    #[test]
    fn config_without_top_level_tables_is_valid() {
        let default_content = String::from_utf8(super::DEFAULT_CONFIG_FILE_BYTES.to_vec()).unwrap();
        let mut contents = vec!["[settings]\n".to_string()];
        for table_name in ["devices", "legacy690", "device-settings"] {
            let mut document = default_content.parse::<DocumentMut>().unwrap();
            assert!(document.remove(table_name).is_some(), "{table_name}");
            contents.push(document.to_string());
        }
        let mut document = default_content.parse::<DocumentMut>().unwrap();
        assert!(document.remove("settings").is_some());
        assert!(Config::validate_str(&document.to_string()).is_err());
        let setting = Setting {
            channel_name: "fan1".to_string(),
            kind: SettingKind::SpeedFixed { speed_fixed: 42 },
        };
        let cc_settings = CCDeviceSettings {
            name: "CPU".to_string(),
            ..Default::default()
        };
        for content in contents {
            Config::validate_str(&content).unwrap();
            cc_fs::test_runtime(async {
                let tmp = tempfile::tempdir().unwrap();
                let path = tmp.path().join("config.toml");
                std::fs::write(&path, &content).unwrap();
                let path_ui = tmp.path().join("config-ui.json");
                let config = Config::load_at(path.clone(), path_ui.clone(), Rc::default(), None)
                    .await
                    .unwrap();
                config.clear_device_settings(CURRENT_UID);
                assert!(config.legacy690_ids().unwrap().is_empty());
                assert!(config.get_all_devices_settings().unwrap().is_empty());
                assert!(config.get_all_cc_devices_settings().unwrap().is_empty());
                assert!(config.get_device_settings(CURRENT_UID).unwrap().is_empty());
                assert!(config
                    .get_cc_settings_for_device(CURRENT_UID)
                    .unwrap()
                    .is_none());

                config.set_legacy690_id(CURRENT_UID, true);
                config.set_device_setting(CURRENT_UID, &setting);
                config.set_cc_settings_for_device(CURRENT_UID, &cc_settings);
                config.save_config_file().await.unwrap();

                let saved = std::fs::read_to_string(&path).unwrap();
                Config::validate_str(&saved).unwrap();
                let config = Config::load_at(path, path_ui, Rc::default(), None)
                    .await
                    .unwrap();
                assert!(config.legacy690_ids().unwrap()[CURRENT_UID]);
                assert_eq!(
                    config.get_all_devices_settings().unwrap()[CURRENT_UID],
                    vec![setting.clone()]
                );
                let cc_devices = config.get_all_cc_devices_settings().unwrap();
                assert_eq!(cc_devices[CURRENT_UID].name, "CPU");
                config.clear_device_settings(CURRENT_UID);
                assert!(config.get_device_settings(CURRENT_UID).unwrap().is_empty());
            });
        }
    }

    /// Goal: a config.toml that cannot be read or parsed is never overwritten. Method: load
    /// invalid UTF-8 and check the read fails; load junk text and check it comes back as it
    /// is and fails validation. Both files must be byte-identical afterwards.
    #[test]
    fn invalid_config_file_is_kept() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            std::fs::write(&path, [0xff, 0xfe, b'[']).unwrap();
            let read =
                crate::config_health::read_or_init(&path, super::DEFAULT_CONFIG_FILE_BYTES).await;
            assert!(read.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), [0xff, 0xfe, b'[']);

            std::fs::write(&path, "settings = = broken").unwrap();
            let contents =
                crate::config_health::read_or_init(&path, super::DEFAULT_CONFIG_FILE_BYTES)
                    .await
                    .unwrap();
            assert!(Config::validate_str(&contents).is_err());
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "settings = = broken"
            );
        });
    }

    /// Goal: an invalid config.toml is neither read nor replaced: the Config holds the
    /// default settings and refuses to save. Method: load a junk file with the health the
    /// startup check reports for it, read the settings, save, and compare the file bytes.
    #[test]
    fn invalid_config_file_loads_defaults_and_is_never_saved_over() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            std::fs::write(&path, "settings = = broken").unwrap();
            let health = Rc::new(crate::config_validate::check_health(tmp.path()).await);
            assert!(health.safe_mode());

            let config = Config::load_at(
                path.clone(),
                tmp.path().join("config-ui.json"),
                health,
                None,
            )
            .await
            .unwrap();

            assert!(config.get_settings().is_ok());
            assert!(config.get_profiles().await.is_ok());
            let err = config.save_config_file().await.unwrap_err();
            assert!(matches!(
                err.downcast_ref::<crate::api::CCError>(),
                Some(crate::api::CCError::ConfigFileInvalid { .. })
            ));
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "settings = = broken"
            );
        });
    }

    /// Goal: an invalid config-ui.json is reported with the typed error on load, refuses
    /// saves, and is never overwritten. Method: build a Config on a junk UI file with the
    /// health the startup check reports for it, then load, save and compare the bytes.
    #[test]
    fn invalid_ui_config_refuses_load_and_save_and_is_kept() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path_ui = tmp.path().join("config-ui.json");
            std::fs::write(&path_ui, "{ not json").unwrap();
            let health = crate::config_validate::check_health(tmp.path()).await;
            let config = Config {
                file: StoreFile::new(&tmp.path().join("config.toml"), &ConfigHealth::default()),
                ui_file: StoreFile::new(&path_ui, &health),
                document: RefCell::new(DocumentMut::new()),
                generation: Cell::new(0),
                health: Rc::new(health),
            };

            let results = [
                config.load_ui_config_file().await.map(|_| ()),
                config.save_ui_config_file("{}".to_string()).await,
            ];
            for result in results {
                let err = result.unwrap_err();
                assert!(matches!(
                    err.downcast_ref::<crate::api::CCError>(),
                    Some(crate::api::CCError::ConfigFileInvalid { .. })
                ));
            }
            assert_eq!(std::fs::read_to_string(&path_ui).unwrap(), "{ not json");
        });
    }

    /// Goal: a healthy Config still treats a missing UI file as an empty document and
    /// saves over it. Method: load with no file, save, load again.
    #[test]
    fn healthy_ui_config_loads_missing_as_empty_and_saves() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let config = Config {
                file: StoreFile::new(&tmp.path().join("config.toml"), &ConfigHealth::default()),
                ui_file: StoreFile::new(
                    &tmp.path().join("config-ui.json"),
                    &ConfigHealth::default(),
                ),
                document: RefCell::new(DocumentMut::new()),
                generation: Cell::new(0),
                health: Rc::default(),
            };
            assert_eq!(config.load_ui_config_file().await.unwrap(), "");
            config.save_ui_config_file("{}".to_string()).await.unwrap();
            assert_eq!(config.load_ui_config_file().await.unwrap(), "{}");
        });
    }

    /// Goal: a UI save never overwrites a config-ui.json changed on disk since startup,
    /// such as by a restore, and a client's read does not clear that. Method: load,
    /// save, replace the file, then save, read, and save again.
    #[test]
    fn ui_save_refused_after_disk_change_even_after_read() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path_ui = tmp.path().join("config-ui.json");
            std::fs::write(&path_ui, "{\"a\":1}").unwrap();
            let config = Config::load_at(
                tmp.path().join("config.toml"),
                path_ui.clone(),
                Rc::default(),
                None,
            )
            .await
            .unwrap();
            // Its own writes are tracked.
            config
                .save_ui_config_file("{\"a\":2}".to_string())
                .await
                .unwrap();
            config
                .save_ui_config_file("{\"a\":3}".to_string())
                .await
                .unwrap();

            std::fs::write(&path_ui, "{\"restored\":1}").unwrap();
            let changed = |err: anyhow::Error| crate::config_health::is_changed_on_disk(&err);
            let err = config
                .save_ui_config_file("{}".to_string())
                .await
                .unwrap_err();
            assert!(changed(err));
            assert_eq!(
                config.load_ui_config_file().await.unwrap(),
                "{\"restored\":1}"
            );
            let err = config
                .save_ui_config_file("{}".to_string())
                .await
                .unwrap_err();
            assert!(changed(err));
            assert_eq!(
                std::fs::read_to_string(&path_ui).unwrap(),
                "{\"restored\":1}"
            );
        });
    }

    /// Goal: a config-ui.json missing at startup is saved over, but one that appears
    /// later is kept. Method: load with no file, write one, save.
    #[test]
    fn ui_save_refused_when_missing_file_appears() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path_ui = tmp.path().join("config-ui.json");
            let config = Config::load_at(
                tmp.path().join("config.toml"),
                path_ui.clone(),
                Rc::default(),
                None,
            )
            .await
            .unwrap();
            std::fs::write(&path_ui, "{\"restored\":1}").unwrap();
            let err = config
                .save_ui_config_file("{}".to_string())
                .await
                .unwrap_err();
            assert!(crate::config_health::is_changed_on_disk(&err));

            std::fs::remove_file(&path_ui).unwrap();
            config.save_ui_config_file("{}".to_string()).await.unwrap();
            assert_eq!(std::fs::read_to_string(&path_ui).unwrap(), "{}");
        });
    }

    #[test]
    #[serial]
    fn verify_default_config() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let path_ui = tmp.path().join("config-ui.json");
            let config_content = Config::create_new_config_file(&path).await.unwrap();
            let document = config_content.parse::<DocumentMut>().unwrap();
            let config = Config {
                file: StoreFile::new(&path, &ConfigHealth::default()),
                ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
                document: RefCell::new(document),
                generation: Cell::new(0),
                health: Rc::default(),
            };

            // test parsing of default config data to make sure everything is readable:
            assert!(config.legacy690_ids().is_ok(), "Legacy 690 IDs");
            assert!(
                config.get_settings().is_ok(),
                "CoolerControl general settings"
            );
            assert!(
                config.get_settings().unwrap().device_listener_enabled.not(),
                "Device listener disabled by default"
            );
            assert!(
                config.get_settings().unwrap().debug_logging.not(),
                "Debug logging disabled by default"
            );
            assert!(
                config.get_all_devices_settings().is_ok(),
                "All device settings"
            );
            assert!(
                config.get_all_cc_devices_settings().is_ok(),
                "All CC device settings"
            );
            assert!(config.get_profiles().await.is_ok(), "Get Profiles");
            assert!(config.get_functions().await.is_ok(), "Get Functions");
            assert!(config.get_custom_sensors().is_ok(), "Get Custom sensors");
            assert!(
                config.get_all_lcd_shutdown_settings().is_ok(),
                "LCD shutdown settings"
            );
        });
    }

    // Each custom-sensor variant survives a write to the document and a read back, with the
    // discriminator and only that variant's fields persisted. Sensors come back in insertion
    // order, so the indices below match the set order above. Locks the on-disk dispatch in
    // get_custom_sensors and add_custom_sensor_properties_to_custom_sensor_table.
    #[test]
    fn custom_sensor_variants_toml_round_trip() {
        use crate::setting::{
            CustomSensor, CustomSensorKind, CustomSensorMetric, CustomSensorMixFunctionType, Scale,
            SensorSource,
        };
        use std::path::PathBuf;

        let source = || SensorSource {
            name: "Temp1".to_string(),
            device_uid: "dev-1".to_string(),
            weight: 1,
        };
        let make = |id: &str, kind: CustomSensorKind| CustomSensor {
            id: id.to_string(),
            metric: CustomSensorMetric::Temp,
            kind,
            children: vec![],
            parents: vec![],
        };
        let config = Config {
            file: StoreFile::new(
                &crate::paths::config_dir().join("cs-roundtrip.toml"),
                &ConfigHealth::default(),
            ),
            ui_file: StoreFile::new(
                &crate::paths::config_dir().join("cs-roundtrip-ui.json"),
                &ConfigHealth::default(),
            ),
            document: RefCell::new(DocumentMut::new()),
            generation: Cell::new(0),
            health: Rc::default(),
        };
        config
            .set_custom_sensor(make(
                "mix",
                CustomSensorKind::Mix {
                    mix_function: CustomSensorMixFunctionType::Avg,
                    sources: vec![source()],
                },
            ))
            .unwrap();
        config
            .set_custom_sensor(make(
                "file",
                CustomSensorKind::File {
                    file_path: PathBuf::from("/tmp/temp"),
                },
            ))
            .unwrap();
        config
            .set_custom_sensor(make(
                "offset",
                CustomSensorKind::Offset {
                    scale: Scale::default(),
                    offset: -7.,
                    sources: vec![source()],
                },
            ))
            .unwrap();
        config
            .set_custom_sensor(make(
                "tavg",
                CustomSensorKind::TimeAverage {
                    time_window_seconds: 30,
                    sources: vec![source()],
                },
            ))
            .unwrap();
        config
            .set_custom_sensor(make(
                "ema",
                CustomSensorKind::ExponentialMovingAvg {
                    time_window_seconds: 15,
                    sources: vec![source()],
                },
            ))
            .unwrap();

        let sensors = config.get_custom_sensors().unwrap();
        assert_eq!(sensors.len(), 5);
        assert!(matches!(
            &sensors[0].kind,
            CustomSensorKind::Mix { mix_function, .. } if *mix_function == CustomSensorMixFunctionType::Avg
        ));
        assert!(matches!(sensors[1].kind, CustomSensorKind::File { .. }));
        assert!(
            matches!(&sensors[2].kind, CustomSensorKind::Offset { offset, .. } if *offset == -7.)
        );
        assert!(matches!(
            &sensors[3].kind,
            CustomSensorKind::TimeAverage { time_window_seconds, .. } if *time_window_seconds == 30
        ));
        let CustomSensorKind::ExponentialMovingAvg {
            time_window_seconds,
            ..
        } = &sensors[4].kind
        else {
            panic!("expected ExponentialMovingAvg");
        };
        assert_eq!(*time_window_seconds, 15);
    }

    fn mix_of(
        metric: crate::setting::CustomSensorMetric,
        source_name: &str,
    ) -> crate::setting::CustomSensor {
        use crate::setting::{
            CustomSensor, CustomSensorKind, CustomSensorMixFunctionType, SensorSource,
        };

        CustomSensor {
            id: "mix".to_string(),
            metric,
            kind: CustomSensorKind::Mix {
                mix_function: CustomSensorMixFunctionType::Avg,
                sources: vec![SensorSource {
                    name: source_name.to_string(),
                    device_uid: "dev-1".to_string(),
                    weight: 1,
                }],
            },
            children: vec![],
            parents: vec![],
        }
    }

    // A temperature sensor is stored exactly as before the metric existed: no `metric` key
    // and its source under `temp_source`, so an older daemon reads the same file.
    #[test]
    fn custom_sensor_temperature_table_has_no_metric_key() {
        use crate::setting::CustomSensorMetric;

        let config = config_from("");
        config
            .set_custom_sensor(mix_of(CustomSensorMetric::Temp, "Temp1"))
            .unwrap();

        let doc = config.document.borrow().to_string();
        assert!(doc.contains("metric").not());
        assert!(doc.contains("channel_source").not());
        assert!(doc.contains(r#"temp_source = { temp_name = "Temp1", device_uid = "dev-1" }"#));
    }

    // Every other metric is stored with its `metric` key and its source under
    // `channel_source`, and reads back to the same sensor.
    #[test]
    fn custom_sensor_metric_toml_round_trip() {
        use crate::setting::CustomSensorMetric;

        for metric in [
            CustomSensorMetric::Duty,
            CustomSensorMetric::RPM,
            CustomSensorMetric::Freq,
            CustomSensorMetric::Watts,
        ] {
            let config = config_from("");
            config.set_custom_sensor(mix_of(metric, "fan1")).unwrap();

            let doc = config.document.borrow().to_string();
            assert!(doc.contains(&format!("metric = \"{metric}\"")));
            assert!(doc.contains("temp_source").not());
            assert!(
                doc.contains(r#"channel_source = { device_uid = "dev-1", channel_name = "fan1" }"#)
            );

            let sensors = config.get_custom_sensors().unwrap();
            assert_eq!(sensors.len(), 1);
            assert_eq!(sensors[0].metric, metric);
            assert_eq!(sensors[0].sources(), mix_of(metric, "fan1").sources());
        }
    }

    // The Sum function is stored by name and reads back as Sum.
    #[test]
    fn custom_sensor_sum_toml_round_trip() {
        use crate::setting::{CustomSensorKind, CustomSensorMetric, CustomSensorMixFunctionType};

        let mut sensor = mix_of(CustomSensorMetric::Temp, "Temp1");
        let CustomSensorKind::Mix { mix_function, .. } = &mut sensor.kind else {
            panic!("expected Mix");
        };
        *mix_function = CustomSensorMixFunctionType::Sum;
        let config = config_from("");
        config.set_custom_sensor(sensor).unwrap();

        assert!(config
            .document
            .borrow()
            .to_string()
            .contains("mix_function = \"Sum\""));
        let sensors = config.get_custom_sensors().unwrap();
        assert!(matches!(
            &sensors[0].kind,
            CustomSensorKind::Mix { mix_function, .. }
                if *mix_function == CustomSensorMixFunctionType::Sum
        ));
    }

    // A stored source must sit under the key of its sensor's metric. Either mismatch, and
    // an unknown metric, fail the load instead of reading a temp as a channel or back.
    #[test]
    fn custom_sensor_source_key_must_match_the_metric() {
        use crate::setting::{CustomSensorError, CustomSensorMetric};

        let temp_source = "temp_source = { temp_name = \"t\", device_uid = \"d\" }";
        let channel_source = "channel_source = { device_uid = \"d\", channel_name = \"c\" }";
        let document = |metric_line: &str, source_line: &str| {
            format!(
                "[[custom_sensors]]\nid = \"s\"\ncs_type = \"Mix\"\nmix_function = \"Avg\"\n\
                 {metric_line}\n[[custom_sensors.sources]]\n{source_line}\nweight = 1\n"
            )
        };

        let valid_temp = config_from(&document("", temp_source));
        assert!(valid_temp.get_custom_sensors().is_ok());
        let valid_channel = config_from(&document("metric = \"RPM\"", channel_source));
        assert!(valid_channel.get_custom_sensors().is_ok());

        let temp_with_channel = config_from(&document("", channel_source));
        assert_eq!(
            temp_with_channel
                .get_custom_sensors()
                .unwrap_err()
                .downcast_ref::<CustomSensorError>(),
            Some(&CustomSensorError::ChannelSourceOnTemp)
        );
        let rpm_with_temp = config_from(&document("metric = \"RPM\"", temp_source));
        assert_eq!(
            rpm_with_temp
                .get_custom_sensors()
                .unwrap_err()
                .downcast_ref::<CustomSensorError>(),
            Some(&CustomSensorError::TempSourceOnChannelMetric {
                metric: CustomSensorMetric::RPM
            })
        );
        let unknown_metric = config_from(&document("metric = \"Volts\"", channel_source));
        assert!(unknown_metric.get_custom_sensors().is_err());
    }

    fn scale_offset_of(
        metric: crate::setting::CustomSensorMetric,
        scale: f64,
        offset: f64,
    ) -> crate::setting::CustomSensor {
        use crate::setting::{CustomSensor, CustomSensorKind, Scale, SensorSource};

        CustomSensor {
            id: "scaled".to_string(),
            metric,
            kind: CustomSensorKind::Offset {
                scale: Scale::try_from(scale).unwrap(),
                offset,
                sources: vec![SensorSource {
                    name: "source".to_string(),
                    device_uid: "dev-1".to_string(),
                    weight: 1,
                }],
            },
            children: vec![],
            parents: vec![],
        }
    }

    fn stored_text(sensor: crate::setting::CustomSensor) -> String {
        let config = config_from("");
        config.set_custom_sensor(sensor).unwrap();
        config.document.borrow().to_string()
    }

    // The offset is stored as the whole number daemons before the scale require only when
    // they would compute the same value: a temperature sensor, scale 1, a whole offset
    // within their range. Then no `scale` key is stored either.
    #[test]
    fn custom_sensor_offset_is_whole_where_older_daemons_agree() {
        use crate::setting::CustomSensorMetric;

        for offset in [-100., -7., 0., 100.] {
            let text = stored_text(scale_offset_of(CustomSensorMetric::Temp, 1., offset));
            assert!(text.contains(&format!("offset = {offset:.0}\n")), "{text}");
            assert!(text.contains("scale =").not());
        }
    }

    // Every sensor an older daemon would compute differently stores a decimal offset,
    // which that daemon refuses to load: a scale, a fractional offset, or another metric.
    #[test]
    fn custom_sensor_offset_is_decimal_where_older_daemons_differ() {
        use crate::setting::CustomSensorMetric;

        let scaled = stored_text(scale_offset_of(CustomSensorMetric::Temp, 2., 5.));
        assert!(scaled.contains("offset = 5.0\n"), "{scaled}");
        assert!(scaled.contains("scale = 2.0\n"), "{scaled}");

        let fractional = stored_text(scale_offset_of(CustomSensorMetric::Temp, 1., 0.5));
        assert!(fractional.contains("offset = 0.5\n"), "{fractional}");
        assert!(fractional.contains("scale =").not());

        let channel = stored_text(scale_offset_of(CustomSensorMetric::RPM, 1., 5.));
        assert!(channel.contains("offset = 5.0\n"), "{channel}");

        let pressure = stored_text(scale_offset_of(CustomSensorMetric::RPM, 0.001, 0.));
        assert!(pressure.contains("scale = 0.001\n"), "{pressure}");
        assert!(pressure.contains("offset = 0.0\n"), "{pressure}");
    }

    // Both stored forms of the offset read back, the scale defaults to 1, and a stored
    // scale and decimal offset survive the round trip.
    #[test]
    fn custom_sensor_scale_and_offset_toml_round_trip() {
        use crate::setting::{CustomSensorKind, CustomSensorMetric};

        let read_back = |sensor: crate::setting::CustomSensor| {
            let config = config_from("");
            config.set_custom_sensor(sensor).unwrap();
            let sensors = config.get_custom_sensors().unwrap();
            let CustomSensorKind::Offset { scale, offset, .. } = sensors[0].kind.clone() else {
                panic!("expected Offset");
            };
            (scale.get(), offset)
        };

        let whole = read_back(scale_offset_of(CustomSensorMetric::Temp, 1., -7.));
        assert_eq!(whole, (1., -7.));
        let scaled = read_back(scale_offset_of(CustomSensorMetric::RPM, 0.001, 12.5));
        assert_eq!(scaled, (0.001, 12.5));
    }

    // Hand-edited values: an offset past the metric's limit is clamped to it, and a scale
    // that is no usable factor fails the load.
    #[test]
    fn custom_sensor_scale_and_offset_are_checked_on_load() {
        use crate::setting::CustomSensorKind;

        let document = |extra: &str| {
            format!(
                "[[custom_sensors]]\nid = \"s\"\ncs_type = \"Offset\"\n{extra}\n\
                 [[custom_sensors.sources]]\n\
                 temp_source = {{ temp_name = \"t\", device_uid = \"d\" }}\nweight = 1\n"
            )
        };

        let clamped = config_from(&document("offset = 250"))
            .get_custom_sensors()
            .unwrap();
        assert!(matches!(
            clamped[0].kind,
            CustomSensorKind::Offset { offset, .. } if offset == 100.
        ));
        for bad_scale in ["scale = 0.0", "scale = nan", "scale = 1e9", "scale = \"2\""] {
            let config = config_from(&document(&format!("offset = 1\n{bad_scale}")));
            assert!(config.get_custom_sensors().is_err(), "{bad_scale}");
        }
        let non_finite = config_from(&document("offset = inf"));
        assert!(non_finite.get_custom_sensors().is_err());
    }

    // A legacy persisted File row carries fields no longer part of the File variant
    // (mix_function, offset). get_custom_sensors must dispatch on cs_type and ignore those
    // dead siblings, so pre-refactor configs keep loading.
    #[test]
    fn custom_sensor_reads_legacy_toml_with_dead_fields() {
        use crate::setting::CustomSensorKind;

        let legacy = r#"
[[custom_sensors]]
id = "legacy-file"
cs_type = "File"
file_path = "/tmp/legacy"
mix_function = "Min"
offset = 5
"#;
        let config = Config {
            file: StoreFile::new(
                &crate::paths::config_dir().join("cs-legacy.toml"),
                &ConfigHealth::default(),
            ),
            ui_file: StoreFile::new(
                &crate::paths::config_dir().join("cs-legacy-ui.json"),
                &ConfigHealth::default(),
            ),
            document: RefCell::new(legacy.parse::<DocumentMut>().unwrap()),
            generation: Cell::new(0),
            health: Rc::default(),
        };
        let sensors = config.get_custom_sensors().unwrap();
        assert_eq!(sensors.len(), 1);
        assert!(matches!(sensors[0].kind, CustomSensorKind::File { .. }));
    }

    // Updating a sensor from File to Mix must scrub the File-only keys from the stored table,
    // so a later read sees a clean Mix row with no stale file_path.
    #[test]
    fn custom_sensor_variant_change_scrubs_stale_keys() {
        use crate::setting::{
            CustomSensor, CustomSensorKind, CustomSensorMetric, CustomSensorMixFunctionType,
            SensorSource,
        };
        use std::path::PathBuf;

        let config = Config {
            file: StoreFile::new(
                &crate::paths::config_dir().join("cs-change.toml"),
                &ConfigHealth::default(),
            ),
            ui_file: StoreFile::new(
                &crate::paths::config_dir().join("cs-change-ui.json"),
                &ConfigHealth::default(),
            ),
            document: RefCell::new(DocumentMut::new()),
            generation: Cell::new(0),
            health: Rc::default(),
        };
        config
            .set_custom_sensor(CustomSensor {
                id: "s1".to_string(),
                metric: CustomSensorMetric::Temp,
                kind: CustomSensorKind::File {
                    file_path: PathBuf::from("/tmp/x"),
                },
                children: vec![],
                parents: vec![],
            })
            .unwrap();
        config
            .update_custom_sensor(CustomSensor {
                id: "s1".to_string(),
                metric: CustomSensorMetric::Temp,
                kind: CustomSensorKind::Mix {
                    mix_function: CustomSensorMixFunctionType::Max,
                    sources: vec![SensorSource {
                        name: "T".to_string(),
                        device_uid: "d".to_string(),
                        weight: 1,
                    }],
                },
                children: vec![],
                parents: vec![],
            })
            .unwrap();

        let doc = config.document.borrow();
        let cs = doc["custom_sensors"]
            .as_array_of_tables()
            .unwrap()
            .iter()
            .next()
            .unwrap();
        assert_eq!(cs["cs_type"].as_str(), Some("Mix"));
        assert!(
            cs.get("file_path").is_none(),
            "stale file_path must be scrubbed on variant change"
        );
        drop(doc);

        let sensors = config.get_custom_sensors().unwrap();
        assert!(matches!(sensors[0].kind, CustomSensorKind::Mix { .. }));
    }

    #[test]
    #[serial]
    fn test_lcd_shutdown_setting_roundtrip() {
        cc_fs::test_runtime(async {
            use crate::setting::{LcdModeKind, LcdModeName, LcdSettings};

            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let path_ui = tmp.path().join("config-ui.json");
            let config_content = Config::create_new_config_file(&path).await.unwrap();
            let document = config_content.parse::<DocumentMut>().unwrap();
            let config = Config {
                file: StoreFile::new(&path, &ConfigHealth::default()),
                ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
                document: RefCell::new(document),
                generation: Cell::new(0),
                health: Rc::default(),
            };

            let device_uid = "test-device-uid";
            let channel_name = "lcd1";
            let lcd = LcdSettings {
                brightness: Some(50),
                orientation: Some(90),
                colors: Vec::new(),
                mode: LcdModeKind::Image {
                    image_file_processed: Some(
                        "/etc/coolercontrol/lcd_shutdown/test-device-uid-lcd1.png".to_string(),
                    ),
                },
            };

            // Initially empty
            let all = config.get_all_lcd_shutdown_settings().unwrap();
            assert!(all.is_empty(), "should start empty");

            // Set the shutdown setting
            config.set_lcd_shutdown_setting(device_uid, channel_name, &lcd);

            // 4.3.x hard-requires lcd.colors on load, so the no-op write must keep it present.
            // DOWNGRADE-COMPAT(added 5.0.0, remove 5.2.0): remove with the colors field.
            {
                let doc = config.document.borrow();
                let colors = doc["lcd-shutdown-settings"][device_uid][channel_name]["lcd"]
                    ["colors"]
                    .as_array()
                    .expect("colors key present");
                assert!(colors.is_empty());
            }

            // Get all settings and verify roundtrip
            let all = config.get_all_lcd_shutdown_settings().unwrap();
            assert_eq!(all.len(), 1);
            let (uid, ch, retrieved) = &all[0];
            assert_eq!(uid, device_uid);
            assert_eq!(ch, channel_name);
            assert_eq!(retrieved.mode_name(), LcdModeName::Image);
            assert_eq!(retrieved.brightness, Some(50));
            assert_eq!(retrieved.orientation, Some(90));
            assert_eq!(
                retrieved.image_file_processed().map(String::as_str),
                Some("/etc/coolercontrol/lcd_shutdown/test-device-uid-lcd1.png")
            );

            // Remove the setting
            config.remove_lcd_shutdown_setting(device_uid, channel_name);

            // Verify it's gone
            let all = config.get_all_lcd_shutdown_settings().unwrap();
            assert!(all.is_empty(), "should be empty after removal");
        });
    }

    #[test]
    #[serial]
    fn test_disabled_plugins_missing_key_returns_empty() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let path_ui = tmp.path().join("config-ui.json");
            let config_content = Config::create_new_config_file(&path).await.unwrap();
            let document = config_content.parse::<DocumentMut>().unwrap();
            let config = Config {
                file: StoreFile::new(&path, &ConfigHealth::default()),
                ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
                document: RefCell::new(document),
                generation: Cell::new(0),
                health: Rc::default(),
            };

            let result = config.get_disabled_plugins();
            assert!(
                result.is_empty(),
                "should return empty vec when key missing"
            );
        });
    }

    #[test]
    #[serial]
    fn test_disabled_plugins_roundtrip() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let path_ui = tmp.path().join("config-ui.json");
            let config_content = Config::create_new_config_file(&path).await.unwrap();
            let document = config_content.parse::<DocumentMut>().unwrap();
            let config = Config {
                file: StoreFile::new(&path, &ConfigHealth::default()),
                ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
                document: RefCell::new(document),
                generation: Cell::new(0),
                health: Rc::default(),
            };

            let ids = vec!["plugin-a".to_string(), "plugin-b".to_string()];
            config.set_disabled_plugins(&ids);
            let result = config.get_disabled_plugins();
            assert_eq!(result, ids);
        });
    }

    #[test]
    #[serial]
    fn test_default_profile_legacy_name_migration() {
        // Legacy installs persist `name = "Default Profile"` for UID "0".
        // get_profiles() must rewrite it to "Unmanaged" on load.
        cc_fs::test_runtime(async {
            use crate::setting::{Profile, DEFAULT_PROFILE_UID};

            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let path_ui = tmp.path().join("config-ui.json");
            let config_content = Config::create_new_config_file(&path).await.unwrap();
            let document = config_content.parse::<DocumentMut>().unwrap();
            let config = Config {
                file: StoreFile::new(&path, &ConfigHealth::default()),
                ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
                document: RefCell::new(document),
                generation: Cell::new(0),
                health: Rc::default(),
            };

            // Force the legacy name onto the shipped default profile.
            let legacy = Profile {
                name: "Default Profile".to_string(),
                ..Profile::default()
            };
            assert_eq!(legacy.uid, *DEFAULT_PROFILE_UID);
            config.update_profile(legacy).unwrap();

            let profiles = config.get_profiles().await.unwrap();
            let default_profile = profiles
                .iter()
                .find(|p| p.uid == *DEFAULT_PROFILE_UID)
                .expect("default profile should be present");
            assert_eq!(default_profile.name, "Unmanaged");
        });
    }

    #[test]
    #[serial]
    fn test_default_profile_unmanaged_name_idempotent() {
        // Running the migration on a config that already has "Unmanaged" must not
        // double-rewrite or otherwise mutate the name.
        cc_fs::test_runtime(async {
            use crate::setting::{Profile, DEFAULT_PROFILE_UID};

            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let path_ui = tmp.path().join("config-ui.json");
            let config_content = Config::create_new_config_file(&path).await.unwrap();
            let document = config_content.parse::<DocumentMut>().unwrap();
            let config = Config {
                file: StoreFile::new(&path, &ConfigHealth::default()),
                ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
                document: RefCell::new(document),
                generation: Cell::new(0),
                health: Rc::default(),
            };

            // Profile::default() now produces name = "Unmanaged"; the shipped
            // config already matches so no migration is needed.
            let already_renamed = Profile::default();
            assert_eq!(already_renamed.name, "Unmanaged");

            let profiles = config.get_profiles().await.unwrap();
            let default_profile = profiles
                .iter()
                .find(|p| p.uid == *DEFAULT_PROFILE_UID)
                .expect("default profile should be present");
            assert_eq!(default_profile.name, "Unmanaged");
        });
    }

    #[test]
    #[serial]
    fn test_default_profile_custom_name_preserved() {
        // If a user has somehow given UID "0" a custom name (e.g. by hand-editing
        // config.toml), the migration must leave that custom name untouched.
        cc_fs::test_runtime(async {
            use crate::setting::{Profile, DEFAULT_PROFILE_UID};

            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let path_ui = tmp.path().join("config-ui.json");
            let config_content = Config::create_new_config_file(&path).await.unwrap();
            let document = config_content.parse::<DocumentMut>().unwrap();
            let config = Config {
                file: StoreFile::new(&path, &ConfigHealth::default()),
                ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
                document: RefCell::new(document),
                generation: Cell::new(0),
                health: Rc::default(),
            };

            let custom = Profile {
                name: "My Custom Default".to_string(),
                ..Profile::default()
            };
            config.update_profile(custom).unwrap();

            let profiles = config.get_profiles().await.unwrap();
            let default_profile = profiles
                .iter()
                .find(|p| p.uid == *DEFAULT_PROFILE_UID)
                .expect("default profile should be present");
            assert_eq!(default_profile.name, "My Custom Default");
        });
    }

    #[test]
    #[serial]
    fn test_disabled_plugins_empty_list_removes_key() {
        cc_fs::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("config.toml");
            let path_ui = tmp.path().join("config-ui.json");
            let config_content = Config::create_new_config_file(&path).await.unwrap();
            let document = config_content.parse::<DocumentMut>().unwrap();
            let config = Config {
                file: StoreFile::new(&path, &ConfigHealth::default()),
                ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
                document: RefCell::new(document),
                generation: Cell::new(0),
                health: Rc::default(),
            };

            // Set then clear
            config.set_disabled_plugins(&["plugin-x".to_string()]);
            assert_eq!(config.get_disabled_plugins().len(), 1);

            config.set_disabled_plugins(&[]);
            assert!(
                config.get_disabled_plugins().is_empty(),
                "should be empty after setting empty list"
            );

            // Verify the key is actually removed from the document
            {
                let doc = config.document.borrow();
                assert!(
                    doc["settings"].get("disabled_plugins").is_none(),
                    "key should be removed from document"
                );
            }
        });
    }

    /// Builds a fresh in-memory `Config` backed by a real temp file path. Used by
    /// the Setting-kind round-trip tests to exercise the full TOML write/read path.
    // Each Function variant survives a write to the document and a read back, with `f_type` and
    // only that variant's fields persisted. Locks the on-disk dispatch in get_current_functions and
    // add_function_properties_to_function_table.
    #[test]
    fn function_variants_toml_round_trip() {
        use crate::setting::{Function, FunctionKind};

        let make = |uid: &str, kind: FunctionKind| Function {
            uid: uid.to_string(),
            name: uid.to_string(),
            kind,
            ..Default::default()
        };
        let config = Config {
            file: StoreFile::new(
                &crate::paths::config_dir().join("fn-roundtrip.toml"),
                &ConfigHealth::default(),
            ),
            ui_file: StoreFile::new(
                &crate::paths::config_dir().join("fn-roundtrip-ui.json"),
                &ConfigHealth::default(),
            ),
            document: RefCell::new(DocumentMut::new()),
            generation: Cell::new(0),
            health: Rc::default(),
        };
        config
            .set_function(make("identity", FunctionKind::Identity))
            .unwrap();
        config
            .set_function(make(
                "standard",
                FunctionKind::Standard {
                    deviance: Some(3.0),
                    only_downward: Some(true),
                    response_delay: Some(4),
                },
            ))
            .unwrap();

        let functions = config.get_current_functions().unwrap();
        assert_eq!(functions.len(), 2);
        assert!(matches!(functions[0].kind, FunctionKind::Identity));
        assert_eq!(
            functions[1].kind,
            FunctionKind::Standard {
                deviance: Some(3.0),
                only_downward: Some(true),
                response_delay: Some(4),
            }
        );
    }

    // A config written by a pre-4.4.0 daemon with the removed ExponentialMovingAvg Function type
    // must load as Identity (permanent upgrade migration), and re-saving the function must scrub
    // the stale sample_window key from the stored table.
    #[test]
    fn function_removed_ema_type_converts_to_identity() {
        use crate::setting::FunctionKind;
        use std::str::FromStr;

        let legacy_toml = r#"
[[functions]]
uid = "ema-fn"
name = "My EMA"
f_type = "ExponentialMovingAvg"
duty_minimum = 2
duty_maximum = 100
sample_window = 10
"#;
        let config = Config {
            file: StoreFile::new(
                &crate::paths::config_dir().join("fn-ema-convert.toml"),
                &ConfigHealth::default(),
            ),
            ui_file: StoreFile::new(
                &crate::paths::config_dir().join("fn-ema-convert-ui.json"),
                &ConfigHealth::default(),
            ),
            document: RefCell::new(DocumentMut::from_str(legacy_toml).unwrap()),
            generation: Cell::new(0),
            health: Rc::default(),
        };

        let functions = config.get_current_functions().unwrap();
        assert_eq!(functions.len(), 1);
        assert!(matches!(functions[0].kind, FunctionKind::Identity));
        assert_eq!(functions[0].name, "My EMA");
        // Shared fields survive the conversion.
        assert_eq!(functions[0].step_size_min, 2);

        // Re-saving the converted function persists Identity and scrubs the stale key.
        config.update_function(functions[0].clone()).unwrap();
        let document = config.document.borrow();
        let table = &document["functions"]
            .as_array_of_tables()
            .unwrap()
            .iter()
            .next()
            .unwrap();
        assert_eq!(
            table.get("f_type").and_then(|i| i.as_str()),
            Some("Identity")
        );
        assert!(table.get("sample_window").is_none());
    }

    // Updating a Standard function to Identity must scrub the Standard-only keys from the stored
    // table so they do not linger in the persisted config.
    #[test]
    fn function_toml_variant_change_scrubs_stale_keys() {
        use crate::setting::{Function, FunctionKind};
        use std::ops::Not;

        let config = Config {
            file: StoreFile::new(
                &crate::paths::config_dir().join("fn-scrub.toml"),
                &ConfigHealth::default(),
            ),
            ui_file: StoreFile::new(
                &crate::paths::config_dir().join("fn-scrub-ui.json"),
                &ConfigHealth::default(),
            ),
            document: RefCell::new(DocumentMut::new()),
            generation: Cell::new(0),
            health: Rc::default(),
        };
        config
            .set_function(Function {
                uid: "f1".to_string(),
                name: "f1".to_string(),
                kind: FunctionKind::Standard {
                    deviance: Some(3.0),
                    only_downward: Some(true),
                    response_delay: Some(4),
                },
                ..Default::default()
            })
            .unwrap();
        config
            .update_function(Function {
                uid: "f1".to_string(),
                name: "f1".to_string(),
                kind: FunctionKind::Identity,
                ..Default::default()
            })
            .unwrap();

        let functions = config.get_current_functions().unwrap();
        assert_eq!(functions.len(), 1);
        assert!(matches!(functions[0].kind, FunctionKind::Identity));

        let doc = config.document.borrow();
        let table = doc["functions"]
            .as_array_of_tables()
            .unwrap()
            .get(0)
            .unwrap();
        assert!(table.contains_key("deviance").not());
        assert!(table.contains_key("only_downward").not());
        assert!(table.contains_key("response_delay").not());
    }

    async fn make_test_config() -> (Config, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.toml");
        let path_ui = tmp.path().join("config-ui.json");
        let config_content = Config::create_new_config_file(&path).await.unwrap();
        let document = config_content.parse::<DocumentMut>().unwrap();
        let config = Config {
            file: StoreFile::new(&path, &ConfigHealth::default()),
            ui_file: StoreFile::new(&path_ui, &ConfigHealth::default()),
            document: RefCell::new(document),
            generation: Cell::new(0),
            health: Rc::default(),
        };
        (config, tmp)
    }

    /// Round-trips a `SpeedFixed` setting through the TOML writer and reader to
    /// confirm the new enum-shaped persistence preserves the variant exactly.
    #[test]
    #[serial]
    fn test_setting_round_trip_speed_fixed() {
        cc_fs::test_runtime(async {
            use crate::setting::{Setting, SettingKind};

            let (config, _dir) = make_test_config().await;
            let device_uid = "dev-speed";
            let original = Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::SpeedFixed { speed_fixed: 42 },
            };
            config.set_device_setting(device_uid, &original);

            let loaded = config.get_device_settings(device_uid).unwrap();
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0], original);
        });
    }

    /// Round-trips a `Profile` setting and confirms it does not get confused with
    /// a fixed-speed entry on read-back.
    #[test]
    #[serial]
    fn test_setting_round_trip_profile() {
        cc_fs::test_runtime(async {
            use crate::setting::{Setting, SettingKind};

            let (config, _dir) = make_test_config().await;
            let device_uid = "dev-profile";
            let original = Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::Profile {
                    profile_uid: "profile-uid-abc".to_string(),
                },
            };
            config.set_device_setting(device_uid, &original);

            let loaded = config.get_device_settings(device_uid).unwrap();
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0], original);
        });
    }

    /// Round-trips a `Lighting` setting through the TOML writer and reader to
    /// confirm the nested lighting table survives serialization.
    #[test]
    #[serial]
    fn test_setting_round_trip_lighting() {
        cc_fs::test_runtime(async {
            use crate::setting::{LightingSettings, Setting, SettingKind};

            let (config, _dir) = make_test_config().await;
            let device_uid = "dev-lighting";
            let original = Setting {
                channel_name: "ring".to_string(),
                kind: SettingKind::Lighting {
                    lighting: LightingSettings {
                        mode: "fixed".to_string(),
                        speed: Some("medium".to_string()),
                        backward: Some(true),
                        colors: vec![(10, 20, 30), (255, 0, 0)],
                    },
                },
            };
            config.set_device_setting(device_uid, &original);

            let loaded = config.get_device_settings(device_uid).unwrap();
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0], original);
        });
    }

    /// Round-trips an `Lcd` setting through the TOML writer and reader to confirm
    /// the nested LCD table survives serialization.
    #[test]
    #[serial]
    fn test_setting_round_trip_lcd() {
        cc_fs::test_runtime(async {
            use crate::setting::{LcdModeKind, LcdSettings, Setting, SettingKind};

            let (config, _dir) = make_test_config().await;
            let device_uid = "dev-lcd";
            let original = Setting {
                channel_name: "lcd1".to_string(),
                kind: SettingKind::Lcd {
                    lcd: LcdSettings {
                        brightness: Some(80),
                        orientation: Some(180),
                        colors: Vec::new(),
                        mode: LcdModeKind::Image {
                            image_file_processed: Some("/tmp/img.png".to_string()),
                        },
                    },
                },
            };
            config.set_device_setting(device_uid, &original);

            let loaded = config.get_device_settings(device_uid).unwrap();
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0], original);
        });
    }

    /// Confirms that applying `Reset { reset_to_default: true }` to a previously
    /// persisted channel removes the channel entry from the TOML, matching the
    /// pre-refactor "reset wipes the channel" semantics.
    #[test]
    #[serial]
    fn test_setting_reset_true_removes_channel() {
        cc_fs::test_runtime(async {
            use crate::setting::{Setting, SettingKind};

            let (config, _dir) = make_test_config().await;
            let device_uid = "dev-reset";
            let written = Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::SpeedFixed { speed_fixed: 50 },
            };
            config.set_device_setting(device_uid, &written);
            assert_eq!(config.get_device_settings(device_uid).unwrap().len(), 1);

            config.set_device_setting(
                device_uid,
                &Setting {
                    channel_name: "fan1".to_string(),
                    kind: SettingKind::Reset {
                        reset_to_default: true,
                    },
                },
            );
            assert!(
                config.get_device_settings(device_uid).unwrap().is_empty(),
                "Reset {{ true }} should drop the channel from device-settings"
            );
        });
    }

    /// Confirms that `Reset { reset_to_default: false }` is a no-op and leaves
    /// the existing persisted entry intact.
    #[test]
    #[serial]
    fn test_setting_reset_false_is_noop() {
        cc_fs::test_runtime(async {
            use crate::setting::{Setting, SettingKind};

            let (config, _dir) = make_test_config().await;
            let device_uid = "dev-reset-noop";
            let written = Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::SpeedFixed { speed_fixed: 33 },
            };
            config.set_device_setting(device_uid, &written);

            config.set_device_setting(
                device_uid,
                &Setting {
                    channel_name: "fan1".to_string(),
                    kind: SettingKind::Reset {
                        reset_to_default: false,
                    },
                },
            );
            let loaded = config.get_device_settings(device_uid).unwrap();
            assert_eq!(loaded.len(), 1);
            assert_eq!(loaded[0], written);
        });
    }

    fn lcd_setting(channel_name: &str, brightness: u8, mode: LcdModeKind) -> Setting {
        Setting {
            channel_name: channel_name.to_string(),
            kind: SettingKind::Lcd {
                lcd: LcdSettings {
                    brightness: Some(brightness),
                    orientation: Some(0),
                    colors: Vec::new(),
                    mode,
                },
            },
        }
    }

    fn lcd_image_mode(path: &str) -> LcdModeKind {
        LcdModeKind::Image {
            image_file_processed: Some(path.to_string()),
        }
    }

    /// Goal: re-applying a saved setting of any kind must not count as a change, or every
    /// identical write (e.g. an external tool pushing the same LCD image) deactivates the Mode.
    /// Methodology: each kind is a change while unsaved, then not a change once saved, which
    /// also proves the saved form compares equal after the TOML round trip.
    #[test]
    #[serial]
    fn setting_change_detection_ignores_identical_settings() {
        cc_fs::test_runtime(async {
            let (config, _dir) = make_test_config().await;
            let device_uid = "dev-change";
            let lighting = LightingSettings {
                mode: "fixed".to_string(),
                speed: Some("medium".to_string()),
                backward: Some(true),
                colors: vec![(10, 20, 30)],
            };
            let temp_source = TempSource {
                temp_name: "temp1".to_string(),
                device_uid: "dev-temp".to_string(),
            };
            let carousel = LcdCarouselSettings {
                images_path: Some("/tmp/carousel".to_string()),
                interval: 10,
            };
            let settings = [
                Setting {
                    channel_name: "fan1".to_string(),
                    kind: SettingKind::SpeedFixed { speed_fixed: 42 },
                },
                Setting {
                    channel_name: "fan2".to_string(),
                    kind: SettingKind::Profile {
                        profile_uid: "profile-uid".to_string(),
                    },
                },
                Setting {
                    channel_name: "ring".to_string(),
                    kind: SettingKind::Lighting { lighting },
                },
                lcd_setting("lcd-liquid", 80, LcdModeKind::Liquid),
                lcd_setting("lcd-image", 80, lcd_image_mode("/tmp/img.png")),
                lcd_setting(
                    "lcd-temp",
                    80,
                    LcdModeKind::Temp {
                        temp_source: Some(temp_source),
                    },
                ),
                lcd_setting(
                    "lcd-carousel",
                    80,
                    LcdModeKind::Carousel {
                        carousel: Some(carousel),
                    },
                ),
            ];
            for setting in &settings {
                assert!(config.is_device_setting_changed(device_uid, setting));
                config.set_device_setting(device_uid, setting);
                assert!(
                    config.is_device_setting_changed(device_uid, setting).not(),
                    "Saved setting must compare equal: {setting:?}"
                );
            }
        });
    }

    /// Goal: any real difference from the saved setting is a change, including an LCD mode
    /// switch, brightness, image path, and the same setting on another channel or device.
    /// Methodology: save one LCD image setting, then compare variations of it.
    #[test]
    #[serial]
    fn setting_change_detection_sees_differences() {
        cc_fs::test_runtime(async {
            let (config, _dir) = make_test_config().await;
            let device_uid = "dev-change";
            let saved = lcd_setting("lcd", 80, lcd_image_mode("/tmp/img.png"));
            config.set_device_setting(device_uid, &saved);
            assert!(config.is_device_setting_changed(device_uid, &saved).not());

            let liquid = lcd_setting("lcd", 80, LcdModeKind::Liquid);
            let dimmer = lcd_setting("lcd", 50, lcd_image_mode("/tmp/img.png"));
            let other_image = lcd_setting("lcd", 80, lcd_image_mode("/tmp/img.gif"));
            let other_channel = lcd_setting("lcd2", 80, lcd_image_mode("/tmp/img.png"));
            assert!(config.is_device_setting_changed(device_uid, &liquid));
            assert!(config.is_device_setting_changed(device_uid, &dimmer));
            assert!(config.is_device_setting_changed(device_uid, &other_image));
            assert!(config.is_device_setting_changed(device_uid, &other_channel));
            assert!(config.is_device_setting_changed("dev-other", &saved));
        });
    }

    /// Goal: a reset only changes a channel that has a saved setting, since it removes the
    /// entry, and the `false` no-op marker never changes anything.
    /// Methodology: compare both reset variants before and after saving a setting.
    #[test]
    #[serial]
    fn setting_change_detection_for_resets() {
        cc_fs::test_runtime(async {
            let (config, _dir) = make_test_config().await;
            let device_uid = "dev-change";
            let reset = |reset_to_default| Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::Reset { reset_to_default },
            };
            assert!(config
                .is_device_setting_changed(device_uid, &reset(true))
                .not());
            assert!(config
                .is_device_setting_changed(device_uid, &reset(false))
                .not());

            let saved = Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::SpeedFixed { speed_fixed: 50 },
            };
            config.set_device_setting(device_uid, &saved);
            assert!(config.is_device_setting_changed(device_uid, &reset(true)));
            assert!(config
                .is_device_setting_changed(device_uid, &reset(false))
                .not());

            config.set_device_setting(device_uid, &reset(true));
            assert!(config
                .is_device_setting_changed(device_uid, &reset(true))
                .not());
        });
    }

    /// Confirms a hand-written legacy TOML payload (the historical flat shape)
    /// parses into the correct `SettingKind` variant via `get_device_settings`.
    /// This locks in backward compatibility for users with existing config files.
    #[test]
    #[serial]
    fn test_setting_legacy_toml_parses() {
        use crate::setting::SettingKind;
        use toml_edit::Table;

        cc_fs::test_runtime(async {
            let (config, _dir) = make_test_config().await;
            {
                let mut doc = config.document.borrow_mut();
                let mut device_table = Table::new();
                device_table["fan1"] = "{ speed_fixed = 30 }".parse::<Item>().unwrap();
                device_table["fan2"] = "{ profile_uid = \"prof-xyz\" }".parse::<Item>().unwrap();
                doc["device-settings"]["dev-legacy"] = Item::Table(device_table);
            }

            let loaded = config.get_device_settings("dev-legacy").unwrap();
            assert_eq!(loaded.len(), 2);
            // BTreeMap iteration order is alphabetical by channel name.
            assert_eq!(loaded[0].channel_name, "fan1");
            assert!(matches!(
                loaded[0].kind,
                SettingKind::SpeedFixed { speed_fixed: 30 }
            ));
            assert_eq!(loaded[1].channel_name, "fan2");
            match &loaded[1].kind {
                SettingKind::Profile { profile_uid } => assert_eq!(profile_uid, "prof-xyz"),
                other => panic!("expected Profile, got {other:?}"),
            }
        });
    }

    /// Confirms a malformed config row carrying multiple kind-discriminating
    /// fields resolves to the deliberate first-by-precedence variant
    /// (`SpeedFixed` -> `Profile` -> `Lighting` -> `Lcd`) rather than failing.
    #[test]
    #[serial]
    fn test_setting_multi_key_toml_precedence() {
        use crate::setting::SettingKind;
        use toml_edit::Table;

        cc_fs::test_runtime(async {
            let (config, _dir) = make_test_config().await;
            {
                let mut doc = config.document.borrow_mut();
                let mut device_table = Table::new();
                device_table["fan1"] = "{ speed_fixed = 22, profile_uid = \"prof-shadowed\" }"
                    .parse::<Item>()
                    .unwrap();
                doc["device-settings"]["dev-multi"] = Item::Table(device_table);
            }

            let loaded = config.get_device_settings("dev-multi").unwrap();
            assert_eq!(loaded.len(), 1);
            assert!(
                matches!(loaded[0].kind, SettingKind::SpeedFixed { speed_fixed: 22 }),
                "speed_fixed must win over profile_uid by declared precedence"
            );
        });
    }

    /// What a client sends and the API accepts must be what the daemon loads after a restart.
    /// The config file is written and read by hand, field by field, so the two can drift.
    // Random inputs differ per run, so these run in CI only, not in distro builds.
    #[cfg(feature = "gated-tests")]
    mod properties {
        use super::*;
        use crate::setting::{FunctionKind, ProfileKind, ProfileMixFunctionType};
        use proptest::prelude::*;

        /// Any number JSON can carry, plus the everyday temperature range.
        fn any_json_float() -> impl Strategy<Value = f64> {
            prop_oneof![
                -50.0..150.0_f64,
                prop::num::f64::NORMAL | prop::num::f64::SUBNORMAL | prop::num::f64::ZERO,
            ]
        }

        fn any_uid() -> impl Strategy<Value = String> {
            "[a-z0-9-]{1,12}"
        }

        /// Names of up to 12 characters fit the 50 character limit.
        fn any_name() -> impl Strategy<Value = String> {
            "\\PC{1,12}"
        }

        /// Mostly valid values, a few outside `valid` so the validators stay in the path.
        fn mostly(valid: std::ops::RangeInclusive<f64>) -> impl Strategy<Value = Option<f64>> {
            prop::option::of(prop_oneof![4 => valid, 1 => any_json_float()])
        }

        fn any_profile_kind() -> impl Strategy<Value = ProfileKind> {
            let mix_type = prop::sample::select(vec![
                ProfileMixFunctionType::Min,
                ProfileMixFunctionType::Max,
                ProfileMixFunctionType::Avg,
                ProfileMixFunctionType::Diff,
                ProfileMixFunctionType::Sum,
            ]);
            prop_oneof![
                Just(ProfileKind::Default),
                prop::option::weighted(0.9, 0..=105_u8)
                    .prop_map(|speed_fixed| ProfileKind::Fixed { speed_fixed }),
                (
                    // Duties around the valid 0 to 100, so few curves are refused.
                    prop::option::weighted(
                        0.9,
                        prop::collection::vec((any_json_float(), 0..=105_u8), 0..6)
                    ),
                    prop::option::weighted(0.9, (any_uid(), any_uid())),
                    mostly(0.0..=100.0),
                    mostly(0.0..=200.0),
                )
                    .prop_map(|(speed_profile, source, temp_min, temp_max)| {
                        ProfileKind::Graph {
                            speed_profile,
                            temp_source: source.map(|(temp_name, device_uid)| TempSource {
                                temp_name,
                                device_uid,
                            }),
                            temp_min,
                            temp_max,
                        }
                    }),
                (
                    prop::collection::vec(any_uid(), 0..4),
                    prop::option::of(mix_type)
                )
                    .prop_map(|(member_profile_uids, mix_function_type)| {
                        ProfileKind::Mix {
                            member_profile_uids,
                            mix_function_type,
                        }
                    }),
                (
                    prop::collection::vec(any_uid(), 0..4),
                    prop::option::weighted(
                        0.9,
                        prop::collection::vec((0..=105_u8, -105..=105_i8), 0..6)
                    ),
                )
                    .prop_map(|(member_profile_uids, offset_profile)| {
                        ProfileKind::Overlay {
                            member_profile_uids,
                            offset_profile,
                        }
                    }),
            ]
        }

        fn any_profile() -> impl Strategy<Value = Profile> {
            (any_uid(), any_name(), any_uid(), any_profile_kind()).prop_map(
                |(uid, name, function_uid, kind)| Profile {
                    uid,
                    name,
                    function_uid,
                    kind,
                },
            )
        }

        /// A minimum and maximum step size in the shape validation accepts: a maximum of 0
        /// means a fixed step of the minimum.
        fn step_pair(min_floor: u8) -> impl Strategy<Value = (u8, u8)> {
            (min_floor..=100_u8)
                .prop_flat_map(|min| (Just(min), prop_oneof![Just(0_u8), min..=100_u8]))
        }

        fn any_function() -> impl Strategy<Value = Function> {
            let kind = prop_oneof![
                Just(FunctionKind::Identity),
                (
                    prop::option::of(any_json_float()),
                    prop::option::of(any::<bool>()),
                    prop::option::of(any::<u8>()),
                )
                    .prop_map(|(deviance, only_downward, response_delay)| {
                        FunctionKind::Standard {
                            deviance,
                            only_downward,
                            response_delay,
                        }
                    }),
            ];
            (
                any_uid(),
                any_name(),
                (step_pair(1), step_pair(0)),
                (any::<bool>(), any::<bool>()),
                kind,
            )
                .prop_map(
                    |(uid, name, (up, down), (threshold_hopping, bypass_min_at_extremes), kind)| {
                        Function {
                            uid,
                            name,
                            step_size_min: up.0,
                            step_size_max: up.1,
                            step_size_min_decreasing: down.0,
                            step_size_max_decreasing: down.1,
                            threshold_hopping,
                            bypass_min_at_extremes,
                            kind,
                        }
                    },
                )
        }

        /// Writes through a config, then loads the rendered file, as a restart would.
        fn reloaded(write: impl FnOnce(&Config)) -> Config {
            let written = config_from("");
            write(&written);
            let rendered = written.document.borrow().to_string();
            config_from(&rendered)
        }

        proptest! {
            #![proptest_config(crate::property::config())]

            /// Goal: a Profile the API accepts loads back unchanged.
            #[test]
            fn accepted_profiles_reload_unchanged(profile in any_profile()) {
                prop_assume!(crate::api::profiles::validate_profile(&profile).is_ok());

                let config = reloaded(|config| config.set_profile(profile.clone()).unwrap());
                let loaded = config.get_current_profiles().unwrap();

                prop_assert_eq!(loaded.len(), 1);
                prop_assert_eq!(&loaded[0].uid, &profile.uid);
                prop_assert_eq!(&loaded[0].name, &profile.name);
                prop_assert_eq!(&loaded[0].function_uid, &profile.function_uid);
                prop_assert_eq!(&loaded[0].kind, &profile.kind);
            }

            /// Goal: a Function the API accepts loads back unchanged.
            #[test]
            fn accepted_functions_reload_unchanged(function in any_function()) {
                prop_assume!(crate::api::functions::validate_function(&function).is_ok());

                let config = reloaded(|config| config.set_function(function.clone()).unwrap());
                let loaded = config.get_current_functions().unwrap();

                prop_assert_eq!(loaded.len(), 1);
                prop_assert_eq!(&loaded[0].uid, &function.uid);
                prop_assert_eq!(&loaded[0].name, &function.name);
                prop_assert_eq!(
                    (loaded[0].step_size_min, loaded[0].step_size_max),
                    (function.step_size_min, function.step_size_max)
                );
                prop_assert_eq!(
                    (loaded[0].step_size_min_decreasing, loaded[0].step_size_max_decreasing),
                    (function.step_size_min_decreasing, function.step_size_max_decreasing)
                );
                prop_assert_eq!(loaded[0].threshold_hopping, function.threshold_hopping);
                prop_assert_eq!(loaded[0].bypass_min_at_extremes, function.bypass_min_at_extremes);
                prop_assert_eq!(&loaded[0].kind, &function.kind);
            }
        }
    }
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Device UID derivation.
//!
//! A Device UID keys all of a device's persisted settings, so altering this logic re-keys existing
//! configs.
//!
//! `create_uid_from` produces the UID as a sha256 hex hash of the `DeviceType` combined with a
//! caller-provided identifier:
//!
//!   - When the caller has a device-specific identifier (a hardware serial number or a stable sysfs
//!     path), it is passed as `device_id` and the hash is `DeviceType + device_id`. This is name-
//!     and order-independent, so the UID follows the same physical device across renames and
//!     reordering.
//!   - When no such identifier exists, the caller passes `None` and the hash falls back to
//!     `DeviceType + name + type_index`. This is a last resort: `type_index` is assigned in
//!     detection order, so the UID is not stable across hardware add/remove.
//!
//! The identifier priority (serial, then realpath, then name, etc.) is chosen by each repository,
//! since only it knows the hardware. This module owns how a chosen identifier becomes a UID.
//!
//! Including `DeviceType` in the hash means the same physical device seen through two subsystems
//! (for example the kernel hwmon driver and liquidctl) gets two distinct UIDs, matching how the
//! daemon models them as separate devices.
//!
//! A plugin chooses its own identifiers, so they are only unique within that plugin. The plugin's ID
//! is part of the identifier for its devices, rather than being added on a collision: a UID must not
//! depend on which other plugins are connected. The hash of a plugin device also carries
//! `PLUGIN_UID_SEPARATOR` after the `DeviceType`.
//!
//! Uniqueness is best-effort. We cannot always obtain a true per-device identifier, so two
//! indistinguishable devices (identical model, no serial, no distinct path) can derive the same
//! UID. `assign_unique` enforces uniqueness within a detection batch so that such a collision never
//! silently drops a device from a uid-keyed map.
//!
//! When a repository does move a device onto a better identifier, `uid_migration` moves its saved
//! settings along.

use std::collections::HashSet;
use std::ops::Not;
use std::path::Path;

use anyhow::Result;
use log::info;
use sha2::{Digest, Sha256};

use crate::cc_fs;
use crate::device::{Device, DeviceType, UID};

/// Never part of UTF-8 text, so no name or identifier a plugin sends can give it a legacy UID that
/// equals the current UID of a device, and with it that device's settings.
const PLUGIN_UID_SEPARATOR: u8 = 0xFF;

/// Startup migrates hwmon and plugin devices at the same time, and each rewrites whole files.
static STORE_REWRITE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Repoints every reference to `legacy` in a JSON store that has not been loaded yet, so no
/// reload is needed. A textual replacement is sound: a UID is 64 hex chars and cannot be a
/// substring of anything else in these files. A file that already names `current` is left
/// alone: merging would pick a winner.
pub async fn migrate_uid_in_file(path: &Path, legacy: &UID, current: &UID) -> Result<bool> {
    debug_assert_eq!(legacy.len(), 64);
    debug_assert_eq!(current.len(), 64);
    debug_assert_ne!(legacy, current);
    let _rewrite = STORE_REWRITE.lock().await;
    let Ok(contents) = cc_fs::read_txt(path).await else {
        return Ok(false);
    };
    if contents.contains(legacy.as_str()).not() {
        return Ok(false);
    }
    if contents.contains(current.as_str()) {
        return Ok(false);
    }
    let migrated = contents.replace(legacy.as_str(), current.as_str());
    debug_assert!(migrated.contains(legacy.as_str()).not());
    debug_assert!(migrated.contains(current.as_str()));
    cc_fs::write_atomic(path, migrated.into_bytes()).await?;
    Ok(true)
}

impl Device {
    /// See the module docs for how `device_id` and the `None` fallback are chosen.
    pub fn create_uid_from(
        name: &str,
        d_type: DeviceType,
        type_index: u8,
        device_id: Option<&String>,
    ) -> UID {
        let mut hasher = Sha256::new();
        hasher.update(d_type.to_string());
        if d_type == DeviceType::ServicePlugin {
            hasher.update([PLUGIN_UID_SEPARATOR]);
        }
        if let Some(d_id) = device_id {
            hasher.update(d_id);
        } else {
            hasher.update(name);
            hasher.update([type_index]);
        }
        crate::hashutil::to_lower_hex(&hasher.finalize())
    }

    /// The UID a plugin device had before the plugin's ID became part of it.
    pub fn legacy_plugin_uid(name: &str, type_index: u8, uid_info: Option<&str>) -> UID {
        let mut hasher = Sha256::new();
        hasher.update(DeviceType::ServicePlugin.to_string());
        if let Some(uid_info) = uid_info {
            hasher.update(uid_info);
        } else {
            hasher.update(name);
            hasher.update([type_index]);
        }
        crate::hashutil::to_lower_hex(&hasher.finalize())
    }

    /// `distinguishers` are fallbacks in descending strength, tried only on a collision; the last
    /// is salted with an ordinal, so it must be one the caller can always supply (a sysfs path).
    /// Order matters for stability, not just uniqueness: a hardware identifier follows the device
    /// while a sysfs path is reassigned every boot. Returns the identifier to store, and its UID.
    pub fn assign_unique(
        assigned: &mut HashSet<UID>,
        d_type: DeviceType,
        name: &str,
        identifier: &str,
        distinguishers: &[&str],
    ) -> (String, UID) {
        debug_assert!(
            distinguishers.is_empty().not(),
            "at least one distinguisher is required, since the last one is salted"
        );
        let natural = Self::create_uid_from(name, d_type, 0, Some(&identifier.to_owned()));
        if assigned.insert(natural.clone()) {
            return (identifier.to_owned(), natural);
        }
        // Shared or empty. Walk the rest strongest first; a blank carries no identity.
        for candidate in distinguishers {
            if candidate.is_empty() {
                continue;
            }
            let uid = Self::create_uid_from(name, d_type, 0, Some(&(*candidate).to_owned()));
            if assigned.insert(uid.clone()) {
                info!(
                    "Device '{name}' computed a UID already used by another device; \
                     assigned it a distinct UID from a weaker identifier instead"
                );
                return ((*candidate).to_owned(), uid);
            }
        }
        // All shared. Salt the weakest one. Bounded by the assigned count, each salt distinct.
        let base = distinguishers.last().copied().unwrap_or(identifier);
        let mut ordinal: u16 = 1;
        loop {
            let candidate = format!("{base}#{ordinal}");
            let uid = Self::create_uid_from(name, d_type, 0, Some(&candidate));
            if assigned.insert(uid.clone()) {
                info!(
                    "Device '{name}' shares every available identifier with another device; \
                     assigned it a synthesised UID that will not survive a hardware change"
                );
                return (candidate, uid);
            }
            ordinal += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_uid_from_matches_a_known_sha256_vector() {
        // UIDs key every persisted setting: a change in the hashing crate or its input would orphan
        // a user's whole config. Expected: sha256 of "Hwmon" + the device id, computed
        // independently.
        let device_id = "/sys/devices/platform/test/hwmon/hwmon0".to_owned();
        let uid = Device::create_uid_from("ignored", DeviceType::Hwmon, 0, Some(&device_id));
        assert_eq!(
            uid,
            "091c1c7e743cc5404f3476bfde4e489fab977a93127bb319bf9f68393bdb028a"
        );
    }

    #[test]
    fn create_uid_from_produces_64_char_lower_hex() {
        let uid = Device::create_uid_from("dev", DeviceType::Hwmon, 1, Some(&"serial".to_owned()));
        assert_eq!(uid.len(), 64);
        assert!(uid
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(
            uid,
            Device::create_uid_from("dev", DeviceType::Hwmon, 1, Some(&"serial".to_owned()))
        );
    }

    #[test]
    fn create_uid_from_some_ignores_name_and_type_index() {
        let a = Device::create_uid_from(
            "name-one",
            DeviceType::Hwmon,
            0,
            Some(&"same-id".to_owned()),
        );
        let b = Device::create_uid_from(
            "name-two",
            DeviceType::Hwmon,
            9,
            Some(&"same-id".to_owned()),
        );
        assert_eq!(a, b);
    }

    #[test]
    fn create_uid_from_none_varies_with_name_and_type_index() {
        let base = Device::create_uid_from("dev", DeviceType::Hwmon, 0, None);
        assert_ne!(
            base,
            Device::create_uid_from("other", DeviceType::Hwmon, 0, None)
        );
        assert_ne!(
            base,
            Device::create_uid_from("dev", DeviceType::Hwmon, 1, None)
        );
    }

    #[test]
    fn create_uid_from_empty_identifier_collides_across_names() {
        // DeviceType is the only input left: the collision `assign_unique` exists to catch.
        let a = Device::create_uid_from("device-a", DeviceType::Hwmon, 0, Some(&String::new()));
        let b = Device::create_uid_from("device-b", DeviceType::Hwmon, 3, Some(&String::new()));
        assert_eq!(a, b);
    }

    #[test]
    fn create_uid_from_device_type_distinguishes() {
        let hwmon = Device::create_uid_from("dev", DeviceType::Hwmon, 0, Some(&"id".to_owned()));
        let gpu = Device::create_uid_from("dev", DeviceType::GPU, 0, Some(&"id".to_owned()));
        assert_ne!(hwmon, gpu);
    }

    #[test]
    fn blank_hwmon_uid_matches_historical_constant() {
        // A lone serial-less hwmon device must keep this UID and its settings: sha256("Hwmon").
        assert_eq!(
            Device::create_uid_from("poweradjust3", DeviceType::Hwmon, 0, Some(&String::new())),
            "94c00dd53c8b0eb972b101a6a22c7d9e0f62270af245638a7b6cfda4be6d2c8e"
        );
    }

    #[test]
    fn single_device_keeps_its_identifier() {
        let mut assigned = HashSet::new();
        let (id, uid) = Device::assign_unique(
            &mut assigned,
            DeviceType::Hwmon,
            "dev",
            "serial-x",
            &["/path/x"],
        );
        assert_eq!(id, "serial-x");
        assert_eq!(
            uid,
            Device::create_uid_from("dev", DeviceType::Hwmon, 0, Some(&"serial-x".to_owned()))
        );
        assert_eq!(assigned.len(), 1);
    }

    #[test]
    fn lone_blank_identifier_keeps_natural_uid() {
        // The distinguisher is consulted only on collision, so a lone serial-less device keeps its
        // UID.
        let mut assigned = HashSet::new();
        let (id, uid) = Device::assign_unique(
            &mut assigned,
            DeviceType::Hwmon,
            "psu",
            "",
            &["/sys/devices/hwmon10"],
        );
        assert_eq!(id, "");
        assert_eq!(
            uid,
            Device::create_uid_from("psu", DeviceType::Hwmon, 0, Some(&String::new()))
        );
    }

    #[test]
    fn distinct_identifiers_keep_natural_uids() {
        let mut assigned = HashSet::new();
        let (id_a, uid_a) =
            Device::assign_unique(&mut assigned, DeviceType::Hwmon, "dev", "serial-a", &["/a"]);
        let (id_b, uid_b) =
            Device::assign_unique(&mut assigned, DeviceType::Hwmon, "dev", "serial-b", &["/b"]);

        assert_eq!(id_a, "serial-a");
        assert_eq!(id_b, "serial-b");
        assert_ne!(uid_a, uid_b);
        assert_eq!(
            uid_a,
            Device::create_uid_from("dev", DeviceType::Hwmon, 0, Some(&"serial-a".to_owned()))
        );
    }

    #[test]
    fn colliding_identifier_disambiguates_by_distinguisher() {
        // The incumbent keeps the natural UID, and with it its settings.
        let mut assigned = HashSet::new();
        let (id_a, uid_a) = Device::assign_unique(
            &mut assigned,
            DeviceType::Hwmon,
            "poweradjust3",
            "",
            &["/sys/hwmon2"],
        );
        let (id_b, uid_b) = Device::assign_unique(
            &mut assigned,
            DeviceType::Hwmon,
            "poweradjust3",
            "",
            &["/sys/hwmon3"],
        );

        assert_eq!(id_a, "");
        assert_eq!(
            uid_a,
            Device::create_uid_from("poweradjust3", DeviceType::Hwmon, 0, Some(&String::new()))
        );
        assert_eq!(id_b, "/sys/hwmon3");
        assert_ne!(uid_a, uid_b);
    }

    #[test]
    fn returned_identifier_reproduces_uid_regardless_of_type_index() {
        // `Device::new` feeds the returned identifier back through `create_uid_from` with the real
        // type_index.
        let mut assigned = HashSet::new();
        let (id_a, uid_a) =
            Device::assign_unique(&mut assigned, DeviceType::Hwmon, "dev", "shared", &["/a"]);
        let (id_b, uid_b) =
            Device::assign_unique(&mut assigned, DeviceType::Hwmon, "dev", "shared", &["/b"]);

        assert_eq!(id_a, "shared");
        assert_eq!(id_b, "/b");
        assert_eq!(
            uid_a,
            Device::create_uid_from("dev", DeviceType::Hwmon, 42, Some(&id_a))
        );
        assert_eq!(
            uid_b,
            Device::create_uid_from("dev", DeviceType::Hwmon, 7, Some(&id_b))
        );
        assert_ne!(uid_a, uid_b);
    }

    // A sysfs path is reassigned in probe order on the hardware that shares wwids, so a UID from it
    // would churn every boot.
    #[test]
    fn colliding_wwid_falls_back_to_serial_not_location() {
        let mut assigned = HashSet::new();
        let shared_wwid = "naa.5000c500a9068285";

        let (id_a, uid_a) = Device::assign_unique(
            &mut assigned,
            DeviceType::Hwmon,
            "ST2000LX001",
            shared_wwid,
            &[
                "WCC34KL1",
                "/sys/devices/pci0000:00/host6/target6:0:0/6:0:0:0",
            ],
        );
        let (id_b, uid_b) = Device::assign_unique(
            &mut assigned,
            DeviceType::Hwmon,
            "ST2000LX001",
            shared_wwid,
            &[
                "WCC34KL2",
                "/sys/devices/pci0000:00/host6/target6:0:1/6:0:1:0",
            ],
        );

        assert_eq!(id_a, shared_wwid, "the incumbent keeps the wwid");
        assert_eq!(
            id_b, "WCC34KL2",
            "the collider takes its serial, not its path"
        );
        assert_ne!(uid_a, uid_b);
        assert!(id_b.starts_with("/sys").not());
    }

    // A blank serial claimed as an identity would collapse every serial-less duplicate onto one
    // UID.
    #[test]
    fn blank_serial_rung_is_skipped_for_the_path() {
        let mut assigned = HashSet::new();
        let shared_wwid = "shared-wwid";

        let (id_a, _) = Device::assign_unique(
            &mut assigned,
            DeviceType::Hwmon,
            "drive",
            shared_wwid,
            &["", "/sys/a"],
        );
        let (id_b, uid_b) = Device::assign_unique(
            &mut assigned,
            DeviceType::Hwmon,
            "drive",
            shared_wwid,
            &["", "/sys/b"],
        );

        assert_eq!(id_a, shared_wwid);
        assert_eq!(id_b, "/sys/b", "a blank rung is skipped, not claimed");
        assert_eq!(
            uid_b,
            Device::create_uid_from("drive", DeviceType::Hwmon, 0, Some(&"/sys/b".to_owned()))
        );
    }

    // A bridge can report one canned identity for all its units.
    #[test]
    fn every_rung_shared_still_yields_distinct_uids() {
        let mut assigned = HashSet::new();
        let mut uids = Vec::new();
        for _ in 0..3 {
            let (_, uid) = Device::assign_unique(
                &mut assigned,
                DeviceType::Hwmon,
                "clone",
                "canned-wwid",
                &["canned-serial", "/sys/same"],
            );
            uids.push(uid);
        }

        let distinct: HashSet<&UID> = uids.iter().collect();
        assert_eq!(distinct.len(), uids.len());
    }

    #[test]
    fn indistinguishable_devices_salt_with_ordinal() {
        let mut assigned = HashSet::new();
        let (_, uid_a) = Device::assign_unique(&mut assigned, DeviceType::Hwmon, "dev", "", &[""]);
        let (_, uid_b) = Device::assign_unique(&mut assigned, DeviceType::Hwmon, "dev", "", &[""]);
        let (_, uid_c) = Device::assign_unique(&mut assigned, DeviceType::Hwmon, "dev", "", &[""]);

        assert_ne!(uid_a, uid_b);
        assert_ne!(uid_b, uid_c);
        assert_ne!(uid_a, uid_c);
        assert_eq!(assigned.len(), 3);
    }

    #[test]
    fn processing_order_determines_uid_keeper() {
        // Callers sort by a stable key (e.g. sysfs path) so the keeper is stable.
        let mut forward = HashSet::new();
        let kept_forward =
            Device::assign_unique(&mut forward, DeviceType::Hwmon, "dev", "", &["/a"]).0;
        let bumped_forward =
            Device::assign_unique(&mut forward, DeviceType::Hwmon, "dev", "", &["/b"]).0;
        assert_eq!(kept_forward, "");
        assert_eq!(bumped_forward, "/b");

        let mut reverse = HashSet::new();
        let kept_reverse =
            Device::assign_unique(&mut reverse, DeviceType::Hwmon, "dev", "", &["/b"]).0;
        let bumped_reverse =
            Device::assign_unique(&mut reverse, DeviceType::Hwmon, "dev", "", &["/a"]).0;
        assert_eq!(kept_reverse, "");
        assert_eq!(bumped_reverse, "/a");
    }

    #[test]
    fn batch_of_colliding_devices_all_get_distinct_uids() {
        let mut assigned = HashSet::new();
        let mut uids = Vec::new();
        for i in 0..5 {
            let (_, uid) = Device::assign_unique(
                &mut assigned,
                DeviceType::Hwmon,
                "same-model",
                "",
                &[format!("/p/{i}").as_str()],
            );
            uids.push(uid);
        }
        for i in 0..3 {
            let (_, uid) = Device::assign_unique(
                &mut assigned,
                DeviceType::Liquidctl,
                "other-model",
                "GENERIC-SERIAL",
                &[format!("/dev/hidraw{i}").as_str()],
            );
            uids.push(uid);
        }
        let distinct: HashSet<&UID> = uids.iter().collect();
        assert_eq!(distinct.len(), uids.len());
        assert_eq!(assigned.len(), uids.len());
    }

    const LEGACY_UID: &str = "8ef08515338cc1f7727415a1d6bc45e84d5a818e94bd2072ac34b9d8d87f4210";
    const CURRENT_UID: &str = "67ada747f6820bb2e4a9b5b639657e0971998a6f5ca5f50480ecf36b46c7ec29";

    async fn write_store(tmp: &tempfile::TempDir, contents: &str) -> std::path::PathBuf {
        let path = tmp.path().join("store.json");
        cc_fs::write(&path, contents.as_bytes().to_vec())
            .await
            .unwrap();
        path
    }

    async fn migrate_store(path: &Path) -> bool {
        migrate_uid_in_file(path, &LEGACY_UID.to_string(), &CURRENT_UID.to_string())
            .await
            .unwrap()
    }

    // The alerts file names the UID in both the downgrade-compat `channel_source` and the
    // `channel_sources` array.
    #[test]
    #[serial_test::serial]
    fn migrate_uid_in_file_repoints_every_reference() {
        crate::rt::test_runtime(async {
            let contents = format!(
                r#"[{{"uid":"a1","name":"Drive hot","channel_source":{{"device_uid":"{LEGACY_UID}","channel_name":"temp1"}},"channel_sources":[{{"device_uid":"{LEGACY_UID}","channel_name":"temp1"}}]}}]"#
            );
            let tmp = tempfile::tempdir().unwrap();
            let path = write_store(&tmp, &contents).await;

            let migrated = migrate_store(&path).await;

            let after = cc_fs::read_txt(&path).await.unwrap();
            assert!(migrated);
            assert!(after.contains(LEGACY_UID).not());
            assert_eq!(after.matches(CURRENT_UID).count(), 2);
            assert!(after.contains(r#""name":"Drive hot""#));
        });
    }

    // modes.json keys a device's settings by its UID, so the re-key must reach map keys and leave a
    // file the real type still loads.
    #[test]
    #[serial_test::serial]
    fn migrate_uid_in_file_repoints_a_uid_used_as_a_map_key() {
        use crate::modes::Mode;
        use crate::setting::{Setting, SettingKind};
        use std::collections::HashMap;

        crate::rt::test_runtime(async {
            let setting = Setting {
                channel_name: "fan1".to_string(),
                kind: SettingKind::SpeedFixed { speed_fixed: 42 },
            };
            let mode = Mode {
                uid: "m1".to_string(),
                name: "Quiet".to_string(),
                all_device_settings: HashMap::from([(
                    LEGACY_UID.to_string(),
                    HashMap::from([("fan1".to_string(), setting)]),
                )]),
            };
            let contents = serde_json::json!({
                "modes": [mode],
                "order": ["m1"],
                "current_active_mode": null,
                "previous_active_mode": null,
            })
            .to_string();
            let tmp = tempfile::tempdir().unwrap();
            let path = write_store(&tmp, &contents).await;

            let migrated = migrate_store(&path).await;

            let after = cc_fs::read_txt(&path).await.unwrap();
            assert!(migrated);
            crate::modes::validate(&after).unwrap();
            let mut file: serde_json::Value = serde_json::from_str(&after).unwrap();
            let mode: Mode = serde_json::from_value(file["modes"][0].take()).unwrap();
            assert!(mode.all_device_settings.contains_key(LEGACY_UID).not());
            assert_eq!(mode.all_device_settings[CURRENT_UID].len(), 1);
        });
    }

    #[test]
    #[serial_test::serial]
    fn migrate_uid_in_file_skips_when_current_present() {
        crate::rt::test_runtime(async {
            let contents = format!(
                r#"[{{"uid":"a1","channel_source":{{"device_uid":"{LEGACY_UID}"}}}},{{"uid":"a2","channel_source":{{"device_uid":"{CURRENT_UID}"}}}}]"#
            );
            let tmp = tempfile::tempdir().unwrap();
            let path = write_store(&tmp, &contents).await;

            let migrated = migrate_store(&path).await;

            let after = cc_fs::read_txt(&path).await.unwrap();
            assert!(migrated.not());
            assert_eq!(after, contents);
        });
    }

    // The common case: the file must not be rewritten on every boot.
    #[test]
    #[serial_test::serial]
    fn migrate_uid_in_file_leaves_unrelated_entries_alone() {
        crate::rt::test_runtime(async {
            let contents = r#"[{"uid":"a1","channel_source":{"device_uid":"other"}}]"#;
            let tmp = tempfile::tempdir().unwrap();
            let path = write_store(&tmp, contents).await;

            let migrated = migrate_store(&path).await;

            let after = cc_fs::read_txt(&path).await.unwrap();
            assert!(migrated.not());
            assert_eq!(after, contents);
        });
    }

    // A store that was never written is the first-run case, not an error.
    #[test]
    #[serial_test::serial]
    fn migrate_uid_in_file_ignores_a_missing_file() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();

            let migrated = migrate_store(&tmp.path().join("absent.json")).await;

            assert!(migrated.not());
        });
    }
}

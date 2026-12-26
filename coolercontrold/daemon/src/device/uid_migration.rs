// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Moves a device's saved settings onto a new UID, in every file that names the device.
//!
//! Every step looks at what the files hold, never at a record of an earlier run, so a crash
//! part-way or a restored backup is migrated by the next start.

use std::path::PathBuf;
use std::rc::Rc;

use log::warn;

use crate::config::Config;
use crate::device::uid::migrate_uid_in_file;
use crate::device::UID;
use crate::overrides::OverridesController;
use crate::paths;

/// Every JSON store that names a device by UID.
fn default_json_stores() -> Vec<PathBuf> {
    vec![
        paths::alert_config_file().to_path_buf(),
        paths::mode_config_file().to_path_buf(),
        paths::calibration_config_file().to_path_buf(),
        paths::ui_config_file().to_path_buf(),
    ]
}

pub struct UidMigration {
    config: Rc<Config>,
    overrides: Rc<OverridesController>,
    json_stores: Vec<PathBuf>,
}

impl UidMigration {
    pub fn new(config: Rc<Config>, overrides: Rc<OverridesController>) -> Self {
        Self {
            config,
            overrides,
            json_stores: default_json_stores(),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn with_json_stores(mut self, json_stores: Vec<PathBuf>) -> Self {
        self.json_stores = json_stores;
        self
    }

    /// Returns how many places moved. Has to run before the device's first settings lookup and
    /// before the JSON stores load. The config is persisted on its normal save path.
    pub async fn migrate(&self, legacy: &UID, current: &UID) -> usize {
        assert_ne!(legacy, current);
        let in_config = self.config.migrate_device_uid(legacy, current);
        in_config + usize::from(self.migrate_side_stores(legacy, current).await)
    }

    /// Overrides are already in memory so they move through their controller; the JSON stores
    /// are still only on disk. Failures are swallowed: a stale entry beats aborting startup.
    async fn migrate_side_stores(&self, legacy: &UID, current: &UID) -> bool {
        let mut migrated = false;
        match self.overrides.migrate_device_uid(legacy, current).await {
            Ok(moved) => migrated |= moved,
            Err(err) => warn!("Could not migrate label overrides to the new device UID: {err}"),
        }
        for store in &self.json_stores {
            // An invalid store is the user's to repair and is never rewritten.
            if self.config.health().problem_at(store).is_some() {
                continue;
            }
            match migrate_uid_in_file(store, legacy, current).await {
                Ok(moved) => migrated |= moved,
                Err(err) => warn!(
                    "Could not migrate {} to the new device UID: {err}",
                    store.display()
                ),
            }
        }
        migrated
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cc_fs;
    use crate::config_health::{ConfigHealth, FileClass, FileProblem};

    // Pins the production store list, since the migration tests run on tempdir copies.
    #[test]
    fn default_json_stores_cover_every_store() {
        let expected = [
            paths::alert_config_file(),
            paths::mode_config_file(),
            paths::calibration_config_file(),
            paths::ui_config_file(),
        ];
        assert_eq!(default_json_stores(), expected);
    }

    #[test]
    fn migration_skips_a_store_marked_invalid() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let healthy = dir.path().join("modes.json");
            let invalid = dir.path().join("alerts.json");
            let legacy_uid = "a".repeat(64);
            let our_uid = "b".repeat(64);
            let contents = format!(r#"{{"device_uid":"{legacy_uid}"}}"#);
            for store in [&healthy, &invalid] {
                cc_fs::write(store, contents.clone().into_bytes())
                    .await
                    .unwrap();
            }
            let health = ConfigHealth::new(vec![FileProblem {
                name: "alerts.json".to_string(),
                path: invalid.clone(),
                class: FileClass::Feature,
                error: "broken".to_string(),
            }]);
            let config = Config::init_default_config().unwrap().with_health(health);
            let migration =
                UidMigration::new(Rc::new(config), Rc::new(OverridesController::empty()))
                    .with_json_stores(vec![healthy.clone(), invalid.clone()]);

            assert_eq!(migration.migrate(&legacy_uid, &our_uid).await, 1);

            assert!(cc_fs::read_txt(&healthy).await.unwrap().contains(&our_uid));
            assert_eq!(cc_fs::read_txt(&invalid).await.unwrap(), contents);
        });
    }

    #[test]
    fn concurrent_migrations_of_one_store_both_land() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let store = dir.path().join("alerts.json");
            let old = ["a".repeat(64), "b".repeat(64)];
            let new = ["c".repeat(64), "d".repeat(64)];
            cc_fs::write(&store, format!("{} {}", old[0], old[1]).into_bytes())
                .await
                .unwrap();
            let migration = || {
                let config = Rc::new(Config::init_default_config().unwrap());
                UidMigration::new(config, Rc::new(OverridesController::empty()))
                    .with_json_stores(vec![store.clone()])
            };
            let (first, second) = (migration(), migration());

            tokio::join!(
                first.migrate(&old[0], &new[0]),
                second.migrate(&old[1], &new[1])
            );

            let contents = cc_fs::read_txt(&store).await.unwrap();
            assert_eq!(contents, format!("{} {}", new[0], new[1]));
        });
    }
}

// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later
//
// FileSessionStore is based on the design of tower-sessions-file-store by Silas:
// https://github.com/nyabinary/tower-sessions-file-store

use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Mutex;

use crate::auth::admin;
use crate::cc_fs::sidecar_fs;
use async_trait::async_trait;
use indexmap::IndexMap;
use log::{debug, warn};
use time::OffsetDateTime;
use tower_sessions::session::{Id, Record};
use tower_sessions::session_store;
use tower_sessions::{ExpiredDeletion, SessionStore};

const SESSION_DIR_PERMISSIONS: u32 = 0o700;
const SESSION_FILE_PERMISSIONS: u32 = 0o600;

/// The back of the `IndexMap` is the most recently used entry; the front is evicted first.
///
/// `delete()` clears all entries: `CoolerControl` is single-user, so any session deletion
/// (e.g. a password change) must invalidate every cached session.
#[derive(Debug, Clone)]
pub struct MemorySessionStore {
    // Mutex satisfies the Send + Sync requirement of SessionStore. The API servers run on a
    // single-threaded tokio runtime, so there is no lock contention.
    entries: std::sync::Arc<Mutex<IndexMap<Id, Record>>>,
    max_capacity: usize,
}

impl MemorySessionStore {
    pub fn new(max_capacity: usize) -> Self {
        assert!(max_capacity > 0, "Session cache capacity must be > 0.");
        Self {
            entries: std::sync::Arc::new(Mutex::new(IndexMap::with_capacity(max_capacity))),
            max_capacity,
        }
    }

    fn touch(map: &mut IndexMap<Id, Record>, id: &Id) {
        if let Some(index) = map.get_index_of(id) {
            map.move_index(index, map.len().saturating_sub(1));
        }
    }

    fn evict_lru_if_full(map: &mut IndexMap<Id, Record>, max_capacity: usize) {
        debug_assert!(max_capacity > 0);
        while map.len() > max_capacity {
            map.shift_remove_index(0);
        }
    }
}

#[async_trait]
impl SessionStore for MemorySessionStore {
    async fn create(&self, record: &mut Record) -> session_store::Result<()> {
        let mut map = self.entries.lock().expect("session cache lock poisoned");
        while map.contains_key(&record.id) {
            record.id = Id::default();
        }
        map.insert(record.id, record.clone());
        Self::evict_lru_if_full(&mut map, self.max_capacity);
        Ok(())
    }

    async fn save(&self, record: &Record) -> session_store::Result<()> {
        let mut map = self.entries.lock().expect("session cache lock poisoned");
        map.insert(record.id, record.clone());
        Self::touch(&mut map, &record.id);
        Self::evict_lru_if_full(&mut map, self.max_capacity);
        Ok(())
    }

    async fn load(&self, session_id: &Id) -> session_store::Result<Option<Record>> {
        let mut map = self.entries.lock().expect("session cache lock poisoned");
        let Some(record) = map.get(session_id).cloned() else {
            return Ok(None);
        };
        if record.expiry_date <= OffsetDateTime::now_utc() {
            map.shift_remove(session_id);
            return Ok(None);
        }
        Self::touch(&mut map, session_id);
        Ok(Some(record))
    }

    async fn delete(&self, _session_id: &Id) -> session_store::Result<()> {
        let mut map = self.entries.lock().expect("session cache lock poisoned");
        map.clear();
        Ok(())
    }
}

/// Unlike upstream `tower-sessions-file-store`, `delete()` removes every session file:
/// `CoolerControl` is single-user, so e.g. a password change must end all sessions.
#[derive(Debug, Clone)]
pub struct FileSessionStore {
    folder: PathBuf,
}

impl FileSessionStore {
    pub fn new(folder: PathBuf) -> Self {
        Self { folder }
    }

    async fn delete_all_files(&self) {
        admin::clear_session_files(&self.folder).await;
    }
}

#[async_trait]
impl SessionStore for FileSessionStore {
    async fn create(&self, record: &mut Record) -> session_store::Result<()> {
        sidecar_fs::create_dir_all(&self.folder)
            .await
            .map_err(from_anyhow_to_backend)?;
        sidecar_fs::set_permissions(
            &self.folder,
            Permissions::from_mode(SESSION_DIR_PERMISSIONS),
        )
        .await
        .map_err(from_anyhow_to_backend)?;
        let data = serde_json::to_vec(&record).map_err(from_serde_to_backend)?;
        let file_path = self.folder.join(record.id.to_string());
        sidecar_fs::write(&file_path, data)
            .await
            .map_err(from_anyhow_to_backend)?;
        sidecar_fs::set_permissions(&file_path, Permissions::from_mode(SESSION_FILE_PERMISSIONS))
            .await
            .map_err(from_anyhow_to_backend)?;
        Ok(())
    }

    async fn save(&self, record: &Record) -> session_store::Result<()> {
        let data = serde_json::to_vec(record).map_err(from_serde_to_backend)?;
        let file_path = self.folder.join(record.id.to_string());
        sidecar_fs::write(&file_path, data)
            .await
            .map_err(from_anyhow_to_backend)?;
        sidecar_fs::set_permissions(&file_path, Permissions::from_mode(SESSION_FILE_PERMISSIONS))
            .await
            .map_err(from_anyhow_to_backend)?;
        Ok(())
    }

    async fn load(&self, session_id: &Id) -> session_store::Result<Option<Record>> {
        let path = self.folder.join(session_id.to_string());
        match sidecar_fs::read_txt(&path).await {
            Ok(data) => {
                let record = serde_json::from_str(&data).map_err(from_serde_to_backend)?;
                Ok(record)
            }
            Err(e)
                if e.downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
            {
                Ok(None)
            }
            Err(e) => Err(from_anyhow_to_backend(e)),
        }
    }

    async fn delete(&self, _session_id: &Id) -> session_store::Result<()> {
        self.delete_all_files().await;
        Ok(())
    }
}

/// Never returns an error: tower-sessions ends the hourly sweep task on the first one.
#[async_trait]
impl ExpiredDeletion for FileSessionStore {
    async fn delete_expired(&self) -> session_store::Result<()> {
        let mut entries = match tokio::fs::read_dir(&self.folder).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                warn!(
                    "Could not read the session folder {}: {err}",
                    self.folder.display()
                );
                return Ok(());
            }
        };
        loop {
            let entry = match entries.next_entry().await {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(err) => {
                    warn!(
                        "Could not read the session folder {}: {err}",
                        self.folder.display()
                    );
                    break;
                }
            };
            let Some(session_id) = entry
                .file_name()
                .to_str()
                .and_then(|s| Id::from_str(s).ok())
            else {
                continue;
            };
            // A session file that does not parse may be mid-write, so it is skipped, not removed.
            let record = match self.load(&session_id).await {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(err) => {
                    debug!("Skipping unreadable session file {session_id}: {err}");
                    continue;
                }
            };
            if OffsetDateTime::now_utc() > record.expiry_date {
                let _ = sidecar_fs::remove_file(entry.path()).await;
            }
        }
        Ok(())
    }
}

#[allow(clippy::needless_pass_by_value)]
fn from_serde_to_backend(err: serde_json::Error) -> session_store::Error {
    session_store::Error::Backend(err.to_string())
}

#[allow(clippy::needless_pass_by_value)]
fn from_anyhow_to_backend(err: anyhow::Error) -> session_store::Error {
    session_store::Error::Backend(err.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use std::ops::Not;
    use time::Duration;

    fn create_test_record(id: Id) -> Record {
        Record {
            id,
            data: HashMap::default(),
            expiry_date: OffsetDateTime::now_utc() + Duration::hours(1),
        }
    }

    fn create_expired_record(id: Id) -> Record {
        Record {
            id,
            data: HashMap::default(),
            expiry_date: OffsetDateTime::now_utc() - Duration::hours(1),
        }
    }

    #[tokio::test]
    async fn test_memory_create_and_load() {
        let store = MemorySessionStore::new(100);
        let id = Id::default();
        let mut record = create_test_record(id);
        store.create(&mut record).await.unwrap();

        let loaded = store.load(&record.id).await.unwrap();
        assert!(loaded.is_some());
        assert_eq!(loaded.unwrap().id, record.id);
    }

    #[tokio::test]
    async fn test_memory_save_and_load() {
        let store = MemorySessionStore::new(100);
        let id = Id::default();
        let record = create_test_record(id);
        store.save(&record).await.unwrap();

        let loaded = store.load(&id).await.unwrap();
        assert!(loaded.is_some());
    }

    #[tokio::test]
    async fn test_memory_load_nonexistent() {
        let store = MemorySessionStore::new(100);
        let loaded = store.load(&Id::default()).await.unwrap();
        assert!(loaded.is_none());
    }

    #[tokio::test]
    async fn test_memory_delete_clears_all_entries() {
        let store = MemorySessionStore::new(100);

        let mut record1 = create_test_record(Id::default());
        let mut record2 = create_test_record(Id::default());
        store.create(&mut record1).await.unwrap();
        store.create(&mut record2).await.unwrap();

        store.delete(&record1.id).await.unwrap();

        let loaded1 = store.load(&record1.id).await.unwrap();
        let loaded2 = store.load(&record2.id).await.unwrap();
        assert!(loaded1.is_none(), "Session 1 should be cleared.");
        assert!(loaded2.is_none(), "Session 2 should also be cleared.");
    }

    #[tokio::test]
    async fn test_memory_create_avoids_id_collision() {
        let store = MemorySessionStore::new(100);
        let id = Id::default();
        let mut record1 = create_test_record(id);
        store.create(&mut record1).await.unwrap();

        let mut record2 = create_test_record(id);
        store.create(&mut record2).await.unwrap();

        assert_ne!(record2.id, id, "Collision should trigger a new ID.");
    }

    #[tokio::test]
    async fn test_memory_lru_eviction() {
        let store = MemorySessionStore::new(2);

        let mut r1 = create_test_record(Id::default());
        let mut r2 = create_test_record(Id::default());
        let mut r3 = create_test_record(Id::default());
        store.create(&mut r1).await.unwrap();
        store.create(&mut r2).await.unwrap();
        store.create(&mut r3).await.unwrap();

        assert!(
            store.load(&r1.id).await.unwrap().is_none(),
            "LRU entry r1 should be evicted."
        );
        assert!(store.load(&r2.id).await.unwrap().is_some());
        assert!(store.load(&r3.id).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn test_memory_lru_touch_on_load() {
        let store = MemorySessionStore::new(2);

        let mut r1 = create_test_record(Id::default());
        let mut r2 = create_test_record(Id::default());
        store.create(&mut r1).await.unwrap();
        store.create(&mut r2).await.unwrap();

        store.load(&r1.id).await.unwrap();

        let mut r3 = create_test_record(Id::default());
        store.create(&mut r3).await.unwrap();

        assert!(
            store.load(&r1.id).await.unwrap().is_some(),
            "r1 was touched, should survive eviction."
        );
        assert!(
            store.load(&r2.id).await.unwrap().is_none(),
            "r2 was LRU after r1 was touched, should be evicted."
        );
    }

    #[tokio::test]
    async fn test_memory_lru_touch_on_save() {
        let store = MemorySessionStore::new(2);

        let mut r1 = create_test_record(Id::default());
        let mut r2 = create_test_record(Id::default());
        store.create(&mut r1).await.unwrap();
        store.create(&mut r2).await.unwrap();

        store.save(&r1).await.unwrap();

        let mut r3 = create_test_record(Id::default());
        store.create(&mut r3).await.unwrap();

        assert!(
            store.load(&r1.id).await.unwrap().is_some(),
            "r1 was saved, should survive eviction."
        );
        assert!(
            store.load(&r2.id).await.unwrap().is_none(),
            "r2 was LRU, should be evicted."
        );
    }

    #[tokio::test]
    async fn test_memory_expired_entry_not_loaded() {
        let store = MemorySessionStore::new(100);
        let id = Id::default();
        let mut record = create_expired_record(id);
        store.create(&mut record).await.unwrap();

        let loaded = store.load(&record.id).await.unwrap();
        assert!(loaded.is_none(), "Expired entry should return None.");

        let map = store.entries.lock().unwrap();
        assert!(
            !map.contains_key(&record.id),
            "Expired entry should be removed from the map."
        );
    }

    #[tokio::test]
    async fn test_memory_save_overwrites_existing() {
        let store = MemorySessionStore::new(100);
        let id = Id::default();
        let mut record = create_test_record(id);
        store.create(&mut record).await.unwrap();

        record
            .data
            .insert("key".to_string(), serde_json::json!("value"));
        store.save(&record).await.unwrap();

        let loaded = store.load(&id).await.unwrap().unwrap();
        assert_eq!(
            loaded.data.get("key"),
            Some(&serde_json::json!("value")),
            "Save should overwrite existing entry data."
        );
    }

    #[test]
    #[should_panic(expected = "Session cache capacity must be > 0")]
    fn test_memory_zero_capacity_panics() {
        let _ = MemorySessionStore::new(0);
    }

    #[tokio::test]
    async fn test_file_create_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(dir.path().to_path_buf());
        let id = Id::default();
        let mut record = create_test_record(id);
        store.create(&mut record).await.unwrap();

        let loaded = store.load(&record.id).await.unwrap();
        assert!(loaded.is_some());
        assert_eq!(loaded.unwrap().id, record.id);
    }

    #[tokio::test]
    async fn test_file_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(dir.path().to_path_buf());
        let id = Id::default();
        let mut record = create_test_record(id);
        store.create(&mut record).await.unwrap();

        store.save(&record).await.unwrap();

        let loaded = store.load(&id).await.unwrap();
        assert!(loaded.is_some());
    }

    #[tokio::test]
    async fn test_file_delete_clears_all_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(dir.path().to_path_buf());

        let mut record1 = create_test_record(Id::default());
        let mut record2 = create_test_record(Id::default());
        store.create(&mut record1).await.unwrap();
        store.create(&mut record2).await.unwrap();

        store.delete(&record1.id).await.unwrap();

        let loaded1 = store.load(&record1.id).await.unwrap();
        let loaded2 = store.load(&record2.id).await.unwrap();
        assert!(loaded1.is_none(), "Session 1 file should be deleted");
        assert!(loaded2.is_none(), "Session 2 file should be deleted");
    }

    #[tokio::test]
    async fn test_file_load_nonexistent() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(dir.path().to_path_buf());
        let loaded = store.load(&Id::default()).await.unwrap();
        assert!(loaded.is_none());
    }

    #[tokio::test]
    async fn test_file_delete_expired() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(dir.path().to_path_buf());

        let mut expired = create_expired_record(Id::default());
        let mut valid = create_test_record(Id::default());
        store.create(&mut expired).await.unwrap();
        store.create(&mut valid).await.unwrap();

        store.delete_expired().await.unwrap();

        let loaded_expired = store.load(&expired.id).await.unwrap();
        let loaded_valid = store.load(&valid.id).await.unwrap();
        assert!(
            loaded_expired.is_none(),
            "Expired session should be removed"
        );
        assert!(loaded_valid.is_some(), "Valid session should remain");
    }

    #[tokio::test]
    async fn delete_expired_is_ok_without_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(dir.path().join("sessions"));

        assert!(store.delete_expired().await.is_ok());
    }

    #[tokio::test]
    async fn delete_expired_skips_a_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSessionStore::new(dir.path().to_path_buf());
        let mut expired = create_expired_record(Id::default());
        store.create(&mut expired).await.unwrap();
        let corrupt_path = dir.path().join(Id::default().to_string());
        std::fs::write(&corrupt_path, "{\"id\":").unwrap();

        assert!(store.delete_expired().await.is_ok());

        assert!(dir.path().join(expired.id.to_string()).exists().not());
        assert!(corrupt_path.exists());
    }

    #[tokio::test]
    async fn test_file_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("sessions");
        let store = FileSessionStore::new(session_dir.clone());

        let mut record = create_test_record(Id::default());
        store.create(&mut record).await.unwrap();

        let dir_perms = std::fs::metadata(&session_dir).unwrap().permissions();
        assert_eq!(
            dir_perms.mode() & 0o777,
            SESSION_DIR_PERMISSIONS,
            "Session directory should have 700 permissions"
        );

        let file_path = session_dir.join(record.id.to_string());
        let file_perms = std::fs::metadata(&file_path).unwrap().permissions();
        assert_eq!(
            file_perms.mode() & 0o777,
            SESSION_FILE_PERMISSIONS,
            "Session file should have 600 permissions"
        );

        store.save(&record).await.unwrap();
        let file_perms = std::fs::metadata(&file_path).unwrap().permissions();
        assert_eq!(
            file_perms.mode() & 0o777,
            SESSION_FILE_PERMISSIONS,
            "Session file should retain 600 permissions after save"
        );
    }
}

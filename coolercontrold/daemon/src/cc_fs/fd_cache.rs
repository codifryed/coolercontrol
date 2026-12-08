// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Holds sysfs descriptors open across ticks, indexed by slot.
//!
//! Reopening an attribute every tick is 83-95% of the cost of a cheap sensor read. A held
//! descriptor still re-invokes the driver's `show()` on each read at offset 0, so values stay live.
//!
//! The table is installed once, after detection has settled a device's channel set, and the
//! per-tick callers address it by slot. Nothing is hashed and no path crosses a thread boundary
//! after init. Only per-tick numeric reads belong here: a user-supplied file can be replaced with
//! a new inode, which a held descriptor would never see.
//!
//! Reads are plain blocking `pread`s. A device's table lives on that device's own IO thread,
//! where a read that blocks in the driver parks nothing else (see `DeviceIo`).

use anyhow::{anyhow, Result};
use std::fs::File;
use std::ops::Not;
use std::path::Path;

use super::SysfsValue;

use super::{pread_reissuing, INTERRUPTED_READ_ATTEMPTS, SYSFS_VALUE_MAX_BYTES};
use nix::libc;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

/// A slot in a device's read table. `u16` because a device has tens of attributes, not thousands.
pub type ReadIndex = u16;

#[derive(Debug)]
struct Entry {
    path: PathBuf,
    file: Option<File>,
}

/// Cloning shares one table, so a device's table follows its driver info.
#[derive(Clone, Debug, Default)]
pub struct SysfsFdCache {
    entries: Rc<RefCell<Vec<Entry>>>,
}

impl SysfsFdCache {
    /// Called once, after detection settles the channel set. Replacing a populated table drops
    /// every descriptor it held, so a re-detect could call it again.
    pub fn install(&self, paths: Vec<PathBuf>) {
        *self.entries.borrow_mut() = paths
            .into_iter()
            .map(|path| Entry { path, file: None })
            .collect();
    }

    /// Blocks until the driver answers: call it on the device's IO thread, or yield to the
    /// runtime after it.
    ///
    /// # Errors
    ///
    /// When the slot was never registered, or the read fails.
    pub fn read_index(&self, index: ReadIndex) -> Result<SysfsValue> {
        let held = {
            let entries = self.entries.borrow();
            let Some(entry) = entries.get(usize::from(index)) else {
                return Err(unregistered(index));
            };
            // The read is synchronous, so the borrow can span it and lend the path for a log
            // instead of cloning it on every read.
            entry
                .file
                .as_ref()
                .map(|file| Self::read_at_start(&entry.path, file))
        };
        match held {
            Some(Ok(value)) => Ok(value),
            Some(Err(err)) => {
                if Self::is_dead_descriptor(&err) {
                    self.release(index);
                    debug_assert!(self
                        .entries
                        .borrow()
                        .get(usize::from(index))
                        .is_some_and(|entry| entry.file.is_none()));
                }
                Err(err)
            }
            None => self.open_and_read(index),
        }
    }

    /// Each `store()` stands alone, so a held descriptor buys a write nothing and none is kept.
    /// Blocks like a read.
    ///
    /// # Errors
    ///
    /// When the slot was never registered, or the write fails.
    pub fn write_index(&self, index: ReadIndex, data: &[u8]) -> Result<()> {
        debug_assert!(data.is_empty().not(), "a sysfs write carries a value");
        let entries = self.entries.borrow();
        let Some(entry) = entries.get(usize::from(index)) else {
            return Err(unregistered(index));
        };
        // The write is synchronous, so the borrow can span it and lend the path.
        Ok(std::fs::write(&entry.path, data)?)
    }

    #[must_use]
    pub fn path_of(&self, index: ReadIndex) -> Option<PathBuf> {
        self.entries
            .borrow()
            .get(index as usize)
            .map(|entry| entry.path.clone())
    }

    /// For when the devices behind the descriptors may be gone (suspend). The table is kept.
    pub fn clear(&self) {
        for entry in self.entries.borrow_mut().iter_mut() {
            entry.file = None;
        }
    }

    /// Number of descriptors currently held open.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries
            .borrow()
            .iter()
            .filter(|entry| entry.file.is_some())
            .count()
    }

    /// Only tests call this today; it exists because a pub `len` demands it (clippy).
    #[allow(dead_code)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Held even if this read fails: only a dead-descriptor errno on a later read evicts it, so a
    /// value-level failure does not reopen every tick.
    fn open_and_read(&self, index: ReadIndex) -> Result<SysfsValue> {
        let mut entries = self.entries.borrow_mut();
        let Some(entry) = entries.get_mut(usize::from(index)) else {
            return Err(unregistered(index));
        };
        debug_assert!(entry.file.is_none());
        let file = entry.file.insert(File::open(&entry.path)?);
        Self::read_at_start(&entry.path, file)
    }

    fn release(&self, index: ReadIndex) {
        if let Some(entry) = self.entries.borrow_mut().get_mut(usize::from(index)) {
            entry.file = None;
        }
    }

    /// One read at offset 0. kernfs regenerates the whole attribute per read, so a second read
    /// only ever reports 0 bytes; a value that fills the buffer is rejected by
    /// `SysfsValue::parse` as possibly truncated, exactly as on the uncached path.
    fn read_at_start(path: &Path, file: &File) -> Result<SysfsValue> {
        let mut buf = [0u8; SYSFS_VALUE_MAX_BYTES];
        let mut attempts = INTERRUPTED_READ_ATTEMPTS;
        let len = pread_reissuing(path, file, &mut buf, 0, &mut attempts)?;
        debug_assert!(len <= SYSFS_VALUE_MAX_BYTES);
        Ok(SysfsValue::from_read(buf, len))
    }

    /// Errnos that mean the descriptor itself is dead: the device was unbound or removed, or the
    /// path was replaced. Value-level failures (EPERM from a runtime-suspended GPU, ENODATA from
    /// an unconnected sensor slot) leave the descriptor usable, and evicting on those would
    /// reopen every tick, which is the cost this cache exists to remove.
    fn is_dead_descriptor(err: &anyhow::Error) -> bool {
        err.downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::raw_os_error)
            .is_some_and(|errno| {
                matches!(
                    errno,
                    libc::ENODEV | libc::ESTALE | libc::EBADF | libc::ENOENT
                )
            })
    }
}

fn unregistered(index: ReadIndex) -> anyhow::Error {
    anyhow!("sysfs read slot {index} was never registered")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    #[test]
    fn held_descriptor_sees_rewritten_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("temp1_input");
        let cache = SysfsFdCache::default();
        cache.install(vec![path.clone()]);
        for expected in ["45000", "31000", "0", "120000"] {
            std::fs::write(&path, format!("{expected}\n")).unwrap();
            let value = cache.read_index(0).unwrap();
            assert_eq!(value.trimmed_str().unwrap(), expected);
        }
    }

    #[test]
    fn each_slot_holds_exactly_one_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("temp1_input");
        let second = dir.path().join("fan1_input");
        std::fs::write(&first, "45000\n").unwrap();
        std::fs::write(&second, "1200\n").unwrap();
        let cache = SysfsFdCache::default();
        cache.install(vec![first, second]);
        assert!(cache.is_empty());
        cache.read_index(0).unwrap();
        assert_eq!(cache.len(), 1);
        cache.read_index(0).unwrap();
        assert_eq!(cache.len(), 1, "second read of one slot opened again");
        cache.read_index(1).unwrap();
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn clear_releases_descriptors_and_reads_still_work() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("temp1_input");
        std::fs::write(&path, "45000\n").unwrap();
        let cache = SysfsFdCache::default();
        cache.install(vec![path]);
        cache.read_index(0).unwrap();
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
        let value = cache.read_index(0).unwrap();
        assert_eq!(value.trimmed_str().unwrap(), "45000");
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn eviction_forces_a_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("temp1_input");
        std::fs::write(&path, "45000\n").unwrap();
        let cache = SysfsFdCache::default();
        cache.install(vec![path.clone()]);
        cache.read_index(0).unwrap();
        cache.release(0);
        assert!(cache.is_empty());
        std::fs::write(&path, "46000\n").unwrap();
        let value = cache.read_index(0).unwrap();
        assert_eq!(value.trimmed_str().unwrap(), "46000");
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn only_dead_descriptor_errnos_evict() {
        for errno in [libc::ENODEV, libc::ESTALE, libc::EBADF, libc::ENOENT] {
            let err: anyhow::Error = std::io::Error::from_raw_os_error(errno).into();
            assert!(
                SysfsFdCache::is_dead_descriptor(&err),
                "errno {errno} should evict"
            );
        }
        for errno in [libc::EPERM, libc::EIO, libc::ENODATA, libc::EAGAIN] {
            let err: anyhow::Error = std::io::Error::from_raw_os_error(errno).into();
            assert!(
                SysfsFdCache::is_dead_descriptor(&err).not(),
                "errno {errno} must keep the descriptor"
            );
        }
        let parse_err: anyhow::Error = anyhow::anyhow!("invalid digit found in string");
        assert!(SysfsFdCache::is_dead_descriptor(&parse_err).not());
    }

    #[test]
    fn a_missing_path_holds_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cache = SysfsFdCache::default();
        cache.install(vec![dir.path().join("absent_input")]);
        let result = cache.read_index(0);
        assert!(result.is_err());
        assert!(cache.is_empty());
    }

    /// A directory opens but fails every read with EISDIR, standing in for a value-level failure.
    #[test]
    fn a_failed_first_read_holds_the_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let cache = SysfsFdCache::default();
        cache.install(vec![dir.path().to_path_buf()]);
        assert!(cache.read_index(0).is_err());
        assert_eq!(cache.len(), 1);
        assert!(cache.read_index(0).is_err());
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn an_unregistered_slot_fails_without_touching_the_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("temp1_input");
        std::fs::write(&path, "45000\n").unwrap();
        let cache = SysfsFdCache::default();
        cache.install(vec![path]);

        let message = cache.read_index(1).unwrap_err().to_string();

        assert!(message.contains("never registered"), "got: {message}");
        assert!(cache.is_empty());
        assert_eq!(cache.read_index(0).unwrap().trimmed_str().unwrap(), "45000");
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_warm_read_allocates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("temp1_input");
        std::fs::write(&path, "45000\n").unwrap();
        let cache = SysfsFdCache::default();
        cache.install(vec![path]);
        cache.read_index(0).unwrap();

        let (value, allocations) = crate::alloc_count::count_allocations(|| cache.read_index(0));

        assert_eq!(value.unwrap().trimmed_str().unwrap(), "45000");
        assert_eq!(allocations, 0, "a warm read allocated");
    }

    /// Documents the limitation that keeps user files off this path: a descriptor follows the
    /// inode, so a file replaced by rename (what editors and scripts do) is invisible to the cache,
    /// while a sysfs attribute cannot be replaced that way.
    #[test]
    fn a_replaced_inode_is_not_seen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("user_value");
        let replacement = dir.path().join("user_value.new");
        std::fs::write(&path, "45000\n").unwrap();
        let cache = SysfsFdCache::default();
        cache.install(vec![path.clone()]);
        assert_eq!(cache.read_index(0).unwrap().trimmed_str().unwrap(), "45000");
        std::fs::write(&replacement, "99000\n").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert_eq!(
            cache.read_index(0).unwrap().trimmed_str().unwrap(),
            "45000",
            "a held descriptor must not be used for files that can be replaced"
        );
    }
}

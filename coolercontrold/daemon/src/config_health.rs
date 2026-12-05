// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Health of the config files, judged once at startup before any device is
//! touched, and the one read path the file loaders share.
//!
//! The rule: only a missing or empty file gets defaults. A file that cannot be
//! read or parsed is the user's to repair and is never overwritten.

use std::cell::Cell;
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result};
use log::{error, info, warn};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::api::CCError;
use crate::backup::AutoBackups;
use crate::cc_fs;

/// Where the user reads how to repair a config file.
const DOCS_URL: &str = "https://docs.coolercontrol.org/daemon/config-files.html";

/// What an invalid file costs the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileClass {
    /// Device control depends on it: the daemon is in safe mode.
    Control,
    /// Only its own feature depends on it: that feature is off.
    Feature,
    /// The file is in use, but some of its entries could not be read and were dropped.
    Notice,
}

/// The file the device repositories depend on: when it is invalid, none is started.
const DEVICES_CONFIG_FILE_NAME: &str = "config.toml";

/// How many config files the daemon knows.
pub const CONFIG_FILE_COUNT: usize = 7;

/// Every config file the daemon knows, in display order, with what it costs when
/// invalid. The one place a file gets its class, so a new file cannot go without one.
pub const CONFIG_FILES: [(&str, FileClass); CONFIG_FILE_COUNT] = [
    (DEVICES_CONFIG_FILE_NAME, FileClass::Control),
    ("config-ui.json", FileClass::Feature),
    ("alerts.json", FileClass::Feature),
    ("modes.json", FileClass::Control),
    ("calibrations.json", FileClass::Control),
    ("overrides.toml", FileClass::Feature),
    ("detect.toml", FileClass::Feature),
];

impl FileClass {
    /// The class of a known config file, and none for any other name.
    pub fn of(name: &str) -> Option<Self> {
        CONFIG_FILES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|(_, class)| *class)
    }
}

/// One config file that is present but cannot be used, or not in full.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct FileProblem {
    pub name: String,
    pub path: PathBuf,
    pub class: FileClass,
    pub error: String,
}

/// The invalid config files found at startup. Fixed for the life of the process:
/// a repair takes effect on the next start.
#[derive(Debug, Default)]
pub struct ConfigHealth {
    problems: Box<[FileProblem]>,
}

impl ConfigHealth {
    pub fn new(problems: Vec<FileProblem>) -> Self {
        Self {
            problems: problems.into_boxed_slice(),
        }
    }

    pub fn problems(&self) -> &[FileProblem] {
        &self.problems
    }

    /// The problem that keeps the file at `path` from being used, if any. A notice does
    /// not: that file is loaded and saved as usual.
    pub fn problem_at(&self, path: &Path) -> Option<&FileProblem> {
        self.problems
            .iter()
            .filter(|problem| problem.class != FileClass::Notice)
            .find(|problem| problem.path == path)
    }

    /// Fails with the error a caller gets for touching an invalid file. Every
    /// write to a config file passes through here first.
    pub fn ensure_usable(&self, path: &Path) -> Result<(), CCError> {
        let Some(problem) = self.problem_at(path) else {
            return Ok(());
        };
        Err(CCError::ConfigFileInvalid {
            msg: format!(
                "{} is invalid and was left untouched: {}. \
                Repair the file and restart the daemon.",
                problem.path.display(),
                problem.error
            ),
        })
    }

    /// True when a file that device control depends on is invalid.
    pub fn safe_mode(&self) -> bool {
        self.problems
            .iter()
            .any(|problem| problem.class == FileClass::Control)
    }

    /// True when the daemon runs without any device, because `config.toml` is invalid.
    /// The other control files leave the devices monitored.
    pub fn devices_absent(&self) -> bool {
        self.problems
            .iter()
            .filter(|problem| problem.class != FileClass::Notice)
            .any(|problem| problem.name == DEVICES_CONFIG_FILE_NAME)
    }

    /// Logs one ERROR per invalid file, with what the user can do about it. A notice is
    /// left to the loader, which names each entry it drops.
    pub fn log(&self) {
        for problem in self.problems() {
            if problem.class == FileClass::Notice {
                continue;
            }
            let path = problem.path.display();
            error!(
                "Configuration file {path} is invalid and was left untouched: {}. \
                Repair it, restore a backup with `coolercontrold restore`, or move it aside \
                (`mv {path} {path}.bad`), then restart the daemon. See {DOCS_URL}",
                problem.error
            );
        }
    }
}

/// SHA-256 of a config file's bytes.
type Digest = [u8; 32];

/// What a store last saw of its file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Known {
    /// Never read: the store holds no copy of the file to go stale.
    Unread,
    Missing,
    Read(Digest),
}

/// A config file one store loads and saves, with what startup found out about it.
///
/// It also guards the file against the store's own saves: a save is refused when
/// the file changed on disk since the store last read or wrote it, such as by a hand
/// edit or a restore, so that change is kept for the next start to load.
#[derive(Debug)]
pub struct StoreFile {
    path: PathBuf,
    /// Set when the file is invalid: the store starts empty and never saves.
    refusal: Option<CCError>,
    /// The file as the store last read or wrote it.
    known: Cell<Known>,
    /// Held from the check to the record, so a second save cannot see the first's
    /// write before it is recorded and take it for a change on disk.
    write_lock: tokio::sync::Mutex<()>,
    /// Backs the config up before a write, when one is due. None in tests and in
    /// stores that never write.
    backups: Option<Rc<AutoBackups>>,
}

impl StoreFile {
    pub fn new(path: &Path, health: &ConfigHealth) -> Self {
        Self {
            path: path.to_path_buf(),
            refusal: health.ensure_usable(path).err(),
            known: Cell::new(Known::Unread),
            write_lock: tokio::sync::Mutex::new(()),
            backups: None,
        }
    }

    /// Takes an automatic backup before a write, when one is due.
    #[must_use]
    pub fn with_backups(mut self, backups: Option<Rc<AutoBackups>>) -> Self {
        self.backups = backups;
        self
    }

    pub fn backups(&self) -> Option<Rc<AutoBackups>> {
        self.backups.clone()
    }

    /// Replaces the file with `contents`. Refused when the file is invalid, or when
    /// it changed on disk since the store last read or wrote it.
    pub async fn write(&self, contents: String) -> Result<()> {
        self.ensure_usable()?;
        assert!(
            contents.trim().is_empty().not(),
            "a store never saves nothing"
        );
        let _writing = self.write_lock.lock().await;
        self.ensure_unchanged().await?;
        if let Some(backups) = &self.backups {
            backups.before_change().await;
        }
        let written = digest(contents.as_bytes());
        cc_fs::write_string_atomic(&self.path, contents)
            .await
            .with_context(|| format!("Writing {}", self.path.display()))?;
        self.known.set(Known::Read(written));
        assert_ne!(self.known.get(), Known::Unread);
        Ok(())
    }

    /// Records `contents` as the file the store loaded. Every load calls this, so a
    /// later save can tell a change on disk from the store's own last write.
    pub fn record_read(&self, contents: &str) {
        self.known.set(Known::Read(digest(contents.as_bytes())));
    }

    /// Records that the file was missing, so a file that appears later is a change.
    pub fn record_missing(&self) {
        self.known.set(Known::Missing);
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn is_usable(&self) -> bool {
        self.refusal.is_none()
    }

    /// Fails when the file is invalid. Every save checks this first, so an invalid
    /// file is never overwritten.
    pub fn ensure_usable(&self) -> Result<()> {
        match &self.refusal {
            Some(refusal) => Err(refusal.clone().into()),
            None => Ok(()),
        }
    }

    /// Fails with `ConfigFileChanged` when the file on disk is not the one the store
    /// last read or wrote, a removed file included.
    async fn ensure_unchanged(&self) -> Result<()> {
        assert!(self.refusal.is_none(), "only a usable file is saved");
        let known = match self.known.get() {
            Known::Unread => return Ok(()),
            Known::Missing => None,
            Known::Read(read) => Some(read),
        };
        let on_disk = match cc_fs::read_bytes(&self.path).await {
            Ok(bytes) => Some(digest(&bytes)),
            Err(err) if is_not_found(&err) => None,
            Err(err) => {
                return Err(err.context(format!("Checking {} for changes", self.path.display())));
            }
        };
        if on_disk == known {
            return Ok(());
        }
        Err(CCError::ConfigFileChanged {
            msg: format!(
                "{} changed on disk since the daemon read it, so this change was not saved. \
                Restart the daemon to load the file.",
                self.path.display()
            ),
        }
        .into())
    }
}

/// True when `err` is a save refused because the file changed on disk.
pub fn is_changed_on_disk(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<CCError>(),
        Some(CCError::ConfigFileChanged { .. })
    )
}

fn digest(bytes: &[u8]) -> Digest {
    Sha256::digest(bytes).into()
}

/// What a config file holds on disk.
#[derive(Debug, PartialEq, Eq)]
pub enum Stored {
    Missing,
    /// Empty or whitespace only: nothing to lose, so it counts as missing.
    Blank,
    Present(String),
}

/// Reads a config file. Fails when the file exists but cannot be read as text.
pub async fn read_stored(path: &Path) -> Result<Stored> {
    match cc_fs::read_txt(path).await {
        Ok(contents) if contents.trim().is_empty() => Ok(Stored::Blank),
        Ok(contents) => Ok(Stored::Present(contents)),
        Err(err) if is_not_found(&err) => Ok(Stored::Missing),
        Err(err) => Err(err),
    }
}

/// Returns the contents of a config file, writing `default` first when the file
/// is missing or empty. An unreadable file fails the call and stays as it is.
pub async fn read_or_init(path: &Path, default: &[u8]) -> Result<String> {
    assert!(default.trim_ascii().is_empty().not());
    let stored = read_stored(path)
        .await
        .with_context(|| format!("Reading configuration file {}", path.display()))?;
    match stored {
        Stored::Present(contents) => return Ok(contents),
        Stored::Blank => warn!(
            "Configuration file {} is empty. Replacing it with the default.",
            path.display()
        ),
        Stored::Missing => info!("Writing a new configuration file: {}", path.display()),
    }
    cc_fs::write_atomic(path, default.to_vec())
        .await
        .with_context(|| format!("Writing new configuration file: {}", path.display()))?;
    let contents = cc_fs::read_txt(path)
        .await
        .with_context(|| format!("Reading configuration file {}", path.display()))?;
    assert!(contents.trim().is_empty().not());
    Ok(contents)
}

pub fn is_not_found(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFAULT: &[u8] = b"{\"default\":true}";
    /// Not valid UTF-8, so the text read fails whoever runs the test.
    const UNREADABLE: &[u8] = &[0xff, 0xfe, b'{'];

    fn problem(name: &str) -> FileProblem {
        FileProblem {
            name: name.to_string(),
            path: PathBuf::from(name),
            class: FileClass::of(name).unwrap(),
            error: "broken".to_string(),
        }
    }

    /// Goal: exactly the three files device control depends on are control files, and
    /// no name gets a class by default. Method: classify every known file name and one
    /// unknown name, and check the table lists each file once, never as a notice.
    #[test]
    fn file_class_marks_only_control_files() {
        for name in ["config.toml", "modes.json", "calibrations.json"] {
            assert_eq!(FileClass::of(name), Some(FileClass::Control), "{name}");
        }
        for name in [
            "config-ui.json",
            "alerts.json",
            "overrides.toml",
            "detect.toml",
        ] {
            assert_eq!(FileClass::of(name), Some(FileClass::Feature), "{name}");
        }
        assert_eq!(FileClass::of("other"), None);
        assert_eq!(FileClass::of(""), None);

        for (index, (name, class)) in CONFIG_FILES.iter().enumerate() {
            assert_ne!(*class, FileClass::Notice, "{name}");
            assert_eq!(FileClass::of(name), Some(*class), "{name}");
            let listed_before = CONFIG_FILES[..index].iter().any(|(other, _)| other == name);
            assert!(listed_before.not(), "{name}");
        }
    }

    /// Goal: safe mode follows control files only. Method: build the health with no
    /// problem, a feature problem, and a control problem, and check the flag for each.
    #[test]
    fn safe_mode_needs_a_control_file_problem() {
        assert!(ConfigHealth::new(Vec::new()).safe_mode().not());
        let feature_only = ConfigHealth::new(vec![problem("alerts.json")]);
        assert!(feature_only.safe_mode().not());
        assert_eq!(feature_only.problems().len(), 1);
        let with_control = ConfigHealth::new(vec![problem("alerts.json"), problem("modes.json")]);
        assert!(with_control.safe_mode());
    }

    /// Goal: pin the JSON a client reads from the health check. Method: serialize one
    /// problem of each class and compare the fields.
    #[test]
    fn problem_serializes_with_a_snake_case_class() {
        let json = serde_json::to_value(problem("modes.json")).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "name": "modes.json",
                "path": "modes.json",
                "class": "control",
                "error": "broken",
            })
        );
        for (class, text) in [
            (FileClass::Feature, "feature"),
            (FileClass::Notice, "notice"),
        ] {
            assert_eq!(serde_json::to_value(class).unwrap(), text);
        }
    }

    /// Goal: a notice is reported but never blocks its file or enters safe mode.
    /// Method: build the health with one notice and query it.
    #[test]
    fn a_notice_is_listed_but_blocks_nothing() {
        let mut notice = problem("calibrations.json");
        notice.class = FileClass::Notice;
        let health = ConfigHealth::new(vec![notice]);
        assert_eq!(health.problems().len(), 1);
        assert!(health.safe_mode().not());
        assert!(health.problem_at(Path::new("calibrations.json")).is_none());
        assert!(health.ensure_usable(Path::new("calibrations.json")).is_ok());
    }

    /// Goal: only the file with a problem is refused, with the typed error that
    /// names it. Method: look up a broken path and a healthy one.
    #[test]
    fn ensure_usable_refuses_only_the_broken_path() {
        let health = ConfigHealth::new(vec![problem("alerts.json")]);
        assert!(health.problem_at(Path::new("alerts.json")).is_some());
        assert!(health.problem_at(Path::new("modes.json")).is_none());
        assert!(health.ensure_usable(Path::new("modes.json")).is_ok());
        let err = health.ensure_usable(Path::new("alerts.json")).unwrap_err();
        let CCError::ConfigFileInvalid { msg } = err else {
            panic!("expected ConfigFileInvalid, got {err:?}");
        };
        assert!(msg.contains("alerts.json"));
        assert!(ConfigHealth::default()
            .ensure_usable(Path::new("alerts.json"))
            .is_ok());
    }

    /// Goal: only an invalid config.toml leaves the daemon without devices. Method: ask
    /// for no problem, the other control files, and config.toml.
    #[test]
    fn devices_are_absent_only_for_config_toml() {
        assert!(ConfigHealth::default().devices_absent().not());
        let monitored = ConfigHealth::new(vec![
            problem("modes.json"),
            problem("calibrations.json"),
            problem("alerts.json"),
        ]);
        assert!(monitored.safe_mode());
        assert!(monitored.devices_absent().not());
        let absent = ConfigHealth::new(vec![problem("alerts.json"), problem("config.toml")]);
        assert!(absent.devices_absent());
    }

    /// Goal: a store file carries the verdict startup reached for its path. Method:
    /// build one for a broken path and one for a healthy path from the same health.
    #[test]
    fn store_file_refuses_only_when_its_path_is_broken() {
        let health = ConfigHealth::new(vec![problem("modes.json")]);
        let broken = StoreFile::new(Path::new("modes.json"), &health);
        assert!(broken.is_usable().not());
        assert!(broken.ensure_usable().is_err());
        assert_eq!(broken.path(), Path::new("modes.json"));
        let healthy = StoreFile::new(Path::new("alerts.json"), &health);
        assert!(healthy.is_usable());
        assert!(healthy.ensure_usable().is_ok());
    }

    /// Goal: a store's save replaces a file only while it is as the store last read
    /// or wrote it, so a hand edit is never overwritten. Method: read, save, edit the
    /// file behind the store's back, save again, then put the store's own last write
    /// back and save once more.
    #[test]
    fn store_file_refuses_a_save_over_a_change_on_disk() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("modes.json");
            std::fs::write(&path, "read").unwrap();
            let file = StoreFile::new(&path, &ConfigHealth::default());
            file.record_read("read");

            file.write("first".to_string()).await.unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
            file.write("second".to_string()).await.unwrap();

            std::fs::write(&path, "hand edit").unwrap();
            let err = file.write("third".to_string()).await.unwrap_err();
            assert!(is_changed_on_disk(&err), "{err:?}");
            let Some(CCError::ConfigFileChanged { msg }) = err.downcast_ref::<CCError>() else {
                panic!("expected ConfigFileChanged, got {err:?}");
            };
            assert!(msg.contains("modes.json"), "{msg}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "hand edit");

            std::fs::write(&path, "second").unwrap();
            file.write("fourth".to_string()).await.unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "fourth");
        });
    }

    /// Goal: a removed file counts as a change, and a store that never read its file
    /// saves without a check. Method: remove a read file and save; then save through
    /// a store that read nothing.
    #[test]
    fn store_file_treats_a_removal_as_a_change_and_skips_unread_files() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("alerts.json");
            std::fs::write(&path, "read").unwrap();
            let file = StoreFile::new(&path, &ConfigHealth::default());
            file.record_read("read");
            std::fs::remove_file(&path).unwrap();
            let err = file.write("new".to_string()).await.unwrap_err();
            assert!(is_changed_on_disk(&err), "{err:?}");
            assert!(path.exists().not());

            let unread = StoreFile::new(&path, &ConfigHealth::default());
            unread.write("new".to_string()).await.unwrap();
            std::fs::write(&path, "edited").unwrap();
            // Its own write is now known, so the edit after it is caught.
            assert!(unread.write("again".to_string()).await.is_err());
        });
    }

    /// Goal: saves of one file at once never take each other's write for a change on
    /// disk. Method: run several saves concurrently, then one more.
    #[test]
    fn store_file_saves_at_once_do_not_refuse_each_other() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("calibrations.json");
            std::fs::write(&path, "read").unwrap();
            let file = StoreFile::new(&path, &ConfigHealth::default());
            file.record_read("read");

            let saves = (0..8).map(|index| file.write(format!("save {index}")));
            for result in futures_util::future::join_all(saves).await {
                result.unwrap();
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "save 7");
            file.write("after".to_string()).await.unwrap();
        });
    }

    /// Goal: a save that starts while another's write has landed on disk, but is not
    /// yet recorded, is not refused. Without the write lock it compares against the
    /// old digest and is. Method: poll the first save by hand until its write is on
    /// disk, start the second, then finish both. Gated: waits on the blocking pool
    /// with a real-time bound.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn store_file_save_waits_for_a_write_in_flight() {
        use futures_util::FutureExt;
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("modes.json");
            std::fs::write(&path, "read").unwrap();
            let file = StoreFile::new(&path, &ConfigHealth::default());
            file.record_read("read");

            let mut first = Box::pin(file.write("first".to_string()));
            let mut landed = false;
            for _ in 0..10_000 {
                assert!(first.as_mut().now_or_never().is_none(), "finished too soon");
                std::thread::sleep(std::time::Duration::from_millis(1));
                if std::fs::read_to_string(&path).unwrap() == "first" {
                    landed = true;
                    break;
                }
            }
            assert!(landed, "the first write never reached the disk");

            let mut second = Box::pin(file.write("second".to_string()));
            assert!(second.as_mut().now_or_never().is_none());
            first.await.unwrap();
            second.await.unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        });
    }

    /// Goal: a save takes the due backup first, so it holds the file as it was before
    /// the save, and a refused save takes none. Method: save through a store with a
    /// backup due, read the backup; then edit the file by hand and save again.
    #[test]
    fn store_file_backs_up_the_old_file_before_a_write() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("modes.json");
            let old = "{\"modes\":[],\"order\":[]}";
            std::fs::write(&path, old).unwrap();
            let backups_dir = dir.path().join("backups");
            let backups = Rc::new(AutoBackups::new(dir.path(), &backups_dir));
            let file = StoreFile::new(&path, &ConfigHealth::default()).with_backups(Some(backups));
            file.record_read(old);

            file.write("{\"modes\":[],\"order\":[],\"new\":1}".to_string())
                .await
                .unwrap();
            let auto = std::fs::read_dir(backups_dir.join("auto"))
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .collect::<Vec<_>>();
            assert_eq!(auto.len(), 1);
            assert_eq!(
                std::fs::read_to_string(auto[0].join("modes.json")).unwrap(),
                old
            );

            // A fresh clock, so a backup is due, over a valid hand edit it could take.
            let backups = Rc::new(AutoBackups::new(dir.path(), &backups_dir));
            let stale = StoreFile::new(&path, &ConfigHealth::default()).with_backups(Some(backups));
            stale.record_read(old);
            std::fs::write(&path, "{\"modes\":[],\"order\":[],\"hand\":1}").unwrap();
            let err = stale.write("{}".to_string()).await.unwrap_err();
            assert!(is_changed_on_disk(&err), "{err:?}");
            assert_eq!(
                std::fs::read_dir(backups_dir.join("auto")).unwrap().count(),
                1
            );
        });
    }

    /// Goal: an invalid file is refused before it is even compared, and is left as it
    /// is. Method: save through a store whose file startup found invalid.
    #[test]
    fn store_file_never_writes_an_invalid_file() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("modes.json");
            std::fs::write(&path, "{ broken").unwrap();
            let mut broken = problem("modes.json");
            broken.path.clone_from(&path);
            let file = StoreFile::new(&path, &ConfigHealth::new(vec![broken]));
            let err = file.write("{}".to_string()).await.unwrap_err();
            assert!(matches!(
                err.downcast_ref::<CCError>(),
                Some(CCError::ConfigFileInvalid { .. })
            ));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
        });
    }

    /// Goal: the three on-disk states are told apart. Method: read a missing path, a
    /// 0-byte file, a whitespace-only file and a file with contents.
    #[test]
    fn read_stored_tells_missing_blank_and_present_apart() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file.json");
            assert_eq!(read_stored(&path).await.unwrap(), Stored::Missing);
            for blank in ["", " \n\t"] {
                std::fs::write(&path, blank).unwrap();
                assert_eq!(read_stored(&path).await.unwrap(), Stored::Blank);
            }
            std::fs::write(&path, "{}").unwrap();
            assert_eq!(
                read_stored(&path).await.unwrap(),
                Stored::Present("{}".to_string())
            );
        });
    }

    /// Goal: a missing or empty file gets the default. Method: run `read_or_init` on
    /// each and check the returned contents and the file both hold the default.
    #[test]
    fn read_or_init_writes_the_default_when_missing_or_blank() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file.json");
            let contents = read_or_init(&path, DEFAULT).await.unwrap();
            assert_eq!(contents.as_bytes(), DEFAULT);
            assert_eq!(std::fs::read(&path).unwrap(), DEFAULT);
            std::fs::write(&path, " \n").unwrap();
            let contents = read_or_init(&path, DEFAULT).await.unwrap();
            assert_eq!(contents.as_bytes(), DEFAULT);
            assert_eq!(std::fs::read(&path).unwrap(), DEFAULT);
        });
    }

    /// Goal: existing contents, valid or not, are returned and never replaced.
    /// Method: run `read_or_init` on a file holding junk text and compare the bytes.
    #[test]
    fn read_or_init_keeps_present_contents() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file.json");
            std::fs::write(&path, "{ not json").unwrap();
            let contents = read_or_init(&path, DEFAULT).await.unwrap();
            assert_eq!(contents, "{ not json");
            assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
        });
    }

    /// Goal: a file that exists but cannot be read is an error, not a reason to
    /// write defaults. Method: run `read_or_init` on invalid UTF-8 and on a
    /// directory, and check the call fails and the target is byte-identical.
    #[test]
    fn read_or_init_fails_and_keeps_an_unreadable_file() {
        cc_fs::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file.json");
            std::fs::write(&path, UNREADABLE).unwrap();
            assert!(read_stored(&path).await.is_err());
            assert!(read_or_init(&path, DEFAULT).await.is_err());
            assert_eq!(std::fs::read(&path).unwrap(), UNREADABLE);

            let dir_path = dir.path().join("dir.json");
            std::fs::create_dir(&dir_path).unwrap();
            assert!(read_or_init(&dir_path, DEFAULT).await.is_err());
            assert!(dir_path.is_dir());
        });
    }
}

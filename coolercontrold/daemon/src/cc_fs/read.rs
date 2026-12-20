// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use crate::rt;
use anyhow::Result;
use log::debug;
use std::fmt::Display;
use std::fs::ReadDir;
use std::io::{Error, ErrorKind};
use std::ops::Not;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// Upper bound for one sysfs value read by `read_sysfs_value`. Every numeric sysfs value the
/// daemon reads is a short number or flag; 64 bytes covers all of them with headroom.
pub const SYSFS_VALUE_MAX_BYTES: usize = 64;

/// Attempts at a read the kernel aborted before it produced anything. A blocking `pread` sees
/// `EINTR` from a signal handler without `SA_RESTART`, and the restart is ours to make.
pub const INTERRUPTED_READ_ATTEMPTS: u8 = 3;
// The countdown in `pread_reissuing` wraps at zero.
const _: () = assert!(INTERRUPTED_READ_ATTEMPTS > 0);

/// Only `EINTR`, deliberately. This is the per-tick path: a device that is merely slow must not
/// pay a doubled read every tick, which is what the detection re-probe and its wider
/// `cc_fs::is_transient` set are for.
pub fn should_reissue(attempts_left: u8, err: &Error) -> bool {
    attempts_left > 0 && err.kind() == ErrorKind::Interrupted
}

pub fn log_reissue(path: &Path, attempts_left: u8) {
    debug!(
        "sysfs read at {} was interrupted, re-issuing ({attempts_left} of \
         {INTERRUPTED_READ_ATTEMPTS} attempts left)",
        path.display()
    );
}

pub fn log_reissue_exhausted(path: &Path) {
    debug!(
        "sysfs read at {} still interrupted after {INTERRUPTED_READ_ATTEMPTS} attempts, giving up",
        path.display()
    );
}

/// A fixed stack buffer avoids the per-read heap work of `read_sysfs` (Vec growth, UTF-8 pass,
/// String) on the per-tick sensor path.
#[derive(Debug)]
pub struct SysfsValue {
    buf: [u8; SYSFS_VALUE_MAX_BYTES],
    len: usize,
}

impl SysfsValue {
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        debug_assert!(self.len <= SYSFS_VALUE_MAX_BYTES);
        &self.buf[..self.len]
    }

    #[must_use]
    pub fn trimmed(&self) -> &[u8] {
        self.as_bytes().trim_ascii()
    }

    pub fn trimmed_str(&self) -> Result<&str> {
        std::str::from_utf8(self.trimmed())
            .map_err(|err| Error::new(ErrorKind::InvalidData, err.to_string()).into())
    }

    /// Errors are `InvalidData` `io::Error`s, which callers downcast for. A full buffer errors: the
    /// value may be cut off and must not parse to a wrong number.
    pub fn parse<T: FromStr>(&self) -> Result<T>
    where
        T::Err: Display,
    {
        if self.len == SYSFS_VALUE_MAX_BYTES {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("sysfs value exceeds {SYSFS_VALUE_MAX_BYTES} bytes, possibly truncated"),
            )
            .into());
        }
        self.trimmed_str()?
            .parse::<T>()
            .map_err(|err| Error::new(ErrorKind::InvalidData, err.to_string()).into())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Only tests call this today; it exists because a pub `len` demands it (clippy).
    #[allow(dead_code)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// A value of no bytes. It fails to parse, so as a placeholder it cannot pass for a reading.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            buf: [0; SYSFS_VALUE_MAX_BYTES],
            len: 0,
        }
    }

    #[must_use]
    pub fn from_read(buf: [u8; SYSFS_VALUE_MAX_BYTES], len: usize) -> Self {
        assert!(len <= SYSFS_VALUE_MAX_BYTES);
        Self { buf, len }
    }

    #[cfg(test)]
    #[must_use]
    pub fn from_bytes(contents: &[u8]) -> Self {
        assert!(contents.len() <= SYSFS_VALUE_MAX_BYTES);
        let mut buf = [0u8; SYSFS_VALUE_MAX_BYTES];
        buf[..contents.len()].copy_from_slice(contents);
        Self {
            buf,
            len: contents.len(),
        }
    }
}

/// Contents beyond `SYSFS_VALUE_MAX_BYTES` are cut off; `SysfsValue::parse` rejects a full buffer.
/// Serves `DeviceIo::Inline`: tests, and devices whose IO worker did not start.
pub async fn read_sysfs_value(path: impl AsRef<Path>) -> Result<SysfsValue> {
    let path = path.as_ref().to_path_buf();
    rt::spawn_blocking(move || read_sysfs_value_blocking(&path)).await?
}

/// Blocking, for a device's IO thread, which has no runtime.
pub fn read_sysfs_value_blocking(path: &Path) -> Result<SysfsValue> {
    let file = std::fs::File::open(path)?;
    let mut buf = [0u8; SYSFS_VALUE_MAX_BYTES];
    let mut len = 0;
    let mut attempts = INTERRUPTED_READ_ATTEMPTS;
    // Bounded on both axes: every pass reads at least one byte, ends the read, or spends one of
    // `INTERRUPTED_READ_ATTEMPTS`, so passes are capped at the sum of the two.
    while len < SYSFS_VALUE_MAX_BYTES {
        match pread_reissuing(path, &file, &mut buf[len..], len as u64, &mut attempts)? {
            0 => break,
            bytes_read => len += bytes_read,
        }
    }
    debug_assert!(len <= SYSFS_VALUE_MAX_BYTES);
    Ok(SysfsValue { buf, len })
}

/// Most bytes a one-shot attribute read keeps. sysfs hands out at most one page per attribute, and
/// the largest page size Linux runs with is 64 KiB.
pub const ATTRIBUTE_MAX_BYTES: usize = 64 * 1024;

/// Reads a whole attribute as blocking calls, for a device's IO thread, which has no runtime: text
/// such as labels and `uevent`, or a binary page such as SCSI VPD.
///
/// # Errors
///
/// The open or read error, or `FileTooLarge` past `ATTRIBUTE_MAX_BYTES`.
pub fn read_bytes_blocking(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path)?;
    let mut contents = Vec::new();
    // One past the cap, so a file longer than it is told apart from one exactly at it. `read_to_end`
    // re-issues an interrupted read itself.
    let limit = u64::try_from(ATTRIBUTE_MAX_BYTES)? + 1;
    let read = file.take(limit).read_to_end(&mut contents)?;
    debug_assert_eq!(read, contents.len());
    if read > ATTRIBUTE_MAX_BYTES {
        return Err(Error::new(
            ErrorKind::FileTooLarge,
            format!("{} exceeds {ATTRIBUTE_MAX_BYTES} bytes", path.display()),
        )
        .into());
    }
    Ok(contents)
}

/// An interrupted `pread` read nothing, so it is re-issued at once.
///
/// # Errors
///
/// The read's error, once it is not worth re-issuing or `attempts` is spent.
pub fn pread_reissuing(
    path: &Path,
    file: &std::fs::File,
    buf: &mut [u8],
    offset: u64,
    attempts: &mut u8,
) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt;
    // Bounded by `attempts`, which drops by one per failure and returns the error at zero.
    loop {
        match file.read_at(buf, offset) {
            Ok(len) => {
                debug_assert!(len <= buf.len());
                return Ok(len);
            }
            Err(err) => {
                debug_assert!(*attempts > 0);
                *attempts -= 1;
                if should_reissue(*attempts, &err).not() {
                    if err.kind() == ErrorKind::Interrupted {
                        log_reissue_exhausted(path);
                    }
                    return Err(err);
                }
                log_reissue(path, *attempts);
            }
        }
    }
}

/// Tests only, to check what a write left behind: the daemon's own text reads (names, labels,
/// serials) go through a device worker, `DeviceIo::read_text`.
#[cfg(test)]
pub async fn read_sysfs(path: impl AsRef<Path>) -> Result<String> {
    Ok(tokio::fs::read_to_string(path).await?)
}

pub async fn read_txt(path: impl AsRef<Path>) -> Result<String> {
    Ok(tokio::fs::read_to_string(path).await?)
}

pub async fn read_bytes(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    Ok(tokio::fs::read(path).await?)
}

pub async fn read_image(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    Ok(tokio::fs::read(path).await?)
}

/// Sync `std::fs` wrapper: call it sparingly.
pub fn read_dir(path: impl AsRef<Path>) -> Result<ReadDir> {
    Ok(std::fs::read_dir(path)?)
}

/// Sync `std::fs` wrapper: call it sparingly.
pub fn read_link(path: impl AsRef<Path>) -> Result<PathBuf> {
    Ok(std::fs::read_link(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "gated-tests")]
    use std::ops::Not;

    /// A real `EINTR` needs a driver that sleeps interruptibly inside its sysfs read and cannot be
    /// produced from a regular file, so this exercises the policy directly.
    #[test]
    fn an_interrupted_read_is_reissued_while_attempts_remain() {
        let interrupted = Error::from(ErrorKind::Interrupted);
        assert!(should_reissue(INTERRUPTED_READ_ATTEMPTS - 1, &interrupted));
        assert!(should_reissue(1, &interrupted));
    }

    #[test]
    fn the_last_attempt_does_not_reissue() {
        let interrupted = Error::from(ErrorKind::Interrupted);
        assert!(should_reissue(0, &interrupted).not());
    }

    #[test]
    fn other_failures_are_not_reissued() {
        for kind in [
            ErrorKind::NotFound,
            ErrorKind::Unsupported,
            ErrorKind::PermissionDenied,
            ErrorKind::TimedOut,
            ErrorKind::WouldBlock,
            ErrorKind::InvalidData,
        ] {
            let err = Error::from(kind);
            assert!(
                should_reissue(INTERRUPTED_READ_ATTEMPTS, &err).not(),
                "{kind:?} must not be re-issued"
            );
        }
    }

    #[test]
    fn a_blocking_attribute_read_returns_the_whole_file() {
        let dir = tempfile::tempdir().unwrap();
        let uevent = "DRIVER=nvme\nPCI_ID=144D:A80A\nPCI_SUBSYS_ID=144D:A801\nMODALIAS=pci:v0\n";
        assert!(uevent.len() > SYSFS_VALUE_MAX_BYTES);
        let text = dir.path().join("uevent");
        std::fs::write(&text, uevent).unwrap();
        let binary = dir.path().join("vpd_pg80");
        std::fs::write(&binary, [0x80, 0x00, 0x01, b'S']).unwrap();
        let full = dir.path().join("full");
        std::fs::write(&full, vec![b'x'; ATTRIBUTE_MAX_BYTES]).unwrap();

        assert_eq!(read_bytes_blocking(&text).unwrap(), uevent.as_bytes());
        assert_eq!(
            read_bytes_blocking(&binary).unwrap(),
            [0x80, 0x00, 0x01, b'S']
        );
        assert_eq!(
            read_bytes_blocking(&full).unwrap().len(),
            ATTRIBUTE_MAX_BYTES
        );
    }

    #[test]
    fn a_blocking_attribute_read_refuses_past_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let long = dir.path().join("long");
        std::fs::write(&long, vec![b'x'; ATTRIBUTE_MAX_BYTES + 1]).unwrap();

        let too_large = read_bytes_blocking(&long).unwrap_err();
        let missing = read_bytes_blocking(&dir.path().join("absent")).unwrap_err();

        assert_eq!(
            too_large.downcast_ref::<Error>().unwrap().kind(),
            ErrorKind::FileTooLarge
        );
        assert_eq!(
            missing.downcast_ref::<Error>().unwrap().kind(),
            ErrorKind::NotFound
        );
    }

    #[test]
    fn read_sysfs_returns_exact_contents() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let cases = [
                ("long", "1234567890\n"),
                ("short", "42\n"),
                ("no_newline", "0"),
                ("byte", "255\n"),
            ];
            for (name, contents) in cases {
                std::fs::write(dir.path().join(name), contents).unwrap();
            }
            for (name, contents) in cases {
                let read = read_sysfs(dir.path().join(name)).await.unwrap();
                assert_eq!(
                    read,
                    contents,
                    "read_sysfs returned wrong bytes for {name} (len {} vs {})",
                    read.len(),
                    contents.len()
                );
            }
        });
    }

    /// A real sysfs file (kernfs) reports size 4096 and is generated per read, which a regular
    /// tempfile does not reproduce. Skips when /sys has no readable hwmon input (e.g. a CI sandbox).
    /// Gated because its coverage varies with the build host's hwmon.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn read_sysfs_real_file_has_no_stale_tail() {
        crate::rt::test_runtime(async {
            let Some(path) = first_readable_hwmon_input() else {
                eprintln!("no readable hwmon *_input found; skipping sysfs read test");
                return;
            };
            let read = read_sysfs(&path).await.unwrap();
            assert!(
                read.len() < 64,
                "sysfs read returned a stale/garbage tail: len {} for {}",
                read.len(),
                path.display()
            );
            assert!(
                read.trim().parse::<i64>().is_ok(),
                "sysfs value did not parse cleanly: {read:?} for {}",
                path.display()
            );
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn read_sysfs_concurrent_reads_are_not_cross_contaminated() {
        crate::rt::test_runtime(async {
            const N: usize = 256;
            let dir = tempfile::tempdir().unwrap();
            let mut expected = Vec::with_capacity(N);
            for i in 0..N {
                let contents = format!("{}\n", "9".repeat((i % 17) + 1));
                std::fs::write(dir.path().join(i.to_string()), &contents).unwrap();
                expected.push(contents);
            }
            let results: std::rc::Rc<std::cell::RefCell<Vec<Option<String>>>> =
                std::rc::Rc::new(std::cell::RefCell::new(vec![None; N]));
            moro_local::async_scope!(|scope| {
                for i in 0..N {
                    let base = dir.path().to_path_buf();
                    let results = std::rc::Rc::clone(&results);
                    scope.spawn(async move {
                        let read = read_sysfs(base.join(i.to_string())).await.unwrap();
                        results.borrow_mut()[i] = Some(read);
                    });
                }
            })
            .await;
            let results = results.borrow();
            for i in 0..N {
                assert_eq!(
                    results[i].as_deref(),
                    Some(expected[i].as_str()),
                    "concurrent read {i} mismatched (cross-contaminated buffer?)"
                );
            }
        });
    }

    #[test]
    fn read_sysfs_value_returns_exact_contents() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let cases = [
                ("long", "1234567890\n"),
                ("short", "42\n"),
                ("no_newline", "0"),
                ("byte", "255\n"),
            ];
            for (name, contents) in cases {
                std::fs::write(dir.path().join(name), contents).unwrap();
            }
            for (name, contents) in cases {
                let value = read_sysfs_value(dir.path().join(name)).await.unwrap();
                assert_eq!(
                    value.as_bytes(),
                    contents.as_bytes(),
                    "read_sysfs_value returned wrong bytes for {name} (len {} vs {})",
                    value.len(),
                    contents.len()
                );
            }
        });
    }

    /// Callers downcast for the `InvalidData` io error kind.
    #[test]
    fn read_sysfs_value_parse_trims_and_types() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let write = |name: &str, contents: &[u8]| {
                std::fs::write(dir.path().join(name), contents).unwrap();
                dir.path().join(name)
            };
            let value = read_sysfs_value(write("millideg", b"45000\n"))
                .await
                .unwrap();
            assert_eq!(value.parse::<i32>().unwrap(), 45000);
            assert_eq!(value.parse::<u32>().unwrap(), 45000);
            assert_eq!(value.parse::<u64>().unwrap(), 45000);
            assert!((value.parse::<f64>().unwrap() - 45000.0).abs() < f64::EPSILON);
            let value = read_sysfs_value(write("spaced", b" 42 \n")).await.unwrap();
            assert_eq!(value.parse::<u8>().unwrap(), 42);
            let value = read_sysfs_value(write("zero", b"0")).await.unwrap();
            assert_eq!(value.parse::<u8>().unwrap(), 0);
            let value = read_sysfs_value(write("negative", b"-2000\n"))
                .await
                .unwrap();
            assert_eq!(value.parse::<i32>().unwrap(), -2000);
            for (name, contents) in [
                ("empty", b"".as_slice()),
                ("garbage", b"not-a-number\n".as_slice()),
                ("non_utf8", &[0xFF, 0xFE, 0x0A]),
            ] {
                let value = read_sysfs_value(write(name, contents)).await.unwrap();
                assert_eq!(value.is_empty(), contents.is_empty());
                let err = value.parse::<i32>().unwrap_err();
                let io_err = err.downcast_ref::<Error>().unwrap();
                assert_eq!(
                    io_err.kind(),
                    ErrorKind::InvalidData,
                    "wrong error kind for {name}"
                );
            }
        });
    }

    /// Each case adds a newline: 62 digits is 63 bytes and parses, while 64 or more bytes fill the
    /// buffer and are rejected as possibly truncated.
    #[test]
    fn read_sysfs_value_boundary_lengths() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let cases = [
                ("fits", 62, true),
                ("exact", SYSFS_VALUE_MAX_BYTES, false),
                ("over", 100, false),
            ];
            for (name, digit_count, parses) in cases {
                let contents = format!("{}\n", "7".repeat(digit_count));
                std::fs::write(dir.path().join(name), &contents).unwrap();
                let value = read_sysfs_value(dir.path().join(name)).await.unwrap();
                assert!(value.len() <= SYSFS_VALUE_MAX_BYTES);
                // f64 accepts any digit-string length, so only the buffer boundary decides.
                assert_eq!(
                    value.parse::<f64>().is_ok(),
                    parses,
                    "unexpected parse result for {name} ({digit_count} digits)"
                );
            }
        });
    }

    #[test]
    fn read_sysfs_value_blocking_matches_the_async_reader() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let cases = [
                ("short", "42\n".to_owned()),
                ("no_newline", "0".to_owned()),
                ("fits", format!("{}\n", "7".repeat(62))),
                ("exact", format!("{}\n", "7".repeat(SYSFS_VALUE_MAX_BYTES))),
                ("over", format!("{}\n", "7".repeat(100))),
            ];
            for (name, contents) in &cases {
                let path = dir.path().join(name);
                std::fs::write(&path, contents).unwrap();
                let blocking = read_sysfs_value_blocking(&path).unwrap();
                let pooled = read_sysfs_value(&path).await.unwrap();
                assert_eq!(
                    blocking.as_bytes(),
                    pooled.as_bytes(),
                    "bytes differ for {name}"
                );
            }
            let missing = dir.path().join("missing");
            let blocking = read_sysfs_value_blocking(&missing).unwrap_err();
            let pooled = read_sysfs_value(&missing).await.unwrap_err();
            let kind = |err: &anyhow::Error| err.downcast_ref::<Error>().map(Error::kind);
            assert_eq!(kind(&blocking), Some(ErrorKind::NotFound));
            assert_eq!(kind(&blocking), kind(&pooled));
        });
    }

    /// `verify_file_exists` (custom sensors) and the kernel-refusal check (fans) downcast for
    /// `NotFound`.
    #[test]
    fn read_sysfs_value_notfound_downcasts() {
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let err = read_sysfs_value(dir.path().join("missing"))
                .await
                .unwrap_err();
            let found = err.chain().any(|cause| {
                cause
                    .downcast_ref::<Error>()
                    .is_some_and(|io_err| io_err.kind() == ErrorKind::NotFound)
            });
            assert!(found, "NotFound io::Error not in chain: {err:?}");
        });
    }

    /// Stack buffers make cross-contamination impossible by construction; this guards the fan-out.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn read_sysfs_value_concurrent_reads_are_not_cross_contaminated() {
        crate::rt::test_runtime(async {
            const N: usize = 256;
            let dir = tempfile::tempdir().unwrap();
            let mut expected = Vec::with_capacity(N);
            for i in 0..N {
                let contents = format!("{}\n", "9".repeat((i % 17) + 1));
                std::fs::write(dir.path().join(i.to_string()), &contents).unwrap();
                expected.push(contents);
            }
            let results: std::rc::Rc<std::cell::RefCell<Vec<Option<Vec<u8>>>>> =
                std::rc::Rc::new(std::cell::RefCell::new(vec![None; N]));
            moro_local::async_scope!(|scope| {
                for i in 0..N {
                    let base = dir.path().to_path_buf();
                    let results = std::rc::Rc::clone(&results);
                    scope.spawn(async move {
                        let value = read_sysfs_value(base.join(i.to_string())).await.unwrap();
                        results.borrow_mut()[i] = Some(value.as_bytes().to_vec());
                    });
                }
            })
            .await;
            let results = results.borrow();
            for i in 0..N {
                assert_eq!(
                    results[i].as_deref(),
                    Some(expected[i].as_bytes()),
                    "concurrent read {i} mismatched (cross-contaminated buffer?)"
                );
            }
        });
    }

    /// Gated and skipping as `read_sysfs_real_file_has_no_stale_tail`.
    #[test]
    #[cfg(feature = "gated-tests")]
    fn read_sysfs_value_real_file_has_no_stale_tail() {
        crate::rt::test_runtime(async {
            let Some(path) = first_readable_hwmon_input() else {
                eprintln!("no readable hwmon *_input found; skipping sysfs value read test");
                return;
            };
            let value = read_sysfs_value(&path).await.unwrap();
            assert!(
                value.len() < SYSFS_VALUE_MAX_BYTES,
                "sysfs value read returned a stale/garbage tail: len {} for {}",
                value.len(),
                path.display()
            );
            assert!(
                value.parse::<i64>().is_ok(),
                "sysfs value did not parse cleanly: {:?} for {}",
                value.as_bytes(),
                path.display()
            );
        });
    }

    #[cfg(feature = "gated-tests")]
    fn first_readable_hwmon_input() -> Option<std::path::PathBuf> {
        let hwmons = std::fs::read_dir("/sys/class/hwmon").ok()?;
        for hwmon in hwmons.flatten() {
            let Ok(files) = std::fs::read_dir(hwmon.path()) else {
                continue;
            };
            for file in files.flatten() {
                let name = file.file_name();
                let name = name.to_string_lossy();
                let is_input = (name.starts_with("fan") || name.starts_with("temp"))
                    && name.ends_with("_input");
                if is_input.not() {
                    continue;
                }
                // Many inputs open but return ENODATA on read (idle fan tach, disabled
                // sensor). Require a clean numeric stdlib read so the test targets a
                // genuinely readable input, not merely an openable one.
                let Ok(contents) = std::fs::read_to_string(file.path()) else {
                    continue;
                };
                if contents.len() < 64 && contents.trim().parse::<i64>().is_ok() {
                    return Some(file.path());
                }
            }
        }
        None
    }
}

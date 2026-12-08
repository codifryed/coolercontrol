// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Re-probing for the one-shot hwmon detection pass.
//!
//! Detection and polling have opposite failure semantics. Polling absorbs a failed read; the
//! channel is never removed. Detection gets one read, and a channel it gives up on is gone for
//! the session, since nothing re-probes. So detection re-reads a failure that may not be real.

use crate::cc_fs;
use crate::rt;
use anyhow::Result;
use log::debug;
use std::ops::Not;
use std::path::Path;
use std::time::Duration;

/// Passes over one attribute during detection before the channel is given up on.
const DETECT_PROBE_PASSES: u8 = 3;
const _: () = assert!(DETECT_PROBE_PASSES > 0);

/// Wait between detection passes. A USB HID driver that just timed out over its own bounded wait
/// needs more than an immediate re-issue to recover.
const DETECT_PROBE_DELAY: Duration = Duration::from_millis(150);

/// Gating on `cc_fs::is_transient` is what bounds startup: the ordinary "not readable" errnos are
/// not transient, so a board full of unreadable attributes pays one read each and no delay.
pub async fn read_until_ok<T>(path: &Path, mut read: impl AsyncFnMut() -> Result<T>) -> Result<T> {
    let mut passes = DETECT_PROBE_PASSES;
    // Bounded by `passes`, which drops by one per failure and returns the error at zero.
    let err = loop {
        let err = match read().await {
            Ok(value) => return Ok(value),
            Err(err) => err,
        };
        debug_assert!(passes > 0);
        passes -= 1;
        if passes == 0 || cc_fs::is_transient(&err).not() {
            break err;
        }
        debug!(
            "Transient failure reading {}, re-probing: {err}",
            path.display()
        );
        rt::sleep(DETECT_PROBE_DELAY).await;
    };
    Err(err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Error;

    fn transient() -> anyhow::Error {
        Error::from_raw_os_error(nix::libc::EINTR).into()
    }

    #[test]
    fn a_transient_failure_is_re_probed() {
        cc_fs::test_runtime(async {
            let calls = Cell::new(0_u8);
            let readable = read_until_ok(
                Path::new("/sys/class/hwmon/hwmon4/temp1_input"),
                async || {
                    calls.set(calls.get() + 1);
                    if calls.get() == 1 {
                        Err(transient())
                    } else {
                        Ok(42_u8)
                    }
                },
            )
            .await
            .is_ok();
            assert!(readable);
            assert_eq!(calls.get(), 2, "the probe did not re-read");
        });
    }

    /// Unbounded, a device that is genuinely gone would stall startup.
    #[test]
    fn re_probing_is_bounded_by_the_pass_budget() {
        cc_fs::test_runtime(async {
            let calls = Cell::new(0_u8);
            let readable = read_until_ok(
                Path::new("/sys/class/hwmon/hwmon4/temp1_input"),
                async || {
                    calls.set(calls.get() + 1);
                    Err::<u8, _>(transient())
                },
            )
            .await
            .is_ok();
            assert!(readable.not());
            assert_eq!(calls.get(), DETECT_PROBE_PASSES);
        });
    }

    #[test]
    fn a_non_transient_failure_is_not_re_probed() {
        cc_fs::test_runtime(async {
            let calls = Cell::new(0_u8);
            let readable = read_until_ok(
                Path::new("/sys/class/hwmon/hwmon4/temp1_input"),
                async || {
                    calls.set(calls.get() + 1);
                    Err::<u8, _>(Error::from_raw_os_error(nix::libc::ENODATA).into())
                },
            )
            .await
            .is_ok();
            assert!(readable.not());
            assert_eq!(calls.get(), 1, "an unreadable attribute was re-probed");
        });
    }
}

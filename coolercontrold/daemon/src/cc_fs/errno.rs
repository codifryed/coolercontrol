// SPDX-FileCopyrightText: 2024 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use nix::libc;

pub fn raw_errno(err: &anyhow::Error) -> Option<i32> {
    err.downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::raw_os_error)
}

/// Errnos that mean the read did not happen and another try may succeed, never that the attribute
/// is unreadable.
///
/// `EINTR` is the one that matters: a driver that sleeps interruptibly inside its sysfs read
/// returns `-ERESTARTSYS`, which a signal handler without `SA_RESTART` turns into `EINTR` rather
/// than a restart. `EIO` is deliberately absent, being ambiguous and often permanent.
///
/// The hot read path retries only `EINTR`. This wider set is for one-shot detection, where giving
/// up costs a channel for the whole session.
pub fn is_transient(err: &anyhow::Error) -> bool {
    // EWOULDBLOCK is EAGAIN on Linux, so one arm covers both.
    matches!(
        raw_errno(err),
        Some(libc::EINTR | libc::ETIMEDOUT | libc::EAGAIN | libc::EBUSY)
    )
}

/// Errnos of a failed fan write that another try may get through: another driver, ACPI or the EC
/// held the chip, or for `EINTR`, a signal cut the write short.
///
/// `EIO` and `ENXIO` are ambiguous, but a repeated write is harmless and a missed one leaves the
/// fan at its old speed. `ETIMEDOUT` is absent: the driver has already waited, for seconds on USB.
/// A device that never answered carries no errno, so it is never retried either.
pub fn is_retryable_write(err: &anyhow::Error) -> bool {
    matches!(
        raw_errno(err),
        Some(libc::EBUSY | libc::EAGAIN | libc::EINTR | libc::EIO | libc::ENXIO)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    #[test]
    fn retryable_errnos_are_transient() {
        for errno in [libc::EINTR, libc::ETIMEDOUT, libc::EAGAIN, libc::EBUSY] {
            let err: anyhow::Error = std::io::Error::from_raw_os_error(errno).into();
            assert!(is_transient(&err), "errno {errno} should be retried");
        }
    }

    /// The negative space bounds startup: detection re-probes with a delay, so the ordinary
    /// unreadable errnos must cost nothing, and `get_pwm_duty` must keep treating them as a driver
    /// refusal. The non-io error covers the parse failures that share this path.
    #[test]
    fn unreadable_and_ambiguous_errnos_are_not_transient() {
        for errno in [
            libc::ENOENT,
            libc::EOPNOTSUPP,
            libc::ENODATA,
            libc::EACCES,
            libc::EIO,
            libc::ENODEV,
            libc::EPERM,
        ] {
            let err: anyhow::Error = std::io::Error::from_raw_os_error(errno).into();
            assert!(
                is_transient(&err).not(),
                "errno {errno} must not be retried"
            );
        }
        let parse_err: anyhow::Error = anyhow::anyhow!("invalid digit found in string");
        assert!(is_transient(&parse_err).not());
    }

    #[test]
    fn a_write_refused_by_a_conflict_is_retryable() {
        for errno in [
            libc::EBUSY,
            libc::EAGAIN,
            libc::EINTR,
            libc::EIO,
            libc::ENXIO,
        ] {
            let err: anyhow::Error = std::io::Error::from_raw_os_error(errno).into();
            assert!(is_retryable_write(&err), "errno {errno} should be retried");
        }
    }

    #[test]
    fn a_write_another_try_cannot_change_is_not_retryable() {
        for errno in [
            libc::ETIMEDOUT,
            libc::EINVAL,
            libc::EPERM,
            libc::EACCES,
            libc::ENOENT,
            libc::ENODEV,
            libc::EOPNOTSUPP,
        ] {
            let err: anyhow::Error = std::io::Error::from_raw_os_error(errno).into();
            assert!(
                is_retryable_write(&err).not(),
                "errno {errno} must not be retried"
            );
        }
        for kind in [
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::HostUnreachable,
        ] {
            let unanswered: anyhow::Error = std::io::Error::new(kind, "no answer").into();
            assert!(is_retryable_write(&unanswered).not());
        }
    }
}

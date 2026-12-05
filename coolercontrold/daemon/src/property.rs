// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Shared settings for the property tests.

use proptest::test_runner::{Config, FileFailurePersistence};

/// The config every `proptest!` block uses, as `#![proptest_config(crate::property::config())]`.
///
/// A failing case is saved beside its source file, as `<file>.proptest-regressions`, and
/// replayed first on every later run. Commit those files. Proptest's default folder names each
/// file by its stem only, so `engine/utils.rs` and `repositories/utils.rs` would share one.
///
/// The case count is proptest's default of 256: each property runs in milliseconds, which keeps
/// the CI test job's time where it was. `PROPTEST_CASES` raises it for a local run.
///
/// Properties that filter draws through the API's validators refuse a share of them, so the
/// cap on refused draws grows with the case count rather than staying at proptest's fixed 1024.
pub fn config() -> Config {
    let defaults = Config::default();
    Config {
        failure_persistence: Some(Box::new(FileFailurePersistence::WithSource(
            "proptest-regressions",
        ))),
        max_global_rejects: defaults
            .max_global_rejects
            .max(defaults.cases.saturating_mul(4)),
        ..defaults
    }
}

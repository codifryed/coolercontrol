// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Validates the daemon's config files by parsing each into its owning module's
//! type. Shared by the `check` command (live config) and by restore (the backup
//! being applied), so a hand-edited or restored file that would brick startup is
//! caught before it can.
//!
//! Two files have no daemon-side struct (`config-ui.json`'s schema lives in the
//! UI, `detect.toml`'s parser lives in `cc-detect` and swallows errors), and
//! neither can fail daemon startup, so they get a well-formedness check only.

use std::path::Path;

use crate::config_health::{
    self, ConfigHealth, FileClass, FileProblem, Stored, CONFIG_FILES, CONFIG_FILE_COUNT,
};

/// Config files a check knows how to validate, in display order.
pub const CONFIG_FILE_NAMES: [&str; CONFIG_FILE_COUNT] = {
    let mut names = [""; CONFIG_FILE_COUNT];
    let mut index = 0;
    while index < CONFIG_FILE_COUNT {
        names[index] = CONFIG_FILES[index].0;
        index += 1;
    }
    names
};

/// The validation outcome for a single file.
pub struct FileReport {
    pub name: String,
    /// `None` when valid; the failure message otherwise.
    pub error: Option<String>,
    /// Set at the loader's bar when the file loads but not in full.
    pub notice: Option<String>,
}

/// Validates every known config file present in `dir`. Missing files are skipped
/// (absence is valid: the feature simply has no config). An empty file is valid
/// too: the daemon treats it as missing. Returns one report per present file, in
/// `CONFIG_FILE_NAMES` order.
pub async fn check_dir(dir: &Path) -> Vec<FileReport> {
    check_dir_to(dir, Bar::Strict).await
}

/// Like `check_dir`, at the loader's bar: what the next start accepts.
pub async fn check_dir_loadable(dir: &Path) -> Vec<FileReport> {
    check_dir_to(dir, Bar::Loader).await
}

/// How strictly a file is judged.
#[derive(Clone, Copy)]
enum Bar {
    /// Every entry must parse: the `check` command and restore.
    Strict,
    /// What the daemon's own loaders accept, so a start never refuses a file it can load.
    Loader,
}

async fn check_dir_to(dir: &Path, bar: Bar) -> Vec<FileReport> {
    let mut reports = Vec::with_capacity(CONFIG_FILE_NAMES.len());
    for name in CONFIG_FILE_NAMES {
        let mut notice = None;
        let error = match config_health::read_stored(&dir.join(name)).await {
            Ok(Stored::Missing) => continue,
            Ok(Stored::Blank) => None,
            Ok(Stored::Present(contents)) => {
                let error = validate_named(name, &contents, bar).err();
                if error.is_none() {
                    notice = loader_notice(name, &contents, bar);
                }
                error.map(|err| format!("{err:#}"))
            }
            Err(err) => Some(format!("unreadable: {err:#}")),
        };
        reports.push(FileReport {
            name: name.to_string(),
            error,
            notice,
        });
    }
    reports
}

/// What the loader will drop from a file it accepts. Only the calibrations loader
/// reads entry by entry, so only it can accept a file in part.
fn loader_notice(name: &str, contents: &str, bar: Bar) -> Option<String> {
    let ("calibrations.json", Bar::Loader) = (name, bar) else {
        return None;
    };
    let err = crate::calibration::validate(contents).err()?;
    Some(format!(
        "{err:#}. Entries that cannot be read were dropped; re-calibrate the affected channels."
    ))
}

/// Judges the config files in `dir` once, for the daemon start.
pub async fn check_health(dir: &Path) -> ConfigHealth {
    let reports = check_dir_to(dir, Bar::Loader).await;
    let mut problems = Vec::with_capacity(reports.len());
    for report in reports {
        let (class, error) = match (report.error, report.notice) {
            // Reports name files of the table only. A name without a class would be a
            // defect, and is taken for the costlier class.
            (Some(error), _) => (
                FileClass::of(&report.name).unwrap_or(FileClass::Control),
                error,
            ),
            (None, Some(notice)) => (FileClass::Notice, notice),
            (None, None) => continue,
        };
        problems.push(FileProblem {
            path: dir.join(&report.name),
            class,
            name: report.name,
            error,
        });
    }
    ConfigHealth::new(problems)
}

/// What keeps the daemon from loading `bytes` as the config file `name`, if
/// anything. Judged at the loader's bar, like the start: a file it loads only in
/// part passes. An empty file passes too, as the daemon treats it as missing.
pub fn loader_error(name: &str, bytes: &[u8]) -> Option<String> {
    let Ok(contents) = std::str::from_utf8(bytes) else {
        return Some("unreadable: not UTF-8 text".to_string());
    };
    if contents.trim().is_empty() {
        return None;
    }
    validate_named(name, contents, Bar::Loader)
        .err()
        .map(|err| format!("{err:#}"))
}

/// The files in `reports` that failed, each with why.
pub fn invalid_reports(reports: Vec<FileReport>) -> impl Iterator<Item = (String, String)> {
    reports
        .into_iter()
        .filter_map(|report| Some((report.name, report.error?)))
}

/// True when no present file failed validation.
pub fn all_valid(reports: &[FileReport]) -> bool {
    reports.iter().all(|report| report.error.is_none())
}

/// Dispatches a file to its owning module's validator by name.
fn validate_named(name: &str, contents: &str, bar: Bar) -> anyhow::Result<()> {
    // The loader drops entries it cannot read and keeps the rest.
    if let ("calibrations.json", Bar::Loader) = (name, bar) {
        return crate::calibration::validate_loadable(contents);
    }
    match name {
        "config.toml" => crate::config::Config::validate_str(contents),
        "alerts.json" => crate::alerts::validate(contents),
        "modes.json" => crate::modes::validate(contents),
        "calibrations.json" => crate::calibration::validate(contents),
        "overrides.toml" => crate::overrides::validate(contents),
        // No daemon struct; a syntax check is the strongest bar available.
        "config-ui.json" => validate_well_formed_json(contents),
        "detect.toml" => validate_well_formed_toml(contents),
        _ => Ok(()),
    }
}

fn validate_well_formed_json(contents: &str) -> anyhow::Result<()> {
    serde_json::from_str::<serde_json::Value>(contents)
        .map(|_| ())
        .map_err(|err| anyhow::anyhow!("Not well-formed JSON: {err}"))
}

fn validate_well_formed_toml(contents: &str) -> anyhow::Result<()> {
    contents
        .parse::<toml_edit::DocumentMut>()
        .map(|_| ())
        .map_err(|err| anyhow::anyhow!("Not well-formed TOML: {err}"))
}

/// Validates the live config directory, printing one line per file. Returns
/// whether every present file is valid (the process exit status keys off this).
pub async fn run_check() -> bool {
    let reports = check_dir(crate::paths::config_dir()).await;
    if reports.is_empty() {
        println!("No configuration files found to check.");
        return true;
    }
    for report in &reports {
        match &report.error {
            None => println!("  ok      {}", report.name),
            Some(msg) => println!("  INVALID {} : {msg}", report.name),
        }
    }
    all_valid(&reports)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Not;

    fn write(dir: &Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).unwrap();
    }

    /// Goal: a directory of valid files reports no errors, and each kind of
    /// corruption (bad struct data, malformed JSON, malformed TOML) is flagged on
    /// exactly the offending file while others stay ok. Method: write a mix of
    /// valid and invalid files and assert per-file outcomes.
    #[test]
    fn check_dir_flags_only_invalid_files() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            // Valid files.
            write(dir, "alerts.json", "{\"alerts\":[]}");
            write(dir, "modes.json", "{\"modes\":[],\"order\":[]}");
            write(dir, "overrides.toml", "");
            write(dir, "config-ui.json", "{\"any\":true}");
            // Invalid files.
            write(dir, "calibrations.json", "{ not json");
            write(dir, "detect.toml", "this is = = not toml");

            let reports = check_dir(dir).await;
            let by_name = |n: &str| reports.iter().find(|r| r.name == n).unwrap();

            assert!(by_name("alerts.json").error.is_none());
            assert!(by_name("modes.json").error.is_none());
            assert!(by_name("overrides.toml").error.is_none());
            assert!(by_name("config-ui.json").error.is_none());
            assert!(by_name("calibrations.json").error.is_some());
            assert!(by_name("detect.toml").error.is_some());
            assert!(!all_valid(&reports));
        });
    }

    /// Goal: an unreadable file is invalid, and an empty one is valid because the
    /// daemon treats it as missing. Method: write invalid UTF-8 and 0-byte files
    /// and assert per-file outcomes.
    #[test]
    fn check_dir_flags_unreadable_and_accepts_empty_files() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            std::fs::write(dir.join("modes.json"), [0xff, 0xfe]).unwrap();
            write(dir, "alerts.json", "");
            write(dir, "config-ui.json", " \n");

            let reports = check_dir(dir).await;
            let by_name = |n: &str| reports.iter().find(|r| r.name == n).unwrap();

            let modes_error = by_name("modes.json").error.as_ref().unwrap();
            assert!(modes_error.starts_with("unreadable"));
            assert!(by_name("alerts.json").error.is_none());
            assert!(by_name("config-ui.json").error.is_none());
        });
    }

    /// Goal: the startup health lists only invalid files, with their path and
    /// class, and enters safe mode only for a control file. Method: check a
    /// directory with a broken feature file, then add a broken control file.
    #[test]
    fn check_health_reports_problems_with_class_and_path() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            write(dir, "modes.json", "{\"modes\":[],\"order\":[]}");
            write(dir, "alerts.json", "{ not json");

            let health = check_health(dir).await;
            assert_eq!(health.problems().len(), 1);
            let problem = &health.problems()[0];
            assert_eq!(problem.name, "alerts.json");
            assert_eq!(problem.path, dir.join("alerts.json"));
            assert_eq!(problem.class, FileClass::Feature);
            assert!(problem.error.is_empty().not());
            assert!(health.safe_mode().not());

            write(dir, "calibrations.json", "{ not json");
            let health = check_health(dir).await;
            assert_eq!(health.problems().len(), 2);
            assert!(health.safe_mode());
            // Checking never rewrites what it found.
            let kept = std::fs::read_to_string(dir.join("calibrations.json")).unwrap();
            assert_eq!(kept, "{ not json");
        });
    }

    /// Goal: a calibrations file with one unreadable entry is invalid for `check` but
    /// not for a start, because the loader drops that entry and keeps the rest.
    /// Method: judge the same file at both bars; then malformed JSON and files
    /// without a `calibrations` array, which the loader cannot read either.
    #[test]
    fn startup_accepts_calibrations_the_loader_can_read() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path();
            write(
                dir,
                "calibrations.json",
                "{\"calibrations\":[{\"legacy\":1}]}",
            );
            assert!(all_valid(&check_dir(dir).await).not());
            let health = check_health(dir).await;
            assert!(health.safe_mode().not());
            // The dropped entry is reported, without blocking the file.
            assert_eq!(health.problems().len(), 1);
            assert_eq!(health.problems()[0].class, FileClass::Notice);
            assert!(health.problem_at(&dir.join("calibrations.json")).is_none());

            // Malformed JSON, and shapes that would load as no entries at all.
            for unloadable in [
                "{ not json",
                "{\"calibration\":[]}",
                "{\"calibrations\":null}",
                "[]",
            ] {
                write(dir, "calibrations.json", unloadable);
                let health = check_health(dir).await;
                assert!(health.safe_mode(), "{unloadable}");
                assert!(health.problem_at(&dir.join("calibrations.json")).is_some());
            }
        });
    }

    /// Goal: files absent from the directory are simply not reported (absence is
    /// valid). Method: check an empty directory and assert no reports, all valid.
    #[test]
    fn check_dir_skips_missing_files() {
        crate::rt::test_runtime(async {
            let tmp = tempfile::tempdir().unwrap();
            let reports = check_dir(tmp.path()).await;
            assert!(reports.is_empty());
            assert!(all_valid(&reports));
        });
    }

    /// Goal: judging one file's bytes agrees with the start's bar. Method: pass a
    /// valid file, an empty one, a calibration file the loader reads in part, a
    /// malformed file, and bytes that are not text.
    #[test]
    fn loader_error_judges_bytes_at_the_loader_bar() {
        assert!(loader_error("alerts.json", b"{\"alerts\":[]}").is_none());
        assert!(loader_error("modes.json", b" \n").is_none());
        let partial = b"{\"calibrations\":[{\"legacy\":1}]}";
        assert!(loader_error("calibrations.json", partial).is_none());

        assert!(loader_error("alerts.json", b"{ not json").is_some());
        assert!(loader_error("detect.toml", b"= = not toml").is_some());
        let not_text = loader_error("config.toml", &[0xff, 0xfe, b'{']).unwrap();
        assert!(not_text.contains("UTF-8"), "{not_text}");
    }

    /// Validation runs on every start and on every restore, over files a user may have edited
    /// by hand. A panic there would keep the daemon from starting, so it must answer anything.
    // Random inputs differ per run, so these run in CI only, not in distro builds.
    #[cfg(feature = "gated-tests")]
    mod properties {
        use super::*;
        use proptest::prelude::*;

        const DEFAULT_CONFIG: &str = include_str!("../resources/config-default.toml");

        /// One hand edit: a character replaced, inserted or removed at some position.
        #[derive(Debug, Clone)]
        enum Edit {
            Replace(usize, char),
            Insert(usize, char),
            Remove(usize),
        }

        fn any_edit() -> impl Strategy<Value = Edit> {
            // Characters that carry TOML structure, so an edit reshapes the document rather
            // than only breaking it.
            let structural = prop::sample::select(vec![
                '[', ']', '{', '}', '=', '"', '\'', ',', '.', '\n', '#', '0', '9', '-', 'e', 't',
                'f', ' ',
            ]);
            prop_oneof![
                (any::<usize>(), structural.clone()).prop_map(|(at, c)| Edit::Replace(at, c)),
                (any::<usize>(), structural).prop_map(|(at, c)| Edit::Insert(at, c)),
                any::<usize>().prop_map(Edit::Remove),
            ]
        }

        fn apply(text: &str, edits: &[Edit]) -> String {
            let mut chars: Vec<char> = text.chars().collect();
            for edit in edits {
                match *edit {
                    Edit::Replace(at, c) if chars.is_empty().not() => {
                        let at = at % chars.len();
                        chars[at] = c;
                    }
                    Edit::Insert(at, c) => chars.insert(at % (chars.len() + 1), c),
                    Edit::Remove(at) if chars.is_empty().not() => {
                        chars.remove(at % chars.len());
                    }
                    _ => {}
                }
            }
            chars.into_iter().collect()
        }

        proptest! {
            #![proptest_config(crate::property::config())]

            /// Goal: every config file's validator answers any bytes without panicking.
            #[test]
            fn any_bytes_are_judged(
                name in prop::sample::select(CONFIG_FILE_NAMES.to_vec()),
                bytes in prop::collection::vec(any::<u8>(), 0..512),
            ) {
                let _ = loader_error(name, &bytes);
            }

            /// Goal: a hand-edited config.toml is judged without panicking, however the edits
            /// land. Method: a few structural edits to the shipped default config, which reach
            /// the typed parsing of profiles, functions and settings.
            #[test]
            fn hand_edited_config_is_judged(edits in prop::collection::vec(any_edit(), 1..6)) {
                let edited = apply(DEFAULT_CONFIG, &edits);

                let _ = loader_error("config.toml", edited.as_bytes());
            }
        }

        /// The edits above start from a file that passes, so they test the typed parsing too.
        #[test]
        fn default_config_passes() {
            assert_eq!(loader_error("config.toml", DEFAULT_CONFIG.as_bytes()), None);
        }
    }
}

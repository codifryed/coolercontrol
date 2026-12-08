// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use anyhow::{Context, Result};
use std::cell::{Ref, RefCell};
use std::fs;
use std::path::Path;

use crate::cc_fs::ProcFile;

/// Bound on logical CPUs, at the largest `NR_CPUS` distro kernels build with. Prevents unbounded
/// allocation if /proc/stat is somehow corrupted or pathological.
pub const MAX_LOGICAL_CPUS: usize = 8192;

/// Bound on /proc/stat. `MAX_LOGICAL_CPUS` cpu lines fill at most a quarter of it, leaving the
/// rest for the interrupt and softirq counters that follow them.
const STAT_MAX_BYTES: usize = 8 * 1024 * 1024;
const _: () = assert!(STAT_MAX_BYTES >= 4 * MAX_LOGICAL_CPUS * STAT_CPU_LINE_MAX_BYTES);

/// Bound on one cpu line: `cpu` and a `u16` id, `MAX_STAT_FIELDS` space-led `u64`s, a newline.
const STAT_CPU_LINE_MAX_BYTES: usize = 3 + 5 + MAX_STAT_FIELDS * (1 + 20) + 1;

/// Minimum number of /proc/stat fields required per cpu line.
/// Fields: user nice system idle (iowait irq softirq steal are optional).
const MIN_STAT_FIELDS: usize = 4;

/// Maximum number of fields per cpu line in /proc/stat.
/// Fields: user nice system idle iowait irq softirq steal guest `guest_nice`.
const MAX_STAT_FIELDS: usize = 10;

/// Per-CPU time snapshot from /proc/stat, in kernel jiffies.
#[derive(Clone)]
struct CpuTimes {
    /// The logical CPU number, `N` in `cpuN`. /proc/stat lists only online CPUs, so this is what
    /// pairs a CPU with its previous snapshot once CPUs go offline or come online.
    cpu_id: u16,
    idle_jiffies: u64,
    total_jiffies: u64,
}

/// A logical CPU's busy percentage since the previous snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuPercent {
    pub cpu_id: u16,
    pub percent: f32,
}

/// Reads /proc/stat and computes per-CPU usage percentages from the
/// delta between consecutive calls.
///
/// Every buffer is sized at init and reused, so a poll allocates nothing unless CPUs come online.
pub struct CpuPercentCollector {
    stat: ProcFile,
    /// The latest snapshot.
    prev: RefCell<Vec<CpuTimes>>,
    /// Where the next snapshot is parsed. Swapped with `prev` after each poll.
    next: RefCell<Vec<CpuTimes>>,
    /// Each CPU's busy percentage between the last two snapshots, ascending by CPU id.
    percents: RefCell<Vec<CpuPercent>>,
}

impl CpuPercentCollector {
    pub fn new() -> Result<Self> {
        Self::with_path(Path::new("/proc/stat"))
    }

    /// Creates a collector reading from an arbitrary path.
    /// Used in tests to inject fixture data.
    fn with_path(stat_path: &Path) -> Result<Self> {
        let content = fs::read_to_string(stat_path)
            .with_context(|| format!("reading {}", stat_path.display()))?;
        let mut prev = Vec::new();
        parse_stat_content(&content, &mut prev);
        assert!(!prev.is_empty(), "no per-cpu lines found");
        let stat = ProcFile::new(stat_path, STAT_MAX_BYTES);
        stat.reserve(content.len());
        let cpu_count = prev.len();
        Ok(Self {
            stat,
            prev: RefCell::new(prev),
            next: RefCell::new(Vec::with_capacity(cpu_count)),
            percents: RefCell::new(Vec::with_capacity(cpu_count)),
        })
    }

    /// Takes a new snapshot and updates `percents` to each CPU's busy percentage (0.0 to 100.0)
    /// since the last one.
    ///
    /// Only CPUs online in both snapshots are included: a CPU that came online since has no
    /// baseline yet, and one that went offline has no current reading.
    ///
    /// # Errors
    ///
    /// When /proc/stat cannot be read. `percents` is then empty until the next poll.
    pub async fn sample(&self) -> Result<()> {
        let read = self
            .stat
            .read_with(|content| parse_stat_content(content, &mut self.next.borrow_mut()))
            .await;
        let mut percents = self.percents.borrow_mut();
        if let Err(err) = read {
            percents.clear();
            return Err(err);
        }
        let mut prev = self.prev.borrow_mut();
        let mut next = self.next.borrow_mut();
        compute_percents(&prev, &next, &mut percents);
        debug_assert!(percents.len() <= next.len());
        debug_assert!(next.len() <= MAX_LOGICAL_CPUS);
        // The new snapshot becomes the baseline, and the old one's room takes the next parse.
        std::mem::swap(&mut *prev, &mut *next);
        Ok(())
    }

    /// Each CPU's busy percentage at the latest sample, ascending by CPU id.
    pub fn percents(&self) -> Ref<'_, [CpuPercent]> {
        Ref::map(self.percents.borrow(), Vec::as_slice)
    }

    /// The CPUs online at the latest snapshot, ascending.
    pub fn online_cpu_ids(&self) -> impl Iterator<Item = u16> + '_ {
        let prev = self.prev.borrow();
        (0..prev.len()).map(move |index| prev[index].cpu_id)
    }

    /// Stands in for a sample, for tests of what the load is used for.
    #[cfg(test)]
    pub fn set_percents(&self, percents: Vec<CpuPercent>) {
        *self.percents.borrow_mut() = percents;
    }
}

/// Computes per-CPU busy percentages from two snapshots into `percents`, pairing each CPU by id.
///
/// Pairing by position would compare different CPUs once one goes offline or comes online. Both
/// snapshots are ascending by CPU id, as /proc/stat prints them, so this is a single merge.
#[allow(clippy::cast_precision_loss)]
fn compute_percents(prev: &[CpuTimes], curr: &[CpuTimes], percents: &mut Vec<CpuPercent>) {
    debug_assert!(prev.is_sorted_by_key(|times| times.cpu_id));
    debug_assert!(curr.is_sorted_by_key(|times| times.cpu_id));
    percents.clear();
    let mut prev_times = prev.iter().peekable();
    for cur in curr {
        // Skip the CPUs that went offline since the previous snapshot.
        while prev_times
            .next_if(|prev| prev.cpu_id < cur.cpu_id)
            .is_some()
        {}
        let Some(prev) = prev_times.next_if(|prev| prev.cpu_id == cur.cpu_id) else {
            continue; // came online since, so there is no baseline to measure from yet
        };
        let total_delta = cur.total_jiffies.saturating_sub(prev.total_jiffies);
        let idle_delta = cur.idle_jiffies.saturating_sub(prev.idle_jiffies);
        debug_assert!(idle_delta <= total_delta);
        let percent = if total_delta == 0 {
            0.0_f32
        } else {
            ((total_delta - idle_delta) as f32 / total_delta as f32) * 100.0
        };
        debug_assert!(
            (0.0..=100.0).contains(&percent),
            "CPU percent out of range: {percent}"
        );
        percents.push(CpuPercent {
            cpu_id: cur.cpu_id,
            percent,
        });
    }
    debug_assert!(percents.len() <= curr.len());
}

/// Parses /proc/stat content for per-cpu lines (`cpu0`, `cpu1`, …)
/// and extracts idle and total jiffies for each logical CPU into `cpus`, replacing what it held.
fn parse_stat_content(content: &str, cpus: &mut Vec<CpuTimes>) {
    cpus.clear();
    for line in content.lines() {
        if !line.starts_with("cpu") {
            // Per-cpu lines are grouped at the top of /proc/stat.
            // Once we pass them, no more will appear.
            break;
        }
        let name = line.split_ascii_whitespace().next().unwrap_or("");
        // Skip the aggregate "cpu" line; only parse "cpu0", "cpu1", …
        if name == "cpu" {
            continue;
        }
        if let Some(times) = parse_cpu_line(line) {
            cpus.push(times);
        }
        assert!(
            cpus.len() <= MAX_LOGICAL_CPUS,
            "/proc/stat reports more than {MAX_LOGICAL_CPUS} CPUs"
        );
    }
}

/// Parses a single per-cpu line from /proc/stat into jiffies.
/// Returns `None` if the line has no `cpuN` id, has fewer than `MIN_STAT_FIELDS` numeric
/// fields, or contains non-numeric tokens.
///
/// Fields: user nice system idle [iowait irq softirq steal guest `guest_nice`]
fn parse_cpu_line(line: &str) -> Option<CpuTimes> {
    let mut tokens = line.split_ascii_whitespace();
    let cpu_id = tokens.next()?.strip_prefix("cpu")?.parse().ok()?;
    let mut fields = [0_u64; MAX_STAT_FIELDS];
    let mut field_count = 0;
    for token in tokens {
        if field_count >= fields.len() {
            break;
        }
        fields[field_count] = token.parse().ok()?;
        field_count += 1;
    }
    if field_count < MIN_STAT_FIELDS {
        return None;
    }
    // idle + iowait (iowait defaults to 0 if absent).
    let idle_jiffies = fields[3] + fields[4];
    let total_jiffies: u64 = fields[..field_count].iter().sum();
    debug_assert!(idle_jiffies <= total_jiffies);
    Some(CpuTimes {
        cpu_id,
        idle_jiffies,
        total_jiffies,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::poll_to_end;

    const TEST_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/resources/tests/proc_stat");

    fn parsed(content: &str) -> Vec<CpuTimes> {
        let mut cpus = Vec::new();
        parse_stat_content(content, &mut cpus);
        cpus
    }

    fn percents_between(prev: &[CpuTimes], curr: &[CpuTimes]) -> Vec<CpuPercent> {
        let mut percents = Vec::new();
        compute_percents(prev, curr, &mut percents);
        percents
    }

    // -- parse_cpu_line tests --

    #[test]
    fn parse_cpu_line_full_10_fields() {
        // Goal: verify a standard 10-field cpu line is parsed correctly
        // and idle = field[3] + field[4] (idle + iowait).
        let line = "cpu0 126499 1601 47200 4274964 14051 25757 18230 0 0 0";
        let times = parse_cpu_line(line).expect("should parse");
        assert_eq!(times.idle_jiffies, 4_274_964 + 14_051);
        let expected_total: u64 = 126_499 + 1_601 + 47_200 + 4_274_964 + 14_051 + 25_757 + 18_230;
        assert_eq!(times.total_jiffies, expected_total);
        assert!(times.idle_jiffies <= times.total_jiffies);
    }

    #[test]
    fn parse_cpu_line_minimum_4_fields() {
        // Goal: verify a legacy 4-field line (no iowait) is accepted
        // with iowait defaulting to 0.
        let line = "cpu0 100 10 50 1000";
        let times = parse_cpu_line(line).expect("should parse");
        assert_eq!(times.idle_jiffies, 1000); // idle only, no iowait.
        assert_eq!(times.total_jiffies, 100 + 10 + 50 + 1000);
    }

    #[test]
    fn parse_cpu_line_too_few_fields_returns_none() {
        // Goal: verify lines with fewer than 4 fields are rejected.
        assert!(parse_cpu_line("cpu0 100 10").is_none());
        assert!(parse_cpu_line("cpu0 100").is_none());
        assert!(parse_cpu_line("cpu0").is_none());
    }

    #[test]
    fn parse_cpu_line_non_numeric_field_returns_none() {
        // Goal: verify that a non-numeric field causes the entire
        // line to be rejected (no silent partial parsing).
        let line = "cpu0 100 10 abc 1000 20 5 3 0 0 0";
        assert!(parse_cpu_line(line).is_none());
    }

    #[test]
    fn parse_cpu_line_extra_fields_beyond_10_are_ignored() {
        // Goal: verify we cap at MAX_STAT_FIELDS and don't overflow.
        let line = "cpu0 1 2 3 4 5 6 7 8 9 10 11 12 13";
        let times = parse_cpu_line(line).expect("should parse");
        // Only first 10 fields are summed.
        assert_eq!(times.total_jiffies, 1 + 2 + 3 + 4 + 5 + 6 + 7 + 8 + 9 + 10);
        assert_eq!(times.idle_jiffies, 4 + 5); // idle + iowait
    }

    // -- parse_stat_content tests --

    #[test]
    fn parse_stat_content_8_cpu_fixture() {
        // Goal: verify the full 8-cpu fixture produces exactly 8
        // CpuTimes entries with correct values.
        let content = fs::read_to_string(format!("{TEST_DIR}/8_cpu_normal")).unwrap();
        let cpus = parsed(&content);
        assert_eq!(cpus.len(), 8);
        // Spot-check cpu0.
        assert_eq!(cpus[0].idle_jiffies, 4_274_964 + 14_051);
        // Spot-check cpu7.
        assert_eq!(cpus[7].idle_jiffies, 4_253_134 + 35_382);
    }

    #[test]
    fn parse_stat_content_single_cpu() {
        // Goal: verify a single-cpu fixture produces 1 entry.
        let content = fs::read_to_string(format!("{TEST_DIR}/1_cpu_minimal")).unwrap();
        let cpus = parsed(&content);
        assert_eq!(cpus.len(), 1);
        assert_eq!(cpus[0].idle_jiffies, 1000 + 20);
        assert_eq!(cpus[0].total_jiffies, 100 + 10 + 50 + 1000 + 20 + 5 + 3);
    }

    #[test]
    fn parse_stat_content_legacy_4_fields() {
        // Goal: verify 4-field-only format still parses correctly.
        let content = fs::read_to_string(format!("{TEST_DIR}/4_field_legacy")).unwrap();
        let cpus = parsed(&content);
        assert_eq!(cpus.len(), 2);
        assert_eq!(cpus[0].idle_jiffies, 1000);
        assert_eq!(cpus[1].idle_jiffies, 2000);
    }

    #[test]
    fn parse_stat_content_empty_returns_no_cpus() {
        // Goal: verify a /proc/stat with no cpu lines returns an
        // empty vec (caller decides whether that is an error).
        let content = fs::read_to_string(format!("{TEST_DIR}/empty_no_cpus")).unwrap();
        let cpus = parsed(&content);
        assert!(cpus.is_empty());
    }

    #[test]
    fn parse_stat_content_malformed_skips_bad_lines() {
        // Goal: verify that lines with non-numeric or too-few fields
        // are skipped, while valid lines are still collected.
        let content = fs::read_to_string(format!("{TEST_DIR}/malformed_fields")).unwrap();
        let cpus = parsed(&content);
        // cpu0 has "abc" → skipped, cpu1 is valid, cpu2 has too few → skipped.
        assert_eq!(cpus.len(), 1);
    }

    fn stat_with_cpus(count: usize) -> String {
        let mut content = String::from("cpu 1 2 3 4\n");
        for cpu_id in 0..count {
            content.push_str(&format!("cpu{cpu_id} 1 2 3 4\n"));
        }
        content
    }

    #[test]
    fn parse_stat_content_accepts_8192_cpus() {
        // Goal: the largest distro NR_CPUS parses. Method: a generated /proc/stat with
        // 8192 cpu lines keeps every one, ids intact.
        let cpus = parsed(&stat_with_cpus(8192));
        assert_eq!(cpus.len(), 8192);
        assert_eq!(cpus[8191].cpu_id, 8191);
    }

    #[test]
    #[should_panic(expected = "/proc/stat reports more than")]
    fn parse_stat_content_panics_past_max_logical_cpus() {
        // Goal: one cpu line past the bound still trips the assert. Method: a generated
        // /proc/stat with `MAX_LOGICAL_CPUS + 1` cpu lines must panic.
        let _ = parsed(&stat_with_cpus(MAX_LOGICAL_CPUS + 1));
    }

    // -- compute_percents tests --

    #[test]
    fn compute_percents_zero_delta_yields_zero() {
        // Goal: verify that identical snapshots produce 0% for all CPUs.
        let snapshot = vec![CpuTimes {
            cpu_id: 0,
            idle_jiffies: 500,
            total_jiffies: 1000,
        }];
        let percents = percents_between(&snapshot, &snapshot);
        assert_eq!(percents.len(), 1);
        assert!((percents[0].percent - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn compute_percents_full_load() {
        // Goal: verify that all-busy delta produces 100%.
        let prev = vec![CpuTimes {
            cpu_id: 0,
            idle_jiffies: 500,
            total_jiffies: 1000,
        }];
        let curr = vec![CpuTimes {
            cpu_id: 0,
            idle_jiffies: 500, // idle did not increase.
            total_jiffies: 2000,
        }];
        let percents = percents_between(&prev, &curr);
        assert!((percents[0].percent - 100.0).abs() < f32::EPSILON);
    }

    #[test]
    fn compute_percents_half_load() {
        // Goal: verify 50% load is computed when idle grows by half
        // of the total delta.
        let prev = vec![CpuTimes {
            cpu_id: 0,
            idle_jiffies: 0,
            total_jiffies: 0,
        }];
        let curr = vec![CpuTimes {
            cpu_id: 0,
            idle_jiffies: 500,
            total_jiffies: 1000,
        }];
        let percents = percents_between(&prev, &curr);
        assert!((percents[0].percent - 50.0).abs() < f32::EPSILON);
    }

    fn times(cpu_id: u16, idle_jiffies: u64, total_jiffies: u64) -> CpuTimes {
        CpuTimes {
            cpu_id,
            idle_jiffies,
            total_jiffies,
        }
    }

    #[test]
    fn compute_percents_pairs_cpus_by_id_when_one_goes_offline() {
        // Goal: a CPU going offline must not shift the others onto the wrong baseline, which is
        // what pairing by position did. Method: cpu1 disappears between snapshots, and cpu2 is
        // given a distinct load so a positional pairing would compute the wrong value for it.
        let prev = vec![times(0, 0, 0), times(1, 0, 0), times(2, 500, 1000)];
        let curr = vec![times(0, 500, 1000), times(2, 500, 2000)];
        let percents = percents_between(&prev, &curr);
        assert_eq!(
            percents,
            vec![
                CpuPercent {
                    cpu_id: 0,
                    percent: 50.0
                },
                CpuPercent {
                    cpu_id: 2,
                    percent: 100.0
                },
            ]
        );
    }

    #[test]
    fn compute_percents_skips_a_cpu_that_came_online() {
        // Goal: a CPU with no previous snapshot has no baseline, so it is left out for this
        // interval rather than measured from boot or reported as 0. Method: cpu1 appears only in
        // the current snapshot, between two CPUs that were already online.
        let prev = vec![times(0, 0, 0), times(2, 0, 0)];
        let curr = vec![times(0, 500, 1000), times(1, 5, 10), times(2, 250, 1000)];
        let percents = percents_between(&prev, &curr);
        let cpu_ids: Vec<u16> = percents.iter().map(|percent| percent.cpu_id).collect();
        assert_eq!(cpu_ids, vec![0, 2]);
        assert!((percents[1].percent - 75.0).abs() < f32::EPSILON);
    }

    #[test]
    fn parse_stat_content_keeps_the_cpu_id() {
        // Goal: the id comes from the `cpuN` name, not the line position, since /proc/stat
        // leaves offline CPUs out. Method: a snapshot with cpu1 missing.
        let content = "cpu  3 0 3 3000\ncpu0 1 0 1 1000\ncpu2 2 0 2 2000\nintr 0\n";
        let cpu_ids: Vec<u16> = parsed(content).iter().map(|times| times.cpu_id).collect();
        assert_eq!(cpu_ids, vec![0, 2]);
        assert!(parse_cpu_line("cpux 1 0 1 1000").is_none());
    }

    // -- Integration: from fixture files --

    #[test]
    fn percent_from_two_fixtures() {
        // Goal: verify end-to-end percent calculation using two
        // fixture files representing a before/after snapshot.
        let content_before = fs::read_to_string(format!("{TEST_DIR}/8_cpu_normal")).unwrap();
        let content_after = fs::read_to_string(format!("{TEST_DIR}/8_cpu_after_load")).unwrap();
        let prev = parsed(&content_before);
        let curr = parsed(&content_after);
        assert_eq!(prev.len(), 8);
        assert_eq!(curr.len(), 8);
        let percents = percents_between(&prev, &curr);
        assert_eq!(percents.len(), 8);
        // All CPUs should show some load (the "after" fixture has
        // higher user+system and slightly higher idle).
        for (i, pct) in percents.iter().map(|percent| percent.percent).enumerate() {
            assert!(pct > 0.0, "cpu{i} should have nonzero load, got {pct}");
            assert!(pct <= 100.0, "cpu{i} percent out of range: {pct}");
        }
        // cpu0: delta total = (127499+1601+48200+4275964+14051+25757+18230)
        //                    - (126499+1601+47200+4274964+14051+25757+18230)
        //       = 2000. delta idle = (4275964+14051)-(4274964+14051) = 1000.
        //       busy% = (2000-1000)/2000 * 100 = 50%.
        assert!(
            (percents[0].percent - 50.0).abs() < 0.1,
            "cpu0 expected ~50%, got {}",
            percents[0].percent
        );
    }

    #[test]
    fn collector_with_path_works_from_fixture() {
        // Goal: verify CpuPercentCollector::with_path initializes
        // from a fixture without panicking.
        let path = format!("{TEST_DIR}/8_cpu_normal");
        let collector = CpuPercentCollector::with_path(Path::new(&path));
        assert!(collector.is_ok());
    }

    #[test]
    #[should_panic(expected = "no per-cpu lines found")]
    fn collector_panics_on_empty_stat() {
        // Goal: verify the assert fires when /proc/stat has no cpu lines.
        let path = format!("{TEST_DIR}/empty_no_cpus");
        let _ = CpuPercentCollector::with_path(Path::new(&path));
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn collector_with_nonexistent_path_returns_error() {
        // Goal: verify a missing file returns an Err, not a panic.
        let result = CpuPercentCollector::with_path(Path::new("/tmp/does_not_exist_proc_stat"));
        assert!(result.is_err());
    }

    #[test]
    fn collector_rereads_its_file_each_poll() {
        // Goal: each poll reads the file as it is now, through the held descriptor, and measures
        // against the snapshot before it. Method: start from one fixture, rewrite the file with a
        // later one, poll, read the online CPUs back, then poll again with no time passed.
        crate::rt::test_runtime(async {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("stat");
            fs::copy(format!("{TEST_DIR}/8_cpu_normal"), &path).unwrap();
            let collector = CpuPercentCollector::with_path(&path).unwrap();
            fs::copy(format!("{TEST_DIR}/8_cpu_after_load"), &path).unwrap();

            collector.sample().await.unwrap();

            {
                let percents = collector.percents();
                assert_eq!(percents.len(), 8);
                // cpu0 is 50% busy between the fixtures, as `percent_from_two_fixtures` works out.
                assert!((percents[0].percent - 50.0).abs() < 0.1);
            }
            let online: Vec<u16> = collector.online_cpu_ids().collect();
            assert_eq!(online, (0..8).collect::<Vec<u16>>());

            // The file is unchanged, so measured from the last poll no CPU did anything.
            collector.sample().await.unwrap();
            assert!(collector
                .percents()
                .iter()
                .all(|percent| percent.percent == 0.0));
        });
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn a_poll_allocates_nothing() {
        // Goal: the read, the parse, the percentages and the swap all reuse buffers sized at
        // init. Method: count the allocations of two polls, the first one's open included.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stat");
        fs::copy(format!("{TEST_DIR}/8_cpu_normal"), &path).unwrap();
        let collector = CpuPercentCollector::with_path(&path).unwrap();
        fs::copy(format!("{TEST_DIR}/8_cpu_after_load"), &path).unwrap();

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            poll_to_end(collector.sample()).0.unwrap();
            poll_to_end(collector.sample()).0.unwrap();
        });

        assert_eq!(allocations, 0);
        assert_eq!(collector.percents().len(), 8);
    }

    #[test]
    fn a_failed_read_leaves_no_percentages() {
        // Goal: a poll that cannot read /proc/stat reports no load rather than the last poll's.
        // Method: plant percentages, then delete the file before the first poll, whose open then
        // fails.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stat");
        fs::copy(format!("{TEST_DIR}/8_cpu_normal"), &path).unwrap();
        let collector = CpuPercentCollector::with_path(&path).unwrap();
        collector.set_percents(vec![CpuPercent {
            cpu_id: 0,
            percent: 50.0,
        }]);
        fs::remove_file(&path).unwrap();

        assert!(poll_to_end(collector.sample()).0.is_err());
        assert!(collector.percents().is_empty());
    }
}

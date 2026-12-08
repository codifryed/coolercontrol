// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use anyhow::{Context, Result};
use std::cell::{Ref, RefCell};
use std::fs;
use std::path::Path;

use crate::cc_fs::ProcFile;

/// The largest `NR_CPUS` distro kernels build with. Bounds allocation should /proc/stat be
/// corrupted.
pub const MAX_LOGICAL_CPUS: usize = 8192;

/// Bound on /proc/stat. `MAX_LOGICAL_CPUS` cpu lines fill at most a quarter of it, leaving the
/// rest for the interrupt and softirq counters that follow them.
const STAT_MAX_BYTES: usize = 8 * 1024 * 1024;
const _: () = assert!(STAT_MAX_BYTES >= 4 * MAX_LOGICAL_CPUS * STAT_CPU_LINE_MAX_BYTES);

/// Bound on one cpu line: `cpu` and a `u16` id, `MAX_STAT_FIELDS` space-led `u64`s, a newline.
const STAT_CPU_LINE_MAX_BYTES: usize = 3 + 5 + MAX_STAT_FIELDS * (1 + 20) + 1;

/// Fields: user nice system idle (iowait irq softirq steal are optional).
const MIN_STAT_FIELDS: usize = 4;

/// Fields: user nice system idle iowait irq softirq steal guest `guest_nice`.
const MAX_STAT_FIELDS: usize = 10;

#[derive(Clone)]
struct CpuTimes {
    /// The logical CPU number, `N` in `cpuN`. /proc/stat lists only online CPUs, so this is what
    /// pairs a CPU with its previous snapshot once CPUs go offline or come online.
    cpu_id: u16,
    idle_jiffies: u64,
    total_jiffies: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CpuPercent {
    pub cpu_id: u16,
    pub percent: f32,
}

/// Every buffer is sized at init and reused, so a poll allocates nothing unless CPUs come online.
pub struct CpuPercentCollector {
    stat: ProcFile,
    /// The latest snapshot.
    prev: RefCell<Vec<CpuTimes>>,
    /// Where the next snapshot is parsed. Swapped with `prev` after each poll.
    next: RefCell<Vec<CpuTimes>>,
    /// Ascending by CPU id.
    percents: RefCell<Vec<CpuPercent>>,
}

impl CpuPercentCollector {
    pub fn new() -> Result<Self> {
        Self::with_path(Path::new("/proc/stat"))
    }

    /// The path is a parameter so tests can inject fixture data.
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

    /// Ascending by CPU id.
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

fn parse_stat_content(content: &str, cpus: &mut Vec<CpuTimes>) {
    cpus.clear();
    for line in content.lines() {
        if !line.starts_with("cpu") {
            // Per-cpu lines are grouped at the top of /proc/stat.
            break;
        }
        let name = line.split_ascii_whitespace().next().unwrap_or("");
        // "cpu" alone is the aggregate line.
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
    // iowait counts as idle: the core runs nothing while a task waits on I/O. Absent, it is 0.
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

    #[test]
    fn parse_cpu_line_full_10_fields() {
        let line = "cpu0 126499 1601 47200 4274964 14051 25757 18230 0 0 0";
        let times = parse_cpu_line(line).expect("should parse");
        assert_eq!(times.idle_jiffies, 4_274_964 + 14_051);
        let expected_total: u64 = 126_499 + 1_601 + 47_200 + 4_274_964 + 14_051 + 25_757 + 18_230;
        assert_eq!(times.total_jiffies, expected_total);
        assert!(times.idle_jiffies <= times.total_jiffies);
    }

    #[test]
    fn parse_cpu_line_minimum_4_fields() {
        let line = "cpu0 100 10 50 1000";
        let times = parse_cpu_line(line).expect("should parse");
        assert_eq!(times.idle_jiffies, 1000);
        assert_eq!(times.total_jiffies, 100 + 10 + 50 + 1000);
    }

    #[test]
    fn parse_cpu_line_too_few_fields_returns_none() {
        assert!(parse_cpu_line("cpu0 100 10").is_none());
        assert!(parse_cpu_line("cpu0 100").is_none());
        assert!(parse_cpu_line("cpu0").is_none());
    }

    #[test]
    fn parse_cpu_line_non_numeric_field_returns_none() {
        let line = "cpu0 100 10 abc 1000 20 5 3 0 0 0";
        assert!(parse_cpu_line(line).is_none());
    }

    #[test]
    fn parse_cpu_line_extra_fields_beyond_10_are_ignored() {
        let line = "cpu0 1 2 3 4 5 6 7 8 9 10 11 12 13";
        let times = parse_cpu_line(line).expect("should parse");
        assert_eq!(times.total_jiffies, 1 + 2 + 3 + 4 + 5 + 6 + 7 + 8 + 9 + 10);
        assert_eq!(times.idle_jiffies, 4 + 5);
    }

    #[test]
    fn parse_stat_content_8_cpu_fixture() {
        let content = fs::read_to_string(format!("{TEST_DIR}/8_cpu_normal")).unwrap();
        let cpus = parsed(&content);
        assert_eq!(cpus.len(), 8);
        assert_eq!(cpus[0].idle_jiffies, 4_274_964 + 14_051);
        assert_eq!(cpus[7].idle_jiffies, 4_253_134 + 35_382);
    }

    #[test]
    fn parse_stat_content_single_cpu() {
        let content = fs::read_to_string(format!("{TEST_DIR}/1_cpu_minimal")).unwrap();
        let cpus = parsed(&content);
        assert_eq!(cpus.len(), 1);
        assert_eq!(cpus[0].idle_jiffies, 1000 + 20);
        assert_eq!(cpus[0].total_jiffies, 100 + 10 + 50 + 1000 + 20 + 5 + 3);
    }

    #[test]
    fn parse_stat_content_legacy_4_fields() {
        let content = fs::read_to_string(format!("{TEST_DIR}/4_field_legacy")).unwrap();
        let cpus = parsed(&content);
        assert_eq!(cpus.len(), 2);
        assert_eq!(cpus[0].idle_jiffies, 1000);
        assert_eq!(cpus[1].idle_jiffies, 2000);
    }

    #[test]
    fn parse_stat_content_empty_returns_no_cpus() {
        let content = fs::read_to_string(format!("{TEST_DIR}/empty_no_cpus")).unwrap();
        let cpus = parsed(&content);
        assert!(cpus.is_empty());
    }

    #[test]
    fn parse_stat_content_malformed_skips_bad_lines() {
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
        let cpus = parsed(&stat_with_cpus(8192));
        assert_eq!(cpus.len(), 8192);
        assert_eq!(cpus[8191].cpu_id, 8191);
    }

    #[test]
    #[should_panic(expected = "/proc/stat reports more than")]
    fn parse_stat_content_panics_past_max_logical_cpus() {
        let _ = parsed(&stat_with_cpus(MAX_LOGICAL_CPUS + 1));
    }

    #[test]
    fn compute_percents_zero_delta_yields_zero() {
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
        let prev = vec![CpuTimes {
            cpu_id: 0,
            idle_jiffies: 500,
            total_jiffies: 1000,
        }];
        let curr = vec![CpuTimes {
            cpu_id: 0,
            idle_jiffies: 500,
            total_jiffies: 2000,
        }];
        let percents = percents_between(&prev, &curr);
        assert!((percents[0].percent - 100.0).abs() < f32::EPSILON);
    }

    #[test]
    fn compute_percents_half_load() {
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
        // cpu2 has a distinct load, so a positional pairing would compute the wrong value for it.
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
        // Left out for this interval rather than measured from boot or reported as 0.
        let prev = vec![times(0, 0, 0), times(2, 0, 0)];
        let curr = vec![times(0, 500, 1000), times(1, 5, 10), times(2, 250, 1000)];
        let percents = percents_between(&prev, &curr);
        let cpu_ids: Vec<u16> = percents.iter().map(|percent| percent.cpu_id).collect();
        assert_eq!(cpu_ids, vec![0, 2]);
        assert!((percents[1].percent - 75.0).abs() < f32::EPSILON);
    }

    #[test]
    fn parse_stat_content_keeps_the_cpu_id() {
        let content = "cpu  3 0 3 3000\ncpu0 1 0 1 1000\ncpu2 2 0 2 2000\nintr 0\n";
        let cpu_ids: Vec<u16> = parsed(content).iter().map(|times| times.cpu_id).collect();
        assert_eq!(cpu_ids, vec![0, 2]);
        assert!(parse_cpu_line("cpux 1 0 1 1000").is_none());
    }

    #[test]
    fn percent_from_two_fixtures() {
        let content_before = fs::read_to_string(format!("{TEST_DIR}/8_cpu_normal")).unwrap();
        let content_after = fs::read_to_string(format!("{TEST_DIR}/8_cpu_after_load")).unwrap();
        let prev = parsed(&content_before);
        let curr = parsed(&content_after);
        assert_eq!(prev.len(), 8);
        assert_eq!(curr.len(), 8);
        let percents = percents_between(&prev, &curr);
        assert_eq!(percents.len(), 8);
        // The "after" fixture has higher user+system and slightly higher idle on every CPU.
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
        let path = format!("{TEST_DIR}/8_cpu_normal");
        let collector = CpuPercentCollector::with_path(Path::new(&path));
        assert!(collector.is_ok());
    }

    #[test]
    #[should_panic(expected = "no per-cpu lines found")]
    fn collector_panics_on_empty_stat() {
        let path = format!("{TEST_DIR}/empty_no_cpus");
        let _ = CpuPercentCollector::with_path(Path::new(&path));
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn collector_with_nonexistent_path_returns_error() {
        let result = CpuPercentCollector::with_path(Path::new("/tmp/does_not_exist_proc_stat"));
        assert!(result.is_err());
    }

    #[test]
    fn collector_rereads_its_file_each_poll() {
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
        // Two polls, so the first one's open is counted too.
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
        // The file is deleted before the first poll, whose open then fails.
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

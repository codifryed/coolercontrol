// SPDX-FileCopyrightText: 2022 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Not;

use anyhow::{anyhow, Result};

use crate::device::{DeviceDetail, DeviceDetailKey, Mhz, MAX_DEVICE_DETAILS};
use crate::repositories::cpu::percent::{CpuPercent, MAX_LOGICAL_CPUS};

pub type PhysicalID = u8;

/// Packages on a dual-socket board, which is as wide as commodity x86 goes. Only a capacity hint,
/// so a larger machine still parses, it just grows the map once.
const EXPECTED_PACKAGE_COUNT: usize = 2;

#[derive(Default, Debug, PartialEq)]
pub struct CpuFreqs {
    pub min: Mhz,
    pub max: Mhz,
    pub avg: Mhz,
}

/// Parsed once from `/proc/cpuinfo`. Only the processor map changes after startup, when a CPU
/// goes offline or comes online.
///
/// The default is the empty topology a repository holds before it has read cpuinfo.
#[derive(Debug, Default)]
pub struct CpuTopology {
    packages: BTreeSet<PhysicalID>,
    model_names: BTreeMap<PhysicalID, String>,
    /// Physical ids in the order the kernel numbers package zones, i.e. ascending APIC id.
    apic_order: Vec<PhysicalID>,
    /// Each online processor's physical id, indexed by processor id.
    processor_owners: RefCell<Vec<Option<PhysicalID>>>,
    /// Each processor's `core id` at startup, indexed by processor id. Only labels use it.
    core_ids: Vec<Option<u32>>,
    /// Display only.
    identities: BTreeMap<PhysicalID, CpuIdentity>,
}

/// Taken from a package's first processor block: every processor of a package repeats the same
/// values.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct CpuIdentity {
    microcode: Option<String>,
    family: Option<String>,
    model: Option<String>,
    stepping: Option<String>,
    /// `cpu cores`: the package's cores.
    cores: Option<String>,
    /// `siblings`: the package's threads.
    threads: Option<String>,
}

impl CpuIdentity {
    fn details(&self) -> Vec<DeviceDetail> {
        // Three numbers that only mean something together, so they are one detail or none.
        let signature = match (&self.family, &self.model, &self.stepping) {
            (Some(family), Some(model), Some(stepping)) => {
                Some(format!("{family} / {model} / {stepping}"))
            }
            _ => None,
        };
        let facts = [
            (DeviceDetailKey::Cores, self.cores.clone()),
            (DeviceDetailKey::Threads, self.threads.clone()),
            (DeviceDetailKey::FamilyModelStepping, signature),
            (DeviceDetailKey::Microcode, self.microcode.clone()),
        ];
        facts
            .into_iter()
            .filter_map(|(key, value)| Some(DeviceDetail { key, value: value? }))
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PackageThread {
    pub processor_id: usize,
    /// Siblings of one core share it. Absent when cpuinfo names no core.
    pub core_id: Option<u32>,
}

impl CpuTopology {
    /// Parses cpuinfo text with no board model to fall back on. Test-only: production always
    /// passes what the device tree says.
    #[cfg(test)]
    pub fn parse(cpu_info_data: &str) -> Result<Self> {
        Self::parse_with_board_model(cpu_info_data, None)
    }

    /// Errors when cpuinfo names no processor that devices can be keyed by. When it names no
    /// model, as on Apple Silicon, the fallback board model stands in.
    pub fn parse_with_board_model(
        cpu_info_data: &str,
        fallback_board_model: Option<&str>,
    ) -> Result<Self> {
        let entries = parse_processor_entries(cpu_info_data)?;
        let mut packages = BTreeSet::new();
        let mut model_names = BTreeMap::new();
        for entry in &entries {
            // A package is only known by a processor that names both, which is what ties a model
            // name to it.
            let (Some(physical_id), Some(model_name)) = (entry.physical_id, &entry.model_name)
            else {
                continue;
            };
            packages.insert(physical_id);
            model_names.insert(physical_id, model_name.clone());
        }
        if packages.is_empty() && model_names.is_empty() {
            // Some CPUs, like the Raspberry Pi, don't have a physical id, so we need to fake one,
            // they do have a model name though.
            if let Some(board_model) = board_model(cpu_info_data).or(fallback_board_model) {
                packages.insert(0);
                model_names.insert(0, board_model.to_owned());
            }
        }
        if packages.is_empty() || model_names.is_empty() {
            return Err(anyhow!(
                "cpuinfo either not found or missing data on this system!"
            ));
        }
        debug_assert_eq!(packages.len(), model_names.len());
        Ok(Self {
            apic_order: apic_order(&entries),
            processor_owners: RefCell::new(processor_owners(&entries)),
            core_ids: core_ids(&entries),
            identities: identities(&entries),
            packages,
            model_names,
        })
    }

    pub fn package_load_percent(
        &self,
        cpu_load_percents: &[CpuPercent],
        physical_id: PhysicalID,
    ) -> Option<f64> {
        let processor_owners = self.processor_owners.borrow();
        let mut percent_sum = 0.0;
        let mut processor_count: u32 = 0;
        for cpu_load in cpu_load_percents {
            let owner = processor_owners
                .get(usize::from(cpu_load.cpu_id))
                .copied()
                .flatten();
            if owner == Some(physical_id) {
                percent_sum += f64::from(cpu_load.percent);
                processor_count += 1;
            }
        }
        debug_assert!(processor_count as usize <= cpu_load_percents.len());
        (processor_count > 0).then(|| percent_sum / f64::from(processor_count))
    }

    /// Whether the processor map lists exactly the processors that are online now.
    pub fn owners_are_current(&self, online_cpu_ids: impl Iterator<Item = u16>) -> bool {
        let processor_owners = self.processor_owners.borrow();
        let mut online_count = 0;
        for cpu_id in online_cpu_ids {
            let mapped = processor_owners
                .get(usize::from(cpu_id))
                .is_some_and(Option::is_some);
            if mapped.not() {
                return false;
            }
            online_count += 1;
        }
        online_count == processor_owners.iter().flatten().count()
    }

    /// Returns the new per-package counts only when they changed. An unreadable cpuinfo leaves
    /// the current map in place: a map built from bad data would put a package's load on the
    /// wrong processors.
    pub fn refresh_owners(
        &self,
        cpu_info_data: &str,
    ) -> Result<Option<BTreeMap<PhysicalID, usize>>> {
        let refreshed = processor_owners(&parse_processor_entries(cpu_info_data)?);
        if *self.processor_owners.borrow() == refreshed {
            return Ok(None);
        }
        let mut processor_counts: BTreeMap<PhysicalID, usize> = BTreeMap::new();
        for physical_id in refreshed.iter().flatten() {
            *processor_counts.entry(*physical_id).or_default() += 1;
        }
        *self.processor_owners.borrow_mut() = refreshed;
        Ok(Some(processor_counts))
    }

    pub fn package_threads(&self, physical_id: PhysicalID) -> Vec<PackageThread> {
        let processor_owners = self.processor_owners.borrow();
        let mut threads = Vec::with_capacity(processor_owners.len());
        for (processor_id, owner) in processor_owners.iter().enumerate() {
            if *owner == Some(physical_id) {
                threads.push(PackageThread {
                    processor_id,
                    core_id: self.core_ids.get(processor_id).copied().flatten(),
                });
            }
        }
        debug_assert!(threads.len() <= MAX_LOGICAL_CPUS);
        debug_assert!(threads.is_sorted_by_key(|thread| thread.processor_id));
        threads
    }

    /// A device keyed by its package zone has no physical id, so it takes the fallback.
    /// Multi-socket x86 requires identical processors, so any known name describes every package.
    /// The lowest id is used rather than any, so the name and the UID derived from it cannot vary
    /// between runs.
    pub fn model_name(&self, physical_id: Option<PhysicalID>) -> Option<String> {
        if let Some(model_name) = physical_id.and_then(|id| self.model_names.get(&id)) {
            return Some(model_name.clone());
        }
        self.model_names
            .first_key_value()
            .map(|(_, model_name)| model_name.clone())
    }

    /// Resolved as the name is: a device without a physical id of its own takes the lowest
    /// package's.
    pub fn details(&self, physical_id: Option<PhysicalID>) -> Vec<DeviceDetail> {
        let identity = physical_id
            .and_then(|id| self.identities.get(&id))
            .or_else(|| {
                self.identities
                    .first_key_value()
                    .map(|(_, identity)| identity)
            });
        let details = identity.map(CpuIdentity::details).unwrap_or_default();
        assert!(details.len() <= MAX_DEVICE_DETAILS);
        details
    }

    pub fn package_count(&self) -> usize {
        self.packages.len()
    }

    pub fn contains(&self, physical_id: PhysicalID) -> bool {
        self.packages.contains(&physical_id)
    }

    pub fn packages(&self) -> impl DoubleEndedIterator<Item = PhysicalID> + '_ {
        self.packages.iter().copied()
    }

    /// The one package of a single-socket machine, whose physical id is not always 0.
    pub fn only_package(&self) -> Option<PhysicalID> {
        if self.packages.len() != 1 {
            return None;
        }
        self.packages.first().copied()
    }

    pub fn apic_order(&self) -> &[PhysicalID] {
        &self.apic_order
    }

    /// How many online processors a package holds. Counted from the processor map rather than
    /// stored, so it can never disagree with the map the load percentages are summed over.
    #[cfg(test)]
    pub fn processor_count(&self, physical_id: PhysicalID) -> usize {
        self.processor_owners
            .borrow()
            .iter()
            .flatten()
            .filter(|owner| **owner == physical_id)
            .count()
    }
}

/// One processor's block in cpuinfo. cpuinfo prints `processor` first in each block, so every
/// following key belongs to the block currently being filled.
#[derive(Default)]
struct ProcessorEntry {
    processor_id: Option<usize>,
    physical_id: Option<PhysicalID>,
    model_name: Option<String>,
    apic_id: Option<u32>,
    core_id: Option<u32>,
    identity: CpuIdentity,
}

fn cpuinfo_field(line: &str) -> Option<(&str, &str)> {
    let mut fields = line.split(':');
    match (fields.next(), fields.next()) {
        (Some(key), Some(value)) => Some((key.trim(), value.trim())),
        _ => None,
    }
}

/// A physical id that does not parse is an error: it is the one value every CPU device is keyed
/// by, so a machine that reports a bad one is doing something unexpected and should say so rather
/// than quietly show fewer processors than it has. The others are left out on a bad parse, since
/// nothing is keyed by them.
fn parse_processor_entries(cpu_info_data: &str) -> Result<Vec<ProcessorEntry>> {
    let mut entries: Vec<ProcessorEntry> = Vec::new();
    for line in cpu_info_data.lines() {
        let Some((key, value)) = cpuinfo_field(line) else {
            continue;
        };
        if key == "processor" {
            entries.push(ProcessorEntry {
                processor_id: value.parse().ok(),
                ..Default::default()
            });
            continue;
        }
        let Some(entry) = entries.last_mut() else {
            continue; // A key before the first processor block belongs to no processor.
        };
        match key {
            "model name" => entry.model_name = Some(value.to_owned()),
            "physical id" => {
                entry.physical_id = Some(value.parse().map_err(|_| {
                    anyhow!("cpuinfo reported an unreadable physical id: \"{value}\"")
                })?);
            }
            // `initial apicid` is a different key and never lands here.
            "apicid" => entry.apic_id = value.parse().ok(),
            "core id" => entry.core_id = value.parse().ok(),
            "microcode" => entry.identity.microcode = non_blank(value),
            "cpu family" => entry.identity.family = non_blank(value),
            "model" => entry.identity.model = non_blank(value),
            "stepping" => entry.identity.stepping = non_blank(value),
            "cpu cores" => entry.identity.cores = non_blank(value),
            "siblings" => entry.identity.threads = non_blank(value),
            _ => (),
        }
    }
    Ok(entries)
}

fn non_blank(value: &str) -> Option<String> {
    value.is_empty().not().then(|| value.to_owned())
}

fn identities(entries: &[ProcessorEntry]) -> BTreeMap<PhysicalID, CpuIdentity> {
    let mut identities = BTreeMap::new();
    for entry in entries {
        let Some(physical_id) = entry.physical_id else {
            continue;
        };
        identities
            .entry(physical_id)
            .or_insert_with(|| entry.identity.clone());
    }
    identities
}

/// The board's model name, which is what a machine with no physical id at all, such as the
/// Raspberry Pi, names its processor by.
fn board_model(cpu_info_data: &str) -> Option<&str> {
    cpu_info_data
        .lines()
        .filter_map(cpuinfo_field)
        .find(|(key, _)| *key == "Model")
        .map(|(_, value)| value)
}

/// Orders physical processors the way the kernel numbers package zones: by ascending APIC id.
///
/// `topology_get_logical_id()` counts the set APIC id bits below a domain's own, so a
/// `coretemp.N` zone number is that package's rank in this order. cpuinfo prints `apicid` in
/// the same block as `physical id`, so wherever there is more than one package to tell apart,
/// both are present.
fn apic_order(entries: &[ProcessorEntry]) -> Vec<PhysicalID> {
    let mut lowest_apic_ids: HashMap<PhysicalID, u32> =
        HashMap::with_capacity(EXPECTED_PACKAGE_COUNT);
    for entry in entries {
        let (Some(physical_id), Some(apic_id)) = (entry.physical_id, entry.apic_id) else {
            continue;
        };
        lowest_apic_ids
            .entry(physical_id)
            .and_modify(|lowest| *lowest = (*lowest).min(apic_id))
            .or_insert(apic_id);
    }
    let mut ordered = lowest_apic_ids
        .into_iter()
        .collect::<Vec<(PhysicalID, u32)>>();
    // The physical id breaks ties so the order cannot vary between runs.
    ordered.sort_unstable_by_key(|(physical_id, apic_id)| (*apic_id, *physical_id));
    ordered
        .into_iter()
        .map(|(physical_id, _)| physical_id)
        .collect()
}

/// cpuinfo lists only online processors. Where there is no physical id at all, as on the
/// Raspberry Pi, every processor belongs to the single package 0 that `parse` fakes for it.
fn processor_owners(entries: &[ProcessorEntry]) -> Vec<Option<PhysicalID>> {
    let has_physical_ids = entries.iter().any(|entry| entry.physical_id.is_some());
    // The same bound the load collector puts on the processors it reads.
    let processors = entries
        .iter()
        .filter_map(|entry| entry.processor_id.map(|id| (id, entry.physical_id)))
        .filter(|(processor_id, _)| *processor_id < MAX_LOGICAL_CPUS);
    let mut processor_owners: Vec<Option<PhysicalID>> = Vec::new();
    for (processor_id, physical_id) in processors {
        if processor_id >= processor_owners.len() {
            processor_owners.resize(processor_id + 1, None);
        }
        processor_owners[processor_id] = if has_physical_ids {
            physical_id
        } else {
            Some(0)
        };
    }
    debug_assert!(processor_owners.len() <= MAX_LOGICAL_CPUS);
    processor_owners
}

fn core_ids(entries: &[ProcessorEntry]) -> Vec<Option<u32>> {
    let mut core_ids: Vec<Option<u32>> = Vec::with_capacity(entries.len().min(MAX_LOGICAL_CPUS));
    for entry in entries {
        let Some(processor_id) = entry.processor_id else {
            continue;
        };
        if processor_id >= MAX_LOGICAL_CPUS {
            continue;
        }
        if processor_id >= core_ids.len() {
            core_ids.resize(processor_id + 1, None);
        }
        core_ids[processor_id] = entry.core_id;
    }
    debug_assert!(core_ids.len() <= MAX_LOGICAL_CPUS);
    core_ids
}

/// Read every poll, unlike the rest of the topology, so it keeps its own tight loop. cpuinfo is
/// the source because it says which frequency belongs to which physical CPU, and it is cached and
/// so consistently fast. See: <https://github.com/giampaolo/psutil/issues/1851>
/// The alternatives, `/sys/devices/system/cpu/cpu[0-9]*/cpufreq/scaling_cur_freq` and
/// `/sys/devices/system/cpu/cpufreq/policy[0-9]*/scaling_cur_freq`, have been reported as
/// significantly slower on some systems, and give no way to tie a frequency to a package.
///
/// `freqs` and `thread_freqs` are cleared first and refilled in place, so a poll allocates
/// nothing. A malformed entry leaves both empty. An empty `thread_freqs` skips the thread pass.
pub fn parse_freqs_into(
    cpu_info_data: &str,
    freqs: &mut HashMap<PhysicalID, CpuFreqs>,
    thread_freqs: &mut [Option<Mhz>],
) {
    debug_assert!(thread_freqs.len() <= MAX_LOGICAL_CPUS);
    freqs.clear();
    thread_freqs.fill(None);
    let reads_threads = thread_freqs.is_empty().not();
    let mut tallies = [FreqTally::EMPTY; PHYSICAL_ID_SLOTS];
    let mut physical_id: PhysicalID = 0;
    let mut freq: f64 = 0.;
    let mut processor_id: Option<usize> = None;
    let mut physical_id_present = false;
    let mut freq_present = false;
    for line in cpu_info_data.lines() {
        // Checked before splitting, since this runs on every poll over the whole file.
        let wanted = line.starts_with("physical id")
            || line.starts_with("cpu MHz")
            || (reads_threads && line.starts_with("processor"));
        if wanted.not() {
            continue;
        }
        let Some((key, value)) = cpuinfo_field(line) else {
            continue;
        };
        if key == "processor" {
            processor_id = value.parse().ok();
        }
        if key == "physical id" {
            let Ok(parsed) = value.parse() else {
                thread_freqs.fill(None);
                return;
            };
            physical_id = parsed;
            physical_id_present = true;
        }
        if key == "cpu MHz" {
            let Ok(parsed) = value.parse() else {
                thread_freqs.fill(None);
                return;
            };
            freq = parsed;
            freq_present = true;
            if let Some(slot) = processor_id.and_then(|id| thread_freqs.get_mut(id)) {
                *slot = Some(mhz_from(freq));
            }
        }
        if physical_id_present && freq_present {
            // After each processor's entry. A package's slot index is its physical id.
            tallies[usize::from(physical_id)].add(freq);
            physical_id_present = false;
            freq_present = false;
        }
    }
    for (physical_id, tally) in (0..=PhysicalID::MAX).zip(&tallies) {
        if tally.count > 0 {
            freqs.insert(physical_id, tally.freqs());
        }
    }
}

#[cfg(test)]
pub fn parse_freqs(cpu_info_data: &str) -> HashMap<PhysicalID, CpuFreqs> {
    let mut freqs = HashMap::new();
    parse_freqs_into(cpu_info_data, &mut freqs, &mut []);
    freqs
}

/// A cpuinfo frequency in whole MHz. cpuinfo prints a positive decimal, so the cast only drops
/// the rounded-off fraction.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn mhz_from(freq_mhz: f64) -> Mhz {
    freq_mhz.round() as Mhz
}

/// A `PhysicalID` is a `u8`, so one slot per possible value holds every package without a map.
const PHYSICAL_ID_SLOTS: usize = PhysicalID::MAX as usize + 1;

#[derive(Clone, Copy)]
struct FreqTally {
    freq_mhz_min: f64,
    freq_mhz_max: f64,
    freq_mhz_sum: f64,
    count: u32,
}

impl FreqTally {
    const EMPTY: Self = Self {
        freq_mhz_min: 0.,
        freq_mhz_max: 0.,
        freq_mhz_sum: 0.,
        count: 0,
    };

    fn add(&mut self, freq_mhz: f64) {
        if self.count == 0 {
            // The first value is both bounds.
            *self = Self {
                freq_mhz_min: freq_mhz,
                freq_mhz_max: freq_mhz,
                freq_mhz_sum: freq_mhz,
                count: 1,
            };
            return;
        }
        // `total_cmp` gives every value, NaN included, a place.
        if freq_mhz.total_cmp(&self.freq_mhz_min).is_lt() {
            self.freq_mhz_min = freq_mhz;
        }
        if freq_mhz.total_cmp(&self.freq_mhz_max).is_gt() {
            self.freq_mhz_max = freq_mhz;
        }
        self.freq_mhz_sum += freq_mhz;
        self.count += 1;
        debug_assert!(self.freq_mhz_min.total_cmp(&self.freq_mhz_max).is_le());
        debug_assert!(self.count > 1);
    }

    fn freqs(&self) -> CpuFreqs {
        debug_assert!(self.count > 0);
        CpuFreqs {
            min: mhz_from(self.freq_mhz_min),
            max: mhz_from(self.freq_mhz_max),
            avg: mhz_from(self.freq_mhz_sum / f64::from(self.count)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        parse_freqs, parse_freqs_into, CpuFreqs, CpuTopology, Not, PackageThread, PhysicalID,
    };
    use crate::device::DeviceDetailKey;
    use crate::repositories::cpu::fixtures;
    use crate::repositories::cpu::percent::CpuPercent;
    use std::collections::HashMap;

    /// A zone-keyed device asks without a physical id.
    #[test]
    fn details_state_what_the_package_says_of_itself() {
        let topology = CpuTopology::parse(fixtures::AMD_SINGLE_CPU).unwrap();
        let expected: Vec<(DeviceDetailKey, &str)> = vec![
            (DeviceDetailKey::Cores, "8"),
            (DeviceDetailKey::Threads, "16"),
            (DeviceDetailKey::FamilyModelStepping, "25 / 33 / 0"),
            (DeviceDetailKey::Microcode, "0xa20102d"),
        ];
        for physical_id in [topology.only_package(), None] {
            let details = topology.details(physical_id);
            let found: Vec<(DeviceDetailKey, &str)> = details
                .iter()
                .map(|detail| (detail.key, detail.value.as_str()))
                .collect();
            assert_eq!(found, expected);
        }
    }

    /// The Raspberry Pi dump has no physical id. A signature missing a part is left out rather
    /// than shown short.
    #[test]
    fn details_leave_out_what_cpuinfo_does_not_say() {
        let topology = CpuTopology::parse(fixtures::RASPBERRY_PI_5).unwrap();
        assert!(topology.details(Some(0)).is_empty());
        assert!(topology.details(None).is_empty());

        let partial = concat!(
            "processor\t: 0\n",
            "cpu family\t: 6\n",
            "model\t\t: 62\n",
            "model name\t: Test CPU\n",
            "microcode\t: 0x1f\n",
            "physical id\t: 0\n",
        );
        let details = CpuTopology::parse(partial).unwrap().details(Some(0));
        assert_eq!(details.len(), 1);
        assert_eq!(details[0].key, DeviceDetailKey::Microcode);
        assert_eq!(details[0].value, "0x1f");
    }

    #[test]
    fn a_single_package_parses_to_one_processor() {
        for (cpu_info_data, model_name) in [
            (
                fixtures::AMD_SINGLE_CPU,
                "AMD Ryzen 7 5800X 8-Core Processor",
            ),
            (
                fixtures::INTEL_SINGLE_CPU,
                "Intel(R) Core(TM) i5-8265U CPU @ 1.60GHz",
            ),
        ] {
            let topology = CpuTopology::parse(cpu_info_data).unwrap();

            assert_eq!(topology.package_count(), 1);
            assert_eq!(topology.model_name(Some(0)).as_deref(), Some(model_name));
            assert_eq!(topology.only_package(), Some(0));
        }
    }

    /// The AMD double dump's two names differ, so they cannot be confused.
    #[test]
    fn a_double_package_parses_to_two_processors() {
        let topology = CpuTopology::parse(fixtures::AMD_DOUBLE_CPU).unwrap();

        assert_eq!(topology.package_count(), 2);
        assert_eq!(topology.packages().collect::<Vec<PhysicalID>>(), vec![0, 1]);
        assert_eq!(
            topology.model_name(Some(0)).as_deref(),
            Some("AMD Ryzen 7 5800X 8-Core Processor#1")
        );
        assert_eq!(
            topology.model_name(Some(1)).as_deref(),
            Some("AMD Ryzen 7 5800X 8-Core Processor#2")
        );
        assert_eq!(topology.only_package(), None);
    }

    /// The Raspberry Pi 5 dump has a `Model` line and no `physical id` line.
    #[test]
    fn a_machine_without_physical_ids_fakes_one_package() {
        let topology = CpuTopology::parse(fixtures::RASPBERRY_PI_5).unwrap();

        assert_eq!(topology.package_count(), 1);
        assert_eq!(
            topology.model_name(Some(0)).as_deref(),
            Some("Raspberry Pi Compute Module 5 Rev 1.0")
        );
        assert_eq!(topology.processor_count(0), 4);
    }

    #[test]
    fn cpuinfo_without_a_processor_is_an_error() {
        assert!(CpuTopology::parse("").is_err());
        assert!(CpuTopology::parse("some other file entirely\n").is_err());
    }

    #[test]
    fn an_unreadable_physical_id_is_an_error() {
        // Would otherwise parse to two packages.
        let bad_physical_id = concat!(
            "processor\t: 0\n",
            "model name\t: Test CPU\n",
            "physical id\t: 0\n",
            "\n",
            "processor\t: 1\n",
            "model name\t: Test CPU\n",
            "physical id\t: not a number\n",
        );

        let result = CpuTopology::parse(bad_physical_id);
        assert!(result.is_err(), "expected an error, got: {result:?}");
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("unreadable physical id"));

        let bad_apic_id = concat!(
            "processor\t: 0\n",
            "model name\t: Test CPU\n",
            "physical id\t: 0\n",
            "apicid\t\t: not a number\n",
        );
        let topology = CpuTopology::parse(bad_apic_id).unwrap();
        assert_eq!(topology.package_count(), 1);
        assert!(topology.apic_order().is_empty());
    }

    /// A running total across packages left every package but the last without a load channel.
    /// The dual Xeon dump has 8 logical processors per package.
    #[test]
    fn each_package_counts_its_own_processors() {
        let topology = CpuTopology::parse(fixtures::INTEL_DOUBLE_CPU).unwrap();

        assert_eq!(topology.processor_count(0), 8);
        assert_eq!(topology.processor_count(1), 8);
    }

    /// The dual Xeon dump's kernel interleaves the packages: even processors on package 0, odd
    /// on package 1.
    #[test]
    fn the_processor_map_follows_cpuinfo() {
        let topology = CpuTopology::parse(fixtures::INTEL_DOUBLE_CPU).unwrap();

        let owners = topology.processor_owners.borrow();
        assert_eq!(owners.len(), 16);
        for (processor_id, physical_id) in owners.iter().enumerate() {
            assert_eq!(*physical_id, Some((processor_id % 2) as PhysicalID));
        }
    }

    /// 3.1.0 lost per-package load when, for #529, it moved to a single whole-system load that
    /// only the last package could match.
    #[test]
    fn every_package_gets_its_own_load() {
        let topology = CpuTopology::parse(fixtures::INTEL_DOUBLE_CPU).unwrap();
        let percents = (0..16)
            .map(|cpu_id| CpuPercent {
                cpu_id,
                percent: if cpu_id % 2 == 0 { 100.0 } else { 0.0 },
            })
            .collect::<Vec<CpuPercent>>();

        assert_eq!(topology.package_load_percent(&percents, 0), Some(100.0));
        assert_eq!(topology.package_load_percent(&percents, 1), Some(0.0));
        assert_eq!(topology.package_load_percent(&percents, 2), None);
    }

    #[test]
    fn the_processor_map_is_refreshed_when_the_online_set_changes() {
        let topology = CpuTopology::parse(fixtures::INTEL_DOUBLE_CPU).unwrap();

        assert!(topology.owners_are_current(0..16));
        assert!(topology.owners_are_current(0..15).not());
        assert!(topology.owners_are_current(0..17).not());

        let processor_counts = topology
            .refresh_owners(fixtures::PACKAGE_1_OFFLINE)
            .unwrap();

        assert_eq!(
            processor_counts.unwrap().into_iter().collect::<Vec<_>>(),
            vec![(0, 1), (2, 1), (3, 1)]
        );
        // No change reports nothing, so nothing is logged.
        assert_eq!(
            topology
                .refresh_owners(fixtures::PACKAGE_1_OFFLINE)
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_package_averages_only_the_processors_that_reported() {
        let topology = CpuTopology::parse(fixtures::INTEL_DOUBLE_CPU).unwrap();
        let percent = |cpu_id: u16, percent: f32| CpuPercent { cpu_id, percent };

        let some_offline = [percent(0, 20.0), percent(2, 40.0), percent(1, 90.0)];
        assert_eq!(topology.package_load_percent(&some_offline, 0), Some(30.0));
        assert_eq!(topology.package_load_percent(&some_offline, 1), Some(90.0));

        // A package with every processor offline has no average, which `package_load` reports
        // as 0 so the channel stays in the status.
        let package_1_offline = [percent(0, 20.0), percent(2, 40.0)];
        assert_eq!(topology.package_load_percent(&package_1_offline, 1), None);
    }

    #[test]
    fn packages_are_ordered_by_apic_id() {
        // The ordinary case: the two orderings agree.
        let topology = CpuTopology::parse(fixtures::INTEL_DOUBLE_CPU).unwrap();
        assert_eq!(topology.apic_order(), [0, 1]);

        let topology = CpuTopology::parse(fixtures::INVERTED_APIC).unwrap();
        assert_eq!(topology.apic_order(), [1, 0]);
    }

    #[test]
    fn a_nameless_device_falls_back_to_the_lowest_known_name() {
        let topology = CpuTopology::parse(fixtures::INTEL_DOUBLE_CPU).unwrap();
        let expected = topology.model_name(Some(0)).unwrap();

        assert_eq!(topology.model_name(Some(7)), Some(expected.clone()));
        assert_eq!(topology.model_name(None), Some(expected));
    }

    #[test]
    fn frequencies_are_parsed_per_package() {
        let freqs = parse_freqs(fixtures::AMD_SINGLE_CPU);
        assert_eq!(freqs.len(), 1);
        assert_eq!(
            freqs.get(&0),
            Some(&CpuFreqs {
                avg: 3006,
                max: 4200,
                min: 1754
            })
        );

        let freqs = parse_freqs(fixtures::AMD_DOUBLE_CPU);
        assert_eq!(freqs.len(), 2);
        assert_eq!(
            freqs.get(&0),
            Some(&CpuFreqs {
                avg: 3006,
                max: 4200,
                min: 1754
            })
        );
        assert_eq!(
            freqs.get(&1),
            Some(&CpuFreqs {
                avg: 819,
                max: 1754,
                min: 196
            })
        );

        // A package whose processors all report the same frequency.
        let freqs = parse_freqs(fixtures::INTEL_SINGLE_CPU);
        assert_eq!(
            freqs.get(&0),
            Some(&CpuFreqs {
                avg: 800,
                max: 800,
                min: 800
            })
        );

        // None, rather than a fabricated 0.
        assert!(parse_freqs(fixtures::RASPBERRY_PI_5).is_empty());
        assert!(parse_freqs("").is_empty());
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn parsing_frequencies_into_last_polls_map_allocates_nothing() {
        let mut freqs = parse_freqs(fixtures::AMD_DOUBLE_CPU);

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            parse_freqs_into(fixtures::AMD_DOUBLE_CPU, &mut freqs, &mut []);
        });

        assert_eq!(freqs, parse_freqs(fixtures::AMD_DOUBLE_CPU));
        assert_eq!(allocations, 0);
    }

    #[test]
    fn a_parse_into_last_polls_map_keeps_nothing_of_it() {
        let mut freqs = parse_freqs(fixtures::AMD_DOUBLE_CPU);

        parse_freqs_into(fixtures::AMD_SINGLE_CPU, &mut freqs, &mut []);

        assert_eq!(freqs, parse_freqs(fixtures::AMD_SINGLE_CPU));
    }

    #[test]
    fn apple_silicon_is_named_by_its_device_tree_model() {
        let model = "Apple MacBook Pro (16-inch, M1 Max, 2021)";
        assert!(CpuTopology::parse(fixtures::APPLE_M1_MAX).is_err());
        let topology =
            CpuTopology::parse_with_board_model(fixtures::APPLE_M1_MAX, Some(model)).unwrap();
        assert_eq!(topology.package_count(), 1);
        assert_eq!(topology.model_name(Some(0)).as_deref(), Some(model));
        assert!(parse_freqs(fixtures::APPLE_M1_MAX).is_empty());
    }
    /// The buffer has room past the AMD dump's 16 processors.
    #[test]
    fn thread_frequencies_are_parsed_by_processor_id() {
        let mut freqs = HashMap::new();
        let mut thread_freqs = [Some(1); 20];

        parse_freqs_into(fixtures::AMD_SINGLE_CPU, &mut freqs, &mut thread_freqs);

        assert_eq!(thread_freqs[0], Some(3360));
        assert_eq!(thread_freqs[1], Some(4200));
        assert_eq!(thread_freqs[8], Some(3358));
        assert_eq!(thread_freqs[15], Some(3524));
        assert!(thread_freqs[..16].iter().all(Option::is_some));
        assert!(thread_freqs[16..].iter().all(Option::is_none));
        assert_eq!(freqs, parse_freqs(fixtures::AMD_SINGLE_CPU));
    }

    #[test]
    fn thread_frequencies_stay_within_the_buffer_and_fail_empty() {
        let mut freqs = HashMap::new();
        let mut thread_freqs = [None; 4];
        parse_freqs_into(fixtures::AMD_SINGLE_CPU, &mut freqs, &mut thread_freqs);
        assert!(thread_freqs.iter().all(Option::is_some));
        assert_eq!(freqs, parse_freqs(fixtures::AMD_SINGLE_CPU));

        let malformed = concat!(
            "processor\t: 0\n",
            "cpu MHz\t\t: 3000.0\n",
            "physical id\t: 0\n",
            "\n",
            "processor\t: 1\n",
            "cpu MHz\t\t: fast\n",
            "physical id\t: 0\n",
        );
        parse_freqs_into(malformed, &mut freqs, &mut thread_freqs);
        assert!(thread_freqs.iter().all(Option::is_none));
        assert!(freqs.is_empty());
    }

    /// The Intel dump's packages interleave processor ids. Processors 0 and 8 of the AMD dump are
    /// siblings of one core.
    #[test]
    fn package_threads_list_each_package_with_its_core_ids() {
        let topology = CpuTopology::parse(fixtures::INTEL_DOUBLE_CPU).unwrap();
        let ids = |physical_id| -> Vec<usize> {
            let threads = topology.package_threads(physical_id);
            threads.iter().map(|thread| thread.processor_id).collect()
        };
        assert_eq!(ids(0), vec![0, 2, 4, 6, 8, 10, 12, 14]);
        assert_eq!(ids(1), vec![1, 3, 5, 7, 9, 11, 13, 15]);
        assert_eq!(topology.package_threads(1)[6].core_id, Some(9));
        assert!(topology.package_threads(2).is_empty());

        let topology = CpuTopology::parse(fixtures::AMD_SINGLE_CPU).unwrap();
        let threads = topology.package_threads(0);
        assert_eq!(threads.len(), 16);
        assert_eq!(threads[0].core_id, Some(0));
        assert_eq!(threads[8].core_id, Some(0));
        assert_eq!(threads[9].core_id, Some(1));

        let topology = CpuTopology::parse(fixtures::INVERTED_APIC).unwrap();
        let threads = topology.package_threads(1);
        assert_eq!(
            threads,
            vec![PackageThread {
                processor_id: 1,
                core_id: None
            }]
        );
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn parsing_thread_frequencies_allocates_nothing() {
        let mut freqs = parse_freqs(fixtures::INTEL_DOUBLE_CPU);
        let mut thread_freqs = [None; 16];

        let ((), allocations) = crate::alloc_count::count_allocations(|| {
            parse_freqs_into(fixtures::INTEL_DOUBLE_CPU, &mut freqs, &mut thread_freqs);
        });

        assert!(thread_freqs.iter().all(Option::is_some));
        assert_eq!(allocations, 0);
    }
}

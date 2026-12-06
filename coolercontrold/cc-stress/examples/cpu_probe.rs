// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Experiment harness for CPU stress kernels. A diagnostic, not a product
//! path: it measures how much package power each kernel draws and how busy
//! it keeps the CPUs.
//!
//! Usage: `sudo cpu_probe [seconds] [variant ...]`
//!
//! Variants:
//! - `matrixprod`: the original scalar matrix product kernel, kept as a baseline.
//! - `builtin`: `cc_stress::run_cpu_stress`, whatever currently ships.
//! - `stress-ng`: `stress-ng --cpu N`, the daemon's other backend, as a reference.
//!
//! Power comes from the RAPL package counter, which needs root on current
//! kernels. Busy% comes from `/proc/stat` and works as any user.

// Diagnostic harness: precision of the reported averages is not load-bearing.
#![allow(clippy::cast_precision_loss)]

use std::time::{Duration, Instant};

const RAPL_ENERGY: &str = "/sys/class/powercap/intel-rapl:0/energy_uj";
const RAPL_RANGE: &str = "/sys/class/powercap/intel-rapl:0/max_energy_range_uj";
const DEFAULT_SECS: u16 = 20;
/// Clocks and power ramp for a moment after the threads start.
const WARMUP: Duration = Duration::from_secs(2);
/// Lets the package settle between variants.
const COOLDOWN: Duration = Duration::from_secs(5);
const MAT_SIZE: usize = 128;
const MAT_ELEMENTS: usize = MAT_SIZE * MAT_SIZE;

fn read_u64(path: &str) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// (busy, total) jiffies summed over all CPUs. Idle and iowait count as idle.
fn cpu_jiffies() -> Option<(u64, u64)> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let line = stat.lines().next()?.strip_prefix("cpu ")?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .filter_map(|f| f.parse().ok())
        .collect();
    let total: u64 = fields.iter().take(8).sum();
    let idle = fields.get(3)? + fields.get(4)?;
    Some((total - idle, total))
}

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    energy_uj: Option<u64>,
    jiffies: Option<(u64, u64)>,
}

fn sample() -> Sample {
    Sample {
        at: Instant::now(),
        energy_uj: read_u64(RAPL_ENERGY),
        jiffies: cpu_jiffies(),
    }
}

fn report(name: &str, start: Sample, end: Sample) {
    let secs = end.at.duration_since(start.at).as_secs_f64();
    let delta = match (start.energy_uj, end.energy_uj) {
        (Some(a), Some(b)) if b >= a => Some(b - a),
        // The counter wraps at max_energy_range_uj.
        (Some(a), Some(b)) => read_u64(RAPL_RANGE).map(|r| r - a + b),
        _ => None,
    };
    let watts = delta.map_or_else(
        || "    n/a  ".to_string(),
        |d| format!("{:7.1} W", d as f64 / 1e6 / secs),
    );
    let busy = match (start.jiffies, end.jiffies) {
        (Some((b0, t0)), Some((b1, t1))) if t1 > t0 => {
            format!("{:5.1}%", (b1 - b0) as f64 * 100.0 / (t1 - t0) as f64)
        }
        _ => "  n/a".to_string(),
    };
    println!("{name:<12} package {watts}   busy {busy}   over {secs:.1}s");
}

/// Verbatim copy of the original `cc_stress::cpu_stress_matrixprod`.
fn matrixprod(deadline: Instant) {
    let mut a = vec![0.0_f64; MAT_ELEMENTS];
    let mut b = vec![0.0_f64; MAT_ELEMENTS];
    let mut c = vec![0.0_f64; MAT_ELEMENTS];
    for i in 0..MAT_ELEMENTS {
        let v = 1.0 + (i as f64) * 1e-10;
        a[i] = v;
        b[i] = v;
    }
    while Instant::now() < deadline {
        for i in 0..MAT_SIZE {
            for j in 0..MAT_SIZE {
                let mut sum = 0.0_f64;
                for k in 0..MAT_SIZE {
                    sum = a[i * MAT_SIZE + k].mul_add(b[k * MAT_SIZE + j], sum);
                }
                c[i * MAT_SIZE + j] = sum;
            }
        }
        std::hint::black_box(&c);
        std::mem::swap(&mut a, &mut c);
    }
}

fn run_matrixprod(secs: u16) {
    let deadline = Instant::now() + Duration::from_secs(u64::from(secs));
    let handles: Vec<_> = (0..cc_stress::online_cpu_count())
        .map(|_| std::thread::spawn(move || matrixprod(deadline)))
        .collect();
    for handle in handles {
        let _ = handle.join();
    }
}

fn run_variant(name: &str, secs: u16) {
    let worker = match name {
        "matrixprod" => std::thread::spawn(move || run_matrixprod(secs)),
        "builtin" => std::thread::spawn(move || {
            cc_stress::run_cpu_stress(None, secs).expect("cpu stress");
        }),
        "stress-ng" => std::thread::spawn(move || {
            let threads = cc_stress::online_cpu_count().to_string();
            let timeout = secs.to_string();
            let status = std::process::Command::new("stress-ng")
                .args(["--cpu", &threads, "--timeout", &timeout, "--quiet"])
                .status();
            if let Err(err) = status {
                eprintln!("stress-ng failed to start: {err}");
            }
        }),
        other => {
            eprintln!("unknown variant: {other}");
            return;
        }
    };
    std::thread::sleep(WARMUP);
    let start = sample();
    // Stop sampling a second early so the window holds only full load.
    std::thread::sleep(
        Duration::from_secs(u64::from(secs)).saturating_sub(WARMUP + Duration::from_secs(1)),
    );
    let end = sample();
    let _ = worker.join();
    report(name, start, end);
}

fn main() {
    let mut args = std::env::args().skip(1).peekable();
    let secs = args
        .peek()
        .and_then(|a| a.parse::<u16>().ok())
        .inspect(|_| {
            args.next();
        })
        .unwrap_or(DEFAULT_SECS)
        .max(5);
    let mut variants: Vec<String> = args.collect();
    if variants.is_empty() {
        variants = vec!["matrixprod".to_string(), "builtin".to_string()];
    }
    if read_u64(RAPL_ENERGY).is_none() {
        eprintln!("RAPL package energy unreadable, reporting busy% only (run as root for watts)");
    }
    let idle_start = sample();
    std::thread::sleep(COOLDOWN);
    report("idle", idle_start, sample());
    for (i, name) in variants.iter().enumerate() {
        if i > 0 {
            std::thread::sleep(COOLDOWN);
        }
        run_variant(name, secs);
    }
}

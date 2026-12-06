// SPDX-FileCopyrightText: 2026 Guy Boldon, Eren Simsek and contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Hardware stress testing for thermal validation.
//!
//! Runs as a subprocess spawned by the daemon's `StressTestActor`. Each
//! stress mode (CPU, RAM, GPU, drive) is designed to push a specific
//! subsystem to maximum thermal output so users can verify their cooling
//! profiles under real load.
//!
//! # Architecture
//!
//! - **CPU**: Spawns N OS threads, each running a scalar matrix product
//!   (L2 traffic, calls, branches) with a step of independent vector FMA
//!   chains (AVX2 where available) before every multiply-add, so every
//!   part of the core is busy at once.
//! - **RAM**: Streams FMA results with non-temporal stores (AVX2) to
//!   bypass cache and stream directly to DRAM, stressing DIMMs and the
//!   memory controller.
//! - **GPU**: Uses wgpu compute shaders streaming through a ring of
//!   VRAM buffers, with several independent FMA chains per element so
//!   wide ALUs stay fed. Each adapter gets its own OS thread, because
//!   the per-submission wait blocks.
//! - **Drive**: Performs random 4 KiB `O_DIRECT` reads on a block
//!   device with 16 I/O threads to maximize IOPS and drive controller
//!   heat without write wear.
//!
//! # Unsafe usage
//!
//! Unsafe is used in this crate for:
//! - Manual aligned heap allocation (`alloc::alloc`/`dealloc`) because
//!   standard `Vec` cannot guarantee the 32-byte (SIMD) or 4096-byte
//!   (`O_DIRECT` page) alignment these workloads require.
//! - AVX2/FMA SIMD intrinsics, which are inherently unsafe in Rust.
//! - Linux syscalls (`nice`, `ioctl`, `pread`) that have no safe
//!   wrapper in the `nix` crate at the version we use.

use std::alloc;
use std::collections::HashMap;
use std::ops::Not;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

/// Default scheduling priority. Nice 0 ensures the kernel's schedutil
/// governor sees full PELT (Per-Entity Load Tracking) weight, driving
/// maximum P-state and clock speed. This matches the priority that
/// stress-ng children inherit from the daemon, keeping both backends
/// consistent.
const NICE_LEVEL: i32 = 0;

/// Independent FMA chains per CPU stress thread. FMA latency is ~4 cycles
/// on 2 ports, so 8 chains saturate a core; 12 leaves headroom and still
/// fits the 16 AVX2 registers.
const CPU_STRESS_CHAINS: usize = 12;
/// Widest vector the CPU kernels use (AVX2: 4 f64). AVX-512 measured no
/// hotter than AVX2 on Zen 5, so it is not used.
const CPU_STRESS_MAX_LANES: usize = 4;
/// Accumulator state, sized for the widest kernel.
const CPU_STRESS_ACC_F64S: usize = CPU_STRESS_CHAINS * CPU_STRESS_MAX_LANES;
/// Input buffer: 16 widest steps, 6 KiB. Stays in L1 even with two SMT
/// threads sharing a 32 KiB L1D, so loads never stall the FMA chains.
const CPU_STRESS_BUF_F64S: usize = CPU_STRESS_ACC_F64S * 16;
/// Per-step chain decay. `acc = acc * k + x` settles at `x / (1 - k)`,
/// so values stay normal: no overflow, no denormal microcode assists.
const CPU_STRESS_DECAY: f64 = 0.999_999;
/// Matrix dimension for the scalar half of CPU stress. Three 128x128 f64
/// matrices total 384 KiB: the column walk of B misses L1 and hits L2.
/// One product is ~2M steps, a few ms between deadline checks.
const MAT_SIZE: usize = 128;
/// 32 bytes = 256 bits, matching AVX2 register width. Required for
/// `_mm256_load_pd`/`_mm256_store_pd` which fault on unaligned addresses.
const SIMD_ALIGN: usize = 32;
/// Number of f64 values packed in one AVX2 256-bit register.
#[cfg(target_arch = "x86_64")]
const F64S_PER_AVX2: usize = 4;

/// Fraction of `MemAvailable` to allocate for RAM stress.
pub const RAM_STRESS_ALLOC_FRACTION: f64 = 0.8;

/// Per-buffer size for discrete GPUs (256 MiB, total ring = 2 GiB).
const MEM_STRESS_BUF_DISCRETE: u64 = 256 * 1024 * 1024;
/// Per-buffer size for integrated GPUs (16 MiB, total ring = 128 MiB).
const MEM_STRESS_BUF_INTEGRATED: u64 = 16 * 1024 * 1024;
/// Number of buffers forming the ring.
const MEM_STRESS_RING_SIZE: usize = 8;
/// Workgroup size for the streaming shader.
const MEM_STRESS_WORKGROUP: u32 = 256;
/// Compute iterations per element in the streaming shader, which sets the
/// shader's arithmetic intensity. Peak power sits where compute and memory
/// traffic both stay saturated: too few iterations and the kernel is a pure
/// bandwidth test, too many and memory traffic stops contributing heat.
///
/// Measured end to end on RDNA2 (RX 6750 XT, 230 W cap): 32 iterations drew
/// 219 W, 48 drew 224 W, 64 drew 215 W, 96 drew 204 W. The curve is flat
/// near the peak but falls off a cliff below it, so when in doubt err high.
/// Wider cards need more compute per byte to stay clear of that cliff.
const MEM_STRESS_COMPUTE_ITERS: u32 = 48;
// Below the measured cliff the kernel degenerates into a pure bandwidth
// test, which draws markedly less power.
const _: () = assert!(MEM_STRESS_COMPUTE_ITERS >= 16);

/// Per-read block size for drive stress (4 KiB). Small random reads
/// maximize IOPS (I/O operations per second), which stresses the drive
/// controller harder than fewer large reads. 4 KiB matches the typical
/// logical sector size and OS page size, ensuring each read is a
/// distinct command to the drive controller.
const DRIVE_STRESS_BLOCK_SIZE: usize = 4 * 1024;
/// Page alignment required for `O_DIRECT` buffers.
const DRIVE_STRESS_ALIGNMENT: usize = 4096;
/// Default number of I/O threads for drive stress. Each thread issues
/// synchronous `pread()` calls, so the thread count equals the maximum
/// I/O queue depth. Modern `NVMe` drives generate the most heat at high
/// queue depth; 16 threads provide a reasonable default without
/// overwhelming the system's thread scheduler.
pub const DRIVE_STRESS_DEFAULT_THREADS: u16 = 16;
/// Number of reads between deadline checks. With 4 KiB blocks, each
/// pread completes in ~10-50us on `NVMe`, so 2048 reads takes ~20-100 ms
/// between time checks.
const READS_PER_DEADLINE_CHECK: u32 = 2048;

/// Returns the number of logical processors by counting entries in /proc/cpuinfo.
/// This is not restricted by CPU affinity or cgroup limits
/// (unlike `available_parallelism`).
#[must_use]
pub fn online_cpu_count() -> u16 {
    std::fs::read_to_string("/proc/cpuinfo")
        .map_or(1, |content| {
            // CPU count safely capped at u16::MAX (65535 cores).
            u16::try_from(
                content
                    .lines()
                    .filter(|line| line.starts_with("processor"))
                    .count(),
            )
            .unwrap_or(u16::MAX)
        })
        .max(1)
}

/// Returns available system memory in bytes from /proc/meminfo.
///
/// # Errors
///
/// Returns an error if /proc/meminfo cannot be read or parsed.
pub fn available_memory_bytes() -> Result<u64> {
    let content = std::fs::read_to_string("/proc/meminfo")
        .map_err(|e| anyhow!("Failed to read /proc/meminfo: {e}"))?;
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb_str = rest.trim().strip_suffix("kB").unwrap_or(rest).trim();
            let kb: u64 = kb_str
                .parse()
                .map_err(|e| anyhow!("Failed to parse MemAvailable: {e}"))?;
            return Ok(kb * 1024);
        }
    }
    Err(anyhow!("MemAvailable not found in /proc/meminfo"))
}

/// Reset CPU affinity to all online CPUs.
/// The daemon may be restricted to a single CPU by systemd, and child
/// processes inherit that mask. We need full access for stress testing.
///
/// Sets every bit: online IDs can be sparse (SMT off at runtime), and the
/// kernel drops offline and cpuset excluded CPUs itself. Does not allocate
/// on success, so it is safe in `pre_exec`; only the error path allocates.
///
/// # Errors
///
/// Returns an error if the affinity mask cannot be applied.
pub fn reset_cpu_affinity() -> Result<()> {
    let cpu_set = full_cpu_mask()?;
    nix::sched::sched_setaffinity(nix::unistd::Pid::from_raw(0), &cpu_set)
        .map_err(|e| anyhow!("Failed to reset CPU affinity: {e}"))
}

/// Affinity mask with every bit set. Built on the stack.
fn full_cpu_mask() -> Result<nix::sched::CpuSet> {
    let mut cpu_set = nix::sched::CpuSet::new();
    for i in 0..nix::sched::CpuSet::count() {
        cpu_set
            .set(i)
            .map_err(|e| anyhow!("Failed to set CPU {i} in affinity mask: {e}"))?;
    }
    Ok(cpu_set)
}

/// Lower this process's scheduling priority so stress workloads do not
/// starve the daemon or desktop. Uses `libc::nice()` directly because
/// `nix` 0.31 does not provide a safe wrapper for it.
fn set_nice_level() -> Result<()> {
    // SAFETY: nice() is always safe to call. It cannot corrupt memory;
    // it only asks the kernel to adjust this process's scheduling
    // priority. No pointers, no shared state, no invariants to uphold.
    let result = unsafe { libc::nice(NICE_LEVEL) };
    // nice() returns -1 on error, but -1 is also a valid new priority.
    // The only way to distinguish: clear errno before the call (libc
    // does this), then check errno after. If errno is 0, the call
    // succeeded even though the return value is -1.
    if result == -1 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(0) {
            return Err(anyhow!("Failed to set nice level: {err}"));
        }
    }
    Ok(())
}

/// Heap buffer with guaranteed 32-byte alignment for AVX2 SIMD loads/stores.
///
/// Standard `Vec<f64>` only guarantees 8-byte alignment (f64's natural
/// alignment). AVX2 aligned instructions (`_mm256_load_pd`,
/// `_mm256_store_pd`) require 32-byte alignment and will segfault on
/// unaligned addresses. Manual allocation via `alloc::alloc` lets us
/// specify the exact alignment the hardware needs.
///
/// Owns its allocation and frees it on drop. Not `Send` by default
/// (raw pointer), but only used within the thread that creates it.
struct AlignedBuffer {
    ptr: *mut f64,
    layout: alloc::Layout,
    len: usize,
}

impl AlignedBuffer {
    fn new(count: usize) -> Self {
        let size = count * size_of::<f64>();
        let layout = alloc::Layout::from_size_align(size, SIMD_ALIGN).expect("valid layout");
        // SAFETY: Layout has non-zero size (count > 0 for all callers)
        // and valid alignment (SIMD_ALIGN is a power of two). alloc()
        // returns a pointer to `size` bytes with the requested alignment,
        // or null on failure.
        let ptr = unsafe { alloc::alloc(layout) };
        if ptr.is_null() {
            alloc::handle_alloc_error(layout);
        }
        // Alignment is sound: SIMD_ALIGN (32) exceeds f64's alignment (8).
        #[allow(clippy::cast_ptr_alignment)]
        let ptr = ptr.cast::<f64>();
        // SAFETY: alloc() just returned a valid, non-null pointer to
        // `count * size_of::<f64>()` bytes. Casting to `*mut f64` and
        // building a slice of `count` elements is in bounds.
        let init_slice = unsafe { std::slice::from_raw_parts_mut(ptr, count) };
        // Initialize to small positive values (1.0 + epsilon). Values
        // near zero risk becoming IEEE 754 denormals, which modern CPUs
        // handle in microcode at 50-100x penalty per operation. That
        // would throttle the stress loop instead of maximizing heat.
        for (i, elem) in init_slice.iter_mut().enumerate() {
            // Precision loss is intentional; exact init values do not matter.
            #[allow(clippy::cast_precision_loss)]
            {
                *elem = 1.0 + (i as f64) * 1e-10;
            }
        }
        Self {
            ptr,
            layout,
            len: count,
        }
    }

    /// Raw pointer access for AVX2 intrinsics that require `*mut f64`.
    #[cfg(target_arch = "x86_64")]
    fn as_mut_ptr(&mut self) -> *mut f64 {
        self.ptr
    }

    /// Safe read-only slice view.
    fn as_slice(&self) -> &[f64] {
        // SAFETY: ptr points to self.len initialized f64 elements that
        // remain valid until drop. The slice borrows &self.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    /// Safe slice view for scalar (non-SIMD) code paths.
    fn as_mut_slice(&mut self) -> &mut [f64] {
        // SAFETY: ptr points to self.len initialized f64 elements that
        // remain valid and exclusively owned until drop. The slice
        // borrows &mut self, preventing aliasing.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        // SAFETY: ptr was allocated with alloc::alloc(self.layout) in
        // new(). We pass the same layout back to dealloc, satisfying the
        // allocator contract. No other code frees this pointer.
        unsafe { alloc::dealloc(self.ptr.cast(), self.layout) };
    }
}

/// CPU stress kernel, picked once per run by runtime feature detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CpuKernel {
    #[cfg(target_arch = "x86_64")]
    Avx2,
    Scalar,
}

impl CpuKernel {
    /// The widest kernel this CPU can run. AVX-512 measured no hotter
    /// than AVX2 on Zen 5, so it is not used.
    fn detect() -> Self {
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
                return Self::Avx2;
            }
        }
        Self::Scalar
    }

    fn name(self) -> &'static str {
        match self {
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => "avx2",
            Self::Scalar => "scalar",
        }
    }

    /// One matrix product, carrying the vector chains in `acc`.
    fn multiply<const N: usize>(
        self,
        buf: &AlignedBuffer,
        acc: &mut [f64; CPU_STRESS_ACC_F64S],
        mats: &mut Matrices<N>,
    ) {
        assert_eq!(buf.len, CPU_STRESS_BUF_F64S);
        match self {
            // SAFETY: detect() only returns Avx2 when avx2 and fma are
            // present. buf is SIMD_ALIGN aligned and holds
            // CPU_STRESS_BUF_F64S f64s.
            #[cfg(target_arch = "x86_64")]
            Self::Avx2 => unsafe { cpu_multiply_avx2(buf.ptr, acc, mats) },
            Self::Scalar => cpu_multiply_scalar(buf.as_slice(), acc, mats),
        }
    }
}

/// Run CPU stress test on N threads.
///
/// Each thread computes C = A x B with a scalar multiply-add chain and,
/// before every multiply-add, advances `CPU_STRESS_CHAINS` independent
/// vector FMA chains fed from L1. The out-of-order engine overlaps the two,
/// so FMA ports, load ports, L2, and the branch front end all stay busy.
/// Neither half alone draws as much: the scalar chain leaves the FP units
/// idle, and pure FMA concentrates heat until the cores throttle.
///
/// # Errors
///
/// Returns an error if CPU affinity or nice level cannot be set.
pub fn run_cpu_stress(threads: Option<u16>, timeout_secs: u16) -> Result<()> {
    reset_cpu_affinity()?;
    set_nice_level()?;

    let num_threads = threads.unwrap_or_else(online_cpu_count);
    let kernel = CpuKernel::detect();
    eprintln!(
        "CPU stress: {num_threads} threads, {timeout_secs}s, {} (pid: {})",
        kernel.name(),
        std::process::id()
    );

    let duration = Duration::from_secs(u64::from(timeout_secs));
    let deadline = Instant::now() + duration;
    let mut handles = Vec::with_capacity(num_threads as usize);

    for i in 0..num_threads {
        handles.push(std::thread::spawn(move || {
            cpu_stress_thread(kernel, u64::from(i), deadline);
        }));
    }

    for handle in handles {
        let _ = handle.join();
    }

    Ok(())
}

fn cpu_stress_thread(kernel: CpuKernel, seed: u64, deadline: Instant) {
    let buf = cpu_stress_buffer(seed);
    let mut acc = [1.0_f64; CPU_STRESS_ACC_F64S];
    let mut mats = Matrices::<MAT_SIZE>::new();
    while Instant::now() < deadline {
        kernel.multiply(&buf, &mut acc, &mut mats);
    }
    std::hint::black_box(&acc);
}

/// Fills the input buffer with random values in [0.5, 1.5). Varied bits
/// toggle more transistors per FMA than a near-constant pattern.
fn cpu_stress_buffer(seed: u64) -> AlignedBuffer {
    let mut buf = AlignedBuffer::new(CPU_STRESS_BUF_F64S);
    let mut rng = XorShift64::new(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    for elem in buf.as_mut_slice() {
        // Top 53 bits form an exact f64 fraction in [0, 1).
        #[allow(clippy::cast_precision_loss)]
        let unit = (rng.next() >> 11) as f64 / (1_u64 << 53) as f64;
        *elem = 0.5 + unit;
    }
    debug_assert_eq!(buf.len, CPU_STRESS_BUF_F64S);
    buf
}

/// Row-major N x N matrices for the scalar half of CPU stress.
struct Matrices<const N: usize> {
    a: Vec<f64>,
    b: Vec<f64>,
    c: Vec<f64>,
}

impl<const N: usize> Matrices<N> {
    /// A near 1 and B near 1/N, so each product C = A x B stays near 1:
    /// values remain normal across any run length.
    fn new() -> Self {
        // Precision loss is intentional; exact init values do not matter.
        #[allow(clippy::cast_precision_loss)]
        let a: Vec<f64> = (0..N * N).map(|i| 1.0 + (i as f64) * 1e-10).collect();
        #[allow(clippy::cast_precision_loss)]
        let b = a.iter().map(|v| v / N as f64).collect();
        Self {
            a,
            b,
            c: vec![0.0; N * N],
        }
    }

    /// C = A x B, calling `step(k)` before every multiply-add, then A = C so
    /// the next product depends on this one.
    // Inlined so the step closure compiles inside each kernel's target features.
    #[allow(clippy::inline_always)]
    #[inline(always)]
    fn multiply(&mut self, mut step: impl FnMut(usize)) {
        debug_assert!(N > 0);
        debug_assert!(self.a.len() == N * N && self.b.len() == N * N && self.c.len() == N * N);
        for i in 0..N {
            for j in 0..N {
                let mut sum = 0.0_f64;
                for k in 0..N {
                    // Step first: measured 6% more package power on Zen 5
                    // than stepping after the call.
                    step(k);
                    sum = scalar_madd(self.a[i * N + k], self.b[k * N + j], sum);
                }
                self.c[i * N + j] = sum;
            }
        }
        std::mem::swap(&mut self.a, &mut self.c);
    }
}

/// Scalar multiply-add behind an opaque call. The call and return keep the
/// front end and branch units busy beside the vector chains: measured on
/// Zen 5 at +5% package power over an inlined FMA. On baseline `x86_64`,
/// `mul_add` is itself a libm call.
#[inline(never)]
fn scalar_madd(a: f64, b: f64, sum: f64) -> f64 {
    a.mul_add(b, sum)
}

/// `a * k + x`, fused where the target has a hardware FMA. On baseline
/// `x86_64`, `mul_add` would be a libm call per element.
#[allow(clippy::inline_always)]
#[inline(always)]
fn fused(a: f64, k: f64, x: f64) -> f64 {
    #[cfg(any(target_arch = "aarch64", target_feature = "fma"))]
    {
        a.mul_add(k, x)
    }
    #[cfg(not(any(target_arch = "aarch64", target_feature = "fma")))]
    {
        a * k + x
    }
}

/// Portable kernel. Independent chains let LLVM vectorize it (NEON on aarch64).
fn cpu_multiply_scalar<const N: usize>(
    buf: &[f64],
    acc: &mut [f64; CPU_STRESS_ACC_F64S],
    mats: &mut Matrices<N>,
) {
    // as_chunks drops a remainder; steps.len() must be nonzero.
    const _: () = assert!(CPU_STRESS_BUF_F64S.is_multiple_of(CPU_STRESS_CHAINS));
    const _: () = assert!(CPU_STRESS_BUF_F64S >= CPU_STRESS_CHAINS);
    debug_assert_eq!(buf.len(), CPU_STRESS_BUF_F64S);
    let k = std::hint::black_box(CPU_STRESS_DECAY);
    let steps = buf.as_chunks::<CPU_STRESS_CHAINS>().0;
    let mut chains = [0.0_f64; CPU_STRESS_CHAINS];
    chains.copy_from_slice(&acc[..CPU_STRESS_CHAINS]);
    mats.multiply(|n| {
        // Opaque per step, or LLVM hoists the invariant loads into registers.
        let steps = std::hint::black_box(steps);
        for (a, x) in chains.iter_mut().zip(&steps[n % steps.len()]) {
            *a = fused(*a, k, *x);
        }
    });
    acc[..CPU_STRESS_CHAINS].copy_from_slice(&chains);
}

/// AVX2 kernel: 12 ymm chains, each FMA taking its addend from L1.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
// buf is SIMD_ALIGN aligned with CPU_STRESS_BUF_F64S elements, so every
// aligned load below stays in bounds.
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn cpu_multiply_avx2<const N: usize>(
    buf: *const f64,
    acc: &mut [f64; CPU_STRESS_ACC_F64S],
    mats: &mut Matrices<N>,
) {
    use std::arch::x86_64::{
        _mm256_fmadd_pd, _mm256_load_pd, _mm256_loadu_pd, _mm256_set1_pd, _mm256_setzero_pd,
        _mm256_storeu_pd,
    };
    const STEP: usize = CPU_STRESS_CHAINS * F64S_PER_AVX2;
    const STEPS: usize = CPU_STRESS_BUF_F64S / STEP;
    // Soundness: STEPS * STEP <= buf len, chain loads fit acc, and every
    // aligned load offset is a SIMD_ALIGN multiple. k takes one ymm.
    const _: () = assert!(STEPS > 0);
    const _: () = assert!(F64S_PER_AVX2 <= CPU_STRESS_MAX_LANES);
    const _: () = assert!((F64S_PER_AVX2 * size_of::<f64>()).is_multiple_of(SIMD_ALIGN));
    const _: () = assert!(CPU_STRESS_CHAINS < 16);

    let k = _mm256_set1_pd(std::hint::black_box(CPU_STRESS_DECAY));
    let mut chains = [_mm256_setzero_pd(); CPU_STRESS_CHAINS];
    for (i, chain) in chains.iter_mut().enumerate() {
        *chain = _mm256_loadu_pd(acc.as_ptr().add(i * F64S_PER_AVX2));
    }
    mats.multiply(|n| {
        // Opaque per step, or LLVM hoists the invariant loads into registers.
        let base = std::hint::black_box(buf).add((n % STEPS) * STEP);
        for (i, chain) in chains.iter_mut().enumerate() {
            *chain = _mm256_fmadd_pd(*chain, k, _mm256_load_pd(base.add(i * F64S_PER_AVX2)));
        }
    });
    for (i, chain) in chains.iter().enumerate() {
        _mm256_storeu_pd(acc.as_mut_ptr().add(i * F64S_PER_AVX2), *chain);
    }
}

/// Run RAM stress test by streaming read-modify-write across a large allocation.
/// Stresses DIMMs and the CPU's memory controller for maximum memory heat.
///
/// # Errors
///
/// Returns an error if CPU affinity or nice level cannot be set.
pub fn run_ram_stress(alloc_bytes: u64, timeout_secs: u16) -> Result<()> {
    reset_cpu_affinity()?;
    set_nice_level()?;

    let num_threads = online_cpu_count();
    let per_thread_f64s = (alloc_bytes / u64::from(num_threads) / 8) as usize;
    let per_thread_bytes = per_thread_f64s * 8;
    let total_mb = u64::from(num_threads) * per_thread_bytes as u64 / (1024 * 1024);
    eprintln!(
        "RAM stress: {num_threads} threads, {total_mb} MiB total, {timeout_secs}s (pid: {})",
        std::process::id()
    );

    let duration = Duration::from_secs(u64::from(timeout_secs));
    let deadline = Instant::now() + duration;
    let mut handles = Vec::with_capacity(num_threads as usize);

    for _ in 0..num_threads {
        handles.push(std::thread::spawn(move || {
            let mut buf = AlignedBuffer::new(per_thread_f64s);
            #[cfg(target_arch = "x86_64")]
            if is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma") {
                // SAFETY: AVX2+FMA support confirmed by runtime feature detection.
                unsafe { ram_stress_loop_avx2(buf.as_mut_ptr(), buf.len, deadline) };
                return;
            }
            ram_stress_loop_scalar(buf.as_mut_slice(), deadline);
        }));
    }

    for handle in handles {
        let _ = handle.join();
    }

    Ok(())
}

/// Scalar RAM stress: 4x-unrolled sequential read-modify-write.
///
/// Sequential access is intentional: it lets the hardware prefetcher
/// run at full speed, maximizing sustained memory bandwidth (and thus
/// DIMM and memory controller heat). Random access would bottleneck on
/// TLB misses and prefetch failures instead of raw bandwidth.
///
/// The 4x unroll gives the CPU's out-of-order engine independent
/// operations to overlap, hiding memory latency.
fn ram_stress_loop_scalar(buf: &mut [f64], deadline: Instant) {
    let multiplier = 1.000_000_000_1_f64;
    let addend = 0.999_999_999_9_f64;
    let len = buf.len();
    let unrolled = len / 4 * 4;
    while Instant::now() < deadline {
        // Unrolled sequential sweep for maximum hardware prefetcher utilization.
        let mut i = 0;
        while i < unrolled {
            buf[i] = buf[i].mul_add(multiplier, addend);
            buf[i + 1] = buf[i + 1].mul_add(multiplier, addend);
            buf[i + 2] = buf[i + 2].mul_add(multiplier, addend);
            buf[i + 3] = buf[i + 3].mul_add(multiplier, addend);
            i += 4;
        }
        for elem in &mut buf[unrolled..len] {
            *elem = elem.mul_add(multiplier, addend);
        }
    }
    std::hint::black_box(buf[0]);
}

/// AVX2 RAM stress: non-temporal stores bypass all cache levels and
/// write directly to DRAM via write-combining buffers.
///
/// This is the key difference from CPU stress: `_mm256_stream_pd`
/// (VMOVNTPD) avoids polluting L1/L2/L3 cache, forcing every write to
/// travel the full path to the DIMMs. Combined with sequential access
/// (prefetcher-friendly), this saturates memory bandwidth.
///
/// `_mm_sfence` (SFENCE) after each full sweep ensures all
/// non-temporal stores are globally visible before the next pass.
/// Without it, stores could linger in write-combining buffers
/// indefinitely, reducing effective bandwidth.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
// Suppresses per-intrinsic unsafe blocks inside this already-unsafe fn.
// The buffer is 32-byte aligned (AlignedBuffer guarantees SIMD_ALIGN),
// and all pointer offsets stay within the allocated region.
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn ram_stress_loop_avx2(buf: *mut f64, len: usize, deadline: Instant) {
    use std::arch::x86_64::{
        _mm256_fmadd_pd, _mm256_load_pd, _mm256_set1_pd, _mm256_stream_pd, _mm_sfence,
    };

    let vmul = _mm256_set1_pd(1.000_000_000_1);
    let vadd = _mm256_set1_pd(0.999_999_999_9);
    let chunks = len / F64S_PER_AVX2;
    // Process 4 consecutive 32-byte vectors (128 bytes) per iteration.
    let unrolled = chunks / 4 * 4;

    while Instant::now() < deadline {
        let mut i = 0;
        while i < unrolled {
            let off0 = i * F64S_PER_AVX2;
            let p0 = buf.add(off0);
            let v0 = _mm256_load_pd(p0);
            _mm256_stream_pd(p0, _mm256_fmadd_pd(v0, vmul, vadd));

            let p1 = buf.add(off0 + F64S_PER_AVX2);
            let v1 = _mm256_load_pd(p1);
            _mm256_stream_pd(p1, _mm256_fmadd_pd(v1, vmul, vadd));

            let p2 = buf.add(off0 + F64S_PER_AVX2 * 2);
            let v2 = _mm256_load_pd(p2);
            _mm256_stream_pd(p2, _mm256_fmadd_pd(v2, vmul, vadd));

            let p3 = buf.add(off0 + F64S_PER_AVX2 * 3);
            let v3 = _mm256_load_pd(p3);
            _mm256_stream_pd(p3, _mm256_fmadd_pd(v3, vmul, vadd));

            i += 4;
        }
        // Handle remaining chunks.
        for j in unrolled..chunks {
            let p = buf.add(j * F64S_PER_AVX2);
            let v = _mm256_load_pd(p);
            _mm256_stream_pd(p, _mm256_fmadd_pd(v, vmul, vadd));
        }
        _mm_sfence();
    }
}

/// Xorshift64 PRNG for generating random block device read offsets.
///
/// Not cryptographically secure, but that is irrelevant here. We only
/// need a fast, uniform-ish distribution of offsets to prevent the
/// drive's read cache from absorbing all the I/O. The xorshift family
/// has zero allocation, no heap, and compiles to ~6 instructions.
struct XorShift64(u64);

impl XorShift64 {
    fn new(seed: u64) -> Self {
        // Xorshift gets stuck in the zero state forever if initialized
        // with zero. OR-ing with 1 guarantees a non-zero starting state.
        Self(seed | 1)
    }

    /// Shift constants (13, 7, 17) are from Marsaglia's 2003 paper
    /// "Xorshift RNGs". This triple has a full 2^64 - 1 period.
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

/// Page-aligned (4096-byte) heap buffer for `O_DIRECT` reads.
///
/// Linux `O_DIRECT` requires the user-space buffer to be aligned to the
/// block device's logical sector size (typically 512 or 4096 bytes).
/// Standard `Vec<u8>` only guarantees 1-byte alignment. Manual
/// allocation via `alloc::alloc` lets us specify page alignment.
struct DirectIoBuffer {
    ptr: *mut u8,
    layout: alloc::Layout,
}

// SAFETY: Raw pointers are `!Send` by default as a conservative lint,
// but this buffer is a sole-ownership heap allocation (like a `Box`).
// Only one thread ever holds it, and ownership is moved (not shared)
// into the drive stress thread via `std::thread::spawn(move || ...)`.
unsafe impl Send for DirectIoBuffer {}

impl DirectIoBuffer {
    fn new(size: usize) -> Self {
        let layout =
            alloc::Layout::from_size_align(size, DRIVE_STRESS_ALIGNMENT).expect("valid layout");
        // SAFETY: Layout is non-zero (DRIVE_STRESS_BLOCK_SIZE > 0) and
        // alignment is a power of two (4096). Returns a pointer to
        // `size` bytes at the requested alignment.
        let ptr = unsafe { alloc::alloc(layout) };
        if ptr.is_null() {
            alloc::handle_alloc_error(layout);
        }
        Self { ptr, layout }
    }

    /// Raw pointer for `libc::pread`, which requires `*mut c_void`.
    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr
    }

    /// Safe read-only view, used for `black_box` at loop end.
    fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr points to self.layout.size() allocated bytes that
        // remain valid until drop. The shared borrow of &self prevents
        // concurrent mutation.
        unsafe { std::slice::from_raw_parts(self.ptr, self.layout.size()) }
    }
}

impl Drop for DirectIoBuffer {
    fn drop(&mut self) {
        // SAFETY: ptr was allocated with alloc::alloc(self.layout) in
        // new(). Same layout is passed to dealloc. No double-free: this
        // is the only deallocation path (drop runs exactly once).
        unsafe { alloc::dealloc(self.ptr, self.layout) };
    }
}

// BLKGETSIZE64 ioctl number, computed from the Linux kernel macro:
//   _IOR(0x12, 114, sizeof(u64))
// Breakdown: direction=read (0x80000000) | size=8 bytes (8 << 16) |
//            type=0x12 (block device) | nr=114
// This is a stable kernel ABI, safe to hardcode.
// Type is `libc::Ioctl` to match the ioctl() signature on both glibc
// (c_ulong) and musl (c_int).
// Wrapping and sign loss are intentional: the kernel ioctl number's
// bit pattern must be preserved regardless of the platform's Ioctl type.
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
const BLKGETSIZE64: libc::Ioctl = 0x8008_1272_u32 as i32 as libc::Ioctl;

/// Returns the size of a block device in bytes via the BLKGETSIZE64
/// ioctl. Used to compute the valid offset range for random reads.
fn block_device_size(path: &str) -> Result<u64> {
    let file = std::fs::File::open(path)
        .map_err(|e| anyhow!("Failed to open block device {path}: {e}"))?;
    let fd = file.as_raw_fd();
    let mut size: u64 = 0;
    // SAFETY: Three conditions for a sound ioctl call:
    // 1. fd is a valid, open file descriptor (File::open succeeded).
    // 2. BLKGETSIZE64 expects a `*mut u64` as its third argument, and
    //    `&mut size` provides exactly that with correct alignment.
    // 3. The kernel writes exactly 8 bytes (u64) into the pointer;
    //    our local variable has that size.
    let ret = unsafe { libc::ioctl(fd, BLKGETSIZE64, &mut size) };
    if ret < 0 {
        return Err(anyhow!(
            "BLKGETSIZE64 ioctl failed on {path}: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(size)
}

/// Run drive stress test with random read-only I/O using `O_DIRECT`.
/// Performs random reads on the specified block device to generate heat
/// without causing any drive wear (reads only, no writes).
///
/// # Errors
///
/// Returns an error if the device path is not a block device, is too
/// small, or if CPU affinity/nice level cannot be set.
pub fn run_drive_stress(device_path: &str, threads: u16, timeout_secs: u16) -> Result<()> {
    reset_cpu_affinity()?;
    set_nice_level()?;

    let metadata =
        std::fs::metadata(device_path).map_err(|e| anyhow!("Failed to stat {device_path}: {e}"))?;
    if !metadata.file_type().is_block_device() {
        return Err(anyhow!("{device_path} is not a block device"));
    }

    let device_size = block_device_size(device_path)?;
    let block_size = DRIVE_STRESS_BLOCK_SIZE as u64;
    if device_size < block_size {
        return Err(anyhow!(
            "Device {device_path} too small ({device_size} bytes) for stress testing"
        ));
    }
    let max_offset = device_size - block_size;

    eprintln!(
        "Drive stress: {device_path}, {threads} threads, {timeout_secs}s, \
         {device_size} bytes (pid: {})",
        std::process::id()
    );

    let duration = Duration::from_secs(u64::from(timeout_secs));
    let deadline = Instant::now() + duration;
    let path = device_path.to_string();
    let mut handles = Vec::with_capacity(threads as usize);

    for thread_idx in 0..threads {
        let path = path.clone();
        handles.push(std::thread::spawn(move || {
            drive_stress_thread(&path, thread_idx, max_offset, deadline);
        }));
    }

    for handle in handles {
        let _ = handle.join();
    }

    Ok(())
}

/// Per-thread drive stress worker.
///
/// Opens the block device with `O_DIRECT` to bypass the kernel page
/// cache. Without `O_DIRECT`, repeated reads would be served from RAM
/// after the first pass, generating zero drive activity. `O_DIRECT`
/// forces every read to hit the physical drive.
///
/// Reads are random to defeat the drive's internal read-ahead cache
/// and force seek operations (on HDDs) or spread wear evenly across
/// NAND pages (on SSDs). Read-only by design to avoid drive wear.
fn drive_stress_thread(path: &str, thread_idx: u16, max_offset: u64, deadline: Instant) {
    use std::fs::OpenOptions;
    use std::os::unix::fs::OpenOptionsExt;

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)
    {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Thread {thread_idx}: failed to open {path}: {e}");
            return;
        }
    };
    let fd = file.as_raw_fd();

    let mut buf = DirectIoBuffer::new(DRIVE_STRESS_BLOCK_SIZE);
    // Mix thread index with a large prime (from PCG's default
    // multiplier) and XOR with nanosecond time. This gives each thread
    // a different random offset sequence, spreading I/O across the
    // full device instead of all threads reading the same blocks.
    // Truncation is intentional: we only need entropy for PRNG seeding.
    #[allow(clippy::cast_possible_truncation)]
    let seed = u64::from(thread_idx).wrapping_mul(6_364_136_223_846_793_005)
        ^ (Instant::now().elapsed().as_nanos() as u64);
    let mut rng = XorShift64::new(seed);

    while Instant::now() < deadline {
        for _ in 0..READS_PER_DEADLINE_CHECK {
            // Align offset to DRIVE_STRESS_BLOCK_SIZE boundary.
            let offset = (rng.next() % (max_offset / DRIVE_STRESS_BLOCK_SIZE as u64))
                * DRIVE_STRESS_BLOCK_SIZE as u64;
            // SAFETY: pread reads into a user-supplied buffer without
            // modifying the file descriptor's offset (thread-safe).
            // - fd: valid open file descriptor (OpenOptions above).
            // - buf: page-aligned (DirectIoBuffer), satisfying O_DIRECT.
            // - count: DRIVE_STRESS_BLOCK_SIZE matches buf's allocation.
            // - offset: within [0, device_size - block_size], guaranteed
            //   by max_offset computation in run_drive_stress.
            // Wrap is not possible: max device offset fits in i64.
            #[allow(clippy::cast_possible_wrap)]
            let _ret = unsafe {
                libc::pread(
                    fd,
                    buf.as_mut_ptr().cast(),
                    DRIVE_STRESS_BLOCK_SIZE,
                    offset as libc::off_t,
                )
            };
            // Transient I/O errors are expected on some drives; ignore.
        }
    }
    // Prevent the compiler from optimizing away the read loop by
    // marking the buffer content as observable.
    std::hint::black_box(buf.as_slice()[0]);
}

/// PCI vendor and device IDs identifying one GPU model, as printed in
/// `/sys/.../uevent` `PCI_ID` and reported by `wgpu::AdapterInfo`. This is
/// the only identity the two share: wgpu does not expose the PCI slot.
///
/// Held as `u32` because that is what wgpu reports. Real PCI IDs are 16-bit,
/// but GL drivers report whatever they like and truncating would silently
/// alias two different adapters onto one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuPciId {
    pub vendor: u32,
    pub device: u32,
}

impl GpuPciId {
    fn matches(self, info: &wgpu::AdapterInfo) -> bool {
        self.vendor == info.vendor && self.device == info.device
    }
}

impl From<&wgpu::AdapterInfo> for GpuPciId {
    fn from(info: &wgpu::AdapterInfo) -> Self {
        Self {
            vendor: info.vendor,
            device: info.device,
        }
    }
}

/// Which enumerated GPU to stress. Identical cards share a PCI ID, so the
/// position in `list_gpu_adapters` is what tells them apart; the ID rides
/// along to catch a list that shifted between listing and starting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuSelection {
    pub index: usize,
    pub pci_id: GpuPciId,
}

impl std::str::FromStr for GpuPciId {
    type Err = anyhow::Error;

    /// Parses `vendor:device` in hex, e.g. `1002:73df`.
    fn from_str(s: &str) -> Result<Self> {
        let (vendor, device) = s
            .split_once(':')
            .ok_or_else(|| anyhow!("GPU PCI ID must be vendor:device in hex, got '{s}'"))?;
        Ok(Self {
            vendor: u32::from_str_radix(vendor.trim(), 16)
                .map_err(|e| anyhow!("Invalid GPU vendor ID '{vendor}': {e}"))?,
            device: u32::from_str_radix(device.trim(), 16)
                .map_err(|e| anyhow!("Invalid GPU device ID '{device}': {e}"))?,
        })
    }
}

impl std::fmt::Display for GpuPciId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vendor, self.device)
    }
}

/// One enumerated GPU, as the daemon needs to describe it to the user.
#[derive(Debug, Clone)]
pub struct GpuAdapterInfo {
    pub pci_id: GpuPciId,
    /// Driver-reported name, e.g. "AMD Radeon RX 6750 XT (RADV NAVI22)".
    pub name: String,
    /// Discrete cards are what users normally mean to stress; the iGPU
    /// alongside them is incidental.
    pub discrete: bool,
}

/// Backends considered for GPU stress. See `unique_gpu_adapters` for why
/// Vulkan takes precedence over GL rather than joining it.
fn gpu_backends() -> wgpu::Backends {
    wgpu::Backends::VULKAN | wgpu::Backends::GL
}

/// List the GPUs available for stress testing, one per physical device.
///
/// This is the authoritative source for the daemon's GPU picker: it reports
/// exactly the adapters `run_gpu_stress` can drive, and it is the only place
/// discrete and integrated can be told apart reliably. sysfs cannot:
/// `boot_vga` names the display GPU rather than the discrete one, and AMD
/// APU iGPUs do not sit on PCI bus 0.
///
/// # Errors
///
/// Returns an error if no hardware GPU adapter is found.
pub fn list_gpu_adapters() -> Result<Vec<GpuAdapterInfo>> {
    let adapters = unique_gpu_adapters(gpu_backends())?;
    Ok(adapters
        .iter()
        .map(|adapter| {
            let info = adapter.get_info();
            GpuAdapterInfo {
                pci_id: GpuPciId {
                    vendor: info.vendor,
                    device: info.device,
                },
                name: info.name.clone(),
                discrete: info.device_type == wgpu::DeviceType::DiscreteGpu,
            }
        })
        .collect())
}

/// Pick out the adapters that are distinct physical GPUs, as indices into
/// `infos`, preserving enumeration order.
///
/// Three rules, in order:
///
/// 1. Software rasterizers are not hardware and cannot be stressed.
/// 2. Vulkan wins outright when it is available at all, and GL is used only
///    as a whole-system fallback. Deduplicating across the two is not
///    possible: the same card enumerates under both with different device
///    IDs and even different device types, so a single RX 6750 XT appeared
///    as a discrete Vulkan GPU plus an "integrated" GL one and got stressed
///    twice. Any GPU new enough to matter here has a Vulkan driver.
/// 3. Within one PCI ID, keep the adapters of a single driver. Two installed
///    ICDs (RADV alongside AMDVLK) report the same card twice, and the ICD
///    name is what separates that from a rig with two of the same card,
///    which reports one adapter per card all under the same ICD. The driver
///    reporting the most adapters wins, so an ICD that only supports one of
///    two identical cards cannot hide the other.
fn distinct_adapter_indices(infos: &[wgpu::AdapterInfo]) -> Vec<usize> {
    let has_vulkan = infos
        .iter()
        .any(|info| info.backend == wgpu::Backend::Vulkan);
    let candidates: Vec<usize> = infos
        .iter()
        .enumerate()
        .filter(|(_, info)| info.device_type != wgpu::DeviceType::Cpu)
        .filter(|(_, info)| has_vulkan.not() || info.backend == wgpu::Backend::Vulkan)
        .map(|(index, _)| index)
        .collect();

    let mut per_driver: HashMap<(u32, u32, &str), usize> = HashMap::new();
    for &index in &candidates {
        let info = &infos[index];
        *per_driver
            .entry((info.vendor, info.device, info.driver.as_str()))
            .or_default() += 1;
    }
    let mut chosen: HashMap<(u32, u32), &str> = HashMap::new();
    for &index in &candidates {
        let info = &infos[index];
        let count = per_driver[&(info.vendor, info.device, info.driver.as_str())];
        let entry = chosen
            .entry((info.vendor, info.device))
            .or_insert(info.driver.as_str());
        // Ties keep the driver seen first, so the result is deterministic.
        if per_driver[&(info.vendor, info.device, *entry)] < count {
            *entry = info.driver.as_str();
        }
    }
    candidates
        .into_iter()
        .filter(|&index| {
            let info = &infos[index];
            chosen[&(info.vendor, info.device)] == info.driver
        })
        .collect()
}

/// Enumerate hardware GPU adapters, one per physical device.
fn unique_gpu_adapters(backends: wgpu::Backends) -> Result<Vec<wgpu::Adapter>> {
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends,
        ..Default::default()
    });
    let mut adapters: Vec<Option<wgpu::Adapter>> = instance
        .enumerate_adapters(backends)
        .into_iter()
        .map(Some)
        .collect();
    let infos: Vec<wgpu::AdapterInfo> = adapters
        .iter()
        .map(|a| a.as_ref().expect("adapters are all present").get_info())
        .collect();

    let unique: Vec<wgpu::Adapter> = distinct_adapter_indices(&infos)
        .into_iter()
        .map(|index| adapters[index].take().expect("each index is yielded once"))
        .collect();
    if unique.is_empty() {
        return Err(anyhow!(
            "No hardware GPU adapter found. \
             Ensure Vulkan or OpenGL ES drivers are installed."
        ));
    }
    Ok(unique)
}

/// Narrow the enumerated adapters to the requested one, or keep them all
/// when no selection is given.
fn select_gpu_adapters(
    mut adapters: Vec<wgpu::Adapter>,
    selection: Option<GpuSelection>,
) -> Result<Vec<wgpu::Adapter>> {
    let Some(selection) = selection else {
        return Ok(adapters);
    };
    let count = adapters.len();
    if selection.index >= count {
        return Err(anyhow!(
            "Selected GPU {} is out of range; only {count} adapter(s) are present",
            selection.index
        ));
    }
    let adapter = adapters.swap_remove(selection.index);
    // Two identical cards are indistinguishable by PCI ID, so the index is
    // what picks between them. The ID is the guard: if the enumeration
    // shifted since the list was read, this catches it instead of quietly
    // loading a different card.
    if selection.pci_id.matches(&adapter.get_info()).not() {
        return Err(anyhow!(
            "The GPU list changed since it was read: expected {} at position {}, \
             found {}. Reload and try again",
            selection.pci_id,
            selection.index,
            GpuPciId::from(&adapter.get_info())
        ));
    }
    Ok(vec![adapter])
}

/// Run GPU stress test using wgpu compute shaders. Stresses every available
/// GPU adapter in parallel, one OS thread each, or only the selected adapter
/// when a selection is given.
///
/// Synchronous by design, like the CPU, RAM, and drive entry points. An
/// earlier version drove each adapter from a `tokio` task, which both
/// required an ambient Tokio runtime and serialized the adapters:
/// `device.poll(Wait)` blocks, so on a
/// single-threaded runtime one adapter's wait stalled every other adapter.
/// A machine with an iGPU alongside a dGPU therefore loaded neither fully.
///
/// # Errors
///
/// Returns an error if no hardware GPU adapter is found, if `selection` does
/// not resolve to one of them, if all adapters fail to initialize, or if CPU
/// affinity/nice level cannot be set.
///
/// # Panics
///
/// Panics if adapter bookkeeping is inconsistent, which would mean a bug
/// here rather than a hardware or driver condition.
pub fn run_gpu_stress(timeout_secs: u16, selection: Option<GpuSelection>) -> Result<()> {
    reset_cpu_affinity()?;
    set_nice_level()?;

    let duration = Duration::from_secs(u64::from(timeout_secs));
    let adapters = select_gpu_adapters(unique_gpu_adapters(gpu_backends())?, selection)?;
    let adapter_count = adapters.len();
    assert!(adapter_count > 0);

    // Device creation is the only async step wgpu exposes, and it resolves
    // without a reactor. A local runtime keeps that detail contained here
    // rather than imposing a runtime on every caller.
    let setup_rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|e| anyhow!("Failed to build GPU setup runtime: {e}"))?;

    let mut resources = Vec::with_capacity(adapter_count);
    let mut errors = Vec::with_capacity(adapter_count);
    for adapter in adapters {
        let info = adapter.get_info();
        match setup_rt.block_on(create_gpu_stress_resources(adapter)) {
            Ok(res) => {
                eprintln!("Stressing GPU: {} ({:?})", info.name, info.backend);
                resources.push(res);
            }
            Err(e) => errors.push(e),
        }
    }
    if resources.is_empty() {
        return Err(anyhow!(
            "All GPU adapters failed: {}",
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    assert_eq!(resources.len() + errors.len(), adapter_count);

    // One thread per adapter: a blocking wait on one GPU must never keep
    // another GPU idle.
    let deadline = Instant::now() + duration;
    let mut handles = Vec::with_capacity(resources.len());
    for res in resources {
        handles.push(std::thread::spawn(move || stress_adapter(&res, deadline)));
    }
    for handle in handles {
        let _ = handle.join();
    }

    Ok(())
}

/// WebGPU/Vulkan spec limit for workgroups per dispatch dimension.
/// When the total workgroup count exceeds this, we split across X and Y.
const MAX_WORKGROUPS_PER_DIM: u32 = 65535;

/// Holds all GPU objects needed for the stress loop. Kept as a struct so
/// `stress_adapter` can reference them without passing 6 arguments.
/// `_buffers` is kept alive to prevent deallocation while bind groups
/// reference them.
struct GpuStressResources {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::ComputePipeline,
    bind_groups: Vec<wgpu::BindGroup>,
    dispatch_x: u32,
    dispatch_y: u32,
    _buffers: Vec<wgpu::Buffer>,
}

fn create_storage_buffer(device: &wgpu::Device, label: &str, size: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    })
}

fn storage_bgl_entry(binding: u32, read_only: bool) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

/// Creates ring-buffer resources for GPU stress.
async fn create_gpu_stress_resources(adapter: wgpu::Adapter) -> Result<GpuStressResources> {
    let info = adapter.get_info();
    let label = format!("{} ({:?})", info.name, info.backend);

    // Request the adapter's actual limits so large buffer bindings are allowed.
    let (device, queue) = adapter
        .request_device(
            &wgpu::DeviceDescriptor {
                required_limits: adapter.limits(),
                ..Default::default()
            },
            None,
        )
        .await
        .map_err(|e| anyhow!("Failed to create device for {label}: {e}"))?;

    // Scale buffer size by device type: discrete GPUs have dedicated VRAM,
    // integrated GPUs share system RAM. Clamp to the adapter's binding limit.
    let max_binding = u64::from(adapter.limits().max_storage_buffer_binding_size);
    let buf_bytes = match info.device_type {
        wgpu::DeviceType::DiscreteGpu => MEM_STRESS_BUF_DISCRETE.min(max_binding),
        _ => MEM_STRESS_BUF_INTEGRATED.min(max_binding),
    };
    // buf_bytes is at most 256 MiB, so buf_bytes/16 fits in u32.
    #[allow(clippy::cast_possible_truncation)]
    let vec4_count = (buf_bytes / 16) as u32;
    let total_mb = (buf_bytes * MEM_STRESS_RING_SIZE as u64) / (1024 * 1024);
    eprintln!("  VRAM stress: {total_mb} MiB ({MEM_STRESS_RING_SIZE} x {buf_bytes} B)");

    let mut buffers = Vec::with_capacity(MEM_STRESS_RING_SIZE);
    for i in 0..MEM_STRESS_RING_SIZE {
        buffers.push(create_storage_buffer(
            &device,
            &format!("ring_{i}"),
            buf_bytes,
        ));
    }

    let total_groups = vec4_count.div_ceil(MEM_STRESS_WORKGROUP);
    let dispatch_x = total_groups.min(MAX_WORKGROUPS_PER_DIM);
    let dispatch_y = total_groups.div_ceil(dispatch_x);
    let stride = dispatch_x * MEM_STRESS_WORKGROUP;

    let (pipeline, bind_groups) =
        create_stress_pipeline_and_bindings(&device, &buffers, vec4_count, stride);
    assert_eq!(bind_groups.len(), MEM_STRESS_RING_SIZE);

    Ok(GpuStressResources {
        device,
        queue,
        pipeline,
        bind_groups,
        dispatch_x,
        dispatch_y,
        _buffers: buffers,
    })
}

/// The WGSL streaming shader: `MEM_STRESS_COMPUTE_ITERS` iterations over
/// four independent FMA chains per element. Two properties matter, and an
/// earlier shader that mixed sin/cos/exp/sqrt had neither:
///
/// 1. Every accumulator is seeded from memory. The previous version derived
///    all transcendental arguments from the loop counter, so the shader
///    compiler constant-folded the entire loop: the compiled RDNA2 ISA held
///    256 plain FMAs and not one transcendental instruction.
/// 2. The chains are independent of each other. A single dependent chain is
///    latency-bound, which caps throughput no matter how wide the ALU is,
///    and modern parts got wider rather than lower-latency.
fn stress_shader_source(vec4_count: u32, stride: u32) -> String {
    format!(
        r"
@group(0) @binding(0) var<storage, read> src: array<vec4<f32>>;
@group(0) @binding(1) var<storage, read_write> dst: array<vec4<f32>>;

const N: u32 = {vec4_count}u;
const STRIDE: u32 = {stride}u;
const ITERS: u32 = {MEM_STRESS_COMPUTE_ITERS}u;

@compute @workgroup_size({MEM_STRESS_WORKGROUP})
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {{
    let idx = gid.y * STRIDE + gid.x;
    if idx >= N {{ return; }}
    // Seed every chain from the loaded value. Constants alone would let the
    // shader compiler fold the loop away entirely.
    // Four chains, not one: each is a serial dependency, so four is the
    // parallelism available to hide FMA latency on a wide ALU. Eight
    // measured worse on RDNA2, where the extra registers cost occupancy.
    let s = src[idx];
    var a0 = s + vec4<f32>(0.01);
    var a1 = s * 1.1 + vec4<f32>(0.30);
    var a2 = s * 0.7 + vec4<f32>(0.90);
    var a3 = s * 1.3 + vec4<f32>(0.50);
    // Contracting map: every chain converges toward 1.0, so values stay
    // normal for any iteration count. No denormals, no inf, no NaN, none of
    // which the hardware runs at full rate.
    let k = vec4<f32>(0.999);
    let c = vec4<f32>(0.001);
    for (var i: u32 = 0u; i < ITERS; i = i + 1u) {{
        a0 = fma(a0, k, c);
        a1 = fma(a1, k, c);
        a2 = fma(a2, k, c);
        a3 = fma(a3, k, c);
    }}
    dst[idx] = clamp(a0 + a1 + a2 + a3, vec4<f32>(-1.0), vec4<f32>(1.0));
}}
"
    )
}

/// Creates the compute pipeline and ring bind groups for the streaming
/// shader. Ring bind groups rotate src/dst so each submission reads what the
/// previous one wrote, keeping the data "hot" in VRAM.
fn create_stress_pipeline_and_bindings(
    device: &wgpu::Device,
    buffers: &[wgpu::Buffer],
    vec4_count: u32,
    stride: u32,
) -> (wgpu::ComputePipeline, Vec<wgpu::BindGroup>) {
    let shader_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("mem_stress_shader"),
        source: wgpu::ShaderSource::Wgsl(stress_shader_source(vec4_count, stride).into()),
    });

    let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("mem_stress_bgl"),
        entries: &[storage_bgl_entry(0, true), storage_bgl_entry(1, false)],
    });

    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("mem_stress_pipeline_layout"),
        bind_group_layouts: &[&bind_group_layout],
        push_constant_ranges: &[],
    });

    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("mem_stress_pipeline"),
        layout: Some(&pipeline_layout),
        module: &shader_module,
        entry_point: Some("main"),
        compilation_options: wgpu::PipelineCompilationOptions::default(),
        cache: None,
    });

    // Ring bind groups: each reads buf[i], writes buf[(i+1) % N].
    let ring_size = buffers.len();
    let mut bind_groups = Vec::with_capacity(ring_size);
    for i in 0..ring_size {
        let dst_idx = (i + 1) % ring_size;
        bind_groups.push(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(&format!("ring_bg_{i}")),
            layout: &bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffers[i].as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: buffers[dst_idx].as_entire_binding(),
                },
            ],
        }));
    }

    (pipeline, bind_groups)
}

/// Main GPU stress loop: submits one ring traversal and syncs with
/// `device.poll(Wait)` after each. The tight while loop keeps the GPU
/// continuously busy by submitting the next batch immediately after the
/// previous one completes.
///
/// One traversal per submission keeps each submission short (measured at
/// roughly 14 ms on RDNA2), which leaves the desktop responsive. Batching
/// several traversals lengthened submissions without raising power.
///
/// Runs synchronously on its own thread. The blocking `poll(Wait)` is
/// precisely why this must not share a thread with another adapter.
fn stress_adapter(res: &GpuStressResources, deadline: Instant) {
    while Instant::now() < deadline {
        let mut encoder = res
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        // Each ring step needs its own compute pass to avoid conflicting
        // buffer usage (a buffer is read-only src in one step and
        // read-write dst in the adjacent step).
        for bg in &res.bind_groups {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: None,
                timestamp_writes: None,
            });
            pass.set_pipeline(&res.pipeline);
            pass.set_bind_group(0, bg, &[]);
            pass.dispatch_workgroups(res.dispatch_x, res.dispatch_y, 1);
        }
        res.queue.submit(std::iter::once(encoder.finish()));
        res.device.poll(wgpu::Maintain::Wait);
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Not;

    use super::*;

    #[test]
    #[cfg(feature = "gated-tests")]
    fn cpu_stress_runs_briefly() {
        // Just verify it doesn't panic with a 1-second run
        run_cpu_stress(Some(1), 1).unwrap();
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn online_cpu_count_returns_at_least_one() {
        assert!(online_cpu_count() >= 1);
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn reset_cpu_affinity_succeeds() {
        reset_cpu_affinity().unwrap();
    }

    #[test]
    fn full_cpu_mask_sets_every_bit() {
        // Online IDs can be sparse, so every mask bit must be set, not 0..online.
        let mask = full_cpu_mask().unwrap();
        for i in 0..nix::sched::CpuSet::count() {
            assert!(mask.is_set(i).unwrap(), "CPU {i}");
        }
    }

    #[test]
    fn aligned_buffer_is_simd_aligned() {
        // Aligned AVX2 loads fault otherwise: check the pointer and length.
        let buf = AlignedBuffer::new(1024);
        assert_eq!(buf.ptr as usize % SIMD_ALIGN, 0);
        assert_eq!(buf.len, 1024);
    }

    /// Every CPU kernel this host can run, with its f64 lanes per chain.
    fn host_cpu_kernels() -> Vec<(CpuKernel, usize)> {
        let mut kernels = vec![(CpuKernel::Scalar, 1)];
        #[cfg(target_arch = "x86_64")]
        {
            if CpuKernel::detect() == CpuKernel::Avx2 {
                kernels.push((CpuKernel::Avx2, F64S_PER_AVX2));
            }
        }
        kernels
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn cpu_stress_thread_stops_at_deadline() {
        // A short deadline must end every kernel loop well within bounds.
        for (kernel, _) in host_cpu_kernels() {
            let start = Instant::now();
            cpu_stress_thread(kernel, 7, start + Duration::from_millis(200));
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "{}",
                kernel.name()
            );
        }
    }

    #[test]
    fn cpu_kernels_match_a_plain_reference() {
        // Catches indexing bugs and computation the compiler dropped.
        // Above every kernel's step count, so the step index wraps.
        const N: usize = 72;
        let buf = cpu_stress_buffer(11);
        for (kernel, lanes) in host_cpu_kernels() {
            let width = CPU_STRESS_CHAINS * lanes;
            let steps = CPU_STRESS_BUF_F64S / width;
            // Same rounding as the kernel, so results match exactly.
            let chain_madd: fn(f64, f64, f64) -> f64 = match kernel {
                CpuKernel::Scalar => fused,
                #[cfg(target_arch = "x86_64")]
                CpuKernel::Avx2 => f64::mul_add,
            };
            let start = Matrices::<N>::new();
            let mut want_c = vec![0.0_f64; N * N];
            let mut want_acc = [1.0_f64; CPU_STRESS_ACC_F64S];
            for i in 0..N {
                for j in 0..N {
                    let mut sum = 0.0_f64;
                    for k in 0..N {
                        sum = start.a[i * N + k].mul_add(start.b[k * N + j], sum);
                        let base = (k % steps) * width;
                        for (a, x) in want_acc[..width]
                            .iter_mut()
                            .zip(&buf.as_slice()[base..base + width])
                        {
                            *a = chain_madd(*a, CPU_STRESS_DECAY, *x);
                        }
                    }
                    want_c[i * N + j] = sum;
                }
            }
            let mut mats = Matrices::<N>::new();
            let mut acc = [1.0_f64; CPU_STRESS_ACC_F64S];
            kernel.multiply(&buf, &mut acc, &mut mats);
            // The product lands in A for the next pass.
            assert_eq!(mats.a, want_c, "{}", kernel.name());
            assert_eq!(acc[..width], want_acc[..width], "{}", kernel.name());
        }
    }

    #[test]
    fn cpu_kernels_keep_values_normal() {
        // Long runs must not overflow or drift into denormals.
        const N: usize = 32;
        let buf = cpu_stress_buffer(3);
        for (kernel, lanes) in host_cpu_kernels() {
            let mut mats = Matrices::<N>::new();
            let mut acc = [1.0_f64; CPU_STRESS_ACC_F64S];
            for _ in 0..64 {
                kernel.multiply(&buf, &mut acc, &mut mats);
            }
            let width = CPU_STRESS_CHAINS * lanes;
            assert!(
                acc[..width].iter().all(|v| v.is_normal() && *v > 1.0),
                "{}",
                kernel.name()
            );
            assert!(
                mats.a
                    .iter()
                    .all(|v| v.is_normal() && (0.5..2.0).contains(v)),
                "{}",
                kernel.name()
            );
        }
    }

    #[test]
    fn cpu_stress_buffer_stays_in_half_open_range() {
        // Inputs near 1 keep the chains bounded: check every element.
        let buf = cpu_stress_buffer(5);
        assert!(buf.as_slice().iter().all(|v| (0.5..1.5).contains(v)));
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn ram_stress_runs_briefly() {
        run_ram_stress(4 * 1024 * 1024, 1).unwrap();
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn available_memory_returns_positive() {
        assert!(available_memory_bytes().unwrap() > 0);
    }

    #[test]
    fn direct_io_buffer_is_page_aligned() {
        let buf = DirectIoBuffer::new(DRIVE_STRESS_BLOCK_SIZE);
        assert_eq!(buf.ptr as usize % DRIVE_STRESS_ALIGNMENT, 0);
        assert_eq!(buf.layout.size(), DRIVE_STRESS_BLOCK_SIZE);
    }

    #[test]
    fn xorshift64_produces_varied_offsets() {
        let mut rng = XorShift64::new(42);
        let mut values = std::collections::HashSet::new();
        for _ in 0..1000 {
            values.insert(rng.next());
        }
        // With 1000 iterations, we should get at least 990 unique values.
        assert!(values.len() > 990, "PRNG produced too few unique values");
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn drive_stress_rejects_non_block_device() {
        let result = run_drive_stress("/dev/null", 1, 1);
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("not a block device"));
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn drive_stress_rejects_nonexistent_device() {
        let result = run_drive_stress("/dev/nonexistent_drive_xyz", 1, 1);
        assert!(result.is_err());
    }

    #[test]
    fn stress_shader_has_no_loop_invariant_transcendentals() {
        // Regression guard for the defect that made this test suite necessary:
        // a shader whose sin/cos/exp/sqrt arguments all derived from the loop
        // counter, which every shader compiler constant-folds away. The
        // compiled result did no transcendental work at all, so the GPU drew
        // far less power than the code claimed. Any transcendental reintroduced
        // here must take an argument that depends on loaded data; assert their
        // absence rather than try to prove data-dependence from text.
        let src = stress_shader_source(1024, 256);
        for call in ["sin(", "cos(", "exp(", "sqrt(", "inverseSqrt("] {
            assert!(
                src.contains(call).not(),
                "shader reintroduced {call}: verify it is not loop-invariant, \
                 then update this test"
            );
        }
    }

    #[test]
    fn stress_shader_chains_are_seeded_from_memory() {
        // Each accumulator must derive from the loaded value. Seeding from
        // constants alone lets the compiler fold the whole loop, which is how
        // the previous shader lost its work.
        let src = stress_shader_source(1024, 256);
        assert!(src.contains("let s = src[idx];"));
        for chain in ["a0", "a1", "a2", "a3"] {
            assert!(src.contains(&format!("var {chain} = s")));
            // And each chain must be advanced inside the loop.
            assert!(src.contains(&format!("{chain} = fma({chain}, k, c);")));
        }
    }

    #[test]
    fn stress_shader_embeds_configured_dimensions() {
        // The dispatch geometry and iteration count are baked into the source,
        // so a mismatch here silently changes how much work each invocation
        // does. Pin the substitution.
        let src = stress_shader_source(4096, 512);
        assert!(src.contains("const N: u32 = 4096u;"));
        assert!(src.contains("const STRIDE: u32 = 512u;"));
        assert!(src.contains(&format!("const ITERS: u32 = {MEM_STRESS_COMPUTE_ITERS}u;")));
    }

    #[test]
    fn gpu_pci_id_parses_the_sysfs_spelling() {
        // The daemon reads PCI_ID out of uevent ("1002:73DF") and hands it
        // back on the command line, so both cases must parse and round-trip.
        let id: GpuPciId = "1002:73df".parse().unwrap();
        assert_eq!(id.vendor, 0x1002);
        assert_eq!(id.device, 0x73df);
        assert_eq!(id.to_string(), "1002:73df");
        assert_eq!("1002:73DF".parse::<GpuPciId>().unwrap(), id);
    }

    #[test]
    fn gpu_pci_id_rejects_malformed_input() {
        // A bad ID must fail loudly at parse time. Falling back to "stress
        // everything" would silently load the wrong card.
        for bad in ["1002", "1002:", ":73df", "10g2:73df", "", "1002:73df:0"] {
            assert!(bad.parse::<GpuPciId>().is_err(), "'{bad}' should not parse");
        }
    }

    fn adapter_info(
        vendor: u32,
        device: u32,
        driver: &str,
        device_type: wgpu::DeviceType,
        backend: wgpu::Backend,
    ) -> wgpu::AdapterInfo {
        wgpu::AdapterInfo {
            name: format!("{vendor:04x}:{device:04x} via {driver}"),
            vendor,
            device,
            device_type,
            driver: driver.to_string(),
            driver_info: String::new(),
            backend,
        }
    }

    fn vulkan_gpu(vendor: u32, device: u32, driver: &str) -> wgpu::AdapterInfo {
        adapter_info(
            vendor,
            device,
            driver,
            wgpu::DeviceType::DiscreteGpu,
            wgpu::Backend::Vulkan,
        )
    }

    #[test]
    fn gpu_pci_id_matches_only_its_own_adapter() {
        // Selection compares against wgpu's report; both halves must agree.
        let target = GpuPciId {
            vendor: 0x1002,
            device: 0x73df,
        };
        assert!(target.matches(&vulkan_gpu(0x1002, 0x73df, "radv")));
        assert!(target.matches(&vulkan_gpu(0x1002, 0x744c, "radv")).not());
        assert!(target.matches(&vulkan_gpu(0x10de, 0x73df, "radv")).not());
    }

    #[test]
    fn distinct_adapters_keep_every_card_in_a_matched_pair() {
        // Multi-GPU rigs usually run matching cards, which report identical
        // PCI IDs under one ICD. Deduping by PCI ID hid the second card, so
        // only one of them could ever be stressed.
        let infos = [
            vulkan_gpu(0x10de, 0x2684, "NVIDIA"),
            vulkan_gpu(0x10de, 0x2684, "NVIDIA"),
        ];
        assert_eq!(distinct_adapter_indices(&infos), [0, 1]);
    }

    #[test]
    fn distinct_adapters_collapse_one_card_seen_through_two_icds() {
        // RADV alongside AMDVLK reports the same card twice. The ICD name is
        // what separates this from the matched-pair case above; without it
        // the card would be stressed by two contexts at once.
        let infos = [
            vulkan_gpu(0x1002, 0x73df, "radv"),
            vulkan_gpu(0x1002, 0x73df, "AMD proprietary driver"),
        ];
        assert_eq!(distinct_adapter_indices(&infos), [0]);
    }

    #[test]
    fn distinct_adapters_prefer_the_icd_that_sees_the_most_cards() {
        // An ICD supporting only one of two identical cards must not hide
        // the other, whichever order the ICDs enumerate in.
        let infos = [
            vulkan_gpu(0x1002, 0x73df, "AMD proprietary driver"),
            vulkan_gpu(0x1002, 0x73df, "radv"),
            vulkan_gpu(0x1002, 0x73df, "radv"),
        ];
        assert_eq!(distinct_adapter_indices(&infos), [1, 2]);
    }

    #[test]
    fn distinct_adapters_keep_cards_from_different_vendors() {
        // Different vendors mean different ICDs by necessity. Choosing one
        // ICD globally would drop a whole card.
        let infos = [
            vulkan_gpu(0x1002, 0x73df, "radv"),
            vulkan_gpu(0x10de, 0x2684, "NVIDIA"),
        ];
        assert_eq!(distinct_adapter_indices(&infos), [0, 1]);
    }

    #[test]
    fn distinct_adapters_drop_software_and_gl_duplicates() {
        // llvmpipe is not hardware, and the same card enumerates under both
        // Vulkan and GL with different IDs, so GL is only a fallback.
        let infos = [
            adapter_info(
                0x1002,
                0x73df,
                "radv",
                wgpu::DeviceType::Cpu,
                wgpu::Backend::Vulkan,
            ),
            vulkan_gpu(0x1002, 0x73df, "radv"),
            adapter_info(
                0x1002,
                0x0000,
                "AMD open-source",
                wgpu::DeviceType::IntegratedGpu,
                wgpu::Backend::Gl,
            ),
        ];
        assert_eq!(distinct_adapter_indices(&infos), [1]);

        // With no Vulkan adapter at all, GL carries the whole system.
        let gl_only = [adapter_info(
            0x1002,
            0x0000,
            "AMD open-source",
            wgpu::DeviceType::IntegratedGpu,
            wgpu::Backend::Gl,
        )];
        assert_eq!(distinct_adapter_indices(&gl_only), [0]);
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn gpu_stress_runs_without_an_async_runtime() {
        // The daemon calls this outside any runtime, and an earlier version
        // panicked there because it called `tokio::spawn`. Calling from a
        // plain test thread reproduces that environment. A zero timeout
        // exercises setup and teardown without heating anything. Either
        // outcome is fine on a machine with no GPU; what must not happen is
        // a panic.
        let result = run_gpu_stress(0, None);
        if let Err(e) = result {
            let msg = e.to_string();
            assert!(
                msg.contains("No hardware GPU adapter found") || msg.contains("All GPU adapters"),
                "unexpected GPU stress error: {msg}"
            );
        }
    }

    #[test]
    #[cfg(feature = "gated-tests")]
    fn unique_gpu_adapters_returns_one_adapter_per_card() {
        // Callers rely on a non-empty result, so absence of adapters must
        // surface as an error instead. Duplicates of a single card must be
        // gone, which on this machine means one ICD and one backend. Cards
        // may legitimately repeat a PCI ID (a matched pair), so that is
        // asserted in `distinct_adapter_indices` tests rather than here.
        match unique_gpu_adapters(wgpu::Backends::VULKAN | wgpu::Backends::GL) {
            Ok(adapters) => {
                assert!(adapters.is_empty().not());
                for adapter in &adapters {
                    assert_ne!(adapter.get_info().device_type, wgpu::DeviceType::Cpu);
                }
                // Mixing backends, or two ICDs for one PCI ID, means the same
                // card counted twice.
                let backends: std::collections::HashSet<_> =
                    adapters.iter().map(|a| a.get_info().backend).collect();
                assert_eq!(backends.len(), 1, "adapters span multiple backends");
                let mut drivers_per_device = std::collections::HashMap::new();
                for adapter in &adapters {
                    let info = adapter.get_info();
                    drivers_per_device
                        .entry((info.vendor, info.device))
                        .or_insert_with(std::collections::HashSet::new)
                        .insert(info.driver);
                }
                for (device, drivers) in drivers_per_device {
                    assert_eq!(drivers.len(), 1, "{device:?} kept two ICDs");
                }
            }
            Err(e) => assert!(e.to_string().contains("No hardware GPU adapter found")),
        }
    }
}

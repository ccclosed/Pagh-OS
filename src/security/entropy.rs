//! Hardware-backed entropy for x86_64, plus the `AT_RANDOM` fallback mixer.
//! compatibility fallback. Callers must propagate `Unavailable`.
//! guesses (issue #16) — that path now collects several independent boot-time

use core::arch::x86_64::{__cpuid, _rdrand64_step, _rdseed64_step};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::sync::spinlock::Spinlock;

use super::seed::{self, Observables};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntropyError {
    Unavailable,
}

#[inline]
fn capabilities() -> (bool, bool) {
    // CPUID is an unprivileged architectural query and, on this toolchain,
    // `__cpuid` is a SAFE function: wrapping it in `unsafe` was redundant (the
    let leaf1 = __cpuid(1);
    let leaf7 = __cpuid(7);
    let rdrand = (leaf1.ecx & (1 << 30)) != 0;
    let rdseed = (leaf7.ebx & (1 << 18)) != 0;
    (rdseed, rdrand)
}

pub fn is_available() -> bool {
    let (rdseed, rdrand) = capabilities();
    rdseed || rdrand
}

/// Which hardware entropy instructions this CPU exposes, for diagnostics.
pub fn capabilities_str() -> &'static str {
    let (rdseed, rdrand) = capabilities();
    match (rdseed, rdrand) {
        (true, true) => "rdseed+rdrand",
        (true, false) => "rdseed",
        (false, true) => "rdrand",
        (false, false) => "none (boot QEMU with -cpu max to expose RDSEED/RDRAND)",
    }
}

#[target_feature(enable = "rdseed")]
unsafe fn rdseed_word() -> Option<u64> {
    let mut value = 0u64;
    for _ in 0..128 {
        // `_rdseed64_step` is a SAFE intrinsics wrapper on this toolchain; the
        if _rdseed64_step(&mut value) == 1 {
            return Some(value);
        }
        core::hint::spin_loop();
    }
    None
}

#[target_feature(enable = "rdrand")]
unsafe fn rdrand_word() -> Option<u64> {
    let mut value = 0u64;
    for _ in 0..128 {
        // `_rdrand64_step` is a SAFE intrinsics wrapper on this toolchain; see
        if _rdrand64_step(&mut value) == 1 {
            return Some(value);
        }
        core::hint::spin_loop();
    }
    None
}

pub fn secure_u64() -> Result<u64, EntropyError> {
    let (rdseed, rdrand) = capabilities();
    if rdseed {
        // SAFETY: CPUID reported RDSEED support.
        if let Some(v) = unsafe { rdseed_word() } {
            return Ok(v);
        }
    }
    if rdrand {
        // SAFETY: CPUID reported RDRAND support.
        if let Some(v) = unsafe { rdrand_word() } {
            return Ok(v);
        }
    }
    Err(EntropyError::Unavailable)
}

pub fn fill(dest: &mut [u8]) -> Result<(), EntropyError> {
    let mut offset = 0usize;
    while offset < dest.len() {
        let word = secure_u64()?.to_le_bytes();
        let n = core::cmp::min(8, dest.len() - offset);
        dest[offset..offset + n].copy_from_slice(&word[..n]);
        offset += n;
    }
    Ok(())
}

// ─────────────────────────── AT_RANDOM fallback (issue #16) ───────────────────

/// Upper bound on TSC-jitter samples taken while building the boot seed.
const JITTER_MAX_ITERATIONS: u32 = 4096;
/// Cycle budget for the same loop (~tens of microseconds), so the collection is
const JITTER_CYCLES: u64 = 200_000;
/// CMOS RTC port-read samples absorbed into the seed.
const RTC_SAMPLES: usize = 4;

/// Emitted once, the first time the `AT_RANDOM` path discovers it has no
static DEGRADED_WARNED: AtomicBool = AtomicBool::new(false);
/// Monotonic per-boot derivation counter: makes every block unique even when the
static DERIVE_SEQ: AtomicU64 = AtomicU64::new(0);
/// The mixed boot seed, built once from [`collect_boot_seed`].
static BOOT_SEED: Spinlock<Option<[u8; 32]>> = Spinlock::new(None);

/// Read the time-stamp counter.
#[inline]
fn rdtsc() -> u64 {
    // SAFETY: RDTSC is an unprivileged x86_64 instruction and this wrapper only
    // reads the counter — no memory, no flags, no side effects.
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// Announce (once) that `AT_RANDOM` is running without hardware entropy.
fn warn_degraded_once() {
    if DEGRADED_WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    crate::warn!(
        "entropy: stage=degraded cause=NoHardwareEntropy cpu={} \
         (AT_RANDOM derives from the mixed boot seed: best-effort, NOT a CSPRNG; \
         sys_getrandom stays fail-closed with EAGAIN)",
        capabilities_str()
    );
}

/// Boot-time capability probe: warns when the `AT_RANDOM` fallback will be used.
pub fn report_capabilities() {
    if !is_available() {
        warn_degraded_once();
    }
}

/// Collect several INDEPENDENT boot-time sources into one 32-byte seed.
///   2. **RTC port-read race/latency** — several CMOS reads with their cycle
fn collect_boot_seed() -> [u8; 32] {
    let mut pool = seed::SeedPool::new();

    // 1. TSC jitter, bounded by iterations AND by cycles.
    let start = rdtsc();
    let mut last = start;
    let mut jitter = 0u64;
    let mut iterations: u32 = 0;
    loop {
        let now = rdtsc();
        jitter = jitter.rotate_left(5) ^ now.wrapping_sub(last);
        last = now;
        iterations += 1;
        if iterations >= JITTER_MAX_ITERATIONS || now.wrapping_sub(start) >= JITTER_CYCLES {
            break;
        }
    }
    pool.absorb(b"tsc.start", start);
    pool.absorb(b"tsc.jitter", jitter);
    pool.absorb(b"tsc.iters", iterations as u64);

    // 2. RTC wall-clock reads + the cycle cost of each (port I/O latency).
    for i in 0..RTC_SAMPLES {
        let before = rdtsc();
        let secs = crate::arch::x86_64::linux::rtc::now_unix();
        let after = rdtsc();
        pool.absorb(b"rtc.secs", secs);
        pool.absorb(b"rtc.latency", after.wrapping_sub(before));
        pool.absorb(b"rtc.index", i as u64);
    }

    // 3. Kernel counters and state.
    pool.absorb(b"tick", crate::task::scheduler::ticks());
    pool.absorb(b"pid.cur", crate::task::scheduler::current_pid());
    pool.absorb(b"pid.next", crate::task::scheduler::next_pid());
    pool.absorb(b"pmm.free", crate::memory::pmm::free_frames() as u64);
    pool.absorb(b"pmm.total", crate::memory::pmm::total_frames() as u64);
    let (heap_size, heap_used, heap_free) = crate::memory::heap::stats();
    pool.absorb(b"heap.size", heap_size as u64);
    pool.absorb(b"heap.used", heap_used as u64);
    pool.absorb(b"heap.free", heap_free as u64);

    // 4. Address-space layout: the page table in use and where these objects live.
    pool.absorb(b"cr3", crate::memory::vmm::current_pml4_phys());
    pool.absorb(b"addr.pool", core::ptr::addr_of!(pool) as u64);
    pool.absorb(b"addr.absorbed", pool.sources() as u64);

    pool.finish()
}

/// One-way fingerprint of the boot seed, for diagnostics and in-QEMU evidence.
pub fn boot_seed_fingerprint() -> [u8; 8] {
    let boot_seed = {
        let mut guard = BOOT_SEED.lock();
        *guard.get_or_insert_with(collect_boot_seed)
    };
    let mut pool = seed::SeedPool::new();
    pool.absorb_bytes(b"fingerprint", &boot_seed);
    let digest = pool.finish();
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

/// Fill `dest` from the mixed boot seed — the `AT_RANDOM` fallback.
pub fn mixed_fill(dest: &mut [u8]) {
    warn_degraded_once();

    // Snapshot the observables BEFORE taking the lock, and derive AFTER releasing
    let observables = Observables {
        ticks: crate::task::scheduler::ticks(),
        rtc_unix: crate::arch::x86_64::linux::rtc::now_unix(),
        pid: crate::task::scheduler::current_pid(),
    };
    let seq = DERIVE_SEQ.fetch_add(1, Ordering::Relaxed);

    let boot_seed = {
        let mut guard = BOOT_SEED.lock();
        *guard.get_or_insert_with(collect_boot_seed)
    };

    seed::derive_bytes(&boot_seed, seq, observables, dest);
}

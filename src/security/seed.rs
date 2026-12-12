//! Pure mixing for the `AT_RANDOM` fallback (issue #16).

use sha2::{Digest, Sha256};

/// Domain-separation tag. Mixed into the seed transcript and every derivation so
pub const DOMAIN: &[u8] = b"pagh/at-random/v1";

/// Derivation tag: distinguishes these bytes from any other SHA-256 use in the
const DERIVE_TAG: u8 = 0x41;

/// A transcript of independent boot-time sources, folded into one 32-byte seed.
#[derive(Clone)]
pub struct SeedPool {
    hasher: Sha256,
    sources: u32,
}

impl Default for SeedPool {
    fn default() -> Self {
        SeedPool::new()
    }
}

impl SeedPool {
    /// Start an empty transcript bound to [`DOMAIN`].
    pub fn new() -> Self {
        let mut hasher = Sha256::new();
        hasher.update((DOMAIN.len() as u64).to_le_bytes());
        hasher.update(DOMAIN);
        SeedPool { hasher, sources: 0 }
    }

    /// Absorb one labelled 64-bit source value.
    pub fn absorb(&mut self, label: &[u8], value: u64) -> &mut Self {
        self.absorb_bytes(label, &value.to_le_bytes())
    }

    /// Absorb one labelled byte string.
    pub fn absorb_bytes(&mut self, label: &[u8], bytes: &[u8]) -> &mut Self {
        self.hasher.update((label.len() as u64).to_le_bytes());
        self.hasher.update(label);
        self.hasher.update((bytes.len() as u64).to_le_bytes());
        self.hasher.update(bytes);
        self.sources = self.sources.saturating_add(1);
        self
    }

    /// How many source samples were absorbed (diagnostics / self-tests).
    pub fn sources(&self) -> u32 {
        self.sources
    }

    /// Finish the transcript: the 32-byte boot seed.
    pub fn finish(self) -> [u8; 32] {
        let out = self.hasher.finalize();
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&out);
        seed
    }
}

/// The observable inputs of one `AT_RANDOM` derivation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Observables {
    /// `scheduler::ticks()` at derivation time (monotonic tick clock).
    pub ticks: u64,
    /// CMOS RTC wall clock, Unix seconds (`linux::rtc::now_unix`).
    pub rtc_unix: u64,
    /// `scheduler::current_pid()`.
    pub pid: u64,
}

/// One SHA-256 derivation step: `DOMAIN ‖ tag ‖ seed ‖ counter ‖ observables`.
fn derive32(seed: &[u8; 32], counter: u64, obs: Observables, tag: u8) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update((DOMAIN.len() as u64).to_le_bytes());
    hasher.update(DOMAIN);
    hasher.update([tag]);
    hasher.update(seed);
    hasher.update(counter.to_le_bytes());
    hasher.update(obs.ticks.to_le_bytes());
    hasher.update(obs.rtc_unix.to_le_bytes());
    hasher.update(obs.pid.to_le_bytes());
    let out = hasher.finalize();
    let mut digest = [0u8; 32];
    digest.copy_from_slice(&out);
    digest
}

/// Fill `dest` from `seed`, one 16-byte SHA-256 chunk at a time.
/// tests exercise the shipped path. The counter advances per chunk and must be
pub fn derive_bytes(seed: &[u8; 32], counter: u64, obs: Observables, dest: &mut [u8]) {
    let mut offset = 0usize;
    let mut block_counter = counter;
    while offset < dest.len() {
        let digest = derive32(seed, block_counter, obs, DERIVE_TAG);
        let n = core::cmp::min(16, dest.len() - offset);
        dest[offset..offset + n].copy_from_slice(&digest[..n]);
        offset += n;
        block_counter = block_counter.wrapping_add(1);
    }
}

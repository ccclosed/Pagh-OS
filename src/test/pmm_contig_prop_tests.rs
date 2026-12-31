use crate::memory::pmm;
use alloc::vec::Vec;

/// Tiny xorshift64 PRNG, kept local so the routine is deterministic and
struct XorShift64 {
    state: u64,
}
impl XorShift64 {
    fn new(seed: u64) -> Self {
        XorShift64 {
            state: if seed == 0 { 0x9E3779B97F4A7C15 } else { seed },
        }
    }
    fn next(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }
}

/// Two frame ranges `[a, a+na*4096)` and `[b, b+nb*4096)` overlap iff
fn runs_overlap(a: u64, na: usize, b: u64, nb: usize) -> bool {
    let ae = a + (na as u64) * 4096;
    let be = b + (nb as u64) * 4096;
    a < be && b < ae
}

/// Property 15: contiguous allocations are aligned, above 1 MB, consume
pub fn contiguous_alloc_non_overlapping() {
    let before = pmm::free_frames();
    let mut rng = XorShift64::new(0x15C0_FFEE_15A1_1000);

    for _trial in 0..128 {
        // Hold one separate single frame to prove contiguous runs exclude it.
        let held = match pmm::alloc_frame() {
            Some(f) => f,
            None => break, // exhausted; prior trials already freed everything
        };

        // Live contiguous allocations as (base, count).
        let mut runs: Vec<(u64, usize)> = Vec::new();

        for _ in 0..8 {
            let n = ((rng.next() as usize) % 8) + 1; // 1..=8 frames

            let free_before = pmm::free_frames();
            match pmm::alloc_frames_contiguous(n) {
                Some(base) => {
                    // Req 2.2: page-aligned and at/above 1 MB.
                    assert_kernel!(base % 4096 == 0, "contig base is page-aligned");
                    assert_kernel!(base >= 0x100000, "contig base >= 1 MB");

                    // Req 2.1: exactly `n` previously-free frames became used.
                    assert_kernel!(
                        pmm::free_frames() == free_before - n,
                        "contig alloc consumes exactly n free frames"
                    );

                    // The run excludes the separately-held single frame.
                    let end = base + (n as u64) * 4096;
                    assert_kernel!(
                        !(held >= base && held < end),
                        "contig run excludes the separately-held frame"
                    );

                    // The run overlaps no previous contiguous run.
                    let mut overlaps = false;
                    for &(b, c) in runs.iter() {
                        if runs_overlap(base, n, b, c) {
                            overlaps = true;
                            break;
                        }
                    }
                    assert_kernel!(!overlaps, "contig runs do not overlap each other");

                    runs.push((base, n));
                }
                None => {
                    // Near exhaustion no run of `n` exists: skip, not fail.
                }
            }
        }

        // Req 2.3: freeing every run restores the free count.
        for (base, count) in runs.drain(..) {
            pmm::free_frames_contiguous(base, count);
        }
        pmm::free_frame(held);
    }

    assert_kernel!(
        pmm::free_frames() == before,
        "contig alloc round-trip restores free count"
    );
}

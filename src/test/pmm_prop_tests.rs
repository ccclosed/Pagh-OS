use crate::memory::pmm;
use alloc::vec::Vec;

/// Tiny xorshift64 PRNG, kept local to the test module so the property
struct XorShift64 {
    state: u64,
}
impl XorShift64 {
    fn new(seed: u64) -> Self {
        // Avoid the all-zero state, which would be a fixed point.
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

/// Property 1: a randomized sequence of alloc/free operations conserves the
pub fn round_trip_conserves_count() {
    let before = pmm::free_frames();
    let mut rng = XorShift64::new(0x2545F4914F6CDD1D);

    // Currently-live (allocated, not yet freed) frame addresses.
    let mut live: Vec<u64> = Vec::new();
    // Mirror of the free count we expect, adjusted as ops succeed.
    let mut expected_free = before;

    for _ in 0..200 {
        // Randomly choose alloc (bit set) or free (bit clear). Free only
        // when we actually hold something, so we never double-free.
        let do_alloc = (rng.next() & 1) == 1 || live.is_empty();

        if do_alloc {
            match pmm::alloc_frame() {
                Some(addr) => {
                    // No live address may be handed out twice.
                    assert_kernel!(
                        !live.contains(&addr),
                        "alloc returned an address already live (no-overlap)"
                    );
                    live.push(addr);
                    expected_free -= 1;
                    // alloc decreases the free count by exactly 1.
                    assert_kernel!(
                        pmm::free_frames() == expected_free,
                        "alloc decreases free count by 1"
                    );
                }
                None => {
                    // Near exhaustion alloc may legitimately fail; skip.
                }
            }
        } else {
            // Pop a previously-allocated address and free it exactly once.
            let idx = (rng.next() as usize) % live.len();
            let addr = live.swap_remove(idx);
            pmm::free_frame(addr);
            expected_free += 1;
            // free increases the free count by exactly 1.
            assert_kernel!(
                pmm::free_frames() == expected_free,
                "free increases free count by 1"
            );
        }

        // Invariant: free count never exceeds the pre-test baseline.
        assert_kernel!(
            pmm::free_frames() <= before,
            "free count never exceeds baseline during run"
        );
    }

    // Free everything still live, restoring the baseline.
    for addr in live.drain(..) {
        pmm::free_frame(addr);
    }

    // Round-trip conservation: back to the starting free count.
    assert_kernel!(
        pmm::free_frames() == before,
        "round-trip conserves free count"
    );
}

/// Property 2: every address `alloc_frame` returns is at/above 1 MB and is
pub fn never_allocates_reserved() {
    let before = pmm::free_frames();
    let mut allocated: Vec<u64> = Vec::new();

    // Allocate a batch (up to 64) or until exhaustion.
    for _ in 0..64 {
        match pmm::alloc_frame() {
            Some(addr) => {
                // Never below 1 MB (legacy/BIOS/IVT region).
                assert_kernel!(addr >= 0x100000, "alloc never returns addr < 1 MB");
                // Frames are 4096-byte page-aligned.
                assert_kernel!(addr % 4096 == 0, "alloc returns page-aligned addr");
                allocated.push(addr);
            }
            None => break,
        }
    }

    // Restore the free count: free everything we allocated.
    for addr in allocated.drain(..) {
        pmm::free_frame(addr);
    }
    assert_kernel!(
        pmm::free_frames() == before,
        "reserved-memory test is non-destructive"
    );
}

use alloc::alloc::{alloc, dealloc, Layout};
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

/// Two byte ranges `[a, a+sa)` and `[b, b+sb)` overlap iff `a < b+sb` and
fn ranges_overlap(a: usize, sa: usize, b: usize, sb: usize) -> bool {
    a < b + sb && b < a + sa
}

/// Property 5: across a randomized alloc/dealloc sequence, every live
pub fn allocations_non_overlapping_and_aligned() {
    let mut rng = XorShift64::new(0x106EB7A1C9D3F00D);

    // Power-of-two alignment candidates.
    const ALIGNS: [usize; 7] = [1, 2, 4, 8, 16, 32, 64];

    // Live allocations: (ptr as usize, size, layout used to allocate).
    let mut live: Vec<(usize, usize, Layout)> = Vec::new();

    for _ in 0..100 {
        // Allocate when the bit is set or we currently hold nothing.
        let do_alloc = (rng.next() & 1) == 1 || live.is_empty();

        if do_alloc {
            // Random size in 1..=512 and a random power-of-two alignment.
            let size = ((rng.next() as usize) % 512) + 1;
            let align = ALIGNS[(rng.next() as usize) % ALIGNS.len()];

            // `from_size_align` only fails for non-power-of-two align or
            // overflow; our inputs are always valid, but handle defensively.
            let layout = match Layout::from_size_align(size, align) {
                Ok(l) => l,
                Err(_) => continue,
            };

            // SAFETY: `layout` has a non-zero size (>= 1), so `alloc` is
            // called with a valid, non-zero layout per `GlobalAlloc`'s
            // contract. We never read/write the returned memory; we only
            // inspect its address.
            let ptr = unsafe { alloc(layout) };
            if ptr.is_null() {
                // Out-of-memory near the fixed 256 KB heap: skip, not fail.
                continue;
            }
            let addr = ptr as usize;

            // Req 10.3: the pointer satisfies the requested alignment.
            assert_kernel!(addr % align == 0, "heap alloc returns aligned pointer");

            // Req 10.3: the new range overlaps no existing live range.
            let mut overlaps = false;
            for &(oaddr, osize, _) in live.iter() {
                if ranges_overlap(addr, size, oaddr, osize) {
                    overlaps = true;
                    break;
                }
            }
            assert_kernel!(!overlaps, "heap alloc does not overlap a live allocation");

            live.push((addr, size, layout));
        } else {
            // Free one live allocation, passing the SAME layout to dealloc.
            let (ptr_addr, _size, layout) = live.pop().expect("live non-empty");
            // SAFETY: `ptr_addr`/`layout` are exactly the pointer and layout
            // returned/used by a prior `alloc` that has not yet been freed,
            // satisfying `dealloc`'s contract (matching layout, freed once).
            unsafe {
                dealloc(ptr_addr as *mut u8, layout);
            }
        }
    }

    // Non-destructive teardown: free everything still live.
    for (ptr_addr, _size, layout) in live.drain(..) {
        // SAFETY: same matching-layout, freed-once contract as above.
        unsafe {
            dealloc(ptr_addr as *mut u8, layout);
        }
    }
}

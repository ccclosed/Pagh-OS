use crate::drivers::{self, BlockDevice};
use alloc::sync::Arc;

/// 512-byte sector size of the virtio-blk device.
const SECTOR: usize = 512;
/// Scratch sectors near the top of a 64 MiB (131072-sector) image. If the
const SCRATCH_A: u64 = 130_000;
const SCRATCH_B: u64 = 130_001;
const SCRATCH_C: u64 = 130_002;

/// Tiny xorshift64 PRNG (mirrors the others in this file) so the routines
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

/// Fetch the device, or `None` to skip when no disk is attached.
fn device() -> Option<Arc<dyn BlockDevice>> {
    drivers::get_block("virtio-blk0")
}

/// Basic boot-style self-test (Task 3.2): write a known pattern to a scratch
pub fn round_trip_self_test() {
    let dev = match device() {
        Some(d) => d,
        None => {
            assert_kernel!(true, "virtio-blk: no device, self-test skipped");
            return;
        }
    };

    // Save the original sector so we can restore it (non-destructive).
    let mut orig = [0u8; SECTOR];
    if dev.read_block(SCRATCH_A, &mut orig).is_err() {
        assert_kernel!(true, "virtio-blk: scratch sector out of range, skipped");
        return;
    }

    // Write a recognizable pattern.
    let mut pattern = [0u8; SECTOR];
    for (i, b) in pattern.iter_mut().enumerate() {
        *b = (i as u8) ^ 0xA5;
    }
    assert_kernel!(
        dev.write_block(SCRATCH_A, &pattern) == Ok(SECTOR),
        "virtio-blk: write returns byte count"
    );

    // Read back and compare.
    let mut readback = [0u8; SECTOR];
    assert_kernel!(
        dev.read_block(SCRATCH_A, &mut readback) == Ok(SECTOR),
        "virtio-blk: read returns byte count"
    );
    assert_kernel!(
        readback == pattern,
        "virtio-blk: read-back equals written pattern"
    );

    // Длинное чтение идёт прямо к устройству. Включаем только секторы
    // до SCRATCH_A, чтобы проверка работала и на минимальном диске.
    let mut run = alloc::vec![0u8; 16 * SECTOR];
    assert_kernel!(
        dev.read_block(SCRATCH_A - 15, &mut run) == Ok(run.len()) && run[15 * SECTOR..] == pattern,
        "virtio-blk: streaming read sees write-through sector"
    );

    // Restore the original contents and confirm the restore.
    assert_kernel!(
        dev.write_block(SCRATCH_A, &orig) == Ok(SECTOR),
        "virtio-blk: restore original write"
    );
    let mut restored = [0u8; SECTOR];
    let _ = dev.read_block(SCRATCH_A, &mut restored);
    assert_kernel!(
        restored == orig,
        "virtio-blk: original restored (non-destructive)"
    );
}

pub fn sequential_read_dma_limits() {
    super::with_scratch_user_space(sequential_read_dma_limits_inner);
}

fn sequential_read_dma_limits_inner() {
    use crate::memory::{pmm, vmm};
    use x86_64::structures::paging::PageTableFlags;

    const PAGE: usize = 4096;
    const LARGE: usize = 1024 * 1024;
    const LEGACY: usize = 128 * 1024;
    const PAGES: usize = LARGE / PAGE;
    const TEST_VA: u64 = 0x0000_5f00_0000_0000;
    let Some(dev) = device().filter(|dev| dev.sector_count() >= (LARGE / SECTOR) as u64) else {
        skip_kernel!("no suitable virtio disk", "sequential read DMA limits");
        return;
    };
    let Some(base) = pmm::alloc_frames_contiguous(PAGES) else {
        skip_kernel!(
            "no 1 MiB of contiguous frames",
            "sequential read DMA limits"
        );
        return;
    };
    let direct = {
        // SAFETY: these frames are exclusively owned by the test. Initialize
        // before forming the slice, and end the borrow before mapping aliases.
        let ptr = vmm::phys_to_virt(base) as *mut u8;
        let buf = unsafe {
            ptr.write_bytes(0, LARGE);
            core::slice::from_raw_parts_mut(ptr, LARGE)
        };
        assert_eq_kernel!(
            dev.sequential_read_len(buf),
            LARGE,
            "virtio permits a direct 1 MiB read"
        );
        assert_eq_kernel!(
            dev.read_exact(0, buf),
            Ok(()),
            "virtio direct 1 MiB read succeeds"
        );
        buf[..LEGACY + PAGE].to_vec()
    };

    let flags = PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
    let fragmented_pages = LEGACY / PAGE + 1;
    let mut mapped = 0;
    for i in 0..fragmented_pages {
        // Reverse the order so every boundary is physically discontinuous.
        let phys = base + ((PAGES - 1 - i) * PAGE) as u64;
        if vmm::map(phys, TEST_VA + (i * PAGE) as u64, flags).is_err() {
            assert_kernel!(false, "map fragmented virtio read buffer");
            break;
        }
        mapped += 1;
    }
    if mapped == fragmented_pages {
        // SAFETY: the scratch mapping covers these initialized, exclusively
        // owned frames for the whole borrow; the direct slice is gone.
        let buf = unsafe { core::slice::from_raw_parts_mut(TEST_VA as *mut u8, LEGACY + PAGE) };
        let len = dev.sequential_read_len(buf);
        assert_eq_kernel!(
            len,
            LEGACY,
            "virtio keeps the old limit for a fragmented buffer"
        );
        if len == LEGACY {
            assert_eq_kernel!(
                dev.read_exact(0, &mut buf[..len]),
                Ok(()),
                "virtio bounded bounce read succeeds"
            );
            assert_eq_kernel!(
                dev.read_exact((len / SECTOR) as u64, &mut buf[len..]),
                Ok(()),
                "virtio reads the remaining page"
            );
            assert_kernel!(
                buf == &direct[..],
                "direct and fragmented reads return the same data"
            );
        }
    }
    for i in 0..mapped {
        vmm::unmap(TEST_VA + (i * PAGE) as u64);
    }
    pmm::free_frames_contiguous(base, PAGES);
}

/// Property 14: randomized block read/write round-trip over a scratch
pub fn block_round_trip() {
    let dev = match device() {
        Some(d) => d,
        None => {
            assert_kernel!(true, "virtio-blk: no device, Property 14 skipped");
            return;
        }
    };

    let mut orig = [0u8; SECTOR];
    if dev.read_block(SCRATCH_A, &mut orig).is_err() {
        assert_kernel!(
            true,
            "virtio-blk: scratch out of range, Property 14 skipped"
        );
        return;
    }

    let mut rng = XorShift64::new(0x00B10C_4B10C0DE);
    for _ in 0..128 {
        let mut pattern = [0u8; SECTOR];
        // Fill the sector 8 bytes at a time from the PRNG.
        let mut i = 0;
        while i < SECTOR {
            let r = rng.next().to_le_bytes();
            let take = core::cmp::min(8, SECTOR - i);
            pattern[i..i + take].copy_from_slice(&r[..take]);
            i += take;
        }

        assert_kernel!(
            dev.write_block(SCRATCH_A, &pattern) == Ok(SECTOR),
            "Property 14: write returns byte count"
        );
        let mut readback = [0u8; SECTOR];
        assert_kernel!(
            dev.read_block(SCRATCH_A, &mut readback) == Ok(SECTOR),
            "Property 14: read returns byte count"
        );
        assert_kernel!(
            readback == pattern,
            "Property 14: round-trip preserves bytes"
        );
    }

    // Non-destructive restore.
    let _ = dev.write_block(SCRATCH_A, &orig);
}

/// Property 16: distinct buffers to distinct sectors never alias. Write
pub fn virtqueue_buffers_not_aliased() {
    let dev = match device() {
        Some(d) => d,
        None => {
            assert_kernel!(true, "virtio-blk: no device, Property 16 skipped");
            return;
        }
    };

    let sectors = [SCRATCH_A, SCRATCH_B, SCRATCH_C];

    // Save originals; if any scratch sector is out of range, skip.
    let mut origs = [[0u8; SECTOR]; 3];
    for (k, &s) in sectors.iter().enumerate() {
        if dev.read_block(s, &mut origs[k]).is_err() {
            assert_kernel!(
                true,
                "virtio-blk: scratch out of range, Property 16 skipped"
            );
            return;
        }
    }

    // Randomized: ≥100 iterations, each writing three distinct random
    let mut rng = XorShift64::new(0x16_A11A5_0000_0016);
    for _ in 0..128 {
        let mut pats = [[0u8; SECTOR]; 3];
        for k in 0..3 {
            let mut s = rng.next();
            for b in pats[k].iter_mut() {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                *b = (s >> 33) as u8;
            }
            // Guarantee the three patterns are distinct so any aliasing is
            pats[k][0] = 0x10 * (k as u8 + 1);
        }

        // Interleave writes so multiple distinct buffers pass through the
        for k in 0..3 {
            assert_kernel!(
                dev.write_block(sectors[k], &pats[k]) == Ok(SECTOR),
                "Property 16: distinct-buffer write succeeds"
            );
        }

        // Each sector must hold exactly its own pattern (no aliasing).
        for k in 0..3 {
            let mut rb = [0u8; SECTOR];
            assert_kernel!(
                dev.read_block(sectors[k], &mut rb) == Ok(SECTOR),
                "Property 16: distinct-buffer read succeeds"
            );
            assert_kernel!(
                rb == pats[k],
                "Property 16: sector holds its own pattern (no buffer aliasing)"
            );
        }
    }

    // Non-destructive restore of all three sectors.
    for (k, &s) in sectors.iter().enumerate() {
        let _ = dev.write_block(s, &origs[k]);
    }
}

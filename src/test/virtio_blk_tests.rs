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

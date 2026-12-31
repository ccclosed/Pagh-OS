use crate::drivers::{self, BlockDevice};
use alloc::sync::Arc;
use alloc::vec;

const PAGE: usize = 4096;
const CHUNK: usize = 64 * 1024;
const CHUNKS: usize = 10;

fn device() -> Option<Arc<dyn BlockDevice>> {
    drivers::get_block("nvme0")
}

/// **Validates: NVMe PRP list + polled queue depth**
pub fn multi_page_read_and_batch_depth() {
    let dev = match device() {
        Some(d) => d,
        None => {
            crate::skip_kernel!("nvme", "no NVMe namespace, PRP-list test skipped");
            return;
        }
    };

    let sectors = dev.sector_count();
    assert_kernel!(
        sectors != 0,
        "nvme: sector_count reports a non-zero namespace"
    );
    let needed_sectors = (CHUNK * CHUNKS / 512) as u64;
    if sectors != 0 && sectors < needed_sectors {
        crate::skip_kernel!(
            "nvme-small",
            "namespace too small for the 640 KiB multi-page read"
        );
        return;
    }

    let total = CHUNK * CHUNKS;
    let mut batched = vec![0u8; total];
    assert_kernel!(
        dev.read_block(0, &mut batched).is_ok(),
        "nvme: 640 KiB multi-page read succeeds"
    );

    // Exactly two pages: PRP2 must be the second page address, not a list.
    let mut pair = vec![0u8; 2 * PAGE];
    assert_kernel!(
        dev.read_block(0, &mut pair).is_ok(),
        "nvme: two-page read succeeds"
    );
    assert_kernel!(
        pair[..] == batched[..2 * PAGE],
        "nvme: two-page read matches the batched multi-page read"
    );

    // Each 4 KiB page is read through the single-page (PRP1-only) path and
    let mut one = vec![0u8; PAGE];
    let mut mismatch: Option<usize> = None;
    for page in 0..(total / PAGE) {
        let sector = (page * (PAGE / 512)) as u64;
        if dev.read_block(sector, &mut one).is_err() {
            mismatch = Some(page);
            break;
        }
        if one[..] != batched[page * PAGE..(page + 1) * PAGE] {
            mismatch = Some(page);
            break;
        }
    }
    assert_eq_kernel!(
        mismatch,
        None,
        "nvme: every 4 KiB page matches its one-page read (PRP-list addresses)"
    );

    // The 640 KiB request needs 10 commands; the driver must have had more
    let depth = crate::drivers::nvme::max_io_batch_depth();
    assert_kernel!(
        depth >= 2,
        "nvme: block path submitted more than one command per batch"
    );
}

use crate::security::seed::SeedPool;

/// Blocks sampled per run. 64 keeps the check cheap while collisions of a
const BLOCKS: usize = 64;

/// `random_bytes_16` must never hand out a constant, a repeat, or an all-zero
pub fn blocks_are_distinct_and_mixed() {
    let mut seen: alloc::vec::Vec<[u8; 16]> = alloc::vec::Vec::with_capacity(BLOCKS);
    let mut pool = SeedPool::new();
    for _ in 0..BLOCKS {
        let block = crate::arch::x86_64::linux::misc::random_bytes_16();
        assert_kernel!(
            block != [0u8; 16],
            "at_random: all-zero AT_RANDOM block (constant canary)"
        );
        assert_kernel!(block != [0xFFu8; 16], "at_random: all-ones AT_RANDOM block");
        assert_kernel!(
            !seen.contains(&block),
            "at_random: repeated AT_RANDOM block within one boot"
        );
        pool.absorb_bytes(b"block", &block);
        seen.push(block);
    }
    assert_kernel!(
        seen.len() == BLOCKS,
        "at_random: sampled the expected number of blocks"
    );

    // One digest line per run: comparable across boots from the host side
    let digest = pool.finish();
    let mut hex = alloc::string::String::with_capacity(16);
    for byte in digest.iter().take(8) {
        hex.push_str(&alloc::format!("{:02x}", byte));
    }
    // The fingerprint depends ONLY on the boot seed (no counter, no
    let seed_fp = if crate::security::entropy::is_available() {
        alloc::string::String::from("n/a (hardware entropy in use)")
    } else {
        let mut fp = alloc::string::String::with_capacity(16);
        for byte in crate::security::entropy::boot_seed_fingerprint() {
            fp.push_str(&alloc::format!("{:02x}", byte));
        }
        fp
    };
    crate::kprintln!(
        "SELFTEST at_random: blocks={} distinct={} digest={} seed_fp={} entropy={}",
        BLOCKS,
        seen.len(),
        hex,
        seed_fp,
        crate::security::entropy::capabilities_str()
    );
}

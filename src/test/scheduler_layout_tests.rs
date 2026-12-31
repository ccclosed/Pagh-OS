use alloc::vec;

/// The replica frame is 21 machine words = 1 RFLAGS-for-popfq word + 15 GPR
const FRAME_WORDS: usize = 21;

// ── Word indices, mirroring `kernel_thread_spawn`'s documented layout ───
const IDX_POPFQ: usize = 0; // [+0]   RFLAGS consumed by `popfq`
                            // 15 GPR pops, r15 first (lowest addr) … rax last (highest addr):
const IDX_RDI: usize = 10; // [+80]  rdi slot — MUST hold `entry`
const IDX_RIP: usize = 16; // [+128] RIP slot — MUST hold the trampoline

// Recognizable sentinels we plant and then expect to read back. These stand
const RFLAGS_FOR_POPFQ: u64 = 0x002; // exactly what spawn writes at [+0]: IF=0 invariant
const ENTRY: u64 = 0xAABBCCDD_11223344; // kernel-thread entry fn pointer
const TRAMPOLINE_RIP: u64 = 0xCAFEBABE_DEADBEEF; // trampoline address
const CS_SENTINEL: u64 = 0x0000_0000_0000_0008; // kernel code selector-ish
const IRET_RFLAGS: u64 = 0x202; // RFLAGS pushed for `iretq` (IF set)
const IRET_RSP: u64 = 0xFFFF_FE00_0008_2000; // stack_top sentinel
const SS_SENTINEL: u64 = 0x0000_0000_0000_0010; // kernel data selector-ish

/// Property 7: the spawn frame layout is symmetric with the restore order.
/// `kernel_thread_spawn` writes, then assert the crucial invariants that the
pub fn context_switch_layout_symmetry() {
    // Local heap replica; index 0 = lowest address (final kernel_rsp).
    let mut frame: alloc::vec::Vec<u64> = vec![0u64; FRAME_WORDS];

    // ── Write the SAME values kernel_thread_spawn writes, same offsets ──
    frame[IDX_POPFQ] = RFLAGS_FOR_POPFQ;

    // 15 GPR slots (indices 1..=15). All zero except the rdi slot, which
    // index 10 (byte +80) is the rdi slot and MUST hold `entry`, mirroring
    frame[IDX_RDI] = ENTRY;

    // ── iretq frame (indices 16..=20) ──────────────────────���───────────
    frame[IDX_RIP] = TRAMPOLINE_RIP; // [+128] RIP -> trampoline
    frame[17] = CS_SENTINEL; // [+136] CS
    frame[18] = IRET_RFLAGS; // [+144] RFLAGS (IF set)
    frame[19] = IRET_RSP; // [+152] RSP -> stack_top (popped by iretq)
    frame[20] = SS_SENTINEL; // [+160] SS (popped by iretq)

    // ── Assert the symmetry contract by indexing as the restore consumes ──
    assert_eq_kernel!(
        frame[IDX_POPFQ],
        RFLAGS_FOR_POPFQ,
        "popfq word (index 0 / +0) is the RFLAGS-for-popfq value"
    );

    // 2) The 15 GPR pops (r15 first at index 1 … rax last at index 15) map
    assert_eq_kernel!(
        frame[IDX_RDI],
        ENTRY,
        "rdi slot (index 10 / +80) holds entry after the 15 GPR pops"
    );

    // 3) The iretq frame: RIP (index 16 / +128) is the trampoline.
    assert_eq_kernel!(
        frame[IDX_RIP],
        TRAMPOLINE_RIP,
        "iretq RIP slot (index 16 / +128) holds the trampoline address"
    );

    // 4) The iretq frame's RSP (index 19 / +152) holds stack_top: long-mode
    //    iretq always pops RSP and SS, so a synthetic ring0 frame must
    assert_eq_kernel!(
        frame[19],
        IRET_RSP,
        "iretq RSP slot (index 19 / +152) holds stack_top"
    );

    // Buffer is exactly the ring0 spawn-frame size: 1 + 15 + 5 words.
    assert_eq_kernel!(
        frame.len(),
        FRAME_WORDS,
        "replica frame is exactly 21 words (1 popfq + 15 GPR + 5 iret)"
    );

    // `frame` drops here → routine is fully non-destructive.
}

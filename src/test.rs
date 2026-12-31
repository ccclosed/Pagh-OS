// test.rs — набор тестов ядра (работает внутри QEMU)

use core::sync::atomic::{AtomicU32, Ordering};

/// Число упавших проверок с последнего [`reset_failures`].
static FAILED_CHECKS: AtomicU32 = AtomicU32::new(0);

pub fn reset_failures() {
    FAILED_CHECKS.store(0, Ordering::Relaxed);
    SKIPPED_CHECKS.store(0, Ordering::Relaxed);
    SKIP_REASONS.lock().clear();
}

pub fn failed_checks() -> u32 {
    FAILED_CHECKS.load(Ordering::Relaxed)
}

/// Проверки текущей процедуры, которые НЕ выполнились, потому что среда их не
static SKIPPED_CHECKS: AtomicU32 = AtomicU32::new(0);

/// Счётчики пропусков по причинам для текущей работающей процедуры (`reason -> count`).
static SKIP_REASONS: crate::sync::spinlock::Spinlock<
    alloc::collections::BTreeMap<&'static str, u32>,
> = crate::sync::spinlock::Spinlock::new(alloc::collections::BTreeMap::new());

/// Per-reason skip counts of the whole run. Not cleared by [`reset_failures`]:
static SKIP_REASONS_TOTAL: crate::sync::spinlock::Spinlock<
    alloc::collections::BTreeMap<&'static str, u32>,
> = crate::sync::spinlock::Spinlock::new(alloc::collections::BTreeMap::new());

/// Clear the run-wide skip accumulator (at the start of every `run_all` pass,
pub fn reset_skip_totals() {
    SKIP_REASONS_TOTAL.lock().clear();
}

/// Skips recorded by the routine that is running right now.
pub fn skipped_checks() -> u32 {
    SKIPPED_CHECKS.load(Ordering::Relaxed)
}

/// Skips recorded by the whole run, across every routine.
pub fn skipped_total() -> u32 {
    SKIP_REASONS_TOTAL.lock().values().copied().sum()
}

/// Record one skipped check with its reason. Never touches the success path.
pub fn record_skip(reason: &'static str) {
    SKIPPED_CHECKS.fetch_add(1, Ordering::Relaxed);
    *SKIP_REASONS.lock().entry(reason).or_insert(0) += 1;
    *SKIP_REASONS_TOTAL.lock().entry(reason).or_insert(0) += 1;
}

/// `reason xN, reason2 xM` for the summary line (empty when nothing was skipped).
pub fn skip_breakdown() -> alloc::string::String {
    use alloc::string::ToString;
    let mut out = alloc::string::String::new();
    for (reason, n) in SKIP_REASONS.lock().iter() {
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(reason);
        out.push_str(" x");
        out.push_str(&n.to_string());
    }
    out
}

/// Declare a check that could not run. Prints its own line and counts as a skip,
/// never as an `ok` — grepping the summary for failures must not hide it.
#[macro_export]
macro_rules! skip_kernel {
    ($reason:expr, $msg:expr) => {{
        $crate::test::record_skip($reason);
        $crate::kprintln!("SKIP: {}: {} [{}]", file!(), $msg, $reason);
    }};
}

fn record_failure() {
    FAILED_CHECKS.fetch_add(1, Ordering::Relaxed);
}

macro_rules! assert_kernel {
    ($cond:expr, $msg:expr) => {
        if !$cond {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}:{}: {}", file!(), line!(), $msg);
        }
    };
}
macro_rules! assert_eq_kernel {
    ($left:expr, $right:expr, $msg:expr) => {
        if $left != $right {
            crate::test::record_failure();
            crate::kprintln!("FAIL: {}:{}: {}", file!(), line!(), $msg);
        }
    };
}

/// Scratch-маппинги теста принадлежат отдельному PML4, а не ядерному корню.
/// `unmap` снимает лист, но оставляет PT/PD/PDPT: их забирает только teardown
/// нижней половины. Тест не должен передавать этот PML4 другой живой задаче.
/// Сон допустим: тик сохраняет текущий CR3 selftest-задачи, а новые kernel-потоки
/// стартуют на `kernel_pml4_phys`, не наследуя временное пространство.
fn with_scratch_user_space(test: fn()) {
    use crate::arch::cpu::without_interrupts;
    use crate::memory::vmm;

    let pml4 = match vmm::new_user_pml4() {
        Ok(pml4) => pml4,
        Err(_) => {
            assert_kernel!(false, "selftest: scratch PML4 allocation failed");
            return;
        }
    };
    let saved = without_interrupts(|| {
        let saved = vmm::current_pml4_phys();
        // SAFETY: свежий корень сохраняет общую верхнюю половину: код, heap
        // и текущий kernel-стек доступны; PML4 принадлежит только этому тесту.
        unsafe { vmm::load_cr3(pml4) };
        saved
    });
    test();
    without_interrupts(|| {
        assert_eq_kernel!(
            vmm::current_pml4_phys(),
            pml4,
            "selftest: scratch routine restored its own CR3"
        );
        // SAFETY: сначала возвращаем исходный корень, затем освобождаем
        // scratch; тик не может увидеть уже освобождённый активный PML4.
        unsafe { vmm::load_cr3(saved) };
        assert_kernel!(
            crate::task::scheduler::drop_exclusive_user_space(pml4),
            "selftest: scratch PML4 has no remaining task references"
        );
    });
}

mod pmm_tests;

// Property 1: PMM allocate/free round-trip conserves free count.
// was previously allocated and not double-freed, the reported `free_frames()`
mod pmm_prop_tests;

// Property 15: Contiguous frame allocation is non-overlapping and contiguous.
mod pmm_contig_prop_tests;

// Property 3: VMM map/translate consistency.
mod vmm_prop_tests;

// Fork-COW frame ownership (round-2 audit F-r2-arch-1 / F-r2-arch-2).
// path that detaches a leaf must release exactly one reference and free the
mod cow_ownership_tests;

// Property 5: Heap allocations are non-overlapping and aligned.
mod heap_prop_tests;

mod spinlock_tests;

// Property 6: Spinlock restores interrupt state.
// lock disables interrupts while held, and asserts that on guard drop the flag
mod spinlock_irq_tests;

mod scheduler_tests;

mod elf_tests;

// Property 8: ELF loader rejects malformed binaries.
// overflowing virtual address — `ElfLoader::load` returns `Err` rather than
mod elf_prop_tests;

// Property 9: Logging level filter monotonicity.
mod log_tests;

/// Regression tests for the log mirror's fixed-size line buffer.
/// down is a real crash: `panic = "abort"`, so an out-of-bounds write in the
mod logfile_tests;

mod vfs_tests;

// ============================================================================
// procfs: синтетический /proc (issue #11, контракт docs/procfs.md)
// IF и не мутирует VFS, так что процедура неразрушающая (AGENTS.md инвариант 8)
// or mutates the VFS, so the routine is non-destructive (AGENTS.md invariant 8)
mod procfs_tests;

mod integration;

// Property 7: Scheduler context-switch register layout symmetry.
// here stop matching and the test fails, documenting and locking the contract.
mod scheduler_layout_tests;

// virtio-blk block-device tests (Task 3).
// Property 16: Virtqueue buffers are never aliased (no double-use).
mod virtio_blk_tests;

// ─── NVMe PRP-list / data path глубины очереди ───────────────────────────────
mod nvme_tests;

// ─── RAM-mock BlockDevice для property-тестов ext2 + журнала ─────────────────
// the `BlockDevice` trait uses (the ext2/journal layers issue 4096-byte FS-block
pub mod mock_block;

// ─── Read-only FAT32 guest regression ───────────────────────────────────────
mod storage_ro_tests;

// ─── property-процедуры ext2 + WAL journal ──────────────────────────────────
mod fs_prop_tests;

// Property 18 (real-device variant, Task 5.4*): filesystem operation round-trip
mod fs_real_device_tests;

// Property 17: NIC polling preserves frames (no loss under bounded buffering).
// and returns the buffer to the ring exactly once. The invariants that make this lossless and
// simulation (no NIC required) and assert these invariants across many
mod net_phy_prop_tests;

// ─── linux::kill(2), гостевые проверки (issue #12) ──────────────────────────
// Deliberately NOT here (issue #12 t8/t9): actually delivering a signal (SIGKILL
mod linux_signal_tests;

// ─── Controlling-terminal job control, в госте (2.16.0) ─────────────────────
mod linux_tty_tests;

// ─── Сетевые данные для userspace (этап K), в госте ─────────────────────────
// Инварианты: неизвестный запрос — `ENOTTY` (не расширяем ioctl-поверхность
mod netdata_tests;

// ─── Состояние планировщика SIGSTOP/SIGCONT, в госте (issue #12) ────────────
mod linux_stop_tests;

// ─── execve / учёт teardown адресного пространства при exit ─────────────────
// frame tree, and a wrong `true` would be an immediate double free caught by
// duration: every synthetic frame is a rsp sentinel that must never be
mod exec_as_tests;
// ─── Доставка сигналов по тику таймера, в госте (issue #12) ─────────────────
//   * a KERNEL-mode frame must consume NOTHING (the interrupted task is inside a
mod linux_tick_tests;

// ============================================================================
mod security_tests;

/// USB HID boot-protocol translation (see `drivers::usb_hid`).
mod usb_hid_tests;

// ─── `inputd`: диспетчеризация физического ввода (kernel-поток) ─────────────
// переполнение отвергает НОВЫЙ элемент (сохраняя принятый префикс), а пакет
mod inputd_tests;

// ─── Desktop-вариант B: kernel-примитивы (2.24.0) ───────────────────────────
mod desktop_b_tests;

// ============================================================================
// NON-DESTRUCTIVE: рутина временно делает текущую задачу владельцем сессии 1,
// владелец сброшен. Boot-писатель не трогается вообще.
mod terminal_session_tests;

// ─── гибридный IPC, этап S4: capture_user ────────────────────────────────────
mod ipc_capture_tests;
/// S5a: реестр схем и `SYS_SCHEME_CREATE`.
mod ipc_scheme_tests;

/// S5b: SQE/CQE round trip через схему, захват payload и CQE-слота.
mod ipc_call_tests;

/// S5c: блокирующий клиентский путь `submit_and_wait` с сервером-потоком.
mod ipc_call_block_tests;

/// S5d: namespace-префикс и долгоживущий fmap-маппинг схемы.
mod ipc_namespace_tests;

pub fn all_tests() -> alloc::vec::Vec<(&'static str, fn())> {
    alloc::vec![
        (
            "linux::tick-delivered signal plan (issue #12)",
            linux_tick_tests::tick_delivery_plan
        ),
        // Runs FIRST, not last: it spawns two kernel threads (2 x 64 stack frames)
        // Issue #12 (t8): SIGSTOP/SIGCONT as scheduler state — a parked task keeps
        (
            "linux::SIGSTOP/SIGCONT park+resume+kill (issue #12)",
            linux_stop_tests::stop_continue_and_kill
        ),
        // Round-3 F-r3-lead-1: `execve`/exit must not free an address space a
        (
            "scheduler::execve/exit address-space teardown accounting (F-r3-lead-1)",
            exec_as_tests::blocked_sibling_keeps_address_space
        ),
        // Terminal job control (2.16.0): the foreground pgid, TIOCGPGRP/
        (
            "linux::tty foreground group + SIGTTIN/SIGTTOU",
            linux_tty_tests::foreground_group_and_access_control
        ),
        // procfs (issue #11): the synthetic tree's shape, the rendered texts and
        (
            "procfs::tree, rendered files and ENOENT matrix",
            procfs_tests::tree_and_contents
        ),
        (
            "procfs::fdinfo and limits (slice 5)",
            procfs_tests::fdinfo_and_limits
        ),
        // Slice 6 (2.19.0): the per-thread view `/proc/<pid>/task` and
        (
            "procfs::per-thread task directories (slice 6)",
            procfs_tests::task_tree
        ),
        // Slice 7: `/proc/<pid>/maps` prints the real `stat(2)` identity of
        (
            "procfs::maps file identity (slice 7)",
            procfs_tests::maps_file_identity
        ),
        // Сетевые данные для userspace (этап K): `SIOCGIF*` на mapped `ifreq`
        (
            "netdata::SIOCGIF* and /proc/net/dev live data",
            netdata_tests::if_ioctl_reports_live_interface
        ),
        ("pmm::total_frames > 0", pmm_tests::total_frames),
        ("pmm::alloc+free cycle", pmm_tests::alloc_free),
        ("pmm::8x alloc+free", pmm_tests::alloc_many),
        (
            "pmm::alloc/free round-trip conserves count",
            pmm_prop_tests::round_trip_conserves_count
        ),
        (
            "pmm::never allocates reserved (<1MB, aligned)",
            pmm_prop_tests::never_allocates_reserved
        ),
        (
            "pmm::contiguous alloc non-overlapping (Property 15)",
            pmm_contig_prop_tests::contiguous_alloc_non_overlapping
        ),
        (
            "vmm::map/translate/unmap consistency",
            vmm_prop_tests::map_translate_unmap_consistency
        ),
        (
            "vmm::sparse range release across page-table boundaries",
            vmm_prop_tests::sparse_range_release
        ),
        (
            "vmm::USER_ACCESSIBLE propagates to intermediates",
            vmm_prop_tests::user_accessible_propagates_to_intermediates
        ),
        (
            "cow::refcount accounting and PMM free guard (F-r2-arch-1/2)",
            cow_ownership_tests::refcount_accounting
        ),
        (
            "cow::leaf release/re-flag ownership (F-r2-arch-1)",
            cow_ownership_tests::leaf_release_and_reflag
        ),
        (
            "heap::allocations non-overlapping and aligned",
            heap_prop_tests::allocations_non_overlapping_and_aligned
        ),
        ("spinlock::lock+unlock", spinlock_tests::lock_unlock),
        ("spinlock::try_lock", spinlock_tests::try_lock),
        ("spinlock::mutate", spinlock_tests::mutate),
        (
            "spinlock::irq restore (disabled)",
            spinlock_irq_tests::irq_restore_when_disabled
        ),
        (
            "spinlock::irq restore (enabled)",
            spinlock_irq_tests::irq_restore_when_enabled
        ),
        ("scheduler::pid++", scheduler_tests::pid_inc),
        ("scheduler::spawn+schedule", scheduler_tests::spawn_sched),
        ("scheduler::empty queue", scheduler_tests::empty_queue),
        ("scheduler::tick", scheduler_tests::tick_works),
        (
            "scheduler::kernel thread spawn uses kernel PML4",
            scheduler_tests::kernel_thread_spawn_uses_kernel_pml4
        ),
        (
            "scheduler::context-switch layout symmetry (Property 7)",
            scheduler_layout_tests::context_switch_layout_symmetry
        ),
        ("elf::valid", elf_tests::valid),
        (
            "elf::Linux unaligned LOAD and BSS",
            elf_tests::linux_load_bytes
        ),
        ("elf::bad magic", elf_tests::bad_magic),
        ("elf::bad arch", elf_tests::bad_arch),
        ("elf::short data", elf_tests::short),
        (
            "elf::rejects malformed (Property 8)",
            elf_prop_tests::rejects_malformed
        ),
        (
            "elf::oversized image refused before allocating (issue: PMM leak)",
            elf_prop_tests::oversized_segment_is_refused_before_allocating
        ),
        (
            "elf::mapped-frames guard rolls back (issue: PMM leak)",
            elf_prop_tests::mapped_frames_guard_rolls_back
        ),
        (
            "elf::every rejected image leaves the PMM untouched",
            elf_prop_tests::rejected_images_never_touch_the_pmm
        ),
        (
            "elf::fuzz header no panic (Property 8)",
            elf_prop_tests::fuzz_header_no_panic
        ),
        (
            "log::level filter monotonicity",
            log_tests::level_filter_monotonicity
        ),
        (
            "logfile::overlong line truncates instead of panicking",
            logfile_tests::overlong_line_is_truncated_not_panicking
        ),
        ("vfs::null read 0", vfs_tests::read_zero),
        ("vfs::null write all", vfs_tests::write_all),
        ("vfs::null not dir", vfs_tests::not_dir),
        ("vfs::null no readdir", vfs_tests::readdir_err),
        ("integration::empty initially", integration::empty_initially),
        ("integration::spawn+sched", integration::spawn_sched),
        ("integration::tick++", integration::tick_inc),
        (
            "virtio-blk::round-trip self-test",
            virtio_blk_tests::round_trip_self_test
        ),
        (
            "virtio-blk::block read/write round-trip (Property 14)",
            virtio_blk_tests::block_round_trip
        ),
        (
            "virtio-blk::virtqueue buffers not aliased (Property 16)",
            virtio_blk_tests::virtqueue_buffers_not_aliased
        ),
        (
            "nvme::PRP-list multi-page read + batch depth",
            nvme_tests::multi_page_read_and_batch_depth
        ),
        ("fs::crc32 known-answer", fs_prop_tests::crc32_known_answer),
        (
            "fs::journal replay reaches committed post-state (Property 10)",
            fs_prop_tests::p10_replay_committed_post_state
        ),
        (
            "fs::journal uncommitted leaves pre-state (Property 11)",
            fs_prop_tests::p11_uncommitted_leaves_pre_state
        ),
        (
            "fs::journal replay idempotence (Property 12)",
            fs_prop_tests::p12_replay_idempotence
        ),
        (
            "fs::journal corruption detected (Property 13)",
            fs_prop_tests::p13_corruption_detected
        ),
        (
            "fs::ext2 metadata cache and WAL",
            fs_prop_tests::metadata_cache
        ),
        (
            "fs::ext2 operation round-trip (Property 18)",
            fs_prop_tests::p18_fs_op_round_trip
        ),
        (
            "fs::ext2 sparse indirect allocation and truncate",
            fs_prop_tests::ext2_sparse_indirect_truncate
        ),
        (
            "fs::FAT32 fragmented short-name read is read-only",
            storage_ro_tests::fat32_fragmented_short_name_is_read_only
        ),
        (
            "fs::boot choice marker rejects FAT32 without writes",
            storage_ro_tests::boot_choice_marker_refuses_fat32_without_writing
        ),
        (
            "fs::FAT32 rejects malformed geometry without writes",
            storage_ro_tests::malformed_fat32_geometry_is_rejected_without_writes
        ),
        (
            "fs::ext2 symlink + hardlink round-trip (issue #18)",
            fs_prop_tests::ext2_symlink_hardlink_round_trip
        ),
        (
            "fs::ext2 link resolution through the VFS walker (issue #18)",
            fs_prop_tests::ext2_link_walk_resolution
        ),
        (
            "fs::ext2 replace truncates the old tail (write/cp regression)",
            fs_prop_tests::ext2_replace_contents_truncates
        ),
        (
            "fs::ext2 dir entry rec_len/tiling (Property 19)",
            fs_prop_tests::p19_dir_entry_roundtrip_and_tiling
        ),
        (
            "fs::ext2 formatted superblock valid (Property 20)",
            fs_prop_tests::p20_formatted_superblock_valid
        ),
        (
            "fs::journal flush ordering at transaction boundaries (Property 21)",
            fs_prop_tests::p21_journal_flushes_at_transaction_boundaries
        ),
        (
            "fs::journal barriers survive a volatile write cache (Property 24)",
            fs_prop_tests::p24_volatile_cache_cannot_tear_or_lose_a_commit
        ),
        (
            "fs::journal recovery keys liveness off the persisted seq (Property 22)",
            fs_prop_tests::p22_recovery_keys_liveness_off_the_persisted_seq
        ),
        (
            "fs::journal stale ring cannot resurrect records (Property 23)",
            fs_prop_tests::p23_stale_ring_cannot_resurrect_records
        ),
        (
            "fs::ext2 operation round-trip on real device (Property 18)",
            fs_real_device_tests::p18_fs_op_round_trip_real_device
        ),
        (
            "net::phy poll preserves frames (Property 17)",
            net_phy_prop_tests::p17_poll_preserves_frames
        ),
        // user-friendly-shell: pure-logic properties P21–P27 + unit checks.
        (
            "shell::path normalization canonical+idempotent (Property 21)",
            shell_prop_tests::p21_path_normalization_canonical
        ),
        (
            "shell::line-editor buffer/cursor invariants (Property 22)",
            shell_prop_tests::p22_line_editor_invariants
        ),
        (
            "shell::history recall round-trip+bounded+dedup (Property 23)",
            shell_prop_tests::p23_history_recall_roundtrip
        ),
        (
            "shell::completion LCP + matching candidates (Property 24)",
            shell_prop_tests::p24_completion_lcp
        ),
        (
            "shell::decoder extended scancodes -> nav, never Char (Property 25)",
            shell_prop_tests::p25_decoder_extended_scancodes
        ),
        (
            "shell::nearest_command picks true nearest (Property 26)",
            shell_prop_tests::p26_nearest_command
        ),
        (
            "shell::decoder+editor never panic on arbitrary input (Property 27)",
            shell_prop_tests::p27_decoder_editor_never_panic
        ),
        (
            "shell::caret cell tracks the logical cursor (Property 28)",
            shell_prop_tests::p28_caret_cell_tracks_the_logical_cursor
        ),
        (
            "shell::selection range maps to line indices (Property 29)",
            shell_prop_tests::p29_selection_range_maps_to_line_indices
        ),
        (
            "shell::registry lookup + help enumeration (unit)",
            shell_prop_tests::unit_registry_lookup_and_help
        ),
        (
            "shell::render color palette mapping (unit)",
            shell_prop_tests::unit_render_color_palette
        ),
        (
            "shell::keyboard Shift+CapsLock rule (regression)",
            shell_prop_tests::unit_keyboard_shift_and_caps
        ),
        (
            "shell::path/listing format behaviors (unit)",
            shell_prop_tests::unit_path_and_listing_format
        ),
        (
            "shell::cat streaming ends the transcript on a fresh line (F-04)",
            shell_prop_tests::unit_cat_stream_ends_transcript_on_fresh_line
        ),
        (
            "shell::head, tail, wc, grep agree on the line model (Property 30)",
            texttools_tests::text_tools_line_model
        ),
        (
            "entropy::AT_RANDOM blocks distinct and non-degenerate (issue #16)",
            at_random_tests::blocks_are_distinct_and_mixed
        ),
        (
            "linux::kill(2) dispatch + errno (issue #12)",
            linux_signal_tests::kill_dispatch_and_errno
        ),
        // Security model: credentials + filesystem permissions.
        (
            "security::permission matrix (owner/group/other + root execute)",
            security_tests::permission_matrix
        ),
        (
            "security::setuid/setgid/setresuid transitions",
            security_tests::setid_transitions
        ),
        (
            "security::chmod/chown rules + ext2 metadata write-back",
            security_tests::chmod_chown_rules
        ),
        (
            "security::kill permission rules",
            security_tests::kill_permission_rules
        ),
        (
            "security::get/set*id syscall round-trip",
            security_tests::syscall_cred_roundtrip
        ),
        (
            "security::device nodes carry group modes + supplementary-gid checks",
            security_tests::device_group_permissions
        ),
        (
            "security::/etc/passwd + /etc/group parse into ids and groups",
            security_tests::identity_database_files
        ),
        (
            "security::fork/clone inherit supplementary groups",
            security_tests::group_inheritance
        ),
        (
            "ipc: CompatState publishes the client PML4 (S3)",
            security_tests::compat_space_publication
        ),
        (
            "task::CLONE_FILES shared table and private fork lifetime",
            security_tests::fd_table_inheritance
        ),
        (
            "ipc: capture_user pins, maps and releases a client range (S4)",
            ipc_capture_tests::capture_roundtrip
        ),
        (
            "ipc: scheme registry and SYS_SCHEME_CREATE (S5a)",
            ipc_scheme_tests::scheme_create
        ),
        (
            "ipc: SQE/CQE round trip through a scheme (S5b)",
            ipc_call_tests::call_roundtrip
        ),
        (
            "ipc: client SYS_CALL waits for the server response (S5c)",
            ipc_call_block_tests::submit_blocks_until_response
        ),
        (
            "ipc: namespace prefix routes NAME:NUMBER to a scheme (S5d)",
            ipc_namespace_tests::namespace_routes
        ),
        (
            "ipc: fmap shares server pages into the client (S5d)",
            ipc_namespace_tests::fmap_roundtrip
        ),
        ("usb: HID key make/break", usb_hid_tests::key_make_break),
        ("usb: HID Ctrl+C ordering", usb_hid_tests::ctrl_c_order),
        (
            "usb: HID extended keys (E0 prefix)",
            usb_hid_tests::extended_keys_carry_e0
        ),
        (
            "usb: HID held key is not repeated",
            usb_hid_tests::held_key_is_not_repeated
        ),
        (
            "usb: HID rollover and unknown usages",
            usb_hid_tests::rollover_and_unknown_usage
        ),
        (
            "usb: HID mouse report reaches the cursor",
            usb_hid_tests::mouse_report_moves_cursor
        ),
        (
            "usb: HID report-protocol mouse (7-byte 16-bit)",
            usb_hid_tests::report_protocol_mouse_16bit
        ),
        (
            "usb: HID report-protocol mouse (8-bit axes)",
            usb_hid_tests::report_protocol_mouse_8bit
        ),
        (
            "usb: HID non-boot interface ignored",
            usb_hid_tests::non_boot_interface_is_ignored
        ),
        // `inputd` (kernel-поток диспетчеризации): реестр задач для `ps`,
        // порядок/отсутствие дублей, переполнение очереди и пакет USB-мыши.
        (
            "inputd: `ps` registry lists [shell]/[inputd]/[netd]",
            inputd_tests::registry_lists_inputd_netd_shell
        ),
        (
            "inputd: order preserved, every scancode delivered once",
            inputd_tests::order_and_no_duplicates
        ),
        (
            "inputd: overflow rejects the newest byte and counts the drop",
            inputd_tests::overflow_rejects_newest_and_counts_it
        ),
        (
            "inputd: one USB mouse packet reaches the assembler once",
            inputd_tests::mouse_packet_delivered_once
        ),
        (
            "sysinfo::loads match /proc/loadavg in 16.16 fixed point",
            sysinfo_tests::loads_match_the_procfs_view_in_fixed_point
        ),
        // Desktop-вариант B (2.24.0): kernel-примитивы под userspace-композитор.
        (
            "desktop-b::/dev/fb0 ioctl + mmap scanout pixel",
            desktop_b_tests::fbdev_ioctl_mmap_pixel
        ),
        (
            "desktop-b::/dev/input/event0 keyboard + mouse read/poll",
            desktop_b_tests::evdev_read_poll_keyboard_mouse
        ),
        (
            "desktop-b::memfd ftruncate + MAP_SHARED coherence",
            desktop_b_tests::memfd_mmap_shared_coherent
        ),
        (
            "desktop-b::MAP_SHARED memfd survives fork",
            desktop_b_tests::memfd_mmap_shared_survives_fork
        ),
        (
            "desktop-b::/dev/vtconsole0 shared VT surface + vtinput",
            desktop_b_tests::vtconsole_shared_surface_and_input
        ),
        (
            "desktop-b::SCM_RIGHTS memfd fd passing + shared pages",
            desktop_b_tests::scm_rights_memfd_passing
        ),
        (
            "desktop-b::SCM_RIGHTS after plain write (SHM_OFFER shape)",
            desktop_b_tests::scm_rights_after_plain_write
        ),
        (
            "desktop-b::SCM_RIGHTS truncation, errors, plain-stream regression",
            desktop_b_tests::scm_rights_truncation_and_errors
        ),
        (
            "linux::fcntl record locks, fork and close",
            desktop_b_tests::record_locks
        ),
        (
            "desktop-b::shutdown(2) half-close EOF/EPIPE + errno order",
            desktop_b_tests::shutdown_half_close
        ),
        // MVP S4b: ring-3 отказ без CompatState убивает задачу, ядро выживает.
        (
            "arch::ring-3 #PF kills the task, kernel survives (S4b)",
            ring3_fault_tests::ring3_page_fault_kills_task_not_kernel
        ),
        // Общий путь read(2)/write(2) через ещё не подпёртый ленивый
        (
            "userbuf::lazy anon read/write through demand paging",
            desktop_b_tests::lazy_anon_user_buffers
        ),
        (
            "userbuf::UDP recvfrom/recvmsg, lazy 64 KiB, dual-stack, MSG_TRUNC, FIONREAD and poll",
            desktop_b_tests::lazy_udp_recvfrom
        ),
        (
            "ramfs::page ownership, truncate, limits and unlink",
            desktop_b_tests::ramfs_page_lifetime
        ),
        (
            "userbuf::getdents64 lazy output and cursor on fault",
            desktop_b_tests::lazy_getdents
        ),
        (
            "linux::dirfd, cross-mount rename and three-argument chmod/access",
            desktop_b_tests::relative_file_syscalls
        ),
        (
            "memory::madvise DONTNEED zero refault, COW and permissions",
            desktop_b_tests::madvise_dontneed_zero_refault
        ),
        // Терминальная kernel-сессия (desktop-вариант B) — В КОНЦЕ набора, и это
        (
            "terminal-session::offscreen console + per-task routing",
            terminal_session_tests::offscreen_console_and_routing
        ),
        (
            "terminal-session::spawn / vtinput1 / vtfb1 output / exit / reopen",
            terminal_session_tests::session_spawn_input_output_exit_reopen
        ),
        (
            "terminal-session::nano draws in the session surface and exits on Esc",
            terminal_session_tests::nano_draws_in_session
        ),
        (
            "terminal-session::registry commands route into the window session",
            terminal_session_tests::window_commands_reach_session_shell
        ),
        // Respawn через device-путь (open/ioctl/mmap), как у клиента окна:
        (
            "desktop-b::/dev/vtfb1 respawn after session exit (device path)",
            desktop_b_tests::vtfb1_respawn_after_exit,
        ),
        (
            "terminal-session::pointer input is isolated per slot (/dev/vtmouse1)",
            terminal_session_tests::session_pointer_is_isolated_per_slot
        ),
        (
            "terminal-session::second window is its own session; busy slots are EBUSY",
            terminal_session_tests::second_session_is_isolated_and_slots_are_exclusive
        ),
        // qbug2: текстовая сетка консоли выводится из реального разрешения
        (
            "console::text grid matches the framebuffer resolution",
            console_grid_tests::grid_matches_framebuffer
        ),
        // Выделение мышью — фон-только wash: цветной глиф сохраняет свой fg,
        // разные ANSI-фоны остаются различимыми после подмешивания акцента,
        // протяжка сверху донизу покрывает все строки целиком, а снятие
        // выделения возвращает клетку к её собственным цветам. Host-половина —
        // P75; здесь — связка с живой сеткой и пикселями.
        (
            "console::selection is a background wash, area covers all rows",
            selection_wash_tests::selection_is_a_background_wash
        ),
        // Per-session tty: foreground-группа, TOSTOP, winsize, SIGWINCH,
        (
            "linux-tty::per-session foreground groups + winsize + SIGWINCH",
            linux_tty_tests::per_session_terminals_and_winsize
        ),
        // USB mass storage S1: BOT/SCSI/uevent layouts and the guest-path rule.
        (
            "usb::BOT/SCSI/uevent layouts and /usb root rule",
            usb_storage_prop_tests::pure_layouts
        ),
    ]
}

/// In-QEMU self-test harness entry point.
pub fn run_all() -> (usize, u32, u32, i64) {
    reset_skip_totals();
    let tests = all_tests();
    crate::kprintln!("=== kernel self-test ({} routines) ===", tests.len());
    let mut total_failed = 0u32;
    let frames_before = crate::memory::pmm::free_frames();
    for (name, f) in tests.iter() {
        crate::kprintln!("RUN  {}", name);
        // A failed check inside `f` prints its own `FAIL: file:line: msg` line
        reset_failures();
        f();
        let failed = failed_checks();
        let skipped = skipped_checks();
        total_failed += failed;
        if failed == 0 && skipped == 0 {
            crate::kprintln!("ok   {}", name);
        } else if failed == 0 {
            crate::kprintln!(
                "skip {} ({} check(s) skipped: {})",
                name,
                skipped,
                skip_breakdown()
            );
        } else {
            crate::kprintln!("FAIL {} ({} failed checks)", name, failed);
        }
        crate::kprintln!(
            "[selftest] PMM hygiene: free frames {} -> {}",
            frames_before,
            crate::memory::pmm::free_frames()
        );
    }
    let frames_after = crate::memory::pmm::free_frames();
    let delta = frames_before as i64 - frames_after as i64;
    crate::kprintln!("=== self-test complete ===");
    // Machine-readable verdict: grepping for `ok` is not one, and grepping for
    crate::kprintln!(
        "SELFTEST SUMMARY: {} routines, {} failed checks, {} skipped",
        tests.len(),
        total_failed,
        skipped_total()
    );
    (tests.len(), total_failed, skipped_total(), delta)
}

// ============================================================================
mod shell_prop_tests;

// ============================================================================
// entropy::AT_RANDOM (issue #16) — in-kernel проверка живости/регрессии
mod at_random_tests;

/// `sysinfo(2)` vs `/proc/loadavg`: one kernel, one answer.
mod sysinfo_tests;

// ============================================================================

/// The four text tools share one streaming walk (`shell::texttools::walk`), so
mod texttools_tests;

// ============================================================================
mod ring3_fault_tests;

// ============================================================================
mod usb_storage_prop_tests;

/// In-QEMU regression for the console grid geometry (qbug2).
/// writer the shell actually uses must advertise exactly the grid the screen can
/// hold, and the bottom-right screen pixel must map to the last cell. On the old
mod console_grid_tests;

/// In-QEMU regression: выделение мышью — фон-только wash, а не перекраска глифа.
///
/// Host-свойство P75 доказывает арифметику (смешивание и Area-политику), но не
/// связку с настоящей сеткой и пикселями. Здесь проверяется то, что видит
/// пользователь, на живом framebuffer'е:
///
/// * выделенная цветная клетка сохраняет свой `fg` байт-в-байт (в пикселях есть
///   ровно этот цвет), а фон только подмешивает акцент — две разные ANSI-заливки
///   дают разные washed-фоны, а не один плоский;
/// * протяжка сверху донизу покрывает полную ширину каждой строки, а `select_area`
///   даёт тот же диапазон;
/// * снятие выделения возвращает клетку к её собственным цветам (модель и
///   пиксели совпадают с состоянием до выделения).
///
/// NON-DESTRUCTIVE: рутина рисует во временные клетки, снимает их модель и
/// пиксели до опыта и возвращает и то, и другое в конце. Курсор консоли не
/// двигается, PMM не трогается.
mod selection_wash_tests;

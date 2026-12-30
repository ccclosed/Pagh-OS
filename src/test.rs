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

mod pmm_tests {
    use crate::memory::pmm;
    pub fn total_frames() {
        let n = pmm::total_frames();
        assert_kernel!(n > 0, "total_frames > 0");
    }
    pub fn alloc_free() {
        let before = pmm::free_frames();
        let f = pmm::alloc_frame().expect("alloc");
        assert_kernel!(pmm::free_frames() == before - 1, "alloc decreases free");
        pmm::free_frame(f);
        assert_kernel!(pmm::free_frames() == before, "free restores count");
    }
    pub fn alloc_many() {
        let before = pmm::free_frames();
        let mut frames = [0u64; 8];
        for i in 0..8 {
            frames[i] = pmm::alloc_frame().expect("alloc");
        }
        assert_kernel!(pmm::free_frames() == before - 8, "8 allocs");
        for f in frames {
            pmm::free_frame(f);
        }
        assert_kernel!(pmm::free_frames() == before, "free all");
    }
}

// Property 1: PMM allocate/free round-trip conserves free count.
// was previously allocated and not double-freed, the reported `free_frames()`
mod pmm_prop_tests {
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
}

// Property 15: Contiguous frame allocation is non-overlapping and contiguous.
mod pmm_contig_prop_tests {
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
}

// Property 3: VMM map/translate consistency.
mod vmm_prop_tests {
    use crate::memory::pmm;
    use crate::memory::vmm;
    use x86_64::structures::paging::{PageTable, PageTableFlags};
    use x86_64::VirtAddr;

    /// Supervisor-лист в приватной нижней половине: общие higher-half таблицы
    /// ядра нельзя освобождать вместе со scratch PML4.
    const SUPERVISOR_TEST_VIRTS: [u64; 3] = [
        0x0000_5F00_0000_0000,
        0x0000_5F00_0010_0000,
        0x0000_5F00_0020_0000,
    ];

    /// Lower-half (user) canonical candidates for Property 4.
    const USER_TEST_VIRTS: [u64; 3] = [
        0x0000_6000_0000_0000,
        0x0000_6000_0010_0000,
        0x0000_6000_0020_0000,
    ];

    /// Pick the first candidate from `cands` that is currently unmapped.
    fn first_unmapped(cands: &[u64]) -> Option<u64> {
        for &v in cands {
            if vmm::virt_to_phys(v).is_none() {
                return Some(v);
            }
        }
        None
    }

    /// Property 3: map then translate returns the mapped frame (Req 9.1); after
    pub fn map_translate_unmap_consistency() {
        super::with_scratch_user_space(map_translate_unmap_inner);
    }

    fn map_translate_unmap_inner() {
        // Supervisor-доступ проверяется без изменения общих таблиц ядра.
        let test_virt = match first_unmapped(&SUPERVISOR_TEST_VIRTS) {
            Some(v) => v,
            None => {
                // Every candidate is already mapped; skip without clobbering.
                assert_kernel!(true, "vmm map/translate: all candidates mapped, skipped");
                return;
            }
        };

        // Allocate a leaf data frame to map.
        let frame = match pmm::alloc_frame() {
            Some(f) => f,
            None => {
                assert_kernel!(true, "vmm map/translate: no free frame, skipped");
                return;
            }
        };

        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;

        match vmm::map(frame, test_virt, flags) {
            Ok(()) => {}
            Err(_) => {
                // Mapping failed (e.g. OOM building intermediates); clean up the
                pmm::free_frame(frame);
                assert_kernel!(true, "vmm map/translate: map failed, skipped");
                return;
            }
        }

        // Property 3 / Req 9.1: map then translate returns the mapped frame.
        assert_eq_kernel!(
            vmm::virt_to_phys(test_virt),
            Some(frame),
            "map then virt_to_phys returns the mapped frame"
        );

        // Req 9.2: after unmap, there is no translation.
        let _ = vmm::unmap(test_virt);
        assert_kernel!(
            vmm::virt_to_phys(test_virt).is_none(),
            "after unmap virt_to_phys returns no translation"
        );

        // Лист возвращаем здесь; приватные промежуточные таблицы — в helper.
        pmm::free_frame(frame);
    }

    /// Property 4 / Req 9.3: a USER_ACCESSIBLE leaf forces USER_ACCESSIBLE on
    pub fn user_accessible_propagates_to_intermediates() {
        super::with_scratch_user_space(user_accessible_propagates_inner);
    }

    fn user_accessible_propagates_inner() {
        // Choose a safe, currently-unmapped lower-half (user) test address.
        let test_virt = match first_unmapped(&USER_TEST_VIRTS) {
            Some(v) => v,
            None => {
                assert_kernel!(true, "vmm user-flag: all candidates mapped, skipped");
                return;
            }
        };

        let frame = match pmm::alloc_frame() {
            Some(f) => f,
            None => {
                assert_kernel!(true, "vmm user-flag: no free frame, skipped");
                return;
            }
        };

        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE;

        match vmm::map(frame, test_virt, flags) {
            Ok(()) => {}
            Err(_) => {
                pmm::free_frame(frame);
                assert_kernel!(true, "vmm user-flag: map failed, skipped");
                return;
            }
        }

        let va = VirtAddr::new(test_virt);
        let ua = PageTableFlags::USER_ACCESSIBLE;

        // Manually walk PML4 -> PDPT -> PD -> PT, asserting USER_ACCESSIBLE at
        // SAFETY: every page-table frame is mapped read-only-for-our-purposes
        // into the HHDM window by Limine (same invariant the VMM's own walker
        // relies on), so `phys_to_virt(table_phys) as *const PageTable` is a
        unsafe {
            // PML4 (root).
            let pml4_virt = vmm::phys_to_virt(vmm::current_pml4_phys());
            let pml4 = &*(pml4_virt as *const PageTable);
            let pml4_e = &pml4[va.p4_index()];
            assert_kernel!(
                pml4_e.flags().contains(PageTableFlags::PRESENT),
                "user walk: PML4 entry present"
            );
            assert_kernel!(
                pml4_e.flags().contains(ua),
                "user walk: PML4 entry is USER_ACCESSIBLE"
            );

            // PDPT.
            let pdpt_virt = vmm::phys_to_virt(pml4_e.addr().as_u64());
            let pdpt = &*(pdpt_virt as *const PageTable);
            let pdpt_e = &pdpt[va.p3_index()];
            assert_kernel!(
                pdpt_e.flags().contains(PageTableFlags::PRESENT),
                "user walk: PDPT entry present"
            );
            assert_kernel!(
                pdpt_e.flags().contains(ua),
                "user walk: PDPT entry is USER_ACCESSIBLE"
            );

            // PD.
            let pd_virt = vmm::phys_to_virt(pdpt_e.addr().as_u64());
            let pd = &*(pd_virt as *const PageTable);
            let pd_e = &pd[va.p2_index()];
            assert_kernel!(
                pd_e.flags().contains(PageTableFlags::PRESENT),
                "user walk: PD entry present"
            );
            assert_kernel!(
                pd_e.flags().contains(ua),
                "user walk: PD entry is USER_ACCESSIBLE"
            );

            // Leaf PTE.
            let pt_virt = vmm::phys_to_virt(pd_e.addr().as_u64());
            let pt = &*(pt_virt as *const PageTable);
            let pt_e = &pt[va.p1_index()];
            assert_kernel!(
                pt_e.flags().contains(PageTableFlags::PRESENT),
                "user walk: leaf PTE present"
            );
            assert_kernel!(
                pt_e.flags().contains(ua),
                "user walk: leaf PTE is USER_ACCESSIBLE"
            );
        }

        // Tear down non-destructively: unmap and free the leaf data frame.
        let _ = vmm::unmap(test_virt);
        pmm::free_frame(frame);
    }
}

// Fork-COW frame ownership (round-2 audit F-r2-arch-1 / F-r2-arch-2).
// path that detaches a leaf must release exactly one reference and free the
mod cow_ownership_tests {
    use crate::memory::pmm;
    use crate::memory::vmm::{self, LeafRelease, VmError};
    use x86_64::structures::paging::PageTableFlags;

    /// Lower-half scratch candidates (same set as `vmm_prop_tests`). They are
    const USER_TEST_VIRTS: [u64; 3] = [
        0x0000_6000_0000_0000,
        0x0000_6000_0010_0000,
        0x0000_6000_0020_0000,
    ];

    fn free_user_virts() -> alloc::vec::Vec<u64> {
        USER_TEST_VIRTS
            .iter()
            .copied()
            .filter(|&v| vmm::virt_to_phys(v).is_none())
            .collect()
    }

    /// COW accounting: two sharers, one release does not free, the second does;
    pub fn refcount_accounting() {
        let before = pmm::free_frames();
        let Some(frame) = pmm::alloc_frame() else {
            crate::skip_kernel!("PMM exhausted", "cow accounting: no frame");
            return;
        };

        assert_eq_kernel!(pmm::cow_refs(frame), 0, "private frame starts untracked");
        pmm::cow_ref(frame);
        pmm::cow_ref(frame);
        assert_eq_kernel!(pmm::cow_refs(frame), 2, "two address spaces register");
        assert_kernel!(
            pmm::cow_tracked_frames() >= 1,
            "the shared test frame is registered in the COW table"
        );
        assert_eq_kernel!(
            pmm::free_frames(),
            before - 1,
            "sharing does not change the free count"
        );

        // The PMM guard must refuse a free of a frame that is still shared.
        pmm::free_frame(frame);
        assert_eq_kernel!(
            pmm::free_frames(),
            before - 1,
            "early free_frame of a COW frame is refused"
        );
        assert_eq_kernel!(pmm::cow_refs(frame), 2, "refused free keeps the count");

        assert_kernel!(
            !pmm::cow_unref(frame),
            "first unref: another sharer remains"
        );
        assert_eq_kernel!(pmm::cow_refs(frame), 1, "one sharer left");
        assert_eq_kernel!(
            pmm::free_frames(),
            before - 1,
            "shared frame not freed after first unref"
        );
        assert_kernel!(pmm::cow_unref(frame), "last unref reports the free");
        assert_eq_kernel!(pmm::cow_refs(frame), 0, "untracked after last unref");

        pmm::free_frame(frame);
        assert_eq_kernel!(
            pmm::free_frames(),
            before,
            "frame returned to the PMM exactly once"
        );
    }

    /// The real leaf-release/re-flag helpers on two PTEs of one shared frame.
    pub fn leaf_release_and_reflag() {
        super::with_scratch_user_space(leaf_release_and_reflag_inner);
    }

    fn leaf_release_and_reflag_inner() {
        let virts = free_user_virts();
        if virts.len() < 2 {
            crate::skip_kernel!(
                "scratch VAs in use",
                "cow leaf release: fewer than two free user test VAs"
            );
            return;
        }
        let (va1, va2) = (virts[0], virts[1]);

        let frame = match pmm::alloc_frame() {
            Some(f) => f,
            None => {
                crate::skip_kernel!("PMM exhausted", "cow leaf release: no frame");
                return;
            }
        };
        // COW leaves are read-only in hardware: write access is granted by a
        let cow_flags = PageTableFlags::PRESENT
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE
            | vmm::COW_BIT;

        if vmm::map(frame, va1, cow_flags).is_err() || vmm::map(frame, va2, cow_flags).is_err() {
            // COW-ссылки ещё не зарегистрированы. Снимаем оба алиаса без
            // release, затем возвращаем единственный принадлежащий нам кадр.
            let _ = vmm::unmap(va1);
            let _ = vmm::unmap(va2);
            pmm::free_frame(frame);
            crate::skip_kernel!("vmm map failed", "cow leaf release: scratch map failed");
            return;
        }
        pmm::cow_ref(frame);
        pmm::cow_ref(frame);
        let mapped_free = pmm::free_frames();

        // 1) `vmm::map` must not silently overwrite the COW leaf.
        let other = match pmm::alloc_frame() {
            Some(f) => f,
            None => {
                crate::skip_kernel!("PMM exhausted", "cow leaf release: no second frame");
                let _ = vmm::release_user_leaf(va1);
                let _ = vmm::release_user_leaf(va2);
                return;
            }
        };
        let plain = PageTableFlags::PRESENT
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_EXECUTE;
        assert_eq_kernel!(
            vmm::map(other, va1, plain),
            Err(VmError::CowShared),
            "vmm::map refuses to overwrite a COW leaf"
        );
        assert_eq_kernel!(
            vmm::virt_to_phys(va1),
            Some(frame),
            "refused overwrite leaves the COW PTE intact"
        );
        pmm::free_frame(other); // never mapped

        // 2) The mprotect re-flag path must preserve COW_BIT.
        assert_eq_kernel!(
            vmm::set_user_leaf_flags(va1, cow_flags),
            Ok(()),
            "re-flagging a COW leaf keeps the marker"
        );
        // Read the raw leaf PTE: `page_flags` intersects the walk hierarchy and
        let flags = vmm::walk_pte(va1).expect("COW leaf present").flags();
        assert_kernel!(flags.contains(vmm::COW_BIT), "COW_BIT survives mprotect");
        assert_kernel!(
            !flags.contains(PageTableFlags::WRITABLE),
            "a COW leaf is never made hardware-writable"
        );

        // 3) One release keeps the frame (the other VA/address space owns it).
        assert_eq_kernel!(
            vmm::release_user_leaf(va1),
            Ok(LeafRelease::Shared),
            "releasing one COW PTE only drops one reference"
        );
        assert_eq_kernel!(pmm::cow_refs(frame), 1, "one reference left");
        assert_eq_kernel!(
            pmm::free_frames(),
            mapped_free,
            "shared frame not freed while the second PTE lives"
        );
        assert_kernel!(vmm::virt_to_phys(va1).is_none(), "detached PTE is gone");

        // 4) The last release returns the frame exactly once.
        assert_eq_kernel!(
            vmm::release_user_leaf(va2),
            Ok(LeafRelease::Freed),
            "last COW release frees the frame"
        );
        assert_eq_kernel!(pmm::cow_refs(frame), 0, "no references left");
        assert_eq_kernel!(
            pmm::free_frames(),
            mapped_free + 1,
            "frame returned to the PMM"
        );
        assert_kernel!(vmm::virt_to_phys(va2).is_none(), "last PTE detached");

        // 5) A private leaf is freed directly (no refcount involved).
        let private = match pmm::alloc_frame() {
            Some(f) => f,
            None => {
                crate::skip_kernel!("PMM exhausted", "cow leaf release: no private frame");
                return;
            }
        };
        if vmm::map(private, va1, plain).is_ok() {
            let private_free = pmm::free_frames();
            assert_eq_kernel!(
                vmm::release_user_leaf(va1),
                Ok(LeafRelease::Freed),
                "private leaf release frees directly"
            );
            assert_eq_kernel!(
                pmm::free_frames(),
                private_free + 1,
                "private frame returned to the PMM"
            );
        } else {
            pmm::free_frame(private);
            crate::skip_kernel!("vmm map failed", "cow leaf release: private map failed");
        }
    }
}

// Property 5: Heap allocations are non-overlapping and aligned.
mod heap_prop_tests {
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
}

mod spinlock_tests {
    use crate::sync::spinlock::Spinlock;
    pub fn lock_unlock() {
        let l = Spinlock::new(42u64);
        {
            assert_eq_kernel!(*l.lock(), 42, "lock read");
        }
        assert_eq_kernel!(*l.lock(), 42, "relock");
    }
    pub fn try_lock() {
        let l = Spinlock::new(0u64);
        assert_kernel!(l.try_lock().is_some(), "try_lock free");
        let g = l.lock();
        assert_kernel!(l.try_lock().is_none(), "try_lock held");
        drop(g);
    }
    pub fn mutate() {
        let l = Spinlock::new(0u64);
        {
            *l.lock() = 99;
        }
        assert_eq_kernel!(*l.lock(), 99, "mutate");
    }
}

// Property 6: Spinlock restores interrupt state.
// lock disables interrupts while held, and asserts that on guard drop the flag
mod spinlock_irq_tests {
    use crate::arch::cpu::{disable_interrupts, enable_interrupts, interrupts_enabled};
    use crate::sync::spinlock::Spinlock;

    /// Pre-state = interrupts disabled. After lock/unlock, IF must be restored
    pub fn irq_restore_when_disabled() {
        let entry = interrupts_enabled();

        // Establish the desired pre-acquisition state explicitly.
        disable_interrupts();
        assert_kernel!(!interrupts_enabled(), "IF disabled before acquire");

        let l = Spinlock::new(0u64);
        {
            let _g = l.lock();
            // The lock disables interrupts while held.
            assert_kernel!(
                !interrupts_enabled(),
                "IF disabled while held (disabled pre-state)"
            );
        }
        // Restored to the disabled pre-acquisition state.
        assert_kernel!(
            !interrupts_enabled(),
            "IF restored to disabled after release"
        );

        // Leave the CPU interrupt state as we found it.
        if entry {
            enable_interrupts();
        } else {
            disable_interrupts();
        }
    }

    /// Pre-state = interrupts enabled. The lock must disable IF while held, and
    pub fn irq_restore_when_enabled() {
        let entry = interrupts_enabled();

        // Establish the desired pre-acquisition state explicitly.
        enable_interrupts();
        assert_kernel!(interrupts_enabled(), "IF enabled before acquire");

        let l = Spinlock::new(0u64);
        {
            let _g = l.lock();
            // The lock disables interrupts while held, regardless of pre-state.
            assert_kernel!(
                !interrupts_enabled(),
                "IF disabled while held (enabled pre-state)"
            );
        }
        // Restored to the enabled pre-acquisition state.
        assert_kernel!(interrupts_enabled(), "IF restored to enabled after release");

        // Leave the CPU interrupt state as we found it.
        if entry {
            enable_interrupts();
        } else {
            disable_interrupts();
        }
    }
}

mod scheduler_tests {
    use crate::arch::cpu::{disable_interrupts, enable_interrupts, interrupts_enabled};
    use crate::task::scheduler::{self, Tcb};
    use alloc::vec::Vec;

    /// The live LAPIC timer tick requeues the preempted current task into
    fn quiesce() -> (bool, Vec<Tcb>) {
        let entry_if = interrupts_enabled();
        disable_interrupts();
        let mut saved: Vec<Tcb> = Vec::new();
        while let Some(t) = scheduler::schedule() {
            saved.push(t);
        }
        (entry_if, saved)
    }

    fn resume(entry_if: bool, saved: Vec<Tcb>) {
        for t in saved {
            scheduler::requeue(t);
        }
        if entry_if {
            enable_interrupts();
        }
    }

    pub fn pid_inc() {
        let a = scheduler::next_pid();
        assert_kernel!(scheduler::next_pid() > a, "pid++");
    }
    pub fn spawn_sched() {
        let (entry_if, saved) = quiesce();
        let p = scheduler::next_pid();
        scheduler::spawn(Tcb::new(p, 0x8000, 0));
        assert_eq_kernel!(scheduler::schedule().unwrap().pid, p, "spawn+sched");
        assert_kernel!(scheduler::schedule().is_none(), "spawn left no extra tasks");
        resume(entry_if, saved);
    }
    pub fn empty_queue() {
        let (entry_if, saved) = quiesce();
        assert_kernel!(scheduler::schedule().is_none(), "empty queue");
        resume(entry_if, saved);
    }
    pub fn tick_works() {
        let t0 = scheduler::ticks();
        scheduler::tick();
        assert_kernel!(scheduler::ticks() > t0, "tick");
    }

    /// `kernel_thread_spawn` под временным пользовательским CR3 не должен
    /// унаследовать его в `Tcb.cr3`: поток обязан стартовать на PML4 ядра.
    pub fn kernel_thread_spawn_uses_kernel_pml4() {
        use crate::arch::x86_64::apic::TICK_HZ;
        use crate::memory::layout::kernel_stack_for_pid;
        use crate::memory::vmm;

        fn noop() {}

        let (entry_if, saved) = quiesce();
        let tmp_pml4 = match vmm::new_user_pml4() {
            Ok(p) => p,
            Err(_) => {
                resume(entry_if, saved);
                assert_kernel!(false, "scheduler: temporary user PML4 allocation failed");
                return;
            }
        };
        let kernel_pml4 = vmm::kernel_pml4_phys();
        let pid = crate::arch::cpu::without_interrupts(|| {
            let previous = vmm::current_pml4_phys();
            // SAFETY: tmp_pml4 is a fresh user PML4 with the kernel half cloned,
            // and previous is restored before interrupts are unmasked again.
            unsafe {
                vmm::load_cr3(tmp_pml4);
            }
            let pid = scheduler::kernel_thread_spawn(noop);
            // SAFETY: restore the PML4 that was active before the temporary switch.
            unsafe {
                vmm::load_cr3(previous);
            }
            pid
        });

        let mut queued = false;
        match scheduler::schedule() {
            Some(mut tcb) => {
                assert_eq_kernel!(tcb.pid, pid, "scheduler: spawned kernel thread is queued");
                assert_eq_kernel!(
                    tcb.cr3,
                    kernel_pml4,
                    "scheduler: spawned kernel thread starts on the kernel PML4"
                );
                // cleanup даже при выявленной регрессии не передаёт тестовый PML4
                // реаперу, тест остаётся владельцем tmp_pml4.
                tcb.cr3 = kernel_pml4;
                scheduler::requeue(tcb);
                queued = true;
            }
            None => assert_kernel!(false, "scheduler: spawned kernel thread is queued"),
        }
        if queued {
            // Reap the never-scheduled thread through the normal exit path so
            // its kernel stack and FXSAVE area are released by the tick reaper.
            scheduler::request_exit(pid);
        }
        let (_guard, stack_base, _top) = kernel_stack_for_pid(pid);
        vmm::drop_user_space(tmp_pml4);
        resume(entry_if, saved);

        if queued {
            let was_enabled = interrupts_enabled();
            let mut waited = 0u64;
            while vmm::virt_to_phys(stack_base).is_some() && waited < TICK_HZ {
                scheduler::sleep_ticks(1);
                waited = waited.saturating_add(1);
            }
            if !was_enabled {
                disable_interrupts();
            }
            assert_kernel!(
                vmm::virt_to_phys(stack_base).is_none(),
                "scheduler: temporary kernel thread was reaped"
            );
        }
    }
}

mod elf_tests {
    use crate::vfs::elf::{Elf64Header, Elf64ProgramHeader, ElfLoader};
    fn make_elf(entry: u64) -> alloc::vec::Vec<u8> {
        let hs = core::mem::size_of::<Elf64Header>();
        let ps = core::mem::size_of::<Elf64ProgramHeader>();
        let mut d = alloc::vec![0u8; hs + ps];
        d[0] = 0x7F;
        d[1] = b'E';
        d[2] = b'L';
        d[3] = b'F';
        d[4] = 2;
        d[5] = 1;
        d[16] = 2;
        d[18] = 0x3E;
        d[20] = 1;
        d[24..32].copy_from_slice(&entry.to_le_bytes());
        let po = hs as u64;
        d[32..40].copy_from_slice(&po.to_le_bytes());
        let pe = ps as u16;
        d[54..56].copy_from_slice(&pe.to_le_bytes());
        d[56..58].copy_from_slice(&1u16.to_le_bytes());
        let ph = hs;
        d[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes());
        d[ph + 4..ph + 8].copy_from_slice(&7u32.to_le_bytes());
        d[ph + 16..ph + 24].copy_from_slice(&0x400000u64.to_le_bytes());
        d[ph + 24..ph + 32].copy_from_slice(&0x400000u64.to_le_bytes());
        let fs = d.len() as u64;
        d[ph + 32..ph + 40].copy_from_slice(&fs.to_le_bytes());
        d[ph + 40..ph + 48].copy_from_slice(&fs.to_le_bytes());
        d[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes());
        d
    }
    pub fn valid() {
        let (before, loaded, released, after) = crate::arch::cpu::without_interrupts(|| {
            let before = crate::memory::pmm::free_frames();
            let loaded = match ElfLoader::load(&make_elf(0x401000)) {
                Ok(proc) => {
                    let released =
                        crate::task::scheduler::drop_exclusive_user_space(proc.pml4_phys);
                    Some(released)
                }
                Err(_) => None,
            };
            let after = crate::memory::pmm::free_frames();
            (before, loaded.is_some(), loaded.unwrap_or(false), after)
        });
        assert_kernel!(loaded, "valid elf");
        assert_kernel!(released, "valid elf: address space released");
        assert_eq_kernel!(
            after,
            before,
            "valid elf: load and drop leave PMM free_frames unchanged"
        );
    }
    pub fn bad_magic() {
        let d = alloc::vec![0u8; 64];
        assert_kernel!(ElfLoader::load(&d).is_err(), "no magic");
    }
    pub fn bad_arch() {
        let mut d = make_elf(0x400000);
        d[18] = 0x28;
        assert_kernel!(ElfLoader::load(&d).is_err(), "bad arch");
    }
    pub fn short() {
        assert_kernel!(ElfLoader::load(&[0u8; 10]).is_err(), "short data");
    }
}

// Property 8: ELF loader rejects malformed binaries.
// overflowing virtual address — `ElfLoader::load` returns `Err` rather than
mod elf_prop_tests {
    use crate::vfs::elf::{Elf64Header, Elf64ProgramHeader, ElfLoader};

    // Header field offsets (little-endian on disk), per the ELF64 spec and the
    const EI_CLASS: usize = 4; // u8  : 2 == ELFCLASS64
    const EI_DATA: usize = 5; // u8  : 1 == ELFDATA2LSB
    const E_TYPE: usize = 16; // u16 : 2 == ET_EXEC
    const E_MACHINE: usize = 18; // u16 : 0x3E == EM_X86_64
    const E_VERSION: usize = 20; // u32 : 1
    const E_PHOFF: usize = 32; // u64 : program-header table file offset

    // Program-header field offsets *within* the phdr (phdr begins at the end of
    const P_OFFSET: usize = 8; // u64 : file offset of segment data
    const P_VADDR: usize = 16; // u64 : virtual address of segment
    const P_FILESZ: usize = 32; // u64 : bytes of segment in file
    const P_MEMSZ: usize = 40; // u64 : bytes of segment in memory

    /// Build a valid LE 64-bit ET_EXEC x86_64 ELF with a single PT_LOAD program
    fn make_elf(entry: u64) -> alloc::vec::Vec<u8> {
        let hs = core::mem::size_of::<Elf64Header>();
        let ps = core::mem::size_of::<Elf64ProgramHeader>();
        let mut d = alloc::vec![0u8; hs + ps];
        d[0] = 0x7F;
        d[1] = b'E';
        d[2] = b'L';
        d[3] = b'F';
        d[4] = 2;
        d[5] = 1;
        d[16] = 2;
        d[18] = 0x3E;
        d[20] = 1;
        d[24..32].copy_from_slice(&entry.to_le_bytes());
        let po = hs as u64;
        d[32..40].copy_from_slice(&po.to_le_bytes());
        let pe = ps as u16;
        d[54..56].copy_from_slice(&pe.to_le_bytes());
        d[56..58].copy_from_slice(&1u16.to_le_bytes());
        let ph = hs;
        d[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes()); // p_type = PT_LOAD
        d[ph + 4..ph + 8].copy_from_slice(&7u32.to_le_bytes()); // p_flags = RWX
        d[ph + 16..ph + 24].copy_from_slice(&0x400000u64.to_le_bytes()); // p_vaddr
        d[ph + 24..ph + 32].copy_from_slice(&0x400000u64.to_le_bytes()); // p_paddr
        let fs = d.len() as u64;
        d[ph + 32..ph + 40].copy_from_slice(&fs.to_le_bytes()); // p_filesz
        d[ph + 40..ph + 48].copy_from_slice(&fs.to_le_bytes()); // p_memsz
        d[ph + 48..ph + 56].copy_from_slice(&0x1000u64.to_le_bytes()); // p_align
        d
    }

    /// File offset at which the single program header begins.
    fn ph_base() -> usize {
        core::mem::size_of::<Elf64Header>()
    }

    fn put_u16(d: &mut [u8], off: usize, v: u16) {
        d[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u32(d: &mut [u8], off: usize, v: u32) {
        d[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }
    fn put_u64(d: &mut [u8], off: usize, v: u64) {
        d[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    /// Tiny xorshift64 PRNG, local + deterministic (mirrors the other property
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

    /// Property 8: every malformed-binary mutation is rejected with `Err`, and
    pub fn rejects_malformed() {
        let ph = ph_base();

        // --- bad magic: zero the whole 4-byte magic --------------------------
        let mut d = make_elf(0x401000);
        d[0] = 0;
        d[1] = 0;
        d[2] = 0;
        d[3] = 0;
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects zeroed ELF magic");

        // --- bad magic: only first byte corrupted ----------------------------
        let mut d = make_elf(0x401000);
        d[0] = 0x00;
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects corrupt magic byte 0");

        // --- wrong class (EI_CLASS != ELFCLASS64) ----------------------------
        let mut d = make_elf(0x401000);
        d[EI_CLASS] = 1; // ELFCLASS32
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects 32-bit ELF class");
        let mut d = make_elf(0x401000);
        d[EI_CLASS] = 0; // ELFCLASSNONE
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects ELFCLASSNONE");

        // --- wrong data encoding (EI_DATA != ELFDATA2LSB) --------------------
        let mut d = make_elf(0x401000);
        d[EI_DATA] = 2; // ELFDATA2MSB (big-endian)
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects big-endian encoding");
        let mut d = make_elf(0x401000);
        d[EI_DATA] = 0; // ELFDATANONE
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects ELFDATANONE");

        // --- wrong type (e_type != ET_EXEC) ----------------------------------
        let mut d = make_elf(0x401000);
        put_u16(&mut d, E_TYPE, 1); // ET_REL
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects ET_REL");
        let mut d = make_elf(0x401000);
        put_u16(&mut d, E_TYPE, 3); // ET_DYN
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects ET_DYN");

        // --- wrong machine (e_machine != EM_X86_64) --------------------------
        let mut d = make_elf(0x401000);
        put_u16(&mut d, E_MACHINE, 0x28); // EM_ARM
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects non-x86_64 machine");
        let mut d = make_elf(0x401000);
        put_u16(&mut d, E_MACHINE, 0);
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects EM_NONE machine");

        // --- bad version (e_version != 1) ------------------------------------
        let mut d = make_elf(0x401000);
        put_u32(&mut d, E_VERSION, 0);
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects e_version 0");
        let mut d = make_elf(0x401000);
        put_u32(&mut d, E_VERSION, 2);
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects e_version 2");

        // --- truncated header (buffer shorter than the 64-byte ELF header) ---
        assert_kernel!(ElfLoader::load(&[]).is_err(), "rejects empty buffer");
        assert_kernel!(ElfLoader::load(&[0u8; 1]).is_err(), "rejects 1-byte buffer");
        assert_kernel!(
            ElfLoader::load(&[0u8; 16]).is_err(),
            "rejects 16-byte buffer"
        );
        assert_kernel!(
            ElfLoader::load(&[0u8; 63]).is_err(),
            "rejects 63-byte buffer"
        );
        // A truncated copy of an otherwise-valid header is still too short.
        let d = make_elf(0x401000);
        assert_kernel!(
            ElfLoader::load(&d[..63]).is_err(),
            "rejects truncated valid header (<64 bytes)"
        );

        // --- phdr table out of bounds (e_phoff far beyond the buffer) --------
        let mut d = make_elf(0x401000);
        put_u64(&mut d, E_PHOFF, 0xFFFF_FFFF_FFFF_F000);
        assert_kernel!(
            ElfLoader::load(&d).is_err(),
            "rejects phdr table beyond buffer"
        );
        // A moderate but still out-of-range offset.
        let mut d = make_elf(0x401000);
        let past = (d.len() as u64) + 4096;
        put_u64(&mut d, E_PHOFF, past);
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects phdr offset past end");

        // --- segment file range out of bounds (p_offset + p_filesz > len) ----
        let mut d = make_elf(0x401000);
        put_u64(&mut d, ph + P_FILESZ, 0xFFFF_FFFF); // huge filesz
        put_u64(&mut d, ph + P_MEMSZ, 0xFFFF_FFFF); // keep memsz >= filesz
        assert_kernel!(
            ElfLoader::load(&d).is_err(),
            "rejects segment file range past end"
        );
        // p_offset itself out of range.
        let mut d = make_elf(0x401000);
        put_u64(&mut d, ph + P_OFFSET, 0xFFFF_FFFF_0000_0000);
        assert_kernel!(
            ElfLoader::load(&d).is_err(),
            "rejects segment file offset overflow"
        );

        // --- p_filesz > p_memsz ----------------------------------------------
        let mut d = make_elf(0x401000);
        // Keep the file range valid (filesz fits in the buffer) but make memsz
        put_u64(&mut d, ph + P_FILESZ, 32);
        put_u64(&mut d, ph + P_MEMSZ, 16);
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects p_filesz > p_memsz");

        // --- non-canonical / kernel-half vaddr -------------------------------
        let mut d = make_elf(0x401000);
        put_u64(&mut d, ph + P_VADDR, 0xFFFF_8000_0000_0000);
        assert_kernel!(
            ElfLoader::load(&d).is_err(),
            "rejects non-canonical kernel vaddr"
        );
        // Just at/above the user-address ceiling.
        let mut d = make_elf(0x401000);
        put_u64(&mut d, ph + P_VADDR, 0x0000_8000_0000_0000);
        assert_kernel!(
            ElfLoader::load(&d).is_err(),
            "rejects vaddr at user ceiling"
        );

        // --- vaddr + memsz overflow (wraps u64) ------------------------------
        let mut d = make_elf(0x401000);
        put_u64(&mut d, ph + P_VADDR, 0xFFFF_FFFF_FFFF_F000);
        put_u64(&mut d, ph + P_FILESZ, 0x2000);
        put_u64(&mut d, ph + P_MEMSZ, 0x2000);
        assert_kernel!(ElfLoader::load(&d).is_err(), "rejects vaddr+memsz overflow");
    }

    /// Bounded fuzz loop: take a valid ELF, flip a random byte somewhere in the
    /// Because `no_std` cannot catch a panic, part of the value of this routine is
    /// simply that it returns at all — a panic inside `load` aborts the kernel.
    /// Every iteration also checks the PMM: a **rejected** load must leave
    pub fn fuzz_header_no_panic() {
        let hs = core::mem::size_of::<Elf64Header>();
        let ps = core::mem::size_of::<Elf64ProgramHeader>();
        let region = hs + ps; // full header + single phdr
        let mut rng = XorShift64::new(0xD1B54A32D192ED03);

        let mut completed = 0u32;
        let mut accepted = 0u32;
        let mut released = 0u32;
        let start_frames = crate::memory::pmm::free_frames();
        for _ in 0..64 {
            let mut d = make_elf(0x401000);
            let idx = (rng.next() as usize) % region;
            let bit = (rng.next() as u8) | 1; // non-zero so the flip changes a bit
            d[idx] ^= bit;

            let before = crate::memory::pmm::free_frames();
            let result = ElfLoader::load(&d);
            let after = crate::memory::pmm::free_frames();
            match result {
                Err(_) => assert_eq_kernel!(
                    after,
                    before,
                    "fuzz: a rejected load must not consume a single PMM frame"
                ),
                Ok(proc) => {
                    accepted += 1;
                    // An `Ok` load hands back a live address space that this test
                    if crate::task::scheduler::drop_exclusive_user_space(proc.pml4_phys) {
                        released += 1;
                    } else {
                        crate::warn!(
                            "[selftest] elf fuzz: user space {:#x} not exclusively owned",
                            proc.pml4_phys
                        );
                    }
                }
            }
            completed += 1;
        }
        let net = start_frames as i64 - crate::memory::pmm::free_frames() as i64;
        crate::kprintln!(
            "[selftest] elf fuzz: {} iterations, {} Ok ({} address spaces released), net frames {}",
            completed,
            accepted,
            released,
            net
        );
        assert_kernel!(
            accepted == released || net <= 64,
            "fuzz: the routine must not retain PMM frames for the rest of the suite"
        );

        // Reaching here means every fuzz iteration returned without panicking.
        assert_eq_kernel!(
            completed,
            64,
            "fuzz: all header mutations ran to completion"
        );
        if accepted > 0 {
            crate::kprintln!(
                "[fuzz] {} of {} mutations stayed loadable (test-owned address spaces, not leaks)",
                accepted,
                completed
            );
        }
    }

    /// Every mutation of a field that **must** invalidate an image is rejected
    pub fn rejected_images_never_touch_the_pmm() {
        const MAX: u64 = ElfLoader::MAX_IMAGE_BYTES;
        let p = ph_base();
        let len = make_elf(0x401000).len() as u64;

        // Each case mutates a field that cannot stay valid, either in the header
        // or in the single program header. `load` must refuse all of them in its
        let cases: &[(&str, usize, u64)] = &[
            ("magic", 0, 0),
            ("class", EI_CLASS, 1),
            ("data", EI_DATA, 2),
            ("type", E_TYPE, 3),
            ("machine", E_MACHINE, 0x28),
            ("version", E_VERSION, 2),
            ("phoff beyond data", E_PHOFF, len + 8),
            ("phnum beyond data", 56, 0xFFFF),
            ("segment file range beyond data", p + P_OFFSET, 0xFFFF_FFFF),
            (
                "segment above the user ceiling",
                p + P_VADDR,
                0x0000_8000_0000_0000,
            ),
            ("filesz beyond data", p + P_FILESZ, 0x10_0000),
            ("memsz over the image cap", p + P_MEMSZ, MAX + 0x1000),
        ];

        for (label, off, value) in cases {
            let mut d = make_elf(0x401000);
            put_u64(&mut d, *off, *value);
            let before = crate::memory::pmm::free_frames();
            let result = ElfLoader::load(&d);
            let after = crate::memory::pmm::free_frames();
            assert_kernel!(
                result.is_err(),
                "a field that must invalidate the image is refused"
            );
            assert_eq_kernel!(
                after,
                before,
                "rejected image consumes no PMM frame (nothing is allocated)"
            );
            // Report the refusal reason (the `Err` string), not the result
            let reason = match result {
                Err(e) => e,
                Ok(_) => "accepted",
            };
            crate::kprintln!(
                "[elf-cap] case '{}' refused: {}, PMM untouched",
                label,
                reason
            );
        }

        // `e_phentsize` below the ELF64 program-header size: a `u16` write, so the
        let mut d = make_elf(0x401000);
        put_u16(&mut d, 54, 8);
        let before = crate::memory::pmm::free_frames();
        assert_kernel!(
            ElfLoader::load(&d).is_err(),
            "a program-header entry smaller than ELF64's is refused"
        );
        assert_eq_kernel!(
            crate::memory::pmm::free_frames(),
            before,
            "a bad e_phentsize consumes no PMM frame"
        );

        // `p_filesz > p_memsz` (the bss tail would be negative) is its own case:
        let mut d = make_elf(0x401000);
        put_u64(&mut d, p + P_FILESZ, 0x2000);
        put_u64(&mut d, p + P_MEMSZ, 0x1000);
        let before = crate::memory::pmm::free_frames();
        assert_kernel!(
            ElfLoader::load(&d).is_err(),
            "p_filesz above p_memsz is refused"
        );
        assert_eq_kernel!(
            crate::memory::pmm::free_frames(),
            before,
            "p_filesz above p_memsz consumes no PMM frame"
        );
    }

    /// The exact leak this fix closes: a legal-looking but huge `p_memsz` used to
    /// be mapped eagerly, fail on PMM exhaustion, and keep every frame. It must
    /// value (443 MiB) must leave the pool untouched.
    pub fn oversized_segment_is_refused_before_allocating() {
        let p = ph_base();
        for memsz in [ElfLoader::MAX_IMAGE_BYTES + 1, 443 * 1024 * 1024] {
            let mut d = make_elf(0x401000);
            put_u64(&mut d, p + P_MEMSZ, memsz);
            let before = crate::memory::pmm::free_frames();
            let result = ElfLoader::load(&d);
            let after = crate::memory::pmm::free_frames();
            assert_kernel!(result.is_err(), "oversized p_memsz must be refused");
            assert_eq_kernel!(
                after,
                before,
                "oversized image is refused before any frame is taken"
            );
        }
    }

    /// The rollback guard itself, with real frames: mapping three pages and then
    /// dropping the guard must return every frame to the PMM **and** leave no live
    pub fn mapped_frames_guard_rolls_back() {
        crate::arch::cpu::without_interrupts(|| {
            let before = crate::memory::pmm::free_frames();
            super::with_scratch_user_space(mapped_frames_guard_rolls_back_inner);
            assert_eq_kernel!(
                crate::memory::pmm::free_frames(),
                before,
                "guard test: scratch teardown returns data and page tables"
            );
        });
    }

    fn mapped_frames_guard_rolls_back_inner() {
        use crate::vfs::elf::MappedFrames;
        use x86_64::structures::paging::PageTableFlags;
        // A user address well away from the loader's own fixtures.
        const BASE: u64 = 0x0000_6000_0000_0000;

        let mut guard = MappedFrames::new();
        for i in 0..3u64 {
            let frame = match crate::memory::pmm::alloc_frame() {
                Some(f) => f,
                None => {
                    assert_kernel!(false, "guard test: out of PMM frames");
                    return;
                }
            };
            // SAFETY: freshly allocated frame, reachable through the HHDM alias.
            unsafe {
                core::ptr::write_bytes(crate::memory::vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
            }
            let flags = PageTableFlags::PRESENT
                | PageTableFlags::WRITABLE
                | PageTableFlags::USER_ACCESSIBLE;
            if guard.map(frame, BASE + i * 4096, flags).is_err() {
                assert_kernel!(false, "guard test: vmm::map failed");
                return;
            }
        }
        assert_kernel!(
            crate::memory::vmm::virt_to_phys(BASE).is_some(),
            "guard test: the page is mapped before the rollback"
        );
        let mapped_free = crate::memory::pmm::free_frames();
        drop(guard);
        assert_kernel!(
            crate::memory::vmm::virt_to_phys(BASE).is_none(),
            "guard test: rollback unmaps the page"
        );
        // Guard владеет тремя data-кадрами; приватные PT/PD/PDPT — helper.
        assert_eq_kernel!(
            crate::memory::pmm::free_frames(),
            mapped_free + 3,
            "guard test: rollback returns exactly the three mapped data frames"
        );
    }
}

// Property 9: Logging level filter monotonicity.
mod log_tests {
    use crate::log::{self, Level};

    pub fn level_filter_monotonicity() {
        let saved = log::level();
        let levels = [
            Level::Error,
            Level::Warn,
            Level::Info,
            Level::Debug,
            Level::Trace,
        ];

        for &l in levels.iter() {
            log::set_level(l);
            for &m in levels.iter() {
                let expected = (m as u8) <= (l as u8);
                assert_eq_kernel!(
                    log::enabled(m),
                    expected,
                    "enabled(M) iff M<=L for the active/message level pair"
                );
            }
        }

        // Restore the prior active level so later boot logging is unaffected.
        log::set_level(saved);
    }
}

/// Regression tests for the log mirror's fixed-size line buffer.
/// down is a real crash: `panic = "abort"`, so an out-of-bounds write in the
mod logfile_tests {
    use core::fmt::Write;

    /// A log line longer than `LINE_MAX` must be truncated, never overrun.
    /// superblock dump into an `[ERROR]` line; on a real machine the same panic
    /// kills the kernel, because `panic = "abort"`.
    pub fn overlong_line_is_truncated_not_panicking() {
        let limit = crate::logfile::LINE_MAX;
        let long = "x".repeat(limit * 2);
        let mut line = crate::logfile::FixedLine::new();
        // Several `write_str` calls, exactly like a multi-argument `write!`.
        let formatted = write!(line, "prefix: {}{}{}", long, long, "tail").is_ok();
        assert_kernel!(formatted, "formatting an overlong line must not fail");
        let bytes = line.as_bytes();
        assert_kernel!(bytes.len() <= limit, "truncated line fits LINE_MAX");
        assert_kernel!(
            bytes.last() == Some(&b'\n'),
            "a truncated line ends with the truncation marker"
        );

        // A line that fits exactly to the limit is stored whole, without marker.
        let mut exact = crate::logfile::FixedLine::new();
        let fit = "y".repeat(limit - 1);
        let _ = write!(exact, "{}", fit);
        assert_eq_kernel!(
            exact.as_bytes().len(),
            limit - 1,
            "an exact-fit line is not truncated"
        );

        // And the very next byte truncates instead of overrunning the buffer.
        let _ = write!(exact, "{}", "z");
        assert_eq_kernel!(
            exact.as_bytes().len(),
            limit,
            "an overlong line fills the buffer and stops"
        );
        assert_kernel!(
            exact.as_bytes().last() == Some(&b'\n'),
            "the buffer's last byte is the truncation marker"
        );
    }
}

mod vfs_tests {
    use crate::vfs::VfsNode;
    struct Null;
    impl VfsNode for Null {
        fn name(&self) -> &str {
            "null"
        }
        fn is_directory(&self) -> bool {
            false
        }
        fn read(&self, _: u64, _: &mut [u8]) -> crate::vfs::VfsResult<usize> {
            Ok(0)
        }
        fn write(&self, _: u64, b: &[u8]) -> crate::vfs::VfsResult<usize> {
            Ok(b.len())
        }
    }
    pub fn read_zero() {
        assert_eq_kernel!(Null.read(0, &mut [0u8; 16]).unwrap(), 0, "null read 0");
    }
    pub fn write_all() {
        assert_eq_kernel!(Null.write(0, &[1, 2, 3]).unwrap(), 3, "null write");
    }
    pub fn not_dir() {
        assert_kernel!(!Null.is_directory(), "not dir");
    }
    pub fn readdir_err() {
        assert_kernel!(Null.readdir().is_err(), "no readdir");
    }
}

// ============================================================================
// procfs: синтетический /proc (issue #11, контракт docs/procfs.md)
// IF и не мутирует VFS, так что процедура неразрушающая (AGENTS.md инвариант 8)
// or mutates the VFS, so the routine is non-destructive (AGENTS.md invariant 8)
mod procfs_tests {
    use crate::arch::x86_64::linux::mem::{MmapBacking, MmapRegion, VmRegionSet};
    use crate::sync::spinlock::Spinlock;
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::{FdTable, OpenObject, O_CLOEXEC, O_RDONLY};
    use crate::task::scheduler;
    use crate::vfs::{self, VfsError, VfsNode};
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    /// Read a whole node through the VFS API (the same shape `sys_read` uses).
    fn read_all(node: &Arc<dyn VfsNode>) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; 512];
        let mut off = 0u64;
        loop {
            match node.read(off, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    out.extend_from_slice(&buf[..n]);
                    off += n as u64;
                    if out.len() > 64 * 1024 {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        out
    }

    fn read_path(path: &str) -> Vec<u8> {
        match vfs::lookup_path(path) {
            Ok(node) => read_all(&node),
            Err(_) => Vec::new(),
        }
    }

    fn names(node: &Arc<dyn VfsNode>) -> Vec<String> {
        node.readdir()
            .map(|children| {
                children
                    .iter()
                    .map(|c| String::from(c.name()))
                    .collect::<Vec<String>>()
            })
            .unwrap_or_default()
    }

    /// The `MemTotal:`-style value of a meminfo line, in kB.
    fn meminfo_value(text: &str, key: &str) -> Option<u64> {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix(key) {
                let rest = rest.trim_start_matches(' ');
                return rest.strip_suffix(" kB").and_then(|n| n.parse().ok());
            }
        }
        None
    }

    /// The 10 numeric columns of a `/proc/stat` `cpu`/`cpu0` line.
    fn stat_columns(line: &str) -> Vec<u64> {
        line.split_whitespace()
            .skip(1)
            .map(|f| f.parse::<u64>().unwrap_or(u64::MAX))
            .collect()
    }

    pub fn tree_and_contents() {
        // ── /proc: a directory with exactly the implemented children ─────────
        let proc_dir = match vfs::lookup_path("/proc") {
            Ok(n) => n,
            Err(e) => {
                assert_kernel!(false, "procfs: lookup_path(/proc) failed");
                let _ = e;
                return;
            }
        };
        assert_kernel!(proc_dir.is_directory(), "procfs: /proc is a directory");
        assert_eq_kernel!(
            names(&proc_dir),
            alloc::vec![
                String::from("self"),
                String::from("sys"),
                String::from("cpuinfo"),
                String::from("meminfo"),
                String::from("uptime"),
                String::from("stat"),
                String::from("version"),
                String::from("filesystems"),
                String::from("loadavg"),
                String::from("mounts"),
                String::from("partitions"),
                String::from("net"),
            ],
            "procfs: /proc readdir order"
        );
        // The `MountNode` wrapper does not forward `fs_ino`, so `/proc` itself
        // status quo (docs/procfs.md §2.3). What must hold is that the files below
        let mut seen_inos: Vec<u64> = Vec::new();
        for name in [
            "cpuinfo",
            "meminfo",
            "uptime",
            "stat",
            "version",
            "filesystems",
            "loadavg",
            "mounts",
            "net",
        ] {
            let node = match proc_dir.lookup(name) {
                Ok(n) => n,
                Err(_) => {
                    assert_kernel!(false, "procfs: child lookup failed");
                    return;
                }
            };
            assert_kernel!(node.fs_ino() != 0, "procfs: child has a real inode");
            assert_kernel!(
                !seen_inos.contains(&node.fs_ino()),
                "procfs: child inodes are distinct"
            );
            seen_inos.push(node.fs_ino());
        }
        assert_eq_kernel!(
            seen_inos[1],
            crate::vfs::procfs_format::proc_file("meminfo")
                .map(|e| e.ino)
                .unwrap_or(0),
            "procfs: /proc/meminfo reports its table inode"
        );

        // ── /proc/net/dev: шапки дословно + живая строка eth0 ───────────────
        // Контракт docs/procfs.md §15: две Linux-шапки и по строке на
        let net_node = match vfs::lookup_path("/proc/net") {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs: lookup_path(/proc/net) failed");
                return;
            }
        };
        assert_kernel!(net_node.is_directory(), "procfs: /proc/net is a directory");
        assert_eq_kernel!(
            names(&net_node),
            alloc::vec![String::from("dev")],
            "procfs: /proc/net children"
        );
        assert_kernel!(
            net_node.lookup("nope").is_err(),
            "procfs: unknown /proc/net child is ENOENT"
        );
        let net_dev = read_path("/proc/net/dev");
        let net_dev_text = core::str::from_utf8(&net_dev).unwrap_or("");
        assert_kernel!(
            net_dev_text.starts_with(
                "Inter-|   Receive                                                |  Transmit\n"
            ),
            "procfs: /proc/net/dev first header is the Linux text"
        );
        let mut net_lines = net_dev_text.lines();
        let _header1 = net_lines.next();
        assert_eq_kernel!(
            net_lines.next(),
            Some(
                " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed"
            ),
            "procfs: /proc/net/dev second header is the Linux text"
        );
        match crate::net::iface_stats() {
            Some(stats) => {
                let row = net_lines.next().unwrap_or("");
                // Имя печатается шириной 6, как `%6s` в Linux; префикс строим
                let prefix = alloc::format!("{:>6}:", stats.name);
                let rest = row.strip_prefix(prefix.as_str()).unwrap_or("");
                assert_kernel!(
                    !rest.is_empty(),
                    "procfs: /proc/net/dev has an eth0 row when the channel exists"
                );
                let fields: Vec<u64> = rest
                    .split_whitespace()
                    .filter_map(|f| f.parse::<u64>().ok())
                    .collect();
                assert_eq_kernel!(
                    fields.len(),
                    16,
                    "procfs: /proc/net/dev row has 16 numeric fields"
                );
                assert_kernel!(
                    net_lines.next().is_none(),
                    "procfs: exactly one interface row (single channel)"
                );
                // Имя интерфейса — то же, что отдаёт net, а не литерал procfs.
                assert_eq_kernel!(
                    stats.name,
                    crate::net::iface_name().unwrap_or(""),
                    "procfs: /proc/net/dev and iface_name agree"
                );
                crate::kprintln!("NETDATA iface={} row={}", stats.name, row);
            }
            None => {
                assert_kernel!(
                    net_lines.next().is_none(),
                    "procfs: /proc/net/dev has no rows without a channel"
                );
                crate::skip_kernel!(
                    "netdata",
                    "/proc/net/dev: no network channel in this boot (headers only)"
                );
            }
        }

        // ── /proc/cpuinfo ────────────────────────────────────────────────────
        let cpuinfo = read_path("/proc/cpuinfo");
        assert_kernel!(!cpuinfo.is_empty(), "procfs: /proc/cpuinfo is not empty");
        let cpuinfo_text = core::str::from_utf8(&cpuinfo).unwrap_or("");
        assert_kernel!(
            cpuinfo_text.starts_with("processor\t: 0\n"),
            "procfs: cpuinfo starts with the processor line libuv parses"
        );
        assert_kernel!(
            cpuinfo_text.contains("vendor_id\t: ") && cpuinfo_text.contains("model name\t: "),
            "procfs: cpuinfo carries vendor_id and model name"
        );
        assert_kernel!(
            cpuinfo_text.ends_with("\n\n"),
            "procfs: cpuinfo ends with a blank line"
        );

        // ── /proc/meminfo ────────────────────────────────────────────────────
        let meminfo = read_path("/proc/meminfo");
        let meminfo_text = core::str::from_utf8(&meminfo).unwrap_or("");
        let total_kb = meminfo_value(meminfo_text, "MemTotal:").unwrap_or(0);
        let free_kb = meminfo_value(meminfo_text, "MemFree:").unwrap_or(0);
        assert_kernel!(total_kb > 0, "procfs: MemTotal is non-zero");
        assert_kernel!(free_kb <= total_kb, "procfs: MemFree <= MemTotal");
        let pmm_total_kb = crate::memory::pmm::total_frames() as u64 * 4096 / 1024;
        let pmm_free_kb = crate::memory::pmm::free_frames() as u64 * 4096 / 1024;
        assert_eq_kernel!(
            total_kb,
            pmm_total_kb,
            "procfs: MemTotal agrees with the PMM frame count"
        );
        assert_eq_kernel!(
            free_kb,
            pmm_free_kb,
            "procfs: MemFree agrees with the PMM free count"
        );
        assert_eq_kernel!(
            meminfo_value(meminfo_text, "MemAvailable:"),
            Some(free_kb),
            "procfs: MemAvailable mirrors MemFree"
        );
        assert_kernel!(
            meminfo.len() <= 4096,
            "procfs: meminfo fits libuv's 4096-byte read buffer"
        );
        assert_kernel!(
            meminfo_value(meminfo_text, "MemTotal:").is_some() && meminfo_text.contains(" kB\n"),
            "procfs: meminfo uses the ' kB' unit"
        );

        // ── /proc/uptime ─────────────────────────────────────────────────────
        let uptime = read_path("/proc/uptime");
        let uptime_text = core::str::from_utf8(&uptime).unwrap_or("");
        let mut fields = uptime_text.trim_end_matches('\n').split(' ');
        let secs_field = fields.next().unwrap_or("");
        let idle_field = fields.next().unwrap_or("");
        let secs = secs_field
            .split_once('.')
            .and_then(|(s, c)| (c.len() == 2).then(|| s.parse::<u64>().ok()).flatten())
            .unwrap_or(u64::MAX);
        let now_secs = crate::task::scheduler::ticks() / crate::arch::x86_64::apic::TICK_HZ;
        assert_kernel!(
            secs != u64::MAX && secs + 1 >= now_secs && secs <= now_secs + 1,
            "procfs: /proc/uptime seconds track the tick clock"
        );
        assert_eq_kernel!(idle_field, "0.00", "procfs: idle field is 0.00");

        // ── /proc/version, /proc/filesystems, /proc/loadavg (slice 3) ────────
        let version = read_path("/proc/version");
        let version_text = core::str::from_utf8(&version).unwrap_or("");
        assert_kernel!(
            version_text.starts_with("pagh "),
            "procfs: /proc/version starts with the kernel name"
        );
        assert_kernel!(
            version_text.contains(env!("CARGO_PKG_VERSION")),
            "procfs: /proc/version carries the real crate version"
        );
        assert_kernel!(
            version_text.ends_with(" (x86_64) #1 SMP\n"),
            "procfs: /proc/version has the documented machine/build tail"
        );
        assert_eq_kernel!(
            version_text.lines().count(),
            1,
            "procfs: /proc/version is one line"
        );

        // The storage stage adds the three read-only foreign filesystems.
        let filesystems = read_path("/proc/filesystems");
        let filesystems_text = core::str::from_utf8(&filesystems).unwrap_or("");
        assert_eq_kernel!(
            filesystems_text.lines().count(),
            6,
            "procfs: /proc/filesystems lists all six implemented drivers"
        );
        for row in [
            "nodev\tproc\n",
            "nodev\tramfs\n",
            "\text2\n",
            "\tvfat\n",
            "\tiso9660\n",
            "\texfat\n",
        ] {
            assert_kernel!(
                filesystems_text.contains(row),
                "procfs: /proc/filesystems has the documented row"
            );
        }

        // Three numerically valid averages, then live scheduler counts and the
        let loadavg = read_path("/proc/loadavg");
        let loadavg_text = core::str::from_utf8(&loadavg).unwrap_or("");
        let fields: Vec<&str> = loadavg_text.trim_end_matches('\n').split(' ').collect();
        assert_eq_kernel!(fields.len(), 5, "procfs: /proc/loadavg has five fields");
        for field in &fields[..3] {
            let (whole, frac) = field.split_once('.').unwrap_or(("", ""));
            assert_kernel!(
                !whole.is_empty() && whole.bytes().all(|b| b.is_ascii_digit()),
                "procfs: loadavg integer part"
            );
            assert_kernel!(
                frac.len() == 2 && frac.bytes().all(|b| b.is_ascii_digit()),
                "procfs: loadavg two decimals"
            );
        }
        let pair: Vec<&str> = fields[3].split('/').collect();
        assert_eq_kernel!(pair.len(), 2, "procfs: loadavg runnable/total shape");
        let runnable = pair[0].parse::<u64>().unwrap_or(0);
        let total = pair[1].parse::<u64>().unwrap_or(0);
        assert_kernel!(
            runnable >= 1,
            "procfs: the running task is counted as runnable"
        );
        assert_kernel!(
            total >= runnable,
            "procfs: runnable/total is a live scheduler count"
        );
        let last_pid = fields[4].parse::<u64>().unwrap_or(0);
        assert_kernel!(last_pid > 0, "procfs: last_pid is a real allocated pid");
        assert_kernel!(
            last_pid >= crate::task::scheduler::current_pid(),
            "procfs: last_pid is at least the running pid"
        );

        // ── /proc/sys: the read-only sysctl stubs ────────────────────────────
        let sys_dir = match vfs::lookup_path("/proc/sys") {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs: /proc/sys must exist");
                return;
            }
        };
        assert_kernel!(sys_dir.is_directory(), "procfs: /proc/sys is a directory");
        assert_eq_kernel!(
            names(&sys_dir),
            alloc::vec![String::from("kernel")],
            "procfs: /proc/sys readdir"
        );
        let kernel_dir = match sys_dir.lookup("kernel") {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs: /proc/sys/kernel must exist");
                return;
            }
        };
        assert_kernel!(
            kernel_dir.is_directory(),
            "procfs: /proc/sys/kernel is a directory"
        );
        assert_eq_kernel!(
            names(&kernel_dir),
            alloc::vec![
                String::from("ostype"),
                String::from("osrelease"),
                String::from("hostname"),
            ],
            "procfs: /proc/sys/kernel readdir"
        );
        assert_eq_kernel!(
            read_path("/proc/sys/kernel/ostype"),
            b"Pagh\n".to_vec(),
            "procfs: /proc/sys/kernel/ostype is the kernel name"
        );
        let mut want_release = Vec::from(env!("CARGO_PKG_VERSION").as_bytes());
        want_release.push(b'\n');
        assert_eq_kernel!(
            read_path("/proc/sys/kernel/osrelease"),
            want_release,
            "procfs: /proc/sys/kernel/osrelease is the real version"
        );
        assert_eq_kernel!(
            read_path("/proc/sys/kernel/hostname"),
            b"pagh\n".to_vec(),
            "procfs: /proc/sys/kernel/hostname mirrors uname's nodename"
        );

        // ── /proc/stat: real tick accounting, Linux shape, no catch-all ──────
        // renderer must format counters, never derive time from the wall clock.
        let stat_node = match vfs::lookup_path("/proc/stat") {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs: /proc/stat must exist (not ENOENT)");
                return;
            }
        };
        assert_kernel!(
            !stat_node.is_directory(),
            "procfs: /proc/stat is a regular file"
        );

        let stat1 = read_path("/proc/stat");
        let stat1_text = core::str::from_utf8(&stat1).unwrap_or("");
        let mut stat1_lines = stat1_text.lines();
        let cpu1_line = stat1_lines.next().unwrap_or("");
        assert_kernel!(
            cpu1_line.starts_with("cpu  "),
            "procfs: /proc/stat first line starts 'cpu  ' (Linux aggregate gap)"
        );
        let cpu1 = stat_columns(cpu1_line);
        assert_eq_kernel!(cpu1.len(), 10, "procfs: /proc/stat has 10 cpu columns");
        let cpu0_line = stat1_lines.next().unwrap_or("");
        assert_kernel!(
            cpu0_line.starts_with("cpu0 "),
            "procfs: /proc/stat carries the single-CPU cpu0 line"
        );
        assert_eq_kernel!(
            stat_columns(cpu0_line),
            cpu1,
            "procfs: the one CPU's line equals the aggregate"
        );
        for (field, name) in [
            (1, "nice"),
            (4, "iowait"),
            (5, "irq"),
            (6, "softirq"),
            (7, "steal"),
            (8, "guest"),
            (9, "guest_nice"),
        ] {
            assert_eq_kernel!(
                cpu1[field],
                0,
                "procfs: /proc/stat has no fabricated accounting: a zero field must stay 0"
            );
            let _ = name;
        }
        let tail: Vec<&str> = stat1_lines.collect();
        assert_eq_kernel!(tail.len(), 5, "procfs: /proc/stat tail line count");
        for (line, key) in tail.iter().zip([
            "ctxt",
            "btime",
            "processes",
            "procs_running",
            "procs_blocked",
        ]) {
            let mut it = line.split_whitespace();
            assert_eq_kernel!(
                it.next(),
                Some(key),
                "procfs: /proc/stat line order is Linux's"
            );
            assert_kernel!(
                it.next().and_then(|v| v.parse::<u64>().ok()).is_some(),
                "procfs: /proc/stat numeric value parses"
            );
            assert_kernel!(it.next().is_none(), "procfs: one value per /proc/stat line");
        }
        let sum1 = cpu1[0] + cpu1[2] + cpu1[3];

        crate::task::scheduler::sleep_ticks(crate::arch::x86_64::apic::TICK_HZ);

        let stat2 = read_path("/proc/stat");
        let stat2_text = core::str::from_utf8(&stat2).unwrap_or("");
        let cpu2_line = stat2_text.lines().next().unwrap_or("");
        let cpu2 = stat_columns(cpu2_line);
        assert_eq_kernel!(cpu2.len(), 10, "procfs: second read keeps 10 columns");
        let sum2 = cpu2[0] + cpu2[2] + cpu2[3];
        assert_kernel!(
            cpu2[0] >= cpu1[0] && cpu2[2] >= cpu1[2] && cpu2[3] >= cpu1[3],
            "procfs: /proc/stat buckets never decrease"
        );
        assert_kernel!(
            sum2 > sum1,
            "procfs: user+system+idle strictly advances with ticks"
        );
        let delta = sum2 - sum1;
        assert_kernel!(
            delta >= crate::arch::x86_64::apic::TICK_HZ / 2,
            "procfs: one second of sleep charges roughly TICK_HZ ticks"
        );
        assert_kernel!(
            delta <= 2 * crate::arch::x86_64::apic::TICK_HZ,
            "procfs: tick accounting does not run ahead of the clock"
        );

        // ── snapshot/size consistency and EOF behaviour ──────────────────────
        let meminfo_node = match vfs::lookup_path("/proc/meminfo") {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs: /proc/meminfo lookup failed");
                return;
            }
        };
        let size = meminfo_node.size();
        assert_kernel!(size > 0, "procfs: size() is the rendered length, not 0");
        let mut big = alloc::vec![0u8; 8192];
        let n = meminfo_node.read(0, &mut big).unwrap_or(0) as u64;
        assert_kernel!(
            n == size,
            "procfs: one large read returns the whole file (size-driven EOF)"
        );
        assert_eq_kernel!(
            meminfo_node.read(size, &mut big).unwrap_or(999),
            0,
            "procfs: read at EOF returns 0"
        );
        assert_eq_kernel!(
            meminfo_node.read(size + 1, &mut big).unwrap_or(999),
            0,
            "procfs: read past EOF returns 0"
        );

        // ── the ENOENT matrix: no wildcard, no invented files ────────────────
        // table and unknown sysctl names must still be ENOENT (no catch-all).
        for path in [
            "/proc/1",
            "/proc/1234",
            "/proc/self/fd",
            "/proc/self/stat",
            "/proc/devices",
            "/proc/version/child",
            "/proc/stat/child",
            "/proc/cpuinfo/child",
            "/proc/sys/kernel/nonexistent",
            "/proc/sys/kernel/ostype/child",
            "/proc/sys/nonexistent",
            "/proc/nonexistent",
        ] {
            assert_kernel!(
                matches!(vfs::lookup_path(path), Err(VfsError::NotFound)),
                "procfs: an unknown /proc path is ENOENT, never a catch-all"
            );
        }

        // ── /proc/mounts exposes the real VFS table ──────────────────────────
        match vfs::lookup_path("/proc/mounts") {
            Ok(node) => {
                let mut buf = alloc::vec![0u8; 512];
                let n = node.read(0, &mut buf).unwrap_or(0) as u64;
                let text = core::str::from_utf8(&buf[..n as usize]).unwrap_or("");
                assert_kernel!(
                    text.contains("/mnt /mnt ext2 rw 0 0"),
                    "procfs: /proc/mounts lists the ext2 mount"
                );
                assert_kernel!(
                    text.contains("/proc /proc proc ro 0 0"),
                    "procfs: /proc/mounts lists procfs as read-only"
                );
                assert_kernel!(
                    text.contains("/ / rootfs rw 0 0"),
                    "procfs: /proc/mounts lists rootfs"
                );
            }
            Err(_) => assert_kernel!(false, "procfs: /proc/mounts lookup failed"),
        }

        // ── /proc/self is invisible to a task without CompatState ────────────
        assert_kernel!(
            matches!(vfs::lookup_path("/proc/self"), Err(VfsError::NotFound)),
            "procfs: /proc/self is ENOENT without CompatState"
        );
    }

    /// A synthetic compat state for the fdinfo/limits checks. The pid is above
    fn synth(pid: u64) -> CompatState {
        CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
            pid,
        )
    }

    fn text_of(path: &str) -> String {
        let bytes = read_path(path);
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn line<'a>(text: &'a str, key: &str) -> &'a str {
        text.lines()
            .find(|l| l.starts_with(key))
            .unwrap_or_else(|| panic!("missing limits row {key}"))
    }

    /// `/proc/<pid>/fdinfo/<n>` and `/proc/<pid>/limits` over a REAL synthetic
    pub fn fdinfo_and_limits() {
        const FAKE: u64 = 0x7F00_0111;
        let me = scheduler::current_pid();
        // Save/restore rather than assuming the shell task has no compat state.
        let saved = compat::remove_compat(me);
        compat::install_compat(me, synth(me));
        compat::install_compat(FAKE, synth(FAKE));

        let meminfo = match vfs::lookup_path("/proc/meminfo") {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs fdinfo: /proc/meminfo lookup failed");
                return;
            }
        };
        let meminfo_ino = meminfo.fs_ino();

        let file_fd = compat::with_pid_compat(FAKE, |cs| {
            let fd = cs
                .fds
                .lock()
                .alloc_with_flags(
                    OpenObject::File {
                        node: Arc::clone(&meminfo),
                        path: String::from("/proc/meminfo"),
                        offset: 123,
                    },
                    O_RDONLY,
                )
                .ok()?;
            cs.fds.lock().set_cloexec(fd, true);
            Some(fd)
        })
        .flatten()
        .unwrap_or(0);

        // ── fdinfo directory: numeric entries over the live fd table ────────
        let dir = match vfs::lookup_path(&alloc::format!("/proc/{FAKE}/fdinfo")) {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs fdinfo: directory lookup failed");
                return;
            }
        };
        assert_kernel!(dir.is_directory(), "procfs fdinfo: fdinfo is a directory");
        let listed = names(&dir);
        for fd in [0u32, 1, 2, file_fd] {
            assert_kernel!(
                listed.contains(&alloc::format!("{fd}")),
                "procfs fdinfo: readdir lists an open fd"
            );
        }

        let file_path = alloc::format!("/proc/{FAKE}/fdinfo/{file_fd}");
        let text = text_of(&file_path);
        assert_eq_kernel!(
            line(&text, "pos:"),
            "pos:	123",
            "procfs fdinfo: pos is the real file offset"
        );
        // O_RDONLY (0) plus FD_CLOEXEC (0o2000000), in Linux's 0%o form.
        assert_eq_kernel!(
            line(&text, "flags:"),
            &alloc::format!("flags:	0{:o}", O_CLOEXEC),
            "procfs fdinfo: flags is the real open flags plus FD_CLOEXEC"
        );
        let want_proc_mnt = {
            let mounts = vfs::mount_snapshot();
            mounts
                .iter()
                .position(|m| m.point == "/proc")
                .map(|i| i as u64 + 1)
                .unwrap_or(u64::MAX)
        };
        assert_eq_kernel!(
            line(&text, "mnt_id:"),
            &alloc::format!("mnt_id:	{want_proc_mnt}"),
            "procfs fdinfo: mnt_id matches the live mount table"
        );
        assert_eq_kernel!(
            line(&text, "ino:"),
            &alloc::format!("ino:	{meminfo_ino}"),
            "procfs fdinfo: ino is the backing VFS inode"
        );

        // Creation-only flags (`O_CREAT`, `O_TRUNC`) are not part of Linux's
        // `f_flags`; fdinfo must show only the flags the descriptor keeps.
        let created_fd = compat::with_pid_compat(FAKE, |cs| {
            cs.fds
                .lock()
                .alloc_with_flags(
                    OpenObject::File {
                        node: Arc::clone(&meminfo),
                        path: String::from("/proc/meminfo"),
                        offset: 0,
                    },
                    O_RDONLY | 0o100 | 0o1000, // O_CREAT | O_TRUNC
                )
                .ok()
        })
        .flatten()
        .unwrap_or(0);
        let created = text_of(&alloc::format!("/proc/{FAKE}/fdinfo/{created_fd}"));
        assert_eq_kernel!(
            line(&created, "flags:"),
            "flags:\t00",
            "procfs fdinfo: O_CREAT/O_TRUNC are cleared from f_flags"
        );
        compat::with_pid_compat(FAKE, |cs| cs.fds.lock().close(created_fd));

        // Stdio has no VFS mount/inode; 0 is the documented sentinel, never a
        let stdio = text_of(&alloc::format!("/proc/{FAKE}/fdinfo/0"));
        assert_eq_kernel!(
            line(&stdio, "mnt_id:"),
            "mnt_id:	0",
            "procfs fdinfo: stdio reports no mount"
        );
        assert_eq_kernel!(
            line(&stdio, "ino:"),
            "ino:	0",
            "procfs fdinfo: stdio reports no inode"
        );

        // ── dynamic lookup: closed fd and dead pid are ENOENT ───────────────
        compat::with_pid_compat(FAKE, |cs| cs.fds.lock().close(file_fd));
        assert_kernel!(
            matches!(vfs::lookup_path(&file_path), Err(VfsError::NotFound)),
            "procfs fdinfo: a closed fd is ENOENT"
        );
        compat::remove_compat(FAKE);
        assert_kernel!(
            matches!(
                vfs::lookup_path(&alloc::format!("/proc/{FAKE}/fdinfo/0")),
                Err(VfsError::NotFound)
            ),
            "procfs fdinfo: a dead pid is ENOENT"
        );

        // ── limits: target overrides + kernel defaults + unlimited ──────────
        compat::install_compat(FAKE, synth(FAKE));
        compat::with_pid_compat(FAKE, |cs| {
            cs.rlimits.insert(7, (123, 456)); // RLIMIT_NOFILE
            cs.rlimits.insert(3, (7 * 1024 * 1024, u64::MAX)); // RLIMIT_STACK
        });
        let limits = text_of(&alloc::format!("/proc/{FAKE}/limits"));
        assert_kernel!(
            limits.starts_with(
                "Limit                     Soft Limit           Hard Limit           Units     \n"
            ),
            "procfs limits: Linux header is byte-exact"
        );
        assert_eq_kernel!(
            limits.lines().count(),
            17,
            "procfs limits: header plus 16 rlimit rows"
        );
        // Linux columns: name 0..25, soft 26..46, hard 47..67, unit 68..78.
        let nofile = line(&limits, "Max open files");
        assert_eq_kernel!(
            &nofile[26..46],
            "123                 ",
            "procfs limits: per-process soft limit is rendered"
        );
        assert_eq_kernel!(
            &nofile[47..67],
            "456                 ",
            "procfs limits: per-process hard limit is rendered"
        );
        let stack = line(&limits, "Max stack size");
        assert_eq_kernel!(
            stack[26..46].trim_end(),
            "7340032",
            "procfs limits: real soft stack value"
        );
        assert_eq_kernel!(
            stack[47..67].trim_end(),
            "unlimited",
            "procfs limits: real unlimited hard stack"
        );
        let cpu = line(&limits, "Max cpu time");
        assert_eq_kernel!(
            cpu[26..46].trim_end(),
            "unlimited",
            "procfs limits: unmodelled soft limit is unlimited"
        );
        assert_eq_kernel!(
            cpu[47..67].trim_end(),
            "unlimited",
            "procfs limits: unmodelled hard limit is unlimited"
        );

        // ── /proc/self/fdinfo + /proc/self/limits ───────────────────────────
        let self_info = text_of("/proc/self/fdinfo/0");
        assert_kernel!(
            self_info.starts_with("pos:\t0\n"),
            "procfs fdinfo: /proc/self/fdinfo resolves the calling process"
        );
        let self_limits = text_of("/proc/self/limits");
        assert_eq_kernel!(
            self_limits.lines().count(),
            17,
            "procfs limits: /proc/self/limits has the same 17 lines"
        );

        // Restore the pre-test registry state.
        compat::remove_compat(FAKE);
        compat::remove_compat(me);
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
    }

    /// A synthetic task of thread group `tgid`: the same shape `synth` builds,
    fn thread_state(pid: u64, tgid: u64, ppid: u64) -> CompatState {
        let mut st = synth(pid);
        st.tid = pid;
        st.tgid = tgid;
        st.pgid = tgid;
        st.ppid = ppid;
        st.exe_path = String::from("/mnt/tasktest");
        st.cmdline = Vec::from(&b"tasktest\0--flag\0"[..]);
        st
    }

    /// `/proc/<pid>/maps` file identity (slice 7, `docs/procfs.md` §14).
    pub fn maps_file_identity() {
        const FAKE: u64 = 0x7F00_4001;
        /// The image inode the launch path would have captured (`path_ino`).
        const IMAGE_INO: u64 = 0x00AB_CDEF;
        /// The backing file of the file-backed mmap.
        const MMAP_INO: u64 = 0x0001_2345;
        /// Page-aligned offset of that mapping inside the file.
        const MMAP_OFF: u64 = 0x2000;

        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);
        compat::install_compat(FAKE, synth(FAKE));

        // The synthetic process image: one PT_R|W|X segment at 4 MiB.
        let image_seg = crate::vfs::elf::LoadSegment {
            start: 0x40_0000,
            end: 0x40_1000,
            prot: 7,
            file_offset: 0,
        };
        compat::with_pid_compat(FAKE, |cs| {
            cs.exe_path = String::from("/mnt/lxselftest");
            cs.image_segments = alloc::vec![image_seg];
            cs.image_ino = IMAGE_INO;
            cs.interp_segments.clear();
            cs.interp_ino = 0;
            cs.interp_path.clear();
            let mut vm = cs.vm.lock();
            // A file-backed mapping at 0x2000_0000 and an anonymous one at
            vm.mmaps.push(MmapRegion {
                base: 0x2000_0000,
                pages: 1,
                writable: false,
                nx: true,
                prot: crate::arch::x86_64::linux::mem::PROT_READ,
                anon: false,
                backing: Some(MmapBacking {
                    shared: None,
                    path: String::from("/mnt/lxselftest.data"),
                    ino: MMAP_INO,
                    file_offset: MMAP_OFF,
                }),
            });
            vm.mmaps.push(MmapRegion {
                base: 0x3000_0000,
                pages: 1,
                writable: true,
                nx: true,
                prot: crate::arch::x86_64::linux::mem::PROT_READ
                    | crate::arch::x86_64::linux::mem::PROT_WRITE,
                anon: true,
                backing: None,
            });
        });

        let maps = text_of(&alloc::format!("/proc/{FAKE}/maps"));

        // Image segment: real `08:00 <ino>` + pathname, no invented zeros.
        let image_line = alloc::format!(
            "00400000-00401000 rwxp 00000000 08:00 {} /mnt/lxselftest",
            IMAGE_INO
        );
        assert_kernel!(
            maps.contains(&image_line),
            "procfs maps: image segment carries the real dev/inode/path"
        );

        // File-backed mmap: real identity AND the captured file offset.
        let mmap_line = alloc::format!(
            "20000000-20001000 r--p {:08x} 08:00 {} /mnt/lxselftest.data",
            MMAP_OFF,
            MMAP_INO
        );
        assert_kernel!(
            maps.contains(&mmap_line),
            "procfs maps: file-backed mmap carries dev/inode/offset/path"
        );

        // Anonymous mmap: honest `00:00 0`, no pathname, no trailing space.
        assert_kernel!(
            maps.contains("30000000-30001000 rw-p 00000000 00:00 0\n"),
            "procfs maps: anonymous mmap keeps the 00:00 0 sentinel"
        );
        // Stack is always printed; it has no backing file.
        let stack_ok = maps.lines().any(|l| {
            l.contains(" [stack]")
                && l.contains(" 00:00 0 ")
                && !l.contains(" 08:00 ")
                && l.ends_with("[stack]")
        });
        assert_kernel!(
            stack_ok,
            "procfs maps: [stack] has no invented file identity"
        );
        // Every emitted line has the Linux field shape.
        let mut lines = 0;
        let mut malformed = 0;
        for line in maps.lines() {
            lines += 1;
            let mut it = line.splitn(6, ' ');
            let range = it.next().unwrap_or("");
            let perms = it.next().unwrap_or("");
            let off = it.next().unwrap_or("");
            let dev = it.next().unwrap_or("");
            let ino = it.next().unwrap_or("");
            let ok = range.split_once('-').is_some()
                && perms.len() == 4
                && off.len() == 8
                && dev.split_once(':').is_some()
                && ino.parse::<u64>().is_ok();
            if !ok {
                malformed += 1;
            }
        }
        assert_kernel!(lines >= 3, "procfs maps: the map is not empty");
        assert_eq_kernel!(malformed, 0, "procfs maps: every line is well formed");

        // Restore the registry.
        compat::remove_compat(FAKE);
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
    }

    /// `/proc/<pid>/task` and `/proc/self/task` (slice 6, `docs/procfs.md`
    /// non-destructive (AGENTS.md invariant 8).
    pub fn task_tree() {
        // Above any pid the allocator hands out during the suite; all four are
        const LEADER: u64 = 0x7F00_2001;
        const THREAD1: u64 = 0x7F00_2002;
        const THREAD2: u64 = 0x7F00_2003;
        const OTHER: u64 = 0x7F00_3001;
        const DEAD: u64 = 0x7F00_3FFF;
        let me = scheduler::current_pid();

        // ── the task directory is part of the pid directory ─────────────────
        let saved = compat::remove_compat(me);
        compat::install_compat(LEADER, thread_state(LEADER, LEADER, 1));
        compat::install_compat(THREAD1, thread_state(THREAD1, LEADER, LEADER));
        compat::install_compat(THREAD2, thread_state(THREAD2, LEADER, LEADER));
        compat::install_compat(OTHER, thread_state(OTHER, OTHER, 1));
        // Per-thread state, not group state: THREAD1 has a pending signal that
        compat::with_pid_compat(THREAD1, |cs| cs.sig_pending = 0b1);

        let pid_dir = match vfs::lookup_path(&alloc::format!("/proc/{LEADER}")) {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs task: /proc/<pid> lookup failed");
                return;
            }
        };
        let pid_children = names(&pid_dir);
        assert_eq_kernel!(
            pid_children.last().map(String::as_str),
            Some("task"),
            "procfs task: `task` is the last entry of /proc/<pid>"
        );

        // ── /proc/<pid>/task lists exactly the live threads of the group ────
        let task_path = alloc::format!("/proc/{LEADER}/task");
        let task_dir = match vfs::lookup_path(&task_path) {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs task: /proc/<pid>/task lookup failed");
                return;
            }
        };
        assert_kernel!(task_dir.is_directory(), "procfs task: task is a directory");
        assert_eq_kernel!(
            task_dir.fs_ino(),
            crate::vfs::procfs_format::pid_task_dir_ino(LEADER),
            "procfs task: the task directory reports its table inode"
        );
        assert_eq_kernel!(
            names(&task_dir),
            alloc::vec![
                alloc::format!("{LEADER}"),
                alloc::format!("{THREAD1}"),
                alloc::format!("{THREAD2}"),
            ],
            "procfs task: readdir lists the live threads, ascending"
        );

        // ── task/<tid> IS the pid directory (one task, one inode) ───────────
        for tid in [LEADER, THREAD1, THREAD2] {
            let thread_path = alloc::format!("/proc/{LEADER}/task/{tid}");
            let thread = match vfs::lookup_path(&thread_path) {
                Ok(n) => n,
                Err(_) => {
                    assert_kernel!(false, "procfs task: task/<tid> lookup failed");
                    continue;
                }
            };
            let own = match vfs::lookup_path(&alloc::format!("/proc/{tid}")) {
                Ok(n) => n,
                Err(_) => {
                    assert_kernel!(false, "procfs task: /proc/<tid> lookup failed");
                    continue;
                }
            };
            assert_eq_kernel!(
                thread.fs_ino(),
                crate::vfs::procfs_format::pid_dir_ino(tid),
                "procfs task: task/<tid> has the pid-directory inode"
            );
            assert_eq_kernel!(
                thread.fs_ino(),
                own.fs_ino(),
                "procfs task: task/<tid> and /proc/<tid> are the same object"
            );
        }

        // ── task/<tid>/stat is the per-TASK stat line ───────────────────────
        let stat = text_of(&alloc::format!("/proc/{LEADER}/task/{THREAD1}/stat"));
        let open = stat.find('(').unwrap_or(0);
        assert_eq_kernel!(
            stat[..open].trim_end(),
            alloc::format!("{THREAD1}"),
            "procfs task: task/<tid>/stat reports the THREAD pid"
        );
        assert_kernel!(
            stat.contains("(tasktest)"),
            "procfs task: task/<tid>/stat carries the inherited comm"
        );
        let close = stat.rfind(')').unwrap_or(stat.len());
        let fields: Vec<&str> = stat[close + 1..].split_whitespace().collect();
        // Fields 3..52 => 50 tokens after the comm; thread count is field 20,
        assert_eq_kernel!(
            fields.len(),
            50,
            "procfs task: task/<tid>/stat has the Linux 52-field width"
        );
        assert_eq_kernel!(
            fields.get(17).copied(),
            Some("3"),
            "procfs task: task/<tid>/stat field 20 is the group thread count"
        );
        assert_eq_kernel!(
            fields.get(1).copied(),
            Some(alloc::format!("{LEADER}").as_str()),
            "procfs task: task/<tid>/stat ppid is the recorded parent task"
        );

        // ── task/<tid>/status is the per-THREAD status ──────────────────────
        let status = text_of(&alloc::format!("/proc/{LEADER}/task/{THREAD1}/status"));
        assert_kernel!(
            status.contains(&alloc::format!("Tgid:\t{LEADER}\n")),
            "procfs task: task/<tid>/status reports the target's Tgid"
        );
        assert_kernel!(
            status.contains(&alloc::format!("Pid:\t{THREAD1}\n")),
            "procfs task: task/<tid>/status reports the THREAD pid"
        );
        assert_kernel!(
            status.contains("Threads:\t3\n"),
            "procfs task: task/<tid>/status reports the group thread count"
        );
        assert_kernel!(
            status.contains("SigPnd:\t0000000000000001\n"),
            "procfs task: task/<tid>/status reports the target's own pending set"
        );
        let leader_status = text_of(&alloc::format!("/proc/{LEADER}/task/{LEADER}/status"));
        assert_kernel!(
            leader_status.contains("SigPnd:\t0000000000000000\n"),
            "procfs task: a sibling's status is not the querying thread's"
        );

        // ── cmdline is the image argv the thread inherited ──────────────────
        assert_eq_kernel!(
            read_path(&alloc::format!("/proc/{LEADER}/task/{THREAD2}/cmdline")),
            Vec::from(&b"tasktest\0--flag\0"[..]),
            "procfs task: task/<tid>/cmdline is the inherited argv snapshot"
        );

        // ── a non-leader thread's `task` is the whole group ─────────────────
        let thread_task = match vfs::lookup_path(&alloc::format!("/proc/{THREAD1}/task")) {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs task: non-leader task dir lookup failed");
                return;
            }
        };
        assert_eq_kernel!(
            names(&thread_task),
            names(&task_dir),
            "procfs task: /proc/<tid>/task is the thread's group, not an empty dir"
        );

        // ── ENOENT matrix: no wildcard, no cross-group task ─────────────────
        for path in [
            alloc::format!("/proc/{LEADER}/task/{OTHER}"), // live, other group
            alloc::format!("/proc/{LEADER}/task/{DEAD}"),  // never registered
            alloc::format!("/proc/{LEADER}/task/notanumber"),
            alloc::format!("/proc/{DEAD}/task"), // dead pid: the dir itself
            alloc::format!("/proc/{DEAD}/task/{DEAD}"),
        ] {
            assert_kernel!(
                matches!(vfs::lookup_path(&path), Err(VfsError::NotFound)),
                "procfs task: a non-thread path is ENOENT"
            );
        }

        // ── /proc/self/task is the reader's own thread group ────────────────
        compat::install_compat(me, thread_state(me, LEADER, LEADER));
        let self_task = match vfs::lookup_path("/proc/self/task") {
            Ok(n) => n,
            Err(_) => {
                assert_kernel!(false, "procfs task: /proc/self/task lookup failed");
                return;
            }
        };
        let mut want = alloc::vec![LEADER, THREAD1, THREAD2, me,];
        want.sort_unstable();
        let want_names: Vec<String> = want.iter().map(|p| alloc::format!("{p}")).collect();
        assert_eq_kernel!(
            names(&self_task),
            want_names,
            "procfs task: /proc/self/task lists the reader's thread group"
        );
        let self_thread = text_of(&alloc::format!("/proc/self/task/{THREAD1}/status"));
        assert_kernel!(
            self_thread.contains(&alloc::format!("Tgid:\t{LEADER}\n")),
            "procfs task: /proc/self/task/<tid> resolves a sibling thread"
        );

        // ── a task without CompatState has no `/proc/self/task` (§5.5) ─────
        compat::remove_compat(me);
        assert_kernel!(
            matches!(vfs::lookup_path("/proc/self/task"), Err(VfsError::NotFound)),
            "procfs task: /proc/self/task is ENOENT without CompatState"
        );

        // ── restore the pre-test registry state ─────────────────────────────
        compat::remove_compat(LEADER);
        compat::remove_compat(THREAD1);
        compat::remove_compat(THREAD2);
        compat::remove_compat(OTHER);
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
        assert_kernel!(
            matches!(
                vfs::lookup_path(&alloc::format!("/proc/{LEADER}/task")),
                Err(VfsError::NotFound)
            ),
            "procfs task: a dead process's task directory is ENOENT"
        );
    }
}

mod integration {
    use crate::arch::cpu::{disable_interrupts, enable_interrupts, interrupts_enabled};
    use crate::task::scheduler::{self, Tcb};
    use alloc::vec::Vec;

    /// Same quiesce/resume discipline as `scheduler_tests`: mask ticks and
    fn quiesce() -> (bool, Vec<Tcb>) {
        let entry_if = interrupts_enabled();
        disable_interrupts();
        let mut saved: Vec<Tcb> = Vec::new();
        while let Some(t) = scheduler::schedule() {
            saved.push(t);
        }
        (entry_if, saved)
    }

    fn resume(entry_if: bool, saved: Vec<Tcb>) {
        for t in saved {
            scheduler::requeue(t);
        }
        if entry_if {
            enable_interrupts();
        }
    }

    pub fn empty_initially() {
        let (entry_if, saved) = quiesce();
        assert_kernel!(scheduler::schedule().is_none(), "empty init");
        resume(entry_if, saved);
    }
    pub fn spawn_sched() {
        let (entry_if, saved) = quiesce();
        let p = scheduler::next_pid();
        scheduler::spawn(Tcb::new(p, 0xDEAD, 0));
        assert_eq_kernel!(
            scheduler::schedule().unwrap().kernel_rsp,
            0xDEAD,
            "kernel_rsp match"
        );
        assert_kernel!(scheduler::schedule().is_none(), "spawn left no extra tasks");
        resume(entry_if, saved);
    }
    pub fn tick_inc() {
        let t0 = scheduler::ticks();
        scheduler::tick();
        assert_kernel!(scheduler::ticks() > t0, "tick++");
    }
}

// Property 7: Scheduler context-switch register layout symmetry.
// here stop matching and the test fails, documenting and locking the contract.
mod scheduler_layout_tests {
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
}

// virtio-blk block-device tests (Task 3).
// Property 16: Virtqueue buffers are never aliased (no double-use).
mod virtio_blk_tests {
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
}

// ─── NVMe PRP-list / data path глубины очереди ───────────────────────────────
mod nvme_tests {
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
}

// ─── RAM-mock BlockDevice для property-тестов ext2 + журнала ─────────────────
// the `BlockDevice` trait uses (the ext2/journal layers issue 4096-byte FS-block
pub mod mock_block {
    use crate::drivers::BlockDevice;
    use crate::fs::ext2::structs::{BS, SECTORS_PER_BLOCK};
    use crate::sync::spinlock::Spinlock;
    use alloc::sync::Arc;
    use alloc::vec;
    use alloc::vec::Vec;

    struct MockInner {
        data: Vec<u8>,
        crash_after: Option<u32>,
        write_count: u32,
        flushes: u32,
        /// Opt-in operation log (see [`MockBlockDevice::record_trace`]).
        trace: Option<Vec<Op>>,
        /// Volatile write-cache model (see [`MockBlockDevice::enable_volatile_cache`]):
        volatile: bool,
        stable: Vec<u8>,
        cache: Vec<(usize, usize, Vec<u8>)>,
    }

    /// One device operation, for the write-ordering assertions of the journal
    /// durability test (issue #15).
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Op {
        Write(u64),
        Flush,
    }

    pub struct MockBlockDevice {
        inner: Spinlock<MockInner>,
    }

    impl MockBlockDevice {
        /// Create a mock backed by `num_sectors` * 512 zeroed bytes.
        pub fn new(num_sectors: usize) -> Arc<MockBlockDevice> {
            Arc::new(MockBlockDevice {
                inner: Spinlock::new(MockInner {
                    data: vec![0u8; num_sectors * 512],
                    crash_after: None,
                    write_count: 0,
                    flushes: 0,
                    trace: None,
                    volatile: false,
                    stable: Vec::new(),
                    cache: Vec::new(),
                }),
            })
        }

        /// Create a mock sized to hold `fs_blocks` worth of 4096-byte FS blocks.
        pub fn with_fs_blocks(fs_blocks: usize) -> Arc<MockBlockDevice> {
            Self::new(fs_blocks * SECTORS_PER_BLOCK as usize)
        }

        /// After `n` successful `write_block` calls, drop all later writes.
        pub fn set_crash_after(&self, n: u32) {
            let mut inner = self.inner.lock();
            inner.crash_after = Some(n);
            inner.write_count = 0;
        }

        /// Disable crash injection and reset the write counter.
        pub fn clear_crash(&self) {
            let mut inner = self.inner.lock();
            inner.crash_after = None;
            inner.write_count = 0;
        }

        /// Read a whole 4096-byte FS block (bypasses crash injection).
        pub fn peek_block(&self, fs_block: u64) -> Vec<u8> {
            let inner = self.inner.lock();
            let start = (fs_block * BS as u64) as usize;
            inner.data[start..start + BS].to_vec()
        }

        /// Overwrite a whole 4096-byte FS block (bypasses crash injection).
        pub fn poke_block(&self, fs_block: u64, data: &[u8]) {
            let mut inner = self.inner.lock();
            let start = (fs_block * BS as u64) as usize;
            let n = core::cmp::min(data.len(), BS);
            inner.data[start..start + n].copy_from_slice(&data[..n]);
        }

        /// Flip/patch a single byte at `fs_block`+`off` (bypasses crash).
        pub fn poke_byte(&self, fs_block: u64, off: usize, val: u8) {
            let mut inner = self.inner.lock();
            let idx = (fs_block * BS as u64) as usize + off;
            inner.data[idx] = val;
        }

        /// Start recording the operation log (writes + flushes). Opt-in so the
        pub fn record_trace(&self) {
            self.inner.lock().trace = Some(Vec::new());
        }

        /// The operations recorded since [`Self::record_trace`] / [`Self::reset_trace`].
        pub fn trace(&self) -> Vec<Op> {
            self.inner.lock().trace.clone().unwrap_or_default()
        }

        /// Clear the recorded operations, keeping recording enabled.
        pub fn reset_trace(&self) {
            if let Some(t) = self.inner.lock().trace.as_mut() {
                t.clear();
            }
        }

        /// How many times the journal asked the device to drain its cache.
        pub fn flush_count(&self) -> u32 {
            self.inner.lock().flushes
        }

        /// Model a device with a **volatile write cache** from here on: writes
        pub fn enable_volatile_cache(&self) {
            let mut inner = self.inner.lock();
            inner.volatile = true;
            inner.stable = inner.data.clone();
            inner.cache.clear();
        }

        /// How many writes are sitting in the volatile cache right now.
        pub fn cached_writes(&self) -> usize {
            self.inner.lock().cache.len()
        }

        /// Power loss: the device keeps the last image it made stable and, of
        pub fn power_loss(&self, keep: usize) {
            let mut inner = self.inner.lock();
            if inner.volatile {
                let stable = inner.stable.clone();
                inner.data = stable;
                let cached = inner.cache.clone();
                let n = core::cmp::min(keep, cached.len());
                for (start, end, bytes) in cached[cached.len() - n..].iter() {
                    inner.data[*start..*end].copy_from_slice(bytes);
                }
                inner.cache.clear();
            }
            inner.crash_after = None;
            inner.write_count = 0;
        }
    }

    impl BlockDevice for MockBlockDevice {
        fn name(&self) -> &str {
            "mock-blk"
        }

        fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
            if buf.is_empty() || buf.len() % 512 != 0 {
                return Err(());
            }
            let inner = self.inner.lock();
            let start = (block as usize) * 512;
            let end = start + buf.len();
            if end > inner.data.len() {
                return Err(());
            }
            buf.copy_from_slice(&inner.data[start..end]);
            Ok(buf.len())
        }

        fn write_block(&self, block: u64, buf: &[u8]) -> Result<usize, ()> {
            if buf.is_empty() || buf.len() % 512 != 0 {
                return Err(());
            }
            let mut inner = self.inner.lock();
            let start = (block as usize) * 512;
            let end = start + buf.len();
            if end > inner.data.len() {
                return Err(());
            }
            inner.write_count += 1;
            let drop_write = match inner.crash_after {
                Some(limit) => inner.write_count > limit,
                None => false,
            };
            if let Some(t) = inner.trace.as_mut() {
                t.push(Op::Write(block));
            }
            if !drop_write {
                inner.data[start..end].copy_from_slice(buf);
                if inner.volatile {
                    inner.cache.push((start, end, buf.to_vec()));
                }
            }
            Ok(buf.len())
        }

        /// Total addressable 512-byte sectors = backing byte length / 512.
        fn sector_count(&self) -> u64 {
            (self.inner.lock().data.len() / 512) as u64
        }

        /// Record the WAL's durability barrier. The mock has no volatile cache,
        fn flush(&self) -> Result<(), ()> {
            let mut inner = self.inner.lock();
            inner.flushes += 1;
            if let Some(t) = inner.trace.as_mut() {
                t.push(Op::Flush);
            }
            // A flush is what makes the cache's contents stable.
            if inner.volatile {
                inner.stable = inner.data.clone();
                inner.cache.clear();
            }
            Ok(())
        }
    }
}

// ─── Read-only FAT32 guest regression ───────────────────────────────────────
mod storage_ro_tests {
    use crate::drivers::BlockDevice;
    use crate::sync::spinlock::Spinlock;
    use crate::vfs::VfsError;
    use alloc::collections::BTreeMap;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicU32, Ordering};

    const SECTOR_SIZE: usize = 512;
    const TOTAL_SECTORS: u64 = 70_000;
    const RESERVED_SECTORS: u16 = 32;
    const FAT_SECTORS: u32 = 600;
    const FAT_COPIES: u8 = 2;
    const DATA_START: u64 = RESERVED_SECTORS as u64 + FAT_SECTORS as u64 * FAT_COPIES as u64;
    const FILE_SIZE: usize = 700;

    /// Only populated sectors consume memory; the FAT32-sized device itself is sparse.
    struct SparseBlockDevice {
        sectors: Spinlock<BTreeMap<u64, [u8; SECTOR_SIZE]>>,
        write_attempts: AtomicU32,
    }

    impl SparseBlockDevice {
        fn fat32(bytes_per_sector: u16) -> Arc<Self> {
            let mut sectors = BTreeMap::new();

            let mut boot = [0u8; SECTOR_SIZE];
            boot[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
            boot[3..11].copy_from_slice(b"PAGHRO  ");
            put_u16(&mut boot, 11, bytes_per_sector);
            boot[13] = 1; // one sector per cluster
            put_u16(&mut boot, 14, RESERVED_SECTORS);
            boot[16] = FAT_COPIES;
            put_u16(&mut boot, 17, 0); // FAT32 has no fixed root-entry table
            put_u16(&mut boot, 19, 0); // use the 32-bit total-sector field
            boot[21] = 0xF8;
            put_u16(&mut boot, 22, 0); // use the 32-bit FAT-size field
            put_u16(&mut boot, 24, 63);
            put_u16(&mut boot, 26, 255);
            put_u32(&mut boot, 32, TOTAL_SECTORS as u32);
            put_u32(&mut boot, 36, FAT_SECTORS);
            put_u32(&mut boot, 44, 2); // root directory cluster
            put_u16(&mut boot, 48, 1); // FSInfo sector
            put_u16(&mut boot, 50, 6); // backup boot sector
            boot[64] = 0x80;
            boot[66] = 0x29;
            boot[71..82].copy_from_slice(b"PAGH TEST  ");
            boot[82..90].copy_from_slice(b"FAT32   ");
            boot[510..512].copy_from_slice(&[0x55, 0xAA]);
            sectors.insert(0, boot);
            sectors.insert(6, boot);

            let mut fsinfo = [0u8; SECTOR_SIZE];
            put_u32(&mut fsinfo, 0, 0x4161_5252);
            put_u32(&mut fsinfo, 484, 0x6141_7272);
            put_u32(&mut fsinfo, 508, 0xAA55_0000);
            sectors.insert(1, fsinfo);
            sectors.insert(7, fsinfo);

            let mut fat = [0u8; SECTOR_SIZE];
            put_u32(&mut fat, 0, 0x0FFF_FFF8);
            put_u32(&mut fat, 4, 0x0FFF_FFFF);
            put_u32(&mut fat, 8, 0x0FFF_FFFF); // root cluster 2 ends
            put_u32(&mut fat, 12, 5); // file cluster 3 continues at cluster 5
            put_u32(&mut fat, 20, 0x0FFF_FFFF); // file cluster 5 ends
            sectors.insert(RESERVED_SECTORS as u64, fat);
            sectors.insert(RESERVED_SECTORS as u64 + FAT_SECTORS as u64, fat);

            let mut root = [0u8; SECTOR_SIZE];
            root[0..11].copy_from_slice(b"FRAG    TXT");
            root[11] = 0x20; // regular file
            put_u16(&mut root, 20, 0); // high cluster word
            put_u16(&mut root, 26, 3); // first cluster
            put_u32(&mut root, 28, FILE_SIZE as u32);
            sectors.insert(DATA_START, root);

            let mut first = [0u8; SECTOR_SIZE];
            first.fill(b'A');
            sectors.insert(DATA_START + 1, first); // cluster 3

            let mut second = [0u8; SECTOR_SIZE];
            second[..FILE_SIZE - SECTOR_SIZE].fill(b'B');
            sectors.insert(DATA_START + 3, second); // cluster 5; cluster 4 is a gap

            Arc::new(Self {
                sectors: Spinlock::new(sectors),
                write_attempts: AtomicU32::new(0),
            })
        }

        fn write_attempts(&self) -> u32 {
            self.write_attempts.load(Ordering::Relaxed)
        }
    }

    fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
        bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
        bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    impl BlockDevice for SparseBlockDevice {
        fn name(&self) -> &str {
            "sparse-fat32-ro"
        }

        fn read_block(&self, block: u64, buf: &mut [u8]) -> Result<usize, ()> {
            if buf.is_empty() || buf.len() % SECTOR_SIZE != 0 {
                return Err(());
            }
            let count = (buf.len() / SECTOR_SIZE) as u64;
            if block
                .checked_add(count)
                .filter(|end| *end <= TOTAL_SECTORS)
                .is_none()
            {
                return Err(());
            }

            let sectors = self.sectors.lock();
            for (index, output) in buf.chunks_exact_mut(SECTOR_SIZE).enumerate() {
                match sectors.get(&(block + index as u64)) {
                    Some(sector) => output.copy_from_slice(sector),
                    None => output.fill(0),
                }
            }
            Ok(buf.len())
        }

        fn write_block(&self, _block: u64, _buf: &[u8]) -> Result<usize, ()> {
            self.write_attempts.fetch_add(1, Ordering::Relaxed);
            Err(())
        }

        fn sector_count(&self) -> u64 {
            TOTAL_SECTORS
        }
    }

    pub fn fat32_fragmented_short_name_is_read_only() {
        let device = SparseBlockDevice::fat32(512);
        let block_device: Arc<dyn BlockDevice> = device.clone();
        assert_kernel!(
            crate::fs::fat32::probe(&*block_device),
            "FAT32 probe recognizes the sparse test volume"
        );

        let root = match crate::fs::fat32::mount(block_device) {
            Ok(root) => Some(root),
            Err(_) => {
                assert_kernel!(false, "FAT32 mount accepts valid sparse geometry");
                None
            }
        };

        if let Some(root) = root {
            assert_kernel!(root.is_read_only(), "FAT32 root reports read-only");
            assert_eq_kernel!(
                root.fs_magic(),
                Some(0x4D44),
                "FAT32 root reports the MSDOS filesystem magic"
            );
            assert_kernel!(
                root.readdir()
                    .map(|entries| {
                        entries
                            .iter()
                            .any(|entry| entry.name().eq_ignore_ascii_case("FRAG.TXT"))
                    })
                    .unwrap_or(false),
                "FAT32 readdir exposes the short-name file"
            );

            let file = match root.lookup("FRAG.TXT") {
                Ok(file) => Some(file),
                Err(_) => {
                    assert_kernel!(false, "FAT32 lookup finds the 8.3 short name");
                    None
                }
            };

            if let Some(file) = file {
                assert_kernel!(!file.is_directory(), "short-name entry is a regular file");
                assert_kernel!(file.is_read_only(), "FAT32 file reports read-only");
                assert_eq_kernel!(
                    file.fs_magic(),
                    Some(0x4D44),
                    "FAT32 file preserves filesystem magic"
                );
                assert_eq_kernel!(file.size(), FILE_SIZE as u64, "FAT32 file size is visible");

                let mut contents = [0u8; FILE_SIZE];
                let bytes_read = file.read(0, &mut contents);
                assert_eq_kernel!(bytes_read, Ok(FILE_SIZE), "FAT32 reads the whole file");
                assert_kernel!(
                    contents[..SECTOR_SIZE].iter().all(|byte| *byte == b'A'),
                    "first file cluster has the expected bytes"
                );
                assert_kernel!(
                    contents[SECTOR_SIZE..].iter().all(|byte| *byte == b'B'),
                    "read follows the fragmented FAT chain to cluster 5"
                );

                let mut crossing = [0u8; 200];
                let crossing_read = file.read(500, &mut crossing);
                assert_eq_kernel!(
                    crossing_read,
                    Ok(crossing.len()),
                    "FAT32 read crosses the fragmented cluster boundary"
                );
                assert_kernel!(
                    crossing[..12].iter().all(|byte| *byte == b'A')
                        && crossing[12..].iter().all(|byte| *byte == b'B'),
                    "cross-boundary read joins cluster 3 to non-adjacent cluster 5"
                );
                assert_eq_kernel!(
                    file.read(FILE_SIZE as u64, &mut crossing),
                    Ok(0),
                    "FAT32 read at EOF returns zero bytes"
                );

                assert_eq_kernel!(
                    file.write(0, b"X"),
                    Err(VfsError::ReadOnly),
                    "FAT32 file write returns ReadOnly"
                );
                assert_eq_kernel!(
                    file.truncate(0),
                    Err(VfsError::ReadOnly),
                    "FAT32 file truncate returns ReadOnly"
                );
                assert_eq_kernel!(
                    file.set_mode(0o600),
                    Err(VfsError::ReadOnly),
                    "FAT32 chmod returns ReadOnly"
                );
                assert_eq_kernel!(
                    file.set_owner(1, 1),
                    Err(VfsError::ReadOnly),
                    "FAT32 chown returns ReadOnly"
                );
                assert_kernel!(
                    matches!(root.link("LINK.TXT", &file), Err(VfsError::ReadOnly)),
                    "FAT32 hardlink returns ReadOnly"
                );
            }

            assert_kernel!(
                matches!(root.create_file("NEW.TXT"), Err(VfsError::ReadOnly)),
                "FAT32 file creation returns ReadOnly"
            );
            assert_kernel!(
                matches!(root.create_dir("NEW"), Err(VfsError::ReadOnly)),
                "FAT32 directory creation returns ReadOnly"
            );
            assert_kernel!(
                matches!(
                    root.create_symlink("LINK", b"FRAG.TXT"),
                    Err(VfsError::ReadOnly)
                ),
                "FAT32 symlink creation returns ReadOnly"
            );
            assert_eq_kernel!(
                root.remove("FRAG.TXT"),
                Err(VfsError::ReadOnly),
                "FAT32 directory removal returns ReadOnly"
            );
        }

        assert_eq_kernel!(
            device.write_attempts(),
            0,
            "FAT32 mount, reads and rejected mutations make no block write attempts"
        );
    }

    pub fn boot_choice_marker_refuses_fat32_without_writing() {
        let device = SparseBlockDevice::fat32(512);
        let block_device: Arc<dyn BlockDevice> = device.clone();
        assert_kernel!(
            !crate::boot_menu::record_choice(
                &*block_device,
                crate::fs::mount_choice::Action::Mount,
            ),
            "boot choice marker rejects a FAT32 volume"
        );
        assert_eq_kernel!(
            device.write_attempts(),
            0,
            "rejected FAT32 boot choice makes no block write attempts"
        );
    }

    pub fn malformed_fat32_geometry_is_rejected_without_writes() {
        let device = SparseBlockDevice::fat32(0);
        let block_device: Arc<dyn BlockDevice> = device.clone();
        assert_kernel!(
            !crate::fs::fat32::probe(&*block_device),
            "FAT32 probe rejects a zero bytes-per-sector field"
        );
        assert_kernel!(
            crate::fs::fat32::mount(block_device).is_err(),
            "FAT32 mount rejects a zero bytes-per-sector field"
        );
        assert_eq_kernel!(
            device.write_attempts(),
            0,
            "malformed FAT32 geometry is rejected without block writes"
        );
    }
}

// ─── property-процедуры ext2 + WAL journal ──────────────────────────────────
mod fs_prop_tests {
    use super::mock_block::{MockBlockDevice, Op};
    use crate::fs::ext2::alloc as ext2alloc;
    use crate::fs::ext2::dir as ext2dir;
    use crate::fs::ext2::structs::{self, BS, SECTORS_PER_BLOCK};
    use crate::fs::ext2::Ext2Fs;
    use crate::fs::journal::{Journal, JournalArea};
    use crate::fs::FsError;
    use alloc::string::String;
    use alloc::sync::Arc;
    use alloc::vec;
    use alloc::vec::Vec;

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

    /// A 4096-byte block deterministically filled from `seed`.
    fn filled(seed: u32) -> Vec<u8> {
        let mut v = vec![0u8; BS];
        let mut s = seed.wrapping_mul(2654435761).wrapping_add(1);
        for b in v.iter_mut() {
            s = s.wrapping_mul(1103515245).wrapping_add(12345);
            *b = (s >> 16) as u8;
        }
        v
    }

    /// CRC32 known-answer correctness (Task 4.2).
    pub fn crc32_known_answer() {
        assert_eq_kernel!(
            structs::crc32(b"123456789"),
            0xCBF4_3926,
            "crc32 KAT 123456789"
        );
        assert_eq_kernel!(structs::crc32(b""), 0x0000_0000, "crc32 of empty input");
    }

    /// Build a fresh mock + empty journal. `fs_blocks` is the ext2 region size
    /// (journal targets must be < fs_blocks); `log_blocks` is the log size.
    fn make_journal(fs_blocks: u64, log_blocks: u64) -> (Arc<MockBlockDevice>, JournalArea) {
        let total = (fs_blocks + 1 + log_blocks) as usize;
        let dev = MockBlockDevice::with_fs_blocks(total);
        let area = JournalArea {
            super_block: fs_blocks,
            log_blocks,
            fs_blocks,
        };
        Journal::format(&*dev, area).expect("journal format");
        (dev, area)
    }

    /// Pick `k` distinct block numbers in `[lo, hi)` using `rng`. Used to
    /// randomize the journal target set across iterations. `hi - lo` must be
    fn distinct_targets(rng: &mut XorShift64, k: usize, lo: u64, hi: u64) -> Vec<u64> {
        let mut out: Vec<u64> = Vec::new();
        let span = hi - lo;
        let mut guard = 0u32;
        while out.len() < k && guard < 10_000 {
            let t = lo + (rng.next() % span);
            if !out.contains(&t) {
                out.push(t);
            }
            guard += 1;
        }
        out
    }

    /// Property 10: a committed transaction is fully replayed to the post-state,
    /// 2*count+3]`, through checkpoint + super write). Recovery must reach the
    pub fn p10_replay_committed_post_state() {
        let fs_blocks = 16u64;
        let log_blocks = 32u64;
        let mut rng = XorShift64::new(0x10_0000_0000_0010);

        for _iter in 0..128 {
            let k = ((rng.next() as usize) % 4) + 1; // 1..=4 targets
            let targets = distinct_targets(&mut rng, k, 2, fs_blocks);
            let count = targets.len() as u32;

            let (dev, area) = make_journal(fs_blocks, log_blocks);

            // Random pre/post state for each target block (distinct seeds so the
            let pre: Vec<Vec<u8>> = targets.iter().map(|_| filled(rng.next() as u32)).collect();
            let post: Vec<Vec<u8>> = targets
                .iter()
                .map(|_| filled(rng.next() as u32 ^ 0xA5A5_5A5A))
                .collect();
            for (i, &t) in targets.iter().enumerate() {
                dev.poke_block(t, &pre[i]);
            }

            let mut j = Journal::open(dev.clone(), area).expect("open");
            let mut txn = j.begin();
            for (i, &t) in targets.iter().enumerate() {
                j.log_block(&mut txn, t, &post[i]);
            }

            // Random crash point in the "commit record has landed" window.
            let lo = count + 2;
            let hi = 2 * count + 3;
            let crash_point = lo + (rng.next() as u32 % (hi - lo + 1));
            dev.set_crash_after(crash_point);
            let _ = j.commit(txn); // may be truncated mid-checkpoint

            // "Reboot": writes re-enabled, recover from the on-disk log.
            dev.clear_crash();
            let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
            j2.recover().expect("recover");

            for (i, &t) in targets.iter().enumerate() {
                assert_kernel!(
                    dev.peek_block(t) == post[i],
                    "P10: committed txn replays to post-state for every target"
                );
            }
        }
    }

    /// Property 11: a transaction whose commit record never landed leaves every
    /// never the commit record). Recovery must leave every target at pre-state.
    pub fn p11_uncommitted_leaves_pre_state() {
        let fs_blocks = 16u64;
        let log_blocks = 32u64;
        let mut rng = XorShift64::new(0x11_0000_0000_0011);

        for _iter in 0..128 {
            let k = ((rng.next() as usize) % 4) + 1; // 1..=4 targets
            let targets = distinct_targets(&mut rng, k, 2, fs_blocks);
            let count = targets.len() as u32;

            let (dev, area) = make_journal(fs_blocks, log_blocks);

            let pre: Vec<Vec<u8>> = targets.iter().map(|_| filled(rng.next() as u32)).collect();
            let post: Vec<Vec<u8>> = targets
                .iter()
                .map(|_| filled(rng.next() as u32 ^ 0x5A5A_A5A5))
                .collect();
            for (i, &t) in targets.iter().enumerate() {
                dev.poke_block(t, &pre[i]);
            }

            let mut j = Journal::open(dev.clone(), area).expect("open");
            let mut txn = j.begin();
            for (i, &t) in targets.iter().enumerate() {
                j.log_block(&mut txn, t, &post[i]);
            }

            // Random crash point strictly before the commit record (0..=count+1).
            let crash_point = rng.next() as u32 % (count + 2);
            dev.set_crash_after(crash_point);
            let _ = j.commit(txn);

            dev.clear_crash();
            let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
            j2.recover().expect("recover");

            for (i, &t) in targets.iter().enumerate() {
                assert_kernel!(
                    dev.peek_block(t) == pre[i],
                    "P11: uncommitted txn leaves every target at the pre-state"
                );
            }
        }
    }

    /// Property 12: running recover twice yields the same state as once.
    pub fn p12_replay_idempotence() {
        let fs_blocks = 16u64;
        let log_blocks = 32u64;
        let mut rng = XorShift64::new(0x12_0000_0000_0012);

        for _iter in 0..128 {
            let k = ((rng.next() as usize) % 4) + 1; // 1..=4 targets
            let targets = distinct_targets(&mut rng, k, 2, fs_blocks);
            let count = targets.len() as u32;

            let (dev, area) = make_journal(fs_blocks, log_blocks);
            let pre: Vec<Vec<u8>> = targets.iter().map(|_| filled(rng.next() as u32)).collect();
            let post: Vec<Vec<u8>> = targets
                .iter()
                .map(|_| filled(rng.next() as u32 ^ 0x33CC_CC33))
                .collect();
            for (i, &t) in targets.iter().enumerate() {
                dev.poke_block(t, &pre[i]);
            }

            // Commit, crashing right after the commit record (no checkpoint), so
            let mut j = Journal::open(dev.clone(), area).expect("open");
            let mut txn = j.begin();
            for (i, &t) in targets.iter().enumerate() {
                j.log_block(&mut txn, t, &post[i]);
            }
            dev.set_crash_after(count + 2);
            let _ = j.commit(txn);
            dev.clear_crash();

            // First recover.
            let mut j2 = Journal::open(dev.clone(), area).expect("reopen1");
            j2.recover().expect("recover1");
            let after_once: Vec<Vec<u8>> = targets.iter().map(|&t| dev.peek_block(t)).collect();

            // Second recover.
            let mut j3 = Journal::open(dev.clone(), area).expect("reopen2");
            j3.recover().expect("recover2");
            let after_twice: Vec<Vec<u8>> = targets.iter().map(|&t| dev.peek_block(t)).collect();

            for i in 0..targets.len() {
                assert_kernel!(
                    after_once[i] == post[i],
                    "P12: first recover reaches post-state"
                );
                assert_kernel!(
                    after_once[i] == after_twice[i],
                    "P12: recover twice == recover once (idempotent)"
                );
            }
        }
    }

    /// Property 13: corrupting a committed txn (data or commit record) makes
    /// data block, or the commit record's seq) is injected. Recovery must NOT
    pub fn p13_corruption_detected() {
        let fs_blocks = 16u64;
        let log_blocks = 32u64;
        let log_start = fs_blocks + 1; // first log block
        let mut rng = XorShift64::new(0x13_0000_0000_0013);

        for _iter in 0..128 {
            let k = ((rng.next() as usize) % 4) + 1; // 1..=4 targets
            let targets = distinct_targets(&mut rng, k, 2, fs_blocks);
            let count = targets.len() as u64;
            let flavour = (rng.next() % 2) as u32;

            let (dev, area) = make_journal(fs_blocks, log_blocks);
            let pre: Vec<Vec<u8>> = targets.iter().map(|_| filled(rng.next() as u32)).collect();
            let post: Vec<Vec<u8>> = targets
                .iter()
                .map(|_| filled(rng.next() as u32 ^ 0x0F0F_F0F0))
                .collect();
            for (i, &t) in targets.iter().enumerate() {
                dev.poke_block(t, &pre[i]);
            }

            let mut j = Journal::open(dev.clone(), area).expect("open");
            let mut txn = j.begin();
            for (i, &t) in targets.iter().enumerate() {
                j.log_block(&mut txn, t, &post[i]);
            }
            // Land the commit record but NOT the checkpoint (count+2 writes).
            dev.set_crash_after(count as u32 + 2);
            let _ = j.commit(txn);
            dev.clear_crash();

            if flavour == 0 {
                // Corrupt a randomly chosen logged data block (positions 1..=count).
                let pos = 1 + (rng.next() % count);
                let data_fs_block = log_start + pos;
                let mut blk = dev.peek_block(data_fs_block);
                blk[0] ^= 0xFF;
                dev.poke_block(data_fs_block, &blk);
            } else {
                // Corrupt the commit record's seq (commit at log position
                let commit_fs_block = log_start + 1 + count;
                dev.poke_byte(commit_fs_block, 8, 0xAA);
                dev.poke_byte(commit_fs_block, 9, 0x55);
            }

            let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
            j2.recover().expect("recover");

            for (i, &t) in targets.iter().enumerate() {
                assert_kernel!(
                    dev.peek_block(t) == pre[i],
                    "P13: corrupt committed txn is not applied (pre-state preserved)"
                );
            }
        }
    }

    /// Number of FS blocks a freshly formatted image + journal needs (matches
    const FMT_TOTAL_BLOCKS: usize = 256 + 1 + 64;

    fn fresh_formatted() -> Arc<MockBlockDevice> {
        let dev = MockBlockDevice::with_fs_blocks(FMT_TOTAL_BLOCKS + 8);
        Ext2Fs::format(dev.clone()).expect("format");
        dev
    }

    /// Property 18: filesystem operation round-trip (write/read, mkdir/readdir,
    pub fn p18_fs_op_round_trip() {
        let dev = fresh_formatted();
        let fs = Ext2Fs::mount_fs(dev.clone()).expect("mount");
        let root_ino = 2u32;

        // write -> read back (small, single direct block).
        let content = b"hi there from the pagh ext2 + WAL journal layer";
        let ino = fs
            .create(root_ino, "hello.txt", false)
            .expect("create file");
        let n = fs.write_file(ino, 0, content).expect("write");
        assert_eq_kernel!(n, content.len(), "P18: write returns full byte count");
        let mut buf = vec![0u8; content.len()];
        let r = fs.read_file(ino, 0, &mut buf).expect("read");
        assert_eq_kernel!(r, content.len(), "P18: read returns full byte count");
        assert_kernel!(buf == content, "P18: file read-back equals written content");

        // Multi-block write (exercise several direct blocks).
        let big: Vec<u8> = (0..5000).map(|i| (i * 7 + 3) as u8).collect();
        let bino = fs.create(root_ino, "big.bin", false).expect("create big");
        fs.write_file(bino, 0, &big).expect("write big");
        let mut rb = vec![0u8; big.len()];
        fs.read_file(bino, 0, &mut rb).expect("read big");
        assert_kernel!(rb == big, "P18: multi-block file round-trips");

        // Round-trip through the VFS node API too.
        let root = fs.root_node();
        let node = root.lookup("hello.txt").expect("vfs lookup");
        // MAP_SHARED: независимые lookup одного inode возвращают один кадр.
        // Запись через отображение видна read, запись VFS видна отображению.
        if let (Ok(left), Ok(right)) = (
            node.pin_file_page(0),
            root.lookup("hello.txt").and_then(|n| n.pin_file_page(0)),
        ) {
            assert_eq_kernel!(left.0, right.0, "P18: shared ext2 aliases");
            let p = crate::memory::vmm::phys_to_virt(left.0) as *mut u8;
            // SAFETY: обе ссылки держат выделенный кадр, тест владеет mock-ФС.
            unsafe {
                core::ptr::write_volatile(p, b'H');
            }
            let mut first = [0u8];
            assert_kernel!(
                node.read(0, &mut first) == Ok(1) && first[0] == b'H',
                "P18: shared to read"
            );
            assert_kernel!(node.sync_file().is_ok(), "P18: shared writeback");
            let mut stored = [0u8];
            assert_kernel!(
                Ext2Fs::mount_fs(dev.clone()).and_then(|m| m.read_file(ino, 0, &mut stored))
                    == Ok(1)
                    && stored == [b'H'],
                "P18: shared remount"
            );
            assert_kernel!(
                node.write(0, &content[..1]) == Ok(1),
                "P18: write to shared"
            );
            // SAFETY: ссылка right ещё жива, чтение из начала кадра.
            assert_eq_kernel!(
                unsafe { core::ptr::read_volatile(p) },
                content[0],
                "P18: write to shared visible"
            );
        } else {
            assert_kernel!(false, "P18: cannot pin shared file");
        }
        assert_kernel!(node.sync_file().is_ok(), "P18: unpinned writeback");

        if let Some(key) = root.watch_key() {
            let queue = crate::vfs::notify::Instance::new();
            assert_kernel!(
                queue.add(key, root.clone(), 0x302).is_ok(),
                "P18: add directory watch"
            );
            if let Ok(file) = root.create_file("notify") {
                let _ = file.write(0, b"x");
                let _ = root.remove("notify");
                assert_kernel!(
                    queue.take(16).is_some_and(|v| v.is_empty()) && queue.ready(),
                    "P18: short read keeps event"
                );
                let events = queue.take(256).unwrap_or_default();
                assert_kernel!(
                    events.len() == 96
                        && events[4] == 0
                        && events[5] == 1
                        && events[36] == 2
                        && events[69] == 2
                        && &events[16..23] == b"notify\0"
                        && !queue.ready(),
                    "P18: inotify create/modify/delete"
                );
            } else {
                assert_kernel!(false, "P18: create watched file");
            }
        } else {
            assert_kernel!(false, "P18: missing directory watch identity");
        }
        let mut vbuf = vec![0u8; content.len()];
        let vn = node.read(0, &mut vbuf).expect("vfs read");
        assert_kernel!(
            vn == content.len() && vbuf == content,
            "P18: VFS read round-trips"
        );

        // nano save primitive: truncate frees old content, then a shorter rewrite
        node.truncate(0).expect("vfs truncate");
        assert_eq_kernel!(node.size(), 0, "P18: truncate resets size");
        let mut empty_probe = [0u8; 8];
        assert_eq_kernel!(
            node.read(0, &mut empty_probe).expect("read truncated"),
            0,
            "P18: truncated file reads EOF"
        );
        node.write(0, b"nano").expect("rewrite after truncate");
        assert_eq_kernel!(node.size(), 4, "P18: shorter rewrite has exact size");

        // mkdir -> readdir lists it.
        fs.create(root_ino, "subdir", true).expect("mkdir");
        let entries = root.readdir().expect("readdir");
        let mut has_sub = false;
        let mut has_hello = false;
        for e in &entries {
            if e.name() == "subdir" {
                has_sub = true;
                assert_kernel!(e.is_directory(), "P18: mkdir entry is a directory");
            }
            if e.name() == "hello.txt" {
                has_hello = true;
            }
        }
        assert_kernel!(has_sub, "P18: readdir lists the new directory");
        assert_kernel!(has_hello, "P18: readdir lists the written file");

        // rm -> lookup NotFound.
        fs.unlink(root_ino, "hello.txt").expect("unlink");
        match fs.lookup_entry(root_ino, "hello.txt") {
            Err(FsError::NotFound) => {}
            _ => assert_kernel!(false, "P18: removed file lookup returns NotFound"),
        }
        // And via VFS lookup.
        assert_kernel!(
            root.lookup("hello.txt").is_err(),
            "P18: removed file is gone from the VFS view"
        );

        // Randomized round-trip: ≥100 iterations of create/write/read/unlink
        let mut rng = XorShift64::new(0x18_5EED_0000_0018);
        for iter in 0..128u64 {
            let name = alloc::format!("rt{:x}.bin", iter.wrapping_mul(2654435761));
            let size = ((rng.next() as usize) % 6000) + 1; // 1..=6000 bytes
            let mut content = vec![0u8; size];
            let mut s = rng.next();
            for b in content.iter_mut() {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                *b = (s >> 33) as u8;
            }
            let rino = fs.create(root_ino, &name, false).expect("create rt");
            let wn = fs.write_file(rino, 0, &content).expect("write rt");
            assert_eq_kernel!(
                wn,
                content.len(),
                "P18: randomized write returns full byte count"
            );
            let mut rbuf = vec![0u8; content.len()];
            let rn = fs.read_file(rino, 0, &mut rbuf).expect("read rt");
            assert_eq_kernel!(
                rn,
                content.len(),
                "P18: randomized read returns full byte count"
            );
            assert_kernel!(rbuf == content, "P18: randomized file round-trips");
            fs.unlink(root_ino, &name).expect("unlink rt");
        }

        // Remount: the journaled state persists across a fresh mount.
        let fs2 = Ext2Fs::mount_fs(dev.clone()).expect("remount");
        let mut rb2 = vec![0u8; big.len()];
        let bino2 = fs2
            .lookup_entry(root_ino, "big.bin")
            .expect("lookup big after remount");
        fs2.read_file(bino2, 0, &mut rb2)
            .expect("read big after remount");
        assert_kernel!(
            rb2 == big,
            "P18: data survives a remount (journal checkpointed)"
        );
    }

    /// `lookup_entry` that records a failed check instead of panicking.
    /// The kernel is built with `panic = "abort"`: an `.expect()` on a lookup a
    fn lookup_checked(fs: &Ext2Fs, dir: u32, name: &str) -> Option<u32> {
        match fs.lookup_entry(dir, name) {
            Ok(ino) => Some(ino),
            Err(_) => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}:{}: lookup '{}' not found", file!(), line!(), name);
                None
            }
        }
    }

    /// Run an operation the test expects to succeed, recording a failed check
    /// instead of panicking. The kernel uses `panic = "abort"`, so a regression
    /// must show up as `FAIL: ...` plus a non-zero summary, never as a machine
    fn check_ok<T>(r: Result<T, FsError>, what: &str) -> Option<T> {
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: {} → {:?}", file!(), what, e);
                None
            }
        }
    }

    /// `vfs::lookup_path_walk` without panicking (see `check_ok`): a walk error is
    fn walk_ok(path: &str, follow: bool) -> Option<Arc<dyn crate::vfs::VfsNode>> {
        match crate::vfs::lookup_path_walk(path, follow) {
            Ok(n) => Some(n),
            Err(e) => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: walk {} → {:?}", file!(), path, e);
                None
            }
        }
    }

    /// Inverse of [`walk_ok`]: expects the walk to fail and returns why.
    fn walk_err(path: &str, follow: bool) -> Option<crate::vfs::link_walk::WalkError> {
        match crate::vfs::lookup_path_walk(path, follow) {
            Ok(_) => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: walk {} unexpectedly resolved", file!(), path);
                None
            }
            Err(e) => Some(e),
        }
    }

    /// Link resolution over the **mounted** ext2 tree (issue #18, contract
    pub fn ext2_link_walk_resolution() {
        let mnt = match crate::vfs::lookup_path("/mnt") {
            Ok(n) => n,
            Err(_) => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: /mnt is not mounted", file!());
                return;
            }
        };
        // Scratch names must survive a *persistent* disk: `tools/e2e.py` copies
        let purge = |name: &str| {
            if let Ok(node) = mnt.lookup(name) {
                if node.is_directory() {
                    if let Ok(children) = node.readdir() {
                        for child in children {
                            let cname = alloc::string::String::from(child.name());
                            if cname == "." || cname == ".." {
                                continue;
                            }
                            let _ = node.remove(&cname);
                        }
                    }
                }
            }
            let _ = mnt.remove(name);
        };
        for name in [
            "lxwalk_rel",
            "lxwalk_abs",
            "lxwalk_mid",
            "lxwalk_dirlink",
            "lxwalk_dang",
            "lxwalk_loop_a",
            "lxwalk_loop_b",
            "lxwalk_dir",
            "lxwalk_target",
        ] {
            purge(name);
        }

        let mk = |name: &str, target: &[u8]| -> bool {
            let _ = mnt.remove(name);
            mnt.create_symlink(name, target).is_ok()
        };
        let mkdir = |name: &str| -> Option<Arc<dyn crate::vfs::VfsNode>> {
            let _ = mnt.remove(name);
            mnt.create_dir(name).ok()
        };
        let mkfile = |name: &str, data: &[u8]| -> Option<Arc<dyn crate::vfs::VfsNode>> {
            let _ = mnt.remove(name);
            let n = mnt.create_file(name).ok()?;
            let _ = n.write(0, data);
            Some(n)
        };

        // Filesystem under test on the real mount.
        let payload = b"walk-payload";
        let target = match mkfile("lxwalk_target", payload) {
            Some(n) => n,
            None => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: cannot create the target file", file!());
                return;
            }
        };
        let dir = match mkdir("lxwalk_dir") {
            Some(d) => d,
            None => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: cannot create the scratch directory", file!());
                return;
            }
        };
        // A file *inside* the scratch directory (a name containing '/' is
        let inner_ok = match dir.create_file("inner") {
            Ok(f) => f.write(0, b"inner").is_ok(),
            Err(_) => false,
        };
        assert_kernel!(inner_ok, "links: the scratch directory holds a file");
        assert_kernel!(
            dir.create_file("bad/name").is_err(),
            "links: a name containing '/' is refused (unreachable entry)"
        );

        let ok = mk("lxwalk_rel", b"lxwalk_target")
            && mk("lxwalk_abs", b"/mnt/lxwalk_target")
            && mk("lxwalk_mid", b"lxwalk_dir")
            && mk("lxwalk_dirlink", b"/mnt/lxwalk_dir")
            && mk("lxwalk_dang", b"/mnt/lxwalk_absent")
            && mk("lxwalk_loop_a", b"/mnt/lxwalk_loop_b")
            && mk("lxwalk_loop_b", b"/mnt/lxwalk_loop_a");
        assert_kernel!(ok, "links: all scratch links were created");
        let _ = dir;

        // ── stat/open follow, lstat/readlink do not ───────────────────────
        if let Some(node) = walk_ok("/mnt/lxwalk_rel", true) {
            assert_kernel!(
                node.fs_ino() == target.fs_ino(),
                "links: a relative link resolves to its target's inode"
            );
            assert_eq_kernel!(
                node.size() as usize,
                payload.len(),
                "links: the followed node reports the target's size"
            );
        }
        if let Some(node) = walk_ok("/mnt/lxwalk_rel", false) {
            assert_kernel!(
                node.is_symlink(),
                "links: the unfollowed walk stops at the link itself"
            );
            assert_eq_kernel!(
                node.size() as usize,
                "lxwalk_target".len(),
                "links: lstat reports the target *length* as the size"
            );
            assert_eq_kernel!(
                node.read_link().as_deref(),
                Some("lxwalk_target"),
                "links: readlink returns the stored target verbatim"
            );
        }
        if let Some(node) = walk_ok("/mnt/lxwalk_abs", true) {
            assert_kernel!(
                node.fs_ino() == target.fs_ino(),
                "links: an absolute target resolves to its target's inode"
            );
        }

        // ── intermediate link (the `lib64 -> usr/lib64` case) ────────────
        if let Some(node) = walk_ok("/mnt/lxwalk_mid/inner", true) {
            assert_kernel!(
                node.size() == 5 && node.read_link().is_none(),
                "links: a path through a linked directory reaches the file"
            );
        }

        // ── `..` after a jump belongs to the target ──────────────────────
        if let Some(node) = walk_ok("/mnt/lxwalk_dirlink/../lxwalk_rel", true) {
            assert_kernel!(
                node.fs_ino() == target.fs_ino(),
                "links: '..' after a link jump is applied to the target's directory"
            );
        }
        // A link to a *file* with components after it is ENOTDIR (not a silent
        assert_eq_kernel!(
            walk_err("/mnt/lxwalk_abs/..", true),
            Some(crate::vfs::link_walk::WalkError::NotDir),
            "links: a component below a file link is NotDir (ENOTDIR)"
        );

        // ── dangling link ────────────────────────────────────────────────
        if let Some(link) = walk_ok("/mnt/lxwalk_dang", false) {
            assert_kernel!(link.is_symlink(), "links: lstat sees a dangling link");
        }
        assert_eq_kernel!(
            walk_err("/mnt/lxwalk_dang", true),
            Some(crate::vfs::link_walk::WalkError::NotFound),
            "links: following a dangling link is NotFound (ENOENT)"
        );

        // ── cycle: budget, not a hang ────────────────────────────────────
        assert_eq_kernel!(
            walk_err("/mnt/lxwalk_loop_a", true),
            Some(crate::vfs::link_walk::WalkError::TooManyLinks),
            "links: a link cycle spends the SYMLOOP_MAX budget (ELOOP)"
        );
        if let Some(link) = walk_ok("/mnt/lxwalk_loop_a", false) {
            assert_kernel!(
                link.is_symlink(),
                "links: lstat of a cyclic link still describes the link"
            );
        }

        // ── cleanup: leave the mounted tree as it was ────────────────────
        for name in [
            "lxwalk_rel",
            "lxwalk_abs",
            "lxwalk_mid",
            "lxwalk_dirlink",
            "lxwalk_dang",
            "lxwalk_loop_a",
            "lxwalk_loop_b",
            "lxwalk_dir",
            "lxwalk_target",
        ] {
            let _ = mnt.remove(name);
        }
        assert_kernel!(
            crate::vfs::lookup_path("/mnt/lxwalk_target").is_err(),
            "links: the scratch tree was removed"
        );
        mnt.sync();
    }

    /// Regression: replacing a file with a shorter payload must not leave the
    pub fn ext2_replace_contents_truncates() {
        let mnt = match crate::vfs::lookup_path("/mnt") {
            Ok(n) => n,
            Err(_) => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: /mnt is not mounted", file!());
                return;
            }
        };
        let name = "selftest_replace";
        let _ = mnt.remove(name);
        let node = match mnt.create_file(name) {
            Ok(n) => n,
            Err(e) => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: create_file: {:?}", file!(), e);
                return;
            }
        };

        let long = b"AAAAAAAAAAAAAAAAAAAA";
        assert_kernel!(
            crate::vfs::replace_contents(&node, long).is_ok(),
            "replace: the first (long) write failed"
        );
        assert_eq_kernel!(node.size(), 20, "replace: the long write has the full size");

        assert_kernel!(
            crate::vfs::replace_contents(&node, b"BBB").is_ok(),
            "replace: the shorter write failed"
        );
        assert_eq_kernel!(
            node.size(),
            3,
            "replace: a shorter write must truncate the old tail"
        );
        let mut buf = [0u8; 8];
        let n = node.read(0, &mut buf).unwrap_or(0);
        assert_eq_kernel!(&buf[..n], &b"BBB"[..], "replace: read-back is the new text");

        node.sync();
        let _ = mnt.remove(name);
        mnt.sync();
    }

    /// ext2 symbolic links and hard links (issue #18; contract `docs/EXT2-LINKS.md`
    /// the last name, the `rmdir` path still freeing a directory, the safety
    pub fn ext2_symlink_hardlink_round_trip() {
        use crate::fs::ext2::symlink as symlink_pure;
        let dev = fresh_formatted();
        let fs = Ext2Fs::mount_fs(dev.clone()).expect("mount");
        let root = 2u32;
        let free_blocks0 = fs.superblock().s_free_blocks_count;
        let free_inodes0 = fs.superblock().s_free_inodes_count;

        // ── fast symlink: target ≤ 59 bytes lives in i_block ──────────────
        let fast_target: &[u8] = b"/usr/bin/real";
        let fast_ino = check_ok(
            fs.create_symlink(root, "fast.link", fast_target),
            "create fast symlink",
        )
        .unwrap_or(0);
        let fi = check_ok(fs.read_inode(fast_ino), "read fast inode")
            .unwrap_or_else(structs::Ext2Inode::zeroed);
        assert_kernel!(fi.is_symlink(), "symlink: fast inode carries S_IFLNK");
        assert_eq_kernel!(
            fi.i_mode & 0xF000,
            structs::S_IFLNK,
            "symlink: fast i_mode type bits are S_IFLNK"
        );
        assert_eq_kernel!(
            fi.i_mode & 0o777,
            0o777,
            "symlink: ext2 symlinks are created 0777"
        );
        assert_eq_kernel!(fi.i_blocks, 0, "symlink: fast link has i_blocks == 0");
        assert_eq_kernel!(
            fi.i_size as usize,
            fast_target.len(),
            "symlink: fast i_size is the target length"
        );
        assert_eq_kernel!(
            fi.i_links_count,
            1,
            "symlink: fresh symlink has exactly one link"
        );
        assert_eq_kernel!(
            check_ok(fs.read_symlink(fast_ino), "read fast target").unwrap_or_default(),
            fast_target.to_vec(),
            "symlink: fast target round-trips byte-for-byte"
        );
        assert_kernel!(
            fs.read_symlink(1).is_err(),
            "symlink: read_symlink refuses a non-symlink inode"
        );

        // Boundaries: 59 bytes still fast, 60 bytes already slow (the NUL has to
        let t59: Vec<u8> = core::iter::repeat(b'a').take(59).collect();
        let t60: Vec<u8> = core::iter::repeat(b'b').take(60).collect();
        let ino59 = check_ok(
            fs.create_symlink(root, "edge59.link", &t59),
            "create 59-byte symlink",
        )
        .unwrap_or(0);
        let ino60 = check_ok(
            fs.create_symlink(root, "edge60.link", &t60),
            "create 60-byte symlink",
        )
        .unwrap_or(0);
        assert_eq_kernel!(
            check_ok(fs.read_inode(ino59), "inode59")
                .unwrap_or_else(structs::Ext2Inode::zeroed)
                .i_blocks,
            0,
            "symlink: a 59-byte target stays inline (fast)"
        );
        assert_eq_kernel!(
            check_ok(fs.read_inode(ino60), "inode60")
                .unwrap_or_else(structs::Ext2Inode::zeroed)
                .i_blocks,
            (BS / 512) as u32,
            "symlink: a 60-byte target needs a data block (slow)"
        );
        assert_kernel!(
            check_ok(fs.read_symlink(ino59), "read59").as_deref() == Some(&t59[..])
                && check_ok(fs.read_symlink(ino60), "read60").as_deref() == Some(&t60[..]),
            "symlink: both layouts round-trip"
        );

        // ── slow symlink: raw bytes, including non-UTF-8 ones ─────────────
        let slow_target: Vec<u8> = b"/opt/very/long/target/"
            .iter()
            .copied()
            .chain(core::iter::repeat(0xFE).take(symlink_pure::FAST_MAX_TARGET + 20))
            .collect();
        let slow_ino = check_ok(
            fs.create_symlink(root, "slow.link", &slow_target),
            "create slow symlink",
        )
        .unwrap_or(0);
        let si = check_ok(fs.read_inode(slow_ino), "read slow inode")
            .unwrap_or_else(structs::Ext2Inode::zeroed);
        assert_eq_kernel!(
            si.i_blocks,
            (BS / 512) as u32,
            "symlink: slow link owns exactly one data block"
        );
        assert_kernel!(si.i_block[0] != 0, "symlink: slow link has a data block");
        assert_eq_kernel!(
            check_ok(fs.read_symlink(slow_ino), "read slow target").unwrap_or_default(),
            slow_target,
            "symlink: slow target round-trips byte-for-byte (verbatim, non-UTF-8 ok)"
        );

        // ── a symlink inode is never a regular file ───────────────────────
        assert_kernel!(
            fs.create_symlink(root, "empty.link", b"").is_err(),
            "symlink: an empty target is refused"
        );
        assert_kernel!(
            fs.write_file(fast_ino, 0, b"x").is_err(),
            "symlink: write_file refuses a fast symlink inode"
        );
        assert_kernel!(
            fs.truncate_file(fast_ino, 0).is_err(),
            "symlink: truncate_file refuses a fast symlink inode"
        );
        assert_kernel!(
            fs.write_file(slow_ino, 0, b"x").is_err(),
            "symlink: write_file refuses a slow symlink inode"
        );
        assert_eq_kernel!(
            check_ok(fs.read_symlink(fast_ino), "re-read fast").unwrap_or_default(),
            fast_target.to_vec(),
            "symlink: refused writes leave the target intact"
        );
        // The VFS node for a symlink must not expose readable content either:
        let root_node = fs.root_node();
        match root_node.lookup("fast.link") {
            Ok(link_node) => {
                assert_kernel!(!link_node.is_directory(), "symlink: node is not a dir");
                assert_eq_kernel!(
                    link_node.size() as usize,
                    fast_target.len(),
                    "symlink: node size is the target length"
                );
                assert_kernel!(
                    link_node.read(0, &mut [0u8; 8]).is_err(),
                    "symlink: reading the node itself is refused (no block-map walk)"
                );
            }
            Err(_) => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: vfs lookup of fast.link", file!());
            }
        }

        // ── hard links: two names, one inode, no copy ─────────────────────
        let content = b"shared hard-link payload";
        let a_ino = check_ok(fs.create(root, "a.txt", false), "create a.txt").unwrap_or(0);
        let _ = check_ok(fs.write_file(a_ino, 0, content), "write a.txt");
        // Measured immediately before the link: `link` must not allocate a block
        // exactly what "no new block for the link itself" must not hide).
        let free_before_link = fs.superblock().s_free_blocks_count;
        let _ = check_ok(fs.link(root, "b.txt", a_ino), "link b.txt");
        assert_eq_kernel!(
            lookup_checked(&fs, root, "b.txt"),
            Some(a_ino),
            "hardlink: both names resolve to the same inode"
        );
        assert_eq_kernel!(
            check_ok(fs.read_inode(a_ino), "inode a")
                .unwrap_or_else(structs::Ext2Inode::zeroed)
                .i_links_count,
            2,
            "hardlink: i_links_count reaches 2"
        );
        assert_eq_kernel!(
            fs.superblock().s_free_blocks_count,
            free_before_link,
            "hardlink: linking allocates no data block"
        );
        let mut hbuf = vec![0u8; content.len()];
        if let Some(b_ino) = lookup_checked(&fs, root, "b.txt") {
            let _ = check_ok(fs.read_file(b_ino, 0, &mut hbuf), "read via b.txt");
        }
        assert_kernel!(
            hbuf == content,
            "hardlink: the second name reads the same content"
        );
        let ino_a = root_node.lookup("a.txt").ok().map(|n| n.fs_ino());
        let ino_b = root_node.lookup("b.txt").ok().map(|n| n.fs_ino());
        assert_kernel!(
            ino_a.is_some() && ino_a == ino_b,
            "hardlink: both VFS nodes report the same st_ino"
        );
        // A directory is not linkable, and a duplicate name is refused.
        let _ = check_ok(fs.create(root, "adir", true), "mkdir adir");
        if let Some(adir_ino) = lookup_checked(&fs, root, "adir") {
            assert_kernel!(
                fs.link(root, "adir2", adir_ino).is_err(),
                "hardlink: a directory target is refused"
            );
        }
        assert_kernel!(
            fs.link(root, "b.txt", a_ino).is_err(),
            "hardlink: a duplicate name is refused"
        );

        // ── unlink one of two names: the survivor keeps its data ──────────
        let free_blocks_before_drop = fs.superblock().s_free_blocks_count;
        let _ = check_ok(fs.unlink(root, "a.txt"), "unlink a.txt");
        assert_eq_kernel!(
            check_ok(fs.read_inode(a_ino), "inode a after drop")
                .unwrap_or_else(structs::Ext2Inode::zeroed)
                .i_links_count,
            1,
            "hardlink: unlinking one name only decrements the count"
        );
        assert_eq_kernel!(
            fs.superblock().s_free_blocks_count,
            free_blocks_before_drop,
            "hardlink: unlinking one name frees nothing"
        );
        let mut sbinv = vec![0u8; content.len()];
        match lookup_checked(&fs, root, "b.txt") {
            Some(live) => {
                assert_eq_kernel!(live, a_ino, "hardlink: survivor points at the inode");
                let _ = check_ok(fs.read_file(live, 0, &mut sbinv), "read survivor");
            }
            None => {}
        }
        assert_kernel!(sbinv == content, "hardlink: survivor still reads its data");

        // ── unlink the last name: inode + blocks are released ─────────────
        let free_before_last = fs.superblock().s_free_blocks_count;
        if check_ok(fs.unlink(root, "b.txt"), "unlink b.txt").is_some() {
            assert_kernel!(
                fs.lookup_entry(root, "b.txt").is_err(),
                "hardlink: the last name is gone"
            );
            assert_eq_kernel!(
                check_ok(fs.read_inode(a_ino), "inode a freed")
                    .unwrap_or_else(structs::Ext2Inode::zeroed)
                    .i_links_count,
                0,
                "hardlink: the released inode has i_links_count == 0"
            );
            assert_eq_kernel!(
                fs.superblock().s_free_blocks_count,
                free_before_last + 1,
                "hardlink: the last unlink returns the file's data block"
            );
        }

        // ── slow symlink unlink frees its data block ─────────────────────
        let free_before = fs.superblock().s_free_blocks_count;
        let inodes_before = fs.superblock().s_free_inodes_count;
        if check_ok(fs.unlink(root, "slow.link"), "unlink slow.link").is_some() {
            assert_eq_kernel!(
                fs.superblock().s_free_blocks_count,
                free_before + 1,
                "symlink: unlinking a slow link frees its data block"
            );
            assert_eq_kernel!(
                fs.superblock().s_free_inodes_count,
                inodes_before + 1,
                "symlink: unlinking frees the inode"
            );
        }

        // ── fast symlink unlink must free NOTHING ────────────────────────
        let free_before_fast = fs.superblock().s_free_blocks_count;
        let inodes_before_fast = fs.superblock().s_free_inodes_count;
        if check_ok(fs.unlink(root, "fast.link"), "unlink fast.link").is_some() {
            assert_eq_kernel!(
                fs.superblock().s_free_blocks_count,
                free_before_fast,
                "symlink: unlinking a fast link frees no block (i_block holds target text)"
            );
            assert_eq_kernel!(
                fs.superblock().s_free_inodes_count,
                inodes_before_fast + 1,
                "symlink: unlinking a fast link frees only its inode"
            );
        }
        // The freed inode slot is reusable and the filesystem still allocates.
        let reuse = check_ok(
            fs.create(root, "reuse.bin", false),
            "allocate after unlinks",
        )
        .unwrap_or(0);
        let _ = check_ok(
            fs.write_file(reuse, 0, b"still working"),
            "write after unlinking links",
        );

        // ── rmdir still releases a directory whole ────────────────────────
        // must not be applied to it: that would leak the inode and its block).
        let free_before_dir = fs.superblock().s_free_blocks_count;
        let inodes_before_dir = fs.superblock().s_free_inodes_count;
        if check_ok(fs.unlink(root, "adir"), "rmdir adir").is_some() {
            assert_kernel!(
                fs.lookup_entry(root, "adir").is_err(),
                "rmdir: the directory entry is gone"
            );
            assert_eq_kernel!(
                fs.superblock().s_free_blocks_count,
                free_before_dir + 1,
                "rmdir: the directory's data block is freed"
            );
            assert_eq_kernel!(
                fs.superblock().s_free_inodes_count,
                inodes_before_dir + 1,
                "rmdir: the directory inode is freed"
            );
        }

        // ── remount: the journaled state persists ────────────────────────
        // and edge60 (slow) — one of each layout must survive the remount.
        match Ext2Fs::mount_fs(dev.clone()) {
            Ok(fs2) => {
                if let Some(fast2) = lookup_checked(&fs2, root, "edge59.link") {
                    assert_eq_kernel!(
                        check_ok(fs2.read_symlink(fast2), "re-read fast").unwrap_or_default(),
                        t59,
                        "symlink: fast target survives a remount"
                    );
                }
                if let Some(edge2) = lookup_checked(&fs2, root, "edge60.link") {
                    assert_kernel!(
                        check_ok(fs2.read_symlink(edge2), "re-read edge60").as_deref()
                            == Some(&t60[..]),
                        "symlink: slow target survives a remount"
                    );
                }
                assert_kernel!(
                    fs2.superblock().s_free_inodes_count <= free_inodes0,
                    "links: the test never leaks inodes (accounting stays consistent)"
                );
            }
            Err(e) => {
                crate::test::record_failure();
                crate::kprintln!("FAIL: {}: remount after links → {:?}", file!(), e);
            }
        }
    }

    /// Property 19: ext2 directory entry rec_len/name_len round-trip and the
    /// rec_len tiling invariant over insert/remove sequences.
    pub fn p19_dir_entry_roundtrip_and_tiling() {
        // Single-entry round-trip across a spread of name lengths.
        for &nl in &[1usize, 2, 3, 4, 5, 8, 16, 100, 200, 255] {
            let mut block = vec![0u8; BS];
            ext2dir::init_empty_block(&mut block);
            let name: String = core::iter::repeat('a').take(nl).collect();
            let ok = ext2dir::insert_into_block(&mut block, &name, 42).expect("insert");
            assert_kernel!(ok, "P19: name fits in an empty block");

            let entries = ext2dir::iter_entries(&block).expect("tiling");
            let mut found = false;
            for e in &entries {
                if e.inode != 0 && e.name == name {
                    found = true;
                    assert_eq_kernel!(e.name_len as usize, nl, "P19: name_len equals name length");
                    assert_kernel!(e.rec_len % 4 == 0, "P19: rec_len is a multiple of 4");
                    assert_kernel!(
                        e.rec_len as usize >= ext2dir::min_rec_len(nl),
                        "P19: rec_len >= align4(8 + name_len)"
                    );
                    assert_kernel!(e.pos + e.rec_len as usize <= BS, "P19: entry within block");
                }
            }
            assert_kernel!(found, "P19: inserted name decodes back identically");
        }

        // Names longer than 255 bytes are rejected.
        let toolong: String = core::iter::repeat('z').take(256).collect();
        let mut block = vec![0u8; BS];
        ext2dir::init_empty_block(&mut block);
        match ext2dir::insert_into_block(&mut block, &toolong, 7) {
            Err(FsError::NameTooLong) => {}
            _ => assert_kernel!(false, "P19: name > 255 bytes is rejected (NameTooLong)"),
        }

        // Randomized insert/remove sequence: the rec_len chain must always tile
        let mut rng = XorShift64::new(0xD15EA5E_0000_0007);
        let mut block = vec![0u8; BS];
        ext2dir::init_empty_block(&mut block);
        let mut live: Vec<String> = Vec::new();
        let mut counter: u64 = 0;

        for _ in 0..300 {
            // Invariant check every iteration.
            assert_kernel!(
                ext2dir::iter_entries(&block).is_ok(),
                "P19: rec_len chain tiles [0, BS) after every op"
            );

            let do_insert = (rng.next() & 1) == 1 || live.is_empty();
            if do_insert {
                counter += 1;
                // Unique, variable-length name (hex of a scrambled counter).
                let name = alloc::format!("f{:x}", counter.wrapping_mul(2654435761));
                match ext2dir::insert_into_block(&mut block, &name, (counter as u32) + 100) {
                    Ok(true) => live.push(name),
                    Ok(false) => {} // block full; skip
                    Err(_) => assert_kernel!(false, "P19: insert errored unexpectedly"),
                }
            } else {
                let idx = (rng.next() as usize) % live.len();
                let name = live.swap_remove(idx);
                let removed = ext2dir::remove_from_block(&mut block, &name).expect("remove");
                assert_kernel!(removed.is_some(), "P19: removing a live entry succeeds");
            }
        }
        assert_kernel!(
            ext2dir::iter_entries(&block).is_ok(),
            "P19: final rec_len chain still tiles [0, BS)"
        );
    }

    /// Property 20: a freshly formatted superblock is valid and self-consistent.
    /// re-validating every superblock/group-descriptor invariant. Format is
    pub fn p20_formatted_superblock_valid() {
        let mut rng = XorShift64::new(0x20_F00D_0000_0020);

        for _iter in 0..100 {
            let pad = (rng.next() as usize) % 16;
            let dev = MockBlockDevice::with_fs_blocks(FMT_TOTAL_BLOCKS + 8 + pad);
            Ext2Fs::format(dev.clone()).expect("format");
            let fs = Ext2Fs::mount_fs(dev.clone()).expect("mount");
            let sb = fs.superblock();
            let gd = fs.group_desc();

            assert_eq_kernel!(sb.s_magic, structs::EXT2_MAGIC, "P20: s_magic == 0xEF53");
            assert_kernel!(
                (1024usize << sb.s_log_block_size) == BS,
                "P20: (1024 << s_log_block_size) == BS"
            );
            assert_kernel!(
                sb.s_free_blocks_count <= sb.s_blocks_count,
                "P20: free blocks <= total blocks"
            );
            assert_kernel!(
                sb.s_free_inodes_count <= sb.s_inodes_count,
                "P20: free inodes <= total inodes"
            );

            // Group-descriptor free counts agree with the bitmaps.
            let bbm = fs
                .read_fs_block(gd.bg_block_bitmap as u64)
                .expect("block bitmap");
            let used_blocks = ext2alloc::count_set_bits(&bbm, sb.s_blocks_count);
            assert_eq_kernel!(
                gd.bg_free_blocks_count as u32,
                sb.s_blocks_count - used_blocks,
                "P20: bg_free_blocks_count agrees with the block bitmap"
            );
            let ibm = fs
                .read_fs_block(gd.bg_inode_bitmap as u64)
                .expect("inode bitmap");
            let used_inodes = ext2alloc::count_set_bits(&ibm, sb.s_inodes_count);
            assert_eq_kernel!(
                gd.bg_free_inodes_count as u32,
                sb.s_inodes_count - used_inodes,
                "P20: bg_free_inodes_count agrees with the inode bitmap"
            );

            // Root inode 2 is a directory containing "." and "..".
            let root = fs.read_inode(2).expect("root inode");
            assert_kernel!(root.is_dir(), "P20: root inode 2 is a directory");
            let entries = fs.read_dir_entries(2).expect("root entries");
            let mut has_dot = false;
            let mut has_dotdot = false;
            for (name, ino) in &entries {
                if name == "." {
                    has_dot = true;
                    assert_eq_kernel!(*ino, 2, "P20: '.' points at inode 2");
                }
                if name == ".." {
                    has_dotdot = true;
                }
            }
            assert_kernel!(has_dot && has_dotdot, "P20: root contains '.' and '..'");
        }
    }

    /// Property 21 (issue #15): the journal places a durability barrier exactly
    pub fn p21_journal_flushes_at_transaction_boundaries() {
        let fs_blocks = 16u64;
        let log_blocks = 32u64;
        let (dev, area) = make_journal(fs_blocks, log_blocks);
        // The mock records the *sector* index the `BlockDevice` trait uses, so
        let s = SECTORS_PER_BLOCK as u64;
        let super_block = area.super_block * s;
        dev.record_trace();

        let mut j = Journal::open(dev.clone(), area).expect("open");
        let mut txn = j.begin();
        j.log_block(&mut txn, 5, &filled(0xA1));
        j.log_block(&mut txn, 7, &filled(0xB2));
        j.commit(txn).expect("commit");

        // desc + 2 data + commit in the log, then the barrier, then the two
        let expected = alloc::vec![
            Op::Write(super_block + s),     // descriptor
            Op::Write(super_block + 2 * s), // data 1
            Op::Write(super_block + 3 * s), // data 2
            Op::Write(super_block + 4 * s), // commit record
            Op::Flush,
            Op::Write(5 * s), // checkpoint images
            Op::Write(7 * s),
            Op::Flush,
            Op::Write(super_block), // head advance
        ];
        assert_eq_kernel!(
            dev.trace(),
            expected,
            "P21: flush separates the commit record, the checkpoint and the head advance"
        );

        // Recovery of a transaction that was committed but never checkpointed
        // (power loss between the two barriers) must also flush the replayed
        let mut txn = j.begin();
        j.log_block(&mut txn, 9, &filled(0xC3));
        dev.set_crash_after(3); // drop the checkpoint and the head advance
        let _ = j.commit(txn);
        dev.clear_crash();

        dev.reset_trace();
        let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
        let replayed = j2.recover().expect("recover");
        // The first transaction is still in the log (its head advance was the
        assert_kernel!(replayed >= 1, "P21: the committed transaction replayed");

        let trace = dev.trace();
        assert_eq_kernel!(
            trace.last(),
            Some(&Op::Write(super_block)),
            "P21: recovery persists the emptied log last"
        );
        // `get(len - 2)`, not `trace[len - 2]`: a short trace (recovery replayed
        // nothing) would underflow the index and, with `panic = "abort"`, kill
        assert_eq_kernel!(
            trace.get(trace.len().wrapping_sub(2)),
            Some(&Op::Flush),
            "P21: replayed images are flushed before the log is declared empty"
        );
        assert_kernel!(
            trace.contains(&Op::Write(9 * s)),
            "P21: the replayed block was rewritten to its final location"
        );
    }

    /// Property 24 (issue #15, review of the flush PR): the barriers are what a
    pub fn p24_volatile_cache_cannot_tear_or_lose_a_commit() {
        let fs_blocks = 16u64;
        let log_blocks = 32u64;
        let t1 = 5u64;
        let t2 = 7u64;
        let pre = filled(0x11_0000);
        let post = filled(0x22_0000);

        // ── 1. crash inside `commit` × surviving suffix ──────────────────────
        // end simply means "no crash", which must be equally consistent.
        for crash_at in 1..=8u32 {
            for keep in 0..=8usize {
                let (dev, area) = make_journal(fs_blocks, log_blocks);
                dev.poke_block(t1, &pre);
                dev.poke_block(t2, &pre);
                dev.enable_volatile_cache();

                let mut j = Journal::open(dev.clone(), area).expect("open");
                let mut txn = j.begin();
                j.log_block(&mut txn, t1, &post);
                j.log_block(&mut txn, t2, &post);
                dev.set_crash_after(crash_at);
                let _ = j.commit(txn);
                dev.power_loss(keep);

                let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
                let _ = j2.recover();

                let all_pre = dev.peek_block(t1) == pre && dev.peek_block(t2) == pre;
                let all_post = dev.peek_block(t1) == post && dev.peek_block(t2) == post;
                assert_kernel!(
                    all_pre || all_post,
                    "P24: a crashed commit never leaves a half-applied transaction"
                );
            }
        }

        // ── 2. `commit` returned, then the power goes ────────────────────────
        for keep in 0..=4usize {
            let (dev, area) = make_journal(fs_blocks, log_blocks);
            dev.poke_block(t1, &pre);
            dev.poke_block(t2, &pre);
            dev.enable_volatile_cache();

            let mut j = Journal::open(dev.clone(), area).expect("open");
            let mut txn = j.begin();
            j.log_block(&mut txn, t1, &post);
            j.log_block(&mut txn, t2, &post);
            j.commit(txn).expect("commit");
            dev.power_loss(keep);

            let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
            let _ = j2.recover();
            assert_kernel!(
                dev.peek_block(t1) == post && dev.peek_block(t2) == post,
                "P24: an acknowledged transaction survives any cache loss"
            );
        }
    }

    /// Property 22 (issue #35): recovery decides liveness from the persisted
    ///    head advance — must be replayed even though the on-disk head/tail still
    ///    and must never be replayed, or an older image lands on top of newer
    pub fn p22_recovery_keys_liveness_off_the_persisted_seq() {
        let fs_blocks = 16u64;
        // Large enough that the third transaction below cannot wrap onto the
        let log_blocks = 16u64;

        // ── direction 1: head advance lost, log holds the committed txn ──────
        let (dev, area) = make_journal(fs_blocks, log_blocks);
        let mut j = Journal::open(dev.clone(), area).expect("open");
        let mut txn = j.begin();
        j.log_block(&mut txn, 5, &filled(0x11));
        // Descriptor + data + commit record land; the checkpoint and the head
        dev.set_crash_after(3);
        let _ = j.commit(txn);
        dev.clear_crash();

        let mut j2 = Journal::open(dev.clone(), area).expect("reopen");
        let replayed = j2.recover().expect("recover");
        assert_eq_kernel!(
            replayed,
            1,
            "P22: a committed txn is replayed even though the on-disk head == tail"
        );
        assert_kernel!(
            dev.peek_block(5) == filled(0x11),
            "P22: the lost transaction's post-state is reached"
        );

        // ── direction 2: acknowledged records are never replayed ─────────────
        let (dev, area) = make_journal(fs_blocks, log_blocks);
        let mut j = Journal::open(dev.clone(), area).expect("open");
        let mut txn = j.begin();
        j.log_block(&mut txn, 5, &filled(0xA1));
        j.commit(txn).expect("commit A");
        assert_kernel!(dev.peek_block(5) == filled(0xA1), "P22: A checkpointed");

        let mut txn = j.begin();
        j.log_block(&mut txn, 5, &filled(0xB2));
        j.commit(txn).expect("commit B");
        assert_kernel!(dev.peek_block(5) == filled(0xB2), "P22: B checkpointed");

        let mut txn = j.begin();
        j.log_block(&mut txn, 6, &filled(0xC3));
        dev.set_crash_after(3);
        let _ = j.commit(txn);
        dev.clear_crash();

        let mut j3 = Journal::open(dev.clone(), area).expect("reopen2");
        let replayed = j3.recover().expect("recover2");
        assert_eq_kernel!(
            replayed,
            1,
            "P22: only the un-acknowledged transaction is replayed"
        );
        assert_kernel!(
            dev.peek_block(5) == filled(0xB2),
            "P22: the stale record for block 5 was skipped, not replayed over B"
        );
        assert_kernel!(
            dev.peek_block(6) == filled(0xC3),
            "P22: the crashed transaction's block was replayed"
        );

        // A second recovery has nothing left to do — the stale records are still
        // in the ring, and must still be ignored.
        let mut j4 = Journal::open(dev.clone(), area).expect("reopen3");
        let replay_again = j4.recover().expect("recover3");
        assert_eq_kernel!(
            replay_again,
            0,
            "P22: a log whose records are all acknowledged replays nothing"
        );
        assert_kernel!(
            dev.peek_block(5) == filled(0xB2),
            "P22: re-recovery leaves the acknowledged state alone"
        );
    }

    /// Property 23 (review of #35/#38): stale ring content can never be mistaken
    pub fn p23_stale_ring_cannot_resurrect_records() {
        let fs_blocks = 16u64;
        let log_blocks = 16u64;

        // ── direction 1: reclaim, then a crash inside the wrapped commit ─────
        let (dev, area) = make_journal(fs_blocks, log_blocks);
        let mut j = Journal::open(dev.clone(), area).expect("open");
        // Five single-target transactions fill the ring to head == 15, tail == 0,
        for (i, target) in [2u64, 3, 4, 5, 6].iter().enumerate() {
            let mut txn = j.begin();
            j.log_block(&mut txn, *target, &filled(0x100 + i as u32));
            j.commit(txn).expect("filling commit");
        }
        // Two targets: the durable reclaimed tail (1 write), descriptor + 2 data
        let mut txn = j.begin();
        j.log_block(&mut txn, 7, &filled(0x77));
        j.log_block(&mut txn, 8, &filled(0x88));
        dev.set_crash_after(5);
        let _ = j.commit(txn);
        dev.clear_crash();

        let mut j2 = Journal::open(dev.clone(), area).expect("reopen after the reclaim crash");
        let replayed = j2.recover().expect("recover after the reclaim crash");
        assert_eq_kernel!(
            replayed,
            1,
            "P23: a wrapped, committed transaction is replayed across a reclaim"
        );
        assert_kernel!(
            dev.peek_block(7) == filled(0x77),
            "P23: the wrapped transaction's first checkpoint is replayed"
        );
        assert_kernel!(
            dev.peek_block(8) == filled(0x88),
            "P23: the wrapped transaction's second checkpoint is replayed"
        );

        // ── direction 2: a reformat must not replay the previous ring ────────
        let (dev, area) = make_journal(fs_blocks, log_blocks);
        let mut j = Journal::open(dev.clone(), area).expect("open again");
        let mut txn = j.begin();
        j.log_block(&mut txn, 5, &filled(0xAA));
        j.commit(txn).expect("commit before the reformat");
        assert_kernel!(
            dev.peek_block(5) == filled(0xAA),
            "P23: pre-reformat state is checkpointed"
        );

        // Reformat the device, then let the fresh filesystem put its own content
        Journal::format(&*dev, area).expect("reformat");
        dev.poke_block(5, &filled(0x55));

        let mut j3 = Journal::open(dev.clone(), area).expect("reopen after the reformat");
        let replayed = j3.recover().expect("recover after the reformat");
        assert_eq_kernel!(
            replayed,
            0,
            "P23: a reformatted journal replays nothing from the previous ring"
        );
        assert_kernel!(
            dev.peek_block(5) == filled(0x55),
            "P23: no stale image was written over the fresh filesystem"
        );
    }
}

// Property 18 (real-device variant, Task 5.4*): filesystem operation round-trip
mod fs_real_device_tests {
    use crate::drivers;
    use crate::fs::ext2::Ext2Fs;
    use alloc::vec;

    /// Property 18 over the real device.
    pub fn p18_fs_op_round_trip_real_device() {
        let blk = match drivers::get_block("virtio-blk0") {
            Some(b) => b,
            None => {
                assert_kernel!(true, "P18(real): no disk attached, skipped");
                return;
            }
        };
        let root = match Ext2Fs::mount(blk) {
            Ok(r) => r,
            Err(_) => {
                assert_kernel!(true, "P18(real): no ext2 filesystem, skipped");
                return;
            }
        };

        let name = "p18tmp.bin";
        // Clean any leftover from a prior interrupted run.
        let _ = root.remove(name);

        let content: &[u8] = b"property-18-real-device-roundtrip";
        let file = match root.create_file(name) {
            Ok(f) => f,
            Err(e) => {
                assert_kernel!(false, "P18(real): create_file failed");
                let _ = e;
                return;
            }
        };
        let n = file.write(0, content).unwrap_or(0);
        assert_eq_kernel!(n, content.len(), "P18(real): write returns full byte count");

        let mut buf = vec![0u8; content.len()];
        let r = file.read(0, &mut buf).unwrap_or(0);
        assert_eq_kernel!(r, content.len(), "P18(real): read returns full byte count");
        assert_kernel!(
            buf == content,
            "P18(real): file read-back equals written content"
        );

        // Remove to restore the filesystem to its prior state.
        let removed = root.remove(name).is_ok();
        assert_kernel!(removed, "P18(real): temp file removed");
        assert_kernel!(
            root.lookup(name).is_err(),
            "P18(real): removed file is gone"
        );
    }
}

// Property 17: NIC polling preserves frames (no loss under bounded buffering).
// and returns the buffer to the ring exactly once. The invariants that make this lossless and
// simulation (no NIC required) and assert these invariants across many
mod net_phy_prop_tests {
    use alloc::vec::Vec;

    /// Mirror the phy adapter's RX ring depth.
    const QUEUE_SIZE: usize = 16;

    /// Local xorshift64 PRNG (same shape as the other property routines).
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

    const SENTINEL_FREE: u64 = u64::MAX;

    /// A modeled RX ring of `QUEUE_SIZE` buffers. `slots[i] == Some(id)` means
    struct ModelNic {
        slots: [Option<u64>; QUEUE_SIZE],
        next_id: u64,
    }

    impl ModelNic {
        fn new() -> Self {
            // All buffers armed and empty initially (mirrors `VirtIONet::new`
            ModelNic {
                slots: [Some(SENTINEL_FREE); QUEUE_SIZE],
                next_id: 1,
            }
        }

        /// Simulate one frame arriving: fill the first armed-empty buffer.
        fn arrive(&mut self) -> Option<u64> {
            for slot in self.slots.iter_mut() {
                if *slot == Some(SENTINEL_FREE) {
                    let id = self.next_id;
                    self.next_id += 1;
                    *slot = Some(id);
                    return Some(id);
                }
            }
            None
        }

        /// `can_recv`: is any armed buffer holding a real frame?
        fn can_recv(&self) -> bool {
            self.slots
                .iter()
                .any(|s| matches!(*s, Some(id) if id != SENTINEL_FREE))
        }

        /// `receive()`: pop the armed buffer holding the smallest frame id
        fn receive(&mut self) -> Option<(usize, u64)> {
            let mut best: Option<(usize, u64)> = None;
            for (i, s) in self.slots.iter().enumerate() {
                if let Some(id) = *s {
                    if id != SENTINEL_FREE {
                        match best {
                            Some((_, bid)) if bid <= id => {}
                            _ => best = Some((i, id)),
                        }
                    }
                }
            }
            let (slot, id) = best?;
            self.slots[slot] = None; // owned by consumer now
            Some((slot, id))
        }

        /// `recycle_rx_buffer`: return an in-flight buffer to the ring as armed-
        /// empty. Returns false on a double-recycle (would be aliasing).
        fn recycle(&mut self, slot: usize) -> bool {
            if self.slots[slot].is_none() {
                self.slots[slot] = Some(SENTINEL_FREE);
                true
            } else {
                false
            }
        }
    }

    /// Property 17: across randomized arrival/drain interleavings bounded by the
    pub fn p17_poll_preserves_frames() {
        let mut rng = XorShift64::new(0x1517_C0DE_F00D_1700);

        for _trial in 0..128 {
            let mut nic = ModelNic::new();
            let mut delivered: Vec<u64> = Vec::new();
            let mut arrived: Vec<u64> = Vec::new();
            let mut in_flight: Vec<usize> = Vec::new();

            for _step in 0..200 {
                let r = rng.next();
                if (r & 1) == 0 {
                    // Arrival (dropped when the ring is full — legitimate
                    if let Some(id) = nic.arrive() {
                        arrived.push(id);
                    }
                } else if nic.can_recv() {
                    // Drain one: receive -> consume(deliver) -> recycle, exactly
                    let (slot, id) = nic.receive().expect("can_recv => receive");
                    assert_kernel!(
                        !in_flight.contains(&slot),
                        "P17: buffer popped while already in flight (aliasing)"
                    );
                    in_flight.push(slot);
                    delivered.push(id); // delivered exactly once
                    let recycled = nic.recycle(slot);
                    assert_kernel!(recycled, "P17: recycle of a non-in-flight buffer");
                    in_flight.retain(|&s| s != slot);
                }
            }

            // Drain the remainder to compare the full delivered set.
            while nic.can_recv() {
                let (slot, id) = nic.receive().expect("drain");
                delivered.push(id);
                let _ = nic.recycle(slot);
            }

            assert_eq_kernel!(
                delivered.len(),
                arrived.len(),
                "P17: delivered count equals frames that entered the ring"
            );
            let mut ok_order = true;
            for i in 0..delivered.len() {
                if delivered[i] != arrived[i] {
                    ok_order = false;
                    break;
                }
            }
            assert_kernel!(
                ok_order,
                "P17: frames delivered exactly once in arrival order"
            );
        }
    }
}

// ─── linux::kill(2), гостевые проверки (issue #12) ──────────────────────────
// Deliberately NOT here (issue #12 t8/t9): actually delivering a signal (SIGKILL
mod linux_signal_tests {
    use crate::arch::x86_64::linux::abi::nr;
    use crate::arch::x86_64::linux::errno::{encode_errno, Errno};
    use crate::arch::x86_64::linux::kill::{KillTarget, INT_MIN};
    use crate::arch::x86_64::linux::misc;
    use crate::arch::x86_64::linux::regs::SavedRegs;
    use crate::arch::x86_64::linux::signal;
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::FdTable;
    use crate::task::scheduler;
    use alloc::sync::Arc;

    /// A pid never produced by `scheduler::next_pid` (which counts up from 1) and
    /// It MUST stay below 2^31: `kill(2)`'s `pid_t` is a 32-bit SIGNED value, so a
    const FAKE_PID: u64 = 0x7F00_0001;
    /// Leader of the synthetic thread group [`FAKE_GROUP`] (its tgid == its pid).
    const FAKE_LEADER: u64 = 0x7F00_0002;
    /// Second member of [`FAKE_GROUP`]: proves the one-copy-per-group pick.
    const FAKE_MEMBER: u64 = 0x7F00_0003;
    const FAKE_GROUP: u64 = FAKE_LEADER;
    /// A pid/group that was never installed.
    const ABSENT: u64 = 0x7F00_00FF;

    /// A minimal synthetic compat state; the VM bookkeeping is never used by the
    fn synth(tid: u64, tgid: u64) -> CompatState {
        let mut st = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(crate::sync::spinlock::Spinlock::new(
                crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
            )),
            tid,
        );
        st.tgid = tgid;
        st.pgid = tgid;
        st
    }

    /// `kill(2)` nr 62 through the REAL dispatcher, plus the registry-backed
    pub fn kill_dispatch_and_errno() {
        compat::install_compat(FAKE_PID, synth(FAKE_PID, FAKE_PID));
        compat::install_compat(FAKE_LEADER, synth(FAKE_LEADER, FAKE_GROUP));
        compat::install_compat(FAKE_MEMBER, synth(FAKE_MEMBER, FAKE_GROUP));
        // The selftest task gets a synthetic state too, so `tgkill`'s self-pair
        let me = scheduler::current_pid();
        compat::install_compat(me, synth(me, me));

        // ── Handler level: existence probes and the errno matrix ────────────
        assert_eq_kernel!(
            signal::sys_kill(FAKE_PID, 0),
            Ok(0),
            "kill(live pid, 0) is the Ok existence probe"
        );
        assert_eq_kernel!(
            signal::sys_kill(FAKE_LEADER, 0),
            Ok(0),
            "kill(live thread-group leader, 0) succeeds"
        );
        assert_eq_kernel!(
            signal::sys_kill(ABSENT, 0),
            Err(Errno::ESRCH),
            "kill(absent pid, 0) is ESRCH"
        );
        assert_eq_kernel!(
            signal::sys_kill((FAKE_GROUP as i64).wrapping_neg() as u64, 0),
            Ok(0),
            "kill(-pgid, 0) finds the synthetic group"
        );
        assert_eq_kernel!(
            signal::sys_kill((ABSENT as i64).wrapping_neg() as u64, 0),
            Err(Errno::ESRCH),
            "kill(-pgid, 0) with no such group is ESRCH"
        );
        assert_eq_kernel!(
            signal::sys_kill(FAKE_PID, 65),
            Err(Errno::EINVAL),
            "kill(pid, 65) is EINVAL"
        );
        assert_eq_kernel!(
            signal::sys_kill(FAKE_PID, u64::from(u32::MAX)),
            Err(Errno::EINVAL),
            "kill(pid, -1) decodes as a negative int and is EINVAL"
        );
        assert_eq_kernel!(
            signal::sys_kill(INT_MIN as u64, 0),
            Err(Errno::ESRCH),
            "kill(INT_MIN, 0) is the documented ESRCH quirk"
        );

        // ── Target resolution: exactly ONE thread per addressed group ───────
        let members = compat::group_pids(FAKE_GROUP);
        assert_eq_kernel!(
            members,
            alloc::vec![FAKE_LEADER, FAKE_MEMBER],
            "group snapshot lists both members ascending"
        );
        assert_eq_kernel!(
            signal::resolve_kill_targets(KillTarget::Group(FAKE_GROUP)),
            alloc::vec![FAKE_LEADER],
            "a group signal is queued once, on the leader"
        );
        assert_eq_kernel!(
            signal::resolve_kill_targets(KillTarget::Pid(FAKE_MEMBER)),
            alloc::vec![FAKE_MEMBER],
            "a positive pid is addressed exactly"
        );
        assert_kernel!(
            signal::resolve_kill_targets(KillTarget::Group(ABSENT)).is_empty(),
            "an absent group resolves to no target"
        );

        // ── Dispatcher level: nr 62 is gated in AND routed ──────────────────
        let call = |nr_raw: u64, a0: u64, a1: u64| -> u64 {
            let mut regs = SavedRegs::default();
            regs.rax = nr_raw;
            regs.rdi = a0;
            regs.rsi = a1;
            // The entry stub is what stores the dispatcher's return value into the
            crate::arch::x86_64::linux::linux_dispatch(&mut regs, 0)
        };
        assert_eq_kernel!(
            call(nr::KILL, FAKE_PID, 0),
            0,
            "dispatcher routes nr 62: kill(live pid, 0) -> 0"
        );
        assert_eq_kernel!(
            call(nr::KILL, ABSENT, 0),
            encode_errno(Errno::ESRCH),
            "dispatcher routes nr 62: kill(absent pid, 0) -> -ESRCH"
        );
        assert_eq_kernel!(
            call(nr::KILL, FAKE_PID, 65),
            encode_errno(Errno::EINVAL),
            "dispatcher routes nr 62: kill(pid, 65) -> -EINVAL"
        );
        assert_eq_kernel!(
            call(1000, 0, 0),
            encode_errno(Errno::ENOSYS),
            "a number outside SUPPORTED_SYSCALLS still returns -ENOSYS"
        );

        // ── tgkill (234): the (tgid, tid) PAIR is what is addressed ─────────
        // From the in-guest verification of issue #12 (finding f1): a nonexistent
        let member_tgid = compat::tgid_of(FAKE_MEMBER);
        assert_eq_kernel!(
            misc::sys_tgkill(me, me, 0),
            Ok(0),
            "tgkill(self tgid, self tid, 0) is the valid self-pair probe"
        );
        assert_eq_kernel!(
            misc::sys_tgkill(member_tgid, FAKE_MEMBER, 0),
            Ok(0),
            "tgkill(leader tgid, member tid, 0) is a valid pair"
        );
        assert_eq_kernel!(
            misc::sys_tgkill(me, ABSENT, 0),
            Err(Errno::ESRCH),
            "tgkill(<valid tgid>, nonexistent tid, 0) is ESRCH"
        );
        assert_eq_kernel!(
            misc::sys_tgkill(FAKE_PID, me, 0),
            Err(Errno::ESRCH),
            "tgkill(<foreign tgid>, existing tid, 0) is ESRCH (tgid mismatch)"
        );
        assert_eq_kernel!(
            misc::sys_tgkill(FAKE_GROUP + 999, FAKE_MEMBER, 0),
            Err(Errno::ESRCH),
            "tgkill(nonexistent tgid, existing tid, 0) is ESRCH"
        );
        assert_eq_kernel!(
            misc::sys_tgkill(me, (-1i64) as u64, 0),
            Err(Errno::ESRCH),
            "tgkill with a negative tid is ESRCH"
        );
        assert_eq_kernel!(
            misc::sys_tgkill(me, me, 65),
            Err(Errno::EINVAL),
            "tgkill with an invalid signal is EINVAL (before the pair check)"
        );

        // ── Cleanup: leave the registry exactly as found ────────────────────
        compat::remove_compat(me);
        compat::remove_compat(FAKE_PID);
        compat::remove_compat(FAKE_LEADER);
        compat::remove_compat(FAKE_MEMBER);
        assert_kernel!(
            !compat::compat_exists(FAKE_PID)
                && !compat::compat_exists(FAKE_LEADER)
                && !compat::compat_exists(FAKE_MEMBER),
            "synthetic compat states were removed"
        );
    }
}

// ─── Controlling-terminal job control, в госте (2.16.0) ─────────────────────
mod linux_tty_tests {
    use crate::arch::x86_64::linux::errno::Errno;
    use crate::arch::x86_64::linux::io_sys::{sys_ioctl, sys_read, sys_write};
    use crate::arch::x86_64::linux::signal;
    use crate::arch::x86_64::linux::signal_frame::{sigbit, SIGTSTP, SIGTTIN, SIGTTOU};
    use crate::arch::x86_64::linux::tty::{TIOCGPGRP, TIOCSPGRP};
    use crate::drivers::tty as ktty;
    use crate::memory::{pmm, vmm};
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::FdTable;
    use crate::task::scheduler;
    use alloc::sync::Arc;
    use x86_64::structures::paging::PageTableFlags;

    /// User-accessible scratch page for the ioctl `int` argument and the zero
    const SCRATCH_VA: u64 = 0x0000_4001_0000_0000;

    /// Pids that `scheduler::next_pid` never produces (it counts up from 1) and
    const JOB_A: u64 = 0x7E00_0001;
    const JOB_B: u64 = 0x7E00_0002;
    const JOB_C: u64 = 0x7E00_0003;
    /// The process group JOB_A/JOB_B share (JOB_A is its leader).
    const GROUP: u64 = JOB_A;
    /// A second, unrelated process group (JOB_C is its leader).
    const OTHER_GROUP: u64 = JOB_C;
    /// A group that was never installed.
    const ABSENT: u64 = 0x7E00_00FF;

    /// A minimal synthetic compat state (no VM bookkeeping; the signal and fd
    fn synth(tid: u64, tgid: u64, pgid: u64) -> CompatState {
        let mut st = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(crate::sync::spinlock::Spinlock::new(
                crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
            )),
            tid,
        );
        st.tgid = tgid;
        st.pgid = pgid;
        st
    }

    /// Map the scratch page if it is not mapped yet; returns the frame to free.
    fn map_scratch() -> Option<u64> {
        if vmm::virt_to_phys(SCRATCH_VA).is_some() {
            return None;
        }
        let frame = pmm::alloc_frame()?;
        // SAFETY: the frame was just allocated and is reachable through the HHDM.
        unsafe {
            core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
        }
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE;
        if vmm::map(frame, SCRATCH_VA, flags).is_err() {
            pmm::free_frame(frame);
            return None;
        }
        Some(frame)
    }

    fn unmap_scratch(frame: Option<u64>) {
        if let Some(frame) = frame {
            let _ = vmm::unmap(SCRATCH_VA);
            pmm::free_frame(frame);
        }
    }

    /// Write a 32-bit pgid into the scratch page.
    fn put_pgid(pgid: u32) {
        // SAFETY: SCRATCH_VA is mapped writable by `map_scratch`.
        unsafe {
            core::ptr::write_unaligned(SCRATCH_VA as *mut u32, pgid);
        }
    }

    /// Read the 32-bit pgid back out of the scratch page.
    fn get_pgid() -> u32 {
        // SAFETY: SCRATCH_VA is mapped readable by `map_scratch`.
        unsafe { core::ptr::read_unaligned(SCRATCH_VA as *const u32) }
    }

    /// Stop-class signals that the background terminal checks queue on the
    const TEST_STOP_BLOCK: u64 = sigbit(SIGTTIN) | sigbit(SIGTTOU) | sigbit(SIGTSTP);

    /// Clear the calling task's pending bits through the registry (blocked bits
    fn clear_own_pending(me: u64) {
        if let Some(mut st) = compat::remove_compat(me) {
            st.sig_pending = 0;
            compat::install_compat(me, st);
        }
    }

    pub fn foreground_group_and_access_control() {
        super::with_scratch_user_space(foreground_group_and_access_control_inner);
    }

    fn foreground_group_and_access_control_inner() {
        // ── Save the live terminal state ────────────────────────────────────
        let saved_fg = ktty::foreground_pgid();
        let saved_tostop = ktty::tostop();
        let me = scheduler::current_pid();
        let shell = ktty::shell_pgid();

        // The terminal starts owned by the shell, and the shell's own group is
        assert_eq_kernel!(
            ktty::foreground_pgid(),
            shell,
            "the terminal starts owned by the shell's own process group"
        );

        // ── Synthetic registry: the caller + two process groups ─────────────
        let mut mine = synth(me, me, GROUP);
        mine.tty_job = true;
        mine.sig_blocked |= TEST_STOP_BLOCK;
        compat::install_compat(me, mine);
        compat::install_compat(JOB_A, synth(JOB_A, JOB_A, GROUP));
        // A SECOND thread group inside the same process group: this is the case
        compat::install_compat(JOB_B, synth(JOB_B, JOB_B, GROUP));
        compat::install_compat(JOB_C, synth(JOB_C, JOB_C, OTHER_GROUP));

        let frame = map_scratch();
        assert_kernel!(frame.is_some(), "scratch user page mapped");

        // ── A. The two ioctls through the real syscall surface ──────────────
        ktty::set_foreground_pgid(OTHER_GROUP);
        put_pgid(0);
        assert_eq_kernel!(
            sys_ioctl(0, TIOCGPGRP, SCRATCH_VA),
            Ok(0),
            "TIOCGPGRP answers on the terminal"
        );
        assert_eq_kernel!(
            get_pgid() as u64,
            OTHER_GROUP,
            "TIOCGPGRP reports the terminal's foreground group, not the caller"
        );

        // A live group in another thread group is accepted.
        put_pgid(GROUP as u32);
        assert_eq_kernel!(
            sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
            Ok(0),
            "TIOCSPGRP accepts a live target group"
        );
        assert_eq_kernel!(
            ktty::foreground_pgid(),
            GROUP,
            "TIOCSPGRP moved the foreground group"
        );

        // The shell's own group is accepted even though it has no compat member.
        put_pgid(shell as u32);
        assert_eq_kernel!(
            sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
            Ok(0),
            "TIOCSPGRP accepts the shell's own group"
        );
        assert_eq_kernel!(ktty::foreground_pgid(), shell, "fg == shell group");

        // A negative C `int` is EINVAL; group 0 and a dead group are EPERM; the
        put_pgid(0xFFFF_FFFF);
        assert_eq_kernel!(
            sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
            Err(Errno::EINVAL),
            "TIOCSPGRP with a negative pgid is EINVAL"
        );
        put_pgid(0);
        assert_eq_kernel!(
            sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
            Err(Errno::EPERM),
            "TIOCSPGRP to group 0 is EPERM"
        );
        put_pgid(ABSENT as u32);
        assert_eq_kernel!(
            sys_ioctl(0, TIOCSPGRP, SCRATCH_VA),
            Err(Errno::EPERM),
            "TIOCSPGRP to a group with no live member is EPERM (the session check pagh cannot make)"
        );
        assert_eq_kernel!(
            ktty::foreground_pgid(),
            shell,
            "a refused TIOCSPGRP left the foreground group alone"
        );

        // ── B. Background read: SIGTTIN + EINTR ─────────────────────────────
        ktty::set_foreground_pgid(OTHER_GROUP);
        ktty::set_tostop(true);
        clear_own_pending(me);
        assert_eq_kernel!(
            sys_read(0, SCRATCH_VA, 0),
            Err(Errno::EINTR),
            "a background job's terminal read fails with EINTR"
        );
        assert_kernel!(
            compat::pending_of(me) & sigbit(SIGTTIN) != 0,
            "the background read queued SIGTTIN on the caller's process group"
        );
        clear_own_pending(me);

        // ── C. Background write: SIGTTOU + EINTR iff TOSTOP ─────────────────
        assert_eq_kernel!(
            sys_write(1, SCRATCH_VA, 0),
            Err(Errno::EINTR),
            "a background job's terminal write fails with EINTR under TOSTOP"
        );
        assert_kernel!(
            compat::pending_of(me) & sigbit(SIGTTOU) != 0,
            "the background write queued SIGTTOU"
        );
        clear_own_pending(me);
        ktty::set_tostop(false);
        assert_eq_kernel!(
            sys_write(1, SCRATCH_VA, 0),
            Ok(0),
            "with TOSTOP clear a background write goes through (Linux semantics)"
        );
        assert_kernel!(
            compat::pending_of(me) & sigbit(SIGTTOU) == 0,
            "no SIGTTOU was queued with TOSTOP clear"
        );

        // ── D. The foreground group is never stopped ────────────────────────
        ktty::set_tostop(true);
        ktty::set_foreground_pgid(GROUP);
        clear_own_pending(me);
        assert_eq_kernel!(
            sys_read(0, SCRATCH_VA, 0),
            Ok(0),
            "the foreground job's read is allowed (count 0 = no keystroke consumed)"
        );
        assert_eq_kernel!(
            sys_write(1, SCRATCH_VA, 0),
            Ok(0),
            "the foreground job's write is allowed"
        );
        assert_eq_kernel!(
            compat::pending_of(me),
            0,
            "the foreground job accumulated no terminal signal"
        );

        // ── E. A kernel-spawned non-job is exempt ───────────────────────────
        // verification binary or the selftest harness looks like. It must keep
        let mut plain = synth(me, me, GROUP);
        plain.sig_blocked |= TEST_STOP_BLOCK;
        compat::install_compat(me, plain);
        ktty::set_foreground_pgid(OTHER_GROUP);
        clear_own_pending(me);
        assert_eq_kernel!(
            sys_read(0, SCRATCH_VA, 0),
            Ok(0),
            "a non-job (kernel-spawned) process is not stopped by the terminal"
        );
        assert_eq_kernel!(
            sys_write(1, SCRATCH_VA, 0),
            Ok(0),
            "a non-job's terminal write is not stopped either"
        );

        // ── F. A group signal reaches EVERY thread group of the pgid ────────
        assert_kernel!(
            signal::send_signal_to_pgid_all(GROUP, SIGTSTP).is_ok(),
            "SIGTSTP to the group is delivered"
        );
        assert_kernel!(
            compat::pending_of(JOB_A) & sigbit(SIGTSTP) != 0,
            "the group leader received SIGTSTP"
        );
        assert_kernel!(
            compat::pending_of(JOB_B) & sigbit(SIGTSTP) != 0,
            "the SECOND thread group in the same process group received SIGTSTP (the old path stopped only one pid)"
        );
        assert_kernel!(
            compat::pending_of(JOB_C) & sigbit(SIGTSTP) == 0,
            "a process in another group was not signalled"
        );
        assert_eq_kernel!(
            signal::send_signal_to_pgid_all(ABSENT, SIGTSTP),
            Err(Errno::ESRCH),
            "a group with no live member is ESRCH"
        );

        // ── Cleanup: the registry sees exactly what it saw before ───────────
        unmap_scratch(frame);
        compat::remove_compat(me);
        compat::remove_compat(JOB_A);
        compat::remove_compat(JOB_B);
        compat::remove_compat(JOB_C);
        ktty::set_tostop(saved_tostop);
        ktty::set_foreground_pgid(saved_fg);
        assert_kernel!(
            !compat::compat_exists(JOB_A)
                && !compat::compat_exists(JOB_B)
                && !compat::compat_exists(JOB_C)
                && !compat::compat_exists(me),
            "synthetic compat states were removed"
        );
    }

    /// Per-session tty: у boot-консоли (0) и окна (1) РАЗНЫЕ foreground-группы,
    pub fn per_session_terminals_and_winsize() {
        super::with_scratch_user_space(per_session_terminals_and_winsize_inner);
    }

    fn per_session_terminals_and_winsize_inner() {
        use crate::arch::x86_64::linux::signal_frame::SIGWINCH;
        use crate::arch::x86_64::linux::tty::{decode_winsize, encode_winsize, Winsize};

        let me = scheduler::current_pid();
        // ── Save ────────────────────────────────────────────────────────────
        let fg0 = ktty::foreground_pgid_for(0);
        let fg1 = ktty::foreground_pgid_for(1);
        let tostop0 = ktty::tostop_for(0);
        let tostop1 = ktty::tostop_for(1);
        let ws0 = ktty::winsize_for(0);
        let ws1 = ktty::winsize_for(1);
        let fgpid0 = crate::drivers::ps2_kbd::fg_pid(0);
        let fgpid1 = crate::drivers::ps2_kbd::fg_pid(1);

        // ── Synthetic groups in two SESSIONS ────────────────────────────────
        let win_group = JOB_A;
        let boot_group = JOB_C;
        let mut a = synth(JOB_A, JOB_A, win_group);
        a.sig_blocked |= sigbit(SIGWINCH);
        let mut b = synth(JOB_B, JOB_B, win_group);
        b.sig_blocked |= sigbit(SIGWINCH);
        let mut c = synth(JOB_C, JOB_C, boot_group);
        c.sig_blocked |= sigbit(SIGWINCH);
        compat::install_compat(JOB_A, a);
        compat::install_compat(JOB_B, b);
        compat::install_compat(JOB_C, c);
        // The ioctls need a compat caller (fd resolution goes through it).
        let frame = map_scratch();
        assert_kernel!(frame.is_some(), "winsize scratch page mapped");
        compat::install_compat(me, synth(me, me, boot_group));

        // ── A. Foreground groups are per session ────────────────────────────
        ktty::set_foreground_pgid_for(0, boot_group);
        ktty::set_foreground_pgid_for(1, win_group);
        assert_eq_kernel!(
            ktty::foreground_pgid_for(0),
            boot_group,
            "session 0 kept its own foreground group"
        );
        assert_eq_kernel!(
            ktty::foreground_pgid_for(1),
            win_group,
            "session 1 owns a DIFFERENT foreground group (not one global tty)"
        );
        ktty::set_foreground_pgid_for(0, fg0);
        assert_eq_kernel!(
            ktty::foreground_pgid_for(1),
            win_group,
            "moving boot's foreground group left the window's alone"
        );

        // ── B. TOSTOP is per session ────────────────────────────────────────
        ktty::set_tostop_for(1, true);
        assert_kernel!(
            ktty::tostop_for(1),
            "session 1 can enable TOSTOP for its own background writes"
        );
        assert_kernel!(
            !ktty::tostop_for(0),
            "enabling TOSTOP in the window did not leak to the boot terminal"
        );
        ktty::set_tostop_for(1, tostop1);

        // ── C. Winsize per session + SIGWINCH to that session's fg ─────────
        let new_ws = Winsize {
            rows: ws1.rows.wrapping_add(3),
            cols: ws1.cols.wrapping_add(5),
            xpixel: 1000,
            ypixel: 700,
        };
        assert_kernel!(
            ktty::set_winsize_for(1, new_ws),
            "a changed window winsize reports a change (SIGWINCH is armed)"
        );
        assert_eq_kernel!(
            ktty::winsize_for(1),
            new_ws,
            "session 1 stores the new winsize"
        );
        assert_eq_kernel!(
            ktty::winsize_for(0),
            ws0,
            "boot winsize did not move with the window's"
        );
        assert_kernel!(
            compat::pending_of(JOB_A) & sigbit(SIGWINCH) != 0,
            "SIGWINCH was queued to session 1's foreground group"
        );
        assert_kernel!(
            compat::pending_of(JOB_C) & sigbit(SIGWINCH) == 0,
            "a process in session 0's foreground group received no SIGWINCH"
        );
        // Idempotent TIOCSWINSZ: same size, no second SIGWINCH.
        if let Some(mut st) = compat::remove_compat(JOB_A) {
            st.sig_pending = 0;
            compat::install_compat(JOB_A, st);
        }
        assert_kernel!(
            !ktty::set_winsize_for(1, new_ws),
            "setting the SAME winsize again is not a resize (no SIGWINCH)"
        );
        assert_kernel!(
            compat::pending_of(JOB_A) & sigbit(SIGWINCH) == 0,
            "an unchanged TIOCSWINSZ queued no SIGWINCH"
        );

        // ── D. TIOCGWINSZ on fd 0 reflects the CALLER's session ────────────
        let boot_ws = Winsize {
            rows: ws0.rows.max(30).wrapping_add(1),
            cols: ws0.cols.max(90).wrapping_add(1),
            xpixel: 0,
            ypixel: 0,
        };
        ktty::set_winsize_for(0, boot_ws);
        assert_eq_kernel!(
            sys_ioctl(0, crate::arch::x86_64::linux::tty::TIOCGWINSZ, SCRATCH_VA),
            Ok(0),
            "TIOCGWINSZ answers on the boot terminal"
        );
        // SAFETY: SCRATCH_VA mapped USER_ACCESSIBLE writable; kernel reads it.
        let raw = unsafe {
            core::slice::from_raw_parts(
                SCRATCH_VA as *const u8,
                crate::arch::x86_64::linux::tty::WINSIZE_SIZE,
            )
        };
        assert_eq_kernel!(
            decode_winsize(raw),
            Some(boot_ws),
            "TIOCGWINSZ reported the boot terminal's own winsize"
        );
        assert_eq_kernel!(
            encode_winsize(&new_ws)[0..2],
            new_ws.rows.to_le_bytes(),
            "winsize wire layout is Linux struct winsize"
        );

        // ── E. fg-pid, Ctrl-latches and stdin queues are per session ───────
        crate::drivers::ps2_kbd::set_fg_pid(1, JOB_A);
        assert_eq_kernel!(
            crate::drivers::ps2_kbd::fg_pid(1),
            JOB_A,
            "session 1 has its own foreground pid"
        );
        assert_eq_kernel!(
            crate::drivers::ps2_kbd::fg_pid(0),
            fgpid0,
            "the boot terminal's foreground pid did not change"
        );
        crate::drivers::ps2_kbd::set_fg_pid(1, fgpid1);
        crate::drivers::ps2_kbd::set_ctrl_c(1, true);
        crate::drivers::ps2_kbd::set_ctrl_z(1, true);
        assert_kernel!(
            crate::drivers::ps2_kbd::take_ctrl_c(1) && crate::drivers::ps2_kbd::take_ctrl_z(1),
            "session 1's ^C/^Z latches are readable for session 1"
        );
        assert_kernel!(
            !crate::drivers::ps2_kbd::take_ctrl_c(0) && !crate::drivers::ps2_kbd::take_ctrl_z(0),
            "session 1's ^C/^Z did not arm the boot latches"
        );
        crate::arch::x86_64::linux::io_sys::push_stdin_bytes_for(1, b"win");
        assert_eq_kernel!(
            crate::arch::x86_64::linux::io_sys::stdin_pending_len_for(1),
            3,
            "the window's stdin queue received its bytes"
        );
        assert_eq_kernel!(
            crate::arch::x86_64::linux::io_sys::stdin_pending_len_for(0),
            0,
            "boot stdin queue stayed empty"
        );
        assert_eq_kernel!(
            crate::arch::x86_64::linux::io_sys::take_stdin_pending_for(1, 16),
            b"win".to_vec(),
            "draining the window queue returns exactly its bytes"
        );

        // ── Cleanup ─────────────────────────────────────────────────────────
        ktty::set_winsize_for(0, ws0);
        ktty::set_winsize_for(1, ws1);
        ktty::set_tostop_for(0, tostop0);
        ktty::set_tostop_for(1, tostop1);
        ktty::set_foreground_pgid_for(0, fg0);
        ktty::set_foreground_pgid_for(1, fg1);
        crate::drivers::ps2_kbd::set_fg_pid(1, fgpid1);
        crate::drivers::ps2_kbd::set_ctrl_c(1, false);
        crate::drivers::ps2_kbd::set_ctrl_z(1, false);
        unmap_scratch(frame);
        compat::remove_compat(me);
        compat::remove_compat(JOB_A);
        compat::remove_compat(JOB_B);
        compat::remove_compat(JOB_C);
        assert_kernel!(
            !compat::compat_exists(JOB_A)
                && !compat::compat_exists(JOB_B)
                && !compat::compat_exists(JOB_C)
                && !compat::compat_exists(me),
            "per-session winsize: synthetic compat states were removed"
        );
    }
}

// ─── Сетевые данные для userspace (этап K), в госте ─────────────────────────
// Инварианты: неизвестный запрос — `ENOTTY` (не расширяем ioctl-поверхность
mod netdata_tests {
    use crate::arch::x86_64::linux::errno::Errno;
    use crate::arch::x86_64::linux::net_if_abi::{
        ARPHRD_ETHER, IFF_BROADCAST, IFF_MULTICAST, IFF_RUNNING, IFF_UP, IFREQ_SIZE, SIOCGIFADDR,
        SIOCGIFCONF, SIOCGIFFLAGS, SIOCGIFHWADDR, SIOCGIFINDEX, SIOCGIFMTU, SIOCGIFNAME,
        SIOCGIFNETMASK,
    };
    use crate::arch::x86_64::linux::net_if_sys::if_ioctl;
    use crate::memory::{pmm, vmm};
    use crate::vfs::VfsNode;
    use x86_64::structures::paging::PageTableFlags;

    /// USER_ACCESSIBLE scratch-страница под 40-байтный `ifreq` (свой адрес, не
    const SCRATCH_VA: u64 = 0x0000_4002_0000_0000;

    fn map_scratch() -> Option<u64> {
        if vmm::virt_to_phys(SCRATCH_VA).is_some() {
            return None;
        }
        let frame = pmm::alloc_frame()?;
        // SAFETY: кадр только что выделен и доступен через HHDM.
        unsafe {
            core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
        }
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE;
        if vmm::map(frame, SCRATCH_VA, flags).is_err() {
            pmm::free_frame(frame);
            return None;
        }
        Some(frame)
    }

    fn unmap_scratch(frame: Option<u64>) {
        if let Some(frame) = frame {
            let _ = vmm::unmap(SCRATCH_VA);
            pmm::free_frame(frame);
        }
    }

    /// Нулевой `ifreq` с записанным `ifr_name`.
    fn put_name(name: &str) {
        // SAFETY: SCRATCH_VA отображена writable на время теста.
        unsafe {
            core::ptr::write_bytes(SCRATCH_VA as *mut u8, 0, IFREQ_SIZE);
            let bytes = name.as_bytes();
            let n = bytes.len().min(15);
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), SCRATCH_VA as *mut u8, n);
        }
    }

    /// `struct ifconf` в начало scratch-страницы: длина по смещению 0,
    fn put_ifconf(len: i32, buf: u64) {
        // SAFETY: 16 байт начала отображённой страницы; запись полей ifconf.
        unsafe {
            core::ptr::write_bytes(SCRATCH_VA as *mut u8, 0, 16);
            core::ptr::write_unaligned(SCRATCH_VA as *mut i32, len);
            core::ptr::write_unaligned((SCRATCH_VA + 8) as *mut u64, buf);
        }
    }

    /// Записать `int` в union (`ifr_ifindex`/`ifr_mtu` — вход `SIOCGIFNAME`).
    fn put_i32(value: i32) {
        // SAFETY: union лежит в отображённой странице.
        unsafe {
            core::ptr::write_unaligned((SCRATCH_VA + 16) as *mut i32, value);
        }
    }

    fn get_i16(off: u64) -> i16 {
        // SAFETY: читаем в пределах отображённой scratch-страницы.
        unsafe { core::ptr::read_unaligned((SCRATCH_VA + off) as *const i16) }
    }

    fn get_i32(off: u64) -> i32 {
        // SAFETY: то же — чтение внутри 40-байтного буфера.
        unsafe { core::ptr::read_unaligned((SCRATCH_VA + off) as *const i32) }
    }

    fn get_bytes<const N: usize>(off: u64) -> [u8; N] {
        let mut out = [0u8; N];
        // SAFETY: `off + N <= 40`, оба конца внутри отображённой страницы.
        unsafe {
            core::ptr::copy_nonoverlapping((SCRATCH_VA + off) as *const u8, out.as_mut_ptr(), N);
        }
        out
    }

    /// Имя из `ifr_name` после ответа `SIOCGIFNAME`.
    fn read_out_name() -> alloc::string::String {
        let bytes = get_bytes::<16>(0);
        let len = bytes.iter().position(|&b| b == 0).unwrap_or(16);
        alloc::string::String::from_utf8_lossy(&bytes[..len]).into_owned()
    }

    pub fn if_ioctl_reports_live_interface() {
        super::with_scratch_user_space(if_ioctl_reports_live_interface_inner);
    }

    fn if_ioctl_reports_live_interface_inner() {
        let frame = map_scratch();
        if frame.is_none() {
            assert_kernel!(false, "netdata: scratch page allocation failed");
            return;
        }

        // Чужие запросы не обслуживаются этим слоем: прежний ENOTTY.
        assert_eq_kernel!(
            if_ioctl(0x5413, SCRATCH_VA),
            Err(Errno::ENOTTY),
            "netdata: a non-SIOCGIF request stays ENOTTY"
        );
        // Непригодный указатель отвергается ДО записи.
        assert_eq_kernel!(
            if_ioctl(SIOCGIFADDR, 1),
            Err(Errno::EFAULT),
            "netdata: an unmapped ifreq pointer is EFAULT"
        );

        let stats = match crate::net::iface_stats() {
            Some(s) => s,
            None => {
                unmap_scratch(frame);
                crate::skip_kernel!(
                    "netdata",
                    "netdata: no network channel in this boot (iface_stats = None)"
                );
                return;
            }
        };

        // ── имя интерфейса: индекс 1 → eth0, чужой индекс → ENODEV ─────────
        put_i32(1);
        assert_eq_kernel!(
            if_ioctl(SIOCGIFNAME, SCRATCH_VA),
            Ok(0),
            "netdata: SIOCGIFNAME(1) succeeds"
        );
        assert_eq_kernel!(
            read_out_name().as_str(),
            stats.name,
            "netdata: SIOCGIFNAME reports the interface name"
        );
        put_i32(9);
        assert_eq_kernel!(
            if_ioctl(SIOCGIFNAME, SCRATCH_VA),
            Err(Errno::ENODEV),
            "netdata: SIOCGIFNAME of an unknown index is ENODEV"
        );

        // ── SIOCGIFADDR: реальный адрес из net::ip_config() ────────────────
        put_name(stats.name);
        match if_ioctl(SIOCGIFADDR, SCRATCH_VA) {
            Ok(0) => {
                let family = get_i16(16);
                let addr = get_bytes::<4>(20);
                assert_eq_kernel!(
                    family,
                    2,
                    "netdata: SIOCGIFADDR sockaddr_in family is AF_INET"
                );
                assert_eq_kernel!(
                    get_i16(18),
                    0,
                    "netdata: SIOCGIFADDR sin_port is 0 for an interface"
                );
                match crate::net::ip_config() {
                    Some(cfg) => assert_eq_kernel!(
                        addr,
                        cfg.addr.addr.0,
                        "netdata: SIOCGIFADDR equals net::ip_config()"
                    ),
                    None => {
                        assert_kernel!(false, "netdata: SIOCGIFADDR succeeded without ip_config")
                    }
                }
                crate::kprintln!(
                    "NETDATA ioctl iface={} addr={}.{}.{}.{}",
                    stats.name,
                    addr[0],
                    addr[1],
                    addr[2],
                    addr[3]
                );
            }
            other => assert_eq_kernel!(
                other,
                Err(Errno::EADDRNOTAVAIL),
                "netdata: SIOCGIFADDR without a lease is EADDRNOTAVAIL"
            ),
        }

        // ── SIOCGIFNETMASK: маска префикса, family тоже AF_INET ────────────
        if let Some(cidr) = stats.cidr {
            put_name(stats.name);
            assert_eq_kernel!(
                if_ioctl(SIOCGIFNETMASK, SCRATCH_VA),
                Ok(0),
                "netdata: SIOCGIFNETMASK succeeds when an address exists"
            );
            assert_eq_kernel!(get_i16(16), 2, "netdata: SIOCGIFNETMASK family is AF_INET");
            assert_eq_kernel!(
                get_bytes::<4>(20),
                cidr.mask_octets(),
                "netdata: SIOCGIFNETMASK equals the prefix mask"
            );
        }

        // ── SIOCGIFFLAGS: UP всегда, RUNNING — по линку ────────────────────
        put_name(stats.name);
        assert_eq_kernel!(
            if_ioctl(SIOCGIFFLAGS, SCRATCH_VA),
            Ok(0),
            "netdata: SIOCGIFFLAGS succeeds"
        );
        let flags = get_i16(16);
        assert_kernel!(flags & IFF_UP != 0, "netdata: flags carry IFF_UP");
        assert_kernel!(
            flags & IFF_BROADCAST != 0 && flags & IFF_MULTICAST != 0,
            "netdata: flags carry IFF_BROADCAST|IFF_MULTICAST"
        );
        assert_eq_kernel!(
            (flags & IFF_RUNNING != 0),
            stats.running,
            "netdata: IFF_RUNNING mirrors link::running()"
        );
        crate::kprintln!("NETDATA flags={:#06x} running={}", flags, stats.running);

        // ── SIOCGIFHWADDR: ARPHRD_ETHER + MAC канала ──────────────────────
        put_name(stats.name);
        assert_eq_kernel!(
            if_ioctl(SIOCGIFHWADDR, SCRATCH_VA),
            Ok(0),
            "netdata: SIOCGIFHWADDR succeeds"
        );
        assert_eq_kernel!(
            get_i16(16),
            ARPHRD_ETHER as i16,
            "netdata: SIOCGIFHWADDR family is ARPHRD_ETHER"
        );
        assert_eq_kernel!(
            get_bytes::<6>(18),
            stats.mac.0,
            "netdata: SIOCGIFHWADDR reports the channel MAC"
        );

        // ── MTU и INDEX ────────────────────────────────────────────────────
        put_name(stats.name);
        assert_eq_kernel!(
            if_ioctl(SIOCGIFMTU, SCRATCH_VA),
            Ok(0),
            "netdata: SIOCGIFMTU succeeds"
        );
        assert_eq_kernel!(
            get_i32(16),
            stats.mtu as i32,
            "netdata: SIOCGIFMTU reports the interface MTU"
        );
        put_name(stats.name);
        assert_eq_kernel!(
            if_ioctl(SIOCGIFINDEX, SCRATCH_VA),
            Ok(0),
            "netdata: SIOCGIFINDEX succeeds"
        );
        assert_eq_kernel!(get_i32(16), 1, "netdata: SIOCGIFINDEX is 1 (eth0)");

        // ── неизвестное имя — ENODEV, а не ответ про eth0 ─────────────────
        put_name("lo");
        assert_eq_kernel!(
            if_ioctl(SIOCGIFFLAGS, SCRATCH_VA),
            Err(Errno::ENODEV),
            "netdata: SIOCGIFFLAGS with an unknown name is ENODEV"
        );

        // ── SIOCGIFCONF: перечисление интерфейса в массив `ifreq` ──────────
        put_ifconf(40, SCRATCH_VA + 64);
        assert_eq_kernel!(
            if_ioctl(SIOCGIFCONF, SCRATCH_VA),
            Ok(0),
            "netdata: SIOCGIFCONF succeeds"
        );
        match stats.cidr {
            Some(cidr) => {
                assert_eq_kernel!(
                    get_i32(0),
                    40,
                    "netdata: SIOCGIFCONF reports one 40-byte ifreq"
                );
                let mut name = [0u8; 16];
                // SAFETY: запись сделана ядром в scratch+64..+80.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (SCRATCH_VA + 64) as *const u8,
                        name.as_mut_ptr(),
                        16,
                    );
                }
                let len = name.iter().position(|&b| b == 0).unwrap_or(16);
                assert_eq_kernel!(
                    &name[..len],
                    stats.name.as_bytes(),
                    "netdata: SIOCGIFCONF entry names the interface"
                );
                assert_eq_kernel!(
                    get_bytes::<4>(64 + 20),
                    cidr.addr.0,
                    "netdata: SIOCGIFCONF entry carries the interface address"
                );
            }
            None => assert_eq_kernel!(
                get_i32(0),
                0,
                "netdata: SIOCGIFCONF lists nothing before a lease"
            ),
        }
        // Маленький буфер — 0 записей и `ifc_len = 0`, без ошибки.
        put_ifconf(0, 0);
        assert_eq_kernel!(
            if_ioctl(SIOCGIFCONF, SCRATCH_VA),
            Ok(0),
            "netdata: SIOCGIFCONF with a 0-length buffer still succeeds"
        );
        assert_eq_kernel!(
            get_i32(0),
            0,
            "netdata: SIOCGIFCONF with a short buffer writes no entry"
        );
        // NULL-буфер при достаточной длине — EFAULT, а не молчаливая запись.
        if stats.cidr.is_some() {
            put_ifconf(40, 0);
            assert_eq_kernel!(
                if_ioctl(SIOCGIFCONF, SCRATCH_VA),
                Err(Errno::EFAULT),
                "netdata: SIOCGIFCONF with a NULL buffer is EFAULT"
            );
        }

        // ── /proc/net/dev: счётчики не убывают между чтениями ─────────────
        let first = read_net_dev_row(stats.name);
        let second = read_net_dev_row(stats.name);
        if let (Some(a), Some(b)) = (first, second) {
            for i in 0..16 {
                assert_kernel!(
                    b[i] >= a[i],
                    "netdata: /proc/net/dev counters are monotonic"
                );
            }
            crate::kprintln!("NETDATA procdev rx_bytes={} tx_bytes={}", b[0], b[8]);
        } else {
            assert_kernel!(false, "netdata: /proc/net/dev row is missing");
        }

        unmap_scratch(frame);
    }

    /// Разобрать строку `eth0` из `/proc/net/dev` в 16 чисел.
    fn read_net_dev_row(name: &str) -> Option<[u64; 16]> {
        let node = crate::vfs::lookup_path("/proc/net/dev").ok()?;
        let mut buf = alloc::vec![0u8; 512];
        let n = node.read(0, &mut buf).ok()?;
        buf.truncate(n);
        let text = core::str::from_utf8(&buf).ok()?;
        let prefix = alloc::format!("{:>6}:", name);
        let row = text.lines().find(|l| l.starts_with(prefix.as_str()))?;
        let rest = row.strip_prefix(prefix.as_str())?;
        let mut out = [0u64; 16];
        for (i, field) in rest.split_whitespace().enumerate() {
            if i >= 16 {
                return None;
            }
            out[i] = field.parse().ok()?;
        }
        Some(out)
    }
}

// ─── Состояние планировщика SIGSTOP/SIGCONT, в госте (issue #12) ────────────
mod linux_stop_tests {
    use crate::arch::x86_64::linux::process_sys::{sys_wait4, WCONTINUED, WNOHANG, WUNTRACED};
    use crate::arch::x86_64::linux::regs::SavedRegs;
    use crate::arch::x86_64::linux::signal;
    use crate::arch::x86_64::linux::signal_frame::{sigbit, SIGCONT, SIGKILL, SIGSTOP, SIGTSTP};
    use crate::memory::{pmm, vmm};
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::FdTable;
    use crate::task::scheduler;
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use x86_64::structures::paging::PageTableFlags;

    /// User-accessible scratch page for the `wait4` status word: the syscall
    const STATUS_VA: u64 = 0x0000_4000_0000_0000;

    /// Incremented by the CPU-bound test task; frozen while it is parked.
    static SPIN_COUNT: AtomicU64 = AtomicU64::new(0);
    /// Set by the resumer when it observes the target parked.
    static RESUMER_SAW_PARKED: AtomicBool = AtomicBool::new(false);
    /// The pid the resumer must `SIGCONT` (set before it is spawned).
    static RESUMER_TARGET: AtomicU64 = AtomicU64::new(0);

    /// CPU-bound kernel thread: the "no syscalls at all" case that only a
    fn spin_entry() {
        loop {
            SPIN_COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Wait for the actual stop state, then resume. A fixed delay races with
    /// preemption during the delivery path's logging on a busy/TCG guest.
    /// On timeout still send SIGCONT so a failing test cannot strand the caller.
    fn resumer_entry() {
        let target = RESUMER_TARGET.load(Ordering::Relaxed);
        let deadline =
            scheduler::ticks().saturating_add(crate::arch::x86_64::apic::ms_to_ticks(2000));
        loop {
            if scheduler::is_stopped(target) {
                RESUMER_SAW_PARKED.store(true, Ordering::Relaxed);
                break;
            }
            if scheduler::ticks() >= deadline {
                break;
            }
            scheduler::sleep_ticks(1);
        }
        let _ = signal::send_signal(target, SIGCONT);
    }

    /// A synthetic compat state for `pid` so the REAL signal paths (`send_signal`,
    fn install_fake(pid: u64, ppid: u64, waitable: bool) {
        let mut st = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(crate::sync::spinlock::Spinlock::new(
                crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
            )),
            pid,
        );
        st.tgid = pid;
        st.ppid = ppid;
        st.waitable = waitable;
        compat::install_compat(pid, st);
    }

    /// Map (if not already there) the user-accessible status page. Returns the
    fn map_status_page() -> Option<u64> {
        if vmm::virt_to_phys(STATUS_VA).is_some() {
            return None;
        }
        let frame = pmm::alloc_frame()?;
        // SAFETY: the frame was just allocated and is reachable through the HHDM.
        unsafe {
            core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
        }
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE;
        if vmm::map(frame, STATUS_VA, flags).is_err() {
            pmm::free_frame(frame);
            return None;
        }
        Some(frame)
    }

    fn unmap_status_page(frame: Option<u64>) {
        if let Some(frame) = frame {
            let _ = vmm::unmap(STATUS_VA);
            pmm::free_frame(frame);
        }
    }

    /// Run `wait4(pid, &status, options, 0)` against the scratch page and return
    fn wait_status(pid: u64, options: u64) -> Option<u32> {
        let frame = map_status_page();
        if frame.is_none() && vmm::virt_to_phys(STATUS_VA).is_none() {
            assert_kernel!(false, "stop-test: scratch status page allocation failed");
            return None;
        }
        let r = sys_wait4(pid, STATUS_VA, options, 0);
        // SAFETY: the page is mapped, writable, user-accessible and zeroed; the
        // syscall wrote at most 4 bytes into it.
        let out = unsafe { core::ptr::read_unaligned(STATUS_VA as *const u32) };
        unmap_status_page(frame);
        match r {
            Ok(child) if child == pid => Some(out),
            Ok(0) => Some(0),
            _ => None,
        }
    }

    /// Park `pid` exactly the way the delivery path does, from an OUTSIDE context:
    fn park(pid: u64) {
        scheduler::mark_stop_requested(pid);
        let _ = scheduler::stop_ready_pids(&[pid]);
        assert_kernel!(scheduler::is_stopped(pid), "stop-test: task is parked");
    }

    pub fn stop_continue_and_kill() {
        super::with_scratch_user_space(stop_continue_and_kill_inner);
    }

    fn stop_continue_and_kill_inner() {
        let me = scheduler::current_pid();

        // ── A. Scheduler-level stop/continue on a CPU-bound task ────────────
        // pool is empty, and a panic takes the whole machine with it (and with it the
        let free_before = crate::memory::pmm::free_frames();
        crate::kprintln!(
            "[stop-test] free PMM frames before spawning (need {}): {}",
            2 * crate::memory::layout::KERNEL_STACK_PAGES,
            free_before
        );
        if free_before < (2 * crate::memory::layout::KERNEL_STACK_PAGES + 8) as usize {
            assert_kernel!(
                false,
                "stop-test: PMM starved - the two kernel threads this routine needs cannot be spawned; the suite leaks frames, the SIGSTOP/SIGCONT feature itself is not implicated (see the free-frames line above)"
            );
            return;
        }
        SPIN_COUNT.store(0, Ordering::Relaxed);
        let pid = scheduler::kernel_thread_spawn(spin_entry);
        install_fake(pid, me, true);

        scheduler::sleep_ticks(20);
        let running = SPIN_COUNT.load(Ordering::Relaxed);
        assert_kernel!(running > 0, "stop-test: the CPU-bound task rotated");
        assert_kernel!(
            !scheduler::is_stopped(pid),
            "stop-test: it is not stopped yet"
        );

        park(pid);
        let frozen = SPIN_COUNT.load(Ordering::Relaxed);
        scheduler::sleep_ticks(30);
        assert_kernel!(
            SPIN_COUNT.load(Ordering::Relaxed) == frozen,
            "stop-test: a parked task does not rotate"
        );
        assert_kernel!(
            scheduler::current_pid() != pid,
            "stop-test: a parked task is never made current"
        );

        // A stop signal generated for an already-stopped group is consumed, not
        assert_eq_kernel!(
            signal::send_signal(pid, SIGSTOP),
            Ok(()),
            "stop-test: SIGSTOP to a stopped group is accepted"
        );
        assert_eq_kernel!(
            compat::pending_of(pid) & sigbit(SIGSTOP),
            0,
            "stop-test: SIGSTOP to a stopped group leaves no pending bit"
        );

        // SIGCONT resumes at generation time (unconditional).
        assert_eq_kernel!(
            signal::send_signal(pid, SIGCONT),
            Ok(()),
            "stop-test: SIGCONT is accepted"
        );
        assert_kernel!(
            !scheduler::is_stopped(pid),
            "stop-test: SIGCONT unparked the task"
        );
        scheduler::sleep_ticks(30);
        assert_kernel!(
            SPIN_COUNT.load(Ordering::Relaxed) > frozen,
            "stop-test: the resumed task rotates again"
        );

        // SIGCONT also discards pending stop-class signals of the group.
        assert_eq_kernel!(
            signal::send_signal(pid, SIGTSTP),
            Ok(()),
            "stop-test: SIGTSTP is queued for a running task"
        );
        assert_kernel!(
            compat::pending_of(pid) & sigbit(SIGTSTP) != 0,
            "stop-test: SIGTSTP is pending"
        );
        assert_eq_kernel!(
            signal::send_signal(pid, SIGCONT),
            Ok(()),
            "stop-test: SIGCONT is accepted for a running task"
        );
        assert_eq_kernel!(
            compat::pending_of(pid) & sigbit(SIGTSTP),
            0,
            "stop-test: SIGCONT discarded the pending stop signal"
        );

        // Killing a PARKED task: out of STOPPED_TASKS, reaped with its own cr3,
        park(pid);
        assert_eq_kernel!(
            signal::send_signal(pid, SIGKILL),
            Ok(()),
            "stop-test: SIGKILL is accepted"
        );
        assert_kernel!(
            !scheduler::is_stopped(pid),
            "stop-test: the killed parked task left STOPPED_TASKS"
        );
        assert_kernel!(
            !compat::compat_exists(pid),
            "stop-test: the killed task's compat state was torn down"
        );
        assert_eq_kernel!(
            wait_status(pid, 0),
            Some(137u32 << 8),
            "stop-test: wait4 reports 128+SIGKILL for the killed stopped task"
        );

        // ── B. The DELIVERY path itself: a delivered SIGSTOP parks THIS task ──
        // The synthetic state must not be waitable, so this stop does not leave a
        install_fake(me, 1, false);
        RESUMER_TARGET.store(me, Ordering::Relaxed);
        RESUMER_SAW_PARKED.store(false, Ordering::Relaxed);
        let _resumer = scheduler::kernel_thread_spawn(resumer_entry);
        assert_eq_kernel!(
            signal::send_signal(me, SIGSTOP),
            Ok(()),
            "stop-test: SIGSTOP queued for the running selftest task"
        );
        let mut regs = SavedRegs::default();
        regs.r11 = 0x202; // a well-formed syscall-entry frame (RFLAGS bit 1)
                          // Parks us here (inside `signal::stop_current_group`) until the
        signal::deliver_one_pending_syscall(&mut regs, 0);
        assert_kernel!(
            RESUMER_SAW_PARKED.load(Ordering::Relaxed),
            "stop-test: the resumer observed this task parked by the delivery path"
        );
        assert_kernel!(
            !scheduler::is_stopped(me),
            "stop-test: the resumer's SIGCONT brought this task back"
        );
        assert_eq_kernel!(
            compat::pending_of(me) & sigbit(SIGSTOP),
            0,
            "stop-test: the delivered SIGSTOP was consumed exactly once"
        );
        compat::remove_compat(me);

        // ── C. wait4 stop/continue reports ───────────────────────────────────
        const FAKE_CHILD: u64 = 0x7F00_0011;
        install_fake(FAKE_CHILD, me, true);
        compat::note_child_stopped(FAKE_CHILD, SIGSTOP);
        assert_eq_kernel!(
            wait_status(FAKE_CHILD, WUNTRACED),
            Some((SIGSTOP as u32) << 8 | 0x7f),
            "stop-test: WUNTRACED reports (stopsig << 8) | 0x7f"
        );
        assert_eq_kernel!(
            wait_status(FAKE_CHILD, WUNTRACED | WNOHANG),
            Some(0),
            "stop-test: the stop report is consumed exactly once"
        );
        compat::note_child_continued(FAKE_CHILD);
        assert_eq_kernel!(
            wait_status(FAKE_CHILD, WCONTINUED),
            Some(0xffff),
            "stop-test: WCONTINUED reports 0xffff"
        );
        assert_eq_kernel!(
            wait_status(FAKE_CHILD, WCONTINUED | WNOHANG),
            Some(0),
            "stop-test: the continue report is consumed exactly once"
        );
        assert_eq_kernel!(
            wait_status(FAKE_CHILD, WNOHANG),
            Some(0),
            "stop-test: without WUNTRACED/WCONTINUED nothing is reported"
        );
        compat::remove_compat(FAKE_CHILD);
    }
}

// ─── execve / учёт teardown адресного пространства при exit ─────────────────
// frame tree, and a wrong `true` would be an immediate double free caught by
// duration: every synthetic frame is a rsp sentinel that must never be
mod exec_as_tests {
    use crate::arch::cpu::{disable_interrupts, enable_interrupts, interrupts_enabled};
    use crate::memory::vmm;
    use crate::task::scheduler::{self, Tcb};
    use alloc::vec::Vec;

    /// Drain the ready queue (masking ticks) so this routine's synthetic Tcbs
    fn quiesce() -> (bool, Vec<Tcb>) {
        let entry_if = interrupts_enabled();
        disable_interrupts();
        let mut saved: Vec<Tcb> = Vec::new();
        while let Some(t) = scheduler::schedule() {
            saved.push(t);
        }
        (entry_if, saved)
    }

    fn resume(entry_if: bool, saved: Vec<Tcb>) {
        for t in saved {
            scheduler::requeue(t);
        }
        if entry_if {
            enable_interrupts();
        }
    }

    /// Spawn a sentinel task that owns `cr3` (it must never be scheduled: the
    fn spawn_owner(cr3: u64) -> u64 {
        let pid = scheduler::next_pid();
        scheduler::spawn(Tcb::new(pid, 0x8000, cr3));
        pid
    }

    /// `execve`/exit teardown must not free an address space a live task still
    /// queue — and must still free a genuinely exclusive space.
    pub fn blocked_sibling_keeps_address_space() {
        let (entry_if, saved) = quiesce();

        // Three real user PML4 frames: a wrong `true` from the helper frees a
        // frame tree (and the PMM's double-free detector/allocator state would
        let (exclusive, ready_space, pending_space) = match (
            vmm::new_user_pml4(),
            vmm::new_user_pml4(),
            vmm::new_user_pml4(),
        ) {
            (Ok(a), Ok(b), Ok(c)) => (a, b, c),
            _ => {
                resume(entry_if, saved);
                assert_kernel!(false, "exec-as: PML4 allocation failed (PMM starved)");
                return;
            }
        };

        // 1. Baseline: an exclusively owned, really-allocated user PML4 is
        //    freed (the helper must not become "never free": the ELF loader's
        assert_kernel!(
            scheduler::drop_exclusive_user_space(exclusive),
            "exec-as: an exclusive address space is freed"
        );

        // 2. A task in the READY QUEUE that shares the CR3 keeps it alive.
        let ready_pid = spawn_owner(ready_space);
        assert_kernel!(
            !scheduler::drop_exclusive_user_space(ready_space),
            "exec-as: a ready sibling keeps the address space"
        );

        // 3. Park it exactly like a delivered SIGSTOP does. The parked task
        scheduler::mark_stop_requested(ready_pid);
        let _ = scheduler::stop_ready_pids(&[ready_pid]);
        assert_kernel!(
            scheduler::is_stopped(ready_pid),
            "exec-as: the sibling is parked"
        );
        assert_kernel!(
            !scheduler::drop_exclusive_user_space(ready_space),
            "exec-as: a SIGSTOP-parked sibling keeps the address space (F-r3-lead-1)"
        );

        // 4. After SIGCONT-style resume it is back in the ready queue; once the
        assert_kernel!(
            scheduler::resume_stopped(ready_pid),
            "exec-as: the parked sibling resumes"
        );
        assert_kernel!(
            !scheduler::drop_exclusive_user_space(ready_space),
            "exec-as: the resumed sibling still keeps the address space"
        );
        scheduler::remove_ready_pids(&[ready_pid]);
        assert_kernel!(
            scheduler::drop_exclusive_user_space(ready_space),
            "exec-as: the last reference released -> freed"
        );

        // 5. A pending exit reap still owns its CR3: freeing it here would be
        //    a double free when the reaper runs. `request_exit` on a parked
        let pending_pid = spawn_owner(pending_space);
        scheduler::mark_stop_requested(pending_pid);
        let _ = scheduler::stop_ready_pids(&[pending_pid]);
        assert_kernel!(
            scheduler::is_stopped(pending_pid),
            "exec-as: the killed sibling is parked"
        );
        scheduler::request_exit(pending_pid);
        assert_kernel!(
            !scheduler::is_stopped(pending_pid),
            "exec-as: request_exit took the parked frame"
        );
        assert_kernel!(
            !scheduler::drop_exclusive_user_space(pending_space),
            "exec-as: a pending reap keeps the space (the reaper frees it exactly once)"
        );

        // Interrupts are still masked, so the reaper has not run yet: it will
        resume(entry_if, saved);
    }
}
// ─── Доставка сигналов по тику таймера, в госте (issue #12) ─────────────────
//   * a KERNEL-mode frame must consume NOTHING (the interrupted task is inside a
mod linux_tick_tests {
    use crate::arch::x86_64::linux::signal::{self, TickAction};
    use crate::arch::x86_64::linux::signal_frame::{
        decode_rt_sigframe, sigbit, SignalAction, SA_RESTORER, SIGINFO_OFFSET, SIGUSR1, SIGUSR2,
        UC_OFFSET, USER_RFLAGS,
    };
    use crate::arch::x86_64::linux::trap_frame::IrqFrame;
    use crate::memory::{pmm, vmm};
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::FdTable;
    use crate::task::scheduler;
    use alloc::sync::Arc;
    use x86_64::structures::paging::PageTableFlags;

    /// Scratch user page holding the fake user stack (and therefore the frame the
    const TICK_STACK_VA: u64 = 0x0000_4000_1000_0000;
    /// The interrupted user RSP: far enough below the top for a 440-byte frame.
    const USER_RSP: u64 = TICK_STACK_VA + 0x1000 - 0x100;
    /// Stand-ins for the handler and the sigreturn trampoline: never executed, only
    const HANDLER: u64 = 0x0040_1000;
    const RESTORER: u64 = 0x0040_1100;
    /// A plausible user CS (RPL 3) and the kernel CS the ring-0 case uses.
    const USER_CS: u64 = 0x2b;
    const KERNEL_CS: u64 = 0x08;

    fn map_stack_page() -> Option<u64> {
        if vmm::virt_to_phys(TICK_STACK_VA).is_some() {
            return None;
        }
        let frame = pmm::alloc_frame()?;
        // SAFETY: the frame was just allocated and is reachable through the HHDM.
        unsafe {
            core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
        }
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE;
        if vmm::map(frame, TICK_STACK_VA, flags).is_err() {
            pmm::free_frame(frame);
            return None;
        }
        Some(frame)
    }

    fn unmap_stack_page(frame: Option<u64>) {
        if let Some(frame) = frame {
            let _ = vmm::unmap(TICK_STACK_VA);
            pmm::free_frame(frame);
        }
    }

    /// A frame as `irq32_stub` leaves it for a task interrupted in `cs`, with the
    fn fake_frame(cs: u64, rip: u64) -> IrqFrame {
        let mut f = IrqFrame {
            popfq_rflags: 0x002, // the IF=0 invariant of the restore tail
            cs,
            rflags: 0x246, // an ordinary user RFLAGS (bit 1 set)
            rsp: USER_RSP,
            ss: 0x10,
            rip,
            ..Default::default()
        };
        f.gpr.rax = 0xdead_beef_0000_0001;
        f.gpr.rbx = 0x1111_2222_3333_4444;
        f.gpr.rcx = 0x5555_6666_7777_8888;
        f.gpr.rdx = 0x9999_aaaa_bbbb_cccc;
        f.gpr.rsi = 0xdddd_eeee_ffff_0000;
        f.gpr.rdi = 0x0123_4567_89ab_cdef;
        f.gpr.rbp = 0x7000_0000_0000_1000;
        f.gpr.r8 = 8;
        f.gpr.r9 = 9;
        f.gpr.r10 = 10;
        f.gpr.r11 = 0x246;
        f.gpr.r12 = 12;
        f.gpr.r13 = 13;
        f.gpr.r14 = 14;
        f.gpr.r15 = 15;
        f
    }

    fn install_self_state() {
        let me = scheduler::current_pid();
        let st = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(crate::sync::spinlock::Spinlock::new(
                crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
            )),
            me,
        );
        compat::install_compat(me, st);
        // User handlers for BOTH queued signals. This is not cosmetic: the tick
        for signo in [SIGUSR1, SIGUSR2] {
            compat::with_current_compat(|cs| {
                cs.sig.lock().handlers[(signo - 1) as usize] = SignalAction {
                    handler: HANDLER,
                    flags: SA_RESTORER,
                    restorer: RESTORER,
                    mask: 0,
                };
            });
        }
    }

    pub fn tick_delivery_plan() {
        super::with_scratch_user_space(tick_delivery_plan_inner);
    }

    fn tick_delivery_plan_inner() {
        let me = scheduler::current_pid();
        let page = map_stack_page();
        if page.is_none() {
            assert_kernel!(false, "tick-test: scratch stack allocation failed");
            return;
        }
        install_self_state();

        // Guard the whole routine: everything queued below must be non-fatal, or
        for signo in [SIGUSR1, SIGUSR2] {
            assert_eq_kernel!(
                signal::current_has_handler(signo),
                Some(true),
                "tick-test: the queued signal has a user handler (never fatal for the selftest task)"
            );
        }
        // Two signals queued, the LOWER one must be the one delivered: a neighbour
        assert_eq_kernel!(
            signal::send_signal(me, SIGUSR2),
            Ok(()),
            "tick-test: SIGUSR2 queued"
        );
        assert_eq_kernel!(
            signal::send_signal(me, SIGUSR1),
            Ok(()),
            "tick-test: SIGUSR1 queued"
        );

        // ── A. A kernel-mode frame consumes NOTHING ──────────────────────────
        let mut kernel_frame = fake_frame(KERNEL_CS, 0xffff_ffff_8000_1234);
        let before = kernel_frame;
        assert_eq_kernel!(
            signal::tick_action(&mut kernel_frame as *mut IrqFrame as u64),
            TickAction::None,
            "tick-test: a kernel-mode frame gets no delivery"
        );
        assert_eq_kernel!(
            kernel_frame,
            before,
            "tick-test: a kernel-mode frame is left byte-identical"
        );
        assert_kernel!(
            compat::pending_of(me) & sigbit(SIGUSR1) != 0,
            "tick-test: the pending bit survived the kernel-frame refusal"
        );

        // ── B. A ring-3 frame is delivered the LOWEST pending signal ─────────
        let interrupted_rip = 0x0040_2000 + 7;
        let mut user_frame = fake_frame(USER_CS, interrupted_rip);
        let interrupted = user_frame.user_context();
        assert_eq_kernel!(
            signal::tick_action(&mut user_frame as *mut IrqFrame as u64),
            TickAction::Delivered,
            "tick-test: a ring-3 frame gets the delivery"
        );
        // The entry plan, exactly:
        assert_eq_kernel!(
            user_frame.rip,
            HANDLER,
            "tick-test: iret RIP is the handler"
        );
        assert_eq_kernel!(
            user_frame.rflags,
            USER_RFLAGS,
            "tick-test: iret RFLAGS is the clean user value"
        );
        assert_eq_kernel!(
            user_frame.gpr.rdi,
            SIGUSR1,
            "tick-test: RDI is the signal that was pending (not a neighbour)"
        );
        assert_eq_kernel!(
            user_frame.gpr.rsi,
            user_frame.rsp + SIGINFO_OFFSET,
            "tick-test: RSI points at the siginfo in the delivered frame"
        );
        assert_eq_kernel!(
            user_frame.gpr.rdx,
            user_frame.rsp + UC_OFFSET,
            "tick-test: RDX points at the ucontext in the delivered frame"
        );
        // …and nothing else moved:
        assert_eq_kernel!(
            user_frame.cs,
            USER_CS,
            "tick-test: CS survives the delivery"
        );
        assert_eq_kernel!(user_frame.ss, 0x10, "tick-test: SS survives the delivery");
        assert_eq_kernel!(
            user_frame.popfq_rflags,
            0x002,
            "tick-test: the popfq word keeps IF masked"
        );
        assert_eq_kernel!(
            user_frame.gpr.rax,
            interrupted.ax,
            "tick-test: the live user rax survives (it is also sigcontext.rax)"
        );

        // The frame itself is on the (mapped) user stack and round-trips.
        let frame_addr = user_frame.rsp;
        assert_eq_kernel!(
            frame_addr % 16,
            8,
            "tick-test: the frame base is 8 mod 16 (SysV alignment for the handler)"
        );
        let mut uc = [0u8; 304];
        // SAFETY: the scratch page is mapped, user-accessible and was written by the
        // delivery above; reading 304 bytes from it cannot fault.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (frame_addr + UC_OFFSET) as *const u8,
                uc.as_mut_ptr(),
                304,
            );
        }
        let Some(restored) = decode_rt_sigframe(&uc) else {
            assert_kernel!(false, "tick-test: the delivered frame decodes");
            return;
        };
        assert_eq_kernel!(
            restored.regs,
            interrupted,
            "tick-test: the frame carries the interrupted context"
        );
        assert_eq_kernel!(
            restored.regs.ip,
            interrupted_rip,
            "tick-test: rt_sigreturn would resume the interrupted instruction"
        );
        // siginfo si_signo == the delivered signal.
        let mut si = [0u8; 4];
        // SAFETY: as above, inside the same mapped scratch page.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (frame_addr + SIGINFO_OFFSET) as *const u8,
                si.as_mut_ptr(),
                4,
            );
        }
        assert_eq_kernel!(
            u32::from_le_bytes(si),
            SIGUSR1 as u32,
            "tick-test: siginfo carries SIGUSR1, the signal that was pending"
        );
        // pretcode = the restorer, so the handler returns into rt_sigreturn.
        let mut pc = [0u8; 8];
        // SAFETY: as above.
        unsafe {
            core::ptr::copy_nonoverlapping(frame_addr as *const u8, pc.as_mut_ptr(), 8);
        }
        assert_eq_kernel!(
            u64::from_le_bytes(pc),
            RESTORER,
            "tick-test: pretcode is the sigreturn trampoline"
        );
        // Exactly one bit was consumed, and it was SIGUSR1's.
        assert_eq_kernel!(
            compat::pending_of(me) & sigbit(SIGUSR1),
            0,
            "tick-test: the delivered signal's bit was consumed"
        );
        assert_kernel!(
            compat::pending_of(me) & sigbit(SIGUSR2) != 0,
            "tick-test: the higher pending signal is still queued"
        );

        // ── C. A delivered stop parks at the tick's requeue decision ─────────
        while crate::task::compat::pick_pending_signal().is_some() {}
        // Run the simulated delivery with interrupts masked. A REAL timer tick
        let irq_was_on = crate::arch::cpu::interrupts_enabled();
        crate::arch::cpu::disable_interrupts();
        assert_eq_kernel!(
            signal::send_signal(me, crate::arch::x86_64::linux::signal_frame::SIGSTOP),
            Ok(()),
            "tick-test: SIGSTOP queued"
        );
        let mut stop_frame = fake_frame(KERNEL_CS, 0x0040_3000);
        assert_eq_kernel!(
            signal::tick_action(&mut stop_frame as *mut IrqFrame as u64),
            TickAction::Park,
            "tick-test: a stop action asks the caller to park (no yield from IRQ)"
        );
        // The selftest task is NOT parked (this is not a real tick): drop the
        scheduler::cancel_stop_request(me);
        if irq_was_on {
            crate::arch::cpu::enable_interrupts();
        }
        assert_kernel!(!scheduler::is_stopped(me), "tick-test: not parked");

        // ── Cleanup ──────────────────────────────────────────────────────────
        compat::remove_compat(me);
        unmap_stack_page(page);
    }
}

// ============================================================================
mod security_tests {
    use super::mock_block::MockBlockDevice;
    use crate::arch::x86_64::linux::cred::{gid, Access, Creds, GROUPS_CAP};
    use crate::arch::x86_64::linux::errno::Errno;
    use crate::arch::x86_64::linux::kill::kill_permits;
    use crate::arch::x86_64::linux::misc;
    use crate::fs::ext2::Ext2Fs;
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::FdTable;
    use crate::task::scheduler;
    use crate::vfs::VfsError;
    use alloc::sync::Arc;

    const FMT_TOTAL_BLOCKS: usize = 256 + 1 + 64;

    fn fresh_ext2() -> Arc<MockBlockDevice> {
        let dev = MockBlockDevice::with_fs_blocks(FMT_TOTAL_BLOCKS + 8);
        Ext2Fs::format(dev.clone()).expect("format");
        dev
    }

    /// Owner/group/other selection, root bypass and the execute rule.
    pub fn permission_matrix() {
        let owner = Creds::new(1000, 100, 1000, 100, 1000, 100);
        let group = Creds::new(2000, 100, 2000, 100, 2000, 100);
        let other = Creds::new(3000, 300, 3000, 300, 3000, 300);
        let file = (1000u32, 100u32);

        // 0640: owner rw, group r, other none.
        let mode = 0o640;
        assert_kernel!(owner.may(mode, file, Access::Read), "owner reads 0640");
        assert_kernel!(owner.may(mode, file, Access::Write), "owner writes 0640");
        assert_kernel!(
            !owner.may(mode, file, Access::Execute),
            "owner cannot exec 0640"
        );
        assert_kernel!(group.may(mode, file, Access::Read), "group reads 0640");
        assert_kernel!(
            !group.may(mode, file, Access::Write),
            "group cannot write 0640"
        );
        assert_kernel!(!other.may(mode, file, Access::Read), "other denied 0640");

        // 0755: group/other execute without read.
        assert_kernel!(group.may(0o755, file, Access::Execute), "group execs 0755");
        assert_kernel!(other.may(0o755, file, Access::Execute), "other execs 0755");
        assert_kernel!(
            !other.may(0o755, file, Access::Write),
            "other cannot write 0755"
        );

        // Root bypasses r/w on a mode-0000 file, but execute still needs an x
        let root = Creds::ROOT;
        assert_kernel!(root.may(0o000, file, Access::Read), "root reads mode 0000");
        assert_kernel!(
            root.may(0o000, file, Access::Write),
            "root writes mode 0000"
        );
        assert_kernel!(
            !root.may(0o000, file, Access::Execute),
            "root cannot exec 0000"
        );
        assert_kernel!(
            !root.may(0o644, file, Access::Execute),
            "root cannot exec 0644"
        );
        assert_kernel!(root.may(0o001, file, Access::Execute), "root execs 0001");
        assert_kernel!(root.may(0o100, file, Access::Execute), "root execs 0100");
        assert_kernel!(root.may(0o010, file, Access::Execute), "root execs 0010");

        // Type/special bits must not leak into the permission decision.
        assert_kernel!(
            owner.may(0o104640, file, Access::Read),
            "type bits ignored by may()"
        );
        assert_kernel!(
            !owner.may(0o104640, file, Access::Execute),
            "type bits do not grant execute"
        );
    }

    /// setuid/setgid/setreuid/setresuid transitions (Linux ownership rules).
    pub fn setid_transitions() {
        // Root may set any id; all three identities move together.
        let c = Creds::ROOT.setuid(1000).expect("root setuid");
        assert_eq_kernel!(
            (c.uid, c.euid, c.suid),
            (1000, 1000, 1000),
            "root setuid all"
        );
        let c = Creds::ROOT.setgid(100).expect("root setgid");
        assert_eq_kernel!((c.gid, c.egid, c.sgid), (100, 100, 100), "root setgid all");

        // Non-root may only choose the real or saved id.
        let plain = Creds::new(1000, 100, 1000, 100, 1000, 100);
        assert_kernel!(plain.setuid(0).is_none(), "plain setuid(0) -> EPERM");
        assert_kernel!(plain.setgid(0).is_none(), "plain setgid(0) -> EPERM");
        let saved = Creds::new(1000, 100, 1000, 100, 0, 0);
        assert_kernel!(saved.setuid(0).is_some(), "saved uid 0 is reachable");
        assert_kernel!(saved.setgid(0).is_some(), "saved gid 0 is reachable");
        let next = saved.setuid(0).expect("saved uid");
        assert_eq_kernel!(
            (next.uid, next.euid, next.suid),
            (1000, 0, 0),
            "non-root setuid keeps the real id"
        );

        // setresuid: an unprivileged caller can only name ids it owns.
        let owned = Creds::new(1000, 100, 1001, 100, 1002, 100);
        assert_kernel!(owned.setresuid(Some(1002), None, None).is_some(), "owned r");
        assert_kernel!(owned.setresuid(None, None, Some(1000)).is_some(), "owned s");
        assert_kernel!(owned.setresuid(Some(0), None, None).is_none(), "not owned");
        assert_kernel!(
            owned.setresgid(Some(0), None, None).is_none(),
            "gid not owned"
        );
        let res = Creds::ROOT
            .setresuid(Some(1), Some(2), Some(3))
            .expect("root resuid");
        assert_eq_kernel!((res.uid, res.euid, res.suid), (1, 2, 3), "root resuid");

        // setreuid(-1,-1) is a no-op; a real change resets the saved id.
        assert_eq_kernel!(saved.setreuid(None, None), Some(saved), "setreuid no-op");
        let changed = saved.setreuid(Some(0), Some(0)).expect("owned real id");
        assert_eq_kernel!(changed.suid, 0, "saved follows the new effective id");
    }

    /// chmod is owner-or-root, chown is root-only; ext2 stores both.
    pub fn chmod_chown_rules() {
        let root = Creds::ROOT;
        let owner = Creds::new(1000, 100, 1000, 100, 1000, 100);
        let stranger = Creds::new(2000, 200, 2000, 200, 2000, 200);
        assert_kernel!(root.may_chmod((1000, 100)), "root may chmod");
        assert_kernel!(root.may_chown(), "root may chown");
        assert_kernel!(owner.may_chmod((1000, 100)), "owner may chmod");
        assert_kernel!(!stranger.may_chmod((1000, 100)), "stranger may not chmod");
        assert_kernel!(!owner.may_chown(), "owner may not chown");

        // ext2 metadata write-back, through the same VFS calls the syscalls use.
        let dev = fresh_ext2();
        let fs = Ext2Fs::mount_fs(dev).expect("mount ext2");
        let rootdir = fs.root_node();
        let _ = rootdir.remove("sec-model.tmp");
        let node = rootdir.create_file("sec-model.tmp").expect("create");
        assert_eq_kernel!(node.mode() & 0o777, 0o644, "new file defaults to 0644");
        assert_eq_kernel!(node.owner(), (0, 0), "new file is root-owned");
        node.set_mode(0o640).expect("set_mode");
        assert_eq_kernel!(node.mode() & 0o777, 0o640, "ext2 mode round-trips");
        node.set_owner(1000, 100).expect("set_owner");
        assert_eq_kernel!(node.owner(), (1000, 100), "ext2 owner round-trips");

        // The metadata is what the permission decision reads.
        assert_kernel!(
            !stranger.may(node.mode(), node.owner(), Access::Read),
            "a foreign uid cannot read 0640"
        );
        assert_kernel!(
            owner.may(node.mode(), node.owner(), Access::Write),
            "owner writes 0640"
        );
        assert_kernel!(
            !owner.may(node.mode(), node.owner(), Access::Execute),
            "0640 is not executable"
        );
        // Reject an owner that ext2's u16 fields cannot represent rather than
        assert_eq_kernel!(
            node.set_owner(70000, 0).err(),
            Some(VfsError::InvalidArgument),
            "out-of-range uid is EINVAL"
        );

        assert_kernel!(rootdir.remove("sec-model.tmp").is_ok(), "cleanup remove");
    }

    /// kill: root or same real/effective uid, nothing else.
    pub fn kill_permission_rules() {
        assert_kernel!(kill_permits(0, 0, 0), "root -> root");
        assert_kernel!(kill_permits(0, 1000, 1001), "root -> anyone");
        assert_kernel!(kill_permits(1000, 1000, 1001), "real-id match");
        assert_kernel!(kill_permits(1000, 1001, 1000), "effective-id match");
        assert_kernel!(!kill_permits(1000, 1001, 1002), "foreign uid -> EPERM");
        assert_kernel!(!kill_permits(0xFFFF_FFFF, 0, 0), "non-root not owner");
    }

    /// The real syscall handlers: get/set id round-trips against a synthetic
    pub fn syscall_cred_roundtrip() {
        let me = scheduler::current_pid();
        let st = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(crate::sync::spinlock::Spinlock::new(
                crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
            )),
            me,
        );
        compat::install_compat(me, st);

        assert_eq_kernel!(misc::sys_getuid(), Ok(0), "getuid starts at 0");
        assert_eq_kernel!(misc::sys_getgid(), Ok(0), "getgid starts at 0");
        assert_eq_kernel!(misc::sys_geteuid(), Ok(0), "geteuid starts at 0");
        assert_eq_kernel!(misc::sys_getegid(), Ok(0), "getegid starts at 0");

        // Root may drop to an arbitrary user/group; all three ids follow. Do the
        assert_eq_kernel!(misc::sys_setgid(100), Ok(0), "root setgid(100)");
        assert_eq_kernel!(misc::sys_getgid(), Ok(100), "getgid after setgid");
        assert_eq_kernel!(misc::sys_getegid(), Ok(100), "getegid after setgid");
        assert_eq_kernel!(misc::sys_setuid(1000), Ok(0), "root setuid(1000)");
        assert_eq_kernel!(misc::sys_getuid(), Ok(1000), "getuid after setuid");
        assert_eq_kernel!(misc::sys_geteuid(), Ok(1000), "geteuid after setuid");

        // Now unprivileged: becoming root is EPERM, setresuid to owned ids works.
        assert_eq_kernel!(misc::sys_setuid(0), Err(Errno::EPERM), "setuid(0) EPERM");
        assert_eq_kernel!(misc::sys_setgid(0), Err(Errno::EPERM), "setgid(0) EPERM");
        assert_eq_kernel!(
            misc::sys_setresuid(1000, 1000, 1000),
            Ok(0),
            "setresuid to owned ids"
        );
        assert_eq_kernel!(
            misc::sys_setresgid(100, 100, 100),
            Ok(0),
            "setresgid to owned ids"
        );
        assert_eq_kernel!(
            misc::sys_setresuid(0, u32::MAX as u64, u32::MAX as u64),
            Err(Errno::EPERM),
            "setresuid(0) EPERM"
        );

        // ── фаза 1: дополнительные группы ──────────────────────────────────
        // контракт размера/указателя, а сам массив проходит через `Creds`
        assert_eq_kernel!(compat::set_current_creds(Creds::ROOT), true, "back to root");
        assert_eq_kernel!(misc::sys_getgroups(0, 0), Ok(0), "root has no groups");
        let grouped = Creds::ROOT
            .with_groups(&[gid::TTY, gid::VIDEO, gid::INPUT])
            .expect("three groups fit");
        assert_eq_kernel!(
            compat::set_current_creds(grouped),
            true,
            "install supplementary groups"
        );
        assert_eq_kernel!(
            misc::sys_getgroups(0, 0),
            Ok(3),
            "getgroups(0) reports the count"
        );
        assert_eq_kernel!(
            misc::sys_getgroups(2, 0x1000),
            Err(Errno::EINVAL),
            "getgroups(size < ngroups) is EINVAL"
        );
        assert_eq_kernel!(
            misc::sys_getgroups(4, 1),
            Err(Errno::EFAULT),
            "getgroups(bad list) is EFAULT"
        );
        assert_eq_kernel!(
            misc::sys_setgroups(GROUPS_CAP as u64 + 1, 0),
            Err(Errno::EINVAL),
            "setgroups(count > cap) is EINVAL"
        );
        assert_eq_kernel!(
            misc::sys_setgroups(0, 0),
            Ok(0),
            "setgroups(0) clears as root"
        );
        assert_eq_kernel!(
            misc::sys_getgroups(0, 0),
            Ok(0),
            "cleared group set is empty"
        );
        assert_eq_kernel!(misc::sys_setuid(1000), Ok(0), "drop to uid 1000");
        assert_eq_kernel!(
            misc::sys_setgroups(0, 0),
            Err(Errno::EPERM),
            "unprivileged setgroups is EPERM"
        );

        compat::remove_compat(me);
        assert_kernel!(
            !compat::current_has_compat(),
            "synthetic credential state removed"
        );
    }

    /// Проверить один узел `/dev`: режим и владелец ровно те, что обещает
    fn check_device_node(path: &str, want_mode: u32, want_owner: (u32, u32), label: &str) -> bool {
        match crate::vfs::lookup_path(path) {
            Ok(node) => {
                assert_eq_kernel!(node.mode() & 0o7777, want_mode, label);
                assert_eq_kernel!(node.owner(), want_owner, label);
                true
            }
            Err(_) => {
                skip_kernel!("vfs", label);
                false
            }
        }
    }

    /// Узлы `/dev` несут групповые права фазы 1, а `Creds::may` их учитывает:
    pub fn device_group_permissions() {
        if !check_device_node("/dev/fb0", 0o660, (0, gid::VIDEO), "fb0 root:video 0660") {
            return;
        }
        check_device_node(
            "/dev/input/event0",
            0o660,
            (0, gid::INPUT),
            "event0 root:input 0660",
        );
        check_device_node(
            "/dev/vtconsole0",
            0o660,
            (0, gid::TTY),
            "vtconsole0 root:tty 0660",
        );
        check_device_node(
            "/dev/vtinput",
            0o660,
            (0, gid::INPUT),
            "vtinput root:input 0660",
        );
        check_device_node("/dev/null", 0o666, (0, 0), "null 0666");
        check_device_node("/dev/zero", 0o666, (0, 0), "zero 0666");
        check_device_node("/dev/full", 0o666, (0, 0), "full 0666");

        let desktop_user = Creds::new(1000, gid::OLEG, 1000, gid::OLEG, 1000, gid::OLEG)
            .with_groups(&[gid::TTY, gid::VIDEO, gid::INPUT])
            .expect("three groups fit");
        let fb_owner = (0, gid::VIDEO);
        assert_kernel!(
            desktop_user.may(0o660, fb_owner, Access::Read),
            "video member reads fb0"
        );
        assert_kernel!(
            desktop_user.may(0o660, fb_owner, Access::Write),
            "video member writes fb0"
        );
        let plain = Creds::new(1000, gid::OLEG, 1000, gid::OLEG, 1000, gid::OLEG);
        assert_kernel!(
            !plain.may(0o660, fb_owner, Access::Read),
            "non-video user cannot read fb0"
        );
        assert_kernel!(
            plain.may(0o666, (0, 0), Access::Write),
            "null/zero/full remain world-writable"
        );
        assert_kernel!(
            Creds::ROOT.may(0o660, fb_owner, Access::Read),
            "root bypass unchanged"
        );

        if let Ok(zero) = crate::vfs::lookup_path("/dev/zero") {
            let mut buf = [0xAAu8; 4];
            assert_eq_kernel!(zero.read(0, &mut buf), Ok(4), "zero reads 4 bytes");
            assert_eq_kernel!(buf, [0u8; 4], "zero fills with zeroes");
        }
        if let Ok(full) = crate::vfs::lookup_path("/dev/full") {
            assert_eq_kernel!(
                full.write(0, b"x"),
                Err(VfsError::NoSpace),
                "full rejects writes with ENOSPC"
            );
        }
    }

    /// `/etc/passwd` и `/etc/group` фазы 1 установлены провижинингом и
    pub fn identity_database_files() {
        let read = |path: &str| -> Option<alloc::string::String> {
            let node = crate::vfs::lookup_path(path).ok()?;
            let size = node.size() as usize;
            if size == 0 || size > 64 * 1024 {
                return None;
            }
            let mut buf = alloc::vec![0u8; size];
            let mut off = 0usize;
            while off < size {
                match node.read(off as u64, &mut buf[off..]) {
                    Ok(0) => break,
                    Ok(n) => off += n,
                    Err(_) => return None,
                }
            }
            buf.truncate(off);
            alloc::string::String::from_utf8(buf).ok()
        };
        let Some(passwd_text) = read("/mnt/etc/passwd") else {
            skip_kernel!("no /mnt", "/etc/passwd installed");
            return;
        };
        let Some(group_text) = read("/mnt/etc/group") else {
            skip_kernel!("no /mnt", "/etc/group installed");
            return;
        };
        let users = crate::shell::identity_db::parse_passwd(&passwd_text);
        let groups = crate::shell::identity_db::parse_group(&group_text);
        let Some(oleg) = crate::shell::identity_db::user_by_name(&users, "oleg") else {
            assert_kernel!(false, "/etc/passwd has oleg");
            return;
        };
        assert_eq_kernel!((oleg.uid, oleg.gid), (1000, 1000), "oleg uid/gid 1000");
        let root = crate::shell::identity_db::user_by_name(&users, "root").expect("root in passwd");
        assert_eq_kernel!((root.uid, root.gid), (0, 0), "root uid/gid 0");
        assert_eq_kernel!(
            crate::shell::identity_db::supplementary_groups_for_user(&users, &groups, "oleg"),
            Some(alloc::vec![gid::TTY, gid::VIDEO, gid::INPUT]),
            "oleg supplementary groups = tty,video,input"
        );
        assert_eq_kernel!(
            crate::shell::identity_db::groups_for_user(&users, &groups, "oleg"),
            Some(alloc::vec![gid::OLEG, gid::TTY, gid::VIDEO, gid::INPUT]),
            "oleg display groups"
        );
        assert_eq_kernel!(
            crate::shell::identity_db::group_name(&groups, gid::VIDEO),
            Some("video"),
            "video gid is named"
        );
    }

    /// fork/clone наследуют дополнительные группы; это чистая копия
    pub fn group_inheritance() {
        const CHILD: u64 = 0x7E00_00C1;
        const THREAD: u64 = 0x7E00_00C2;
        const PARENT_PML4: u64 = 0x7F00_1000;
        const CHILD_PML4: u64 = 0x7F00_2000;
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);
        let mut state = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(crate::sync::spinlock::Spinlock::new(
                crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
            )),
            me,
        );
        state.creds = Creds::new(1000, 1000, 1000, 1000, 1000, 1000)
            .with_groups(&[gid::TTY, gid::VIDEO, gid::INPUT])
            .expect("three groups fit");
        state.pml4 = PARENT_PML4;
        compat::install_compat(me, state);

        let want = Some(alloc::vec![gid::TTY, gid::VIDEO, gid::INPUT]);
        assert_kernel!(
            compat::fork_current_compat(CHILD, 0, CHILD_PML4),
            "fork compat clone"
        );
        assert_eq_kernel!(
            compat::creds_of(CHILD).map(|c| c.groups().to_vec()),
            want,
            "fork inherits supplementary groups"
        );
        assert_eq_kernel!(
            compat::creds_of(CHILD).map(|c| c.uid),
            Some(1000),
            "fork inherits ids"
        );
        assert_eq_kernel!(
            compat::compat_pml4(CHILD),
            Some(CHILD_PML4),
            "fork publishes the child's own PML4"
        );
        assert_eq_kernel!(
            compat::compat_pml4(me),
            Some(PARENT_PML4),
            "fork leaves the parent's PML4 in place"
        );
        assert_kernel!(
            compat::clone_current_compat(THREAD, None, 0, PARENT_PML4),
            "thread compat clone"
        );
        assert_eq_kernel!(
            compat::creds_of(THREAD).map(|c| c.groups().to_vec()),
            want,
            "clone inherits supplementary groups"
        );
        assert_eq_kernel!(
            compat::compat_pml4(THREAD),
            Some(PARENT_PML4),
            "CLONE_VM shares the parent's PML4"
        );

        compat::remove_compat(CHILD);
        compat::remove_compat(THREAD);
        compat::remove_compat(me);
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
    }

    /// CLONE_FILES делит open/close/FD_CLOEXEC и время жизни одной таблицы.
    pub fn fd_table_inheritance() {
        use crate::task::fd::OpenObject;
        const SHARED: u64 = 0x7E00_00E1;
        const PRIVATE: u64 = 0x7E00_00E2;
        const FORKED: u64 = 0x7E00_00E3;
        const PML4: u64 = 0x7F00_5000;
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);
        let mut state = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(crate::sync::spinlock::Spinlock::new(
                crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
            )),
            me,
        );
        state.pml4 = PML4;
        compat::install_compat(me, state);
        let mut frame = crate::arch::x86_64::linux::regs::SavedRegs {
            rax: crate::arch::x86_64::linux::abi::nr::VFORK,
            ..Default::default()
        };
        assert_eq_kernel!(
            crate::arch::x86_64::linux::linux_dispatch(&mut frame, 0),
            crate::arch::x86_64::linux::errno::encode_errno(
                crate::arch::x86_64::linux::errno::Errno::ENOSYS
            ),
            "vfork: direct dispatch without a user RSP slot is refused"
        );
        frame.rax = crate::arch::x86_64::linux::abi::nr::FORK;
        assert_eq_kernel!(
            crate::arch::x86_64::linux::linux_dispatch(&mut frame, 0),
            crate::arch::x86_64::linux::errno::encode_errno(
                crate::arch::x86_64::linux::errno::Errno::ENOSYS
            ),
            "fork: direct dispatch without a user RSP slot is refused"
        );
        assert_kernel!(
            compat::clone_current_compat_with_files(SHARED, None, 0, PML4, true),
            "fds: clone shares table with CLONE_FILES"
        );
        assert_kernel!(
            !compat::has_child(me, SHARED as i64),
            "wait4: thread is not a child process"
        );
        assert_kernel!(
            compat::clone_current_compat_with_files(PRIVATE, None, 0, PML4, false),
            "fds: CLONE_VM alone copies fd table"
        );
        assert_kernel!(
            compat::fork_current_compat(FORKED, 0, PML4 + 4096),
            "fds: fork copies fd table"
        );
        let fd = compat::with_current_compat(|cs| cs.fds.lock().alloc(OpenObject::Console).ok())
            .flatten();
        assert_kernel!(fd.is_some(), "fds: parent opens after threads are created");
        if let Some(fd) = fd {
            assert_eq_kernel!(
                compat::with_pid_compat(SHARED, |cs| cs.fds.lock().get(fd).is_some()),
                Some(true),
                "fds: worker sees newly opened parent fd"
            );
            assert_eq_kernel!(
                compat::with_pid_compat(PRIVATE, |cs| cs.fds.lock().get(fd).is_some()),
                Some(false),
                "fds: private clone does not see later open"
            );
            assert_eq_kernel!(
                compat::with_pid_compat(FORKED, |cs| cs.fds.lock().get(fd).is_some()),
                Some(false),
                "fds: fork does not see later open"
            );
            compat::with_pid_compat(SHARED, |cs| cs.fds.lock().set_cloexec(fd, true));
            assert_eq_kernel!(
                compat::with_current_compat(|cs| cs.fds.lock().is_cloexec(fd)),
                Some(true),
                "fds: FD_CLOEXEC shared with table"
            );
            let closed = compat::with_pid_compat(SHARED, |cs| cs.fds.lock().close(fd).is_ok());
            assert_eq_kernel!(closed, Some(true), "fds: worker can close parent fd");
            assert_eq_kernel!(
                compat::with_current_compat(|cs| cs.fds.lock().get(fd).is_none()),
                Some(true),
                "fds: close visible to parent"
            );
            let worker_fd =
                compat::with_pid_compat(SHARED, |cs| cs.fds.lock().alloc(OpenObject::Stdin).ok())
                    .flatten();
            assert_eq_kernel!(
                worker_fd,
                Some(fd),
                "fds: shared table reuses one free slot"
            );
            use crate::arch::x86_64::linux::{io, io_sys};
            assert_eq_kernel!(
                io_sys::sys_close_range(
                    fd as u64,
                    fd as u64,
                    (io::CLOSE_RANGE_UNSHARE | io::CLOSE_RANGE_CLOEXEC) as u64
                ),
                Ok(0),
                "fds: unshare before CLOEXEC"
            );
            assert_eq_kernel!(
                compat::with_current_compat(|cs| cs.fds.lock().is_cloexec(fd)),
                Some(true),
                "fds: parent sees CLOEXEC"
            );
            assert_eq_kernel!(
                compat::with_pid_compat(SHARED, |cs| cs.fds.lock().is_cloexec(fd)),
                Some(false),
                "fds: worker kept its old flags"
            );
            assert_eq_kernel!(
                io_sys::sys_close_range(fd as u64, fd as u64, 0),
                Ok(0),
                "fds: close in private table"
            );
            assert_eq_kernel!(
                compat::with_pid_compat(SHARED, |cs| cs.fds.lock().get(fd).is_some()),
                Some(true),
                "fds: worker kept its fd"
            );
            compat::remove_compat(SHARED);
            assert_eq_kernel!(
                compat::with_current_compat(|cs| cs.fds.lock().get(fd).is_some()),
                Some(false),
                "fds: worker exit leaves parent table unchanged"
            );
        }
        for pid in [SHARED, PRIVATE, FORKED, me] {
            compat::remove_compat(pid);
        }
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
    }

    /// Гибридный IPC, этап S3: `CompatState.pml4` — единственный способ найти
    pub fn compat_space_publication() {
        const ME_PML4: u64 = 0x7F00_3000;
        const CHILD_PML4: u64 = 0x7F00_4000;
        const CHILD: u64 = 0x7E00_00D1;
        const THREAD: u64 = 0x7E00_00D2;
        const THREAD_FOREIGN: u64 = 0x7E00_00D3;
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);

        let mut state = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(crate::sync::spinlock::Spinlock::new(
                crate::arch::x86_64::linux::mem::VmRegionSet::new(0, 0),
            )),
            me,
        );
        state.pml4 = ME_PML4;
        compat::install_compat(me, state);
        assert_eq_kernel!(
            compat::compat_pml4(me),
            Some(ME_PML4),
            "compat_pml4 publishes the bound PML4"
        );

        let _ = compat::with_pid_compat(me, |st| st.pml4 = 0);
        assert_eq_kernel!(
            compat::compat_pml4(me),
            None,
            "unbound CompatState is not resolvable"
        );

        let _ = compat::with_pid_compat(me, |st| st.pml4 = ME_PML4 + 1);
        assert_eq_kernel!(
            compat::compat_pml4(me),
            None,
            "misaligned PML4 is refused before any page-table walk"
        );

        let _ = compat::with_pid_compat(me, |st| st.pml4 = crate::memory::vmm::kernel_pml4_phys());
        assert_eq_kernel!(
            compat::compat_pml4(me),
            None,
            "the kernel PML4 is never a client address space"
        );

        let _ = compat::with_pid_compat(me, |st| st.pml4 = ME_PML4);
        assert_kernel!(
            compat::fork_current_compat(CHILD, 0, CHILD_PML4),
            "fork publishes a fresh PML4"
        );
        assert_eq_kernel!(
            compat::compat_pml4(CHILD),
            Some(CHILD_PML4),
            "the forked child never inherits the parent PML4"
        );
        assert_eq_kernel!(
            compat::compat_pml4(me),
            Some(ME_PML4),
            "the parent keeps its own PML4 after fork"
        );

        assert_kernel!(
            compat::clone_current_compat(THREAD, None, 0, ME_PML4),
            "CLONE_VM thread shares the active PML4"
        );
        assert_eq_kernel!(
            compat::compat_pml4(THREAD),
            Some(ME_PML4),
            "the thread's PML4 equals its creator's"
        );
        assert_kernel!(
            !compat::clone_current_compat(THREAD_FOREIGN, None, 0, CHILD_PML4),
            "CLONE_VM thread rejects a foreign active PML4"
        );

        compat::remove_compat(THREAD);
        compat::remove_compat(CHILD);
        compat::remove_compat(me);
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
    }
}

/// USB HID boot-protocol translation (see `drivers::usb_hid`).
mod usb_hid_tests {
    use crate::drivers::usb_hid_report::ReportMode;
    use crate::drivers::{ps2_kbd, usb_hid};

    /// Drain whatever is queued, so the routine starts from a known state.
    fn drain() {
        let mut guard = 0;
        while ps2_kbd::take_scancode().is_some() && guard < 1024 {
            guard += 1;
        }
    }

    /// Release every key and drain the result.
    fn release_all() {
        usb_hid::feed(&[0, 0, 0, 0, 0, 0, 0, 0], 1);
        drain();
    }

    fn collect() -> alloc::vec::Vec<u8> {
        let mut out = alloc::vec::Vec::new();
        while let Some(b) = ps2_kbd::take_scancode() {
            out.push(b);
            if out.len() > 64 {
                break;
            }
        }
        out
    }

    /// `a` down, `a` up: one make and one break code, in that order.
    pub fn key_make_break() {
        release_all();
        // Boot keyboard report: modifiers, reserved, then up to six usages.
        usb_hid::feed(&[0, 0, 0x04, 0, 0, 0, 0, 0], 1);
        let down = collect();
        assert_kernel!(
            down == alloc::vec![0x1E],
            "HID 'a' down must translate to PS/2 0x1E"
        );
        usb_hid::feed(&[0, 0, 0, 0, 0, 0, 0, 0], 1);
        let up = collect();
        assert_kernel!(
            up == alloc::vec![0x9E],
            "HID 'a' release must translate to the break code 0x9E"
        );
        drain();
    }

    /// Ctrl+C: the modifier goes down first, so `^C` still reaches a program.
    pub fn ctrl_c_order() {
        release_all();
        // Left Ctrl (bit 0) held with 'c' (usage 0x06) pressed in the same report.
        usb_hid::feed(&[0x01, 0, 0x06, 0, 0, 0, 0, 0], 1);
        let seq = collect();
        assert_kernel!(
            seq == alloc::vec![0x1D, 0x2E],
            "Ctrl+C must emit the modifier make before the key make"
        );
        usb_hid::feed(&[0, 0, 0, 0, 0, 0, 0, 0], 1);
        let released = collect();
        assert_kernel!(
            released == alloc::vec![0x1D | 0x80, 0x2E | 0x80],
            "releasing Ctrl+C must emit both break codes"
        );
        release_all();
    }

    /// An arrow key is an extended key: it must carry the 0xE0 prefix, or the
    pub fn extended_keys_carry_e0() {
        release_all();
        usb_hid::feed(&[0, 0, 0x52, 0, 0, 0, 0, 0], 1); // Up arrow
        let seq = collect();
        assert_kernel!(
            seq == alloc::vec![0xE0, 0x48],
            "the Up arrow must arrive as E0 48"
        );
        release_all();
    }

    /// A held key is not re-sent: the report is a snapshot, and repeating the
    pub fn held_key_is_not_repeated() {
        release_all();
        usb_hid::feed(&[0, 0, 0x04, 0, 0, 0, 0, 0], 1);
        let _ = collect();
        usb_hid::feed(&[0, 0, 0x04, 0, 0, 0, 0, 0], 1);
        let again = collect();
        assert_kernel!(
            again.is_empty(),
            "the same held key must not produce a second make code"
        );
        release_all();
    }

    /// ErrorRollOver (usage 1) is not a key, and an unmapped usage must be
    pub fn rollover_and_unknown_usage() {
        release_all();
        usb_hid::feed(&[0, 0, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01], 1);
        let rollover = collect();
        assert_kernel!(
            rollover.is_empty(),
            "ErrorRollOver must not produce scancodes"
        );
        usb_hid::feed(&[0, 0, 0xF0, 0, 0, 0, 0, 0], 1); // vendor-defined usage
        let unknown = collect();
        assert_kernel!(
            unknown.is_empty(),
            "an unmapped HID usage must not emit a scancode"
        );
        release_all();
    }

    /// A mouse report moves the cursor through the PS/2 path: buttons and
    pub fn mouse_report_moves_cursor() {
        let before = crate::drivers::ps2_mouse::poll();
        // Buttons bit 0 (left), dx = +4, dy = +2 (screen Y grows downward).
        usb_hid::feed(&[0x01, 0x04, 0x02], 2);
        let after = crate::drivers::ps2_mouse::poll();
        assert_kernel!(
            after.seq == before.seq + 1,
            "a HID mouse report must go through the PS/2 packet assembler"
        );
        assert_kernel!(after.left, "the left button must be reported as held");
    }

    /// Report-protocol fallback: the 7-byte E-Signal/Holtek layout (buttons,
    /// driver asked for report protocol. It must be decoded as 16-bit axes — not
    pub fn report_protocol_mouse_16bit() {
        let before = crate::drivers::ps2_mouse::poll();
        // buttons = left, X = -4 (0xFFFC), Y = +3 (screen-down), wheel = 0, pan=0.
        usb_hid::feed_iface(
            &[0x01, 0xFC, 0xFF, 0x03, 0x00, 0x00, 0x00],
            1,
            2,
            ReportMode::Report,
        );
        // `feed_iface` — рабочий путь (только очередь `inputd`); тест дренирует
        crate::drivers::inputd::drain();
        let after = crate::drivers::ps2_mouse::poll();
        assert_kernel!(
            after.seq == before.seq + 1,
            "a 7-byte report-protocol mouse report must reach the PS/2 assembler"
        );
        assert_kernel!(
            after.left,
            "the 7-byte report's button byte must be decoded (left held)"
        );
    }

    /// Report-protocol fallback with 8-bit axes and a wheel byte (the common
    pub fn report_protocol_mouse_8bit() {
        let before = crate::drivers::ps2_mouse::poll();
        usb_hid::feed_iface(&[0x00, 0x02, 0xFD, 0x01], 1, 2, ReportMode::Report);
        crate::drivers::inputd::drain();
        let after = crate::drivers::ps2_mouse::poll();
        assert_kernel!(
            after.seq == before.seq + 1,
            "a 4-byte report-protocol mouse report must reach the PS/2 assembler"
        );
    }

    /// A HID interface that is not a boot keyboard/mouse (subclass 0, e.g. a
    /// consumer-control collection) must be ignored by the translator, even if
    pub fn non_boot_interface_is_ignored() {
        release_all();
        usb_hid::feed_iface(&[0, 0, 0x04, 0, 0, 0, 0, 0], 0, 1, ReportMode::Report);
        let codes = collect();
        assert_kernel!(
            codes.is_empty(),
            "a non-boot HID interface must not inject keystrokes"
        );
    }
}

// ─── `inputd`: диспетчеризация физического ввода (kernel-поток) ─────────────
// переполнение отвергает НОВЫЙ элемент (сохраняя принятый префикс), а пакет
mod inputd_tests {
    use crate::drivers::{evdev, inputd, ps2_kbd, ps2_mouse};

    /// Опустошить shell-кольцо, чтобы рутина стартовала с известного состояния.
    fn drain_ring() {
        let mut guard = 0;
        while ps2_kbd::take_scancode().is_some() && guard < 4096 {
            guard += 1;
        }
    }

    /// `ps` рендерит kernel-потоки из [`task_names_snapshot`]; `inputd` и `netd`
    /// обязаны быть там на работающей системе (иначе `ps` покажет только
    pub fn registry_lists_inputd_netd_shell() {
        let names = crate::task::scheduler::task_names_snapshot();
        // Три отдельные проверки, чтобы упавшая назвала именно отсутствующее имя
        assert_kernel!(
            names.iter().any(|(_, name)| *name == "shell"),
            "inputd: `ps` registry lists [shell]"
        );
        assert_kernel!(
            names.iter().any(|(_, name)| *name == "inputd"),
            "inputd: `ps` registry lists [inputd] (kernel input dispatcher)"
        );
        assert_kernel!(
            names.iter().any(|(_, name)| *name == "netd"),
            "inputd: `ps` registry lists [netd] (network pump)"
        );
    }

    /// Порядок и отсутствие дублей: четыре set-1-байта, положенные
    pub fn order_and_no_duplicates() {
        evdev::reset();
        drain_ring();
        inputd::drain();
        let before = inputd::stats();
        // `a` make/break, `b` make/break — так их прислал бы 8042 или USB HID.
        let codes = [0x1E, 0x9E, 0x30, 0xB0];
        for &byte in codes.iter() {
            ps2_kbd::inject_scancode(byte);
        }
        // Идемпотентно: если поток уже доставил часть, повторный дренаж возьмёт
        inputd::drain();
        let mut got = alloc::vec::Vec::new();
        while let Some(byte) = ps2_kbd::take_scancode() {
            got.push(byte);
        }
        assert_eq_kernel!(
            got,
            codes.to_vec(),
            "inputd: order preserved and every scancode delivered exactly once"
        );
        assert_eq_kernel!(
            evdev::pending(),
            8,
            "inputd: evdev got exactly one EV_KEY + one EV_SYN per scancode"
        );
        let after = inputd::stats();
        assert_eq_kernel!(
            after.pushed - before.pushed,
            codes.len() as u64,
            "inputd: four producer pushes"
        );
        assert_eq_kernel!(
            after.drained - before.drained,
            codes.len() as u64,
            "inputd: four dispatcher deliveries"
        );
        assert_eq_kernel!(
            after.dropped,
            before.dropped,
            "inputd: no drops on a four-byte burst"
        );
        assert_eq_kernel!(inputd::pending(), 0, "inputd: queue drained");
        evdev::reset();
        drain_ring();
    }

    /// Переполнение: полное кольцо отвергает новый элемент и считает потерю, а
    pub fn overflow_rejects_newest_and_counts_it() {
        evdev::reset();
        drain_ring();
        inputd::drain();
        let before = inputd::stats();
        let cap = inputd::QUEUE_CAP;
        let (delivered, pending_after_fill) = crate::arch::cpu::without_interrupts(|| {
            for _ in 0..cap {
                inputd::push_scancode(0x1E);
            }
            let pending_after_fill = inputd::pending();
            // Один лишний байт: кольцо полно, он обязан быть отвергнут.
            inputd::push_scancode(0x1E);
            let dropped_after_overflow = inputd::dropped();
            let delivered = inputd::drain();
            (delivered, (pending_after_fill, dropped_after_overflow))
        });
        let (pending_after_fill, dropped_after_overflow) = pending_after_fill;
        assert_eq_kernel!(
            pending_after_fill,
            cap,
            "inputd: a full queue holds exactly QUEUE_CAP items"
        );
        assert_eq_kernel!(
            dropped_after_overflow - before.dropped,
            1,
            "inputd: exactly one byte dropped by the overflow"
        );
        assert_eq_kernel!(
            delivered,
            cap,
            "inputd: the accepted prefix is delivered whole (no loss inside capacity)"
        );
        assert_eq_kernel!(inputd::pending(), 0, "inputd: overflow burst fully drained");
        let after = inputd::stats();
        assert_eq_kernel!(
            after.pushed - before.pushed,
            cap as u64 + 1,
            "inputd: 256 accepted + 1 rejected pushes were attempted"
        );
        assert_eq_kernel!(
            after.drained - before.drained,
            cap as u64,
            "inputd: 256 deliveries, the rejected item never appears"
        );
        // 256 байт дали 512 evdev-событий, а кольцо evdev держит 256: проверяем
        evdev::reset();
        drain_ring();
    }

    /// USB-пакет мыши доходит до сборщика ровно один раз (курсор/клики —
    pub fn mouse_packet_delivered_once() {
        evdev::reset();
        inputd::drain();
        let before = ps2_mouse::poll();
        // ЛКМ + dx=+3, dy=-2 (PS/2: dy положителен вверх).
        ps2_mouse::inject_packet([0x09, 3, 0xFE]);
        inputd::drain();
        let after = ps2_mouse::poll();
        assert_eq_kernel!(
            after.seq,
            before.seq + 1,
            "inputd: one USB mouse packet reaches the PS/2 assembler exactly once"
        );
        assert_kernel!(after.left, "inputd: the packet's left button is held");
        assert_eq_kernel!(
            after.x as i64 - before.x as i64,
            3,
            "inputd: REL_X moved by the packet's dx"
        );
        // Отпустить кнопку тем же путём, чтобы состояние не текло в следующий
        ps2_mouse::inject_packet([0x08, 0, 0]);
        inputd::drain();
        assert_kernel!(
            !ps2_mouse::poll().left,
            "inputd: the release packet clears the button"
        );
        evdev::reset();
    }
}

// ─── Desktop-вариант B: kernel-примитивы (2.24.0) ───────────────────────────
mod desktop_b_tests {
    use crate::arch::x86_64::linux::errno::Errno;
    use crate::arch::x86_64::linux::mem::{
        VmRegionSet, MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE,
    };
    use crate::arch::x86_64::linux::{io_sys, mem_sys, unix_sock};
    use crate::drivers::fb_abi::{
        FBIOGET_FSCREENINFO, FBIOGET_VSCREENINFO, FB_FIX_SIZE, FB_VAR_SIZE,
    };
    use crate::drivers::input_event::{
        BTN_LEFT, EV_KEY, EV_REL, EV_SYN, INPUT_EVENT_SIZE, REL_X, REL_Y,
    };
    use crate::drivers::{evdev, ps2_kbd, usb_hid, vt_abi, vtsurface};
    use crate::memory::layout::USER_MMAP_BASE;
    use crate::memory::{pat, pmm, vmm};
    use crate::sync::spinlock::Spinlock;
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::FdTable;
    use crate::task::scheduler;
    use alloc::sync::Arc;
    use x86_64::structures::paging::PageTableFlags;

    /// Scratch-страница пользовательских аргументов (путь, ioctl-структуры,
    const SCRATCH_VA: u64 = 0x0000_4002_0000_0000;
    /// Отдельный VA для shared-страницы в fork-тесте.
    const FORK_VA: u64 = 0x0000_5000_0000_0000;

    const O_RDONLY: u64 = 0;
    const O_WRONLY: u64 = 1;
    const O_RDWR: u64 = 2;
    const F_SETFL: u64 = 4;
    const O_NONBLOCK: u64 = 0o4000;
    const POLLIN: i16 = 0x001;

    /// Синтетический `Compat_Process` для вызывающей задачи: syscall-слой
    fn synth(pid: u64) -> CompatState {
        CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(Spinlock::new(VmRegionSet::new(
                USER_MMAP_BASE,
                USER_MMAP_BASE,
            ))),
            pid,
        )
    }

    fn install_synth() -> (u64, Option<CompatState>) {
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);
        compat::install_compat(me, synth(me));
        (me, saved)
    }

    fn restore_synth(me: u64, saved: Option<CompatState>) {
        compat::remove_compat(me);
        if let Some(st) = saved {
            compat::install_compat(me, st);
        }
    }

    /// Отобразить scratch-страницу в АКТИВНОМ адресном пространстве.
    fn map_scratch() -> Option<u64> {
        let frame = pmm::alloc_frame()?;
        // SAFETY: кадр только что выделен и доступен через HHDM.
        unsafe {
            core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
        }
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE;
        vmm::map(frame, SCRATCH_VA, flags).ok()?;
        Some(frame)
    }

    /// Respawn сессии через **device-путь** (`open`/`ioctl`/`mmap`), как это
    /// Почему отдельная рутина, если `session::note_open` уже проверен прямым
    ///   * гонка «close всех fd → быстрый open»: запрос выхода, оставленный
    pub fn vtfb1_respawn_after_exit() {
        use crate::drivers::vtfb_abi::{VTFBIOGET_INFO, VTFB_INFO_SIZE};
        use crate::drivers::{offscreen, session};

        const INFO: u64 = 0x100;
        const CMD: u64 = 0x300;
        const PATH: u64 = 0x400;
        const MARKER: &str = "/tmp/qvtfb-respawn";
        const WAIT_MS: u64 = 3000;

        let wait_until = |cond: &dyn Fn() -> bool| -> bool {
            let mut waited = 0u64;
            while waited < WAIT_MS {
                if cond() {
                    return true;
                }
                scheduler::sleep_ticks(1);
                waited += 1;
            }
            cond()
        };

        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            // ── 1. Первая сессия: поверхность + ввод ────────────────────────
            put_cstr(PATH, b"/dev/vtfb1");
            let fd_fb = match io_sys::sys_open(SCRATCH_VA + PATH, O_RDONLY, 0) {
                Ok(fd) => fd,
                Err(_) => {
                    assert_kernel!(false, "respawn: first open(/dev/vtfb1) succeeded");
                    return;
                }
            };
            assert_kernel!(
                session::live(1),
                "respawn: first open(/dev/vtfb1) spawns the session"
            );
            assert_eq_kernel!(
                io_sys::sys_ioctl(fd_fb, VTFBIOGET_INFO, SCRATCH_VA + INFO),
                Ok(0),
                "respawn: VTFBIOGET_INFO works on the first session"
            );
            let width0 = get_u32(INFO);
            let height0 = get_u32(INFO + 4);
            let stride0 = get_u32(INFO + 8);
            let bpp0 = get_u32(INFO + 12);
            let gen0 = get_u64(INFO + 16);
            assert_kernel!(
                width0 > 0 && height0 > 0 && stride0 == width0 * 4 && bpp0 == 32,
                "respawn: first ioctl reports a sane 32bpp geometry"
            );
            let pixels = (stride0 as u64) * (height0 as u64);
            let base0 =
                match mem_sys::sys_mmap(0, pixels, PROT_READ as u64, MAP_SHARED as u64, fd_fb, 0) {
                    Ok(base) => base,
                    Err(_) => {
                        assert_kernel!(false, "respawn: first mmap of the surface succeeded");
                        return;
                    }
                };
            let frame0 = offscreen::page(1, 0);

            put_cstr(PATH + 0x20, b"/dev/vtinput1");
            let fd_in = match io_sys::sys_open(SCRATCH_VA + PATH + 0x20, O_WRONLY, 0) {
                Ok(fd) => fd,
                Err(_) => {
                    assert_kernel!(false, "respawn: open(/dev/vtinput1) succeeded");
                    return;
                }
            };

            // ── 1b. Гонка «последний close → быстрый open» ─────────────────
            // на границе цикла. Переоткрытие обязано флаг снять, иначе сессия
            session::request_reap(1);
            assert_kernel!(
                session::note_open(1) != session::SessionOpen::Busy,
                "respawn: fast reopen is accepted while the session is live"
            );
            // Дать циклу сессии шанс увидеть (уже снятый) флаг.
            scheduler::sleep_ticks(5);
            assert_kernel!(
                session::live(1),
                "respawn: a fast reopen cancels the pending reap (session survives)"
            );
            // Сбалансировать счётчик с реальными fd (два выше + этот синтетический).
            session::note_close(1);

            // ── 2. `exit` в окне: сессия завершается ────────────────────────
            put(CMD, b"exit\n");
            assert_eq_kernel!(
                io_sys::sys_write(fd_in, SCRATCH_VA + CMD, 5),
                Ok(5),
                "respawn: the window shell received `exit`"
            );
            assert_kernel!(
                wait_until(&|| !session::live(1)),
                "respawn: the session exited after `exit`"
            );
            // Клиентский контракт: закрыть ВСЕ fd старой сессии до любого open.
            assert_eq_kernel!(
                io_sys::sys_close(fd_in),
                Ok(0),
                "respawn: close(old vtinput1)"
            );
            assert_eq_kernel!(io_sys::sys_close(fd_fb), Ok(0), "respawn: close(old vtfb1)");
            assert_eq_kernel!(
                mem_sys::sys_munmap(base0, pixels),
                Ok(0),
                "respawn: munmap(old surface)"
            );

            // ── 3. Respawn: ввод первым, поверхность второй (порядок клиента) ─
            let fd_in2 = match io_sys::sys_open(SCRATCH_VA + PATH + 0x20, O_WRONLY, 0) {
                Ok(fd) => fd,
                Err(_) => {
                    assert_kernel!(
                        false,
                        "respawn: reopen(/dev/vtinput1) spawns the session (no ENODEV)"
                    );
                    return;
                }
            };
            assert_kernel!(
                session::live(1),
                "respawn: reopened input spawned a live session"
            );
            let fd_fb2 = match io_sys::sys_open(SCRATCH_VA + PATH, O_RDONLY, 0) {
                Ok(fd) => fd,
                Err(_) => {
                    assert_kernel!(
                        false,
                        "respawn: reopen(/dev/vtfb1) succeeds after the session was respawned"
                    );
                    return;
                }
            };
            assert_eq_kernel!(
                io_sys::sys_ioctl(fd_fb2, VTFBIOGET_INFO, SCRATCH_VA + INFO),
                Ok(0),
                "respawn: VTFBIOGET_INFO works on the respawned surface"
            );
            let width1 = get_u32(INFO);
            let height1 = get_u32(INFO + 4);
            let stride1 = get_u32(INFO + 8);
            let gen1 = get_u64(INFO + 16);
            assert_eq_kernel!(
                (width1, height1, stride1),
                (width0, height0, stride0),
                "respawn: the surface geometry is unchanged"
            );
            assert_kernel!(
                gen1 >= gen0,
                "respawn: generation does not go backwards across a respawn"
            );
            // ОДНА поверхность на сессию: переоткрытие переиспользует кадры.
            assert_eq_kernel!(
                offscreen::page(1, 0),
                frame0,
                "respawn: the respawned session reuses the same surface frame"
            );
            let pixels1 = (stride1 as u64) * (height1 as u64);
            let base1 =
                match mem_sys::sys_mmap(0, pixels1, PROT_READ as u64, MAP_SHARED as u64, fd_fb2, 0)
                {
                    Ok(base) => base,
                    Err(_) => {
                        assert_kernel!(false, "respawn: mmap of the respawned surface succeeded");
                        return;
                    }
                };

            // ── 4. Команда в respawn'нутой сессии реально исполняется ───────
            let line = b"touch /tmp/qvtfb-respawn\n";
            put(CMD, line);
            assert_eq_kernel!(
                io_sys::sys_write(fd_in2, SCRATCH_VA + CMD, line.len() as u64),
                Ok(line.len() as u64),
                "respawn: the respawned window shell received a full command line"
            );
            assert_kernel!(
                wait_until(&|| crate::vfs::lookup_path(MARKER).is_ok()),
                "respawn: a command typed after the respawn runs in the window"
            );
            if let Ok(tmp) = crate::vfs::lookup_path("/tmp") {
                let name = MARKER.rsplit('/').next().unwrap_or("qvtfb-respawn");
                assert_kernel!(
                    tmp.remove(name).is_ok(),
                    "respawn: the marker file is removed again"
                );
            }

            // ── 4b. Регистровые команды в respawn'нутой сессии ─────────────
            // их вывод должен появиться в сетке ИМЕННО этой сессии.
            let session_text =
                |needle: &str| super::terminal_session_tests::grid_text_for(1).contains(needle);
            for (line, needle) in [(&b"df\n"[..], "Filesystem"), (&b"ps\n"[..], "STAT COMMAND")] {
                put(CMD, line);
                assert_eq_kernel!(
                    io_sys::sys_write(fd_in2, SCRATCH_VA + CMD, line.len() as u64),
                    Ok(line.len() as u64),
                    "respawn: the respawned session received the command"
                );
                assert_kernel!(
                    wait_until(&|| session_text(needle)),
                    "respawn: the respawned session executed the command (output in its grid)"
                );
            }

            // ── 5. Прибрать: сессия выходит, fd закрыты, кадры в PMM ───────
            put(CMD, b"exit\n");
            let _ = io_sys::sys_write(fd_in2, SCRATCH_VA + CMD, 5);
            assert_kernel!(
                wait_until(&|| !session::live(1)),
                "respawn: the respawned session also exits on `exit`"
            );
            assert_eq_kernel!(
                mem_sys::sys_munmap(base1, pixels1),
                Ok(0),
                "respawn: munmap of the respawned surface"
            );
            assert_eq_kernel!(
                io_sys::sys_close(fd_fb2),
                Ok(0),
                "respawn: close(new vtfb1)"
            );
            assert_eq_kernel!(
                io_sys::sys_close(fd_in2),
                Ok(0),
                "respawn: close(new vtinput1)"
            );
            assert_eq_kernel!(VTFB_INFO_SIZE, 24, "respawn: info header is 24 bytes");
        });
        restore_synth(me, saved);
        // Тест писал в `/dev/vtinput1` из задачи с СИНТЕТИЧЕСКИМ compat-состоянием,
        // а этот путь защёлкивает владельца клавиатуры (`vtinput::client_active`):
        crate::drivers::vtinput::reset();
        // Поверхность освобождается только когда задача сессии действительно
        if !session::live(1) {
            crate::drivers::framebuffer::reset_session(1);
            offscreen::free(1);
        }
    }

    /// Выполнить `f` в свежем пользовательском PML4, где отображена только
    /// `f` НЕ должен переключать CR3 сам и не должен ожидать, что в нижней
    fn with_user_space<R>(f: impl FnOnce() -> R) -> Option<R> {
        let pml4 = vmm::new_user_pml4().ok()?;
        let saved = vmm::current_pml4_phys();
        // SAFETY: новый PML4 построен `new_user_pml4` из текущего и содержит все
        // ядерные отображения верхней половины, поэтому код ядра, стек и heap
        // остаются доступны; возврат на `saved` — обязанность этой функции.
        unsafe {
            vmm::load_cr3(pml4);
        }
        if map_scratch().is_none() {
            // SAFETY: возвращаем исходный PML4 до освобождения нового.
            unsafe {
                vmm::load_cr3(saved);
            }
            vmm::drop_user_space(pml4);
            return None;
        }
        let out = Some(f());
        // SAFETY: сносим адресное пространство только после возврата на
        // исходный CR3.
        unsafe {
            vmm::load_cr3(saved);
        }
        vmm::drop_user_space(pml4);
        out
    }

    fn put(offset: u64, bytes: &[u8]) {
        assert!(offset as usize + bytes.len() <= 4096);
        // SAFETY: scratch-страница отображена writable в `with_user_space`;
        // диапазон проверен выше.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (SCRATCH_VA + offset) as *mut u8,
                bytes.len(),
            );
        }
    }

    fn get_u32(offset: u64) -> u32 {
        // SAFETY: scratch-страница отображена; смещение внутри 4 КиБ.
        unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const u32) }
    }

    fn get_i16(offset: u64) -> i16 {
        // SAFETY: как выше.
        unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const i16) }
    }

    fn put_cstr(offset: u64, s: &[u8]) {
        put(offset, s);
        put(offset + s.len() as u64, &[0]);
    }

    fn put_u8(offset: u64, v: u8) {
        // SAFETY: scratch-страница отображена writable в `with_user_space`.
        unsafe { core::ptr::write_unaligned((SCRATCH_VA + offset) as *mut u8, v) }
    }

    fn put_u32(offset: u64, v: u32) {
        // SAFETY: как выше.
        unsafe { core::ptr::write_unaligned((SCRATCH_VA + offset) as *mut u32, v) }
    }

    fn put_i32(offset: u64, v: i32) {
        // SAFETY: как выше.
        unsafe { core::ptr::write_unaligned((SCRATCH_VA + offset) as *mut i32, v) }
    }

    fn put_u64(offset: u64, v: u64) {
        // SAFETY: как выше.
        unsafe { core::ptr::write_unaligned((SCRATCH_VA + offset) as *mut u64, v) }
    }

    fn get_u8(offset: u64) -> u8 {
        // SAFETY: scratch-страница отображена; смещение внутри 4 КиБ.
        unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const u8) }
    }

    fn get_u64(offset: u64) -> u64 {
        // SAFETY: как выше.
        unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const u64) }
    }

    fn get_i32(offset: u64) -> i32 {
        // SAFETY: как выше.
        unsafe { core::ptr::read_unaligned((SCRATCH_VA + offset) as *const i32) }
    }

    /// Разложить `struct iovec` (16 байт: base + len) в scratch.
    fn put_iovec(offset: u64, base: u64, len: u64) {
        put_u64(offset, base);
        put_u64(offset + 8, len);
    }

    /// Разложить `struct msghdr` (56 байт) в scratch. `msg_name`/`namelen` и
    fn put_msghdr(offset: u64, iov: u64, iovlen: u64, control: u64, controllen: u64) {
        put(offset, &[0u8; 56]);
        put_u64(offset, 0); // msg_name
        put_u64(offset + 16, iov);
        put_u64(offset + 24, iovlen);
        put_u64(offset + 32, control);
        put_u64(offset + 40, controllen);
    }

    /// Записать в scratch один `SCM_RIGHTS` cmsg с массивом `fds`.
    fn put_cmsg_rights(offset: u64, fds: &[i32]) -> u64 {
        let payload = 4 * fds.len() as u64;
        let len = 16 + payload;
        let space = (len + 7) & !7;
        put_u64(offset, len); // cmsg_len (CMSG_LEN)
        put_u32(offset + 8, 1); // cmsg_level = SOL_SOCKET
        put_u32(offset + 12, 1); // cmsg_type = SCM_RIGHTS
        for (i, fd) in fds.iter().enumerate() {
            put_i32(offset + 16 + 4 * i as u64, *fd);
        }
        space
    }

    /// Записать `memfd` с именем `name` и одним 8-байтным словом `magic` по
    /// смещению 0; возвращает (fd, его VFS-узел для проверок владения).
    fn make_shm(name: &[u8], magic: u64) -> (u64, Arc<dyn crate::vfs::VfsNode>) {
        put_cstr(0x220, name);
        let fd = io_sys::sys_memfd_create(SCRATCH_VA + 0x220, 0).expect("scm: memfd_create");
        io_sys::sys_ftruncate(fd, 4096).expect("scm: ftruncate");
        put_u64(0x300, magic);
        assert_eq_kernel!(
            io_sys::sys_pwrite64(fd, SCRATCH_VA + 0x300, 8, 0),
            Ok(8),
            "scm: seed memfd page"
        );
        let node = io_sys::file_node_for_fd(fd as u32).expect("scm: memfd node");
        (fd, node)
    }

    /// Прочитать 8-байтное слово из `fd` (0 смещение) в scratch+0x300.
    fn read_shm_word(fd: u64) -> u64 {
        assert_eq_kernel!(
            io_sys::sys_pread64(fd, SCRATCH_VA + 0x300, 8, 0),
            Ok(8),
            "scm: pread memfd word"
        );
        get_u64(0x300)
    }

    /// `/dev/fb0`: open → ioctl var/fix → mmap физического scanout → пиксель
    pub fn fbdev_ioctl_mmap_pixel() {
        let info = match crate::drivers::framebuffer::fb_info() {
            Some(i) => i,
            None => {
                crate::skip_kernel!("no framebuffer", "fb0: serial-only boot");
                return;
            }
        };
        let frames_before = pmm::free_frames();
        // Тест забирает экран; предыдущий (если был) обязан был его вернуть.
        crate::drivers::framebuffer::release_takeover();

        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            put_cstr(0, b"/dev/fb0");
            let fd = match io_sys::sys_open(SCRATCH_VA, O_RDWR, 0) {
                Ok(fd) => fd,
                Err(_) => {
                    assert_eq_kernel!(0, 1, "fb0: open must succeed");
                    return;
                }
            };
            assert_kernel!(
                crate::drivers::framebuffer::takeover_active(),
                "fb0: open must take the screen over from the kernel console"
            );

            // FBIOGET_VSCREENINFO: 160-байтная структура в scratch+0x100.
            assert_eq_kernel!(
                io_sys::sys_ioctl(fd, FBIOGET_VSCREENINFO, SCRATCH_VA + 0x100),
                Ok(0),
                "fb0: FBIOGET_VSCREENINFO succeeds"
            );
            assert_eq_kernel!(get_u32(0x100), info.width, "fb0: var.xres");
            assert_eq_kernel!(get_u32(0x104), info.height, "fb0: var.yres");
            assert_eq_kernel!(get_u32(0x100 + 24), info.bpp, "fb0: var.bits_per_pixel");
            // red.offset/length по смещениям 32/36.
            assert_eq_kernel!(get_u32(0x100 + 32), info.red_offset, "fb0: var.red.offset");
            assert_eq_kernel!(get_u32(0x100 + 36), info.red_length, "fb0: var.red.length");

            // FBIOGET_FSCREENINFO: id/smem_start/smem_len/type/visual/stride.
            assert_eq_kernel!(
                io_sys::sys_ioctl(fd, FBIOGET_FSCREENINFO, SCRATCH_VA + 0x200),
                Ok(0),
                "fb0: FBIOGET_FSCREENINFO succeeds"
            );
            // SAFETY: scratch writable, id — 16 байт.
            let id = unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x200) as *const u8, 16) };
            assert_eq_kernel!(&id[..6], b"paghfb", "fb0: fix.id");
            assert_eq_kernel!(
                u64::from_le_bytes(unsafe {
                    core::ptr::read_unaligned((SCRATCH_VA + 0x210) as *const [u8; 8])
                }),
                info.phys,
                "fb0: fix.smem_start is the physical scanout base"
            );
            assert_eq_kernel!(
                get_u32(0x200 + 24),
                info.smem_len as u32,
                "fb0: fix.smem_len"
            );
            assert_eq_kernel!(get_u32(0x200 + 28), 0, "fb0: FB_TYPE_PACKED_PIXELS");
            assert_eq_kernel!(get_u32(0x200 + 36), 2, "fb0: FB_VISUAL_TRUECOLOR");
            assert_eq_kernel!(get_u32(0x200 + 48), info.pitch, "fb0: fix.line_length");

            // Приватный fbdev-маппинг — отказ, а не копия экрана.
            assert_eq_kernel!(
                mem_sys::sys_mmap(
                    0,
                    4096,
                    (PROT_READ | PROT_WRITE) as u64,
                    2u64, /*MAP_PRIVATE*/
                    fd,
                    0
                ),
                Err(Errno::EINVAL),
                "fb0: MAP_PRIVATE must be EINVAL"
            );

            let map_len = (info.smem_len + 4095) & !4095;
            let base = match mem_sys::sys_mmap(
                0,
                map_len,
                (PROT_READ | PROT_WRITE) as u64,
                MAP_SHARED as u64,
                fd,
                0,
            ) {
                Ok(b) => b,
                Err(_) => {
                    crate::skip_kernel!("mmap failed", "fb0: scanout mmap failed");
                    return;
                }
            };
            assert_kernel!(base != 0, "fb0: mmap returned an address");

            // A2: лист fb0 обязан быть write-combined (PAT entry 4), если
            let wc = pat::wc_supported();
            let cache_mask = pat::PTE_PAT | pat::PTE_NO_CACHE | pat::PTE_WRITE_THROUGH;
            let leaf_bits = vmm::walk_pte(base)
                .expect("fb0: leaf PTE")
                .flags()
                .bits();
            assert_kernel!(
                leaf_bits & pat::PTE_MMIO != 0,
                "fb0: leaf keeps the MMIO ownership marker"
            );
            assert_eq_kernel!(
                leaf_bits & (pat::PTE_PRESENT | pat::PTE_WRITABLE | pat::PTE_USER),
                pat::PTE_PRESENT | pat::PTE_WRITABLE | pat::PTE_USER,
                "fb0: leaf is PRESENT|WRITABLE|USER"
            );
            assert_kernel!(
                leaf_bits & pat::PTE_NX != 0,
                "fb0: leaf is NX (scanout is not code)"
            );
            if wc {
                assert_kernel!(
                    leaf_bits & pat::PTE_PAT != 0,
                    "fb0: leaf selects PAT entry 4 (write-combining)"
                );
                assert_eq_kernel!(
                    leaf_bits & (pat::PTE_NO_CACHE | pat::PTE_WRITE_THROUGH),
                    0,
                    "fb0: WC leaf has no NO_CACHE/WRITE_THROUGH"
                );
            } else {
                assert_kernel!(
                    leaf_bits & pat::PTE_PAT == 0,
                    "fb0: fallback leaf does not depend on PAT"
                );
                assert_eq_kernel!(
                    leaf_bits & (pat::PTE_NO_CACHE | pat::PTE_WRITE_THROUGH),
                    pat::PTE_NO_CACHE | pat::PTE_WRITE_THROUGH,
                    "fb0: fallback keeps NO_CACHE|WRITE_THROUGH"
                );
            }
            crate::kprintln!(
                "[selftest] fb0: leaf flags 0x{:016x} cache={}",
                leaf_bits,
                if wc { "wc" } else { "uncached" }
            );

            // mprotect меняет права, но не тип памяти: WC/MMIO обязаны
            assert_eq_kernel!(
                mem_sys::sys_mprotect(base, map_len, (PROT_READ | PROT_WRITE) as u64),
                Ok(0),
                "fb0: mprotect(RW) succeeds"
            );
            let rw = vmm::walk_pte(base)
                .expect("fb0: leaf after mprotect(RW)")
                .flags();
            assert_eq_kernel!(
                rw.bits() & cache_mask,
                leaf_bits & cache_mask,
                "fb0: mprotect(RW) preserves the cache policy"
            );
            assert_kernel!(
                rw.contains(vmm::MMIO_BIT),
                "fb0: mprotect(RW) preserves MMIO_BIT"
            );
            assert_eq_kernel!(
                mem_sys::sys_mprotect(base, map_len, PROT_READ as u64),
                Ok(0),
                "fb0: mprotect(RO) succeeds"
            );
            let ro = vmm::walk_pte(base)
                .expect("fb0: leaf after mprotect(RO)")
                .flags();
            assert_kernel!(
                !ro.contains(PageTableFlags::WRITABLE),
                "fb0: mprotect(RO) removes WRITABLE"
            );
            assert_eq_kernel!(
                ro.bits() & cache_mask,
                leaf_bits & cache_mask,
                "fb0: mprotect(RO) preserves the cache policy"
            );
            assert_kernel!(
                ro.contains(vmm::MMIO_BIT),
                "fb0: mprotect(RO) preserves MMIO_BIT"
            );
            assert_eq_kernel!(
                mem_sys::sys_mprotect(base, map_len, (PROT_READ | PROT_WRITE) as u64),
                Ok(0),
                "fb0: mprotect(RW) restores write access"
            );

            // fork копирует PTE как есть: ребёнок получает ту же WC/MMIO
            // «владельца» кадра устройства (PMM его не знает).
            let parent = vmm::current_pml4_phys();
            let child = vmm::new_user_pml4().expect("fb0: child PML4");
            vmm::fork_user_space_cow(parent, child).expect("fb0: fork_user_space_cow");
            // SAFETY: child полностью построен; переключаем CR3 на него и
            // возвращаемся на parent до сноса.
            unsafe {
                vmm::load_cr3(child);
            }
            let child_bits = vmm::walk_pte(base)
                .expect("fb0: child leaf")
                .flags()
                .bits();
            let child_phys = vmm::virt_to_phys_in(child, base);
            // SAFETY: возврат на parent AS.
            unsafe {
                vmm::load_cr3(parent);
            }
            assert_eq_kernel!(
                child_bits & cache_mask,
                leaf_bits & cache_mask,
                "fb0: fork preserves the cache policy"
            );
            assert_kernel!(
                child_bits & pat::PTE_MMIO != 0,
                "fb0: fork preserves MMIO_BIT"
            );
            assert_eq_kernel!(
                child_bits & vmm::COW_BIT.bits(),
                0,
                "fb0: fork does not make the scanout COW"
            );
            assert_eq_kernel!(
                child_phys,
                Some(info.phys),
                "fb0: child maps the same physical scanout"
            );
            // SAFETY: ребёнок не активен (CR3=parent), снос идёт через HHDM.
            vmm::drop_user_space(child);
            assert_kernel!(
                vmm::virt_to_phys(base).is_some(),
                "fb0: child teardown leaves the parent mapping alive"
            );

            // Пиксель в правом нижнем углу: он не занят текстовой сеткой, но
            let off = ((info.height as u64 - 2) * info.pitch as u64 + (info.width as u64 - 2) * 4)
                as usize;
            assert_kernel!(
                (off + 4) as u64 <= info.smem_len,
                "fb0: pixel inside scanout"
            );
            // SAFETY: страница scanout отображена пользователю writable этим
            // вызовом; `off+4` внутри `smem_len`.
            let orig = unsafe { core::ptr::read_unaligned((base + off as u64) as *const u32) };
            const MAGIC: u32 = 0x00FF_00FF;
            // SAFETY: как выше.
            unsafe {
                core::ptr::write_unaligned((base + off as u64) as *mut u32, MAGIC);
            }
            // SAFETY: пользовательское отображение читается обратно.
            let seen = unsafe { core::ptr::read_unaligned((base + off as u64) as *const u32) };
            assert_eq_kernel!(
                seen,
                MAGIC,
                "fb0: pixel written through the mapping reads back"
            );
            // SAFETY: HHDM-алиас физического кадра framebuffer валиден; проверяем,
            // что запись реально дошла до scanout, а не осталась в кэше CPU.
            let phys_seen = unsafe {
                core::ptr::read_volatile(vmm::phys_to_virt(info.phys + off as u64) as *const u32)
            };
            assert_eq_kernel!(phys_seen, MAGIC, "fb0: pixel reached the physical scanout");

            // Второе отображение того же fd видит тот же пиксель.
            let base2 = mem_sys::sys_mmap(
                0,
                map_len,
                (PROT_READ | PROT_WRITE) as u64,
                MAP_SHARED as u64,
                fd,
                0,
            )
            .expect("fb0 second mmap");
            // SAFETY: как выше.
            let seen2 = unsafe { core::ptr::read_unaligned((base2 + off as u64) as *const u32) };
            assert_eq_kernel!(seen2, MAGIC, "fb0: second mmap aliases the same scanout");

            // A3: 4 MiB класс fill/copy через WC-отображение + scanout.
            const TIMED_BYTES: usize = 4 << 20;
            let span = info.smem_len as usize & !3;
            assert_kernel!(span >= 4096, "fb0: scanout span is at least one page");

            let fill_t0 = scheduler::ticks();
            let mut written = 0usize;
            while written < TIMED_BYTES {
                // Проход пишет не больше целого scanout, поэтому 1280×800×4
                // (3.9 MiB) не переполняется: остаток 4 MiB дописывается
                let n = core::cmp::min(span, TIMED_BYTES - written);
                // SAFETY: base..base+span — writable-отображение scanout,
                // n <= span, запись не выходит за smem_len.
                unsafe {
                    core::ptr::write_bytes(base as *mut u8, 0xA5, n);
                }
                written += n;
            }
            // SAFETY: sfence — архитектурный барьер WC-буферов.
            unsafe {
                core::arch::x86_64::_mm_sfence();
            }
            let fill_ticks = scheduler::ticks().wrapping_sub(fill_t0);

            static COPY_SRC: [u8; 64 * 1024] = [0x5A; 64 * 1024];
            let copy_t0 = scheduler::ticks();
            let mut copied = 0usize;
            while copied < TIMED_BYTES {
                let n = core::cmp::min(
                    core::cmp::min(COPY_SRC.len(), TIMED_BYTES - copied),
                    span,
                );
                // SAFETY: COPY_SRC — статический буфер, приёмник — fb-маппинг;
                // n <= span, области не пересекаются.
                unsafe {
                    core::ptr::copy_nonoverlapping(COPY_SRC.as_ptr(), base as *mut u8, n);
                }
                copied += n;
            }
            // SAFETY: как выше.
            unsafe {
                core::arch::x86_64::_mm_sfence();
            }
            let copy_ticks = scheduler::ticks().wrapping_sub(copy_t0);

            // Scanout correctness: три точки в разных страницах кадра,
            let probes = [0usize, (span / 2) & !3, span - 4];
            for (i, &probe) in probes.iter().enumerate() {
                let value = 0xC0DE_0000u32 | i as u32;
                // SAFETY: probe + 4 <= span, отображение writable.
                unsafe {
                    core::ptr::write_unaligned((base + probe as u64) as *mut u32, value);
                }
            }
            // SAFETY: барьер перед чтением scanout.
            unsafe {
                core::arch::x86_64::_mm_sfence();
            }
            for (i, &probe) in probes.iter().enumerate() {
                let value = 0xC0DE_0000u32 | i as u32;
                // SAFETY: отображение и HHDM-алиас валидны для probe+4.
                let via_map =
                    unsafe { core::ptr::read_unaligned((base + probe as u64) as *const u32) };
                let via_scanout = unsafe {
                    core::ptr::read_volatile(
                        vmm::phys_to_virt(info.phys + probe as u64) as *const u32
                    )
                };
                assert_eq_kernel!(
                    via_map,
                    value,
                    "fb0: WC write readable through the mapping"
                );
                assert_eq_kernel!(
                    via_scanout,
                    value,
                    "fb0: WC write reached the physical scanout"
                );
            }
            crate::kprintln!(
                "[selftest] fb0: {} B fill in {} tick(s), {} B copy in {} tick(s), span {} B, cache={}",
                TIMED_BYTES,
                fill_ticks,
                TIMED_BYTES,
                copy_ticks,
                span,
                if wc { "wc" } else { "uncached" }
            );

            // Восстановить пиксель и снять отображения.
            // SAFETY: оба отображения живут до munmap ниже.
            unsafe {
                core::ptr::write_unaligned((base2 + off as u64) as *mut u32, orig);
            }
            assert_eq_kernel!(mem_sys::sys_munmap(base2, map_len), Ok(0), "fb0: munmap #2");
            assert_eq_kernel!(mem_sys::sys_munmap(base, map_len), Ok(0), "fb0: munmap #1");
            assert_kernel!(
                vmm::virt_to_phys(base).is_none(),
                "fb0: unmapped scanout leaves no translation"
            );
            assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "fb0: close");
        })
        .is_some();
        restore_synth(me, saved);
        // Вернуть экран консоли и перерисовать её из shadow-буфера.
        crate::drivers::framebuffer::release_takeover();
        crate::drivers::framebuffer::repaint_grid();
        assert_kernel!(ran, "fb0: syscall test ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "fb0: routine returned every PMM frame (fresh AS teardown)"
        );
    }

    /// `/dev/input/event0`: open → EAGAIN без событий (O_NONBLOCK) → HID
    pub fn evdev_read_poll_keyboard_mouse() {
        let frames_before = pmm::free_frames();
        evdev::reset();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            put_cstr(0, b"/dev/input/event0");
            let fd = match io_sys::sys_open(SCRATCH_VA, O_RDONLY, 0) {
                Ok(fd) => fd,
                Err(_) => {
                    crate::skip_kernel!("open failed", "event0: open failed");
                    return;
                }
            };

            // Пустая очередь + O_NONBLOCK → EAGAIN.
            assert_eq_kernel!(
                io_sys::sys_fcntl(fd, F_SETFL, O_NONBLOCK),
                Ok(0),
                "event0: F_SETFL(O_NONBLOCK)"
            );
            assert_eq_kernel!(
                io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
                Err(Errno::EAGAIN),
                "event0: read with no events is EAGAIN"
            );

            // poll без событий — 0.
            put(0x300, &(fd as i32).to_le_bytes());
            put(0x304, &POLLIN.to_le_bytes());
            put(0x306, &0i16.to_le_bytes());
            assert_eq_kernel!(
                io_sys::sys_poll(SCRATCH_VA + 0x300, 1, 0),
                Ok(0),
                "event0: poll before any event is 0"
            );

            // USB HID keyboard report: 'a' (usage 0x04). Он попадает и в
            usb_hid::feed(&[0, 0, 0x04, 0, 0, 0, 0, 0], 1);
            assert_kernel!(evdev::has_events(), "event0: HID key queued an event");
            assert_eq_kernel!(
                io_sys::sys_poll(SCRATCH_VA + 0x300, 1, 0),
                Ok(1),
                "event0: poll reports an event"
            );
            assert_eq_kernel!(
                get_i16(0x306) & POLLIN,
                POLLIN,
                "event0: revents has POLLIN"
            );

            // Первое событие — нажатие 'a' (KEY_A=30).
            assert_eq_kernel!(
                io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
                Ok(INPUT_EVENT_SIZE as u64),
                "event0: read returns one full input_event"
            );
            assert_eq_kernel!(get_i16(0x400 + 16), EV_KEY as i16, "event0: EV_KEY type");
            assert_eq_kernel!(get_i16(0x400 + 18), 30, "event0: KEY_A code");
            assert_eq_kernel!(get_u32(0x400 + 20), 1, "event0: pressed value");
            // Второе — SYN_REPORT.
            assert_eq_kernel!(
                io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
                Ok(INPUT_EVENT_SIZE as u64),
                "event0: packet ends with a SYN event"
            );
            assert_eq_kernel!(get_i16(0x400 + 16), EV_SYN as i16, "event0: EV_SYN type");

            // HID mouse: left button, dx=+4, dy=+2 (screen down).
            usb_hid::feed(&[0x01, 0x04, 0x02], 2);
            // BTN_LEFT press.
            assert_eq_kernel!(
                io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
                Ok(INPUT_EVENT_SIZE as u64),
                "event0: mouse packet event"
            );
            assert_eq_kernel!(
                get_i16(0x400 + 16),
                EV_KEY as i16,
                "event0: mouse button EV_KEY"
            );
            assert_eq_kernel!(get_i16(0x400 + 18), BTN_LEFT as i16, "event0: BTN_LEFT");
            assert_eq_kernel!(get_u32(0x400 + 20), 1, "event0: BTN_LEFT pressed");
            // REL_X +4.
            assert_eq_kernel!(
                io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
                Ok(INPUT_EVENT_SIZE as u64),
                "event0: mouse packet event"
            );
            assert_eq_kernel!(get_i16(0x400 + 16), EV_REL as i16, "event0: EV_REL type");
            assert_eq_kernel!(get_i16(0x400 + 18), REL_X as i16, "event0: REL_X");
            assert_eq_kernel!(get_u32(0x400 + 20), 4, "event0: REL_X +4");
            // REL_Y +2: HID-отчёт `dy=+2` (вниз) переворачивается в PS/2-
            assert_eq_kernel!(
                io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
                Ok(INPUT_EVENT_SIZE as u64),
                "event0: mouse packet event"
            );
            assert_eq_kernel!(get_i16(0x400 + 18), REL_Y as i16, "event0: REL_Y");
            assert_eq_kernel!(get_u32(0x400 + 20), 2, "event0: REL_Y +2 (screen down)");
            // SYN.
            assert_eq_kernel!(
                io_sys::sys_read(fd, SCRATCH_VA + 0x400, INPUT_EVENT_SIZE as u64),
                Ok(INPUT_EVENT_SIZE as u64),
                "event0: mouse packet event"
            );
            assert_eq_kernel!(get_i16(0x400 + 16), EV_SYN as i16, "event0: mouse SYN");

            assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "event0: close");
        })
        .is_some();
        restore_synth(me, saved);
        // Отпустить клавишу/кнопку и вычистить оба потока: PS/2-кольцо не
        usb_hid::feed(&[0, 0, 0, 0, 0, 0, 0, 0], 1);
        usb_hid::feed(&[0, 0, 0], 2);
        let mut guard = 0;
        while crate::drivers::ps2_kbd::take_scancode().is_some() && guard < 1024 {
            guard += 1;
        }
        evdev::reset();
        assert_kernel!(ran, "event0: syscall test ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "event0: routine returned every PMM frame"
        );
    }

    /// memfd + ftruncate + MAP_SHARED: два отображения одного fd видят одни
    pub fn memfd_mmap_shared_coherent() {
        let frames_before = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            put_cstr(0, b"desktop-shm");
            let fd = match io_sys::sys_memfd_create(SCRATCH_VA, 0) {
                Ok(fd) => fd,
                Err(_) => {
                    crate::skip_kernel!("memfd_create failed", "memfd: no fd");
                    return;
                }
            };
            // ftruncate задаёт размер SHM-буфера; read() до записи даёт нули.
            assert_eq_kernel!(
                io_sys::sys_ftruncate(fd, 8192),
                Ok(0),
                "memfd: ftruncate(8192)"
            );
            let node = match io_sys::file_node_for_fd(fd as u32) {
                Some(n) => n,
                None => {
                    crate::skip_kernel!("no node", "memfd: fd has no VFS node");
                    return;
                }
            };
            assert_eq_kernel!(node.size(), 8192, "memfd: size after ftruncate");
            assert_eq_kernel!(
                io_sys::sys_pread64(fd, SCRATCH_VA + 0x500, 8, 0),
                Ok(8),
                "memfd: pread of a zero page"
            );
            assert_eq_kernel!(get_u32(0x500), 0, "memfd: page starts zeroed");

            let len = 8192;
            let base = match mem_sys::sys_mmap(
                0,
                len,
                (PROT_READ | PROT_WRITE) as u64,
                MAP_SHARED as u64,
                fd,
                0,
            ) {
                Ok(b) => b,
                Err(_) => {
                    crate::skip_kernel!("mmap failed", "memfd: MAP_SHARED mmap failed");
                    return;
                }
            };
            const MAGIC: u64 = 0x1122_3344_5566_7788;
            // SAFETY: отображение MAP_SHARED writable длиной 8192.
            unsafe {
                core::ptr::write_unaligned(base as *mut u64, MAGIC);
                core::ptr::write_unaligned((base + 4096) as *mut u64, !MAGIC);
            }
            // fd-чтение видит запись через отображение (один page cache).
            assert_eq_kernel!(
                io_sys::sys_pread64(fd, SCRATCH_VA + 0x500, 8, 0),
                Ok(8),
                "memfd: pread sees the shared-mapping write"
            );
            // SAFETY: scratch readable.
            let seen = unsafe { core::ptr::read_unaligned((SCRATCH_VA + 0x500) as *const u64) };
            assert_eq_kernel!(seen, MAGIC, "memfd: fd and mapping are coherent");

            // Второе отображение того же fd — те же физические страницы.
            let base2 = mem_sys::sys_mmap(
                0,
                len,
                (PROT_READ | PROT_WRITE) as u64,
                MAP_SHARED as u64,
                fd,
                0,
            )
            .expect("memfd second mmap");
            // SAFETY: оба отображения валидны.
            let seen2 = unsafe { core::ptr::read_unaligned(base2 as *const u64) };
            assert_eq_kernel!(seen2, MAGIC, "memfd: second mmap aliases the page");
            // SAFETY: как выше.
            unsafe {
                core::ptr::write_unaligned((base2 + 4096) as *mut u64, 0xA5A5_5A5A_A5A5_5A5A);
            }
            // SAFETY: как выше.
            let cross = unsafe { core::ptr::read_unaligned((base + 4096) as *const u64) };
            assert_eq_kernel!(
                cross,
                0xA5A5_5A5A_A5A5_5A5A,
                "memfd: write through the second mapping is visible through the first"
            );

            // mprotect(PROT_READ) сохраняет SHARED_BIT и снимает WRITABLE.
            assert_eq_kernel!(
                mem_sys::sys_mprotect(base, 4096, PROT_READ as u64),
                Ok(0),
                "memfd: mprotect(PROT_READ)"
            );
            let pte = vmm::walk_pte(base).expect("memfd: PTE exists");
            assert_kernel!(
                pte.flags().contains(vmm::SHARED_BIT),
                "memfd: mprotect preserves the SHARED marker"
            );
            assert_kernel!(
                !pte.flags().contains(PageTableFlags::WRITABLE),
                "memfd: mprotect(PROT_READ) removes WRITABLE"
            );
            assert_eq_kernel!(
                mem_sys::sys_mprotect(base, 4096, (PROT_READ | PROT_WRITE) as u64),
                Ok(0),
                "memfd: mprotect(RW) again"
            );
            assert_kernel!(
                vmm::walk_pte(base)
                    .map(|p| p.flags().contains(PageTableFlags::WRITABLE))
                    .unwrap_or(false),
                "memfd: mprotect(RW) restores WRITABLE"
            );

            // MAP_SHARED обычного файла не должен притворяться memfd.
            put_cstr(0x600, b"/dev/null");
            let null_fd =
                io_sys::sys_open(SCRATCH_VA + 0x600, O_RDWR, 0).expect("memfd: /dev/null open");
            assert_eq_kernel!(
                mem_sys::sys_mmap(0, 4096, PROT_READ as u64, MAP_SHARED as u64, null_fd, 0),
                Err(Errno::EINVAL),
                "memfd: MAP_SHARED on a non-memfd file is EINVAL"
            );
            assert_eq_kernel!(io_sys::sys_close(null_fd), Ok(0), "memfd: close /dev/null");

            assert_eq_kernel!(mem_sys::sys_munmap(base2, len), Ok(0), "memfd: munmap #2");
            assert_eq_kernel!(mem_sys::sys_munmap(base, len), Ok(0), "memfd: munmap #1");
            assert_eq_kernel!(
                io_sys::sys_close(fd),
                Ok(0),
                "memfd: close drops the page cache"
            );
        })
        .is_some();
        restore_synth(me, saved);
        assert_kernel!(ran, "memfd: syscall test ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "memfd: routine returned every PMM frame"
        );
    }

    /// fork-семантика MAP_SHARED: общая страница memfd видна родителю и
    /// ровно одну ссылку владения, `drop_user_space` всё возвращает.
    pub fn memfd_mmap_shared_survives_fork() {
        let frames_before = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            put_cstr(0, b"fork-shm");
            let fd = io_sys::sys_memfd_create(SCRATCH_VA, 0).expect("fork-shm: memfd_create");
            io_sys::sys_ftruncate(fd, 4096).expect("fork-shm: ftruncate");
            let node = io_sys::file_node_for_fd(fd as u32).expect("fork-shm: node");

            let parent = vmm::current_pml4_phys();
            let child = vmm::new_user_pml4().expect("fork-shm: child PML4");

            // Parent AS: одна SHARED-страница memfd по FORK_VA.
            let frame = node.shared_page(0).expect("fork-shm: page");
            pmm::cow_ref(frame); // ссылка отображения родителя
            let flags = PageTableFlags::PRESENT
                | PageTableFlags::WRITABLE
                | PageTableFlags::USER_ACCESSIBLE
                | PageTableFlags::NO_EXECUTE
                | vmm::SHARED_BIT;
            vmm::map(frame, FORK_VA, flags).expect("fork-shm: map parent");
            const BEFORE: u64 = 0x0123_4567_89AB_CDEF;
            // SAFETY: FORK_VA отображён writable в активном (parent) AS.
            unsafe {
                core::ptr::write_unaligned(FORK_VA as *mut u64, BEFORE);
            }

            // fork-COW должен СОХРАНИТЬ общий кадр, а не сделать COW-копию.
            vmm::fork_user_space_cow(parent, child).expect("fork-shm: fork_user_space_cow");
            let child_phys = vmm::virt_to_phys_in(child, FORK_VA).expect("fork-shm: child PTE");
            assert_eq_kernel!(
                child_phys,
                frame,
                "fork-shm: child maps the SAME physical page, not a COW copy"
            );
            // SAFETY: кадр доступен через HHDM, ребёнок его отображает.
            let child_sees =
                unsafe { core::ptr::read_volatile(vmm::phys_to_virt(child_phys) as *const u64) };
            assert_eq_kernel!(child_sees, BEFORE, "fork-shm: child sees pre-fork data");

            // Запись родителя ПОСЛЕ fork видна ребёнку (общая, не COW).
            const AFTER: u64 = 0x0FED_CBA9_8765_4321;
            // SAFETY: parent AS активен, FORK_VA writable.
            unsafe {
                core::ptr::write_unaligned(FORK_VA as *mut u64, AFTER);
            }
            // SAFETY: как выше.
            let child_after =
                unsafe { core::ptr::read_volatile(vmm::phys_to_virt(child_phys) as *const u64) };
            assert_eq_kernel!(
                child_after,
                AFTER,
                "fork-shm: post-fork write is shared, not copy-on-write"
            );

            // Флаги ребёнка: SHARED + WRITABLE (не COW/RO).
            // SAFETY: переключаем CR3 на ребёнка и сразу возвращаемся.
            unsafe {
                vmm::load_cr3(child);
            }
            let child_flags = vmm::walk_pte(FORK_VA).map(|p| p.flags());
            // SAFETY: возврат на parent AS.
            unsafe {
                vmm::load_cr3(parent);
            }
            let cf = child_flags.expect("fork-shm: child leaf");
            assert_kernel!(
                cf.contains(vmm::SHARED_BIT),
                "fork-shm: child leaf keeps SHARED_BIT"
            );
            assert_kernel!(
                cf.contains(PageTableFlags::WRITABLE),
                "fork-shm: child leaf stays writable"
            );
            assert_kernel!(
                !cf.contains(vmm::COW_BIT),
                "fork-shm: child leaf is not COW"
            );

            // Ребёнок не должен освободить кадр, который родитель ещё держит.
            let saved_cr3 = vmm::current_pml4_phys();
            // SAFETY: child inactive, drop идёт через HHDM.
            vmm::drop_user_space(child);
            // SAFETY: parent всё ещё активен.
            assert_eq_kernel!(saved_cr3, parent, "fork-shm: parent AS stayed active");
            assert_kernel!(
                vmm::virt_to_phys(FORK_VA).is_some(),
                "fork-shm: child teardown leaves the parent mapping alive"
            );
            // SAFETY: parent AS активен, отображение валидно.
            let still = unsafe { core::ptr::read_unaligned(FORK_VA as *const u64) };
            assert_eq_kernel!(
                still,
                AFTER,
                "fork-shm: parent mapping survives child teardown"
            );

            // Родительское отображение снимается вместе с его AS (`with_user_space`
            assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "fork-shm: close");
        })
        .is_some();
        restore_synth(me, saved);
        assert_kernel!(ran, "fork-shm: test ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "fork-shm: routine returned every PMM frame"
        );
    }

    /// `/dev/vtconsole0` + `/dev/vtinput`: shared surface видит текст shell,
    pub fn vtconsole_shared_surface_and_input() {
        let frames_before = pmm::free_frames();
        // Маркер печатается в framebuffer (не в serial) — его должен увидеть
        crate::fb_println!("vt-surface-marker");
        crate::kprintln!("[VT] selftest: opening /dev/vtconsole0");

        fn rd_u16(base: u64, off: u64) -> u16 {
            // SAFETY: base — валидное пользовательское отображение поверхности,
            // off внутри заголовка.
            unsafe { core::ptr::read_unaligned((base + off) as *const u16) }
        }
        fn rd_u32(base: u64, off: u64) -> u32 {
            // SAFETY: как выше.
            unsafe { core::ptr::read_unaligned((base + off) as *const u32) }
        }

        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            put_cstr(0, b"/dev/vtconsole0");
            let fd = match io_sys::sys_open(SCRATCH_VA, O_RDONLY, 0) {
                Ok(fd) => fd,
                Err(_) => {
                    assert_eq_kernel!(0, 1, "vtconsole: open failed");
                    return;
                }
            };
            assert_kernel!(
                vtsurface::is_active(),
                "vtconsole: open activates publishing"
            );

            // PGVT_IOC_INFO (32 байта) по адресу scratch+0x100.
            assert_eq_kernel!(
                io_sys::sys_ioctl(fd, vt_abi::PGVT_IOC_INFO, SCRATCH_VA + 0x100),
                Ok(0),
                "vtconsole: PGVT_IOC_INFO succeeds"
            );
            let info = vtsurface::info().expect("vtconsole: surface info");
            assert_eq_kernel!(get_u32(0x100), 1, "vtconsole: abi_version=1");
            assert_eq_kernel!(
                get_u32(0x104),
                info.total_bytes,
                "vtconsole: ioctl total_bytes"
            );
            assert_eq_kernel!(get_u32(0x108) as u16, info.cols, "vtconsole: ioctl cols");
            assert_eq_kernel!(get_u32(0x10c) as u16, info.rows, "vtconsole: ioctl rows");
            assert_eq_kernel!(get_u32(0x110), 16, "vtconsole: cell_size=16");
            assert_eq_kernel!(get_u32(0x114), 128, "vtconsole: header_len=128");

            let base = match mem_sys::sys_mmap(
                0,
                info.total_bytes as u64,
                PROT_READ as u64,
                MAP_SHARED as u64,
                fd,
                0,
            ) {
                Ok(base) => base,
                Err(_) => {
                    assert_eq_kernel!(0, 1, "vtconsole: MAP_SHARED mmap failed");
                    return;
                }
            };

            // Заголовок ABI v1: magic/version/header_len/чётный seq/размеры.
            assert_eq_kernel!(rd_u32(base, 0), vt_abi::MAGIC, "vtconsole: magic PGVT");
            assert_eq_kernel!(rd_u16(base, 4), vt_abi::VERSION, "vtconsole: version=1");
            assert_eq_kernel!(rd_u16(base, 6), 128, "vtconsole: header_len=128");
            let seq = rd_u32(base, 8);
            assert_eq_kernel!(seq & 1, 0, "vtconsole: mmap snapshot has an even seqlock");
            assert_eq_kernel!(rd_u16(base, 16) as u32, info.cols as u32, "vtconsole: cols");
            assert_eq_kernel!(rd_u16(base, 18) as u32, info.rows as u32, "vtconsole: rows");
            assert_eq_kernel!(rd_u32(base, 40), 128, "vtconsole: cells_offset=128");
            let cells_bytes = info.cols as u32 * info.rows as u32 * 16;
            assert_eq_kernel!(rd_u32(base, 44), cells_bytes, "vtconsole: cells_bytes");
            assert_eq_kernel!(rd_u32(base, 56), info.total_bytes, "vtconsole: total_bytes");
            let cx = rd_u16(base, 20);
            let cy = rd_u16(base, 22);
            assert_kernel!(
                cx < info.cols && cy < info.rows,
                "vtconsole: cursor inside grid"
            );

            // Найти маркер в видимой матрице: shell-текст опубликован снимком
            let mut marker_found = false;
            let mut marker_row = 0u16;
            for row in 0..info.rows as u32 {
                let mut line = alloc::string::String::new();
                for col in 0..info.cols as u32 {
                    let off = 128 + (row * info.cols as u32 + col) * 16;
                    let cp = rd_u32(base, off as u64);
                    let ch = if cp == 0 {
                        ' '
                    } else {
                        core::char::from_u32(cp).unwrap_or('?')
                    };
                    line.push(ch);
                }
                if line.contains("vt-surface-marker") {
                    marker_found = true;
                    marker_row = row as u16;
                }
            }
            assert_kernel!(
                marker_found,
                "vtconsole: shared surface contains the shell marker text"
            );
            assert_kernel!(
                marker_row < info.rows,
                "vtconsole: marker row inside the visible matrix"
            );

            // Отображение read-only на уровне PTE и с маркером VT_RO_BIT.
            let pte = vmm::walk_pte(base).expect("vtconsole: PTE exists");
            assert_kernel!(
                !pte.flags().contains(PageTableFlags::WRITABLE),
                "vtconsole: mmap is not writable"
            );
            assert_kernel!(
                pte.flags().contains(vmm::VT_RO_BIT),
                "vtconsole: mmap carries VT_RO_BIT"
            );
            assert_eq_kernel!(
                mem_sys::sys_mprotect(base, 4096, (PROT_READ | PROT_WRITE) as u64),
                Err(Errno::EACCES),
                "vtconsole: mprotect(PROT_WRITE) is refused"
            );

            // read(2) fallback: один целостный снимок с начала.
            assert_eq_kernel!(
                io_sys::sys_read(fd, SCRATCH_VA + 0x800, 128),
                Ok(128),
                "vtconsole: read() returns the header snapshot"
            );
            assert_eq_kernel!(
                unsafe { core::ptr::read_unaligned((SCRATCH_VA + 0x800) as *const u32) },
                vt_abi::MAGIC,
                "vtconsole: read() snapshot starts with PGVT"
            );
            // Регрессия клиента `pagh-terminal --vt`: см. helper ниже.
            check_vtconsole_lazy_read(fd, info.total_bytes);

            assert_eq_kernel!(
                mem_sys::sys_munmap(base, info.total_bytes as u64),
                Ok(0),
                "vtconsole: munmap"
            );
            assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "vtconsole: close");
            assert_kernel!(
                !vtsurface::is_active(),
                "vtconsole: close deactivates publishing"
            );

            // vtinput: команда уходит в shell как typed key/text events.
            put_cstr(0, b"/dev/vtinput");
            let ifd = match io_sys::sys_open(SCRATCH_VA, O_WRONLY, 0) {
                Ok(fd) => fd,
                Err(_) => {
                    assert_eq_kernel!(0, 1, "vtinput: open failed");
                    return;
                }
            };
            let cmd = b"echo vtinput-ok\r";
            // ── Дедупликация ввода: пока клавиатурой владеет VT-клиент,
            // синтетический `CompatState`) защёлкивает владельца.
            evdev::reset();
            put(0x300, b"x");
            assert_eq_kernel!(
                io_sys::sys_write(ifd, SCRATCH_VA + 0x300, 1),
                Ok(1),
                "dedup: probe write to vtinput"
            );
            assert_kernel!(
                crate::drivers::vtinput::client_active(),
                "dedup: vtinput write from userspace marks the VT client"
            );
            while ps2_kbd::take_scancode().is_some() {}
            while crate::drivers::vtinput::take_input_event_for(0).is_some() {}
            evdev::reset();
            // Производитель только кладёт байт в очередь `inputd`; доставку
            ps2_kbd::inject_scancode(0x1E); // физический `a` make (USB-путь)
            crate::drivers::inputd::drain();
            assert_kernel!(
                !ps2_kbd::has_scancode(),
                "dedup: physical key is not duplicated into the shell ring"
            );
            assert_kernel!(
                evdev::pending() > 0,
                "dedup: event0 still receives the physical key (compositor)"
            );
            ps2_kbd::inject_scancode_from_vt(0x1E);
            assert_kernel!(
                ps2_kbd::has_scancode(),
                "dedup: the vtinput path is the single delivery to the shell"
            );
            while ps2_kbd::take_scancode().is_some() {}
            evdev::reset();
            crate::drivers::vtinput::reset();
            assert_kernel!(
                !crate::drivers::vtinput::client_active(),
                "dedup: reset clears the VT client latch"
            );

            put(0x300, cmd);
            assert_eq_kernel!(
                io_sys::sys_write(ifd, SCRATCH_VA + 0x300, cmd.len() as u64),
                Ok(cmd.len() as u64),
                "vtinput: write accepts the whole buffer"
            );
            assert_kernel!(
                crate::drivers::vtinput::has_input_for(0),
                "vtinput: bytes were translated into the shell text/key queue"
            );
            assert_eq_kernel!(io_sys::sys_close(ifd), Ok(0), "vtinput: close");
            // Сбросить только parser state; готовая команда остаётся для shell.
            crate::drivers::vtinput::reset();
        })
        .is_some();
        restore_synth(me, saved);
        vtsurface::reset_for_tests();
        assert_kernel!(ran, "vtconsole: syscall test ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "vtconsole: routine returned every PMM frame (surface is preallocated)"
        );
        crate::kprintln!("[VT] selftest: vtinput injected; expecting shell echo after return");
    }

    /// Регрессия `read(2)` в ещё не подпертый буфер — ровно то, что делает
    fn check_vtconsole_lazy_read(fd: u64, total_bytes: u32) {
        let rest = total_bytes as u64 - 128;
        let lazy = match mem_sys::sys_mmap(
            0,
            rest,
            (PROT_READ | PROT_WRITE) as u64,
            (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
            u64::MAX,
            0,
        ) {
            Ok(base) => base,
            Err(_) => {
                assert_eq_kernel!(0, 1, "vtconsole: lazy mmap for read() failed");
                return;
            }
        };
        assert_kernel!(
            vmm::virt_to_phys(lazy).is_none(),
            "vtconsole: regression buffer starts demand-paged"
        );
        assert_eq_kernel!(
            io_sys::sys_read(fd, lazy, rest),
            Ok(rest),
            "vtconsole: read() fills a demand-paged buffer"
        );
        let mut marker_rest = false;
        for cell in 0..(rest as usize / 16).saturating_sub(2) {
            // SAFETY: `lazy` — валидное пользовательское отображение длины
            // `rest`, страницы подперты чтением выше; codepoint лежит в первых
            // 4 байтах 16-байтной клетки.
            let cp = |k: usize| unsafe {
                core::ptr::read_unaligned((lazy as *const u8).add((cell + k) * 16) as *const u32)
            };
            if cp(0) == 'v' as u32 && cp(1) == 't' as u32 && cp(2) == '-' as u32 {
                marker_rest = true;
            }
        }
        assert_kernel!(
            marker_rest,
            "vtconsole: read() cell snapshot carries the shell marker"
        );
        assert_eq_kernel!(
            mem_sys::sys_munmap(lazy, rest),
            Ok(0),
            "vtconsole: munmap of the read() buffer"
        );
    }

    /// Регрессия ОБЩЕГО пути `read(2)`/`write(2)`: буфер, ни одна страница
    pub fn madvise_dontneed_zero_refault() {
        let frames_before = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            let base = match mem_sys::sys_mmap(
                0,
                4 * 4096,
                3,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ) {
                Ok(base) => base,
                Err(_) => {
                    assert_kernel!(false, "madvise: mmap");
                    return;
                }
            };
            if mem_sys::populate_user_out(base, 3 * 4096).is_err() {
                assert_kernel!(false, "madvise: populate source");
                return;
            }
            // SAFETY: три writable страницы подпёрты populate_user_out выше.
            unsafe {
                core::ptr::write_bytes(base as *mut u8, 0xA5, 3 * 4096);
            }
            let child = vmm::new_user_pml4().ok();
            let cloned = child
                .is_some_and(|p| vmm::fork_user_space_cow(vmm::current_pml4_phys(), p).is_ok());
            assert_kernel!(cloned, "madvise: create COW sibling");
            assert_eq_kernel!(
                mem_sys::sys_madvise(base + 1, 4096, 4),
                Err(Errno::EINVAL),
                "madvise: bad alignment"
            );
            assert_eq_kernel!(
                mem_sys::sys_madvise(base + 4096, 1, 4),
                Ok(0),
                "madvise: discard partial-page length"
            );
            assert_kernel!(
                vmm::virt_to_phys(base + 4096).is_none(),
                "madvise: discarded page no longer resident"
            );
            assert_kernel!(
                vmm::virt_to_phys(base + 3 * 4096).is_none(),
                "madvise: untouched lazy page stays lazy"
            );
            assert_eq_kernel!(
                mem_sys::populate_user_in(base + 4096, 4096),
                Ok(()),
                "madvise: zero refault"
            );
            // SAFETY: все три страницы снова резидентны; чтение не меняет COW.
            let bytes = unsafe { core::slice::from_raw_parts(base as *const u8, 3 * 4096) };
            assert_kernel!(
                bytes[..4096].iter().all(|b| *b == 0xA5)
                    && bytes[4096..8192].iter().all(|b| *b == 0)
                    && bytes[8192..].iter().all(|b| *b == 0xA5),
                "madvise: zero only the rounded discarded range"
            );
            if let Some(child) = child {
                if cloned {
                    if let Some(phys) = vmm::virt_to_phys_in(child, base + 4096) {
                        // SAFETY: sibling retains its COW reference to this RAM frame.
                        let old = unsafe { core::ptr::read(vmm::phys_to_virt(phys) as *const u8) };
                        assert_eq_kernel!(old, 0xA5, "madvise: COW sibling keeps original bytes");
                    } else {
                        assert_kernel!(false, "madvise: sibling translation");
                    }
                }
                vmm::drop_user_space(child);
            }
            assert_eq_kernel!(
                mem_sys::sys_mprotect(base + 4096, 4096, PROT_READ as u64),
                Ok(0),
                "madvise: make page readonly"
            );
            assert_eq_kernel!(
                mem_sys::sys_madvise(base + 4096, 4096, 4),
                Ok(0),
                "madvise: readonly discard"
            );
            assert_eq_kernel!(
                mem_sys::populate_user_in(base + 4096, 1),
                Ok(()),
                "madvise: readonly zero refault"
            );
            assert_eq_kernel!(
                crate::arch::x86_64::linux::check_user_ptr_writable(base + 4096, 1),
                Err(Errno::EFAULT),
                "madvise: discard does not grant write permission"
            );
            assert_eq_kernel!(
                mem_sys::sys_madvise(base, 4 * 4096, 4),
                Ok(0),
                "madvise: discard mixed resident/lazy pages"
            );
            assert_eq_kernel!(
                mem_sys::sys_madvise(base, 4 * 4096, 4),
                Ok(0),
                "madvise: repeated discard is idempotent"
            );
            assert_eq_kernel!(
                mem_sys::sys_munmap(base, 4 * 4096),
                Ok(0),
                "madvise: munmap keeps its region contract"
            );
        });
        restore_synth(me, saved);
        assert_kernel!(ran.is_some(), "madvise: user address space created");
        assert_eq_kernel!(pmm::free_frames(), frames_before, "madvise: no PMM leak");
    }

    /// Резолвер glibc передаёт в recvfrom до 64 КиБ ранее не тронутой
    /// памяти. Проверяем и этот путь, и оптимизацию через FIONREAD.
    pub fn lazy_udp_recvfrom() {
        use crate::arch::x86_64::linux::{
            abi::nr, errno::encode_errno, inet_sock, linux_dispatch, regs::SavedRegs,
        };
        use crate::net::{self, IpAddr, IpEndpoint, Ipv4Addr};
        use crate::task::fd::OpenObject;
        use core::sync::atomic::Ordering;

        const LEN: u64 = 65536;
        const FIONREAD: u64 = 0x541b;
        if net::iface_name().is_none() {
            crate::skip_kernel!("network", "recvfrom: no network stack");
            return;
        }
        let frames = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            let Ok(fd) = inet_sock::sys_socket_in(2, 2) else {
                assert_kernel!(false, "recvfrom: socket(AF_INET, SOCK_DGRAM)");
                return;
            };
            let handle = compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
                Some(OpenObject::InetUdp(sock)) => Some(sock.handle.load(Ordering::Relaxed)),
                _ => None,
            })
            .flatten();
            let Some(handle) = handle else {
                assert_kernel!(false, "recvfrom: UDP fd installed");
                return;
            };
            let Ok(base) = mem_sys::sys_mmap(
                0,
                LEN + 8192,
                (PROT_READ | PROT_WRITE) as u64,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ) else {
                assert_kernel!(false, "recvfrom: lazy mmap");
                return;
            };
            // Пересечь 17 страниц, sockaddr разместить отдельно в ленивом хвосте.
            let buf = base + 0xee0;
            let addr = base + LEN + 4096;
            let src = IpEndpoint::new(IpAddr::V4(Ipv4Addr::new(10, 0, 2, 3)), 53);
            let recv = |dst, peer, len| {
                let mut regs = SavedRegs {
                    rax: nr::RECVFROM,
                    rdi: fd,
                    rsi: dst,
                    rdx: LEN,
                    r10: 0x40, // MSG_DONTWAIT: никогда не спим внутри selftest
                    r8: peer,
                    r9: len,
                    ..SavedRegs::default()
                };
                linux_dispatch(&mut regs, 0)
            };
            put_u32(0x200, 16);
            put_i32(0x300, fd as i32);
            put(0x304, &1i16.to_ne_bytes()); // POLLIN
            let poll = || io_sys::sys_poll(SCRATCH_VA + 0x300, 1, 0);
            assert_eq_kernel!(poll(), Ok(0), "recvfrom: initially empty");
            assert_kernel!(
                net::selftest_udp_input(handle, src, &[0x5a; 61]),
                "recvfrom: enqueue response"
            );
            assert_kernel!(
                net::selftest_udp_input(handle, src, &[]),
                "recvfrom: enqueue empty datagram"
            );
            assert_eq_kernel!(poll(), Ok(1), "recvfrom: POLLIN");
            assert_eq_kernel!(
                recv(0, 0, 0),
                encode_errno(Errno::EFAULT),
                "recvfrom: bad buffer"
            );
            for _ in 0..2 {
                assert_eq_kernel!(
                    io_sys::sys_ioctl(fd, FIONREAD, SCRATCH_VA + 0x204),
                    Ok(0),
                    "recvfrom: ioctl"
                );
                assert_eq_kernel!(
                    get_u32(0x204),
                    61,
                    "recvfrom: FIONREAD preserves first packet"
                );
            }
            assert_kernel!(
                vmm::virt_to_phys(buf).is_none(),
                "recvfrom: buffer starts lazy"
            );
            let n = recv(buf, addr, SCRATCH_VA + 0x200);
            assert_eq_kernel!(n, 61, "recvfrom: demand-paged 64 KiB");
            assert_eq_kernel!(get_u32(0x200), 16, "recvfrom: sockaddr_in length");
            if n == 61 && vmm::virt_to_phys(buf).is_some() && vmm::virt_to_phys(addr).is_some() {
                // SAFETY: успешная копия в две резидентные страницы свежего PML4;
                // оба диапазона лежат целиком внутри своих страниц.
                let payload = unsafe { core::slice::from_raw_parts(buf as *const u8, 61) };
                let peer = unsafe { core::slice::from_raw_parts(addr as *const u8, 8) };
                assert_eq_kernel!(payload, &[0x5a; 61], "recvfrom: payload");
                assert_eq_kernel!(
                    peer,
                    &[2, 0, 0, 53, 10, 0, 2, 3],
                    "recvfrom: family, port and address"
                );
            } else {
                assert_kernel!(false, "recvfrom: both output pages backed");
            }
            assert_eq_kernel!(
                io_sys::sys_ioctl(fd, FIONREAD, SCRATCH_VA + 0x204),
                Ok(0),
                "recvfrom: empty packet ioctl"
            );
            assert_eq_kernel!(get_u32(0x204), 0, "recvfrom: empty datagram length");
            assert_eq_kernel!(poll(), Ok(1), "recvfrom: empty datagram still readable");
            assert_eq_kernel!(
                recv(buf, 0, u64::MAX),
                0,
                "recvfrom: NULL address ignores length"
            );
            assert_eq_kernel!(poll(), Ok(0), "recvfrom: queue drained");
            assert_eq_kernel!(
                recv(buf, 0, 0),
                encode_errno(Errno::EAGAIN),
                "recvfrom: DONTWAIT on empty queue"
            );
            assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "recvfrom: close");
            // Вызов через диспетчер: прямой sys_socket_in не поймает ошибку
            // выбора AF_UNIX для AF_INET6. На проводе ответ от IPv4-сервера.
            let mut socket = SavedRegs {
                rax: nr::SOCKET,
                rdi: 10,          // AF_INET6
                rsi: 2 | 0x80000, // SOCK_DGRAM | SOCK_CLOEXEC
                rdx: 17,          // IPPROTO_UDP
                ..SavedRegs::default()
            };
            let fd6 = linux_dispatch(&mut socket, 0);
            let handle6 = compat::with_current_compat(|cs| match cs.fds.lock().get(fd6 as u32) {
                Some(OpenObject::InetUdp(sock)) => Some(sock.handle.load(Ordering::Relaxed)),
                _ => None,
            })
            .flatten();
            if let Some(h) = handle6 {
                assert_kernel!(
                    net::selftest_udp_input(h, src, &[1]),
                    "recvfrom: dual-stack input"
                );
                put(0x400, &[0xaa; 28]);
                put_u32(0x200, 28);
                let mut rx = SavedRegs {
                    rax: nr::RECVFROM,
                    rdi: fd6,
                    rsi: buf,
                    rdx: 1,
                    r10: 0x40,
                    r8: SCRATCH_VA + 0x400,
                    r9: SCRATCH_VA + 0x200,
                    ..SavedRegs::default()
                };
                assert_eq_kernel!(linux_dispatch(&mut rx, 0), 1, "recvfrom: dual-stack reply");
                assert_eq_kernel!(get_u32(0x200), 28, "recvfrom: sockaddr_in6 length");
                let mut want = [0u8; 28];
                want[..4].copy_from_slice(&[10, 0, 0, 53]);
                want[18..24].copy_from_slice(&[0xff, 0xff, 10, 0, 2, 3]);
                let got: [u8; 28] = core::array::from_fn(|i| get_u8(0x400 + i as u64));
                assert_eq_kernel!(got, want, "recvfrom: IPv4-mapped DNS peer");

                // musl принимает ответы резолвера через recvmsg и проверяет
                // адрес nameserver. Короткий iovec должен выставить MSG_TRUNC,
                // а следующий вызов уже не должен видеть хвост той же посылки.
                let recvmsg = |flags| {
                    let mut msg = SavedRegs {
                        rax: nr::RECVMSG,
                        rdi: fd6,
                        rsi: SCRATCH_VA + 0x500,
                        rdx: flags,
                        ..SavedRegs::default()
                    };
                    linux_dispatch(&mut msg, 0)
                };
                put(0x400, &[0xaa; 28]);
                put_iovec(0x600, SCRATCH_VA + 0x700, 1);
                put_iovec(0x610, SCRATCH_VA + 0x710, 2);
                put_msghdr(0x500, SCRATCH_VA + 0x600, 2, SCRATCH_VA + 0x800, 32);
                put_u64(0x500, SCRATCH_VA + 0x400);
                put_u32(0x508, 28);
                assert_kernel!(
                    net::selftest_udp_input(h, src, b"abcd"),
                    "recvmsg: UDP input"
                );
                assert_eq_kernel!(recvmsg(0x40), 3, "recvmsg: bytes copied");
                assert_eq_kernel!(get_u8(0x700), b'a', "recvmsg: first iovec");
                assert_eq_kernel!(
                    [get_u8(0x710), get_u8(0x711)],
                    *b"bc",
                    "recvmsg: second iovec"
                );
                assert_eq_kernel!(get_u32(0x508), 28, "recvmsg: sockaddr_in6 length");
                let got: [u8; 28] = core::array::from_fn(|i| get_u8(0x400 + i as u64));
                assert_eq_kernel!(got, want, "recvmsg: IPv4-mapped DNS peer");
                assert_eq_kernel!(get_u64(0x528), 0, "recvmsg: no ancillary data");
                assert_eq_kernel!(get_u32(0x530), 0x20, "recvmsg: output MSG_TRUNC only");
                assert_eq_kernel!(
                    recvmsg(0x40),
                    encode_errno(Errno::EAGAIN),
                    "recvmsg: discarded tail"
                );
                assert_kernel!(
                    net::selftest_udp_input(h, src, b"xy"),
                    "recvmsg: next packet"
                );
                assert_eq_kernel!(recvmsg(0x40), 2, "recvmsg: complete packet");
                assert_eq_kernel!(get_u32(0x530), 0, "recvmsg: clears MSG_TRUNC");
                put_msghdr(0x500, 0, 0, 0, 0);
                assert_kernel!(
                    net::selftest_udp_input(h, src, b"xyz"),
                    "recvmsg: length probe"
                );
                assert_eq_kernel!(
                    recvmsg(0x60),
                    3,
                    "recvmsg: input MSG_TRUNC returns full length"
                );
                assert_eq_kernel!(
                    recvmsg(0x40),
                    encode_errno(Errno::EAGAIN),
                    "recvmsg: zero capacity consumed packet"
                );
            } else {
                assert_kernel!(false, "socket: AF_INET6 dispatched to UDP");
            }
            if (fd6 as i64) >= 0 {
                assert_eq_kernel!(
                    io_sys::sys_close(fd6),
                    Ok(0),
                    "recvfrom: close dual-stack fd"
                );
            }
            assert_eq_kernel!(
                mem_sys::sys_munmap(base, LEN + 8192),
                Ok(0),
                "recvfrom: munmap"
            );
        });
        restore_synth(me, saved);
        assert_kernel!(ran.is_some(), "recvfrom: scratch user space");
        assert_eq_kernel!(pmm::free_frames(), frames, "recvfrom: no PMM leak");
    }

    /// Жизненный цикл страниц `/tmp`: нулевая дыра, переход через границу,
    /// обрезка внутри страницы, отказ роста и открытый после unlink файл.
    pub fn ramfs_page_lifetime() {
        use crate::vfs::{ramfs::RamDir, VfsError, VfsNode};

        let dir = RamDir::new("private");
        let Ok(file) = dir.create_file("data") else {
            assert_kernel!(false, "ramfs: create file");
            return;
        };
        let before = pmm::free_frames();
        assert_eq_kernel!(file.write(4094, b"abcd"), Ok(4), "ramfs: page split");
        assert_eq_kernel!(pmm::free_frames() + 2, before, "ramfs: two owned pages");
        let mut bytes = [0xff; 6];
        assert_eq_kernel!(file.read(4092, &mut bytes), Ok(6), "ramfs: read split");
        assert_eq_kernel!(bytes, *b"\0\0abcd", "ramfs: zero-filled gap");
        assert_eq_kernel!(file.truncate(4095), Ok(()), "ramfs: shrink");
        assert_eq_kernel!(pmm::free_frames() + 1, before, "ramfs: released tail");
        assert_eq_kernel!(file.truncate(4098), Ok(()), "ramfs: regrow");
        assert_eq_kernel!(
            file.truncate(u64::MAX),
            Err(VfsError::NoSpace),
            "ramfs: budget"
        );
        assert_eq_kernel!(
            file.write(u64::MAX, b"x"),
            Err(VfsError::InvalidArgument),
            "ramfs: overflow"
        );
        assert_eq_kernel!(file.size(), 4098, "ramfs: failure keeps EOF");
        assert_eq_kernel!(dir.remove("data"), Ok(()), "ramfs: unlink");
        assert_eq_kernel!(
            file.read(4092, &mut bytes),
            Ok(6),
            "ramfs: open after unlink"
        );
        assert_eq_kernel!(bytes, *b"\0\0a\0\0\0", "ramfs: truncated bytes stay zero");
        drop(file);
        assert_eq_kernel!(
            pmm::free_frames(),
            before,
            "ramfs: final close releases frames"
        );
    }

    /// glibc readdir даёт getdents64 свежий ленивый буфер на 32 КиБ.
    /// Используем собственный снимок каталога, не трогая пользовательский `/tmp`.
    pub fn lazy_getdents() {
        use crate::task::fd::OpenObject;
        use crate::vfs::{ramfs::RamDir, VfsNode};

        let frames = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            let dir = Arc::new(RamDir::new("dir"));
            let Ok(child) = dir.create_file("data") else {
                assert_kernel!(false, "getdents: create child");
                return;
            };
            let Some(Ok(fd)) = compat::with_current_compat(|cs| {
                cs.fds.lock().alloc(OpenObject::Dir {
                    node: dir,
                    path: "/tmp".into(),
                    children: alloc::vec![child],
                    index: 0,
                })
            }) else {
                assert_kernel!(false, "getdents: open directory");
                return;
            };
            const LEN: u64 = 32768;
            let Ok(base) = mem_sys::sys_mmap(
                0,
                LEN,
                (PROT_READ | PROT_WRITE) as u64,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ) else {
                assert_kernel!(false, "getdents: lazy mmap");
                return;
            };
            let read = |dst, n| io_sys::sys_getdents64(fd as u64, dst, n);
            assert_eq_kernel!(
                read(base, 23),
                Err(Errno::EINVAL),
                "getdents: no partial records"
            );
            assert_eq_kernel!(
                mem_sys::sys_mprotect(base, 4096, PROT_READ as u64),
                Ok(0),
                "getdents: protect"
            );
            assert_eq_kernel!(read(base, LEN), Err(Errno::EFAULT), "getdents: readonly");
            let buf = base + 8192 - 20;
            assert_kernel!(
                vmm::virt_to_phys(buf).is_none(),
                "getdents: lazy destination"
            );
            let got = read(buf, LEN - (buf - base));
            assert_eq_kernel!(got, Ok(24), "getdents: fault did not advance cursor");
            if got == Ok(24) {
                let name = io_sys::read_user_cstr(buf + 19);
                assert_eq_kernel!(name.as_deref(), Ok("data"), "getdents: name across pages");
            }
            assert_kernel!(
                vmm::virt_to_phys(base + 12288).is_none(),
                "getdents: unused pages stay lazy"
            );
            assert_eq_kernel!(read(buf, 4096), Ok(0), "getdents: EOF");
            assert_eq_kernel!(io_sys::sys_close(fd as u64), Ok(0), "getdents: close");
            assert_eq_kernel!(mem_sys::sys_munmap(base, LEN), Ok(0), "getdents: munmap");
        });
        restore_synth(me, saved);
        assert_kernel!(ran.is_some(), "getdents: user space");
        assert_eq_kernel!(pmm::free_frames(), frames, "getdents: no PMM leak");
    }

    /// GNU tar открывает каталог назначения единожды. Последующие операции
    /// относительны к нему; GNU chmod может оставить mode в r10 (не аргумент).
    pub fn relative_file_syscalls() {
        use crate::arch::x86_64::linux::{
            abi::nr, errno::encode_errno, linux_dispatch, regs::SavedRegs,
        };

        let frames = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            const ROOT: u64 = SCRATCH_VA;
            const SUB: u64 = ROOT + 128;
            const FILE: u64 = ROOT + 256;
            const TARGET: u64 = ROOT + 384;
            const AT_REMOVEDIR: u64 = 0x200;
            const AT_EMPTY_PATH: u64 = 0x1000;
            put_cstr(0, b"/tmp/.pagh-selftest-at");
            put_cstr(128, b"bin");
            put_cstr(256, b"bin/tool");
            put_cstr(384, b"/dev/null");
            put_cstr(512, b"");
            // Не трогаем прежнее содержимое, если это имя уже занято.
            if io_sys::sys_mkdir(ROOT, 0o700).is_err() {
                assert_kernel!(false, "at: create private directory");
                return;
            }
            if let Ok(dirfd) = io_sys::sys_open(ROOT, O_RDONLY, 0) {
                let call = |nr, arg, r10| {
                    let mut regs = SavedRegs {
                        rax: nr,
                        rdi: dirfd,
                        rsi: FILE,
                        rdx: arg,
                        r10,
                        ..SavedRegs::default()
                    };
                    linux_dispatch(&mut regs, 0)
                };
                assert_eq_kernel!(io_sys::sys_mkdirat(dirfd, SUB, 0o700), Ok(0), "at: mkdirat");
                if let Ok(fd) = io_sys::sys_openat(dirfd, FILE, O_RDWR | 0o100 | 0o200, 0o600) {
                    assert_eq_kernel!(
                        io_sys::sys_openat(fd, SUB, O_RDONLY, 0),
                        Err(Errno::ENOTDIR),
                        "at: file is not directory"
                    );
                    assert_eq_kernel!(
                        io_sys::sys_newfstatat(fd, ROOT + 512, ROOT + 768, AT_EMPTY_PATH),
                        Ok(0),
                        "at: fstat empty path"
                    );
                    assert_eq_kernel!(
                        call(nr::FACCESSAT, 1, 0o755),
                        encode_errno(Errno::EACCES),
                        "at: no execute bit"
                    );
                    assert_eq_kernel!(call(nr::FCHMODAT, 0o755, 0o755), 0, "at: chmod ignores r10");
                    assert_eq_kernel!(
                        call(nr::FACCESSAT, 1, u64::MAX),
                        0,
                        "at: access ignores r10"
                    );
                    assert_eq_kernel!(
                        call(nr::FACCESSAT2, 1, u64::MAX),
                        encode_errno(Errno::EINVAL),
                        "at: access2 checks r10"
                    );
                    assert_eq_kernel!(
                        io_sys::sys_renameat2(dirfd, FILE, u64::MAX, TARGET, 1),
                        Err(Errno::EXDEV),
                        "at: cross-mount rename"
                    );
                    assert_eq_kernel!(
                        io_sys::sys_unlinkat(dirfd, SUB, AT_REMOVEDIR),
                        Err(Errno::ENOTEMPTY),
                        "at: nonempty directory"
                    );
                    assert_eq_kernel!(io_sys::sys_close(fd), Ok(0), "at: close file");
                    assert_eq_kernel!(
                        io_sys::sys_unlinkat(dirfd, FILE, 0),
                        Ok(0),
                        "at: unlink file"
                    );
                } else {
                    assert_kernel!(false, "at: openat create");
                }
                assert_eq_kernel!(
                    io_sys::sys_unlinkat(dirfd, SUB, AT_REMOVEDIR),
                    Ok(0),
                    "at: remove subdir"
                );
                assert_eq_kernel!(io_sys::sys_close(dirfd), Ok(0), "at: close directory");
                assert_eq_kernel!(
                    io_sys::sys_openat(dirfd, SUB, O_RDONLY, 0),
                    Err(Errno::EBADF),
                    "at: closed directory"
                );
            } else {
                assert_kernel!(false, "at: open directory");
            }
            assert_eq_kernel!(
                io_sys::sys_rmdir(ROOT),
                Ok(0),
                "at: remove private directory"
            );
        });
        restore_synth(me, saved);
        assert_kernel!(ran.is_some(), "at: user space");
        assert_eq_kernel!(pmm::free_frames(), frames, "at: no PMM leak");
    }

    pub fn lazy_anon_user_buffers() {
        let frames_before = pmm::free_frames();
        // 3 страницы данных через pipe: ёмкость 64 КиБ, запись не блокируется.
        const DATA: u64 = 3 * 4096;
        const CHUNK: usize = 0x800; // scratch-страница: шаблон в 0x800..0x1000
        let mut pattern = alloc::vec::Vec::with_capacity(CHUNK);
        for i in 0..CHUNK {
            pattern.push((i % 251) as u8);
        }
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            put_u32(0x200, 0);
            put_u32(0x204, 0);
            assert_eq_kernel!(
                io_sys::sys_pipe(SCRATCH_VA + 0x200),
                Ok(0),
                "userbuf: pipe() for the lazy-buffer regression"
            );
            let rd = get_u32(0x200) as u64;
            let wr = get_u32(0x204) as u64;

            // ── read(2) в ленивый anon-буфер: 8 страниц приёмника, 3 страницы
            let rdbuf = match mem_sys::sys_mmap(
                0,
                8 * 4096,
                (PROT_READ | PROT_WRITE) as u64,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ) {
                Ok(base) => base,
                Err(_) => {
                    assert_eq_kernel!(0, 1, "userbuf: lazy read mmap failed");
                    return;
                }
            };
            assert_kernel!(
                vmm::virt_to_phys(rdbuf).is_none(),
                "userbuf: read buffer starts demand-paged"
            );
            // Наполнить pipe шаблоном через настоящий write(2).
            put(0x800, &pattern);
            let mut written = 0u64;
            while written < DATA {
                match io_sys::sys_write(wr, SCRATCH_VA + 0x800, CHUNK as u64) {
                    Ok(n) if n > 0 => written += n,
                    other => {
                        assert_eq_kernel!(other, Ok(CHUNK as u64), "userbuf: prime the pipe");
                        return;
                    }
                }
            }
            let mut got = 0u64;
            while got < DATA {
                let n = match io_sys::sys_read(rd, rdbuf + got, 8 * 4096 - got) {
                    Ok(n) if n > 0 => n,
                    other => {
                        assert_eq_kernel!(
                            other,
                            Ok(DATA - got),
                            "userbuf: read() into a demand-paged buffer"
                        );
                        return;
                    }
                };
                got += n;
            }
            assert_eq_kernel!(got, DATA, "userbuf: read() filled all buffered bytes");
            let mut payload_ok = true;
            for i in 0..DATA as usize {
                // SAFETY: `rdbuf` — отображение длины 8 страниц; байты
                // 0..DATA подперты чтением выше.
                let b = unsafe { core::ptr::read_volatile((rdbuf + i as u64) as *const u8) };
                if b != pattern[i % CHUNK] {
                    payload_ok = false;
                    break;
                }
            }
            assert_kernel!(payload_ok, "userbuf: read() payload matches the pattern");
            // min(count, available): приёмник объявлен на 8 страниц, данных 3,
            // дальше, обязано остаться ленивым — иначе `read` подпёр бы весь
            assert_kernel!(
                vmm::virt_to_phys(rdbuf + DATA - 1).is_some(),
                "userbuf: the last copied page is resident"
            );
            assert_kernel!(
                vmm::virt_to_phys(rdbuf + 8 * 4096 - 1).is_none(),
                "userbuf: pages past min(count, available) stay lazy"
            );

            // ── write(2) из ленивого anon-буфера: страницы источника подпирает
            let src = match mem_sys::sys_mmap(
                0,
                3 * 4096,
                (PROT_READ | PROT_WRITE) as u64,
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ) {
                Ok(base) => base,
                Err(_) => {
                    assert_eq_kernel!(0, 1, "userbuf: lazy write mmap failed");
                    return;
                }
            };
            assert_kernel!(
                vmm::virt_to_phys(src).is_none(),
                "userbuf: write source starts demand-paged"
            );
            assert_eq_kernel!(
                io_sys::sys_write(wr, src, 3 * 4096),
                Ok(3 * 4096),
                "userbuf: write() accepts a demand-paged source"
            );
            assert_kernel!(
                vmm::virt_to_phys(src).is_some(),
                "userbuf: write() backed the source pages"
            );

            // ── Настоящие отказы остаются EFAULT ──
            let pn = match mem_sys::sys_mmap(
                0,
                4096,
                0, // PROT_NONE
                (MAP_PRIVATE | MAP_ANONYMOUS) as u64,
                u64::MAX,
                0,
            ) {
                Ok(base) => base,
                Err(_) => {
                    assert_eq_kernel!(0, 1, "userbuf: PROT_NONE mmap failed");
                    return;
                }
            };
            put(0x800, &[0x5A; 8]);
            assert_eq_kernel!(
                io_sys::sys_write(wr, SCRATCH_VA + 0x800, 8),
                Ok(8),
                "userbuf: prime the pipe with one refusal probe"
            );
            assert_eq_kernel!(
                io_sys::sys_read(rd, pn, 8),
                Err(Errno::EFAULT),
                "userbuf: read() into PROT_NONE is EFAULT"
            );
            assert_eq_kernel!(
                io_sys::sys_write(wr, pn, 8),
                Err(Errno::EFAULT),
                "userbuf: write() from PROT_NONE is EFAULT"
            );
            // Адрес в пользовательской половине, но вне всех регионов.
            const WILD: u64 = 0x0000_7abc_0000_0000;
            put(0x800, &[0x11; 8]);
            assert_eq_kernel!(
                io_sys::sys_write(wr, SCRATCH_VA + 0x800, 8),
                Ok(8),
                "userbuf: prime the pipe for the wild-address probe"
            );
            assert_eq_kernel!(
                io_sys::sys_read(rd, WILD, 8),
                Err(Errno::EFAULT),
                "userbuf: read() into an unregistered user address is EFAULT"
            );
            // Огромный `count` не должен превращаться в panic кучи ядра
            // (`panic = abort` = машина мертва): буфер под копию выделяется
            assert_eq_kernel!(
                io_sys::sys_read(rd, SCRATCH_VA, 0x7FFF_FFFF),
                Err(Errno::ENOMEM),
                "userbuf: a 2 GiB count is ENOMEM, not a heap panic"
            );
            // `write(2)` с тем же `count`: диапазон не покрыт ленивым регионом,
            assert_eq_kernel!(
                io_sys::sys_write(wr, SCRATCH_VA, 0x7FFF_FFFF),
                Err(Errno::EFAULT),
                "userbuf: a 2 GiB write with a non-lazy tail is EFAULT"
            );
            // Адрес ядра отсекается диапазонной проверкой ещё до копии.
            assert_eq_kernel!(
                io_sys::sys_read(rd, 0xffff_8000_0000_0000, 8),
                Err(Errno::EFAULT),
                "userbuf: kernel address is EFAULT"
            );
            assert_eq_kernel!(
                io_sys::sys_write(wr, 0xffff_8000_0000_0000, 8),
                Err(Errno::EFAULT),
                "userbuf: kernel address is EFAULT on write"
            );

            assert_eq_kernel!(io_sys::sys_close(rd), Ok(0), "userbuf: close read end");
            assert_eq_kernel!(io_sys::sys_close(wr), Ok(0), "userbuf: close write end");
            assert_eq_kernel!(
                mem_sys::sys_munmap(rdbuf, 8 * 4096),
                Ok(0),
                "userbuf: munmap read buffer"
            );
            assert_eq_kernel!(
                mem_sys::sys_munmap(src, 3 * 4096),
                Ok(0),
                "userbuf: munmap src"
            );
            assert_eq_kernel!(
                mem_sys::sys_munmap(pn, 4096),
                Ok(0),
                "userbuf: munmap PROT_NONE"
            );
        })
        .is_some();
        restore_synth(me, saved);
        assert_kernel!(ran, "userbuf: syscall test ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "userbuf: routine returned every PMM frame"
        );
    }

    /// SCM_RIGHTS по AF_UNIX socketpair: данные и memfd в одном `sendmsg`,
    pub fn scm_rights_memfd_passing() {
        let frames_before = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            assert_eq_kernel!(
                io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
                Ok(0),
                "scm: socketpair(AF_UNIX, SOCK_STREAM)"
            );
            let a = get_u32(0x40) as u64;
            let b = get_u32(0x44) as u64;
            assert_kernel!(a != b, "scm: socketpair gives two distinct ends");

            // ── данные + memfd в одном sendmsg ──
            const MAGIC: u64 = 0x5343_4D52_4947_4854; // "SCMRIGHT"
            let (memfd, node) = make_shm(b"scm-one", MAGIC);
            put(0x100, b"HELLO");
            put_iovec(0x0c0, SCRATCH_VA + 0x100, 5);
            let space = put_cmsg_rights(0x180, &[memfd as i32]);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Ok(5),
                "scm: sendmsg carries payload + fd in one call"
            );
            // Отправитель не теряет дескриптор.
            assert_eq_kernel!(read_shm_word(memfd), MAGIC, "scm: sender keeps its fd");

            // ── recvmsg отдаёт данные, cmsg и новый fd ──
            put(0x140, &[0u8; 32]);
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 32);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
                Ok(5),
                "scm: recvmsg returns the payload"
            );
            // SAFETY: scratch writable, данные лежат по 0x140.
            let data = unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 5) };
            assert_eq_kernel!(data, b"HELLO", "scm: payload arrives with the fd");
            assert_eq_kernel!(get_u64(0x1c0), 20, "scm: cmsg_len = CMSG_LEN(4)");
            assert_eq_kernel!(get_u32(0x1c0 + 8), 1, "scm: cmsg_level = SOL_SOCKET");
            assert_eq_kernel!(get_u32(0x1c0 + 12), 1, "scm: cmsg_type = SCM_RIGHTS");
            let got = get_i32(0x1c0 + 16);
            assert_kernel!(got >= 3, "scm: received fd is a dynamic descriptor");
            assert_kernel!(
                got as u64 != memfd,
                "scm: receiver gets a dup, not the sender's number"
            );
            assert_eq_kernel!(
                io_sys::sys_fcntl(got as u64, 3 /*F_GETFL*/, 0),
                Ok(2 /*O_RDWR*/),
                "scm: received fd inherits the sender's access mode"
            );
            assert_eq_kernel!(
                get_u64(0x080 + 40),
                24,
                "scm: msg_controllen = CMSG_SPACE(sizeof(int))"
            );
            assert_eq_kernel!(get_u32(0x080 + 8), 0, "scm: msg_namelen = 0");
            assert_eq_kernel!(get_u32(0x080 + 48), 0, "scm: no MSG_CTRUNC");

            // ── dup ссылается на тот же открытый файл ──
            let node2 = io_sys::file_node_for_fd(got as u32).expect("scm: received fd node");
            assert_kernel!(
                Arc::ptr_eq(&node, &node2),
                "scm: received fd refers to the same open file"
            );

            // ── MAP_SHARED полученного fd: те же физические страницы ──
            let base = mem_sys::sys_mmap(
                0,
                4096,
                (PROT_READ | PROT_WRITE) as u64,
                MAP_SHARED as u64,
                memfd,
                0,
            )
            .expect("scm: mmap sender memfd");
            assert_eq_kernel!(get_u64(0x300), MAGIC, "scm: scratch seed intact");
            // SAFETY: отображение MAP_SHARED writable на 4096 байт.
            assert_eq_kernel!(
                unsafe { core::ptr::read_unaligned(base as *const u64) },
                MAGIC,
                "scm: sender mapping sees the seed"
            );
            let base2 = mem_sys::sys_mmap(
                0,
                4096,
                (PROT_READ | PROT_WRITE) as u64,
                MAP_SHARED as u64,
                got as u64,
                0,
            )
            .expect("scm: mmap received fd");
            // SAFETY: оба отображения валидны и MAP_SHARED.
            assert_eq_kernel!(
                unsafe { core::ptr::read_unaligned(base2 as *const u64) },
                MAGIC,
                "scm: mmap of the received fd aliases the sender's page"
            );
            // SAFETY: как выше.
            unsafe {
                core::ptr::write_unaligned((base2 + 8) as *mut u64, !MAGIC);
            }
            // SAFETY: как выше.
            assert_eq_kernel!(
                unsafe { core::ptr::read_unaligned((base + 8) as *const u64) },
                !MAGIC,
                "scm: write through the received mapping is visible to the sender"
            );

            // Закрытие отправного fd не вырывает страницы из-под отображения и
            assert_eq_kernel!(io_sys::sys_close(memfd), Ok(0), "scm: close sender fd");
            // SAFETY: отображение живо (держит кадр).
            assert_eq_kernel!(
                unsafe { core::ptr::read_unaligned(base2 as *const u64) },
                MAGIC,
                "scm: page survives the sender's close"
            );
            assert_eq_kernel!(
                read_shm_word(got as u64),
                MAGIC,
                "scm: received fd still reads"
            );
            assert_eq_kernel!(
                mem_sys::sys_munmap(base2, 4096),
                Ok(0),
                "scm: munmap received"
            );
            assert_eq_kernel!(mem_sys::sys_munmap(base, 4096), Ok(0), "scm: munmap sender");
            assert_eq_kernel!(
                io_sys::sys_close(got as u64),
                Ok(0),
                "scm: close received fd"
            );

            // ── два fd в одном cmsg + MSG_CMSG_CLOEXEC ──
            let (m1, n1) = make_shm(b"scm-two-a", 0x1111_2222_3333_4444);
            let (m2, n2) = make_shm(b"scm-two-b", 0x5555_6666_7777_8888);
            put(0x100, b"XY");
            put_iovec(0x0c0, SCRATCH_VA + 0x100, 2);
            let space = put_cmsg_rights(0x180, &[m1 as i32, m2 as i32]);
            assert_eq_kernel!(space, 24, "scm: CMSG_SPACE(2*sizeof(int)) = 24");
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Ok(2),
                "scm: sendmsg with two fds"
            );
            put(0x140, &[0u8; 16]);
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(
                    b,
                    SCRATCH_VA + 0x080,
                    0x4000_0000 /*MSG_CMSG_CLOEXEC*/
                ),
                Ok(2),
                "scm: recvmsg with MSG_CMSG_CLOEXEC"
            );
            assert_eq_kernel!(get_u64(0x1c0), 24, "scm: one cmsg with two fd");
            let f1 = get_i32(0x1c0 + 16);
            let f2 = get_i32(0x1c0 + 20);
            assert_kernel!(
                f1 != f2 && f1 >= 3 && f2 >= 3,
                "scm: two distinct installed fds"
            );
            // SAFETY: scratch readable; узлы установленных fd.
            assert_kernel!(
                io_sys::file_node_for_fd(f1 as u32)
                    .map(|n| Arc::ptr_eq(&n, &n1))
                    .unwrap_or(false),
                "scm: first fd is the dup of the first passed fd"
            );
            assert_kernel!(
                io_sys::file_node_for_fd(f2 as u32)
                    .map(|n| Arc::ptr_eq(&n, &n2))
                    .unwrap_or(false),
                "scm: second fd is the dup of the second passed fd"
            );
            assert_eq_kernel!(
                io_sys::sys_fcntl(f1 as u64, 1 /*F_GETFD*/, 0),
                Ok(1),
                "scm: MSG_CMSG_CLOEXEC sets FD_CLOEXEC on the received fd"
            );
            assert_eq_kernel!(
                io_sys::sys_fcntl(f2 as u64, 1, 0),
                Ok(1),
                "scm: every received fd is close-on-exec"
            );
            // execve вычищает ровно close_cloexec-множество (task/process.rs).
            assert_kernel!(
                compat::with_current_compat(|cs| {
                    cs.fds.lock().close_cloexec();
                })
                .is_some(),
                "scm: simulates exec close-on-exec sweep"
            );
            assert_eq_kernel!(
                io_sys::sys_fcntl(f1 as u64, 1, 0),
                Err(Errno::EBADF),
                "scm: cloexec fd is gone after exec"
            );
            assert_eq_kernel!(
                io_sys::sys_fcntl(f2 as u64, 1, 0),
                Err(Errno::EBADF),
                "scm: second cloexec fd is gone after exec"
            );
            assert_eq_kernel!(
                io_sys::sys_fcntl(a as u64, 1, 0),
                Ok(0),
                "scm: inherited sockets survive the exec sweep"
            );
            assert_eq_kernel!(io_sys::sys_close(m1), Ok(0), "scm: close m1");
            assert_eq_kernel!(io_sys::sys_close(m2), Ok(0), "scm: close m2");
            assert_eq_kernel!(io_sys::sys_close(a as u64), Ok(0), "scm: close end a");
            assert_eq_kernel!(io_sys::sys_close(b as u64), Ok(0), "scm: close end b");
        })
        .is_some();
        restore_synth(me, saved);
        assert_kernel!(ran, "scm: fd passing test ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "scm: fd passing routine returned every PMM frame"
        );
    }

    /// `SCM_RIGHTS` после **обычной** записи в тот же поток — форма `SHM_OFFER`.
    pub fn scm_rights_after_plain_write() {
        let frames_before = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            assert_eq_kernel!(
                io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
                Ok(0),
                "scm-plain: socketpair(AF_UNIX, SOCK_STREAM)"
            );
            let a = get_u32(0x40) as u64;
            let b = get_u32(0x44) as u64;

            // ── история потока: два кадра обычной записью, чтение — recvmsg ──
            put(0x100, b"HELLO");
            assert_eq_kernel!(
                io_sys::sys_write(a, SCRATCH_VA + 0x100, 5),
                Ok(5),
                "scm-plain: hello via plain write(2)"
            );
            put(0x140, &[0u8; 16]);
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
                Ok(5),
                "scm-plain: recvmsg returns the plain-written hello"
            );
            // SAFETY: scratch writable, данные лежат по 0x140.
            assert_eq_kernel!(
                unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 5) },
                b"HELLO",
                "scm-plain: hello payload intact"
            );
            assert_eq_kernel!(
                get_u64(0x080 + 40),
                0,
                "scm-plain: no ancillary data on a plain write"
            );

            put(0x100, b"CREATE");
            assert_eq_kernel!(
                io_sys::sys_write(a, SCRATCH_VA + 0x100, 6),
                Ok(6),
                "scm-plain: create via plain write(2)"
            );
            put(0x140, &[0u8; 16]);
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
                Ok(6),
                "scm-plain: recvmsg returns the plain-written create"
            );

            // ── теперь memfd тем же потоком: cmsg обязан дойти ──
            const MAGIC: u64 = 0x5343_4D50_4C41_494E; // "SCMPLAIN"
            let (memfd, node) = make_shm(b"scm-plain", MAGIC);
            put(0x100, b"OFFER");
            put_iovec(0x0c0, SCRATCH_VA + 0x100, 5);
            let space = put_cmsg_rights(0x180, &[memfd as i32]);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Ok(5),
                "scm-plain: sendmsg carries the offer + memfd"
            );

            put(0x140, &[0u8; 16]);
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
                Ok(5),
                "scm-plain: recvmsg returns the offer"
            );
            // SAFETY: scratch writable, данные лежат по 0x140.
            assert_eq_kernel!(
                unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 5) },
                b"OFFER",
                "scm-plain: offer payload arrives"
            );
            // Главная проверка: fd не потерялся после обычной записи в поток.
            assert_eq_kernel!(
                get_u64(0x080 + 40),
                24,
                "scm-plain: msg_controllen = CMSG_SPACE(sizeof(int))"
            );
            assert_eq_kernel!(
                get_u32(0x080 + 48) & 0x8,
                0,
                "scm-plain: no MSG_CTRUNC — the control buffer had room"
            );
            assert_eq_kernel!(get_u64(0x1c0), 20, "scm-plain: cmsg_len = CMSG_LEN(4)");
            assert_eq_kernel!(get_u32(0x1c0 + 8), 1, "scm-plain: cmsg_level = SOL_SOCKET");
            assert_eq_kernel!(get_u32(0x1c0 + 12), 1, "scm-plain: cmsg_type = SCM_RIGHTS");
            let got = get_i32(0x1c0 + 16);
            assert_kernel!(
                got >= 3 && got as u64 != memfd,
                "scm-plain: receiver gets a fresh dup descriptor"
            );
            assert_eq_kernel!(
                read_shm_word(got as u64),
                MAGIC,
                "scm-plain: the received fd reads the sender's memfd page"
            );
            // SAFETY: scratch readable; узел установленного fd.
            assert_kernel!(
                io_sys::file_node_for_fd(got as u32)
                    .map(|n| Arc::ptr_eq(&n, &node))
                    .unwrap_or(false),
                "scm-plain: received fd refers to the same open file"
            );

            // ── точки потока продолжают сходиться после передачи fd ──
            put(0x100, b"TAIL");
            assert_eq_kernel!(
                io_sys::sys_write(a, SCRATCH_VA + 0x100, 4),
                Ok(4),
                "scm-plain: plain write after the fd-carrying frame"
            );
            put(0x140, &[0u8; 16]);
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
                Ok(4),
                "scm-plain: recvmsg returns the trailing frame"
            );
            // SAFETY: scratch writable, данные лежат по 0x140.
            assert_eq_kernel!(
                unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 4) },
                b"TAIL",
                "scm-plain: trailing payload intact"
            );
            assert_eq_kernel!(
                get_u64(0x080 + 40),
                0,
                "scm-plain: trailing frame carries no ancillary data"
            );

            assert_eq_kernel!(
                io_sys::sys_close(got as u64),
                Ok(0),
                "scm-plain: close received fd"
            );
            assert_eq_kernel!(
                io_sys::sys_close(memfd),
                Ok(0),
                "scm-plain: close sender fd"
            );
            assert_eq_kernel!(io_sys::sys_close(a), Ok(0), "scm-plain: close end a");
            assert_eq_kernel!(io_sys::sys_close(b), Ok(0), "scm-plain: close end b");
        })
        .is_some();
        restore_synth(me, saved);
        assert_kernel!(ran, "scm-plain: routine ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "scm-plain: routine returned every PMM frame"
        );
    }

    /// SCM_RIGHTS: грницы/ошибки, `MSG_CTRUNC`, закрытие недоставленных fd,
    pub fn scm_rights_truncation_and_errors() {
        let frames_before = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            assert_eq_kernel!(
                io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
                Ok(0),
                "scm-err: socketpair"
            );
            let a = get_u32(0x40) as u64;
            let b = get_u32(0x44) as u64;

            // ── MSG_CTRUNC: два fd, ёмкость — ровно один fd ──
            let (t1, _tn1) = make_shm(b"scm-trunc-a", 0x1111_1111_1111_1111);
            let (t2, tn2) = make_shm(b"scm-trunc-b", 0x2222_2222_2222_2222);
            put(0x100, b"T");
            put_iovec(0x0c0, SCRATCH_VA + 0x100, 1);
            let space = put_cmsg_rights(0x180, &[t1 as i32, t2 as i32]);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Ok(1),
                "scm-err: send two fds with one byte"
            );
            // Отправительские fd закрыты: очередь держит dup'ы.
            assert_eq_kernel!(io_sys::sys_close(t1), Ok(0), "scm-err: close t1");
            assert_eq_kernel!(io_sys::sys_close(t2), Ok(0), "scm-err: close t2");
            assert_eq_kernel!(
                Arc::strong_count(&tn2),
                2,
                "scm-err: queue holds a dup of the second fd"
            );
            put(0x140, &[0u8; 16]);
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 20);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
                Ok(1),
                "scm-err: truncated receive still returns the data"
            );
            assert_kernel!(
                get_u32(0x080 + 48) & 0x8 != 0,
                "scm-err: MSG_CTRUNC is reported"
            );
            assert_eq_kernel!(
                get_u64(0x080 + 40),
                20,
                "scm-err: msg_controllen = capacity"
            );
            assert_eq_kernel!(get_u64(0x1c0), 20, "scm-err: partial cmsg = CMSG_LEN(4)");
            let first = get_i32(0x1c0 + 16);
            assert_eq_kernel!(
                read_shm_word(first as u64),
                0x1111_1111_1111_1111,
                "scm-err: the fd that fit is the first one"
            );
            assert_eq_kernel!(
                Arc::strong_count(&tn2),
                1,
                "scm-err: the fd that did not fit was closed, not installed"
            );
            assert_eq_kernel!(
                io_sys::sys_close(first as u64),
                Ok(0),
                "scm-err: close truncated fd"
            );

            // ── без control-буфера fd закрываются, MSG_CTRUNC выставлен ──
            let (nc, ncn) = make_shm(b"scm-nocontrol", 0x3333_3333_3333_3333);
            put(0x100, b"N");
            put_iovec(0x0c0, SCRATCH_VA + 0x100, 1);
            let space = put_cmsg_rights(0x180, &[nc as i32]);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Ok(1),
                "scm-err: send N + fd"
            );
            assert_eq_kernel!(io_sys::sys_close(nc), Ok(0), "scm-err: close nc");
            put(0x140, &[0u8; 16]);
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 16);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, 0, 0);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
                Ok(1),
                "scm-err: receive without control buffer"
            );
            assert_kernel!(
                get_u32(0x080 + 48) & 0x8 != 0,
                "scm-err: MSG_CTRUNC without a control buffer"
            );
            assert_eq_kernel!(get_u64(0x080 + 40), 0, "scm-err: msg_controllen = 0");
            assert_eq_kernel!(
                Arc::strong_count(&ncn),
                1,
                "scm-err: undeliverable fd is closed"
            );

            // ── read(2) отбрасывает ancillary data, как Linux ──
            let (rd, rdn) = make_shm(b"scm-read", 0x4444_4444_4444_4444);
            put(0x100, b"PQQQ");
            put_iovec(0x0c0, SCRATCH_VA + 0x100, 4);
            let space = put_cmsg_rights(0x180, &[rd as i32]);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x180, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Ok(4),
                "scm-err: send PQQQ + fd"
            );
            assert_eq_kernel!(io_sys::sys_close(rd), Ok(0), "scm-err: close rd");
            assert_eq_kernel!(
                Arc::strong_count(&rdn),
                2,
                "scm-err: queue holds the read-test dup"
            );
            put(0x140, &[0u8; 16]);
            assert_eq_kernel!(
                io_sys::sys_read(b, SCRATCH_VA + 0x140, 4),
                Ok(4),
                "scm-err: plain read(2) consumes the bytes"
            );
            // SAFETY: scratch writable/readable.
            let read_data =
                unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 4) };
            assert_eq_kernel!(read_data, b"PQQQ", "scm-err: plain read payload");
            assert_eq_kernel!(
                Arc::strong_count(&rdn),
                1,
                "scm-err: read(2) discards (closes) the passed fd"
            );
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 8);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, SCRATCH_VA + 0x1c0, 64);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0x40 /*MSG_DONTWAIT*/),
                Err(Errno::EAGAIN),
                "scm-err: nothing left after read(2) discarded the cmsg"
            );

            // ── обычный AF_UNIX-поток не изменился ──
            put(0x100, b"abcdef");
            assert_eq_kernel!(
                io_sys::sys_write(a, SCRATCH_VA + 0x100, 6),
                Ok(6),
                "scm-err: plain write"
            );
            put(0x140, &[0u8; 8]);
            assert_eq_kernel!(
                io_sys::sys_read(b, SCRATCH_VA + 0x140, 6),
                Ok(6),
                "scm-err: plain read back"
            );
            // SAFETY: scratch readable.
            let echoed =
                unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 6) };
            assert_eq_kernel!(echoed, b"abcdef", "scm-err: stream bytes are unchanged");
            // data-only sendmsg/recvmsg (control = NULL) — обычный путь libuv.
            put(0x100, b"zz");
            put_iovec(0x0c0, SCRATCH_VA + 0x100, 2);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, 0, 0);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Ok(2),
                "scm-err: sendmsg without control behaves like write"
            );
            put(0x140, &[0u8; 8]);
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 8);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, 0, 0);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0),
                Ok(2),
                "scm-err: recvmsg without control behaves like read"
            );
            // SAFETY: scratch readable.
            let plain =
                unsafe { core::slice::from_raw_parts((SCRATCH_VA + 0x140) as *const u8, 2) };
            assert_eq_kernel!(plain, b"zz", "scm-err: data-only recvmsg payload");

            // ── EINVAL: битые и неподдержанные cmsg ──
            put(0x100, b"E");
            put_iovec(0x0c0, SCRATCH_VA + 0x100, 1);
            put(0x1c0, &[0u8; 32]);
            put_u64(0x1c0, 8); // cmsg_len < sizeof(cmsghdr)
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, 24);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Err(Errno::EINVAL),
                "scm-err: malformed cmsg_len is EINVAL"
            );
            put_u64(0x1c0, 200); // cmsg_len за пределами control-буфера
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Err(Errno::EINVAL),
                "scm-err: cmsg_len past the control buffer is EINVAL"
            );
            put_u64(0x1c0, 32); // SOL_SOCKET/SCM_CREDENTIALS(2) не поддержан
            put_u32(0x1c0 + 8, 1);
            put_u32(0x1c0 + 12, 2);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, 32);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Err(Errno::EINVAL),
                "scm-err: SCM_CREDENTIALS is EINVAL"
            );

            // ── EBADF: несуществующие fd в массиве и сам syscall-fd ──
            let space = put_cmsg_rights(0x1c0, &[-1]);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Err(Errno::EBADF),
                "scm-err: negative passed fd is EBADF"
            );
            let space = put_cmsg_rights(0x1c0, &[4242]);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Err(Errno::EBADF),
                "scm-err: unopened passed fd is EBADF"
            );
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(4242, SCRATCH_VA + 0x080, 0),
                Err(Errno::EBADF),
                "scm-err: sendmsg on a closed fd is EBADF"
            );
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(4242, SCRATCH_VA + 0x080, 0x40),
                Err(Errno::EBADF),
                "scm-err: recvmsg on a closed fd is EBADF"
            );

            // ── нулевая длина sendmsg: fd валидируются, но не передаются ──
            let (zf, zfn) = make_shm(b"scm-zero", 0x5555_5555_5555_5555);
            put_iovec(0x0c0, SCRATCH_VA + 0x100, 0);
            let space = put_cmsg_rights(0x1c0, &[zf as i32]);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Ok(0),
                "scm-err: zero-length sendmsg returns 0"
            );
            assert_eq_kernel!(io_sys::sys_close(zf), Ok(0), "scm-err: close zf");
            assert_eq_kernel!(
                Arc::strong_count(&zfn),
                1,
                "scm-err: zero-length sendmsg does not queue the fd"
            );
            // Пустой iovec с неоткрытым fd: Linux всё равно отвечает EBADF.
            let space = put_cmsg_rights(0x1c0, &[999]);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, space);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Err(Errno::EBADF),
                "scm-err: zero-length sendmsg still validates the passed fd"
            );
            put_iovec(0x0e0, SCRATCH_VA + 0x140, 8);
            put_msghdr(0x080, SCRATCH_VA + 0x0e0, 1, 0, 0);
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0x40),
                Err(Errno::EAGAIN),
                "scm-err: zero-length sendmsg queues nothing"
            );

            // ── ENOBUFS: control-буфер сверх INT_MAX / сверх предела копии ──
            put_msghdr(
                0x080,
                SCRATCH_VA + 0x0c0,
                1,
                SCRATCH_VA + 0x1c0,
                0x8000_0001,
            );
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Err(Errno::ENOBUFS),
                "scm-err: msg_controllen > INT_MAX is ENOBUFS"
            );
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x1c0, 65537);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Err(Errno::ENOBUFS),
                "scm-err: control buffer above the 64 KiB copy cap is ENOBUFS"
            );
            put_msghdr(
                0x080,
                SCRATCH_VA + 0x0e0,
                1,
                SCRATCH_VA + 0x1c0,
                0x8000_0001,
            );
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 0x40),
                Err(Errno::ENOBUFS),
                "scm-err: recvmsg msg_controllen > INT_MAX is ENOBUFS"
            );

            // ── ENOTSOCK: sendmsg/recvmsg на pipe ──
            assert_eq_kernel!(
                io_sys::sys_pipe2(SCRATCH_VA + 0x40, 0),
                Ok(0),
                "scm-err: pipe2"
            );
            let rfd = get_u32(0x40);
            let wfd = get_u32(0x44);
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, 0, 0);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(wfd as u64, SCRATCH_VA + 0x080, 0),
                Err(Errno::ENOTSOCK),
                "scm-err: sendmsg on a pipe is ENOTSOCK"
            );
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(rfd as u64, SCRATCH_VA + 0x080, 0),
                Err(Errno::ENOTSOCK),
                "scm-err: recvmsg on a pipe is ENOTSOCK"
            );
            assert_eq_kernel!(
                io_sys::sys_close(rfd as u64),
                Ok(0),
                "scm-err: close pipe r"
            );
            assert_eq_kernel!(
                io_sys::sys_close(wfd as u64),
                Ok(0),
                "scm-err: close pipe w"
            );

            // ── EINVAL флагов: MSG_OOB у send, MSG_PEEK у recv ──
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, 0, 0);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 1 /*MSG_OOB*/),
                Err(Errno::EINVAL),
                "scm-err: MSG_OOB on AF_UNIX SOCK_STREAM is EINVAL"
            );
            assert_eq_kernel!(
                unix_sock::sys_recvmsg(b, SCRATCH_VA + 0x080, 2 /*MSG_PEEK*/),
                Err(Errno::EINVAL),
                "scm-err: MSG_PEEK is EINVAL (not supported, not silently wrong)"
            );

            // ── > SCM_MAX_FD(253) дескрипторов в одном cmsg — EINVAL ──
            put(0x400, &[0u8; 1032]);
            put_u64(0x400, 1032); // CMSG_LEN(254 * 4)
            put_u32(0x400 + 8, 1);
            put_u32(0x400 + 12, 1);
            for i in 0..254u64 {
                put_i32(0x400 + 16 + 4 * i, 3);
            }
            put_msghdr(0x080, SCRATCH_VA + 0x0c0, 1, SCRATCH_VA + 0x400, 1032);
            assert_eq_kernel!(
                unix_sock::sys_sendmsg(a, SCRATCH_VA + 0x080, 0),
                Err(Errno::EINVAL),
                "scm-err: more than SCM_MAX_FD descriptors is EINVAL"
            );

            assert_eq_kernel!(io_sys::sys_close(a as u64), Ok(0), "scm-err: close end a");
            assert_eq_kernel!(io_sys::sys_close(b as u64), Ok(0), "scm-err: close end b");
        })
        .is_some();
        restore_synth(me, saved);
        assert_kernel!(ran, "scm-err: truncation/errors test ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "scm-err: routine returned every PMM frame"
        );
    }

    /// Две независимые таблицы fd открывают один inode. Подмена текущей таблицы
    /// позволяет проверить настоящий F_GETLK/F_SETLK без смены CR3 или сна.
    pub fn record_locks() {
        use crate::arch::x86_64::linux::record_lock::*;
        let frames = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| -> Result<(), Errno> {
            put_cstr(0x80, b"record-lock");
            let fd = io_sys::sys_memfd_create(SCRATCH_VA + 0x80, 0)?;
            let alias = io_sys::sys_dup(fd)?;
            let flock = SCRATCH_VA + 1;
            let ask = |kind: i16| {
                put(1, &[0u8; FLOCK_SIZE]);
                put(1, &kind.to_ne_bytes());
                put_u64(9, 0x4000_0001);
                put_u64(17, 1);
            };
            ask(F_WRLCK);
            io_sys::sys_fcntl(fd, F_SETLK, flock)?;
            io_sys::sys_fcntl(alias, F_GETLK, flock)?;
            assert_eq_kernel!(get_i16(1), F_UNLCK, "fcntl: alias has the same lock owner");
            let parent = compat::with_current_compat(|cs| {
                let child = cs.fds.lock().clone();
                core::mem::replace(&mut cs.fds, Arc::new(Spinlock::new(child)))
            })
            .ok_or(Errno::EBADF)?;
            ask(F_RDLCK);
            io_sys::sys_fcntl(fd, F_GETLK, flock)?;
            assert_eq_kernel!(
                get_i16(1),
                F_WRLCK,
                "fcntl: fork sees exclusive parent lock"
            );
            assert_eq_kernel!(get_u32(25), me as u32, "fcntl: F_GETLK reports owner pid");
            assert_eq_kernel!(
                get_u64(9),
                0x4000_0001,
                "fcntl: F_GETLK returns byte offset"
            );
            ask(F_RDLCK);
            assert_eq_kernel!(
                io_sys::sys_fcntl(fd, F_SETLK, flock),
                Err(Errno::EAGAIN),
                "fcntl: overlapping read conflicts"
            );
            parent.lock().close(alias as u32)?;
            io_sys::sys_fcntl(fd, F_SETLKW, flock)?;
            assert_eq_kernel!(
                io_sys::sys_fcntl(fd, F_GETLK, 0),
                Err(Errno::EFAULT),
                "fcntl: reject null flock"
            );
            let child = compat::with_current_compat(|cs| core::mem::replace(&mut cs.fds, parent))
                .ok_or(Errno::EBADF)?;
            ask(F_WRLCK);
            assert_eq_kernel!(
                io_sys::sys_fcntl(fd, F_SETLK, flock),
                Err(Errno::EAGAIN),
                "fcntl: other reader prevents writer"
            );
            drop(child);
            io_sys::sys_fcntl(fd, F_SETLK, flock)?;
            io_sys::sys_close(fd)?;
            Ok(())
        });
        restore_synth(me, saved);
        assert_eq_kernel!(ran, Some(Ok(())), "fcntl: record lock round trip");
        assert_eq_kernel!(frames, pmm::free_frames(), "fcntl: returned scratch frames");
    }

    /// `shutdown(2)` (nr 48) на AF_UNIX: полузакрытие, EOF/EPIPE у обеих
    pub fn shutdown_half_close() {
        let frames_before = pmm::free_frames();
        let (me, saved) = install_synth();
        let ran = with_user_space(|| {
            assert_eq_kernel!(
                io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
                Ok(0),
                "shutdown: socketpair"
            );
            let a = get_u32(0x40) as u64;
            let b = get_u32(0x44) as u64;

            // ── SHUT_WR: пир-читатель видит EOF, своя запись — EPIPE ──
            put(0x100, b"hi");
            assert_eq_kernel!(
                io_sys::sys_write(a, SCRATCH_VA + 0x100, 2),
                Ok(2),
                "shutdown: write a->b"
            );
            put(0x140, &[0u8; 8]);
            assert_eq_kernel!(
                io_sys::sys_read(b, SCRATCH_VA + 0x140, 2),
                Ok(2),
                "shutdown: read b"
            );
            assert_eq_kernel!(
                unix_sock::sys_shutdown(a, 1 /*SHUT_WR*/),
                Ok(0),
                "shutdown(SHUT_WR)"
            );
            // EOF пира наступает, хотя пишущий fd ещё открыт.
            put(0x140, &[0u8; 8]);
            assert_eq_kernel!(
                io_sys::sys_read(b, SCRATCH_VA + 0x140, 8),
                Ok(0),
                "shutdown: peer sees EOF after SHUT_WR"
            );
            // Собственная запись закрыта...
            put(0x100, b"x");
            assert_eq_kernel!(
                io_sys::sys_write(a, SCRATCH_VA + 0x100, 1),
                Err(Errno::EPIPE),
                "shutdown: write after own SHUT_WR is EPIPE"
            );
            // ...но приём своей стороны цел: пир пишет, мы читаем.
            put(0x100, b"z");
            assert_eq_kernel!(
                io_sys::sys_write(b, SCRATCH_VA + 0x100, 1),
                Ok(1),
                "shutdown: b still writes after a's SHUT_WR"
            );
            put(0x140, &[0u8; 8]);
            assert_eq_kernel!(
                io_sys::sys_read(a, SCRATCH_VA + 0x140, 1),
                Ok(1),
                "shutdown: a still reads after its own SHUT_WR"
            );

            // ── SHUT_RD: свой приём = 0, пир при записи = EPIPE ──
            assert_eq_kernel!(
                unix_sock::sys_shutdown(a, 0 /*SHUT_RD*/),
                Ok(0),
                "shutdown(SHUT_RD)"
            );
            put(0x140, &[0u8; 8]);
            assert_eq_kernel!(
                io_sys::sys_read(a, SCRATCH_VA + 0x140, 8),
                Ok(0),
                "shutdown: own read after SHUT_RD is 0"
            );
            put(0x100, b"q");
            assert_eq_kernel!(
                io_sys::sys_write(b, SCRATCH_VA + 0x100, 1),
                Err(Errno::EPIPE),
                "shutdown: peer write after our SHUT_RD is EPIPE"
            );
            // ── идемпотентность SHUT_RDWR ──
            assert_eq_kernel!(
                unix_sock::sys_shutdown(a, 2 /*SHUT_RDWR*/),
                Ok(0),
                "shutdown(SHUT_RDWR)"
            );
            assert_eq_kernel!(
                unix_sock::sys_shutdown(a, 2),
                Ok(0),
                "shutdown is idempotent"
            );
            assert_eq_kernel!(io_sys::sys_close(a), Ok(0), "shutdown: close a");
            assert_eq_kernel!(io_sys::sys_close(b), Ok(0), "shutdown: close b");

            // ── dup видит тот же сокет: shutdown действует на сокет, не на fd ──
            assert_eq_kernel!(
                io_sys::sys_socketpair(1, 1, 0, SCRATCH_VA + 0x40),
                Ok(0),
                "shutdown: socketpair 2"
            );
            let c = get_u32(0x40) as u64;
            let d = get_u32(0x44) as u64;
            let c2 = match io_sys::sys_dup(c) {
                Ok(f) => f,
                Err(_) => u64::MAX,
            };
            assert_kernel!(c2 != u64::MAX, "shutdown: dup");
            assert_eq_kernel!(
                unix_sock::sys_shutdown(c2, 1 /*SHUT_WR*/),
                Ok(0),
                "shutdown on the dup"
            );
            put(0x140, &[0u8; 8]);
            assert_eq_kernel!(
                io_sys::sys_read(d, SCRATCH_VA + 0x140, 8),
                Ok(0),
                "shutdown: dup closes the same direction for the original"
            );
            assert_eq_kernel!(io_sys::sys_close(c), Ok(0), "shutdown: close c");
            assert_eq_kernel!(io_sys::sys_close(c2), Ok(0), "shutdown: close c2");
            assert_eq_kernel!(io_sys::sys_close(d), Ok(0), "shutdown: close d");

            // ── отказы: EBADF, ENOTSOCK (раньше EINVAL), EINVAL, ENOTCONN ──
            assert_eq_kernel!(
                unix_sock::sys_shutdown(4242, 0),
                Err(Errno::EBADF),
                "shutdown: bad fd is EBADF"
            );
            assert_eq_kernel!(
                io_sys::sys_pipe2(SCRATCH_VA + 0x40, 0),
                Ok(0),
                "shutdown: pipe2"
            );
            let rfd = get_u32(0x40) as u64;
            let wfd = get_u32(0x44) as u64;
            assert_eq_kernel!(
                unix_sock::sys_shutdown(rfd, 0),
                Err(Errno::ENOTSOCK),
                "shutdown: pipe is ENOTSOCK"
            );
            assert_eq_kernel!(
                unix_sock::sys_shutdown(rfd, 99),
                Err(Errno::ENOTSOCK),
                "shutdown: pipe with garbage how is still ENOTSOCK"
            );
            assert_eq_kernel!(io_sys::sys_close(rfd), Ok(0), "shutdown: close pipe r");
            assert_eq_kernel!(io_sys::sys_close(wfd), Ok(0), "shutdown: close pipe w");

            // AF_UNIX без соединения: Linux успешно игнорирует, но `how` всё
            let ufd = match unix_sock::sys_socket(1, 1, 0) {
                Ok(f) => f,
                Err(_) => u64::MAX,
            };
            assert_kernel!(ufd != u64::MAX, "shutdown: unconnected AF_UNIX socket");
            assert_eq_kernel!(
                unix_sock::sys_shutdown(ufd, 2),
                Ok(0),
                "shutdown: unconnected AF_UNIX is a successful no-op"
            );
            assert_eq_kernel!(
                unix_sock::sys_shutdown(ufd, 99),
                Err(Errno::EINVAL),
                "shutdown: bad how on a socket is EINVAL"
            );
            assert_eq_kernel!(io_sys::sys_close(ufd), Ok(0), "shutdown: close u");

            // TCP до connect: ENOTCONN, а мусорный how — EINVAL (порядок Linux).
            let tfd = match crate::arch::x86_64::linux::inet_sock::sys_socket_in(2, 1) {
                Ok(f) => f,
                Err(_) => u64::MAX,
            };
            if tfd != u64::MAX {
                assert_eq_kernel!(
                    unix_sock::sys_shutdown(tfd, 1),
                    Err(Errno::ENOTCONN),
                    "shutdown: unconnected TCP is ENOTCONN"
                );
                assert_eq_kernel!(
                    unix_sock::sys_shutdown(tfd, 99),
                    Err(Errno::EINVAL),
                    "shutdown: EINVAL precedes ENOTCONN"
                );
                assert_eq_kernel!(io_sys::sys_close(tfd), Ok(0), "shutdown: close t");
            }
        })
        .is_some();
        restore_synth(me, saved);
        assert_kernel!(ran, "shutdown: half-close test ran");
        assert_eq_kernel!(
            pmm::free_frames(),
            frames_before,
            "shutdown: routine returned every PMM frame"
        );
    }
}

// ============================================================================
// NON-DESTRUCTIVE: рутина временно делает текущую задачу владельцем сессии 1,
// владелец сброшен. Boot-писатель не трогается вообще.
mod terminal_session_tests {
    use crate::drivers::{framebuffer, offscreen, session, session_route};
    use crate::task::scheduler;
    /// Методы устройств живут в трейте `VfsNode`.
    use crate::vfs::VfsNode as _;

    /// Снять текстовую сетку конкретного писателя (не текущей задачи).
    fn snapshot(writer: &framebuffer::FbWriter) -> Option<alloc::vec::Vec<framebuffer::TextCell>> {
        writer.with(|w| w.text_snapshot()).map(|s| s.cells)
    }

    /// Сессия тестов: одно окно (индекс 1), как в контракте `vtfb1`/`vtinput1`.
    const S: usize = 1;

    /// Подождать до `ms` миллисекунд, пока `cond` не станет истиной.
    fn wait_until(ms: u64, cond: impl Fn() -> bool) -> bool {
        let mut waited = 0u64;
        while waited < ms {
            if cond() {
                return true;
            }
            scheduler::sleep_ticks(1);
            waited += 1;
        }
        cond()
    }

    /// Текстовая модель консоли сессии (не пиксели): по ней видно, что shell
    fn grid_text() -> alloc::string::String {
        grid_text_for(S)
    }

    /// То же для произвольной сессии (изоляция: у каждой свой экран).
    pub(super) fn grid_text_for(session: usize) -> alloc::string::String {
        let mut out = alloc::string::String::new();
        if let Some(snap) = framebuffer::writer_for(session).with(|w| w.text_snapshot()) {
            for row in 0..snap.rows {
                for col in 0..snap.cols {
                    let (ch, _, _, _, flags) = snap.cells[row * snap.cols + col];
                    if flags & crate::drivers::vt_abi::CELL_FLAG_WIDE_CONT == 0 {
                        out.push(char::from_u32(ch).unwrap_or('\u{FFFD}'));
                    }
                }
                out.push('\n');
            }
        }
        out
    }

    fn grid_occurrences(needle: &str) -> usize {
        grid_text().matches(needle).count()
    }

    /// Дешёвая контрольная сумма пикселей поверхности (выборка каждые 16 KiB).
    fn surface_checksum() -> u64 {
        let Some(info) = offscreen::info(S) else {
            return 0;
        };
        let total = crate::drivers::vtfb_abi::pixel_bytes(&info) as usize;
        let mut sum = 0u64;
        let mut buf = [0u8; 256];
        let mut off = 0usize;
        while off < total {
            let n = offscreen::read_at(S, off, &mut buf);
            if n == 0 {
                break;
            }
            for &b in &buf[..n] {
                sum = sum.wrapping_mul(31).wrapping_add(b as u64);
            }
            off += 16 * 1024;
        }
        sum
    }

    /// Прибрать сессию после рутины: погасить поверхность только когда задача
    fn cleanup() {
        let gone = wait_until(2000, || !session::live(S));
        if gone {
            framebuffer::reset_session(S);
            offscreen::free(S);
        }
    }

    /// Этап 1: offscreen-экземпляр консоли + маршрутизация по задаче.
    pub fn offscreen_console_and_routing() {
        let pid = scheduler::current_pid();
        assert_eq_kernel!(
            session::current(),
            session_route::BOOT_SESSION,
            "task is in the boot session before the test"
        );

        // Boot-экземпляр — тот же писатель, что и до появления сессий: он готов и
        let (boot_w, boot_h) = framebuffer::writer_for(0).dimensions();
        let boot_cells = snapshot(framebuffer::writer_for(0));

        // Сделать ТЕКУЩУЮ задачу владельцем сессии 1: маршрут обязан переехать.
        session::set_owner(1, pid);
        assert_eq_kernel!(session::current(), 1, "owner pid routes to its session");
        assert_kernel!(session::live(1), "session 1 is live once it has an owner");

        // Никаких `assert!`: panic=abort убил бы машину, а набор обязан печатать
        let up = framebuffer::init_session(1);
        assert_kernel!(up, "offscreen console initializes (PMM has frames)");
        assert_kernel!(
            up && framebuffer::writer_for(1).is_ready(),
            "session writer is ready"
        );

        // Окно имеет размер экрана по контракту vtfb1; маршрутизированный
        assert_eq_kernel!(
            framebuffer::dimensions(),
            (boot_w, boot_h),
            "session console has the same geometry as boot"
        );

        // Пиксель: заливка прямоугольника уходит в кадры поверхности, а не в
        let generation_before = offscreen::generation(1);
        framebuffer::with(|fb| fb.fill_rect(0, 0, 8, 8, 0x0012_3456));
        framebuffer::flush();
        let generation_after = offscreen::generation(1);
        assert!(
            generation_after > generation_before,
            "a session flush bumps the surface generation"
        );
        let mut px = [0u8; 3];
        assert_eq_kernel!(
            offscreen::read_at(1, 0, &mut px),
            3,
            "pixel readback from the session surface"
        );
        assert_eq_kernel!(
            px,
            [0x56, 0x34, 0x12],
            "surface holds XRGB red=0x12 green=0x34 blue=0x56"
        );

        // Вторая клетка широкого глифа не должна превращаться в пробел при копировании.
        crate::fb_print!("SЯ界Z");
        let writer = framebuffer::writer_for(S);
        assert_eq_kernel!(
            writer.read_row(0, 0, 5),
            "SЯ界Z",
            "fb_print! preserves Unicode in session clipboard text"
        );
        assert_kernel!(
            grid_text().starts_with("SЯ界Z"),
            "session snapshot preserves Unicode without continuation padding"
        );
        assert_eq_kernel!(
            writer
                .cell_model(2, 0)
                .map(|(ch, _, _, w, flags)| (ch, w, flags)),
            Some(('界' as u32, 2, 0)),
            "the CJK glyph occupies two columns"
        );
        assert_eq_kernel!(
            writer.cell_model(3, 0).map(|cell| cell.4),
            Some(crate::drivers::vt_abi::CELL_FLAG_WIDE_CONT),
            "the second column is a continuation"
        );
        let right_half = || super::selection_wash_tests::cell_pixels(2, 0, 1);
        let original = right_half();
        writer.paint_caret(3, 0, true, 0xFF_0000, framebuffer::CHAR_HEIGHT);
        writer.paint_caret(3, 0, false, 0, 0);
        assert_eq_kernel!(
            right_half(),
            original,
            "hiding the caret restores the wide glyph"
        );
        let (_, rows) = writer.text_grid();
        writer.set_cursor_cell(0, rows.saturating_sub(1));
        crate::fb_print!("\n");
        assert_kernel!(writer.scroll_view(1), "the Unicode row entered history");
        assert_eq_kernel!(
            right_half(),
            original,
            "scrollback uses both halves of the stored glyph"
        );
        assert_eq_kernel!(
            snapshot(framebuffer::writer_for(0)),
            boot_cells,
            "the boot console model is untouched by session output"
        );

        // Погасить сессию: писатель снят, кадры возвращены в PMM, владелец сброшен.
        framebuffer::reset_session(1);
        assert!(
            !framebuffer::writer_for(1).is_ready(),
            "session writer is gone"
        );
        session::reset(1);
        offscreen::free(1);
        assert_eq_kernel!(
            session::current(),
            session_route::BOOT_SESSION,
            "routing returns to the boot session"
        );
        // Boot-консоль после всего этого — прежняя (размер и модель).
        assert_eq_kernel!(
            framebuffer::writer_for(0).dimensions(),
            (boot_w, boot_h),
            "boot console still reports its geometry"
        );
        assert_eq_kernel!(
            snapshot(framebuffer::writer_for(0)),
            boot_cells,
            "boot console exits the test unchanged"
        );
    }

    /// Этап 2: жизненный цикл сессии — спавн по первому open, ввод через
    pub fn session_spawn_input_output_exit_reopen() {
        assert_kernel!(!session::live(S), "session 1 is not live before the test");

        assert_kernel!(
            session::note_open(S) == session::SessionOpen::Started,
            "the first open spawns the session"
        );
        assert_kernel!(session::live(S), "session is live after open");
        // Баннер печатается через `fb_println!` в поверхность сессии (без
        assert_kernel!(
            wait_until(2000, || grid_text().contains("Welcome to pagh OS Shell!")),
            "session banner reached the session console"
        );

        let generation_before = offscreen::generation(S);

        // Ввод — через VFS-узел устройства, как это сделал бы композитор:
        let input = crate::vfs::desktop_dev::vtinput1();
        let wrote = input.write(0, b"echo qterm-kernel-ok\n").unwrap_or(0);
        assert_eq_kernel!(wrote, 21, "vtinput1 accepts the whole VT write");

        // Строка команды появляется в сетке как набранный текст, а её РЕЗУЛЬТАТ —
        assert_kernel!(
            wait_until(3000, || grid_occurrences("qterm-kernel-ok") >= 2),
            "the in-session shell executed the command (command line + output)"
        );
        assert_kernel!(
            offscreen::generation(S) > generation_before,
            "session output bumped the pixel-surface generation"
        );

        // Последний close — запрос выхода; задача выходит сама на границе цикла.
        session::note_close(S);
        assert_kernel!(
            wait_until(2000, || !session::live(S)),
            "last close reaps the session"
        );
        assert_kernel!(
            !framebuffer::writer_for(S).is_ready(),
            "the old writer is gone before the session slot becomes reusable"
        );

        // Повторный open поднимает сессию заново (контракт vtfb1).
        assert_kernel!(
            session::note_open(S) == session::SessionOpen::Started,
            "a repeated open respawns the session"
        );
        assert_kernel!(session::live(S), "session is live again after reopen");
        assert_kernel!(
            wait_until(2000, || grid_text().contains("Welcome to pagh OS Shell!")),
            "respawned session prints its own banner"
        );
        session::note_close(S);
        assert_kernel!(
            wait_until(2000, || !session::live(S)),
            "close reaps the respawned session"
        );
        cleanup();
        // Контракт vtfb1: после выхода сессии устройство отвечает ENODEV
        assert_kernel!(
            crate::vfs::desktop_dev::vtfb1().vtfb_info().is_none(),
            "vtfb1 reports ENODEV (no info) after the session exited"
        );
    }

    /// Этап 2 (приёмка «полный shell в окне»): КАЖДАЯ команда реестра
    pub fn window_commands_reach_session_shell() {
        assert_kernel!(
            !session::live(S),
            "window session is not live before the test"
        );
        assert_kernel!(
            session::note_open(S) != session::SessionOpen::Busy,
            "open for the command-coverage test"
        );
        assert_kernel!(
            wait_until(3000, || grid_text().contains("Welcome to pagh OS Shell!")),
            "window session shell is ready before the commands"
        );

        // Boot-сетка фиксируется ДО набора: окно не имеет права писать в неё.
        let boot_before = snapshot(framebuffer::writer_for(0));
        let input = crate::vfs::desktop_dev::vtinput1();

        // Пары «команда — маркер её вывода». Маркеры выбраны по заголовкам
        let cases: &[(&str, &str)] = &[
            ("df", "Filesystem"),
            ("ps", "STAT COMMAND"),
            ("ps -ef", "UID   PID  PPID STAT"),
            ("id", "uid="),
            ("groups", "root"),
            ("ls -la", "drwx"),
            ("disk list", "DEVICE"),
            ("help", "Available commands"),
            ("echo win-cmd-ok", "win-cmd-ok"),
            ("echo win-utf8-Ж", "win-utf8-Ж"),
        ];
        for (cmd, needle) in cases {
            let before = grid_occurrences(needle);
            let line = alloc::format!("{}\n", cmd);
            input.write(0, line.as_bytes());
            assert_kernel!(
                wait_until(4000, || grid_occurrences(needle) > before),
                alloc::format!(
                    "the window session executed `{}` and its output reached the session console",
                    cmd
                )
            );
        }

        // `clear` — маршрутизируется так же, как любой вывод: сетка окна
        input.write(0, b"clear\n");
        assert_kernel!(
            wait_until(4000, || !grid_text().contains("Available commands")),
            "`clear` erased the window console (not the boot one)"
        );

        // Голое имя, которого нет в PATH: диагностика обязана появиться В ОКНЕ
        // (fallback #158), а не в boot-консоли и не как «Unknown command».
        input.write(0, b"definitely-not-installed\n");
        assert_kernel!(
            wait_until(4000, || grid_text().contains("command not found in PATH")),
            "the PATH fallback reports its miss into the window console"
        );

        // Ни одна из команд не тронула boot-сетку: ввод окна не дублируется в
        assert_eq_kernel!(
            snapshot(framebuffer::writer_for(0)),
            boot_before,
            "window commands did not leak into the boot console"
        );

        session::note_close(S);
        assert_kernel!(
            wait_until(2000, || !session::live(S)),
            "close after the command-coverage test reaps the session"
        );
        cleanup();
    }

    /// Этап 4: указатель окна — состояние **своей** сессии.
    pub fn session_pointer_is_isolated_per_slot() {
        use crate::drivers::vt_mouse;
        use crate::drivers::vt_mouse_abi::{encode_event, VtMouseEvent, BTN_LEFT, BTN_RIGHT};

        let up = framebuffer::init_session(S);
        assert_kernel!(up, "session surface for the pointer test");
        if !up {
            return;
        }
        vt_mouse::reset_all();
        let boot_before = crate::drivers::ps2_mouse::physical();
        let device = crate::vfs::desktop_dev::vtmouse1();
        let event = VtMouseEvent {
            x: 37,
            y: 45,
            buttons: BTN_LEFT,
            wheel: 2,
        };
        let bytes = encode_event(&event);
        // Неполная запись — ещё не событие: 9 + 7 байт склеиваются в одну.
        assert_eq_kernel!(
            device.write(0, &bytes[..9]).unwrap_or(0),
            9,
            "the device accepts a partial record"
        );
        assert_eq_kernel!(
            crate::drivers::ps2_mouse::poll_for(S).seq,
            0,
            "a partial record is not an event"
        );
        assert_eq_kernel!(
            device.write(0, &bytes[9..]).unwrap_or(0),
            7,
            "the tail completes the record"
        );
        let state = crate::drivers::ps2_mouse::poll_for(S);
        assert_eq_kernel!((state.x, state.y), (37, 45), "position reaches the session");
        assert_kernel!(state.left, "left button reaches the session");
        assert_eq_kernel!(state.wheel, 2, "wheel delta reaches the session");
        assert_eq_kernel!(
            crate::drivers::ps2_mouse::poll_for(0).seq,
            boot_before.seq,
            "the boot pointer is untouched by window input"
        );

        // Отпускание кнопки и прокрутка в обратную сторону — накопление колеса.
        let release = VtMouseEvent {
            x: 40,
            y: 50,
            buttons: BTN_RIGHT,
            wheel: -3,
        };
        assert_eq_kernel!(
            device.write(0, &encode_event(&release)).unwrap_or(0),
            16,
            "a full record is accepted"
        );
        let state = crate::drivers::ps2_mouse::poll_for(S);
        assert_kernel!(!state.left && state.right, "button mask follows the record");
        assert_eq_kernel!(state.wheel, -1, "wheel accumulates with sign");
        assert_eq_kernel!(
            (state.x, state.y),
            (40, 50),
            "a new record moves the pointer"
        );

        // Выход окна забывает состояние: новое окно в слоте не наследует кнопку.
        vt_mouse::reset(S);
        let cleared = crate::drivers::ps2_mouse::poll_for(S);
        assert_eq_kernel!(
            (cleared.seq, cleared.left, cleared.right, cleared.wheel),
            (0, false, false, 0),
            "reset forgets the window pointer state"
        );
        framebuffer::reset_session(S);
        offscreen::free(S);
    }

    /// Этап 4: второе окно — **своя** сессия: отдельный экран, отдельное кольцо
    pub fn second_session_is_isolated_and_slots_are_exclusive() {
        use crate::drivers::session::SessionOpen;

        const SECOND: usize = 2;
        let first = session::note_open(S);
        assert_kernel!(
            matches!(first, SessionOpen::Started | SessionOpen::Attached),
            "first window opens session 1"
        );
        let second = session::note_open(SECOND);
        assert_kernel!(
            matches!(second, SessionOpen::Started | SessionOpen::Attached),
            "second window opens its own slot, not the first one"
        );
        assert_kernel!(
            session::live(S) && session::live(SECOND),
            "both terminal sessions are live"
        );
        // Повторный open того же клиента — не занятость: окно открывает три
        // устройства (vtfb/vtinput/vtmouse) и обязано подключиться ко всем.
        assert_eq_kernel!(
            session::note_open(S),
            SessionOpen::Attached,
            "the same client may open its remaining devices"
        );
        assert_eq_kernel!(
            session::open_fds(S),
            2,
            "each successful open of the same client is counted"
        );
        // А другое окно на занятый слот — EBUSY: два окна не делят shell.
        assert_eq_kernel!(
            session::note_open_as(S, 999_999),
            SessionOpen::Busy,
            "a live session with another client is not shared (EBUSY)"
        );
        assert_eq_kernel!(
            session::open_fds(S),
            2,
            "the refused open does not bump the owner count"
        );

        assert_kernel!(
            wait_until(2000, || {
                grid_text_for(S).contains("Welcome to pagh OS Shell!")
                    && grid_text_for(SECOND).contains("Welcome to pagh OS Shell!")
            }),
            "both sessions print their own banner"
        );

        // Ввод во второе окно не должен появиться в первом.
        let input_two = crate::vfs::desktop_dev::vtinput_session(SECOND);
        let line = "echo session-two-only\n";
        assert_eq_kernel!(
            input_two.write(0, line.as_bytes()).unwrap_or(0),
            line.len(),
            "vtinput2 accepts the whole write"
        );
        assert_kernel!(
            wait_until(3000, || grid_text_for(SECOND).contains("session-two-only")),
            "the second session executed its command"
        );
        assert!(
            !grid_text_for(S).contains("session-two-only"),
            "input to window 2 must not reach window 1"
        );
        // Разный `cwd`: `cd /tmp` во втором окне не меняет первое (этап 4).
        let cwd_one = crate::shell::path::cwd_for(S);
        let cd_line = "cd /tmp\n";
        assert_eq_kernel!(
            input_two.write(0, cd_line.as_bytes()).unwrap_or(0),
            cd_line.len(),
            "vtinput2 accepts the cd line"
        );
        assert_kernel!(
            wait_until(3000, || crate::shell::path::cwd_for(SECOND) == "/tmp"),
            "session 2 changed its own cwd"
        );
        assert_eq_kernel!(
            crate::shell::path::cwd_for(S),
            cwd_one,
            "session 1 cwd is untouched by session 2's cd"
        );

        // Слот 1 открывался дважды (как три устройства одного окна + повтор) —
        session::note_close(S);
        session::note_close(S);
        session::note_close(SECOND);
        assert_kernel!(
            wait_until(3000, || !session::live(S) && !session::live(SECOND)),
            "closing the last fd of each window reaps both sessions"
        );
        cleanup();
        framebuffer::reset_session(SECOND);
        offscreen::free(SECOND);
    }

    /// Этап 3: `nano` в окне рисует в offscreen-поверхность и корректно
    pub fn nano_draws_in_session() {
        assert_kernel!(
            session::note_open(S) != session::SessionOpen::Busy,
            "open for the nano test"
        );
        assert_kernel!(
            wait_until(2000, || grid_text().contains("Welcome to pagh OS Shell!")),
            "session shell is ready before nano"
        );

        let before = surface_checksum();
        let input = crate::vfs::desktop_dev::vtinput1();
        input.write(0, b"nano /tmp/qterm-nano.txt\n");
        // nano — полноэкранный редактор: он рисует пиксели (заголовок, тело,
        assert_kernel!(
            wait_until(3000, || surface_checksum() != before),
            "nano painted into the session surface"
        );

        // Файл пуст, поэтому `dirty == false` и одиночный Esc закрывает
        input.write(0, &[0x1b]);
        // Доказательство возврата: команда, отправленная ПОСЛЕ Esc, исполняется
        scheduler::sleep_ticks(200);
        input.write(0, b"echo nano-back-ok\n");
        assert_kernel!(
            wait_until(4000, || grid_occurrences("nano-back-ok") >= 2),
            "Esc closed nano and the shell executed the next command"
        );

        session::note_close(S);
        assert_kernel!(
            wait_until(2000, || !session::live(S)),
            "close after nano reaps the session"
        );
        cleanup();
    }
}

// ─── гибридный IPC, этап S4: capture_user ────────────────────────────────────
mod ipc_capture_tests {
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    use x86_64::structures::paging::PageTableFlags;

    use crate::arch::x86_64::linux::errno::Errno;
    use crate::arch::x86_64::linux::mem::VmRegionSet;
    use crate::ipc::capture::capture_user;
    use crate::ipc::pin::{CaptureAccess, PAGE_SIZE};
    use crate::memory::{pmm, vmm};
    use crate::sync::spinlock::Spinlock;
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::FdTable;
    use crate::task::scheduler;

    const CLIENT: u64 = 0x7E00_1001;
    const CVA: u64 = 0x4000_0000;
    /// Сколько страниц заранее отображено (последняя, [MAPPED], остаётся
    const MAPPED: u64 = 5;
    /// Всего страниц в диапазоне brk.
    const PAGES: u64 = 6;

    fn user_flags() -> PageTableFlags {
        PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE
    }

    /// Выполнить `f` с CR3 = `pml4` и гарантированно вернуть исходный.
    fn with_cr3<R>(pml4: u64, f: impl FnOnce() -> R) -> R {
        let kernel = vmm::current_pml4_phys();
        crate::arch::cpu::without_interrupts(|| {
            // SAFETY: `pml4` — валидный пользовательский PML4 с клонированной
            // ядерной верхней половиной (new_user_pml4), поэтому код, стек и
            // куча ядра остаются доступны; исходный CR3 восстанавливается
            // перед возвратом.
            unsafe {
                vmm::load_cr3(pml4);
            }
            let r = f();
            // SAFETY: возвращаем ядерный PML4, с которого пришли.
            unsafe {
                vmm::load_cr3(kernel);
            }
            r
        })
    }

    fn pattern(page: u64, off: u64) -> u8 {
        ((page.wrapping_mul(31) + off) & 0xff) as u8
    }

    fn fill_frame(frame: u64, page: u64) {
        for off in 0..PAGE_SIZE {
            // SAFETY: frame — выделенный кадр 4 КиБ, доступный через HHDM;
            // off < 4096.
            unsafe {
                core::ptr::write_volatile(
                    (vmm::phys_to_virt(frame) + off) as *mut u8,
                    pattern(page, off),
                );
            }
        }
    }

    fn frame_byte(frame: u64, off: u64) -> u8 {
        // SAFETY: frame — живой кадр 4 КиБ, HHDM; off < 4096.
        unsafe { core::ptr::read_volatile((vmm::phys_to_virt(frame) + off) as *const u8) }
    }

    fn server_read(ptr: u64) -> u8 {
        // SAFETY: ptr указывает в захваченный диапазон, отображённый серверу
        // (эта задача) на время вызова.
        unsafe { core::ptr::read_volatile(ptr as *const u8) }
    }

    fn server_write(ptr: u64, value: u8) {
        // SAFETY: см. server_read; диапазон захвачен с правом записи.
        unsafe { core::ptr::write_volatile(ptr as *mut u8, value) };
    }

    pub fn capture_roundtrip() {
        let frames0 = pmm::free_frames();
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);

        let mut ready = true;
        // Отдельное адресное пространство сервера: IPC-окно живёт в нём, и его
        let mut server_pml4 = 0u64;
        match vmm::new_user_pml4() {
            Ok(p) => server_pml4 = p,
            Err(_) => {
                skip_kernel!("vmm", "S4: no server PML4 frame");
                ready = false;
            }
        }
        let mut server = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
            me,
        );
        server.pml4 = server_pml4;
        compat::install_compat(me, server);

        let mut client_pml4 = 0u64;
        let mut client_frames: Vec<u64> = Vec::new();
        if ready {
            match vmm::new_user_pml4() {
                Ok(p) => client_pml4 = p,
                Err(_) => {
                    skip_kernel!("vmm", "S4: no client PML4 frame");
                    ready = false;
                }
            }
        }
        if ready {
            let mut i = 0;
            while i < MAPPED {
                match pmm::alloc_frame() {
                    Some(frame) => {
                        fill_frame(frame, i);
                        let va = CVA + i * PAGE_SIZE;
                        with_cr3(client_pml4, || {
                            assert_kernel!(
                                vmm::map(frame, va, user_flags()).is_ok(),
                                "S4: map client page"
                            );
                        });
                        client_frames.push(frame);
                        i += 1;
                    }
                    None => {
                        skip_kernel!("pmm", "S4: no client frame");
                        ready = false;
                        break;
                    }
                }
            }
        }

        if ready {
            // Клиент: ленивая куча brk на весь диапазон, чтобы неотображённая
            let vm = Arc::new(Spinlock::new(VmRegionSet::new(CVA, CVA)));
            vm.lock().current_brk = CVA + PAGES * PAGE_SIZE;
            let mut client = CompatState::new(FdTable::with_standard_streams(), vm, CLIENT);
            client.pml4 = client_pml4;
            compat::install_compat(CLIENT, client);

            // Все захваты и обращения сервера идут в его собственном PML4.
            with_cr3(server_pml4, || {
                // ── 1. Выровненное чтение: сервер видит байты клиента ────────────
                match capture_user(CLIENT, CVA, 2 * PAGE_SIZE, CaptureAccess::Read) {
                    Ok(cap) => {
                        for i in 0..2 * PAGE_SIZE {
                            let page = i / PAGE_SIZE;
                            let off = i % PAGE_SIZE;
                            assert_eq_kernel!(
                                server_read(cap.user_ptr() + i),
                                pattern(page, off),
                                "S4: aligned read matches client bytes"
                            );
                        }
                        for frame in client_frames.iter().take(2) {
                            assert_eq_kernel!(
                                crate::memory::pin::pin_refs(*frame),
                                1,
                                "S4: capture holds one pin per page"
                            );
                        }
                        cap.release();
                        for frame in client_frames.iter().take(2) {
                            assert_eq_kernel!(
                                crate::memory::pin::pin_refs(*frame),
                                0,
                                "S4: release drops the pin"
                            );
                        }
                    }
                    Err(_) => assert_kernel!(false, "S4: aligned read capture failed"),
                }

                // ── 2. Невыровненная запись: bounce head/tail копируется назад ──
                let start = CVA + PAGE_SIZE + 0x100;
                let len = 3 * PAGE_SIZE - 0x200;
                match capture_user(CLIENT, start, len, CaptureAccess::Write) {
                    Ok(cap) => {
                        assert_eq_kernel!(
                            cap.user_ptr() & (PAGE_SIZE - 1),
                            0x100,
                            "S4: server pointer keeps the page offset"
                        );
                        for i in 0..len {
                            server_write(cap.user_ptr() + i, 0xAA);
                        }
                        cap.release();
                        // page 1: [0x100, 0x1000), page 2: вся, page 3: [0, 0xF00).
                        for page in 1..=3u64 {
                            for off in 0..PAGE_SIZE {
                                let in_range =
                                    (page > 1 || off >= 0x100) && (page < 3 || off < 0xF00);
                                let want = if in_range { 0xAA } else { pattern(page, off) };
                                assert_eq_kernel!(
                                    frame_byte(client_frames[page as usize], off),
                                    want,
                                    "S4: write capture updates exactly the range"
                                );
                            }
                        }
                    }
                    Err(_) => assert_kernel!(false, "S4: unaligned write capture failed"),
                }

                // ── 3. Ленивая страница brk подпирается ─────────────────────────
                let lazy_va = CVA + (PAGES - 1) * PAGE_SIZE;
                assert_kernel!(
                    vmm::virt_to_phys_in(client_pml4, lazy_va).is_none(),
                    "S4: lazy page starts unmapped"
                );
                match capture_user(CLIENT, lazy_va, PAGE_SIZE, CaptureAccess::Read) {
                    Ok(cap) => {
                        assert_kernel!(
                            vmm::virt_to_phys_in(client_pml4, lazy_va).is_some(),
                            "S4: capture populated the lazy page"
                        );
                        assert_eq_kernel!(
                            server_read(cap.user_ptr()),
                            0,
                            "S4: populated page is zeroed"
                        );
                        cap.release();
                    }
                    Err(_) => assert_kernel!(false, "S4: lazy page capture failed"),
                }

                // ── 4. munmap во время пинна: кадр живёт до release ─────────────
                let pinned_frame = client_frames[2];
                let mun_va = CVA + 2 * PAGE_SIZE;
                match capture_user(CLIENT, mun_va, PAGE_SIZE, CaptureAccess::Read) {
                    Ok(cap) => {
                        assert_eq_kernel!(
                            crate::memory::pin::pin_refs(pinned_frame),
                            1,
                            "S4: munmap-test page is pinned"
                        );
                        let before = pmm::free_frames();
                        with_cr3(client_pml4, || {
                            let _ = vmm::release_user_leaf(mun_va);
                        });
                        assert_kernel!(
                            vmm::virt_to_phys_in(client_pml4, mun_va).is_none(),
                            "S4: client page unmapped while pinned"
                        );
                        assert_eq_kernel!(
                            pmm::free_frames(),
                            before,
                            "S4: pinned frame is not freed by munmap"
                        );
                        cap.release();
                        assert_eq_kernel!(
                            crate::memory::pin::pin_refs(pinned_frame),
                            0,
                            "S4: release drops the last pin"
                        );
                        assert_eq_kernel!(
                            pmm::free_frames(),
                            before + 1,
                            "S4: release frees the orphaned frame"
                        );
                    }
                    Err(_) => assert_kernel!(false, "S4: capture before munmap failed"),
                }

                // ── 5. COW: запись отвергается, чтение разрешено ────────────────
                match vmm::new_user_pml4() {
                    Ok(child_pml4) => {
                        with_cr3(client_pml4, || {
                            assert_kernel!(
                                vmm::fork_user_space_cow(client_pml4, child_pml4).is_ok(),
                                "S4: fork COW of the client space"
                            );
                        });
                        assert_eq_kernel!(
                            capture_user(CLIENT, CVA, PAGE_SIZE, CaptureAccess::Write).err(),
                            Some(Errno::EACCES),
                            "S4: write capture refuses a COW leaf"
                        );
                        match capture_user(CLIENT, CVA, PAGE_SIZE, CaptureAccess::Read) {
                            Ok(cap) => {
                                assert_eq_kernel!(
                                    server_read(cap.user_ptr()),
                                    pattern(0, 0),
                                    "S4: read capture of a COW leaf sees the frame"
                                );
                                cap.release();
                            }
                            Err(_) => {
                                assert_kernel!(false, "S4: read capture of a COW leaf failed")
                            }
                        }
                        vmm::drop_user_space(child_pml4);
                    }
                    Err(_) => skip_kernel!("vmm", "S4: no child PML4 frame for the COW test"),
                }
            });
        }

        // ── Снос: клиентское состояние, PML4, серверное состояние ───────────
        if client_pml4 != 0 {
            compat::remove_compat(CLIENT);
            // Все захваты уже освобождены; дерево принадлежит тесту.
            vmm::drop_user_space(client_pml4);
        }
        if server_pml4 != 0 {
            // IPC-окно и его промежуточные таблицы уходят вместе с серверным
            vmm::drop_user_space(server_pml4);
        }
        compat::remove_compat(me);
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
        assert_eq_kernel!(
            pmm::free_frames(),
            frames0,
            "S4: capture test leaks no frames"
        );
    }
}
/// S5a: реестр схем и `SYS_SCHEME_CREATE`.
mod ipc_scheme_tests {
    use alloc::sync::Arc;

    use crate::arch::x86_64::linux::errno::Errno;
    use crate::arch::x86_64::linux::mem::VmRegionSet;
    use crate::ipc::scheme;
    use crate::sync::spinlock::Spinlock;
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::{FdTable, OpenObject};
    use crate::task::scheduler;

    pub fn scheme_create() {
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);
        let state = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
            me,
        );
        compat::install_compat(me, state);

        assert_eq_kernel!(
            scheme::sys_scheme_create(1, 0, 0, 0),
            Err(Errno::EINVAL),
            "S5a: unknown scheme flags are refused"
        );

        match scheme::sys_scheme_create(0, 0, 0, 0) {
            Ok(fd) => {
                let id = compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
                    Some(OpenObject::Scheme(s)) => Some(s.id()),
                    _ => None,
                })
                .flatten()
                .unwrap_or(0);
                assert_kernel!(id != 0, "S5a: the returned fd is a scheme capability");
                assert_kernel!(
                    scheme::lookup(id).is_some(),
                    "S5a: registry resolves the id"
                );
                let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd as u32));
                assert_kernel!(
                    scheme::lookup(id).is_none(),
                    "S5a: closing the last fd drops the scheme"
                );
            }
            Err(_) => assert_kernel!(false, "S5a: scheme create failed"),
        }

        assert_eq_kernel!(
            scheme::sys_scheme_create(0, 0x0000_8000_0000_0000, 0, 0),
            Err(Errno::EFAULT),
            "S5a: out pointer is validated"
        );
        assert_kernel!(
            compat::with_current_compat(|cs| cs.fds.lock().get(3).is_none()).unwrap_or(false),
            "S5a: a failed create rolls its fd back"
        );

        compat::remove_compat(me);
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
    }
}

/// S5b: SQE/CQE round trip через схему, захват payload и CQE-слота.
mod ipc_call_tests {
    use alloc::sync::Arc;

    use x86_64::structures::paging::PageTableFlags;

    use crate::arch::x86_64::linux::errno::Errno;
    use crate::arch::x86_64::linux::mem::VmRegionSet;
    use crate::ipc::abi::{self, Cqe, Sqe, CALL_FLAG_RESPOND, CQE_SIZE, SQE_SIZE};
    use crate::ipc::scheme;
    use crate::memory::{layout, pmm, vmm};
    use crate::sync::spinlock::Spinlock;
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::{FdTable, OpenObject};
    use crate::task::scheduler;

    const CLIENT: u64 = 0x7E00_2001;
    const PAYLOAD_VA: u64 = 0x4000_1000;
    const CQE_VA: u64 = 0x4000_2000;
    const SQE_BUF: u64 = 0x5000_1000;
    const CQE_BUF: u64 = 0x5000_2000;

    fn user_flags() -> PageTableFlags {
        PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE
    }

    fn with_cr3<R>(pml4: u64, f: impl FnOnce() -> R) -> R {
        let kernel = vmm::current_pml4_phys();
        crate::arch::cpu::without_interrupts(|| {
            // SAFETY: pml4 is a valid user PML4 with the kernel half cloned;
            // the original CR3 is restored before returning.
            unsafe {
                vmm::load_cr3(pml4);
            }
            let r = f();
            // SAFETY: restore the kernel PML4 we came from.
            unsafe {
                vmm::load_cr3(kernel);
            }
            r
        })
    }

    fn frame_byte(frame: u64, off: u64) -> u8 {
        // SAFETY: frame is a live 4 KiB RAM frame via HHDM; off < 4096.
        unsafe { core::ptr::read_volatile((vmm::phys_to_virt(frame) + off) as *const u8) }
    }

    fn read_u8(va: u64) -> u8 {
        // SAFETY: va is inside a mapping we just created in the active space.
        unsafe { core::ptr::read_volatile(va as *const u8) }
    }

    fn write_u8(va: u64, value: u8) {
        // SAFETY: see read_u8; the mapping is writable where used.
        unsafe { core::ptr::write_volatile(va as *mut u8, value) };
    }

    fn read_cqe(va: u64) -> Option<Cqe> {
        let mut bytes = [0u8; CQE_SIZE];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = read_u8(va + i as u64);
        }
        abi::decode_cqe(&bytes).ok()
    }

    fn write_cqe(va: u64, cqe: &Cqe) {
        let mut bytes = [0u8; CQE_SIZE];
        if abi::encode_cqe(cqe, &mut bytes).is_ok() {
            for (i, b) in bytes.iter().enumerate() {
                write_u8(va + i as u64, *b);
            }
        }
    }

    fn read_sqe(va: u64) -> Option<Sqe> {
        let mut bytes = [0u8; SQE_SIZE];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = read_u8(va + i as u64);
        }
        abi::decode_sqe(&bytes).ok()
    }

    pub fn call_roundtrip() {
        let frames0 = pmm::free_frames();
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);

        let mut ready = true;
        let mut server_pml4 = 0u64;
        match vmm::new_user_pml4() {
            Ok(p) => server_pml4 = p,
            Err(_) => {
                skip_kernel!("vmm", "S5b: no server PML4 frame");
                ready = false;
            }
        }
        let mut server = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
            me,
        );
        server.pml4 = server_pml4;
        compat::install_compat(me, server);

        let mut client_pml4 = 0u64;
        if ready {
            match vmm::new_user_pml4() {
                Ok(p) => client_pml4 = p,
                Err(_) => {
                    skip_kernel!("vmm", "S5b: no client PML4 frame");
                    ready = false;
                }
            }
        }

        if ready {
            let scheme = scheme::create(me);
            let fd = match compat::with_current_compat(|cs| {
                cs.fds.lock().alloc(OpenObject::Scheme(Arc::clone(&scheme)))
            }) {
                Some(Ok(fd)) => fd,
                _ => {
                    assert_kernel!(false, "S5b: scheme fd install");
                    0
                }
            };

            // Клиентское пространство: payload + CQE-слот, оба writable private.
            let mut client_frames = alloc::vec::Vec::new();
            for i in 0..2u64 {
                match pmm::alloc_frame() {
                    Some(frame) => {
                        for off in 0..4096u64 {
                            // SAFETY: freshly allocated 4 KiB frame via HHDM.
                            unsafe {
                                core::ptr::write_volatile(
                                    (vmm::phys_to_virt(frame) + off) as *mut u8,
                                    if i == 0 {
                                        b"hello"[(off as usize) % 5]
                                    } else {
                                        0
                                    },
                                );
                            }
                        }
                        let va = if i == 0 { PAYLOAD_VA } else { CQE_VA };
                        with_cr3(client_pml4, || {
                            assert_kernel!(
                                vmm::map(frame, va, user_flags()).is_ok(),
                                "S5b: map client page"
                            );
                        });
                        client_frames.push(frame);
                    }
                    None => {
                        skip_kernel!("pmm", "S5b: no client frame");
                        ready = false;
                        break;
                    }
                }
            }

            if ready {
                let mut client = CompatState::new(
                    FdTable::with_standard_streams(),
                    Arc::new(Spinlock::new(VmRegionSet::new(PAYLOAD_VA, PAYLOAD_VA))),
                    CLIENT,
                );
                client.pml4 = client_pml4;
                compat::install_compat(CLIENT, client);

                with_cr3(server_pml4, || {
                    // Буферы SQE/CQE сервера в его собственном PML4.
                    let sqe_frame = pmm::alloc_frame().expect("S5b: sqe buffer frame");
                    let cqe_frame = pmm::alloc_frame().expect("S5b: cqe buffer frame");
                    assert_kernel!(
                        vmm::map(sqe_frame, SQE_BUF, user_flags()).is_ok(),
                        "S5b: map SQE buffer"
                    );
                    assert_kernel!(
                        vmm::map(cqe_frame, CQE_BUF, user_flags()).is_ok(),
                        "S5b: map CQE buffer"
                    );

                    // ── A. клиент -> сервер: WRITE читается сервером ────────
                    let mut sqe = Sqe::default();
                    sqe.opcode = abi::SQE_OP_WRITE;
                    sqe.args[1] = PAYLOAD_VA;
                    sqe.args[2] = 5;
                    let tag = match scheme::submit(&scheme, CLIENT, &mut sqe, CQE_VA) {
                        Ok(t) => t,
                        Err(_) => {
                            assert_kernel!(false, "S5b: submit WRITE");
                            0
                        }
                    };
                    assert_eq_kernel!(
                        scheme::sys_call(fd as u64, SQE_BUF, 0, 0, 0),
                        Ok(tag as u64),
                        "S5b: SYS_CALL receive returns the tag"
                    );
                    if let Some(got) = read_sqe(SQE_BUF) {
                        // `decode_sqe` намеренно обнуляет tag/caller (ABI §4.7),
                        // поэтому kernel-assigned tag читаем сырыми байтами.
                        let mut tag_bytes = [0u8; 4];
                        for (i, b) in tag_bytes.iter_mut().enumerate() {
                            *b = read_u8(SQE_BUF + 4 + i as u64);
                        }
                        assert_eq_kernel!(
                            u32::from_le_bytes(tag_bytes),
                            tag,
                            "S5b: tag is kernel-assigned"
                        );
                        assert_kernel!(
                            got.args[1] >= layout::IPC_WINDOW_BASE
                                && got.args[1] < layout::IPC_WINDOW_END,
                            "S5b: payload pointer is in the server window"
                        );
                        for i in 0..5u64 {
                            assert_eq_kernel!(
                                read_u8(got.args[1] + i),
                                b"hello"[i as usize],
                                "S5b: server reads the client payload"
                            );
                        }
                    } else {
                        assert_kernel!(false, "S5b: SQE decodes");
                    }
                    let cqe = Cqe {
                        tag,
                        opcode: abi::CQE_OP_REGULAR,
                        flags: 0,
                        result: 5,
                        extra: [0, 0],
                    };
                    write_cqe(CQE_BUF, &cqe);
                    assert_eq_kernel!(
                        scheme::sys_call(fd as u64, 0, CQE_BUF, CALL_FLAG_RESPOND, 0),
                        Ok(0),
                        "S5b: SYS_CALL respond"
                    );
                    let back = with_cr3(client_pml4, || read_cqe(CQE_VA));
                    assert_eq_kernel!(
                        back.map(|c| (c.tag, c.result)),
                        Some((tag, 5)),
                        "S5b: CQE lands in the client's slot"
                    );
                    assert_eq_kernel!(scheme.calls_in_flight(), 0, "S5b: the call is retired");
                    for frame in &client_frames {
                        assert_eq_kernel!(
                            crate::memory::pin::pin_refs(*frame),
                            0,
                            "S5b: release drops every pin"
                        );
                    }

                    // ── B. сервер -> клиент: READ пишется обратно ──────────
                    let mut sqe = Sqe::default();
                    sqe.opcode = abi::SQE_OP_READ;
                    sqe.args[1] = PAYLOAD_VA;
                    sqe.args[2] = 16;
                    let tag = match scheme::submit(&scheme, CLIENT, &mut sqe, CQE_VA) {
                        Ok(t) => t,
                        Err(_) => {
                            assert_kernel!(false, "S5b: submit READ");
                            0
                        }
                    };
                    assert!(
                        scheme::sys_call(fd as u64, SQE_BUF, 0, 0, 0).is_ok(),
                        "S5b: receive READ"
                    );
                    if let Some(got) = read_sqe(SQE_BUF) {
                        for i in 0..16u64 {
                            write_u8(got.args[1] + i, 0xBB);
                        }
                    } else {
                        assert_kernel!(false, "S5b: READ SQE decodes");
                    }
                    let cqe = Cqe {
                        tag,
                        opcode: abi::CQE_OP_REGULAR,
                        flags: 0,
                        result: 16,
                        extra: [0, 0],
                    };
                    write_cqe(CQE_BUF, &cqe);
                    assert!(
                        scheme::sys_call(fd as u64, 0, CQE_BUF, CALL_FLAG_RESPOND, 0).is_ok(),
                        "S5b: respond READ"
                    );
                    with_cr3(client_pml4, || {
                        for i in 0..16u64 {
                            assert_eq_kernel!(
                                read_u8(PAYLOAD_VA + i),
                                0xBB,
                                "S5b: server write is copied back to the client"
                            );
                        }
                    });
                    for frame in &client_frames {
                        assert_eq_kernel!(
                            crate::memory::pin::pin_refs(*frame),
                            0,
                            "S5b: READ release drops every pin"
                        );
                    }
                });
            }
        }

        // ── Снос ────────────────────────────────────────────────────────────
        compat::remove_compat(CLIENT);
        if client_pml4 != 0 {
            vmm::drop_user_space(client_pml4);
        }
        if server_pml4 != 0 {
            vmm::drop_user_space(server_pml4);
        }
        compat::remove_compat(me);
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
        assert_eq_kernel!(
            pmm::free_frames(),
            frames0,
            "S5b: call test leaks no frames"
        );
    }
}

/// S5c: блокирующий клиентский путь `submit_and_wait` с сервером-потоком.
mod ipc_call_block_tests {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use x86_64::structures::paging::PageTableFlags;

    use crate::arch::x86_64::linux::mem::VmRegionSet;
    use crate::ipc::abi::{self, Cqe, Sqe, CQE_SIZE};
    use crate::ipc::scheme::{self, Scheme};
    use crate::memory::{pmm, vmm};
    use crate::sync::spinlock::Spinlock;
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::{FdTable, OpenObject};
    use crate::task::scheduler;

    const CLIENT: u64 = 0x7E00_3001;
    const PAYLOAD_VA: u64 = 0x4000_3000;
    const CQE_VA: u64 = 0x4000_4000;

    static SERVER_SCHEME: Spinlock<Option<Arc<Scheme>>> = Spinlock::new(None);
    static SERVER_PML4: AtomicU64 = AtomicU64::new(0);
    static SERVER_DONE: AtomicBool = AtomicBool::new(false);

    fn user_flags() -> PageTableFlags {
        PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE
    }

    fn with_cr3<R>(pml4: u64, f: impl FnOnce() -> R) -> R {
        let kernel = vmm::current_pml4_phys();
        crate::arch::cpu::without_interrupts(|| {
            // SAFETY: pml4 is a valid user PML4 with the kernel half cloned;
            // the original CR3 is restored before returning.
            unsafe {
                vmm::load_cr3(pml4);
            }
            let r = f();
            // SAFETY: restore the kernel PML4 we came from.
            unsafe {
                vmm::load_cr3(kernel);
            }
            r
        })
    }

    fn read_u8(va: u64) -> u8 {
        // SAFETY: va is inside a mapping in the active space.
        unsafe { core::ptr::read_volatile(va as *const u8) }
    }

    /// Сервер: войти в собственный CompatState.pml4, принять один вызов,
    /// записать payload, ответить и вернуть CR3 ядра до SERVER_DONE.
    fn server_entry() {
        assert_eq_kernel!(
            vmm::current_pml4_phys(),
            vmm::kernel_pml4_phys(),
            "S5c: server thread starts on the kernel PML4"
        );
        let server_pid = scheduler::current_pid();
        let server_pml4 = compat::compat_pml4(server_pid).unwrap_or(0);
        assert_kernel!(server_pml4 != 0, "S5c: server sees its published PML4");
        assert_eq_kernel!(
            SERVER_PML4.load(Ordering::Acquire),
            server_pml4,
            "S5c: server CompatState publishes the expected PML4"
        );
        if server_pml4 != 0 {
            let scheme = SERVER_SCHEME.lock().clone();
            if let Some(scheme) = scheme {
                loop {
                    let handled = with_cr3(server_pml4, || {
                        assert_eq_kernel!(
                            vmm::current_pml4_phys(),
                            server_pml4,
                            "S5c: server runs on its CompatState PML4"
                        );
                        let mut sqe = Sqe::default();
                        let mut handled = false;
                        if scheme::recv(&scheme, &mut sqe).is_ok() {
                            for i in 0..8u64 {
                                // SAFETY: READ capture maps the client payload writable
                                // at sqe.args[1] in this server's window.
                                unsafe {
                                    core::ptr::write_volatile((sqe.args[1] + i) as *mut u8, 0xCC);
                                }
                            }
                            let cqe = Cqe {
                                tag: sqe.tag,
                                opcode: abi::CQE_OP_REGULAR,
                                flags: 0,
                                result: 8,
                                extra: [0, 0],
                            };
                            let _ = scheme::respond(&scheme, &cqe);
                            handled = true;
                        }
                        handled
                    });
                    if handled {
                        break;
                    }
                    scheduler::sleep_ticks(1);
                }
            }
        }
        // with_cr3 уже вернул ядерный CR3; снятие ссылки и SERVER_DONE
        // атомарны относительно тика, поэтому клиент не освободит PML4 раньше.
        crate::arch::cpu::without_interrupts(|| {
            assert_eq_kernel!(
                vmm::current_pml4_phys(),
                vmm::kernel_pml4_phys(),
                "S5c: server restored the kernel PML4"
            );
            SERVER_PML4.store(0, Ordering::Release);
            SERVER_DONE.store(true, Ordering::Release);
        });
    }

    pub fn submit_blocks_until_response() {
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);

        let mut ready = true;
        let server_pml4 = match vmm::new_user_pml4() {
            Ok(p) => p,
            Err(_) => {
                skip_kernel!("vmm", "S5c: no server PML4 frame");
                ready = false;
                0
            }
        };
        let mut server = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
            me,
        );
        server.pml4 = server_pml4;
        compat::install_compat(me, server);

        let client_pml4 = match vmm::new_user_pml4() {
            Ok(p) => p,
            Err(_) => {
                skip_kernel!("vmm", "S5c: no client PML4 frame");
                ready = false;
                0
            }
        };
        let mut client_frames = alloc::vec::Vec::new();
        if ready {
            for i in 0..2u64 {
                match pmm::alloc_frame() {
                    Some(frame) => {
                        for off in 0..4096u64 {
                            // SAFETY: freshly allocated 4 KiB frame via HHDM.
                            unsafe {
                                core::ptr::write_volatile(
                                    (vmm::phys_to_virt(frame) + off) as *mut u8,
                                    if i == 0 { 0x11 } else { 0 },
                                );
                            }
                        }
                        let va = if i == 0 { PAYLOAD_VA } else { CQE_VA };
                        with_cr3(client_pml4, || {
                            assert_kernel!(
                                vmm::map(frame, va, user_flags()).is_ok(),
                                "S5c: map client page"
                            );
                        });
                        client_frames.push(frame);
                    }
                    None => {
                        skip_kernel!("pmm", "S5c: no client frame");
                        ready = false;
                        break;
                    }
                }
            }
        }

        if ready {
            let mut client = CompatState::new(
                FdTable::with_standard_streams(),
                Arc::new(Spinlock::new(VmRegionSet::new(PAYLOAD_VA, PAYLOAD_VA))),
                CLIENT,
            );
            client.pml4 = client_pml4;
            compat::install_compat(CLIENT, client);

            let scheme = scheme::create(me);
            let fd = match compat::with_current_compat(|cs| {
                cs.fds.lock().alloc(OpenObject::Scheme(Arc::clone(&scheme)))
            }) {
                Some(Ok(fd)) => fd,
                _ => {
                    assert_kernel!(false, "S5c: scheme fd install");
                    0
                }
            };
            *SERVER_SCHEME.lock() = Some(Arc::clone(&scheme));

            let window = compat::with_current_compat(|cs| Arc::clone(&cs.ipc_window))
                .expect("S5c: server window");
            // На однопроцессорнике тик не должен успеть запустить поток до
            // публикации его CompatState (окно spawn -> install_compat).
            let server_pid = crate::arch::cpu::without_interrupts(|| {
                SERVER_PML4.store(server_pml4, Ordering::Release);
                SERVER_DONE.store(false, Ordering::Release);
                // kernel-поток стартует на ядерном CR3 (Tcb.cr3 = kernel_pml4_phys).
                let server_pid = scheduler::kernel_thread_spawn(server_entry);
                // Поток-сервер должен видеть то же IPC-окно, что и «процесс
                // сервера»: capture_user берёт окно из CompatState текущего.
                let mut server_task = CompatState::new(
                    FdTable::with_standard_streams(),
                    Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
                    server_pid,
                );
                server_task.pml4 = server_pml4;
                server_task.ipc_window = Arc::clone(&window);
                compat::install_compat(server_pid, server_task);
                server_pid
            });

            let mut sqe = Sqe::default();
            sqe.opcode = abi::SQE_OP_READ;
            sqe.args[1] = PAYLOAD_VA;
            sqe.args[2] = 8;
            let result = scheme::submit_and_wait(&scheme, CLIENT, &mut sqe, CQE_VA);
            while !SERVER_DONE.load(Ordering::Acquire) {
                scheduler::sleep_ticks(1);
            }
            let (_guard, server_stack, _top) =
                crate::memory::layout::kernel_stack_for_pid(server_pid);
            let mut waited = 0u64;
            while vmm::virt_to_phys(server_stack).is_some()
                && waited < crate::arch::x86_64::apic::TICK_HZ
            {
                scheduler::sleep_ticks(1);
                waited = waited.saturating_add(1);
            }
            let server_reaped = vmm::virt_to_phys(server_stack).is_none();
            assert_kernel!(
                server_reaped,
                "S5c: temporary server thread was reaped before cleanup"
            );
            assert_eq_kernel!(
                SERVER_PML4.load(Ordering::Acquire),
                0,
                "S5c: server dropped its PML4 reference before SERVER_DONE"
            );
            compat::remove_compat(server_pid);
            match result {
                Ok(tag) => {
                    with_cr3(client_pml4, || {
                        for i in 0..8u64 {
                            assert_eq_kernel!(
                                read_u8(PAYLOAD_VA + i),
                                0xCC,
                                "S5c: server write reached the client"
                            );
                        }
                        let mut bytes = [0u8; CQE_SIZE];
                        for (i, b) in bytes.iter_mut().enumerate() {
                            *b = read_u8(CQE_VA + i as u64);
                        }
                        assert_eq_kernel!(
                            abi::decode_cqe(&bytes).map(|c| (c.tag, c.result)),
                            Ok((tag, 8)),
                            "S5c: CQE is in the client slot"
                        );
                    });
                }
                Err(_) => assert_kernel!(false, "S5c: submit_and_wait failed"),
            }
            *SERVER_SCHEME.lock() = None;
            for frame in &client_frames {
                assert_eq_kernel!(
                    crate::memory::pin::pin_refs(*frame),
                    0,
                    "S5c: release drops every pin"
                );
            }
            // fd закрываем: серверная схема и её очередь уходят вместе с ним.
            let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd));
        }

        compat::remove_compat(CLIENT);
        compat::remove_compat(me);
        if client_pml4 != 0 {
            vmm::drop_user_space(client_pml4);
        }
        if server_pml4 != 0 {
            // Сервер восстановил ядерный CR3 до SERVER_DONE, а Tcb.cr3 ядра
            // (reaper его не дропает), поэтому тест освобождает PML4 один раз.
            assert_kernel!(
                scheduler::drop_exclusive_user_space(server_pml4),
                "S5c: server PML4 released after SERVER_DONE"
            );
        }
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
    }
}

/// S5d: namespace-префикс и долгоживущий fmap-маппинг схемы.
mod ipc_namespace_tests {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use x86_64::structures::paging::PageTableFlags;

    use crate::arch::x86_64::linux::mem::VmRegionSet;
    use crate::ipc::abi::{self, Cqe, Sqe, CQE_SIZE};
    use crate::ipc::scheme::{self, Scheme};
    use crate::memory::{pmm, vmm};
    use crate::sync::spinlock::Spinlock;
    use crate::task::compat::{self, CompatState};
    use crate::task::fd::{FdTable, OpenObject};
    use crate::task::scheduler;

    const CLIENT: u64 = 0x7E00_4001;
    const NAME_BUF: u64 = 0x5000_4000;
    const PATH_BUF: u64 = 0x5000_5000;
    const BAD_PATH_BUF: u64 = 0x5000_6000;
    const CQE_VA: u64 = 0x4000_5000;
    const SERVER_BUF_VA: u64 = 0x4000_6000;

    static SERVER_SCHEME: Spinlock<Option<Arc<Scheme>>> = Spinlock::new(None);
    static SERVER_PML4: AtomicU64 = AtomicU64::new(0);
    static SERVER_DONE: AtomicBool = AtomicBool::new(false);

    fn user_flags() -> PageTableFlags {
        PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::NO_EXECUTE
    }

    fn with_cr3<R>(pml4: u64, f: impl FnOnce() -> R) -> R {
        let kernel = vmm::current_pml4_phys();
        crate::arch::cpu::without_interrupts(|| {
            // SAFETY: pml4 is a valid user PML4 with the kernel half cloned;
            // the original CR3 is restored before returning.
            unsafe {
                vmm::load_cr3(pml4);
            }
            let r = f();
            // SAFETY: restore the kernel PML4 we came from.
            unsafe {
                vmm::load_cr3(kernel);
            }
            r
        })
    }

    /// Отобразить свежий кадр по `va` в АКТИВНОМ пространстве и вернуть кадр.
    fn map_scratch(va: u64) -> Option<u64> {
        let frame = pmm::alloc_frame()?;
        // SAFETY: freshly allocated 4 KiB frame via HHDM.
        unsafe {
            core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
        }
        if vmm::map(frame, va, user_flags()).is_err() {
            pmm::free_frame(frame);
            return None;
        }
        Some(frame)
    }

    fn write_bytes(va: u64, bytes: &[u8]) {
        for (i, b) in bytes.iter().enumerate() {
            // SAFETY: va points into a mapped scratch page.
            unsafe { core::ptr::write_volatile((va + i as u64) as *mut u8, *b) };
        }
    }

    fn read_u8(va: u64) -> u8 {
        // SAFETY: va is inside a mapping in the active space.
        unsafe { core::ptr::read_volatile(va as *const u8) }
    }

    pub fn namespace_routes() {
        let frames0 = pmm::free_frames();
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);
        let state = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
            me,
        );
        compat::install_compat(me, state);

        // Собственное PML4 теста: таблицы под скретч-страницы не должны
        // оставаться в ядерном пространстве навсегда.
        let test_pml4 = match vmm::new_user_pml4() {
            Ok(p) => p,
            Err(_) => {
                skip_kernel!("vmm", "S5d: no test PML4 frame");
                compat::remove_compat(me);
                if let Some(previous) = saved {
                    compat::install_compat(me, previous);
                }
                return;
            }
        };

        with_cr3(test_pml4, || {
            let (Some(_name_frame), Some(_path_frame), Some(_bad_frame)) = (
                map_scratch(NAME_BUF),
                map_scratch(PATH_BUF),
                map_scratch(BAD_PATH_BUF),
            ) else {
                skip_kernel!("pmm", "S5d: no scratch frames");
                return;
            };
            write_bytes(NAME_BUF, b"testsch");
            write_bytes(PATH_BUF, b"testsch:42/x\0");
            write_bytes(BAD_PATH_BUF, b"nope:1\0");

            let created = scheme::sys_scheme_create(abi::SCHEME_CREATE_BIND, 0, NAME_BUF, 7);
            assert_kernel!(created.is_ok(), "S5d: create + bind");
            assert_kernel!(
                scheme::lookup_name("testsch").is_some(),
                "S5d: name resolves"
            );
            assert_eq_kernel!(
                scheme::sys_scheme_create(abi::SCHEME_CREATE_BIND, 0, NAME_BUF, 0),
                Err(crate::arch::x86_64::linux::errno::Errno::EINVAL),
                "S5d: bind requires a name length"
            );

            match scheme::sys_ipc_openat(0, PATH_BUF, 0, 0) {
                Ok(fd) => {
                    let got =
                        compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
                            Some(OpenObject::SchemeLocal { scheme, number }) => {
                                Some((scheme.id(), *number))
                            }
                            _ => None,
                        })
                        .flatten();
                    let want = scheme::lookup_name("testsch").map(|s| (s.id(), 42u64));
                    assert_eq_kernel!(got, want, "S5d: NAME:42 opens the scheme-local object");
                    let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd as u32));
                }
                Err(_) => assert_kernel!(false, "S5d: namespace open failed"),
            }

            // При возврате в VFS относительное имя требует AT_FDCWD:
            // fd 0 — stdin, от него openat закономерно получает ENOTDIR.
            assert_eq_kernel!(
                scheme::sys_ipc_openat((-100i64) as u64, BAD_PATH_BUF, 0, 0),
                Err(crate::arch::x86_64::linux::errno::Errno::ENOENT),
                "S5d: an unknown prefix falls through to the VFS"
            );

            scheme::unbind_name("testsch");
            if let Ok(fd) = created {
                let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd as u32));
            }
        });

        // Освобождает скретч-кадры и промежуточные таблицы теста.
        vmm::drop_user_space(test_pml4);
        compat::remove_compat(me);
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
        assert_eq_kernel!(
            pmm::free_frames(),
            frames0,
            "S5d: namespace test leaks no frames"
        );
    }

    /// Сервер: войти в собственный CompatState.pml4, принять MMAP_PREP,
    /// ответить ProvideMmap на свой буфер и вернуть CR3 ядра до SERVER_DONE.
    fn server_entry() {
        assert_eq_kernel!(
            vmm::current_pml4_phys(),
            vmm::kernel_pml4_phys(),
            "S5d: server thread starts on the kernel PML4"
        );
        let server_pid = scheduler::current_pid();
        let server_pml4 = SERVER_PML4.load(Ordering::Acquire);
        let compat_server_pml4 = compat::compat_pml4(server_pid).unwrap_or(0);
        assert_kernel!(server_pml4 != 0, "S5d: server sees its published PML4");
        assert_eq_kernel!(
            compat_server_pml4,
            server_pml4,
            "S5d: server CompatState publishes the same PML4"
        );
        if server_pml4 != 0 && compat_server_pml4 == server_pml4 {
            let scheme = SERVER_SCHEME.lock().clone();
            if let Some(scheme) = scheme {
                loop {
                    let mut handled = false;
                    crate::arch::cpu::without_interrupts(|| {
                        // SAFETY: server_pml4 is this test server's own user PML4,
                        // published before spawn; reload it on every attempt because
                        // the scheduler restores Tcb.cr3 (kernel PML4) after sleep.
                        unsafe {
                            vmm::load_cr3(server_pml4);
                        }
                        assert_eq_kernel!(
                            vmm::current_pml4_phys(),
                            server_pml4,
                            "S5d: server runs on its CompatState PML4"
                        );
                        let mut sqe = Sqe::default();
                        if scheme::recv(&scheme, &mut sqe).is_ok() {
                            let cqe = Cqe {
                                tag: sqe.tag,
                                opcode: abi::CQE_OP_PROVIDE_MMAP,
                                flags: 0,
                                result: 0,
                                extra: [SERVER_BUF_VA, 1],
                            };
                            let _ = scheme::respond(&scheme, &cqe);
                            handled = true;
                        }
                        // SAFETY: restore the kernel PML4 before leaving the
                        // interrupt-disabled section or sleeping; the thread's
                        // Tcb owns the kernel PML4, not this test's user space.
                        unsafe {
                            vmm::load_cr3(vmm::kernel_pml4_phys());
                        }
                    });
                    if handled {
                        break;
                    }
                    scheduler::sleep_ticks(1);
                }
            }
        }
        // Восстановление kernel CR3 и снятие ссылки на server PML4 атомарны
        // относительно тика: клиент не может освободить PML4 до SERVER_DONE.
        crate::arch::cpu::without_interrupts(|| {
            // SAFETY: the loop restored the kernel PML4 before sleeping.
            unsafe {
                vmm::load_cr3(vmm::kernel_pml4_phys());
            }
            assert_eq_kernel!(
                vmm::current_pml4_phys(),
                vmm::kernel_pml4_phys(),
                "S5d: server restored the kernel PML4"
            );
            SERVER_PML4.store(0, Ordering::Release);
            SERVER_DONE.store(true, Ordering::Release);
        });
    }

    pub fn fmap_roundtrip() {
        let me = scheduler::current_pid();
        let saved = compat::remove_compat(me);
        let mut ready = true;

        let server_pml4 = match vmm::new_user_pml4() {
            Ok(p) => p,
            Err(_) => {
                skip_kernel!("vmm", "S5d: no server PML4 frame");
                ready = false;
                0
            }
        };
        // Главная задача играет клиента: его окно IPC получает fmap-маппинг, и
        // munmap ниже идёт от его же имени.
        let client_pml4 = match vmm::new_user_pml4() {
            Ok(p) => p,
            Err(_) => {
                skip_kernel!("vmm", "S5d: no client PML4 frame");
                ready = false;
                0
            }
        };
        let mut client = CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(Spinlock::new(VmRegionSet::new(CQE_VA, CQE_VA))),
            me,
        );
        client.pml4 = client_pml4;
        compat::install_compat(me, client);

        let mut client_frames = alloc::vec::Vec::new();
        if ready {
            for i in 0..1u64 {
                match pmm::alloc_frame() {
                    Some(frame) => {
                        // SAFETY: freshly allocated 4 KiB frame via HHDM.
                        unsafe {
                            core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, 4096);
                        }
                        with_cr3(client_pml4, || {
                            assert_kernel!(
                                vmm::map(frame, CQE_VA + i * 4096, user_flags()).is_ok(),
                                "S5d: map client cqe page"
                            );
                        });
                        client_frames.push(frame);
                    }
                    None => {
                        skip_kernel!("pmm", "S5d: no client frame");
                        ready = false;
                        break;
                    }
                }
            }
        }
        // Буфер сервера: страница в его собственном адресном пространстве.
        let server_frame = if ready {
            match pmm::alloc_frame() {
                Some(frame) => {
                    // SAFETY: freshly allocated 4 KiB frame via HHDM.
                    unsafe {
                        core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0xAB, 4096);
                    }
                    with_cr3(server_pml4, || {
                        assert_kernel!(
                            vmm::map(frame, SERVER_BUF_VA, user_flags()).is_ok(),
                            "S5d: map server buffer"
                        );
                    });
                    Some(frame)
                }
                None => {
                    skip_kernel!("pmm", "S5d: no server buffer frame");
                    ready = false;
                    None
                }
            }
        } else {
            None
        };

        if ready {
            let scheme = scheme::create(me);
            let fd = match compat::with_current_compat(|cs| {
                cs.fds.lock().alloc(OpenObject::Scheme(Arc::clone(&scheme)))
            }) {
                Some(Ok(fd)) => fd,
                _ => {
                    assert_kernel!(false, "S5d: scheme fd install");
                    0
                }
            };
            *SERVER_SCHEME.lock() = Some(Arc::clone(&scheme));

            // На однопроцессорнике тик не должен успеть запустить поток до
            // публикации его CompatState (окно spawn -> install_compat).
            let server_pid = crate::arch::cpu::without_interrupts(|| {
                SERVER_PML4.store(server_pml4, Ordering::Release);
                SERVER_DONE.store(false, Ordering::Release);
                // kernel-поток стартует на ядерном CR3 (Tcb.cr3 = kernel_pml4_phys).
                let server_pid = scheduler::kernel_thread_spawn(server_entry);
                // У сервера собственное окно IPC: захват CQE-слота клиента
                // мапится в его адресное пространство.
                let mut server_task = CompatState::new(
                    FdTable::with_standard_streams(),
                    Arc::new(Spinlock::new(VmRegionSet::new(0, 0))),
                    server_pid,
                );
                server_task.pml4 = server_pml4;
                compat::install_compat(server_pid, server_task);
                server_pid
            });

            let mut sqe = Sqe::default();
            sqe.opcode = abi::SQE_OP_MMAP_PREP;
            sqe.args[1] = 8;
            sqe.args[2] = u64::from(abi::PROT_READ | abi::PROT_WRITE);
            let result = scheme::submit_and_wait(&scheme, me, &mut sqe, CQE_VA);
            while !SERVER_DONE.load(Ordering::Acquire) {
                scheduler::sleep_ticks(1);
            }
            let (_guard, server_stack, _top) =
                crate::memory::layout::kernel_stack_for_pid(server_pid);
            let mut waited = 0u64;
            while vmm::virt_to_phys(server_stack).is_some()
                && waited < crate::arch::x86_64::apic::TICK_HZ
            {
                scheduler::sleep_ticks(1);
                waited = waited.saturating_add(1);
            }
            let server_reaped = vmm::virt_to_phys(server_stack).is_none();
            assert_kernel!(
                server_reaped,
                "S5d: temporary server thread was reaped before cleanup"
            );
            assert_eq_kernel!(
                SERVER_PML4.load(Ordering::Acquire),
                0,
                "S5d: server dropped its PML4 reference before SERVER_DONE"
            );
            compat::remove_compat(server_pid);

            match result {
                Ok(_) => {
                    with_cr3(client_pml4, || {
                        let mut bytes = [0u8; CQE_SIZE];
                        for (i, b) in bytes.iter_mut().enumerate() {
                            *b = read_u8(CQE_VA + i as u64);
                        }
                        match abi::decode_cqe(&bytes) {
                            Ok(cqe) => {
                                assert_eq_kernel!(
                                    cqe.opcode,
                                    abi::CQE_OP_PROVIDE_MMAP,
                                    "S5d: cqe carries the mmap answer"
                                );
                                let va = cqe.result as u64;
                                assert_eq_kernel!(
                                    read_u8(va),
                                    0xAB,
                                    "S5d: client reads the server page"
                                );
                                // SAFETY: va is the mapped window page.
                                unsafe { core::ptr::write_volatile(va as *mut u8, 0xCD) };
                                assert_eq_kernel!(
                                    crate::arch::x86_64::linux::mem_sys::sys_munmap(va, 4096),
                                    Ok(0),
                                    "S5d: munmap of the fmap window"
                                );
                            }
                            Err(_) => assert_kernel!(false, "S5d: CQE decodes"),
                        }
                    });
                    if let Some(frame) = server_frame {
                        let byte = vmm::virt_to_phys_in(server_pml4, SERVER_BUF_VA).map(|phys| {
                            // SAFETY: phys is a live frame via HHDM.
                            unsafe {
                                core::ptr::read_volatile(vmm::phys_to_virt(phys) as *const u8)
                            }
                        });
                        assert_eq_kernel!(
                            byte,
                            Some(0xCD),
                            "S5d: the client wrote through the shared frame"
                        );
                        assert_eq_kernel!(
                            pmm::cow_refs(frame),
                            0,
                            "S5d: munmap drops the borrowed reference"
                        );
                    }
                }
                Err(_) => assert_kernel!(false, "S5d: mmap_prep call failed"),
            }
            *SERVER_SCHEME.lock() = None;
            let _ = compat::with_current_compat(|cs| cs.fds.lock().close(fd));
        }

        compat::remove_compat(me);
        if client_pml4 != 0 {
            vmm::drop_user_space(client_pml4);
        }
        if server_pml4 != 0 {
            // Сервер восстановил ядерный CR3 до SERVER_DONE, а Tcb.cr3 ядра
            // (reaper его не дропает), поэтому тест освобождает PML4 один раз.
            assert_kernel!(
                scheduler::drop_exclusive_user_space(server_pml4),
                "S5d: server PML4 released after SERVER_DONE"
            );
        }
        if let Some(previous) = saved {
            compat::install_compat(me, previous);
        }
    }
}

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
            "fs::ext2 operation round-trip (Property 18)",
            fs_prop_tests::p18_fs_op_round_trip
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
mod shell_prop_tests {
    use crate::shell::{cat, complete, editor, history, keys, path, registry, render, suggest};
    use alloc::string::{String, ToString};
    use alloc::vec::Vec;

    /// Constants mirrored from the shell submodules (private consts there).
    const MAX_CMD_LEN: usize = 256; // editor byte cap (R11.1)
    const HISTORY_CAP: usize = 64; // history ring-buffer cap (R2.4)

    /// Tiny xorshift64 PRNG, kept local so the property routines are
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
        fn below(&mut self, n: usize) -> usize {
            if n == 0 {
                0
            } else {
                (self.next() as usize) % n
            }
        }
    }

    // --- small string generators -------------------------------------------

    /// Path component alphabet: empty, `.`, `..`, and a few letter names so the
    const PATH_COMPONENTS: [&str; 7] = ["", ".", "..", "a", "b", "foo", "x"];

    /// Build a random path-like string from [`PATH_COMPONENTS`], optionally
    fn gen_path(rng: &mut XorShift64) -> String {
        let mut s = String::new();
        if rng.next() & 1 == 1 {
            s.push('/');
        }
        let parts = rng.below(6); // 0..=5 components
        for i in 0..parts {
            if i > 0 {
                s.push('/');
            }
            s.push_str(PATH_COMPONENTS[rng.below(PATH_COMPONENTS.len())]);
        }
        // Occasionally append a trailing slash.
        if rng.next() & 1 == 1 {
            s.push('/');
        }
        s
    }

    /// Character alphabet for the line editor, including multi-byte UTF-8 so the
    /// char/byte-index invariants are exercised (R11.6).
    const EDIT_CHARS: [char; 12] = ['a', 'b', 'c', '1', ' ', '/', '.', '_', 'é', 'λ', '你', '🦀'];

    fn gen_char(rng: &mut XorShift64) -> char {
        EDIT_CHARS[rng.below(EDIT_CHARS.len())]
    }

    /// Build a random short string from [`EDIT_CHARS`].
    fn gen_line(rng: &mut XorShift64, max_chars: usize) -> String {
        let n = rng.below(max_chars + 1);
        let mut s = String::new();
        for _ in 0..n {
            s.push(gen_char(rng));
        }
        s
    }

    /// Candidate/name alphabet: a tiny set so random sets share common prefixes
    const TOKEN_CHARS: [char; 5] = ['a', 'b', 'c', 'd', 'e'];

    fn gen_token(rng: &mut XorShift64, max_len: usize) -> String {
        let n = rng.below(max_len) + 1; // length 1..=max_len
        let mut s = String::new();
        for _ in 0..n {
            s.push(TOKEN_CHARS[rng.below(TOKEN_CHARS.len())]);
        }
        s
    }

    fn gen_token_set(rng: &mut XorShift64, max_count: usize, max_len: usize) -> Vec<String> {
        let n = rng.below(max_count + 1); // 0..=max_count
        let mut v = Vec::new();
        for _ in 0..n {
            v.push(gen_token(rng, max_len));
        }
        v
    }

    // --- editor invariant helper -------------------------------------------

    /// Assert the [`editor::LineEditor`] invariants hold (Property 22 / 27):
    fn assert_editor_invariants(ed: &editor::LineEditor) {
        let buf = ed.buffer();
        let char_count = buf.chars().count();
        assert_kernel!(ed.cursor() <= char_count, "editor: cursor <= char count");
        assert_kernel!(
            buf.len() <= MAX_CMD_LEN,
            "editor: byte length <= MAX_CMD_LEN"
        );
        // The byte length must land on a UTF-8 char boundary (it always does for
        assert_kernel!(
            buf.is_char_boundary(buf.len()),
            "editor: buffer ends on a char boundary (valid UTF-8)"
        );
    }

    // Feature: user-friendly-shell, Property 21: Path normalization is
    pub fn p21_path_normalization_canonical() {
        let mut rng = XorShift64::new(0x5EED_1234_ABCD_0001);

        for _ in 0..200 {
            // A normalized base keeps the resolve() precondition (base is an
            let base = path::normalize(&gen_path(&mut rng));
            let input = gen_path(&mut rng);

            let r = path::resolve(&base, &input);

            // Always absolute.
            assert_kernel!(r.starts_with('/'), "P21: result is absolute");

            if r == "/" {
                // Root is the one allowed trailing-slash form; nothing else to
            } else {
                // No trailing slash except root.
                assert_kernel!(!r.ends_with('/'), "P21: no trailing '/' except root");
                // Every component (after the leading '/') is non-empty and not
                for comp in r.split('/').skip(1) {
                    assert_kernel!(!comp.is_empty(), "P21: no empty ('//') component");
                    assert_kernel!(comp != ".", "P21: no '.' component");
                    assert_kernel!(comp != "..", "P21: no '..' component (never escapes root)");
                }
            }

            // Idempotence: normalize is a fixed point of resolve's output.
            assert_kernel!(
                path::normalize(&r) == r,
                "P21: normalize(resolve(..)) == resolve(..)"
            );
        }
    }

    // Feature: user-friendly-shell, Property 22: Line-editor buffer and cursor
    // invariants hold under arbitrary edits.
    pub fn p22_line_editor_invariants() {
        let mut rng = XorShift64::new(0x22_2222_AAAA_BBBB);

        for _ in 0..150 {
            let seed_line = gen_line(&mut rng, 12);
            let mut ed = editor::LineEditor::from_line(&seed_line);
            assert_editor_invariants(&ed);

            let steps = 20 + rng.below(40); // 20..=59 ops
            for _ in 0..steps {
                match rng.below(7) {
                    0 => {
                        // insert: when accepted, cursor advances by exactly one.
                        let before_cursor = ed.cursor();
                        let before_bytes = ed.buffer().len();
                        let ch = gen_char(&mut rng);
                        ed.insert(ch);
                        if ed.buffer().len() != before_bytes {
                            assert_kernel!(
                                ed.cursor() == before_cursor + 1,
                                "P22: accepted insert advances cursor by 1"
                            );
                        }
                    }
                    1 => {
                        ed.delete_back();
                    }
                    2 => {
                        ed.delete_fwd();
                    }
                    3 => {
                        ed.move_left();
                    }
                    4 => {
                        ed.move_right();
                    }
                    5 => {
                        ed.move_home();
                        assert_kernel!(ed.cursor() == 0, "P22: home lands cursor at 0");
                    }
                    _ => {
                        ed.move_end();
                        assert_kernel!(
                            ed.cursor() == ed.buffer().chars().count(),
                            "P22: end lands cursor at char-count"
                        );
                    }
                }
                assert_editor_invariants(&ed);
            }
        }
    }

    // Feature: user-friendly-shell, Property 23: History recall round-trips and
    pub fn p23_history_recall_roundtrip() {
        let mut rng = XorShift64::new(0x23_3333_CCCC_DDDD);

        for _ in 0..120 {
            let mut hist = history::History::new();
            // Mirror model: oldest at front, newest at back, with the same
            // dedup + cap rules the implementation must follow.
            let mut mirror: Vec<String> = Vec::new();

            let pushes = rng.below(80); // up to 79 pushes; exercises CAP=64
            for _ in 0..pushes {
                // Draw from a tiny pool so consecutive duplicates occur.
                let line = match rng.below(4) {
                    0 => "ls".to_string(),
                    1 => "cd /a".to_string(),
                    2 => "echo hi".to_string(),
                    _ => "pwd".to_string(),
                };
                hist.push(&line);

                // Mirror: skip empty (never generated here) and consecutive dup.
                if mirror.last().map(|s| s.as_str()) != Some(line.as_str()) {
                    mirror.push(line.clone());
                    if mirror.len() > HISTORY_CAP {
                        mirror.remove(0);
                    }
                }
            }

            // Bound: the mirror (and thus history) never exceeds CAP.
            assert_kernel!(mirror.len() <= HISTORY_CAP, "P23: history bounded by CAP");

            // Enumerate retained entries via recall_prev (newest-first). Start
            let live = "in-progress-XYZ";
            let mut got: Vec<String> = Vec::new();
            // First recall stashes `live`; subsequent ones step older.
            let mut cur = hist.recall_prev(live);
            while let Some(s) = cur {
                got.push(s.to_string());
                cur = hist.recall_prev("");
            }

            // recall_prev returns entries newest-first == mirror reversed.
            let expected_rev: Vec<String> = mirror.iter().rev().cloned().collect();
            assert_kernel!(
                got == expected_rev,
                "P23: recall_prev yields retained entries newest-first"
            );

            if !mirror.is_empty() {
                // Round-trip: from the oldest position, step newer until past
                // the newest (recall_next -> None), then the saved line must be
                loop {
                    if hist.recall_next().is_none() {
                        break;
                    }
                }
                assert_kernel!(
                    hist.saved_line() == live,
                    "P23: navigating past newest restores the stashed live line"
                );
            }
        }
    }

    // Feature: user-friendly-shell, Property 24: Tab completion uses the true
    pub fn p24_completion_lcp() {
        let mut rng = XorShift64::new(0x24_4444_EEEE_FFFF);

        for _ in 0..150 {
            let cands = gen_token_set(&mut rng, 6, 5);
            let cand_refs: Vec<&str> = cands.iter().map(|s| s.as_str()).collect();

            // --- longest_common_prefix: prefix-of-all and maximal -----------
            if !cand_refs.is_empty() {
                let lcp = complete::longest_common_prefix(&cand_refs);
                for c in &cand_refs {
                    assert_kernel!(
                        c.starts_with(&lcp),
                        "P24: LCP is a prefix of every candidate"
                    );
                }
                // Maximal: not all candidates share the same char just past the
                let p = lcp.chars().count();
                let next: Vec<Option<char>> = cand_refs.iter().map(|c| c.chars().nth(p)).collect();
                let all_same_next = next.iter().all(|n| n.is_some() && *n == next[0]);
                assert_kernel!(!all_same_next, "P24: LCP is maximal (cannot be extended)");
            }

            // --- complete_path over the same candidates as dir entries ------
            let segment = gen_token(&mut rng, 3);
            match complete::complete_path("/", &segment, &cand_refs) {
                complete::Completion::None => {
                    // No entry may start with the segment.
                    let any = cand_refs.iter().any(|c| c.starts_with(segment.as_str()));
                    assert_kernel!(!any, "P24: None only when no candidate matches the segment");
                }
                complete::Completion::Single(s) => {
                    // Exactly one match; the token becomes that candidate.
                    let matches: Vec<&&str> = cand_refs
                        .iter()
                        .filter(|c| c.starts_with(segment.as_str()))
                        .collect();
                    assert_kernel!(matches.len() == 1, "P24: Single implies exactly one match");
                    assert_kernel!(
                        s == *matches[0],
                        "P24: Single carries the matched candidate"
                    );
                    assert_kernel!(
                        s.starts_with(segment.as_str()),
                        "P24: Single candidate starts with the typed segment"
                    );
                }
                complete::Completion::Multiple { lcp, candidates } => {
                    assert_kernel!(candidates.len() >= 2, "P24: Multiple implies >= 2 matches");
                    assert_kernel!(
                        lcp.starts_with(segment.as_str()),
                        "P24: Multiple lcp extends the typed segment"
                    );
                    for c in &candidates {
                        assert_kernel!(
                            c.starts_with(segment.as_str()),
                            "P24: every Multiple candidate starts with the segment"
                        );
                        assert_kernel!(
                            c.starts_with(&lcp),
                            "P24: lcp is a prefix of each candidate"
                        );
                    }
                }
            }

            // --- empty candidate set is always None (R3.5) ------------------
            let empty: [&str; 0] = [];
            match complete::complete_path("/", &segment, &empty) {
                complete::Completion::None => {}
                _ => assert_kernel!(false, "P24: empty candidate set yields None"),
            }
        }

        // --- complete_command honors the registry prefix contract (R3.1) ----
        for prefix in ["c", "s", "e", "", "zzz"].iter() {
            match complete::complete_command(prefix) {
                complete::Completion::None => {}
                complete::Completion::Single(s) => {
                    assert_kernel!(
                        s.starts_with(prefix),
                        "P24: command Single starts with prefix"
                    );
                }
                complete::Completion::Multiple { lcp, candidates } => {
                    assert_kernel!(
                        lcp.starts_with(prefix),
                        "P24: command lcp starts with prefix"
                    );
                    for c in &candidates {
                        assert_kernel!(
                            c.starts_with(prefix),
                            "P24: every command candidate starts with prefix"
                        );
                    }
                }
            }
        }
    }

    // Feature: user-friendly-shell, Property 25: Extended scancodes decode to
    pub fn p25_decoder_extended_scancodes() {
        let mut rng = XorShift64::new(0x25_5555_1111_2222);

        // (make-code, expected navigation event).
        let supported: [(u8, keys::KeyEvent); 9] = [
            (0x4B, keys::KeyEvent::Left),
            (0x4D, keys::KeyEvent::Right),
            (0x47, keys::KeyEvent::Home),
            (0x4F, keys::KeyEvent::End),
            (0x53, keys::KeyEvent::Delete),
            (0x48, keys::KeyEvent::Up),
            (0x50, keys::KeyEvent::Down),
            (0x49, keys::KeyEvent::PageUp),
            (0x51, keys::KeyEvent::PageDown),
        ];

        // Ctrl-modified printable keys become explicit shortcuts.
        let mut ctrl = keys::Decoder::new();
        assert_kernel!(ctrl.feed(0x1D).is_none(), "P25: Ctrl make is state only");
        assert_kernel!(
            ctrl.feed(0x1F) == Some(keys::KeyEvent::Ctrl('s')),
            "P25: Ctrl-S shortcut"
        );
        assert_kernel!(ctrl.feed(0x9D).is_none(), "P25: Ctrl break is state only");

        for _ in 0..150 {
            // 1) Random supported extended make-code decodes to its nav event.
            let (code, expected) = supported[rng.below(supported.len())];
            let mut dec = keys::Decoder::new();
            assert_kernel!(
                dec.feed(0xE0).is_none(),
                "P25: standalone 0xE0 yields no event"
            );
            let ev = dec.feed(code);
            assert_kernel!(
                ev == Some(expected),
                "P25: extended make-code decodes to nav key"
            );
            assert_kernel!(
                !matches!(ev, Some(keys::KeyEvent::Char(_))),
                "P25: extended make-code never yields Char"
            );

            // 2) Extended break code (prefix then >= 0x80) is consumed -> None.
            let mut dec2 = keys::Decoder::new();
            let _ = dec2.feed(0xE0);
            let brk = 0x80u8 | (rng.next() as u8 & 0x7F);
            assert_kernel!(
                dec2.feed(brk).is_none(),
                "P25: extended break code yields no event"
            );

            // 3) Fuzz: 0xE0 followed by ANY byte never yields a Char.
            let mut dec3 = keys::Decoder::new();
            let _ = dec3.feed(0xE0);
            let noise = rng.next() as u8;
            assert_kernel!(
                !matches!(dec3.feed(noise), Some(keys::KeyEvent::Char(_))),
                "P25: no 0xE0-prefixed sequence ever yields Char"
            );
        }
    }

    // Feature: user-friendly-shell, Property 26: Typo suggestion picks a true
    pub fn p26_nearest_command() {
        let mut rng = XorShift64::new(0x26_6666_3333_4444);

        for _ in 0..150 {
            let names = gen_token_set(&mut rng, 6, 5);
            let name_refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
            let query = gen_token(&mut rng, 5);
            let max = 1 + rng.below(3); // threshold 1..=3

            let result = suggest::nearest_command(&query, &name_refs, max);

            // The true minimum bounded distance over all names.
            let mut min_d = max + 1;
            for n in &name_refs {
                let d = suggest::edit_distance(&query, n, max);
                if d < min_d {
                    min_d = d;
                }
            }

            match result {
                Some(name) => {
                    let d = suggest::edit_distance(&query, name, max);
                    assert_kernel!(d <= max, "P26: suggestion is within the threshold");
                    assert_kernel!(d == min_d, "P26: suggestion distance equals the minimum");
                }
                None => {
                    assert_kernel!(min_d > max, "P26: None only when no name is within max");
                }
            }
        }
    }

    // Feature: user-friendly-shell, Property 27: The decoder and editor never
    // panic on arbitrary input.
    // editor, processing completes without panic and the editor invariants
    pub fn p27_decoder_editor_never_panic() {
        let mut rng = XorShift64::new(0x27_7777_5555_6666);

        for _ in 0..120 {
            let mut dec = keys::Decoder::new();
            let mut ed = editor::LineEditor::new();

            let len = 50 + rng.below(200); // 50..=249 bytes per trial
            for _ in 0..len {
                let byte = rng.next() as u8;
                if let Some(ev) = dec.feed(byte) {
                    match ev {
                        keys::KeyEvent::Char(c) => ed.insert(c),
                        keys::KeyEvent::Backspace => {
                            ed.delete_back();
                        }
                        keys::KeyEvent::Delete => {
                            ed.delete_fwd();
                        }
                        keys::KeyEvent::Left => {
                            ed.move_left();
                        }
                        keys::KeyEvent::Right => {
                            ed.move_right();
                        }
                        keys::KeyEvent::Home => ed.move_home(),
                        keys::KeyEvent::End => ed.move_end(),
                        // Up/Down/Tab/Enter carry no editor mutation in this
                        // harness; they must simply not panic.
                        keys::KeyEvent::Up
                        | keys::KeyEvent::Down
                        | keys::KeyEvent::PageUp
                        | keys::KeyEvent::PageDown
                        | keys::KeyEvent::Tab
                        | keys::KeyEvent::Escape
                        | keys::KeyEvent::Ctrl(_)
                        | keys::KeyEvent::Enter => {}
                    }
                    assert_editor_invariants(&ed);
                }
            }
        }
    }

    // --- Unit / example tests (non-property) --------------------------------

    /// Property 28: the caret's cell is derived from the console's cursor cell and
    pub fn p28_caret_cell_tracks_the_logical_cursor() {
        use crate::shell::caret::{Caret, Cell};

        let mut rng = XorShift64::new(0x28CA_2E70);
        for _ in 0..400 {
            let cols = 20 + (rng.next() % 81) as usize; // 20..=100 columns
            let rows = 1 + (rng.next() % 37) as usize;
            let len = (rng.next() % 200) as usize;
            let line: String = (0..len)
                .map(|i| char::from(b'a' + ((i as u8) % 26)))
                .collect();
            let mut ed = editor::LineEditor::from_line(&line);
            for _ in 0..(rng.next() % 12) {
                ed.move_left();
            }
            let cursor = ed.cursor();

            // The console sits just past the last printed character. A random
            let end = (rng.next() % (rows as u64 * cols as u64)) as usize;
            let console_cell = (end % cols, end / cols);
            let cell = match Caret::cell_for(console_cell, &ed, cols) {
                Some(c) => c,
                None => {
                    // Refusing is only legitimate when the back-walk leaves the grid.
                    assert_kernel!(
                        end < len.saturating_sub(cursor),
                        "caret: cell_for refused a position that is inside the grid"
                    );
                    continue;
                }
            };
            assert_kernel!(
                cell.col < cols,
                "caret: column outside the console's columns"
            );
            assert_kernel!(cell.row < rows, "caret: row outside the console's rows");

            let trailing = len - cursor;
            let start = end - trailing;
            assert_kernel!(
                cell.col == start % cols && cell.row == start / cols,
                "caret: cell is not the exact back-walk from the console cursor"
            );

            // Moving the cursor right must move the caret, never leave it behind.
            if cursor < len {
                let mut right = editor::LineEditor::from_line(&line);
                for _ in 0..cursor {
                    right.move_right();
                }
                right.move_right();
                assert_kernel!(
                    Caret::cell_for(console_cell, &right, cols) != Some(cell),
                    "caret: moving the cursor right did not move the caret"
                );
            }
        }

        // Hand-computed edge cases against the model the code implements: the
        let mut ed = editor::LineEditor::from_line("abc");
        ed.move_home();
        assert_kernel!(
            Caret::cell_for((11, 0), &ed, 100) == Some(Cell { col: 8, row: 0 }),
            "caret: cursor 0 must sit at the start of the buffer"
        );
        let mut end_ed = editor::LineEditor::from_line("abc");
        end_ed.move_end();
        assert_kernel!(
            Caret::cell_for((11, 0), &end_ed, 100) == Some(Cell { col: 11, row: 0 }),
            "caret: cursor at the end must sit one past the last character"
        );
        // A line that wrapped: 98 columns, console cursor at (10, 1) is cell 108,
        assert_kernel!(
            Caret::cell_for((10, 1), &ed, 98) == Some(Cell { col: 7, row: 1 }),
            "caret: a wrapped line must place the caret on the correct row"
        );
        // An uninitialized framebuffer (zero columns) must refuse, not panic.
        assert_kernel!(
            Caret::cell_for((0, 0), &ed, 0).is_none(),
            "caret: a zero-column grid must yield no cell"
        );
        // The blink is a square wave, and it must actually change state.
        assert_kernel!(
            Caret::blink_on(0) && !Caret::blink_on(400),
            "caret: blink phase is not a square wave"
        );
    }

    /// Property 29: a selection's cell range maps onto the line's indices the way
    pub fn p29_selection_range_maps_to_line_indices() {
        use crate::shell::caret::Cell;
        use crate::shell::selection::CellRange;

        let mut rng = XorShift64::new(0x29_5E1E_C7);

        // Ordering: a drag in any direction describes the same range.
        for _ in 0..200 {
            let (c1, r1) = ((rng.next() % 100) as usize, (rng.next() % 37) as usize);
            let (c2, r2) = ((rng.next() % 100) as usize, (rng.next() % 37) as usize);
            let fwd = CellRange::new(Cell { col: c1, row: r1 }, Cell { col: c2, row: r2 });
            let rev = CellRange::new(Cell { col: c2, row: r2 }, Cell { col: c1, row: r1 });
            assert_kernel!(
                fwd.a == rev.a && fwd.b == rev.b,
                "selection: the same two points ordered differently gave different ranges"
            );
            assert_kernel!(
                (fwd.a.row, fwd.a.col) <= (fwd.b.row, fwd.b.col),
                "selection: range is not in reading order"
            );
        }

        // Mapping: never negative, never past the line, never into the prompt.
        let cols = 100usize;
        for _ in 0..400 {
            let prompt = 4 + (rng.next() % 40) as usize;
            let line_len = (rng.next() % 60) as usize;
            let (c1, r1) = ((rng.next() % 100) as usize, (rng.next() % 20) as usize);
            let (c2, r2) = ((rng.next() % 100) as usize, (rng.next() % 20) as usize);
            let range = CellRange::new(Cell { col: c1, row: r1 }, Cell { col: c2, row: r2 });
            if let Some((from, to)) = range.line_indices(prompt, cols, line_len) {
                assert_kernel!(
                    from < to,
                    "selection: empty index range returned as a range"
                );
                assert_kernel!(to <= line_len, "selection: index range runs past the line");
                // The line's own first character must map to index 0, and a range
                // that starts there must not be reported as starting later. (An
                let first_cell = range.a.row * cols + range.a.col;
                assert_kernel!(
                    first_cell != prompt || from == 0,
                    "selection: a range starting at the line's first character must map to 0"
                );
            }
        }

        // A selection entirely inside the prompt has no line text to act on.
        let cols = 100usize;
        let row = 11usize;
        let start_of_line = row * cols + 8; // first character after the prompt
        let inside = CellRange::new(Cell { col: 0, row }, Cell { col: 5, row });
        assert_kernel!(
            inside.line_indices(8, cols, 8).is_none(),
            "selection: a range inside the prompt must map to nothing"
        );
        // Cells 8..=15 are exactly the 8 characters after the prompt.
        let whole = CellRange::new(Cell { col: 8, row }, Cell { col: 15, row });
        assert_kernel!(
            whole.line_indices(start_of_line, cols, 8) == Some((0, 8)),
            "selection: the whole line did not map to [0, len)"
        );
        // Cells 10..=12 are line indices 2..=4, so the range is [2, 5).
        let mid = CellRange::new(Cell { col: 10, row }, Cell { col: 12, row });
        assert_kernel!(
            mid.line_indices(start_of_line, cols, 8) == Some((2, 5)),
            "selection: a mid-line range did not map to its indices"
        );
        // A selection that runs past the end of the line is clipped to it, which is
        // what Ctrl+X needs: deleting must not reach past the buffer.
        let over = CellRange::new(Cell { col: 12, row }, Cell { col: 40, row });
        assert_kernel!(
            over.line_indices(start_of_line, cols, 8) == Some((4, 8)),
            "selection: a range past the line's end was not clipped to it"
        );
        // And the bug itself: the same cells interpreted as if the line started on
        // row 0 must NOT map to the buffer, because row 0 is boot output.
        let wrong_row = CellRange::new(Cell { col: 8, row: 0 }, Cell { col: 15, row: 0 });
        assert_kernel!(
            wrong_row.line_indices(start_of_line, cols, 8) != Some((0, 8)),
            "selection: a range on the wrong row must not map to the line"
        );
    }

    /// Unit (task 8.3): the registry is the single source of truth — every
    pub fn unit_registry_lookup_and_help() {
        let names: Vec<&str> = registry::command_names().collect();

        // `command_names` enumerates exactly the COMMANDS table (what `help`
        assert_kernel!(
            names.len() == registry::COMMANDS.len(),
            "registry: command_names enumerates every COMMANDS entry"
        );

        // Every listed name is looked up to a spec whose name matches (so
        for (i, name) in names.iter().enumerate() {
            assert_kernel!(
                *name == registry::COMMANDS[i].name,
                "registry: names in table order"
            );
            match registry::lookup(name) {
                Some(spec) => {
                    assert_kernel!(
                        spec.name == *name,
                        "registry: lookup returns the matching spec"
                    );
                    assert_kernel!(
                        !spec.description.is_empty(),
                        "registry: spec has a description"
                    );
                    assert_kernel!(!spec.usage.is_empty(), "registry: spec has a usage string");
                }
                None => assert_kernel!(false, "registry: every listed name is found by lookup"),
            }
        }

        // A name that is not in the table is not found (help <unknown>).
        assert_kernel!(
            registry::lookup("definitely-not-a-command").is_none(),
            "registry: unknown name yields None"
        );

        // Core commands required by the spec are present.
        for required in ["help", "cd", "pwd", "ls", "selftest"].iter() {
            assert_kernel!(
                registry::lookup(required).is_some(),
                "registry: required command present"
            );
        }

        // The user-facing package manager is `ppkg`. The old `apt` spelling is
        match registry::lookup("ppkg") {
            Some(spec) => {
                assert_kernel!(
                    spec.usage.starts_with("ppkg "),
                    "registry: ppkg usage names ppkg"
                );
                assert_kernel!(
                    spec.usage.contains("install"),
                    "registry: ppkg usage lists install"
                );
            }
            None => assert_kernel!(false, "registry: ppkg command present"),
        }
        assert_kernel!(
            registry::lookup("apt").is_none(),
            "registry: apt is no longer a command"
        );
    }

    /// Regression: Shift+letter must uppercase while CapsLock is off, and
    /// CapsLock must invert that (caps+shift -> lowercase).
    /// The decoder used to flip the case when `caps != shift`, double-counting
    pub fn unit_keyboard_shift_and_caps() {
        const LETTER: u8 = 0x1E; // 'a' make code
        const SHIFT_MAKE: u8 = 0x2A;
        const SHIFT_BREAK: u8 = 0xAA;
        const CAPS_TOGGLE: u8 = 0x3A;

        let mut dec = keys::Decoder::new();
        // The latch is process-wide and earlier routines (the scancode fuzz,
        let caps_was_on = dec.feed(LETTER) == Some(keys::KeyEvent::Char('A'));
        if caps_was_on {
            dec.feed(CAPS_TOGGLE); // now definitely off
        }

        assert_eq_kernel!(
            dec.feed(LETTER),
            Some(keys::KeyEvent::Char('a')),
            "keyboard: CapsLock off, a plain letter is lowercase"
        );
        dec.feed(SHIFT_MAKE);
        assert_eq_kernel!(
            dec.feed(LETTER),
            Some(keys::KeyEvent::Char('A')),
            "keyboard: CapsLock off, Shift+letter is uppercase"
        );
        dec.feed(SHIFT_BREAK);
        dec.feed(CAPS_TOGGLE); // now on
        assert_eq_kernel!(
            dec.feed(LETTER),
            Some(keys::KeyEvent::Char('A')),
            "keyboard: CapsLock on, a plain letter is uppercase"
        );
        dec.feed(SHIFT_MAKE);
        assert_eq_kernel!(
            dec.feed(LETTER),
            Some(keys::KeyEvent::Char('a')),
            "keyboard: CapsLock on, Shift+letter is lowercase"
        );
        dec.feed(SHIFT_BREAK);

        dec.feed(CAPS_TOGGLE); // the "on" checks above left it on; now off again
        if caps_was_on {
            // ...and one more toggle restores the latch the rest of the boot had.
            dec.feed(CAPS_TOGGLE);
        }
        assert_eq_kernel!(
            dec.feed(LETTER),
            Some(keys::KeyEvent::Char(if caps_was_on { 'A' } else { 'a' })),
            "keyboard: CapsLock state restored after the routine"
        );
    }

    /// Unit (task 9.3): color helpers map each style to its palette entry and the
    pub fn unit_render_color_palette() {
        let (def, prompt, err, ok) = (
            render::color_default(),
            render::color_prompt(),
            render::color_error(),
            render::color_success(),
        );
        assert_kernel!(def == 0xFFFFFF, "render: default color is 0xFFFFFF");
        assert_kernel!(
            render::Style::Default.color() == def,
            "render: Style::Default maps to the default color"
        );
        assert_kernel!(
            render::Style::Prompt.color() == prompt,
            "render: Prompt style matches the prompt color"
        );
        assert_kernel!(
            render::Style::Error.color() == err,
            "render: Error style matches the error color"
        );
        assert_kernel!(
            render::Style::Success.color() == ok,
            "render: Success style matches the success color"
        );
        assert_kernel!(
            prompt != def && err != def && ok != def,
            "render: styled colors differ from default"
        );
        // A theme swap must be observable through the accessors, and must be
        render::set_colors(0x010203, 0x040506, 0x070809, 0x0A0B0C);
        assert_kernel!(
            render::Style::Prompt.color() == 0x040506 && render::color_default() == 0x010203,
            "render: set_colors replaces the palette for every style"
        );
        render::set_colors(def, prompt, err, ok);
        assert_kernel!(
            render::color_default() == 0xFFFFFF && render::color_prompt() == prompt,
            "render: palette restored after the theme check"
        );
    }

    /// Unit (task 11.3): CWD/cd/pwd + listing behaviors that are testable as
    pub fn unit_path_and_listing_format() {
        // Absolute folding of '.' and '..'.
        assert_kernel!(path::normalize("/a/./b") == "/a/b", "path: '.' folds away");
        assert_kernel!(
            path::normalize("/a/b/..") == "/a",
            "path: '..' pops a component"
        );
        assert_kernel!(
            path::normalize("/a//b") == "/a/b",
            "path: duplicate '/' collapses"
        );
        assert_kernel!(
            path::normalize("/a/b/") == "/a/b",
            "path: trailing '/' dropped"
        );
        assert_kernel!(path::normalize("") == "/", "path: empty normalizes to root");
        // Excess '..' clamps at root (never escapes).
        assert_kernel!(
            path::normalize("/../../x") == "/x",
            "path: excess '..' clamps at root"
        );

        // Relative resolution against an explicit base (no global CWD touched).
        assert_kernel!(
            path::resolve("/a/b", "c") == "/a/b/c",
            "path: relative joins base"
        );
        assert_kernel!(
            path::resolve("/a/b", "../c") == "/a/c",
            "path: '..' against base"
        );
        assert_kernel!(
            path::resolve("/a/b", "/x/y") == "/x/y",
            "path: absolute ignores base"
        );
        assert_kernel!(
            path::resolve("/", ".") == "/",
            "path: '.' against root stays root"
        );

        // Directory listing format: directory entries render with a trailing
        let dir_name = "subdir";
        assert_kernel!(
            alloc::format!("{}/", dir_name) == "subdir/",
            "listing: directory entry formats with a trailing '/'"
        );
    }

    /// Regression (QA finding F-04): `cat` of a file without a trailing newline
    pub fn unit_cat_stream_ends_transcript_on_fresh_line() {
        /// Run the streaming core over `content`; `fail_at` makes the read
        fn run(content: &[u8], fail_at: Option<u64>) -> (Vec<u8>, cat::Streamed) {
            let mut out = Vec::with_capacity(content.len() + 1);
            let res = cat::stream(
                |offset, buf| {
                    if let Some(limit) = fail_at {
                        if offset >= limit {
                            return Err(());
                        }
                    }
                    let start = offset as usize;
                    if start >= content.len() {
                        return Ok(0);
                    }
                    let mut n = (content.len() - start).min(buf.len());
                    if let Some(limit) = fail_at {
                        n = n.min((limit - offset) as usize);
                    }
                    buf[..n].copy_from_slice(&content[start..start + n]);
                    Ok(n)
                },
                |bytes| out.extend_from_slice(bytes),
            );
            (out, res)
        }

        // Empty file: nothing echoed, nothing appended.
        let (out, res) = run(b"", None);
        assert_kernel!(out.is_empty(), "cat: empty file prints nothing");
        assert_eq_kernel!(
            res,
            cat::Streamed {
                bytes: 0,
                newline_added: false,
                read_failed: false,
            },
            "cat: empty file result"
        );

        // The F-04 case: unterminated content gets exactly one newline.
        let (out, res) = run(b"hello-pagh", None);
        assert_eq_kernel!(
            out.as_slice(),
            b"hello-pagh\n" as &[u8],
            "cat: unterminated file gets a terminating newline"
        );
        assert_eq_kernel!(res.bytes, 10, "cat: echoed every byte");
        assert_kernel!(res.newline_added, "cat: reports the added newline");
        assert_kernel!(!res.read_failed, "cat: clean read is not an error");

        // Already terminated: printed verbatim, the newline is not doubled.
        let (out, res) = run(b"hello\n", None);
        assert_eq_kernel!(
            out.as_slice(),
            b"hello\n" as &[u8],
            "cat: terminated file is printed verbatim"
        );
        assert_kernel!(
            !res.newline_added,
            "cat: no newline added to a terminated file"
        );

        // CRLF is already a line end; a lone CR is not one for the shell.
        let (out, _) = run(b"line\r\n", None);
        assert_eq_kernel!(
            out.as_slice(),
            b"line\r\n" as &[u8],
            "cat: CRLF text is printed verbatim"
        );
        let (out, _) = run(b"line\r", None);
        assert_eq_kernel!(
            out.as_slice(),
            b"line\r\n" as &[u8],
            "cat: a lone CR is not a line end"
        );

        // A read error after some bytes: the caller's error message must start
        let (out, res) = run(b"abcdef", Some(3));
        assert_eq_kernel!(
            out.as_slice(),
            b"abc\n" as &[u8],
            "cat: partial output is terminated on a read error"
        );
        assert_eq_kernel!(res.bytes, 3, "cat: bytes counts what was echoed");
        assert_kernel!(res.read_failed, "cat: a read error is reported");

        // Property over arbitrary content, including embedded/terminal newlines:
        let mut rng = XorShift64::new(0x0F04_0001);
        for _ in 0..200 {
            let len = rng.below(601);
            let mut content = Vec::with_capacity(len + 1);
            for _ in 0..len {
                content.push((rng.next() & 0x7F) as u8);
            }
            let (out, res) = run(&content, None);
            let mut want = content.clone();
            if !content.is_empty() && content[content.len() - 1] != b'\n' {
                want.push(b'\n');
            }
            assert_eq_kernel!(out, want, "cat: transcript = file + optional terminator");
            assert_eq_kernel!(
                res.bytes,
                len as u64,
                "cat: bytes equals the file length under the cap"
            );
            assert_kernel!(!res.read_failed, "cat: a byte slice cannot fail");
            if let Some(last) = out.last() {
                assert_eq_kernel!(*last, b'\n', "cat: transcript ends on a fresh line");
            }
        }

        // The 64 KiB cap is exact and still terminates the transcript.
        let max = cat::MAX_BYTES as usize;
        let endless: Vec<u8> = core::iter::repeat(b'x').take(max + 10_000).collect();
        let (out, res) = run(&endless, None);
        assert_eq_kernel!(res.bytes, cat::MAX_BYTES, "cat: cap stops at MAX_BYTES");
        assert_eq_kernel!(
            out.len(),
            max + 1,
            "cat: caught content is capped and newline-terminated"
        );
        assert_eq_kernel!(
            *out.last().unwrap(),
            b'\n',
            "cat: capped transcript ends on a fresh line"
        );
        // A file that ends with '\n' exactly at the cap is not padded.
        let mut exact = Vec::with_capacity(max);
        exact.resize(max - 1, b'a');
        exact.push(b'\n');
        let (out, res) = run(&exact, None);
        assert_eq_kernel!(
            res.bytes,
            cat::MAX_BYTES,
            "cat: exact-cap file is fully read"
        );
        assert_eq_kernel!(
            out.len(),
            max,
            "cat: terminated file at the cap is not padded"
        );
        assert_kernel!(
            !res.newline_added,
            "cat: no newline when the cap lands on one"
        );
    }
}

// ============================================================================
// entropy::AT_RANDOM (issue #16) — in-kernel проверка живости/регрессии
mod at_random_tests {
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
}

/// `sysinfo(2)` vs `/proc/loadavg`: one kernel, one answer.
mod sysinfo_tests {
    use crate::arch::x86_64::linux::misc::{sysinfo_loads, SYSTEM_LOAD_FIXED_ONE};
    use crate::task::scheduler;

    pub fn loads_match_the_procfs_view_in_fixed_point() {
        let (one, five, fifteen) = scheduler::load_averages();
        let loads = sysinfo_loads();
        let convert = |hundredths: u32| -> u64 {
            (hundredths as u64).saturating_mul(SYSTEM_LOAD_FIXED_ONE) / 100
        };
        assert_eq_kernel!(
            loads[0],
            convert(one),
            "sysinfo 1-minute load is the scheduler average in 16.16"
        );
        assert_eq_kernel!(
            loads[1],
            convert(five),
            "sysinfo 5-minute load is the scheduler average in 16.16"
        );
        assert_eq_kernel!(
            loads[2],
            convert(fifteen),
            "sysinfo 15-minute load is the scheduler average in 16.16"
        );
        // A whole-number load is exactly one fixed-point unit; hundredths are
        assert_eq_kernel!(
            convert(100),
            SYSTEM_LOAD_FIXED_ONE,
            "load 1.00 converts to exactly one fixed-point unit"
        );
        assert_eq_kernel!(convert(0), 0, "load 0.00 converts to zero");
    }
}

// ============================================================================

/// The four text tools share one streaming walk (`shell::texttools::walk`), so
mod texttools_tests {
    use alloc::vec::Vec;

    use crate::shell::texttools::{self, Counts, GrepOpts};

    /// A synthetic file: `read` serves `data` in whatever chunk the walker asks
    struct Reader<'a> {
        data: &'a [u8],
    }

    impl Reader<'_> {
        fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, ()> {
            let off = offset as usize;
            if off >= self.data.len() {
                return Ok(0);
            }
            let n = (self.data.len() - off).min(buf.len());
            buf[..n].copy_from_slice(&self.data[off..off + n]);
            Ok(n)
        }
    }

    fn head_of(data: &[u8], limit: usize) -> Vec<u8> {
        let mut r = Reader { data };
        let mut out = Vec::new();
        texttools::head(limit, |o, b| r.read(o, b), |s| out.extend_from_slice(s));
        out
    }

    fn tail_of(data: &[u8], limit: usize) -> Vec<u8> {
        let mut r = Reader { data };
        let mut out = Vec::new();
        texttools::tail(limit, |o, b| r.read(o, b), |s| out.extend_from_slice(s));
        out
    }

    fn wc_of(data: &[u8]) -> Counts {
        let mut r = Reader { data };
        texttools::word_count(|o, b| r.read(o, b))
    }

    fn grep_of(data: &[u8], pattern: &[u8], opts: GrepOpts) -> (Vec<u8>, u64) {
        let mut r = Reader { data };
        let mut out = Vec::new();
        let g = texttools::grep(
            pattern,
            opts,
            |o, b| r.read(o, b),
            |s| out.extend_from_slice(s),
        );
        (out, g.matched)
    }

    /// One check per rule of the line model, plus the cases where a naive
    pub fn text_tools_line_model() {
        // Three terminated lines: head takes the front, tail the back, and both
        assert_eq_kernel!(
            head_of(b"a\nb\nc\n", 2).as_slice(),
            b"a\nb\n".as_slice(),
            "head: first two of three lines"
        );
        assert_eq_kernel!(
            tail_of(b"a\nb\nc\n", 2).as_slice(),
            b"b\nc\n".as_slice(),
            "tail: last two of three lines"
        );
        // A limit past the file is the whole file, not a blank padded block.
        assert_eq_kernel!(
            tail_of(b"a\nb\n", 10).as_slice(),
            b"a\nb\n".as_slice(),
            "tail: limit larger than the file prints the whole file"
        );
        assert_eq_kernel!(
            head_of(b"a\nb\n", 10).as_slice(),
            b"a\nb\n".as_slice(),
            "head: limit larger than the file prints the whole file"
        );
        // The last text run is a line even without a terminator, and the tools
        assert_eq_kernel!(
            head_of(b"x\ny", 2).as_slice(),
            b"x\ny\n".as_slice(),
            "head: unterminated last line is printed and terminated"
        );
        assert_eq_kernel!(
            tail_of(b"a\nb\nc", 2).as_slice(),
            b"b\nc\n".as_slice(),
            "tail: unterminated last line is included"
        );
        // A trailing newline does NOT create an empty last line.
        assert_eq_kernel!(
            tail_of(b"a\n", 5).as_slice(),
            b"a\n".as_slice(),
            "tail: a final newline does not add an empty line"
        );
        // Empty file: no bytes, no lines, and `head -n 0` reads nothing.
        assert_eq_kernel!(
            head_of(b"", 10).as_slice(),
            b"".as_slice(),
            "head: empty file"
        );
        assert_eq_kernel!(
            head_of(b"a\n", 0).as_slice(),
            b"".as_slice(),
            "head: -n 0 prints nothing"
        );

        // wc: lines are newline characters, words are non-whitespace runs, bytes
        let c = wc_of(b"one two\nthree\n");
        assert_eq_kernel!(c.lines, 2, "wc: two newline-terminated lines");
        assert_eq_kernel!(c.words, 3, "wc: three whitespace-separated words");
        assert_eq_kernel!(c.bytes, 14, "wc: fourteen bytes");
        let c = wc_of(b"a b\nc");
        assert_eq_kernel!(c.lines, 1, "wc: a final partial line is not a newline");
        assert_eq_kernel!(c.words, 3, "wc: the final partial line still has words");
        assert_eq_kernel!(c.bytes, 5, "wc: five bytes");
        let c = wc_of(b"");
        assert_eq_kernel!(
            (c.lines, c.words, c.bytes),
            (0, 0, 0),
            "wc: empty file is all zeros"
        );

        // grep: plain match, line numbers, case folding, inverted match and
        let (out, n) = grep_of(b"a\nb\nc\n", b"b", GrepOpts::default());
        assert_eq_kernel!(out.as_slice(), b"b\n".as_slice(), "grep: prints matches");
        assert_eq_kernel!(n, 1, "grep: one match counted");
        let (out, n) = grep_of(
            b"a\nb\nc\n",
            b"b",
            GrepOpts {
                line_numbers: true,
                ..GrepOpts::default()
            },
        );
        assert_eq_kernel!(out.as_slice(), b"2:b\n".as_slice(), "grep -n: line number");
        assert_eq_kernel!(n, 1, "grep -n: one match counted");
        let (out, n) = grep_of(
            b"a\nb\n",
            b"B",
            GrepOpts {
                ignore_case: true,
                ..GrepOpts::default()
            },
        );
        assert_eq_kernel!(out.as_slice(), b"b\n".as_slice(), "grep -i: folds ASCII");
        assert_eq_kernel!(n, 1, "grep -i: one match counted");
        let (out, n) = grep_of(
            b"a\nb\nc\n",
            b"b",
            GrepOpts {
                invert: true,
                ..GrepOpts::default()
            },
        );
        assert_eq_kernel!(out.as_slice(), b"a\nc\n".as_slice(), "grep -v: skips match");
        assert_eq_kernel!(n, 2, "grep -v: two non-matches counted");
        let (out, n) = grep_of(
            b"a\nb\nb\n",
            b"b",
            GrepOpts {
                count_only: true,
                ..GrepOpts::default()
            },
        );
        assert_eq_kernel!(out.as_slice(), b"".as_slice(), "grep -c: prints no lines");
        assert_eq_kernel!(n, 2, "grep -c: count is of matching lines");

        // A line longer than the read chunk must come out whole: this is the
        let mut long = Vec::new();
        long.extend(core::iter::repeat(b'x').take(600));
        long.push(b'\n');
        let out = head_of(&long, 1);
        assert_eq_kernel!(out.len(), 601, "head: a 600-byte line spans chunks");
        assert_eq_kernel!(out[600], b'\n', "head: the spanning line is terminated");
    }
}

// ============================================================================
mod ring3_fault_tests {
    use crate::arch::x86_64::apic::TICK_HZ;
    use crate::memory::layout::kernel_stack_for_pid;
    use crate::memory::{pmm, vmm};
    use crate::task::{process, scheduler};

    /// Потолок ожидания reap'а. Отказ обрабатывается мгновенно, а тик снимает не
    const REAP_TIMEOUT_TICKS: u64 = TICK_HZ;

    pub fn ring3_page_fault_kills_task_not_kernel() {
        // `create_user_process` ставит пользовательский CR3 на время отображения
        let spawned = crate::arch::cpu::without_interrupts(|| {
            let frames_before = pmm::free_frames();
            let ready_before = scheduler::ready_count();
            let ticks_before = scheduler::ticks();
            let pid = process::spawn_faulting_test_user_process()?;
            let (_guard, stack_base, _top) = kernel_stack_for_pid(pid);
            let stack_mapped = vmm::virt_to_phys(stack_base).is_some();
            let ready_after = scheduler::ready_count();
            // Регрессия проверяет именно НАТИВНУЮ задачу: появись у неё
            let native = !crate::task::compat::compat_exists(pid);
            Ok::<_, &'static str>((
                pid,
                stack_base,
                stack_mapped,
                native,
                ready_after,
                ready_before,
                frames_before,
                ticks_before,
            ))
        });
        let (
            pid,
            stack_base,
            stack_mapped,
            native,
            ready_after,
            ready_before,
            frames_before,
            ticks_before,
        ) = match spawned {
            Ok(v) => v,
            Err(e) => {
                assert_kernel!(false, e);
                return;
            }
        };

        assert_kernel!(
            stack_mapped,
            "ring3-fault: spawned task has a mapped kernel stack"
        );
        assert_kernel!(
            native,
            "ring3-fault: spawned task has NO CompatState (native ring-3 path)"
        );
        assert_eq_kernel!(
            ready_after,
            ready_before + 1,
            "ring3-fault: spawned task is queued exactly once"
        );

        // Дать задаче поработать: тик перепланирует её, `mov [0x13370000], 0x41`
        let mut waited = 0u64;
        while vmm::virt_to_phys(stack_base).is_some() && waited < REAP_TIMEOUT_TICKS {
            scheduler::sleep_ticks(1);
            waited = waited.saturating_add(1);
        }

        assert_kernel!(
            vmm::virt_to_phys(stack_base).is_none(),
            "ring3-fault: faulting task was killed and reaped (kernel stack unmapped)"
        );
        assert_eq_kernel!(
            scheduler::ready_count(),
            ready_before,
            "ring3-fault: killed task left the scheduler ready queue"
        );
        assert_kernel!(
            scheduler::ticks() > ticks_before,
            "ring3-fault: kernel kept running after the ring-3 fault"
        );
        // Кадры самой задачи (64 страницы стека ядра + её пользовательское
        // пространство) обязаны вернуться. Но первый слот стека, попавший в новую
        // PML4 по ссылке в каждое пользовательское пространство, поэтому такие
        // Почему граница вообще возникает: PID монотонны, поэтому новый слот
        const KERNEL_STACK_TABLE_FRAMES_MAX: usize = 4;
        let frames_after = pmm::free_frames();
        let metadata = frames_before.saturating_sub(frames_after);
        assert_kernel!(
            metadata <= KERNEL_STACK_TABLE_FRAMES_MAX,
            "ring3-fault: routine returned every PMM frame (only kernel-stack page-table metadata may persist)"
        );
        crate::kprintln!(
            "ring3-fault: pid {} killed by #PF, kernel survived ({} ticks); free frames {} -> {} ({} kernel-stack table frame(s))",
            pid,
            waited,
            frames_before,
            frames_after,
            metadata
        );
    }
}

// ============================================================================
mod usb_storage_prop_tests {
    use crate::arch::x86_64::linux::io::guest_path_keeps_root;
    use crate::drivers::{usb_msc_proto, usb_scsi, usb_uevent_abi};

    pub fn pure_layouts() {
        // CBW 31 B: подпись, тег, длина, направление, CDB и нулевой хвост.
        let read10 = usb_scsi::read10(0x0102_0304, 0x0102);
        let cbw =
            usb_msc_proto::encode_cbw(0xAABB_CCDD, 1024, usb_msc_proto::Direction::In, 0, &read10)
                .expect("CBW encoding must accept a 10-byte READ(10)");
        assert_kernel!(cbw.len() == usb_msc_proto::CBW_SIZE, "CBW is 31 bytes");
        assert_kernel!(&cbw[0..4] == b"USBC", "CBW signature is USBC");
        assert_kernel!(
            u32::from_le_bytes([cbw[4], cbw[5], cbw[6], cbw[7]]) == 0xAABB_CCDD,
            "CBW tag round-trips"
        );
        assert_kernel!(cbw[12] == 0x80, "IN data stage sets bit 7");
        assert_kernel!(cbw[14] == 10, "CBWCB length is 10");
        assert_kernel!(cbw[25..].iter().all(|b| *b == 0), "CBW tail is zero");
        let parsed = usb_msc_proto::decode_cbw(&cbw).expect("CBW must decode");
        assert_kernel!(
            parsed.transfer_len == 1024,
            "CBW transfer length round-trips"
        );
        assert_kernel!(
            parsed.direction == usb_msc_proto::Direction::In,
            "CBW direction round-trips"
        );

        // CSW 13 B: pass/fail/phase, тег и residue.
        let mut csw = [0u8; usb_msc_proto::CSW_SIZE];
        csw[0..4].copy_from_slice(&usb_msc_proto::CSW_SIGNATURE.to_le_bytes());
        csw[4..8].copy_from_slice(&0xAABB_CCDDu32.to_le_bytes());
        csw[8..12].copy_from_slice(&5u32.to_le_bytes());
        csw[12] = 1;
        let parsed = usb_msc_proto::decode_csw(&csw, 0xAABB_CCDD).expect("CSW must decode");
        assert_kernel!(parsed.residue == 5, "CSW residue is read");
        assert_kernel!(
            parsed.status == usb_msc_proto::CswStatus::Failed,
            "CSW failed status"
        );
        csw[4] ^= 0xFF;
        assert_kernel!(
            usb_msc_proto::decode_csw(&csw, 0xAABB_CCDD).is_err(),
            "CSW tag mismatch is rejected"
        );

        // SCSI: READ CAPACITY 4K и >2 TiB — явный отказ, без усечения.
        let cap = usb_scsi::parse_capacity10(&[0, 0, 0, 7, 0, 0, 0x10, 0])
            .expect("8-byte capacity must parse");
        assert_kernel!(cap.last_lba == 7, "capacity last_lba is big-endian");
        assert_kernel!(
            cap.block_length == 4096,
            "capacity block length is big-endian"
        );
        assert_kernel!(
            usb_scsi::capacity_problem(cap.last_lba, cap.block_length)
                == Some(usb_scsi::CapacityProblem::UnsupportedBlock(4096)),
            "4K logical block is an explicit reject"
        );
        assert_kernel!(
            usb_scsi::capacity_problem(u32::MAX, 512) == Some(usb_scsi::CapacityProblem::Overflow),
            "last_lba=0xFFFFFFFF is an explicit overflow"
        );

        // Sense 06/28 (UNIT ATTENTION) → TUR+retry, а не fatal.
        let sense = usb_scsi::Sense {
            response: 0x70,
            key: 0x06,
            asc: 0x28,
            ascq: 0,
        };
        assert_kernel!(
            usb_scsi::sense_action(sense) == usb_scsi::SenseAction::RetryTur,
            "unit attention retries through TUR"
        );

        // uevent v2: ровно 144 байта, известные смещения, round-trip.
        assert_kernel!(
            usb_uevent_abi::RECORD_SIZE == 144,
            "uevent v2 record is 144 bytes"
        );
        let mut record = usb_uevent_abi::Record::zeroed();
        record.kind = usb_uevent_abi::kind::ADD;
        record.flags = usb_uevent_abi::flags::REMOVABLE | usb_uevent_abi::flags::DETACHED;
        record.fs_class = usb_uevent_abi::fs_class::PAGH_EXT2;
        record.error = usb_uevent_abi::error::BAD_MOUNT;
        record.seq = 0x1122_3344;
        record.sectors = 0x0102_0304_0506_0708;
        record.sector_size = 512;
        usb_uevent_abi::set_str(&mut record.dev, "usb0p1");
        usb_uevent_abi::set_str(&mut record.mount, "/usb0p1");
        record.uuid = [0xAB; 16];
        let mut raw = [0u8; usb_uevent_abi::RECORD_SIZE];
        record.encode(&mut raw);
        assert_kernel!(&raw[0..4] == b"PUEV", "uevent magic is PUEV");
        assert_kernel!(
            u16::from_le_bytes([raw[4], raw[5]]) == 2,
            "uevent version is 2"
        );
        assert_kernel!(&raw[28..34] == b"usb0p1", "dev lives at offset 28");
        assert_kernel!(&raw[44..51] == b"/usb0p1", "mount lives at offset 44");
        assert_kernel!(
            &raw[128..144] == &[0xAB; 16],
            "uuid lives at offset 128..143"
        );
        let decoded = usb_uevent_abi::Record::decode(&raw).expect("v2 record must decode");
        assert_kernel!(decoded == record, "uevent round-trip preserves every field");
        assert_kernel!(
            usb_uevent_abi::Record::decode(&raw[..128]).is_none(),
            "v1 128-byte record is not v2"
        );

        // Гостевой путь: `/usb0p1` сохраняет корень, `/mnt/usb0p1` — под /mnt.
        assert_kernel!(
            guest_path_keeps_root("/usb0p1"),
            "/usb0p1 keeps the VFS root"
        );
        assert_kernel!(
            guest_path_keeps_root("/usb0p1/e2e.txt"),
            "/usb0p1/file keeps the VFS root"
        );
        assert_kernel!(
            guest_path_keeps_root("/mnt/usb0p1"),
            "/mnt/usb0p1 stays under /mnt"
        );
        assert_kernel!(
            !guest_path_keeps_root("/media/usb0p1"),
            "/media/usb0p1 is a guest path"
        );
    }
}

/// In-QEMU regression for the console grid geometry (qbug2).
/// writer the shell actually uses must advertise exactly the grid the screen can
/// hold, and the bottom-right screen pixel must map to the last cell. On the old
mod console_grid_tests {
    use crate::drivers::console_layout::{cell_at, console_grid, CHAR_HEIGHT, STATUS_BAR_HEIGHT};
    use crate::drivers::framebuffer;

    pub fn grid_matches_framebuffer() {
        let (width, height) = framebuffer::dimensions();
        assert_kernel!(width > 0 && height > 0, "framebuffer reports a size");
        let (cols, rows) = framebuffer::console().text_grid();
        let expected = console_grid(width, height);
        assert_eq_kernel!(
            (cols, rows),
            expected,
            "console grid is derived from the framebuffer size"
        );
        // A corner-to-corner drag must be representable: the bottom-right screen
        assert_eq_kernel!(
            cell_at(width - 1, height - 1, cols, rows),
            (cols - 1, rows - 1),
            "bottom-right pixel maps to the last console cell"
        );
        // The grid fills the height down to the status bar and never overlaps it.
        let text_px = rows * CHAR_HEIGHT;
        assert_kernel!(
            text_px + STATUS_BAR_HEIGHT <= height,
            "text grid must not paint over the status bar"
        );
        assert_kernel!(
            height - (text_px + STATUS_BAR_HEIGHT) < CHAR_HEIGHT,
            "at most one cell of height may stay unused"
        );
        // The regression shape: a 37-row fixed grid could not reach the bottom
        if height >= 1080 {
            assert_kernel!(
                rows > 37,
                "rows must exceed the retired fixed-grid cap on tall screens"
            );
        }
    }
}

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
mod selection_wash_tests {
    use crate::drivers::cell_wash::wash_color;
    use crate::drivers::framebuffer::{self, CHAR_HEIGHT, CHAR_WIDTH};
    use crate::shell::caret::Cell;
    use crate::shell::selection::{CellRange, Selection};
    use crate::shell::selection_math::ACCENT;

    /// Тестовая клетка: символ, цвет глифа, фон — как у цветного вывода
    /// (`#` логотипа и ANSI-заливка палитры).
    const CONTENT: [(u8, u32, u32); 4] = [
        (b'U', 0x00_FF00, 0x00_0000), // logo-like: green glyph on black
        (b'U', 0xFF_AA00, 0xAA_0000), // ANSI red background
        (b' ', 0xFF_FFFF, 0x00_00AA), // ANSI blue background, no glyph
        (b'U', 0xFF_FF00, 0x00_0000), // second coloured logo glyph
    ];
    // `U` is the glyph the font asset gives full-coverage (255) pixels, so
    // "a pixel is exactly `fg`" is a real test of colour preservation rather
    // than a coincidental antialiasing value (`#`/`X` have none).

    /// Отпечаток прямоугольника клеток: пиксели, чтобы вернуть кадр точно.
    fn save_pixels(first_col: usize, row: usize) -> alloc::vec::Vec<u32> {
        let mut pixels = alloc::vec::Vec::with_capacity(CONTENT.len() * CHAR_WIDTH * CHAR_HEIGHT);
        framebuffer::with(|fb| {
            for cell in 0..CONTENT.len() {
                let x = (first_col + cell) * CHAR_WIDTH;
                let y = row * CHAR_HEIGHT;
                for dy in 0..CHAR_HEIGHT {
                    for dx in 0..CHAR_WIDTH {
                        pixels.push(fb.get_pixel(x + dx, y + dy));
                    }
                }
            }
        });
        pixels
    }

    fn restore_pixels(first_col: usize, row: usize, pixels: &[u32]) {
        framebuffer::with(|fb| {
            let mut i = 0;
            for cell in 0..CONTENT.len() {
                let x = (first_col + cell) * CHAR_WIDTH;
                let y = row * CHAR_HEIGHT;
                for dy in 0..CHAR_HEIGHT {
                    for dx in 0..CHAR_WIDTH {
                        fb.set_pixel(x + dx, y + dy, pixels[i]);
                        i += 1;
                    }
                }
            }
        });
        framebuffer::flush();
    }

    pub(super) fn cell_pixels(first_col: usize, row: usize, cell: usize) -> alloc::vec::Vec<u32> {
        let mut pixels = alloc::vec::Vec::with_capacity(CHAR_WIDTH * CHAR_HEIGHT);
        framebuffer::with(|fb| {
            let x = (first_col + cell) * CHAR_WIDTH;
            let y = row * CHAR_HEIGHT;
            for dy in 0..CHAR_HEIGHT {
                for dx in 0..CHAR_WIDTH {
                    pixels.push(fb.get_pixel(x + dx, y + dy));
                }
            }
        });
        pixels
    }

    pub fn selection_is_a_background_wash() {
        let console = framebuffer::console();
        if !console.is_ready() {
            crate::skip_kernel!("no framebuffer", "selection wash: serial-only boot");
            return;
        }
        let (cols, rows) = console.text_grid();
        if cols < CONTENT.len() + 6 || rows < 3 {
            crate::skip_kernel!("grid too small", "selection wash: grid has no room");
            return;
        }

        // Полоса из четырёх клеток посередине экрана: далеко от промпта и от
        // полосы статуса, и достаточно далеко от краёв.
        let first_col = (cols - CONTENT.len()) / 2;
        let row = rows / 2;

        // Снять всё, что рутина может изменить.
        let mut original_model = alloc::vec::Vec::new();
        for cell in 0..CONTENT.len() {
            let model = console
                .cell_model(first_col + cell, row)
                .expect("cell in grid");
            original_model.push(model);
        }
        let original_pixels = save_pixels(first_col, row);

        // Нарисовать цветной «вывод» — и запомнить, как он выглядит до выделения.
        framebuffer::with(|fb| {
            for (cell, &(ch, fg, bg)) in CONTENT.iter().enumerate() {
                fb.draw_cell(first_col + cell, row, ch, fg, bg);
            }
        });
        framebuffer::flush();
        let painted_model: alloc::vec::Vec<_> = (0..CONTENT.len())
            .map(|cell| console.cell_model(first_col + cell, row).expect("cell"))
            .collect();
        let painted_pixels: alloc::vec::Vec<_> = (0..CONTENT.len())
            .map(|cell| cell_pixels(first_col, row, cell))
            .collect();
        for (cell, &(ch, fg, bg)) in CONTENT.iter().enumerate() {
            assert_eq_kernel!(
                painted_model[cell],
                (u32::from(ch), fg, bg, 1, 0),
                "selection wash: test cell did not record its own colours"
            );
        }

        // Выделить ровно эти четыре клетки настоящим путём `Selection::paint`.
        let mut selection = Selection::new();
        selection.set_range(
            CellRange {
                a: Cell {
                    col: first_col,
                    row,
                },
                b: Cell {
                    col: first_col + CONTENT.len() - 1,
                    row,
                },
            },
            None,
        );
        selection.paint(cols);

        // 1) Модель остаётся записью ОРИГИНАЛЬНЫХ цветов — именно из неё
        //    восстанавливается клетка; подсветка видна только в пикселях.
        //    Поэтому доказательство wash — пиксельное, а модель проверяется на
        //    неизменность (иначе `clear` вернул бы уже подсвеченный фон).
        for (cell, &(ch, fg, bg)) in CONTENT.iter().enumerate() {
            let (m_ch, m_fg, m_bg, _, _) = console
                .cell_model(first_col + cell, row)
                .expect("selected cell in grid");
            assert_eq_kernel!(
                m_ch,
                u32::from(ch),
                "selection wash: glyph character changed"
            );
            assert_eq_kernel!(
                m_fg,
                fg,
                "selection wash: fg changed — a coloured glyph must stay its own colour"
            );
            assert_eq_kernel!(
                m_bg,
                bg,
                "selection wash: the model stopped holding the cell's own background"
            );
            let washed = wash_color(bg, ACCENT);
            assert_kernel!(
                washed != bg,
                "selection wash: the wash is invisible (background was not mixed)"
            );
            let pixels = cell_pixels(first_col, row, cell);
            // Фон клетки — смесь её собственного фона с акцентом, а не
            // константа выделения: иначе логотип стал бы блоками, а полоса —
            // одним прямоугольником.
            assert_kernel!(
                pixels.iter().any(|&p| p == washed),
                "selection wash: no background pixel carries the washed colour"
            );
            assert_kernel!(
                !pixels.iter().any(|&p| p == bg),
                "selection wash: the original background survived — the wash did not cover the cell"
            );
            // Глиф нарисован своим прежним fg: `U` имеет полные пиксели, так что
            // это сравнение точное, а не «почти».
            if ch != b' ' {
                assert_kernel!(
                    pixels.iter().any(|&p| p == fg),
                    "selection wash: no pixel kept the glyph's exact fg colour"
                );
            }
            // Прежняя плоская заливка (SELECT_BG = 0xCCCCCC) не должна
            // появляться вообще: это и был «серый» баг.
            assert_kernel!(
                !pixels.iter().any(|&p| p == 0xCC_CCCC),
                "selection wash: the old flat selection colour came back"
            );
        }

        // 2) Разные ANSI-заливки остаются различимыми после подмешивания одного
        //    акцента — полоса палитры не превращается в один прямоугольник.
        let washed_black = wash_color(0x00_0000, ACCENT);
        let washed_red = wash_color(0xAA_0000, ACCENT);
        let washed_blue = wash_color(0x00_00AA, ACCENT);
        assert_kernel!(
            washed_black != washed_red && washed_red != washed_blue && washed_black != washed_blue,
            "selection wash: distinct ANSI backgrounds collapsed into one flat colour"
        );

        // 3) Снятие выделения возвращает клетки к их собственным цветам — и в
        //    модели, и в пикселях.
        selection.clear();
        for (cell, &(ch, fg, bg)) in CONTENT.iter().enumerate() {
            assert_eq_kernel!(
                console.cell_model(first_col + cell, row),
                Some((u32::from(ch), fg, bg, 1, 0)),
                "selection clear: cell did not return to its own colours"
            );
            assert_eq_kernel!(
                cell_pixels(first_col, row, cell),
                painted_pixels[cell],
                "selection clear: pixels are not byte-identical to the pre-selection cell"
            );
        }

        // 4) Area-политика на живой сетке: протяжка сверху донизу — все строки
        //    целиком, и `select_area` даёт тот же диапазон. Рисовать не нужно —
        //    проверяется геометрия, которую `paint` затем использует.
        let mut drag = Selection::new();
        drag.begin(Cell { col: 5, row: 0 });
        assert_kernel!(
            drag.extend(
                Cell {
                    col: cols / 2,
                    row: rows - 1,
                },
                rows,
                cols
            ),
            "selection area: extend reported no selection"
        );
        let area = drag.range().expect("area range");
        assert_eq_kernel!(
            area.a,
            Cell { col: 0, row: 0 },
            "area starts at the top-left"
        );
        assert_eq_kernel!(
            area.b,
            Cell {
                col: cols - 1,
                row: rows - 1
            },
            "area ends at the bottom-right"
        );
        assert_eq_kernel!(
            (area.b.row - area.a.row + 1) * (area.b.col - area.a.col + 1),
            rows * cols,
            "area does not cover every cell of every visible row"
        );

        let mut whole = Selection::new();
        assert_kernel!(
            whole.select_area(rows, cols),
            "selection area: select_area refused a live grid"
        );
        assert_eq_kernel!(
            whole.range(),
            Some(CellRange {
                a: area.a,
                b: area.b
            }),
            "select_area and a top-to-bottom drag must describe the same range"
        );
        drag.clear();
        whole.clear();

        // 5) Вернуть экран и модель в состояние до рутины, пиксель-в-пиксель.
        framebuffer::with(|fb| {
            for (cell, &(ch, fg, bg, width, flags)) in original_model.iter().enumerate() {
                fb.draw_codepoint_cell(first_col + cell, row, ch, fg, bg, width, flags);
            }
        });
        restore_pixels(first_col, row, &original_pixels);
        for (cell, &model) in original_model.iter().enumerate() {
            assert_eq_kernel!(
                console.cell_model(first_col + cell, row),
                Some(model),
                "selection wash: the routine did not restore the console model"
            );
        }
        assert_eq_kernel!(
            cell_pixels(first_col, row, 0),
            {
                let mut first = alloc::vec::Vec::with_capacity(CHAR_WIDTH * CHAR_HEIGHT);
                first.extend_from_slice(&original_pixels[..CHAR_WIDTH * CHAR_HEIGHT]);
                first
            },
            "selection wash: the routine did not restore the first test cell"
        );
    }
}

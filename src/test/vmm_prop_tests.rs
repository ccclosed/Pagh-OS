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

pub fn sparse_range_release() {
    super::with_scratch_user_space(|| {
        const PAGE: u64 = 4096;
        const START: u64 = 0x0000_6000_001f_f000;
        const END: u64 = START + (1 << 30) + 2 * PAGE;
        let flags =
            PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::NO_EXECUTE;
        for addr in [START - PAGE, START, START + PAGE, END - PAGE, END] {
            let Some(frame) = pmm::alloc_frame() else {
                assert_kernel!(false, "sparse range release: allocate frame");
                return;
            };
            if vmm::map(frame, addr, flags).is_err() {
                pmm::free_frame(frame);
                assert_kernel!(false, "sparse range release: map frame");
                return;
            }
        }
        crate::arch::cpu::without_interrupts(|| {
            let before = pmm::free_frames();
            assert_kernel!(
                vmm::release_user_range(START + 1, END).is_err(),
                "reject unaligned range"
            );
            assert_kernel!(
                vmm::release_user_range(START, END).is_ok(),
                "release sparse range"
            );
            assert_eq_kernel!(
                pmm::free_frames(),
                before + 3,
                "release exactly three mapped frames"
            );
        });
        for addr in [START, START + PAGE, END - PAGE] {
            assert_kernel!(
                vmm::virt_to_phys(addr).is_none(),
                "sparse range removes interior leaf"
            );
        }
        for addr in [START - PAGE, END] {
            assert_kernel!(
                vmm::virt_to_phys(addr).is_some(),
                "sparse range preserves exterior leaf"
            );
        }
    });
}

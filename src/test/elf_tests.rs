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
                let released = crate::task::scheduler::drop_exclusive_user_space(proc.pml4_phys);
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

/// Смещённый LOAD: префикс, целая страница файла, неполный хвост и целая BSS.
pub fn linux_load_bytes() {
    use crate::memory::{pmm, vmm};
    use x86_64::structures::paging::PageTableFlags as F;
    let mut d = make_elf(0x400080);
    d.resize(8192 + 19, 0xa5);
    d[68..72].copy_from_slice(&5u32.to_le_bytes());
    d[72..80].copy_from_slice(&128u64.to_le_bytes());
    d[80..88].copy_from_slice(&0x400080u64.to_le_bytes());
    d[96..104].copy_from_slice(&(8192u64 + 19 - 128).to_le_bytes());
    d[104..112].copy_from_slice(&(16384u64 - 128).to_le_bytes());
    crate::arch::cpu::without_interrupts(|| {
        let before = pmm::free_frames();
        use crate::{
            arch::x86_64::linux::{self, mem::VmRegionSet, mem_sys},
            sync::spinlock::Spinlock,
            task::{compat, fd::FdTable, scheduler},
        };
        use alloc::sync::Arc;
        let mut vm = VmRegionSet::new(0, 0);
        let Ok(image) = ElfLoader::load_linux(&mut vm, Arc::new(d.clone()), "/test", 1) else {
            assert_kernel!(false, "linux ELF: load unaligned segment");
            return;
        };
        let old = vmm::current_pml4_phys();
        let pid = scheduler::current_pid();
        let saved = compat::remove_compat(pid);
        let mut cs = compat::CompatState::new(
            FdTable::with_standard_streams(),
            Arc::new(Spinlock::new(vm)),
            pid,
        );
        cs.pml4 = image.pml4_phys;
        compat::install_compat(pid, cs);
        // SAFETY: свежий PML4 с общей верхней половиной, IF сброшен до возврата в old.
        unsafe { vmm::load_cr3(image.pml4_phys) };
        assert_kernel!(
            !mem_sys::handle_user_page_fault(0x402000, false, true, true),
            "linux ELF: denied write to absent RX page"
        );
        assert_kernel!(
            mem_sys::sys_mprotect(0x402000, 4096, 0).is_ok()
                && !mem_sys::handle_user_page_fault(0x402000, false, false, true)
                && mem_sys::sys_mprotect(0x402000, 4096, 5).is_ok(),
            "linux ELF: split and protect absent page"
        );
        for page in 0..4 {
            let va = 0x400000 + page * 4096;
            assert_kernel!(
                vmm::virt_to_phys(va).is_none(),
                "linux ELF: page initially absent"
            );
            if page == 0 {
                assert_kernel!(
                    linux::check_user_ptr(va + 128, 1).is_ok()
                        && linux::check_user_ptr_writable(va, 1).is_err(),
                    "linux ELF: syscall first touch"
                );
            } else {
                assert_kernel!(
                    mem_sys::handle_user_page_fault(va, false, false, true),
                    "linux ELF: fault"
                );
            }
            let Some(phys) = vmm::virt_to_phys_in(image.pml4_phys, va) else {
                assert_kernel!(false, "linux ELF: missing LOAD page");
                continue;
            };
            let flags = vmm::leaf_flags_in(image.pml4_phys, va).unwrap_or(F::empty());
            assert_kernel!(
                flags.contains(F::USER_ACCESSIBLE)
                    && !flags.intersects(F::WRITABLE | F::NO_EXECUTE),
                "linux ELF: RX permissions"
            );
            // SAFETY: лист нового образа жив до drop_exclusive_user_space ниже.
            let bytes =
                unsafe { core::slice::from_raw_parts(vmm::phys_to_virt(phys) as *const u8, 4096) };
            assert_kernel!(
                bytes.iter().enumerate().all(|(i, &v)| {
                    let off = page as usize * 4096 + i;
                    v == if (128..d.len()).contains(&off) {
                        0xa5
                    } else {
                        0
                    }
                }),
                "linux ELF: head, payload and zero tail"
            );
        }
        let va = 0x401000;
        assert_kernel!(
            mem_sys::sys_mprotect(va, 4096, 3).is_ok(),
            "linux ELF: make writable"
        );
        if let Ok(child) = vmm::new_user_pml4() {
            assert_kernel!(
                vmm::fork_user_space_cow(image.pml4_phys, child).is_ok() && vmm::cow_copy_page(va),
                "linux ELF: fork and COW"
            );
            if let Some(phys) = vmm::virt_to_phys(va) {
                // SAFETY: приватная страница после COW, без вытеснения до освобождения.
                if Some(phys) != vmm::virt_to_phys_in(child, va) {
                    unsafe {
                        *(vmm::phys_to_virt(phys) as *mut u8) = 42;
                    }
                }
                assert_kernel!(
                    mem_sys::sys_mprotect(va, 4096, 0).is_ok()
                        && linux::check_user_ptr(va, 1).is_err()
                        && mem_sys::sys_mprotect(va, 4096, 1).is_ok(),
                    "linux ELF: PROT_NONE roundtrip"
                );
                // SAFETY: читаем только через актуальную трансляцию живого образа.
                assert_kernel!(
                    vmm::virt_to_phys(va)
                        .is_some_and(|p| unsafe { *(vmm::phys_to_virt(p) as *const u8) == 42 }),
                    "linux ELF: preserve private bytes"
                );
            }
            vmm::drop_user_space(child);
        } else {
            assert_kernel!(false, "linux ELF: allocate child");
        }
        assert_kernel!(
            mem_sys::sys_munmap(va, 4096).is_ok()
                && !mem_sys::handle_user_page_fault(va, false, false, true),
            "linux ELF: unmapped page stays absent"
        );
        // SAFETY: saved CR3 жив и не изменён тестом.
        unsafe { vmm::load_cr3(old) };
        compat::remove_compat(pid);
        if let Some(cs) = saved {
            compat::install_compat(pid, cs);
        }
        assert_kernel!(
            crate::task::scheduler::drop_exclusive_user_space(image.pml4_phys),
            "linux ELF: teardown"
        );
        assert_eq_kernel!(before, pmm::free_frames(), "linux ELF: no frame leak");
    });
}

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

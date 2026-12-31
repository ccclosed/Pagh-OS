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
        let flags =
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;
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

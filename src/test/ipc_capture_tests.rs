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
                            let in_range = (page > 1 || off >= 0x100) && (page < 3 || off < 0xF00);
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

use alloc::sync::Arc;

use x86_64::structures::paging::PageTableFlags;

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

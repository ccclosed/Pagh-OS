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
        let (_guard, server_stack, _top) = crate::memory::layout::kernel_stack_for_pid(server_pid);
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

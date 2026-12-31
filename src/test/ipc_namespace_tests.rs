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
                let got = compat::with_current_compat(|cs| match cs.fds.lock().get(fd as u32) {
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
                        unsafe { core::ptr::read_volatile(vmm::phys_to_virt(phys) as *const u8) }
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

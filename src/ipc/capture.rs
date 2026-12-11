//! Захват пользовательского диапазона клиента в адресное пространство сервера
//! (S4).
//!
//! `capture_user` находит PML4 клиента, подпирает отсутствующие ленивые
//! страницы, проверяет права листа, пиннит RAM-кадры и временно мапит диапазон
//! в окно сервера. Невыровненные голова/хвост идут через bounce-страницу;
//! [`CapturedRange::release`] снимает отображения, копирует хвосты обратно для
//! записи, отпускает пинны и возвращает VA.
//!
//! Контракт: диапазон освобождается ровно один раз до конца обработки вызова,
//! клиент к этому моменту жив (его PML4 читается по pid). Владение вызовом
//! возьмёт на себя `CallState` следующего этапа. Почему пиннинг не на
//! `cow_ref` — см. `memory/pin_table.rs`.

use alloc::sync::Arc;
use alloc::vec::Vec;

use x86_64::structures::paging::PageTableFlags;

use crate::arch::x86_64::linux::errno::Errno;
use crate::arch::x86_64::linux::mem::VmRegionSet;
use crate::arch::x86_64::linux::validate::{self, MappingKind, PageAcceptance};
use crate::ipc::pin::{self, CaptureAccess, CaptureError, LeafFacts, PinPlan, PAGE_SIZE};
use crate::ipc::window::RangeAllocator;
use crate::memory::{layout, pmm, vmm};
use crate::sync::spinlock::Spinlock;
use crate::task::compat;

const _: () = assert!(layout::PAGE_SIZE == PAGE_SIZE);

fn capture_err(e: CaptureError) -> Errno {
    match e {
        CaptureError::Efault => Errno::EFAULT,
        CaptureError::Einval => Errno::EINVAL,
        CaptureError::Eacces => Errno::EACCES,
    }
}

/// Одна страница захвата.
struct CapturedPage {
    /// Кадр клиента.
    client_frame: u64,
    /// Адрес отображения у сервера.
    server_va: u64,
    /// Реально отображённый кадр: клиента или bounce.
    server_frame: u64,
    /// Отображена bounce-страница.
    bounce: bool,
    /// Взят пинн на `client_frame`.
    pinned: bool,
    /// Смещение/длина копируемых байт для bounce.
    copy_off: u64,
    copy_len: u64,
}

/// Захваченный диапазон; держит отображения и пинны до [`release`].
///
/// [`release`]: CapturedRange::release
pub struct CapturedRange {
    user_ptr: u64,
    len: u64,
    write: bool,
    pages: Vec<CapturedPage>,
    window: Arc<Spinlock<RangeAllocator>>,
    window_base: u64,
    window_len: u64,
}

impl CapturedRange {
    /// Указатель сервера (то же смещение внутри страницы, что у клиента).
    pub fn user_ptr(&self) -> u64 {
        self.user_ptr
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn write(&self) -> bool {
        self.write
    }

    /// Освободить захват. Явный вызов, а не `Drop`: путь детерминирован на
    /// каждой ветке и не выполняется на unwinding.
    pub fn release(self) {
        release_pages(&self.pages, self.write);
        if self.window_len != 0 {
            self.window.lock().free(self.window_base, self.window_len);
        }
    }
}

/// Снять страницы и отпустить ресурсы.
fn release_pages(pages: &[CapturedPage], write: bool) {
    for p in pages {
        // Сначала убрать трансляцию, потом отпускать пинн.
        let _ = vmm::unmap(p.server_va);
        if p.bounce {
            if write && p.copy_len != 0 {
                // SAFETY: оба кадра — 4 КиБ RAM через HHDM;
                // copy_off + copy_len <= PAGE_SIZE гарантировано планом.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (vmm::phys_to_virt(p.server_frame) + p.copy_off) as *const u8,
                        (vmm::phys_to_virt(p.client_frame) + p.copy_off) as *mut u8,
                        p.copy_len as usize,
                    );
                }
            }
            pmm::free_frame(p.server_frame);
        }
        if p.pinned {
            crate::memory::pin::unpin_frame(p.client_frame);
        }
    }
}

fn zero_frame(frame: u64) {
    // SAFETY: кадр только что выделен из PMM и доступен через HHDM как
    // выровненные 4 КиБ; обнуление не выходит за него.
    unsafe {
        core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, PAGE_SIZE as usize);
    }
}

/// Классифицировать страницу клиента для политики подпирания.
fn classify(vm: &VmRegionSet, page: u64) -> (MappingKind, bool, bool) {
    let brk_end = vm.current_brk.saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
    if page >= vm.brk_lazy_from && page < brk_end {
        // Куча brk всегда writable + NX (как в обработчике #PF).
        return (MappingKind::LazyHeap, true, true);
    }
    if let Some(r) = vm
        .mmaps
        .iter()
        .find(|r| page >= r.base && page < r.base + r.pages * PAGE_SIZE)
    {
        let kind = if r.prot == 0 {
            MappingKind::ProtNone
        } else if !r.anon {
            MappingKind::Eager
        } else {
            MappingKind::LazyAnon
        };
        return (kind, r.writable, r.nx);
    }
    (MappingKind::Outside, false, false)
}

/// Подпереть ленивую страницу в ЧУЖОМ PML4.
///
/// Классификация — из `VmRegionSet` клиента, отображение ставится временным
/// переключением CR3 на его PML4 (ядерная верхняя половина склонирована).
/// Вызывается до пиннинга и без `COMPAT_STATES`.
fn populate_client_page(
    pml4: u64,
    vm: &Arc<Spinlock<VmRegionSet>>,
    page: u64,
    access: CaptureAccess,
) -> Result<(), Errno> {
    let vm_guard = vm.lock();
    let (kind, writable, nx) = classify(&vm_guard, page);
    if matches!(kind, MappingKind::ProtNone | MappingKind::Outside) {
        return Err(Errno::EFAULT);
    }
    if access == CaptureAccess::Write && !writable {
        return Err(Errno::EFAULT);
    }
    match validate::page_acceptance(false, kind) {
        PageAcceptance::Populate => {}
        PageAcceptance::Accept => return Ok(()),
        PageAcceptance::Refuse => return Err(Errno::EFAULT),
    }
    let Some(frame) = pmm::alloc_frame() else {
        return Err(Errno::ENOMEM);
    };
    zero_frame(frame);
    let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if writable {
        flags |= PageTableFlags::WRITABLE;
    }
    if nx {
        flags |= PageTableFlags::NO_EXECUTE;
    }
    let caller_cr3 = vmm::current_pml4_phys();
    // SAFETY: `pml4` опубликован живым клиентом, его верхняя половина клонирует
    // ядерные отображения, поэтому код/стек/куча ядра доступны при переключении.
    // Прерывания замаскированы спинлоком vm; исходный CR3 восстанавливается на
    // обоих путях.
    let mapped = crate::arch::cpu::without_interrupts(|| unsafe {
        vmm::load_cr3(pml4);
        let r = vmm::map(frame, page, flags);
        vmm::load_cr3(caller_cr3);
        r
    });
    if mapped.is_err() {
        pmm::free_frame(frame);
        return Err(Errno::ENOMEM);
    }
    Ok(())
}

/// Собрать [`LeafFacts`] о листе клиента.
fn leaf_facts(pml4: u64, page: u64) -> Result<LeafFacts, Errno> {
    let eff = vmm::page_flags_in(pml4, page).ok_or(Errno::EFAULT)?;
    let raw = vmm::leaf_flags_in(pml4, page).ok_or(Errno::EFAULT)?;
    Ok(LeafFacts {
        present: eff.contains(PageTableFlags::PRESENT),
        user: eff.contains(PageTableFlags::USER_ACCESSIBLE),
        writable: eff.contains(PageTableFlags::WRITABLE),
        huge: raw.contains(PageTableFlags::HUGE_PAGE),
        cow: raw.contains(vmm::COW_BIT),
        ro: raw.contains(vmm::RO_BIT),
        shared: raw.contains(vmm::SHARED_BIT) || raw.contains(vmm::VT_RO_BIT),
        mmio: raw.contains(vmm::MMIO_BIT),
    })
}

/// Захватить `[start, start + len)` процесса `client_pid` в текущее
/// пространство сервера.
///
/// `len == 0` даёт пустой диапазон. Отказ не оставляет отображений, пиннов или
/// занятого VA.
pub fn capture_user(
    client_pid: u64,
    start: u64,
    len: u64,
    access: CaptureAccess,
) -> Result<CapturedRange, Errno> {
    let write = access == CaptureAccess::Write;
    let window = compat::with_current_compat(|cs| cs.ipc_window.clone()).ok_or(Errno::ESRCH)?;
    let Some(plan) = PinPlan::new(start, len).map_err(capture_err)? else {
        return Ok(CapturedRange {
            user_ptr: 0,
            len: 0,
            write,
            pages: Vec::new(),
            window,
            window_base: 0,
            window_len: 0,
        });
    };

    let client_pml4 = compat::compat_pml4(client_pid).ok_or(Errno::ESRCH)?;
    let client_vm = compat::with_pid_compat(client_pid, |cs| cs.vm.clone()).ok_or(Errno::ESRCH)?;

    for i in 0..plan.pages {
        let page = plan.page_va(i);
        if vmm::virt_to_phys_in(client_pml4, page).is_none() {
            populate_client_page(client_pml4, &client_vm, page, access)?;
        }
    }

    let span = plan.pages.checked_mul(PAGE_SIZE).ok_or(Errno::ENOMEM)?;
    let base = window.lock().alloc(span, PAGE_SIZE).ok_or(Errno::ENOMEM)?;

    let mut pages: Vec<CapturedPage> = Vec::new();
    for i in 0..plan.pages {
        let client_va = plan.page_va(i);
        let Some(phys) = vmm::virt_to_phys_in(client_pml4, client_va) else {
            return Err(abort(&pages, write, &window, base, span, Errno::EFAULT));
        };
        let client_frame = phys & !(PAGE_SIZE - 1);
        let facts = match leaf_facts(client_pml4, client_va) {
            Ok(f) => f,
            Err(e) => return Err(abort(&pages, write, &window, base, span, e)),
        };
        let partial = plan.needs_bounce(i);
        let map = match pin::page_policy(facts, access, partial) {
            Ok(m) => m,
            Err(e) => return Err(abort(&pages, write, &window, base, span, capture_err(e))),
        };
        let pinned = pin::pins_frame(facts);
        if pinned {
            crate::memory::pin::pin_frame(client_frame);
        }
        let server_va = base + i * PAGE_SIZE;

        if partial {
            let Some(bounce) = pmm::alloc_frame() else {
                if pinned {
                    crate::memory::pin::unpin_frame(client_frame);
                }
                return Err(abort(&pages, write, &window, base, span, Errno::ENOMEM));
            };
            zero_frame(bounce);
            let (off, n) = if i == 0 {
                (plan.head_off, plan.head_len)
            } else {
                (0, plan.tail_len)
            };
            // SAFETY: оба кадра 4 КиБ через HHDM; off + n <= PAGE_SIZE по
            // инварианту PinPlan.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (vmm::phys_to_virt(client_frame) + off) as *const u8,
                    (vmm::phys_to_virt(bounce) + off) as *mut u8,
                    n as usize,
                );
            }
            let mut flags = PageTableFlags::PRESENT
                | PageTableFlags::USER_ACCESSIBLE
                | PageTableFlags::NO_EXECUTE;
            if write {
                flags |= PageTableFlags::WRITABLE;
            }
            if vmm::map(bounce, server_va, flags).is_err() {
                pmm::free_frame(bounce);
                if pinned {
                    crate::memory::pin::unpin_frame(client_frame);
                }
                return Err(abort(&pages, write, &window, base, span, Errno::ENOMEM));
            }
            pages.push(CapturedPage {
                client_frame,
                server_va,
                server_frame: bounce,
                bounce: true,
                pinned,
                copy_off: off,
                copy_len: n,
            });
        } else {
            let mut flags = PageTableFlags::PRESENT
                | PageTableFlags::USER_ACCESSIBLE
                | PageTableFlags::NO_EXECUTE;
            if map.writable {
                flags |= PageTableFlags::WRITABLE;
            }
            if map.mmio {
                flags |= vmm::MMIO_BIT;
            } else {
                // Временное отображение сервера: снос пространства отпустит
                // пинн, но не освободит кадр клиента сам.
                flags |= vmm::IPC_BIT;
            }
            if let Some(raw) = vmm::leaf_flags_in(client_pml4, client_va) {
                if raw.contains(PageTableFlags::NO_CACHE) {
                    flags |= PageTableFlags::NO_CACHE;
                }
                if raw.contains(PageTableFlags::WRITE_THROUGH) {
                    flags |= PageTableFlags::WRITE_THROUGH;
                }
            }
            if vmm::map(client_frame, server_va, flags).is_err() {
                if pinned {
                    crate::memory::pin::unpin_frame(client_frame);
                }
                return Err(abort(&pages, write, &window, base, span, Errno::ENOMEM));
            }
            pages.push(CapturedPage {
                client_frame,
                server_va,
                server_frame: client_frame,
                bounce: false,
                pinned,
                copy_off: 0,
                copy_len: 0,
            });
        }
    }

    Ok(CapturedRange {
        user_ptr: base + plan.head_off,
        len,
        write,
        pages,
        window,
        window_base: base,
        window_len: span,
    })
}

/// Откат: снять уже отображённое и вернуть VA в окно.
fn abort(
    pages: &[CapturedPage],
    write: bool,
    window: &Arc<Spinlock<RangeAllocator>>,
    base: u64,
    span: u64,
    err: Errno,
) -> Errno {
    release_pages(pages, write);
    window.lock().free(base, span);
    err
}

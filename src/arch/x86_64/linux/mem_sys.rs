//! Эффектные обработчики memory-management syscall'ов Linux.
//! [`crate::task::compat::with_current_compat`] (держащего лок `COMPAT_STATES`).
//! (`vmm::release_user_leaf`, уважающий владение COW), и операция возвращается с
#![allow(dead_code)]

use alloc::sync::Arc;
use alloc::vec::Vec;

use x86_64::structures::paging::PageTableFlags;

use crate::drivers::framebuffer::FbInfo;
use crate::memory::layout::{USER_STACK_PAGES, USER_STACK_TOP};
use crate::memory::{pat, pmm, vmm};
use crate::task::compat;
use crate::vfs::VfsNode;

use super::errno::Errno;
use super::mem::{
    plan_brk, plan_mmap_base, plan_munmap, prot_to_flags, range_is_free, BrkOutcome, MmapBacking,
    MmapRegion, MunmapPlan, VmRegionSet, MAP_ANONYMOUS, MAP_PRIVATE, MAP_SHARED, PROT_READ,
};
use super::trap_frame::pf_registry_must_refuse;
use super::validate::{self, MappingKind, PageAcceptance, USER_ADDR_MAX};

/// Архитектурный размер страницы (4 КиБ).
const PAGE_SIZE: u64 = 4096;

/// Проверить, что диапазон memory-syscall'а лежит в пользовательской половине, и
/// `EINVAL` для невыровненной базы или не-пользовательского/переполняющегося
fn user_pages(addr: u64, len: u64) -> Result<u64, Errno> {
    if addr & (PAGE_SIZE - 1) != 0 {
        return Err(Errno::EINVAL);
    }
    if len == 0 {
        return Ok(0);
    }
    if super::validate::check_user_range(addr, len) != super::validate::PtrCheck::Ok {
        return Err(Errno::EINVAL);
    }
    len.checked_add(PAGE_SIZE - 1)
        .map(|n| n / PAGE_SIZE)
        .ok_or(Errno::EINVAL)
}

/// Обнулить физический кадр 4 КиБ по `frame` через HHDM-алиас.
fn zero_frame(frame: u64) {
    // SAFETY: `frame` только что выделен из PMM и отображён в окно HHDM,
    // поэтому `phys_to_virt(frame)` — валидный, записываемый, выровненный на
    // страницу указатель.
    unsafe {
        core::ptr::write_bytes(vmm::phys_to_virt(frame) as *mut u8, 0, PAGE_SIZE as usize);
    }
}

/// Построить флаги листового PTE пользовательской страницы данных из
fn leaf_flags(writable: bool, nx: bool) -> PageTableFlags {
    let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if writable {
        flags |= PageTableFlags::WRITABLE;
    }
    if nx {
        flags |= PageTableFlags::NO_EXECUTE;
    }
    flags
}

/// Отобразить заполненные нулями страницы на `[from, to)` (выровнено по
fn map_zeroed_range(from: u64, to: u64, flags: PageTableFlags) -> bool {
    let mut mapped: Vec<u64> = Vec::new();
    let mut page = from;
    let mut ok = true;
    while page < to {
        if vmm::virt_to_phys(page).is_none() {
            match pmm::alloc_frame() {
                Some(frame) => {
                    zero_frame(frame);
                    if vmm::map(frame, page, flags).is_err() {
                        // Кадр не упомянут ни в одном PTE; освободить его напрямую.
                        pmm::free_frame(frame);
                        ok = false;
                        break;
                    }
                    mapped.push(page);
                }
                None => {
                    ok = false;
                    break;
                }
            }
        }
        page += PAGE_SIZE;
    }
    if !ok {
        unwind(&mapped);
    }
    ok
}

/// Снять отображение набора страниц, отображённых этим вызовом, вернув их кадры
fn unwind(pages: &[u64]) {
    for &p in pages {
        // Единый путь освобождения листа: снимает кадры, отображённые этим
        let _ = vmm::release_user_leaf(p);
    }
}

/// `brk` (12): запросить/сдвинуть program break (R3.1–R3.6). При росте, который
pub fn sys_brk(addr: u64) -> Result<u64, Errno> {
    compat::with_current_compat(|cs| brk_impl(&mut *cs.vm.lock(), addr)).ok_or(Errno::EINVAL)
}

fn brk_impl(vm: &mut VmRegionSet, requested: u64) -> u64 {
    // Куча brk растёт вверх в том же диапазоне нижней половины, что использует
    // bump-аллокатор mmap, поэтому рост не должен наткнуться на отслеживаемый
    let ceiling = vm
        .mmaps
        .iter()
        .map(|r| r.base)
        .filter(|b| *b > vm.current_brk)
        .min()
        .unwrap_or(USER_ADDR_MAX);
    if requested > vm.current_brk && requested >= ceiling {
        return vm.current_brk;
    }
    match plan_brk(vm.initial_brk, vm.current_brk, requested) {
        BrkOutcome::Unchanged(v) => v,
        BrkOutcome::Shrink(v) => {
            vm.current_brk = v;
            v
        }
        BrkOutcome::Grow {
            new_brk, map_from, ..
        } => {
            // Лениво: без жадного отображения. Страницы в
            vm.brk_lazy_from = vm.brk_lazy_from.min(map_from);
            vm.current_brk = new_brk;
            new_brk
        }
    }
}

/// Дополнительные биты флагов `mmap` Linux, обрабатываемые здесь (сверх
const MAP_FIXED: u32 = 0x10;
/// Биты-подсказки/только-учёт, принимаются и игнорируются:
const MAP_IGNORED: u32 = 0x800 | 0x1000 | 0x4000 | 0x8000 | 0x2_0000;

struct DiskFile {
    node: Arc<dyn VfsNode>,
    may_write: bool,
}
impl core::fmt::Debug for DiskFile {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("DiskFile")
    }
}
impl super::mem::MappingFile for DiskFile {
    fn sync(&self) -> Result<(), Errno> {
        self.node.sync_file().map_err(|_| Errno::EIO)
    }
    fn may_write(&self) -> bool {
        self.may_write
    }
}

fn mapped_files(base: u64, end: u64) -> Vec<super::mem::SharedFile> {
    compat::with_current_compat(|cs| {
        cs.vm
            .lock()
            .mmaps
            .iter()
            .filter(|m| m.base < end && m.base + m.pages * PAGE_SIZE > base)
            .filter_map(|m| m.backing.as_ref()?.shared.clone())
            .collect()
    })
    .unwrap_or_default()
}

pub fn sync_mappings() -> Result<(), Errno> {
    for file in mapped_files(0, USER_ADDR_MAX) {
        file.0.sync()?;
    }
    Ok(())
}

pub fn sys_msync(addr: u64, len: u64, flags: u64) -> Result<u64, Errno> {
    let pages = user_pages(addr, len)?;
    if flags & !7 != 0 || flags & 5 == 5 {
        return Err(Errno::EINVAL);
    }
    if pages == 0 {
        return Ok(0);
    }
    let end = addr + pages * PAGE_SIZE;
    if !compat::with_current_compat(|cs| {
        matches!(
            plan_munmap(addr, len, &cs.vm.lock().mmaps),
            MunmapPlan::Unmap { .. }
        )
    })
    .unwrap_or(false)
    {
        return Err(Errno::ENOMEM);
    }
    for file in mapped_files(addr, end) {
        file.0.sync()?;
    }
    Ok(0)
}

/// `mmap` (9): отобразить приватный регион (R4.1, R4.2) в трёх формах, которые
pub fn sys_mmap(
    addr: u64,
    len: u64,
    prot: u64,
    flags: u64,
    fd: u64,
    off: u64,
) -> Result<u64, Errno> {
    let flags = flags as u32;
    let shared = flags & MAP_SHARED != 0;
    let private = flags & MAP_PRIVATE != 0;
    // Ровно один из MAP_SHARED/MAP_PRIVATE, как в Linux: оба или ни одного —
    if len == 0 || shared == private {
        return Err(Errno::EINVAL);
    }
    if flags & !(MAP_PRIVATE | MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED | MAP_IGNORED) != 0 {
        return Err(Errno::EINVAL);
    }
    let anon = flags & MAP_ANONYMOUS != 0;
    let fixed = flags & MAP_FIXED != 0;
    // `offset` имеет смысл только у файла; анонимное отображение в Linux
    if anon && off != 0 {
        return Err(Errno::EINVAL);
    }

    // File-backed: разрешить и клонировать узел (и его путь VFS, для
    // `/proc/<pid>/maps`) ДО взятия compat-лока, как в `read`/`pread64` (I/O VFS
    // должен идти с отпущенным локом).
    let mut backing: Option<MmapBacking> = None;
    let node = if anon {
        None
    } else {
        if off & (PAGE_SIZE - 1) != 0 {
            return Err(Errno::EINVAL);
        }
        if (fd as i64) < 0 {
            return Err(Errno::EBADF);
        }
        match super::io_sys::file_backing_for_fd(fd as u32) {
            Some((n, path, flags)) => {
                // У memfd тоже есть идентичность для fcntl, но его кадрами
                // владеет сам файл через shared_page, без дискового кэша.
                let disk = shared && !n.is_memfd() && n.lock_identity().is_some();
                if disk && (flags & 3 == 1 || (prot & 2 != 0 && flags & 3 != 2)) {
                    return Err(Errno::EACCES);
                }
                backing = Some(MmapBacking {
                    shared: disk.then(|| {
                        super::mem::SharedFile(Arc::new(DiskFile {
                            node: n.clone(),
                            may_write: flags & 3 == 2,
                        }))
                    }),
                    path,
                    // Та же идентичность, что `stat(2)`/`fdinfo` сообщают для
                    ino: super::io_sys::node_ino(&n),
                    file_offset: off,
                });
                Some(n)
            }
            None => return Err(Errno::EBADF),
        }
    };

    let pages = len
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n / PAGE_SIZE)
        .ok_or(Errno::ENOMEM)?;
    let span = pages.checked_mul(PAGE_SIZE).ok_or(Errno::ENOMEM)?;
    let (writable, nx) = prot_to_flags(prot as u32);
    let prot_none = prot == 0;

    // `/dev/fb0`: mmap отображает физический scanout по MMIO, а не копию
    if let Some(info) = node.as_ref().and_then(|n| n.fb_info()) {
        if !shared {
            return Err(Errno::EINVAL);
        }
        return mmap_fb(info, &backing, fixed, addr, len, writable, nx, off);
    }

    // `/dev/vtconsole0`: read-only shared снимок kernel-VT/shell. Адресное
    if let Some(info) = node.as_ref().and_then(|n| n.vtconsole_info()) {
        if !shared || prot != PROT_READ as u64 || off != 0 || len == 0 {
            return Err(Errno::EINVAL);
        }
        if len > info.total_bytes as u64 {
            return Err(Errno::EINVAL);
        }
        let node = node.as_ref().expect("vtconsole node");
        return mmap_vtconsole(node, &backing, fixed, addr, len);
    }

    // `/dev/vtfb1`: read-only пиксельная поверхность терминальной сессии.
    // Контракт — `PROT_READ|MAP_SHARED`, offset 0; запись в окно не имеет смысла
    if let Some(info) = node.as_ref().and_then(|n| n.vtfb_info()) {
        if !shared || prot != PROT_READ as u64 || off != 0 || len == 0 {
            return Err(Errno::EINVAL);
        }
        if len > crate::drivers::vtfb_abi::pixel_bytes(&info) {
            return Err(Errno::EINVAL);
        }
        let node = node.as_ref().expect("vtfb node");
        return mmap_vtfb(node, &backing, fixed, addr, len);
    }

    // MAP_SHARED: общие физические кадры (memfd) либо общие анонимные страницы.
    if shared {
        // Запись в MAP_SHARED требует открытого на запись файла (Linux).
        if !anon && writable {
            let acc = super::io_sys::fd_open_flags(fd as u32).unwrap_or(0) & 0o3;
            if acc == 0 {
                return Err(Errno::EACCES);
            }
        }
        return mmap_shared(
            node, backing, anon, fixed, addr, len, prot, writable, nx, off,
        );
    }

    // Фаза 1 (под compat-локом): разместить регион, подпереть обнулёнными
    let base = compat::with_current_compat(|cs| -> Result<u64, Errno> {
        let vm = &mut cs.vm.lock();
        let base = if fixed {
            if addr == 0 || addr & (PAGE_SIZE - 1) != 0 {
                return Err(Errno::EINVAL);
            }
            addr
        } else {
            // Размещение first-fit: переиспользовать освобождённые дыры прежде
            plan_mmap_base(&vm.mmaps, vm.mmap_floor, pages, USER_ADDR_MAX).ok_or(Errno::ENOMEM)?
        };
        let end = base.checked_add(span).ok_or(Errno::ENOMEM)?;
        if end > USER_ADDR_MAX {
            return Err(Errno::ENOMEM);
        }
        if fixed {
            // MAP_FIXED заменяет то, что было: освободить старые листья, чтобы
            for i in 0..pages {
                let page = base + i * PAGE_SIZE;
                // Заменённые страницы могут быть COW-разделены с другим
                let _ = vmm::release_user_leaf(page);
            }
            cut_regions(&mut vm.mmaps, base, pages);
        }
        // Анонимные регионы (и PROT_NONE-резервы любого вида) ленивы: здесь
        if !anon && !prot_none && !map_zeroed_range(base, end, leaf_flags(writable, nx)) {
            // OOM: существующие отображения не тронуты (R4.4).
            return Err(Errno::ENOMEM);
        }
        vm.mmaps.push(MmapRegion {
            base,
            pages,
            writable,
            nx,
            prot: prot as u32,
            anon,
            backing: backing.clone(),
        });
        if !fixed && end > vm.mmap_next_hint {
            vm.mmap_next_hint = end;
        }
        Ok(base)
    })
    .unwrap_or(Err(Errno::EINVAL))?;

    // Фаза 2 (лок отпущен): скопировать байты файла через HHDM-алиас.
    if let Some(node) = node {
        let size = node.size();
        let mut buf = [0u8; PAGE_SIZE as usize];
        for i in 0..pages {
            let file_off = match off.checked_add(i * PAGE_SIZE) {
                Some(o) => o,
                None => break,
            };
            if file_off >= size {
                break; // Остаток региона остаётся нулевым (bss-хвост).
            }
            let want = core::cmp::min(PAGE_SIZE, size - file_off) as usize;
            let n = node
                .read(file_off, &mut buf[..want])
                .map_err(|_| Errno::EINVAL)?;
            if n == 0 {
                break;
            }
            let page = base + i * PAGE_SIZE;
            if let Some(phys) = vmm::virt_to_phys(page) {
                // SAFETY: `page` отображена именно этим вызовом в свежий кадр
                // 4 КиБ; HHDM-алиас этого кадра валиден и записываем, а
                // `n <= PAGE_SIZE`.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        buf.as_ptr(),
                        vmm::phys_to_virt(phys & !(PAGE_SIZE - 1)) as *mut u8,
                        n,
                    );
                }
            }
        }
    }
    Ok(base)
}

/// `MAP_SHARED`: общие физические кадры.
///   `mmap` добавляет ссылку отображения (`pmm::cow_ref`), лист помечается
///   `mmap` того же fd, и fork-ребёнку, а `munmap`/exit только отпускают ссылку.
fn mmap_shared(
    node: Option<Arc<dyn VfsNode>>,
    backing: Option<MmapBacking>,
    anon: bool,
    fixed: bool,
    addr: u64,
    len: u64,
    prot: u64,
    writable: bool,
    nx: bool,
    off: u64,
) -> Result<u64, Errno> {
    if prot == 0 {
        return Err(Errno::EINVAL);
    }
    if !anon {
        match node.as_ref() {
            Some(n) if n.is_memfd() || n.lock_identity().is_some() => {}
            _ => return Err(Errno::EINVAL),
        }
    }
    let pages = len
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n / PAGE_SIZE)
        .ok_or(Errno::ENOMEM)?;
    let span = pages.checked_mul(PAGE_SIZE).ok_or(Errno::ENOMEM)?;
    let first_page = off / PAGE_SIZE;
    // До COMPAT_STATES: чтение ext2 может уступить CPU. У каждого временного
    // кадра собственная ссылка, не зависящая от truncate/unlink другого потока.
    let mut prepared = Vec::new();
    if let Some(n) = node
        .as_ref()
        .filter(|n| !n.is_memfd() && n.lock_identity().is_some())
    {
        if off
            .checked_add(len)
            .is_none_or(|end| end > n.size().next_multiple_of(PAGE_SIZE))
        {
            return Err(Errno::EINVAL);
        }
        if pages > 4096 {
            return Err(Errno::ENOMEM);
        }
        for i in 0..pages {
            prepared.push(n.pin_file_page(first_page + i).map_err(|_| Errno::ENOMEM)?);
        }
    }

    let base = compat::with_current_compat(|cs| -> Result<u64, Errno> {
        let vm = &mut cs.vm.lock();
        let base = if fixed {
            if addr == 0 || addr & (PAGE_SIZE - 1) != 0 {
                return Err(Errno::EINVAL);
            }
            addr
        } else {
            plan_mmap_base(&vm.mmaps, vm.mmap_floor, pages, USER_ADDR_MAX).ok_or(Errno::ENOMEM)?
        };
        let end = base.checked_add(span).ok_or(Errno::ENOMEM)?;
        if end > USER_ADDR_MAX {
            return Err(Errno::ENOMEM);
        }
        if fixed {
            for i in 0..pages {
                let _ = vmm::release_user_leaf(base + i * PAGE_SIZE);
            }
            cut_regions(&mut vm.mmaps, base, pages);
        }

        let mut mapped: Vec<u64> = Vec::new();
        let pte_flags = leaf_flags(writable, nx) | vmm::SHARED_BIT;
        for i in 0..pages {
            let frame = if anon {
                let Some(frame) = pmm::alloc_frame() else {
                    unwind(&mapped);
                    return Err(Errno::ENOMEM);
                };
                zero_frame(frame);
                frame
            } else {
                match prepared
                    .get(i as usize)
                    .map(|p| p.0)
                    .or_else(|| node.as_ref().and_then(|n| n.shared_page(first_page + i)))
                {
                    Some(frame) => frame,
                    None => {
                        unwind(&mapped);
                        return Err(Errno::ENOMEM);
                    }
                }
            };
            // Ссылка отображения: кадр memfd уже пиннится файлом, анонимный —
            // только этой ссылкой.
            pmm::cow_ref(frame);
            let page = base + i * PAGE_SIZE;
            if vmm::map(frame, page, pte_flags).is_err() {
                if pmm::cow_unref(frame) {
                    pmm::free_frame(frame);
                }
                unwind(&mapped);
                return Err(Errno::ENOMEM);
            }
            mapped.push(page);
        }
        vm.mmaps.push(MmapRegion {
            base,
            pages,
            writable,
            nx,
            prot: prot as u32,
            // Shared-страницы отображены жадно и НЕ должны лениво
            anon: false,
            backing: backing.clone(),
        });
        if !fixed && end > vm.mmap_next_hint {
            vm.mmap_next_hint = end;
        }
        Ok(base)
    })
    .unwrap_or(Err(Errno::EINVAL))?;
    Ok(base)
}

/// `mmap(/dev/fb0)`: отобразить физический scanout Limine как MMIO.
fn mmap_fb(
    info: FbInfo,
    backing: &Option<MmapBacking>,
    fixed: bool,
    addr: u64,
    len: u64,
    writable: bool,
    nx: bool,
    off: u64,
) -> Result<u64, Errno> {
    if info.phys & (PAGE_SIZE - 1) != 0 {
        crate::error!(
            "[fb0] framebuffer phys 0x{:x} is not page aligned - refusing mmap",
            info.phys
        );
        return Err(Errno::EINVAL);
    }
    let pages = len
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n / PAGE_SIZE)
        .ok_or(Errno::ENOMEM)?;
    let span = pages.checked_mul(PAGE_SIZE).ok_or(Errno::ENOMEM)?;
    // Границу проверяем по ЗАПРОШЕННОЙ длине, а не по округлённому span:
    // `smem_len = pitch * height` не обязан быть кратен 4096, а композитор
    if off > info.smem_len || off.checked_add(len).map_or(true, |e| e > info.smem_len) {
        return Err(Errno::EINVAL);
    }

    let base = compat::with_current_compat(|cs| -> Result<u64, Errno> {
        let vm = &mut cs.vm.lock();
        let base = if fixed {
            if addr == 0 || addr & (PAGE_SIZE - 1) != 0 {
                return Err(Errno::EINVAL);
            }
            addr
        } else {
            plan_mmap_base(&vm.mmaps, vm.mmap_floor, pages, USER_ADDR_MAX).ok_or(Errno::ENOMEM)?
        };
        let region_end = base.checked_add(span).ok_or(Errno::ENOMEM)?;
        if region_end > USER_ADDR_MAX {
            return Err(Errno::ENOMEM);
        }
        if fixed {
            for i in 0..pages {
                let _ = vmm::release_user_leaf(base + i * PAGE_SIZE);
            }
            cut_regions(&mut vm.mmaps, base, pages);
        }
        // Write-combining, если boot запрограммировал IA32_PAT entry 4.
        let pte_flags = PageTableFlags::from_bits_truncate(pat::fb0_pte_flags(
            writable,
            nx,
            pat::wc_supported(),
        ));
        let mut mapped: Vec<u64> = Vec::new();
        for i in 0..pages {
            let page = base + i * PAGE_SIZE;
            let phys = info.phys + off + i * PAGE_SIZE;
            if vmm::map(phys, page, pte_flags).is_err() {
                unwind(&mapped);
                return Err(Errno::ENOMEM);
            }
            mapped.push(page);
        }
        vm.mmaps.push(MmapRegion {
            base,
            pages,
            writable,
            nx,
            prot: super::mem::PROT_READ | if writable { super::mem::PROT_WRITE } else { 0 },
            anon: false,
            backing: backing.clone(),
        });
        if !fixed && region_end > vm.mmap_next_hint {
            vm.mmap_next_hint = region_end;
        }
        Ok(base)
    })
    .unwrap_or(Err(Errno::EINVAL))?;
    // Takeover подтверждаем и на mmap: дескриптор мог быть открыт до того, как
    // контракт «экран принадлежит тому, кто его отобразил» не должен зависеть
    crate::drivers::framebuffer::takeover_acquire();
    Ok(base)
}

/// `mmap(/dev/vtconsole0)`: read-only отображение shared VT surface.
/// Кадры поверхности запинены ядром; каждый лист получает ссылку отображения
fn mmap_vtconsole(
    node: &Arc<dyn VfsNode>,
    backing: &Option<MmapBacking>,
    fixed: bool,
    addr: u64,
    len: u64,
) -> Result<u64, Errno> {
    let pages = len
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n / PAGE_SIZE)
        .ok_or(Errno::ENOMEM)?;
    let span = pages.checked_mul(PAGE_SIZE).ok_or(Errno::ENOMEM)?;
    let base = compat::with_current_compat(|cs| -> Result<u64, Errno> {
        let vm = &mut cs.vm.lock();
        let base = if fixed {
            if addr == 0 || addr & (PAGE_SIZE - 1) != 0 {
                return Err(Errno::EINVAL);
            }
            addr
        } else {
            plan_mmap_base(&vm.mmaps, vm.mmap_floor, pages, USER_ADDR_MAX).ok_or(Errno::ENOMEM)?
        };
        let end = base.checked_add(span).ok_or(Errno::ENOMEM)?;
        if end > USER_ADDR_MAX {
            return Err(Errno::ENOMEM);
        }
        if fixed {
            for i in 0..pages {
                let _ = vmm::release_user_leaf(base + i * PAGE_SIZE);
            }
            cut_regions(&mut vm.mmaps, base, pages);
        }
        let pte_flags = leaf_flags(false, true) | vmm::VT_RO_BIT;
        let mut mapped: Vec<u64> = Vec::new();
        for i in 0..pages {
            let Some(frame) = node.vtconsole_page(i) else {
                unwind(&mapped);
                return Err(Errno::ENOMEM);
            };
            pmm::cow_ref(frame);
            let page = base + i * PAGE_SIZE;
            if vmm::map(frame, page, pte_flags).is_err() {
                if pmm::cow_unref(frame) {
                    pmm::free_frame(frame);
                }
                unwind(&mapped);
                return Err(Errno::ENOMEM);
            }
            mapped.push(page);
        }
        vm.mmaps.push(MmapRegion {
            base,
            pages,
            writable: false,
            nx: true,
            prot: PROT_READ,
            anon: false,
            backing: backing.clone(),
        });
        if !fixed && end > vm.mmap_next_hint {
            vm.mmap_next_hint = end;
        }
        Ok(base)
    })
    .unwrap_or(Err(Errno::EINVAL))?;
    Ok(base)
}

/// `mmap(/dev/vtfb1)`: read-only отображение пиксельной поверхности сессии.
/// получает ссылку отображения, которая отпускается `munmap`/exit. `WRITABLE` не
fn mmap_vtfb(
    node: &Arc<dyn VfsNode>,
    backing: &Option<MmapBacking>,
    fixed: bool,
    addr: u64,
    len: u64,
) -> Result<u64, Errno> {
    let pages = len
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n / PAGE_SIZE)
        .ok_or(Errno::ENOMEM)?;
    let span = pages.checked_mul(PAGE_SIZE).ok_or(Errno::ENOMEM)?;
    let base = compat::with_current_compat(|cs| -> Result<u64, Errno> {
        let vm = &mut cs.vm.lock();
        let base = if fixed {
            if addr == 0 || addr & (PAGE_SIZE - 1) != 0 {
                return Err(Errno::EINVAL);
            }
            addr
        } else {
            plan_mmap_base(&vm.mmaps, vm.mmap_floor, pages, USER_ADDR_MAX).ok_or(Errno::ENOMEM)?
        };
        let end = base.checked_add(span).ok_or(Errno::ENOMEM)?;
        if end > USER_ADDR_MAX {
            return Err(Errno::ENOMEM);
        }
        if fixed {
            for i in 0..pages {
                let _ = vmm::release_user_leaf(base + i * PAGE_SIZE);
            }
            cut_regions(&mut vm.mmaps, base, pages);
        }
        let pte_flags = leaf_flags(false, true) | vmm::VT_RO_BIT;
        let mut mapped: Vec<u64> = Vec::new();
        for i in 0..pages {
            let Some(frame) = node.vtfb_page(i) else {
                unwind(&mapped);
                return Err(Errno::ENOMEM);
            };
            pmm::cow_ref(frame);
            let page = base + i * PAGE_SIZE;
            if vmm::map(frame, page, pte_flags).is_err() {
                if pmm::cow_unref(frame) {
                    pmm::free_frame(frame);
                }
                unwind(&mapped);
                return Err(Errno::ENOMEM);
            }
            mapped.push(page);
        }
        vm.mmaps.push(MmapRegion {
            base,
            pages,
            writable: false,
            nx: true,
            prot: PROT_READ,
            anon: false,
            backing: backing.clone(),
        });
        if !fixed && end > vm.mmap_next_hint {
            vm.mmap_next_hint = end;
        }
        Ok(base)
    })
    .unwrap_or(Err(Errno::EINVAL))?;
    Ok(base)
}

/// `munmap` (11): снять отображение ранее `mmap`-нутого диапазона (R4.3) или
pub fn sys_munmap(addr: u64, len: u64) -> Result<u64, Errno> {
    // `munmap` снимает только отслеживаемые регионы, поэтому ядерный адрес
    let pages = user_pages(addr, len)?;
    if pages == 0 {
        return Ok(0);
    }
    // Долгоживущий fmap-маппинг схемы живёт в IPC-окне, а не в mmaps.
    if unmap_ipc_window(addr, len)? {
        return Ok(0);
    }
    let files = mapped_files(addr, addr + pages * PAGE_SIZE);
    let result = compat::with_current_compat(|cs| munmap_impl(&mut cs.vm.lock(), addr, len))
        .unwrap_or(Err(Errno::EINVAL))?;
    for file in files {
        file.0.sync()?;
    }
    Ok(result)
}

/// Снять диапазон, выданный IPC-окну (`SYS_FMAP`-маппинг схемы).
///
/// `Ok(false)` — диапазон не в окне, обычный `munmap` продолжает. `EINVAL`
/// для диапазона в окне, который не был выдан (двойной `munmap`).
pub fn unmap_ipc_window(base: u64, len: u64) -> Result<bool, Errno> {
    let pages = len
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n / PAGE_SIZE)
        .ok_or(Errno::EINVAL)?;
    let span = pages.checked_mul(PAGE_SIZE).ok_or(Errno::EINVAL)?;
    let Some(end) = base.checked_add(span) else {
        return Ok(false);
    };
    if base < crate::memory::layout::IPC_WINDOW_BASE || end > crate::memory::layout::IPC_WINDOW_END
    {
        return Ok(false);
    }
    let freed = compat::with_current_compat(|cs| {
        for i in 0..pages {
            let va = base + i * PAGE_SIZE;
            // Не `release_user_leaf`: кадр принадлежит серверу и остаётся
            // отображённым в его пространстве. Снять PTE и отпустить только
            // взятую при fmap ссылку, никогда не освобождая кадр здесь.
            if let Some(pte) = vmm::walk_pte(va) {
                let flags = pte.flags();
                let frame = pte.addr().as_u64();
                let _ = vmm::unmap(va);
                if !flags.contains(vmm::MMIO_BIT) {
                    let _ = pmm::cow_unref(frame);
                }
            }
        }
        cs.ipc_window.lock().free(base, span)
    })
    .ok_or(Errno::ESRCH)?;
    if freed {
        Ok(true)
    } else {
        Err(Errno::EINVAL)
    }
}

/// `mremap` (25): изменить размер анонимного приватного отображения. `realloc`
pub fn sys_mremap(
    old_addr: u64,
    old_size: u64,
    new_size: u64,
    flags: u64,
    _new_addr: u64,
) -> Result<u64, Errno> {
    const MREMAP_MAYMOVE: u64 = 1;
    if old_size == 0 || new_size == 0 {
        return Err(Errno::EINVAL);
    }
    // Тот же гейт пользовательской половины, что у mprotect/munmap: `old_addr`
    if user_pages(old_addr, old_size)? == 0 {
        return Err(Errno::EINVAL);
    }
    if new_size > USER_ADDR_MAX {
        return Err(Errno::EINVAL);
    }
    if flags & !MREMAP_MAYMOVE != 0 {
        // MREMAP_FIXED / MREMAP_DONTUNMAP — неподдерживаемые формы: отказать
        return Err(Errno::EINVAL);
    }
    let old_pages = old_size
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n / PAGE_SIZE)
        .ok_or(Errno::ENOMEM)?;
    let new_pages = new_size
        .checked_add(PAGE_SIZE - 1)
        .map(|n| n / PAGE_SIZE)
        .ok_or(Errno::ENOMEM)?;
    if new_pages == 0 {
        return Err(Errno::EINVAL);
    }
    // `mremap` копирует/переставляет листья как приватные. Для MAP_SHARED и
    // MMIO это сломало бы владение (общий кадр или кадр устройства попал бы в
    for i in 0..old_pages {
        if let Some(pte) = vmm::walk_pte(old_addr + i * PAGE_SIZE) {
            let f = pte.flags();
            if f.contains(vmm::SHARED_BIT)
                || f.contains(vmm::VT_RO_BIT)
                || f.contains(vmm::MMIO_BIT)
            {
                return Err(Errno::EINVAL);
            }
        }
    }
    compat::with_current_compat(|cs| -> Result<u64, Errno> {
        let vm = &mut cs.vm.lock();
        // Весь старый диапазон обязан лежать внутри одного отслеживаемого
        let old_span = old_pages.checked_mul(PAGE_SIZE).ok_or(Errno::ENOMEM)?;
        let idx = vm
            .mmaps
            .iter()
            .position(|r| r.base <= old_addr && old_addr + old_span <= r.base + r.pages * PAGE_SIZE)
            .ok_or(Errno::EFAULT)?;
        let old = vm.mmaps[idx].clone();
        let flags_of = leaf_flags(old.writable, old.nx);

        if new_pages <= old_pages {
            if new_pages < old_pages {
                // Сжатие на месте: отбросить хвостовые страницы.
                let _ = munmap_impl(
                    vm,
                    old_addr + new_pages * PAGE_SIZE,
                    (old_pages - new_pages) * PAGE_SIZE,
                );
            }
            return Ok(old_addr);
        }
        let delta = new_pages - old_pages;

        // Рост на месте: когда диапазон сразу за регионом свободен, просто
        if range_is_free(&vm.mmaps, old_addr + old_span, delta, USER_ADDR_MAX) {
            let tail = old_addr + old_span;
            if !old.anon && !map_zeroed_range(tail, tail + delta * PAGE_SIZE, flags_of) {
                return Err(Errno::ENOMEM);
            }
            vm.mmaps[idx].pages = new_pages;
            let end = old_addr + new_pages * PAGE_SIZE;
            if end > vm.mmap_next_hint {
                vm.mmap_next_hint = end;
            }
            return Ok(old_addr);
        }

        if flags & MREMAP_MAYMOVE == 0 {
            return Err(Errno::ENOMEM);
        }
        let span = new_pages.checked_mul(PAGE_SIZE).ok_or(Errno::ENOMEM)?;
        let base = plan_mmap_base(&vm.mmaps, vm.mmap_floor, new_pages, USER_ADDR_MAX)
            .ok_or(Errno::ENOMEM)?;
        let end = base.checked_add(span).ok_or(Errno::ENOMEM)?;
        if end > USER_ADDR_MAX {
            return Err(Errno::ENOMEM);
        }
        // Анонимная цель: ленивая — копирование трогает только страницы с
        if !old.anon && !map_zeroed_range(base, end, flags_of) {
            // OOM: старое отображение не тронуто.
            return Err(Errno::ENOMEM);
        }
        let mut copied: Vec<u64> = Vec::new();
        for i in 0..old_pages {
            let src = vmm::virt_to_phys(old_addr + i * PAGE_SIZE);
            let Some(src) = src else {
                continue; // нетронутая исходная страница: цель остаётся нулевой/ленивой
            };
            let dst_page = base + i * PAGE_SIZE;
            if old.anon {
                // Убедиться, что страница-приёмник подпёрта, прежде чем копировать
                match pmm::alloc_frame() {
                    Some(frame) => {
                        zero_frame(frame);
                        if vmm::map(frame, dst_page, flags_of).is_err() {
                            pmm::free_frame(frame);
                            unwind(&copied);
                            return Err(Errno::ENOMEM);
                        }
                        copied.push(dst_page);
                    }
                    None => {
                        unwind(&copied);
                        return Err(Errno::ENOMEM);
                    }
                }
            }
            // SAFETY: оба кадра по 4 КиБ, отображены этим процессом / этим
            // вызовом; HHDM-алиасы валидны и записываемы.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    vmm::phys_to_virt(src & !(PAGE_SIZE - 1)) as *const u8,
                    vmm::phys_to_virt(vmm::virt_to_phys(dst_page).unwrap()) as *mut u8,
                    PAGE_SIZE as usize,
                );
            }
        }
        vm.mmaps.insert(
            idx,
            MmapRegion {
                base,
                pages: new_pages,
                writable: old.writable,
                nx: old.nx,
                prot: old.prot,
                anon: old.anon,
                // Перемещённое отображение сохраняет идентичность файла; хвостовые
                backing: old.backing.clone(),
            },
        );
        if end > vm.mmap_next_hint {
            vm.mmap_next_hint = end;
        }
        let _ = munmap_impl(vm, old_addr, old_span);
        Ok(base)
    })
    .unwrap_or(Err(Errno::EINVAL))
}

fn munmap_impl(vm: &mut VmRegionSet, base: u64, len: u64) -> Result<u64, Errno> {
    match plan_munmap(base, len, &vm.mmaps) {
        MunmapPlan::Reject(e) => Err(e),
        MunmapPlan::Unmap { base, pages } => {
            for i in 0..pages {
                let page = base + i * PAGE_SIZE;
                // Один путь освобождения для каждого отцепленного листа:
                // ссылку этого адресного пространства и остаются отображёнными в
                let _ = vmm::release_user_leaf(page);
            }
            cut_regions(&mut vm.mmaps, base, pages);
            Ok(0)
        }
    }
}

/// Удалить диапазон страниц `[base, base + pages*4096)` из набора
fn cut_regions(regions: &mut Vec<MmapRegion>, base: u64, pages: u64) {
    let ustart = base;
    let uend = base + pages * PAGE_SIZE;
    let mut out: Vec<MmapRegion> = Vec::new();
    for r in regions.iter() {
        let rstart = r.base;
        let rend = r.base + r.pages * PAGE_SIZE;
        if rend <= ustart || rstart >= uend {
            // Перекрытия нет: оставить целиком.
            out.push(r.clone());
            continue;
        }
        // Выживший левый поддиапазон.
        if rstart < ustart {
            out.push(MmapRegion {
                base: rstart,
                pages: (ustart - rstart) / PAGE_SIZE,
                writable: r.writable,
                nx: r.nx,
                prot: r.prot,
                anon: r.anon,
                backing: r.backing.clone(),
            });
        }
        // Выживший правый поддиапазон: его первая страница отображает более
        if rend > uend {
            let shift = uend - rstart;
            out.push(MmapRegion {
                base: uend,
                pages: (rend - uend) / PAGE_SIZE,
                writable: r.writable,
                nx: r.nx,
                prot: r.prot,
                anon: r.anon,
                backing: r.backing.clone().map(|mut b| {
                    b.file_offset = b.file_offset.saturating_add(shift);
                    b
                }),
            });
        }
    }
    *regions = out;
}

/// `madvise` (28): private-anonymous DONTNEED действительно отбрасывает PTE,
/// сохраняя регион и prot для нулевого refault. Ложный успех оставлял аллокатору
/// Bun/JSC старые bitmap/hash-страницы и приводил к повреждению его метаданных.
pub fn sys_madvise(addr: u64, len: u64, advice: u64) -> Result<u64, Errno> {
    use super::mem::{anonymous_discard_covers, plan_madvise, MadviseAction};
    let (end, action) = plan_madvise(addr, len, advice)?;
    if addr == end {
        return Ok(0);
    }
    compat::with_current_compat(|cs| {
        let vm = cs.vm.lock();
        if action == MadviseAction::Hint {
            // Linux разрешает игнорировать эти подсказки; пустота/PROT_NONE
            // внутри известного mmap не требуют подпирать его физической RAM.
            let mut page = addr;
            while page < end {
                if let Some(r) = vm.mmaps.iter().find(|r| {
                    r.base <= page
                        && page < r.base.saturating_add(r.pages.saturating_mul(PAGE_SIZE))
                }) {
                    page = end.min(r.base + r.pages * PAGE_SIZE);
                } else if vm.brk_lazy_from <= page && page < vm.current_brk {
                    page = end.min((vm.current_brk + PAGE_SIZE - 1) & !(PAGE_SIZE - 1));
                } else if vmm::page_flags(page).is_some() {
                    page += PAGE_SIZE;
                } else {
                    return Err(Errno::ENOMEM);
                }
            }
            return Ok(0);
        }
        if !anonymous_discard_covers(&vm, addr, end) {
            // Пока нет refault из ELF/обычного файла: не обещаем его успешный
            // discard и не подменяем файловые байты нулями.
            return Err(Errno::EINVAL);
        }
        let forbidden = vmm::MMIO_BIT | vmm::SHARED_BIT | vmm::IPC_BIT;
        for page in (addr..end).step_by(PAGE_SIZE as usize) {
            if vmm::walk_pte(page).is_some_and(|pte| pte.flags().intersects(forbidden)) {
                return Err(Errno::EINVAL);
            }
        }
        for page in (addr..end).step_by(PAGE_SIZE as usize) {
            // Общий release уважает COW и pin; соседние процессы и IPC-захваты
            // не теряют свои кадры. Регион не вырезается, в отличие от munmap.
            let _ = vmm::release_user_leaf(page);
        }
        Ok(0)
    })
    .unwrap_or(Err(Errno::EINVAL))
}

/// `mprotect` (10): сменить защиту диапазона отображённых пользовательских
pub fn sys_mprotect(addr: u64, len: u64, prot: u64) -> Result<u64, Errno> {
    compat::with_current_compat(|cs| mprotect_impl(&mut cs.vm.lock(), addr, len, prot as u32))
        .unwrap_or(Err(Errno::EINVAL))
}

fn mprotect_impl(vm: &mut VmRegionSet, addr: u64, len: u64, prot: u32) -> Result<u64, Errno> {
    let pages = user_pages(addr, len)?;
    for m in &vm.mmaps {
        if m.base >= addr + pages * PAGE_SIZE || m.base + m.pages * PAGE_SIZE <= addr {
            continue;
        }
        if let Some(file) = m.backing.as_ref().and_then(|b| b.shared.as_ref()) {
            if prot == 0 || (prot & 2 != 0 && !file.0.may_write()) {
                return Err(Errno::EACCES);
            }
        }
    }
    if pages == 0 {
        return Ok(0);
    }

    // Проверка покрытия: каждая страница диапазона должна быть отображена в
    {
        let mut covered = vm.mmaps.clone();
        if vm.current_brk > vm.brk_lazy_from {
            covered.push(MmapRegion {
                base: vm.brk_lazy_from,
                pages: (vm.current_brk - vm.brk_lazy_from).div_ceil(PAGE_SIZE),
                writable: true,
                nx: true,
                prot: super::mem::PROT_READ | super::mem::PROT_WRITE,
                anon: true,
                backing: None,
            });
        }
        let region_rejected = matches!(plan_munmap(addr, len, &covered), MunmapPlan::Reject(_));
        // Страница приемлема, когда её покрывает планировщик регионов ИЛИ она
        let unmapped = (0..pages)
            .filter(|i| vmm::virt_to_phys(addr + i * PAGE_SIZE).is_none())
            .count();
        if region_rejected && unmapped > 0 {
            return Err(Errno::ENOMEM);
        }
    }

    let (writable, nx) = prot_to_flags(prot);
    let prot_none = prot == 0;
    // Read-only shared VT surface нельзя сделать записываемой: экран публикует
    if writable {
        for i in 0..pages {
            if let Some(pte) = vmm::walk_pte(addr + i * PAGE_SIZE) {
                if pte.flags().contains(vmm::VT_RO_BIT) {
                    return Err(Errno::EACCES);
                }
            }
        }
    }
    // Второй проход: аппаратное состояние меняют только резидентные страницы.
    // PROT_NONE полностью убирает PTE (последующее касание обязано дать SIGSEGV,
    for i in 0..pages {
        let page = addr + i * PAGE_SIZE;
        // `user_pages` уже доказал, что весь диапазон ниже `USER_ADDR_MAX`;
        // проверка повторяется, чтобы инвариант жил рядом с вызовами таблиц
        // отображения, освободить (путь PROT_NONE: UAF PMM) или переотобразить с
        if page >= USER_ADDR_MAX {
            return Err(Errno::EINVAL);
        }
        if vmm::virt_to_phys(page).is_some() {
            if prot_none {
                // PROT_NONE убирает трансляцию; COW-разделённый кадр делает unref
                let _ = vmm::release_user_leaf(page);
            } else {
                // Сырые флаги листа (`page_flags` пересекает весь обход и потому
                // владения нужно читать из самого листового PTE).
                let Some(old_flags) = vmm::walk_pte(page).map(|pte| pte.flags()) else {
                    continue;
                };
                // COW-лист остаётся разделяемым: сохранить его маркер и никогда не
                let mut new_flags = leaf_flags(writable, nx);
                if old_flags.contains(vmm::MMIO_BIT) {
                    // Framebuffer: сохранить MMIO-маркер (иначе следующий
                    let cache = PageTableFlags::from_bits_truncate(pat::mmio_cache_bits_from(
                        old_flags.bits(),
                        pat::wc_supported(),
                    ));
                    new_flags |= vmm::MMIO_BIT | cache;
                } else if old_flags.contains(vmm::VT_RO_BIT) {
                    // Read-only VT-поверхность: маркер владения сохраняется,
                    new_flags |= vmm::VT_RO_BIT;
                } else if old_flags.contains(vmm::SHARED_BIT) {
                    // MAP_SHARED: кадр общий с файлом/другим процессом. Права
                    // отображения меняются на месте, маркер и ссылка владения
                    // сохраняются; write в PROT_READ-диапазон обязан дать
                    new_flags |= vmm::SHARED_BIT;
                } else if old_flags.contains(vmm::COW_BIT) {
                    new_flags |= vmm::COW_BIT;
                    new_flags = new_flags - PageTableFlags::WRITABLE;
                    // Записать право записи ОТОБРАЖЕНИЯ на разделяемом листе:
                    if writable {
                        new_flags = new_flags - vmm::RO_BIT;
                    } else {
                        new_flags |= vmm::RO_BIT;
                    }
                }
                // Переставить флаги на месте: тот же кадр, без аллокации PMM,
                let _ = vmm::set_user_leaf_flags(page, new_flags);
            }
        }
    }

    update_region_flags(&mut vm.mmaps, addr, pages, writable, nx, prot);
    Ok(0)
}

/// Обновить отслеживаемую защиту байтов региона, покрытых `mprotect`, разрезая
fn update_region_flags(
    regions: &mut Vec<MmapRegion>,
    base: u64,
    pages: u64,
    writable: bool,
    nx: bool,
    prot: u32,
) {
    let ustart = base;
    let uend = base.saturating_add(pages.saturating_mul(PAGE_SIZE));
    if uend <= ustart {
        return;
    }
    let mut out: Vec<MmapRegion> = Vec::with_capacity(regions.len().saturating_add(2));
    for r in regions.iter() {
        let rstart = r.base;
        let rend = r.base.saturating_add(r.pages.saturating_mul(PAGE_SIZE));
        if rend <= ustart || rstart >= uend {
            // Перекрытия нет: без изменений.
            out.push(r.clone());
            continue;
        }
        // Выживший левый поддиапазон сохраняет старую защиту.
        if rstart < ustart {
            out.push(MmapRegion {
                base: rstart,
                pages: (ustart - rstart) / PAGE_SIZE,
                writable: r.writable,
                nx: r.nx,
                prot: r.prot,
                anon: r.anon,
                backing: r.backing.clone(),
            });
        }
        // Покрытая середина получает новую защиту. У file-backed региона её первая
        let mstart = core::cmp::max(rstart, ustart);
        let mend = core::cmp::min(rend, uend);
        out.push(MmapRegion {
            base: mstart,
            pages: (mend - mstart) / PAGE_SIZE,
            writable,
            nx,
            prot,
            anon: r.anon,
            backing: r.backing.clone().map(|mut b| {
                b.file_offset = b.file_offset.saturating_add(mstart - rstart);
                b
            }),
        });
        // Выживший правый поддиапазон сохраняет старую защиту и свой сдвинутый
        if rend > uend {
            out.push(MmapRegion {
                base: uend,
                pages: (rend - uend) / PAGE_SIZE,
                writable: r.writable,
                nx: r.nx,
                prot: r.prot,
                anon: r.anon,
                backing: r.backing.clone().map(|mut b| {
                    b.file_offset = b.file_offset.saturating_add(uend - rstart);
                    b
                }),
            });
        }
    }
    *regions = out;
}

/// Write-fault на присутствующей странице: обслуживание copy-on-write. Лист
/// обязан быть COW-разделённым (`COW_BIT`, оставленный
/// [`crate::memory::vmm::fork_user_space_cow`]) И его отображение обязано разрешать
fn handle_cow_fault(addr: u64, caused_by_write: bool, user_mode: bool) -> bool {
    if !caused_by_write || pf_registry_must_refuse(user_mode, compat::compat_lock_held()) {
        return false;
    }
    // `cow_copy_page` сам проверяет оба маркера: присутствующая read-only
    let page = addr & !(PAGE_SIZE - 1);
    crate::memory::vmm::cow_copy_page(page)
}

/// Подпереть страницу по `addr` по требованию (анонимные `mmap`-регионы и куча
///     нарушения NX/RO обязаны дать SIGSEGV; COW подключится здесь позже);
/// Контракт со слоем syscall (см. doc модуля): код ядра никогда не трогает память
/// пользователя под compat-локом реестра, поэтому этот обработчик всегда может
pub fn handle_user_page_fault(
    addr: u64,
    protection_violation: bool,
    caused_by_write: bool,
    user_mode: bool,
) -> bool {
    if addr >= USER_ADDR_MAX {
        return false;
    }
    if protection_violation {
        return handle_cow_fault(addr, caused_by_write, user_mode);
    }
    // Отказ ring 3 обслуживается всегда: повторным входом в нереентерабельный
    // стояла проверка «глубина > 0 на этом CPU», и тик, вытеснивший владельца
    // между `enter` и `lock()`, превращал законную запись в ленивую страницу
    if pf_registry_must_refuse(user_mode, compat::compat_lock_held()) {
        crate::error!(
            "[PF] fault on user addr 0x{:x} inside with_current_compat - refusing re-entry",
            addr
        );
        return false;
    }
    let page = addr & !(PAGE_SIZE - 1);
    compat::with_current_compat(|cs| {
        let vm = &mut cs.vm.lock();
        // Классифицируем страницу для чистой политики [`validate::page_acceptance`]:
        let brk_end = vm.current_brk.saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let mut region_base = 0u64;
        let (kind, writable, nx) = if page >= vm.brk_lazy_from && page < brk_end {
            (MappingKind::LazyHeap, true, true)
        } else if let Some(r) = vm
            .mmaps
            .iter()
            .find(|r| page >= r.base && page < r.base + r.pages * PAGE_SIZE)
        {
            region_base = r.base;
            let kind = if r.prot == 0 {
                // PROT_NONE (например, guard-страница стека потока): касание —
                MappingKind::ProtNone
            } else if !r.anon {
                // File-backed регионы отображены жадно; отсутствующий PTE здесь —
                MappingKind::Eager
            } else {
                MappingKind::LazyAnon
            };
            (kind, r.writable, r.nx)
        } else {
            (MappingKind::Outside, false, false)
        };
        let present = vmm::virt_to_phys(page).is_some();
        match validate::page_acceptance(present, kind) {
            // Снова резидентна (гонка сжатия/роста) — инструкция просто повторится.
            PageAcceptance::Accept => true,
            PageAcceptance::Refuse => {
                if kind == MappingKind::Eager {
                    crate::error!(
                        "[PF] missing PTE in eager file-backed region base=0x{:x} addr=0x{:x}",
                        region_base,
                        addr
                    );
                }
                false
            }
            PageAcceptance::Populate => {
                map_zeroed_range(page, page + PAGE_SIZE, leaf_flags(writable, nx))
            }
        }
    })
    .unwrap_or(false)
}

/// Подпереть page-by-page пользовательский диапазон, который ядро собирается
/// ПРЕДУСЛОВИЕ: вызывающий не держит `COMPAT_STATES` — [`handle_user_page_fault`]
pub fn populate_user_in(start: u64, len: u64) -> Result<(), Errno> {
    populate_user_range(start, len)
}

/// Подпереть page-by-page пользовательский диапазон, в который ядро собирается
/// TOCTOU-контракт не ослаблен: подпирание лишь делает страницу резидентной,
/// ПРЕДУСЛОВИЕ: вызывающий не держит `COMPAT_STATES` (см. [`populate_user_in`]).
pub fn populate_user_out(start: u64, len: u64) -> Result<(), Errno> {
    populate_user_range(start, len)
}

/// Общий движок подпирания: обход страниц диапазона с политикой
/// Диапазон обязан пройти [`super::validate::check_user_range`] до обхода
fn populate_user_range(start: u64, len: u64) -> Result<(), Errno> {
    use super::validate::{check_user_range, spanned_pages, PtrCheck};
    if len == 0 {
        return Ok(());
    }
    if check_user_range(start, len) != PtrCheck::Ok {
        return Err(Errno::EFAULT);
    }
    for page in spanned_pages(start, len) {
        if vmm::virt_to_phys(page).is_some() {
            continue;
        }
        // Копия ядра: отказ здесь — kernel-mode (U=0), поэтому guard обязан
        if !handle_user_page_fault(page, false, true, false) {
            return Err(Errno::EFAULT);
        }
    }
    Ok(())
}

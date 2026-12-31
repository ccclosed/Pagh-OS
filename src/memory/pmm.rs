// memory/pmm.rs — Physical Memory Manager (битовый аллокатор кадров).

use crate::memory::cow::CowRefs;
use crate::sync::spinlock::Spinlock;
use limine::memmap;
use limine::request::MemmapResponse;

use super::frame_bitmap::FrameBitmap;
use super::layout::PAGE_SIZE as FRAME_SIZE;

/// Всё ниже 1 МиБ зарезервировано навсегда (IVT и данные BIOS).
const LOW_RESERVED: u64 = 0x100000;

/// Число диапазонов ядра и модулей Limine, сохраняемых без аллокации.
const MAX_KERNEL_RANGES: usize = 16;

/// Состояние Physical Memory Manager (битовый аллокатор).
struct Pmm {
    bitmap: FrameBitmap<'static>,
    /// База физического адреса, с которой битмап начинает отсчёт.
    base_addr: u64,
    /// Старший отслеживаемый адрес + 1.
    top_addr: u64,
    /// Физическая база собственного хранилища битмапа.
    bitmap_phys: u64,
    /// Размер собственного хранилища битмапа в байтах.
    bitmap_bytes: u64,
    /// Физические диапазоны `[start, end)` образа ядра, из Limine.
    kernel_ranges: [(u64, u64); MAX_KERNEL_RANGES],
    /// Число валидных записей в [`Pmm::kernel_ranges`].
    kernel_range_count: usize,
}

impl Pmm {
    /// `true`, если `addr` попадает в постоянно зарезервированный регион.
    fn is_reserved(&self, addr: u64) -> bool {
        if addr < LOW_RESERVED {
            return true;
        }
        if addr >= self.bitmap_phys && addr < self.bitmap_phys + self.bitmap_bytes {
            return true;
        }
        for i in 0..self.kernel_range_count {
            let (start, end) = self.kernel_ranges[i];
            if addr >= start && addr < end {
                return true;
            }
        }
        false
    }
}

/// Глобальное состояние PMM под единым спинлоком.
/// `None`, пока не выполнен [`init`].
static PMM: Spinlock<Option<Pmm>> = Spinlock::new(None);

/// Инициализировать Physical Memory Manager по карте памяти Limine.
pub fn init(memmap: &MemmapResponse) {
    let entries = memmap.entries();

    // Найти диапазон: минимальная пригодная база и максимальная пригодная вершина.
    let mut base = u64::MAX;
    let mut top = 0u64;

    // Первый проход: определить общий диапазон и объём пригодной памяти.
    for entry in entries {
        if entry.type_ == memmap::MEMMAP_USABLE {
            if entry.base < base {
                base = entry.base;
            }
            let entry_top = entry.base + entry.length;
            if entry_top > top {
                top = entry_top;
            }
        }
    }

    if base == u64::MAX {
        crate::error!("[PMM] no usable memory found!");
        return;
    }

    // Выровнять базу вниз, вершину — вверх до FRAME_SIZE.
    base &= !(FRAME_SIZE - 1);
    top = (top + FRAME_SIZE - 1) & !(FRAME_SIZE - 1);

    let total_frames = ((top - base) / FRAME_SIZE) as usize;
    // Размер битмапа в байтах: total_frames / 8 с округлением до выравнивания на 8.
    let bitmap_words = FrameBitmap::words_for(total_frames);
    let bitmap_bytes = bitmap_words * 8;

    crate::debug!(
        "Memory range: 0x{:x}..0x{:x} ({} MB)",
        base,
        top,
        (top - base) / (1024 * 1024)
    );
    crate::debug!(
        "Total frames: {}, bitmap: {} bytes",
        total_frames,
        bitmap_bytes
    );

    // Найти пригодный регион, достаточно большой для битмапа.
    let mut bitmap_phys_addr: u64 = 0;
    for entry in entries {
        if entry.type_ == memmap::MEMMAP_USABLE {
            let region_end = entry.base + entry.length;
            if entry.length >= bitmap_bytes as u64 {
                let candidate = (entry.base + 0x200000) & !(FRAME_SIZE - 1); // смещение 2 МиБ
                if candidate + bitmap_bytes as u64 <= region_end {
                    bitmap_phys_addr = candidate;
                    break;
                }
                bitmap_phys_addr = entry.base;
                break;
            }
        }
    }

    if bitmap_phys_addr == 0 {
        // Ни один пригодный регион не вмещает весь битмап.
        panic!(
            "[PMM] no usable memory region fits the {}-byte frame bitmap ({} frames in 0x{:x}..0x{:x}); cannot initialize the frame allocator",
            bitmap_bytes, total_frames, base, top
        );
    }

    crate::debug!("Bitmap at physical: 0x{:x}", bitmap_phys_addr);

    // Захватить физический диапазон(ы) образа ядра из записей memmap Limine.
    let mut kernel_ranges = [(0u64, 0u64); MAX_KERNEL_RANGES];
    let mut kernel_range_count = 0usize;
    for entry in entries {
        if entry.type_ == memmap::MEMMAP_EXECUTABLE_AND_MODULES {
            if kernel_range_count >= MAX_KERNEL_RANGES {
                crate::warn!(
                    "[PMM] more kernel/module ranges than MAX_KERNEL_RANGES; some not tracked"
                );
                break;
            }
            let start = align_down(entry.base, FRAME_SIZE);
            let end = align_up(entry.base + entry.length, FRAME_SIZE);
            kernel_ranges[kernel_range_count] = (start, end);
            kernel_range_count += 1;
            crate::debug!(
                "[PMM] reserved kernel/module range: 0x{:x}..0x{:x}",
                start,
                end
            );
        }
    }

    // Отобразить битмап в адресное пространство ядра через HHDM.
    let hhdm = crate::HHDM_OFFSET.load(core::sync::atomic::Ordering::Relaxed);
    let bitmap_virt = (bitmap_phys_addr + hhdm) as *mut u64;
    // SAFETY: Limine предоставил пригодную RAM, доступную через HHDM. Диапазон
    // целиком помещается в регион и навсегда исключён из выдачи в is_reserved.
    let words = unsafe { core::slice::from_raw_parts_mut(bitmap_virt, bitmap_words) };
    let mut pmm = Pmm {
        bitmap: FrameBitmap::new(words, total_frames),
        base_addr: base,
        top_addr: top,
        bitmap_phys: bitmap_phys_addr,
        bitmap_bytes: bitmap_bytes as u64,
        kernel_ranges,
        kernel_range_count,
    };

    // Только целые страницы пригодной RAM. Одна политика резервирования при
    // загрузке и при возврате; повторная запись не увеличивает счётчик.
    for entry in entries.iter().filter(|e| e.type_ == memmap::MEMMAP_USABLE) {
        let start = align_up(entry.base, FRAME_SIZE);
        let end = align_down(entry.base + entry.length, FRAME_SIZE);
        for addr in (start..end).step_by(FRAME_SIZE as usize) {
            if !pmm.is_reserved(addr) {
                pmm.bitmap.release(((addr - base) / FRAME_SIZE) as usize);
            }
        }
    }
    let free_count = pmm.bitmap.free_count();
    let total = pmm.bitmap.len();

    // Опубликовать полностью собранное состояние. Логирование держать вне секции лока.
    *PMM.lock() = Some(pmm);

    crate::debug!(
        "PMM Initialized: {} / {} frames free ({} MB / {} MB)",
        free_count,
        total,
        (free_count as u64 * FRAME_SIZE) / (1024 * 1024),
        (total as u64 * FRAME_SIZE) / (1024 * 1024),
    );
}

/// Выделить один физический кадр (4 КБ).
pub fn alloc_frame() -> Option<u64> {
    alloc_frames_contiguous(1)
}

/// Выделить первый подходящий непрерывный диапазон. Нулевой запрос отклоняется.
pub fn alloc_frames_contiguous(count: usize) -> Option<u64> {
    let mut guard = PMM.lock();
    let pmm = guard.as_mut()?;
    let start = pmm.bitmap.allocate(count)?;
    Some(pmm.base_addr + start as u64 * FRAME_SIZE)
}

/// Вернуть диапазон из `alloc_frames_contiguous`. Вызывающий владеет всеми
/// кадрами диапазона; путь для отдельных COW и IPC-кадров — `free_frame`.
pub fn free_frames_contiguous(base: u64, count: usize) {
    if count == 0 {
        return;
    }

    let mut guard = PMM.lock();
    let pmm = match *guard {
        Some(ref mut pmm) => pmm,
        None => return, // Не инициализирован
    };

    if base < pmm.base_addr || base >= pmm.top_addr {
        return; // Вне нашего диапазона
    }

    let start = ((base - pmm.base_addr) / FRAME_SIZE) as usize;
    let end = start.saturating_add(count).min(pmm.bitmap.len());
    for i in start..end {
        let addr = pmm.base_addr + i as u64 * FRAME_SIZE;
        if !pmm.is_reserved(addr) {
            pmm.bitmap.release(i);
        }
    }
}

/// Освободить ранее выделенный физический кадр.
/// Вызывать после снятия последней ссылки COW. IPC может отложить возврат.
pub fn free_frame(addr: u64) {
    // Проверка владения берёт COW_REFS и PINS до PMM и отпускает их первыми.
    if frame_is_cow_shared(addr) {
        crate::error!(
            "[PMM] refusing to free COW-shared frame=0x{:016x} - release path must cow_unref first",
            addr
        );
        return;
    }
    if crate::memory::pin::defer_free(addr) {
        return;
    }
    let mut guard = PMM.lock();
    let pmm = match *guard {
        Some(ref mut pmm) => pmm,
        None => return, // Не инициализирован
    };

    if addr < pmm.base_addr || addr >= pmm.top_addr {
        return; // Вне нашего диапазона
    }

    // Отказать в освобождении зарезервированных кадров (ниже 1 МиБ, кадры
    if pmm.is_reserved(addr) {
        return;
    }

    let idx = ((addr - pmm.base_addr) / FRAME_SIZE) as usize;
    let double_free = !pmm.bitmap.release(idx);
    drop(guard);
    if double_free {
        crate::error!(
            "[PMM] DOUBLE FREE frame=0x{:016x} - frame ownership bug (see caller)",
            addr
        );
    }
}

// ─── разделение COW-кадров (fork copy-on-write) ──────────────────────────────
// владения проверяются `host-tests` по тому же исходнику, что компилирует ядро.

static COW_REFS: Spinlock<CowRefs> = Spinlock::new(CowRefs::new());

/// Зарегистрировать ещё одного COW-шарящего `frame`. `fork_user_space_cow`
pub fn cow_ref(frame: u64) {
    COW_REFS.lock().acquire(frame);
}

/// Отпустить одного COW-шарящего `frame`. Возвращает `true`, когда вызывающий
/// обязан вернуть кадр в битмап свободных (на него больше не ссылается ни одно
pub fn cow_unref(frame: u64) -> bool {
    COW_REFS.lock().release(frame)
}

/// Текущий COW-счётчик `frame` (0, когда кадр приватный/неучтённый).
/// Используется диагностикой и in-QEMU self-тестом владения; пути
/// освобождения обязаны использовать возврат [`cow_unref`], а не
pub fn cow_refs(frame: u64) -> u32 {
    COW_REFS.lock().refs(frame)
}

/// Число кадров, отслеживаемых сейчас как COW-разделяемые (диагностика/selftest).
pub fn cow_tracked_frames() -> usize {
    COW_REFS.lock().tracked_frames()
}

/// `true`, пока у `frame` есть хотя бы один зарегистрированный COW-шарящий.
fn frame_is_cow_shared(frame: u64) -> bool {
    COW_REFS.lock().refs(frame) != 0
}

/// Общее число отслеживаемых кадров.
pub fn total_frames() -> usize {
    match *PMM.lock() {
        Some(ref pmm) => pmm.bitmap.len(),
        None => 0,
    }
}

/// Число свободных кадров.
pub fn free_frames() -> usize {
    match *PMM.lock() {
        Some(ref pmm) => pmm.bitmap.free_count(),
        None => 0,
    }
}

// ─── Хелперы ─────────────────────────────────────────────────────────────

fn align_up(addr: u64, align: u64) -> u64 {
    (addr + align - 1) & !(align - 1)
}

fn align_down(addr: u64, align: u64) -> u64 {
    addr & !(align - 1)
}

// memory/pmm.rs — Physical Memory Manager (битовый аллокатор кадров).

use crate::memory::cow::CowRefs;
use crate::sync::spinlock::Spinlock;
use limine::memmap;
use limine::request::MemmapResponse;

const FRAME_SIZE: u64 = 4096;

/// Всё ниже 1 МиБ зарезервировано навсегда (IVT реального режима, BIOS data
const LOW_RESERVED: u64 = 0x100000;

/// Максимальное число физических диапазонов образа ядра, захватываемых в
const MAX_KERNEL_RANGES: usize = 16;

/// Состояние Physical Memory Manager (битовый аллокатор).
struct Pmm {
    /// Битмап: один бит на кадр 4 КБ. 1 = свободен, 0 = занят.
    bitmap: &'static mut [u64],
    /// Общее число отслеживаемых кадров.
    total_frames: usize,
    /// Число свободных кадров.
    free_count: usize,
    /// База физического адреса, с которой битмап начинает отсчёт.
    base_addr: u64,
    /// Старший отслеживаемый адрес + 1.
    top_addr: u64,
    /// Физическая база собственного хранилища битмапа.
    bitmap_phys: u64,
    /// Размер собственного хранилища битмапа в байтах.
    bitmap_bytes: u64,
    /// Физические диапазоны `[start, end)` образа ядра, захваченные в init из
    kernel_ranges: [(u64, u64); MAX_KERNEL_RANGES],
    /// Число валидных записей в [`Pmm::kernel_ranges`].
    kernel_range_count: usize,
}

impl Pmm {
    /// `true`, если `addr` попадает в постоянно зарезервированный регион,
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
/// `None`, пока не выполнен [`init`]. Лок даёт эксклюзивный доступ, и именно
static PMM: Spinlock<Option<Pmm>> = Spinlock::new(None);

/// Инициализировать Physical Memory Manager по карте памяти Limine.
pub fn init(memmap: &MemmapResponse) {
    let entries = memmap.entries();

    // Найти диапазон: минимальная пригодная база и максимальная пригодная вершина.
    let mut base = u64::MAX;
    let mut top = 0u64;
    let mut total_usable = 0u64;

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
            total_usable += entry.length;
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
    let bitmap_words = (total_frames + 63) / 64;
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
        // Ни один пригодный регион не вмещает весь битмап. Продолжать с
        panic!(
            "[PMM] no usable memory region fits the {}-byte frame bitmap ({} frames in 0x{:x}..0x{:x}); cannot initialize the frame allocator",
            bitmap_bytes, total_frames, base, top
        );
    }

    crate::debug!("Bitmap at physical: 0x{:x}", bitmap_phys_addr);

    // Захватить физический диапазон(ы) образа ядра из записей memmap Limine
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
    let bitmap_slice: &'static mut [u64];

    // SAFETY: регион битмапа находится в пригодной RAM, поэтому доступ через
    // HHDM валиден. Сначала обнуляем его.
    unsafe {
        let slice_ptr = core::slice::from_raw_parts_mut(bitmap_virt, bitmap_words);
        slice_ptr.fill(0);
        bitmap_slice = slice_ptr;
    }

    // Пометить все кадры занятыми, затем освободить пригодные регионы.
    let mut pmm = Pmm {
        bitmap: bitmap_slice,
        total_frames,
        free_count: 0,
        base_addr: base,
        top_addr: top,
        bitmap_phys: bitmap_phys_addr,
        bitmap_bytes: bitmap_bytes as u64,
        kernel_ranges,
        kernel_range_count,
    };

    // ─── Логика резервирования (free/reserve кадра) ─────────────────────

    // Освободить кадры в пригодных регионах, но защитить сам битмап.
    for entry in entries {
        if entry.type_ == memmap::MEMMAP_USABLE {
            let region_start = entry.base;
            let region_end = entry.base + entry.length;

            // Пометить кадры региона свободными, кроме занятых битмапом.
            let frame_start = align_up(region_start, FRAME_SIZE);
            let frame_end = align_down(region_end, FRAME_SIZE);

            let mut addr = frame_start;
            while addr < frame_end {
                // (1) Зарезервировать всё ниже 1 МиБ (legacy/BIOS/IVT).
                if addr < 0x100000 {
                    addr += FRAME_SIZE;
                    continue;
                }
                // (2) Пропустить собственные физические кадры битмапа.
                if addr >= bitmap_phys_addr && addr < bitmap_phys_addr + bitmap_bytes as u64 {
                    addr += FRAME_SIZE;
                    continue;
                }

                let idx = ((addr - base) / FRAME_SIZE) as usize;
                let word = idx / 64;
                let bit = idx % 64;
                if word < pmm.bitmap.len() {
                    pmm.bitmap[word] |= 1u64 << bit;
                    pmm.free_count += 1;
                }
                addr += FRAME_SIZE;
            }
        }
    }

    // Также пометить собственные кадры битмапа занятыми.
    let mut bm_addr = bitmap_phys_addr;
    while bm_addr < bitmap_phys_addr + bitmap_bytes as u64 {
        let idx = ((bm_addr - base) / FRAME_SIZE) as usize;
        let word = idx / 64;
        let bit = idx % 64;
        if word < pmm.bitmap.len() {
            if pmm.bitmap[word] & (1u64 << bit) != 0 {
                pmm.bitmap[word] &= !(1u64 << bit);
                pmm.free_count -= 1;
            }
        }
        bm_addr += FRAME_SIZE;
    }

    let free_count = pmm.free_count;
    let total = pmm.total_frames;

    // Опубликовать полностью собранное состояние. Логирование держать вне секции лока.
    *PMM.lock() = Some(pmm);

    crate::debug!(
        "PMM Initialized: {} / {} frames free ({} MB / {} MB)",
        free_count,
        total,
        (free_count as u64 * FRAME_SIZE) / (1024 * 1024),
        (total as u64 * FRAME_SIZE) / (1024 * 1024),
    );

    let _ = total_usable;
}

/// Выделить один физический кадр (4 КБ).
pub fn alloc_frame() -> Option<u64> {
    let mut guard = PMM.lock();
    let pmm = match *guard {
        Some(ref mut pmm) => pmm,
        None => return None, // Не инициализирован
    };

    let base_addr = pmm.base_addr;

    // Простой линейный поиск свободного кадра.
    for word_idx in 0..pmm.bitmap.len() {
        let word = pmm.bitmap[word_idx];
        if word != 0 {
            let bit = word.trailing_zeros() as usize;
            pmm.bitmap[word_idx] &= !(1u64 << bit);
            pmm.free_count -= 1;

            let frame_idx = word_idx * 64 + bit;
            let addr = base_addr + (frame_idx as u64) * FRAME_SIZE;
            return Some(addr);
        }
    }

    None
}

/// Выделить `count` физически непрерывных кадров по 4 КиБ.
/// Гарантии (как у [`alloc_frame`]): возвращённая база выровнена на страницу
/// Каждый успешный вызов пар должен иметь ровно один
pub fn alloc_frames_contiguous(count: usize) -> Option<u64> {
    if count == 0 {
        return None;
    }

    let mut guard = PMM.lock();
    let pmm = match *guard {
        Some(ref mut pmm) => pmm,
        None => return None, // Не инициализирован
    };

    let total = pmm.total_frames;
    if count > total {
        return None;
    }

    // Линейный поиск первого прогона из `count` идущих подряд свободных кадров.
    // Инвариант цикла: при `run_len > 0` кадры в
    let mut run_start: usize = 0;
    let mut run_len: usize = 0;
    let mut found: Option<usize> = None;

    let mut idx = 0usize;
    while idx < total {
        let word = idx / 64;
        let bit = idx % 64;
        let is_free = (pmm.bitmap[word] >> bit) & 1 == 1;

        if is_free {
            if run_len == 0 {
                run_start = idx;
            }
            run_len += 1;
            if run_len == count {
                found = Some(run_start);
                break;
            }
        } else {
            run_len = 0;
        }
        idx += 1;
    }

    let start = found?;

    // Пометить весь прогон занятым.
    for i in start..start + count {
        let word = i / 64;
        let bit = i % 64;
        pmm.bitmap[word] &= !(1u64 << bit);
    }
    pmm.free_count -= count;

    let addr = pmm.base_addr + (start as u64) * FRAME_SIZE;
    Some(addr)
}

/// Освободить `count`-кадровый физически непрерывный прогон, ранее выданный
/// пропускаются. `base` должен быть выровненной на страницу базой, возвращённой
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
    for i in start..start + count {
        if i >= pmm.total_frames {
            break;
        }
        let addr = pmm.base_addr + (i as u64) * FRAME_SIZE;
        // Отказать в освобождении зарезервированных кадров (ниже 1 МиБ, кадры
        if pmm.is_reserved(addr) {
            continue;
        }
        let word = i / 64;
        let bit = i % 64;
        if pmm.bitmap[word] & (1u64 << bit) == 0 {
            pmm.bitmap[word] |= 1u64 << bit;
            pmm.free_count += 1;
        }
    }
}

/// Освободить ранее выделенный физический кадр.
/// `alloc_frame` — use-after-free. Легитимный путь освобождения
/// приходит сюда только когда последняя ссылка ушла.
pub fn free_frame(addr: u64) {
    // Проверка владения берёт COW_REFS и PINS до PMM и отпускает их первыми; ни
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
    let word = idx / 64;
    let bit = idx % 64;

    let mut double_free = false;
    if word < pmm.bitmap.len() {
        if pmm.bitmap[word] & (1u64 << bit) == 0 {
            pmm.bitmap[word] |= 1u64 << bit;
            pmm.free_count += 1;
        } else {
            // Кадр уже помечен свободным -> double free (или освобождение кадра,
            // которым этот вызывающий никогда не владел). Это ровно та ошибка
            // обнуляется новым владельцем.
            double_free = true;
        }
    }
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
        Some(ref pmm) => pmm.total_frames,
        None => 0,
    }
}

/// Число свободных кадров.
pub fn free_frames() -> usize {
    match *PMM.lock() {
        Some(ref pmm) => pmm.free_count,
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

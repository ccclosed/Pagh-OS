// memory/heap.rs — куча ядра / глобальный аллокатор.
// ПОЧЕМУ НЕ linked_list_allocator: это чистый first-fit список свободных

use core::alloc::{GlobalAlloc, Layout};
use core::sync::atomic::{AtomicUsize, Ordering};

use good_memory_allocator::SpinLockedAllocator;

/// Обёртка над galloc, безопасная к прерываниям.
/// таймер мог вытеснить поток ПОСРЕДИ АЛЛОКАЦИИ, пока тот держал лок кучи.
/// `Spinlock` ядра (VFS, ext2, консоль, ...), крутился бы на локе кучи с
/// выключенными прерываниями, а вытесненный владелец никогда бы не
struct IrqSafeAllocator {
    inner: SpinLockedAllocator,
}

impl IrqSafeAllocator {
    #[inline]
    fn guarded<R>(&self, f: impl FnOnce(&SpinLockedAllocator) -> R) -> R {
        let were_enabled = crate::arch::cpu::interrupts_enabled();
        crate::arch::cpu::disable_interrupts();
        let r = f(&self.inner);
        if were_enabled {
            crate::arch::cpu::enable_interrupts();
        }
        r
    }
}

/// Живые байты, выданные успешными аллокациями (размер запроса прибавляется на
static HEAP_USED: AtomicUsize = AtomicUsize::new(0);

/// Вычесть `bytes` из [`HEAP_USED`] без underflow (случайный/двойной free не
/// должен завернуть счётчик в астрономическое «used»).
fn heap_used_sub(bytes: usize) {
    let mut cur = HEAP_USED.load(Ordering::Relaxed);
    loop {
        if cur == 0 {
            return;
        }
        match HEAP_USED.compare_exchange_weak(
            cur,
            cur.saturating_sub(bytes),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(now) => cur = now,
        }
    }
}

// SAFETY: делегирует `SpinLockedAllocator` (корректный `GlobalAlloc`); обёртка
// лишь добавляет маскирование прерываний вокруг каждой операции и учёт живых
// байт для `stats`.
unsafe impl GlobalAlloc for IrqSafeAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = self.guarded(|a| a.alloc(layout));
        if !ptr.is_null() {
            HEAP_USED.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.guarded(|a| a.dealloc(ptr, layout));
        heap_used_sub(layout.size());
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = self.guarded(|a| a.alloc_zeroed(layout));
        if !ptr.is_null() {
            HEAP_USED.fetch_add(layout.size(), Ordering::Relaxed);
        }
        ptr
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = self.guarded(|a| a.realloc(ptr, layout, new_size));
        if !new_ptr.is_null() {
            // При ошибке galloc оставляет исходную аллокацию живой, поэтому
            heap_used_sub(layout.size());
            HEAP_USED.fetch_add(new_size, Ordering::Relaxed);
        }
        new_ptr
    }
}

/// Экземпляр глобального аллокатора (Requirement 10.1). Объявлен ровно один раз.
#[global_allocator]
static ALLOCATOR: IrqSafeAllocator = IrqSafeAllocator {
    inner: SpinLockedAllocator::empty(),
};

/// Всего байт, отданных аллокатору в [`init`], записано для [`stats`].
static HEAP_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Инициализировать кучу ядра.
pub fn init() {
    let heap_base = crate::memory::layout::heap_base();
    let initial_pages = crate::memory::layout::HEAP_INITIAL_PAGES;
    let initial_pages = cap_to_available(initial_pages);
    let heap_size = initial_pages * crate::memory::layout::PAGE_SIZE;

    // Отобразить начальные страницы кучи: один физический кадр на страницу,
    let mut addr = heap_base;
    for _ in 0..initial_pages {
        let frame = crate::memory::pmm::alloc_frame()
            .expect("PMM: failed to allocate frame for kernel heap");
        let flags = x86_64::structures::paging::PageTableFlags::PRESENT
            | x86_64::structures::paging::PageTableFlags::WRITABLE
            | x86_64::structures::paging::PageTableFlags::NO_EXECUTE;
        crate::memory::vmm::map(frame, addr, flags).expect("VMM: failed to map kernel heap page");
        addr += crate::memory::layout::PAGE_SIZE;
    }

    // Отдать только что отображённый регион аллокатору.
    // SAFETY: регион `[heap_base, heap_base + heap_size)` только что отображён
    // выше как present + writable и принадлежит исключительно куче. Он валиден
    // на всё время `'static` (куча ядра никогда не сносится). `init` обязан
    unsafe {
        ALLOCATOR.inner.init(heap_base as usize, heap_size as usize);
    }
    HEAP_SIZE.store(heap_size as usize, Ordering::Relaxed);

    crate::debug!(
        "Kernel heap initialized: 0x{:x}..0x{:x} ({} KB, fixed, galloc)",
        heap_base,
        heap_base + heap_size,
        heap_size / 1024
    );
}

/// Урезать `requested` страниц кучи до того, что PMM может отдать при загрузке.
/// `HEAP_MIN_RESERVE_FRAMES`) всему, что PMM должен обслужить после загрузки.
fn cap_to_available(requested: u64) -> u64 {
    let free = crate::memory::pmm::free_frames() as u64;
    let reserve = (free / 4).max(HEAP_MIN_RESERVE_FRAMES);
    let capped = requested.min(free.saturating_sub(reserve));
    if capped < requested {
        crate::warn!(
            "Kernel heap capped: {} pages ({} MiB) requested, RAM allows {} pages ({} MiB); \
             {} MiB left for PMM",
            requested,
            requested * crate::memory::layout::PAGE_SIZE / (1024 * 1024),
            capped,
            capped * crate::memory::layout::PAGE_SIZE / (1024 * 1024),
            free.saturating_sub(capped) * crate::memory::layout::PAGE_SIZE / (1024 * 1024)
        );
    }
    capped
}

/// Кадры, недоступные куче на машинах с дефицитом RAM (8 МиБ): собственные
const HEAP_MIN_RESERVE_FRAMES: u64 = 8 * 1024 * 1024 / crate::memory::layout::PAGE_SIZE;

/// Сообщить учёт кучи ядра как `(size, used, free)` в байтах.
pub fn stats() -> (usize, usize, usize) {
    let size = HEAP_SIZE.load(Ordering::Relaxed);
    let used = HEAP_USED.load(Ordering::Relaxed).min(size);
    (size, used, size - used)
}

// memory/layout.rs — единственный источник правды о фиксированных виртуальных регионах ядра.

/// Архитектурный размер страницы (4 КиБ).
pub const PAGE_SIZE: u64 = 4096;

// ─── регион стеков ядра на PID ──────────────────────────────────────────────

/// База региона стеков ядра на PID.
/// переполнение стека), за ней `KERNEL_STACK_PAGES` отображённых страниц стека.
pub const KERNEL_STACK_REGION_BASE: u64 = 0xFFFF_FE00_0000_0000;

/// Число отображённых страниц стека на один стек ядра.
pub const KERNEL_STACK_PAGES: u64 = 64;

/// Число guard-страниц перед каждым стеком ядра (неотображённая защита от переполнения).
pub const KERNEL_STACK_GUARD_PAGES: u64 = 1;

/// Байт на PID в регионе стеков ядра (guard-страницы + страницы стека).
pub const KERNEL_STACK_STRIDE: u64 = (KERNEL_STACK_PAGES + KERNEL_STACK_GUARD_PAGES) * PAGE_SIZE;

/// Вычислить адреса стека ядра для заданного PID.
pub fn kernel_stack_for_pid(
    pid: u64,
) -> (
    u64, /*guard_base*/
    u64, /*stack_base*/
    u64, /*stack_top*/
) {
    let guard_base = KERNEL_STACK_REGION_BASE + pid * KERNEL_STACK_STRIDE;
    let stack_base = guard_base + KERNEL_STACK_GUARD_PAGES * PAGE_SIZE;
    let stack_top = stack_base + KERNEL_STACK_PAGES * PAGE_SIZE;
    (guard_base, stack_base, stack_top)
}

// ─── пользовательский стек ───────────────────────────────────────────────────

/// Исключающая вершина региона пользовательского стека.
pub const USER_STACK_TOP: u64 = 0x7000_8000_0000;

/// Число страниц, отображаемых под пользовательский стек.
pub const USER_STACK_PAGES: u64 = 2048;

/// База, от которой bump-аллокацией выдаются анонимные `mmap`-регионы
pub const USER_MMAP_BASE: u64 = 0x2000_0000_0000;

/// Окно виртуальных адресов сервера под временные отображения клиентских
pub const IPC_WINDOW_BASE: u64 = 0x7F00_0000_0000;
/// Исключающая верхняя граница IPC-окна: 1 ТиБ минус одна страница под
pub const IPC_WINDOW_END: u64 = 0x7FFF_FFFF_F000;

// ─── куча ядра ───────────────────────────────────────────────────────────────

/// Начальный размер кучи ядра в страницах (131072 × 4 КиБ = 512 МиБ).
/// одной фиксированной куче. galloc должен вмещать весь разобранный индекс
/// для полного индекса нужен меньший компонент / локальное зеркало (или поднять
pub const HEAP_INITIAL_PAGES: u64 = 131072;

extern "C" {
    /// Начало образа ядра — задаётся линкер-скриптом
    static __kernel_start: u8;
    /// Конец образа ядра (BSS) — задаётся линкер-скриптом (выровнен по
    static __kernel_end: u8;
}

/// Виртуальный базовый адрес образа ядра (линкер-символ `__kernel_start`).
pub fn kernel_start() -> u64 {
    &raw const __kernel_start as u64
}

/// Виртуальный конечный адрес образа ядра (линкер-символ `__kernel_end`,
pub fn kernel_end() -> u64 {
    &raw const __kernel_end as u64
}

/// Размер образа ядра в байтах из линкер-символов
pub fn kernel_size() -> u64 {
    kernel_end() - kernel_start()
}

/// Каноническая база кучи ядра: адрес линкер-символа `__kernel_end`,
pub fn heap_base() -> u64 {
    (kernel_end() + (PAGE_SIZE - 1)) & !(PAGE_SIZE - 1)
}

// ─── окно MMIO ───────────────────────────────────────────────────────────────

// Окно MMIO по текущей схеме — это регион HHDM (higher-half direct map):

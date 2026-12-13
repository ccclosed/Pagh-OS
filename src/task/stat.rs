//! Учёт тиков и событий всей системы для `/proc/stat`.
//! однопроцессорная (`AGENTS.md`, инвариант 3): три счётчика — это набор одного
//! само по себе и так. Путь тика без локов и аллокаций: три операции над

use core::sync::atomic::{AtomicU64, Ordering};

/// `USER_HZ` Linux / частота тика этого ядра. Рендерер ничего не делит: один
pub const USER_HZ: u64 = 1000;

/// К какой корзине относится один тик таймера.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TickClass {
    /// Ring 3: CPU исполнял пользовательскую программу.
    User,
    /// Ring 0, но не idle: работа ядра (syscall'ы, драйверы, шелл, …).
    System,
    /// idle-задача или ожидание `hlt`: запускаемой работы нет.
    Idle,
}

/// Классифицировать один тик таймера по прерванному фрейму (`должно быть
#[inline]
pub fn classify_tick(interrupted_cs: u64, idle_task: bool, in_halt: bool) -> TickClass {
    if interrupted_cs & 3 == 3 && interrupted_cs != 0 {
        TickClass::User
    } else if idle_task || in_halt {
        TickClass::Idle
    } else {
        TickClass::System
    }
}

static USER_TICKS: AtomicU64 = AtomicU64::new(0);
static SYSTEM_TICKS: AtomicU64 = AtomicU64::new(0);
static IDLE_TICKS: AtomicU64 = AtomicU64::new(0);
/// Нечётно, пока тик засчитывается, чётно — когда счётчики согласованы.
static SEQ: AtomicU64 = AtomicU64::new(0);

static CONTEXT_SWITCHES: AtomicU64 = AtomicU64::new(0);
static PROCESSES: AtomicU64 = AtomicU64::new(0);
static BOOT_UNIX: AtomicU64 = AtomicU64::new(0);

/// Согласованный снимок трёх временных корзин в тиках (`USER_HZ`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuTicks {
    pub user: u64,
    pub system: u64,
    pub idle: u64,
}

/// Засчитать один прошедший тик ровно одной корзине. Вызывается только
/// обработчиком тика таймера; только атомики, без локов и аллокаций.
#[inline]
pub fn charge(class: TickClass) {
    SEQ.fetch_add(1, Ordering::Relaxed);
    match class {
        TickClass::User => USER_TICKS.fetch_add(1, Ordering::Relaxed),
        TickClass::System => SYSTEM_TICKS.fetch_add(1, Ordering::Relaxed),
        TickClass::Idle => IDLE_TICKS.fetch_add(1, Ordering::Relaxed),
    };
    // Release: приращение корзины выше видно до того, как читатель увидит чётный
    SEQ.fetch_add(1, Ordering::Release);
}

/// Атомарно прочитать все три корзины из одного набора завершённых тиков.
pub fn cpu_ticks() -> CpuTicks {
    loop {
        let seq = SEQ.load(Ordering::Acquire);
        if seq & 1 == 0 {
            let user = USER_TICKS.load(Ordering::Relaxed);
            let system = SYSTEM_TICKS.load(Ordering::Relaxed);
            let idle = IDLE_TICKS.load(Ordering::Relaxed);
            if SEQ.load(Ordering::Acquire) == seq {
                return CpuTicks { user, system, idle };
            }
        }
        // Тик прервал читателя между полем и завершающей проверкой: повтор.
        core::hint::spin_loop();
    }
}

/// Засчитать одно переключение контекста (вот-вот начнёт выполняться другая задача).
#[inline]
pub fn count_context_switch() {
    CONTEXT_SWITCHES.fetch_add(1, Ordering::Relaxed);
}

/// Число переключений контекста с загрузки.
#[inline]
pub fn context_switches() -> u64 {
    CONTEXT_SWITCHES.load(Ordering::Relaxed)
}

/// Засчитать одну новую задачу. Поле `processes` в Linux — это `total_forks`,
#[inline]
pub fn count_process() {
    PROCESSES.fetch_add(1, Ordering::Relaxed);
}

/// Число созданных задач с загрузки (счётчик в стиле Linux `total_forks`).
#[inline]
pub fn processes() -> u64 {
    PROCESSES.load(Ordering::Relaxed)
}

/// Записать время загрузки по стенным часам (Unix-секунды), прочитанное с RTC
pub fn set_boot_unix(secs: u64) {
    BOOT_UNIX.store(secs, Ordering::Relaxed);
}

/// Время загрузки по стенным часам в Unix-секундах или `0`, если у RTC не было
#[inline]
pub fn boot_unix() -> u64 {
    BOOT_UNIX.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_order() {
        assert_eq!(classify_tick(0x1b, false, false), TickClass::User);
        assert_eq!(classify_tick(0x1b, true, true), TickClass::User);
        assert_eq!(classify_tick(0x08, true, false), TickClass::Idle);
        assert_eq!(classify_tick(0x08, false, true), TickClass::Idle);
        assert_eq!(classify_tick(0x08, false, false), TickClass::System);
    }
}

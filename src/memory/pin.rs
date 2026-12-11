//! Ядерная обёртка учёта пиннинга кадров (S4).
//!
//! Чистая таблица — `memory/pin_table.rs` (общая с host-тестами). Здесь она под
//! `Spinlock` и связана с PMM: `capture_user` пиннит кадры клиента, `free_frame`
//! откладывает освобождение до последнего `unpin_frame`.
//!
//! Порядок локов: `COW_REFS` → `PINS` → `PMM`; `PINS` никогда не держится во
//! время захвата `PMM` (unpin отпускает его до `free_frame`).

use crate::memory::pin_table::PinTable;
use crate::sync::spinlock::Spinlock;

static PINS: Spinlock<PinTable> = Spinlock::new(PinTable::new());

/// Взять пинн на `frame`.
pub fn pin_frame(frame: u64) {
    PINS.lock().acquire(frame);
}

/// Отпустить пинн; при отложенном освобождении вернуть кадр в PMM.
pub fn unpin_frame(frame: u64) {
    let free = PINS.lock().release(frame);
    if free {
        crate::memory::pmm::free_frame(frame);
    }
}

/// `true` — кадр запинен, `free_frame` обязан отложить освобождение.
pub fn defer_free(frame: u64) -> bool {
    PINS.lock().defer_free(frame)
}

/// Запинен ли кадр (диагностика/self-test).
#[allow(dead_code)]
pub fn is_pinned(frame: u64) -> bool {
    PINS.lock().is_pinned(frame)
}

/// Число пиннов (диагностика/self-test).
pub fn pin_refs(frame: u64) -> u32 {
    PINS.lock().refs(frame)
}

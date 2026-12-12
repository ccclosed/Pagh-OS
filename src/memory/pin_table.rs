//! Чистый учёт пиннинга кадров для `memory::pin` (S4).
//!
//! `core` + `alloc`, общий с host-тестами. Ядерная обёртка держит эту таблицу
//! под `Spinlock` и связывает с PMM: `capture_user` берёт пинн, `free_frame`
//! откладывает освобождение, последний `release` разрешает его.
//!
//! Почему не `cow_ref`: приватный лист клиента не участвует в COW-учёте, и одна
//! COW-ссылка при освобождении могла бы вернуть кадр в PMM, пока клиент всё ещё
//! его отображает. Здесь откладывается фактическое освобождение, а владелец не
//! угадывается.

#![allow(dead_code)]

use alloc::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PinState {
    refs: u32,
    free_pending: bool,
}

/// Таблица «кадр → (пинны, ожидает освобождения)».
#[derive(Clone, Debug, Default)]
pub struct PinTable {
    map: BTreeMap<u64, PinState>,
}

impl PinTable {
    /// Пустая таблица; `const` для `static Spinlock<PinTable>`.
    pub const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
        }
    }

    /// Взять пинн; вернуть новое число пиннов.
    pub fn acquire(&mut self, frame: u64) -> u32 {
        let e = self.map.entry(frame).or_default();
        e.refs += 1;
        e.refs
    }

    /// Запросить освобождение; `true` — кадр запинен и освобождение отложено.
    pub fn defer_free(&mut self, frame: u64) -> bool {
        match self.map.get_mut(&frame) {
            Some(e) if e.refs > 0 => {
                e.free_pending = true;
                true
            }
            _ => false,
        }
    }

    /// Отпустить пинн; `true` обязывает вызывающего вернуть кадр в PMM.
    ///
    /// Для незарегистрированного кадра тоже `true` (обычный путь освобождения).
    pub fn release(&mut self, frame: u64) -> bool {
        match self.map.get_mut(&frame) {
            Some(e) if e.refs > 1 => {
                e.refs -= 1;
                false
            }
            Some(e) => {
                let free = e.free_pending;
                self.map.remove(&frame);
                free
            }
            None => true,
        }
    }

    /// Число пиннов (0 — не запинен).
    pub fn refs(&self, frame: u64) -> u32 {
        self.map.get(&frame).map(|e| e.refs).unwrap_or(0)
    }

    pub fn is_pinned(&self, frame: u64) -> bool {
        self.refs(frame) > 0
    }

    /// Число отслеживаемых кадров.
    pub fn tracked(&self) -> usize {
        self.map.len()
    }
}

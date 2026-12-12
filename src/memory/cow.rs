// memory/cow.rs — учёт владения кадрами copy-on-write.
// Модуль намеренно использует только `core` + `alloc` (без paging и локов):
// `host-tests` подключает его через `#[path]`, поэтому инвариант владения ниже
// ## Инвариант

use alloc::collections::BTreeMap;

/// Архитектурный размер страницы — кадры индексируются выровненной базой.
const FRAME_SIZE: u64 = 4096;

/// Карта «COW-разделяемый кадр -> число ссылающихся адресных пространств».
/// листа. Кадры с единственным приватным владельцем НЕ отслеживаются: обычный
pub struct CowRefs {
    map: BTreeMap<u64, u32>,
}

impl CowRefs {
    /// Пустая таблица учёта (const, чтобы инициализировать статический спинлок).
    pub const fn new() -> Self {
        Self {
            map: BTreeMap::new(),
        }
    }

    /// Зарегистрировать одно адресное пространство как шарящего `frame`.
    pub fn acquire(&mut self, frame: u64) -> u32 {
        let e = self.map.entry(frame & !(FRAME_SIZE - 1)).or_insert(0);
        *e += 1;
        *e
    }

    /// Отпустить одного шарящего `frame`.
    /// Возвращает `true`, когда вызывающий ОБЯЗАН вернуть кадр в битмап
    /// свободных: это была последняя ссылка. `false`, пока хотя бы одно
    /// прежним приватным путём. Каждый ядерный вызывающий обязан держать PTE,
    pub fn release(&mut self, frame: u64) -> bool {
        let key = frame & !(FRAME_SIZE - 1);
        match self.map.get_mut(&key) {
            Some(1) => {
                self.map.remove(&key);
                true
            }
            Some(n) => {
                *n -= 1;
                false
            }
            None => true,
        }
    }

    /// Текущее число шарящих `frame` (0, когда кадр приватный/неучтённый).
    pub fn refs(&self, frame: u64) -> u32 {
        self.map
            .get(&(frame & !(FRAME_SIZE - 1)))
            .copied()
            .unwrap_or(0)
    }

    /// Число кадров, отслеживаемых сейчас как COW-разделяемые.
    pub fn tracked_frames(&self) -> usize {
        self.map.len()
    }
}

impl Default for CowRefs {
    fn default() -> Self {
        Self::new()
    }
}

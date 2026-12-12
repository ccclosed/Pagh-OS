//! Чистый, host-тестируемый учёт файловых дескрипторов (R2.4, R2.6, R2.14).
#![allow(dead_code)]

use alloc::vec::Vec;

/// Маркерная ошибка для fd, не указывающего ни на какой открытый слот. Ядерная
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BadFd;

/// Ошибка [`FdSlots::try_alloc`]: размещение объекта в наименьшем свободном
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableFull;

/// Жёсткий предел числа слотов в таблице дескрипторов процесса (дефолтный
pub const FD_TABLE_LIMIT: usize = 1024;

/// Вернуть наименьший индекс `>= min`, чей слот свободен.
pub fn lowest_free_index<T>(slots: &[Option<T>], min: usize) -> usize {
    let mut i = min;
    loop {
        match slots.get(i) {
            // Занят: продолжаем сканирование.
            Some(Some(_)) => i += 1,
            // Явно пуст или за концом: индекс свободен.
            Some(None) | None => return i,
        }
    }
}

/// Обобщённая таблица дескрипторов: вектор опциональных слотов с выделением по
#[derive(Clone, Debug, Default)]
pub struct FdSlots<T> {
    slots: Vec<Option<T>>,
}

impl<T> FdSlots<T> {
    /// Пустая таблица без слотов.
    pub fn new() -> Self {
        Self { slots: Vec::new() }
    }

    /// Таблица, заранее заполненная слотами (например, стандартные потоки в 0/1/2).
    pub fn from_slots(slots: Vec<Option<T>>) -> Self {
        Self { slots }
    }

    /// Выделить наименьший свободный индекс `>= min` в пределах
    pub fn alloc(&mut self, min: usize, obj: T) -> Result<u32, TableFull> {
        self.try_alloc(min, FD_TABLE_LIMIT, obj)
    }

    /// [`FdSlots::alloc`] с жёстким пределом индекса: если наименьший свободный
    /// Это вызов, который обязан использовать `fcntl(F_DUPFD)`: `min` — `arg`
    pub fn try_alloc(&mut self, min: usize, limit: usize, obj: T) -> Result<u32, TableFull> {
        let idx = lowest_free_index(&self.slots, min);
        if idx >= limit {
            return Err(TableFull);
        }
        Ok(self.store(idx, obj))
    }

    /// Положить `obj` по `idx`, при необходимости вырастив пустыми слотами. `idx`
    /// должен быть получен из [`lowest_free_index`].
    fn store(&mut self, idx: usize, obj: T) -> u32 {
        if idx < self.slots.len() {
            self.slots[idx] = Some(obj);
        } else {
            // Вырасти пустыми слотами до `idx`, затем положить `obj` по `idx`.
            while self.slots.len() < idx {
                self.slots.push(None);
            }
            self.slots.push(Some(obj));
        }
        idx as u32
    }

    /// Положить `obj` по явному индексу `idx`, вырастив вектор пустыми слотами
    pub fn try_set(&mut self, idx: u32, limit: usize, obj: T) -> Result<Option<T>, TableFull> {
        let idx = idx as usize;
        if idx >= limit {
            return Err(TableFull);
        }
        while self.slots.len() <= idx {
            self.slots.push(None);
        }
        Ok(self.slots[idx].replace(obj))
    }

    /// Позаимствовать объект по `fd` или `None` для слота вне диапазона/пустого
    pub fn get(&self, fd: u32) -> Option<&T> {
        self.slots.get(fd as usize).and_then(|slot| slot.as_ref())
    }

    /// Изменяемо позаимствовать объект по `fd` или `None` для слота вне
    pub fn get_mut(&mut self, fd: u32) -> Option<&mut T> {
        self.slots
            .get_mut(fd as usize)
            .and_then(|slot| slot.as_mut())
    }

    /// Есть ли в таблице хоть один занятый слот, удовлетворяющий `pred`.
    pub fn any(&self, mut pred: impl FnMut(&T) -> bool) -> bool {
        self.slots.iter().flatten().any(|slot| pred(slot))
    }

    /// Освободить слот `fd`. Возвращает [`BadFd`], когда слот вне диапазона или
    pub fn close(&mut self, fd: u32) -> Result<(), BadFd> {
        match self.slots.get_mut(fd as usize) {
            Some(slot) if slot.is_some() => {
                *slot = None;
                Ok(())
            }
            _ => Err(BadFd),
        }
    }

    /// Число отслеживаемых слотов (включая пустые).
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Отслеживает ли таблица вообще хоть один слот.
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

//! Чистый план захвата пользовательского диапазона для `capture_user` (S4).
//!
//! Только `core`, без аллокаций и `unsafe`: модуль общий с host-тестами
//! (`#[path]`), поэтому здесь нет ядерных зависимостей и разыменования
//! пользовательских указателей. Арифметика страниц/head/tail и политика прав
//! листа проверяются на хосте (P72), а не только в QEMU.

#![allow(dead_code)]

/// Размер страницы; ядро сверяет с `memory::layout::PAGE_SIZE`.
pub const PAGE_SIZE: u64 = 4096;

/// Исключающая граница пользовательского диапазона нижней половины.
pub const USER_ADDR_MAX: u64 = 0x0000_8000_0000_0000;

/// Отказ плана/политики; ядро переводит в `Errno`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// Невалидный пользовательский указатель.
    Efault,
    /// Huge page, частичный MMIO и т.п.
    Einval,
    /// Нет прав на запрошенное направление (COW/RO/read-only).
    Eacces,
}

/// План захвата `[start, start + len)` по страницам 4 КиБ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinPlan {
    pub start: u64,
    pub len: u64,
    /// База первой охваченной страницы.
    pub first_page: u64,
    /// Число охваченных страниц (>= 1).
    pub pages: u64,
    /// Смещение `start` внутри первой страницы.
    pub head_off: u64,
    /// Байт диапазона в первой странице.
    pub head_len: u64,
    /// Байт диапазона в последней странице (0 при выровненном конце).
    pub tail_len: u64,
}

impl PinPlan {
    /// Построить план; `Ok(None)` для пустого диапазона.
    ///
    /// `Efault` повторяет контракт `validate::check_user_range`: адрес на
    /// границе user/kernel, переполнение `start + len` или выход за
    /// `USER_ADDR_MAX` отвергаются до обхода страниц.
    pub fn new(start: u64, len: u64) -> Result<Option<Self>, CaptureError> {
        if len == 0 {
            return Ok(None);
        }
        if start >= USER_ADDR_MAX {
            return Err(CaptureError::Efault);
        }
        let end = start.checked_add(len).ok_or(CaptureError::Efault)?;
        if end > USER_ADDR_MAX {
            return Err(CaptureError::Efault);
        }
        let first_page = start & !(PAGE_SIZE - 1);
        let last_page = (end - 1) & !(PAGE_SIZE - 1);
        let pages = (last_page - first_page) / PAGE_SIZE + 1;
        let head_off = start - first_page;
        let head_len = core::cmp::min(len, PAGE_SIZE - head_off);
        // Выровненный конец даёт 0, а не PAGE_SIZE: последняя страница полная.
        let tail_len = if first_page == last_page {
            0
        } else {
            end & (PAGE_SIZE - 1)
        };
        Ok(Some(Self {
            start,
            len,
            first_page,
            pages,
            head_off,
            head_len,
            tail_len,
        }))
    }

    /// Исключающий конец диапазона.
    pub fn end(&self) -> u64 {
        self.start + self.len
    }

    /// База страницы `index` (`0..pages`).
    pub fn page_va(&self, index: u64) -> u64 {
        self.first_page + index * PAGE_SIZE
    }

    /// Смещение запрошенных байт внутри страницы `index`.
    pub fn page_offset(&self, index: u64) -> u64 {
        if index == 0 {
            self.head_off
        } else {
            0
        }
    }

    /// Сколько байт диапазона лежит в странице `index`.
    pub fn bytes_in_page(&self, index: u64) -> u64 {
        if index >= self.pages {
            return 0;
        }
        if self.pages == 1 {
            self.len
        } else if index == 0 {
            self.head_len
        } else if index == self.pages - 1 {
            if self.tail_len == 0 {
                PAGE_SIZE
            } else {
                self.tail_len
            }
        } else {
            PAGE_SIZE
        }
    }

    /// Нужна ли bounce-страница: сервер не должен видеть соседние байты
    /// клиентской страницы.
    pub fn needs_bounce(&self, index: u64) -> bool {
        if index >= self.pages {
            return false;
        }
        if self.pages == 1 {
            return self.head_off != 0 || (self.start + self.len) & (PAGE_SIZE - 1) != 0;
        }
        if index == 0 {
            return self.head_off != 0;
        }
        if index == self.pages - 1 {
            return self.tail_len != 0;
        }
        false
    }

    /// Страница покрыта диапазоном целиком.
    pub fn is_full_page(&self, index: u64) -> bool {
        index < self.pages && !self.needs_bounce(index)
    }
}

/// Сведения о листе клиента из `vmm::page_flags_in`/`leaf_flags_in`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LeafFacts {
    pub present: bool,
    pub user: bool,
    pub writable: bool,
    /// Huge page (2 МиБ/1 ГиБ).
    pub huge: bool,
    /// `COW_BIT`.
    pub cow: bool,
    /// `RO_BIT`.
    pub ro: bool,
    /// `SHARED_BIT`/`VT_RO_BIT`.
    pub shared: bool,
    /// `MMIO_BIT`.
    pub mmio: bool,
}

/// Направление захвата.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureAccess {
    Read,
    Write,
}

/// Права PTE сервера для прямой страницы.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerMap {
    pub writable: bool,
    pub mmio: bool,
}

/// Политика одной страницы.
///
/// Отсутствующий/непользовательский лист — `EFAULT`; huge page и частичный
/// MMIO — `EINVAL`; запись требует приватного записываемого листа
/// (`COW`/`RO`/read-only — `EACCES`). Чтение всегда мапится read-only.
pub fn page_policy(
    facts: LeafFacts,
    access: CaptureAccess,
    partial: bool,
) -> Result<ServerMap, CaptureError> {
    if !facts.present || !facts.user {
        return Err(CaptureError::Efault);
    }
    if facts.huge {
        return Err(CaptureError::Einval);
    }
    if facts.mmio && partial {
        return Err(CaptureError::Einval);
    }
    match access {
        CaptureAccess::Read => Ok(ServerMap {
            writable: false,
            mmio: facts.mmio,
        }),
        CaptureAccess::Write => {
            if !facts.writable || facts.cow || facts.ro {
                return Err(CaptureError::Eacces);
            }
            Ok(ServerMap {
                writable: true,
                mmio: facts.mmio,
            })
        }
    }
}

/// Нужно ли запинить кадр: MMIO не принадлежит PMM.
pub fn pins_frame(facts: LeafFacts) -> bool {
    !facts.mmio
}

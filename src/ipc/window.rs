//! First-fit аллокатор VA для IPC-окна сервера (S4).
//!
//! `core` + `alloc`, общий с host-тестами. Окно выдаёт адреса под временные
//! маппинги клиентских страниц; освобождение обязано сливать соседние дыры,
//! иначе окно фрагментируется, а bump-указатель утекал бы на каждый вызов.

#![allow(dead_code)]

use alloc::vec::Vec;

/// Аллокатор `[base, end)`.
///
/// Свободные интервалы отсортированы и слиты: `e0 < s1` для соседей.
#[derive(Clone, Debug)]
pub struct RangeAllocator {
    base: u64,
    end: u64,
    free: Vec<(u64, u64)>,
}

impl RangeAllocator {
    /// Пустое окно; `None` для пустого/перевёрнутого диапазона.
    pub fn new(base: u64, end: u64) -> Option<Self> {
        if base >= end {
            return None;
        }
        let mut free = Vec::new();
        free.push((base, end));
        Some(Self { base, end, free })
    }

    pub fn base(&self) -> u64 {
        self.base
    }

    pub fn end(&self) -> u64 {
        self.end
    }

    /// Ничего не занято.
    pub fn is_empty(&self) -> bool {
        self.free.len() == 1 && self.free[0] == (self.base, self.end)
    }

    /// Занято байт.
    pub fn used_bytes(&self) -> u64 {
        let free: u64 = self.free.iter().map(|&(s, e)| e - s).sum();
        (self.end - self.base) - free
    }

    /// Выделить `len` байт с выравниванием `align` (степень двойки).
    pub fn alloc(&mut self, len: u64, align: u64) -> Option<u64> {
        if len == 0 || align == 0 || !align.is_power_of_two() {
            return None;
        }
        for i in 0..self.free.len() {
            let (start, end) = self.free[i];
            let aligned = (start + align - 1) & !(align - 1);
            let Some(alloc_end) = aligned.checked_add(len) else {
                continue;
            };
            if alloc_end > end {
                continue;
            }
            self.free.remove(i);
            if start < aligned {
                self.free.insert(i, (start, aligned));
            }
            if alloc_end < end {
                let at = if start < aligned { i + 1 } else { i };
                self.free.insert(at, (alloc_end, end));
            }
            return Some(aligned);
        }
        None
    }

    /// Освободить интервал; `false` для выхода за окно, нулевой длины и
    /// пересечения с уже свободной дырой (двойное освобождение).
    pub fn free(&mut self, start: u64, len: u64) -> bool {
        if len == 0 {
            return false;
        }
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        if start < self.base || end > self.end {
            return false;
        }
        if self.free.iter().any(|&(s, e)| start < e && s < end) {
            return false;
        }
        let pos = self
            .free
            .iter()
            .position(|&(s, _)| s > start)
            .unwrap_or(self.free.len());
        self.free.insert(pos, (start, end));
        let mut i = pos;
        if i + 1 < self.free.len() && self.free[i].1 == self.free[i + 1].0 {
            let right = self.free.remove(i + 1);
            self.free[i].1 = right.1;
        }
        if i > 0 && self.free[i - 1].1 == self.free[i].0 {
            let cur = self.free.remove(i);
            self.free[i - 1].1 = cur.1;
        }
        true
    }
}

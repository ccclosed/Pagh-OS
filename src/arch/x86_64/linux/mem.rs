//! Планирование memory-management syscall'ов и эффективные обработчики.
#![allow(dead_code)]

use super::errno::Errno;
use super::validate::USER_ADDR_MAX;

/// Размер страницы для всего округления и арифметики страниц (x86_64, 4 КиБ).
const PAGE_SIZE: u64 = 4096;

/// Бит защиты `mmap`/`mprotect`: регион можно читать.
pub const PROT_READ: u32 = 1;
/// Бит защиты `mmap`/`mprotect`: регион можно писать.
pub const PROT_WRITE: u32 = 2;
/// Бит защиты `mmap`/`mprotect`: регион можно исполнять.
pub const PROT_EXEC: u32 = 4;

/// Флаг `mmap`: отображение приватное (copy-on-write, не разделяемое).
pub const MAP_PRIVATE: u32 = 0x2;
/// Флаг `mmap`: отображение разделяемое (для memfd — общие физические кадры
pub const MAP_SHARED: u32 = 0x1;
/// Флаг `mmap`: отображение не опирается на файл (заполняется нулями).
pub const MAP_ANONYMOUS: u32 = 0x20;

/// Поддерживаемая семантика `madvise`, без эффектов над PTE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MadviseAction {
    /// Только подсказка; paging/readahead/huge pages могут её не применять.
    Hint,
    /// `MADV_DONTNEED`: последующий доступ к private anonymous памяти видит нули.
    Discard,
}

/// Проверить выравнивание, округление длины и поддерживаемый advice до эффектов.
/// `MADV_FREE` — лишь разрешение отбросить страницы: их можно оставить нетронутыми.
pub fn plan_madvise(addr: u64, len: u64, advice: u64) -> Result<(u64, MadviseAction), Errno> {
    let action = match advice {
        0..=3 | 8 | 14 | 15 => MadviseAction::Hint,
        4 => MadviseAction::Discard,
        _ => return Err(Errno::EINVAL),
    };
    if addr & (PAGE_SIZE - 1) != 0 || addr >= USER_ADDR_MAX {
        return Err(Errno::EINVAL);
    }
    let span = pages_for_len(len)
        .and_then(|n| n.checked_mul(PAGE_SIZE))
        .ok_or(Errno::EINVAL)?;
    let end = addr.checked_add(span).ok_or(Errno::EINVAL)?;
    if end > USER_ADDR_MAX {
        return Err(Errno::EINVAL);
    }
    Ok((end, action))
}

/// Можно ли восстановить весь диапазон нулями через существующий lazy fault path.
/// File-backed/ELF/stack не имеют такого refault-контракта и отвергаются.
/// Шаг по регионам, а не по страницам: огромный ленивый резерв не заставляет
/// чистый preflight обходить миллиарды страниц. SHARED/MMIO проверяет эффектный слой.
pub fn anonymous_discard_covers(vm: &VmRegionSet, start: u64, end: u64) -> bool {
    let mut cursor = start;
    while cursor < end {
        let heap_end = page_up(vm.current_brk);
        let next = if vm.brk_lazy_from <= cursor && cursor < heap_end {
            heap_end
        } else if let Some(r) = vm
            .region_at(cursor)
            .filter(|r| r.anon && r.backing.is_none())
        {
            match r
                .pages
                .checked_mul(PAGE_SIZE)
                .and_then(|n| r.base.checked_add(n))
            {
                Some(next) => next,
                None => return false,
            }
        } else {
            return false;
        };
        cursor = next.min(end);
    }
    true
}

/// Общая память переживает close(fd). Сохранённая ссылка разрешает writeback
/// без повторного открытия пути (он мог быть переименован или заменён).
pub trait MappingFile: Send + Sync + core::fmt::Debug {
    fn sync(&self) -> Result<(), Errno>;
    fn may_write(&self) -> bool;
}

#[derive(Clone, Debug)]
pub struct SharedFile(pub alloc::sync::Arc<dyn MappingFile>);
impl PartialEq for SharedFile {
    fn eq(&self, other: &Self) -> bool {
        alloc::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for SharedFile {}

/// Позиции абсолютные: разрезание VMA сдвигает только смещение для /proc/maps.
#[derive(Clone)]
pub struct ImageSource {
    pub bytes: alloc::sync::Arc<dyn AsRef<[u8]> + Send + Sync>,
    pub vaddr: u64,
    pub offset: usize,
    pub len: usize,
}
impl core::fmt::Debug for ImageSource {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("PT_LOAD")
            .field(&self.vaddr)
            .field(&self.offset)
            .field(&self.len)
            .finish()
    }
}
impl PartialEq for ImageSource {
    fn eq(&self, other: &Self) -> bool {
        alloc::sync::Arc::ptr_eq(&self.bytes, &other.bytes)
            && (self.vaddr, self.offset, self.len) == (other.vaddr, other.offset, other.len)
    }
}
impl Eq for ImageSource {}
impl ImageSource {
    /// Один проход по свежему кадру: префикс, пересечение с файлом, BSS.
    pub fn fill(&self, page: u64, dst: &mut [u8; 4096]) -> Option<()> {
        let data = self
            .bytes
            .as_ref()
            .as_ref()
            .get(self.offset..self.offset.checked_add(self.len)?)?;
        let head = self.vaddr.saturating_sub(page).min(PAGE_SIZE) as usize;
        let start = page.saturating_sub(self.vaddr).min(self.len as u64) as usize;
        let n = (dst.len() - head).min(data.len() - start);
        dst[..head].fill(0);
        dst[head..head + n].copy_from_slice(&data[start..start + n]);
        dst[head + n..].fill(0);
        Some(())
    }
}

/// Идентичность файла и способ получения содержимого страницы.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MmapBacking {
    pub shared: Option<SharedFile>,
    pub image: Option<ImageSource>,
    /// Путь VFS, с которым открывали дескриптор, отображающий регион; тот же
    pub path: alloc::string::String,
    /// `st_ino`, который VFS сообщает для этого пути (`io_sys::node_ino`), чтобы
    pub ino: u64,
    /// Смещение в файле (байты), с которого отображается первая страница
    pub file_offset: u64,
}

/// Ранее отображённый регион в том виде, как его отслеживает per-process
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MmapRegion {
    /// База региона, выровненная на 4 КиБ.
    pub base: u64,
    /// Число страниц 4 КиБ в регионе.
    pub pages: u64,
    /// Несут ли страницы региона бит записи (`PROT_WRITE`).
    pub writable: bool,
    /// Несут ли страницы региона бит no-execute (`!PROT_EXEC`).
    pub nx: bool,
    /// Сырая битовая маска `prot`, с которой создан регион. Страницы `0`
    pub prot: u32,
    /// Анонимный ли регион (нулевой, ленивый — страницы подпираются по первому
    pub anon: bool,
    /// Идентичность файла file-backed региона; `None` для анонимных (и для
    pub backing: Option<MmapBacking>,
}
impl MmapRegion {
    pub fn image(&self) -> Option<&ImageSource> {
        self.backing.as_ref()?.image.as_ref()
    }
}

/// Итог чистого шага планирования `brk` (R3.1–R3.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrkOutcome {
    /// Break не изменился; syscall сообщает это значение в `rax`.
    Unchanged(u64),
    /// Break растёт до `new_brk`; страницы `[map_from, map_to)` нужно отобразить.
    Grow {
        /// Новый program break, он же значение в `rax`.
        new_brk: u64,
        /// Выровненное (вниз) начало диапазона, который нужно подпереть страницами.
        map_from: u64,
        /// Выровненный (вверх) конец диапазона, который нужно подпереть страницами.
        map_to: u64,
    },
    /// Break сжимается до этого значения, оно же сообщается в `rax`.
    Shrink(u64),
}

/// Итог чистого шага планирования `mmap` (R4.1, R4.2, R4.6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MmapPlan {
    /// Запрос неверен; syscall возвращает это отрицательное errno.
    Reject(Errno),
    /// Отобразить `pages` заполненных нулями страниц по `base` с заданными
    Map {
        /// База нового отображения, выровненная на 4 КиБ.
        base: u64,
        /// Число страниц 4 КиБ для отображения (длина округлена вверх).
        pages: u64,
        /// Несут ли страницы бит записи (запрошен `PROT_WRITE`).
        writable: bool,
        /// Несут ли страницы бит no-execute (`PROT_EXEC` не запрошен).
        nx: bool,
    },
}

/// Итог чистого шага планирования `munmap` (R4.3, R4.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MunmapPlan {
    /// Запрос неверен; syscall возвращает это отрицательное errno.
    Reject(Errno),
    /// Снять отображение `pages` страниц начиная с `base`.
    Unmap {
        /// База для снятия отображения, выровненная на 4 КиБ.
        base: u64,
        /// Число страниц 4 КиБ для снятия (длина округлена вверх).
        pages: u64,
    },
}

/// Округлить `addr` вниз до базы содержащей его страницы.
#[inline]
fn page_down(addr: u64) -> u64 {
    addr & !(PAGE_SIZE - 1)
}

/// Округлить `addr` вверх до следующей границы страницы с насыщением на
#[inline]
fn page_up(addr: u64) -> u64 {
    page_down(addr.saturating_add(PAGE_SIZE - 1))
}

/// Вычислить `ceil(len / PAGE_SIZE)` без переполнения.
/// `None` только если `len + (PAGE_SIZE - 1)` переполнит `u64`; вызывающий
#[inline]
fn pages_for_len(len: u64) -> Option<u64> {
    len.checked_add(PAGE_SIZE - 1).map(|n| n / PAGE_SIZE)
}

/// Отобразить маску битов защиты в пару атрибутов страницы `(writable, nx)`
pub fn prot_to_flags(prot: u32) -> (bool, bool) {
    let writable = prot & PROT_WRITE != 0;
    let nx = prot & PROT_EXEC == 0;
    (writable, nx)
}

/// Спланировать переход `brk` от `current` к `requested` при `initial` break
pub fn plan_brk(initial: u64, current: u64, requested: u64) -> BrkOutcome {
    if requested == 0 || requested >= USER_ADDR_MAX || requested < initial {
        return BrkOutcome::Unchanged(current);
    }
    if requested <= current {
        // initial <= requested <= current
        BrkOutcome::Shrink(requested)
    } else {
        // current < requested < USER_ADDR_MAX
        BrkOutcome::Grow {
            new_brk: requested,
            map_from: page_down(current),
            map_to: page_up(requested),
        }
    }
}

/// Первая подходящая дыра. Регионы VmRegionSet упорядочены по базе, поэтому
/// каждый обходим один раз, даже если rustc разместил тысячи соседних mmap.
pub fn plan_mmap_base<'a>(
    regions: impl IntoIterator<Item = &'a MmapRegion>,
    floor: u64,
    pages: u64,
    ceiling: u64,
) -> Option<u64> {
    let span = pages.checked_mul(PAGE_SIZE)?;
    let mut candidate = page_up(floor);
    for r in regions {
        if candidate.checked_add(span)? <= r.base {
            break;
        }
        let end = r.base.checked_add(r.pages.checked_mul(PAGE_SIZE)?)?;
        candidate = candidate.max(page_up(end));
    }
    (candidate.checked_add(span)? <= ceiling).then_some(candidate)
}

/// Выровнен ли `[start, start + pages*4096)` по страницам, лежит ли ниже
pub fn range_is_free<'a>(
    regions: impl IntoIterator<Item = &'a MmapRegion>,
    start: u64,
    pages: u64,
    ceiling: u64,
) -> bool {
    if start & (PAGE_SIZE - 1) != 0 {
        return false;
    }
    let Some(span) = pages.checked_mul(PAGE_SIZE) else {
        return false;
    };
    let Some(end) = start.checked_add(span) else {
        return false;
    };
    if end > ceiling {
        return false;
    }
    regions.into_iter().all(|r| {
        let rend = r.base.saturating_add(r.pages.saturating_mul(PAGE_SIZE));
        !(r.base < end && start < rend)
    })
}

/// Спланировать анонимный `mmap` длины `len` с защитой `prot` и флагами `flags`
///   * число страниц для `len` переполняется.
pub fn plan_mmap(len: u64, prot: u32, flags: u32, fd: i64, hint_base: u64) -> MmapPlan {
    if len == 0 || flags != (MAP_ANONYMOUS | MAP_PRIVATE) || fd != -1 {
        return MmapPlan::Reject(Errno::EINVAL);
    }
    let pages = match pages_for_len(len) {
        Some(p) => p,
        None => return MmapPlan::Reject(Errno::EINVAL),
    };
    let (writable, nx) = prot_to_flags(prot);
    MmapPlan::Map {
        base: hint_base,
        pages,
        writable,
        nx,
    }
}

/// Спланировать `munmap` `[base, base + len)` относительно набора ранее
///   * арифметика числа страниц/диапазона переполняется, или
pub fn plan_munmap<'a>(
    base: u64,
    len: u64,
    regions: impl IntoIterator<Item = &'a MmapRegion> + Clone,
) -> MunmapPlan {
    if base & (PAGE_SIZE - 1) != 0 || len == 0 {
        return MunmapPlan::Reject(Errno::EINVAL);
    }
    let pages = match pages_for_len(len) {
        Some(p) => p,
        None => return MunmapPlan::Reject(Errno::EINVAL),
    };
    // Для произвольного (в том числе неотсортированного) списка пропускаем
    // сразу весь найденный регион. В syscall передаётся только срез пересечений.
    let Some(end) = base.checked_add(pages * PAGE_SIZE) else {
        return MunmapPlan::Reject(Errno::EINVAL);
    };
    let mut page = base;
    while page < end {
        let Some(r) = regions
            .clone()
            .into_iter()
            .find(|r| region_contains_page(r, page))
        else {
            return MunmapPlan::Reject(Errno::EINVAL);
        };
        page = r.base + r.pages * PAGE_SIZE;
    }
    MunmapPlan::Unmap { base, pages }
}

/// Лежит ли страница 4 КиБ по `page` внутри `[base, base + pages*4096)` региона.
#[inline]
fn region_contains_page(region: &MmapRegion, page: u64) -> bool {
    let span = match region.pages.checked_mul(PAGE_SIZE) {
        Some(s) => s,
        None => return false,
    };
    let end = match region.base.checked_add(span) {
        Some(e) => e,
        None => return false,
    };
    page >= region.base && page < end
}

/// Per-`Compat_Process` учёт виртуальной памяти: program break плюс набор
#[derive(Clone, Debug)]
pub struct VmRegionSet {
    pub private_barrier: bool,
    /// Program break на старте процесса (нижняя граница, ниже которой `brk` не
    pub initial_brk: u64,
    /// Текущий program break (верх региона кучи).
    pub current_brk: u64,
    /// Непересекающиеся регионы по возрастанию базы. Добавлять через insert_region;
    /// разрезание при mprotect и munmap сохраняет порядок.
    /// VecDeque сдвигает меньший край: временные стеки в начале адресного
    /// пространства не заставляют копировать все последующие тысячи регионов.
    pub mmaps: alloc::collections::VecDeque<MmapRegion>,
    /// Bump-подсказка для базы следующего анонимного `mmap` в пользовательском
    pub mmap_next_hint: u64,
    /// Фиксированная нижняя отметка для размещения нефиксированного `mmap`:
    pub mmap_floor: u64,
    /// Младшая страница demand-paged кучи `brk`: страницы в
    pub brk_lazy_from: u64,
}

impl VmRegionSet {
    /// Соседние private anonymous области одинаковой защиты эквивалентны
    /// для refault и COW. У файлов, shared и устройств границы сохраняем.
    fn merge_at(&mut self, right: usize) -> bool {
        if right == 0 || right >= self.mmaps.len() {
            return false;
        }
        let a = &self.mmaps[right - 1];
        let b = &self.mmaps[right];
        if a.anon
            && b.anon
            && a.backing.is_none()
            && b.backing.is_none()
            && (a.prot, a.writable, a.nx) == (b.prot, b.writable, b.nx)
            && a.base + a.pages * PAGE_SIZE == b.base
        {
            let pages = b.pages;
            self.mmaps[right - 1].pages += pages;
            self.mmaps.remove(right);
            return true;
        }
        false
    }

    pub fn insert_region(&mut self, region: MmapRegion) {
        let pos = self.mmaps.partition_point(|r| r.base < region.base);
        self.mmaps.insert(pos, region);
        self.merge_at(pos + 1);
        self.merge_at(pos);
    }

    /// Только пересечения с [start, end), включая частично покрытые края.
    pub fn overlaps(&self, start: u64, end: u64) -> impl Iterator<Item = &MmapRegion> + Clone {
        let first = self
            .mmaps
            .partition_point(|r| r.base + r.pages * PAGE_SIZE <= start);
        let last = if end > start {
            self.mmaps.partition_point(|r| r.base < end)
        } else {
            first
        };
        self.mmaps.range(first..last)
    }

    pub fn region_at(&self, page: u64) -> Option<&MmapRegion> {
        let n = self.mmaps.partition_point(|r| r.base <= page);
        self.mmaps
            .get(n.checked_sub(1)?)
            .filter(|r| region_contains_page(r, page))
    }

    /// Разрезаем только один регион на границе операции, сохраняя сдвиг файла.
    /// Возвращаем индекс первого региона справа от границы или на ней.
    fn split_at(&mut self, addr: u64) -> usize {
        let pos = self.mmaps.partition_point(|r| r.base < addr);
        if let Some(left) = pos.checked_sub(1).and_then(|i| self.mmaps.get_mut(i)) {
            if region_contains_page(left, addr) {
                let mut right = left.clone();
                let shift = addr - left.base;
                left.pages = shift / PAGE_SIZE;
                right.base = addr;
                right.pages -= left.pages;
                if let Some(b) = &mut right.backing {
                    b.file_offset = b.file_offset.saturating_add(shift);
                }
                self.mmaps.insert(pos, right);
            }
        }
        pos
    }

    /// Входы выровнены и проверены syscall-слоем. Не клонируем всю карту
    /// вместе со строками путей на каждый MAP_FIXED, munmap или mprotect.
    pub fn edit_regions(&mut self, start: u64, end: u64, protection: Option<u32>) {
        if start >= end {
            return;
        }
        let first = self.split_at(start);
        let last = self.split_at(end);
        if let Some(prot) = protection {
            let (writable, nx) = prot_to_flags(prot);
            for r in self.mmaps.range_mut(first..last) {
                r.prot = prot;
                r.writable = writable;
                r.nx = nx;
            }
            // Справа налево: после удаления индексы слева не меняются.
            for right in (first..=last).rev() {
                self.merge_at(right);
            }
        } else {
            self.mmaps.drain(first..last);
        }
    }

    /// Создать пустой набор регионов для процесса, чей начальный (и текущий)
    pub fn new(initial_brk: u64, mmap_hint_base: u64) -> Self {
        Self {
            private_barrier: false,
            initial_brk,
            current_brk: initial_brk,
            mmaps: alloc::collections::VecDeque::new(),
            mmap_next_hint: mmap_hint_base,
            mmap_floor: mmap_hint_base,
            brk_lazy_from: initial_brk & !(PAGE_SIZE - 1),
        }
    }
}

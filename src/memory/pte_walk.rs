//! Чистая часть обхода таблиц страниц: уровень листа, маска кадра и

/// Запись присутствует (x86_64 PTE/PDE/PDPTE/PML4E бит 0).
pub const PRESENT: u64 = 1 << 0;
/// Запись huge page: в PD означает 2 МиБ, в PDPT — 1 ГиБ; в PML4/PT бит
/// зарезервирован и не должен приниматься за лист.
pub const HUGE_PAGE: u64 = 1 << 7;

const PAGE_4K_SHIFT: u32 = 12;
const PAGE_2M_SHIFT: u32 = 21;
const PAGE_1G_SHIFT: u32 = 30;

/// Уровень, на котором обход завершился листом.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeafLevel {
    /// Обычная страница 4 КиБ (запись PT).
    Page4K,
    /// Огромная страница 2 МиБ (запись PD с `HUGE_PAGE`).
    Page2M,
    /// Огромная страница 1 ГиБ (запись PDPT с `HUGE_PAGE`).
    Page1G,
}

impl LeafLevel {
    /// Сдвиг размера страницы (12/21/30).
    pub const fn shift(self) -> u32 {
        match self {
            LeafLevel::Page4K => PAGE_4K_SHIFT,
            LeafLevel::Page2M => PAGE_2M_SHIFT,
            LeafLevel::Page1G => PAGE_1G_SHIFT,
        }
    }

    /// Размер страницы в байтах.
    pub const fn size(self) -> u64 {
        1u64 << self.shift()
    }

    /// Маска базового адреса страницы (младшие биты смещения сняты).
    pub const fn base_mask(self) -> u64 {
        !(self.size() - 1)
    }
}

/// Классифицировать запись как лист: `depth` = 1 для PDPT, 2 для PD, 3 для PT
/// листом, и вызывающий обязан отвергнуть отображение, а не угадывать размер.
pub const fn leaf_for_entry(depth: u8, huge: bool) -> Option<LeafLevel> {
    match (depth, huge) {
        (3, _) => Some(LeafLevel::Page4K),
        (2, true) => Some(LeafLevel::Page2M),
        (1, true) => Some(LeafLevel::Page1G),
        _ => None,
    }
}

/// Физическая база листа, покрывающего `virt`, на уровне `leaf`.
pub const fn page_base(virt: u64, leaf: LeafLevel) -> u64 {
    virt & leaf.base_mask()
}

/// Смещение `virt` внутри покрывающей его страницы `leaf`.
pub const fn page_offset(virt: u64, leaf: LeafLevel) -> u64 {
    virt & (leaf.size() - 1)
}

/// Пересечь флаги записей вдоль пути сверху вниз.
pub fn effective_flags(path: &[u64]) -> Option<u64> {
    let mut effective = !0u64;
    for &entry in path {
        if entry & PRESENT == 0 {
            return None;
        }
        effective &= entry;
    }
    Some(effective)
}

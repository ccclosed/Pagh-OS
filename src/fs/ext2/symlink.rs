//! Чистые правила раскладки симлинков ext2 и учёта хардлинков.
#![allow(dead_code)]

/// Байт inline-хранилища цели: `i_block` — это `[u32; 15]`.
pub const INLINE_CAPACITY: usize = 60;

/// `u32`-слов в `i_block`.
pub const INLINE_WORDS: usize = 15;

/// Самая длинная цель, которая ещё помещается inline *вместе* с NUL.
pub const FAST_MAX_TARGET: usize = INLINE_CAPACITY - 1;

/// Наибольшая цель **slow**-симлинка: один блок ФС ext2.
/// более длинную ссылку), поэтому больший `i_size` у inode `S_IFLNK` —
pub const SLOW_MAX_TARGET: usize = 4096;

/// Что означает управляемая атакующим пара `(i_blocks, i_size)` для симлинка.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum TargetShape {
    /// Inline-цель из стольких байт (`i_blocks == 0`, `i_size <= 60`).
    Fast(usize),
    /// Цель в одном блоке данных, столько байт (`i_blocks != 0`).
    Slow(usize),
    /// Несогласованная форма: [`FsError::Corrupt`], ничего не аллоцировать.
    Corrupt,
}

/// Классифицирует on-disk цель симлинка строго по полям inode.
/// байты `i_block` это текст, а не карта блоков, — и никогда не должен читаться
pub fn target_shape(i_blocks: u32, i_size: u32) -> TargetShape {
    let size = i_size as usize;
    if is_fast(i_blocks, i_size) {
        TargetShape::Fast(size)
    } else if i_blocks == 0 {
        // Текст в `i_block`, но `i_size` > inline-ёмкости: ни та, ни другая форма.
        TargetShape::Corrupt
    } else if size <= SLOW_MAX_TARGET {
        TargetShape::Slow(size)
    } else {
        TargetShape::Corrupt
    }
}

/// Владеет ли inode симлинка блоком данных?
pub fn owns_data_block(i_blocks: u32) -> bool {
    i_blocks != 0
}

/// Какую on-disk форму обязана использовать цель симлинка.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum SymlinkLayout {
    /// Цель (с NUL) в `i_block`; блока данных нет, `i_blocks == 0`.
    Fast,
    /// Цель в свежевыделенном блоке данных; `i_blocks == BS/512`.
    Slow,
}

/// Почему цель вообще не может стать симлинком.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum SymlinkError {
    /// Цель нулевой длины: не создаётся (пустая висячая ссылка не должна
    Empty,
    /// Цель не помещается в `i_size` (32-битное поле).
    TooBig,
}

/// On-disk-план для одной цели симлинка.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct SymlinkPlan {
    /// Fast- или slow-раскладка.
    pub layout: SymlinkLayout,
    /// Значение для `i_size` (длина цели, без NUL).
    pub size: usize,
    /// 60 inline-байт для [`SymlinkLayout::Fast`] (цель + NUL-добивка).
    pub inline: Option<[u8; INLINE_CAPACITY]>,
}

/// Выбирает раскладку для `target` и готовит inline-образ, если она fast.
pub fn plan(target: &[u8]) -> Result<SymlinkPlan, SymlinkError> {
    let len = target.len();
    if len == 0 {
        return Err(SymlinkError::Empty);
    }
    if len > u32::MAX as usize {
        return Err(SymlinkError::TooBig);
    }
    if len <= FAST_MAX_TARGET {
        let mut inline = [0u8; INLINE_CAPACITY];
        inline[..len].copy_from_slice(target);
        Ok(SymlinkPlan {
            layout: SymlinkLayout::Fast,
            size: len,
            inline: Some(inline),
        })
    } else {
        Ok(SymlinkPlan {
            layout: SymlinkLayout::Slow,
            size: len,
            inline: None,
        })
    }
}

/// True, когда inode на диске — *fast*-симлинк.
pub fn is_fast(i_blocks: u32, i_size: u32) -> bool {
    i_blocks == 0 && i_size as usize <= INLINE_CAPACITY
}

/// Первые `i_size` байт inline-образа — цель ровно в том виде, как хранится.
pub fn fast_target(inline: &[u8; INLINE_CAPACITY], i_size: u32) -> Option<&[u8]> {
    let n = i_size as usize;
    if n > INLINE_CAPACITY {
        return None;
    }
    Some(&inline[..n])
}

/// Переинтерпретирует 60 inline-байт как 15 little-endian `u32`-слов `i_block`.
pub fn inline_words(inline: &[u8; INLINE_CAPACITY]) -> [u32; INLINE_WORDS] {
    let mut words = [0u32; INLINE_WORDS];
    for (i, w) in words.iter_mut().enumerate() {
        let mut b = [0u8; 4];
        b.copy_from_slice(&inline[i * 4..i * 4 + 4]);
        *w = u32::from_le_bytes(b);
    }
    words
}

/// Обратное к [`inline_words`]: сырые 60 байт `i_block` inode.
pub fn inline_bytes(words: &[u32; INLINE_WORDS]) -> [u8; INLINE_CAPACITY] {
    let mut inline = [0u8; INLINE_CAPACITY];
    for (i, w) in words.iter().enumerate() {
        inline[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
    inline
}

/// Что `unlink` обязан сделать с дочерним inode после удаления его записи
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum UnlinkAction {
    /// На inode ещё указывают другие имена: только уменьшить `i_links_count`.
    DropLink,
    /// Последнее имя: освободить data/indirect-блоки и inode.
    FreeInode,
}

/// Выбирает действие `unlink` для **не-каталога** с `links_count` ссылками.
/// Каталоги сюда не попадают: `i_links_count` каталога считает ссылки `.`/`..`,
pub fn unlink_action(links_count: u16) -> Option<UnlinkAction> {
    match links_count {
        0 => None,
        1 => Some(UnlinkAction::FreeInode),
        _ => Some(UnlinkAction::DropLink),
    }
}

/// `i_links_count` после добавления одного хардлинка, либо `None`, если это
/// переполнит 16-битное поле или inode уже свободен.
pub fn link_bump(links_count: u16) -> Option<u16> {
    if links_count == 0 {
        None
    } else {
        links_count.checked_add(1)
    }
}

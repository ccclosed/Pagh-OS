//! Геометрия текстовой сетки консоли: сколько клеток `8×18` помещается на экране.
//! ## Почему геометрия выводится из экрана

/// Ширина клетки консольного шрифта (Fira Code, офлайн-растр `tools/gen_font.py`).
pub const CHAR_WIDTH: usize = 8;
/// Высота глиф-клетки в пикселях.
pub const CHAR_HEIGHT: usize = 18;
/// Высота нижней строки статуса: ровно одна клетка.
pub const STATUS_BAR_HEIGHT: usize = CHAR_HEIGHT;

/// Верхняя граница сетки — та же, что у ABI `/dev/vtconsole0`
/// (`vt_abi::MAX_COLS`/`MAX_ROWS`): поверхность обязана уметь опубликовать любую
pub const MAX_COLS: usize = 1000;
/// См. [`MAX_COLS`].
pub const MAX_ROWS: usize = 1000;

/// Сколько колонок и строк реально помещается на экране `width`×`height`.
pub fn console_grid(width: usize, height: usize) -> (usize, usize) {
    let cols = (width / CHAR_WIDTH).clamp(1, MAX_COLS);
    let rows = (height.saturating_sub(STATUS_BAR_HEIGHT) / CHAR_HEIGHT).clamp(1, MAX_ROWS);
    (cols, rows)
}

/// Клетка консоли под пикселем `(x, y)`, зажатая в сетку `cols`×`rows`.
pub fn cell_at(x: usize, y: usize, cols: usize, rows: usize) -> (usize, usize) {
    let col = (x / CHAR_WIDTH).min(cols.saturating_sub(1));
    let row = (y / CHAR_HEIGHT).min(rows.saturating_sub(1));
    (col, row)
}

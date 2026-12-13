//! Мигающая каретка ввода.
use crate::drivers::framebuffer;
use crate::shell::editor::LineEditor;

/// Цвет каретки: cyan (`0x00FFFF`), намеренно отличный от зелёного промпта
pub const CARET_COLOR: u32 = 0x00FFFF;

/// Каретка включена первую половину периода и выключена вторую, так что
const BLINK_PERIOD_MS: u64 = 600;

/// Высота полосы каретки в пикселях из 16-пиксельной клетки. Короче глифов,
const CARET_BAR_H: usize = 12;

/// Первая и последняя клетки одной строки консоли, в абсолютных координатах
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CellRangeCells {
    pub first: Cell,
    pub last: Cell,
}

/// Клетка сетки `(col, row)` текстовой консоли.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cell {
    pub col: usize,
    pub row: usize,
}

/// Где каретка сейчас и нарисована ли она.
pub struct Caret {
    cell: Option<Cell>,
    drawn: bool,
}

impl Caret {
    pub const fn new() -> Self {
        Caret {
            cell: None,
            drawn: false,
        }
    }

    /// Клетка для каретки `editor` по клетке курсора консоли **после**
    pub fn cell_for(
        console_cell: (usize, usize),
        editor: &LineEditor,
        cols: usize,
    ) -> Option<Cell> {
        if cols == 0 {
            return None;
        }
        let trailing = editor
            .buffer()
            .chars()
            .count()
            .saturating_sub(editor.cursor());
        let (col, row) = console_cell;
        let end = row * cols + col;
        let start = end.checked_sub(trailing)?;
        Some(Cell {
            col: start % cols,
            row: start / cols,
        })
    }

    /// Переместить каретку в `cell`, рисуя или стирая по необходимости, и
    pub fn place(&mut self, cell: Cell, on: bool) -> bool {
        if self.cell != Some(cell) {
            self.erase();
            self.cell = Some(cell);
        }
        self.set_visible(on);
        self.drawn
    }

    /// Фаза мигания для текущего тика: включена первую половину каждого периода.
    pub fn blink_on(ticks: u64) -> bool {
        (ticks % BLINK_PERIOD_MS) < BLINK_PERIOD_MS / 2
    }

    /// Нарисовать или стереть каретку в текущей клетке. Идемпотентно: повтор
    pub fn set_visible(&mut self, on: bool) {
        if self.drawn == on {
            return;
        }
        let Some(cell) = self.cell else {
            return;
        };
        framebuffer::console().paint_caret(cell.col, cell.row, on, CARET_COLOR, CARET_BAR_H);
        self.drawn = on;
    }

    /// Стереть каретку, если есть, и забыть, где она была.
    pub fn erase(&mut self) {
        if let Some(cell) = self.cell {
            if self.drawn {
                framebuffer::console().paint_caret(
                    cell.col,
                    cell.row,
                    false,
                    CARET_COLOR,
                    CARET_BAR_H,
                );
            }
        }
        self.drawn = false;
    }

    /// Забыть каретку, не трогая пиксели, — когда экран очистили или прокрутили
    pub fn reset(&mut self) {
        self.cell = None;
        self.drawn = false;
    }
}

impl Default for Caret {
    fn default() -> Self {
        Self::new()
    }
}

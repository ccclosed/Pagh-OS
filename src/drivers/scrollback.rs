// drivers/scrollback.rs — ring скроллбека консоли и модель прокручиваемого вида
// Чистый намеренно: ни пикселя, ни лока, ни устройства. Framebuffer владеет одним
// Пока пользователь прокручен назад, новый вывод консоли не должен двигать то,

use alloc::collections::VecDeque;
use alloc::vec;
use alloc::vec::Vec;

/// Одна строка консоли: символы и foreground-цвет, которым был нарисован каждый.
/// перерисовка темы) должен уметь вернуть цветной текст.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub chars: Vec<u32>,
    pub fg: Vec<u32>,
    pub widths: Vec<u8>,
    pub flags: Vec<u8>,
}

impl Row {
    /// A row of `width` spaces drawn in `fg` — what a freshly cleared console row is.
    pub fn blank(width: usize, fg: u32) -> Self {
        Self {
            chars: vec![b' ' as u32; width],
            fg: vec![fg; width],
            widths: vec![1; width],
            flags: vec![0; width],
        }
    }

    /// Copy one console row into an owned history row.
    pub fn from_cells<T: Copy + Into<u32>>(chars: &[T], fg: &[u32]) -> Self {
        Self {
            chars: chars.iter().copied().map(Into::into).collect(),
            fg: fg.to_vec(),
            widths: vec![1; chars.len()],
            flags: vec![0; chars.len()],
        }
    }

    pub fn from_cells_with_geometry(
        chars: &[u32],
        fg: &[u32],
        widths: &[u8],
        flags: &[u8],
    ) -> Self {
        Self {
            chars: chars.to_vec(),
            fg: fg.to_vec(),
            widths: widths.to_vec(),
            flags: flags.to_vec(),
        }
    }

    /// Number of cells in the row (the console width it was captured at).
    pub fn width(&self) -> usize {
        self.chars.len()
    }
}

/// Bounded scrollback ring plus the scroll view offset.
pub struct Scrollback {
    /// Console width every retained row was captured at.
    width: usize,
    rows: VecDeque<Row>,
    capacity: usize,
    view: usize,
}

impl Scrollback {
    /// Create an empty ring of `width`-cell rows that holds at most `capacity` rows.
    pub fn new(width: usize, capacity: usize) -> Self {
        Self {
            width: width.max(1),
            rows: VecDeque::new(),
            capacity: capacity.max(1),
            view: 0,
        }
    }

    /// Console width the retained rows are captured at.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Number of history rows currently retained.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether no rows have scrolled off yet.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// How many history rows are shown above the live grid (`0` = live view).
    pub fn view(&self) -> usize {
        self.view
    }

    /// Forget the history and return to the live view.
    pub fn clear(&mut self) -> bool {
        let changed = !self.rows.is_empty() || self.view != 0;
        self.rows.clear();
        self.view = 0;
        changed
    }

    /// Append a row that has just left the top of the screen.
    pub fn push(&mut self, row: Row) {
        if self.rows.len() == self.capacity {
            self.rows.pop_front();
        }
        self.rows.push_back(row);
        if self.view > 0 {
            self.view = (self.view + 1).min(self.rows.len());
        }
    }

    /// Scroll the view by `delta` rows: positive shows older text, negative
    pub fn scroll(&mut self, delta: i32) -> bool {
        let before = self.view;
        let target = self.view as i64 + delta as i64;
        let max = self.rows.len() as i64;
        self.view = target.clamp(0, max) as usize;
        self.view != before
    }

    /// Jump back to the live view. Returns whether the view moved.
    pub fn reset(&mut self) -> bool {
        let changed = self.view != 0;
        self.view = 0;
        changed
    }

    /// The history row shown at screen row `screen_row`, when the view is scrolled.
    pub fn view_row(&self, screen_row: usize) -> Option<&Row> {
        if screen_row >= self.view || self.view == 0 {
            return None;
        }
        let first = self.rows.len().checked_sub(self.view)?;
        self.rows.get(first + screen_row)
    }

    /// The text of the top row of the current view (history when scrolled, or the
    pub fn view_top_text(&self) -> Option<alloc::string::String> {
        let row = if self.view == 0 {
            return None;
        } else {
            self.view_row(0)?
        };
        let end = row
            .chars
            .iter()
            .rposition(|&c| c != b' ' as u32)
            .map(|i| i + 1)
            .unwrap_or(0);
        let mut out = alloc::string::String::with_capacity(end);
        for (index, &c) in row.chars[..end].iter().enumerate() {
            if row.flags.get(index).copied().unwrap_or(0) & super::vt_abi::CELL_FLAG_WIDE_CONT == 0
            {
                out.push(char::from_u32(c).unwrap_or('\u{FFFD}'));
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::{Row, Scrollback};
    use alloc::vec;

    fn row(marker: u8) -> Row {
        let mut r = Row::blank(4, 0xFFFFFF);
        r.chars[0] = marker as u32;
        r
    }

    #[test]
    fn starts_empty_and_live() {
        let sb = Scrollback::new(4, 8);
        assert_eq!((sb.len(), sb.view()), (0, 0));
        assert!(sb.is_empty());
        assert!(sb.view_row(0).is_none());
        assert!(sb.view_top_text().is_none());
    }

    #[test]
    fn width_is_carried_with_the_ring() {
        // The console grid is derived from the framebuffer resolution, so the
        // ring must hold rows of whatever width the screen produced.
        let mut sb = Scrollback::new(320, 8);
        assert_eq!(sb.width(), 320);
        let mut wide = Row::blank(320, 0x102030);
        wide.chars[319] = b'x' as u32;
        sb.push(wide);
        sb.scroll(1);
        let row = sb.view_row(0).expect("history row");
        assert_eq!(row.width(), 320);
        assert_eq!(row.chars[319], b'x' as u32);
    }

    #[test]
    fn push_keeps_live_view_at_the_bottom() {
        let mut sb = Scrollback::new(4, 8);
        sb.push(row(b'a'));
        sb.push(row(b'b'));
        assert_eq!((sb.len(), sb.view()), (2, 0));
        // The live view is not part of the history mapping.
        assert!(sb.view_row(0).is_none());
    }

    #[test]
    fn scroll_clamps_to_retained_rows() {
        let mut sb = Scrollback::new(4, 8);
        for c in b"abc" {
            sb.push(row(*c));
        }
        assert!(sb.scroll(1));
        assert_eq!(sb.view(), 1);
        assert!(sb.scroll(100));
        assert_eq!(sb.view(), 3);
        assert!(!sb.scroll(100));
        assert!(sb.scroll(-2));
        assert_eq!(sb.view(), 1);
        assert!(sb.scroll(-100));
        assert_eq!(sb.view(), 0);
        assert!(!sb.scroll(0));
    }

    #[test]
    fn view_maps_history_rows_in_order() {
        let mut sb = Scrollback::new(4, 8);
        for c in b"abcd" {
            sb.push(row(*c));
        }
        sb.scroll(2);
        // Two newest history rows sit above the live grid: c then d.
        assert_eq!(sb.view_row(0).unwrap().chars[0], b'c' as u32);
        assert_eq!(sb.view_row(1).unwrap().chars[0], b'd' as u32);
        assert!(sb.view_row(2).is_none());
        assert_eq!(sb.view_top_text().as_deref(), Some("c"));
    }

    #[test]
    fn capacity_drops_the_oldest_row() {
        let mut sb = Scrollback::new(4, 2);
        sb.push(row(b'a'));
        sb.push(row(b'b'));
        sb.push(row(b'c'));
        assert_eq!(sb.len(), 2);
        sb.scroll(2);
        assert_eq!(sb.view_row(0).unwrap().chars[0], b'b' as u32);
        assert_eq!(sb.view_row(1).unwrap().chars[0], b'c' as u32);
    }

    #[test]
    fn push_anchors_a_scrolled_view_to_the_same_rows() {
        let mut sb = Scrollback::new(4, 8);
        for c in b"abc" {
            sb.push(row(*c));
        }
        sb.scroll(1); // shows "c"
        assert_eq!(sb.view_top_text().as_deref(), Some("c"));
        sb.push(row(b'd')); // new output arrives while reading
        assert_eq!(sb.view(), 2);
        assert_eq!(sb.view_top_text().as_deref(), Some("c"));
        // Returning to the bottom then reading again starts from the live view.
        sb.reset();
        assert_eq!(sb.view(), 0);
    }

    #[test]
    fn clear_forgets_history_and_view() {
        let mut sb = Scrollback::new(4, 8);
        sb.push(row(b'a'));
        sb.scroll(1);
        assert!(sb.clear());
        assert_eq!((sb.len(), sb.view()), (0, 0));
        assert!(!sb.clear());
    }

    #[test]
    fn blank_rows_are_spaces() {
        let r = Row::blank(4, 0x123456);
        assert_eq!(r.chars, vec![b' ' as u32; 4]);
        assert_eq!(r.fg, vec![0x123456; 4]);
        assert_eq!(r.width(), 4);
    }

    #[test]
    fn from_cells_copies_exactly_one_row() {
        let r = Row::from_cells(b"abc ", &[1, 2, 3, 4]);
        assert_eq!(r.chars, vec![97, 98, 99, 32]);
        assert_eq!(r.fg, vec![1, 2, 3, 4]);
    }
}

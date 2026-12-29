//! Эмулятор терминала ANSI/VT-100, рендеримый во framebuffer.
#![allow(dead_code)]
// Геометрия глиф-клетки и полоса status bar принадлежат framebuffer/шрифту:
// VT раскладывается по клеткам, так что не должен заново объявлять размер, в котором рисуется.
use crate::drivers::framebuffer::{CHAR_HEIGHT, CHAR_WIDTH, STATUS_BAR_HEIGHT};
use crate::drivers::vt_utf8::{Decoder as Utf8Decoder, Outcome as Utf8Outcome};
use crate::sync::spinlock::Spinlock;
use alloc::vec::Vec;

const DEFAULT_FG: u32 = 0xAAAAAA;
const DEFAULT_BG: u32 = 0x000000;

#[derive(Clone, Copy)]
struct Cell {
    codepoint: u32,
    fg: u32,
    bg: u32,
    width: u8,
    flags: u8,
}
impl Cell {
    /// A blank cell in the given palette. The VT draws its own cells, so
    const fn blank(fg: u32, bg: u32) -> Self {
        Self {
            codepoint: b' ' as u32,
            fg,
            bg,
            width: 1,
            flags: 0,
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Es {
    Normal,
    Esc,
    Csi,
    Osc,
    OscEsc,
    Dcs,
    DcsEsc,
    Chs,
}

struct Vt {
    primary: Option<Screen>,
    cursor_visible: bool,
    cursor_style: u8,
    painted_cursor: Option<(usize, usize, u8)>,
    cols: usize,
    rows: usize,
    /// Palette of a blank/erased cell (the console's colours when the VT was
    default_fg: u32,
    default_bg: u32,
    cells: Vec<Cell>,
    cx: usize,
    cy: usize,
    saved_cx: usize,
    saved_cy: usize,
    fg: u32,
    bg: u32,
    scroll_top: usize,
    scroll_bot: usize,
    state: Es,
    params: [u32; 16],
    np: usize,
    inter: u8,
    inter2: u8,
    osc_buf: Vec<u8>,
    /// At most one incomplete scalar, retained across write() boundaries.
    utf8: Utf8Decoder,
}

/// Снимок основного экрана на время DECSET 1049. CSI s/u внутри приложения
/// работает со своей парой сохранённых координат.
struct Screen {
    cells: Vec<Cell>,
    cursor: (usize, usize),
    saved: (usize, usize),
    colors: (u32, u32),
    scroll: (usize, usize),
}

fn ansi256(n: u32) -> u32 {
    match n {
        0 => 0x000000,
        1 => 0xAA0000,
        2 => 0x00AA00,
        3 => 0xAA5500,
        4 => 0x0000AA,
        5 => 0xAA00AA,
        6 => 0x00AAAA,
        7 => 0xAAAAAA,
        8 => 0x555555,
        9 => 0xFF5555,
        10 => 0x55FF55,
        11 => 0xFFFF55,
        12 => 0x5555FF,
        13 => 0xFF55FF,
        14 => 0x55FFFF,
        15 => 0xFFFFFF,
        16..=231 => {
            let v = n - 16;
            let b = (v % 6) * 51;
            let g = ((v / 6) % 6) * 51;
            let r = (v / 36) * 51;
            (r << 16) | (g << 8) | b
        }
        232..=255 => {
            let v = (n - 232) * 10 + 8;
            (v << 16) | (v << 8) | v
        }
        _ => DEFAULT_FG,
    }
}

impl Vt {
    fn new(cols: usize, rows: usize, default_fg: u32, default_bg: u32) -> Self {
        Self {
            primary: None,
            cursor_visible: true,
            cursor_style: 0,
            painted_cursor: None,
            cols,
            rows,
            default_fg,
            default_bg,
            cells: alloc::vec![Cell::blank(default_fg, default_bg); cols*rows],
            cx: 0,
            cy: 0,
            saved_cx: 0,
            saved_cy: 0,
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            scroll_top: 0,
            scroll_bot: rows.saturating_sub(1),
            state: Es::Normal,
            params: [0u32; 16],
            np: 0,
            inter: 0,
            inter2: 0,
            osc_buf: Vec::new(),
            utf8: Utf8Decoder::new(),
        }
    }
    fn idx(&self, x: usize, y: usize) -> usize {
        y * self.cols + x
    }
    /// A blank cell in this VT's palette (see [`Vt::default_fg`]).
    const fn blank(&self) -> Cell {
        Cell::blank(self.default_fg, self.default_bg)
    }
    fn get(&self, x: usize, y: usize) -> Cell {
        self.cells[self.idx(x, y)]
    }
    fn put(&mut self, x: usize, y: usize, c: Cell) {
        self.clear_pair_at(x, y);
        self.put_raw(x, y, c);
    }

    fn put_raw(&mut self, x: usize, y: usize, c: Cell) {
        let i = self.idx(x, y);
        self.cells[i] = c;
        // `draw_cell`, а не `draw_glyph_px`: VT-клетка обязана попасть в модель
        // консоли (символ/цвет/фон). Иначе выделение мышью перерисовывало эту
        // клетку из модели, где стоял пробел, и затирало ANSI-арт.
        crate::drivers::framebuffer::with(|fb| {
            fb.draw_codepoint_cell(x, y, c.codepoint, c.fg, c.bg, c.width, c.flags);
        });
        crate::drivers::vtsurface::publish_vt_cell(x, y, c.codepoint, c.fg, c.bg, c.width, c.flags);
    }

    /// Replacing either half of a wide cell clears its partner first.
    fn clear_pair_at(&mut self, x: usize, y: usize) {
        let cell = self.get(x, y);
        let blank = self.blank();
        if cell.flags & crate::drivers::vt_abi::CELL_FLAG_WIDE_CONT != 0 {
            if x > 0 {
                self.put_raw(x - 1, y, blank);
            }
            self.put_raw(x, y, blank);
        } else if cell.width == 2 {
            self.put_raw(x, y, blank);
            if x + 1 < self.cols {
                self.put_raw(x + 1, y, blank);
            }
        } else {
            self.put_raw(x, y, blank);
        }
    }

    /// Опубликовать позицию курсора/scroll region в `/dev/vtconsole0`.
    fn publish_cursor(&self) {
        crate::drivers::vtsurface::publish_vt_cursor(
            self.cx.min(self.cols - 1) as u16,
            self.cy as u16,
            self.cursor_visible,
            self.cursor_style,
            self.scroll_top as u16,
            self.scroll_bot as u16,
        );
    }

    /// Полная публикация после scroll/erase: меняется не одна клетка, а вся
    fn publish_full(&self) {
        let mut cells = alloc::vec::Vec::with_capacity(self.cols * self.rows);
        for row in 0..self.rows {
            for col in 0..self.cols {
                let c = self.get(col, row);
                cells.push((c.codepoint, c.fg, c.bg, c.width, c.flags));
            }
        }
        crate::drivers::vtsurface::publish_vt_full(
            &cells,
            self.cols as u16,
            self.rows as u16,
            self.cx.min(self.cols - 1) as u16,
            self.cy as u16,
            self.cursor_visible,
            self.cursor_style,
            self.scroll_top as u16,
            self.scroll_bot as u16,
        );
    }

    fn publish_full_screen(&self) {
        let mut cells = alloc::vec::Vec::with_capacity(self.cells.len());
        cells.extend(
            self.cells
                .iter()
                .map(|c| (c.codepoint, c.fg, c.bg, c.width, c.flags)),
        );
        crate::drivers::vtsurface::publish_vt_full(
            &cells,
            self.cols as u16,
            self.rows as u16,
            self.cx.min(self.cols - 1) as u16,
            self.cy as u16,
            self.cursor_visible,
            self.cursor_style,
            self.scroll_top as u16,
            self.scroll_bot as u16,
        );
    }
    fn paint_all(&self) {
        for row in 0..self.rows {
            for col in 0..self.cols {
                let c = self.get(col, row);
                crate::drivers::framebuffer::with(|fb| {
                    fb.draw_codepoint_cell(col, row, c.codepoint, c.fg, c.bg, c.width, c.flags);
                });
            }
        }
    }
    fn p(&self, i: usize, def: u32) -> u32 {
        if i < self.np && self.params[i] != 0 {
            self.params[i]
        } else {
            def
        }
    }
    fn scroll_up(&mut self, n: usize) {
        let (top, bot) = (self.scroll_top, self.scroll_bot);
        if top >= bot {
            return;
        }
        let n = n.min(bot - top + 1);
        for row in top..=bot.saturating_sub(n) {
            for col in 0..self.cols {
                let c = self.get(col, row + n);
                let i = self.idx(col, row);
                self.cells[i] = c;
            }
        }
        for row in (bot + 1).saturating_sub(n)..=bot {
            for col in 0..self.cols {
                let i = self.idx(col, row);
                self.cells[i] = self.blank();
            }
        }
        self.paint_all();
        self.publish_full();
    }
    fn scroll_dn(&mut self, n: usize) {
        let (top, bot) = (self.scroll_top, self.scroll_bot);
        if top >= bot {
            return;
        }
        let n = n.min(bot - top + 1);
        for row in (top + n..=bot).rev() {
            for col in 0..self.cols {
                let c = self.get(col, row - n);
                let i = self.idx(col, row);
                self.cells[i] = c;
            }
        }
        for row in top..top + n {
            for col in 0..self.cols {
                let i = self.idx(col, row);
                self.cells[i] = self.blank();
            }
        }
        self.paint_all();
        self.publish_full();
    }
    fn erase_disp(&mut self, m: u32) {
        let (s, e) = match m {
            0 => (self.cy * self.cols + self.cx, self.rows * self.cols),
            1 => (0, self.cy * self.cols + (self.cx + 1).min(self.cols)),
            _ => (0, self.rows * self.cols),
        };
        for i in s..e.min(self.cells.len()) {
            self.cells[i] = self.blank();
        }
        self.normalize_all_rows();
        self.paint_all();
        self.publish_full();
    }
    fn erase_line(&mut self, m: u32) {
        let (s, e) = match m {
            0 => (self.cx, self.cols),
            1 => (0, (self.cx + 1).min(self.cols)),
            _ => (0, self.cols),
        };
        for col in s..e {
            self.put(col, self.cy, self.blank());
        }
    }
    fn newline(&mut self) {
        if self.cy >= self.scroll_bot {
            self.scroll_up(1);
        } else {
            self.cy += 1;
        }
    }
    /// Write one scalar using the shared terminal's deterministic width table.
    fn put_char(&mut self, codepoint: u32) {
        let scalar_width = crate::drivers::unicode::width(codepoint);
        if scalar_width == 0 {
            return;
        }
        let width = if scalar_width == 2 && self.cols > 1 {
            2
        } else {
            1
        };
        if self.cx >= self.cols || (width == 2 && self.cx + 1 >= self.cols) {
            self.cx = 0;
            self.newline();
        }

        self.clear_pair_at(self.cx, self.cy);
        if width == 2 {
            self.clear_pair_at(self.cx + 1, self.cy);
        }
        let lead = Cell {
            codepoint,
            fg: self.fg,
            bg: self.bg,
            width: width as u8,
            flags: 0,
        };
        self.put_raw(self.cx, self.cy, lead);
        if width == 2 {
            self.put_raw(
                self.cx + 1,
                self.cy,
                Cell {
                    codepoint: b' ' as u32,
                    fg: self.fg,
                    bg: self.bg,
                    width: 1,
                    flags: crate::drivers::vt_abi::CELL_FLAG_WIDE_CONT,
                },
            );
        }
        self.cx += width;
    }

    /// Remove orphaned halves after a bulk edit. Skip intact pairs together.
    fn normalize_row(&mut self, row: usize) {
        use crate::drivers::vt_abi::CELL_FLAG_WIDE_CONT;

        let blank = self.blank();
        let start = self.idx(0, row);
        let cells = &mut self.cells[start..start + self.cols];
        let mut col = 0;
        while col < cells.len() {
            if cells[col].width == 2
                && cells
                    .get(col + 1)
                    .is_some_and(|next| next.flags & CELL_FLAG_WIDE_CONT != 0)
            {
                col += 2;
                continue;
            }
            if cells[col].width == 2 || cells[col].flags & CELL_FLAG_WIDE_CONT != 0 {
                cells[col] = blank;
            }
            col += 1;
        }
    }

    fn normalize_all_rows(&mut self) {
        for row in 0..self.rows {
            self.normalize_row(row);
        }
    }
    fn sgr(&mut self) {
        let mut i = 0;
        while i < self.np.max(1) {
            match self.params.get(i).copied().unwrap_or(0) {
                0 => {
                    self.fg = DEFAULT_FG;
                    self.bg = DEFAULT_BG;
                }
                1 => {} // bold - ignored (no bold font)
                30..=37 => {
                    self.fg = ansi256(self.params[i] - 30);
                }
                38 => match self.params.get(i + 1).copied() {
                    Some(5) if i + 2 < self.np => {
                        self.fg = ansi256(self.params[i + 2]);
                        i += 2;
                    }
                    Some(2) if i + 4 < self.np => {
                        let (r, g, b) =
                            (self.params[i + 2], self.params[i + 3], self.params[i + 4]);
                        self.fg = (r << 16) | (g << 8) | b;
                        i += 4;
                    }
                    _ => {}
                },
                39 => {
                    self.fg = DEFAULT_FG;
                }
                40..=47 => {
                    self.bg = ansi256(self.params[i] - 40);
                }
                48 => match self.params.get(i + 1).copied() {
                    Some(5) if i + 2 < self.np => {
                        self.bg = ansi256(self.params[i + 2]);
                        i += 2;
                    }
                    Some(2) if i + 4 < self.np => {
                        let (r, g, b) =
                            (self.params[i + 2], self.params[i + 3], self.params[i + 4]);
                        self.bg = (r << 16) | (g << 8) | b;
                        i += 4;
                    }
                    _ => {}
                },
                49 => {
                    self.bg = DEFAULT_BG;
                }
                90..=97 => {
                    self.fg = ansi256(self.params[i] - 90 + 8);
                }
                100..=107 => {
                    self.bg = ansi256(self.params[i] - 100 + 8);
                }
                _ => {}
            }
            i += 1;
        }
    }
    fn csi(&mut self, f: u8) {
        match f {
            b'A' => {
                let n = self.p(0, 1) as usize;
                self.cy = self.cy.saturating_sub(n);
            }
            b'B' => {
                let n = self.p(0, 1) as usize;
                self.cy = (self.cy + n).min(self.rows - 1);
            }
            b'C' => {
                let n = self.p(0, 1) as usize;
                self.cx = (self.cx + n).min(self.cols - 1);
            }
            b'D' => {
                let n = self.p(0, 1) as usize;
                self.cx = self.cx.saturating_sub(n);
            }
            b'E' => {
                let n = self.p(0, 1) as usize;
                self.cy = (self.cy + n).min(self.rows - 1);
                self.cx = 0;
            }
            b'F' => {
                let n = self.p(0, 1) as usize;
                self.cy = self.cy.saturating_sub(n);
                self.cx = 0;
            }
            b'G' => {
                self.cx = (self.p(0, 1) as usize).saturating_sub(1).min(self.cols - 1);
            }
            b'H' | b'f' => {
                let r = (self.p(0, 1) as usize).saturating_sub(1).min(self.rows - 1);
                let c = (self.p(1, 1) as usize).saturating_sub(1).min(self.cols - 1);
                self.cy = r;
                self.cx = c;
            }
            b'J' => {
                self.erase_disp(self.p(0, 0));
            }
            b'K' => {
                self.erase_line(self.p(0, 0));
            }
            b'L' => {
                let n = self.p(0, 1) as usize;
                self.scroll_dn(n);
            }
            b'M' => {
                let n = self.p(0, 1) as usize;
                self.scroll_up(n);
            }
            b'P' => {
                let n = (self.p(0, 1) as usize).min(self.cols - self.cx);
                let blank = self.blank();
                // A deletion starting on a continuation must also repaint its lead.
                // Otherwise a shifted continuation could attach to the wrong glyph.
                if n != 0 && self.cx > 0 && self.get(self.cx - 1, self.cy).width == 2 {
                    self.put_raw(self.cx - 1, self.cy, blank);
                }
                for col in self.cx..self.cols {
                    let c = if col + n < self.cols {
                        self.get(col + n, self.cy)
                    } else {
                        blank
                    };
                    let i = self.idx(col, self.cy);
                    self.cells[i] = c;
                }
                self.normalize_row(self.cy);
                for col in self.cx..self.cols {
                    self.blit(col, self.cy);
                }
            }
            b'S' => {
                let n = self.p(0, 1) as usize;
                self.scroll_up(n);
            }
            b'T' => {
                let n = self.p(0, 1) as usize;
                self.scroll_dn(n);
            }
            b'X' => {
                let n = (self.p(0, 1) as usize).min(self.cols - self.cx);
                for col in self.cx..self.cx + n {
                    self.put(col, self.cy, self.blank());
                }
            }
            b'd' => {
                self.cy = (self.p(0, 1) as usize).saturating_sub(1).min(self.rows - 1);
            }
            b'm' => {
                self.sgr();
            }
            b'r' => {
                let t = (self.p(0, 1) as usize).saturating_sub(1);
                let b = (self.p(1, self.rows as u32) as usize)
                    .saturating_sub(1)
                    .min(self.rows - 1);
                if t < b {
                    self.scroll_top = t;
                    self.scroll_bot = b;
                }
            }
            b's' => {
                self.saved_cx = self.cx;
                self.saved_cy = self.cy;
            }
            b'u' => {
                self.cx = self.saved_cx;
                self.cy = self.saved_cy;
            }
            _ => {}
        }
    }
    fn alternate(&mut self, on: bool) {
        if on {
            if self.primary.is_some() {
                return;
            }
            // Shell тоже пишет в модель fb, обходя VT.
            if let Some(snap) = crate::drivers::framebuffer::with(|fb| fb.text_snapshot()) {
                if snap.cols == self.cols && snap.rows == self.rows {
                    for (dst, (codepoint, fg, bg, width, flags)) in
                        self.cells.iter_mut().zip(snap.cells)
                    {
                        *dst = Cell {
                            codepoint,
                            fg,
                            bg,
                            width,
                            flags,
                        };
                    }
                }
            }
            let blank = self.blank();
            self.primary = Some(Screen {
                cells: core::mem::replace(&mut self.cells, alloc::vec![blank;self.rows*self.cols]),
                cursor: (self.cx, self.cy),
                saved: (self.saved_cx, self.saved_cy),
                colors: (self.fg, self.bg),
                scroll: (self.scroll_top, self.scroll_bot),
            });
            (self.cx, self.cy) = (0, 0);
            (self.scroll_top, self.scroll_bot) = (0, self.rows - 1);
            self.publish_full_screen();
        } else if let Some(old) = self.primary.take() {
            self.cells = old.cells;
            (self.cx, self.cy) = old.cursor;
            (self.saved_cx, self.saved_cy) = old.saved;
            (self.fg, self.bg) = old.colors;
            (self.scroll_top, self.scroll_bot) = old.scroll;
            self.publish_full_screen();
        } else {
            return;
        }
        self.paint_all();
        self.publish_full();
    }
    // Dispatch a completed CSI, answering interrogation
    fn csi_final(&mut self, f: u8) {
        match (self.inter, self.inter2, f) {
            (b'?', b'$', b'p') => {
                // DECRQM: 1 = set, 2 = reset, 0 = unknown.
                let mode = self.params[0];
                let status = MOUSE[super::session::current()].lock().status(mode);
                let s = alloc::format!("\x1b[?{mode};{status}$y");
                respond(s.as_bytes());
            }
            (0, b'$', b'p') => {
                // DECRQM (ANSI)
                let s = alloc::format!("\x1b[{};0$y", self.params[0]);
                respond(s.as_bytes());
            }
            (b'>', 0, b'c') => {
                respond(b"\x1b[>0;10;1c");
            } // DA2
            (0, 0, b'c') => {
                respond(b"\x1b[?6c");
            } // DA1: VT102
            (0, 0, b'n') => {
                match self.params[0] {
                    5 => respond(b"\x1b[0n"), // DSR: terminal OK
                    6 => {
                        // CPR: cursor position report
                        let s = alloc::format!("\x1b[{};{}R", self.cy + 1, self.cx + 1);
                        respond(s.as_bytes());
                    }
                    _ => {}
                }
            }
            (b'>', 0, b'q') => {
                respond(b"\x1bP>|PaghVT 16.3\x1b\\");
            } // XTVERSION
            // DECSCUSR: VT ABI различает формы, пока без мигания.
            (0, b' ', b'q') => {
                let style = match self.params[0] {
                    0..=2 => Some(0),
                    3 | 4 => Some(1),
                    5 | 6 => Some(2),
                    _ => None,
                };
                if let Some(style) = style {
                    self.cursor_style = style;
                    self.publish_cursor();
                }
            }
            (b'?', 0, b'h') | (b'?', 0, b'l') => {
                for i in 0..self.np {
                    match self.params[i] {
                        25 => {
                            self.cursor_visible = f == b'h';
                            self.publish_cursor();
                        }
                        mode @ (1000 | 1002 | 1003 | 1006) => {
                            MOUSE[super::session::current()].lock().set_mode(
                                mode,
                                f == b'h',
                                self.cols,
                                self.rows,
                            );
                        }
                        1049 => self.alternate(f == b'h'),
                        _ => {}
                    }
                }
            }
            (0, 0, _) => {
                self.csi(f);
            }
            _ => {} // unknown - swallow, never print the final byte
        }
    }
    fn process_osc(&mut self) {
        let buf = core::mem::take(&mut self.osc_buf);
        // OSC 10/11 color queries: nvim probes fg/bg to pick 'background'.
        if buf.starts_with(b"10;?") {
            respond(b"\x1b]10;rgb:aaaa/aaaa/aaaa\x1b\\");
        } else if buf.starts_with(b"11;?") {
            respond(b"\x1b]11;rgb:0000/0000/0000\x1b\\");
        }
    }
    fn blit(&self, x: usize, y: usize) {
        let c = self.get(x, y);
        crate::drivers::framebuffer::with(|fb| {
            fb.draw_codepoint_cell(x, y, c.codepoint, c.fg, c.bg, c.width, c.flags);
        });
        crate::drivers::vtsurface::publish_vt_cell(x, y, c.codepoint, c.fg, c.bg, c.width, c.flags);
    }
    // Каретка — оверлей: убрать до изменения сетки и вернуть один раз за
    // write, даже когда приложение пишет только CSI, без печатных символов.
    fn paint_cursor(&mut self, show: bool) {
        let wanted = (show && self.cursor_visible && self.primary.is_some()).then_some((
            self.cx.min(self.cols - 1),
            self.cy,
            self.cursor_style,
        ));
        if let Some((col, row, old_style)) = self.painted_cursor {
            let needs_restore =
                wanted.is_none_or(|(x, y, style)| (x, y) != (col, row) || style != old_style);
            if needs_restore {
                crate::drivers::framebuffer::with(|fb| fb.paint_vt_cursor(col, row, None));
            }
        }
        if let Some((col, row, style)) = wanted {
            crate::drivers::framebuffer::with(|fb| fb.paint_vt_cursor(col, row, Some(style)));
        }
        self.painted_cursor = wanted;
    }

    /// Finish at a control boundary or when handing output back to the shell,
    /// never at a write() boundary (a scalar may be split between syscalls).
    fn finish_utf8(&mut self) {
        if let Some(codepoint) = self.utf8.finish() {
            self.put_char(codepoint);
        }
    }

    fn feed_utf8(&mut self, b: u8) {
        let mut byte = Some(b);
        while let Some(current) = byte.take() {
            byte = match self.utf8.feed(current) {
                Utf8Outcome::Scalar(codepoint) => {
                    self.put_char(codepoint);
                    None
                }
                Utf8Outcome::Replacement => {
                    self.put_char('\u{FFFD}' as u32);
                    None
                }
                Utf8Outcome::Incomplete => None,
                Utf8Outcome::ReplacementAndReprocess => {
                    self.put_char('\u{FFFD}' as u32);
                    Some(current)
                }
            };
        }
    }

    fn feed_inner(&mut self, b: u8) {
        if self.state == Es::Normal && self.utf8.pending() && !(0x80..=0xBF).contains(&b) {
            self.finish_utf8();
        }
        match self.state {
            Es::Normal => match b {
                0x07 => {} // BEL
                0x08 => {
                    if self.cx > 0 {
                        self.cx -= 1;
                    }
                }
                0x09 => {
                    let n = (self.cx + 8) & !7;
                    self.cx = n.min(self.cols - 1);
                }
                0x0A | 0x0B | 0x0C => {
                    self.cx = 0;
                    self.newline();
                } // STAGE 16.15: LF implies CR (emulated ONLCR)
                0x0D => {
                    self.cx = 0;
                }
                0x1B => {
                    self.state = Es::Esc;
                }
                0x20..=0x7E => {
                    self.put_char(b as u32);
                }
                0x80..=0xFF => self.feed_utf8(b),
                _ => {}
            },
            Es::Esc => match b {
                b'[' => {
                    self.state = Es::Csi;
                    self.params = [0u32; 16];
                    self.np = 0;
                    self.inter = 0;
                    self.inter2 = 0;
                }
                b']' => {
                    self.state = Es::Osc;
                    self.osc_buf.clear();
                }
                // DCS/SOS/PM/APC strings (XTGETTCAP etc.) are
                b'P' | b'X' | b'^' | b'_' => {
                    self.state = Es::Dcs;
                }
                b'7' => {
                    self.saved_cx = self.cx;
                    self.saved_cy = self.cy;
                    self.state = Es::Normal;
                }
                b'8' => {
                    self.cx = self.saved_cx;
                    self.cy = self.saved_cy;
                    self.state = Es::Normal;
                }
                b'M' => {
                    if self.cy == self.scroll_top {
                        self.scroll_dn(1);
                    } else if self.cy > 0 {
                        self.cy -= 1;
                    }
                    self.state = Es::Normal;
                }
                // ESC ( X / ESC ) X etc. designate the G0/G1
                b'(' | b')' | b'*' | b'+' => {
                    self.state = Es::Chs;
                }
                _ => {
                    self.state = Es::Normal;
                }
            },
            Es::Csi => match b {
                b'0'..=b'9' => {
                    let i = if self.np == 0 {
                        self.np = 1;
                        0
                    } else {
                        self.np - 1
                    };
                    self.params[i.min(15)] = self.params[i.min(15)]
                        .saturating_mul(10)
                        .saturating_add((b - b'0') as u32);
                }
                b';' | b':' => {
                    if self.np == 0 {
                        self.np = 1;
                    }
                    if self.np < 16 {
                        self.np += 1;
                        self.params[self.np - 1] = 0;
                    }
                }
                0x3C..=0x3F => {
                    self.inter = b;
                } // private markers: ? > = <
                0x20..=0x2F => {
                    self.inter2 = b;
                } // Intermediates ($ SP " !)
                0x40..=0x7E => {
                    self.csi_final(b);
                    self.state = Es::Normal;
                }
                _ => {
                    self.state = Es::Normal;
                }
            },
            Es::Osc => {
                if b == 0x07 {
                    self.process_osc();
                    self.state = Es::Normal;
                } else if b == 0x1B {
                    self.state = Es::OscEsc;
                } else if self.osc_buf.len() < 64 {
                    self.osc_buf.push(b);
                }
            }
            Es::OscEsc => {
                if b == b'\\' {
                    self.process_osc();
                }
                self.state = Es::Normal;
            }
            Es::Dcs => {
                if b == 0x07 {
                    self.state = Es::Normal;
                } else if b == 0x1B {
                    self.state = Es::DcsEsc;
                }
            }
            Es::Chs => {
                self.state = Es::Normal;
            } // charset designator byte: consume
            Es::DcsEsc => {
                self.state = if b == b'\\' { Es::Normal } else { Es::Dcs };
            }
        }
    }
}

// Replies to terminal interrogation sequences (DA1, DSR, DECRQM,
static RESPONSES: Spinlock<Vec<u8>> = Spinlock::new(Vec::new());

fn respond(bytes: &[u8]) {
    RESPONSES.lock().extend_from_slice(bytes);
}

/// True when query replies are queued (drives poll/epoll stdin readability).
pub fn has_input_responses() -> bool {
    !RESPONSES.lock().is_empty()
}

/// Drain queued query replies for injection into the stdin stream.
pub fn take_input_responses() -> Vec<u8> {
    core::mem::take(&mut *RESPONSES.lock())
}

static VT: Spinlock<Option<Vt>> = Spinlock::new(None);

// inputd delivers each packet here, including a complete click between two
// read() calls. It must never acquire the renderer lock or format a string.
use super::vt_mouse_report::Reports;
static MOUSE: [Spinlock<Reports>; super::session_route::MAX_SESSIONS] =
    [const { Spinlock::new(Reports::new()) }; super::session_route::MAX_SESSIONS];

pub(super) fn mouse_packet(session: usize, x: usize, y: usize, buttons: u32, wheel: i32) {
    MOUSE[session].lock().feed(x, y, buttons, wheel);
}

pub(crate) fn mouse_ready(session: usize) -> bool {
    MOUSE[session].lock().ready()
}

pub(crate) fn read_mouse(session: usize, out: &mut [u8]) -> usize {
    MOUSE[session].lock().read(out)
}

pub(super) fn reset_mouse(session: usize) {
    *MOUSE[session].lock() = Reports::new();
}

/// Make sure the VT emulator exists, without disturbing what is on screen.
/// MUST agree on the origin: text cell `(col, row)` is pixel (`col*CHAR_WIDTH`,
pub fn ensure() {
    let (fbw, fbh) = crate::drivers::framebuffer::dimensions();
    if fbw == 0 || fbh == 0 {
        return;
    }
    let cols = fbw / CHAR_WIDTH;
    let rows = (fbh.saturating_sub(STATUS_BAR_HEIGHT)) / CHAR_HEIGHT;
    if cols == 0 || rows == 0 {
        return;
    }
    let (fg, bg) = crate::drivers::framebuffer::colors();
    let mut g = VT.lock();
    if g.is_none() {
        *g = Some(Vt::new(cols, rows, fg, bg));
        return;
    }
    // Already live: follow a theme change (the old grid keeps the colours it
    if let Some(vt) = g.as_mut() {
        vt.default_fg = fg;
        vt.default_bg = bg;
    }
}

/// Align the VT's cursor with the console's, so the next byte a compat process
pub fn cursor_from_console() {
    let Some((col, row)) = crate::drivers::framebuffer::cursor_cell() else {
        return;
    };
    let mut g = VT.lock();
    if let Some(vt) = g.as_mut() {
        // The console's row counts from the top of the text area, like the VT's.
        vt.cx = col.min(vt.cols.saturating_sub(1));
        vt.cy = row.min(vt.rows.saturating_sub(1));
        vt.publish_cursor();
    }
}

/// Hand the console cursor back at the VT's current cell, so the shell's next
pub fn cursor_to_console() {
    // A job can exit without sending DECRST. Do not leak to the next job.
    reset_mouse(super::session::current());
    let (col, row) = {
        let mut g = VT.lock();
        match g.as_mut() {
            Some(vt) => {
                vt.paint_cursor(false);
                vt.finish_utf8();
                vt.alternate(false);
                vt.cursor_visible = true;
                vt.cursor_style = 0;
                vt.publish_cursor();
                (vt.cx, vt.cy)
            }
            None => return,
        }
    };
    crate::drivers::framebuffer::set_cursor_cell(col, row);
}

/// Returns (cols, rows) of the active VT, or fallback (80,25).
pub fn dimensions() -> (u16, u16) {
    VT.lock()
        .as_ref()
        .map(|v| (v.cols as u16, v.rows as u16))
        .unwrap_or((80, 25))
}

/// Feed a byte slice from a compat process stdout/stderr into the VT.
/// Flush — после отпускания лока VT: он берёт лок framebuffer'а, и вложенность
pub fn write(bytes: &[u8]) {
    {
        let mut g = VT.lock();
        if let Some(vt) = g.as_mut() {
            vt.paint_cursor(false);
            for &b in bytes {
                vt.feed_inner(b);
            }
            vt.publish_cursor();
            vt.paint_cursor(true);
        }
    }
    if VT.lock().is_none() {
        match core::str::from_utf8(bytes) {
            Ok(s) => {
                crate::fb_print!("{}", s);
            }
            Err(e) => {
                // SAFETY: valid_up_to from from_utf8
                let s = unsafe { core::str::from_utf8_unchecked(&bytes[..e.valid_up_to()]) };
                crate::fb_print!("{}", s);
            }
        }
    }
    crate::drivers::framebuffer::flush();
}

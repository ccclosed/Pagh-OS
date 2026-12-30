// drivers/framebuffer.rs — простой текстовый вывод во framebuffer через Limine

use crate::sync::spinlock::Spinlock;
use core::fmt;

/// Ширина глиф-клетки в пикселях. **Публична намеренно**: VT-эмулятор, маппинг
pub use super::console_layout::{CHAR_HEIGHT, CHAR_WIDTH, STATUS_BAR_HEIGHT};

use super::console_layout::console_grid;

/// Геометрия Limine-фреймбуфера для `/dev/fb0` (fbdev UAPI) и `mmap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FbInfo {
    pub phys: u64,
    pub smem_len: u64,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub bpp: u32,
    pub red_offset: u32,
    pub red_length: u32,
    pub green_offset: u32,
    pub green_length: u32,
    pub blue_offset: u32,
    pub blue_length: u32,
    pub transp_offset: u32,
    pub transp_length: u32,
}

/// Куда [`FramebufferWriter`] отправляет готовый кадр.
/// обязан работать при активном `/dev/fb0`-takeover (экран у композитора — это
/// (эта поверхность — контракт boot-консоли, а не окна).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FbTarget {
    /// Реальный scanout: `flush` двигает пиксели в MMIO.
    Mmio,
    /// Offscreen-поверхность сессии (индекс `>= 1` в [`WRITERS`]).
    Offscreen(usize),
}

/// Одна клетка сетки `(codepoint, fg, bg, width, flags)`.
pub type TextCell = (u32, u32, u32, u8, u8);

/// A continuation stores a space. Its bitmap belongs to the preceding cell.
fn glyph_column(col: usize, flags: u8) -> usize {
    if flags & super::vt_abi::CELL_FLAG_WIDE_CONT != 0 {
        col.saturating_sub(1)
    } else {
        col
    }
}

/// Снимок текстовой сетки консоли для `/dev/vtconsole0` (ABI v1).
pub struct TextSnapshot {
    pub cols: usize,
    pub rows: usize,
    /// Клетки в row-major порядке, включая вторые половины широких глифов.
    pub cells: alloc::vec::Vec<TextCell>,
    pub cursor: (usize, usize),
}

/// Один раз установленный загрузчиком scanout: `open(/dev/fb0)`/`mmap`
static CONSOLE_TAKEOVER: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Забрал ли userspace экран (`/dev/fb0` открыт/отображён).
pub fn takeover_active() -> bool {
    CONSOLE_TAKEOVER.load(core::sync::atomic::Ordering::Relaxed)
}

/// Остановить kernel-консольный flush: экран теперь рисует композитор.
pub fn takeover_acquire() {
    CONSOLE_TAKEOVER.store(true, core::sync::atomic::Ordering::Relaxed);
    crate::info!("[FB] /dev/fb0 opened: kernel console flush suspended (takeover)");
}

/// Вернуть экран kernel-консоли. Вызывается только in-QEMU selftest'ом, чтобы
pub fn release_takeover() {
    CONSOLE_TAKEOVER.store(false, core::sync::atomic::Ordering::Relaxed);
}

/// Бюджет истории консоли в байтах. Одна клетка хранит scalar, цвет и геометрию.
const SCROLLBACK_BYTES: usize = 256 * 1024;
/// Bytes per history cell: codepoint, fg, width and flags.
const ROW_BYTES_PER_CELL: usize = 2 * core::mem::size_of::<u32>() + 2;

/// Шрифт консоли: Fira Code (шрифт терминала хоста), растеризованный офлайн
/// grid must change in the same commit.
static FONT: &[u8] = include_bytes!("../../assets/font8x18.bin");

/// Console colours before any theme is applied. `settings` overrides both.
pub const DEFAULT_FG: u32 = 0xFF_FFFF;
pub const DEFAULT_BG: u32 = 0x00_0000;

const FONT_FIRST_CP: u8 = 0x20; // first codepoint present in the font
const FONT_LAST_CP: u8 = 0x7E; // last codepoint present in the font
const GLYPH_BYTES: usize = CHAR_HEIGHT * CHAR_WIDTH; // coverage bytes per glyph

/// Returns the coverage bitmap for `ch`, sourced from the embedded font.
fn get_glyph(ch: u32) -> &'static [u8] {
    if ch >= FONT_FIRST_CP as u32 && ch <= FONT_LAST_CP as u32 {
        let idx = (ch - FONT_FIRST_CP as u32) as usize;
        let start = idx * GLYPH_BYTES;
        &FONT[start..start + GLYPH_BYTES]
    } else {
        let start = (b'?' - FONT_FIRST_CP) as usize * GLYPH_BYTES;
        &FONT[start..start + GLYPH_BYTES]
    }
}

/// Blend `b` into `a` by `t/256`, channel-wise. Used for derived shades (the
fn mix_rgb(a: u32, b: u32, t: u32) -> u32 {
    let ch = |shift: u32| {
        let (x, y) = ((a >> shift) & 0xFF, (b >> shift) & 0xFF);
        (x * (256 - t) + y * t) >> 8
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// Coverage (0 = background, 255 = full ink) of pixel `(dx, dy)` of `glyph`.
fn glyph_coverage(glyph: &[u8], dx: usize, dy: usize) -> u8 {
    glyph[dy * CHAR_WIDTH + dx]
}

fn narrow_coverage(ch: u32, dx: usize, dy: usize) -> u8 {
    if (FONT_FIRST_CP as u32..=FONT_LAST_CP as u32).contains(&ch) {
        return glyph_coverage(get_glyph(ch), dx, dy);
    }
    if let Some(glyph) = super::unicode::narrow_glyph(ch) {
        return glyph[dy * CHAR_WIDTH + dx];
    }
    glyph_coverage(get_glyph(b'?' as u32), dx, dy)
}

/// Blend `fg` over `base` with 8-bit coverage: 0 leaves `base`, 255 is exactly
fn blend_px(base: u32, fg: u32, cov: u8) -> u32 {
    match cov {
        0 => base,
        255 => fg,
        _ => {
            let c = cov as u32;
            let ch = |shift: u32| {
                let (a, b) = ((base >> shift) & 0xFF, (fg >> shift) & 0xFF);
                // Coverage is 0..=255, i.e. the blend weight is cov/255 (not /256):
                (a * (255 - c) + b * c + 127) / 255
            };
            (ch(16) << 16) | (ch(8) << 8) | ch(0)
        }
    }
}

pub struct FramebufferWriter {
    fb_addr: u64,
    width: usize,
    height: usize,
    pitch: usize,
    bpp: usize,
    col: usize,
    row: usize,
    fg_color: u32,
    /// Background colour: the unlit pixels of every cell, the `clear` fill, and the
    bg_color: u32,
    /// Status-bar strip colours, themed by `settings` (see `shell::theme`).
    status_bg: u32,
    status_fg: u32,
    /// Whether a printed character also paints its cell background.
    opaque_bg: bool,
    /// Number of text columns the console has on this screen.
    cols: usize,
    /// Number of text rows above the status bar (`console_layout::console_grid`).
    rows: usize,
    /// A retained copy of what is currently on the text grid, `rows` rows of
    grid: alloc::vec::Vec<u32>,
    /// PGVT cell geometry for wide glyphs and continuation cells.
    grid_width: alloc::vec::Vec<u8>,
    grid_flags: alloc::vec::Vec<u8>,
    /// The foreground color each grid cell was last drawn in, so a cell repainted
    grid_fg: alloc::vec::Vec<u32>,
    /// The background colour each grid cell was drawn on, for the same reason one
    /// level down: a selection in the kernel console washes the *cell's own*
    /// background instead of filling it with one flat colour, and clearing has to
    /// put that same background back. Recording it is also what lets the VT
    /// emulator's ANSI backgrounds (fastfetch's palette strip) survive a selection
    /// and enter the model that `read_row`/the clipboard already read.
    grid_bg: alloc::vec::Vec<u32>,
    /// Console history: every row that has scrolled off the top of the grid, plus
    scroll: super::scrollback::Scrollback,
    /// Shadow copy of the screen in ordinary RAM.
    back: alloc::vec::Vec<u8>,
    /// Bounding box of cells changed since the last flush, as `(x0, y0, x1, y1)`
    dirty: Option<(usize, usize, usize, usize)>,
    /// Координаты стрелки принадлежат этому экрану. Тень всегда содержит
    /// только фон: указатель накладывается при выводе на физический экран.
    pointer: super::cursor::Pointer,
    /// Снимок геометрии/формата для `/dev/fb0`; `phys` — HHDM-адрес минус
    info: FbInfo,
    /// Куда уходит flush: реальный scanout или offscreen-поверхность сессии.
    target: FbTarget,
}

impl FramebufferWriter {
    pub fn new() -> Option<Self> {
        crate::debug!("Attempting to initialize framebuffer...");

        let fb_response = crate::FRAMEBUFFER_REQUEST.response();
        if fb_response.is_none() {
            crate::error!("[FB] No framebuffer response from Limine");
            return None;
        }

        let fb_response = fb_response.unwrap();
        let fbs = fb_response.framebuffers();
        crate::debug!("Framebuffers available: {}", fbs.len());

        let fb = fbs.get(0);
        if fb.is_none() {
            crate::error!("[FB] No framebuffer at index 0");
            return None;
        }

        let fb = fb.unwrap();

        // Access public fields and address() method
        let address = fb.address() as u64;
        let width = fb.width;
        let height = fb.height;
        let pitch = fb.pitch;
        let bpp = fb.bpp;

        crate::debug!(
            "addr=0x{:x} w={} h={} pitch={} bpp={}",
            address,
            width,
            height,
            pitch,
            bpp
        );

        // Limine отдаёт уже замапленный HHDM-адрес (см. boot.rs, шаг
        // `init_drivers`); `/dev/fb0` обязан сообщать ФИЗИЧЕСКУЮ базу, потому
        let hhdm = crate::HHDM_OFFSET.load(core::sync::atomic::Ordering::Relaxed);
        let phys = if hhdm != 0 && address >= hhdm {
            address - hhdm
        } else {
            address
        };
        let info = FbInfo {
            phys,
            smem_len: pitch.saturating_mul(height),
            width: width as u32,
            height: height as u32,
            pitch: pitch as u32,
            bpp: bpp as u32,
            red_offset: fb.red_mask_shift as u32,
            red_length: fb.red_mask_size as u32,
            green_offset: fb.green_mask_shift as u32,
            green_length: fb.green_mask_size as u32,
            blue_offset: fb.blue_mask_shift as u32,
            blue_length: fb.blue_mask_size as u32,
            // Limine не сообщает alpha-маску: XRGB, прозрачности нет.
            transp_offset: 0,
            transp_length: 0,
        };

        Some(Self::with_info(info, FbTarget::Mmio, address))
    }

    /// Построить писателя поверх готовой геометрии.
    /// экрана (окно имеет размер экрана по контракту `vtfb1`) и
    fn with_info(info: FbInfo, target: FbTarget, fb_addr: u64) -> Self {
        let width = info.width as usize;
        let height = info.height as usize;
        let pitch = info.pitch as usize;
        let bpp = (info.bpp / 8) as usize;
        // The text grid is what the screen can hold, not a constant: the model,
        let (cols, rows) = console_grid(width, height);
        FramebufferWriter {
            fb_addr,
            width,
            height,
            pitch,
            bpp,
            col: 0,
            row: 0,
            fg_color: DEFAULT_FG,
            bg_color: DEFAULT_BG,
            status_bg: 0x1B_3A5B, // slate blue
            status_fg: 0xE6_F0FF,
            opaque_bg: true,
            cols,
            rows,
            // Bounded by construction: one cell per grid position, and the grid
            grid: alloc::vec![b' ' as u32; rows * cols],
            grid_width: alloc::vec![1; rows * cols],
            grid_flags: alloc::vec![0; rows * cols],
            grid_fg: alloc::vec![0xFFFFFF; rows * cols],
            grid_bg: alloc::vec![DEFAULT_BG; rows * cols],
            // History is bounded by BYTES, not by a row count: a wider console
            scroll: super::scrollback::Scrollback::new(
                cols,
                (SCROLLBACK_BYTES / (cols * ROW_BYTES_PER_CELL)).max(1),
            ),
            // Zeroed, matching what the device shows after `clear`. Sized by PITCH,
            back: alloc::vec![0u8; pitch * height],
            dirty: None,
            pointer: super::cursor::Pointer::default(),
            info,
            target,
        }
    }

    /// Куда писатель отправляет кадр (см. [`FbTarget`]).
    pub fn target(&self) -> FbTarget {
        self.target
    }

    /// Геометрия/формат scanout для `/dev/fb0`.
    pub fn info(&self) -> FbInfo {
        self.info
    }

    /// Снять текущую текстовую сетку для shared VT surface.
    pub fn text_snapshot(&self) -> TextSnapshot {
        let (cols, rows) = (self.cols, self.rows);
        let mut cells = alloc::vec::Vec::with_capacity(rows * cols);
        for row in 0..rows {
            let base = row * cols;
            for col in 0..cols {
                cells.push((
                    self.grid[base + col],
                    self.grid_fg[base + col],
                    // Per-cell background, not the console's current one: the VT's
                    // ANSI art and the shell's themed cells can differ inside one
                    // row, and a selection/share surface that reported one flat
                    // background would erase exactly that difference.
                    self.grid_bg[base + col],
                    self.grid_width[base + col],
                    self.grid_flags[base + col],
                ));
            }
        }
        TextSnapshot {
            cols,
            rows,
            cells,
            cursor: (self.col, self.row),
        }
    }

    /// Опубликовать всю живую текстовую сетку в `/dev/vtconsole0`.
    fn publish_all(&self) {
        if !self.owns_vt_surface() {
            return;
        }
        // Размер снимка теперь пропорционален экрану (59×240 клеток на 1080p,
        if !crate::drivers::vtsurface::is_active() {
            return;
        }
        let snap = self.text_snapshot();
        crate::drivers::vtsurface::publish_shell_full(
            &snap.cells,
            snap.cols as u16,
            snap.rows as u16,
            snap.cursor.0 as u16,
            snap.cursor.1 as u16,
            true,
        );
    }

    pub fn clear(&mut self) {
        self.col = 0;
        self.row = 0;
        // A cleared screen has no history to scroll back into: keeping it would
        self.scroll.clear();
        for cell in self.grid.iter_mut() {
            *cell = b' ' as u32;
        }
        self.grid_width.fill(1);
        self.grid_flags.fill(0);
        for fg in self.grid_fg.iter_mut() {
            *fg = self.fg_color;
        }
        for bg in self.grid_bg.iter_mut() {
            *bg = self.bg_color;
        }
        let (b, g, r) = (
            (self.bg_color & 0xFF) as u8,
            ((self.bg_color >> 8) & 0xFF) as u8,
            ((self.bg_color >> 16) & 0xFF) as u8,
        );
        for row in 0..self.height {
            let base = row * self.pitch;
            for px in 0..self.width {
                let off = base + px * self.bpp;
                self.back[off] = b;
                self.back[off + 1] = g;
                self.back[off + 2] = r;
            }
        }
        self.dirty = Some((
            0,
            0,
            self.width.saturating_sub(1),
            self.height.saturating_sub(1),
        ));
        if self.owns_vt_surface() {
            crate::drivers::vtsurface::publish_shell_clear(self.fg_color, self.bg_color);
            crate::drivers::vtsurface::publish_shell_cursor(0, 0, true);
        }
    }

    /// Публикует ли этот писатель свою сетку в `/dev/vtconsole0`.
    /// Только boot-консоль: `vtconsole0` — её контракт с desktop-композитором
    fn owns_vt_surface(&self) -> bool {
        matches!(self.target, FbTarget::Mmio)
    }

    /// Record `ch` at grid cell `(col, row)` in the console's current colours;
    /// out-of-range writes are dropped.
    fn set_cell(&mut self, col: usize, row: usize, ch: u32) {
        self.set_cell_geometry(col, row, ch, self.fg_color, self.bg_color, 1, 0);
    }

    fn set_cell_geometry(
        &mut self,
        col: usize,
        row: usize,
        ch: u32,
        fg: u32,
        bg: u32,
        width: u8,
        flags: u8,
    ) {
        if col >= self.cols || row >= self.rows {
            return;
        }
        self.set_cell_colored(col, row, ch, fg, bg);
        let idx = row * self.cols + col;
        self.grid_width[idx] = if flags & super::vt_abi::CELL_FLAG_WIDE_CONT != 0 {
            1
        } else if width == 2 {
            2
        } else {
            1
        };
        self.grid_flags[idx] = flags & super::vt_abi::CELL_FLAG_WIDE_CONT;
        // Инкрементальная публикация в /dev/vtconsole0. Пока поверхности
        // никто не открыл, `publish_shell_cell` — один atomic load.
        if self.owns_vt_surface() {
            crate::drivers::vtsurface::publish_shell_cell(col, row, ch, fg, bg, width, flags);
        }
    }

    /// Record cell `(col, row)` with explicit colours, without moving the text
    /// cursor or publishing to `/dev/vtconsole0`.
    ///
    /// This is the single model of what is on the text grid, so every renderer
    /// has to feed it: the shell's console writer via [`Self::write_char`] and
    /// the VT emulator (compat output, ANSI art) via [`Self::draw_cell`]. Before
    /// it existed, the VT painted pixels straight into the shadow buffer and the
    /// model still said "blank" there — a selection then repainted those cells
    /// from the model and wiped the art it was supposed to highlight.
    fn set_cell_colored(&mut self, col: usize, row: usize, ch: u32, fg: u32, bg: u32) {
        if col < self.cols && row < self.rows {
            let idx = row * self.cols + col;
            self.grid[idx] = char::from_u32(ch).unwrap_or('\u{FFFD}') as u32;
            self.grid_fg[idx] = fg;
            self.grid_bg[idx] = bg;
            self.grid_width[idx] = 1;
            self.grid_flags[idx] = 0;
        }
    }

    /// Draw one glyph at grid position `(col, row)` with explicit fg/bg **and**
    /// record it in the model (see [`Self::set_cell_colored`]).
    ///
    /// Cell→pixel conversion lives here, not in the VT emulator: one definition
    /// of "where cell (col, row) is" is what keeps the glyphs the VT draws and
    /// the cells a selection repaints at the same coordinates.
    pub fn draw_cell(&mut self, col: usize, row: usize, ch: u8, fg: u32, bg: u32) {
        self.draw_codepoint_cell(col, row, ch as u32, fg, bg, 1, 0);
    }

    /// Record the original scalar even when the rasterizer uses a fallback.
    pub fn draw_codepoint_cell(
        &mut self,
        col: usize,
        row: usize,
        ch: u32,
        fg: u32,
        bg: u32,
        width: u8,
        flags: u8,
    ) {
        if col >= self.cols || row >= self.rows {
            return;
        }
        self.set_cell_geometry(col, row, ch, fg, bg, width, flags);
        self.draw_cell_pixels(
            col,
            row,
            self.cell_glyph(col, row),
            fg,
            bg,
            true,
            width,
            flags,
        );
    }

    /// The character recorded at grid cell `(col, row)`, or a space outside the
    fn cell_char(&self, col: usize, row: usize) -> u32 {
        if col < self.cols && row < self.rows {
            self.grid[row * self.cols + col]
        } else {
            b' ' as u32
        }
    }

    /// Resolve the glyph in the source row before mapping it to the viewport.
    fn cell_glyph(&self, col: usize, row: usize) -> u32 {
        let (_, flags) = self.cell_geometry(col, row);
        self.cell_char(glyph_column(col, flags), row)
    }

    /// The foreground color cell `(col, row)` was drawn in.
    fn cell_fg(&self, col: usize, row: usize) -> u32 {
        if col < self.cols && row < self.rows {
            self.grid_fg[row * self.cols + col]
        } else {
            0xFFFFFF
        }
    }

    /// The background color cell `(col, row)` was drawn on.
    fn cell_bg(&self, col: usize, row: usize) -> u32 {
        if col < self.cols && row < self.rows {
            self.grid_bg[row * self.cols + col]
        } else {
            DEFAULT_BG
        }
    }

    /// Codepoint, colours and geometry of cell `(col, row)` as recorded in
    /// the model, or `None` outside the grid.
    ///
    /// Public because a selection must restore a cell *to its own* colours and an
    /// in-QEMU selftest must be able to see exactly what the model holds after a
    /// wash — reading pixels alone cannot tell "the glyph kept its colour" from
    /// "a coincidence of antialiasing".
    pub fn cell_model(&self, col: usize, row: usize) -> Option<TextCell> {
        if col < self.cols && row < self.rows {
            let (width, flags) = self.cell_geometry(col, row);
            Some((
                self.cell_char(col, row),
                self.cell_fg(col, row),
                self.cell_bg(col, row),
                width,
                flags,
            ))
        } else {
            None
        }
    }

    fn cell_geometry(&self, col: usize, row: usize) -> (u8, u8) {
        if col < self.cols && row < self.rows {
            let idx = row * self.cols + col;
            (self.grid_width[idx], self.grid_flags[idx])
        } else {
            (1, 0)
        }
    }

    fn draw_cell_pixels(
        &mut self,
        col: usize,
        row: usize,
        ch: u32,
        fg: u32,
        bg: u32,
        explicit_bg: bool,
        width: u8,
        flags: u8,
    ) {
        let continuation = flags & super::vt_abi::CELL_FLAG_WIDE_CONT != 0;
        let is_wide = continuation || width == 2;
        let wide = if is_wide {
            super::unicode::wide_glyph(ch)
        } else {
            None
        };
        let half = usize::from(continuation);
        let x = col * CHAR_WIDTH;
        let y = row * CHAR_HEIGHT;
        let paint_bg = self.opaque_bg || explicit_bg;

        for dy in 0..CHAR_HEIGHT {
            if y + dy >= self.height {
                break;
            }
            for dx in 0..CHAR_WIDTH {
                if x + dx >= self.width {
                    break;
                }
                let coverage = match wide {
                    Some(bitmap) => {
                        bitmap[dy * super::unicode::WIDE_WIDTH + half * CHAR_WIDTH + dx]
                    }
                    None if continuation => 0,
                    None if is_wide => narrow_coverage(b'?' as u32, dx, dy),
                    None => narrow_coverage(ch, dx, dy),
                };
                if coverage == 0 && !paint_bg {
                    continue;
                }
                let base = if paint_bg {
                    bg
                } else {
                    self.get_pixel(x + dx, y + dy)
                };
                self.put_pixel(x + dx, y + dy, blend_px(base, fg, coverage));
            }
        }
    }

    /// Copy `[from_col, to_col)` of `row` into `out` as a `String`.
    fn row_text(
        &self,
        row: usize,
        from_col: usize,
        to_col: usize,
        out: &mut alloc::string::String,
    ) {
        let from = from_col.min(self.cols);
        let to = to_col.min(self.cols);
        let row = row.min(self.rows - 1);
        for col in from..to {
            let idx = row * self.cols + col;
            if self.grid_flags[idx] & super::vt_abi::CELL_FLAG_WIDE_CONT != 0 {
                continue;
            }
            let ch = self.grid[idx];
            out.push(char::from_u32(ch).unwrap_or('\u{FFFD}'));
        }
    }

    pub fn write_char(&mut self, ch: u8) {
        let max_rows = self.text_rows();
        match ch {
            b'\n' => {
                self.col = 0;
                self.row += 1;
                if self.row >= max_rows {
                    self.scroll();
                }
            }
            b'\r' => {
                self.col = 0;
            }
            0x08 => {
                // Backspace
                if self.col > 0 {
                    self.col -= 1;
                    self.erase_cell(self.col, self.row);
                }
            }
            32..=126 => {
                self.write_codepoint(ch as u32);
            }
            _ => {}
        }
        if self.owns_vt_surface() {
            crate::drivers::vtsurface::publish_shell_cursor(self.col, self.row, true);
        }
    }

    /// Number of text rows the console may use, leaving room for the bottom
    fn text_rows(&self) -> usize {
        self.rows
    }

    fn draw_char(&mut self, ch: u32, col: usize, row: usize) {
        self.draw_cell_pixels(col, row, ch, self.fg_color, self.bg_color, false, 1, 0);
    }

    fn draw_wide_char(&mut self, ch: u32, col: usize, row: usize) {
        let x = col * CHAR_WIDTH;
        let y = row * CHAR_HEIGHT;
        let glyph = super::unicode::wide_glyph(ch);
        for dy in 0..CHAR_HEIGHT {
            if y + dy >= self.height {
                break;
            }
            for dx in 0..(CHAR_WIDTH * 2) {
                if x + dx >= self.width {
                    break;
                }
                let coverage = match glyph {
                    Some(bitmap) => bitmap[dy * super::unicode::WIDE_WIDTH + dx],
                    None if dx < CHAR_WIDTH => narrow_coverage(b'?' as u32, dx, dy),
                    None => 0,
                };
                if coverage == 0 && !self.opaque_bg {
                    continue;
                }
                let base = if self.opaque_bg {
                    self.bg_color
                } else {
                    self.get_pixel(x + dx, y + dy)
                };
                self.put_pixel(x + dx, y + dy, blend_px(base, self.fg_color, coverage));
            }
        }
    }

    fn erase_cell(&mut self, col: usize, row: usize) {
        let idx = row * self.cols + col;
        let flags = self.grid_flags[idx];
        let width = self.grid_width[idx];
        if flags & super::vt_abi::CELL_FLAG_WIDE_CONT != 0 && col > 0 {
            self.erase_cell_single(col - 1, row);
        } else if width == 2 && col + 1 < self.cols {
            self.erase_cell_single(col + 1, row);
        }
        self.erase_cell_single(col, row);
    }

    fn erase_cell_single(&mut self, col: usize, row: usize) {
        self.draw_char(b' ' as u32, col, row);
        self.set_cell(col, row, b' ' as u32);
    }

    fn put_pixel(&mut self, x: usize, y: usize, color: u32) {
        if x >= self.width || y >= self.height {
            return;
        }
        let offset = y * self.pitch + x * self.bpp;
        if self.bpp >= 3 {
            self.back[offset] = (color & 0xFF) as u8;
            self.back[offset + 1] = ((color >> 8) & 0xFF) as u8;
            self.back[offset + 2] = ((color >> 16) & 0xFF) as u8;
            self.mark_dirty(x, y);
        }
    }

    /// Extend the pending-flush rectangle to include `(x, y)`.
    fn mark_dirty(&mut self, x: usize, y: usize) {
        self.dirty = Some(match self.dirty {
            None => (x, y, x, y),
            Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
        });
    }

    /// Push everything drawn since the last flush to the framebuffer.
    pub fn flush(&mut self) -> bool {
        // Только реальный scanout отдаётся композитору: offscreen-сессия пишет в
        if self.owns_vt_surface() && takeover_active() {
            // Экран у userspace-композитора: погасить накопленный dirty-box,
            self.dirty = None;
            return false;
        }
        let Some((x0, y0, x1, y1)) = self.dirty.take() else {
            return false;
        };
        if self.bpp < 3 || self.width == 0 || self.height == 0 {
            return false;
        }
        // `mark_dirty` only ever records in-bounds pixels, but the box is clipped
        // here anyway: a future caller that sets `dirty` by hand must not be able to
        let x1 = x1.min(self.width - 1);
        let y1 = y1.min(self.height - 1);
        if x0 >= self.width || y0 >= self.height || x0 > x1 || y0 > y1 {
            return false;
        }
        self.flush_rect(x0, y0, x1 - x0 + 1, y1 - y0 + 1);
        true
    }

    /// Два маленьких прямоугольника, даже если мышь пересекла весь экран.
    /// Не сбрасываем dirty: в тени может ждать вывода остальная часть кадра.
    fn move_pointer(&mut self, x: usize, y: usize) {
        use super::cursor::{HEIGHT, WIDTH};
        if self.pointer.0 == Some((x, y)) {
            return;
        }
        if let Some((ox, oy)) = self.pointer.0.replace((x, y)) {
            self.flush_rect(ox, oy, WIDTH, HEIGHT);
        }
        self.flush_rect(x, y, WIDTH, HEIGHT);
    }

    /// Push just one rectangle of the shadow buffer to the device.
    fn flush_rect(&mut self, x: usize, y: usize, w: usize, h: usize) {
        if self.bpp < 3 || w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let x1 = x.saturating_add(w).min(self.width);
        let y1 = y.saturating_add(h).min(self.height);
        let row_bytes = (x1 - x) * self.bpp;
        let src_base = y * self.pitch + x * self.bpp;
        match self.target {
            // Offscreen-сессия: кадры поверхности не смежны физически, поэтому
            // и каждый flush двигает `generation` — контракт `vtfb1`.
            FbTarget::Offscreen(session) => {
                super::offscreen::write_rect(
                    session,
                    x,
                    y,
                    x1 - x,
                    y1 - y,
                    &self.back,
                    self.pitch,
                    self.bpp,
                );
            }
            FbTarget::Mmio => {
                // Экран у userspace-композитора: kernel-консоль не рисует поверх
                if takeover_active() {
                    return;
                }
                let fb = self.fb_addr as *mut u8;
                for row in 0..(y1 - y) {
                    let offset = src_base + row * self.pitch;
                    let src = &self.back[offset..offset + row_bytes];
                    self.pointer
                        .copy_row(x, y + row, self.bpp, src, |dx, bytes| {
                            // SAFETY: copy_row разбивает строку на участки в пределах
                            // src. x1 и y1 ограничены размерами MMIO той же геометрии;
                            // ни RAM-тень, ни временная строка с MMIO не пересекаются.
                            unsafe {
                                core::ptr::copy_nonoverlapping(
                                    bytes.as_ptr(),
                                    fb.add(offset + dx),
                                    bytes.len(),
                                );
                            }
                        });
                }
            }
        }
    }

    fn scroll(&mut self) {
        // Scroll only the text region (the usable rows), leaving the reserved
        let rows = self.text_rows();
        // The row that is about to leave the top of the grid becomes history.
        self.scroll.push(self.row_snapshot(0));
        {
            let line_bytes = CHAR_HEIGHT * self.pitch;
            let text_px = rows * CHAR_HEIGHT;
            let move_bytes = (text_px - CHAR_HEIGHT) * self.pitch;
            // Shift the shadow copy; the device catches up on the next `flush`, which
            self.back
                .copy_within(line_bytes..line_bytes + move_bytes, 0);
            let last_line_offset = (text_px - CHAR_HEIGHT) * self.pitch;
            for b in &mut self.back[last_line_offset..last_line_offset + line_bytes] {
                *b = 0;
            }
            self.dirty = Some((
                0,
                0,
                self.width.saturating_sub(1),
                text_px.saturating_sub(1),
            ));
        }
        // The model must move with the pixels: a caret or a selection computed
        let cols = self.cols;
        for row in 0..rows.saturating_sub(1) {
            let src = (row + 1) * cols;
            let dst = row * cols;
            for col in 0..cols {
                self.grid[dst + col] = self.grid[src + col];
                self.grid_width[dst + col] = self.grid_width[src + col];
                self.grid_flags[dst + col] = self.grid_flags[src + col];
                self.grid_fg[dst + col] = self.grid_fg[src + col];
                self.grid_bg[dst + col] = self.grid_bg[src + col];
            }
        }
        let last = (rows - 1) * cols;
        for col in 0..cols {
            self.grid[last + col] = b' ' as u32;
            self.grid_width[last + col] = 1;
            self.grid_flags[last + col] = 0;
            self.grid_fg[last + col] = self.fg_color;
            self.grid_bg[last + col] = self.bg_color;
        }
        self.row = rows - 1;
        // A scrolled-back view must not jump when output arrives: `push` moved the
        if self.scroll.view() > 0 {
            self.render_view();
        }
        self.publish_all();
    }

    /// Copy grid row `row` into an owned history row.
    fn row_snapshot(&self, row: usize) -> super::scrollback::Row {
        let base = row.min(self.rows - 1) * self.cols;
        super::scrollback::Row::from_cells_with_geometry(
            &self.grid[base..base + self.cols],
            &self.grid_fg[base..base + self.cols],
            &self.grid_width[base..base + self.cols],
            &self.grid_flags[base..base + self.cols],
        )
    }

    /// Paint the current scroll view into the shadow buffer.
    /// Cells are painted with an explicit background: a history row must fully
    fn render_view(&mut self) {
        let (cols, rows) = self.text_grid();
        let view = self.scroll.view();
        let bg = self.bg_color;
        for row in 0..rows {
            if row < view {
                if self.scroll.view_row(row).is_none() {
                    continue;
                }
                for col in 0..cols {
                    // Both halves must come from this history row even if the
                    // live grid underneath contains a different character.
                    let (ch, fg, width, flags) = {
                        let hist = self.scroll.view_row(row).expect("row checked above");
                        let flags = hist.flags.get(col).copied().unwrap_or(0);
                        (
                            hist.chars
                                .get(glyph_column(col, flags))
                                .copied()
                                .unwrap_or(b' ' as u32),
                            hist.fg.get(col).copied().unwrap_or(self.fg_color),
                            hist.widths.get(col).copied().unwrap_or(1),
                            flags,
                        )
                    };
                    self.paint_cell_with_bg(col, row, ch, fg, bg, true, width, flags);
                }
            } else {
                let grid_row = row - view;
                for col in 0..cols {
                    let ch = self.cell_glyph(col, grid_row);
                    let fg = self.cell_fg(col, grid_row);
                    let (width, flags) = self.cell_geometry(col, grid_row);
                    self.paint_cell_with_bg(col, row, ch, fg, bg, true, width, flags);
                }
            }
        }
        // `paint_cell_with_bg` widens the dirty box per pixel; force the whole
        self.dirty = Some(match self.dirty {
            None => (
                0,
                0,
                self.width.saturating_sub(1),
                (rows * CHAR_HEIGHT).saturating_sub(1),
            ),
            Some((x0, y0, x1, y1)) => (
                x0.min(0),
                y0.min(0),
                x1.max(self.width.saturating_sub(1)),
                y1.max((rows * CHAR_HEIGHT).saturating_sub(1)),
            ),
        });
    }

    /// Scroll the console view by `delta` rows (positive = older). Returns whether
    pub fn scroll_view(&mut self, delta: i32) -> bool {
        if !self.scroll.scroll(delta) {
            return false;
        }
        if self.scroll.view() > 0 {
            self.render_view();
        } else {
            self.repaint_grid();
        }
        true
    }

    /// Jump the console view back to the live bottom. Returns whether it moved.
    pub fn scroll_reset(&mut self) -> bool {
        if !self.scroll.reset() {
            return false;
        }
        self.repaint_grid();
        true
    }

    /// `(view offset, retained history rows)` for the status bar and diagnostics.
    pub fn scroll_state(&self) -> (usize, usize) {
        (self.scroll.view(), self.scroll.len())
    }

    /// Text of the top visible history row while scrolled, for `[DIAG]` evidence.
    pub fn scroll_top_text(&self) -> Option<alloc::string::String> {
        self.scroll.view_top_text()
    }

    pub fn write_string(&mut self, s: &str) {
        for ch in s.chars() {
            if ch.is_ascii() {
                self.write_char(ch as u8);
            } else {
                self.write_codepoint(ch as u32);
            }
        }
    }

    /// Write a scalar in one or two cells. Raw write_char remains an ASCII byte API.
    fn write_codepoint(&mut self, codepoint: u32) {
        let scalar_width = super::unicode::width(codepoint);
        if scalar_width == 0 {
            return;
        }
        let width = if scalar_width == 2 && self.cols > 1 {
            2
        } else {
            1
        };
        if self.col >= self.cols || (width == 2 && self.col + 1 >= self.cols) {
            self.col = 0;
            self.row += 1;
            if self.row >= self.text_rows() {
                self.scroll();
            }
        }
        let col = self.col;
        self.erase_cell(col, self.row);
        if width == 2 {
            self.erase_cell(col + 1, self.row);
        }
        if width == 2 {
            self.draw_wide_char(codepoint, col, self.row);
        } else {
            self.draw_char(codepoint, col, self.row);
        }
        self.set_cell_geometry(
            col,
            self.row,
            codepoint,
            self.fg_color,
            self.bg_color,
            width as u8,
            0,
        );
        if width == 2 {
            self.set_cell_geometry(
                col + 1,
                self.row,
                b' ' as u32,
                self.fg_color,
                self.bg_color,
                1,
                super::vt_abi::CELL_FLAG_WIDE_CONT,
            );
        }
        self.col += width;
        if self.owns_vt_surface() {
            crate::drivers::vtsurface::publish_shell_cursor(self.col, self.row, true);
        }
    }

    /// Sets the foreground color used for lit glyph pixels in `write_char`.
    pub fn set_fg_color(&mut self, color: u32) {
        self.fg_color = color;
    }

    /// Sets the background colour: unlit glyph pixels, the `clear` fill, and the
    pub fn set_bg_color(&mut self, color: u32) {
        self.bg_color = color;
    }

    /// See [`FramebufferWriter::opaque_bg`]. `false` makes the console paint glyphs
    pub fn set_opaque_bg(&mut self, opaque: bool) {
        self.opaque_bg = opaque;
    }

    /// Sets the status-bar strip colours.
    pub fn set_status_colors(&mut self, bg: u32, fg: u32) {
        self.status_bg = bg;
        self.status_fg = fg;
    }

    /// Redraw every cell of the model into the shadow buffer.
    pub fn repaint_grid(&mut self) {
        let (cols, rows) = self.text_grid();
        for row in 0..rows {
            for col in 0..cols {
                let ch = self.cell_glyph(col, row);
                let fg = self.cell_fg(col, row);
                // Not `explicit_bg`: a transparent console must leave the wallpaper
                let (width, flags) = self.cell_geometry(col, row);
                self.paint_cell_with_bg(col, row, ch, fg, self.bg_color, false, width, flags);
            }
        }
        self.publish_all();
    }

    // ─── Text-cursor support (the blinking caret) ───

    /// Current text cursor as `(col, row)`, in character cells.
    pub fn cursor_cell(&self) -> (usize, usize) {
        (self.col, self.row)
    }

    /// Place the text cursor at cell `(col, row)`. Out-of-range values are
    pub fn set_cursor(&mut self, col: usize, row: usize) {
        let (cols, rows) = self.text_grid();
        self.col = col.min(cols.saturating_sub(1));
        self.row = row.min(rows.saturating_sub(1));
        if self.owns_vt_surface() {
            crate::drivers::vtsurface::publish_shell_cursor(self.col, self.row, true);
        }
    }

    /// Number of character columns on one text row, and the number of text rows
    pub fn text_grid(&self) -> (usize, usize) {
        (self.cols, self.text_rows())
    }

    /// Repaint a cell without changing the model or moving the cursor.
    /// `ch` is the lead glyph for both halves of a wide character.
    fn paint_cell_with_bg(
        &mut self,
        col: usize,
        row: usize,
        ch: u32,
        color: u32,
        bg: u32,
        explicit_bg: bool,
        width: u8,
        flags: u8,
    ) {
        let (max_cols, max_rows) = self.text_grid();
        if col >= max_cols || row >= max_rows {
            return;
        }
        // Draw the glyph's own pixels in `color`, everything else in `bg`, so
        self.draw_cell_pixels(col, row, ch, color, bg, explicit_bg, width, flags);
    }

    /// Paint a vertical bar in the **left** pixel column of cell `(col, row)`,
    /// Рисует курсор VT поверх пикселей. При снятии восстанавливает и глиф,
    /// и фон из сохранённой сетки; сама сетка и /dev/vtconsole0 не меняются.
    pub(super) fn paint_vt_cursor(&mut self, col: usize, row: usize, style: Option<u8>) {
        if col >= self.cols || row >= self.rows || self.scroll.view() != 0 {
            return;
        }
        let (width, flags) = self.cell_geometry(col, row);
        let glyph = self.cell_glyph(col, row);
        let bg = self.cell_bg(col, row);
        let fg = self.cell_fg(col, row);
        let accent = if fg == bg { bg ^ 0xffffff } else { fg };
        match style {
            None => self.draw_cell_pixels(col, row, glyph, fg, bg, true, width, flags),
            Some(0) => self.draw_cell_pixels(col, row, glyph, bg, accent, true, width, flags),
            Some(style) => {
                let (w, top) = if style == 1 {
                    (CHAR_WIDTH, CHAR_HEIGHT - 2)
                } else {
                    (2, 0)
                };
                for dy in top..CHAR_HEIGHT {
                    for dx in 0..w {
                        self.put_pixel(col * CHAR_WIDTH + dx, row * CHAR_HEIGHT + dy, accent);
                    }
                }
            }
        }
    }

    pub fn paint_cell_bar(&mut self, col: usize, row: usize, color: u32, height: usize) {
        let (max_cols, max_rows) = self.text_grid();
        if col >= max_cols || row >= max_rows {
            return;
        }
        let x = col * CHAR_WIDTH;
        let y = row * CHAR_HEIGHT;
        let h = height.min(CHAR_HEIGHT);
        for dy in 0..h {
            if y + dy >= self.height {
                break;
            }
            self.put_pixel(x, y + dy, color);
        }
    }

    // ─── Graphics primitives (used by the cursor and the status bar) ───
    // same lock as text output. All are bounds-checked through `put_pixel`, so
    // out-of-range coordinates are silently clipped (never panic).

    /// Framebuffer dimensions in pixels, `(width, height)`.
    pub fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    /// Write a single pixel (bounds-checked, clipped).
    pub fn set_pixel(&mut self, x: usize, y: usize, color: u32) {
        self.put_pixel(x, y, color);
    }

    /// Read a single pixel back from the framebuffer. Returns `0` for
    pub fn get_pixel(&self, x: usize, y: usize) -> u32 {
        if x >= self.width || y >= self.height {
            return 0;
        }
        let offset = y * self.pitch + x * self.bpp;
        // Read the shadow copy, not the device: the device is only current up to the
        // last `flush`, and a caller that saved pixels and restored them must see the
        if self.bpp >= 3 {
            let b = self.back[offset] as u32;
            let g = self.back[offset + 1] as u32;
            let r = self.back[offset + 2] as u32;
            (r << 16) | (g << 8) | b
        } else {
            0
        }
    }
    /// Fill an axis-aligned rectangle with a solid color.
    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        let mut py = y;
        while py < y1 {
            let mut px = x;
            while px < x1 {
                self.put_pixel(px, py, color);
                px += 1;
            }
            py += 1;
        }
    }

    /// Draw the one-pixel outline of an axis-aligned rectangle.
    pub fn draw_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: u32) {
        if w == 0 || h == 0 {
            return;
        }
        for px in x..(x + w) {
            self.put_pixel(px, y, color);
            self.put_pixel(px, y + h - 1, color);
        }
        for py in y..(y + h) {
            self.put_pixel(x, py, color);
            self.put_pixel(x + w - 1, py, color);
        }
    }

    /// Bresenham line between two points (signed coordinates, clipped).
    pub fn draw_line(&mut self, x0: isize, y0: isize, x1: isize, y1: isize, color: u32) {
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let mut x = x0;
        let mut y = y0;
        loop {
            if x >= 0 && y >= 0 {
                self.put_pixel(x as usize, y as usize, color);
            }
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    /// A line with adjustable thickness (square brush of `thick` pixels),
    pub fn draw_thick_line(
        &mut self,
        x0: isize,
        y0: isize,
        x1: isize,
        y1: isize,
        thick: isize,
        color: u32,
    ) {
        if thick <= 1 {
            self.draw_line(x0, y0, x1, y1, color);
            return;
        }
        let r = thick / 2;
        let dx = (x1 - x0).abs();
        let dy = -(y1 - y0).abs();
        let sx = if x0 < x1 { 1 } else { -1 };
        let sy = if y0 < y1 { 1 } else { -1 };
        let mut err = dx + dy;
        let mut x = x0;
        let mut y = y0;
        loop {
            self.fill_rect(
                (x - r).max(0) as usize,
                (y - r).max(0) as usize,
                thick as usize,
                thick as usize,
                color,
            );
            if x == x1 && y == y1 {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy {
                err += dy;
                x += sx;
            }
            if e2 <= dx {
                err += dx;
                y += sy;
            }
        }
    }

    /// Midpoint-circle outline of radius `r` centered at `(cx, cy)`.
    pub fn draw_circle(&mut self, cx: isize, cy: isize, r: isize, color: u32) {
        if r <= 0 {
            return;
        }
        let mut x = r;
        let mut y = 0isize;
        let mut err = 1 - r;
        let plot = |px: isize, py: isize, this: &mut Self| {
            if px >= 0 && py >= 0 {
                this.put_pixel(px as usize, py as usize, color);
            }
        };
        while x >= y {
            plot(cx + x, cy + y, self);
            plot(cx + y, cy + x, self);
            plot(cx - y, cy + x, self);
            plot(cx - x, cy + y, self);
            plot(cx - x, cy - y, self);
            plot(cx - y, cy - x, self);
            plot(cx + y, cy - x, self);
            plot(cx + x, cy - y, self);
            y += 1;
            if err < 0 {
                err += 2 * y + 1;
            } else {
                x -= 1;
                err += 2 * (y - x) + 1;
            }
        }
    }

    /// Solid (filled) disc of radius `r` centered at `(cx, cy)`.
    pub fn fill_circle(&mut self, cx: isize, cy: isize, r: isize, color: u32) {
        if r <= 0 {
            return;
        }
        let r2 = r * r;
        let mut dy = -r;
        while dy <= r {
            let mut dx = -r;
            while dx <= r {
                if dx * dx + dy * dy <= r2 {
                    let px = cx + dx;
                    let py = cy + dy;
                    if px >= 0 && py >= 0 {
                        self.put_pixel(px as usize, py as usize, color);
                    }
                }
                dx += 1;
            }
            dy += 1;
        }
    }

    /// Copy a `w×h` block of pixels from `src` (row stride `src_stride`) to the
    pub fn blit(
        &mut self,
        dx: usize,
        dy: usize,
        w: usize,
        h: usize,
        src: &[u32],
        src_stride: usize,
    ) {
        for row in 0..h {
            let py = dy + row;
            if py >= self.height {
                break;
            }
            let base = row * src_stride;
            for col in 0..w {
                if base + col >= src.len() {
                    break;
                }
                self.put_pixel(dx + col, py, src[base + col]);
            }
        }
    }

    /// Draw one glyph at an arbitrary pixel position with explicit fg/bg
    pub fn draw_glyph_px(&mut self, ch: u8, px: usize, py: usize, fg: u32, bg: u32) {
        self.draw_codepoint_px(ch as u32, px, py, fg, bg);
    }

    fn draw_codepoint_px(&mut self, ch: u32, px: usize, py: usize, fg: u32, bg: u32) {
        let width = super::unicode::width(ch);
        if width == 2 {
            for dy in 0..CHAR_HEIGHT {
                for dx in 0..(CHAR_WIDTH * 2) {
                    let coverage = match super::unicode::wide_glyph(ch) {
                        Some(glyph) => glyph[dy * super::unicode::WIDE_WIDTH + dx],
                        None => narrow_coverage(b'?' as u32, dx % CHAR_WIDTH, dy),
                    };
                    self.put_pixel(px + dx, py + dy, blend_px(bg, fg, coverage));
                }
            }
            return;
        }
        for dy in 0..CHAR_HEIGHT {
            for dx in 0..CHAR_WIDTH {
                let cov = narrow_coverage(ch, dx, dy);
                self.put_pixel(px + dx, py + dy, blend_px(bg, fg, cov));
            }
        }
    }

    /// Draw Unicode text at a pixel position using terminal cell widths.
    pub fn draw_text_px(&mut self, px: usize, py: usize, s: &str, fg: u32, bg: u32) {
        let mut x = px;
        for ch in s.chars() {
            let width = super::unicode::width(ch as u32);
            if width != 0 {
                self.draw_codepoint_px(ch as u32, x, py, fg, bg);
                x = x.saturating_add(width * CHAR_WIDTH);
            }
        }
    }

    fn text_pixel_width(s: &str) -> usize {
        s.chars()
            .map(|ch| super::unicode::width(ch as u32))
            .sum::<usize>()
            .saturating_mul(CHAR_WIDTH)
    }

    /// Pixel `y` of the top of the reserved status-bar strip at the bottom of
    fn status_bar_top(&self) -> usize {
        self.height.saturating_sub(STATUS_BAR_HEIGHT)
    }

    /// Repaint the bottom status bar: a colored strip with left- and
    pub fn draw_status_bar(&mut self, left: &str, right: &str) {
        let top = self.status_bar_top();
        if top + STATUS_BAR_HEIGHT > self.height {
            return;
        }
        let (bg, fg) = (self.status_bg, self.status_fg);
        self.fill_rect(0, top, self.width, STATUS_BAR_HEIGHT, bg);
        // separator highlight line on top of the bar, one shade lighter
        let edge = mix_rgb(bg, fg, 60);
        for px in 0..self.width {
            self.put_pixel(px, top, edge);
        }
        let ty = top + (STATUS_BAR_HEIGHT - CHAR_HEIGHT) / 2;
        self.draw_text_px(6, ty, left, fg, bg);
        let rw = Self::text_pixel_width(right);
        if rw + 6 < self.width {
            self.draw_text_px(self.width - rw - 6, ty, right, fg, bg);
        }
    }
}

impl fmt::Write for FramebufferWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_string(s);
        Ok(())
    }
}

pub struct FbWriter {
    inner: Spinlock<Option<FramebufferWriter>>,
}

impl FbWriter {
    const fn new() -> Self {
        FbWriter {
            inner: Spinlock::new(None),
        }
    }

    /// Подменить содержимое писателя (сессия окна: свой offscreen-экземпляр).
    /// Писатель строится ДО взятия лока: `FramebufferWriter::with_info` не
    pub fn replace(&self, writer: FramebufferWriter) {
        *self.inner.lock() = Some(writer);
    }

    /// Погасить писателя (задача сессии вышла).
    pub fn replace_none(&self) {
        *self.inner.lock() = None;
    }

    pub fn init(&self) {
        if self.inner.lock().is_some() {
            return;
        }
        // Build the writer OUTSIDE the lock: `FramebufferWriter::new()` logs via
        // the facade, which fans out to this same console and re-locks
        // `self.inner`. Holding the lock across new()/logging would deadlock the
        let writer = FramebufferWriter::new();
        let succeeded = writer.is_some();
        {
            let mut guard = self.inner.lock();
            if guard.is_some() {
                return;
            }
            *guard = writer;
        }
        if succeeded {
            crate::info!("Framebuffer writer initialized successfully");
        } else {
            crate::warn!("Framebuffer writer failed to initialize");
        }
    }

    pub fn write_fmt(&self, args: fmt::Arguments) {
        use core::fmt::Write;
        if let Some(ref mut writer) = *self.inner.lock() {
            let _ = writer.write_fmt(args);
        }
    }

    /// Write formatted arguments and push the result to the device.
    pub fn write_fmt_now(&self, args: fmt::Arguments) {
        self.write_fmt(args);
        self.flush();
    }

    pub fn clear(&self) {
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.clear();
        }
    }

    /// Whether a framebuffer is attached, i.e. whether anything drawn here can
    /// waiting for input must know to skip itself.
    pub fn is_ready(&self) -> bool {
        self.inner.lock().is_some()
    }

    /// Sets the framebuffer foreground (glyph) color, locking the inner writer.
    pub fn set_fg_color(&self, color: u32) {
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.set_fg_color(color);
        }
    }

    /// Sets the background colour (see [`FramebufferWriter::set_bg_color`]).
    pub fn set_bg_color(&self, color: u32) {
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.set_bg_color(color);
        }
    }

    /// The console's current foreground and background colours.
    /// The VT emulator draws its own cells, so it must start from the *current*
    pub fn colors(&self) -> (u32, u32) {
        self.inner
            .lock()
            .as_ref()
            .map(|w| (w.fg_color, w.bg_color))
            .unwrap_or((DEFAULT_FG, DEFAULT_BG))
    }

    /// Move the text cursor to cell `(col, row)`, as if the console had printed
    pub fn set_cursor_cell(&self, col: usize, row: usize) {
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.set_cursor(col, row);
        }
    }

    /// Makes the console paint glyphs only (see [`FramebufferWriter::opaque_bg`]).
    pub fn set_opaque_bg(&self, opaque: bool) {
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.set_opaque_bg(opaque);
        }
    }

    /// Sets the status-bar strip colours.
    pub fn set_status_colors(&self, bg: u32, fg: u32) {
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.set_status_colors(bg, fg);
        }
    }

    /// Redraw the retained grid into the shadow buffer (see
    pub fn repaint_grid(&self) {
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.repaint_grid();
        }
    }

    /// Run `f` with exclusive access to the raw [`FramebufferWriter`], returning
    /// cursor: locking once per logical operation avoids re-locking per pixel.
    /// The lock disables interrupts while held, so the closure must not block
    /// or log (logging re-locks this same console and would deadlock).
    pub fn with<R>(&self, f: impl FnOnce(&mut FramebufferWriter) -> R) -> Option<R> {
        self.inner.lock().as_mut().map(f)
    }

    /// Framebuffer dimensions, or `(0, 0)` if uninitialized.
    pub fn dimensions(&self) -> (usize, usize) {
        self.inner
            .lock()
            .as_ref()
            .map(|w| w.dimensions())
            .unwrap_or((0, 0))
    }

    /// Repaint the bottom status bar via the locked writer.
    pub fn draw_status_bar(&self, left: &str, right: &str) {
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.draw_status_bar(left, right);
        }
    }

    /// Copy one row of the text grid into `out`, as `[from_col, to_col)`.
    pub fn read_row(&self, row: usize, from_col: usize, to_col: usize) -> alloc::string::String {
        let mut out = alloc::string::String::new();
        if let Some(writer) = self.inner.lock().as_ref() {
            writer.row_text(row, from_col, to_col, &mut out);
        }
        out
    }

    /// Paint cell `(col, row)` as selected — or restore it when `accent` is `None`.
    ///
    /// Selection is a **background-only wash**: the cell's own background is
    /// mixed toward `accent` ([`crate::drivers::cell_wash::wash_color`]) and the
    /// glyph is drawn in the exact colour the model recorded for it. Filling the
    /// cell with one flat selection colour (the previous `fg`/`bg` pair)
    /// destroyed precisely what a selection must preserve: fastfetch's logo is
    /// coloured `#` glyphs and its palette strip is ANSI *backgrounds*, so a flat
    /// fill turned the logo into dark blocks and the strip into one bar.
    ///
    /// It restores from the model in both directions — glyph, foreground **and**
    /// background — so clearing a selection returns each cell to its own colours
    /// instead of to a console default.
    pub fn paint_cell_selected(&self, col: usize, row: usize, accent: Option<u32>) {
        if let Some(ref mut writer) = *self.inner.lock() {
            let (max_cols, max_rows) = writer.text_grid();
            if col >= max_cols || row >= max_rows {
                return;
            }
            let ch = writer.cell_glyph(col, row);
            // Foreground is never touched: this is the whole fix.
            let fg = writer.cell_fg(col, row);
            let bg = writer.cell_bg(col, row);
            let bg = match accent {
                Some(accent) => super::cell_wash::wash_color(bg, accent),
                None => bg,
            };
            // A selection overlay really does want the cell filled — with the
            // washed (or restored) background, not a constant.
            let (width, flags) = writer.cell_geometry(col, row);
            writer.paint_cell_with_bg(col, row, ch, fg, bg, true, width, flags);
        }
    }

    /// Codepoint, colours and geometry recorded for cell `(col, row)`, or
    /// `None` when the console is not initialized or the cell is outside the
    /// grid. See [`FramebufferWriter::cell_model`].
    pub fn cell_model(&self, col: usize, row: usize) -> Option<TextCell> {
        self.inner
            .lock()
            .as_ref()
            .and_then(|w| w.cell_model(col, row))
    }

    /// Push the changed rectangle of the shadow buffer to the framebuffer.
    pub fn flush(&self) {
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.flush();
        }
    }

    /// Scroll the console view by `delta` rows (positive = older). See
    pub fn scroll_view(&self, delta: i32) -> bool {
        self.inner
            .lock()
            .as_mut()
            .map(|w| w.scroll_view(delta))
            .unwrap_or(false)
    }

    /// Return the console view to the live bottom, repainting the live grid.
    pub fn scroll_reset(&self) -> bool {
        self.inner
            .lock()
            .as_mut()
            .map(|w| w.scroll_reset())
            .unwrap_or(false)
    }

    /// `(view offset, retained history rows)`, or `(0, 0)` before initialization.
    pub fn scroll_state(&self) -> (usize, usize) {
        self.inner
            .lock()
            .as_ref()
            .map(|w| w.scroll_state())
            .unwrap_or((0, 0))
    }

    /// Top visible history row text while scrolled (diagnostics).
    pub fn scroll_top_text(&self) -> Option<alloc::string::String> {
        self.inner.lock().as_ref().and_then(|w| w.scroll_top_text())
    }

    /// The console's current text cursor cell as `(col, row)`, or `None` when the
    pub fn cursor_cell(&self) -> Option<(usize, usize)> {
        self.inner.lock().as_ref().map(|w| w.cursor_cell())
    }

    /// The text grid as `(cols, rows)`, or `(0, 0)` when uninitialized.
    pub fn text_grid(&self) -> (usize, usize) {
        self.inner
            .lock()
            .as_ref()
            .map(|w| w.text_grid())
            .unwrap_or((0, 0))
    }

    /// Draw a blinking caret, restoring the underlying glyph and colours on hide.
    pub fn paint_caret(&self, col: usize, row: usize, visible: bool, color: u32, height: usize) {
        if visible {
            self.with(|writer| writer.paint_cell_bar(col, row, color, height));
        } else {
            self.paint_cell_selected(col, row, None);
        }
    }
}

impl crate::drivers::Console for FbWriter {
    fn write_str(&self, s: &str) {
        // Lock the inner writer and route the string through the existing
        if let Some(ref mut writer) = *self.inner.lock() {
            writer.write_string(s);
            // A line end is the natural frame boundary of a scrolling console
            if s.contains('\n') {
                writer.flush();
            }
        }
    }
}

/// Писатели консолей: `[0]` — boot/shell-консоль на scanout, `[i >= 1]` —
static WRITERS: [FbWriter; crate::drivers::session_route::MAX_SESSIONS] =
    [const { FbWriter::new() }; crate::drivers::session_route::MAX_SESSIONS];

/// Писатель текущей задачи.
pub fn writer_for_current() -> &'static FbWriter {
    writer_for(crate::drivers::session::current())
}

/// Писатель конкретной сессии (`0` — boot).
pub fn writer_for(session: usize) -> &'static FbWriter {
    let index = if session < WRITERS.len() { session } else { 0 };
    &WRITERS[index]
}

pub fn init() {
    WRITERS[0].init();
}

/// Только физическая консоль. У окон свой указатель у композитора.
pub(super) fn move_pointer(x: usize, y: usize) {
    let _ = writer_for(super::session_route::BOOT_SESSION).with(|fb| fb.move_pointer(x, y));
}

/// Поднять offscreen-консоль сессии `session >= 1`.
/// Геометрия берётся у boot-экрана (окно имеет размер экрана по контракту
pub fn init_session(session: usize) -> bool {
    if session == crate::drivers::session_route::BOOT_SESSION
        || session >= crate::drivers::session_route::MAX_SESSIONS
    {
        return false;
    }
    let Some(info) = boot_info() else {
        return false;
    };
    let Some(geometry) = super::offscreen::alloc(
        session,
        info.width as usize,
        info.height as usize,
        // `FbInfo.bpp` — БИТЫ (32); геометрия поверхности считает БАЙТЫ на
        (info.bpp / 8) as usize,
    ) else {
        return false;
    };
    // Поверхность обязана иметь ту же раскладку, что писатель: никакого
    let offscreen_info = FbInfo {
        phys: 0,
        smem_len: geometry.total_bytes as u64,
        width: geometry.width as u32,
        height: geometry.height as u32,
        pitch: geometry.stride as u32,
        bpp: 32,
        red_offset: info.red_offset,
        red_length: info.red_length,
        green_offset: info.green_offset,
        green_length: info.green_length,
        blue_offset: info.blue_offset,
        blue_length: info.blue_length,
        transp_offset: 0,
        transp_length: 0,
    };
    super::offscreen::clear(session);
    writer_for(session).replace(FramebufferWriter::with_info(
        offscreen_info,
        FbTarget::Offscreen(session),
        0,
    ));
    true
}

/// Погасить писателя сессии (задача вышла / окно закрыто).
/// mmap-отображения клиента (контракт `vtfb1` — кадры не возвращаются в PMM,
pub fn reset_session(session: usize) {
    if session == crate::drivers::session_route::BOOT_SESSION
        || session >= crate::drivers::session_route::MAX_SESSIONS
    {
        return;
    }
    writer_for(session).replace_none();
}

/// Геометрия boot-экрана (не зависит от текущей задачи).
pub fn boot_info() -> Option<FbInfo> {
    WRITERS[0].with(|w| w.info())
}

/// Accessor returning the framebuffer [`Console`](crate::drivers::Console) handle
pub fn console() -> &'static FbWriter {
    writer_for_current()
}

/// Whether the framebuffer console of the current task can display anything yet.
pub fn is_initialized() -> bool {
    writer_for_current().is_ready()
}

pub fn _print(args: fmt::Arguments) {
    // Push on every explicit print: callers of `fb_print!` are reacting to
    writer_for_current().write_fmt_now(args);
}

pub fn clear_screen() {
    writer_for_current().clear();
    writer_for_current().flush();
}

/// Push the shadow buffer's changed rectangle to the framebuffer.
/// callers must flush once at the end of a repaint.
pub fn flush() {
    writer_for_current().flush();
}

/// Sets the framebuffer foreground (glyph) color via the global writer.
pub fn set_fg_color(color: u32) {
    writer_for_current().set_fg_color(color);
}

/// Sets the console background colour (unlit glyph pixels and the `clear` fill).
pub fn set_bg_color(color: u32) {
    writer_for_current().set_bg_color(color);
}

/// Makes the console paint glyphs only, leaving the pixels behind them alone.
pub fn set_opaque_bg(opaque: bool) {
    writer_for_current().set_opaque_bg(opaque);
}

/// Sets the status-bar strip colours via the global writer.
pub fn set_status_colors(bg: u32, fg: u32) {
    writer_for_current().set_status_colors(bg, fg);
}

/// Redraw the retained text grid into the shadow buffer and push it out.
pub fn repaint_grid() {
    writer_for_current().repaint_grid();
    writer_for_current().flush();
}

/// Framebuffer dimensions in pixels via the current task's writer, `(0, 0)` if
pub fn dimensions() -> (usize, usize) {
    writer_for_current().dimensions()
}

/// Геометрия поверхности конкретной сессии (не зависит от текущей задачи).
pub fn dimensions_for(session: usize) -> (usize, usize) {
    writer_for(session).dimensions()
}

/// Геометрия Limine-фреймбуфера для `/dev/fb0`; `None` на serial-only boot.
pub fn fb_info() -> Option<FbInfo> {
    // Всегда boot-экземпляр: `/dev/fb0` — это scanout, и его геометрия не
    boot_info()
}

/// Снимок живой текстовой сетки для `/dev/vtconsole0`; `None` на serial-only
pub fn text_snapshot() -> Option<TextSnapshot> {
    // Всегда boot-экземпляр: `vtconsole0` — снимок единственной kernel-консоли.
    WRITERS[0].with(|w| w.text_snapshot())
}

/// The console's current foreground and background colours (see
pub fn colors() -> (u32, u32) {
    writer_for_current().colors()
}

/// The console's current text cursor cell, or `None` when serial-only.
pub fn cursor_cell() -> Option<(usize, usize)> {
    writer_for_current().cursor_cell()
}

/// Place the console's text cursor at a cell (see [`FbWriter::set_cursor_cell`]).
pub fn set_cursor_cell(col: usize, row: usize) {
    writer_for_current().set_cursor_cell(col, row);
}

/// Run `f` with exclusive raw access to the framebuffer. See
pub fn with<R>(f: impl FnOnce(&mut FramebufferWriter) -> R) -> Option<R> {
    writer_for_current().with(f)
}

/// Repaint the bottom status bar with left/right aligned text.
pub fn draw_status_bar(left: &str, right: &str) {
    writer_for_current().draw_status_bar(left, right);
}

/// Scroll the console view by `delta` rows (positive = older text); returns
pub fn scroll_view(delta: i32) -> bool {
    writer_for_current().scroll_view(delta)
}

/// Return the console view to the live bottom; returns whether it moved.
pub fn scroll_reset() -> bool {
    writer_for_current().scroll_reset()
}

/// `(view offset, retained history rows)` for the status bar and diagnostics.
pub fn scroll_state() -> (usize, usize) {
    writer_for_current().scroll_state()
}

/// Text of the top visible history row while scrolled (diagnostics only).
pub fn scroll_top_text() -> Option<alloc::string::String> {
    writer_for_current().scroll_top_text()
}

#[macro_export]
macro_rules! fb_print {
    ($($arg:tt)*) => ($crate::drivers::framebuffer::_print(format_args!($($arg)*)));
}

#[macro_export]
macro_rules! fb_println {
    () => ($crate::fb_print!("\n"));
    ($($arg:tt)*) => ($crate::fb_print!("{}\n", format_args!($($arg)*)));
}

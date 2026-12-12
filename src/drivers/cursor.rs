// drivers/cursor.rs — программный курсор мыши (оверлей framebuffer)
// Контракт порядка (важен, когда под курсором рисует кто-то ещё, например
// Контракт flush: консоль framebuffer рисует в RAM shadow-буфер, так что стрелка
// на экране, только если её пиксели отправлены на устройство. Курсор владеет

use crate::drivers::framebuffer;
use crate::sync::spinlock::Spinlock;

const CURSOR_W: usize = 12;
const CURSOR_H: usize = 19;

const BORDER: u32 = 0x000000;
const FILL: u32 = 0xFFFFFF;

/// Форма стрелки: `#` = чёрная граница, `o` = белая заливка, пробел = прозрачно.
static ARROW: [&str; CURSOR_H] = [
    "#",
    "##",
    "#o#",
    "#oo#",
    "#ooo#",
    "#oooo#",
    "#ooooo#",
    "#oooooo#",
    "#ooooooo#",
    "#oooooooo#",
    "#ooooo#####",
    "#oo#oo#",
    "#o# #oo#",
    "##  #oo#",
    "#    #oo#",
    "      #oo#",
    "      #oo#",
    "       #o#",
    "       ##",
];

struct CursorState {
    x: usize,
    y: usize,
    visible: bool,
    have_saved: bool,
    saved: [u32; CURSOR_W * CURSOR_H],
}

/// Состояние курсора **на консоль**: `[0]` — boot/shell, `[i >= 1]` — окно.
/// контракт save/restore: `hide()` одного писателя восстановил бы пиксели,
static CURSORS: [Spinlock<CursorState>; crate::drivers::session_route::MAX_SESSIONS] = [const {
    Spinlock::new(CursorState {
        x: 0,
        y: 0,
        visible: false,
        have_saved: false,
        saved: [0; CURSOR_W * CURSOR_H],
    })
};
    crate::drivers::session_route::MAX_SESSIONS];

/// Состояние курсора текущей консольной сессии.
fn state() -> &'static Spinlock<CursorState> {
    let session = crate::drivers::session::current();
    &CURSORS[if session < CURSORS.len() { session } else { 0 }]
}

/// Реальный ли это экран: курсор окна не рисуется.
fn draws_pointer() -> bool {
    crate::drivers::session::current() == crate::drivers::session_route::BOOT_SESSION
}

/// Restore the background under the cursor (if drawn) and mark it hidden.
pub fn hide() {
    // В окне стрелку рисует композитор, а не offscreen-поверхность.
    if !draws_pointer() {
        return;
    }
    let mut c = state().lock();
    if !c.have_saved {
        c.visible = false;
        return;
    }
    let (x, y, saved) = (c.x, c.y, c.saved);
    framebuffer::with(|fb| {
        fb.set_quiet(true);
        fb.blit(x, y, CURSOR_W, CURSOR_H, &saved, CURSOR_W);
        // The device still shows the arrow until these restored pixels are pushed.
        fb.flush_rect(x, y, CURSOR_W, CURSOR_H);
        fb.set_quiet(false);
    });
    c.have_saved = false;
    c.visible = false;
}

/// Draw the arrow at `(x, y)` into the shadow buffer as ordinary frame content.
pub fn place_deferred(x: usize, y: usize) {
    if !draws_pointer() {
        return;
    }
    let (fw, fh) = framebuffer::dimensions();
    if fw == 0 {
        return;
    }
    let nx = x.min(fw.saturating_sub(1));
    let ny = y.min(fh.saturating_sub(1));
    let mut c = state().lock();
    let mut new_saved = [0u32; CURSOR_W * CURSOR_H];
    framebuffer::with(|fb| {
        for row in 0..CURSOR_H {
            for col in 0..CURSOR_W {
                new_saved[row * CURSOR_W + col] = fb.get_pixel(nx + col, ny + row);
            }
        }
        draw_arrow(fb, nx, ny);
    });
    c.x = nx;
    c.y = ny;
    c.saved = new_saved;
    c.have_saved = true;
    c.visible = true;
}

/// [`place_deferred`] at the cursor's last known coordinates.
pub fn place_here_deferred() {
    let (x, y) = {
        let c = state().lock();
        (c.x, c.y)
    };
    place_deferred(x, y);
}

/// Redraw the arrow at its last known position.
/// take the arrow down for a frame and must put it back on top of the finished
pub fn show() {
    let (x, y) = {
        let c = state().lock();
        (c.x, c.y)
    };
    move_to(x, y);
}

/// Hide the arrow *without* pushing the restored pixels right away.
pub fn hide_deferred() {
    if !draws_pointer() {
        return;
    }
    let mut c = state().lock();
    if !c.have_saved {
        c.visible = false;
        return;
    }
    let (x, y, saved) = (c.x, c.y, c.saved);
    // Not quiet: this is ordinary frame content now, so the frame flush carries it.
    framebuffer::with(|fb| fb.blit(x, y, CURSOR_W, CURSOR_H, &saved, CURSOR_W));
    c.have_saved = false;
    c.visible = false;
}

/// Re-capture the background and draw the arrow at its last known position.
pub fn redraw() {
    {
        let mut c = state().lock();
        c.have_saved = false;
    }
    show();
}

/// Move the cursor to `(x, y)`: restore the old background, capture the new
pub fn move_to(x: usize, y: usize) {
    if !draws_pointer() {
        return;
    }
    let (fw, fh) = framebuffer::dimensions();
    if fw == 0 {
        return;
    }
    let nx = x.min(fw.saturating_sub(1));
    let ny = y.min(fh.saturating_sub(1));

    let mut c = state().lock();
    // Idempotent: the shell calls this on every wake-up (once per timer tick),
    if c.have_saved && c.x == nx && c.y == ny {
        c.visible = true;
        return;
    }
    let (ox, oy, had) = (c.x, c.y, c.have_saved);
    let old_saved = c.saved;
    let mut new_saved = [0u32; CURSOR_W * CURSOR_H];

    framebuffer::with(|fb| {
        fb.set_quiet(true);
        // 1) Restore the previous location.
        if had {
            fb.blit(ox, oy, CURSOR_W, CURSOR_H, &old_saved, CURSOR_W);
            fb.flush_rect(ox, oy, CURSOR_W, CURSOR_H);
        }
        // 2) Capture the background at the new location.
        for row in 0..CURSOR_H {
            for col in 0..CURSOR_W {
                new_saved[row * CURSOR_W + col] = fb.get_pixel(nx + col, ny + row);
            }
        }
        // 3) Draw the arrow over the new location and push that rectangle.
        draw_arrow(fb, nx, ny);
        fb.flush_rect(nx, ny, CURSOR_W, CURSOR_H);
        fb.set_quiet(false);
    });

    c.x = nx;
    c.y = ny;
    c.saved = new_saved;
    c.have_saved = true;
    c.visible = true;
}

fn draw_arrow(fb: &mut framebuffer::FramebufferWriter, x: usize, y: usize) {
    for (row, line) in ARROW.iter().enumerate() {
        for (col, ch) in line.bytes().enumerate() {
            match ch {
                b'#' => fb.set_pixel(x + col, y + row, BORDER),
                b'o' => fb.set_pixel(x + col, y + row, FILL),
                _ => {}
            }
        }
    }
}

// ─── cursor-safe text output ─────────────────────────────────────

struct TextGuard {
    depth: usize,
    redraw: bool,
}

static TEXT_GUARDS: [Spinlock<TextGuard>; crate::drivers::session_route::MAX_SESSIONS] = [const {
    Spinlock::new(TextGuard {
        depth: 0,
        redraw: false,
    })
};
    crate::drivers::session_route::MAX_SESSIONS];

/// Глубина text_begin/text_end текущей консольной сессии.
fn guard_state() -> &'static Spinlock<TextGuard> {
    let session = crate::drivers::session::current();
    &TEXT_GUARDS[if session < TEXT_GUARDS.len() {
        session
    } else {
        0
    }]
}

/// Begin a console text write: on the outermost call, hide the arrow when it
/// is currently visible (remembering that it must come back).
pub fn text_begin() {
    let need_hide = {
        let mut g = guard_state().lock();
        g.depth += 1;
        if g.depth == 1 {
            let visible = state().lock().visible;
            g.redraw = visible;
            visible
        } else {
            false
        }
    };
    if need_hide {
        hide();
    }
}

/// End a console text write: on the outermost call, redraw the arrow at its
pub fn text_end() {
    let redraw_at = {
        let mut g = guard_state().lock();
        g.depth = g.depth.saturating_sub(1);
        if g.depth == 0 && g.redraw {
            g.redraw = false;
            let c = state().lock();
            Some((c.x, c.y))
        } else {
            None
        }
    };
    if let Some((x, y)) = redraw_at {
        move_to(x, y);
    }
}

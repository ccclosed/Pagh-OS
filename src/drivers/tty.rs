//! Kernel-side состояние управляющего терминала: **на каждую консольную сессию**.
//! Чистая модель решения (какая группа владеет, что делает фоновый доступ, как
//! * владеет спинлоками на сессию: foreground pgid + `TOSTOP` + `winsize`;
//! * резолвит «владельца ещё нет» в собственную группу shell этой сессии

use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::x86_64::linux::errno::Errno;
use crate::arch::x86_64::linux::signal;
use crate::arch::x86_64::linux::signal_frame::{SIGTTIN, SIGTTOU, SIGWINCH};
use crate::arch::x86_64::linux::tty::{
    surface_winsize, winsize_changed, TtyAccess, TtyJobControl, TtyVerdict, Winsize,
};
use crate::drivers::session_route::{BOOT_SESSION, MAX_SESSIONS};
use crate::sync::spinlock::Spinlock;

/// The terminal has no explicit owner until the shell claims it. The boot shell
const SHELL_PGID_DEFAULT: u64 = 1;

/// Foreground pgid `0` means "not claimed yet": [`foreground_pgid`] resolves it
const UNOWNED: u64 = 0;

/// Состояние job-control каждой консольной сессии: foreground pgid + `TOSTOP`.
static TTY: [Spinlock<TtyJobControl>; MAX_SESSIONS] =
    [const { Spinlock::new(TtyJobControl::new(UNOWNED, false)) }; MAX_SESSIONS];

/// Собственная группа процессов kernel-shell каждой сессии (владелец по
static SHELL_PGIDS: [AtomicU64; MAX_SESSIONS] = [const { AtomicU64::new(0) }; MAX_SESSIONS];

/// `winsize` каждой сессии; `None` — клиент ещё не присылал `TIOCSWINSZ`, и
static WINSIZES: [Spinlock<Option<Winsize>>; MAX_SESSIONS] =
    [const { Spinlock::new(None) }; MAX_SESSIONS];

fn slot(session: usize) -> usize {
    if session < MAX_SESSIONS {
        session
    } else {
        BOOT_SESSION
    }
}

/// `winsize` по умолчанию для сессии: живая геометрия ЕЁ консоли.
fn default_winsize(session: usize) -> Winsize {
    if session == BOOT_SESSION {
        let (cols, rows) = crate::drivers::vt::dimensions();
        return Winsize {
            rows,
            cols,
            xpixel: 0,
            ypixel: 0,
        };
    }
    let (width, height) = crate::drivers::framebuffer::writer_for(session).dimensions();
    if width == 0 || height == 0 {
        // Поверхность ещё не поднята: не выдумывать чужой размер.
        let (cols, rows) = crate::drivers::vt::dimensions();
        return Winsize {
            rows,
            cols,
            xpixel: 0,
            ypixel: 0,
        };
    }
    // Как VT: последняя строка занята status bar, поэтому текст занимает
    let content_height = height.saturating_sub(crate::drivers::framebuffer::STATUS_BAR_HEIGHT);
    surface_winsize(
        width,
        content_height,
        crate::drivers::framebuffer::CHAR_WIDTH,
        crate::drivers::framebuffer::CHAR_HEIGHT,
    )
}

/// Record the shell's process group for `session` and, if that terminal has no
pub fn init_shell_for(session: usize, pgid: u64) {
    if pgid == 0 {
        return;
    }
    let s = slot(session);
    SHELL_PGIDS[s].store(pgid, Ordering::Relaxed);
    let mut tty = TTY[s].lock();
    if tty.foreground() == UNOWNED {
        tty.set_foreground(pgid);
        crate::info!("[tty] session {}: shell pgid {} owns the terminal", s, pgid);
    }
}

/// The kernel shell's process group of `session` (the value `lxrun` restores).
pub fn shell_pgid_for(session: usize) -> u64 {
    let s = slot(session);
    let stored = SHELL_PGIDS[s].load(Ordering::Relaxed);
    if stored != 0 {
        return stored;
    }
    if s == BOOT_SESSION {
        return SHELL_PGID_DEFAULT;
    }
    // Окно: владелец сессии — его shell-задача; до её первого тика — 1.
    let owner = crate::drivers::session::owner(s);
    if owner == 0 {
        SHELL_PGID_DEFAULT
    } else {
        owner
    }
}

/// [`shell_pgid_for`] для boot-консоли.
pub fn shell_pgid() -> u64 {
    shell_pgid_for(BOOT_SESSION)
}

/// The process group that currently owns the terminal of `session`
pub fn foreground_pgid_for(session: usize) -> u64 {
    let s = slot(session);
    let fg = TTY[s].lock().foreground();
    if fg == UNOWNED {
        shell_pgid_for(s)
    } else {
        fg
    }
}

/// [`foreground_pgid_for`] для boot-консоли.
pub fn foreground_pgid() -> u64 {
    foreground_pgid_for(BOOT_SESSION)
}

/// Hand the terminal of `session` to `pgid` (`tcsetpgrp`). Validation of the
pub fn set_foreground_pgid_for(session: usize, pgid: u64) {
    let s = slot(session);
    let old = {
        let mut tty = TTY[s].lock();
        let old = tty.foreground();
        tty.set_foreground(pgid);
        old
    };
    if old != pgid {
        // Handoff evidence for live-QEMU runs; the value names the SESSION, so a
        crate::info!("[tty] session {}: foreground pgid {} -> {}", s, old, pgid);
    }
}

/// [`set_foreground_pgid_for`] для boot-консоли.
pub fn set_foreground_pgid(pgid: u64) {
    set_foreground_pgid_for(BOOT_SESSION, pgid);
}

/// Give the terminal of `session` back to its shell (the foreground job is gone
pub fn restore_shell_foreground_for(session: usize) {
    set_foreground_pgid_for(session, shell_pgid_for(session));
}

/// Whether background terminal writes stop their writer (`TOSTOP`) on `session`.
pub fn tostop_for(session: usize) -> bool {
    TTY[slot(session)].lock().tostop()
}

/// [`tostop_for`] для boot-консоли.
pub fn tostop() -> bool {
    tostop_for(BOOT_SESSION)
}

/// Apply the `TOSTOP` bit from a `TCSETS` `c_lflag` image for `session`.
pub fn set_tostop_for(session: usize, on: bool) {
    TTY[slot(session)].lock().set_tostop(on);
}

/// [`set_tostop_for`] для boot-консоли.
pub fn set_tostop(on: bool) {
    set_tostop_for(BOOT_SESSION, on);
}

/// Текущий `winsize` сессии: явно присланный клиентом или выведенный из
pub fn winsize_for(session: usize) -> Winsize {
    let s = slot(session);
    if let Some(ws) = *WINSIZES[s].lock() {
        return ws;
    }
    default_winsize(s)
}

/// Применить `TIOCSWINSZ` для `session`.
pub fn set_winsize_for(session: usize, ws: Winsize) -> bool {
    let s = slot(session);
    let old = winsize_for(s);
    let changed = winsize_changed(&old, &ws);
    *WINSIZES[s].lock() = Some(ws);
    if !changed {
        return false;
    }
    // Снимок fg под локом tty, доставка — после: не держать два лока сразу.
    let fg = foreground_pgid_for(s);
    crate::info!(
        "[tty] session {} winsize {}x{} -> {}x{}, SIGWINCH to pgid {}",
        s,
        old.cols,
        old.rows,
        ws.cols,
        ws.rows,
        fg
    );
    if fg != 0 {
        // `SIGWINCH` по умолчанию игнорируется; программа с обработчиком
        let _ = signal::send_signal_to_pgid_all(fg, SIGWINCH);
    }
    true
}

/// [`set_winsize_for`] для boot-консоли (совместимая точка входа).
pub fn set_winsize(ws: Winsize) -> bool {
    set_winsize_for(BOOT_SESSION, ws)
}

/// Забыть терминальное состояние сессии (выход/переоткрытие окна).
/// заявлено»: новая сессия в том же слоте обязана начать с чистого терминала, а
pub fn reset_session(session: usize) {
    if session == BOOT_SESSION {
        return;
    }
    let s = slot(session);
    *TTY[s].lock() = TtyJobControl::new(UNOWNED, false);
    SHELL_PGIDS[s].store(0, Ordering::Relaxed);
    *WINSIZES[s].lock() = None;
    crate::drivers::ps2_kbd::set_fg_pid(s, 0);
    crate::drivers::ps2_kbd::set_ctrl_c(s, false);
    crate::drivers::ps2_kbd::set_ctrl_z(s, false);
    crate::shell::keys::clear_latches_for_session(s);
}

/// Terminal access control for the CURRENT process, against the terminal of the
pub fn check_access(kind: TtyAccess) -> Result<(), Errno> {
    let Some((pgid, is_job)) = crate::task::compat::with_current_compat(|cs| (cs.pgid, cs.tty_job))
    else {
        return Ok(());
    };
    if !is_job {
        return Ok(());
    }
    // Сессия — свойство задачи (владелец/привязка), поэтому фоновый ребёнок окна
    let session = crate::drivers::session::current();
    let (verdict, fg) = {
        // Snapshot under the session's tty lock, then release it before touching
        // kernel locks at once).
        let state = *TTY[slot(session)].lock();
        let fg = if state.foreground() == UNOWNED {
            shell_pgid_for(session)
        } else {
            state.foreground()
        };
        (
            TtyJobControl::new(fg, state.tostop()).access(pgid, kind),
            fg,
        )
    };
    match verdict {
        TtyVerdict::Allow => Ok(()),
        TtyVerdict::Background(sig) => {
            let (what, name) = if sig == SIGTTIN {
                ("read", "SIGTTIN")
            } else if sig == SIGTTOU {
                ("write", "SIGTTOU")
            } else {
                ("access", "stop signal")
            };
            crate::info!(
                "[tty] session {}: background {} by pgid {} (foreground {}) -> {} + EINTR",
                session,
                what,
                pgid,
                fg,
                name
            );
            let _ = signal::send_signal_to_pgid_all(pgid, sig);
            Err(Errno::EINTR)
        }
    }
}

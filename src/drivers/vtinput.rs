//! `/dev/vtinput`: VT-байты терминала → вход kernel-shell.
//! # Владелец клавиатуры (дедупликация)
//! userspace-процесса защёлкивает его как **владельца клавиатуры**
//! ([`client_active`]): пока владелец жив, `ps2_kbd` отдаёт физический байт

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::vt_keys::KeyParser;
use crate::sync::spinlock::Spinlock;

/// Декодеры VT-байтов по сессиям: `[0]` — boot-консоль, `[i >= 1]` — окно.
static PARSERS: [Spinlock<KeyParser>; crate::drivers::session_route::MAX_SESSIONS] =
    [const { Spinlock::new(KeyParser::new()) }; crate::drivers::session_route::MAX_SESSIONS];

fn parser_for(session: usize) -> &'static Spinlock<KeyParser> {
    &PARSERS[if session < PARSERS.len() { session } else { 0 }]
}

/// Забыть состояние ввода сессии (выход/переоткрытие окна).
/// Имя и смысл совпадают с `reset_session` из #167: недособранная

/// `ioctl(fd, VTINPUT_SET_FOCUS, on)` — окно сообщает ядру, что композитор
/// клавиши через `/dev/vtinput{N}`, поэтому прямой путь в boot-shell обязан
pub const VTINPUT_SET_FOCUS: u64 = 0x4710;

/// Фокус клавиатуры по сессиям: `[0]` не используется.
static FOCUS: [AtomicBool; crate::drivers::session_route::MAX_SESSIONS] =
    [const { AtomicBool::new(false) }; crate::drivers::session_route::MAX_SESSIONS];

/// Запомнить фокус окна (`on == false` — композитор забрал клавиатуру).
pub fn set_focus(session: usize, on: bool) {
    if session == crate::drivers::session_route::BOOT_SESSION || session >= FOCUS.len() {
        return;
    }
    FOCUS[session].store(on, Ordering::Relaxed);
    // #172 защёлкивает физическую клавиатуру на окне, чтобы IRQ-трекинг
    if on {
        claim_client(session);
    } else {
        release_client(session);
    }
}

/// Защёлкнуть владельцем клавиатуры клиента слота (если он известен и жив).
fn claim_client(session: usize) {
    let pid = crate::drivers::session::open_client(session);
    if pid != 0 && crate::task::compat::compat_exists(pid) {
        CLIENT_PID.store(pid, Ordering::Relaxed);
        CLIENT_ACTIVE.store(true, Ordering::Relaxed);
    }
}

/// Снять защёлку, если она принадлежит клиенту этого слота.
fn release_client(session: usize) {
    let pid = crate::drivers::session::open_client(session);
    if pid != 0 && CLIENT_PID.load(Ordering::Relaxed) == pid {
        CLIENT_ACTIVE.store(false, Ordering::Relaxed);
        CLIENT_PID.store(0, Ordering::Relaxed);
    }
}

/// Есть ли сейчас сфокусированное терминальное окно с живой сессией.
/// фокус умершего клиента не должен навсегда «съесть» клавиатуру boot-shell,
pub fn session_focused() -> bool {
    for (session, flag) in FOCUS.iter().enumerate().skip(1) {
        if flag.load(Ordering::Relaxed) && crate::drivers::session::live(session) {
            return true;
        }
    }
    false
}

/// Забыть состояние сессии (выход/переоткрытие окна): фокус и недособранная
pub fn reset_session(session: usize) {
    if session == crate::drivers::session_route::BOOT_SESSION || session >= PARSERS.len() {
        return;
    }
    parser_for(session).lock().reset();
    crate::drivers::ps2_kbd::reset_session(session);
    FOCUS[session].store(false, Ordering::Relaxed);
    release_client(session);
}

/// PID userspace-владельца клавиатуры (последний писавший в `/dev/vtinput`).
static CLIENT_PID: AtomicU64 = AtomicU64::new(0);
/// Быстрый признак для IRQ1 (без локов и без `compat_exists`): физические
/// скан-коды этого владельца уже придут в shell через `vtinput`.
static CLIENT_ACTIVE: AtomicBool = AtomicBool::new(false);
/// Тик последней проверки живости владельца; проверка идёт из shell, не из IRQ.
static LAST_REAP_TICK: AtomicU64 = AtomicU64::new(0);

/// Период проверки живости владельца в тиках (четверть секунды при 1000 Гц).
const REAP_INTERVAL_TICKS: u64 = crate::arch::x86_64::apic::TICK_HZ / 4;

/// Владеет ли сейчас клавиатурой внешний VT-клиент (окно Terminal).
/// спинлок реестра compat, который IRQ трогать не должен).
pub fn client_active() -> bool {
    CLIENT_ACTIVE.load(Ordering::Relaxed)
}

/// Заявить физическую клавиатуру за вызывающим compat-процессом.
/// `/dev/vtinput1`: владение должно начаться с ПЕРВОГО нажатия, а не после него,
/// владельцем не становится.
pub fn claim_keyboard() {
    if crate::task::compat::current_has_compat() {
        note_client(crate::task::scheduler::current_pid());
    }
}

/// Запомнить писавшего как владельца клавиатуры. Вызывается только из
fn note_client(pid: u64) {
    CLIENT_PID.store(pid, Ordering::Relaxed);
    CLIENT_ACTIVE.store(true, Ordering::Relaxed);
}

/// Снять защёлку владельца, если его процесс уже завершился.
/// каждом тике. Пока владелец жив, ничего не меняется; после его смерти прямой
pub fn reap_dead_client() {
    if !client_active() {
        return;
    }
    let now = crate::task::scheduler::ticks();
    let last = LAST_REAP_TICK.load(Ordering::Relaxed);
    if now.wrapping_sub(last) < REAP_INTERVAL_TICKS {
        return;
    }
    LAST_REAP_TICK.store(now, Ordering::Relaxed);
    let pid = CLIENT_PID.load(Ordering::Relaxed);
    if pid == 0 || !crate::task::compat::compat_exists(pid) {
        CLIENT_ACTIVE.store(false, Ordering::Relaxed);
        CLIENT_PID.store(0, Ordering::Relaxed);
    }
}

/// Отдать VT-байты foreground-программе сессии, применив `ISIG`.
/// управляющий терминал обязан превращать `^C`/`^Z`/`^\\` в сигналы, пока
fn deliver_to_job(session: usize, fg: u64, bytes: &[u8]) -> bool {
    use crate::arch::x86_64::linux::signal_frame::{SIGINT, SIGQUIT, SIGTSTP};
    if fg == 0 || !crate::task::compat::compat_exists(fg) {
        return false;
    }
    // Raw-режим (nvim/less) сам разбирает управляющие байты: ISIG снят вместе
    if crate::task::compat::compat_is_raw(fg) {
        crate::arch::x86_64::linux::io_sys::push_stdin_bytes_for(session, bytes);
        return true;
    }
    // Cooked-режим: сигнальные байты — в сигналы (ISIG), остальное — в
    let mut kept = [0u8; 64];
    let mut kept_len = 0usize;
    let mut flush = |bytes: &[u8], session: usize| {
        let mut parser = parser_for(session).lock();
        if session == crate::drivers::session_route::BOOT_SESSION {
            parser.feed(bytes, &mut |scancode| {
                crate::drivers::ps2_kbd::inject_scancode_from_vt(scancode);
            });
        } else {
            parser.feed(bytes, &mut |scancode| {
                crate::drivers::ps2_kbd::push_session_scancode(session, scancode);
            });
        }
    };
    for &byte in bytes {
        match byte {
            0x03 | 0x1A | 0x1C => {
                let sig = if byte == 0x03 {
                    SIGINT
                } else if byte == 0x1A {
                    SIGTSTP
                } else {
                    SIGQUIT
                };
                // Защёлка — чтобы foreground_wait shell'а увидел нажатие и
                if sig == SIGINT {
                    crate::drivers::ps2_kbd::set_ctrl_c(session, true);
                } else if sig == SIGTSTP {
                    crate::drivers::ps2_kbd::set_ctrl_z(session, true);
                }
                if kept_len > 0 {
                    flush(&kept[..kept_len], session);
                    kept_len = 0;
                }
                let pgid = crate::drivers::tty::foreground_pgid_for(session);
                let _ = crate::arch::x86_64::linux::signal::send_signal_to_pgid_all(pgid, sig);
            }
            _ => {
                kept[kept_len] = byte;
                kept_len += 1;
                if kept_len == kept.len() {
                    flush(&kept[..kept_len], session);
                    kept_len = 0;
                }
            }
        }
    }
    if kept_len > 0 {
        flush(&kept[..kept_len], session);
    }
    true
}

/// Перевести VT-байты в скан-коды и разбудить shell. Возвращает `len` — запись
pub fn write(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let session = crate::drivers::session::current();
    // Запись от userspace-процесса означает, что клавиатурой владеет VT-клиент:
    // kernel-контекст (selftest) владельцем не становится.
    if crate::task::compat::current_has_compat() {
        note_client(crate::task::scheduler::current_pid());
    }
    // Пока foreground — Linux-программа (`lxrun`), её stdin читается из
    let session = crate::drivers::session::current();
    let fg = crate::drivers::ps2_kbd::fg_pid(session);
    if deliver_to_job(session, fg, bytes) {
        return bytes.len();
    }
    {
        let mut parser = parser_for(session).lock();
        parser.feed(bytes, &mut |scancode| {
            crate::drivers::ps2_kbd::inject_scancode_from_vt(scancode);
        });
    }
    // `inject_scancode_from_vt` выставляет `has_scancode()`; idle-shell просыпается
    bytes.len()
}

/// Сбросить недособранную ESC-последовательность и защёлку владельца
pub fn reset() {
    for parser in PARSERS.iter() {
        parser.lock().reset();
    }
    CLIENT_ACTIVE.store(false, Ordering::Relaxed);
    CLIENT_PID.store(0, Ordering::Relaxed);
}

/// `/dev/vtinput1`: VT-байты **терминальной сессии** — в её кольцо ввода.
/// 1. **Защёлкивает владельца физической клавиатуры** (`client_active`), как и
pub fn write_session(session: usize, bytes: &[u8]) -> usize {
    if bytes.is_empty() || session == crate::drivers::session_route::BOOT_SESSION {
        return write(bytes);
    }
    // Запись из окна забирает физическую клавиатуру у boot-консоли. Это
    if crate::task::compat::current_has_compat() {
        note_client(crate::task::scheduler::current_pid());
    }
    // Foreground — программа ИМЕННО этой сессии: ввод окна не должен уходить
    // в stdin программы другого окна/ boot-shell'а, а `ISIG` (`^C`/`^Z`) обязан
    let fg = crate::drivers::ps2_kbd::fg_pid(session);
    if deliver_to_job(session, fg, bytes) {
        return bytes.len();
    }
    {
        let mut parser = parser_for(session).lock();
        parser.feed(bytes, &mut |scancode| {
            crate::drivers::ps2_kbd::push_session_scancode(session, scancode);
        });
    }
    bytes.len()
}

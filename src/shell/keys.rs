//! Декодирование сканкодов: `KeyEvent` и state machine расширенных сканкодов
//! Модуль владеет декодированием PS/2 Set 1 для shell. Базовая таблица

/// Декодированное событие клавиатуры.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyEvent {
    Char(char),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
    Up,
    Down,
    PageUp,
    PageDown,
    Tab,
    Escape,
    Ctrl(char),
    Enter,
}

/// Stateful-декодер сканкодов PS/2 Set 1.
#[allow(dead_code)]
/// Ставится любым декодером, увидевшим Ctrl+C (и построчным редактором shell,
pub static CTRL_C_LATCH: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Защёлка Ctrl+Z для foreground-ожидания `lxrun` (тот же путь, что Ctrl+C).
pub static CTRL_Z_LATCH: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Защёлки ^C/^Z по консольным сессиям (индекс 0 — публичные статики выше).
static SESSION_CTRL_C_LATCH: [core::sync::atomic::AtomicBool;
    crate::drivers::session_route::MAX_SESSIONS] = [const { core::sync::atomic::AtomicBool::new(false) };
    crate::drivers::session_route::MAX_SESSIONS];
static SESSION_CTRL_Z_LATCH: [core::sync::atomic::AtomicBool;
    crate::drivers::session_route::MAX_SESSIONS] = [const { core::sync::atomic::AtomicBool::new(false) };
    crate::drivers::session_route::MAX_SESSIONS];

fn latch_slot(session: usize) -> Option<usize> {
    if session != crate::drivers::session_route::BOOT_SESSION
        && session < crate::drivers::session_route::MAX_SESSIONS
    {
        Some(session)
    } else {
        None
    }
}

/// Забрать (и сбросить) защёлку Ctrl+C текущей консольной сессии.
pub fn take_ctrl_c_latch() -> bool {
    let session = crate::drivers::session::current();
    match latch_slot(session) {
        Some(s) => SESSION_CTRL_C_LATCH[s].swap(false, core::sync::atomic::Ordering::Relaxed),
        None => CTRL_C_LATCH.swap(false, core::sync::atomic::Ordering::Relaxed),
    }
}

/// Забрать (и сбросить) защёлку Ctrl+Z текущей консольной сессии.
pub fn take_ctrl_z_latch() -> bool {
    let session = crate::drivers::session::current();
    match latch_slot(session) {
        Some(s) => SESSION_CTRL_Z_LATCH[s].swap(false, core::sync::atomic::Ordering::Relaxed),
        None => CTRL_Z_LATCH.swap(false, core::sync::atomic::Ordering::Relaxed),
    }
}

/// Сбросить обе защёлки текущей консольной сессии (перед передачей терминала
pub fn clear_ctrl_latches() {
    let session = crate::drivers::session::current();
    match latch_slot(session) {
        Some(s) => {
            SESSION_CTRL_C_LATCH[s].store(false, core::sync::atomic::Ordering::Relaxed);
            SESSION_CTRL_Z_LATCH[s].store(false, core::sync::atomic::Ordering::Relaxed);
        }
        None => {
            CTRL_C_LATCH.store(false, core::sync::atomic::Ordering::Relaxed);
            CTRL_Z_LATCH.store(false, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Сбросить обе защёлки указанной сессии (выход/переоткрытие окна).
pub fn clear_latches_for_session(session: usize) {
    match latch_slot(session) {
        Some(s) => {
            SESSION_CTRL_C_LATCH[s].store(false, core::sync::atomic::Ordering::Relaxed);
            SESSION_CTRL_Z_LATCH[s].store(false, core::sync::atomic::Ordering::Relaxed);
        }
        None => {
            CTRL_C_LATCH.store(false, core::sync::atomic::Ordering::Relaxed);
            CTRL_Z_LATCH.store(false, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// Поставить защёлку Ctrl+C текущей сессии (декодер сканкодов).
fn store_ctrl_c_latch() {
    let session = crate::drivers::session::current();
    match latch_slot(session) {
        Some(s) => SESSION_CTRL_C_LATCH[s].store(true, core::sync::atomic::Ordering::Relaxed),
        None => CTRL_C_LATCH.store(true, core::sync::atomic::Ordering::Relaxed),
    }
}

/// Поставить защёлку Ctrl+Z текущей сессии (декодер сканкодов).
fn store_ctrl_z_latch() {
    let session = crate::drivers::session::current();
    match latch_slot(session) {
        Some(s) => SESSION_CTRL_Z_LATCH[s].store(true, core::sync::atomic::Ordering::Relaxed),
        None => CTRL_Z_LATCH.store(true, core::sync::atomic::Ordering::Relaxed),
    }
}

/// Постоянное состояние CapsLock. Декодеры создаются на каждый вызов чтения на
/// пути stdin, так что переключатель должен жить дольше любого экземпляра.
static CAPS_LOCK_STATE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub struct Decoder {
    extended: bool,
    shift: bool,
    ctrl: bool,
    caps: bool,
}

#[allow(dead_code)]
impl Decoder {
    /// Создать свежий decoder без ожидающего префикса и с отпущенным Shift.
    pub fn new() -> Self {
        Decoder {
            extended: false,
            shift: false,
            ctrl: false,
            caps: CAPS_LOCK_STATE.load(core::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Подать один сырой байт сканкода.
    pub fn feed(&mut self, scancode: u8) -> Option<KeyEvent> {
        // Ctrl make/break отслеживается, чтобы модальные приложения могли
        if self.extended && matches!(scancode, 0x1D | 0x9D) {
            self.extended = false;
            self.ctrl = scancode == 0x1D;
            return None;
        }
        match scancode {
            0x1D => {
                self.ctrl = true;
                return None;
            }
            0x9D => {
                self.ctrl = false;
                return None;
            }
            _ => {}
        }

        // CapsLock make: переключить постоянное состояние, событие не выдавать.
        if scancode == 0x3A {
            self.caps = !self.caps;
            CAPS_LOCK_STATE.store(self.caps, core::sync::atomic::Ordering::Relaxed);
            return None;
        }

        // Shift make/break: отслеживать модификатор, событие не выдавать. Обработан
        match scancode {
            0x2A | 0x36 => {
                self.shift = true;
                return None;
            }
            0xAA | 0xB6 => {
                self.shift = false;
                return None;
            }
            _ => {}
        }

        // Одиночный префикс 0xE0: взвести флаг extended, пока ничего не выдавать.
        if scancode == 0xE0 {
            self.extended = true;
            return None;
        }

        if self.extended {
            // Всегда сбрасывать флаг префикса после байта за 0xE0, чтобы
            self.extended = false;

            // Расширенный break-код (отпускание клавиши): поглотить и игнорировать.
            if scancode >= 0x80 {
                return None;
            }

            // Расширенные make-коды декодируются только в навигационные клавиши.
            // Неизвестные расширенные коды события не дают. ГАРАНТИЯ: никогда Char (R1.7).
            return match scancode {
                0x4B => Some(KeyEvent::Left),
                0x4D => Some(KeyEvent::Right),
                0x47 => Some(KeyEvent::Home),
                0x4F => Some(KeyEvent::End),
                0x53 => Some(KeyEvent::Delete),
                0x48 => Some(KeyEvent::Up),
                0x50 => Some(KeyEvent::Down),
                0x49 => Some(KeyEvent::PageUp),
                0x51 => Some(KeyEvent::PageDown),
                _ => None,
            };
        }

        // Базовые (не расширенные) make-коды.

        // Базовые break-коды (отпускание клавиши): игнорировать.
        if scancode >= 0x80 {
            return None;
        }

        match scancode {
            0x01 => Some(KeyEvent::Escape),
            0x1C => Some(KeyEvent::Enter),
            0x0E => Some(KeyEvent::Backspace),
            0x0F => Some(KeyEvent::Tab),
            _ => {
                // Отобразить оставшиеся базовые make-коды через таблицу ASCII Set 1.
                match scancode_to_ascii(scancode, self.shift) {
                    Some(ch) if ch != '\n' && ch != '\t' && self.ctrl => {
                        if ch.to_ascii_lowercase() == 'c' {
                            store_ctrl_c_latch();
                        }
                        if ch.to_ascii_lowercase() == 'z' {
                            store_ctrl_z_latch();
                        }
                        Some(KeyEvent::Ctrl(ch.to_ascii_lowercase()))
                    }
                    Some(mut ch) if ch != '\n' && ch != '\t' => {
                        // `scancode_to_ascii` уже применил Shift, поэтому
                        if ch.is_ascii_alphabetic() && self.caps {
                            ch = if ch.is_ascii_lowercase() {
                                ch.to_ascii_uppercase()
                            } else {
                                ch.to_ascii_lowercase()
                            };
                        }
                        Some(KeyEvent::Char(ch))
                    }
                    _ => None,
                }
            }
        }
    }
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Простое отображение сканкод → ASCII (раскладка US, базовые make-коды PS/2
/// Set 1). Живёт здесь, так как `keys.rs` владеет декодированием сканкодов;
pub(super) fn scancode_to_ascii(scancode: u8, shift: bool) -> Option<char> {
    match scancode {
        0x02 => Some(if shift { '!' } else { '1' }),
        0x03 => Some(if shift { '@' } else { '2' }),
        0x04 => Some(if shift { '#' } else { '3' }),
        0x05 => Some(if shift { '$' } else { '4' }),
        0x06 => Some(if shift { '%' } else { '5' }),
        0x07 => Some(if shift { '^' } else { '6' }),
        0x08 => Some(if shift { '&' } else { '7' }),
        0x09 => Some(if shift { '*' } else { '8' }),
        0x0A => Some(if shift { '(' } else { '9' }),
        0x0B => Some(if shift { ')' } else { '0' }),
        0x0C => Some(if shift { '_' } else { '-' }),
        0x0D => Some(if shift { '+' } else { '=' }),
        0x10 => Some(if shift { 'Q' } else { 'q' }),
        0x11 => Some(if shift { 'W' } else { 'w' }),
        0x12 => Some(if shift { 'E' } else { 'e' }),
        0x13 => Some(if shift { 'R' } else { 'r' }),
        0x14 => Some(if shift { 'T' } else { 't' }),
        0x15 => Some(if shift { 'Y' } else { 'y' }),
        0x16 => Some(if shift { 'U' } else { 'u' }),
        0x17 => Some(if shift { 'I' } else { 'i' }),
        0x18 => Some(if shift { 'O' } else { 'o' }),
        0x19 => Some(if shift { 'P' } else { 'p' }),
        0x1A => Some(if shift { '{' } else { '[' }),
        0x1B => Some(if shift { '}' } else { ']' }),
        0x1C => Some('\n'), // Enter
        0x1E => Some(if shift { 'A' } else { 'a' }),
        0x1F => Some(if shift { 'S' } else { 's' }),
        0x20 => Some(if shift { 'D' } else { 'd' }),
        0x21 => Some(if shift { 'F' } else { 'f' }),
        0x22 => Some(if shift { 'G' } else { 'g' }),
        0x23 => Some(if shift { 'H' } else { 'h' }),
        0x24 => Some(if shift { 'J' } else { 'j' }),
        0x25 => Some(if shift { 'K' } else { 'k' }),
        0x26 => Some(if shift { 'L' } else { 'l' }),
        0x27 => Some(if shift { ':' } else { ';' }),
        0x28 => Some(if shift { '"' } else { '\'' }),
        0x29 => Some(if shift { '~' } else { '`' }),
        0x2B => Some(if shift { '|' } else { '\\' }),
        0x2C => Some(if shift { 'Z' } else { 'z' }),
        0x2D => Some(if shift { 'X' } else { 'x' }),
        0x2E => Some(if shift { 'C' } else { 'c' }),
        0x2F => Some(if shift { 'V' } else { 'v' }),
        0x30 => Some(if shift { 'B' } else { 'b' }),
        0x31 => Some(if shift { 'N' } else { 'n' }),
        0x32 => Some(if shift { 'M' } else { 'm' }),
        0x33 => Some(if shift { '<' } else { ',' }),
        0x34 => Some(if shift { '>' } else { '.' }),
        0x35 => Some(if shift { '?' } else { '/' }),
        0x39 => Some(' '), // Space
        _ => None,
    }
}

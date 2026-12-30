//! Мышь xterm для raw-ввода. Один экземпляр на консольную сессию. Снимаем
//! переходы с каждого пакета: между двумя read(2) кнопка успевает и нажаться,
//! и отпуститься. Серия движений до следующего перехода даёт одну позицию.

use super::console_layout::{CHAR_HEIGHT, CHAR_WIDTH};
use super::input_ring::InputRing;
use super::vt_mouse_abi::{BTN_LEFT, BTN_MASK, BTN_MIDDLE, BTN_RIGHT};
use core::fmt::{self, Write};

#[derive(Clone, Copy)]
struct Event {
    code: u8,
    release: bool,
    sgr: bool,
    col: u16,
    row: u16,
}

/// Максимум ESC [ < 65 ; 65535 ; 65535 M. Хвост короткого read остаётся
/// в этом же терминале и не попадает в очередь канонического ввода.
struct Packet {
    bytes: [u8; 20],
    start: usize,
    end: usize,
}

impl Packet {
    const EMPTY: Self = Self {
        bytes: [0; 20],
        start: 0,
        end: 0,
    };

    fn encode(&mut self, event: Event) {
        self.start = 0;
        self.end = 0;
        if event.sgr {
            let suffix = if event.release { 'm' } else { 'M' };
            let _ = write!(
                self,
                "\x1b[<{};{};{}{suffix}",
                event.code, event.col, event.row
            );
        } else {
            let button = if event.release { 3 } else { event.code };
            self.bytes[..6].copy_from_slice(&[
                0x1b,
                b'[',
                b'M',
                32 + button,
                32 + event.col.min(223) as u8,
                32 + event.row.min(223) as u8,
            ]);
            self.end = 6;
        }
    }
}

impl Write for Packet {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let end = self.end + s.len();
        self.bytes
            .get_mut(self.end..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(s.as_bytes());
        self.end = end;
        Ok(())
    }
}

pub struct Reports {
    tracking: u32,
    sgr: bool,
    cols: usize,
    rows: usize,
    buttons: u32,
    cell: Option<(u16, u16)>,
    events: InputRing<Event, 64>,
    motion: Option<Event>,
    packet: Packet,
}

impl Reports {
    pub const fn new() -> Self {
        Self {
            tracking: 0,
            sgr: false,
            cols: 0,
            rows: 0,
            buttons: 0,
            cell: None,
            events: InputRing::new(),
            motion: None,
            packet: Packet::EMPTY,
        }
    }

    /// DECRQM: 0 — неизвестен, 1 — включён, 2 — выключен. 1006 выбирает
    /// только формат, режимы слежения 1000/1002/1003 взаимоисключающие.
    pub fn status(&self, mode: u32) -> u8 {
        let set = match mode {
            1000 | 1002 | 1003 => self.tracking == mode,
            1006 => self.sgr,
            _ => return 0,
        };
        if set {
            1
        } else {
            2
        }
    }

    pub fn set_mode(&mut self, mode: u32, on: bool, cols: usize, rows: usize) {
        match mode {
            1006 => self.sgr = on,
            1000 | 1002 | 1003 if on => {
                self.tracking = mode;
                self.cols = cols.clamp(1, u16::MAX as usize);
                self.rows = rows.clamp(1, u16::MAX as usize);
            }
            1000 | 1002 | 1003 if self.tracking == mode => {
                self.tracking = 0;
                self.clear();
            }
            _ => {}
        }
    }

    pub fn clear(&mut self) {
        self.buttons = 0;
        self.cell = None;
        self.events.clear();
        self.motion = None;
        self.packet = Packet::EMPTY;
    }

    /// Вызывается из inputd или из записи /dev/vtmouseN, без выделений памяти.
    pub fn feed(&mut self, x: usize, y: usize, buttons: u32, wheel: i32) {
        if self.tracking == 0 {
            return;
        }
        let (x, y) = (x / CHAR_WIDTH, y / CHAR_HEIGHT);
        let col = (x.min(self.cols - 1) + 1) as u16;
        let row = (y.min(self.rows - 1) + 1) as u16;
        let moved = self.cell.replace((col, row)) != Some((col, row));
        // Не нажимать последнюю строку из status bar. Отпускание за краем
        // всё же доставляем: перетаскивание не должно залипнуть.
        let inside = x < self.cols && y < self.rows;
        let buttons = buttons & if inside { BTN_MASK } else { self.buttons };
        let changed = self.buttons ^ buttons;
        self.buttons = buttons;
        let event = |code, release| Event {
            code,
            release,
            sgr: self.sgr,
            col,
            row,
        };
        let wheel = if inside { wheel.clamp(-8, 8) } else { 0 };
        if changed != 0 || wheel != 0 {
            if let Some(motion) = self.motion.take() {
                self.events.push(motion);
            }
            // PS/2: левая, правая, средняя; xterm: левая, средняя, правая.
            for (bit, code) in [(BTN_LEFT, 0), (BTN_MIDDLE, 1), (BTN_RIGHT, 2)] {
                if changed & bit != 0 {
                    self.events.push(event(code, buttons & bit == 0));
                }
            }
            for _ in 0..wheel.unsigned_abs() {
                self.events
                    .push(event(if wheel < 0 { 64 } else { 65 }, false));
            }
        } else if moved
            && (inside || buttons != 0)
            && (self.tracking == 1003 || (self.tracking == 1002 && buttons != 0))
        {
            let code = if buttons & BTN_LEFT != 0 {
                0
            } else if buttons & BTN_MIDDLE != 0 {
                1
            } else if buttons & BTN_RIGHT != 0 {
                2
            } else {
                3
            };
            self.motion = Some(event(32 + code, false));
        }
    }

    pub fn ready(&self) -> bool {
        self.packet.start < self.packet.end || !self.events.is_empty() || self.motion.is_some()
    }

    pub fn read(&mut self, out: &mut [u8]) -> usize {
        let mut n = 0;
        while n < out.len() {
            if self.packet.start == self.packet.end {
                let Some(event) = self.events.pop().or_else(|| self.motion.take()) else {
                    break;
                };
                self.packet.encode(event);
            }
            let p = &mut self.packet;
            let len = (p.end - p.start).min(out.len() - n);
            out[n..n + len].copy_from_slice(&p.bytes[p.start..p.start + len]);
            p.start += len;
            n += len;
        }
        n
    }
}

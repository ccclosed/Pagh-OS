//! Указатель терминальных сессий: `/dev/vtmouse*` → состояние мыши сессии.
//! Почему это отдельный модуль, а не поле в [`super::ps2_mouse`]: физическая
//! мышь у машины одна, и её пакеты приходят в IRQ12. Сессия окна не владеет
//! `write`'ом. Это тот же контракт, что у `/dev/vtinput*` («запись всегда

use super::ps2_mouse::MouseState;
use super::session_route::MAX_SESSIONS;
use super::vt_mouse_abi::{clamp_coord, EventStream, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use crate::sync::spinlock::Spinlock;

/// Состояние указателя одной сессии.
struct MouseInner {
    x: i32,
    y: i32,
    left: bool,
    right: bool,
    middle: bool,
    /// Накопленное колесо в щелчках (как у PS/2): потребитель вычитает прошлое
    wheel: i32,
    /// Растёт на каждую применённую запись — shell просыпается по изменению.
    seq: u64,
    /// Сборщик записей: хвост неполной записи переживает границу `write`.
    stream: EventStream,
}

impl MouseInner {
    const fn new() -> MouseInner {
        MouseInner {
            x: 0,
            y: 0,
            left: false,
            right: false,
            middle: false,
            wheel: 0,
            seq: 0,
            stream: EventStream::new(),
        }
    }
}

/// Состояние указателя по сессиям; `[0]` не используется (boot-сессия читает
static MOUSE: [Spinlock<MouseInner>; MAX_SESSIONS] =
    [const { Spinlock::new(MouseInner::new()) }; MAX_SESSIONS];

fn slot(session: usize) -> Option<&'static Spinlock<MouseInner>> {
    if session == 0 || session >= MAX_SESSIONS {
        return None;
    }
    Some(&MOUSE[session])
}

/// Снимок указателя сессии для shell/`nano`.
pub fn poll(session: usize) -> MouseState {
    let Some(lock) = slot(session) else {
        return MouseState::default();
    };
    let inner = lock.lock();
    MouseState {
        x: inner.x.max(0) as usize,
        y: inner.y.max(0) as usize,
        left: inner.left,
        right: inner.right,
        middle: inner.middle,
        wheel: inner.wheel,
        seq: inner.seq,
    }
}

/// Принять поток записей указателя от клиента сессии. Возвращает `len`:
pub fn write_session(session: usize, bytes: &[u8]) -> usize {
    let Some(lock) = slot(session) else {
        return bytes.len();
    };
    let (width, height) = crate::drivers::framebuffer::dimensions_for(session);
    let mut inner = lock.lock();
    // Замыкание держит `&mut inner`, а `EventStream` — поле `inner`: разложить
    let mut stream = inner.stream;
    stream.push(bytes, &mut |event| {
        inner.x = clamp_coord(event.x, width);
        inner.y = clamp_coord(event.y, height);
        inner.left = event.buttons & BTN_LEFT != 0;
        inner.right = event.buttons & BTN_RIGHT != 0;
        inner.middle = event.buttons & BTN_MIDDLE != 0;
        inner.wheel = inner.wheel.wrapping_add(event.wheel);
        inner.seq = inner.seq.wrapping_add(1);
        super::vt::mouse_packet(
            session,
            inner.x as usize,
            inner.y as usize,
            event.buttons,
            event.wheel,
        );
    });
    inner.stream = stream;
    bytes.len()
}

/// Сбросить состояние сессии (выход/переоткрытие окна).
pub fn reset(session: usize) {
    if let Some(lock) = slot(session) {
        super::vt::reset_mouse(session);
        let mut inner = lock.lock();
        *inner = MouseInner::new();
    }
}

/// Сколько раз состояние сессии менялось (диагностика/тесты).
pub fn seq(session: usize) -> u64 {
    slot(session).map(|lock| lock.lock().seq).unwrap_or(0)
}

/// Признак «сессия вообще получала указатель» (для тестов/логов).
pub fn has_events(session: usize) -> bool {
    seq(session) != 0
}

/// Пустая точка входа для будущих потребителей, которым нужен явный сброс без
pub fn reset_all() {
    for session in 1..MAX_SESSIONS {
        reset(session);
    }
}

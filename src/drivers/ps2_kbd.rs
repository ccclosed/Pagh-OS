// drivers/ps2_kbd.rs — драйвер PS/2 клавиатуры

use crate::drivers::CharacterDevice;
use crate::sync::spinlock::Spinlock;
use alloc::sync::Arc;

const BUF_SIZE: usize = 128;

struct KeyboardInner {
    buf: [u8; BUF_SIZE],
    head: usize,
    tail: usize,
}

pub struct Ps2Keyboard {
    inner: Spinlock<KeyboardInner>,
}

impl Ps2Keyboard {
    pub fn new() -> Self {
        Ps2Keyboard {
            inner: Spinlock::new(KeyboardInner {
                buf: [0; BUF_SIZE],
                head: 0,
                tail: 0,
            }),
        }
    }

    /// Non-destructive check - is at least one scancode queued?
    pub fn has_scancode(&self) -> bool {
        let inner = self.inner.lock();
        inner.head != inner.tail
    }

    /// Push a scancode byte into the ring buffer (called from IRQ context).
    pub fn push_scancode(&self, byte: u8) {
        let mut inner = self.inner.lock();
        let tail = inner.tail;
        let next = (tail + 1) % BUF_SIZE;
        if next != inner.head {
            inner.buf[tail] = byte;
            inner.tail = next;
        }
    }
}

impl CharacterDevice for Ps2Keyboard {
    fn name(&self) -> &str {
        "keyboard"
    }

    fn read_char(&self) -> Option<u8> {
        let mut inner = self.inner.lock();
        if inner.head != inner.tail {
            let byte = inner.buf[inner.head];
            inner.head = (inner.head + 1) % BUF_SIZE;
            Some(byte)
        } else {
            None
        }
    }
}

static KEYBOARD: Spinlock<Option<Arc<Ps2Keyboard>>> = Spinlock::new(None);

/// Кольца ввода терминальных сессий (`[0]` не используется — boot-сессия читает
/// (`/dev/vtinput1` — единственный источник, контракт `vtfb1`/`vtinput1`), поэтому
static SESSION_RINGS: [Spinlock<KeyboardInner>; crate::drivers::session_route::MAX_SESSIONS] = [const {
    Spinlock::new(KeyboardInner {
        buf: [0; BUF_SIZE],
        head: 0,
        tail: 0,
    })
};
    crate::drivers::session_route::MAX_SESSIONS];

// ─── per-session foreground pid / Ctrl-latches ───────────────────────────────

/// Защёлка Ctrl+C по сессиям (индекс 0 не используется: см. [`CTRL_C`]).
static SESSION_CTRL_C: [core::sync::atomic::AtomicBool;
    crate::drivers::session_route::MAX_SESSIONS] = [const { core::sync::atomic::AtomicBool::new(false) };
    crate::drivers::session_route::MAX_SESSIONS];
/// Защёлка Ctrl+Z по сессиям (индекс 0 не используется).
static SESSION_CTRL_Z: [core::sync::atomic::AtomicBool;
    crate::drivers::session_route::MAX_SESSIONS] = [const { core::sync::atomic::AtomicBool::new(false) };
    crate::drivers::session_route::MAX_SESSIONS];
/// PID foreground `Compat_Process` по сессиям (индекс 0 не используется).
static SESSION_FG_PIDS: [core::sync::atomic::AtomicU64;
    crate::drivers::session_route::MAX_SESSIONS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; crate::drivers::session_route::MAX_SESSIONS];

fn session_slot(session: usize) -> Option<usize> {
    if session != crate::drivers::session_route::BOOT_SESSION
        && session < crate::drivers::session_route::MAX_SESSIONS
    {
        Some(session)
    } else {
        None
    }
}

/// Забрать (и сбросить) защёлку Ctrl+C сессии.
pub fn take_ctrl_c(session: usize) -> bool {
    match session_slot(session) {
        Some(s) => SESSION_CTRL_C[s].swap(false, core::sync::atomic::Ordering::Relaxed),
        None => CTRL_C.swap(false, core::sync::atomic::Ordering::Relaxed),
    }
}

/// Поставить защёлку Ctrl+C сессии.
pub fn set_ctrl_c(session: usize, on: bool) {
    match session_slot(session) {
        Some(s) => SESSION_CTRL_C[s].store(on, core::sync::atomic::Ordering::Relaxed),
        None => CTRL_C.store(on, core::sync::atomic::Ordering::Relaxed),
    }
}

/// Забрать (и сбросить) защёлку Ctrl+Z сессии.
pub fn take_ctrl_z(session: usize) -> bool {
    match session_slot(session) {
        Some(s) => SESSION_CTRL_Z[s].swap(false, core::sync::atomic::Ordering::Relaxed),
        None => CTRL_Z.swap(false, core::sync::atomic::Ordering::Relaxed),
    }
}

/// Поставить защёлку Ctrl+Z сессии.
pub fn set_ctrl_z(session: usize, on: bool) {
    match session_slot(session) {
        Some(s) => SESSION_CTRL_Z[s].store(on, core::sync::atomic::Ordering::Relaxed),
        None => CTRL_Z.store(on, core::sync::atomic::Ordering::Relaxed),
    }
}

/// PID foreground-программы сессии (`0` — foreground у shell).
pub fn fg_pid(session: usize) -> u64 {
    match session_slot(session) {
        Some(s) => SESSION_FG_PIDS[s].load(core::sync::atomic::Ordering::Relaxed),
        None => FG_PID.load(core::sync::atomic::Ordering::Relaxed),
    }
}

/// Записать PID foreground-программы сессии (`0` — вернуть терминал shell).
pub fn set_fg_pid(session: usize, pid: u64) {
    match session_slot(session) {
        Some(s) => SESSION_FG_PIDS[s].store(pid, core::sync::atomic::Ordering::Relaxed),
        None => FG_PID.store(pid, core::sync::atomic::Ordering::Relaxed),
    }
}

/// Initialize the PS/2 keyboard driver.
pub fn init() {
    let kbd = Arc::new(Ps2Keyboard::new());
    crate::drivers::register_char(kbd.clone());
    *KEYBOARD.lock() = Some(kbd);
    crate::debug!("[PS2KBD] Keyboard driver initialized (IRQ1 not wired)");
}

/// Whether an 8042 controller answers at all.
pub fn controller_present() -> bool {
    use x86_64::instructions::port::Port;
    // SAFETY: port 0x64 is the 8042 status register; a read has no side effects
    // beyond consuming a pending output byte's status.
    unsafe {
        let mut status: Port<u8> = Port::new(0x64);
        status.read() != 0xFF
    }
}

/// Take one scancode out of the ring, if any is queued.
pub fn take_scancode() -> Option<u8> {
    take_scancode_for(crate::drivers::session::current())
}

/// Взять скан-код из кольца указанной сессии (`0` — физическая клавиатура).
pub fn take_scancode_for(session: usize) -> Option<u8> {
    if session == crate::drivers::session_route::BOOT_SESSION {
        return KEYBOARD.lock().as_ref().and_then(|kbd| kbd.read_char());
    }
    let Some(ring) = SESSION_RINGS.get(session) else {
        return None;
    };
    let mut inner = ring.lock();
    if inner.head == inner.tail {
        return None;
    }
    let byte = inner.buf[inner.head];
    inner.head = (inner.head + 1) % BUF_SIZE;
    Some(byte)
}

/// Есть ли непрочитанный скан-код в кольце указанной сессии.
pub fn has_scancode_for(session: usize) -> bool {
    if session == crate::drivers::session_route::BOOT_SESSION {
        // Именно `has_scancode_raw`, а не `has_scancode`: последний сам
        // рекурсию (переполнение стека ядра на первом же тике после промпта —
        return has_scancode_raw();
    }
    let Some(ring) = SESSION_RINGS.get(session) else {
        return false;
    };
    let inner = ring.lock();
    inner.head != inner.tail
}

/// Сбросить кольцо ввода сессии (новая генерация окна).
pub fn reset_session(session: usize) {
    if session == crate::drivers::session_route::BOOT_SESSION {
        return;
    }
    let Some(ring) = SESSION_RINGS.get(session) else {
        return;
    };
    let mut inner = ring.lock();
    inner.head = 0;
    inner.tail = 0;
}

/// Положить скан-код в кольцо сессии (`/dev/vtinput1`; см. [`SESSION_RINGS`]).
/// Вытеснение при переполнении — то же, что у физического кольца: ввод окна не
pub fn push_session_scancode(session: usize, byte: u8) {
    if session == crate::drivers::session_route::BOOT_SESSION {
        push_to_ring(byte);
        return;
    }
    let Some(ring) = SESSION_RINGS.get(session) else {
        return;
    };
    let mut inner = ring.lock();
    let tail = inner.tail;
    let next = (tail + 1) % BUF_SIZE;
    if next != inner.head {
        inner.buf[tail] = byte;
        inner.tail = next;
    }
}

/// Inject a scancode from another keyboard source (USB HID), exactly as if the
/// in `irq_handler`, and duplicating it would double-count a Ctrl press that
pub fn inject_scancode(byte: u8) {
    // Производитель ничего не доставляет сам: байт встаёт в очередь `inputd`,
    crate::drivers::inputd::push_scancode(byte);
}

/// Доставить физический скан-код (IRQ1 или USB HID) обоим потребителям.
/// байт кладётся только пока клавиатурой не владеет внешний VT-клиент
/// (двойное эхо, два элемента истории, повтор команды). Владельца, который уже
pub(crate) fn deliver_physical(byte: u8) {
    crate::drivers::evdev::feed_scancode(byte);
    // Второй источник, которому байт уже адресован, — сфокусированное
    // этом обязан молчать, иначе ввод окна дублировался бы в boot-shell
    if !crate::drivers::vtinput::client_active() && !crate::drivers::vtinput::session_focused() {
        push_to_ring(byte);
    }
}

/// Положить байт в PS/2-кольцо, из которого читает shell.
fn push_to_ring(byte: u8) {
    if let Some(kbd) = KEYBOARD.lock().as_ref() {
        kbd.push_scancode(byte);
    }
}

/// Положить скан-код в shell-кольцо, НЕ дублируя его в evdev.
/// Пока владелец клавиатуры — VT-клиент, это единственная доставка ввода в shell
pub fn inject_scancode_from_vt(byte: u8) {
    push_to_ring(byte);
}

/// Whether at least one scancode is currently queued (non-destructive).
pub fn has_scancode() -> bool {
    has_scancode_for(crate::drivers::session::current())
}

/// Кольцо физической клавиатуры безусловно (без роутинга по задаче).
/// Нужно самому [`has_scancode_for`] и путям, которые обязаны смотреть именно
fn has_scancode_raw() -> bool {
    KEYBOARD
        .lock()
        .as_ref()
        .map(|kbd| kbd.has_scancode())
        .unwrap_or(false)
}

/// IRQ1 handler — reads scancode from port 0x60.
pub static CTRL_C: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
/// Set when the driver sees Ctrl+Z make; the `lxrun` foreground wait turns it
pub static CTRL_Z: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// PID of the current foreground Compat_Process (set by `cmd_lxrun`).
pub static FG_PID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Driver-level modifier state (set-1): LCtrl 0x1D/0x9D, RCtrl E0 1D/E0 9D,
static DRV_CTRL: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static DRV_EXTENDED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// IRQ1: единственный байт клавиатуры за прерывание больше не читается.
pub fn irq_handler() {
    crate::drivers::i8042::irq_drain();
}

/// Разобрать один клавиатурный байт из потока 8042 (вызывает `i8042`).
pub(crate) fn handle_byte(scancode: u8) {
    // ── ^C tracking (make/break, E0-aware) ──
    use core::sync::atomic::Ordering;
    if scancode == 0xE0 {
        DRV_EXTENDED.store(true, Ordering::Relaxed);
    } else {
        let extended = DRV_EXTENDED.swap(false, Ordering::Relaxed);
        let make = scancode & 0x80 == 0;
        // Терминальные семантики ^C/^Z принадлежат ВЛАДЕЛЬЦУ клавиатуры. Пока
        // вводом владеет VT-клиент (boot `/dev/vtinput` или окно
        // IRQ-трекинг не должен дублировать SIGINT/SIGTSTP в boot-сессию:
        let terminal_owner = !crate::drivers::vtinput::client_active();
        match (extended, scancode) {
            (false, 0x1D) => DRV_CTRL.store(make, Ordering::Relaxed),
            (true, 0x1D) => DRV_CTRL.store(make, Ordering::Relaxed),
            (false, 0x2C) if make && DRV_CTRL.load(Ordering::Relaxed) => {
                if terminal_owner {
                    CTRL_Z.store(true, Ordering::Relaxed);
                }
            }
            (false, 0x2E) if make && DRV_CTRL.load(Ordering::Relaxed) => {
                if !terminal_owner {
                    // Занято окном: байт уже ушёл композитору, а его сессия
                } else {
                    CTRL_C.store(true, Ordering::Relaxed);
                    let fg = FG_PID.load(Ordering::Relaxed);
                    if fg != 0
                        && crate::task::compat::compat_exists(fg)
                        && !crate::task::compat::compat_is_raw(fg)
                    {
                        // Phase-2 signals: ^C delivers a real SIGINT to the
                        // has several thread groups and every one of them must see
                        let pgid = crate::drivers::tty::foreground_pgid();
                        if crate::arch::x86_64::linux::signal::send_signal_to_pgid_all(
                            pgid,
                            crate::arch::x86_64::linux::signal_frame::SIGINT,
                        )
                        .is_err()
                        {
                            crate::task::scheduler::request_exit(fg);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // IRQ только КЛАДЁТ байт в очередь. Доставку (evdev + shell-кольцо с
    crate::drivers::inputd::push_scancode(scancode);
}

/// True when the ring buffer holds an unread scancode. Lets
pub fn has_pending() -> bool {
    KEYBOARD
        .lock()
        .as_ref()
        .map(|k| k.has_scancode())
        .unwrap_or(false)
}

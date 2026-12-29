//! `inputd` — kernel-поток, который диспетчеризует физический ввод.
//! ПОЧЕМУ ОТДЕЛЬНЫЙ ПОТОК. Производители ввода живут в разных контекстах:
//! новый источник обязан был повторить правило дедупликации, чтобы не получить
//! ПОЧЕМУ БЕЗ ПОТЕРИ И БЕЗ ДУБЛЕЙ. Дренаж держит [`DISPATCH`] на всё время

use crate::sync::spinlock::Spinlock;

use super::input_ring::InputRing;

/// Ёмкость очереди сырого ввода.
/// в ~16 байт). Больше не нужно; при переполнении включается [`dropped`].
pub const QUEUE_CAP: usize = 256;

/// Один элемент сырого ввода — ровно то, что производитель знает о событии.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Raw {
    Scancode(u8),
    Aux(u8),
    MousePacket([u8; 3]),
}

struct State {
    ring: InputRing<Raw, QUEUE_CAP>,
    pushed: u64,
    dropped: u64,
    drained: u64,
}

static QUEUE: Spinlock<State> = Spinlock::new(State {
    ring: InputRing::new(),
    pushed: 0,
    dropped: 0,
    drained: 0,
});

/// Сериализует весь дренаж и маскирует прерывания на его время.
/// Это не «ещё один лок защиты данных» (данные защищает [`QUEUE`]): он
static DISPATCH: Spinlock<()> = Spinlock::new(());

/// Положить элемент в очередь. Вызывается и из IRQ-контекста: только спинлок и
fn push(item: Raw) {
    let mut q = QUEUE.lock();
    q.pushed = q.pushed.wrapping_add(1);
    if !q.ring.push(item) {
        q.dropped = q.dropped.wrapping_add(1);
    }
}

/// Байт set-1 от PS/2 IRQ1 или USB HID. Доставит `inputd` (или [`drain`]).
pub fn push_scancode(byte: u8) {
    push(Raw::Scancode(byte));
}

/// Байт aux-потока PS/2 (IRQ12). Сборка пакета — в `ps2_mouse`.
pub fn push_aux(byte: u8) {
    push(Raw::Aux(byte));
}

/// Готовый пакет USB HID мыши.
pub fn push_mouse_packet(packet: [u8; 3]) {
    push(Raw::MousePacket(packet));
}

/// Доставить один элемент в потребителя. Вызывается только под [`DISPATCH`].
fn dispatch(item: Raw) {
    match item {
        // PS/2 IRQ1 и USB HID сходятся здесь: одно правило маршрутизации
        Raw::Scancode(byte) => super::ps2_kbd::deliver_physical(byte),
        Raw::Aux(byte) => super::ps2_mouse::feed_aux_byte(byte),
        Raw::MousePacket(packet) => super::ps2_mouse::commit_packet(packet),
    }
}

/// Доставить всё, что накопилось, и вернуть число доставленных элементов.
/// in-QEMU-тестами. НЕ вызывать из IRQ-контекста: доставка берёт другие локы и
pub fn drain() -> usize {
    let _serial = DISPATCH.lock();
    let mut delivered = 0usize;
    loop {
        let item = {
            let mut q = QUEUE.lock();
            match q.ring.pop() {
                Some(item) => {
                    q.drained = q.drained.wrapping_add(1);
                    item
                }
                None => break,
            }
        };
        dispatch(item);
        delivered += 1;
    }
    delivered
}

/// Тело kernel-потока `inputd`: дренаж раз в тик.
pub fn inputd_thread() {
    crate::info!("inputd: dispatch thread started");
    let mut last_position = None;
    loop {
        // Страховка от долгих окон с замаскированным IF: 8042 выгребается и
        super::i8042::poll();
        drain();
        // До autorun и во время foreground-задания shell может не опрашивать
        // мышь. Снимок берём после дренажа, вне локов очереди и framebuffer.
        let mouse = super::ps2_mouse::physical();
        let position = (mouse.x, mouse.y);
        if last_position != Some(position) {
            super::framebuffer::move_pointer(mouse.x, mouse.y);
            last_position = Some(position);
        }
        crate::task::scheduler::sleep_ticks(1);
    }
}

/// Снимок счётчиков `inputd` (диагностика/`input_summary`/selftest).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stats {
    pub pending: usize,
    pub pushed: u64,
    pub drained: u64,
    pub dropped: u64,
}

pub fn stats() -> Stats {
    let q = QUEUE.lock();
    Stats {
        pending: q.ring.len(),
        pushed: q.pushed,
        drained: q.drained,
        dropped: q.dropped,
    }
}

/// Сколько элементов ждёт дренажа.
pub fn pending() -> usize {
    QUEUE.lock().ring.len()
}

/// Сколько элементов отвергнуто переполнением с момента загрузки.
pub fn dropped() -> u64 {
    QUEUE.lock().dropped
}

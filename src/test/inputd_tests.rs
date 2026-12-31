use crate::drivers::{evdev, inputd, ps2_kbd, ps2_mouse};

/// Опустошить shell-кольцо, чтобы рутина стартовала с известного состояния.
fn drain_ring() {
    let mut guard = 0;
    while ps2_kbd::take_scancode().is_some() && guard < 4096 {
        guard += 1;
    }
}

/// `ps` рендерит kernel-потоки из [`task_names_snapshot`]; `inputd` и `netd`
/// обязаны быть там на работающей системе (иначе `ps` покажет только
pub fn registry_lists_inputd_netd_shell() {
    let names = crate::task::scheduler::task_names_snapshot();
    // Три отдельные проверки, чтобы упавшая назвала именно отсутствующее имя
    assert_kernel!(
        names.iter().any(|(_, name)| *name == "shell"),
        "inputd: `ps` registry lists [shell]"
    );
    assert_kernel!(
        names.iter().any(|(_, name)| *name == "inputd"),
        "inputd: `ps` registry lists [inputd] (kernel input dispatcher)"
    );
    assert_kernel!(
        names.iter().any(|(_, name)| *name == "netd"),
        "inputd: `ps` registry lists [netd] (network pump)"
    );
}

/// Порядок и отсутствие дублей: четыре set-1-байта, положенные
pub fn order_and_no_duplicates() {
    evdev::reset();
    drain_ring();
    inputd::drain();
    let before = inputd::stats();
    // `a` make/break, `b` make/break — так их прислал бы 8042 или USB HID.
    let codes = [0x1E, 0x9E, 0x30, 0xB0];
    for &byte in codes.iter() {
        ps2_kbd::inject_scancode(byte);
    }
    // Идемпотентно: если поток уже доставил часть, повторный дренаж возьмёт
    inputd::drain();
    let mut got = alloc::vec::Vec::new();
    while let Some(byte) = ps2_kbd::take_scancode() {
        got.push(byte);
    }
    assert_eq_kernel!(
        got,
        codes.to_vec(),
        "inputd: order preserved and every scancode delivered exactly once"
    );
    assert_eq_kernel!(
        evdev::pending(),
        8,
        "inputd: evdev got exactly one EV_KEY + one EV_SYN per scancode"
    );
    let after = inputd::stats();
    assert_eq_kernel!(
        after.pushed - before.pushed,
        codes.len() as u64,
        "inputd: four producer pushes"
    );
    assert_eq_kernel!(
        after.drained - before.drained,
        codes.len() as u64,
        "inputd: four dispatcher deliveries"
    );
    assert_eq_kernel!(
        after.dropped,
        before.dropped,
        "inputd: no drops on a four-byte burst"
    );
    assert_eq_kernel!(inputd::pending(), 0, "inputd: queue drained");
    evdev::reset();
    drain_ring();
}

/// Переполнение: полное кольцо отвергает новый элемент и считает потерю, а
pub fn overflow_rejects_newest_and_counts_it() {
    evdev::reset();
    drain_ring();
    inputd::drain();
    let before = inputd::stats();
    let cap = inputd::QUEUE_CAP;
    let (delivered, pending_after_fill) = crate::arch::cpu::without_interrupts(|| {
        for _ in 0..cap {
            inputd::push_scancode(0x1E);
        }
        let pending_after_fill = inputd::pending();
        // Один лишний байт: кольцо полно, он обязан быть отвергнут.
        inputd::push_scancode(0x1E);
        let dropped_after_overflow = inputd::dropped();
        let delivered = inputd::drain();
        (delivered, (pending_after_fill, dropped_after_overflow))
    });
    let (pending_after_fill, dropped_after_overflow) = pending_after_fill;
    assert_eq_kernel!(
        pending_after_fill,
        cap,
        "inputd: a full queue holds exactly QUEUE_CAP items"
    );
    assert_eq_kernel!(
        dropped_after_overflow - before.dropped,
        1,
        "inputd: exactly one byte dropped by the overflow"
    );
    assert_eq_kernel!(
        delivered,
        cap,
        "inputd: the accepted prefix is delivered whole (no loss inside capacity)"
    );
    assert_eq_kernel!(inputd::pending(), 0, "inputd: overflow burst fully drained");
    let after = inputd::stats();
    assert_eq_kernel!(
        after.pushed - before.pushed,
        cap as u64 + 1,
        "inputd: 256 accepted + 1 rejected pushes were attempted"
    );
    assert_eq_kernel!(
        after.drained - before.drained,
        cap as u64,
        "inputd: 256 deliveries, the rejected item never appears"
    );
    // 256 байт дали 512 evdev-событий, а кольцо evdev держит 256: проверяем
    evdev::reset();
    drain_ring();
}

/// USB-пакет мыши доходит до сборщика ровно один раз (курсор/клики —
pub fn mouse_packet_delivered_once() {
    evdev::reset();
    inputd::drain();
    let before = ps2_mouse::poll();
    // ЛКМ + dx=+3, dy=-2 (PS/2: dy положителен вверх).
    ps2_mouse::inject_packet([0x09, 3, 0xFE]);
    inputd::drain();
    let after = ps2_mouse::poll();
    assert_eq_kernel!(
        after.seq,
        before.seq + 1,
        "inputd: one USB mouse packet reaches the PS/2 assembler exactly once"
    );
    assert_kernel!(after.left, "inputd: the packet's left button is held");
    assert_eq_kernel!(
        after.x as i64 - before.x as i64,
        3,
        "inputd: REL_X moved by the packet's dx"
    );
    // Отпустить кнопку тем же путём, чтобы состояние не текло в следующий
    ps2_mouse::inject_packet([0x08, 0, 0]);
    inputd::drain();
    assert_kernel!(
        !ps2_mouse::poll().left,
        "inputd: the release packet clears the button"
    );
    evdev::reset();
}

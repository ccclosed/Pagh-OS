use crate::drivers::usb_hid_report::ReportMode;
use crate::drivers::{ps2_kbd, usb_hid};

/// Drain whatever is queued, so the routine starts from a known state.
fn drain() {
    let mut guard = 0;
    while ps2_kbd::take_scancode().is_some() && guard < 1024 {
        guard += 1;
    }
}

/// Release every key and drain the result.
fn release_all() {
    usb_hid::feed(&[0, 0, 0, 0, 0, 0, 0, 0], 1);
    drain();
}

fn collect() -> alloc::vec::Vec<u8> {
    let mut out = alloc::vec::Vec::new();
    while let Some(b) = ps2_kbd::take_scancode() {
        out.push(b);
        if out.len() > 64 {
            break;
        }
    }
    out
}

/// `a` down, `a` up: one make and one break code, in that order.
pub fn key_make_break() {
    release_all();
    // Boot keyboard report: modifiers, reserved, then up to six usages.
    usb_hid::feed(&[0, 0, 0x04, 0, 0, 0, 0, 0], 1);
    let down = collect();
    assert_kernel!(
        down == alloc::vec![0x1E],
        "HID 'a' down must translate to PS/2 0x1E"
    );
    usb_hid::feed(&[0, 0, 0, 0, 0, 0, 0, 0], 1);
    let up = collect();
    assert_kernel!(
        up == alloc::vec![0x9E],
        "HID 'a' release must translate to the break code 0x9E"
    );
    drain();
}

/// Ctrl+C: the modifier goes down first, so `^C` still reaches a program.
pub fn ctrl_c_order() {
    release_all();
    // Left Ctrl (bit 0) held with 'c' (usage 0x06) pressed in the same report.
    usb_hid::feed(&[0x01, 0, 0x06, 0, 0, 0, 0, 0], 1);
    let seq = collect();
    assert_kernel!(
        seq == alloc::vec![0x1D, 0x2E],
        "Ctrl+C must emit the modifier make before the key make"
    );
    usb_hid::feed(&[0, 0, 0, 0, 0, 0, 0, 0], 1);
    let released = collect();
    assert_kernel!(
        released == alloc::vec![0x1D | 0x80, 0x2E | 0x80],
        "releasing Ctrl+C must emit both break codes"
    );
    release_all();
}

/// An arrow key is an extended key: it must carry the 0xE0 prefix, or the
pub fn extended_keys_carry_e0() {
    release_all();
    usb_hid::feed(&[0, 0, 0x52, 0, 0, 0, 0, 0], 1); // Up arrow
    let seq = collect();
    assert_kernel!(
        seq == alloc::vec![0xE0, 0x48],
        "the Up arrow must arrive as E0 48"
    );
    release_all();
}

/// A held key is not re-sent: the report is a snapshot, and repeating the
pub fn held_key_is_not_repeated() {
    release_all();
    usb_hid::feed(&[0, 0, 0x04, 0, 0, 0, 0, 0], 1);
    let _ = collect();
    usb_hid::feed(&[0, 0, 0x04, 0, 0, 0, 0, 0], 1);
    let again = collect();
    assert_kernel!(
        again.is_empty(),
        "the same held key must not produce a second make code"
    );
    release_all();
}

/// ErrorRollOver (usage 1) is not a key, and an unmapped usage must be
pub fn rollover_and_unknown_usage() {
    release_all();
    usb_hid::feed(&[0, 0, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01], 1);
    let rollover = collect();
    assert_kernel!(
        rollover.is_empty(),
        "ErrorRollOver must not produce scancodes"
    );
    usb_hid::feed(&[0, 0, 0xF0, 0, 0, 0, 0, 0], 1); // vendor-defined usage
    let unknown = collect();
    assert_kernel!(
        unknown.is_empty(),
        "an unmapped HID usage must not emit a scancode"
    );
    release_all();
}

/// A mouse report moves the cursor through the PS/2 path: buttons and
pub fn mouse_report_moves_cursor() {
    let before = crate::drivers::ps2_mouse::poll();
    // Buttons bit 0 (left), dx = +4, dy = +2 (screen Y grows downward).
    usb_hid::feed(&[0x01, 0x04, 0x02], 2);
    let after = crate::drivers::ps2_mouse::poll();
    assert_kernel!(
        after.seq == before.seq + 1,
        "a HID mouse report must go through the PS/2 packet assembler"
    );
    assert_kernel!(after.left, "the left button must be reported as held");
}

/// Report-protocol fallback: the 7-byte E-Signal/Holtek layout (buttons,
/// driver asked for report protocol. It must be decoded as 16-bit axes — not
pub fn report_protocol_mouse_16bit() {
    let before = crate::drivers::ps2_mouse::poll();
    // buttons = left, X = -4 (0xFFFC), Y = +3 (screen-down), wheel = 0, pan=0.
    usb_hid::feed_iface(
        &[0x01, 0xFC, 0xFF, 0x03, 0x00, 0x00, 0x00],
        1,
        2,
        ReportMode::Report,
    );
    // `feed_iface` — рабочий путь (только очередь `inputd`); тест дренирует
    crate::drivers::inputd::drain();
    let after = crate::drivers::ps2_mouse::poll();
    assert_kernel!(
        after.seq == before.seq + 1,
        "a 7-byte report-protocol mouse report must reach the PS/2 assembler"
    );
    assert_kernel!(
        after.left,
        "the 7-byte report's button byte must be decoded (left held)"
    );
}

/// Report-protocol fallback with 8-bit axes and a wheel byte (the common
pub fn report_protocol_mouse_8bit() {
    let before = crate::drivers::ps2_mouse::poll();
    usb_hid::feed_iface(&[0x00, 0x02, 0xFD, 0x01], 1, 2, ReportMode::Report);
    crate::drivers::inputd::drain();
    let after = crate::drivers::ps2_mouse::poll();
    assert_kernel!(
        after.seq == before.seq + 1,
        "a 4-byte report-protocol mouse report must reach the PS/2 assembler"
    );
}

/// A HID interface that is not a boot keyboard/mouse (subclass 0, e.g. a
/// consumer-control collection) must be ignored by the translator, even if
pub fn non_boot_interface_is_ignored() {
    release_all();
    usb_hid::feed_iface(&[0, 0, 0x04, 0, 0, 0, 0, 0], 0, 1, ReportMode::Report);
    let codes = collect();
    assert_kernel!(
        codes.is_empty(),
        "a non-boot HID interface must not inject keystrokes"
    );
}

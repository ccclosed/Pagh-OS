//! P77: терминальные отчёты мыши сохраняют границы событий и порядок кнопок.
use crate::console_layout::{CHAR_HEIGHT, CHAR_WIDTH};
use crate::vt_mouse_abi::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use crate::vt_mouse_report::Reports;
use proptest::prelude::*;

fn drain(reports: &mut Reports, chunk: usize) -> Vec<u8> {
    let mut result = Vec::new();
    let mut buf = [0; 128];
    while reports.ready() {
        let n = reports.read(&mut buf[..chunk]);
        assert!(n > 0);
        result.extend_from_slice(&buf[..n]);
    }
    assert_eq!(reports.read(&mut buf), 0);
    result
}

proptest! {
    #[test]
    fn quick_click_survives_short_reads(
        x in 0..320 * CHAR_WIDTH, y in 0..100 * CHAR_HEIGHT,
        button in 0usize..3, chunk in 1usize..=128,
    ) {
        let mut reports = Reports::new();
        reports.set_mode(1006, true, 320, 100);
        reports.set_mode(1002, true, 320, 100);
        reports.feed(x, y, [BTN_LEFT, BTN_MIDDLE, BTN_RIGHT][button], 0);
        reports.feed(x, y, 0, 0);
        prop_assert_eq!(reports.read(&mut []), 0);
        let code = format!("\x1b[<{button};{};{}", x / CHAR_WIDTH + 1, y / CHAR_HEIGHT + 1);
        prop_assert_eq!(drain(&mut reports, chunk), format!("{code}M{code}m").into_bytes());
    }
}

#[test]
fn mode_switch_and_teardown() {
    let mut r = Reports::new();
    assert_eq!(r.status(9999), 0);
    assert_eq!(r.status(1000), 2);
    r.set_mode(1006, true, 80, 24);
    r.feed(5, 5, BTN_LEFT, -1);
    assert!(!r.ready());
    r.set_mode(1003, true, 80, 24);
    r.set_mode(1000, true, 80, 24);
    assert_eq!(r.status(1003), 2);
    assert_eq!(r.status(1000), 1);
    r.feed(5, 5, 0, 0);
    assert!(!r.ready());
    r.feed(5, 5, BTN_RIGHT, 0);
    assert_eq!(r.read(&mut [0; 1]), 1);
    r.set_mode(1000, false, 80, 24);
    assert!(!r.ready());
    r.set_mode(1006, false, 80, 24);
    r.set_mode(1000, true, 80, 24);
    r.feed(0, 0, BTN_MIDDLE, 0);
    r.feed(0, 0, 0, 0);
    assert_eq!(drain(&mut r, 4), b"\x1b[M!!!\x1b[M#!!");
}

#[test]
fn motion_coalesces_but_drag_release_and_wheel_survive() {
    let mut r = Reports::new();
    r.set_mode(1006, true, 160, 43);
    r.set_mode(1003, true, 160, 43);
    for x in 0..1000 {
        r.feed(x, 0, 0, 0);
    }
    r.feed(999, 0, BTN_LEFT, 0);
    r.feed(8, 18, BTN_LEFT, 0);
    r.feed(8, 799, 0, 0);
    r.feed(8, 799, BTN_RIGHT, -1);
    r.feed(8, 799, 0, 0);
    r.feed(0, 0, 0, -1);
    r.feed(0, 0, 0, 1);
    assert_eq!(
        drain(&mut r, 2),
        b"\x1b[<35;125;1M\x1b[<0;125;1M\x1b[<32;2;2M\x1b[<0;2;43m\x1b[<64;1;1M\x1b[<65;1;1M"
    );
}

use crate::drivers::console_layout::{cell_at, console_grid, CHAR_HEIGHT, STATUS_BAR_HEIGHT};
use crate::drivers::framebuffer;

pub fn grid_matches_framebuffer() {
    let (width, height) = framebuffer::dimensions();
    assert_kernel!(width > 0 && height > 0, "framebuffer reports a size");
    let (cols, rows) = framebuffer::console().text_grid();
    let expected = console_grid(width, height);
    assert_eq_kernel!(
        (cols, rows),
        expected,
        "console grid is derived from the framebuffer size"
    );
    // A corner-to-corner drag must be representable: the bottom-right screen
    assert_eq_kernel!(
        cell_at(width - 1, height - 1, cols, rows),
        (cols - 1, rows - 1),
        "bottom-right pixel maps to the last console cell"
    );
    // The grid fills the height down to the status bar and never overlaps it.
    let text_px = rows * CHAR_HEIGHT;
    assert_kernel!(
        text_px + STATUS_BAR_HEIGHT <= height,
        "text grid must not paint over the status bar"
    );
    assert_kernel!(
        height - (text_px + STATUS_BAR_HEIGHT) < CHAR_HEIGHT,
        "at most one cell of height may stay unused"
    );
    // The regression shape: a 37-row fixed grid could not reach the bottom
    if height >= 1080 {
        assert_kernel!(
            rows > 37,
            "rows must exceed the retired fixed-grid cap on tall screens"
        );
    }
}

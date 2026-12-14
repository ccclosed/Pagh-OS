//! Terminal cell widths, independent of rasterized glyph availability.
//!
//! Uses the same Unicode 16 tables as the userspace terminal. Combining/format
//! scalars are currently ignored rather than composed into a grapheme.

#[path = "../../rust-apps/pagh-terminal/src/font_index.rs"]
mod font_index;
#[path = "../../rust-apps/pagh-terminal/src/unicode_tables.rs"]
mod tables;

pub const CELL_WIDTH: usize = 8;
pub const CELL_HEIGHT: usize = 18;
pub const WIDE_WIDTH: usize = 2 * CELL_WIDTH;
const NARROW_GLYPH_BYTES: usize = CELL_WIDTH * CELL_HEIGHT;
const WIDE_GLYPH_BYTES: usize = WIDE_WIDTH * CELL_HEIGHT;

static NARROW_BYTES: &[u8] = include_bytes!("../../rust-apps/pagh-terminal/assets/font8x18.bin");
static WIDE_BYTES: &[u8] = include_bytes!("../../rust-apps/pagh-terminal/assets/font_wide8x18.bin");

fn contains(ranges: &[(u32, u32)], value: u32) -> bool {
    let index = ranges.partition_point(|&(start, _)| start <= value);
    index != 0 && value <= ranges[index - 1].1
}

pub fn width(codepoint: u32) -> usize {
    if codepoint < 0x20
        || (0x7F..=0x9F).contains(&codepoint)
        || contains(tables::ZERO_WIDTH, codepoint)
    {
        0
    } else if contains(tables::WIDE, codepoint) {
        2
    } else {
        1
    }
}

pub fn narrow_glyph(codepoint: u32) -> Option<&'static [u8]> {
    let index = font_index::NARROW_CODEPOINTS
        .binary_search(&codepoint)
        .ok()?;
    let start = index * NARROW_GLYPH_BYTES;
    Some(&NARROW_BYTES[start..start + NARROW_GLYPH_BYTES])
}

pub fn wide_glyph(codepoint: u32) -> Option<&'static [u8]> {
    let index = font_index::WIDE_CODEPOINTS.binary_search(&codepoint).ok()?;
    let start = index * WIDE_GLYPH_BYTES;
    Some(&WIDE_BYTES[start..start + WIDE_GLYPH_BYTES])
}

#[cfg(test)]
mod tests {
    #[test]
    fn terminal_widths() {
        for ch in ['A', 'Я', 'ё', '\u{FFFD}'] {
            assert_eq!(super::width(ch as u32), 1);
        }
        for ch in ['界', '😀', 'Ａ'] {
            assert_eq!(super::width(ch as u32), 2);
        }
        for ch in ['\u{0301}', '\u{200D}', '\u{FE0F}'] {
            assert_eq!(super::width(ch as u32), 0);
        }
        assert!(super::narrow_glyph('Я' as u32).is_some());
        assert!(super::narrow_glyph('─' as u32).is_some());
        assert!(super::wide_glyph('界' as u32).is_some());
        assert!(super::wide_glyph('😀' as u32).is_none());
    }
}

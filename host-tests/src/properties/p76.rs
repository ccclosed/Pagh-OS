//! P76. VT может перерисовать только часть строки под неподвижной стрелкой.

use crate::cursor::{Pointer, HEIGHT, WIDTH};
use proptest::prelude::*;

fn paint(pos: Option<(usize, usize)>, x: usize, y: usize, bpp: usize, src: &[u8]) -> Vec<u8> {
    let mut row = Vec::with_capacity(src.len());
    Pointer(pos).copy_row(x, y, bpp, src, |offset, bytes| {
        assert_eq!(offset, row.len());
        row.extend_from_slice(bytes);
    });
    assert_eq!(row.len(), src.len());
    row
}

proptest! {
    #[test]
    fn partial_redraw_matches_full_row(
        bpp in 3usize..=4,
        px in 0usize..32,
        y in 0usize..HEIGHT + 2,
        x in 0usize..32,
        width in 1usize..=32,
        src in prop::collection::vec(any::<u8>(), 32 * 4),
    ) {
        let pos = Some((px, 1));
        let full = paint(pos, 0, y, bpp, &src[..32 * bpp]);
        let end = (x + width).min(32);
        let range = x * bpp..end * bpp;
        let piece = paint(pos, x, y, bpp, &src[range.clone()]);
        prop_assert_eq!(&piece, &full[range.clone()]);
        if y == 0 || y > HEIGHT || end <= px || x >= px + WIDTH {
            prop_assert_eq!(&piece, &src[range]);
        }
    }
}

#[test]
fn pointer_follows_position_and_leaves_the_backing_row_intact() {
    for bpp in [3, 4] {
        let src = vec![0x44; 2 * WIDTH * bpp];
        let old = paint(Some((0, 0)), 0, 0, bpp, &src);
        let moved = paint(Some((WIDTH, 0)), 0, 0, bpp, &src);
        let mid = WIDTH * bpp;
        assert_eq!(&old[..3], &[0; 3]);
        let inside = paint(Some((0, 0)), 0, 2, bpp, &src);
        assert_eq!(&inside[bpp..bpp + 3], &[255; 3]);
        assert_eq!(&old[bpp..], &src[bpp..]);
        assert_eq!(&moved[..mid], &src[..mid]);
        assert_eq!(&moved[mid..], &old[..mid]);
        assert_eq!(paint(None, 0, 0, bpp, &src), src);
    }
}

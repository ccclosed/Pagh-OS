//! Стрелка физической консоли. Пиксели под ней всегда берутся из текущего
//! кадра: прокрутка и частичная перерисовка VT не оставляют старого фона.

pub const WIDTH: usize = 11;
pub const HEIGHT: usize = 19;

/// `#` — чёрная граница, `o` — белая заливка, пробел — прозрачно.
static ARROW: [&str; HEIGHT] = [
    "#",
    "##",
    "#o#",
    "#oo#",
    "#ooo#",
    "#oooo#",
    "#ooooo#",
    "#oooooo#",
    "#ooooooo#",
    "#oooooooo#",
    "#ooooo#####",
    "#oo#oo#",
    "#o# #oo#",
    "##  #oo#",
    "#    #oo#",
    "      #oo#",
    "      #oo#",
    "       #o#",
    "       ##",
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Pointer(pub Option<(usize, usize)>);

impl Pointer {
    /// Вывести горизонтальный отрезок тени с началом в (x, y). Обычная
    /// строка уходит одной копией. На пересечении подменяем только участок
    /// стрелки, сохраняя прозрачные пиксели и четвёртый байт XRGB.
    pub fn copy_row(
        self,
        x: usize,
        y: usize,
        bpp: usize,
        src: &[u8],
        mut copy: impl FnMut(usize, &[u8]),
    ) {
        let Some((px, py)) = self.0 else {
            return copy(0, src);
        };
        let Some(row) = ARROW.get(y.wrapping_sub(py)) else {
            return copy(0, src);
        };
        let skip = x.saturating_sub(px);
        let start = px.saturating_sub(x);
        if !(3..=4).contains(&bpp) || skip >= row.len() || start >= src.len() / bpp {
            return copy(0, src);
        }
        let count = (row.len() - skip).min(src.len() / bpp - start);
        let begin = start * bpp;
        let end = begin + count * bpp;
        let mut pixels = [0u8; WIDTH * 4];
        let span = &mut pixels[..end - begin];
        span.copy_from_slice(&src[begin..end]);
        for (pixel, mask) in span.chunks_exact_mut(bpp).zip(&row.as_bytes()[skip..]) {
            match mask {
                b'#' => pixel[..3].fill(0),
                b'o' => pixel[..3].fill(255),
                _ => (),
            }
        }
        if begin != 0 {
            copy(0, &src[..begin]);
        }
        copy(begin, span);
        if end != src.len() {
            copy(end, &src[end..]);
        }
    }
}

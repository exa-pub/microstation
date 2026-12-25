//! RGB565 logical framebuffer → the panel's 1-bit RAM format, one row at a time.
//!
//! The station keeps an RGB565 framebuffer as the single source of truth (ARCHITECTURE §2, §5b);
//! the panel wants 1 bit per pixel, MSB first, a [`Glass`] row after the other, **1 = white,
//! 0 = black** (SSD1681 datasheet p. 22, command 0x24). Nothing here keeps a second frame:
//! [`pack_row`] produces one row of a window straight from the source, the driver sends it and
//! forgets it.
//!
//! * Quantisation: [`Mono::Threshold`] reproduces `uikit::Color::to_mono` exactly (same RGB565 →
//!   RGB888 expansion, same `(2R + 5G + B) / 8 >= 128` rule), so the paper theme's pure black and
//!   white survive untouched. [`Mono::Bayer4`] and friends add an ordered dither for pictures;
//!   pure black and pure white are fixed points of every mode, so a dithered mode can stay on for
//!   the whole screen without touching text.
//! * The dither pattern is anchored to **panel** coordinates: a window converted on its own gives
//!   the same bits as the same area cut out of a full-frame conversion, which is what partial
//!   updates need.
//! * [`Rotation`] maps logical to panel coordinates; a quarter turn swaps the picture's sides.

/// The glass as the controller's RAM addresses it: `width` pixels a row (the source lines, a
/// multiple of 8), `height` rows (the gate lines). "Panel coordinates" are this grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glass {
    /// Pixels a row.
    pub width: u16,
    /// Rows.
    pub height: u16,
}

impl Glass {
    /// Bytes a row.
    pub const fn row_bytes(self) -> usize {
        self.width as usize / 8
    }

    /// Bytes of a whole 1-bit frame.
    pub const fn frame_bytes(self) -> usize {
        self.row_bytes() * self.height as usize
    }

    /// The logical picture's width and height under `rotation`.
    pub const fn logical(self, rotation: Rotation) -> (u16, u16) {
        match rotation {
            Rotation::R0 | Rotation::R180 => (self.width, self.height),
            Rotation::R90 | Rotation::R270 => (self.height, self.width),
        }
    }

    /// The glass behind a logical picture of `width` × `height` under `rotation`.
    pub const fn of_logical(width: u16, height: u16, rotation: Rotation) -> Glass {
        match rotation {
            Rotation::R0 | Rotation::R180 => Glass { width, height },
            Rotation::R90 | Rotation::R270 => Glass {
                width: height,
                height: width,
            },
        }
    }
}

/// A read-only RGB565 picture, `width() × height()` pixels.
pub trait Rgb565Frame {
    /// Width in pixels.
    fn width(&self) -> u16;
    /// Height in pixels.
    fn height(&self) -> u16;
    /// Pixel at (`x`, `y`) as a native RGB565 value (`rrrrrggg gggbbbbb`). Only called with
    /// coordinates inside the picture.
    fn pixel(&self, x: u16, y: u16) -> u16;
    /// Panel row `py`, byte columns `xb0 .. xb0 + out.len()`, into `out`: what [`pack_row`]
    /// says. A frame that is memory has a faster way than a call a pixel.
    fn pack_row(&self, rotation: Rotation, mono: Mono, py: u16, xb0: usize, out: &mut [u8]) {
        pack_pixels(self, rotation, mono, py, xb0, out);
    }
}

impl<T: Rgb565Frame + ?Sized> Rgb565Frame for &T {
    fn width(&self) -> u16 {
        (**self).width()
    }
    fn height(&self) -> u16 {
        (**self).height()
    }
    #[inline]
    fn pixel(&self, x: u16, y: u16) -> u16 {
        (**self).pixel(x, y)
    }
    fn pack_row(&self, rotation: Rotation, mono: Mono, py: u16, xb0: usize, out: &mut [u8]) {
        (**self).pack_row(rotation, mono, py, xb0, out);
    }
}

/// Row-major RGB565 stored as big-endian words (the firmware's `FrameBuf`, which keeps the
/// LCD wire order), each pixel shown `scale` times as wide and high.
#[derive(Debug, Clone, Copy)]
pub struct BeWords<'a> {
    data: &'a [u16],
    /// As stored.
    width: u16,
    height: u16,
    scale: u16,
}

impl<'a> BeWords<'a> {
    /// A view of `data` (`width * height` words). `None` if the length does not match.
    pub fn new(data: &'a [u16], width: u16, height: u16) -> Option<Self> {
        (data.len() == width as usize * height as usize).then_some(Self {
            data,
            width,
            height,
            scale: 1,
        })
    }

    /// The same picture with every pixel doubled: twice as wide and high.
    pub fn doubled(self) -> Self {
        Self { scale: 2, ..self }
    }
}

impl Rgb565Frame for BeWords<'_> {
    fn width(&self) -> u16 {
        self.width * self.scale
    }
    fn height(&self) -> u16 {
        self.height * self.scale
    }
    #[inline]
    fn pixel(&self, x: u16, y: u16) -> u16 {
        let (x, y) = (x / self.scale, y / self.scale);
        u16::from_be(self.data[y as usize * self.width as usize + x as usize])
    }
    /// Where a glass row is a row of the picture, eight pixels at a time: most of a page is
    /// plain paper, and black and white are fixed points of every [`Mono`].
    /// (The whole glass goes through here at every full refresh, beside the audio:
    /// docs/decisions/ui-frames.md.)
    fn pack_row(&self, rotation: Rotation, mono: Mono, py: u16, xb0: usize, out: &mut [u8]) {
        let (w, scale) = (self.width as usize, self.scale as usize);
        let from = (py / self.scale) as usize * w + xb0 * 8 / scale;
        let row = self.data.get(from..from + out.len() * 8 / scale);
        let px = (xb0 * 8) as u16;
        match (rotation, scale, row) {
            (Rotation::R0, 1, Some(row)) => pack_run::<8>(row, mono, px, py, out),
            (Rotation::R0, 2, Some(row)) => pack_run::<4>(row, mono, px, py, out),
            _ => pack_pixels(self, rotation, mono, py, xb0, out),
        }
    }
}

/// A run of stored pixels, `N` to a byte, from panel position (`px`, `py`) on.
fn pack_run<const N: usize>(row: &[u16], mono: Mono, mut px: u16, py: u16, out: &mut [u8]) {
    for (byte, eight) in out.iter_mut().zip(row.as_chunks::<N>().0) {
        let any = eight.iter().fold(0, |a, v| a | v);
        let all = eight.iter().fold(0xFFFF, |a, v| a & v);
        *byte = if any == 0 {
            0
        } else if all == 0xFFFF {
            0xFF
        } else {
            mixed(eight, mono, px, py)
        };
        px += 8;
    }
}

/// The byte of glass pixels that a few stored pixels make.
#[inline(never)]
fn mixed(eight: &[u16], mono: Mono, mut px: u16, py: u16) -> u8 {
    let n = 8 / eight.len() as u16;
    let mut b = 0;
    for &v in eight {
        b = b << n
            | match v {
                0 => 0,
                0xFFFF => (1 << n) - 1,
                v => {
                    let l = luma(u16::from_be(v));
                    (0..n).fold(0, |b, i| b << 1 | mono.is_white(l, px + i, py) as u8)
                }
            };
        px += n;
    }
    b
}

/// Row-major RGB565 stored as little-endian byte pairs.
#[derive(Debug, Clone, Copy)]
pub struct LeBytes<'a> {
    data: &'a [u8],
    width: u16,
    height: u16,
}

impl<'a> LeBytes<'a> {
    /// A view of `data` (`width * height * 2` bytes). `None` if the length does not match.
    pub fn new(data: &'a [u8], width: u16, height: u16) -> Option<Self> {
        (data.len() == width as usize * height as usize * 2).then_some(Self {
            data,
            width,
            height,
        })
    }
}

impl Rgb565Frame for LeBytes<'_> {
    fn width(&self) -> u16 {
        self.width
    }
    fn height(&self) -> u16 {
        self.height
    }
    #[inline]
    fn pixel(&self, x: u16, y: u16) -> u16 {
        let o = (y as usize * self.width as usize + x as usize) * 2;
        u16::from_le_bytes([self.data[o], self.data[o + 1]])
    }
}

/// Row-major RGB565 as native `u16` values.
#[derive(Debug, Clone, Copy)]
pub struct Words<'a> {
    data: &'a [u16],
    width: u16,
    height: u16,
}

impl<'a> Words<'a> {
    /// A view of `data` (`width * height` values). `None` if the length does not match.
    pub fn new(data: &'a [u16], width: u16, height: u16) -> Option<Self> {
        (data.len() == width as usize * height as usize).then_some(Self {
            data,
            width,
            height,
        })
    }
}

impl Rgb565Frame for Words<'_> {
    fn width(&self) -> u16 {
        self.width
    }
    fn height(&self) -> u16 {
        self.height
    }
    #[inline]
    fn pixel(&self, x: u16, y: u16) -> u16 {
        self.data[y as usize * self.width as usize + x as usize]
    }
}

/// Luminance 0..=255 of an RGB565 value: `(2R + 5G + B) / 8` on the 8-bit expansion that
/// `crates/uikit` uses (`Color::to_rgb888`), so that thresholding at 128 equals `Color::to_mono`.
#[inline]
pub const fn luma(rgb565: u16) -> u8 {
    let r = (rgb565 >> 11) as u32;
    let g = ((rgb565 >> 5) & 0x3F) as u32;
    let b = (rgb565 & 0x1F) as u32;
    let r8 = (r * 255 + 15) / 31;
    let g8 = (g * 255 + 31) / 63;
    let b8 = (b * 255 + 15) / 31;
    ((r8 * 2 + g8 * 5 + b8) / 8) as u8
}

const BAYER2: [[u8; 2]; 2] = [[0, 2], [3, 1]];
const BAYER4: [[u8; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
const BAYER8: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

/// How a pixel becomes black or white.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mono {
    /// White when the luminance is at least the threshold. `Threshold(128)` is
    /// `uikit::Color::to_mono`.
    Threshold(u8),
    /// Ordered dither, 2×2 matrix: 5 grey levels, the coarsest pattern.
    Bayer2,
    /// Ordered dither, 4×4 matrix: 17 grey levels. The recommended mode for pictures (avatars,
    /// screenshots, app surfaces) on a 188 dpi panel.
    #[default]
    Bayer4,
    /// Ordered dither, 8×8 matrix: 65 grey levels, more visible low-frequency texture.
    Bayer8,
}

impl Mono {
    /// The plain threshold `crates/uikit` uses.
    pub const UI: Mono = Mono::Threshold(128);

    /// Whether a pixel of luminance `luma` at **panel** position (`px`, `py`) is white.
    ///
    /// For the dithered modes the per-position threshold is `(2m + 1) · 255 / (2n²)` with `m`
    /// the matrix entry and `n²` the matrix size: always strictly inside 0..255, so luminance 0
    /// is black and 255 is white at every position.
    #[inline]
    pub fn is_white(self, luma: u8, px: u16, py: u16) -> bool {
        let t = match self {
            Mono::Threshold(t) => return luma >= t,
            Mono::Bayer2 => (2 * BAYER2[(py & 1) as usize][(px & 1) as usize] as u32 + 1) * 255 / 8,
            Mono::Bayer4 => {
                (2 * BAYER4[(py & 3) as usize][(px & 3) as usize] as u32 + 1) * 255 / 32
            }
            Mono::Bayer8 => {
                (2 * BAYER8[(py & 7) as usize][(px & 7) as usize] as u32 + 1) * 255 / 128
            }
        };
        luma as u32 > t
    }
}

/// How the logical picture sits on the glass.
///
/// `R0` is the controller's RAM order (logical (x, y) → RAM column x, row y). `R90` turns the
/// picture a quarter turn clockwise on the glass, and so on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    /// The RAM order.
    #[default]
    R0,
    /// A quarter turn clockwise.
    R90,
    /// Upside down.
    R180,
    /// A quarter turn counter-clockwise.
    R270,
}

impl Rotation {
    /// Logical coordinates of the pixel shown at panel position (`px`, `py`).
    #[inline]
    pub const fn to_logical(self, g: Glass, px: u16, py: u16) -> (u16, u16) {
        match self {
            Rotation::R0 => (px, py),
            Rotation::R90 => (py, g.width - 1 - px),
            Rotation::R180 => (g.width - 1 - px, g.height - 1 - py),
            Rotation::R270 => (g.height - 1 - py, px),
        }
    }

    /// Panel position at which logical pixel (`x`, `y`) is shown.
    #[inline]
    pub const fn to_panel(self, g: Glass, x: u16, y: u16) -> (u16, u16) {
        match self {
            Rotation::R0 => (x, y),
            Rotation::R90 => (g.width - 1 - y, x),
            Rotation::R180 => (g.width - 1 - x, g.height - 1 - y),
            Rotation::R270 => (y, g.height - 1 - x),
        }
    }

    /// The panel-space rectangle covered by a logical rectangle (non-empty, inside the screen).
    pub fn rect_to_panel(self, g: Glass, r: Rect) -> Rect {
        let (ax, ay) = self.to_panel(g, r.x, r.y);
        let (bx, by) = self.to_panel(g, r.x + r.w - 1, r.y + r.h - 1);
        let (x0, x1) = (ax.min(bx), ax.max(bx));
        let (y0, y1) = (ay.min(by), ay.max(by));
        Rect {
            x: x0,
            y: y0,
            w: x1 - x0 + 1,
            h: y1 - y0 + 1,
        }
    }
}

/// A rectangle in pixels, already clipped to the screen (`w`, `h` ≥ 1 unless built by hand).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Left edge.
    pub x: u16,
    /// Top edge.
    pub y: u16,
    /// Width.
    pub w: u16,
    /// Height.
    pub h: u16,
}

impl Rect {
    /// Clip a signed rectangle (the shape of `uikit::Rect`: `x`, `y`, `w`, `h` as `i32`) to a
    /// screen of `width` × `height`. `None` when nothing of it is visible.
    pub fn clipped(x: i32, y: i32, w: i32, h: i32, width: u16, height: u16) -> Option<Rect> {
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = x.saturating_add(w).min(width as i32);
        let y1 = y.saturating_add(h).min(height as i32);
        (x1 > x0 && y1 > y0).then(|| Rect {
            x: x0 as u16,
            y: y0 as u16,
            w: (x1 - x0) as u16,
            h: (y1 - y0) as u16,
        })
    }

    /// Area in pixels.
    pub const fn area(&self) -> u32 {
        self.w as u32 * self.h as u32
    }
}

/// A byte-aligned window of the panel RAM: columns `xb0..=xb1` in bytes (8 pixels each), rows
/// `y0..=y1`. This is the unit of the controller's RAM window (commands 0x44 / 0x45).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// First byte column.
    pub xb0: u16,
    /// Last byte column, inclusive.
    pub xb1: u16,
    /// First row.
    pub y0: u16,
    /// Last row, inclusive.
    pub y1: u16,
}

impl Window {
    /// The whole glass.
    pub const fn full(g: Glass) -> Window {
        Window {
            xb0: 0,
            xb1: g.width / 8 - 1,
            y0: 0,
            y1: g.height - 1,
        }
    }

    /// The smallest byte-aligned window containing a panel-space rectangle.
    pub fn covering(r: Rect) -> Window {
        debug_assert!(r.w > 0 && r.h > 0);
        Window {
            xb0: r.x / 8,
            xb1: (r.x + r.w - 1) / 8,
            y0: r.y,
            y1: r.y + r.h - 1,
        }
    }

    /// The smallest window containing both.
    pub fn union(self, o: Window) -> Window {
        Window {
            xb0: self.xb0.min(o.xb0),
            xb1: self.xb1.max(o.xb1),
            y0: self.y0.min(o.y0),
            y1: self.y1.max(o.y1),
        }
    }

    /// Bytes per row of the window.
    pub const fn row_bytes(&self) -> usize {
        (self.xb1 - self.xb0) as usize + 1
    }

    /// Number of rows.
    pub const fn rows(&self) -> usize {
        (self.y1 - self.y0) as usize + 1
    }

    /// Total bytes of the window.
    pub const fn bytes(&self) -> usize {
        self.row_bytes() * self.rows()
    }

    /// Pixels covered.
    pub const fn pixels(&self) -> u32 {
        (self.bytes() * 8) as u32
    }
}

/// The byte-aligned window of glass `g` that covers a set of **logical** dirty rectangles (given
/// as `(x, y, w, h)` in `i32`, as `uikit::Rect` has them) under a rotation. `None` when nothing
/// visible is dirty.
pub fn window_of<I>(dirty: I, rotation: Rotation, g: Glass) -> Option<Window>
where
    I: IntoIterator<Item = (i32, i32, i32, i32)>,
{
    let (lw, lh) = g.logical(rotation);
    let mut out: Option<Window> = None;
    for (x, y, w, h) in dirty {
        if let Some(r) = Rect::clipped(x, y, w, h, lw, lh) {
            let win = Window::covering(rotation.rect_to_panel(g, r));
            out = Some(match out {
                Some(o) => o.union(win),
                None => win,
            });
        }
    }
    out
}

/// Convert panel row `py`, byte columns `xb0 .. xb0 + out.len()`, into `out` (MSB = leftmost
/// pixel, 1 = white).
///
/// The glass is the frame turned back by `rotation` (the frame's size is checked by the callers
/// in this crate).
#[inline]
pub fn pack_row<F: Rgb565Frame>(
    frame: &F,
    rotation: Rotation,
    mono: Mono,
    py: u16,
    xb0: usize,
    out: &mut [u8],
) {
    frame.pack_row(rotation, mono, py, xb0, out);
}

/// ... of any frame, pixel by pixel.
fn pack_pixels<F: Rgb565Frame + ?Sized>(
    frame: &F,
    rotation: Rotation,
    mono: Mono,
    py: u16,
    xb0: usize,
    out: &mut [u8],
) {
    let g = Glass::of_logical(frame.width(), frame.height(), rotation);
    for (i, byte) in out.iter_mut().enumerate() {
        let px0 = ((xb0 + i) * 8) as u16;
        let mut b = 0u8;
        for bit in 0..8u16 {
            let px = px0 + bit;
            let (x, y) = rotation.to_logical(g, px, py);
            if mono.is_white(luma(frame.pixel(x, y)), px, py) {
                b |= 0x80 >> bit;
            }
        }
        *byte = b;
    }
}

/// Convert a whole window into `out` (`window.bytes()` long), row after row. For hosts and tests;
/// the driver itself goes row by row through [`pack_row`].
pub fn pack_window<F: Rgb565Frame>(
    frame: &F,
    rotation: Rotation,
    mono: Mono,
    window: Window,
    out: &mut [u8],
) {
    let rb = window.row_bytes();
    for (r, row) in out.chunks_exact_mut(rb).take(window.rows()).enumerate() {
        pack_row(
            frame,
            rotation,
            mono,
            window.y0 as u16 + r as u16,
            window.xb0 as usize,
            row,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn luma_matches_the_ui_rule_at_the_ends_and_in_the_middle() {
        assert_eq!(luma(0x0000), 0);
        assert_eq!(luma(0xFFFF), 255);
        // pure red, green, blue: weights 2/8, 5/8, 1/8
        assert_eq!(luma(0xF800), 63);
        assert_eq!(luma(0x07E0), 159);
        assert_eq!(luma(0x001F), 31);
    }

    #[test]
    fn black_and_white_are_fixed_points_of_every_mode() {
        for mode in [
            Mono::UI,
            Mono::Threshold(1),
            Mono::Threshold(255),
            Mono::Bayer2,
            Mono::Bayer4,
            Mono::Bayer8,
        ] {
            for py in 0..16 {
                for px in 0..16 {
                    assert!(!mode.is_white(0, px, py), "{mode:?}");
                    assert!(mode.is_white(255, px, py), "{mode:?}");
                }
            }
        }
    }

    #[test]
    fn dither_density_follows_the_grey_level() {
        // Over one matrix period the number of white pixels grows monotonically with the
        // luminance and reaches every level once.
        for (mode, n) in [(Mono::Bayer2, 2u16), (Mono::Bayer4, 4), (Mono::Bayer8, 8)] {
            let mut last = 0;
            let mut seen = [false; 65];
            for l in 0..=255u8 {
                let white = (0..n)
                    .flat_map(|y| (0..n).map(move |x| (x, y)))
                    .filter(|&(x, y)| mode.is_white(l, x, y))
                    .count();
                assert!(white >= last);
                last = white;
                seen[white] = true;
                // within one level of the ideal density
                let ideal = l as f32 / 255.0 * (n * n) as f32;
                assert!((white as f32 - ideal).abs() <= 1.0, "{mode:?} {l}");
            }
            assert!(seen[..=(n * n) as usize].iter().all(|s| *s), "{mode:?}");
        }
    }

    const G: Glass = Glass {
        width: 200,
        height: 200,
    };
    /// A glass that is not square: the 2.9" 128 × 296.
    const TALL: Glass = Glass {
        width: 128,
        height: 296,
    };

    #[test]
    fn rotations_are_bijections_and_inverse_to_each_other() {
        for g in [G, TALL] {
            for rot in [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270] {
                let (lw, lh) = g.logical(rot);
                for &(x, y) in &[
                    (0u16, 0u16),
                    (lw - 1, 0),
                    (0, lh - 1),
                    (lw - 1, lh - 1),
                    (17, 33),
                ] {
                    let (px, py) = rot.to_panel(g, x, y);
                    assert!(px < g.width && py < g.height);
                    assert_eq!(rot.to_logical(g, px, py), (x, y), "{rot:?}");
                }
                assert_eq!(Glass::of_logical(lw, lh, rot), g);
            }
        }
        // a quarter turn clockwise moves the logical origin to the top right corner
        assert_eq!(Rotation::R90.to_panel(G, 0, 0), (199, 0));
        assert_eq!(Rotation::R180.to_panel(G, 0, 0), (199, 199));
        assert_eq!(Rotation::R270.to_panel(G, 0, 0), (0, 199));
        assert_eq!(Rotation::R270.to_panel(TALL, 0, 0), (0, 295));
        assert_eq!(TALL.logical(Rotation::R90), (296, 128));
    }

    #[test]
    fn rect_to_panel_covers_exactly_the_rotated_pixels() {
        let r = Rect {
            x: 10,
            y: 20,
            w: 30,
            h: 5,
        };
        assert_eq!(Rotation::R0.rect_to_panel(G, r), r);
        let p = Rotation::R90.rect_to_panel(G, r);
        assert_eq!((p.x, p.y, p.w, p.h), (175, 10, 5, 30));
        let p = Rotation::R180.rect_to_panel(G, r);
        assert_eq!((p.x, p.y, p.w, p.h), (160, 175, 30, 5));
        let p = Rotation::R270.rect_to_panel(G, r);
        assert_eq!((p.x, p.y, p.w, p.h), (20, 160, 5, 30));
    }

    #[test]
    fn clipping_and_window_alignment() {
        assert_eq!(Rect::clipped(-5, -5, 3, 3, 200, 200), None);
        assert_eq!(Rect::clipped(300, 0, 10, 10, 200, 200), None);
        assert_eq!(Rect::clipped(0, 0, 0, 10, 200, 200), None);
        assert_eq!(
            Rect::clipped(-5, 190, 20, 50, 200, 200),
            Some(Rect {
                x: 0,
                y: 190,
                w: 15,
                h: 10
            })
        );
        let w = Window::covering(Rect {
            x: 9,
            y: 3,
            w: 8,
            h: 2,
        });
        assert_eq!((w.xb0, w.xb1, w.y0, w.y1), (1, 2, 3, 4));
        assert_eq!(w.bytes(), 4);
        assert_eq!(Window::full(G).bytes(), G.frame_bytes());
        assert_eq!(Window::full(TALL).bytes(), 16 * 296);
        assert_eq!(
            window_of([(0, 0, 0, 0), (-10, -10, 5, 5)], Rotation::R0, G),
            None
        );
        let w = window_of([(0, 0, 1, 1), (199, 199, 1, 1)], Rotation::R0, G).unwrap();
        assert_eq!(w, Window::full(G));
        assert_eq!(
            window_of([(i32::MAX - 1, 0, i32::MAX, 5)], Rotation::R0, G),
            None
        );
        // under R90 a landscape picture's bottom right pixel is the tall glass's last row, first
        // byte; the rectangle is clipped to the logical size
        let w = window_of([(295, 127, 10, 10)], Rotation::R90, TALL).unwrap();
        assert_eq!((w.xb0, w.xb1, w.y0, w.y1), (0, 0, 295, 295));
    }

    /// `BeWords`'s own way against the pixel by pixel one: every turn, mode and scale, pure and
    /// shaded pixels, whole rows and parts.
    #[test]
    fn rows_from_memory_are_the_pixels() {
        // (a picture of 48 x 32: mostly black and white, some shades)
        let words: [u16; 48 * 32] = core::array::from_fn(|i| {
            let r = (i as u32).wrapping_mul(2_654_435_761) >> 13;
            match r % 5 {
                0 | 1 => 0,
                2 | 3 => 0xFFFF,
                _ => r as u16,
            }
        });
        let be = words.map(u16::to_be);
        /// (a view without a way of its own)
        struct Plain<'a>(BeWords<'a>);
        impl Rgb565Frame for Plain<'_> {
            fn width(&self) -> u16 {
                self.0.width()
            }
            fn height(&self) -> u16 {
                self.0.height()
            }
            fn pixel(&self, x: u16, y: u16) -> u16 {
                self.0.pixel(x, y)
            }
        }
        let one = BeWords::new(&be, 48, 32).unwrap();
        for frame in [one, one.doubled()] {
            for rot in [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270] {
                let g = Glass::of_logical(frame.width(), frame.height(), rot);
                for mono in [Mono::UI, Mono::Bayer2, Mono::Bayer4, Mono::Bayer8] {
                    for py in 0..g.height {
                        for xb0 in [0, 1, g.row_bytes() - 1] {
                            let n = g.row_bytes() - xb0;
                            let (mut a, mut b) = ([0u8; 12], [0u8; 12]);
                            pack_row(&frame, rot, mono, py, xb0, &mut a[..n]);
                            pack_row(&Plain(frame), rot, mono, py, xb0, &mut b[..n]);
                            assert_eq!(a, b, "{rot:?} {mono:?} row {py} from {xb0}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn views_agree_on_the_pixel_value() {
        let words = [0x1234u16, 0xF81F, 0x07E0, 0xFFFF];
        let be = words.map(u16::to_be);
        let le: [u8; 8] = [0x34, 0x12, 0x1F, 0xF8, 0xE0, 0x07, 0xFF, 0xFF];
        let w = Words::new(&words, 2, 2).unwrap();
        let b = BeWords::new(&be, 2, 2).unwrap();
        let l = LeBytes::new(&le, 2, 2).unwrap();
        for y in 0..2 {
            for x in 0..2 {
                assert_eq!(w.pixel(x, y), b.pixel(x, y));
                assert_eq!(w.pixel(x, y), l.pixel(x, y));
            }
        }
        assert!(Words::new(&words, 3, 2).is_none());
        assert!(BeWords::new(&be, 2, 3).is_none());
        assert!(LeBytes::new(&le, 1, 1).is_none());
    }
}

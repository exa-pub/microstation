//! Clipped drawing primitives on top of any `DrawTarget<Color = Rgb565>`.
//!
//! Everything is drawn directly into the target (no intermediate buffer):
//! solid fills go through `fill_solid`, anti-aliased shapes and glyphs through
//! short `fill_contiguous` runs of pre-blended colours. Anti-aliasing never
//! reads the target back: the caller states the backdrop colour the shape
//! sits on, which is always known in this UI.

use alloc::string::String;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{Point, Size};
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::primitives::Rectangle;

use crate::color::{Color, Theme};
use crate::geom::Rect;

/// The two operations the canvas needs from a render target.
///
/// Implemented for every `DrawTarget<Color = Rgb565>` through [`Target`];
/// object-safe so that all drawing code is compiled once.
pub trait Surface {
    /// Fill a rectangle (already clipped to the screen and the clip).
    fn fill(&mut self, r: Rect, c: Color);
    /// Write a horizontal run of pixels starting at (`x`, `y`).
    fn run(&mut self, x: i32, y: i32, px: &[Color]);
    /// True if the surface wants to hear about every line of text that is
    /// drawn ([`Surface::text`]). Render targets do not (the default).
    fn wants_text(&self) -> bool {
        false
    }
    /// A line of text was drawn (only called if [`Surface::wants_text`]).
    fn text(&mut self, _run: TextRun) {}
}

/// One line of text as a frontend painted it (a frontend's `text_runs`). Independent of theme
/// and colours, so tools can find "the row that says About" without matching pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextRun {
    /// The visible part of the line box: from the first pen position to
    /// the last, one line high, clipped as the text was.
    pub rect: Rect,
    /// The characters drawn, in order: markdown markers removed, emoji
    /// sequences as one U+FFFD, no trailing spaces. A line that was cut
    /// ends with `…` (after a space, if the cut fell behind one): drawing
    /// this string in [`TextRun::face`] gives the same pixels, unless the
    /// line mixes faces (bold or code spans).
    pub text: String,
    /// Name of the face as in [`crate::font::ALL`] (`"small"`, `"body"`, …;
    /// the regular face of a line with mixed styles).
    pub face: &'static str,
    /// Part of the line box was outside the clip (e.g. a row scrolled half
    /// out of view).
    pub clipped: bool,
}

/// Adapter from an `embedded-graphics` draw target to [`Surface`].
/// Remembers the first error the target reported.
pub struct Target<'a, D: DrawTarget<Color = Rgb565>> {
    target: &'a mut D,
    err: Option<D::Error>,
}

impl<'a, D: DrawTarget<Color = Rgb565>> Target<'a, D> {
    /// Wrap a draw target.
    pub fn new(target: &'a mut D) -> Self {
        Self { target, err: None }
    }

    /// The first error reported by the target, if any.
    pub fn finish(self) -> Result<(), D::Error> {
        match self.err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl<D: DrawTarget<Color = Rgb565>> Surface for Target<'_, D> {
    fn fill(&mut self, r: Rect, c: Color) {
        if let Err(e) = self.target.fill_solid(&r.into(), c.into()) {
            self.err.get_or_insert(e);
        }
    }

    fn run(&mut self, x: i32, y: i32, px: &[Color]) {
        let area = Rectangle::new(Point::new(x, y), Size::new(px.len() as u32, 1));
        if let Err(e) = self
            .target
            .fill_contiguous(&area, px.iter().map(|&c| Rgb565::from(c)))
        {
            self.err.get_or_insert(e);
        }
    }
}

/// Longest pixel run assembled on the stack.
const RUN: usize = 64;

/// A clipped drawing context.
pub struct Canvas<'a> {
    s: &'a mut dyn Surface,
    clip: Rect,
    /// The active theme.
    pub th: &'static Theme,
}

/// Coverage (of 15) from which a glyph pixel is inked on 1-bit screens.
const MONO_CUT: u8 = 7;

impl<'a> Canvas<'a> {
    /// Canvas over a surface, clipped to `clip` (which must lie on the screen).
    pub fn new(s: &'a mut dyn Surface, clip: Rect, th: &'static Theme) -> Self {
        Self { s, clip, th }
    }

    /// On 1-bit themes every colour is forced to black or white.
    #[inline]
    fn q(&self, c: Color) -> Color {
        if self.th.mono {
            c.to_mono()
        } else {
            c
        }
    }

    /// Blend `c` over `bg` with coverage 0 ..= 32 (a hard threshold on
    /// 1-bit themes).
    #[inline]
    fn blend(&self, bg: Color, c: Color, cov: u32) -> Color {
        if self.th.mono {
            if cov >= 16 {
                c.to_mono()
            } else {
                bg.to_mono()
            }
        } else {
            bg.mix(c, cov)
        }
    }

    /// Colour ramp for [`Canvas::mask4`]: entry `i` is `bg` blended with
    /// `fg` at coverage `i`/15.
    pub fn ramp(&self, fg: Color, bg: Color) -> [Color; 16] {
        let mut r = [self.q(bg); 16];
        for (i, e) in r.iter_mut().enumerate().skip(1) {
            *e = if self.th.mono {
                if i as u8 >= MONO_CUT {
                    fg.to_mono()
                } else {
                    bg.to_mono()
                }
            } else {
                bg.mix4(fg, i as u8)
            };
        }
        r
    }

    /// Current clip rectangle.
    pub fn clip(&self) -> Rect {
        self.clip
    }

    /// True if drawn text is being recorded (see [`Surface::wants_text`]).
    pub(crate) fn wants_text(&self) -> bool {
        self.s.wants_text()
    }

    /// Report a drawn line of text with its unclipped line box.
    pub(crate) fn note_text(&mut self, r: Rect, text: String, face: &'static str) {
        let rect = r.intersect(&self.clip);
        if !rect.is_empty() && !text.is_empty() {
            self.s.text(TextRun {
                rect,
                text,
                face,
                clipped: rect != r,
            });
        }
    }

    /// Narrow the clip to its intersection with `r`; returns the previous
    /// clip for [`Canvas::set_clip`].
    pub fn push_clip(&mut self, r: Rect) -> Rect {
        let old = self.clip;
        self.clip = old.intersect(&r);
        old
    }

    /// Restore a clip returned by [`Canvas::push_clip`].
    pub fn set_clip(&mut self, r: Rect) {
        self.clip = r;
    }

    /// True if `r` intersects the clip (cheap early-out for widgets).
    pub fn visible(&self, r: Rect) -> bool {
        self.clip.intersects(&r)
    }

    /// Solid rectangle.
    pub fn fill(&mut self, r: Rect, c: Color) {
        let r = r.intersect(&self.clip);
        if !r.is_empty() {
            let c = self.q(c);
            self.s.fill(r, c);
        }
    }

    /// Clipped horizontal run of arbitrary colours.
    fn run(&mut self, x: i32, y: i32, px: &[Color]) {
        if y < self.clip.y || y >= self.clip.bottom() {
            return;
        }
        let x0 = x.max(self.clip.x);
        let x1 = (x + px.len() as i32).min(self.clip.right());
        if x1 > x0 {
            self.s.run(x0, y, &px[(x0 - x) as usize..(x1 - x) as usize]);
        }
    }

    /// Filled rounded rectangle with anti-aliased corners. `bg` is the
    /// colour around it; pixels outside the shape are left untouched.
    pub fn round_rect(&mut self, r: Rect, radius: i32, c: Color, bg: Color) {
        self.round_shape(r, radius, 0, c, bg);
    }

    /// Filled rectangle with a radius per corner (top-left, top-right,
    /// bottom-right, bottom-left), anti-aliased against `bg`. The pixels
    /// outside the rounded corners are painted in `bg`, so the shape must
    /// sit on a uniform backdrop.
    pub fn round_rect4(&mut self, r: Rect, radii: [i32; 4], c: Color, bg: Color) {
        if r.is_empty() || !self.visible(r) {
            return;
        }
        let lim = r.w.min(r.h) / 2;
        let rad = radii.map(|v| v.clamp(0, lim));
        let top = rad[0].max(rad[1]);
        let bottom = rad[2].max(rad[3]);
        // Body: the middle band, then the top and bottom bands between the
        // corner cells.
        self.fill(Rect::new(r.x, r.y + top, r.w, r.h - top - bottom), c);
        self.fill(Rect::new(r.x + rad[0], r.y, r.w - rad[0] - rad[1], top), c);
        self.fill(
            Rect::new(
                r.x + rad[3],
                r.bottom() - bottom,
                r.w - rad[3] - rad[2],
                bottom,
            ),
            c,
        );
        // Corner cells: (radius, cell x, cell y, mirrored in x, mirrored in y, band height).
        let cells = [
            (rad[0], r.x, r.y, false, false, top),
            (rad[1], r.right() - rad[1], r.y, true, false, top),
            (
                rad[2],
                r.right() - rad[2],
                r.bottom() - bottom,
                true,
                true,
                bottom,
            ),
            (rad[3], r.x, r.bottom() - bottom, false, true, bottom),
        ];
        let mut buf = [Color(0); RUN];
        for (rc, cx, cy, flip_x, flip_y, band) in cells {
            if rc == 0 {
                continue;
            }
            let n = rc.min(RUN as i32);
            for j in 0..band {
                // Row index inside the corner's own rc×rc arc (0 = outer edge).
                let arc_row = if flip_y { band - 1 - j } else { j };
                for i in 0..n {
                    let arc_col = if flip_x { rc - 1 - i } else { i };
                    let cov = if arc_row < rc {
                        corner_cov(rc, arc_col, arc_row)
                    } else {
                        32
                    };
                    buf[i as usize] = self.blend(bg, c, cov as u32);
                }
                self.run(cx, cy + j, &buf[..n as usize]);
            }
        }
    }

    /// Rounded rectangle outline of `width` pixels on a uniform `bg`.
    pub fn round_frame(&mut self, r: Rect, radius: i32, width: i32, c: Color, bg: Color) {
        self.round_shape(r, radius, width.max(1), c, bg);
    }

    /// Filled disc of diameter `d` with its top-left corner at (`x`, `y`).
    pub fn disc(&mut self, x: i32, y: i32, d: i32, c: Color, bg: Color) {
        self.round_shape(Rect::new(x, y, d, d), d / 2, 0, c, bg);
    }

    /// Ring of diameter `d` and stroke `width`.
    pub fn ring(&mut self, x: i32, y: i32, d: i32, width: i32, c: Color, bg: Color) {
        self.round_shape(Rect::new(x, y, d, d), d / 2, width.max(1), c, bg);
    }

    /// Shared implementation: `stroke == 0` fills, otherwise draws a frame.
    fn round_shape(&mut self, r: Rect, radius: i32, stroke: i32, c: Color, bg: Color) {
        if r.is_empty() || !self.visible(r) {
            return;
        }
        let rad = radius.clamp(0, r.w.min(r.h) / 2);
        let stroke = if stroke * 2 >= r.w.min(r.h) {
            0
        } else {
            stroke
        };
        if rad == 0 && stroke == 0 {
            self.fill(r, c);
            return;
        }
        let odd_w = r.w - 2 * rad;
        // Straight parts.
        if stroke == 0 {
            self.fill(Rect::new(r.x, r.y + rad, r.w, r.h - 2 * rad), c);
            self.fill(Rect::new(r.x + rad, r.y, odd_w, rad), c);
            self.fill(Rect::new(r.x + rad, r.bottom() - rad, odd_w, rad), c);
        } else {
            self.fill(Rect::new(r.x + rad, r.y, odd_w, stroke), c);
            self.fill(Rect::new(r.x + rad, r.bottom() - stroke, odd_w, stroke), c);
            self.fill(Rect::new(r.x, r.y + rad, stroke, r.h - 2 * rad), c);
            self.fill(
                Rect::new(r.right() - stroke, r.y + rad, stroke, r.h - 2 * rad),
                c,
            );
        }
        if rad == 0 {
            return;
        }
        // Corners: coverage from the distance to the corner circle's centre.
        let inner = rad - stroke;
        let min_cov = if self.th.mono { 16 } else { 1 };
        let mut buf = [Color(0); RUN];
        let mut y = 0;
        while y < rad {
            let top = r.y + y;
            let bot = r.bottom() - 1 - y;
            let rows_visible = (top >= self.clip.y && top < self.clip.bottom())
                || (bot >= self.clip.y && bot < self.clip.bottom());
            if rows_visible {
                let mut x = 0;
                while x < rad {
                    let n = (rad - x).min(RUN as i32);
                    let mut first = n;
                    for i in 0..n {
                        let cov = corner_cov(rad, x + i, y)
                            - if stroke > 0 {
                                inner_cov(rad, inner, x + i, y)
                            } else {
                                0
                            };
                        if cov >= min_cov && first == n {
                            first = i;
                        }
                        buf[i as usize] = self.blend(bg, c, cov.max(0) as u32);
                    }
                    if first < n {
                        let seg = &buf[first as usize..n as usize];
                        self.run(r.x + x + first, top, seg);
                        if bot != top {
                            self.run(r.x + x + first, bot, seg);
                        }
                        // Mirror for the right-hand corners.
                        let mut mir = [Color(0); RUN];
                        let len = seg.len();
                        for (j, px) in seg.iter().enumerate() {
                            mir[len - 1 - j] = *px;
                        }
                        let rx = r.right() - (x + n);
                        self.run(rx, top, &mir[..len]);
                        if bot != top {
                            self.run(rx, bot, &mir[..len]);
                        }
                    }
                    x += n;
                }
            }
            y += 1;
        }
    }

    /// Blit a 4-bpp coverage bitmap (`w`×`h`, nibbles packed row-major from
    /// nibble index `start`) using a 16-entry colour ramp from
    /// [`Canvas::ramp`]. Zero-coverage pixels are skipped.
    #[allow(clippy::too_many_arguments)]
    pub fn mask4(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        data: &[u8],
        start: usize,
        ramp: &[Color; 16],
    ) {
        let b = Rect::new(x, y, w, h).intersect(&self.clip);
        if b.is_empty() {
            return;
        }
        let cut = if self.th.mono { MONO_CUT } else { 1 };
        let mut buf = [Color(0); RUN];
        for row in b.y..b.bottom() {
            let base = start + ((row - y) * w) as usize;
            let mut col = b.x;
            let end = b.right();
            while col < end {
                // Skip transparent pixels, then gather one run.
                let mut n = 0usize;
                let run_x = loop {
                    if col >= end {
                        break col;
                    }
                    let v = nibble(data, base + (col - x) as usize);
                    if v >= cut {
                        break col;
                    }
                    col += 1;
                };
                while col < end && n < RUN {
                    let v = nibble(data, base + (col - x) as usize);
                    if v < cut {
                        break;
                    }
                    buf[n] = ramp[v as usize];
                    n += 1;
                    col += 1;
                }
                if n > 0 {
                    self.s.run(run_x, row, &buf[..n]);
                }
            }
        }
    }

    /// Draw a square RGB565 bitmap (`sw`×`sw`, row-major) scaled to a disc
    /// of diameter `d` with an anti-aliased edge on backdrop `bg`.
    pub fn image_disc(&mut self, x: i32, y: i32, d: i32, src: &[u16], sw: i32, bg: Color) {
        let b = Rect::new(x, y, d, d).intersect(&self.clip);
        if b.is_empty() || sw <= 0 || src.len() < (sw * sw) as usize {
            return;
        }
        let rad = d / 2;
        let min_cov = if self.th.mono { 16 } else { 1 };
        let mut buf = [Color(0); RUN];
        for row in b.y..b.bottom() {
            let j = row - y;
            let qy = j.min(d - 1 - j);
            let mut n = 0usize;
            let mut run_x = b.x;
            for col in b.x..b.right() {
                let i = col - x;
                let qx = i.min(d - 1 - i);
                let cov = if qx < rad && qy < rad {
                    corner_cov(rad, qx, qy)
                } else {
                    32
                };
                if cov >= min_cov {
                    if n == RUN {
                        self.s.run(run_x, row, &buf[..n]);
                        n = 0;
                    }
                    let px = Color(src[((j * sw / d) * sw + i * sw / d) as usize]);
                    if n == 0 {
                        run_x = col;
                    }
                    buf[n] = self.blend(bg, self.q(px), cov as u32);
                    n += 1;
                } else if n > 0 {
                    self.s.run(run_x, row, &buf[..n]);
                    n = 0;
                }
            }
            if n > 0 {
                self.s.run(run_x, row, &buf[..n]);
            }
        }
    }
}

#[inline]
fn nibble(data: &[u8], i: usize) -> u8 {
    match data.get(i >> 1) {
        Some(&b) => {
            if i & 1 == 0 {
                b >> 4
            } else {
                b & 15
            }
        }
        None => 0,
    }
}

/// Integer square root.
fn isqrt(v: u32) -> u32 {
    if v == 0 {
        return 0;
    }
    let mut x = v;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = (x + v / x) / 2;
    }
    x
}

/// Coverage (0 ..= 32) of pixel (`x`, `y`) of a `rad`-sized corner cell by
/// the disc of radius `rad` centred on the cell's inner corner.
fn corner_cov(rad: i32, x: i32, y: i32) -> i32 {
    inner_cov(rad, rad, x, y)
}

/// Same for a concentric disc of radius `r` (used for outlines).
fn inner_cov(rad: i32, r: i32, x: i32, y: i32) -> i32 {
    if r <= 0 {
        return 0;
    }
    let dx = 2 * (rad - x) - 1;
    let dy = 2 * (rad - y) - 1;
    // Only the one-pixel band around the edge needs a square root.
    let d2 = dx * dx + dy * dy;
    if d2 <= (2 * r - 1) * (2 * r - 1) {
        return 32;
    }
    if d2 >= (2 * r + 1) * (2 * r + 1) {
        return 0;
    }
    // dist32 = 32 × distance from the pixel centre to the circle centre.
    let dist32 = isqrt(((dx * dx + dy * dy) as u32) << 8) as i32;
    (32 * r + 16 - dist32).clamp(0, 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isqrt_exact() {
        for v in [0u32, 1, 2, 3, 4, 15, 16, 17, 1 << 20, u32::MAX] {
            let r = isqrt(v) as u64;
            assert!(r * r <= v as u64 && (r + 1) * (r + 1) > v as u64, "{v}");
        }
    }

    #[test]
    fn corner_coverage_monotonic() {
        // Along the diagonal coverage grows towards the centre.
        let mut prev = 0;
        for i in 0..12 {
            let c = corner_cov(12, i, i);
            assert!(c >= prev);
            prev = c;
        }
        assert_eq!(corner_cov(12, 0, 0), 0);
        assert_eq!(corner_cov(12, 11, 11), 32);
    }
}

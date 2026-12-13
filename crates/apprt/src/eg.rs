//! Drawing helpers on `embedded-graphics` (feature `eg`, on by default).
//!
//! A [`crate::Host`] implementation that owns a `DrawTarget<Color = Rgb565>` can delegate its
//! display methods to these functions: [`draw_shape`], [`blit`] and, until the product fonts are
//! wired in, [`text`] / [`text_width`] / [`font_height`], which render the built-in
//! `embedded-graphics` mono fonts (ASCII + Cyrillic, ISO 8859-5 glyph set).

use crate::abi::Font;
use crate::host::{Blit, Shape};
use embedded_graphics::mono_font::iso_8859_5::{FONT_10X20, FONT_6X10, FONT_9X15};
use embedded_graphics::mono_font::{iso_8859_1, iso_8859_15};
use embedded_graphics::mono_font::{MonoFont, MonoTextStyle};
use embedded_graphics::pixelcolor::raw::RawU16;
use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::Rectangle;
use embedded_graphics::text::{Baseline, Text};

/// Converts a raw RGB565 value.
pub fn rgb565(raw: u16) -> Rgb565 {
    Rgb565::from(RawU16::new(raw))
}

/// Horizontal run of pixels `x0..=x1` on row `y`, clipped to `bounds`.
fn span<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    bounds: &Rectangle,
    y: i32,
    x0: i64,
    x1: i64,
    color: Rgb565,
) {
    let left = bounds.top_left.x as i64;
    let right = left + bounds.size.width as i64 - 1;
    let (x0, x1) = (x0.max(left), x1.min(right));
    if x0 <= x1 && y >= bounds.top_left.y && y < bounds.top_left.y + bounds.size.height as i32 {
        let row = Rectangle::new(Point::new(x0 as i32, y), Size::new((x1 - x0 + 1) as u32, 1));
        let _ = target.fill_solid(&row, color);
    }
}

/// Rows of `bounds` that intersect `y0..=y1`.
fn rows(bounds: &Rectangle, y0: i64, y1: i64) -> core::ops::RangeInclusive<i32> {
    let top = bounds.top_left.y as i64;
    let bottom = top + bounds.size.height as i64 - 1;
    (y0.max(top) as i32)..=(y1.min(bottom) as i32)
}

fn isqrt(v: i64) -> i64 {
    if v <= 0 {
        return 0;
    }
    let mut x = v;
    let mut y = (x + 1) / 2;
    while y < x {
        x = y;
        y = (x + v / x) / 2;
    }
    x
}

/// Half-width of a circle of radius `r` at vertical distance `dy` from its centre.
fn half_chord(r: i64, dy: i64) -> i64 {
    // Radius + 0.5 makes small circles look round: compare (2r+1)^2 with (2dy)^2.
    let d = (2 * r + 1) * (2 * r + 1) - 4 * dy * dy;
    if d <= 0 {
        0
    } else {
        isqrt(d) / 2
    }
}

/// Draws one [`Shape`] with scanlines.
///
/// All arithmetic is 64-bit and only rows inside the target are visited, so the cost is bounded
/// by the screen size and any coordinates are safe. (The `embedded-graphics` primitives iterate
/// over the whole shape and overflow `i32` for coordinates in the thousands, which a guest must
/// not be able to trigger.) Drawing errors of the target are ignored: apps cannot act on them.
pub fn draw_shape<D: DrawTarget<Color = Rgb565>>(target: &mut D, shape: Shape, color: u16) {
    let c = rgb565(color);
    let b = target.bounding_box();
    match shape {
        Shape::Pixel { x, y } => span(target, &b, y, x as i64, x as i64, c),
        Shape::Line {
            x0,
            y0,
            x1,
            y1,
            width,
        } => line(target, (x0, y0), (x1, y1), width as i32, c),
        Shape::Rect { x, y, w, h, filled } => round_rect(target, x, y, w, h, 0, filled, c),
        Shape::RoundRect {
            x,
            y,
            w,
            h,
            r,
            filled,
        } => round_rect(target, x, y, w, h, r, filled, c),
        Shape::Circle { cx, cy, r, filled } => {
            if r < 0 {
                return;
            }
            let (cx, cy, r) = (cx as i64, cy as i64, r as i64);
            for y in rows(&b, cy - r, cy + r) {
                let dy = (y as i64 - cy).abs();
                let outer = half_chord(r, dy);
                if filled || dy == r {
                    span(target, &b, y, cx - outer, cx + outer, c);
                } else {
                    // Outline: from this row's edge to where the next row towards the pole starts.
                    let inner = (half_chord(r, dy + 1) + 1).min(outer);
                    span(target, &b, y, cx - outer, cx - inner, c);
                    span(target, &b, y, cx + inner, cx + outer, c);
                }
            }
        }
        Shape::Triangle {
            x0,
            y0,
            x1,
            y1,
            x2,
            y2,
        } => fill_triangle(target, [(x0, y0), (x1, y1), (x2, y2)], c),
    }
}

#[allow(clippy::too_many_arguments)]
fn round_rect<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    r: i32,
    filled: bool,
    c: Rgb565,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    let b = target.bounding_box();
    let (x, y, w, h) = (x as i64, y as i64, w as i64, h as i64);
    let r = (r as i64).clamp(0, (w.min(h) - 1) / 2);
    // How far a row is pulled in by the corner arcs.
    let inset = |row: i64| -> i64 {
        let from_edge = (row - y).min(y + h - 1 - row);
        if from_edge >= r {
            0
        } else {
            r - half_chord(r, r - from_edge).min(r)
        }
    };
    for row in rows(&b, y, y + h - 1) {
        let row64 = row as i64;
        let i = inset(row64);
        let (left, right) = (x + i, x + w - 1 - i);
        if filled || row64 == y || row64 == y + h - 1 {
            span(target, &b, row, left, right, c);
        } else {
            // Outline: cover the horizontal step to the neighbouring row nearer the edge.
            let toward_edge = if row64 - y < y + h - 1 - row64 {
                row64 - 1
            } else {
                row64 + 1
            };
            let step = (inset(toward_edge) - i - 1).max(0);
            span(target, &b, row, left, left + step, c);
            span(target, &b, row, right - step, right, c);
        }
    }
}

/// Fills a triangle (edges included).
pub fn fill_triangle<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    p: [(i32, i32); 3],
    color: Rgb565,
) {
    let b = target.bounding_box();
    let y_min = p.iter().map(|v| v.1).min().unwrap_or(0) as i64;
    let y_max = p.iter().map(|v| v.1).max().unwrap_or(0) as i64;
    for y in rows(&b, y_min, y_max) {
        let (mut left, mut right) = (i64::MAX, i64::MIN);
        for i in 0..3 {
            let (p0, p1) = (p[i], p[(i + 1) % 3]);
            let (lo, hi) = if p0.1 <= p1.1 { (p0, p1) } else { (p1, p0) };
            if y < lo.1 || y > hi.1 {
                continue;
            }
            if lo.1 == hi.1 {
                left = left.min(lo.0.min(hi.0) as i64);
                right = right.max(lo.0.max(hi.0) as i64);
                continue;
            }
            // Intersection of the edge with this row, rounded to the nearest pixel.
            let dy = hi.1 as i64 - lo.1 as i64;
            let num = (hi.0 as i64 - lo.0 as i64) * (y as i64 - lo.1 as i64) * 2 + dy;
            let x = lo.0 as i64 + num.div_euclid(2 * dy);
            left = left.min(x);
            right = right.max(x);
        }
        if left <= right {
            span(target, &b, y, left, right, color);
        }
    }
}

/// Draws a line `width` pixels thick (butt caps). Width 1 is a plain Bresenham-style line.
pub fn line<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    a: (i32, i32),
    b: (i32, i32),
    width: i32,
    color: Rgb565,
) {
    let (dx, dy) = ((b.0 - a.0) as i64, (b.1 - a.1) as i64);
    let bounds = target.bounding_box();
    if width <= 1 {
        if dy == 0 {
            span(
                target,
                &bounds,
                a.1,
                a.0.min(b.0) as i64,
                a.0.max(b.0) as i64,
                color,
            );
        } else if dx.abs() <= dy.abs() {
            // Steep: one pixel per row.
            let (lo, hi) = if a.1 <= b.1 { (a, b) } else { (b, a) };
            let (ddx, ddy) = ((hi.0 - lo.0) as i64, (hi.1 - lo.1) as i64);
            for y in rows(&bounds, lo.1 as i64, hi.1 as i64) {
                let x =
                    lo.0 as i64 + (2 * ddx * (y as i64 - lo.1 as i64) + ddy).div_euclid(2 * ddy);
                span(target, &bounds, y, x, x, color);
            }
        } else {
            // Shallow: one run of pixels per row.
            let (lo, hi) = if a.0 <= b.0 { (a, b) } else { (b, a) };
            let (ddx, ddy) = ((hi.0 - lo.0) as i64, (hi.1 - lo.1) as i64);
            // Row of column x: lo.y + round(ddy * (x - lo.x) / ddx). Invert per row.
            let (y_lo, y_hi) = (lo.1.min(hi.1) as i64, lo.1.max(hi.1) as i64);
            for y in rows(&bounds, y_lo, y_hi) {
                let k = (y as i64 - lo.1 as i64) * ddy.signum();
                // Columns whose rounded row offset equals k: (2k-1)*ddx <= 2*|ddy|*t < (2k+1)*ddx
                let m = 2 * ddy.abs();
                let t0 = ((2 * k - 1) * ddx + m - 1).div_euclid(m);
                let t1 = ((2 * k + 1) * ddx - 1).div_euclid(m);
                let (t0, t1) = (t0.max(0), t1.min(ddx));
                span(
                    target,
                    &bounds,
                    y,
                    lo.0 as i64 + t0,
                    lo.0 as i64 + t1,
                    color,
                );
            }
        }
        return;
    }
    let len = isqrt(dx * dx + dy * dy);
    let w = (width - 1) as i64;
    if len == 0 {
        let half = w / 2;
        for y in rows(&bounds, a.1 as i64 - half, a.1 as i64 - half + w) {
            span(
                target,
                &bounds,
                y,
                a.0 as i64 - half,
                a.0 as i64 - half + w,
                color,
            );
        }
        return;
    }
    // Offset across the line: the normal scaled to `width - 1`, split around the centre line.
    let round_div = |n: i64, d: i64| (2 * n + d).div_euclid(2 * d);
    let full = (round_div(-dy * w, len), round_div(dx * w, len));
    let o1 = (full.0.div_euclid(2), full.1.div_euclid(2));
    let o2 = (o1.0 - full.0, o1.1 - full.1);
    let corner = |p: (i32, i32), o: (i64, i64)| (p.0 + o.0 as i32, p.1 + o.1 as i32);
    let quad = [corner(a, o1), corner(b, o1), corner(b, o2), corner(a, o2)];
    fill_triangle(target, [quad[0], quad[1], quad[2]], color);
    fill_triangle(target, [quad[0], quad[2], quad[3]], color);
}

/// Copies a [`Blit`] to the target, honouring the colour key and the scale. Only source pixels
/// that land inside the target are visited.
pub fn blit<D: DrawTarget<Color = Rgb565>>(target: &mut D, b: Blit<'_>) {
    let scale = b.scale.max(1) as i64;
    let bounds = target.bounding_box();
    let px = |i: usize| u16::from_le_bytes([b.pixels[2 * i], b.pixels[2 * i + 1]]);
    let (w, h) = (b.w as i64, b.h as i64);
    // Visible source rows and columns.
    let top = bounds.top_left.y as i64;
    let bottom = top + bounds.size.height as i64 - 1;
    let left = bounds.top_left.x as i64;
    let right = left + bounds.size.width as i64 - 1;
    let row0 = (top - b.y as i64).div_euclid(scale).max(0);
    let row1 = (bottom - b.y as i64).div_euclid(scale).min(h - 1);
    let col0 = (left - b.x as i64).div_euclid(scale).max(0);
    let col1 = (right - b.x as i64).div_euclid(scale).min(w - 1);
    if scale == 1 && b.key.is_none() && row0 == 0 && col0 == 0 && row1 == h - 1 && col1 == w - 1 {
        // Entirely visible and opaque: one contiguous fill.
        let area = Rectangle::new(Point::new(b.x, b.y), Size::new(b.w, b.h));
        let n = (b.w * b.h) as usize;
        let _ = target.fill_contiguous(&area, (0..n).map(|i| rgb565(px(i))));
        return;
    }
    for row in row0..=row1 {
        // Merge horizontal runs of equal colour into one fill.
        let mut col = col0;
        while col <= col1 {
            let c = px((row * w + col) as usize);
            let mut run = 1;
            while col + run <= col1 && px((row * w + col + run) as usize) == c {
                run += 1;
            }
            if b.key != Some(c) {
                let x0 = b.x as i64 + col * scale;
                for dy in 0..scale {
                    let y = b.y as i64 + row * scale + dy;
                    span(
                        target,
                        &bounds,
                        y as i32,
                        x0,
                        x0 + run * scale - 1,
                        rgb565(c),
                    );
                }
            }
            col += run;
        }
    }
}

/// The font triple standing in for a [`Font`]: (ASCII + Cyrillic, Latin-1, Latin-9), plus the
/// integer magnification.
type FontSet = (
    &'static MonoFont<'static>,
    &'static MonoFont<'static>,
    &'static MonoFont<'static>,
);

fn mono_font(font: Font) -> (FontSet, i32) {
    let small: FontSet = (&FONT_6X10, &iso_8859_1::FONT_6X10, &iso_8859_15::FONT_6X10);
    let medium: FontSet = (&FONT_9X15, &iso_8859_1::FONT_9X15, &iso_8859_15::FONT_9X15);
    let large: FontSet = (
        &FONT_10X20,
        &iso_8859_1::FONT_10X20,
        &iso_8859_15::FONT_10X20,
    );
    match font {
        Font::Small => (small, 1),
        Font::Medium => (medium, 1),
        Font::Large => (large, 1),
        Font::Huge => (large, 2),
    }
}

/// Picks the glyph set that contains `ch`: ASCII and Cyrillic come from ISO 8859-5, Latin-1
/// letters and symbols (such as the degree sign) from ISO 8859-1, the euro sign from 8859-15.
fn glyphs(set: FontSet, ch: char) -> &'static MonoFont<'static> {
    match ch {
        '\u{a0}'..='\u{ff}' => set.1,
        '\u{20ac}' | '\u{160}' | '\u{161}' | '\u{17d}' | '\u{17e}' | '\u{152}' | '\u{153}'
        | '\u{178}' => set.2,
        _ => set.0,
    }
}

/// Line height of the built-in mono font standing in for `font`.
pub fn font_height(font: Font) -> i32 {
    let (set, k) = mono_font(font);
    set.0.character_size.height as i32 * k
}

fn advance(font: Font) -> i32 {
    let (set, k) = mono_font(font);
    (set.0.character_size.width + set.0.character_spacing) as i32 * k
}

/// Width of `text` in the built-in mono font.
pub fn text_width(text: &str, font: Font) -> i32 {
    text.chars().filter(|c| *c != '\n').count() as i32 * advance(font)
}

/// Magnifies everything drawn through it by an integer factor around `origin`.
struct Scaled<'a, D> {
    target: &'a mut D,
    origin: Point,
    factor: i32,
}

impl<D: DrawTarget<Color = Rgb565>> Dimensions for Scaled<'_, D> {
    fn bounding_box(&self) -> Rectangle {
        // Clipping is left to the real target.
        Rectangle::new(Point::new(-16384, -16384), Size::new(32768, 32768))
    }
}

impl<D: DrawTarget<Color = Rgb565>> DrawTarget for Scaled<'_, D> {
    type Color = Rgb565;
    type Error = D::Error;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        let k = self.factor;
        for Pixel(p, c) in pixels {
            let d = p - self.origin;
            let area = Rectangle::new(
                self.origin + Point::new(d.x * k, d.y * k),
                Size::new(k as u32, k as u32),
            );
            self.target.fill_solid(&area, c)?;
        }
        Ok(())
    }
}

/// Draws `text` with its top-left corner at `(x, y)` in the built-in mono font and returns the
/// advance width. Covers ASCII, Cyrillic and Latin-1/Latin-9 (accents, `°`, `±`, `€`, ...);
/// anything else is drawn as `?`. Text that lies outside the target costs nothing.
pub fn text<D: DrawTarget<Color = Rgb565>>(
    target: &mut D,
    x: i32,
    y: i32,
    text: &str,
    font: Font,
    color: u16,
) -> i32 {
    let (set, k) = mono_font(font);
    let step = advance(font);
    let bounds = target.bounding_box();
    let (left, top) = (bounds.top_left.x, bounds.top_left.y);
    let (right, bottom) = (
        left + bounds.size.width as i32,
        top + bounds.size.height as i32,
    );
    let height = font_height(font);
    let mut pen = x;
    let mut buf = [0u8; 4];
    for ch in text.chars().filter(|c| *c != '\n') {
        let visible = y < bottom && y + height > top && pen < right && pen + step > left;
        if visible && ch != ' ' {
            let style = MonoTextStyle::new(glyphs(set, ch), rgb565(color));
            // Draw relative to the glyph's own origin so that magnification stays local.
            let origin = Point::new(pen, y);
            let glyph = Text::with_baseline(ch.encode_utf8(&mut buf), origin, style, Baseline::Top);
            let _ = if k == 1 {
                glyph.draw(target).map(|_| ())
            } else {
                glyph
                    .draw(&mut Scaled {
                        target,
                        origin,
                        factor: k,
                    })
                    .map(|_| ())
            };
        }
        pen += step;
    }
    pen - x
}

#[cfg(all(test, feature = "test-host"))]
mod tests {
    use super::*;
    use crate::testhost::Framebuffer;
    use std::vec::Vec;

    fn rnd(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// Every shape with coordinates anywhere in the range the runtime lets through must draw
    /// without arithmetic overflow (this test runs with overflow checks on).
    #[test]
    fn extreme_coordinates_do_not_overflow() {
        let max: i32 = std::env::var("EG_MAX")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(crate::COORD_MAX);
        let mut fb = Framebuffer::new(320, 240);
        let mut s = 0x1234_5678_9abc_def0u64;
        let c = |s: &mut u64| match rnd(s) % 4 {
            0 => max,
            1 => -max,
            2 => (rnd(s) % 400) as i32 - 40,
            _ => (rnd(s) % (2 * max as u64 + 1)) as i32 - max,
        };
        for i in 0..20_000 {
            let v: [i32; 6] = core::array::from_fn(|_| c(&mut s));
            let filled = i % 2 == 0;
            let shape = match i % 6 {
                0 => Shape::Pixel { x: v[0], y: v[1] },
                1 => Shape::Line {
                    x0: v[0],
                    y0: v[1],
                    x1: v[2],
                    y1: v[3],
                    width: (v[4].unsigned_abs() % 16 + 1) as u8,
                },
                2 => Shape::Rect {
                    x: v[0],
                    y: v[1],
                    w: v[2],
                    h: v[3],
                    filled,
                },
                3 => Shape::RoundRect {
                    x: v[0],
                    y: v[1],
                    w: v[2],
                    h: v[3],
                    r: v[4].abs(),
                    filled,
                },
                4 => Shape::Circle {
                    cx: v[0],
                    cy: v[1],
                    r: v[2].abs(),
                    filled,
                },
                _ => Shape::Triangle {
                    x0: v[0],
                    y0: v[1],
                    x1: v[2],
                    y1: v[3],
                    x2: v[4],
                    y2: v[5],
                },
            };
            draw_shape(&mut fb, shape, 0xffff);
            text(
                &mut fb,
                v[0],
                v[1],
                "Тест text",
                Font::from_abi(i % 4),
                0x1234,
            );
        }
        let pixels = [0u8; 8 * 8 * 2];
        for _ in 0..2000 {
            let b = Blit {
                x: c(&mut s),
                y: c(&mut s),
                w: 8,
                h: 8,
                pixels: &pixels,
                key: Some(1),
                scale: (rnd(&mut s) % 8 + 1) as u8,
            };
            blit(&mut fb, b);
        }
    }

    fn lit(fb: &Framebuffer) -> Vec<(i32, i32)> {
        let mut v = Vec::new();
        for y in 0..fb.height {
            for x in 0..fb.width {
                if fb.pixel(x, y) != 0 {
                    v.push((x as i32, y as i32));
                }
            }
        }
        v
    }

    #[test]
    fn thin_lines_match_the_reference_rasteriser() {
        let mut s = 0xfeed_beef_1234_5678u64;
        for _ in 0..3000 {
            let p: [i32; 4] = core::array::from_fn(|_| (rnd(&mut s) % 90) as i32 - 20);
            let mut fb = Framebuffer::new(50, 50);
            draw_shape(
                &mut fb,
                Shape::Line {
                    x0: p[0],
                    y0: p[1],
                    x1: p[2],
                    y1: p[3],
                    width: 1,
                },
                0xffff,
            );
            // Reference: step along the major axis, round the minor coordinate half up.
            let mut want = Vec::new();
            let (dx, dy) = (p[2] - p[0], p[3] - p[1]);
            let round = |n: i32, d: i32| (2 * n + d).div_euclid(2 * d);
            if dx.abs() > dy.abs() {
                let (lo, hi) = if p[0] <= p[2] {
                    ((p[0], p[1]), (p[2], p[3]))
                } else {
                    ((p[2], p[3]), (p[0], p[1]))
                };
                for t in 0..=(hi.0 - lo.0) {
                    let off = round((hi.1 - lo.1).abs() * t, hi.0 - lo.0) * (hi.1 - lo.1).signum();
                    want.push((lo.0 + t, lo.1 + off));
                }
            } else if dy != 0 {
                let (lo, hi) = if p[1] <= p[3] {
                    ((p[0], p[1]), (p[2], p[3]))
                } else {
                    ((p[2], p[3]), (p[0], p[1]))
                };
                for t in 0..=(hi.1 - lo.1) {
                    want.push((lo.0 + round((hi.0 - lo.0) * t, hi.1 - lo.1), lo.1 + t));
                }
            } else {
                want.push((p[0], p[1]));
            }
            want.retain(|&(x, y)| (0..50).contains(&x) && (0..50).contains(&y));
            want.sort_by_key(|&(x, y)| (y, x));
            want.dedup();
            assert_eq!(lit(&fb), want, "line {p:?}");
        }
    }

    #[test]
    fn shapes_have_the_expected_extent() {
        let mut fb = Framebuffer::new(40, 40);
        draw_shape(
            &mut fb,
            Shape::Circle {
                cx: 20,
                cy: 20,
                r: 5,
                filled: true,
            },
            0xffff,
        );
        let on = lit(&fb);
        assert_eq!(on.iter().map(|p| p.0).min(), Some(15));
        assert_eq!(on.iter().map(|p| p.0).max(), Some(25));
        assert_eq!(on.iter().map(|p| p.1).min(), Some(15));
        assert_eq!(on.iter().map(|p| p.1).max(), Some(25));
        assert!((75..=97).contains(&on.len()), "{}", on.len());
        // The outline is a closed ring inside the filled disc: every row and column of the
        // bounding box is touched, the centre is not.
        let mut ring = Framebuffer::new(40, 40);
        draw_shape(
            &mut ring,
            Shape::Circle {
                cx: 20,
                cy: 20,
                r: 5,
                filled: false,
            },
            0xffff,
        );
        let ring_on = lit(&ring);
        assert!(ring_on.iter().all(|p| on.contains(p)));
        assert!(!ring_on.contains(&(20, 20)));
        for i in 15..=25 {
            assert!(ring_on.iter().any(|p| p.0 == i) && ring_on.iter().any(|p| p.1 == i));
        }
        // Rectangles: exact pixel counts.
        let mut fb = Framebuffer::new(40, 40);
        draw_shape(
            &mut fb,
            Shape::Rect {
                x: 3,
                y: 4,
                w: 10,
                h: 6,
                filled: true,
            },
            0xffff,
        );
        assert_eq!(fb.count_not(0), 60);
        let mut fb = Framebuffer::new(40, 40);
        draw_shape(
            &mut fb,
            Shape::Rect {
                x: 3,
                y: 4,
                w: 10,
                h: 6,
                filled: false,
            },
            0xffff,
        );
        assert_eq!(fb.count_not(0), 2 * 10 + 2 * 4);
        // A rounded rectangle loses only its corners.
        let mut fb = Framebuffer::new(40, 40);
        draw_shape(
            &mut fb,
            Shape::RoundRect {
                x: 3,
                y: 4,
                w: 20,
                h: 12,
                r: 4,
                filled: true,
            },
            0xffff,
        );
        let n = fb.count_not(0);
        assert!((240 - 4 * 8..240).contains(&n), "{n}");
        assert_eq!(fb.pixel(3, 4), 0);
        assert_ne!(fb.pixel(3, 10), 0);
        assert_ne!(fb.pixel(12, 4), 0);
        // Thick lines have their nominal width.
        let mut fb = Framebuffer::new(40, 40);
        draw_shape(
            &mut fb,
            Shape::Line {
                x0: 5,
                y0: 20,
                x1: 30,
                y1: 20,
                width: 4,
            },
            0xffff,
        );
        assert_eq!(fb.count_not(0), 26 * 4);
        let mut fb = Framebuffer::new(40, 40);
        draw_shape(
            &mut fb,
            Shape::Line {
                x0: 20,
                y0: 5,
                x1: 20,
                y1: 30,
                width: 3,
            },
            0xffff,
        );
        assert_eq!(fb.count_not(0), 26 * 3);
        // Triangle: area of a right triangle with legs 10, edges included.
        let mut fb = Framebuffer::new(40, 40);
        draw_shape(
            &mut fb,
            Shape::Triangle {
                x0: 5,
                y0: 5,
                x1: 15,
                y1: 5,
                x2: 5,
                y2: 15,
            },
            0xffff,
        );
        assert_eq!(fb.count_not(0), 66);
    }

    #[test]
    fn blit_clips_scales_and_keys() {
        let mut fb = Framebuffer::new(16, 16);
        let px: Vec<u8> = [0x1111u16, 0x2222, 0x3333, 0x4444]
            .iter()
            .flat_map(|p| p.to_le_bytes())
            .collect();
        blit(
            &mut fb,
            Blit {
                x: 14,
                y: -2,
                w: 2,
                h: 2,
                pixels: &px,
                key: Some(0x4444),
                scale: 3,
            },
        );
        // Source pixel (0,0) covers x 14..17, y -2..1: visible 2x1 pixels.
        assert_eq!((fb.pixel(14, 0), fb.pixel(15, 0)), (0x1111, 0x1111));
        // Source pixel (0,1) covers y 1..4.
        assert_eq!((fb.pixel(14, 1), fb.pixel(15, 3)), (0x3333, 0x3333));
        assert_eq!(fb.count_not(0), 2 + 6);
        let mut fb = Framebuffer::new(16, 16);
        blit(
            &mut fb,
            Blit {
                x: 1,
                y: 1,
                w: 2,
                h: 2,
                pixels: &px,
                key: None,
                scale: 1,
            },
        );
        assert_eq!(
            (
                fb.pixel(1, 1),
                fb.pixel(2, 1),
                fb.pixel(1, 2),
                fb.pixel(2, 2)
            ),
            (0x1111, 0x2222, 0x3333, 0x4444)
        );
    }
}

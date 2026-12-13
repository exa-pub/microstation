//! The backing store of one app: the picture the app draws into, and the copy to the station's
//! framebuffer.
//!
//! Why apps do not draw into the framebuffer directly: the app's area is shared with the UI
//! (toasts, dialogs, other routes paint over it and hand it back with a new repaint
//! generation), apps are told to redraw only when their content changes (on e-paper a clock
//! draws once a minute), and the `m5_v1` API has no "repaint" event. With a private picture the
//! service can restore the area at any time without the app's help, apps keep running (and
//! keep a consistent picture) while hidden, half-drawn frames never reach the glass, text can
//! be anti-aliased against what is really underneath, and unchanged rows can be detected
//! before they cost a panel update. The price is `width * height * 2` bytes of PSRAM-class
//! memory per loaded app and one sequential copy per presented region.

use alloc::vec::Vec;

use embedded_graphics::draw_target::DrawTarget;
use embedded_graphics::geometry::{OriginDimensions, Point, Size};
use embedded_graphics::pixelcolor::raw::RawU16;
use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::prelude::RawData;
use embedded_graphics::primitives::Rectangle;
use embedded_graphics::Pixel;

use crate::platform::Rect;

/// An RGB565 picture with a dirty bounding box and per-row hashes of what was last copied out.
pub(crate) struct Canvas {
    w: i32,
    h: i32,
    px: Vec<u16>,
    /// Bounding box of everything drawn since the last copy: `x0, y0, x1, y1` (exclusive).
    dirty: Option<(i32, i32, i32, i32)>,
    hashes: Vec<u32>,
    hashes_valid: bool,
}

fn row_hash(row: &[u16]) -> u32 {
    let mut h = 0x811c_9dc5u32;
    for &p in row {
        h = (h ^ p as u32).wrapping_mul(0x0100_0193);
        h ^= h >> 15;
    }
    h
}

impl Canvas {
    /// Allocates a black picture; `None` if the memory is not there.
    pub(crate) fn new(w: u16, h: u16) -> Option<Canvas> {
        let (w, h) = (w.max(1) as usize, h.max(1) as usize);
        let mut px = Vec::new();
        px.try_reserve_exact(w * h).ok()?;
        px.resize(w * h, 0);
        let mut hashes = Vec::new();
        hashes.try_reserve_exact(h).ok()?;
        hashes.resize(h, 0);
        Some(Canvas {
            w: w as i32,
            h: h as i32,
            px,
            dirty: None,
            hashes,
            hashes_valid: false,
        })
    }

    /// Bytes held (pixels and row hashes).
    pub(crate) fn bytes(&self) -> usize {
        self.px.len() * 2 + self.hashes.len() * 4
    }

    /// Bytes a picture of this size needs.
    pub(crate) fn bytes_for(w: u16, h: u16) -> usize {
        w as usize * h as usize * 2 + h as usize * 4
    }

    pub(crate) fn width(&self) -> i32 {
        self.w
    }

    pub(crate) fn height(&self) -> i32 {
        self.h
    }

    #[inline]
    fn mark(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        self.dirty = Some(match self.dirty {
            None => (x0, y0, x1, y1),
            Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
        });
    }

    /// Pixel at a position inside the picture.
    #[inline]
    pub(crate) fn get(&self, x: i32, y: i32) -> u16 {
        self.px[(y * self.w + x) as usize]
    }

    /// Sets a pixel; positions outside are ignored.
    #[inline]
    pub(crate) fn set(&mut self, x: i32, y: i32, v: u16) {
        if x >= 0 && y >= 0 && x < self.w && y < self.h {
            self.px[(y * self.w + x) as usize] = v;
            self.mark(x, y, x + 1, y + 1);
        }
    }

    /// True if the position is inside the picture.
    #[inline]
    pub(crate) fn contains(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.w && y < self.h
    }

    /// Fills the whole picture.
    pub(crate) fn fill(&mut self, v: u16) {
        self.px.fill(v);
        self.mark(0, 0, self.w, self.h);
    }

    /// Copies what changed (or everything, with `full`) into `target`, whose rectangle `rect`
    /// (screen coordinates) is the app's surface. Returns the screen rectangle that was
    /// written and must be presented, or `None` if nothing had to be copied.
    ///
    /// With `skip_unchanged`, rows whose hash equals the hash of what was copied last time are
    /// left out, so redrawing an identical frame costs a pass over the dirty rows and nothing
    /// else.
    pub(crate) fn copy_to<D: DrawTarget<Color = Rgb565>>(
        &mut self,
        target: &mut D,
        rect: Rect,
        full: bool,
        skip_unchanged: bool,
    ) -> Option<Rect> {
        let (vw, vh) = (self.w.min(rect.w), self.h.min(rect.h));
        if vw <= 0 || vh <= 0 {
            self.dirty = None;
            return None;
        }
        let (mut x0, mut y0, mut x1, mut y1) = if full {
            (0, 0, vw, vh)
        } else {
            let (a, b, c, d) = self.dirty?;
            (a.max(0), b.max(0), c.min(vw), d.min(vh))
        };
        self.dirty = None;
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        if skip_unchanged || full {
            let mut first = None;
            let mut last = 0;
            for y in y0..y1 {
                let row = &self.px[(y * self.w) as usize..((y + 1) * self.w) as usize];
                let h = row_hash(row);
                let slot = &mut self.hashes[y as usize];
                if full || !self.hashes_valid || *slot != h {
                    first.get_or_insert(y);
                    last = y;
                }
                *slot = h;
            }
            if full {
                // Rows below the visible part were not hashed: their old hashes are stale but
                // they are compared again only after they were drawn, which is all that matters.
                self.hashes_valid = true;
            } else if skip_unchanged {
                let first = first?;
                y0 = first;
                y1 = last + 1;
            }
        } else {
            self.hashes_valid = false;
        }
        if full {
            (x0, x1) = (0, vw);
        }
        let area = Rectangle::new(
            Point::new(rect.x + x0, rect.y + y0),
            Size::new((x1 - x0) as u32, (y1 - y0) as u32),
        );
        let (w, px) = (self.w, &self.px);
        let pixels = (y0..y1).flat_map(move |y| {
            px[(y * w + x0) as usize..(y * w + x1) as usize]
                .iter()
                .map(|&p| Rgb565::from(RawU16::new(p)))
        });
        let _ = target.fill_contiguous(&area, pixels);
        Some(Rect::new(rect.x + x0, rect.y + y0, x1 - x0, y1 - y0))
    }
}

impl OriginDimensions for Canvas {
    fn size(&self) -> Size {
        Size::new(self.w as u32, self.h as u32)
    }
}

impl DrawTarget for Canvas {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(p, c) in pixels {
            self.set(p.x, p.y, RawU16::from(c).into_inner());
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Self::Color) -> Result<(), Self::Error> {
        let x0 = area.top_left.x.max(0);
        let y0 = area.top_left.y.max(0);
        let x1 = area
            .top_left
            .x
            .saturating_add(area.size.width.min(i32::MAX as u32) as i32)
            .min(self.w);
        let y1 = area
            .top_left
            .y
            .saturating_add(area.size.height.min(i32::MAX as u32) as i32)
            .min(self.h);
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        let v = RawU16::from(color).into_inner();
        for y in y0..y1 {
            self.px[(y * self.w + x0) as usize..(y * self.w + x1) as usize].fill(v);
        }
        self.mark(x0, y0, x1, y1);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    struct Fb {
        w: i32,
        px: Vec<u16>,
        writes: usize,
    }

    impl OriginDimensions for Fb {
        fn size(&self) -> Size {
            Size::new(self.w as u32, (self.px.len() as i32 / self.w) as u32)
        }
    }

    impl DrawTarget for Fb {
        type Color = Rgb565;
        type Error = core::convert::Infallible;
        fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
        where
            I: IntoIterator<Item = Pixel<Self::Color>>,
        {
            for Pixel(p, c) in pixels {
                self.px[(p.y * self.w + p.x) as usize] = RawU16::from(c).into_inner();
                self.writes += 1;
            }
            Ok(())
        }
    }

    fn rect(c: &mut Canvas, x: i32, y: i32, w: u32, h: u32, v: u16) {
        let _ = c.fill_solid(
            &Rectangle::new(Point::new(x, y), Size::new(w, h)),
            Rgb565::from(RawU16::new(v)),
        );
    }

    #[test]
    fn copies_only_changed_rows_and_clips_to_the_surface() {
        let mut fb = Fb {
            w: 40,
            px: vec![0x1111; 40 * 30],
            writes: 0,
        };
        let mut c = Canvas::new(20, 10).unwrap();
        let surface = Rect::new(10, 5, 20, 10);
        // First copy is full.
        rect(&mut c, 2, 2, 4, 3, 0xffff);
        assert_eq!(c.copy_to(&mut fb, surface, true, true), Some(surface));
        assert_eq!(fb.px[(7 * 40 + 12) as usize], 0xffff);
        assert_eq!(fb.px[(4 * 40 + 12) as usize], 0x1111);
        assert_eq!(fb.writes, 200);
        // Nothing drawn: nothing to do.
        assert_eq!(c.copy_to(&mut fb, surface, false, true), None);
        // The same picture drawn again: dirty, but no row changed.
        c.fill(0);
        rect(&mut c, 2, 2, 4, 3, 0xffff);
        assert_eq!(c.copy_to(&mut fb, surface, false, true), None);
        assert_eq!(fb.writes, 200);
        // One row changes inside a larger dirty box.
        rect(&mut c, 0, 0, 20, 10, 0);
        rect(&mut c, 2, 2, 4, 3, 0xffff);
        c.set(7, 6, 0x00ff);
        assert_eq!(
            c.copy_to(&mut fb, surface, false, true),
            Some(Rect::new(10, 11, 20, 1))
        );
        assert_eq!(fb.px[(11 * 40 + 17) as usize], 0x00ff);
        // Without change detection the dirty box is copied as it is.
        rect(&mut c, 1, 1, 2, 2, 0);
        assert_eq!(
            c.copy_to(&mut fb, surface, false, false),
            Some(Rect::new(11, 6, 2, 2))
        );
        // A smaller surface clips; a larger one leaves the rest alone.
        let small = Rect::new(0, 0, 8, 4);
        assert_eq!(c.copy_to(&mut fb, small, true, true), Some(small));
        assert_eq!(fb.px[(4 * 40) as usize], 0x1111);
        rect(&mut c, 15, 8, 5, 2, 0x0f0f);
        assert_eq!(c.copy_to(&mut fb, small, false, true), None);
    }

    #[test]
    fn drawing_outside_is_ignored() {
        let mut c = Canvas::new(8, 8).unwrap();
        c.set(-1, 0, 1);
        c.set(8, 0, 1);
        c.set(0, 8, 1);
        rect(&mut c, -100, -100, 50, 50, 1);
        rect(&mut c, i32::MAX - 2, 3, u32::MAX, u32::MAX, 1);
        assert!(c.px.iter().all(|&p| p == 0));
        rect(&mut c, 6, 6, u32::MAX, u32::MAX, 7);
        assert_eq!(c.px.iter().filter(|&&p| p == 7).count(), 4);
    }
}

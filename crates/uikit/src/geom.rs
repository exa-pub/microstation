//! Integer rectangle geometry in screen coordinates.

use embedded_graphics_core::geometry::{Point, Size};
use embedded_graphics_core::primitives::Rectangle;

/// Axis-aligned rectangle (`w`/`h` ≤ 0 means empty).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width.
    pub w: i32,
    /// Height.
    pub h: i32,
}

impl Rect {
    /// An empty rectangle.
    pub const EMPTY: Rect = Rect::new(0, 0, 0, 0);

    /// Rectangle from position and size.
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    /// One past the right edge.
    pub const fn right(&self) -> i32 {
        self.x + self.w
    }

    /// One past the bottom edge.
    pub const fn bottom(&self) -> i32 {
        self.y + self.h
    }

    /// Horizontal centre.
    pub const fn cx(&self) -> i32 {
        self.x + self.w / 2
    }

    /// Vertical centre.
    pub const fn cy(&self) -> i32 {
        self.y + self.h / 2
    }

    /// True if the rectangle covers no pixel.
    pub const fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    /// Area in pixels.
    pub const fn area(&self) -> i32 {
        if self.is_empty() {
            0
        } else {
            self.w * self.h
        }
    }

    /// True if the point lies inside.
    pub const fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }

    /// Intersection (possibly empty).
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = self.right().min(o.right());
        let y1 = self.bottom().min(o.bottom());
        if x1 <= x0 || y1 <= y0 {
            Rect::EMPTY
        } else {
            Rect::new(x0, y0, x1 - x0, y1 - y0)
        }
    }

    /// True if the two rectangles share at least one pixel.
    pub fn intersects(&self, o: &Rect) -> bool {
        !self.intersect(o).is_empty()
    }

    /// Smallest rectangle containing both (empty operands are ignored).
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = self.right().max(o.right());
        let y1 = self.bottom().max(o.bottom());
        Rect::new(x0, y0, x1 - x0, y1 - y0)
    }

    /// Shrink by `d` on every side (negative grows).
    pub const fn inset(&self, d: i32) -> Rect {
        Rect::new(self.x + d, self.y + d, self.w - 2 * d, self.h - 2 * d)
    }

    /// Shrink horizontally by `dx` and vertically by `dy`.
    pub const fn inset_xy(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w - 2 * dx, self.h - 2 * dy)
    }

    /// Move by an offset.
    pub const fn translate(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
}

impl From<Rect> for Rectangle {
    fn from(r: Rect) -> Self {
        Rectangle::new(
            Point::new(r.x, r.y),
            Size::new(r.w.max(0) as u32, r.h.max(0) as u32),
        )
    }
}

impl From<Rectangle> for Rect {
    fn from(r: Rectangle) -> Self {
        Rect::new(
            r.top_left.x,
            r.top_left.y,
            r.size.width as i32,
            r.size.height as i32,
        )
    }
}

/// A small set of pairwise disjoint dirty rectangles.
///
/// Adding a rectangle that overlaps an existing one merges them (bounding
/// box), so a pixel is never repainted twice within one frame. When the set
/// is full, the two rectangles whose union wastes the least area are merged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dirty {
    rects: [Rect; Dirty::CAP],
    len: u8,
    bounds: Rect,
}

impl Dirty {
    /// Maximum number of rectangles kept before merging.
    pub const CAP: usize = 6;

    /// Empty set for a screen of the given bounds.
    pub const fn new(bounds: Rect) -> Self {
        Self {
            rects: [Rect::EMPTY; Dirty::CAP],
            len: 0,
            bounds,
        }
    }

    /// The set covering the whole screen.
    pub fn full(bounds: Rect) -> Self {
        let mut d = Self::new(bounds);
        d.add(bounds);
        d
    }

    /// Forget everything.
    pub fn clear(&mut self) {
        self.len = 0;
    }

    /// Mark the whole screen.
    pub fn add_all(&mut self) {
        self.add(self.bounds);
    }

    /// True if nothing needs repainting.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The rectangles (disjoint, clipped to the screen bounds).
    pub fn rects(&self) -> &[Rect] {
        &self.rects[..self.len as usize]
    }

    /// Total number of pixels covered.
    pub fn area(&self) -> i32 {
        self.rects().iter().map(Rect::area).sum()
    }

    /// Bounding box of all rectangles.
    pub fn bounds(&self) -> Rect {
        self.rects().iter().fold(Rect::EMPTY, |a, r| a.union(r))
    }

    /// Add a rectangle (clipped to the screen).
    pub fn add(&mut self, r: Rect) {
        let mut r = r.intersect(&self.bounds);
        if r.is_empty() {
            return;
        }
        // Absorb everything the new rectangle touches; repeat because the
        // union may reach further rectangles.
        loop {
            let mut merged = false;
            let mut i = 0;
            while i < self.len as usize {
                if self.rects[i].intersects(&r) {
                    r = r.union(&self.rects[i]);
                    self.remove(i);
                    merged = true;
                } else {
                    i += 1;
                }
            }
            if !merged {
                break;
            }
        }
        if (self.len as usize) < Self::CAP {
            self.rects[self.len as usize] = r;
            self.len += 1;
            return;
        }
        // Full: merge the cheapest pair (the new rectangle being one candidate).
        let mut best = (0usize, usize::MAX, i32::MAX);
        for i in 0..Self::CAP {
            let cost = self.rects[i].union(&r).area() - self.rects[i].area() - r.area();
            if cost < best.2 {
                best = (i, usize::MAX, cost);
            }
            for j in i + 1..Self::CAP {
                let cost = self.rects[i].union(&self.rects[j]).area()
                    - self.rects[i].area()
                    - self.rects[j].area();
                if cost < best.2 {
                    best = (i, j, cost);
                }
            }
        }
        if best.1 == usize::MAX {
            let u = self.rects[best.0].union(&r);
            self.remove(best.0);
            self.add(u);
        } else {
            let u = self.rects[best.0].union(&self.rects[best.1]);
            self.remove(best.1);
            self.remove(best.0);
            self.add(u);
            self.add(r);
        }
    }

    /// Add every rectangle of another set.
    pub fn extend(&mut self, other: &Dirty) {
        for r in other.rects() {
            self.add(*r);
        }
    }

    fn remove(&mut self, i: usize) {
        let n = self.len as usize;
        self.rects.copy_within(i + 1..n, i);
        self.len -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_merges_overlaps_and_stays_disjoint() {
        let mut d = Dirty::new(Rect::new(0, 0, 320, 240));
        d.add(Rect::new(0, 0, 10, 10));
        d.add(Rect::new(100, 100, 10, 10));
        assert_eq!(d.rects().len(), 2);
        d.add(Rect::new(5, 5, 100, 100));
        assert_eq!(d.rects(), &[Rect::new(0, 0, 110, 110)]);
        for i in 0..20 {
            d.add(Rect::new(120 + i * 9, (i * 37) % 200, 8, 8));
        }
        assert!(d.rects().len() <= Dirty::CAP);
        for (i, a) in d.rects().iter().enumerate() {
            for b in &d.rects()[i + 1..] {
                assert!(!a.intersects(b));
            }
        }
    }

    #[test]
    fn dirty_clips_to_screen() {
        let mut d = Dirty::new(Rect::new(0, 0, 320, 240));
        d.add(Rect::new(-10, -10, 20, 20));
        d.add(Rect::new(400, 0, 5, 5));
        assert_eq!(d.rects(), &[Rect::new(0, 0, 10, 10)]);
    }
}

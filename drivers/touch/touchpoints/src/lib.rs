//! What every touch driver reports, and the step from the chip's coordinates to the panel's.
//!
//! A driver returns [`Touches`]: up to `N` points as the chip reports them, in its own axes,
//! and the touch keys held. Pressed while there is a point, released when there is none.
//!
//! The board runtime turns them into panel coordinates with the board's [`Transform`]
//! ([`Touches::transform`]). The order is esp_lcd_touch's, so a board's flags can be copied from
//! a vendor's BSP: mirror in the chip's axes, then swap, then scale to the panel.
#![no_std]
#![forbid(unsafe_code)]

/// One finger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Point {
    /// The chip's track id (0 on single-touch chips).
    pub id: u8,
    pub x: u16,
    pub y: u16,
}

/// One report: up to `N` points and the touch keys held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Touches<const N: usize> {
    points: [Point; N],
    count: u8,
    /// Touch keys held, bit n = key n, on chips that report keys apart from points (Goodix,
    /// Parade).
    pub keys: u8,
}

impl<const N: usize> Default for Touches<N> {
    fn default() -> Self {
        Self::RELEASED
    }
}

impl<const N: usize> Touches<N> {
    /// No finger, no key.
    pub const RELEASED: Self = Self {
        points: [Point { id: 0, x: 0, y: 0 }; N],
        count: 0,
        keys: 0,
    };

    /// Add a point; false (and nothing added) when `N` are already there.
    pub fn push(&mut self, p: Point) -> bool {
        let Some(slot) = self.points.get_mut(self.count as usize) else {
            return false;
        };
        *slot = p;
        self.count += 1;
        true
    }

    /// The points, in the order the chip reported them.
    pub fn points(&self) -> &[Point] {
        &self.points[..self.count as usize]
    }

    pub fn first(&self) -> Option<Point> {
        self.points().first().copied()
    }

    /// At least one finger is down.
    pub fn pressed(&self) -> bool {
        self.count > 0
    }

    /// Every point through `t`.
    pub fn transform(&mut self, t: &Transform) {
        for p in &mut self.points[..self.count as usize] {
            (p.x, p.y) = t.apply(p.x, p.y);
        }
    }
}

/// From the chip's coordinates to the panel's: the board's glass mounting and the chip's
/// configured resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Transform {
    /// The range the chip reports, in its own axes: x in `0..raw.0`, y in `0..raw.1`.
    pub raw: (u16, u16),
    /// x becomes `raw.0 - 1 - x` (before the swap).
    pub mirror_x: bool,
    /// y becomes `raw.1 - 1 - y` (before the swap).
    pub mirror_y: bool,
    /// x and y change places (after mirroring).
    pub swap_xy: bool,
    /// The panel in screen axes: results are in `0..size.0` × `0..size.1`, scaled when the
    /// chip's range (swapped) differs.
    pub size: (u16, u16),
}

impl Transform {
    /// The chip reports panel coordinates already.
    pub const fn identity(w: u16, h: u16) -> Self {
        Self {
            raw: (w, h),
            mirror_x: false,
            mirror_y: false,
            swap_xy: false,
            size: (w, h),
        }
    }

    pub fn apply(&self, x: u16, y: u16) -> (u16, u16) {
        let (rw, rh) = (self.raw.0.max(1), self.raw.1.max(1));
        let (mut x, mut y) = (x.min(rw - 1), y.min(rh - 1));
        if self.mirror_x {
            x = rw - 1 - x;
        }
        if self.mirror_y {
            y = rh - 1 - y;
        }
        let (x, y, rw, rh) = if self.swap_xy {
            (y, x, rh, rw)
        } else {
            (x, y, rw, rh)
        };
        (scale(x, rw, self.size.0), scale(y, rh, self.size.1))
    }
}

/// `v` in `0..from` to `0..to`, the ends kept on the ends.
fn scale(v: u16, from: u16, to: u16) -> u16 {
    if from == to || from <= 1 || to == 0 {
        return v.min(to.saturating_sub(1));
    }
    (v as u32 * (to as u32 - 1) / (from as u32 - 1)) as u16
}

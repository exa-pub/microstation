//! The layout frame every screen is computed from, for the screen of a [`ScreenDesc`].

use uikit::Rect;
use uimodel::{Keys, ScreenDesc};

/// Height of the key hint strip (only with hardware keys).
pub const HINT_H: i32 = 22;
/// Standard outer margin.
pub const M: i32 = 8;
/// Minimum touch target.
pub const TOUCH: i32 = 44;

/// The layout frame derived from a [`ScreenDesc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lay {
    /// The whole screen (backgrounds).
    pub full: Rect,
    /// The area free of rounded corners (all content).
    pub safe: Rect,
    /// Height of the status bar.
    pub bar_h: i32,
    /// Three hint-labelled keys exist.
    pub abc: bool,
}

impl Lay {
    /// Compute the frame.
    pub fn new(d: &ScreenDesc) -> Self {
        let full = d.bounds();
        // Inset that keeps a rectangle inside rounded corners: r·(1 − 1/√2).
        let inset = (d.corner_radius as i32 * 75 + 255) / 256;
        let safe = full.inset(inset);
        let bar_h = if safe.h < 220 { 22 } else { 28 };
        Self {
            full,
            safe,
            bar_h,
            abc: d.keys == Keys::Abc,
        }
    }

    /// Status bar.
    pub fn bar(&self) -> Rect {
        Rect::new(self.safe.x, self.safe.y, self.safe.w, self.bar_h)
    }

    /// Key hint strip (empty without keys).
    pub fn hints(&self) -> Rect {
        if self.abc {
            Rect::new(
                self.safe.x,
                self.safe.bottom() - HINT_H,
                self.safe.w,
                HINT_H,
            )
        } else {
            Rect::EMPTY
        }
    }

    /// Everything below the status bar.
    pub fn body(&self) -> Rect {
        Rect::new(
            self.safe.x,
            self.safe.y + self.bar_h,
            self.safe.w,
            self.safe.h - self.bar_h,
        )
    }

    /// The body minus the key hint strip.
    pub fn body_hinted(&self) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y, b.w, b.h - self.hints().h)
    }

    /// Height of a standard list row.
    pub fn row_h(&self) -> i32 {
        if self.safe.h < 220 {
            44
        } else {
            48
        }
    }

    /// Height of a standard button.
    pub fn button_h(&self) -> i32 {
        if self.safe.h < 220 {
            36
        } else {
            TOUCH
        }
    }

    /// Centre x of the hint label / touch column for key `i` (0 ..= 2).
    pub fn key_x(&self, i: i32) -> i32 {
        self.safe.x + self.safe.w * (2 * i + 1) / 6
    }
}

/// True if side-by-side (landscape) composition suits the area.
pub fn is_wide(r: Rect) -> bool {
    r.w >= r.h + 60
}

/// Split `r` into `n` equal columns with a gap.
pub fn columns(r: Rect, n: i32, gap: i32, i: i32) -> Rect {
    let w = (r.w - gap * (n - 1)) / n;
    let x = r.x + i * (w + gap);
    // The last column absorbs the rounding remainder.
    let w = if i == n - 1 { r.right() - x } else { w };
    Rect::new(x, r.y, w, r.h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_for_core2() {
        let l = Lay::new(&ScreenDesc::CORE2_V13);
        assert_eq!(l.bar(), Rect::new(0, 0, 320, 28));
        assert_eq!(l.body(), Rect::new(0, 28, 320, 212));
        assert_eq!(l.body_hinted(), Rect::new(0, 28, 320, 190));
        assert_eq!(l.hints(), Rect::new(0, 218, 320, 22));
        assert_eq!((l.key_x(0), l.key_x(1), l.key_x(2)), (53, 160, 266));
    }

    #[test]
    fn rounded_corners_shrink_safe_area() {
        let l = Lay::new(&ScreenDesc {
            corner_radius: 40,
            ..ScreenDesc::touch_only(240, 280)
        });
        assert_eq!(l.safe, Rect::new(12, 12, 216, 256));
        assert_eq!(l.bar_h, 28);
        assert!(l.hints().is_empty());
        assert_eq!(l.body_hinted(), l.body());
    }

    #[test]
    fn columns_cover_the_row() {
        let r = Rect::new(8, 0, 304, 44);
        assert_eq!(columns(r, 3, 8, 0).x, 8);
        assert_eq!(columns(r, 3, 8, 2).right(), 312);
    }
}

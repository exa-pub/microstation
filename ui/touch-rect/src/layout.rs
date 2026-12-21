//! The layout frame every screen is computed from, for the screen of a [`ScreenDesc`].

use uikit::Rect;
use uimodel::{Keys, ScreenDesc};

/// Height of the key hint strip (only with hardware keys).
pub const HINT_H: i32 = 22;
/// Standard outer margin.
pub const M: i32 = 8;
/// Minimum touch target.
pub const TOUCH: i32 = 44;
/// Under this width (a bar's, 172 px) a row's value goes under its title and a title may
/// take three lines.
pub const BAR_W: i32 = 200;

/// The lines a title may take in an area `w` wide.
pub const fn title_lines(w: i32) -> u16 {
    if w < BAR_W {
        3
    } else {
        2
    }
}

/// The layout breakpoints: how a screen composes, picked from its size alone. Text sizes do
/// not change with the class: a bigger panel of this kind has fewer pixels per millimetre, so
/// the same faces come out about as large on the glass; a class decides what goes side by side
/// and what stacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Small and about square (240×240): one column, and every row counts.
    Compact,
    /// Taller than wide, the short side under 320 (240×280, 240×320): one column, actions
    /// stacked at the bottom.
    Portrait,
    /// Wider than tall, the short side under 320 (the Core2's 320×240): side by side where an
    /// area is wide enough.
    Landscape,
    /// Both sides 320 or more (320×480, 480×320, 360×360): side by side only on a landscape
    /// screen, centred compositions otherwise.
    Large,
}

impl Class {
    /// The class of a `w`×`h` area.
    pub const fn of(w: i32, h: i32) -> Class {
        if w >= 320 && h >= 320 {
            Class::Large
        } else if h * 8 >= w * 9 {
            Class::Portrait
        } else if w * 8 >= h * 9 {
            Class::Landscape
        } else {
            Class::Compact
        }
    }
}

/// The layout frame derived from a [`ScreenDesc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lay {
    /// The whole screen (backgrounds).
    pub full: Rect,
    /// The area free of rounded corners (all content).
    pub safe: Rect,
    /// Height of the status bar.
    pub bar_h: i32,
    /// The breakpoint the screen falls in.
    pub class: Class,
    /// Areas may compose side by side (see [`Lay::wide`]).
    pub pairs: bool,
    /// Three hint-labelled keys exist.
    pub abc: bool,
    /// Hardware keys exist (A and B at least).
    pub keys: bool,
}

impl Lay {
    /// Compute the frame.
    pub const fn new(d: &ScreenDesc) -> Self {
        let full = d.bounds();
        // Inset that keeps a rectangle inside rounded corners: r·(1 − 1/√2).
        let inset = (d.corner_radius as i32 * 75 + 255) / 256;
        let safe = full.inset(inset);
        let bar_h = if safe.h < 220 { 22 } else { 28 };
        let class = Class::of(safe.w, safe.h);
        Self {
            full,
            safe,
            bar_h,
            class,
            // a large screen pairs only when it is landscape, a portrait one never
            pairs: match class {
                Class::Portrait => false,
                Class::Large => safe.w >= safe.h + 60,
                Class::Compact | Class::Landscape => true,
            },
            abc: matches!(d.keys, Keys::Abc),
            keys: !matches!(d.keys, Keys::None),
        }
    }

    /// Status bar.
    pub const fn bar(&self) -> Rect {
        Rect::new(self.safe.x, self.safe.y, self.safe.w, self.bar_h)
    }

    /// Key hint strip (empty without keys).
    pub const fn hints(&self) -> Rect {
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
    pub const fn body(&self) -> Rect {
        Rect::new(
            self.safe.x,
            self.safe.y + self.bar_h,
            self.safe.w,
            self.safe.h - self.bar_h,
        )
    }

    /// The body minus the key hint strip.
    pub const fn body_hinted(&self) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y, b.w, b.h - self.hints().h)
    }

    /// The home screen's dock: the buttons that do the keys' work where there are no labelled
    /// keys (empty with them).
    pub const fn dock(&self) -> Rect {
        if self.abc {
            Rect::EMPTY
        } else {
            let h = self.button_h() + 2 * M;
            let b = self.body();
            Rect::new(b.x, b.bottom() - h, b.w, h)
        }
    }

    /// Height of a standard list row.
    pub const fn row_h(&self) -> i32 {
        if self.safe.h < 220 {
            44
        } else {
            48
        }
    }

    /// Height of a standard button.
    pub const fn button_h(&self) -> i32 {
        if self.safe.h < 220 {
            36
        } else {
            TOUCH
        }
    }

    /// Centre x of the hint label / touch column for key `i` (0 ..= 2).
    pub const fn key_x(&self, i: i32) -> i32 {
        self.safe.x + self.safe.w * (2 * i + 1) / 6
    }

    /// Under 260 px wide: labels and values share a row only when short.
    pub const fn narrow(&self) -> bool {
        self.safe.w < 260
    }

    /// True if side-by-side composition suits `r`, an area of this screen: on a landscape
    /// screen when the area is wide enough, never on a portrait one; a large square screen
    /// centres its compositions.
    pub const fn wide(&self, r: Rect) -> bool {
        self.pairs && is_wide(r)
    }

    /// Room kept under a QR code for the lines that explain it (a single column).
    pub const fn qr_text_room(&self) -> i32 {
        match self.class {
            Class::Compact | Class::Landscape => 30,
            Class::Portrait | Class::Large => 100,
        }
    }
}

/// True if side-by-side (landscape) composition suits the area.
pub const fn is_wide(r: Rect) -> bool {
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
    fn breakpoints() {
        let class = |w, h| Lay::new(&ScreenDesc::touch_only(w, h)).class;
        assert_eq!(Lay::new(&ScreenDesc::CORE2_V13).class, Class::Landscape);
        assert_eq!(class(296, 240), Class::Landscape);
        assert_eq!(class(240, 240), Class::Compact);
        for (w, h) in [(240, 280), (240, 284), (240, 320), (172, 640)] {
            assert_eq!(class(w, h), Class::Portrait, "{w}x{h}");
        }
        for (w, h) in [(320, 480), (480, 320), (360, 360), (480, 480)] {
            assert_eq!(class(w, h), Class::Large, "{w}x{h}");
        }
    }

    #[test]
    fn the_dock_takes_the_keys_place() {
        assert!(Lay::new(&ScreenDesc::CORE2_V13).dock().is_empty());
        let l = Lay::new(&ScreenDesc::touch_only(240, 320));
        assert_eq!(l.dock(), Rect::new(0, 260, 240, 60));
    }

    #[test]
    fn columns_cover_the_row() {
        let r = Rect::new(8, 0, 304, 44);
        assert_eq!(columns(r, 3, 8, 0).x, 8);
        assert_eq!(columns(r, 3, 8, 2).right(), 312);
    }
}

//! The layout frame of a small screen, from its size alone.

use uifocus::kit::Metrics;
use uifocus::Style;
use uikit::font::{Font, LABEL, SMALL};
use uikit::text::Fonts;
use uikit::Rect;
use uimodel::ScreenDesc;

/// How a screen composes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Under 100 px tall (160×80, 284×76): a status line and one or two rows; pictures beside
    /// the text.
    Strip,
    /// The short side under 170 px (128×128, 128×160, 240×135, 135×240): one-line rows.
    Small,
    /// Larger (240×240, 280×240): two-line rows, the 64 px clock.
    Normal,
}

/// The frame every screen is computed from.
#[derive(Clone, Copy)]
pub struct Lay {
    pub w: i32,
    pub h: i32,
    pub class: Class,
    /// Wider than tall by a third or more: side by side.
    pub wide: bool,
    /// Sizes of rows, buttons, fonts.
    pub m: Metrics,
    /// Height of the status bar.
    pub bar_h: i32,
    /// The status bar's face.
    pub bar_font: &'static Font,
}

impl core::fmt::Debug for Lay {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Lay({}x{} {:?})", self.w, self.h, self.class)
    }
}

impl Lay {
    pub fn new(d: &ScreenDesc) -> Self {
        let (w, h) = (d.width as i32, d.height as i32);
        let short = w.min(h);
        let class = if h < 100 {
            Class::Strip
        } else if short < 170 {
            Class::Small
        } else {
            Class::Normal
        };
        let m = Metrics::for_short_side(if class == Class::Normal {
            short
        } else {
            short.min(169)
        });
        let (bar_h, bar_font) = match class {
            Class::Strip => (16, &SMALL),
            Class::Small => (18, &SMALL),
            Class::Normal => (24, &LABEL),
        };
        Self {
            w,
            h,
            class,
            wide: w * 3 >= h * 4,
            m,
            bar_h,
            bar_font,
        }
    }

    pub fn full(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    pub fn bar(&self) -> Rect {
        Rect::new(self.m.m, 0, self.w - 2 * self.m.m, self.bar_h)
    }

    /// Below the status bar.
    pub fn body(&self) -> Rect {
        Rect::new(0, self.bar_h, self.w, self.h - self.bar_h)
    }

    /// The body inside the margins.
    pub fn inner(&self) -> Rect {
        let b = self.body();
        Rect::new(b.x + self.m.m, b.y, b.w - 2 * self.m.m, b.h - self.m.m)
    }

    /// The row of buttons at the bottom of the body.
    pub fn actions(&self) -> Rect {
        let i = self.inner();
        Rect::new(i.x, i.bottom() - self.m.btn_h, i.w, self.m.btn_h)
    }

    /// The square box of the password page's QR code.
    pub fn sonic_qr(&self) -> Rect {
        let b = self.body();
        let m = self.m.m;
        if self.wide {
            let s = b.h - m;
            Rect::new(m, b.y, s, s)
        } else {
            let s = (b.h - self.phase_h()).min(self.w - 2 * m);
            Rect::new((self.w - s) / 2, b.y, s, s)
        }
    }

    /// Room for the receiver's phase under (or beside) the password page's code.
    pub fn phase_h(&self) -> i32 {
        self.m.font.line_height() + 16
    }

    /// The box of the sign-in QR code, and whether the code shares its page.
    pub fn signin_qr(&self) -> (Rect, bool) {
        let m = self.m.m;
        // a 61-module code (57 and its quiet zone) at 2 px a module
        const TWO: i32 = 122;
        if self.wide {
            let s = self.h - 2 * m.min(2);
            (Rect::new(m.min(2), (self.h - s) / 2, s, s), true)
        } else if self.h - TWO >= 34 && self.w >= TWO {
            (Rect::new((self.w - TWO) / 2, 2, TWO, TWO), true)
        } else {
            let s = self.w.min(self.h);
            (Rect::new((self.w - s) / 2, (self.h - s) / 2, s, s), false)
        }
    }

    /// How the chat is set.
    pub fn chat_style(&self) -> Style {
        let i = self.inner();
        let small = self.class != Class::Normal;
        let col = i.w;
        Style {
            col,
            view_h: self.chat_view().h,
            bubble: col * if small { 92 } else { 85 } / 100,
            pad_x: if small { 5 } else { 9 },
            pad_y: if small { 2 } else { 5 },
            gap: if small { 3 } else { 6 },
            card_h: self.m.row_h,
            fonts: if small { Fonts::SMALL } else { Fonts::BODY },
            tight: false,
        }
    }

    /// The transcript's part of a chat (above its actions).
    pub fn chat_view(&self) -> Rect {
        let b = self.body();
        let a = self.actions();
        Rect::new(b.x, b.y + 2, b.w, a.y - b.y - 2 - self.m.m.min(4))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lay(w: u16, h: u16) -> Lay {
        Lay::new(&ScreenDesc {
            touch: false,
            ..ScreenDesc::touch_only(w, h)
        })
    }

    #[test]
    fn classes() {
        assert_eq!(lay(160, 80).class, Class::Strip);
        assert_eq!(lay(284, 76).class, Class::Strip);
        for (w, h) in [(128, 128), (128, 160), (240, 135), (135, 240)] {
            assert_eq!(lay(w, h).class, Class::Small, "{w}x{h}");
        }
        assert_eq!(lay(240, 240).class, Class::Normal);
        assert!(lay(240, 135).wide && !lay(240, 240).wide && lay(160, 80).wide);
    }

    #[test]
    fn the_signin_code_fits_with_its_qr_where_it_can() {
        assert!(!lay(128, 128).signin_qr().1);
        assert!(lay(128, 160).signin_qr().1);
        assert!(lay(240, 240).signin_qr().1);
        assert!(lay(240, 135).signin_qr().1);
    }
}

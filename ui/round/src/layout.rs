//! The layout of a round screen: everything is placed by its distance from the centre and
//! kept inside the circle.

use uifocus::kit::Metrics;
use uifocus::Style;
use uikit::font::{Font, BODY, BOLD, LABEL, MEDIUM, SMALL, TITLE};
use uikit::text::Fonts;
use uikit::Rect;
use uimodel::ScreenDesc;

use crate::geom::chord;

/// The frame every screen is computed from.
#[derive(Clone, Copy)]
pub struct Lay {
    /// The screen's width and height (the circle's bounding box).
    pub w: i32,
    pub h: i32,
    /// The centre and the radius of the glass.
    pub cx: i32,
    pub cy: i32,
    pub r: i32,
    /// 360 px across or more: the larger faces.
    pub big: bool,
    /// Rows, buttons, faces.
    pub m: Metrics,
    /// Titles.
    pub title: &'static Font,
}

impl core::fmt::Debug for Lay {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Lay({}x{}, r {})", self.w, self.h, self.r)
    }
}

impl Lay {
    pub fn new(d: &ScreenDesc) -> Self {
        let (w, h) = (d.width as i32, d.height as i32);
        let r = w.min(h) / 2;
        let big = r >= 180;
        let k = |v: i32| v * r / 120;
        let m = if big {
            Metrics {
                m: k(6),
                row_h: k(26),
                btn_h: k(24),
                font: &TITLE,
                small: &MEDIUM,
                icon: 24,
            }
        } else {
            Metrics {
                m: 6,
                row_h: 32,
                btn_h: 32,
                font: &MEDIUM,
                small: &SMALL,
                icon: 24,
            }
        };
        Self {
            w,
            h,
            cx: w / 2,
            cy: h / 2,
            r,
            big,
            m,
            title: if big { &TITLE } else { &BOLD },
        }
    }

    /// `v` scaled from a 240 px screen.
    pub fn k(&self, v: i32) -> i32 {
        v * self.r / 120
    }

    pub fn full(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    /// The widest rectangle inside the circle between `y0` and `y1`.
    pub fn band(&self, y0: i32, y1: i32) -> Rect {
        let dy = (y0 - self.cy).abs().max((y1 - self.cy).abs());
        let half = chord(self.r, dy) - self.m.m;
        Rect::new(self.cx - half, y0, 2 * half, y1 - y0)
    }

    /// The time at the top.
    pub fn clock(&self) -> Rect {
        let h = self.m.small.line_height();
        let y = self.cy - self.r + self.k(10);
        self.band(y, y + h)
    }

    /// The title under the time.
    pub fn title_r(&self) -> Rect {
        let c = self.clock();
        let y = c.bottom() + 1;
        self.band(y, y + self.title.line_height())
    }

    /// Below the title: what a screen shows.
    pub fn content_top(&self) -> i32 {
        self.title_r().bottom() + self.k(4)
    }

    /// The square box of the password page's QR code.
    pub fn sonic_qr(&self) -> Rect {
        let s = self.r * 2 * 55 / 100;
        Rect::new(self.cx - s / 2, self.cy - s / 2 - self.k(14), s, s)
    }

    /// The square box of the sign-in QR code.
    pub fn signin_qr(&self) -> Rect {
        // (a 61-module code at 2 px a module on the smallest glass)
        let s = (self.r * 2 * 52 / 100).max(124);
        Rect::new(self.cx - s / 2, self.cy - s / 2 - self.k(12), s, s)
    }

    /// The centres of `n` round buttons on the lower arc, and their diameter.
    pub fn arc_buttons(&self, n: usize) -> (alloc::vec::Vec<(i32, i32)>, i32) {
        let d = self.k(40);
        let y = self.cy + self.r * 70 / 100;
        let gap = self.k(10);
        let n = n as i32;
        let total = n * d + (n - 1) * gap;
        let x0 = self.cx - total / 2 + d / 2;
        ((0..n).map(|i| (x0 + i * (d + gap), y)).collect(), d)
    }

    /// The carousel of a list: the band it turns in, the height of a row.
    pub fn carousel(&self) -> (Rect, i32) {
        let top = self.content_top();
        let bottom = self.cy + self.r * 78 / 100;
        (
            Rect::new(0, top, self.w, bottom - top),
            self.m.row_h + self.k(6),
        )
    }

    /// How the chat is set: a column of the circle's middle.
    pub fn chat_style(&self) -> Style {
        let v = self.chat_view();
        Style {
            col: v.w,
            view_h: v.h,
            bubble: v.w * 88 / 100,
            pad_x: self.k(8),
            pad_y: self.k(4),
            gap: self.k(5),
            card_h: self.m.row_h,
            fonts: if self.big {
                Fonts {
                    regular: &MEDIUM,
                    bold: &BOLD,
                    mono: &uikit::font::MONO,
                }
            } else {
                Fonts {
                    regular: &LABEL,
                    bold: &BOLD,
                    mono: &uikit::font::MONO,
                }
            },
            tight: false,
        }
    }

    /// The transcript's part of a chat.
    pub fn chat_view(&self) -> Rect {
        let top = self.content_top();
        let bottom = self.cy + self.r * 40 / 100;
        let half = chord(self.r, self.cy - top).min(chord(self.r, bottom - self.cy)) - self.m.m;
        Rect::new(self.cx - half, top, 2 * half, bottom - top)
    }

    /// Body text for paragraphs.
    pub fn body(&self) -> &'static Font {
        if self.big {
            &MEDIUM
        } else {
            &BODY
        }
    }
}

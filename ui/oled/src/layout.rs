//! The layout frame of a small OLED, from its size alone: rows of [`ROW`] pixels, a title
//! line where there is room for three rows under it.

use uifocus::Style;
use uikit::text::Fonts;
use uikit::Rect;
use uimodel::ScreenDesc;

/// A row of text: the small face's line.
pub const ROW: i32 = 16;

/// The frame every screen is computed from.
#[derive(Clone, Copy, Debug)]
pub struct Lay {
    pub w: i32,
    pub h: i32,
    /// A title line on top (64 rows and more).
    pub title: bool,
}

impl Lay {
    pub fn new(d: &ScreenDesc) -> Self {
        let (w, h) = (d.width as i32, d.height as i32);
        Self {
            w,
            h,
            title: h >= 4 * ROW,
        }
    }

    pub fn full(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    /// The title line (its last pixel row is the rule under it).
    pub fn bar(&self) -> Rect {
        Rect::new(0, 0, self.w, ROW)
    }

    /// Below the title.
    pub fn body(&self) -> Rect {
        let top = if self.title { ROW } else { 0 };
        Rect::new(0, top, self.w, self.h - top)
    }

    /// Rows of the body.
    pub fn rows(&self) -> i32 {
        self.body().h / ROW
    }

    /// Row `i` of the body.
    pub fn row(&self, i: i32) -> Rect {
        let b = self.body();
        Rect::new(0, b.y + i * ROW, self.w, ROW)
    }

    /// The square of a QR code: the left of the screen, its whole height.
    pub fn qr(&self) -> Rect {
        Rect::new(0, 0, self.h, self.h)
    }

    /// Beside the QR code.
    pub fn beside_qr(&self) -> Rect {
        let q = self.qr();
        Rect::new(q.right() + 2, 0, self.w - q.right() - 2, self.h)
    }

    /// How the chat is set: plain text, the user's lines framed on the right, everything on the
    /// rows of the screen, so that no line is ever cut in half.
    pub fn chat_style(&self) -> Style {
        let col = self.w - 4;
        Style {
            col,
            view_h: self.chat_view().h,
            bubble: col * 9 / 10,
            pad_x: 3,
            pad_y: 0,
            gap: 0,
            card_h: ROW,
            fonts: Fonts::SMALL,
            tight: true,
        }
    }

    /// The transcript's part of a chat: the body above its actions' row.
    pub fn chat_view(&self) -> Rect {
        let b = self.body();
        Rect::new(b.x, b.y, b.w, b.h - ROW)
    }
}

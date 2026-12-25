//! The glass the pages are laid out for: its size, and the layout's numbers derived from it.
//!
//! The pages are measured on the 1.54" 200 × 200; other glasses get the same grid: the status bar
//! on top, the hint bar at the bottom, lists of the same rows (more of them a page), the fixed
//! pictures (boot, volume, cards) centred. A bar (less than 160 px tall: the 2.9" 296 × 128) sets
//! what is stacked on the square side by side.

use uimodel::{Rect, ScreenDesc};

/// A glass of `w` × `h` pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glass {
    pub w: i32,
    pub h: i32,
}

impl Glass {
    /// The 1.54" of the Waveshare ESP32-S3-ePaper-1.54.
    pub const SQUARE: Glass = Glass::new(200, 200);

    pub const fn new(w: i32, h: i32) -> Self {
        Self { w, h }
    }

    pub const fn of(screen: &ScreenDesc) -> Self {
        Self::new(screen.width as i32, screen.height as i32)
    }

    /// A bar: pictures side by side, options in a row.
    pub const fn bar(self) -> bool {
        self.h < 160
    }

    /// The content area between the two rules. A foreground app that is not fullscreen draws
    /// here.
    pub const fn content(self) -> Rect {
        Rect::new(0, 20, self.w, self.h - 40)
    }

    /// The hint bar: its rule one above.
    pub const fn hint(self) -> Rect {
        Rect::new(0, self.h - 19, self.w, 19)
    }

    /// Where a picture measured on the 200 × 200 starts, to be centred.
    pub const fn dx(self) -> i32 {
        (self.w - 200) / 2
    }
    pub const fn dy(self) -> i32 {
        (self.h - 200) / 2
    }

    /// One-line and two-line rows a page.
    pub const fn rows1(self) -> usize {
        ((self.content().h - 2) / crate::kit::ROW1) as usize
    }
    pub const fn rows2(self) -> usize {
        (self.content().h / crate::kit::ROW2) as usize
    }

    /// Height of a home app's strip.
    pub const fn home_strip_h(self) -> i32 {
        if self.bar() {
            30
        } else {
            40
        }
    }

    /// Where the home app draws (not fullscreen): the strip above Home's rows.
    pub const fn home_strip(self) -> Rect {
        Rect::new(0, self.content().y, self.w, self.home_strip_h())
    }
}

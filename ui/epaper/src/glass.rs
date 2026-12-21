//! The glass the pages are laid out for. Its size is a type, so that the layout's numbers are
//! constants of the build (one glass per board).
//!
//! The pages are measured on the 1.54" 200 × 200; other glasses get the same grid: the status bar
//! on top, the hint bar at the bottom, lists of the same rows (more of them a page), the fixed
//! pictures (boot, volume, cards) centred. A bar (less than 160 px tall: the 2.9" 296 × 128) sets
//! what is stacked on the square side by side.

use uimodel::Rect;

/// A glass: its size and the layout's numbers derived from it.
pub trait Glass: Clone + core::fmt::Debug + 'static {
    /// Width and height.
    const W: i32;
    const H: i32;
    /// A bar: pictures side by side, options in a row.
    const BAR: bool = Self::H < 160;
    /// The content area between the two rules.
    const CONTENT: Rect = Rect::new(0, 20, Self::W, Self::H - 40);
    /// The hint bar: its rule one above.
    const HINT: Rect = Rect::new(0, Self::H - 19, Self::W, 19);
    /// Where a picture measured on the 200 × 200 starts, to be centred.
    const DX: i32 = (Self::W - 200) / 2;
    const DY: i32 = (Self::H - 200) / 2;
    /// One-line and two-line rows a page.
    const ROWS1: usize = ((Self::CONTENT.h - 2) / crate::kit::ROW1) as usize;
    const ROWS2: usize = (Self::CONTENT.h / crate::kit::ROW2) as usize;
    /// Height of a home app's strip.
    const HOME_STRIP_H: i32 = if Self::BAR { 30 } else { 40 };
    /// Where a foreground app that is not fullscreen draws: between the status bar and the hint
    /// bar.
    const APP_WINDOW: Rect = Self::CONTENT;
    /// Where the home app draws (not fullscreen): the strip above Home's rows.
    const HOME_STRIP: Rect = Rect::new(0, Self::CONTENT.y, Self::W, Self::HOME_STRIP_H);
}

/// A glass of `W` × `H` pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Size<const W: i32, const H: i32>;

impl<const W: i32, const H: i32> Glass for Size<W, H> {
    const W: i32 = W;
    const H: i32 = H;
}

/// The 1.54" of the Waveshare ESP32-S3-ePaper-1.54.
pub type Square = Size<200, 200>;

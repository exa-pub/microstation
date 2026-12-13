//! Drawing. Colours are RGB565 (`u16`); the host clips everything to the screen.
//!
//! Never assume a screen size: lay out from [`width`] and [`height`].

use crate::raw;

/// RGB565 colour.
pub type Color = u16;

/// Builds a colour from 8-bit components.
pub const fn rgb(r: u8, g: u8, b: u8) -> Color {
    (((r as u16) >> 3) << 11) | (((g as u16) >> 2) << 5) | ((b as u16) >> 3)
}

pub const BLACK: Color = 0x0000;
pub const WHITE: Color = 0xffff;
pub const RED: Color = rgb(255, 0, 0);
pub const GREEN: Color = rgb(0, 255, 0);
pub const BLUE: Color = rgb(0, 0, 255);
pub const YELLOW: Color = rgb(255, 255, 0);
pub const CYAN: Color = rgb(0, 255, 255);
pub const MAGENTA: Color = rgb(255, 0, 255);
pub const ORANGE: Color = rgb(255, 160, 0);
pub const GRAY: Color = rgb(128, 128, 128);
pub const DARK_GRAY: Color = rgb(48, 48, 48);

/// Built-in fonts (ASCII + Cyrillic). Heights are about 10, 15, 20 and 40 pixels.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(i32)]
pub enum Font {
    Small = 0,
    Medium = 1,
    Large = 2,
    Huge = 3,
}

/// Screen width in pixels.
pub fn width() -> i32 {
    unsafe { raw::width() }
}

/// Screen height in pixels.
pub fn height() -> i32 {
    unsafe { raw::height() }
}

/// `(width, height)`.
pub fn size() -> (i32, i32) {
    (width(), height())
}

/// Fills the screen.
pub fn clear(color: Color) {
    unsafe { raw::clear(color as i32) }
}

pub fn pixel(x: i32, y: i32, color: Color) {
    unsafe { raw::pixel(x, y, color as i32) }
}

/// One pixel wide line.
pub fn line(x0: i32, y0: i32, x1: i32, y1: i32, color: Color) {
    unsafe { raw::line(x0, y0, x1, y1, 1, color as i32) }
}

/// Line with a stroke width of 1..16 pixels.
pub fn thick_line(x0: i32, y0: i32, x1: i32, y1: i32, width: i32, color: Color) {
    unsafe { raw::line(x0, y0, x1, y1, width, color as i32) }
}

/// Rectangle outline.
pub fn rect(x: i32, y: i32, w: i32, h: i32, color: Color) {
    unsafe { raw::rect(x, y, w, h, color as i32) }
}

pub fn fill_rect(x: i32, y: i32, w: i32, h: i32, color: Color) {
    unsafe { raw::fill_rect(x, y, w, h, color as i32) }
}

/// Rounded rectangle outline with corner radius `r`.
pub fn round_rect(x: i32, y: i32, w: i32, h: i32, r: i32, color: Color) {
    unsafe { raw::round_rect(x, y, w, h, r, color as i32) }
}

pub fn fill_round_rect(x: i32, y: i32, w: i32, h: i32, r: i32, color: Color) {
    unsafe { raw::fill_round_rect(x, y, w, h, r, color as i32) }
}

/// Circle outline around `(cx, cy)`.
pub fn circle(cx: i32, cy: i32, r: i32, color: Color) {
    unsafe { raw::circle(cx, cy, r, color as i32) }
}

pub fn fill_circle(cx: i32, cy: i32, r: i32, color: Color) {
    unsafe { raw::fill_circle(cx, cy, r, color as i32) }
}

pub fn fill_triangle(x0: i32, y0: i32, x1: i32, y1: i32, x2: i32, y2: i32, color: Color) {
    unsafe { raw::fill_triangle(x0, y0, x1, y1, x2, y2, color as i32) }
}

/// Draws text with its top-left corner at `(x, y)` (transparent background). Returns the width.
pub fn text(x: i32, y: i32, s: &str, font: Font, color: Color) -> i32 {
    unsafe { raw::text(x, y, s.as_ptr(), s.len(), font as i32, color as i32) }
}

/// Draws text horizontally centred on `cx`.
pub fn text_centered(cx: i32, y: i32, s: &str, font: Font, color: Color) -> i32 {
    text(cx - text_width(s, font) / 2, y, s, font, color)
}

/// Draws text ending at `right`.
pub fn text_right(right: i32, y: i32, s: &str, font: Font, color: Color) -> i32 {
    text(right - text_width(s, font), y, s, font, color)
}

/// Width of `s` in pixels.
pub fn text_width(s: &str, font: Font) -> i32 {
    unsafe { raw::text_width(s.as_ptr(), s.len(), font as i32) }
}

/// Line height of a font in pixels.
pub fn font_height(font: Font) -> i32 {
    unsafe { raw::font_height(font as i32) }
}

/// Draws `w * h` pixels from `pixels` (row by row). `key`: a colour to treat as transparent.
/// `scale` 1..8 enlarges every pixel (cheap way to fill the screen from a small buffer).
/// Does nothing if `pixels` is shorter than `w * h`.
pub fn blit(x: i32, y: i32, w: i32, h: i32, pixels: &[Color], key: Option<Color>, scale: i32) {
    let key = match key {
        Some(k) => k as i32,
        None => -1,
    };
    unsafe {
        raw::blit(
            x,
            y,
            w,
            h,
            pixels.as_ptr() as *const u8,
            pixels.len() * 2,
            key,
            scale,
        );
    }
}

/// Shows what was drawn and waits until the display can take the next frame: about 30 times per
/// second on LCDs, 0.3..2 s on e-paper. Returns the milliseconds since the previous frame.
/// Call it once per loop iteration; it is also what keeps the system responsive.
pub fn frame() -> u32 {
    unsafe { raw::frame() as u32 }
}

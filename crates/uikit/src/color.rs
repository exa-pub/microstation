//! RGB565 colour helpers and the theme palette.

use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::RawData;

/// A raw RGB565 colour (`rrrrrggg gggbbbbb`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Color(pub u16);

impl Color {
    /// Colour from 8-bit components (rounded to 5-6-5).
    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        let r5 = ((r as u32 * 31 + 127) / 255) as u16;
        let g6 = ((g as u32 * 63 + 127) / 255) as u16;
        let b5 = ((b as u32 * 31 + 127) / 255) as u16;
        Color(r5 << 11 | g6 << 5 | b5)
    }

    /// Colour from `0xRRGGBB`.
    pub const fn hex(v: u32) -> Self {
        Self::rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
    }

    /// Expand to 8-bit components (what the LCD shows).
    pub const fn to_rgb888(self) -> (u8, u8, u8) {
        let r = (self.0 >> 11) as u32;
        let g = ((self.0 >> 5) & 0x3F) as u32;
        let b = (self.0 & 0x1F) as u32;
        (
            ((r * 255 + 15) / 31) as u8,
            ((g * 255 + 31) / 63) as u8,
            ((b * 255 + 15) / 31) as u8,
        )
    }

    /// Linear blend: `a` = 0 gives `self`, `a` = 32 gives `over`.
    #[inline]
    pub const fn mix(self, over: Color, a: u32) -> Color {
        // Spread the three fields so one multiply blends them all.
        let bg = (self.0 as u32 | (self.0 as u32) << 16) & 0x07E0_F81F;
        let fg = (over.0 as u32 | (over.0 as u32) << 16) & 0x07E0_F81F;
        let v = (bg * (32 - a) + fg * a + 0x0200_8010) >> 5 & 0x07E0_F81F;
        Color((v | v >> 16) as u16)
    }

    /// Blend with a 4-bit coverage value (0 ..= 15).
    #[inline]
    pub const fn mix4(self, over: Color, cov: u8) -> Color {
        self.mix(over, COV_TO_32[(cov & 15) as usize] as u32)
    }
}

/// 4-bit coverage → 0 ..= 32 blend weight.
const COV_TO_32: [u8; 16] = [0, 2, 4, 6, 9, 11, 13, 15, 17, 19, 21, 23, 26, 28, 30, 32];

impl From<Color> for Rgb565 {
    #[inline]
    fn from(c: Color) -> Self {
        Rgb565::from(RawU16::new(c.0))
    }
}

impl From<Rgb565> for Color {
    #[inline]
    fn from(c: Rgb565) -> Self {
        Color(RawU16::from(c).into_inner())
    }
}

/// A colour theme: the touch UI's screens draw with [`DARK`]; the e-paper
/// frontend (`boards/epaper-1in54-v2/ui`) and apps on a 1-bit panel with [`PAPER`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    /// 1-bit output: no anti-aliasing, no grey levels (the canvas, text,
    /// icons and avatars threshold to black and white).
    pub mono: bool,
    /// Screen background.
    pub bg: Color,
    /// Cards, bot bubbles.
    pub surface: Color,
    /// Raised controls (secondary buttons), pressed rows.
    pub surface_hi: Color,
    /// Pressed state of raised controls.
    pub surface_press: Color,
    /// Hairlines.
    pub divider: Color,
    /// Primary text.
    pub text: Color,
    /// Secondary text.
    pub text_dim: Color,
    /// Tertiary text, disabled glyphs.
    pub text_faint: Color,
    /// The accent.
    pub accent: Color,
    /// Pressed accent.
    pub accent_press: Color,
    /// Accent-tinted surface (user bubbles).
    pub accent_dim: Color,
    /// Text on accent-filled controls.
    pub on_accent: Color,
    /// Fill of primary buttons (the app's `bg/primary`: the text colour
    /// itself, so primary buttons are light on dark).
    pub primary: Color,
    /// Pressed primary button.
    pub primary_press: Color,
    /// Text on primary buttons.
    pub on_primary: Color,
    /// Success.
    pub ok: Color,
    /// Attention.
    pub warn: Color,
    /// Errors, hang-up, recording.
    pub danger: Color,
    /// Pressed danger.
    pub danger_press: Color,
    /// Fill of destructive buttons (hang up).
    pub danger_fill: Color,
    /// The unread dot.
    pub dot: Color,
    /// Text on danger-filled controls.
    pub on_danger: Color,
    /// Code blocks inside bubbles.
    pub code_bg: Color,
}

/// The dark colour theme, taken from the Grok Bot desktop app's "Sand
/// Dark" theme (see `docs/architecture.md`):
/// neutral near-black surfaces, near-white text and primary buttons, blue
/// as the only accent; green/amber/red only carry state. Greys are nudged
/// to values that stay neutral after RGB565 quantisation.
pub static DARK: Theme = Theme {
    mono: false,
    // bg/chrome
    bg: Color::hex(0x121212),
    // bg/elevated
    surface: Color::hex(0x1F1F1F),
    // base at ~10 % over the background (bg/secondary-hover)
    surface_hi: Color::hex(0x292929),
    // base at ~20 % (bg/secondary-active)
    surface_press: Color::hex(0x3F3F3F),
    // border/secondary-translucent (10 %)
    divider: Color::hex(0x282828),
    // base (neutral/5)
    text: Color::hex(0xF5F5F5),
    // text/secondary (66 %)
    text_dim: Color::hex(0xA5A5A5),
    // between text/tertiary (54 %) and text/quaternary (38 %)
    text_faint: Color::hex(0x7A7A7A),
    // accent = blue: FillBright
    accent: Color::hex(0x1884FC),
    // accent Fill
    accent_press: Color::hex(0x116DD2),
    // fill/bubble-user: base at 18 % over the chrome
    accent_dim: Color::hex(0x393939),
    on_accent: Color::hex(0xFFFFFF),
    // bg/primary, bg/primary-hover, text/inverted
    primary: Color::hex(0xF5F5F5),
    primary_press: Color::hex(0xDBDBDB),
    on_primary: Color::hex(0x121212),
    // success FillBright, warn FillBright, danger FillHover / Fill
    ok: Color::hex(0x14C370),
    warn: Color::hex(0xF69412),
    danger: Color::hex(0xF73643),
    danger_press: Color::hex(0xA8222A),
    // bg/red-primary; accent Foreground (the app's unread dot)
    danger_fill: Color::hex(0xCF2B35),
    dot: Color::hex(0x4D9BFF),
    on_danger: Color::hex(0xFFFFFF),
    // bg/sidebar
    code_bg: Color::hex(0x101010),
};

/// The 1-bit "paper" theme: black on white.
pub static PAPER: Theme = Theme {
    mono: true,
    bg: WHITE,
    surface: WHITE,
    surface_hi: WHITE,
    surface_press: BLACK,
    divider: BLACK,
    text: BLACK,
    text_dim: BLACK,
    text_faint: BLACK,
    accent: BLACK,
    accent_press: BLACK,
    accent_dim: WHITE,
    on_accent: WHITE,
    primary: BLACK,
    primary_press: BLACK,
    on_primary: WHITE,
    ok: BLACK,
    warn: BLACK,
    danger: BLACK,
    danger_press: BLACK,
    danger_fill: BLACK,
    dot: BLACK,
    on_danger: WHITE,
    code_bg: WHITE,
};

/// Pure white (QR light modules, paper).
pub const WHITE: Color = Color(0xFFFF);
/// Pure black (QR dark modules, ink).
pub const BLACK: Color = Color(0x0000);

impl Color {
    /// Nearest of black and white (1-bit quantisation by luminance).
    pub const fn to_mono(self) -> Color {
        let (r, g, b) = self.to_rgb888();
        if (r as u32 * 2 + g as u32 * 5 + b as u32) / 8 >= 128 {
            WHITE
        } else {
            BLACK
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_endpoints_and_midpoint() {
        let a = Color::rgb(0, 0, 0);
        let b = Color::rgb(255, 255, 255);
        assert_eq!(a.mix(b, 0), a);
        assert_eq!(a.mix(b, 32), b);
        let (r, g, bl) = a.mix(b, 16).to_rgb888();
        assert!((120..=140).contains(&r) && (120..=140).contains(&g) && (120..=140).contains(&bl));
        assert_eq!(a.mix4(b, 15), b);
        assert_eq!(a.mix4(b, 0), a);
    }

    #[test]
    fn rgb_roundtrip() {
        assert_eq!(Color::rgb(255, 255, 255).0, 0xFFFF);
        assert_eq!(Color::rgb(255, 0, 0).0, 0xF800);
        assert_eq!(Color::hex(0x00FF00).0, 0x07E0);
        assert_eq!(Color(0xFFFF).to_rgb888(), (255, 255, 255));
    }
}

//! Built-in icons: 4-bpp alpha atlases generated from Material Icons Round
//! (tinted at draw time), plus the two level indicators that are drawn from
//! primitives so that they can show their value in two tones.

use crate::canvas::Canvas;
use crate::color::Color;
use crate::geom::Rect;

mod generated {
    include!("gen/icons.rs");
}
pub use generated::{Icon, ALL_ICONS};
use generated::{BIG_ICONS, ICON_COUNT};

static ICONS16: &[u8] = include_bytes!("gen/icons16.bin");
static ICONS24: &[u8] = include_bytes!("gen/icons24.bin");
static ICONS48: &[u8] = include_bytes!("gen/icons48.bin");

const _: () = assert!(ICONS16.len() == ICON_COUNT * 128 && ICONS24.len() == ICON_COUNT * 288);

/// Flash used by the icon atlases.
pub const fn flash_bytes() -> usize {
    ICONS16.len() + ICONS24.len() + ICONS48.len()
}

/// Draw an icon in a `size`×`size` cell at (`x`, `y`). Sizes 16 and 24 exist
/// for every icon, 48 for the big state icons (others fall back to 24,
/// centred in the cell).
pub fn icon(c: &mut Canvas<'_>, x: i32, y: i32, size: i32, icon: Icon, fg: Color, bg: Color) {
    if !c.visible(Rect::new(x, y, size, size)) {
        return;
    }
    let lut = c.ramp(fg, bg);
    let i = icon as usize;
    match size {
        48 => match BIG_ICONS.iter().position(|b| *b == icon) {
            Some(bi) => c.mask4(x, y, 48, 48, &ICONS48[bi * 1152..], 0, &lut),
            None => c.mask4(x + 12, y + 12, 24, 24, &ICONS24[i * 288..], 0, &lut),
        },
        24 => c.mask4(x, y, 24, 24, &ICONS24[i * 288..], 0, &lut),
        _ => c.mask4(x, y, 16, 16, &ICONS16[i * 128..], 0, &lut),
    }
}

/// Side of the boot logo in pixels.
pub const LOGO_PX: i32 = 72;

/// The product logo, after the app icon: a rounded-square badge with the
/// white blob character on it (black badge, white blob on 1-bit themes).
/// 72×72 px at (`x`, `y`).
pub fn logo(c: &mut Canvas<'_>, x: i32, y: i32) {
    let th = c.th;
    let r = Rect::new(x, y, LOGO_PX, LOGO_PX);
    if !c.visible(r) {
        return;
    }
    // The app icon is a white blob on black; on a dark screen the badge
    // is the raised surface colour instead.
    let badge = if th.mono { th.text } else { th.surface_hi };
    c.round_rect(r, 18, badge, th.bg);
    let blob = if th.mono { th.bg } else { th.text };
    icon(c, x + 12, y + 12, 48, Icon::Bot, blob, badge);
}

/// Draw an icon centred in a rectangle.
pub fn icon_in(c: &mut Canvas<'_>, r: Rect, size: i32, ic: Icon, fg: Color, bg: Color) {
    icon(
        c,
        r.x + (r.w - size) / 2,
        r.y + (r.h - size) / 2,
        size,
        ic,
        fg,
        bg,
    );
}

/// Width of [`signal_bars`].
pub const BARS_W: i32 = 18;
/// Height of [`signal_bars`].
pub const BARS_H: i32 = 14;

/// Four ascending signal bars; `level` (0 ..= 4) of them in `fg`, the rest
/// in `dim` (outlined on 1-bit themes).
pub fn signal_bars(c: &mut Canvas<'_>, x: i32, y: i32, level: u8, fg: Color, dim: Color) {
    for i in 0..4 {
        let h = 5 + i * 3;
        let r = Rect::new(x + i * 5, y + BARS_H - h, 3, h);
        if (i as u8) < level {
            c.fill(r, fg);
        } else if c.th.mono {
            c.fill(Rect::new(r.x, r.bottom() - 2, 3, 2), fg);
        } else {
            c.fill(r, dim);
        }
    }
}

/// Width of [`battery`].
pub const BATTERY_W: i32 = 25;
/// Height of [`battery`].
pub const BATTERY_H: i32 = 12;

/// Battery outline with a proportional fill.
pub fn battery(c: &mut Canvas<'_>, x: i32, y: i32, percent: u8, charging: bool, bg: Color) {
    let th = c.th;
    let body = Rect::new(x, y, 22, BATTERY_H);
    c.round_frame(body, 3, 1, th.text_dim, bg);
    c.fill(Rect::new(x + 22, y + 3, 2, 6), th.text_dim);
    let pct = percent.min(100) as i32;
    let w = (18 * pct + 50) / 100;
    let col = if charging {
        th.ok
    } else if pct <= 15 {
        th.danger
    } else {
        th.text
    };
    if w > 0 {
        c.fill(Rect::new(x + 2, y + 2, w.max(2), BATTERY_H - 4), col);
    }
    if charging && th.mono {
        // No colour to show charging: a notch in the fill.
        c.fill(Rect::new(x + 10, y + 2, 2, BATTERY_H - 4), bg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atlases_are_complete() {
        assert_eq!(ALL_ICONS.len(), ICON_COUNT);
        assert_eq!(ICONS48.len(), BIG_ICONS.len() * 1152);
        // Every icon has some ink.
        for (i, _) in ALL_ICONS.iter().enumerate() {
            assert!(ICONS24[i * 288..(i + 1) * 288].iter().any(|&b| b != 0));
        }
    }
}

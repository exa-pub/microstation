//! Text for apps, rendered with the UI's fonts (Inter, Latin + Cyrillic), so that apps and
//! system screens share one typeface.
//!
//! | `m5_v1` font | UI face | Line height |
//! | --- | --- | --- |
//! | `Small` | `uikit::font::SMALL` (13 px) | its own |
//! | `Medium` | `uikit::font::BODY` (16 px) | its own |
//! | `Large` | `uikit::font::TITLE` (22 px) | its own |
//! | `Huge` | `uikit::font::CODE` (32 px: digits and Latin letters); everything that face lacks (Cyrillic, punctuation, `°`) is `uikit::font::BOLD` (16 px) drawn at twice its size on the same baseline | of `CODE` |
//!
//! The UI's glyph renderer blends against a backdrop colour it is told, because the UI always
//! knows what is underneath. Apps draw text over anything, so the renderer is driven with a
//! ramp that carries the *coverage* of each pixel instead of a colour, and the blend against
//! the app's own picture happens here (on mono boards coverage is thresholded, as the UI's
//! paper theme does).

use uikit::canvas::Surface as UiSurface;
use uikit::font::{Font as UiFont, BODY, BOLD, CODE, SMALL, TITLE};
use uikit::{Color, Rect};

use apprt::Font;

use crate::canvas::Canvas;

/// `ramp[i]` as the UI builds it for white on black: one distinct colour per coverage level.
const RAMP: [u16; 16] = {
    let mut r = [0u16; 16];
    let mut i = 0;
    while i < 16 {
        r[i] = Color(0).mix4(Color(0xffff), i as u8).0;
        i += 1;
    }
    r
};

/// Coverage (0..=15) by the green field of a [`RAMP`] colour; 0 for anything else.
const COVERAGE: [u8; 64] = {
    let mut t = [0u8; 64];
    let mut i = 1;
    while i < 16 {
        t[((RAMP[i] >> 5) & 63) as usize] = i as u8;
        i += 1;
    }
    t
};

/// Coverage from which a pixel is inked on 1-bit boards (the UI's cut).
const MONO_CUT: u8 = 7;

/// Receives the glyph runs of the UI renderer and inks them into the app's picture.
struct Ink<'a> {
    cv: &'a mut Canvas,
    color: Color,
    mono: bool,
    /// Integer magnification around the origin below.
    scale: i32,
    /// Position in the renderer's coordinates that maps to `(dx, dy)` in the picture.
    ox: i32,
    oy: i32,
    dx: i32,
    dy: i32,
}

impl Ink<'_> {
    #[inline]
    fn plot(&mut self, x: i32, y: i32, cov: u8) {
        if cov == 0 || (self.mono && cov < MONO_CUT) {
            return;
        }
        let px = self.dx + (x - self.ox) * self.scale;
        let py = self.dy + (y - self.oy) * self.scale;
        for sy in 0..self.scale {
            for sx in 0..self.scale {
                let (x, y) = (px + sx, py + sy);
                if !self.cv.contains(x, y) {
                    continue;
                }
                let v = if self.mono || cov == 15 {
                    self.color
                } else {
                    Color(self.cv.get(x, y)).mix4(self.color, cov)
                };
                self.cv.set(x, y, v.0);
            }
        }
    }
}

impl UiSurface for Ink<'_> {
    fn fill(&mut self, _r: Rect, _c: Color) {
        // Plain text never fills (only code spans of markdown do).
    }

    fn run(&mut self, x: i32, y: i32, px: &[Color]) {
        for (i, p) in px.iter().enumerate() {
            let cov = if p.0 == 0xffff {
                15
            } else {
                COVERAGE[((p.0 >> 5) & 63) as usize]
            };
            self.plot(x + i as i32, y, cov);
        }
    }
}

fn face(font: Font) -> &'static UiFont {
    match font {
        Font::Small => &SMALL,
        Font::Medium => &BODY,
        Font::Large => &TITLE,
        Font::Huge => &CODE,
    }
}

/// Line height of a font in pixels.
pub(crate) fn font_height(font: Font) -> i32 {
    face(font).line_height()
}

fn huge_advance(ch: char) -> i32 {
    if CODE.lookup(ch).is_some() {
        CODE.advance(ch)
    } else {
        2 * BOLD.advance(ch)
    }
}

/// Characters that take no room (line breaks, joiners, combining marks).
fn skipped(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{200b}'..='\u{200f}' | '\u{300}'..='\u{36f}' | '\u{fe00}'..='\u{fe0f}')
}

/// Width of `text` in pixels.
pub(crate) fn text_width(text: &str, font: Font) -> i32 {
    match font {
        Font::Huge => text
            .chars()
            .filter(|c| !skipped(*c))
            .map(huge_advance)
            .sum(),
        _ => uikit::text::measure(face(font), text),
    }
}

/// Draws `text` with its top-left corner at `(x, y)` in `color` on whatever is in the picture,
/// and returns the advance width. Text outside the picture costs a glyph lookup per character.
pub(crate) fn draw(
    cv: &mut Canvas,
    x: i32,
    y: i32,
    text: &str,
    font: Font,
    color: u16,
    mono: bool,
) -> i32 {
    let (w, h) = (cv.width(), cv.height());
    let theme: &'static uikit::Theme = if mono { &uikit::PAPER } else { &uikit::DARK };
    let white = Color(0xffff);
    let black = Color(0);
    if font != Font::Huge {
        let f = face(font);
        let width = uikit::text::measure(f, text);
        // Glyphs may reach a little outside their line box; a generous margin decides
        // whether anything can be visible at all.
        if y >= h + 8 || y + f.line_height() + 8 <= 0 || x >= w + 8 || x + width + 8 <= 0 {
            return width;
        }
        let mut ink = Ink {
            cv,
            color: Color(color),
            mono,
            scale: 1,
            ox: 0,
            oy: 0,
            dx: 0,
            dy: 0,
        };
        let mut c = uikit::canvas::Canvas::new(&mut ink, Rect::new(0, 0, w, h), theme);
        uikit::text::draw_str(&mut c, f, x, y, text, white, black);
        return width;
    }
    // Huge: the 32 px face where it has the glyph, the 16 px semibold doubled otherwise.
    let ramp: [Color; 16] = if mono {
        let mut r = [black; 16];
        for e in r.iter_mut().skip(MONO_CUT as usize) {
            *e = white;
        }
        r
    } else {
        RAMP.map(Color)
    };
    let small_top = (CODE.ascent() - 2 * BOLD.ascent()).max(0);
    let mut pen = x;
    for ch in text.chars().filter(|c| !skipped(*c)) {
        let adv = huge_advance(ch);
        if pen < w + 8 && pen + adv + 8 > 0 && y < h + 8 && y + CODE.line_height() + 16 > 0 {
            if let Some(i) = CODE.lookup(ch) {
                let mut ink = Ink {
                    cv,
                    color: Color(color),
                    mono,
                    scale: 1,
                    ox: 0,
                    oy: 0,
                    dx: 0,
                    dy: 0,
                };
                let mut c = uikit::canvas::Canvas::new(&mut ink, Rect::new(0, 0, w, h), theme);
                CODE.draw_glyph(&mut c, CODE.glyph(i), pen, y, &ramp);
            } else {
                // Rendered around a private origin and magnified by the ink.
                const O: i32 = 64;
                let mut ink = Ink {
                    cv,
                    color: Color(color),
                    mono,
                    scale: 2,
                    ox: O,
                    oy: O,
                    dx: pen,
                    dy: y + small_top,
                };
                let mut c =
                    uikit::canvas::Canvas::new(&mut ink, Rect::new(0, 0, 4 * O, 4 * O), theme);
                BOLD.draw_glyph(&mut c, BOLD.glyph_for(ch), O, O, &ramp);
            }
        }
        pen += adv;
    }
    pen - x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_ramp_is_decodable() {
        // Every coverage level of the UI's white-on-black ramp must map back to itself;
        // if the UI changes its blend this fails instead of text silently fading.
        for (i, &c) in RAMP.iter().enumerate().skip(1) {
            let cov = if c == 0xffff {
                15
            } else {
                COVERAGE[((c >> 5) & 63) as usize]
            };
            assert_eq!(cov as usize, i, "ramp entry {i} = {c:#06x}");
        }
        assert_eq!(RAMP[15], 0xffff);
    }

    fn ink_count(cv: &Canvas) -> usize {
        let mut n = 0;
        for y in 0..cv.height() {
            for x in 0..cv.width() {
                n += (cv.get(x, y) != 0) as usize;
            }
        }
        n
    }

    #[test]
    fn every_font_draws_latin_and_cyrillic_and_measures_what_it_draws() {
        for font in [Font::Small, Font::Medium, Font::Large, Font::Huge] {
            for mono in [false, true] {
                for text in ["Hello, 12:34", "Привет, мир", "-3.5\u{b0}C"] {
                    let mut cv = Canvas::new(400, 80).unwrap();
                    let w = draw(&mut cv, 4, 4, text, font, 0xffff, mono);
                    assert_eq!(w, text_width(text, font), "{font:?} {text}");
                    assert!(w > 0 && w < 396, "{font:?} {text}: {w}");
                    let n = ink_count(&cv);
                    assert!(n > 30, "{font:?} {text}: {n} pixels");
                    // Nothing right of the advance box (plus a little overhang) or below it.
                    for y in 0..80 {
                        for x in 0..400 {
                            if cv.get(x, y) != 0 {
                                assert!(x < 4 + w + 4, "{font:?} {text}: ink at x={x}, w={w}");
                                assert!(
                                    y < 4 + font_height(font) + 6,
                                    "{font:?} {text}: ink at y={y}"
                                );
                            }
                        }
                    }
                    if mono {
                        for y in 0..80 {
                            for x in 0..400 {
                                assert!(matches!(cv.get(x, y), 0 | 0xffff));
                            }
                        }
                    }
                }
            }
        }
        assert!(font_height(Font::Small) < font_height(Font::Medium));
        assert!(font_height(Font::Medium) < font_height(Font::Large));
        assert!(font_height(Font::Large) < font_height(Font::Huge));
    }

    #[test]
    fn text_blends_with_what_is_underneath_and_clips() {
        let mut cv = Canvas::new(60, 30).unwrap();
        cv.fill(0x001f);
        draw(&mut cv, 2, 2, "Wg", Font::Large, 0xf800, false);
        let mut pure = 0;
        let mut mixed = 0;
        for y in 0..30 {
            for x in 0..60 {
                match cv.get(x, y) {
                    0x001f => {}
                    0xf800 => pure += 1,
                    _ => mixed += 1,
                }
            }
        }
        assert!(pure > 20 && mixed > 20, "pure {pure}, mixed {mixed}");
        // Any position is fine, including far outside.
        for (x, y) in [
            (-4000, 5),
            (4000, 5),
            (5, -4000),
            (5, 4000),
            (-20, -10),
            (50, 25),
        ] {
            for font in [Font::Small, Font::Huge] {
                draw(&mut cv, x, y, "Жуk 99 \u{1f600}", font, 0xffff, false);
            }
        }
    }
}

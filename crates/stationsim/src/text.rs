//! Find rendered text in a picture: a test's eyes. The string is rasterised with the UI's own
//! fonts and searched for as a shape, whatever its colours, so scripts can say "tap the row
//! that says About" instead of hard-coding where a row is today.

use uikit::canvas::{Canvas, Target};
use uikit::font::Font;
use uimodel::Rect;

use crate::FrameBuf;

/// Coverage mask of `text` in `font`: 0 = background, 255 = fully inked.
fn mask(text: &str, font: &'static Font) -> (usize, usize, Vec<u8>) {
    let h = font.line_height().max(1) as usize;
    let mut fb = FrameBuf::new(text.chars().count() * h * 2 + 8, h);
    fb.px.fill(0);
    let full = Rect::new(0, 0, fb.w as i32, fb.h as i32);
    let end = {
        let mut t = Target::new(&mut fb);
        let mut c = Canvas::new(&mut t, full, &uikit::DARK);
        uikit::text::draw_str(
            &mut c,
            font,
            0,
            0,
            text,
            uikit::color::WHITE,
            uikit::color::BLACK,
        )
    };
    let w = (end.max(1) as usize).min(fb.w);
    let luma = fb.luma();
    // crop to the inked rows and columns
    let inked = |x: usize, y: usize| luma[y * fb.w + x] > 0;
    let (mut x0, mut x1, mut y0, mut y1) = (w, 0, h, 0);
    for y in 0..h {
        for x in 0..w {
            if inked(x, y) {
                x0 = x0.min(x);
                x1 = x1.max(x + 1);
                y0 = y0.min(y);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x1 <= x0 {
        return (0, 0, Vec::new());
    }
    let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0));
    for y in y0..y1 {
        out.extend_from_slice(&luma[y * fb.w + x0..y * fb.w + x1]);
    }
    (x1 - x0, y1 - y0, out)
}

fn rgb(p: u16) -> (i32, i32, i32) {
    let (r, g, b) = uikit::Color(p).to_rgb888();
    (r as i32, g as i32, b as i32)
}

fn dist(a: (i32, i32, i32), b: (i32, i32, i32)) -> i32 {
    (a.0 - b.0).abs() + (a.1 - b.1).abs() + (a.2 - b.2).abs()
}

/// Where `text` appears in the picture, in any of the UI's text faces and any colours:
/// bounding rectangles, top to bottom. A match needs every blank pixel around the glyphs to
/// have one colour (the backdrop), every well-inked pixel to be nearer to the ink colour than
/// to the backdrop, and the two colours to contrast.
///
/// The UI writes some words with a non-breaking hyphen ("Wi‑Fi", U+2011), whose glyph differs
/// from the ASCII one: a text with `-` is also looked for in that spelling. (Other things a
/// search can trip over are the UI's own: the sign-in code is drawn as two groups, long lines
/// are cut with "…" on the small screen.)
pub fn find_text(fb: &FrameBuf, text: &str) -> Vec<Rect> {
    let mut hits = find_exact(fb, text);
    if hits.is_empty() && text.contains('-') {
        hits = find_exact(fb, &text.replace('-', "\u{2011}"));
    }
    hits
}

/// [`find_text`] in one face only (the two-button frontend sets the focused row's label in
/// semibold: `find_text_in(fb, "About", &uikit::font::BOLD)` finds the focus).
pub fn find_text_in(fb: &FrameBuf, text: &str, font: &'static Font) -> Vec<Rect> {
    let mut hits = find_in(fb, text, &[font]);
    if hits.is_empty() && text.contains('-') {
        hits = find_in(fb, &text.replace('-', "\u{2011}"), &[font]);
    }
    hits
}

/// The two-button frontend (the e-paper board's): does the row or option that says `text`
/// have the focus? Its label is set in semibold inside the focus outline, whose left side runs down
/// the glass's left margin (x = 2 and 3) beside it. (A semibold title or question that says
/// the same is not framed.)
pub fn paper_focused(fb: &FrameBuf, text: &str) -> bool {
    let ink = |x: usize, y: usize| fb.px[y * fb.w + x] == 0;
    find_text_in(fb, text, &uikit::font::BOLD).iter().any(|r| {
        r.y >= 20
            && r.bottom() <= 181
            && (r.cy() - 4..=r.cy() + 4).all(|y| ink(2, y as usize) && ink(3, y as usize))
    })
}

fn find_exact(fb: &FrameBuf, text: &str) -> Vec<Rect> {
    // every face the UI ships (new ones are picked up by themselves)
    let fonts: Vec<&'static Font> = uikit::font::ALL.iter().map(|(_, f)| *f).collect();
    find_in(fb, text, &fonts)
}

fn find_in(fb: &FrameBuf, text: &str, fonts: &[&'static Font]) -> Vec<Rect> {
    let mut hits: Vec<Rect> = Vec::new();
    for font in fonts {
        let (mw, mh, m) = mask(text, font);
        if m.is_empty() || mw > fb.w || mh > fb.h {
            continue;
        }
        // the best-inked pixel gives the ink colour (thin faces have few fully covered pixels)
        let peak = (0..m.len()).max_by_key(|&i| m[i]).unwrap();
        let inked: Vec<usize> = (0..m.len()).filter(|&i| m[i] >= 190).collect();
        let blank: Vec<usize> = (0..m.len()).filter(|&i| m[i] == 0).collect();
        if m[peak] < 200 || inked.len() < 8 || blank.len() < 12 {
            continue;
        }
        for y in 0..=fb.h - mh {
            'next: for x in 0..=fb.w - mw {
                let at = |i: usize| rgb(fb.px[(y + i / mw) * fb.w + x + i % mw]);
                let fg = at(peak);
                let bg = at(blank[0]);
                if dist(fg, bg) < 90 {
                    continue;
                }
                for &i in &blank {
                    if dist(at(i), bg) > 40 {
                        continue 'next;
                    }
                }
                for &i in &inked {
                    let p = at(i);
                    if dist(p, fg) >= dist(p, bg) {
                        continue 'next;
                    }
                }
                let r = Rect::new(x as i32, y as i32, mw as i32, mh as i32);
                if !hits.iter().any(|h| h.intersects(&r)) {
                    hits.push(r);
                }
            }
        }
    }
    hits.sort_by_key(|r| (r.y, r.x));
    hits
}

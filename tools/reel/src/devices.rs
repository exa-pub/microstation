//! The two enclosures, drawn once onto the background, and where their screens go.
//!
//! The Core2 follows m5emu's own description of the device (`devices/m5stack-core2`: a 54 mm
//! square body with 5 mm corners in #2b2d31, the screen at 6.6/5.5 mm, 40.8 mm wide, a touch
//! panel that reaches 280 rows, the marks of the touch keys A, B, C, the side power key and
//! the LED) and the look of its web page: a lit gradient, a bezel and a soft shadow. The
//! screen is shown 1:1, so a millimetre is 320 / 40.8 pixels.
//!
//! The Waveshare ESP32-S3-ePaper-1.54 is a white case of our own drawing around the 1:1 panel:
//! the panel's inactive border, a speaker grille, and the two buttons on the right side, BOOT
//! upper and PWR lower.

use crate::draw::{Img, Rgb, Shape, fill, gradient, hex, mix, ring, shadow};

pub const BACKGROUND: Rgb = hex(0xeceef1);
/// The e-paper's white and black, as the glass looks in daylight.
pub const PAPER: Rgb = hex(0xe9e8e3);
pub const INK: Rgb = hex(0x232427);

pub struct Layout {
    pub canvas: Img,
    /// Top left corners of the two screens (320x240 and 200x200).
    pub core2: (usize, usize),
    pub epaper: (usize, usize),
    /// The boxes a still of one device is cut to.
    pub core2_box: (usize, usize, usize, usize),
    pub epaper_box: (usize, usize, usize, usize),
}

const MM: f32 = 320.0 / 40.8;

pub fn layout(w: usize, h: usize) -> Layout {
    let mut c = Img::new(w, h, BACKGROUND);
    let body = 54.0 * MM;
    let gap = 56.0;
    let (ew, eh) = (268.0, 324.0);
    let left = ((w as f32 - body - gap - ew) / 2.0).round();
    let top = ((h as f32 - body) / 2.0 - 6.0).round();
    let core2 = core2(&mut c, left, top);
    let ex = left + body + gap;
    let ey = (top + (body - eh) / 2.0).round();
    let epaper = epaper(&mut c, ex, ey, ew, eh);
    let pad = 22.0;
    let bx = |x: f32, y: f32, w: f32, h: f32| {
        let (x0, y0) = ((x - pad).max(0.0) as usize, (y - pad).max(0.0) as usize);
        (
            x0,
            y0,
            ((w + 2.0 * pad) as usize).min(c.w - x0),
            ((h + 2.0 * pad + 8.0) as usize).min(c.h - y0),
        )
    };
    let core2_box = bx(left - 8.0, top, body + 8.0, body);
    let epaper_box = bx(ex, ey, ew + 6.0, eh);
    Layout {
        canvas: c,
        core2,
        epaper,
        core2_box,
        epaper_box,
    }
}

fn mm(x0: f32, y0: f32, x: f32, y: f32, w: f32, h: f32, r: f32) -> Shape {
    Shape::new(x0 + x * MM, y0 + y * MM, w * MM, h * MM, r)
}

fn core2(c: &mut Img, x0: f32, y0: f32) -> (usize, usize) {
    let color = hex(0x2b2d31);
    let body = mm(x0, y0, 0.0, 0.0, 54.0, 54.0, 5.0 * MM);
    shadow(c, body.shift(0.0, 10.0), 26.0, 0.30);
    // the side key, half under the body
    fill(c, mm(x0, y0, -1.0, 17.0, 1.6, 6.5, 3.0), 1.0, |_, _| {
        hex(0x1a1b1e)
    });
    let light = mix(color, [255; 3], 0.14);
    let dark = mix(color, [0; 3], 0.16);
    fill(c, body, 1.0, gradient(body, 160.0, light, dark, 24));
    // the highlight along the top edge
    let (x, y, x1, y1) = (
        body.x as usize,
        body.y as usize,
        (body.x + body.w) as usize + 1,
        (body.y + 3.0) as usize,
    );
    for py in y..y1 {
        for px in x..x1.min(c.w) {
            let a = body.cover(px, py) - body.shift(0.0, 1.0).cover(px, py);
            if a > 0.0 {
                c.blend(px, py, [255; 3], 0.14 * a);
            }
        }
    }
    // the glass covers the touch panel, 280 rows of which 240 are pixels
    let th = 30.6 * 280.0 / 240.0;
    fill(
        c,
        mm(x0, y0, 6.6 - 1.1, 5.5 - 1.1, 40.8 + 2.2, th + 2.2, 3.0),
        1.0,
        |_, _| hex(0x0b0b0c),
    );
    fill(c, mm(x0, y0, 6.6, 5.5, 40.8, th, 0.0), 1.0, |_, _| {
        hex(0x050505)
    });
    for k in [55.0, 160.0, 265.0] {
        let d = 2.4 * MM;
        let m = mm(
            x0,
            y0,
            6.6 + k * 40.8 / 320.0 - 1.2,
            37.7,
            2.4,
            2.4,
            d / 2.0,
        );
        ring(c, m, 2.0, hex(0xc8372d), 0.9);
    }
    // the LED, lit
    fill(
        c,
        mm(x0, y0, 2.2, 50.0, 1.4, 1.4, 0.3 * 1.4 * MM),
        1.0,
        |_, _| hex(0x4ade80),
    );
    (
        (x0 + 6.6 * MM).round() as usize,
        (y0 + 5.5 * MM).round() as usize,
    )
}

fn epaper(c: &mut Img, x: f32, y: f32, w: f32, h: f32) -> (usize, usize) {
    let case = Shape::new(x, y, w, h, 30.0);
    shadow(c, case.shift(0.0, 9.0), 22.0, 0.22);
    // the buttons on the right side, half inside the case: BOOT upper, PWR lower
    for by in [y + 70.0, y + 122.0] {
        let key = Shape::new(x + w - 6.0, by, 11.0, 36.0, 4.0);
        fill(c, key, 1.0, |_, _| hex(0xd4d6da));
        ring(c, key, 1.0, hex(0xa9adb3), 1.0);
    }
    fill(
        c,
        case,
        1.0,
        gradient(case, 160.0, hex(0xfbfbfa), hex(0xe2e3e6), 16),
    );
    ring(c, case, 1.0, hex(0xbfc3c9), 1.0);
    let (sx, sy) = ((x + (w - 200.0) / 2.0).round(), (y + 36.0).round());
    let screen = Shape::new(sx, sy, 200.0, 200.0, 0.0);
    // the opening in the case, the panel's border, the glass
    fill(c, screen.grow(11.0), 1.0, |_, _| hex(0xc9ccd1));
    fill(c, screen.grow(9.0), 1.0, |_, _| PAPER);
    ring(c, screen.grow(9.0), 1.0, hex(0xd6d6d1), 1.0);
    // the speaker grille under the panel
    let gy = sy + 200.0 + 30.0;
    for row in 0..3 {
        for col in 0..9 {
            let dot = Shape::new(
                x + w / 2.0 - 4.0 * 10.0 + col as f32 * 10.0 - 2.5,
                gy + row as f32 * 10.0,
                5.0,
                5.0,
                2.5,
            );
            fill(c, dot, 1.0, |_, _| hex(0xb4b8be));
        }
    }
    (sx as usize, sy as usize)
}

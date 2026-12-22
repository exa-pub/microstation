//! The enclosures, drawn once onto the background, and where their screens go: the Core2 and the
//! e-paper board above, the round screen, the stick and the OLED below.
//!
//! The Core2 follows m5emu's own description of the device (`devices/m5stack-core2`: a 54 mm
//! square body with 5 mm corners in #2b2d31, the screen at 6.6/5.5 mm, 40.8 mm wide, a touch
//! panel that reaches 280 rows, the marks of the touch keys A, B, C, the side power key and
//! the LED) and the look of its web page: a lit gradient, a bezel and a soft shadow. The
//! screen is shown 1:1, so a millimetre is 320 / 40.8 pixels.
//!
//! The others are cases of our own drawing around the 1:1 panel, without anyone's marks. The
//! e-paper board: white, the panel's inactive border, a speaker grille, the two buttons on the
//! right side, BOOT upper and PWR lower. The round one: a metal rim around black glass. The stick:
//! its first key on the face, the others on the sides. The OLED module: three keys under the
//! glass, whose pixels are drawn two by two.

use crate::draw::{CLEAR, Img, Rgb, Shape, fill, gradient, hex, mix, ring, shadow};

/// The e-paper's white and black, as the glass looks in daylight.
pub const PAPER: Rgb = hex(0xe9e8e3);
pub const INK: Rgb = hex(0x232427);

/// Where a board's screen goes.
#[derive(Clone, Copy)]
pub struct Place {
    pub id: &'static str,
    /// The screen's top left corner.
    pub x: usize,
    pub y: usize,
    /// Canvas pixels per screen pixel.
    pub scale: usize,
    pub round: bool,
}

const MM: f32 = 320.0 / 40.8;

/// A row of devices: their sizes centred across the canvas with `gap` between them, and on a
/// common middle line. -> their top left corners.
fn row<const N: usize>(w: usize, mid: f32, gap: f32, sizes: [(f32, f32); N]) -> [(f32, f32); N] {
    let total: f32 = sizes.iter().map(|s| s.0).sum::<f32>() + gap * (N - 1) as f32;
    let mut x = ((w as f32 - total) / 2.0).round();
    sizes.map(|(dw, dh)| {
        let at = (x, (mid - dh / 2.0).round());
        x += dw + gap;
        at
    })
}

/// The canvas with every enclosure, and the places of the screens.
pub fn layout(w: usize, h: usize) -> (Img, Vec<Place>) {
    let mut c = Img::new(w, h, CLEAR);
    let body = 54.0 * MM;
    let (paper, dial, stick, module) = ((268.0, 324.0), 276.0, (163.0, 332.0), (280.0, 222.0));
    let top = row(w, 16.0 + body / 2.0, 72.0, [(body, body), paper]);
    let mid = h as f32 - 34.0 - stick.1 / 2.0;
    let low = row(w, mid, 24.0, [(dial, dial), stick, module]);
    let place = |id, (x, y): (usize, usize), scale, round| Place {
        id,
        x,
        y,
        scale,
        round,
    };
    let places = vec![
        place("core2-v13", core2(&mut c, top[0].0, top[0].1), 1, false),
        place(
            "epaper-1in54-v2",
            epaper(&mut c, top[1].0, top[1].1, paper.0, paper.1),
            1,
            false,
        ),
        place(
            "sp-box-1in28",
            round(&mut c, low[0].0, low[0].1, dial),
            1,
            true,
        ),
        place(
            "sticks3",
            small(&mut c, low[1].0, low[1].1, stick.0, stick.1),
            1,
            false,
        ),
        place(
            "bread-s3-oled64",
            oled(&mut c, low[2].0, low[2].1, module.0, module.1),
            2,
            false,
        ),
    ];
    (c, places)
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
    fill(c, body, 1.0, gradient(body, 160.0, light, dark));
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
        gradient(case, 160.0, hex(0xfbfbfa), hex(0xe2e3e6)),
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

/// A round case around a 240 pixel glass: a metal rim with its key on the right.
fn round(c: &mut Img, x: f32, y: f32, d: f32) -> (usize, usize) {
    let case = Shape::new(x, y, d, d, d / 2.0);
    shadow(c, case.shift(0.0, 9.0), 22.0, 0.28);
    let key = Shape::new(x + d - 7.0, y + d / 2.0 - 17.0, 12.0, 34.0, 4.0);
    fill(
        c,
        key,
        1.0,
        gradient(key, 180.0, hex(0xb9bdc4), hex(0x7d828a)),
    );
    ring(c, key, 1.0, hex(0x7a7f87), 1.0);
    fill(
        c,
        case,
        1.0,
        gradient(case, 160.0, hex(0xd9dce1), hex(0x8b9098)),
    );
    ring(c, case, 1.0, hex(0x858a92), 1.0);
    fill(c, case.grow(-7.0), 1.0, |_, _| hex(0x0b0b0c));
    let inset = (d - 240.0) / 2.0;
    ((x + inset) as usize, (y + inset) as usize)
}

/// A stick around a 135 x 240 screen: a key on the face, one on each side.
fn small(c: &mut Img, x: f32, y: f32, w: f32, h: f32) -> (usize, usize) {
    let case = Shape::new(x, y, w, h, 20.0);
    shadow(c, case.shift(0.0, 9.0), 22.0, 0.26);
    for key in [
        Shape::new(x + w - 6.0, y + 96.0, 10.0, 40.0, 4.0),
        Shape::new(x - 4.0, y + 60.0, 10.0, 32.0, 4.0),
    ] {
        fill(c, key, 1.0, |_, _| hex(0xa9694a));
    }
    fill(
        c,
        case,
        1.0,
        gradient(case, 160.0, hex(0xeda383), hex(0xd37f5b)),
    );
    ring(c, case, 1.0, hex(0xba6c4a), 1.0);
    let (sx, sy) = ((x + (w - 135.0) / 2.0).round(), y + 18.0);
    let screen = Shape::new(sx, sy, 135.0, 240.0, 0.0);
    fill(c, screen.grow(6.0), 1.0, |_, _| hex(0x0b0b0c));
    let key = Shape::new(x + w / 2.0 - 27.0, y + h - 49.0, 54.0, 30.0, 9.0);
    fill(
        c,
        key,
        1.0,
        gradient(key, 180.0, hex(0xf4b99f), hex(0xdf9270)),
    );
    ring(c, key, 1.0, hex(0xba6c4a), 1.0);
    (sx as usize, sy as usize)
}

/// A module around a 128 x 64 OLED at twice its size: the glass, three keys under it.
fn oled(c: &mut Img, x: f32, y: f32, w: f32, h: f32) -> (usize, usize) {
    let case = Shape::new(x, y, w, h, 18.0);
    shadow(c, case.shift(0.0, 9.0), 22.0, 0.26);
    fill(
        c,
        case,
        1.0,
        gradient(case, 160.0, hex(0x5c7389), hex(0x43586c)),
    );
    ring(c, case, 1.0, hex(0x384a5b), 1.0);
    let (sx, sy) = ((x + (w - 256.0) / 2.0).round(), y + 22.0);
    let screen = Shape::new(sx, sy, 256.0, 128.0, 0.0);
    fill(c, screen.grow(8.0), 1.0, |_, _| hex(0x000000));
    for k in 0..3 {
        let d = 28.0;
        let kx = x + w / 2.0 + (k as f32 - 1.0) * 64.0 - d / 2.0;
        let key = Shape::new(kx, y + h - 49.0, d, d, d / 2.0);
        fill(c, key.grow(3.0), 1.0, |_, _| hex(0x384a5b));
        fill(
            c,
            key,
            1.0,
            gradient(key, 180.0, hex(0xf2f3f5), hex(0xc3c8cf)),
        );
    }
    (sx as usize, sy as usize)
}

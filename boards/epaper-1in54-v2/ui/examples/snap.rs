//! Renders every scene to `snapshots/` and builds the contact sheets:
//! `.target/artifacts/epaper-1in54-v2-ui-contact-sheet.png` (1:1) and
//! `.target/artifacts/epaper-1in54-v2-ui-contact-sheet-2x.png` (2× nearest neighbour, for
//! phones).
//!
//!     cargo run --example snap
//!     cargo run --example snap -- <out.png> <first> <count>   # a 2× sheet of a few scenes only
//!
//! `tests/snapshots.rs` compares against the PNGs written here.

#[path = "../tests/scenes/mod.rs"]
mod scenes;

use scenes::*;
use uikit::canvas::{Canvas, Surface};
use uikit::text::{self, Colors, Para};
use uikit::{Color, Rect};

/// An RGB image the UI's text can be drawn on.
struct Sheet {
    w: usize,
    h: usize,
    rgb: Vec<u8>,
}

impl Surface for Sheet {
    fn fill(&mut self, r: Rect, c: Color) {
        for y in r.y..r.bottom() {
            self.run_n(r.x, y, r.w as usize, c);
        }
    }
    fn run(&mut self, x: i32, y: i32, px: &[Color]) {
        for (i, &c) in px.iter().enumerate() {
            self.run_n(x + i as i32, y, 1, c);
        }
    }
}

impl Sheet {
    fn run_n(&mut self, x: i32, y: i32, n: usize, c: Color) {
        let (r, g, b) = c.to_rgb888();
        for i in 0..n {
            let (px, py) = (x as usize + i, y as usize);
            if px < self.w && py < self.h {
                let o = (py * self.w + px) * 3;
                self.rgb[o..o + 3].copy_from_slice(&[r, g, b]);
            }
        }
    }
}

const BG: Color = Color::hex(0x2B2B2B);

fn sheet(scale: usize, cols: usize, path: &std::path::Path, shots: &[(&Scene, Vec<u8>)]) {
    let w = 200 * scale;
    let pad = 8 * scale;
    let (name_font, cap_font) = if scale == 1 {
        (&uikit::font::LABEL, &uikit::font::SMALL)
    } else {
        (&uikit::font::BOLD, &uikit::font::BODY)
    };
    let cap_h = (name_font.line_height() + 2 * cap_font.line_height() + 6) as usize;
    let rows = shots.len().div_ceil(cols);
    let mut s = Sheet {
        w: pad + cols * (w + pad),
        h: pad + rows * (w + cap_h + pad),
        rgb: Vec::new(),
    };
    s.rgb = vec![0; s.w * s.h * 3];
    let full = Rect::new(0, 0, s.w as i32, s.h as i32);
    Canvas::new(&mut s, full, &uikit::DARK).fill(full, BG);
    for (i, (scene, gray)) in shots.iter().enumerate() {
        let x0 = pad + (i % cols) * (w + pad);
        let y0 = pad + (i / cols) * (w + cap_h + pad);
        for y in 0..w {
            for x in 0..w {
                let v = gray[(y / scale) * 200 + x / scale];
                let o = ((y0 + y) * s.w + x0 + x) * 3;
                s.rgb[o..o + 3].copy_from_slice(&[v, v, v]);
            }
        }
        let mut c = Canvas::new(&mut s, full, &uikit::DARK);
        let (x, y) = (x0 as i32, (y0 + w) as i32 + 3);
        let name = format!("{}. {}", i + 1, scene.name);
        text::draw_str(&mut c, name_font, x, y, &name, Color::hex(0xFFFFFF), BG);
        let p = Para::plain(scene.caption, cap_font).lines(2);
        let col = Colors::on(c.th, Color::hex(0xC8C8C8), BG);
        text::draw_para(&mut c, x, y + name_font.line_height(), w as i32, &p, &col);
    }
    write_png_rgb(path, s.w, s.h, &s.rgb);
    println!("{} ({}x{})", path.display(), s.w, s.h);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [out, first, count] = args.as_slice() {
        let (first, count): (usize, usize) = (first.parse().unwrap(), count.parse().unwrap());
        let shots: Vec<_> = SCENES
            .iter()
            .skip(first)
            .take(count)
            .map(|s| (s, render(s).gray()))
            .collect();
        sheet(2, 3, std::path::Path::new(out), &shots);
        return;
    }
    std::fs::create_dir_all(snapshot_dir()).unwrap();
    let mut shots = Vec::new();
    for scene in SCENES {
        let fb = render(scene);
        let gray = fb.gray();
        write_png_1bit(
            &snapshot_dir().join(format!("{}.png", scene.name)),
            fb.w,
            fb.h,
            &gray,
        );
        let _ = std::fs::remove_file(snapshot_dir().join(format!("{}.new.png", scene.name)));
        shots.push((scene, gray));
    }
    println!("{} snapshots in {}", shots.len(), snapshot_dir().display());
    sheet(
        1,
        6,
        &artifacts_dir().join("epaper-1in54-v2-ui-contact-sheet.png"),
        &shots,
    );
    sheet(
        2,
        3,
        &artifacts_dir().join("epaper-1in54-v2-ui-contact-sheet-2x.png"),
        &shots,
    );
}

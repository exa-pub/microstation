//! The ssd1306 driver (SSD1306 and SH1106) against m5emu's OLED model: the set-up, a pattern
//! over the whole picture and one area changed; the glass must show it pixel for pixel, upright
//! on the modules mounted half a turn (m5emu's `upside_down`), with the SH1106's column offset
//! and a quarter turn.
use chips::display::ssd1306::{Oled as Model, SH1106, SSD1306, SSD1306_128X32};
use chips::display::{Display, PanelSpec};
use emutests::{block_on, shared, Bus, Shared};
use ssd1306::{sequence, sequence_len, Chip, Oled, Panel, ADDR};

/// A bit for every pixel that no mirror, shift or turn leaves in place.
fn lit(x: u16, y: u16, salt: u32) -> bool {
    let v = (x as u32).wrapping_mul(2_654_435_761) ^ (y as u32).wrapping_mul(40_503) ^ salt;
    (v >> 9) & 1 != 0
}

fn framebuffer(p: &Panel, salt: u32) -> Vec<u8> {
    let (w, h) = p.size();
    let mut fb = vec![0u8; p.framebuffer_len()];
    for y in 0..h {
        for x in 0..w {
            if lit(x, y, salt) {
                fb[y as usize * p.stride() + x as usize / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    fb
}

fn rig(spec: PanelSpec, p: &Panel) -> (Shared<Model>, Oled<Bus>) {
    let m = shared(Model::new(spec));
    let mut o = Oled::new(Bus::default().with(ADDR, &m), ADDR, p);
    match p.chip {
        Chip::Ssd1306 => {
            let s: [u8; sequence_len(Chip::Ssd1306)] = sequence(p);
            block_on(o.init(&s)).unwrap();
        }
        Chip::Sh1106 => {
            let s: [u8; sequence_len(Chip::Sh1106)] = sequence(p);
            block_on(o.init(&s)).unwrap();
        }
    }
    block_on(o.clear()).unwrap();
    (m, o)
}

/// The glass's pixel (gx, gy) is the picture's pixel there (transposed for a quarter turn).
fn check(m: &Shared<Model>, p: &Panel, salt: u32) {
    let f = m.lock().unwrap().frame();
    let (w, h) = (p.width, p.height);
    assert_eq!(f.len(), w as usize * h as usize);
    for gy in 0..h {
        for gx in 0..w {
            let (x, y) = if p.swap_xy { (gy, gx) } else { (gx, gy) };
            let want = if lit(x, y, salt) { 0xFFFF } else { 0 };
            assert_eq!(f[gy as usize * w as usize + gx as usize], want, "glass ({gx}, {gy})");
        }
    }
}

const MODULE: Panel = Panel {
    chip: Chip::Ssd1306,
    width: 128,
    height: 64,
    x_offset: 0,
    mirror_x: true,
    mirror_y: true,
    swap_xy: false,
    contrast: 0x7F,
    invert: false,
};

fn glasses() -> Vec<(PanelSpec, Panel)> {
    vec![
        (SSD1306, MODULE),
        (SSD1306_128X32, Panel { height: 32, ..MODULE }),
        (SH1106, Panel { chip: Chip::Sh1106, x_offset: 2, ..MODULE }),
        (PanelSpec { upside_down: false, ..SSD1306 }, Panel { mirror_x: false, mirror_y: false, ..MODULE }),
        (SH1106, Panel { chip: Chip::Sh1106, x_offset: 2, swap_xy: true, ..MODULE }),
        (SSD1306_128X32, Panel { height: 32, swap_xy: true, ..MODULE }),
    ]
}

#[test]
fn a_pattern_shows_upright_and_in_place() {
    for (spec, p) in glasses() {
        let (m, mut o) = rig(spec, &p);
        let (w, h) = p.size();
        block_on(o.flush(&framebuffer(&p, 1), 0, 0, w, h)).unwrap();
        assert!(m.lock().unwrap().frame().iter().all(|&px| px == 0), "dark before display on");
        block_on(o.display_on()).unwrap();
        check(&m, &p, 1);
    }
}

#[test]
fn a_partial_flush_changes_only_its_area() {
    for (spec, p) in glasses() {
        let (m, mut o) = rig(spec, &p);
        let (w, h) = p.size();
        block_on(o.flush(&framebuffer(&p, 1), 0, 0, w, h)).unwrap();
        block_on(o.display_on()).unwrap();
        // the new picture everywhere, flushed only over an area: outside it the old one stays
        let new = framebuffer(&p, 2);
        let (ax, ay, aw, ah) = (5, 3, 21, 13);
        block_on(o.flush(&new, ax, ay, aw, ah)).unwrap();
        // the area on the glass; a page write takes whole pages of 8 rows
        let (c0, c1, r0, r1) = if p.swap_xy { (ay, ay + ah, ax, ax + aw) } else { (ax, ax + aw, ay, ay + ah) };
        let rows = r0 / 8 * 8..r1.div_ceil(8) * 8;
        let f = m.lock().unwrap().frame();
        for gy in 0..p.height {
            for gx in 0..p.width {
                let (x, y) = if p.swap_xy { (gy, gx) } else { (gx, gy) };
                let salt = if (c0..c1).contains(&gx) && rows.contains(&gy) { 2 } else { 1 };
                let want = if lit(x, y, salt) { 0xFFFF } else { 0 };
                assert_eq!(f[gy as usize * p.width as usize + gx as usize], want, "{} glass ({gx}, {gy})", spec.name);
            }
        }
    }
}

#[test]
fn contrast_inversion_and_display_off() {
    let (m, mut o) = rig(SSD1306, &MODULE);
    {
        let m = m.lock().unwrap();
        assert!(m.charge_pump, "the SSD1306 lights only with its pump");
        assert_eq!(m.contrast, 0x7F);
    }
    block_on(o.display_on()).unwrap();
    block_on(o.set_contrast(0x20)).unwrap();
    block_on(o.set_invert(true)).unwrap();
    {
        let m = m.lock().unwrap();
        assert_eq!((m.contrast, m.inverse, m.on), (0x20, true, true));
        assert!(m.frame().iter().all(|&px| px == 0xFFFF), "a cleared RAM, inverted, is all lit");
    }
    block_on(o.display_off()).unwrap();
    assert!(!m.lock().unwrap().on);
}

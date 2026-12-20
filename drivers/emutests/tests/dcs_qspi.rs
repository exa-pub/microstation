//! The QSPI DCS driver (drivers/display/dcs-qspi) against m5emu's DCS panel model on its quad
//! SPI interface: each board table, then a pattern over the whole picture in bands, and the
//! glass must show it upright, true-coloured and in place; then an aligned partial update.
//!
//! The glasses are m5emu's chip specs; the panel parameters are what a board's `[screen]`
//! would say for that glass.
use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;

use chips::display::dcs::Panel as Model;
use chips::display::{axs15231b, co5300, sh8601, spd2010, st77916, st77922, Display, PanelSpec};
use dcs_qspi::madctl::{MX, MY};
use dcs_qspi::{chip, init, Cmd, Controller, DcsQspi, Panel, QspiBus};
use testkit::{block_on, CountDelay};

type M = Rc<RefCell<Model>>;

/// Every byte of a selection reaches the model's QSPI input; raising CS ends the selection.
struct Bus(M);
impl Bus {
    fn send(&self, bytes: &[u8]) {
        Display::write_bits(&mut *self.0.borrow_mut(), bytes, bytes.len() * 8);
    }
}
impl QspiBus for Bus {
    type Error = Infallible;
    async fn write(&mut self, opcode: u8, cmd: u8, data: &[u8]) -> Result<(), Infallible> {
        self.send(&[opcode, 0, cmd, 0]);
        if !data.is_empty() {
            self.send(data);
        }
        self.0.borrow_mut().deselect();
        Ok(())
    }
    async fn read(&mut self, opcode: u8, cmd: u8, buf: &mut [u8]) -> Result<(), Infallible> {
        self.send(&[opcode, 0, cmd, 0]);
        let got = self.0.borrow_mut().read_bits(buf.len() * 8);
        buf.copy_from_slice(&got);
        self.0.borrow_mut().deselect();
        Ok(())
    }
    async fn begin_quad(&mut self, opcode: u8, cmd: u8) -> Result<(), Infallible> {
        self.send(&[opcode, 0, cmd, 0]);
        Ok(())
    }
    async fn write_quad(&mut self, data: &[u8]) -> Result<(), Infallible> {
        self.send(data);
        Ok(())
    }
    async fn end(&mut self) -> Result<(), Infallible> {
        self.0.borrow_mut().deselect();
        Ok(())
    }
}

fn pattern(x: u16, y: u16) -> u16 {
    x.wrapping_mul(31) ^ y.wrapping_mul(2047) ^ 0x5a5a
}

/// One glass: the model's spec, the controller, the board's table, its `[screen]`.
struct Glass {
    spec: PanelSpec,
    chip: &'static Controller,
    table: &'static [Cmd],
    panel: Panel,
}

fn bring_up(g: &Glass) -> (M, DcsQspi<Bus>) {
    let m: M = Rc::new(RefCell::new(Model::new(g.spec)));
    let panel: &'static Panel = Box::leak(Box::new(g.panel));
    let mut d = DcsQspi::new(Bus(m.clone()), g.chip, panel);
    let mut seq = g.table.to_vec();
    // what dcs_qspi::sequence appends (its const form needs a static table length)
    seq.push(Cmd::new(
        dcs_qspi::cmd::COLMOD,
        core::slice::from_ref(&g.chip.colmod),
    ));
    seq.push(Cmd::new(
        dcs_qspi::cmd::MADCTL,
        core::slice::from_ref(&panel.madctl),
    ));
    seq.push(Cmd::new(
        if panel.invert {
            dcs_qspi::cmd::INVON
        } else {
            dcs_qspi::cmd::INVOFF
        },
        &[],
    ));
    let mut delay = CountDelay::default();
    block_on(d.init(&seq, &mut delay)).unwrap();
    (m, d)
}

/// The picture in bands of `band` rows, as a framebuffer flush would send it.
fn draw(d: &mut DcsQspi<Bus>, p: &Panel, band: u16, f: impl Fn(u16, u16) -> u16) {
    let mut y = 0;
    while y < p.height {
        let h = band.min(p.height - y);
        let bytes: Vec<u8> = (y..y + h)
            .flat_map(|yy| (0..p.width).map(move |x| (x, yy)))
            .flat_map(|(x, yy)| f(x, yy).to_be_bytes())
            .collect();
        // two chunks, as DMA would split them
        let (a, b) = bytes.split_at(bytes.len() / 2);
        block_on(d.write_pixels(0, y, p.width, h, [a, b])).unwrap();
        y += h;
    }
}

const fn panel(w: u16, h: u16, x_offset: u16, madctl: u8, invert: bool) -> Panel {
    Panel {
        width: w,
        height: h,
        x_offset,
        y_offset: 0,
        madctl,
        invert,
    }
}

fn glasses() -> Vec<(&'static str, Glass)> {
    let g = |spec, chip, table, panel| Glass {
        spec,
        chip,
        table,
        panel,
    };
    vec![
        // Waveshare ESP32-S3-Touch-LCD-1.85 family and VoCat: IPS, INVON
        (
            "ST77916 V2",
            g(
                st77916::ST77916,
                &chip::ST77916,
                init::ST77916_V2,
                panel(360, 360, 0, 0, true),
            ),
        ),
        (
            "ST77916",
            g(
                st77916::ST77916,
                &chip::ST77916,
                init::ST77916,
                panel(360, 360, 0, 0, true),
            ),
        ),
        (
            "ST77916 V1",
            g(
                st77916::ST77916,
                &chip::ST77916,
                init::ST77916_V1,
                panel(360, 360, 0, 0, true),
            ),
        ),
        // Taiji Pi S3: mirrored in both axes
        (
            "ST77916 Taiji",
            g(
                st77916::ST77916,
                &chip::ST77916,
                init::ST77916_TAIJI,
                panel(360, 360, 0, MX | MY, true),
            ),
        ),
        // Waveshare AMOLEDs
        (
            "CO5300 1.75",
            g(
                co5300::CO5300_466X466,
                &chip::CO5300,
                init::CO5300_175,
                panel(466, 466, 6, 0, false),
            ),
        ),
        (
            "CO5300 1.32",
            g(
                co5300::CO5300_466X466,
                &chip::CO5300,
                init::CO5300_132,
                panel(466, 466, 6, 0, false),
            ),
        ),
        (
            "CO5300 1.8 V2",
            g(
                co5300::CO5300_368X448,
                &chip::CO5300,
                init::CO5300,
                panel(368, 448, 16, 0, false),
            ),
        ),
        (
            "CO5300 2.06",
            g(
                co5300::CO5300_410X502,
                &chip::CO5300,
                init::CO5300_206,
                panel(410, 502, 22, 0, false),
            ),
        ),
        (
            "CO5300 2.16",
            g(
                co5300::CO5300_480X480,
                &chip::CO5300,
                init::CO5300,
                panel(480, 480, 0, 0, false),
            ),
        ),
        (
            "SH8601 1.8",
            g(
                sh8601::SH8601_368X448,
                &chip::SH8601,
                init::SH8601,
                panel(368, 448, 0, 0, false),
            ),
        ),
        // Waveshare 1.46 and SenseCAP Watcher
        (
            "SPD2010",
            g(
                spd2010::SPD2010,
                &chip::SPD2010,
                init::SPD2010,
                panel(412, 412, 0, 0, false),
            ),
        ),
        // Waveshare 3.49 bar and 3.5B
        (
            "AXS15231B 3.49",
            g(
                axs15231b::AXS15231B_172X640,
                &chip::AXS15231B,
                init::AXS15231B_349,
                panel(172, 640, 0, 0, false),
            ),
        ),
        (
            "AXS15231B 3.5B",
            g(
                axs15231b::AXS15231B_320X480,
                &chip::AXS15231B,
                init::AXS15231B_35B,
                panel(320, 480, 0, 0, false),
            ),
        ),
        // LCDWIKI ES3C35P
        (
            "ST77922",
            g(
                st77922::ST77922,
                &chip::ST77922,
                init::ST77922,
                panel(320, 480, 0, 0, false),
            ),
        ),
    ]
}

/// What the glass shows at panel (x, y) for a glass mounted with `madctl`.
fn shown(frame: &[u16], p: &Panel, x: u16, y: u16) -> u16 {
    let (mut gx, mut gy) = (x as usize, y as usize);
    if p.madctl & MX != 0 {
        gx = p.width as usize - 1 - gx;
    }
    if p.madctl & MY != 0 {
        gy = p.height as usize - 1 - gy;
    }
    frame[gy * p.width as usize + gx]
}

#[test]
fn every_glass_shows_the_pattern_upright_and_true_coloured() {
    for (name, g) in glasses() {
        let (m, mut d) = bring_up(&g);
        let p = g.panel;
        draw(&mut d, &p, 40, pattern);
        if g.spec.emissive {
            block_on(d.set_brightness(0xFF)).unwrap();
        }
        assert!(
            m.borrow().frame().iter().all(|&px| px == 0),
            "{name}: dark until DISPON"
        );
        block_on(d.display_on()).unwrap();
        let f = m.borrow().frame();
        assert_eq!(f.len(), p.width as usize * p.height as usize, "{name}");
        for y in 0..p.height {
            for x in 0..p.width {
                assert_eq!(shown(&f, &p, x, y), pattern(x, y), "{name} at ({x}, {y})");
            }
        }
    }
}

#[test]
fn an_aligned_partial_update_changes_only_its_window() {
    for (name, g) in glasses() {
        let (m, mut d) = bring_up(&g);
        let p = g.panel;
        draw(&mut d, &p, 64, pattern);
        if g.spec.emissive {
            block_on(d.set_brightness(0xFF)).unwrap();
        }
        block_on(d.display_on()).unwrap();
        let (x, y, w, h) = d.align(101, 33, 7, 5);
        if g.chip.raset {
            assert!(x <= 101 && y <= 33 && x + w >= 108 && y + h >= 38, "{name}");
            let px: Vec<u8> = (0..w as usize * h as usize)
                .flat_map(|_| 0xF81Fu16.to_be_bytes())
                .collect();
            block_on(d.write_pixels(x, y, w, h, [&px[..]])).unwrap();
        } else {
            // AXS15231B: the next frame, from row 0, with the window painted into it
            let inside = |xx: u16, yy: u16| (33..38).contains(&yy) && (x..x + w).contains(&xx);
            draw(&mut d, &p, 64, |xx, yy| {
                if inside(xx, yy) {
                    0xF81F
                } else {
                    pattern(xx, yy)
                }
            });
        }
        let f = m.borrow().frame();
        for yy in 0..p.height {
            for xx in 0..p.width {
                let inside = (x..x + w).contains(&xx) && (y..y + h).contains(&yy);
                let want = if inside { 0xF81F } else { pattern(xx, yy) };
                assert_eq!(shown(&f, &p, xx, yy), want, "{name} at ({xx}, {yy})");
            }
        }
    }
}

#[test]
fn an_amoled_is_as_bright_as_wrdisbv() {
    let g = &glasses()[4].1;
    let (m, mut d) = bring_up(g);
    draw(&mut d, &g.panel, 466, |_, _| 0xFFFF);
    block_on(d.display_on()).unwrap();
    block_on(d.set_brightness(0)).unwrap();
    assert!(m.borrow().frame().iter().all(|&px| px == 0));
    block_on(d.set_brightness(0x80)).unwrap();
    let px = m.borrow().frame()[0];
    assert!(px != 0 && px != 0xFFFF);
}

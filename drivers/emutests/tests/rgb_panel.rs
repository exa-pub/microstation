//! The rgb-panel driver against m5emu's RGB panel models (ST7701S, GC9503, ST7262, all the DCS
//! model with `Interface::Rgb`): the set-up bit-banged as nine-bit words, decoded by the
//! model's 3-wire input, then a frame on the RGB stream, which the glass must show pixel for
//! pixel in true colours.
//!
//! Modelled: the 3-wire words, Command2 banks, SLPOUT, DISPON, INVON against IPS glass,
//! MADCTL's colour order, the RGB stream. Not modelled: the vendor registers' effect, timing.
use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;

use chips::display::dcs::Panel as Model;
use chips::display::gc9503::GC9503 as GC9503_SPEC;
use chips::display::st7262::ST7262 as ST7262_SPEC;
use chips::display::st7701s::ST7701S_IPS;
use chips::display::{Display, PanelSpec};
use chips::io_expander::tca9554::{Pca953x, Variant as ModelVariant};
use chips::io_expander::IoExpander;
use emutests::{shared, Bus, Shared};
use rgb_panel::{
    init, sequence_len, timing, write_sequence, Cmd, Controller, Lines, Panel, RgbPanel, COLMOD_16,
    COLMOD_18, GC9503_MADCTL_DEFAULT,
};
use tca9554::{Tca9554, Variant};
use testkit::{block_on, CountDelay};

type M = Rc<RefCell<Model>>;

/// The panel's serial input on its three lines: a rising clock with CS low takes a bit, CS
/// going high ends the command.
struct Wire {
    m: M,
    cs: bool,
    scl: bool,
}
impl Wire {
    fn new(m: &M) -> Self {
        Self {
            m: m.clone(),
            cs: true,
            scl: false,
        }
    }
    fn drive(&mut self, cs: bool, scl: bool, sda: bool) {
        let mut m = self.m.borrow_mut();
        if cs && !self.cs {
            Display::deselect(&mut *m);
        }
        if !cs && scl && !self.scl {
            Display::clock(&mut *m, sda);
        }
        (self.cs, self.scl) = (cs, scl);
    }
}
impl Lines for Wire {
    type Error = Infallible;
    async fn set(&mut self, cs: bool, scl: bool, sda: bool) -> Result<(), Infallible> {
        self.drive(cs, scl, sda);
        Ok(())
    }
}

/// The lines as a TCA9554's pins (the EV board: p1 CS, p2 SCL, p3 SDA; the 4B: p0, p2, p1),
/// one output-register write per edge through the tca9554 driver; the panel sees what the
/// expander model drives.
struct Expander {
    drv: Tca9554<Bus>,
    model: Shared<Pca953x>,
    pins: [u8; 3],
    others: u8,
    wire: Wire,
}
impl Lines for Expander {
    type Error = embedded_hal::i2c::ErrorKind;
    async fn set(&mut self, cs: bool, scl: bool, sda: bool) -> Result<(), Self::Error> {
        let [c, k, d] = self.pins;
        let v = self.others | (cs as u8) << c | (scl as u8) << k | (sda as u8) << d;
        self.drv.write(tca9554::reg::OUTPUT, v).await?;
        let x = self.model.lock().unwrap();
        let (cs, scl, sda) = (
            x.output(c) == Some(true),
            x.output(k) == Some(true),
            x.output(d) == Some(true),
        );
        drop(x);
        self.wire.drive(cs, scl, sda);
        Ok(())
    }
}

fn seq(table: &'static [Cmd], p: Panel) -> Vec<Cmd> {
    let p: &'static Panel = Box::leak(Box::new(p));
    let mut v = vec![Cmd::new(0, &[]); sequence_len(p.controller, table)];
    assert_eq!(write_sequence(table, p, &mut v), v.len());
    v
}

/// A colour for every pixel that no mirror, shift or red/blue swap leaves in place.
fn px(x: usize, y: usize) -> u16 {
    let v = (x as u32).wrapping_mul(2_654_435_761) ^ (y as u32).wrapping_mul(40_503) ^ 0x5a5a;
    (v >> 7) as u16 | 0x8000
}

/// The pattern as the LCD_CAM sends it: RGB565, little-endian words, row by row.
fn stream(w: usize, h: usize) -> (Vec<u8>, Vec<u16>) {
    let px: Vec<u16> = (0..h).flat_map(|y| (0..w).map(move |x| px(x, y))).collect();
    (px.iter().flat_map(|p| p.to_le_bytes()).collect(), px)
}

/// Set up `spec` with `table` behind `panel` on plain lines, send a frame, return the glass.
fn shown(spec: PanelSpec, table: &'static [Cmd], panel: Panel) -> (M, Vec<u16>, Vec<u16>) {
    let m = Rc::new(RefCell::new(Model::new(spec)));
    let mut d = RgbPanel::new(Wire::new(&m));
    block_on(d.init(&seq(table, panel), &mut CountDelay::default())).unwrap();
    let (w, h) = (panel.timing.h_res as usize, panel.timing.v_res as usize);
    let (bytes, want) = stream(w, h);
    m.borrow_mut().rgb_frame(w as u32, h as u32, &bytes);
    let f = m.borrow().frame();
    (m, f, want)
}

const GC9503_EV: Panel = Panel {
    controller: Controller::Gc9503,
    madctl: GC9503_MADCTL_DEFAULT,
    colmod: COLMOD_16,
    timing: timing::RGB_480X480,
};
const ST7701S_4B: Panel = Panel {
    controller: Controller::St7701s,
    madctl: 0,
    colmod: COLMOD_18,
    timing: timing::RGB_480X480,
};

#[test]
fn dark_until_set_up() {
    let m = Model::new(ST7701S_IPS);
    assert!(m.sleeping && !m.on);
    let m = Model::new(GC9503_SPEC);
    assert!(m.sleeping && !m.on);
}

#[test]
fn st7701s_waveshare_4b_shows_the_stream_upright_in_true_colours() {
    let (m, f, want) = shown(ST7701S_IPS, init::ST7701S_WAVESHARE_4B, ST7701S_4B);
    let m = m.borrow();
    assert!(
        m.on && !m.sleeping && m.inverted,
        "SLPOUT, DISPON, INVON for the IPS glass"
    );
    assert_eq!(m.madctl, 0, "the table's MADCTL, sent in Command1");
    assert!(f == want, "pixel for pixel");
}

#[test]
fn st7701s_default_table_on_its_glass() {
    let spec = PanelSpec {
        ips: false,
        ..ST7701S_IPS
    };
    let (m, f, want) = shown(spec, init::ST7701S, ST7701S_4B);
    assert!(m.borrow().on && !m.borrow().inverted);
    assert!(f == want);
}

#[test]
fn gc9503_ev_board_and_yuying_bar() {
    let (m, f, want) = shown(GC9503_SPEC, init::GC9503, GC9503_EV);
    assert!(m.borrow().on && !m.borrow().sleeping);
    assert!(f == want, "480 x 480");
    let bar = PanelSpec {
        name: "GC9503-376x960",
        mem_width: 376,
        mem_height: 960,
        width: 376,
        height: 960,
        ..GC9503_SPEC
    };
    let p = Panel {
        timing: timing::RGB_376X960,
        ..GC9503_EV
    };
    let (m, f, want) = shown(bar, init::GC9503_YUYING_376X960, p);
    assert!(m.borrow().on && !m.borrow().sleeping);
    assert!(f == want, "376 x 960");
}

#[test]
fn st7262_needs_no_set_up() {
    for t in [
        timing::ST7262_EV_BOARD_2,
        timing::ST7262_WAVESHARE_4_3C,
        timing::ST7262_WAVESHARE_7C,
    ] {
        let p = Panel {
            controller: Controller::St7262,
            madctl: 0,
            colmod: 0,
            timing: t,
        };
        let (_, f, want) = shown(ST7262_SPEC, &[], p);
        assert!(f == want);
    }
}

/// The EV board and the 4B bit-bang the bus through a TCA9554 at 0x20.
#[test]
fn set_up_through_the_expander() {
    for (spec, table, panel, pins) in [
        (GC9503_SPEC, init::GC9503, GC9503_EV, [1u8, 2, 3]),
        (
            ST7701S_IPS,
            init::ST7701S_WAVESHARE_4B,
            ST7701S_4B,
            [0, 2, 1],
        ),
    ] {
        let model = shared(Pca953x::new(ModelVariant::Tca9554));
        let mut drv = Tca9554::new(Bus::default().with(0x20, &model), 0x20, Variant::Tca9554);
        let lines: u8 = pins.iter().map(|p| 1 << p).sum();
        block_on(drv.init(lines, 1 << pins[0])).unwrap();
        let m = Rc::new(RefCell::new(Model::new(spec)));
        let x = Expander {
            drv,
            model,
            pins,
            others: 0,
            wire: Wire::new(&m),
        };
        let mut d = RgbPanel::new(x);
        block_on(d.init(&seq(table, panel), &mut CountDelay::default())).unwrap();
        let (bytes, want) = stream(480, 480);
        m.borrow_mut().rgb_frame(480, 480, &bytes);
        assert!(m.borrow().on && !m.borrow().sleeping, "{}", spec.name);
        assert!(m.borrow().frame() == want, "{}", spec.name);
    }
}

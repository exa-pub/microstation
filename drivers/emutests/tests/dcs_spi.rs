//! The generic DCS driver (drivers/display/dcs-spi) against m5emu's DCS panel model: each
//! controller's table, then a known pattern over the whole picture, and the glass must show
//! it upright, true-coloured and in place.
//!
//! The glasses are m5emu's: its chip specs, and the board specs of its device modules (copied
//! here, the device crates are no dependency). The panel parameters are what a board's
//! `[screen]` would say for that glass.
use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;

use chips::display::dcs::Panel as Model;
use chips::display::{
    gc9107, gc9309na, gc9a01, gc9d01n, ili9341, jd9853, nv3023, nv3030b, st7735s, st7789, st7796,
    Display, PanelSpec, ILI9342C as ILI9342C_SPEC,
};
use dcs_spi::madctl::{BGR, MV, MX, MY};
use dcs_spi::{init, Cmd, DcsSpi, Panel};
use testkit::{block_on, CountDelay};

/// The whole set-up of `table` behind `p`, as a board's constant would hold it.
fn seq(table: &[Cmd], p: &Panel) -> Vec<Cmd> {
    let p: &'static Panel = Box::leak(Box::new(*p));
    let mut v = vec![Cmd::new(0, &[]); dcs_spi::sequence_len(table)];
    assert_eq!(dcs_spi::write_sequence(table, p, &mut v), v.len());
    v
}

/// A controller's table and the glass in front of it.
type Setup = (&'static [Cmd], Panel);

type M = Rc<RefCell<Model>>;

/// The bus: every write reaches the model's serial input with the D/C level it has.
struct Bus(M);
impl embedded_hal_async::spi::ErrorType for Bus {
    type Error = Infallible;
}
impl embedded_hal_async::spi::SpiBus<u8> for Bus {
    async fn read(&mut self, _: &mut [u8]) -> Result<(), Infallible> {
        unimplemented!("the driver only writes")
    }
    async fn write(&mut self, b: &[u8]) -> Result<(), Infallible> {
        Display::write_bits(&mut *self.0.borrow_mut(), b, b.len() * 8);
        Ok(())
    }
    async fn transfer(&mut self, _: &mut [u8], _: &[u8]) -> Result<(), Infallible> {
        unimplemented!("the driver only writes")
    }
    async fn transfer_in_place(&mut self, _: &mut [u8]) -> Result<(), Infallible> {
        unimplemented!("the driver only writes")
    }
    async fn flush(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
}

/// Chip select: raising it ends the selection.
struct Cs(M);
/// Data/command.
struct Dc(M);
impl embedded_hal::digital::ErrorType for Cs {
    type Error = Infallible;
}
impl embedded_hal::digital::OutputPin for Cs {
    fn set_low(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
        self.0.borrow_mut().deselect();
        Ok(())
    }
}
impl embedded_hal::digital::ErrorType for Dc {
    type Error = Infallible;
}
impl embedded_hal::digital::OutputPin for Dc {
    fn set_low(&mut self) -> Result<(), Infallible> {
        Display::set_dc(&mut *self.0.borrow_mut(), false);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
        Display::set_dc(&mut *self.0.borrow_mut(), true);
        Ok(())
    }
}

fn rig(spec: PanelSpec, panel: Panel) -> (M, DcsSpi<Bus, Cs, Dc>) {
    let m = Rc::new(RefCell::new(Model::new(spec)));
    let d = DcsSpi::new(Bus(m.clone()), Cs(m.clone()), Dc(m.clone()), &panel);
    (m, d)
}

/// A colour for every pixel that no turn, mirror, shift or red/blue swap leaves in place.
fn px(x: u16, y: u16) -> u16 {
    let v = (x as u32).wrapping_mul(2_654_435_761) ^ (y as u32).wrapping_mul(40_503) ^ 0x5a5a;
    (v >> 7) as u16 | 0x8000 // red never zero: a red/blue swap shows
}

/// The pattern over the whole picture, one row per write.
fn draw(d: &mut DcsSpi<Bus, Cs, Dc>, p: &Panel) {
    let (w, h) = (p.width, p.height);
    block_on(d.begin_pixels(0, 0, w, h)).unwrap();
    for y in 0..h {
        let row: Vec<u8> = (0..w).flat_map(|x| px(x, y).to_be_bytes()).collect();
        block_on(d.pixels(&row)).unwrap();
    }
    block_on(d.end_pixels()).unwrap();
}

/// What the glass shows after set-up, the pattern and display on.
fn shown(spec: PanelSpec, (t, p): Setup) -> (M, Vec<u16>) {
    let (m, mut d) = rig(spec, p);
    block_on(d.init(&seq(t, &p), &mut CountDelay::default())).unwrap();
    draw(&mut d, &p);
    block_on(d.display_on()).unwrap();
    let f = m.borrow().frame();
    (m, f)
}

fn pattern(w: u16, h: u16) -> Vec<u16> {
    (0..h).flat_map(|y| (0..w).map(move |x| px(x, y))).collect()
}

fn panel(
    table: &'static [Cmd],
    w: u16,
    h: u16,
    off: (u16, u16),
    madctl: u8,
    invert: bool,
) -> Setup {
    let p = Panel {
        width: w,
        height: h,
        x_offset: off.0,
        y_offset: off.1,
        madctl,
        invert,
    };
    (table, p)
}

/// Every glass: (what it is, m5emu's spec, the panel parameters that put the picture upright).
fn glasses() -> Vec<(&'static str, PanelSpec, Setup)> {
    use init::*;
    vec![
        // the Core2: landscape RAM, BGR IPS glass
        (
            "ILI9342C Core2",
            ILI9342C_SPEC,
            panel(ILI9342C, 320, 240, (0, 0), BGR, true),
        ),
        // lcdwiki ES3C28P: the ILI9341V's portrait RAM behind a landscape glass
        // (m5emu devices/lcdwiki/src/es3c28p, ILI9341_ES3C28P)
        (
            "ILI9341V ES3C28P",
            PanelSpec {
                name: "ILI9341V-ES3C28P",
                swap_xy: true,
                ..ili9341::ILI9341_IPS
            },
            panel(ILI9341, 320, 240, (0, 0), MV | BGR, true),
        ),
        // UNIHIKER K10: gate lines reversed (devices/dfrobot/src/unihiker_k10, ILI9341_K10)
        (
            "ILI9341 K10",
            PanelSpec {
                rows_reversed: true,
                ..ili9341::ILI9341
            },
            panel(ILI9341, 240, 320, (0, 0), MY | BGR, false),
        ),
        // 240 x 280 at row 20 of the 240 x 320 RAM
        (
            "ST7789 240x280",
            st7789::ST7789_240X280,
            panel(ST7789, 240, 280, (0, 20), 0, true),
        ),
        // the StickS3's ST7789P3 (m5emu models it as the V2's glass): 135 x 240 at 52 / 40
        (
            "ST7789P3 135x240",
            st7789::ST7789V2_135X240,
            panel(ST7789, 135, 240, (52, 40), BGR, true),
        ),
        // CHD box 2.8": landscape, not IPS (devices/chd/src/esp32_s3_box, ST7789_CHD_2_8)
        (
            "ST7789 CHD 2.8",
            PanelSpec {
                ips: false,
                swap_xy: true,
                rows_reversed: true,
                ..st7789::ST7789.glass("ST7789-320x240-CHD", 240, 320, 0, 0)
            },
            panel(ST7789, 320, 240, (0, 0), MV | MX, false),
        ),
        // ES3C40P 4.0" (devices/lcdwiki/src/es3c40p, ST7796S_ES3C40P)
        (
            "ST7796S ES3C40P",
            PanelSpec {
                name: "ST7796S-ES3C40P",
                ips: true,
                bgr_glass: true,
                cols_reversed: true,
                ..st7796::ST7796
            },
            panel(ST7796, 320, 480, (0, 0), MX | BGR, true),
        ),
        // CHD box 3.5": landscape (devices/chd/src/esp32_s3_box, ST7796_CHD_3_5)
        (
            "ST7796 CHD 3.5",
            PanelSpec {
                name: "ST7796-480x320-CHD",
                ips: true,
                bgr_glass: true,
                swap_xy: true,
                ..st7796::ST7796
            },
            panel(ST7796, 480, 320, (0, 0), MV | BGR, true),
        ),
        // T-Display S3 Pro: 222 columns from column 49
        (
            "ST7796U 222x480",
            st7796::ST7796_222X480,
            panel(ST7796, 222, 480, (49, 0), BGR, true),
        ),
        // Assistant Core 1.83": 284 RAM rows turned landscape, source lines reversed
        // (devices/assistant_core/src/box_1_83_2mic, NV3030B_1_83)
        (
            "NV3030B 1.83",
            PanelSpec {
                swap_xy: true,
                cols_reversed: true,
                ips: true,
                ..nv3030b::NV3030B.glass("NV3030B-284x240", 240, 284, 0, 36)
            },
            panel(NV3030B, 284, 240, (0, 0), MV | MY, true),
        ),
        // Assistant Core 2.0": landscape and half a turn; the window counts from the mirrored
        // end, so 296 rows of 320 start at address 24 (devices/assistant_core/src/box_2_0_touch)
        (
            "NV3030B 2.0",
            PanelSpec {
                swap_xy: true,
                upside_down: true,
                ..nv3030b::NV3030B.glass("NV3030B-296x240", 240, 296, 0, 0)
            },
            panel(NV3030B, 296, 240, (24, 0), MV | MX | MY, false),
        ),
        // StickC-style 80 x 160 at 26 / 1 of 132 x 162, half a turn
        (
            "ST7735S 80x160",
            st7735s::ST7735S_80X160,
            panel(ST7735S, 80, 160, (26, 1), MX | MY | BGR, true),
        ),
        // AtomS3R 128 x 128 at 2 / 1 of 132 x 132, half a turn: mirrored, the rows start at 3
        (
            "ST7735S 128x128",
            st7735s::ST7735S_128X128,
            panel(ST7735S, 128, 128, (2, 3), MX | MY | BGR, true),
        ),
        // DNESP32S3M 0.96": landscape (devices/alientek/src/atk_dnesp32s3m, ST7735S_DNESP32S3M)
        (
            "ST7735S DNESP32S3M",
            PanelSpec {
                swap_xy: true,
                upside_down: false,
                cols_reversed: true,
                ..st7735s::ST7735S_80X160
            },
            panel(ST7735S, 160, 80, (1, 26), MV | MY | BGR, true),
        ),
        // AtomS3: 128 x 128 at row 32 of 128 x 160
        (
            "GC9107 128x128",
            gc9107::GC9107_128X128,
            panel(GC9107, 128, 128, (0, 32), 0, false),
        ),
        // jiuchuan-s3 (devices/jiuchuan/src/esp32_s3, GC9309NA_JIUCHUAN)
        (
            "GC9309NA jiuchuan",
            PanelSpec {
                cols_reversed: true,
                bgr_glass: true,
                ..gc9309na::GC9309NA.glass("GC9309NA-240x296", 240, 296, 0, 0)
            },
            panel(GC9309NA, 240, 296, (0, 0), MX | BGR, false),
        ),
        // Xingzhi Cube 0.85" (devices/nologo/src/xingzhi_cube, NV3023_085)
        (
            "NV3023 0.85",
            PanelSpec {
                name: "NV3023-0.85",
                rows_reversed: true,
                bgr_glass: true,
                ..nv3023::NV3023
            },
            panel(NV3023, 128, 128, (0, 0), MY | BGR, false),
        ),
        // mPython v3: 172 columns from 34, landscape and half a turn
        // (devices/labplus/src/mpython_v3, JD9853_MPYTHON)
        (
            "JD9853 mPython",
            PanelSpec {
                swap_xy: true,
                upside_down: true,
                ..jd9853::JD9853.glass("JD9853-320x172", 172, 320, 34, 0)
            },
            panel(JD9853, 320, 172, (0, 34), MV | MX | MY, false),
        ),
        // Chain Captain 240 x 240, half a turn: mirrored, the rows start at 320 - 240
        (
            "JD9853 240x240",
            jd9853::JD9853_240X240,
            panel(JD9853, 240, 240, (0, 80), MX | MY, false),
        ),
        // GC9A01 240 x 240 round, normally black (M5Dial, Spotpear, Movecall, ElectronBot)
        (
            "GC9A01",
            gc9a01::GC9A01,
            panel(GC9A01, 240, 240, (0, 0), 0, true),
        ),
        // Spotpear Ball: its glass shows the columns the other way; xiaozhi mirrors X
        // (devices/spotpear/src/ball, GC9A01_BALL)
        (
            "GC9A01 Ball",
            PanelSpec {
                cols_reversed: true,
                ..gc9a01::GC9A01
            },
            panel(GC9A01, 240, 240, (0, 0), MX, true),
        ),
        // LilyGO T-Circle-S3: 160 x 160 round
        (
            "GC9D01N T-Circle-S3",
            gc9d01n::GC9D01N,
            panel(GC9D01N, 160, 160, (0, 0), 0, false),
        ),
    ]
}

#[test]
fn every_glass_shows_the_pattern_upright_in_true_colours() {
    for (name, spec, (t, p)) in glasses() {
        let (m, f) = shown(spec, (t, p));
        assert_eq!(
            spec.shown(),
            (p.width as usize, p.height as usize),
            "{name}: size"
        );
        let want = pattern(p.width, p.height);
        let wrong = f.iter().zip(&want).filter(|(a, b)| a != b).count();
        assert_eq!(wrong, 0, "{name}: {wrong} of {} pixels differ", want.len());
        let model = m.borrow();
        assert_eq!((model.colmod, model.madctl), (0x55, p.madctl), "{name}");
        assert_eq!(model.inverted, p.invert, "{name}");
        // every pixel written landed in RAM: none fell off its edge
        assert_eq!(model.pixels_written, want.len() as u64, "{name}");
    }
}

#[test]
fn the_glass_stays_dark_until_display_on() {
    for (name, spec, (t, p)) in glasses() {
        let (m, mut d) = rig(spec, p);
        block_on(d.init(&seq(t, &p), &mut CountDelay::default())).unwrap();
        draw(&mut d, &p);
        {
            let model = m.borrow();
            assert!(!model.sleeping && !model.on, "{name}");
            assert!(model.frame().iter().all(|&px| px == 0), "{name}");
        }
        block_on(d.display_on()).unwrap();
        assert!(m.borrow().on, "{name}");
    }
}

#[test]
fn a_software_reset_clears_what_was_set_before() {
    // a panel without a reset line: SWRESET first, then the same picture
    let spec = st7789::ST7789_240X280;
    let (t, p) = panel(init::ST7789, 240, 280, (0, 20), 0, true);
    let (m, mut d) = rig(spec, p);
    block_on(d.command(dcs_spi::cmd::MADCTL, &[MV])).unwrap();
    block_on(d.soft_reset(&mut CountDelay::default())).unwrap();
    block_on(d.init(&seq(t, &p), &mut CountDelay::default())).unwrap();
    draw(&mut d, &p);
    block_on(d.display_on()).unwrap();
    assert_eq!(m.borrow().resets, 1);
    assert_eq!(m.borrow().frame(), pattern(240, 280));
}

#[test]
fn a_partial_window_lands_at_its_place() {
    // a 10 x 6 block at (100, 50) of the CHD 2.8" landscape glass, after a black screen
    let spec = PanelSpec {
        ips: false,
        swap_xy: true,
        rows_reversed: true,
        ..st7789::ST7789.glass("ST7789-320x240-CHD", 240, 320, 0, 0)
    };
    let (t, p) = panel(init::ST7789, 320, 240, (0, 0), MV | MX, false);
    let (m, mut d) = rig(spec, p);
    block_on(d.init(&seq(t, &p), &mut CountDelay::default())).unwrap();
    let black = vec![0u8; 320 * 240 * 2];
    block_on(d.write_pixels(0, 0, 320, 240, [&black[..]])).unwrap();
    let block: Vec<u8> = (0..60).flat_map(|_| 0xF800u16.to_be_bytes()).collect();
    block_on(d.write_pixels(100, 50, 10, 6, [&block[..]])).unwrap();
    block_on(d.display_on()).unwrap();
    let f = m.borrow().frame();
    for y in 0..240 {
        for x in 0..320 {
            let inside = (100..110).contains(&x) && (50..56).contains(&y);
            assert_eq!(
                f[y * 320 + x],
                if inside { 0xF800 } else { 0 },
                "({x}, {y})"
            );
        }
    }
}

#[test]
fn a_wrong_setting_shows() {
    // the check above is not blind: each wrong parameter of the Core2 changes the picture
    let (_, spec, (t, good)) = glasses().remove(0);
    let want = pattern(320, 240);
    for bad in [
        Panel {
            invert: false,
            ..good
        },
        Panel { madctl: 0, ..good },
        Panel {
            madctl: BGR | MX,
            ..good
        },
        Panel {
            x_offset: 1,
            width: 319,
            ..good
        },
    ] {
        let (_, f) = shown(spec, (t, bad));
        assert_ne!(f, want, "{bad:?}");
    }
}

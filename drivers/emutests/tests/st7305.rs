//! The st7305 driver against m5emu's ST7305 model (Waveshare ESP32-S3-RLCD-4.2's glass): the
//! set-up, a pattern over the whole picture, then one area; the landscape glass must show it
//! pixel for pixel.
use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;

use chips::display::st7305::{Rlcd as Model, ST7305};
use chips::display::Display;
use st7305::{sequence, Panel, St7305};
use testkit::{block_on, CountDelay};

type M = Rc<RefCell<Model>>;

struct Bus(M);
impl embedded_hal_async::spi::ErrorType for Bus {
    type Error = Infallible;
}
impl embedded_hal_async::spi::SpiBus<u8> for Bus {
    async fn read(&mut self, _: &mut [u8]) -> Result<(), Infallible> {
        unimplemented!()
    }
    async fn write(&mut self, b: &[u8]) -> Result<(), Infallible> {
        Display::write_bits(&mut *self.0.borrow_mut(), b, b.len() * 8);
        Ok(())
    }
    async fn transfer(&mut self, _: &mut [u8], _: &[u8]) -> Result<(), Infallible> {
        unimplemented!()
    }
    async fn transfer_in_place(&mut self, _: &mut [u8]) -> Result<(), Infallible> {
        unimplemented!()
    }
    async fn flush(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
}
struct Cs(M);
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

/// The board's glass as its `[screen]` would give it.
const RLCD42: Panel = Panel {
    width: 400,
    height: 300,
    col_offset: 0x12,
    row_offset: 0,
    swap_xy: true,
    mirror_x: false,
    mirror_y: true,
    invert: true,
};

fn white(x: usize, y: usize, salt: usize) -> bool {
    (x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ salt) >> 9 & 1 != 0
}

fn framebuffer(salt: usize) -> Vec<u8> {
    let mut fb = vec![0u8; RLCD42.framebuffer_len()];
    for y in 0..300 {
        for x in 0..400 {
            if white(x, y, salt) {
                fb[y * 50 + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    fb
}

fn rig() -> (M, St7305<Bus, Cs, Dc>) {
    let m = Rc::new(RefCell::new(Model::new(ST7305)));
    let mut d = St7305::new(Bus(m.clone()), Cs(m.clone()), Dc(m.clone()), &RLCD42);
    block_on(d.init(&sequence(&RLCD42), &mut CountDelay::default())).unwrap();
    (m, d)
}

#[test]
fn a_pattern_shows_upright_and_in_place() {
    let (m, mut d) = rig();
    block_on(d.flush(&framebuffer(1), 0, 0, 400, 300)).unwrap();
    assert!(m.borrow().frame().iter().all(|&p| p == 0xFFFF), "off: the bare glass");
    block_on(d.display_on()).unwrap();
    let f = m.borrow().frame();
    for y in 0..300 {
        for x in 0..400 {
            let want = if white(x, y, 1) { 0xFFFF } else { 0 };
            assert_eq!(f[y * 400 + x], want, "({x}, {y})");
        }
    }
}

#[test]
fn an_area_changes_only_its_units() {
    let (m, mut d) = rig();
    block_on(d.flush(&framebuffer(1), 0, 0, 400, 300)).unwrap();
    block_on(d.display_on()).unwrap();
    let (ax, ay, aw, ah) = (33, 101, 50, 17);
    block_on(d.flush(&framebuffer(2), ax, ay, aw, ah)).unwrap();
    // the window in units: gates (x) in pairs, sources (299 - y) in twelves
    let xs = ax as usize / 2 * 2..(ax + aw) as usize + (ax + aw) as usize % 2;
    let (s0, s1) = (299 - (ay + ah - 1) as usize, 299 - ay as usize);
    let sources = s0 / 12 * 12..(s1 / 12 + 1) * 12;
    let f = m.borrow().frame();
    for y in 0..300 {
        for x in 0..400 {
            let salt = if xs.contains(&x) && sources.contains(&(299 - y)) { 2 } else { 1 };
            let want = if white(x, y, salt) { 0xFFFF } else { 0 };
            assert_eq!(f[y * 400 + x], want, "({x}, {y})");
        }
    }
    assert!(m.borrow().on && !m.borrow().sleeping && m.borrow().inverted);
}

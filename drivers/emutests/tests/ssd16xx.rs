//! The ssd16xx crate against m5emu's e-paper models: the SSD16xx model as the SSD1681 (1.54"),
//! the SSD1677 of the 3.97" (its first gate line at the bottom, as m5emu's device has it), the
//! 128 × 296 SSD16xx of the Maza AI boards, and the UC81xx model as the SSD2683 (Zectrix 4.2").
//! A pattern goes up with a full refresh, then rectangles change one by one with partial
//! refreshes; after each the glass must equal the picture pixel for pixel, turned as configured.
use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;

use chips::display::ssd1681::{Epaper as Ssd16xxModel, SSD1677, SSD1681, SSD16XX_128X296};
use chips::display::uc81xx::{Epaper as Uc81xxModel, SSD2683_400X300};
use chips::display::{Display, PanelSpec};
use embedded_hal::spi::Operation;
use ssd16xx::convert::{Mono, Rotation};
use ssd16xx::ssd2683;
use ssd16xx::{Glass, Panel, PanelConfig, RefreshKind, Spec, Words};
use testkit::block_on;

/// The model and the clock the delays move.
struct Rig<M> {
    m: M,
    now_ns: u64,
}
type Shared<M> = Rc<RefCell<Rig<M>>>;

struct Dev<M>(Shared<M>);
struct Dc<M>(Shared<M>);
struct Rst<M>(Shared<M>);
struct Busy<M>(Shared<M>);
struct Delay<M>(Shared<M>);

impl<M: Display> embedded_hal_async::spi::ErrorType for Dev<M> {
    type Error = Infallible;
}
impl<M: Display> embedded_hal_async::spi::SpiDevice for Dev<M> {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Infallible> {
        let mut r = self.0.borrow_mut();
        for op in ops {
            match op {
                Operation::Write(b) => r.m.write_bits(b, b.len() * 8),
                _ => unimplemented!("the drivers only write"),
            }
        }
        r.m.deselect();
        Ok(())
    }
}
impl<M: Display> embedded_hal::digital::ErrorType for Dc<M> {
    type Error = Infallible;
}
impl<M: Display> embedded_hal::digital::OutputPin for Dc<M> {
    fn set_low(&mut self) -> Result<(), Infallible> {
        self.0.borrow_mut().m.set_dc(false);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
        self.0.borrow_mut().m.set_dc(true);
        Ok(())
    }
}
impl<M: Display> embedded_hal::digital::ErrorType for Rst<M> {
    type Error = Infallible;
}
impl<M: Display> embedded_hal::digital::OutputPin for Rst<M> {
    fn set_low(&mut self) -> Result<(), Infallible> {
        self.0.borrow_mut().m.reset();
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
}
impl<M: Display> embedded_hal::digital::ErrorType for Busy<M> {
    type Error = Infallible;
}
impl<M: Display> embedded_hal::digital::InputPin for Busy<M> {
    fn is_high(&mut self) -> Result<bool, Infallible> {
        Ok(self.0.borrow().m.busy().unwrap())
    }
    fn is_low(&mut self) -> Result<bool, Infallible> {
        Ok(!self.0.borrow().m.busy().unwrap())
    }
}
impl<M: Display> embedded_hal_async::delay::DelayNs for Delay<M> {
    async fn delay_ns(&mut self, ns: u32) {
        let mut r = self.0.borrow_mut();
        r.now_ns += ns as u64;
        let t = r.now_ns;
        r.m.advance(t);
    }
}

fn shared<M>(m: M) -> Shared<M> {
    Rc::new(RefCell::new(Rig { m, now_ns: 0 }))
}

/// A picture of pure black and white that no turn or shift leaves in place.
fn picture(w: u16, h: u16, salt: u32) -> Vec<u16> {
    (0..h as u32)
        .flat_map(|y| (0..w as u32).map(move |x| (x, y)))
        .map(|(x, y)| {
            let v = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503) ^ salt;
            if (v >> 11) & 1 != 0 { 0xFFFF } else { 0x0000 }
        })
        .collect()
}

/// Paint rectangle `r` of `px` (`w` wide) with the pattern of `salt`.
fn repaint(px: &mut [u16], w: u16, h: u16, r: (i32, i32, i32, i32), salt: u32) {
    let other = picture(w, h, salt);
    for y in r.1..r.1 + r.3 {
        for x in r.0..r.0 + r.2 {
            let i = y as usize * w as usize + x as usize;
            px[i] = other[i];
        }
    }
}

/// The glass shows the picture, turned by `rot`.
fn check<M: Display>(rig: &Shared<M>, g: Glass, rot: Rotation, px: &[u16], what: &str) {
    let f = rig.borrow().m.frame();
    assert_eq!(f.len(), g.width as usize * g.height as usize);
    let (lw, _) = g.logical(rot);
    for py in 0..g.height {
        for gx in 0..g.width {
            let (x, y) = rot.to_logical(g, gx, py);
            let want = px[y as usize * lw as usize + x as usize];
            let got = f[py as usize * g.width as usize + gx as usize];
            assert_eq!(got, want, "{what}: glass ({gx}, {py})");
        }
    }
}

/// Rectangles in the logical picture, changed one after the other.
fn rects(lw: u16, lh: u16) -> Vec<(i32, i32, i32, i32)> {
    let (w, h) = (lw as i32, lh as i32);
    vec![(3, 5, 17, 9), (w - 30, h - 20, 30, 20), (w / 2, 0, 1, h), (0, h / 3, w, 2), (11, 13, 40, 40)]
}

fn run_ssd16xx(model: PanelSpec, spec: &'static Spec, rot: Rotation) {
    let rig = shared(Ssd16xxModel::new(model));
    let cfg = PanelConfig { rotation: rot, mono: Mono::UI, ..PanelConfig::new(spec) };
    let mut p = Panel::new(Dev(rig.clone()), Dc(rig.clone()), Rst(rig.clone()), Busy(rig.clone()), Delay(rig.clone()), cfg);
    let g = spec.glass;
    let (lw, lh) = g.logical(rot);
    let mut px = picture(lw, lh, 1);
    let now = |r: &Shared<Ssd16xxModel>| r.borrow().now_ns / 1_000_000;
    let rep = block_on(p.flush(&Words::new(&px, lw, lh).unwrap(), [(0, 0, lw as i32, lh as i32)], now(&rig))).unwrap();
    assert_eq!(rep.kind, Some(RefreshKind::Full));
    check(&rig, g, rot, &px, &format!("{} full", model.name));
    for (i, r) in rects(lw, lh).into_iter().enumerate() {
        repaint(&mut px, lw, lh, r, 10 + i as u32);
        let rep = block_on(p.flush(&Words::new(&px, lw, lh).unwrap(), [r], now(&rig))).unwrap();
        assert_eq!(rep.kind, Some(RefreshKind::Partial));
        check(&rig, g, rot, &px, &format!("{} partial {i}", model.name));
    }
    assert_eq!(rig.borrow().m.refreshes, 1 + rects(lw, lh).len() as u64);
}

const SSD1677_800X480: Spec = Spec::ssd1677(Glass { width: 800, height: 480 });
const SSD1608_128X296: Spec = Spec::ssd1608(Glass { width: 128, height: 296 });

#[test]
fn ssd1681_upright_and_turned() {
    run_ssd16xx(SSD1681, &ssd16xx::SSD1681_200X200, Rotation::R0);
    run_ssd16xx(SSD1681, &ssd16xx::SSD1681_200X200, Rotation::R90);
}

#[test]
fn ssd1677_with_its_first_gate_at_the_bottom() {
    // m5emu's 3.97" device: `PanelSpec { rows_reversed: true, ..SSD1677 }`
    run_ssd16xx(PanelSpec { rows_reversed: true, ..SSD1677 }, &SSD1677_800X480, Rotation::R0);
}

#[test]
fn ssd1608_class_landscape_on_the_portrait_ram() {
    // xiaozhi draws the Maza AI's 296 × 128 picture with its x up the RAM rows: R270 here
    run_ssd16xx(SSD16XX_128X296, &SSD1608_128X296, Rotation::R270);
}

#[test]
fn ssd2683_full_and_windowed_partial_refreshes() {
    let rig = shared(Uc81xxModel::new(SSD2683_400X300));
    let g = ssd2683::GLASS_400X300;
    let mut shadow = vec![0u8; g.frame_bytes()];
    let cfg = ssd2683::Config { mono: Mono::UI, ..ssd2683::Config::new(g) };
    let mut p = ssd2683::Panel::new(Dev(rig.clone()), Dc(rig.clone()), Rst(rig.clone()), Busy(rig.clone()), Delay(rig.clone()), cfg, &mut shadow);
    let (lw, lh) = (400, 300);
    let mut px = picture(lw, lh, 1);
    let now = |r: &Shared<Uc81xxModel>| r.borrow().now_ns / 1_000_000;
    let rep = block_on(p.flush(&Words::new(&px, lw, lh).unwrap(), [(0, 0, 400, 300)], now(&rig))).unwrap();
    assert_eq!(rep.kind, Some(RefreshKind::Full));
    check(&rig, g, Rotation::R0, &px, "SSD2683 full");
    for (i, r) in rects(lw, lh).into_iter().enumerate() {
        repaint(&mut px, lw, lh, r, 10 + i as u32);
        let rep = block_on(p.flush(&Words::new(&px, lw, lh).unwrap(), [r], now(&rig))).unwrap();
        assert_eq!(rep.kind, Some(RefreshKind::Partial));
        check(&rig, g, Rotation::R0, &px, &format!("SSD2683 partial {i}"));
    }
    assert_eq!(rig.borrow().m.refreshes, 6);
    block_on(p.sleep()).unwrap();
    assert!(rig.borrow().m.deep_sleep);
}

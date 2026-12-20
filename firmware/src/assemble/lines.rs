//! Lines: a GPIO of the SoC, or a pin or rail of a part on the I2C bus (a PMIC, an IO
//! expander), switched on and off by their "on" level; and the power-up sequence over them.
//!
//! The descriptor says where each line is (`desc::LINE_*`, `desc::PowerLines`) and the order of
//! the power-up (`desc::POWER_UP`); only the chips a board has are compiled (`board_lines_on`).
use core::sync::atomic::{AtomicPtr, Ordering};

use embassy_time::{Duration, Timer};
use esp_hal::gpio::Output;

use super::{I2cBus, Locked, desc};

/// The I2C bus the lines on parts are reached through (set by `init` before the power-up).
static BUS: AtomicPtr<I2cBus> = AtomicPtr::new(core::ptr::null_mut());

pub(super) fn set_bus(bus: &'static I2cBus) {
    BUS.store(bus as *const I2cBus as *mut I2cBus, Ordering::Release);
}

fn bus() -> &'static I2cBus {
    // SAFETY: set once from a `&'static` before any line is switched (`init`)
    unsafe { &*BUS.load(Ordering::Acquire) }
}

/// Where a line on a part is.
#[derive(Clone, Copy)]
#[allow(dead_code)] // (each board uses a few)
pub enum At {
    #[cfg(board_lines_on = "axp192")]
    Axp192Gpio(u8),
    #[cfg(board_lines_on = "axp192")]
    Axp192Pwm1,
    #[cfg(board_lines_on = "axp192")]
    Axp192Rail(axp192::Output),
    #[cfg(board_lines_on = "axp2101")]
    Axp2101Rail(axp2101::Rail),
    /// (address, pin)
    #[cfg(board_lines_on = "tca9554")]
    Tca9554(u8, u8),
    #[cfg(board_lines_on = "tca9555")]
    Tca9555(u8, u8),
    #[cfg(board_lines_on = "ch32v003")]
    Ch32v003(u8, u8),
    /// The CH32V003's PWM output: on = full duty.
    #[cfg(board_lines_on = "ch32v003")]
    Ch32v003Pwm(u8),
}

/// A line on a part and the level that means "on".
#[derive(Clone, Copy)]
pub struct Remote {
    pub at: At,
    pub high: bool,
}

/// An IO expander and its output pins (bit n = pin n), at their "off" levels after its set-up.
#[allow(dead_code)]
pub struct Expander {
    pub chip: ExpChip,
    pub addr: u8,
    pub outputs: u16,
    pub levels: u16,
}

#[allow(dead_code)]
pub enum ExpChip {
    #[cfg(board_lines_on = "tca9554")]
    Tca9554(tca9554::Variant),
    #[cfg(board_lines_on = "tca9555")]
    Tca9555,
    #[cfg(board_lines_on = "ch32v003")]
    Ch32v003,
}

/// A step of the power-up sequence.
#[derive(Clone, Copy)]
#[allow(dead_code)]
pub enum PowerOp {
    /// A PMIC register: write, or (register, clear, set).
    Write(u8, u8),
    Modify(u8, u8, u8),
    /// A line on a part, on or off.
    Line(Remote, bool),
    /// A SoC line of `PowerLines` (by its index) to a level, after its first.
    Soc(u8, bool),
    /// An expander's set-up (`desc::EXPANDERS`).
    Expander(u8),
    DelayMs(u32),
}

/// A line as a driver holds it: each board's are one of these types (`desc::*Line`), so the
/// drivers that switch them are compiled for what the board has.
#[allow(async_fn_in_trait)]
pub trait Switch {
    /// On or off.
    async fn set(&mut self, on: bool);
}

/// The board has no such line.
pub struct NoLine;

impl Switch for NoLine {
    async fn set(&mut self, _on: bool) {}
}

/// A GPIO of the SoC, and whether "on" is high.
#[allow(dead_code)] // (a board whose lines are all on parts)
pub struct SocLine(pub Output<'static>, pub bool);

impl Switch for SocLine {
    async fn set(&mut self, on: bool) {
        self.0.set_level((on == self.1).into());
    }
}

/// The CH32V003's direction and output registers as last written (its firmware's are not read
/// back).
#[cfg(board_lines_on = "ch32v003")]
static CH32_REGS: embassy_sync::blocking_mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    core::cell::Cell<ch32v003_io::Regs>,
> = embassy_sync::blocking_mutex::Mutex::new(core::cell::Cell::new(ch32v003_io::Regs {
    direction: 0,
    output: 0,
}));

/// A line on a part, switched over the bus (a failure is logged: the bus is shared by both
/// cores).
impl Switch for Remote {
    #[allow(unreachable_code, unused_variables)] // (a board without lines on parts)
    async fn set(&mut self, on: bool) {
        let r = *self;
        let level = on == r.high;
        let mut bus = bus().lock().await;
        #[allow(unused_variables)]
        let i2c = Locked(&mut *bus);
        let ok: bool = match r.at {
            #[cfg(board_lines_on = "axp192")]
            At::Axp192Gpio(n) => {
                let (reg, bit) = if n <= 2 {
                    (axp192::reg::GPIO012_LEVEL, 1 << n)
                } else {
                    (axp192::reg::GPIO34_LEVEL, 1 << (n - 3))
                };
                pmic_modify_on(i2c, reg, bit, if level { bit } else { 0 }).await
            }
            #[cfg(board_lines_on = "axp192")]
            At::Axp192Pwm1 => {
                pmic_write_on(i2c, axp192::reg::PWM1_DUTY, if level { 0xff } else { 0 }).await
            }
            #[cfg(board_lines_on = "axp192")]
            At::Axp192Rail(out) => {
                let bit = out as u8;
                pmic_modify_on(
                    i2c,
                    axp192::reg::OUTPUT_CTRL,
                    bit,
                    if level { bit } else { 0 },
                )
                .await
            }
            #[cfg(board_lines_on = "axp2101")]
            At::Axp2101Rail(rail) => {
                let (reg, bit) = rail.enable();
                pmic_modify_on(i2c, reg, bit, if level { bit } else { 0 }).await
            }
            #[cfg(board_lines_on = "tca9554")]
            At::Tca9554(addr, pin) => {
                // (the variant matters for the set-up only)
                tca9554::Tca9554::new(i2c, addr, tca9554::Variant::Tca9554)
                    .set_pin(pin, level)
                    .await
                    .is_ok()
            }
            #[cfg(board_lines_on = "tca9555")]
            At::Tca9555(addr, pin) => tca9555::Tca9555::new(i2c, addr)
                .set_pin(pin, level)
                .await
                .is_ok(),
            #[cfg(board_lines_on = "ch32v003")]
            At::Ch32v003(addr, pin) => {
                let mut x =
                    ch32v003_io::Ch32v003Io::with_regs(i2c, addr, CH32_REGS.lock(|c| c.get()));
                let ok = x.set_pin(pin, level).await.is_ok();
                CH32_REGS.lock(|c| c.set(x.regs()));
                ok
            }
            #[cfg(board_lines_on = "ch32v003")]
            At::Ch32v003Pwm(addr) => ch32v003_io::Ch32v003Io::new(i2c, addr)
                .set_pwm(if level { 0xff } else { 0 })
                .await
                .is_ok(),
        };
        if !ok {
            log::warn!("lines: a line on the I2C bus did not switch");
        }
    }
}

/// The level of an IO expander's input (a key), `None` when the expander did not answer.
#[cfg(board_keys = "gpio-expander")]
#[allow(unreachable_patterns)]
pub(super) async fn input(at: At) -> Option<bool> {
    let mut bus = bus().lock().await;
    let i2c = Locked(&mut *bus);
    match at {
        #[cfg(board_lines_on = "tca9554")]
        At::Tca9554(addr, pin) => tca9554::Tca9554::new(i2c, addr, tca9554::Variant::Tca9554)
            .pin(pin)
            .await
            .ok(),
        #[cfg(board_lines_on = "tca9555")]
        At::Tca9555(addr, pin) => tca9555::Tca9555::new(i2c, addr).pin(pin).await.ok(),
        _ => None,
    }
}

/// A PMIC register write (`desc::PMIC_ADDR`), the bus held for it.
#[cfg(any(board_pmic = "axp192", board_pmic = "axp2101"))]
pub(super) async fn pmic_write(reg: u8, v: u8) -> bool {
    pmic_write_on(Locked(&mut *bus().lock().await), reg, v).await
}

/// [`pmic_modify_on`] with the bus held for it.
#[cfg(any(board_pmic = "axp192", board_pmic = "axp2101"))]
pub(super) async fn pmic_modify(reg: u8, clear: u8, set: u8) -> bool {
    pmic_modify_on(Locked(&mut *bus().lock().await), reg, clear, set).await
}

#[cfg(any(board_pmic = "axp192", board_pmic = "axp2101"))]
async fn pmic_write_on(mut i2c: Locked<'_>, reg: u8, v: u8) -> bool {
    use embedded_hal_async::i2c::I2c as _;
    match i2c.write(desc::PMIC_ADDR, &[reg, v]).await {
        Ok(()) => true,
        Err(e) => {
            log::warn!("pmic: write {reg:#04x}: {e:?}");
            false
        }
    }
}

/// Change bits of a PMIC register: the bus is held from the read to the write, and a failed
/// read changes nothing (a zero taken for an output control would switch off the SoC's own
/// supply; the driver keeps `PMIC_KEEP_ON` on whatever was read).
#[cfg(any(board_pmic = "axp192", board_pmic = "axp2101"))]
async fn pmic_modify_on(i2c: Locked<'_>, reg: u8, clear: u8, set: u8) -> bool {
    #[cfg(board_pmic = "axp192")]
    let ok = axp192::Axp192::new(i2c, desc::PMIC_ADDR)
        .with_keep_on(desc::PMIC_KEEP_ON)
        .modify(reg, clear, set)
        .await
        .is_ok();
    #[cfg(board_pmic = "axp2101")]
    let ok = axp2101::Axp2101::new(i2c, desc::PMIC_ADDR)
        .with_keep_on(desc::PMIC_KEEP_ON)
        .modify(reg, clear, set)
        .await
        .is_ok();
    if !ok {
        log::warn!("pmic: {reg:#04x} not changed (a read or the write failed)");
    }
    ok
}

/// Set up an expander: its outputs at their "off" levels, the rest inputs.
#[allow(dead_code, unused_variables, unreachable_code)]
async fn expander_init(x: &Expander) {
    let mut bus = bus().lock().await;
    let i2c = Locked(&mut *bus);
    let ok: bool = match x.chip {
        #[cfg(board_lines_on = "tca9554")]
        ExpChip::Tca9554(v) => tca9554::Tca9554::new(i2c, x.addr, v)
            .init(x.outputs as u8, x.levels as u8)
            .await
            .is_ok(),
        #[cfg(board_lines_on = "tca9555")]
        ExpChip::Tca9555 => tca9555::Tca9555::new(i2c, x.addr)
            .init(x.outputs, x.levels)
            .await
            .is_ok(),
        #[cfg(board_lines_on = "ch32v003")]
        ExpChip::Ch32v003 => {
            let mut c = ch32v003_io::Ch32v003Io::new(i2c, x.addr);
            let ok = c.init(x.outputs as u8, x.levels as u8).await.is_ok();
            CH32_REGS.lock(|r| r.set(c.regs()));
            ok
        }
    };
    if !ok {
        log::warn!("lines: the expander at {:#04x} did not answer", x.addr);
    }
}

/// The board's power-up sequence (`desc::POWER_UP`), after the SoC's lines took their first
/// level (`power_lines!`).
#[allow(unused_variables)]
pub(super) async fn power_up(lines: &mut desc::PowerLines) {
    for op in desc::POWER_UP {
        match *op {
            #[cfg(any(board_pmic = "axp192", board_pmic = "axp2101"))]
            PowerOp::Write(reg, v) => {
                pmic_write(reg, v).await;
            }
            #[cfg(any(board_pmic = "axp192", board_pmic = "axp2101"))]
            PowerOp::Modify(reg, clear, set) => {
                pmic_modify(reg, clear, set).await;
            }
            // (register steps go to a PMIC: the descriptor's check)
            #[cfg(not(any(board_pmic = "axp192", board_pmic = "axp2101")))]
            PowerOp::Write(..) | PowerOp::Modify(..) => {}
            PowerOp::Line(mut r, on) => r.set(on).await,
            PowerOp::Soc(i, high) => lines.set(i, high),
            PowerOp::Expander(i) => expander_init(&desc::EXPANDERS[i as usize]).await,
            PowerOp::DelayMs(ms) => Timer::after(Duration::from_millis(ms as u64)).await,
        }
    }
}

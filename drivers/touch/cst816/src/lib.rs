//! Hynitron CST816S, CST816T, CST816D, CST820 (and CST716): single-touch controllers on I2C
//! 0x15 that share one register map and differ in the chip ID at 0xA7.
//!
//! From the CST816S register declaration and the reference drivers (esp-bsp
//! `esp_lcd_touch_cst816s`, SensorLib `TouchDrvCST816`, linux `hynitron-cst816x`):
//! - 0x01 gesture, 0x02 finger count, 0x03..0x06 X and Y (12 bits, high nibble first): one
//!   burst from 0x01 is a consistent report;
//! - 0xA7 chip ID, 0xA8 project ID, 0xA9 firmware version;
//! - 0xFA IrqCtl, 0xED pulse width, 0xEC MotionMask (bit 0: double click), 0xFE DisAutoSleep,
//!   0xE5 = 0x03 deep sleep (only RSTn ends it).
//!
//! **Quirks.**
//! - Standby: two seconds after the last touch the chip stops acknowledging its address until a
//!   touch wakes it (it pulses INT then) or RSTn resets it. So probe right after [`reset`], and
//!   [`Cst816::read`] takes an address NACK for "asleep, nothing new" rather than an error.
//! - Disabling auto-sleep keeps it answering. SensorLib resets the chip and waits 50 ms before
//!   writing it; some CST816T then return 0xFF in every register, which reads as no touch here.
//! - The gesture register keeps its code until the next press.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal::i2c::{Error as _, ErrorKind};
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;
pub use touchpoints::{Point, Touches};

/// The address of every part of the family.
pub const ADDR: u8 = 0x15;
/// One finger.
pub const MAX_POINTS: usize = 1;
/// RSTn held low (SensorLib: 30 ms is enough; the data sheet asks for 0.1 ms).
pub const RESET_LOW_MS: u32 = 10;
/// From the end of reset until the chip takes writes (SensorLib waits 50 ms).
pub const RESET_READY_MS: u32 = 50;

/// Register addresses.
pub mod reg {
    pub const GESTURE: u8 = 0x01;
    pub const FINGER_NUM: u8 = 0x02;
    pub const CHIP_ID: u8 = 0xA7;
    pub const PROJECT_ID: u8 = 0xA8;
    pub const FW_VERSION: u8 = 0xA9;
    pub const SLEEP: u8 = 0xE5;
    pub const MOTION_MASK: u8 = 0xEC;
    pub const IRQ_PULSE_WIDTH: u8 = 0xED;
    pub const IRQ_CTL: u8 = 0xFA;
    pub const DIS_AUTO_SLEEP: u8 = 0xFE;
}

/// The part, by its chip ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Cst816s,
    Cst816t,
    Cst816d,
    Cst820,
    Cst716,
}

impl Variant {
    pub fn from_id(id: u8) -> Option<Self> {
        Some(match id {
            0xB4 => Self::Cst816s,
            0xB5 => Self::Cst816t,
            0xB6 => Self::Cst816d,
            0xB7 => Self::Cst820,
            0x20 => Self::Cst716,
            _ => return None,
        })
    }
}

/// What [`Cst816::probe`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    pub variant: Variant,
    pub project: u8,
    pub firmware: u8,
}

/// The gesture register: the chip's own reading of the last stroke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    None,
    SwipeUp,
    SwipeDown,
    SwipeLeft,
    SwipeRight,
    Click,
    DoubleClick,
    LongPress,
    Other(u8),
}

impl Gesture {
    pub fn from_code(c: u8) -> Self {
        match c {
            0x00 => Self::None,
            0x01 => Self::SwipeUp,
            0x02 => Self::SwipeDown,
            0x03 => Self::SwipeLeft,
            0x04 => Self::SwipeRight,
            0x05 => Self::Click,
            0x0B => Self::DoubleClick,
            0x0C => Self::LongPress,
            c => Self::Other(c),
        }
    }
}

/// One report: the finger (in the chip's coordinates) and the gesture register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub touches: Touches<MAX_POINTS>,
    pub gesture: Gesture,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    I2c(E),
    /// Not a chip ID of the family (0xFF or 0x00: the chip is asleep or absent).
    WrongChip(u8),
}

/// Pulse RSTn (low = reset) and wait until the chip answers. It is awake afterwards: probe and
/// configure it then.
pub async fn reset<P: OutputPin>(rst: &mut P, delay: &mut impl DelayNs) -> Result<(), P::Error> {
    rst.set_low()?;
    delay.delay_ms(RESET_LOW_MS).await;
    rst.set_high()?;
    delay.delay_ms(RESET_READY_MS).await;
    Ok(())
}

/// The controller on its I2C bus.
pub struct Cst816<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Cst816<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// Write one register.
    pub async fn write(&mut self, reg: u8, value: u8) -> Result<(), Error<I::Error>> {
        self.i2c
            .write(self.addr, &[reg, value])
            .await
            .map_err(Error::I2c)
    }

    /// Read consecutive registers from `reg`.
    pub async fn read_regs(&mut self, reg: u8, buf: &mut [u8]) -> Result<(), Error<I::Error>> {
        self.i2c
            .write_read(self.addr, &[reg], buf)
            .await
            .map_err(Error::I2c)
    }

    /// Chip ID, project and firmware version (0xA7..0xA9). Call it after [`reset`]: a chip in
    /// standby does not answer.
    pub async fn probe(&mut self) -> Result<Info, Error<I::Error>> {
        let mut b = [0u8; 3];
        self.read_regs(reg::CHIP_ID, &mut b).await?;
        let variant = Variant::from_id(b[0]).ok_or(Error::WrongChip(b[0]))?;
        if variant == Variant::Cst716 && b[2] == 0 {
            // 0x20 alone is also the CST226SE's ID (SensorLib takes a CST716 with a version only)
            return Err(Error::WrongChip(b[0]));
        }
        Ok(Info {
            variant,
            project: b[1],
            firmware: b[2],
        })
    }

    /// Keep the chip answering between touches (0xFE = 1). Call it within the awake time after
    /// [`reset`].
    pub async fn disable_auto_sleep(&mut self) -> Result<(), Error<I::Error>> {
        self.write(reg::DIS_AUTO_SLEEP, 0x01).await
    }

    /// Deep sleep; only a reset wakes it.
    pub async fn sleep(&mut self) -> Result<(), Error<I::Error>> {
        self.write(reg::SLEEP, 0x03).await
    }

    /// One burst read of the report (0x01..0x06). `None` when the chip does not acknowledge
    /// its address: it is in standby, so nobody touches it.
    pub async fn read(&mut self) -> Result<Option<Report>, Error<I::Error>> {
        let mut b = [0u8; 6];
        match self.read_regs(reg::GESTURE, &mut b).await {
            Ok(()) => Ok(Some(decode(&b))),
            Err(Error::I2c(e)) if matches!(e.kind(), ErrorKind::NoAcknowledge(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// The report from 0x01: gesture, finger count, X high/low, Y high/low.
pub fn decode(b: &[u8; 6]) -> Report {
    let mut touches = Touches::RELEASED;
    // 0xFF everywhere: a CST816T after auto-sleep was turned off, no finger
    let n = if b[1] == 0xFF { 0 } else { b[1] & 0x0F };
    if n > 0 {
        touches.push(Point {
            id: 0,
            x: ((b[2] as u16 & 0x0F) << 8) | b[3] as u16,
            y: ((b[4] as u16 & 0x0F) << 8) | b[5] as u16,
        });
    }
    Report {
        touches,
        gesture: Gesture::from_code(b[0]),
    }
}

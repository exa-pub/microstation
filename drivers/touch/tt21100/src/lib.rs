//! Parade TT21100 touch controller (I2C 0x24), as on the ESP32-S3-BOX and some BOX-3 and
//! Korvo-2 boards.
//!
//! From the reference drivers (esp-bsp `esp_lcd_touch_tt21100`, LovyanGFX `Touch_TT21xxx`):
//! - reads have no register pointer: every read starts at the current report, whose first two
//!   bytes are its length (little-endian). Length 2 means nothing to report.
//! - a touch report: length, report ID, time stamp, the record count in bits 4:0 of byte 5,
//!   10-byte records from byte 7: type in bits 2:0 (0 = finger), then the touch ID in bits 4:0
//!   and the tip (in contact) in bit 7, X and Y little-endian, pressure, axis, orientation.
//! - a button report has length 14: report ID 0x03, time stamp, the buttons as bits in byte 5,
//!   then a 16-bit signal per button.
//! - a report is used up once read whole; INT is low while one waits.
//! - power save: 0x01 0x08 (enter) or 0x00 0x08 (leave) to the 16-bit register 0x0500.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;
pub use touchpoints::{Point, Touches};

pub const ADDR: u8 = 0x24;
/// Records in the longest report esp-bsp reads.
pub const MAX_POINTS: usize = 10;
const HEADER: usize = 7;
const RECORD: usize = 10;
const BUTTON_REPORT: usize = 14;
/// The largest report: the header and ten records.
const MAX_REPORT: usize = HEADER + RECORD * MAX_POINTS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    I2c(E),
    /// A length no report has: the bus or the chip is out of step.
    BadLength(u16),
}

/// esp-bsp's reset: low for 10 ms, then 10 ms until it answers.
pub async fn reset<P: OutputPin>(rst: &mut P, delay: &mut impl DelayNs) -> Result<(), P::Error> {
    rst.set_low()?;
    delay.delay_ms(10).await;
    rst.set_high()?;
    delay.delay_ms(10).await;
    Ok(())
}

/// The controller on its I2C bus.
pub struct Tt21100<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Tt21100<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    async fn length(&mut self) -> Result<usize, Error<I::Error>> {
        let mut l = [0u8; 2];
        self.i2c.read(self.addr, &mut l).await.map_err(Error::I2c)?;
        let len = u16::from_le_bytes(l);
        match len as usize {
            0 | 2 | BUTTON_REPORT => Ok(len as usize),
            n if (HEADER..=MAX_REPORT).contains(&n) && (n - HEADER) % RECORD == 0 => Ok(n),
            _ => Err(Error::BadLength(len)),
        }
    }

    /// The chip answers and its length reads sane; a report waiting since reset is dropped
    /// (esp-bsp reads once after reset).
    pub async fn probe(&mut self) -> Result<(), Error<I::Error>> {
        self.read::<0>().await.map(drop)
    }

    /// Enter (true) or leave power save.
    pub async fn power_save(&mut self, on: bool) -> Result<(), Error<I::Error>> {
        self.i2c
            .write(self.addr, &[0x05, 0x00, on as u8, 0x08])
            .await
            .map_err(Error::I2c)
    }

    /// The next report, up to `N` fingers in contact (chip coordinates) or the buttons held;
    /// `None` while the chip has nothing new. Two reads, as esp-bsp: the length, then the
    /// whole report.
    pub async fn read<const N: usize>(&mut self) -> Result<Option<Touches<N>>, Error<I::Error>> {
        let len = self.length().await?;
        if len <= 2 {
            return Ok(None);
        }
        let mut b = [0u8; MAX_REPORT];
        self.i2c
            .read(self.addr, &mut b[..len])
            .await
            .map_err(Error::I2c)?;
        let mut t = Touches::RELEASED;
        if len == BUTTON_REPORT {
            t.keys = b[5];
            return Ok(Some(t));
        }
        let n = ((b[5] & 0x1F) as usize).min((len - HEADER) / RECORD);
        for r in b[HEADER..HEADER + n * RECORD].chunks_exact(RECORD) {
            if r[0] & 0x07 == 0 && r[1] & 0x80 != 0 {
                t.push(Point {
                    id: r[1] & 0x1F,
                    x: u16::from_le_bytes([r[2], r[3]]),
                    y: u16::from_le_bytes([r[4], r[5]]),
                });
            }
        }
        Ok(Some(t))
    }
}

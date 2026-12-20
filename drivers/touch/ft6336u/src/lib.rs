//! FT6336U and the FocalTech parts with its report registers: FT6206/FT6236, FT5x06/FT5336
//! (five points), FT3168, FT6146 (esp-bsp's `esp_lcd_touch_ft5x06` drives them all alike).
//!
//! 0x02 holds the number of touches (low nibble), then a 6-byte record per point from 0x03:
//! X and Y are 12 bits each, the high nibble in the low half of the first / third byte, whose
//! upper bits carry the event (0 down, 1 up, 2 contact, 3 none) / the touch id, the low byte
//! next. One burst read gives a consistent report. The parts tell themselves apart by the chip
//! ID at 0xA3. The controller holds INT low while a finger is down.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;
pub use touchpoints::{Point, Touches};

/// Point records in the longest report (FT5x06; the FT6x36 parts have two).
pub const MAX_POINTS: usize = 5;

/// Register addresses.
pub mod reg {
    /// TD_STATUS: number of touches; the first of the five report registers.
    pub const TD_STATUS: u8 = 0x02;
    /// CIPHER: 0x64 FT6336U, 0x06 FT6206, 0x36 FT6236, 0x14 FT5336, 0x33 FT3267.
    pub const CHIP_ID: u8 = 0xA3;
}

/// The number of touches and the first point (in the chip's coordinates), from [`Ft6336u::read`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstPoint {
    pub count: u8,
    pub x: u16,
    pub y: u16,
}

/// The controller on its I2C bus.
pub struct Ft6336u<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Ft6336u<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// One burst read of the count and the first point (0x02..0x06).
    pub async fn read(&mut self) -> Result<FirstPoint, I::Error> {
        let mut b = [0u8; 5];
        self.i2c
            .write_read(self.addr, &[reg::TD_STATUS], &mut b)
            .await?;
        Ok(FirstPoint {
            count: b[0] & 0x0f,
            x: ((b[1] as u16 & 0x0f) << 8) | b[2] as u16,
            y: ((b[3] as u16 & 0x0f) << 8) | b[4] as u16,
        })
    }

    /// The chip ID (CIPHER, 0xA3).
    pub async fn chip_id(&mut self) -> Result<u8, I::Error> {
        let mut b = [0u8; 1];
        self.i2c
            .write_read(self.addr, &[reg::CHIP_ID], &mut b)
            .await?;
        Ok(b[0])
    }

    /// One burst read of the count and up to `N` point records (at most [`MAX_POINTS`]), in
    /// the chip's coordinates. Records that say "up" or "none" are left out; a count above five
    /// (0x0F right after reset) reads as none.
    pub async fn touches<const N: usize>(&mut self) -> Result<Touches<N>, I::Error> {
        let slots = N.clamp(1, MAX_POINTS);
        let mut b = [0u8; 1 + 6 * MAX_POINTS];
        self.i2c
            .write_read(self.addr, &[reg::TD_STATUS], &mut b[..1 + 6 * slots])
            .await?;
        let mut count = (b[0] & 0x0F) as usize;
        if count > MAX_POINTS {
            count = 0;
        }
        let mut t = Touches::RELEASED;
        for r in b[1..1 + 6 * count.min(slots)].chunks_exact(6) {
            if r[0] >> 6 == 0 || r[0] >> 6 == 2 {
                t.push(Point {
                    id: r[2] >> 4,
                    x: ((r[0] as u16 & 0x0F) << 8) | r[1] as u16,
                    y: ((r[2] as u16 & 0x0F) << 8) | r[3] as u16,
                });
            }
        }
        Ok(t)
    }
}

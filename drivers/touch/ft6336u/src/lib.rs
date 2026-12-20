//! FT6336U: a capacitive touch controller on I2C, up to two points.
//!
//! Registers 0x02..=0x06 hold the number of touches (low nibble of 0x02) and the first point:
//! X and Y are 12 bits each, the high nibble in the low half of 0x03 / 0x05 (whose upper bits
//! carry the event flag and the touch id), the low byte in 0x04 / 0x06. One burst read gives a
//! consistent report. The controller holds INT low while a finger is down.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    /// TD_STATUS: number of touches; the first of the five report registers.
    pub const TD_STATUS: u8 = 0x02;
}

/// One report: the number of touches and the first point (in the panel's coordinates).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Touches {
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

    /// One burst read of the report registers.
    pub async fn read(&mut self) -> Result<Touches, I::Error> {
        let mut b = [0u8; 5];
        self.i2c
            .write_read(self.addr, &[reg::TD_STATUS], &mut b)
            .await?;
        Ok(Touches {
            count: b[0] & 0x0f,
            x: ((b[1] as u16 & 0x0f) << 8) | b[2] as u16,
            y: ((b[3] as u16 & 0x0f) << 8) | b[4] as u16,
        })
    }
}

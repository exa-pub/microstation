//! Hynitron CST3530: a five-finger touch controller on I2C, driven by 32-bit command words
//! written big-endian, each selecting what the next read returns.
//!
//! From the reference drivers (Waveshare-ESP32-components f496865
//! `display/touch/esp_lcd_touch_cst3530`, SensorLib `TouchDrvCST3530.cpp`, LovyanGFX
//! `Touch_CST3530`):
//! - 0xD0070000 selects the report: a 16-bit little-endian checksum (0x55 plus the bytes of the
//!   records), 0xFF, the key count << 4 | the finger count, then a 5-byte record per finger
//!   from byte 4: X low, Y low, pressure, Y high << 4 | X high, event << 4 | ID. A record with
//!   event 0 is a lifted finger;
//! - 0xD00002AB clears the report (every driver writes it after each read), 0xD00022AB sleeps;
//! - the start-up: 0xD0000400 twice, 0xD0000000, 0xD0000C00, 0xD0000100 (LovyanGFX).
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;
pub use touchpoints::{Point, Touches};

pub const ADDR: u8 = 0x1A;
pub const MAX_POINTS: usize = 5;

/// The command words.
pub mod cmd {
    pub const READ: u32 = 0xD007_0000;
    pub const CLEAR: u32 = 0xD000_02AB;
    pub const SLEEP: u32 = 0xD000_22AB;
    pub const START: [u32; 5] = [0xD000_0400, 0xD000_0400, 0xD000_0000, 0xD000_0C00, 0xD000_0100];
}

/// Bytes a report read takes: the header and five records.
pub const REPORT_LEN: usize = 4 + 5 * MAX_POINTS;

/// The controller on its I2C bus.
pub struct Cst3530<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Cst3530<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    pub async fn command(&mut self, word: u32) -> Result<(), I::Error> {
        self.i2c.write(self.addr, &word.to_be_bytes()).await
    }

    /// The start-up words (after a reset).
    pub async fn start(&mut self) -> Result<(), I::Error> {
        for w in cmd::START {
            self.command(w).await?;
        }
        Ok(())
    }

    pub async fn sleep(&mut self) -> Result<(), I::Error> {
        self.command(cmd::SLEEP).await
    }

    /// Read the report and clear it. `None`: no report (nothing new, or a bad checksum).
    pub async fn read(&mut self) -> Result<Option<Touches<MAX_POINTS>>, I::Error> {
        let mut b = [0u8; REPORT_LEN];
        self.i2c
            .write_read(self.addr, &cmd::READ.to_be_bytes(), &mut b)
            .await?;
        self.command(cmd::CLEAR).await?;
        Ok(decode(&b))
    }
}

/// A report; see [`Cst3530::read`].
pub fn decode(b: &[u8; REPORT_LEN]) -> Option<Touches<MAX_POINTS>> {
    if b[2] != 0xFF {
        return None;
    }
    let n = (b[3] & 0x0F) as usize;
    let keys = (b[3] >> 4) as usize;
    if n > MAX_POINTS || n + keys > MAX_POINTS {
        return None;
    }
    let recs = &b[4..4 + 5 * (n + keys)];
    let sum = recs
        .iter()
        .fold(0x55u16, |a, &x| a.wrapping_add(x as u16));
    if sum != u16::from_le_bytes([b[0], b[1]]) {
        return None;
    }
    let mut touches = Touches::RELEASED;
    for r in recs.chunks_exact(5).take(n) {
        if r[4] >> 4 != 0 {
            touches.push(Point {
                id: r[4] & 0x0F,
                x: r[0] as u16 | ((r[3] & 0x0F) as u16) << 8,
                y: r[1] as u16 | ((r[3] >> 4) as u16) << 8,
            });
        }
    }
    Some(touches)
}

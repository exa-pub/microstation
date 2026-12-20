//! The touch side of the ST77922 display controller, on I2C 0x55: up to five points.
//!
//! From the only driver found, xiaozhi `lcdwiki-es3c35p` (L21-70, L295-320): 16-bit register
//! addresses, high byte first; 0x0009 the most points it reports, 0x0010 an information byte
//! whose bit 3 says a finger is down, 0x0014 the point records, seven bytes each: bit 7 of
//! byte 0 "valid", X in the low six bits of byte 0 and byte 1, Y likewise in bytes 2 and 3.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;
pub use touchpoints::{Point, Touches};

pub const ADDR: u8 = 0x55;
pub const MAX_POINTS: usize = 5;
/// RST held low, then the time until the chip answers (xiaozhi).
pub const RESET_LOW_MS: u32 = 10;
pub const RESET_READY_MS: u32 = 100;
const RECORD: usize = 7;

/// Register addresses.
pub mod reg {
    pub const MAX_TOUCHES: u16 = 0x0009;
    pub const INFO: u16 = 0x0010;
    pub const POINTS: u16 = 0x0014;
}

/// Pulse RST (low = reset) and wait until the chip answers.
pub async fn reset<P: OutputPin>(rst: &mut P, delay: &mut impl DelayNs) -> Result<(), P::Error> {
    rst.set_low()?;
    delay.delay_ms(RESET_LOW_MS).await;
    rst.set_high()?;
    delay.delay_ms(RESET_READY_MS).await;
    Ok(())
}

/// The touch side on its I2C bus.
pub struct St77922<I> {
    i2c: I,
    addr: u8,
    /// Records read per report (0x0009, at most five).
    points: usize,
}

impl<I: I2c> St77922<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self {
            i2c,
            addr,
            points: 1,
        }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    pub async fn read_regs(&mut self, reg: u16, buf: &mut [u8]) -> Result<(), I::Error> {
        self.i2c
            .write_read(self.addr, &reg.to_be_bytes(), buf)
            .await
    }

    /// How many points the chip reports (1 to 5; anything else keeps one). Call it after
    /// [`reset`]; returns the count read.
    pub async fn probe(&mut self) -> Result<u8, I::Error> {
        let mut n = [0u8];
        self.read_regs(reg::MAX_TOUCHES, &mut n).await?;
        if (1..=MAX_POINTS as u8).contains(&n[0]) {
            self.points = n[0] as usize;
        }
        Ok(n[0])
    }

    /// The information byte, then, with a finger down, the records.
    pub async fn read(&mut self) -> Result<Touches<MAX_POINTS>, I::Error> {
        let mut t = Touches::RELEASED;
        let mut info = [0u8];
        self.read_regs(reg::INFO, &mut info).await?;
        if info[0] & 0x08 == 0 {
            return Ok(t);
        }
        let mut b = [0u8; RECORD * MAX_POINTS];
        let n = self.points * RECORD;
        self.read_regs(reg::POINTS, &mut b[..n]).await?;
        for (i, r) in b[..n].as_chunks::<RECORD>().0.iter().enumerate() {
            if r[0] & 0x80 != 0 {
                t.push(Point {
                    id: i as u8,
                    x: ((r[0] as u16 & 0x3F) << 8) | r[1] as u16,
                    y: ((r[2] as u16 & 0x3F) << 8) | r[3] as u16,
                });
            }
        }
        Ok(t)
    }
}

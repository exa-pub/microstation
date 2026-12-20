//! The touch side of the AXS15231B display controller, on I2C 0x3B: one point.
//!
//! From the reference drivers (esp-iot-solution `esp_lcd_axs15231b.c` L476-503, xiaozhi
//! `waveshare/esp32-s3-touch-lcd-3.49` L189-207): the host writes the 11-byte read command
//! `B5 AB A5 5A 00 00 <length, big-endian> 00 00 00` and reads the report: gesture, point
//! count, event << 6 | X high nibble, X low, Y high nibble, Y low.
//!
//! **Quirk.** xiaozhi takes a count of 1 to 4 as pressed (it sees counts above the one point
//! the report holds); anything else, 0 and 0xFF included, is released.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;
pub use touchpoints::{Point, Touches};

pub const ADDR: u8 = 0x3B;
pub const MAX_POINTS: usize = 1;
/// RST held low and the time until the chip answers (esp-iot-solution: 200 ms each).
pub const RESET_LOW_MS: u32 = 200;
pub const RESET_READY_MS: u32 = 200;
/// The report: two header bytes and one point of six.
const REPORT_LEN: usize = 8;
/// The read command, asking for [`REPORT_LEN`] bytes.
pub const READ: [u8; 11] = [0xB5, 0xAB, 0xA5, 0x5A, 0, 0, 0, REPORT_LEN as u8, 0, 0, 0];

/// Pulse RST (low = reset) and wait until the chip answers.
pub async fn reset<P: OutputPin>(rst: &mut P, delay: &mut impl DelayNs) -> Result<(), P::Error> {
    rst.set_low()?;
    delay.delay_ms(RESET_LOW_MS).await;
    rst.set_high()?;
    delay.delay_ms(RESET_READY_MS).await;
    Ok(())
}

/// The touch side on its I2C bus.
pub struct Axs15231b<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Axs15231b<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// The read command, then the report.
    pub async fn read(&mut self) -> Result<Touches<MAX_POINTS>, I::Error> {
        let mut b = [0u8; REPORT_LEN];
        self.i2c.write_read(self.addr, &READ, &mut b).await?;
        Ok(decode(&b))
    }
}

pub fn decode(b: &[u8; REPORT_LEN]) -> Touches<MAX_POINTS> {
    let mut t = Touches::RELEASED;
    if (1..=4).contains(&b[1]) {
        t.push(Point {
            id: 0,
            x: ((b[2] as u16 & 0x0F) << 8) | b[3] as u16,
            y: ((b[4] as u16 & 0x0F) << 8) | b[5] as u16,
        });
    }
    t
}

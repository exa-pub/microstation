//! BM8563: a battery-backed real-time clock on I2C (register-compatible with the PCF8563).
//!
//! The seven time registers 0x02..=0x08 hold seconds, minutes, hours, day, weekday, month and
//! year in BCD; one burst read or write keeps them consistent. Bit 7 of the seconds (VL) is set
//! when the oscillator stopped (the clock lost power or was never set) and is cleared by
//! writing the seconds. Bit 7 of the month (century) is ignored: years are 2000..=2099.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    /// Seconds (bit 7: VL); the first of the seven time registers.
    pub const SECONDS: u8 = 0x02;
}

const VL: u8 = 0x80;

/// A date and time as the chip holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    /// 0 = Sunday.
    pub weekday: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

const fn from_bcd(v: u8) -> u8 {
    (v >> 4) * 10 + (v & 0x0f)
}

const fn to_bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

/// The clock on its I2C bus.
pub struct Bm8563<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Bm8563<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// The time registers in one burst; `None` when VL is set. The fields are not range
    /// checked: registers holding garbage give garbage.
    pub async fn read(&mut self) -> Result<Option<DateTime>, I::Error> {
        let mut b = [0u8; 7];
        self.i2c
            .write_read(self.addr, &[reg::SECONDS], &mut b)
            .await?;
        if b[0] & VL != 0 {
            return Ok(None);
        }
        Ok(Some(DateTime {
            second: from_bcd(b[0] & 0x7f),
            minute: from_bcd(b[1] & 0x7f),
            hour: from_bcd(b[2] & 0x3f),
            day: from_bcd(b[3] & 0x3f),
            weekday: b[4] & 0x07,
            month: from_bcd(b[5] & 0x1f),
            year: 2000 + from_bcd(b[6]) as u16,
        }))
    }

    /// The time registers in one write (clears VL). The year is clamped to 2000..=2099; the
    /// weekday is written as given.
    pub async fn write(&mut self, t: &DateTime) -> Result<(), I::Error> {
        let year = (t.year.clamp(2000, 2099) - 2000) as u8;
        let frame = [
            reg::SECONDS,
            to_bcd(t.second),
            to_bcd(t.minute),
            to_bcd(t.hour),
            to_bcd(t.day),
            t.weekday,
            to_bcd(t.month),
            to_bcd(year),
        ];
        self.i2c.write(self.addr, &frame).await
    }
}

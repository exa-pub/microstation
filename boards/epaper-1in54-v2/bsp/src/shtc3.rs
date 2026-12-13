//! SHTC3 temperature and humidity sensor (U1, I2C address 0x70).
//!
//! Written from the Sensirion SHTC3 data sheet; command words and the conversion agree with
//! the vendor's `port_shtc3.h`:14–19 and `port_shtc3.cpp`:39–60, 100–106.
//!
//! The sensor sleeps between measurements (≈ 0.3 µA). One measurement is: wake-up (0x3517),
//! measure in normal mode with temperature first and no clock stretching (0x7866), wait, read
//! six bytes (T MSB, T LSB, CRC, RH MSB, RH LSB, CRC), sleep (0xB098).
//!
//! **Self-heating.** The sensor sits on the main board next to the ESP32-S3; the vendor
//! subtracts a flat 4 °C from every reading (`SHTC3_PETP_NUM`, `port_shtc3.cpp`:13, 101).
//! [`BOARD_OFFSET_CENTI_C`] carries that number; whether it fits a firmware with a different
//! duty cycle (WiFi always on) has to be measured.

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

/// Command words (sent MSB first).
pub mod cmd {
    /// Wake up from sleep.
    pub const WAKEUP: u16 = 0x3517;
    /// Enter sleep.
    pub const SLEEP: u16 = 0xB098;
    /// Soft reset.
    pub const SOFT_RESET: u16 = 0x805D;
    /// Read the ID register.
    pub const READ_ID: u16 = 0xEFC8;
    /// Measure, normal power mode, temperature first, clock stretching disabled.
    pub const MEASURE: u16 = 0x7866;
}

/// The vendor's self-heating correction: −4.00 °C.
pub const BOARD_OFFSET_CENTI_C: i32 = -400;

/// Maximum wake-up time (data sheet: 240 µs), rounded up.
pub const WAKE_MS: u32 = 1;
/// Maximum measurement time in normal mode (data sheet: 12.1 ms), with margin. The vendor
/// waits 20 ms.
pub const MEASURE_MS: u32 = 15;

/// CRC-8 of the sensor: polynomial 0x31, initial value 0xFF, no reflection, no final XOR.
pub const fn crc8(data: &[u8]) -> u8 {
    let mut crc = 0xFFu8;
    let mut i = 0;
    while i < data.len() {
        crc ^= data[i];
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x31
            } else {
                crc << 1
            };
            bit += 1;
        }
        i += 1;
    }
    crc
}

/// Temperature in hundredths of a degree Celsius from the raw word: −45 + 175 · raw / 65536.
pub const fn temperature_centi_c(raw: u16) -> i32 {
    (17_500 * raw as i32) / 65_536 - 4_500
}

/// Relative humidity in hundredths of a percent from the raw word: 100 · raw / 65536.
pub const fn humidity_centi_percent(raw: u16) -> u32 {
    (10_000 * raw as u32) / 65_536
}

/// One measurement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measurement {
    /// Temperature in 0.01 °C, including the configured offset.
    pub temperature_centi_c: i32,
    /// Relative humidity in 0.01 %.
    pub humidity_centi_percent: u32,
}

/// Sensor failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    /// The I2C bus failed.
    I2c(E),
    /// A checksum did not match.
    Crc,
    /// The ID register does not look like an SHTC3 (bits 11 and 5..0 must read 0x0807).
    WrongChip(u16),
}

impl<E: core::fmt::Debug> core::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::I2c(e) => write!(f, "SHTC3 I2C error: {e:?}"),
            Error::Crc => f.write_str("SHTC3 checksum error"),
            Error::WrongChip(id) => write!(f, "not an SHTC3: id {id:04x}"),
        }
    }
}

impl<E: core::fmt::Debug> core::error::Error for Error<E> {}

/// Decode the six bytes of a measurement (temperature first), applying `offset_centi_c`.
pub fn decode<E>(bytes: &[u8; 6], offset_centi_c: i32) -> Result<Measurement, Error<E>> {
    if crc8(&bytes[0..2]) != bytes[2] || crc8(&bytes[3..5]) != bytes[5] {
        return Err(Error::Crc);
    }
    let t = u16::from_be_bytes([bytes[0], bytes[1]]);
    let h = u16::from_be_bytes([bytes[3], bytes[4]]);
    Ok(Measurement {
        temperature_centi_c: temperature_centi_c(t) + offset_centi_c,
        humidity_centi_percent: humidity_centi_percent(h),
    })
}

/// The sensor on its I2C bus.
pub struct Shtc3<I2C> {
    i2c: I2C,
    addr: u8,
    offset_centi_c: i32,
}

impl<I2C: I2c> Shtc3<I2C> {
    /// Take the bus. `addr` is [`crate::pins::I2C_ADDR_SHTC3`]; `offset_centi_c` is added to
    /// every temperature ([`BOARD_OFFSET_CENTI_C`] for the vendor's correction, 0 for the raw
    /// value).
    pub fn new(i2c: I2C, addr: u8, offset_centi_c: i32) -> Self {
        Self {
            i2c,
            addr,
            offset_centi_c,
        }
    }

    /// Give the bus back.
    pub fn release(self) -> I2C {
        self.i2c
    }

    async fn command(&mut self, c: u16) -> Result<(), Error<I2C::Error>> {
        self.i2c
            .write(self.addr, &c.to_be_bytes())
            .await
            .map_err(Error::I2c)
    }

    /// Wake the sensor, check its ID, put it back to sleep. Returns the raw ID word.
    pub async fn probe<D: DelayNs>(&mut self, delay: &mut D) -> Result<u16, Error<I2C::Error>> {
        self.command(cmd::WAKEUP).await?;
        delay.delay_ms(WAKE_MS).await;
        let mut b = [0u8; 3];
        let r = self
            .i2c
            .write_read(self.addr, &cmd::READ_ID.to_be_bytes(), &mut b)
            .await
            .map_err(Error::I2c);
        // back to sleep whatever happened
        let s = self.command(cmd::SLEEP).await;
        r?;
        s?;
        if crc8(&b[0..2]) != b[2] {
            return Err(Error::Crc);
        }
        let id = u16::from_be_bytes([b[0], b[1]]);
        if id & 0x083F != 0x0807 {
            return Err(Error::WrongChip(id));
        }
        Ok(id)
    }

    /// One measurement: wake, measure, read, sleep (≈ 17 ms).
    pub async fn measure<D: DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<Measurement, Error<I2C::Error>> {
        self.command(cmd::WAKEUP).await?;
        delay.delay_ms(WAKE_MS).await;
        let r = self.measure_awake(delay).await;
        let s = self.command(cmd::SLEEP).await;
        let m = r?;
        s?;
        Ok(m)
    }

    async fn measure_awake<D: DelayNs>(
        &mut self,
        delay: &mut D,
    ) -> Result<Measurement, Error<I2C::Error>> {
        self.command(cmd::MEASURE).await?;
        delay.delay_ms(MEASURE_MS).await;
        let mut b = [0u8; 6];
        self.i2c.read(self.addr, &mut b).await.map_err(Error::I2c)?;
        decode(&b, self.offset_centi_c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_matches_the_data_sheet_example() {
        // Sensirion: CRC of 0xBEEF is 0x92
        assert_eq!(crc8(&[0xBE, 0xEF]), 0x92);
        assert_eq!(crc8(&[0x00, 0x00]), 0x81);
    }

    #[test]
    fn conversions() {
        assert_eq!(temperature_centi_c(0), -4_500);
        assert_eq!(temperature_centi_c(0xFFFF), 12_999);
        // 25 °C is raw 26214.4
        assert_eq!(temperature_centi_c(26_214), 2_499);
        assert_eq!(humidity_centi_percent(0), 0);
        assert_eq!(humidity_centi_percent(0x8000), 5_000);
        assert_eq!(humidity_centi_percent(0xFFFF), 9_999);
    }

    #[test]
    fn decode_checks_both_checksums() {
        let t = 26_214u16.to_be_bytes();
        let h = 0x8000u16.to_be_bytes();
        let good = [t[0], t[1], crc8(&t), h[0], h[1], crc8(&h)];
        let m = decode::<()>(&good, BOARD_OFFSET_CENTI_C).unwrap();
        assert_eq!(m.temperature_centi_c, 2_099);
        assert_eq!(m.humidity_centi_percent, 5_000);
        let mut bad = good;
        bad[2] ^= 1;
        assert_eq!(decode::<()>(&bad, 0), Err(Error::Crc));
        let mut bad = good;
        bad[4] ^= 1;
        assert_eq!(decode::<()>(&bad, 0), Err(Error::Crc));
    }
}

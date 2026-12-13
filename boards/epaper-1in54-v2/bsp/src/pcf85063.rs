//! PCF85063A real-time clock (U8, I2C address 0x51, interrupt on GPIO5).
//!
//! Written from the NXP data sheet (PCF85063A, "Tiny Real-Time Clock/calendar with alarm
//! function and I2C-bus"; the board's copy is linked from its resources page). Only the calendar
//! is driven here; alarm and timer are left at their reset state.
//!
//! Register map used:
//!
//! | Address | Name | Bits used |
//! | --- | --- | --- |
//! | 0x00 | Control_1 | bit 5 `STOP`, bit 1 `12_24` (0 = 24 h), bit 0 `CAP_SEL` (left alone) |
//! | 0x04 | Seconds | bit 7 `OS` (oscillator stopped → time invalid), BCD 0–59 |
//! | 0x05 | Minutes | BCD 0–59 |
//! | 0x06 | Hours | BCD 0–23 in 24 h mode |
//! | 0x07 | Days | BCD 1–31 |
//! | 0x08 | Weekdays | 0–6, 0 = Sunday |
//! | 0x09 | Months | BCD 1–12 |
//! | 0x0A | Years | BCD 0–99 (2000–2099 here) |
//!
//! The chip is supplied from 3V3 or straight from the battery through two diodes (D1, D2 in the
//! schematic's RTC block): it keeps time while the board is "off" as long as a charged battery
//! is connected. There is no separate backup cell — unplug the battery and USB and the time is
//! gone, which the `OS` flag reports.

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    /// Control_1.
    pub const CONTROL_1: u8 = 0x00;
    /// Control_2 (alarm and timer flags, CLKOUT frequency).
    pub const CONTROL_2: u8 = 0x01;
    /// Seconds; the first of the seven time registers.
    pub const SECONDS: u8 = 0x04;
}

const STOP: u8 = 0x20;
const MODE_12H: u8 = 0x02;
const OS_FLAG: u8 = 0x80;

/// A calendar date and time (UTC by convention of the station).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTime {
    /// 2000..=2099.
    pub year: u16,
    /// 1..=12.
    pub month: u8,
    /// 1..=31.
    pub day: u8,
    /// 0..=23.
    pub hour: u8,
    /// 0..=59.
    pub minute: u8,
    /// 0..=59.
    pub second: u8,
}

const fn is_leap(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

const fn days_in_month(year: u16, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(year) {
                29
            } else {
                28
            }
        }
    }
}

/// Days since 1970-01-01 of a civil date (proleptic Gregorian).
const fn days_from_civil(year: u16, month: u8, day: u8) -> i64 {
    let y = year as i64 - (month <= 2) as i64;
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = (month as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The seconds of the chip's range: 2000-01-01 00:00:00 UTC.
pub const UNIX_2000: u64 = 946_684_800;
/// One past the chip's range: 2100-01-01 00:00:00 UTC.
pub const UNIX_2100: u64 = 4_102_444_800;

impl DateTime {
    /// Whether every field is in range (including the day for its month).
    pub const fn is_valid(&self) -> bool {
        self.year >= 2000
            && self.year <= 2099
            && self.month >= 1
            && self.month <= 12
            && self.day >= 1
            && self.day <= days_in_month(self.year, self.month)
            && self.hour <= 23
            && self.minute <= 59
            && self.second <= 59
    }

    /// Unix time in seconds. `None` if a field is out of range.
    pub const fn to_unix(&self) -> Option<u64> {
        if !self.is_valid() {
            return None;
        }
        let days = days_from_civil(self.year, self.month, self.day) as u64;
        Some(
            days * 86_400 + self.hour as u64 * 3_600 + self.minute as u64 * 60 + self.second as u64,
        )
    }

    /// From Unix time. `None` outside 2000-01-01..2100-01-01, which the chip cannot hold.
    pub const fn from_unix(unix: u64) -> Option<DateTime> {
        if unix < UNIX_2000 || unix >= UNIX_2100 {
            return None;
        }
        let days = (unix / 86_400) as i64;
        let secs = unix % 86_400;
        // civil from days (H. Hinnant's algorithm)
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
        let year = (yoe + era * 400 + (month <= 2) as i64) as u16;
        Some(DateTime {
            year,
            month,
            day,
            hour: (secs / 3_600) as u8,
            minute: (secs % 3_600 / 60) as u8,
            second: (secs % 60) as u8,
        })
    }

    /// Day of the week, 0 = Sunday (the chip's weekday register).
    pub const fn weekday(&self) -> u8 {
        // 1970-01-01 was a Thursday (4)
        (days_from_civil(self.year, self.month, self.day) + 4).rem_euclid(7) as u8
    }
}

const fn bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

const fn from_bcd(v: u8) -> Option<u8> {
    if v & 0x0F > 9 || v >> 4 > 9 {
        None
    } else {
        Some((v >> 4) * 10 + (v & 0x0F))
    }
}

/// The seven time registers (0x04..=0x0A) for a date, `OS` flag clear.
pub const fn encode(dt: &DateTime) -> [u8; 7] {
    [
        bcd(dt.second),
        bcd(dt.minute),
        bcd(dt.hour),
        bcd(dt.day),
        dt.weekday(),
        bcd(dt.month),
        bcd((dt.year % 100) as u8),
    ]
}

/// Decode the seven time registers. Returns the date and whether the oscillator-stop flag is
/// set (the clock lost power or was never set: the date is not to be trusted). `None` when the
/// registers do not hold a valid 24 h BCD date.
pub fn decode(regs: &[u8; 7]) -> Option<(DateTime, bool)> {
    let dt = DateTime {
        second: from_bcd(regs[0] & 0x7F)?,
        minute: from_bcd(regs[1] & 0x7F)?,
        hour: from_bcd(regs[2] & 0x3F)?,
        day: from_bcd(regs[3] & 0x3F)?,
        month: from_bcd(regs[5] & 0x1F)?,
        year: 2000 + from_bcd(regs[6])? as u16,
    };
    dt.is_valid().then_some((dt, regs[0] & OS_FLAG != 0))
}

/// RTC failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    /// The I2C bus failed.
    I2c(E),
    /// The date to set is outside 2000..2100 or not a date.
    InvalidDate,
}

impl<E: core::fmt::Debug> core::fmt::Display for Error<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::I2c(e) => write!(f, "RTC I2C error: {e:?}"),
            Error::InvalidDate => f.write_str("date outside the RTC's range"),
        }
    }
}

impl<E: core::fmt::Debug> core::error::Error for Error<E> {}

/// The clock on its I2C bus.
pub struct Pcf85063<I2C> {
    i2c: I2C,
    addr: u8,
}

impl<I2C: I2c> Pcf85063<I2C> {
    /// Take the bus. `addr` is [`crate::pins::I2C_ADDR_PCF85063`].
    pub fn new(i2c: I2C, addr: u8) -> Self {
        Self { i2c, addr }
    }

    /// Give the bus back.
    pub fn release(self) -> I2C {
        self.i2c
    }

    async fn read_reg(&mut self, reg: u8) -> Result<u8, Error<I2C::Error>> {
        let mut v = [0u8];
        self.i2c
            .write_read(self.addr, &[reg], &mut v)
            .await
            .map_err(Error::I2c)?;
        Ok(v[0])
    }

    /// Read date and time. `Ok(None)` when the clock has no valid time: the oscillator-stop
    /// flag is set (power was lost) or the registers hold garbage.
    pub async fn read(&mut self) -> Result<Option<DateTime>, Error<I2C::Error>> {
        let mut regs = [0u8; 7];
        // one transaction: the chip freezes the counters while it is being read
        self.i2c
            .write_read(self.addr, &[reg::SECONDS], &mut regs)
            .await
            .map_err(Error::I2c)?;
        Ok(match decode(&regs) {
            Some((dt, false)) => Some(dt),
            _ => None,
        })
    }

    /// Read the time as Unix seconds (UTC). `Ok(None)` when the clock has no valid time.
    pub async fn read_unix(&mut self) -> Result<Option<u64>, Error<I2C::Error>> {
        Ok(self.read().await?.and_then(|dt| dt.to_unix()))
    }

    /// Set date and time: stop the clock (which also clears the prescaler, so the next second
    /// starts when the clock is released), write the seven time registers with the
    /// oscillator-stop flag cleared, select 24 h mode, release the clock. The other bits of
    /// Control_1 (crystal load capacitance, interrupt enable) are kept.
    pub async fn set(&mut self, dt: &DateTime) -> Result<(), Error<I2C::Error>> {
        if !dt.is_valid() {
            return Err(Error::InvalidDate);
        }
        let ctrl = self.read_reg(reg::CONTROL_1).await? & !(STOP | MODE_12H);
        self.i2c
            .write(self.addr, &[reg::CONTROL_1, ctrl | STOP])
            .await
            .map_err(Error::I2c)?;
        let t = encode(dt);
        let msg = [reg::SECONDS, t[0], t[1], t[2], t[3], t[4], t[5], t[6]];
        self.i2c.write(self.addr, &msg).await.map_err(Error::I2c)?;
        self.i2c
            .write(self.addr, &[reg::CONTROL_1, ctrl])
            .await
            .map_err(Error::I2c)
    }

    /// Set the time from Unix seconds (UTC).
    pub async fn set_unix(&mut self, unix: u64) -> Result<(), Error<I2C::Error>> {
        let dt = DateTime::from_unix(unix).ok_or(Error::InvalidDate)?;
        self.set(&dt).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_round_trips_over_the_whole_range() {
        // every 37 hours and a bit, plus the edges
        let mut t = UNIX_2000;
        while t < UNIX_2100 {
            let dt = DateTime::from_unix(t).unwrap();
            assert!(dt.is_valid(), "{dt:?}");
            assert_eq!(dt.to_unix(), Some(t));
            t += 133_337;
        }
        assert_eq!(DateTime::from_unix(UNIX_2000 - 1), None);
        assert_eq!(DateTime::from_unix(UNIX_2100), None);
        let last = DateTime::from_unix(UNIX_2100 - 1).unwrap();
        assert_eq!(
            (
                last.year,
                last.month,
                last.day,
                last.hour,
                last.minute,
                last.second
            ),
            (2099, 12, 31, 23, 59, 59)
        );
    }

    #[test]
    fn known_dates() {
        let dt = DateTime::from_unix(1_796_774_400).unwrap(); // 2026-12-09 00:00:00 UTC
        assert_eq!((dt.year, dt.month, dt.day), (2026, 12, 9));
        assert_eq!(dt.weekday(), 3); // a Wednesday
        let leap = DateTime {
            year: 2024,
            month: 2,
            day: 29,
            hour: 12,
            minute: 0,
            second: 0,
        };
        assert_eq!(leap.to_unix(), Some(1_709_208_000));
        assert_eq!(leap.weekday(), 4); // a Thursday
        let bad = DateTime { year: 2023, ..leap };
        assert_eq!(bad.to_unix(), None);
        assert!(!DateTime { year: 2100, ..leap }.is_valid());
    }

    #[test]
    fn register_codec() {
        let dt = DateTime {
            year: 2026,
            month: 12,
            day: 9,
            hour: 23,
            minute: 59,
            second: 58,
        };
        let regs = encode(&dt);
        assert_eq!(regs, [0x58, 0x59, 0x23, 0x09, 0x03, 0x12, 0x26]);
        assert_eq!(decode(&regs), Some((dt, false)));
        let mut stopped = regs;
        stopped[0] |= 0x80;
        assert_eq!(decode(&stopped), Some((dt, true)));
        // not BCD, not a date
        assert_eq!(decode(&[0x5A, 0, 0, 1, 0, 1, 0]), None);
        assert_eq!(decode(&[0, 0, 0, 0x31, 0, 0x02, 0x25]), None);
        // the power-on state of the chip: 2000-01-01 00:00:00 with OS set
        assert_eq!(
            decode(&[0x80, 0, 0, 1, 6, 1, 0]).map(|(d, os)| (d.to_unix(), os)),
            Some((Some(UNIX_2000), true))
        );
    }
}

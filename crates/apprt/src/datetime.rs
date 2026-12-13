//! Civil time from Unix seconds (proleptic Gregorian), for `local_time()`.

use crate::abi::DATETIME_SIZE;

/// Broken-down local time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTime {
    pub year: i16,
    /// 1..=12
    pub month: u8,
    /// 1..=31
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    /// 0 = Sunday .. 6 = Saturday
    pub weekday: u8,
    pub utc_offset_min: i16,
    pub tz_known: bool,
}

impl DateTime {
    /// Converts Unix seconds plus an offset to civil time.
    pub fn from_unix(unix_secs: i64, utc_offset_secs: Option<i32>) -> DateTime {
        let off = utc_offset_secs.unwrap_or(0) as i64;
        let t = unix_secs.saturating_add(off);
        let days = t.div_euclid(86_400);
        let secs = t.rem_euclid(86_400) as u32;
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z.rem_euclid(146_097);
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
        let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
        DateTime {
            year: year.clamp(i16::MIN as i64, i16::MAX as i64) as i16,
            month,
            day,
            hour: (secs / 3600) as u8,
            minute: (secs / 60 % 60) as u8,
            second: (secs % 60) as u8,
            weekday: (days + 4).rem_euclid(7) as u8,
            utc_offset_min: (off / 60) as i16,
            tz_known: utc_offset_secs.is_some(),
        }
    }

    /// The ABI layout written to guest memory.
    pub fn to_abi(self) -> [u8; DATETIME_SIZE] {
        let mut b = [0u8; DATETIME_SIZE];
        b[0..2].copy_from_slice(&self.year.to_le_bytes());
        b[2] = self.month;
        b[3] = self.day;
        b[4] = self.hour;
        b[5] = self.minute;
        b[6] = self.second;
        b[7] = self.weekday;
        b[8..10].copy_from_slice(&self.utc_offset_min.to_le_bytes());
        b[10..12].copy_from_slice(&(self.tz_known as u16).to_le_bytes());
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_dates() {
        let d = DateTime::from_unix(0, None);
        assert_eq!((d.year, d.month, d.day, d.weekday), (1970, 1, 1, 4));
        // 2026-12-09 12:34:56 UTC is a Wednesday.
        let d = DateTime::from_unix(1_796_819_696, Some(3 * 3600));
        assert_eq!((d.year, d.month, d.day), (2026, 12, 9));
        assert_eq!((d.hour, d.minute, d.second, d.weekday), (15, 34, 56, 3));
        assert_eq!(d.utc_offset_min, 180);
        let d = DateTime::from_unix(951_782_400, None); // 2000-02-29
        assert_eq!((d.year, d.month, d.day, d.weekday), (2000, 2, 29, 2));
        let d = DateTime::from_unix(-1, None);
        assert_eq!(
            (d.year, d.month, d.day, d.hour, d.second),
            (1969, 12, 31, 23, 59)
        );
    }
}

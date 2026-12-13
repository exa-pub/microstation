//! Clocks and sleeping.

use crate::raw;

/// Milliseconds since boot (monotonic).
pub fn now_ms() -> u64 {
    unsafe { raw::now_ms() as u64 }
}

/// Sleeps without burning CPU.
pub fn sleep_ms(ms: u32) {
    unsafe { raw::sleep_ms(ms.min(i32::MAX as u32) as i32) }
}

/// Unix time in seconds; 0 while the clock is not set.
pub fn unix_time() -> i64 {
    unsafe { raw::unix_time() }
}

/// Local calendar time.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct DateTime {
    pub year: i32,
    /// 1..=12
    pub month: u32,
    /// 1..=31
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    /// 0 = Sunday .. 6 = Saturday
    pub weekday: u32,
    /// Offset of local time from UTC in minutes.
    pub utc_offset_min: i32,
}

impl DateTime {
    /// `"Sun"`, `"Mon"`, ...
    pub fn weekday_name(&self) -> &'static str {
        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][self.weekday as usize % 7]
    }

    /// `"Jan"`, `"Feb"`, ...
    pub fn month_name(&self) -> &'static str {
        [
            "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
        ][(self.month as usize + 11) % 12]
    }
}

/// Local time; `None` while the clock is not set (no network time yet).
pub fn local() -> Option<DateTime> {
    let mut b = [0u8; 12];
    if unsafe { raw::local_time(b.as_mut_ptr()) } <= 0 {
        return None;
    }
    Some(DateTime {
        year: i16::from_le_bytes([b[0], b[1]]) as i32,
        month: b[2] as u32,
        day: b[3] as u32,
        hour: b[4] as u32,
        minute: b[5] as u32,
        second: b[6] as u32,
        weekday: b[7] as u32,
        utc_offset_min: i16::from_le_bytes([b[8], b[9]]) as i32,
    })
}

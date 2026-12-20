//! BM8563: the battery-backed RTC.
use bm8563::{Bm8563, DateTime};

use super::{BM8563, I2cBus};

/// The battery-backed RTC as a source and sink of Unix time.
#[derive(Clone, Copy)]
pub struct Rtc {
    pub(super) bus: &'static I2cBus,
}

impl Rtc {
    /// Unix time, if the clock has been set and has not lost power since.
    pub async fn read(&self) -> Option<u64> {
        let t = Bm8563::new(&mut *self.bus.lock().await, BM8563).read().await.ok()??;
        let (s, mi, h, d, mo, y) = (t.second, t.minute, t.hour, t.day, t.month, t.year as i64);
        if !(2024..2100).contains(&y)
            || !(1..=12).contains(&mo)
            || !(1..=31).contains(&d)
            || h > 23
            || mi > 59
            || s > 59
        {
            return None;
        }
        let days = station::time::days_from_civil(y, mo as u32, d as u32);
        Some(days as u64 * 86_400 + h as u64 * 3600 + mi as u64 * 60 + s as u64)
    }

    pub async fn write(&self, unix: u64) {
        let c = station::time::civil_from_unix(unix, 0);
        let t = DateTime {
            year: 2000 + (c.year - 2000).clamp(0, 99) as u16,
            month: c.month,
            day: c.day,
            weekday: (c.weekday + 1) % 7, // the chip counts from Sunday = 0
            hour: c.hour,
            minute: c.minute,
            second: c.second,
        };
        if let Err(e) = Bm8563::new(&mut *self.bus.lock().await, BM8563).write(&t).await {
            log::warn!("rtc: write: {e:?}");
        }
    }
}

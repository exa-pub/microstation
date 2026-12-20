//! The real-time clock as a source and sink of Unix time: a BM8563 or a PCF85063A (or none).
#[allow(unused_imports)]
use super::{I2cBus, desc};

/// The RTC as a source and sink of Unix time.
#[derive(Clone, Copy)]
pub struct Rtc {
    #[allow(dead_code)] // (a board without a clock)
    pub(super) bus: &'static I2cBus,
}

#[cfg(board_rtc = "bm8563")]
impl Rtc {
    /// Unix time, if the clock has been set and has not lost power since.
    pub async fn read(&self) -> Option<u64> {
        let t = bm8563::Bm8563::new(super::Locked(&mut *self.bus.lock().await), desc::ADDR_RTC)
            .read()
            .await
            .ok()??;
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
        let t = bm8563::DateTime {
            year: 2000 + (c.year - 2000).clamp(0, 99) as u16,
            month: c.month,
            day: c.day,
            weekday: (c.weekday + 1) % 7, // the chip counts from Sunday = 0
            hour: c.hour,
            minute: c.minute,
            second: c.second,
        };
        if let Err(e) =
            bm8563::Bm8563::new(super::Locked(&mut *self.bus.lock().await), desc::ADDR_RTC)
                .write(&t)
                .await
        {
            log::warn!("rtc: write: {e:?}");
        }
    }
}

#[cfg(board_rtc = "pcf85063a")]
impl Rtc {
    /// Unix time, if the clock has been set and its oscillator has not stopped since.
    pub async fn read(&self) -> Option<u64> {
        pcf85063a::Pcf85063::new(super::I2cDev(self.bus), desc::ADDR_RTC)
            .read_unix()
            .await
            .ok()
            .flatten()
    }

    pub async fn write(&self, unix: u64) {
        let mut rtc = pcf85063a::Pcf85063::new(super::I2cDev(self.bus), desc::ADDR_RTC);
        if let Err(e) = rtc.set_unix(unix).await {
            log::warn!("rtc: write: {e}");
        }
    }
}

#[cfg(not(any(board_rtc = "bm8563", board_rtc = "pcf85063a")))]
impl Rtc {
    /// No clock on the board: the time comes from the network.
    pub async fn read(&self) -> Option<u64> {
        None
    }

    pub async fn write(&self, _unix: u64) {}
}

//! BM8563: the battery-backed RTC.
use super::{BM8563, I2cBus};

/// The battery-backed RTC as a source and sink of Unix time.
#[derive(Clone, Copy)]
pub struct Rtc {
    pub(super) bus: &'static I2cBus,
}

fn bcd(v: u8) -> u8 {
    (v >> 4) * 10 + (v & 0x0f)
}
fn to_bcd(v: u8) -> u8 {
    ((v / 10) << 4) | (v % 10)
}

impl Rtc {
    /// Unix time, if the clock has been set and has not lost power since.
    pub async fn read(&self) -> Option<u64> {
        let mut b = [0u8; 7];
        self.bus
            .lock()
            .await
            .write_read_async(BM8563, &[0x02], &mut b)
            .await
            .ok()?;
        if b[0] & 0x80 != 0 {
            return None; // VL: the oscillator stopped, the time is not valid
        }
        let (s, mi, h, d) = (
            bcd(b[0] & 0x7f),
            bcd(b[1] & 0x7f),
            bcd(b[2] & 0x3f),
            bcd(b[3] & 0x3f),
        );
        let (mo, y) = (bcd(b[5] & 0x1f), 2000 + bcd(b[6]) as i64);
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
        let y = (c.year - 2000).clamp(0, 99) as u8;
        let frame = [
            0x02,
            to_bcd(c.second),
            to_bcd(c.minute),
            to_bcd(c.hour),
            to_bcd(c.day),
            (c.weekday + 1) % 7, // the chip counts from Sunday = 0
            to_bcd(c.month),
            to_bcd(y),
        ];
        if let Err(e) = self.bus.lock().await.write_async(BM8563, &frame).await {
            log::warn!("rtc: write: {e:?}");
        }
    }
}

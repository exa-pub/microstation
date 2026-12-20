//! Wall clock: Unix time at boot in a static, set from the board's RTC at start-up (if it holds
//! a valid time) and from the network later; written back to the RTC whenever it is set.
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use embassy_time::Instant;
use station::platform::Clock;

/// Unix seconds at `Instant` zero; 0 = unknown.
static BOOT_UNIX: AtomicU32 = AtomicU32::new(0);

pub fn now_unix() -> Option<u64> {
    match BOOT_UNIX.load(Relaxed) {
        0 => None,
        base => Some(base as u64 + Instant::now().as_secs()),
    }
}

pub fn set_unix(unix: u64) {
    BOOT_UNIX.store(
        unix.saturating_sub(Instant::now().as_secs()) as u32,
        Relaxed,
    );
}

pub struct EspClock {
    pub rtc: crate::assemble::Rtc,
}

impl Clock for EspClock {
    fn now_unix(&self) -> Option<u64> {
        now_unix()
    }

    async fn set_unix(&mut self, unix_s: u64) {
        set_unix(unix_s);
        self.rtc.write(unix_s).await;
    }
}

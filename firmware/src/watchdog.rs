//! The watchdog: the RTC watchdog, fed while the executors of both cores make progress. Shared
//! by both binaries.
use embassy_time::{Duration, Instant, Timer};

/// The RTC watchdog resets the chip when it is not fed for this long: the PRO core's executor
/// has stopped (a flash operation that never came back, a lock, a loop).
const WATCHDOG_SECS: u64 = 8;
/// ... and it is no longer fed when the APP core's executor has not run for this long. Longest
/// legitimate pauses measured on the board: 0.44 s (a QR code) on the APP core, about a second
/// on the PRO core.
const WATCHDOG_APP_SECS: u64 = 5;
/// Counted by a task of the APP core twice a second.
static APP_ALIVE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Feed the RTC watchdog while both executors make progress. A core that stops for good (seen on
/// hardware: flash writes while the UI animates) then ends in a reset after a few seconds
/// instead of a dead station; the boot loader prints where both cores were, and the next boot
/// logs the cause.
#[embassy_executor::task]
pub async fn watchdog_task(mut rtc: esp_hal::rtc_cntl::Rtc<'static>) {
    use core::sync::atomic::Ordering::Relaxed;
    use esp_hal::rtc_cntl::{RwdtStage, RwdtStageAction};
    let setup = |rtc: &mut esp_hal::rtc_cntl::Rtc<'static>| {
        rtc.rwdt.set_timeout(
            RwdtStage::Stage0,
            esp_hal::time::Duration::from_secs(WATCHDOG_SECS),
        );
        // (the digital core only: the boot loader then reports both cores' program counters)
        rtc.rwdt
            .set_stage_action(RwdtStage::Stage0, RwdtStageAction::ResetCore);
    };
    setup(&mut rtc);
    rtc.rwdt.enable();
    setup(&mut rtc);
    rtc.rwdt.feed();
    log::info!("watchdog: on, {WATCHDOG_SECS} s (APP core {WATCHDOG_APP_SECS} s)");
    let (mut seen, mut since, mut said) = (APP_ALIVE.load(Relaxed), Instant::now(), false);
    loop {
        Timer::after(Duration::from_millis(500)).await;
        let now = APP_ALIVE.load(Relaxed);
        if now != seen {
            (seen, since) = (now, Instant::now());
        }
        if since.elapsed() < Duration::from_secs(WATCHDOG_APP_SECS) {
            rtc.rwdt.feed();
        } else if !core::mem::replace(&mut said, true) {
            log::error!(
                "watchdog: the APP core has not run its tasks for {WATCHDOG_APP_SECS} s: reset follows"
            );
        }
    }
}

/// The APP core's sign of life for [`watchdog_task`].
#[embassy_executor::task]
pub async fn alive_task() {
    loop {
        APP_ALIVE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        Timer::after(Duration::from_millis(500)).await;
    }
}

//! The `NET` and `LCD` lines of the log, once a second, from the counters of
//! [`crate::probe::netstat`] (see there).
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

use embassy_time::{Duration, Instant, Ticker};

use crate::probe::netstat::*;

/// Runs on the PRO core: the line of every second in which the watched connection was busy.
#[embassy_executor::task]
pub async fn task() {
    use esp_radio::wifi::{RX_QUEUE_DROPPED, RX_QUEUE_PEAK, TX_QUEUE_FULL};
    let mut ticker = Ticker::every(Duration::from_secs(1));
    let mut last = Instant::now();
    let (mut dropped, mut held) = (0, 0);
    let mut reader_seen = netrun::reader::STATS.bytes.load(Relaxed);
    loop {
        ticker.next().await;
        let ms = last.elapsed().as_millis().max(1) as u32;
        last = Instant::now();
        let take = |a: &AtomicU32| a.swap(0, Relaxed);
        // (and what the APP core's TLS reader took: an offloaded call's line)
        // (its counter may have been set back to 0 by `rxstat reset`)
        let r = netrun::reader::STATS.bytes.load(Relaxed);
        let seen = core::mem::replace(&mut reader_seen, r);
        let (rd, wr) = (
            take(&RD_BYTES) + if r >= seen { r - seen } else { r },
            take(&WR_BYTES),
        );
        let idle = [
            take(&IDLE_CYCLES[0]) / 240_000,
            take(&IDLE_CYCLES[1]) / 240_000,
        ];
        let (drops, holds) = (RX_QUEUE_DROPPED.load(Relaxed), TX_QUEUE_FULL.load(Relaxed));
        let lcd = (
            crate::assemble::LCD_XFERS.swap(0, Relaxed),
            crate::assemble::LCD_FB_BYTES.swap(0, Relaxed),
            crate::assemble::FLUSH_COUNT.load(Relaxed),
        );
        let line = (
            take(&RD_CALLS),
            take(&RD_WAITS),
            take(&RD_WAIT_US) / 1000,
            take(&RD_COPY_US) / 1000,
            take(&LEVEL_MAX),
            take(&LEVEL_EMPTY),
            take(&LEVEL_CLOSED),
            take(&WR_CALLS),
            take(&WR_WAIT_US) / 1000,
            RX_QUEUE_PEAK.swap(0, Relaxed),
        );
        if rd >= 20_000 {
            log::info!(
                "NET {ms} ms: socket {} kB in {} reads, {} of them waited, {} ms in all, taking the bytes {} ms; buffer fullest {} of {} B, empty {} times, closed {} times; out {} kB in {} writes, waited {} ms; radio queue peak {}, dropped {}, sender held {}; idle core 0 {} ms, core 1 {} ms; heap low {} B; lcd {} transfers, {} kB of framebuffer, flushes so far {}; quiet {}",
                rd / 1000,
                line.0,
                line.1,
                line.2,
                line.3,
                line.4,
                CAPACITY.load(Relaxed),
                line.5,
                line.6,
                wr / 1000,
                line.7,
                line.8,
                line.9,
                drops - dropped,
                holds - held,
                idle[0],
                idle[1],
                crate::mem::watermarks().0,
                lcd.0,
                lcd.1 / 1000,
                lcd.2,
                station::ui_task::BRINGUP_QUIET.load(Relaxed),
            );
        }
        // (an RGB panel's stream: the APP core's copies into the bounce buffers)
        #[cfg(board_display = "rgb")]
        let copy_ms = crate::assemble::LCD_BOUNCE_CYCLES.swap(0, Relaxed) / 240_000;
        #[cfg(not(board_display = "rgb"))]
        let copy_ms = 0;
        if rd < 20_000 && lcd.0 > 200 {
            log::info!(
                "LCD {ms} ms: {} transfers, {} kB of framebuffer, copying {} ms; idle core 0 {} ms, core 1 {} ms; quiet {}",
                lcd.0,
                lcd.1 / 1000,
                copy_ms,
                idle[0],
                idle[1],
                station::ui_task::BRINGUP_QUIET.load(Relaxed),
            );
        }
        (dropped, held) = (drops, holds);
    }
}

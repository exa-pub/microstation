//! The heartbeat in the log: stack high-water marks, the panel's flushes, flash operations,
//! and the radio's and our TCP's counters.
#[cfg(feature = "wifi-radio")]
use crate::RADIO_RX_QUEUE;
use crate::{CORE1_STACK, assemble, net, platform, stack};

/// One heartbeat's report (`main`'s housekeeping loop). `stack_lo..stack_hi`: the main stack;
/// `core1_lo`: the bottom of the APP core's.
pub fn heartbeat(stack_lo: usize, stack_hi: usize, core1_lo: usize) {
    log::info!(
        "STACK main used {} of {} B, core 1 used {} of {} B; flushes {} (avg {} us, max {} us, full {} us; {} lost SPI completions); {} flash operations; unix {:?}",
        stack::used(stack_lo, stack_hi, 64),
        stack_hi - stack_lo,
        stack::used(core1_lo, core1_lo + CORE1_STACK, 1024),
        CORE1_STACK,
        assemble::FLUSH_COUNT.load(core::sync::atomic::Ordering::Relaxed),
        assemble::FLUSH_US_TOTAL.load(core::sync::atomic::Ordering::Relaxed)
            / assemble::FLUSH_COUNT
                .load(core::sync::atomic::Ordering::Relaxed)
                .max(1),
        assemble::FLUSH_US_MAX.load(core::sync::atomic::Ordering::Relaxed),
        assemble::FLUSH_US_FULL.load(core::sync::atomic::Ordering::Relaxed),
        assemble::LCD_LOST.load(core::sync::atomic::Ordering::Relaxed),
        platform::flash::FLASH_OPS.load(core::sync::atomic::Ordering::Relaxed),
        platform::clock::now_unix(),
    );
    // (frames the radio had to drop because too many were alive — not yet read: each is
    // a retransmission for the peer)
    // (holds: the radio was kept from handing up more frames because room in its queue
    // was short, `esp_radio::wifi::rxpace`; a hold that ran out its time limit ends in
    // drops)
    // (TCP: segments our TCP dropped because a reader had too many waiting, or because
    // they came after a gap; segments the peers sent again; our retransmissions)
    let tcp = net::tcp::totals();
    #[cfg(feature = "wifi-radio")]
    log::info!(
        "RADIO {} received frames dropped at a full queue (of {}; most alive at a time: {}), sender told to wait {} times; {} holds ({} ran out of time; {} ms in all, longest {} us); TCP {} segments in, {} dropped for a full park, {} kept and {} dropped after a gap, {} copied to PSRAM ({} behind a full park; most alive {}), {} sent again by the peer; {} retransmitted ({} timeouts)",
        esp_radio::wifi::RX_QUEUE_DROPPED.load(core::sync::atomic::Ordering::Relaxed),
        RADIO_RX_QUEUE,
        esp_radio::wifi::RX_QUEUE_PEAK.load(core::sync::atomic::Ordering::Relaxed),
        esp_radio::wifi::TX_QUEUE_FULL.load(core::sync::atomic::Ordering::Relaxed),
        esp_radio::wifi::rxpace::HOLDS.load(core::sync::atomic::Ordering::Relaxed),
        esp_radio::wifi::rxpace::HOLD_FALLBACKS.load(core::sync::atomic::Ordering::Relaxed),
        esp_radio::wifi::rxpace::HOLD_US_TOTAL.load(core::sync::atomic::Ordering::Relaxed)
            / 1000,
        esp_radio::wifi::rxpace::HOLD_US_MAX.load(core::sync::atomic::Ordering::Relaxed),
        tcp.s.segs_in,
        tcp.s.overflow_dropped,
        tcp.s.ooo_kept,
        tcp.s.ooo_dropped,
        tcp.s.copied,
        tcp.s.spilled,
        net::tcp::COPIES_PEAK.load(core::sync::atomic::Ordering::Relaxed),
        tcp.s.dup_in,
        tcp.s.retransmits,
        tcp.s.rtos,
    );
    // (the ESP32-C6 behind ESP-Hosted: frames it sent that found no room here; frames the
    // stack sent that found no slot; transfers on the SDIO bus that failed; restarts of the C6)
    #[cfg(feature = "wifi-hosted")]
    log::info!(
        "RADIO {} received frames dropped at a full queue (of {}; most alive at a time: {}), sender told to wait {} times, {} SDIO errors, {} C6 restarts; TCP {} segments in, {} dropped for a full park, {} kept and {} dropped after a gap, {} copied to PSRAM ({} behind a full park; most alive {}), {} sent again by the peer; {} retransmitted ({} timeouts)",
        esphost::RX_DROPPED.load(core::sync::atomic::Ordering::Relaxed),
        esphost::RX_QUEUE,
        esphost::RX_PEAK.load(core::sync::atomic::Ordering::Relaxed),
        esphost::TX_FULL.load(core::sync::atomic::Ordering::Relaxed),
        esphost::BUS_ERRORS.load(core::sync::atomic::Ordering::Relaxed),
        esphost::RESTARTS.load(core::sync::atomic::Ordering::Relaxed),
        tcp.s.segs_in,
        tcp.s.overflow_dropped,
        tcp.s.ooo_kept,
        tcp.s.ooo_dropped,
        tcp.s.copied,
        tcp.s.spilled,
        net::tcp::COPIES_PEAK.load(core::sync::atomic::Ordering::Relaxed),
        tcp.s.dup_in,
        tcp.s.retransmits,
        tcp.s.rtos,
    );
    // (the per-core timer interrupts of `chip::kick`: both must keep counting)
    #[cfg(all(feature = "chip-esp32", not(feature = "prof")))]
    log::info!(
        "KICK timer interrupts: PRO core {}, APP core {}",
        crate::chip::kick::KICKS[0].load(core::sync::atomic::Ordering::Relaxed),
        crate::chip::kick::KICKS[1].load(core::sync::atomic::Ordering::Relaxed),
    );
}

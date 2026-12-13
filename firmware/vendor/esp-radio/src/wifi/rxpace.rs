//! Backpressure on the station's receive path: hold frames back at the radio instead of
//! dropping them.
//!
//! A received station frame stays in its receive buffer (a descriptor of the station's own
//! ring, `ownrx`, or a copy in the internal heap) until whoever ends up with it drops it (`RxFrame`): in the receive queue, with the network stack, or with the
//! reader the stack handed its payload to. Frames alive count against the queue's capacity
//! (`rx_queue_size`); one that arrives when it is reached is dropped, *after* the radio has
//! acknowledged it to the access point, and costs the sender a TCP retransmission (9–23 per
//! 20–50 ms of dropping, measured; a stream can stall into a retransmission timeout).
//!
//! Instead the receive ring is not drained (`ownrx`; with the library's own receive path, its
//! thread is held where it waits for its next event, `queue_receive`) while fewer than
//! [`HOLD_MARGIN`] frames' room is left (the station sets 8, with a ring of 16 descriptors),
//! until there is room again or [`HOLD_LIMIT_US`] has passed. Interrupts stay on: the MAC goes
//! on receiving into its free DMA descriptors, and when they are all used it stops acknowledging (it sends no
//! block-ack), so the access point keeps the frames and sends them again; nothing that was
//! acknowledged is lost. Meanwhile the core runs the reader and the stack.
//!
//! Why a time limit: the access point keeps unacknowledged frames for only so long. Measured
//! (`docs/decisions/receive-window.md`): it delivered every frame after holds of 20–30 ms,
//! and began to give frames up after about 24 ms of unanswered attempts; it also lowers its
//! rate at once (6 Mbit/s after 20 ms, 1 Mbit/s from 30 ms) and needs 10–150 ms to climb back.
//! The limit (15 ms) stays below the first loss even if the descriptors were full from the
//! hold's first moment. When it runs out the thread goes on (a "fallback"), and what then finds
//! no room is dropped. (Until 2026-12-12 the station's TCP could also ask for a hold when a
//! reader fell behind, `WANT_HOLD`: it no longer does — the copies of its store take what a
//! slow reader leaves — and the request is gone.)
//!
//! Only the thread the library creates as "wifi" / "ppTask" is ever held; every other caller of
//! `queue_receive` returns at once. The hold sleeps in steps of [`STEP_US`]: no lock is taken
//! while it sleeps, nothing is allocated.
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering::Relaxed};

/// Frames' room that must be left for the WiFi library's thread to go on (0: never hold). About
/// what the thread hands up between two of its waits: the ten frames its receive descriptors
/// can hold, plus what arrives while it hands them up. The station sets 8 (its own receive ring
/// has 16 descriptors).
pub static HOLD_MARGIN: AtomicUsize = AtomicUsize::new(12);
/// The longest a hold may last, µs.
pub static HOLD_LIMIT_US: AtomicU32 = AtomicU32::new(15_000);

/// Holds so far.
pub static HOLDS: AtomicU32 = AtomicU32::new(0);
/// Holds that ran out [`HOLD_LIMIT_US`].
pub static HOLD_FALLBACKS: AtomicU32 = AtomicU32::new(0);
/// Holds for room that ended early because the frames to send filled the radio's send queue:
/// what the stack sends waits for this thread.
pub static TX_RELEASES: AtomicU32 = AtomicU32::new(0);
/// Time spent in holds, µs (wraps after 71 minutes of holding).
pub static HOLD_US_TOTAL: AtomicU32 = AtomicU32::new(0);
/// The longest hold, µs (whoever reads it may set it to 0).
pub static HOLD_US_MAX: AtomicU32 = AtomicU32::new(0);

/// Interval at which a held thread looks again.
const STEP_US: u32 = 250;

/// The WiFi library's thread (set when it is created).
static WIFI_TASK: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

fn clock() -> u32 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_micros() as u32
}

/// `common_task_create`: remembers the library's thread.
pub(crate) fn task_created(name: &str, task: *mut ()) {
    if name == "wifi" || name == "ppTask" {
        WIFI_TASK.store(task, Relaxed);
    }
}

fn wanted(margin: usize) -> bool {
    super::rx_room() < margin
}

/// `queue_receive`: the calling thread is about to wait for its next event. If it is the
/// library's thread and a hold is wanted, it sleeps until it is not or the limit has passed.
pub(crate) fn on_wait() {
    // the own receive path holds the ring itself, and lets the thread run (`ownrx`)
    #[cfg(all(esp32, not(feature = "blob-rx")))]
    if super::ownrx::active() {
        return;
    }
    let margin = HOLD_MARGIN.load(Relaxed);
    if margin == 0 || !wanted(margin) {
        return;
    }
    if crate::preempt::current_task().as_ptr().cast::<()>() != WIFI_TASK.load(Relaxed) {
        return;
    }
    let t0 = clock();
    let limit = HOLD_LIMIT_US.load(Relaxed);
    #[cfg(feature = "station-trace")]
    super::rxhold::pace_begin(t0);
    let mut fallback = false;
    loop {
        crate::preempt::usleep(STEP_US);
        #[cfg(feature = "station-trace")]
        super::rxhold::pace_step();
        if !wanted(margin) {
            break;
        }
        // nothing the stack sends leaves while this thread is held: go on (a stack that takes
        // a frame only with room to send would stall both directions)
        if super::tx_full() {
            TX_RELEASES.fetch_add(1, Relaxed);
            break;
        }
        if clock().wrapping_sub(t0) >= limit {
            fallback = true;
            break;
        }
    }
    let us = clock().wrapping_sub(t0);
    HOLDS.fetch_add(1, Relaxed);
    HOLD_US_TOTAL.fetch_add(us, Relaxed);
    HOLD_US_MAX.fetch_max(us, Relaxed);
    if fallback {
        HOLD_FALLBACKS.fetch_add(1, Relaxed);
    }
    #[cfg(feature = "station-trace")]
    super::rxhold::pace_end(t0, us, fallback);
}

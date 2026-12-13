//! What the two cores may share on the heap, and a check for it.
//!
//! On the ESP32 the atomic compare-and-set (`S32C1I`) is not atomic between the two cores
//! when the word is in PSRAM (measured on a Core2: an `Arc` in PSRAM cloned and dropped a
//! million times on each core at once ended with a count of 8208 instead of 1; on one core
//! it is fine). The firmware's allocator puts every block of 256 bytes or more into PSRAM.
//! So a reference count, an `AtomicX` that is more than loaded and stored, a lock or a waker
//! registry must not live in a heap block that both cores use unless that block is small
//! enough to be in internal RAM for certain.
//!
//! What crosses the cores today, and where its counts and atomics are:
//!
//! * [`crate::Shared`] — every channel, signal and atomic between the tasks of the two cores
//!   — is a `static`: internal RAM.
//! * Messages for the UI ([`crate::UiMsg`]) are plain owned data; the firmware re-makes their
//!   allocations in internal RAM before the other core sees them, except the texts of chat
//!   rows: those are moved, whole, and the UI task copies them into its own core's memory
//!   when it takes the message (`Handover::receive`). The one shared part is a bot's picture
//!   (`uimodel::Pixels`): its pixels stay where they were made, its reference counts are a block
//!   of their own (16 bytes: internal RAM). Checked when the picture is sent.
//! * The recording behind "Hey Grok" (`Arc<PreRoll>`, audio task → network core): the `Arc`
//!   block holds the counts and the positions (40 bytes: internal RAM); the samples are in
//!   PSRAM and are only loaded and stored, never compared-and-set. Checked when it is made.
//! * The detector's state (`Box<WakeState>`), microphone and speaker blocks
//!   ([`crate::PcmBlock`]), an app's picture strips ([`crate::strip`]), screenshots: plain
//!   data that one side owns at a time; no counts, no atomics in them.
//!
//! Everything else that counts references or uses atomics on the heap — the conversations,
//! the app runtime (`wasmi`'s engine is an `Arc`), the updater, the shell, TLS — is used by
//! the network core alone.
//!
//! A new thing that is shared must either keep its counts in a small block of their own or be
//! allocated in internal RAM explicitly, and call [`check_counts`] where it is handed over.

use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

static EXTERNAL_START: AtomicUsize = AtomicUsize::new(0);
static EXTERNAL_END: AtomicUsize = AtomicUsize::new(0);

/// Tell the check where the external RAM is (the firmware, once, at boot). Without this call
/// — the host — every address passes.
pub fn set_external_ram(start: usize, len: usize) {
    EXTERNAL_START.store(start, Relaxed);
    EXTERNAL_END.store(start + len, Relaxed);
}

/// `addr` is in the external RAM.
pub fn is_external(addr: usize) -> bool {
    (EXTERNAL_START.load(Relaxed)..EXTERNAL_END.load(Relaxed)).contains(&addr)
}

/// Call where something with reference counts or atomics is handed to the other core, with
/// the address of the block that holds them (`Arc::as_ptr`). A block in external RAM is
/// reported in the log; debug and bring-up builds stop there.
pub fn check_counts(what: &str, addr: usize) {
    if is_external(addr) {
        log::error!(
            "crosscore: {what} goes to the other core with its reference counts in PSRAM ({addr:#x}): they are not atomic there"
        );
        #[cfg(any(debug_assertions, feature = "bringup"))]
        panic!("crosscore: {what}: reference counts in PSRAM");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "reference counts in PSRAM")]
    fn a_count_in_external_ram_is_caught() {
        // (one test for both halves: the range is process-wide)
        check_counts("anything, before the range is known", 0x3F80_1000);
        set_external_ram(0x3F80_0000, 2 * 1024 * 1024);
        assert!(is_external(0x3F80_0000) && is_external(0x3F9F_FFFF));
        assert!(!is_external(0x3FA0_0000) && !is_external(0x3FFB_0000));
        check_counts("a block in internal RAM", 0x3FFB_0000);
        check_counts("a block in PSRAM", 0x3F80_1000);
    }
}

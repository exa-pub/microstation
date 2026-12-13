//! What the user says right after "Hey Grok": kept until somebody can listen.
//!
//! ```text
//!  audio task (UI core)                               cloud side (network core)
//!  detection ─► PreRoll: the last 240 ms, then every  call set-up / the confirmation run
//!  microphone chunk with the local voice detector's   meanwhile; then `plan` picks where the
//!  verdict; stops taking audio when 5 s are waiting   speech starts and `read` hands it out,
//!  and nobody reads                                   buffered first, live behind it, no gap
//! ```
//!
//! One writer (the audio task) and one reader (the cloud side) on different cores: positions
//! and marks are atomics, the samples are atomic cells in PSRAM (ARCHITECTURE §5: a PSRAM
//! object may be shared between the cores with ordinary synchronisation). Nothing here waits
//! and nothing allocates after `new`.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI16, AtomicUsize, Ordering};

/// Sample rate of the wake word's microphone stream.
pub const RATE: u32 = 16_000;
/// **The cap**: at most this much speech waits for a line (or for the recogniser). When it
/// is reached before anybody reads, recording stops; what is there is still used.
pub const PREROLL_MS: u32 = 5000;
/// Audio kept in front of the first speech (the service's voice detection wants a little
/// lead; live, 2026-12), and what is taken over from before the detection: the phrase ended
/// up to 0.3 s before the detector fired, and the user may have gone on without a pause.
pub const LEAD_IN_MS: u32 = 240;
/// A local pause of this length is where buffered speech may be handed over to a call (a
/// seam inside a word makes the service's caption repeat the word).
pub const PAUSE_MS: u32 = 180;
/// ... waited for at most this long after the line is up.
pub const PAUSE_WAIT_MS: u32 = 1000;
/// What is kept of a recording in which no speech was heard, when a call takes it over.
pub const QUIET_KEEP_MS: u32 = 1000;
/// Silence that ends a message ("Hey Grok, <message>"). Every millisecond of it is waited
/// for after the user has finished; a pause this long inside a sentence cuts the message off
/// there (0.5 to 0.8 s is what voice assistants use; the realtime service ends a caller's turn
/// after about 0.5 s).
pub const MESSAGE_END_MS: u32 = 800;
/// A message never starts: nothing was said this long after the phrase.
pub const MESSAGE_START_MS: u32 = 3000;

const fn samples(ms: u32) -> usize {
    (RATE as usize * ms as usize) / 1000
}

/// Room for the cap, the lead-in and a second of slack for the reader once it follows live.
const CAPACITY: usize = samples(PREROLL_MS + LEAD_IN_MS + 1000);
/// What may wait unread before the writer stops taking audio.
const LIMIT: usize = samples(PREROLL_MS + LEAD_IN_MS);

/// The buffer between the wake word and whoever listens next.
pub struct PreRoll {
    buf: Box<[AtomicI16]>,
    /// Samples written / read since the start (positions, not indices).
    written: AtomicUsize,
    read: AtomicUsize,
    /// Position of the first speech + 1 (0: none yet).
    first_speech: AtomicUsize,
    /// Position behind the last chunk the voice detector called active.
    speech_end: AtomicUsize,
    /// Samples the writer had to throw away because the buffer was full.
    dropped: AtomicUsize,
    /// The reader has begun: from here on the buffer is a live path, not a store.
    live: AtomicBool,
    /// The writer has stopped for good (the microphone was needed elsewhere, or failed).
    closed: AtomicBool,
}

/// What the reader should do with what has been buffered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Samples of buffered speech (with its lead-in) that will be handed out before live
    /// audio; 0 = nothing was said, the reader starts with live audio (and the last
    /// [`QUIET_KEEP_MS`] before it).
    pub speech: usize,
}

impl PreRoll {
    /// Allocate (PSRAM on the device: 200 kB).
    pub fn new() -> Self {
        let mut buf = Vec::new();
        buf.resize_with(CAPACITY, || AtomicI16::new(0));
        Self {
            buf: buf.into_boxed_slice(),
            written: AtomicUsize::new(0),
            read: AtomicUsize::new(0),
            first_speech: AtomicUsize::new(0),
            speech_end: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
            live: AtomicBool::new(false),
            closed: AtomicBool::new(false),
        }
    }

    // ---------------------------------------------------------------------------- the writer

    /// Add microphone samples. `active`: the voice detector's verdict on them; `onset`: speech
    /// was just declared, and it began this many samples before the end of `pcm`.
    /// Returns false if they were not taken (the cap: nobody reads and 5 s are waiting).
    pub fn push(&self, pcm: &[i16], active: bool, onset: Option<usize>) -> bool {
        let written = self.written.load(Ordering::Relaxed);
        let waiting = written - self.read.load(Ordering::Acquire);
        let limit = if self.live.load(Ordering::Relaxed) {
            CAPACITY
        } else {
            LIMIT
        };
        if waiting + pcm.len() > limit {
            self.dropped.fetch_add(pcm.len(), Ordering::Relaxed);
            return false;
        }
        for (i, &s) in pcm.iter().enumerate() {
            self.buf[(written + i) % CAPACITY].store(s, Ordering::Relaxed);
        }
        let end = written + pcm.len();
        if let Some(back) = onset {
            if self.first_speech.load(Ordering::Relaxed) == 0 {
                self.first_speech
                    .store(end.saturating_sub(back) + 1, Ordering::Release);
            }
        }
        if active {
            self.speech_end.store(end, Ordering::Release);
        }
        self.written.store(end, Ordering::Release);
        true
    }

    /// The writer is done (nothing more will come).
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    // ---------------------------------------------------------------------------- the marks

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Samples thrown away at the cap.
    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }

    /// The cap was reached: recording stopped before anybody read.
    pub fn capped(&self) -> bool {
        self.dropped() > 0
    }

    /// Everything written so far, in samples.
    pub fn written(&self) -> usize {
        self.written.load(Ordering::Acquire)
    }

    /// Speech was heard since the phrase.
    pub fn heard_speech(&self) -> bool {
        self.first_speech.load(Ordering::Acquire) != 0
    }

    /// Samples of silence at the end of what was written (everything, if nothing was said).
    pub fn silence(&self) -> usize {
        let written = self.written();
        if self.heard_speech() {
            written.saturating_sub(self.speech_end.load(Ordering::Acquire))
        } else {
            written
        }
    }

    /// The user is not speaking right now: the last [`PAUSE_MS`] were silent.
    pub fn in_pause(&self) -> bool {
        self.silence() >= samples(PAUSE_MS) || self.written() == 0
    }

    /// Speech is buffered that the reader has not been given yet.
    pub fn speech_pending(&self) -> bool {
        self.heard_speech()
            && self.read.load(Ordering::Acquire) < self.speech_end.load(Ordering::Acquire)
    }

    /// A message has ended: speech, then [`MESSAGE_END_MS`] of silence — or nothing at all
    /// for [`MESSAGE_START_MS`], or the cap, or the writer stopped.
    pub fn message_over(&self) -> bool {
        self.capped()
            || self.is_closed()
            || (self.heard_speech() && self.silence() >= samples(MESSAGE_END_MS))
            || (!self.heard_speech() && self.written() >= samples(MESSAGE_START_MS))
    }

    // ---------------------------------------------------------------------------- the reader

    /// Decide where reading starts (once, when the listener is ready).
    ///
    /// * Speech was heard: from the very beginning — the lead-in from before the detection
    ///   and everything since. Silence in front of the speech is *not* cut off: the voice
    ///   detector declares speech late when it has just been started (seen in the emulator:
    ///   0.3 s of a sentence were gone), and silence costs nothing but a moment of transfer.
    /// * Nothing was heard: the last second (a word may just be beginning; and should the
    ///   detector have missed quiet speech, its end is still there).
    pub fn plan(&self) -> Plan {
        let written = self.written();
        let read = self.read.load(Ordering::Relaxed);
        let heard = self.heard_speech();
        let start = if heard {
            read
        } else {
            written.saturating_sub(samples(QUIET_KEEP_MS)).max(read)
        };
        self.read.store(start, Ordering::Release);
        self.live.store(true, Ordering::Release);
        Plan {
            speech: if heard { written - start } else { 0 },
        }
    }

    /// Samples waiting for the reader.
    pub fn available(&self) -> usize {
        self.written() - self.read.load(Ordering::Relaxed)
    }

    /// Copy out up to `out.len()` samples; returns how many (0: nothing is waiting).
    pub fn read(&self, out: &mut [i16]) -> usize {
        let read = self.read.load(Ordering::Relaxed);
        let n = out.len().min(self.written() - read);
        for (i, slot) in out[..n].iter_mut().enumerate() {
            *slot = self.buf[(read + i) % CAPACITY].load(Ordering::Relaxed);
        }
        self.read.store(read + n, Ordering::Release);
        n
    }

    /// Everything from the start up to the end of the speech (plus `tail_ms` of the silence
    /// behind it), without moving the reader: the utterance of a message. If the voice
    /// detector heard no speech: everything that was recorded — it may have missed somebody
    /// who is far away, and the speech service is the better judge (a request for nothing is
    /// the smaller harm than a user who is ignored).
    pub fn utterance(&self, tail_ms: u32) -> Vec<i16> {
        let end = if self.heard_speech() {
            (self.speech_end.load(Ordering::Acquire) + samples(tail_ms)).min(self.written())
        } else {
            self.written()
        };
        // (the writer never overwrites unread samples before the reader has begun, and the
        // buffer holds more than the cap: the beginning is still there)
        (0..end)
            .map(|i| self.buf[i % CAPACITY].load(Ordering::Relaxed))
            .collect()
    }
}

impl Default for PreRoll {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHUNK: usize = 320;

    fn chunk(start: usize) -> [i16; CHUNK] {
        core::array::from_fn(|i| ((start + i) % 30_000) as i16)
    }

    /// Push `n` chunks; `speech`: the range of chunk numbers the detector calls active (it
    /// declares speech one chunk late, as a real one does).
    fn feed(p: &PreRoll, from: usize, n: usize, speech: core::ops::Range<usize>) -> usize {
        let mut taken = 0;
        for k in from..from + n {
            let active = speech.contains(&k);
            let onset = (k == speech.start + 1 && active).then_some(2 * CHUNK);
            taken += p.push(&chunk(k * CHUNK), active, onset) as usize;
        }
        taken
    }

    #[test]
    fn speech_is_handed_out_with_its_lead_in_and_live_audio_follows_without_a_gap() {
        let p = PreRoll::new();
        // 1 s of silence, 1 s of speech, 0.4 s of silence
        feed(&p, 0, 120, 50..100);
        assert!(p.heard_speech() && p.speech_pending() && p.in_pause());
        assert_eq!(p.silence(), 20 * CHUNK);
        let plan = p.plan();
        // from the very beginning: the silence in front of the speech goes along
        let start = 0;
        assert_eq!(plan.speech, 120 * CHUNK - start);
        // buffered, then what arrives while reading: one unbroken run of samples
        let mut got = Vec::new();
        let mut buf = [0i16; 480];
        let mut next = 120;
        loop {
            let n = p.read(&mut buf);
            got.extend_from_slice(&buf[..n]);
            if n == 0 {
                if next == 130 {
                    break;
                }
                feed(&p, next, 1, 0..0);
                next += 1;
            }
        }
        assert!(!p.speech_pending());
        assert_eq!(got.len(), 130 * CHUNK - start);
        for (i, &s) in got.iter().enumerate() {
            assert_eq!(s, ((start + i) % 30_000) as i16, "sample {i}");
        }
    }

    #[test]
    fn nothing_said_means_nothing_buffered_is_handed_out() {
        let p = PreRoll::new();
        feed(&p, 0, 100, 0..0);
        assert!(!p.heard_speech() && !p.speech_pending() && p.in_pause());
        assert_eq!(p.plan(), Plan { speech: 0 });
        // (only the last second: a word may be beginning)
        assert_eq!(p.available(), samples(QUIET_KEEP_MS));
        feed(&p, 100, 2, 0..0);
        let mut buf = [0i16; 20_000];
        assert_eq!(p.read(&mut buf), samples(QUIET_KEEP_MS) + 2 * CHUNK);
        assert_eq!(
            buf[0],
            ((100 * CHUNK - samples(QUIET_KEEP_MS)) % 30_000) as i16,
            "the last second, then live audio"
        );
        // (a message takes everything: the speech service decides whether it was nothing)
        assert_eq!(p.utterance(300).len(), 102 * CHUNK);
    }

    #[test]
    fn the_cap_stops_the_recording_and_what_is_there_is_still_used() {
        let p = PreRoll::new();
        // the user talks for eight seconds and nobody reads
        let taken = feed(&p, 0, 400, 5..400);
        assert_eq!(taken * CHUNK, LIMIT / CHUNK * CHUNK);
        assert!(p.capped() && p.message_over());
        assert_eq!(p.dropped(), (400 - taken) * CHUNK);
        let plan = p.plan();
        assert!(plan.speech >= samples(PREROLL_MS) && plan.speech <= LIMIT);
        // once the reader has begun, audio is taken again: the line is live
        let mut buf = [0i16; CHUNK];
        let mut read = 0;
        while p.read(&mut buf) > 0 {
            read += CHUNK;
        }
        assert_eq!(read, plan.speech);
        assert!(p.push(&chunk(0), true, None));
        assert_eq!(p.read(&mut buf), CHUNK);
    }

    #[test]
    fn a_pause_is_180_ms_without_an_active_chunk() {
        let p = PreRoll::new();
        feed(&p, 0, 30, 10..30);
        assert!(!p.in_pause(), "speaking");
        feed(&p, 30, 8, 0..0);
        assert!(!p.in_pause(), "160 ms are not a pause yet");
        feed(&p, 38, 1, 0..0);
        assert!(p.in_pause());
        feed(&p, 39, 1, 39..40);
        assert!(!p.in_pause(), "speaking again");
    }

    #[test]
    fn a_message_ends_with_its_silence_or_never_starts() {
        let p = PreRoll::new();
        feed(&p, 0, 40, 10..40);
        assert!(!p.message_over());
        // (20 ms chunks)
        let silence = (MESSAGE_END_MS / 20) as usize;
        feed(&p, 40, silence - 1, 0..0);
        assert!(!p.message_over());
        feed(&p, 40 + silence - 1, 1, 0..0);
        assert!(p.message_over());
        // the utterance: from the start (the phrase's tail) to the speech's end + a tail
        let said = p.utterance(300);
        assert_eq!(said.len(), 40 * CHUNK + samples(300));
        assert_eq!(said[1000], 1000);

        let quiet = PreRoll::new();
        feed(&quiet, 0, 149, 0..0);
        assert!(!quiet.message_over());
        feed(&quiet, 149, 1, 0..0);
        assert!(quiet.message_over());
        assert_eq!(quiet.utterance(300).len(), 150 * CHUNK, "all of it");
    }

    #[test]
    fn the_positions_wrap_around_the_buffer() {
        let p = PreRoll::new();
        p.plan();
        let mut buf = [0i16; CHUNK];
        for k in 0..2 * CAPACITY / CHUNK + 7 {
            assert!(p.push(&chunk(k * CHUNK), false, None));
            assert_eq!(p.read(&mut buf), CHUNK);
            assert_eq!(buf, chunk(k * CHUNK), "chunk {k}");
        }
    }
}

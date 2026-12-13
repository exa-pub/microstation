//! Bounded jitter / playout buffer for streamed speech (call audio, TTS clips).
//!
//! The network delivers audio in bursts, usually faster than real time; the speaker takes it at
//! a constant rate. [`Playout`] is the ring buffer between them. The storage comes from the
//! caller (so it can be a PSRAM slice; access is sequential), pushes never overwrite queued
//! audio (the producer sees how much was taken and applies back-pressure), and `pop` always
//! fills its output:
//!
//! * at the start of an utterance it holds back until `prebuffer_ms` are queued, so that a
//!   slow start does not stutter;
//! * when the queue runs dry in mid-utterance (underrun) it conceals the gap: the last few
//!   milliseconds are replayed backwards with a falling gain (continuous waveform, no click),
//!   then silence, and playback resumes with a fade-in after re-buffering;
//! * [`Playout::flush`] (barge-in) drops the queue except for a few milliseconds that are faded
//!   out.
//!
//! [`Playout::played`] counts the real samples that left the buffer, which is what a
//! `conversation.item.truncate` needs after an interruption.

use alloc::vec::Vec;

use crate::level::rms;

/// Unity gain in Q15.
const UNITY: i32 = 1 << 15;

/// The sample storage of a [`Playout`]: a slice that is all there from the start (`Vec<i16>`,
/// `&mut [i16]`, `[i16; N]`, … — every `AsRef<[i16]> + AsMut<[i16]>`), or [`Grow`], memory that
/// is written for the first time as the audio arrives (no zeroing of a large buffer before a
/// call). The playout writes its ring in order from the start, so what it has written is
/// always the beginning of the storage, and it reads only what it has written.
pub trait Samples {
    /// Samples it can hold.
    fn capacity(&self) -> usize;
    /// The samples written so far: the first `written().len()` of `capacity()`.
    fn written(&self) -> &[i16];
    fn written_mut(&mut self) -> &mut [i16];
    /// Appends after [`Samples::written`] (no more than `capacity()` in all).
    fn append(&mut self, samples: &[i16]);
}

impl<S: AsRef<[i16]> + AsMut<[i16]>> Samples for S {
    fn capacity(&self) -> usize {
        self.as_ref().len()
    }

    fn written(&self) -> &[i16] {
        self.as_ref()
    }

    fn written_mut(&mut self) -> &mut [i16] {
        self.as_mut()
    }

    fn append(&mut self, _: &[i16]) {
        // (written from the start: the playout never appends to it)
    }
}

/// Storage that is filled as it is first written: a `Vec`'s spare capacity (allocated, not
/// initialised) becomes samples when the playout first writes there. A call's 20 s playout
/// (960 kB of PSRAM, written at about 6.6 MB/s) was zeroed before each call: 145 ms.
pub struct Grow<'a> {
    v: &'a mut Vec<i16>,
    cap: usize,
}

impl<'a> Grow<'a> {
    /// The whole capacity of `v` (what it already holds is the start of the storage).
    pub fn new(v: &'a mut Vec<i16>) -> Self {
        // (`Vec`'s: a `&mut Vec<i16>` is itself `Samples`, whose capacity is its length)
        let cap = Vec::capacity(v);
        Self { v, cap }
    }
}

impl Samples for Grow<'_> {
    fn capacity(&self) -> usize {
        self.cap
    }

    fn written(&self) -> &[i16] {
        self.v
    }

    fn written_mut(&mut self) -> &mut [i16] {
        self.v
    }

    fn append(&mut self, samples: &[i16]) {
        // (within the capacity: no reallocation)
        let n = samples.len().min(self.cap - self.v.len());
        self.v.extend_from_slice(&samples[..n]);
    }
}

/// Settings of a [`Playout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlayoutConfig {
    pub sample_rate: u32,
    /// Audio to collect before an utterance starts playing (and before it resumes after an
    /// underrun).
    pub prebuffer_ms: u16,
    /// Length of fade-in, flush fade-out and underrun concealment.
    pub fade_ms: u16,
}

impl Default for PlayoutConfig {
    fn default() -> Self {
        Self {
            sample_rate: 24_000,
            prebuffer_ms: 80,
            fade_ms: 8,
        }
    }
}

/// The playout buffer. `S` is the sample storage ([`Samples`]): `&mut [i16]`, `Box<[i16]>`,
/// `Vec<i16>`, `[i16; N]`, [`Grow`], ... About 80 bytes of state besides the storage.
///
/// `fade_ms` worth of the storage is reserved while audio plays (the samples just played are
/// kept for concealment), so `free()` can be that much less than `capacity() - len()`.
pub struct Playout<S: Samples> {
    storage: S,
    cap: usize,
    /// Read position.
    head: usize,
    /// Queued samples.
    len: usize,
    /// Played samples behind `head` that are still intact (at most `fade`).
    hist: usize,
    prebuffer: usize,
    fade: usize,
    sample_rate: u32,
    /// False while waiting for the prebuffer.
    playing: bool,
    eos: bool,
    /// Fade-in gain, Q15.
    gain: i32,
    gain_step: i32,
    /// Concealment samples left to play, and the length of the whole tail.
    tail: usize,
    tail_len: usize,
    /// Queued samples of the fade-out after a flush, and its whole length.
    flush_left: usize,
    flush_len: usize,
    played: u64,
    underruns: u32,
    level: u16,
    /// Gain of the duck (see [`Playout::duck`]), Q15, and where it is going.
    duck: i32,
    duck_to: i32,
    duck_step: i32,
}

/// What [`Playout::duck`] leaves of the sound: −12 dB.
pub const DUCK_GAIN: i32 = UNITY / 4;

#[inline]
fn scale(sample: i16, gain_q15: i32) -> i16 {
    ((i32::from(sample) * gain_q15) >> 15) as i16
}

impl<S: Samples> Playout<S> {
    pub fn new(storage: S, cfg: PlayoutConfig) -> Self {
        let cap = storage.capacity();
        let per_ms = |ms: u16| (u64::from(cfg.sample_rate) * u64::from(ms) / 1000) as usize;
        let fade = per_ms(cfg.fade_ms).min(cap / 4).max(1);
        Self {
            storage,
            cap,
            head: 0,
            len: 0,
            hist: 0,
            prebuffer: per_ms(cfg.prebuffer_ms).max(1),
            fade,
            sample_rate: cfg.sample_rate.max(1),
            playing: false,
            eos: false,
            gain: 0,
            gain_step: (UNITY / fade as i32).max(1),
            tail: 0,
            tail_len: 0,
            flush_left: 0,
            flush_len: 0,
            played: 0,
            underruns: 0,
            level: 0,
            duck: UNITY,
            duck_to: UNITY,
            // (10 ms from full to ducked and back)
            duck_step: ((UNITY - DUCK_GAIN) / per_ms(10).max(1) as i32).max(1),
        }
    }

    /// Ducks what is played to [`DUCK_GAIN`] (`true`) or brings it back (`false`), over
    /// 10 ms: a full-duplex call that suspects the caller talks over the bot, until it is sure
    /// (a cut) or not.
    pub fn duck(&mut self, on: bool) {
        self.duck_to = if on { DUCK_GAIN } else { UNITY };
    }

    /// Gives the storage back.
    pub fn into_storage(self) -> S {
        self.storage
    }

    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Queued samples.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Samples [`Playout::push`] would take now.
    pub fn free(&self) -> usize {
        self.cap - self.len - self.hist
    }

    /// Queued audio in milliseconds.
    pub fn queued_ms(&self) -> u32 {
        (self.len as u64 * 1000 / u64::from(self.sample_rate)) as u32
    }

    /// True while real audio is being delivered (not while pre-buffering).
    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Queues samples; returns how many were taken. Queued audio is never overwritten.
    pub fn push(&mut self, samples: &[i16]) -> usize {
        let n = samples.len().min(self.free());
        if n == 0 {
            return 0;
        }
        let start = (self.head + self.len) % self.cap;
        let first = n.min(self.cap - start);
        self.write(start, &samples[..first]);
        self.write(0, &samples[first..n]);
        self.len += n;
        // More audio: whatever was announced as complete is not the end any more.
        self.eos = false;
        n
    }

    /// Writes `samples` at `at` of the ring: over what was written before, and beyond it (the
    /// ring is written in order: `at` is never past what is written, and the ring wraps only
    /// once all of the storage has been written).
    fn write(&mut self, at: usize, samples: &[i16]) {
        let written = self.storage.written().len();
        assert!(at <= written, "the playout writes its storage in order");
        let over = (written - at).min(samples.len());
        self.storage.written_mut()[at..at + over].copy_from_slice(&samples[..over]);
        self.storage.append(&samples[over..]);
    }

    /// The utterance is complete: play what is queued without waiting for the prebuffer, and
    /// do not count the end as an underrun. The next push starts a new utterance.
    pub fn end_of_stream(&mut self) {
        if self.len > 0 || self.playing {
            self.eos = true;
        }
    }

    /// Barge-in: discards the queue. What is playing fades out over `fade_ms` (taken from the
    /// queued audio, so the waveform stays continuous).
    pub fn flush(&mut self) {
        self.eos = false;
        if self.flush_left > 0 {
            // Already fading out: drop what was queued behind the fade.
            self.len = self.flush_left;
        } else if self.playing {
            let keep = self.len.min(self.fade);
            self.len = keep;
            self.flush_left = keep;
            self.flush_len = keep;
            if keep == 0 {
                self.start_tail();
            }
        } else {
            self.len = 0;
        }
    }

    /// Drops everything at once and clears the counters (hang-up).
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
        self.hist = 0;
        self.playing = false;
        self.eos = false;
        self.gain = 0;
        self.tail = 0;
        self.flush_left = 0;
        self.played = 0;
        self.underruns = 0;
        self.level = 0;
        self.duck = UNITY;
        self.duck_to = UNITY;
    }

    fn start_tail(&mut self) {
        self.playing = false;
        self.gain = 0;
        self.tail_len = self.hist.min(self.fade);
        self.tail = self.tail_len;
        if self.tail == 0 {
            self.hist = 0;
        }
    }

    /// Fills all of `out` and returns the number of real samples in it (they come first; the
    /// rest is concealment or silence).
    pub fn pop(&mut self, out: &mut [i16]) -> usize {
        let cap = self.cap;
        let mut o = 0;
        let mut real = 0;
        while o < out.len() {
            if self.flush_left > 0 {
                // On top of a fade-in that may still be running.
                let g = (i64::from(self.gain.clamp(0, UNITY)) * self.flush_left as i64
                    / self.flush_len as i64) as i32;
                out[o] = scale(self.storage.written()[self.head], g);
                self.head = (self.head + 1) % cap;
                self.len -= 1;
                self.flush_left -= 1;
                o += 1;
                real += 1;
                if self.flush_left == 0 {
                    // Faded to silence: nothing to conceal.
                    self.playing = false;
                    self.gain = 0;
                    self.hist = 0;
                    self.tail = 0;
                }
                continue;
            }
            if self.playing {
                if self.len == 0 {
                    if !self.eos {
                        self.underruns += 1;
                    }
                    self.eos = false;
                    self.start_tail();
                    continue;
                }
                let n = (out.len() - o).min(self.len).min(cap - self.head);
                let src = &self.storage.written()[self.head..self.head + n];
                if self.gain >= UNITY {
                    out[o..o + n].copy_from_slice(src);
                } else {
                    for (dst, s) in out[o..o + n].iter_mut().zip(src) {
                        *dst = scale(*s, self.gain);
                        self.gain = (self.gain + self.gain_step).min(UNITY);
                    }
                }
                self.head = (self.head + n) % cap;
                self.len -= n;
                self.hist = (self.hist + n).min(self.fade);
                o += n;
                real += n;
                continue;
            }
            if self.tail > 0 {
                // The history read backwards from the last played sample, fading out.
                let k = self.tail_len - self.tail;
                let idx = (self.head + cap - 1 - k) % cap;
                let g = (i64::from(UNITY) * self.tail as i64 / self.tail_len as i64) as i32;
                out[o] = scale(self.storage.written()[idx], g);
                self.tail -= 1;
                o += 1;
                if self.tail == 0 {
                    self.hist = 0;
                }
                continue;
            }
            if self.len > 0 && (self.len >= self.prebuffer || self.eos || self.free() == 0) {
                self.playing = true;
                self.gain = 0;
                self.hist = 0;
                continue;
            }
            out[o..].fill(0);
            break;
        }
        if self.duck != UNITY || self.duck_to != UNITY {
            for s in out.iter_mut() {
                self.duck = if self.duck < self.duck_to {
                    (self.duck + self.duck_step).min(self.duck_to)
                } else {
                    (self.duck - self.duck_step).max(self.duck_to)
                };
                *s = scale(*s, self.duck);
            }
        }
        self.played += real as u64;
        self.level = rms(out);
        real
    }

    /// Real samples delivered by `pop` since the last [`Playout::reset_played`].
    pub fn played(&self) -> u64 {
        self.played
    }

    /// The same in milliseconds.
    pub fn played_ms(&self) -> u64 {
        self.played * 1000 / u64::from(self.sample_rate)
    }

    pub fn reset_played(&mut self) {
        self.played = 0;
    }

    /// Nothing queued, nothing playing and no fade tail pending: the speaker is silent.
    pub fn is_idle(&self) -> bool {
        self.len == 0 && self.tail == 0 && !self.playing
    }

    /// Times the queue ran dry in mid-utterance.
    pub fn underruns(&self) -> u32 {
        self.underruns
    }

    /// RMS of the block most recently returned by `pop`: what the speaker is emitting now.
    pub fn level(&self) -> u16 {
        self.level
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::boxed::Box;
    use std::vec;
    use std::vec::Vec;

    fn cfg() -> PlayoutConfig {
        PlayoutConfig {
            sample_rate: 8000,
            prebuffer_ms: 20,
            fade_ms: 2,
        } // 160 and 16 samples
    }

    fn ramp(from: i16, n: usize) -> Vec<i16> {
        (0..n).map(|i| from + i as i16).collect()
    }

    fn max_step(x: &[i16]) -> i32 {
        x.windows(2)
            .map(|w| (i32::from(w[1]) - i32::from(w[0])).abs())
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn holds_back_until_the_prebuffer_then_plays_everything_in_order() {
        let mut p = Playout::new(vec![0i16; 1000], cfg());
        assert!(p.is_idle());
        assert_eq!(p.push(&ramp(1000, 100)), 100);
        let mut out = [1i16; 50];
        assert_eq!(p.pop(&mut out), 0, "below the prebuffer");
        assert_eq!(out, [0; 50]);
        assert!(!p.is_idle() && !p.is_playing());
        assert_eq!(p.push(&ramp(1100, 100)), 100);
        let mut all = Vec::new();
        for _ in 0..4 {
            assert_eq!(p.pop(&mut out), 50);
            all.extend_from_slice(&out);
        }
        // After the 16-sample fade-in the samples are exact.
        assert_eq!(&all[16..], &ramp(1016, 184)[..]);
        assert!(all[0] == 0 && all.windows(2).take(16).all(|w| w[0] <= w[1]));
        assert_eq!((p.played(), p.played_ms(), p.len()), (200, 25, 0));
        assert_eq!(p.level(), rms(&out));
    }

    #[test]
    fn bounded_and_never_overwrites() {
        let mut p = Playout::new(
            [0i16; 64],
            PlayoutConfig {
                sample_rate: 8000,
                prebuffer_ms: 1,
                fade_ms: 1,
            },
        );
        assert_eq!(p.capacity(), 64);
        assert_eq!(p.push(&ramp(0, 100)), 64);
        assert_eq!((p.free(), p.push(&[7; 10])), (0, 0));
        let mut out = [0i16; 40];
        assert_eq!(p.pop(&mut out), 40);
        // 8 samples of history are reserved for concealment.
        assert_eq!(p.free(), 40 - 8);
        assert_eq!(p.push(&ramp(64, 100)), 32);
        let mut rest = [0i16; 56];
        assert_eq!(p.pop(&mut rest), 56);
        assert_eq!(
            &rest[..],
            &ramp(40, 56)[..],
            "wrapped contents are in order"
        );
    }

    #[test]
    fn end_of_stream_plays_short_clips_and_is_not_an_underrun() {
        let mut p = Playout::new(Box::<[i16]>::from(vec![0i16; 500]), cfg());
        p.push(&[1000; 50]);
        let mut out = [0i16; 40];
        assert_eq!(p.pop(&mut out), 0);
        p.end_of_stream();
        assert_eq!(p.pop(&mut out), 40);
        assert_eq!(p.pop(&mut out), 10);
        assert_eq!(p.underruns(), 0);
        // The tail after the end is a fade-out, then silence.
        assert!(
            out[10..26].windows(2).all(|w| w[0] >= w[1]) && out[10] > 900 && out[25] < 100,
            "{:?}",
            &out[..30]
        );
        assert!(out[26..].iter().all(|s| *s == 0));
        assert!(p.is_idle());
        // The next utterance pre-buffers again.
        p.push(&[1000; 50]);
        assert_eq!(p.pop(&mut out), 0);
        // end_of_stream with nothing queued is a no-op.
        let mut q = Playout::new(vec![0i16; 500], cfg());
        q.end_of_stream();
        q.push(&[5; 10]);
        assert_eq!(q.pop(&mut out), 0);
    }

    #[test]
    fn underrun_is_concealed_without_a_click_and_resumes_with_a_fade_in() {
        let mut p = Playout::new(vec![0i16; 2000], cfg());
        // A 500 Hz sine: steps of at most ~3900 between samples at amplitude 10000.
        let sine: Vec<i16> = (0..400)
            .map(|i| (10_000.0 * (i as f64 * std::f64::consts::TAU / 16.0).sin()) as i16)
            .collect();
        let natural = max_step(&sine);
        p.push(&sine[..200]);
        let mut out = vec![0i16; 300];
        assert_eq!(p.pop(&mut out), 200);
        assert_eq!(p.underruns(), 1);
        assert!(
            max_step(&out) <= natural,
            "concealment tail is continuous: {} vs {natural}",
            max_step(&out)
        );
        assert!(
            out[200..216].iter().any(|s| s.abs() > 1000),
            "the tail is audible, not a hard cut"
        );
        assert!(out[216..].iter().all(|s| *s == 0));
        assert!(p.is_idle());
        // Resume: re-buffer, fade in.
        p.push(&sine[200..300]);
        assert_eq!(p.pop(&mut out[..100]), 0, "re-buffering");
        p.push(&sine[300..]);
        assert_eq!(p.pop(&mut out[..200]), 200);
        assert_eq!(out[0], 0);
        assert!(max_step(&out[..200]) <= natural);
        assert_eq!(&out[16..200], &sine[216..400]);
        assert_eq!(p.played(), 400);
        p.reset_played();
        assert_eq!(p.played(), 0);
    }

    #[test]
    fn a_duck_is_reversible_and_smooth() {
        let mut p = Playout::new(
            vec![0i16; 4800],
            PlayoutConfig {
                sample_rate: 24_000,
                prebuffer_ms: 0,
                ..PlayoutConfig::default()
            },
        );
        p.push(&[8000; 4800 - 200]);
        let mut out = [0i16; 480];
        p.pop(&mut out);
        assert_eq!(out[479], 8000);
        p.duck(true);
        p.pop(&mut out);
        // (10 ms ramp, no step larger than the ramp's)
        assert!(out.windows(2).all(|w| (w[0] - w[1]).abs() <= 30));
        assert_eq!(out[479], 2000);
        p.duck(false);
        p.pop(&mut out);
        assert_eq!(out[479], 8000);
        assert_eq!(p.played(), 3 * 480);
    }

    #[test]
    fn flush_fades_out_and_drops_the_rest() {
        let mut p = Playout::new(vec![0i16; 2000], cfg());
        p.push(&[8000; 1000]);
        let mut out = [0i16; 100];
        p.pop(&mut out);
        assert_eq!(out[99], 8000);
        p.flush();
        assert_eq!(p.len(), 16);
        assert_eq!(p.pop(&mut out), 16);
        assert!(out[0] <= 8000 && out[0] > 7000 && out[15] < 600);
        assert!(out[..16].windows(2).all(|w| w[0] > w[1]));
        assert!(out[16..].iter().all(|s| *s == 0));
        assert!(p.is_idle());
        assert_eq!(p.underruns(), 0);
        assert_eq!(p.played(), 116);
        // Audio pushed during the fade-out belongs to the next utterance and survives.
        p.push(&[8000; 400]);
        p.pop(&mut out);
        p.flush();
        p.push(&[-5000; 300]);
        let mut big = [0i16; 400];
        let real = p.pop(&mut big);
        assert_eq!(real, 316);
        assert!(big[16..316].iter().skip(16).all(|s| *s == -5000));
        // A flush while pre-buffering just empties the queue.
        let mut q = Playout::new(vec![0i16; 500], cfg());
        q.push(&[1; 100]);
        q.flush();
        assert!(q.is_idle() && q.is_empty());
        // clear() resets the counters too.
        p.clear();
        assert_eq!((p.played(), p.len(), p.free()), (0, 0, 2000));
    }

    #[test]
    fn random_traffic_keeps_the_order_and_the_accounting() {
        let mut p = Playout::new(
            vec![0i16; 777],
            PlayoutConfig {
                sample_rate: 8000,
                prebuffer_ms: 5,
                fade_ms: 1,
            },
        );
        let mut x: u32 = 99;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let mut sent = 0u32;
        let mut expect = 0u32; // next real sample value expected, when the gain is unity
        let mut out = vec![0i16; 300];
        for _ in 0..5000 {
            let n = (next() % 200) as usize;
            let block: Vec<i16> = (0..n)
                .map(|i| ((sent + i as u32) % 20_000) as i16 + 1)
                .collect();
            sent += p.push(&block) as u32;
            let m = (next() % 250) as usize;
            let real = p.pop(&mut out[..m]);
            assert!(real <= m);
            for s in &out[..real] {
                let want = (expect % 20_000) as i16 + 1;
                // Fade-ins scale a sample down but never invent one.
                assert!(*s <= want && *s >= 0, "{s} vs {want}");
                expect += 1;
            }
            assert_eq!(p.played(), u64::from(expect));
            assert!(p.len() + p.free() <= p.capacity());
        }
        assert_eq!(sent as usize, expect as usize + p.len());
    }

    #[test]
    fn storage_written_as_it_fills_plays_like_a_zeroed_one() {
        // The same random traffic (pushes, pops, flushes, ends, a clear) through a zeroed
        // buffer and through `Grow` over a Vec's uninitialised capacity: the same output,
        // and the Vec is filled in place (never reallocated, never beyond its capacity).
        let c = PlayoutConfig {
            sample_rate: 8000,
            prebuffer_ms: 5,
            fade_ms: 2,
        };
        let mut zeroed = Playout::new(vec![0i16; 500], c);
        let mut v: Vec<i16> = Vec::with_capacity(500);
        let at = v.as_ptr();
        let cap = v.capacity();
        let mut lazy = Playout::new(Grow::new(&mut v), c);
        assert_eq!(lazy.capacity(), cap);
        let mut x: u32 = 7;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let (mut a, mut b) = (vec![0i16; 200], vec![0i16; 200]);
        for i in 0..4000u32 {
            let block: Vec<i16> = (0..next() % 120).map(|k| (i * 7 + k) as i16).collect();
            assert_eq!(zeroed.push(&block), lazy.push(&block));
            let m = (next() % 200) as usize;
            assert_eq!(zeroed.pop(&mut a[..m]), lazy.pop(&mut b[..m]));
            assert_eq!(a[..m], b[..m]);
            match next() % 50 {
                0 => (zeroed.flush(), lazy.flush()),
                1 => (zeroed.end_of_stream(), lazy.end_of_stream()),
                2 if i < 50 => (zeroed.clear(), lazy.clear()),
                _ => ((), ()),
            };
        }
        let _ = lazy.into_storage();
        assert_eq!((v.as_ptr(), v.capacity(), v.len()), (at, cap, cap));
    }

    #[test]
    fn empty_storage_is_harmless() {
        let mut p = Playout::new([0i16; 0], PlayoutConfig::default());
        assert_eq!(p.push(&[1, 2, 3]), 0);
        let mut out = [5i16; 8];
        assert_eq!(p.pop(&mut out), 0);
        assert_eq!(out, [0; 8]);
        p.flush();
        p.end_of_stream();
        assert!(p.is_idle());
    }
}

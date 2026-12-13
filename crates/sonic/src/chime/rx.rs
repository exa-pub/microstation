//! Streaming receiver: 16 kHz PCM → frame bytes.
//!
//! Processing is organised around a ring buffer of the last 9216 samples (576 ms).
//!
//! 1. **Acquisition** (always running, once per 10 ms hop): Goertzel energies of the 12
//!    notes over a 20 ms Hann window form a small spectrogram; the melody's time/frequency
//!    pattern is matched against it with a clipped per-symbol contrast metric (CFAR-like,
//!    gain independent).
//! 2. **Refinement** (once per detection, on the buffered melody): the sample-clock offset
//!    is found by a grid search over frequency scalings, the moment the notes are struck by
//!    a grid search over shifts; then every note's level and background are measured, the
//!    detection is double-checked, and the ring a note leaves in the next symbol is
//!    measured. A detection made while the data of another frame is being received only
//!    takes over once its header has decoded.
//! 3. **Demodulation** (once per symbol): 12 Goertzel filters over a 56 ms Hann window
//!    that starts just after the notes are struck. Each note gets a log-likelihood that it
//!    sounds (a Rice/Rayleigh test with that note's own level and background), and the best
//!    valid pair wins. The ring of earlier notes counts as background: for the previous
//!    symbol's notes a per-note fraction of their energy then, for the others a fraction of
//!    their energy in the 20 ms before the strike. Levels, backgrounds and ring factors are
//!    tracked from the decisions, weighted by how sure each is; a sudden change of the whole
//!    sound's level is followed at once. An onset detector on the struck notes tracks the
//!    symbol clock (and, looking up to 30 ms back, finds the strikes again after samples
//!    were lost).
//! 4. **Decoding**: header by exhaustive soft search; data by errors-and-erasures
//!    Reed-Solomon over GF(64), per interleaved code word, with successive erasure of the
//!    least reliable symbols; a failed frame is kept and combined with the next attempt of
//!    the same length ("replay" diversity).

use alloc::boxed::Box;
use alloc::vec;
use libm::{cosf, expf, log10f, logf, sqrtf};

use super::{
    codewords, coded_position, data_symbols, header_symbols, pair_value, parity_symbols, whiten, words_data,
    BITS_PER_SYM, HEADER_SYMS, MAX_CODED, MAX_CODEWORD_LEN, MAX_PAYLOAD, NOTE_HZ, N_NOTES, PAIRS, PREAMBLE,
    PREAMBLE_SYMS, SYM_LEN,
};
use crate::modem::{FrameInfo, Modem, RxPhase, RxStatus};
use crate::rs::{self, Gf64};
use crate::Frame;

/// Ring buffer of the last 576 ms: the whole melody plus the search margins (a detection
/// needs 8510 samples of history).
const RING: usize = 9216;

/// Acquisition hop (10 ms) and window (20 ms).
const HOP: usize = SYM_LEN / 6;
const ACQ_WIN: usize = 2 * HOP;
const ACQ_ROWS: usize = 64;
/// Spectrogram rows (after a symbol's first row) a symbol's cell sums.
const ACQ_CELL: core::ops::RangeInclusive<u64> = 1..=3;
/// Offset (in rows) of the last spectrogram row used by a preamble hypothesis.
const ACQ_SPAN: u64 = 6 * (PREAMBLE_SYMS as u64 - 1) + 3;
/// A single symbol contributes at most this much contrast.
const ACQ_CAP: f32 = 4.0;
/// Detection threshold on the mean clipped contrast (at least 4 of the 8 notes must be
/// clean).
const ACQ_THRESHOLD: f32 = 2.0;
/// Absolute per-row energy floor (≈ quantisation noise) so digital silence is quiet.
const ACQ_FLOOR: f32 = 1e-7;
/// Smoothing of the per-note background level used to whiten the spectrogram.
const ACQ_NF_ALPHA: f32 = 1.0 / 32.0;
/// Rows to skip after a detection fired.
const ACQ_HOLDOFF: u8 = 8;

/// Demodulation window (56 ms, Hann) and its start after the notes are struck.
const DEMOD_WIN: usize = 896;
const DEMOD_OFF: i64 = 32;

/// Clock-offset search: ±0.8 % in 0.1 % steps.
const EPS_STEPS: usize = 17;
const EPS_STEP: f32 = 0.001;
/// Timing search: ±240 samples in steps of 40, then ±30 in steps of 10.
const TIMING_STEPS: usize = 13;
const TIMING_STEP: i64 = 40;
const FINE_STEPS: usize = 7;
const FINE_STEP: i64 = 10;
/// Minimum mean clipped note-to-noise ratio of the melody after refinement.
const REFINE_THRESHOLD: f32 = 4.0;
const REFINE_CAP: f32 = 8.0;
/// Minimum number of melody notes, of 8, that stand out of their background more than
/// every other note does.
const REFINE_MIN_DOMINANT: usize = 6;
/// Absolute per-note noise floor (Hann-768 energy of ~0.3 LSB of noise).
const NOISE_ABS_FLOOR: f32 = 3e-8;

/// Onset detector: a note's energy in the 20 ms after a moment minus its energy in the
/// 20 ms before. It peaks where the note is struck, also in a reverberant room (the room
/// only adds energy after the direct sound).
const ONSET_WIN: usize = 320;
/// Symbol clock tracking: the onset detector at the expected moment and this many samples
/// before and after it, and the peak of the parabola through the three.
const EL_SHIFT: i64 = 24;
/// Lost samples: the largest jump of the symbol clock looked for, the smallest taken, how much
/// stronger the onset must be there than where the clock expects it, and in how many symbols in
/// a row.
const SLIP_MAX: i64 = 480;
const SLIP_MIN: i64 = 96;
const SLIP_RATIO: f32 = 3.0;
const SLIP_COUNT: u8 = 3;
/// Timing loop gain (fraction of the measured error corrected per symbol).
const LOOP_GAIN: f32 = 0.2;
/// Largest timing correction per symbol, in samples.
const LOOP_MAX_STEP: f32 = 12.0;
/// Tracking of the notes' levels and backgrounds, and of the ring (per symbol).
const SIG_ALPHA: f32 = 1.0 / 4.0;
const NOISE_ALPHA: f32 = 1.0 / 16.0;
const RING_ALPHA: f32 = 1.0 / 4.0;
/// How much weaker than its tracked level a note may sound (see `note_llr`).
const SIG_SPAN: f32 = 2.0;
/// Bounds of a symbol's level relative to the notes' tracked levels.
const GAIN_MIN: f32 = 1.0 / 256.0;
const GAIN_MAX: f32 = 64.0;
/// Bounds of the ring estimate (energy fraction of a note left in the next window).
const RING_MAX: f32 = 4.0;
/// Tracking and bound of the room's tail factor.
const TAIL_ALPHA: f32 = 1.0 / 16.0;
const TAIL_MAX: f32 = 8.0;

/// A failed frame is combined with a newer one only if it is younger than this.
const COMBINE_MAX_AGE: u64 = 60 * 16_000;
/// Minimum number of header notes (of 12) whose hard decision must agree with the chosen
/// length: when few / many lengths are allowed.
const HEADER_MIN_MATCH_FEW: usize = 7;
const HEADER_MIN_MATCH_MANY: usize = 8;
/// Reliability scale: LLR margin per unit of the stored reliability byte.
const REL_SCALE: f32 = 8.0;

const Q: i64 = 1 << 16;

#[cfg(feature = "trace")]
macro_rules! trace {
    ($($t:tt)*) => { std::eprintln!($($t)*) };
}
#[cfg(not(feature = "trace"))]
macro_rules! trace {
    ($($t:tt)*) => {};
}

/// State of one frame reception.
#[derive(Clone)]
struct Rx {
    /// Moment the next symbol is struck, absolute sample index in Q16.
    t: i64,
    /// Nominal symbol period in Q16.
    step: i64,
    /// Next symbol index (0 = first header symbol).
    n: usize,
    /// Total symbols in the frame (header + coded), 0 until the header is decoded.
    total: usize,
    /// Payload length (valid once `total != 0`).
    len: usize,
    m1_sum: f32,
    conf_sum: f32,
    /// Frequency scale (clock offset) estimated from the preamble.
    gamma: f32,
    /// Goertzel coefficients of all notes for `gamma`.
    coef: [f32; N_NOTES],
    /// Energy of a data note, per note.
    sig: [f32; N_NOTES],
    /// Background energy per note.
    noise: [f32; N_NOTES],
    /// Energies of the previous symbol.
    prev: [f32; N_NOTES],
    /// Notes of the previous symbol.
    prev_pair: (u8, u8),
    /// Per note, the fraction of its energy that rings on into the next symbol's window
    /// (the room's reverberation differs from note to note as much as its direct sound).
    ring: [f32; N_NOTES],
    /// How much of a note's ring just before a symbol is struck (energy in the last 20 ms
    /// of the previous symbol) is left in the symbol's window, for the notes that were not
    /// struck in the previous symbol (their ring is the room's, from earlier symbols).
    tail: f32,
    /// The level of the last symbol relative to the notes' tracked levels.
    gain: f32,
    /// A jump of the symbol clock that the last symbols saw (samples the audio driver lost
    /// make the strikes come early), samples (0 if none), and how many symbols in a row.
    slip: (i64, u8),
}

enum Step {
    /// Symbol consumed, frame continues.
    Continue,
    /// The last header symbol was consumed and the header is valid.
    HeaderOk,
    /// The header is invalid: drop this reception.
    HeaderBad,
    /// Last symbol consumed: decode the frame.
    Done,
}

/// The streaming receiver (see the [chime documentation](crate::chime) for the signal format).
///
/// All working memory (~31 KB) is allocated once in [`Receiver::new`];
/// [`Receiver::push`] does not allocate.
pub struct Receiver {
    ring: Box<[i16]>,
    pos: u64,
    /// `pos % RING`.
    wr: usize,
    hop_left: usize,
    scratch: Box<[f32]>,
    hann_acq: Box<[f32]>,
    hann_demod: Box<[f32]>,
    acq: Box<[f32]>,
    acq_coef: [f32; N_NOTES],
    acq_nf: [f32; N_NOTES],
    cand: Option<(f32, u64, u8)>,
    holdoff: u8,
    /// The frame being received.
    rx: Option<Rx>,
    /// A newly detected preamble while `rx` is already receiving data: it
    /// replaces `rx` only once its header has been verified, so a spurious
    /// detection cannot destroy a good frame.
    pending: Option<Rx>,
    /// Per header symbol, the 12 notes' log-likelihoods.
    hdr: [[f32; N_NOTES]; HEADER_SYMS],
    vals: Box<[u8]>,
    rel: Box<[u8]>,
    prev_vals: Box<[u8]>,
    prev_rel: Box<[u8]>,
    prev_n: usize,
    prev_pos: u64,
    allowed: [u64; 2],
    // meters
    blk_sq: u64,
    blk_peak: u32,
    level: f32,
    clip_hold: u8,
    snr_db: f32,
    quality: u8,
    detections: u32,
    syncs: u32,
    frames_ok: u32,
    frames_failed: u32,
    last: Option<FrameInfo>,
}

#[inline]
fn goertzel(x: &[f32], coef: f32) -> f32 {
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    for &v in x {
        let s0 = v + coef * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    s1 * s1 + s2 * s2 - coef * s1 * s2
}

/// Goertzel coefficient `2·cos(ω)` for note `k` with frequency scale `gamma`.
#[inline]
fn note_coef(k: usize, gamma: f32) -> f32 {
    let w = 2.0 * core::f32::consts::PI * NOTE_HZ[k] * gamma / super::SAMPLE_RATE as f32;
    2.0 * cosf(w)
}

/// `ln I₀(x)` (Abramowitz & Stegun 9.8.1/9.8.2), x ≥ 0.
fn ln_i0(x: f32) -> f32 {
    if x < 3.75 {
        let t = x * (1.0 / 3.75);
        let t2 = t * t;
        let p = 1.0
            + t2 * (3.515_623
                + t2 * (3.089_942 + t2 * (1.206_749 + t2 * (0.265_973 + t2 * (0.036_077 + t2 * 0.004_581)))));
        logf(p)
    } else {
        let u = 3.75 / x;
        let p = 0.398_942_3
            + u * (0.013_285_92
                + u * (0.002_253_19
                    + u * (-0.001_575_65
                        + u * (0.009_162_81
                            + u * (-0.020_577_06 + u * (0.026_355_37 + u * (-0.016_476_33 + u * 0.003_923_77)))))));
        x - 0.5 * logf(x) + logf(p)
    }
}

/// Index of the maximum and a parabolic sub-step offset in `[-0.5, 0.5]`.
fn peak_interp(v: &[f32]) -> (usize, f32) {
    let mut best = 0;
    for i in 1..v.len() {
        if v[i] > v[best] {
            best = i;
        }
    }
    if best == 0 || best + 1 == v.len() {
        return (best, 0.0);
    }
    let (a, b, c) = (v[best - 1], v[best], v[best + 1]);
    let den = a - 2.0 * b + c;
    if den >= 0.0 {
        return (best, 0.0);
    }
    let frac = 0.5 * (a - c) / den;
    (best, frac.clamp(-0.5, 0.5))
}

/// Median of a small slice (sorts it in place).
fn median(v: &mut [f32]) -> f32 {
    for i in 1..v.len() {
        let x = v[i];
        let mut j = i;
        while j > 0 && v[j - 1] > x {
            v[j] = v[j - 1];
            j -= 1;
        }
        v[j] = x;
    }
    v[v.len() / 2]
}

fn hann(n: usize, scale: f32) -> Box<[f32]> {
    let mut w = vec![0.0f32; n].into_boxed_slice();
    for (i, v) in w.iter_mut().enumerate() {
        let x = 2.0 * core::f32::consts::PI * (i as f32 + 0.5) / n as f32;
        *v = scale * (0.5 - 0.5 * cosf(x));
    }
    w
}

/// Log-likelihood ratio that a note sounds, given the measured energy `e`, the background
/// `nf` and the note's expected energy `sig` (Rice against Rayleigh). The note's energy is
/// taken as known only up to a factor [`SIG_SPAN`] below `sig` (the most likely value in
/// that range): a note the room or the loudspeaker makes much weaker than its tracked level
/// still counts when it stands out of its background.
#[inline]
fn note_llr(e: f32, sig: f32, nf: f32) -> f32 {
    let s = (e - nf).clamp(sig * (1.0 / SIG_SPAN), sig);
    ln_i0(2.0 * sqrtf(e * s) / nf) - s / nf
}

/// The best valid pair of notes for the log-likelihoods `llr`, its margin over the second
/// best valid pair, and every note's posterior probability of sounding (from the valid pairs
/// of the four most likely notes).
fn best_pair(llr: &[f32; N_NOTES]) -> ((usize, usize), f32, [f32; N_NOTES]) {
    // the four most likely notes hold the best valid pairs
    let mut top = [0usize; 4];
    for k in 0..N_NOTES {
        let mut j = k.min(4);
        while j > 0 && llr[top[j - 1]] < llr[k] {
            if j < 4 {
                top[j] = top[j - 1];
            }
            j -= 1;
        }
        if j < 4 {
            top[j] = k;
        }
    }
    let mut pairs = [((0usize, 0usize), f32::NEG_INFINITY); 6];
    let mut np = 0;
    let mut best = 0;
    for i in 0..4 {
        for j in i + 1..4 {
            let (a, b) = if top[i] < top[j] { (top[i], top[j]) } else { (top[j], top[i]) };
            if pair_value(a, b).is_none() {
                continue;
            }
            pairs[np] = ((a, b), llr[a] + llr[b]);
            if pairs[np].1 > pairs[best].1 {
                best = np;
            }
            np += 1;
        }
    }
    let mut second = f32::NEG_INFINITY;
    let mut post = [0.0f32; N_NOTES];
    let mut total = 0.0f32;
    for (i, &((a, b), m)) in pairs[..np].iter().enumerate() {
        if i != best && m > second {
            second = m;
        }
        let w = expf((m - pairs[best].1).max(-30.0));
        post[a] += w;
        post[b] += w;
        total += w;
    }
    for p in post.iter_mut() {
        *p /= total;
    }
    (pairs[best].0, pairs[best].1 - second, post)
}

impl Default for Receiver {
    fn default() -> Self {
        Self::new()
    }
}

impl Receiver {
    /// Create a receiver (allocates its buffers, ~31 KB).
    pub fn new() -> Self {
        let mut acq_coef = [0.0f32; N_NOTES];
        for (k, c) in acq_coef.iter_mut().enumerate() {
            *c = note_coef(k, 1.0);
        }
        Self {
            ring: vec![0i16; RING].into_boxed_slice(),
            pos: 0,
            wr: 0,
            hop_left: HOP,
            scratch: vec![0.0f32; DEMOD_WIN].into_boxed_slice(),
            hann_acq: hann(ACQ_WIN, 1.0 / 32768.0),
            hann_demod: hann(DEMOD_WIN, 1.0 / 32768.0),
            acq: vec![0.0f32; ACQ_ROWS * N_NOTES].into_boxed_slice(),
            acq_coef,
            acq_nf: [0.0; N_NOTES],
            cand: None,
            holdoff: 0,
            rx: None,
            pending: None,
            hdr: [[0.0; N_NOTES]; HEADER_SYMS],
            vals: vec![0u8; MAX_CODED].into_boxed_slice(),
            rel: vec![0u8; MAX_CODED].into_boxed_slice(),
            prev_vals: vec![0u8; MAX_CODED].into_boxed_slice(),
            prev_rel: vec![0u8; MAX_CODED].into_boxed_slice(),
            prev_n: 0,
            prev_pos: 0,
            allowed: [!1, !0],
            blk_sq: 0,
            blk_peak: 0,
            level: 0.0,
            clip_hold: 0,
            snr_db: 0.0,
            quality: 0,
            detections: 0,
            syncs: 0,
            frames_ok: 0,
            frames_failed: 0,
            last: None,
        }
    }

    /// Restrict the payload lengths the receiver accepts (e.g.
    /// [`crate::crypto::FRAME_LENS`]). A shorter list makes header decoding
    /// more robust and false starts rarer. An empty list allows every length.
    pub fn set_allowed_lengths(&mut self, lens: &[u8]) {
        if lens.is_empty() {
            self.allowed = [!1, !0];
            return;
        }
        self.allowed = [0, 0];
        for &l in lens {
            if l >= 1 && l as usize <= MAX_PAYLOAD {
                self.allowed[(l >> 6) as usize] |= 1 << (l & 63);
            }
        }
    }

    fn is_allowed(&self, len: usize) -> bool {
        (1..=MAX_PAYLOAD).contains(&len) && self.allowed[len >> 6] >> (len & 63) & 1 != 0
    }

    /// Forget everything (buffered audio, partial frames, counters).
    pub fn reset(&mut self) {
        let allowed = self.allowed;
        self.ring.fill(0);
        self.acq.fill(0.0);
        self.acq_nf = [0.0; N_NOTES];
        self.pos = 0;
        self.wr = 0;
        self.hop_left = HOP;
        self.cand = None;
        self.holdoff = 0;
        self.rx = None;
        self.pending = None;
        self.prev_n = 0;
        self.blk_sq = 0;
        self.blk_peak = 0;
        self.level = 0.0;
        self.clip_hold = 0;
        self.snr_db = 0.0;
        self.quality = 0;
        self.detections = 0;
        self.syncs = 0;
        self.frames_ok = 0;
        self.frames_failed = 0;
        self.last = None;
        self.allowed = allowed;
    }

    /// Feed 16 kHz mono PCM (any chunk size). Returns a frame when one has
    /// been decoded inside this chunk.
    pub fn push(&mut self, pcm: &[i16]) -> Option<Frame> {
        let mut out = None;
        for &s in pcm {
            self.ring[self.wr] = s;
            self.wr += 1;
            if self.wr == RING {
                self.wr = 0;
            }
            self.pos += 1;
            let a = (s as i32).unsigned_abs();
            self.blk_sq += (a * a) as u64;
            if a > self.blk_peak {
                self.blk_peak = a;
            }
            self.hop_left -= 1;
            if self.hop_left == 0 {
                self.hop_left = HOP;
                if let Some(f) = self.on_hop() {
                    out = Some(f);
                }
            }
        }
        out
    }

    /// Meter values for the UI.
    pub fn status(&self) -> RxStatus {
        let (phase, progress) = match &self.rx {
            None => (RxPhase::Searching, 0.0),
            Some(rx) if rx.total == 0 => (RxPhase::Header, 0.0),
            Some(rx) => (RxPhase::Receiving, rx.n as f32 / rx.total as f32),
        };
        let (snr_db, quality) = match &self.rx {
            Some(rx) if rx.n > 0 => Self::quality_of(rx),
            _ => (self.snr_db, self.quality),
        };
        RxStatus {
            phase,
            progress,
            level_dbfs: 10.0 * log10f(self.level / (32768.0 * 32768.0) + 1e-10),
            clipping: self.clip_hold > 0,
            snr_db,
            quality,
            detections: self.detections,
            syncs: self.syncs,
            frames_ok: self.frames_ok,
            frames_failed: self.frames_failed,
        }
    }

    /// A frame is being received (preamble found).
    pub(crate) fn locked(&self) -> bool {
        self.rx.is_some()
    }

    /// Diagnostics of the last decoded frame.
    pub fn last_frame_info(&self) -> Option<FrameInfo> {
        self.last
    }

    /// Total number of samples consumed so far.
    pub fn samples_seen(&self) -> u64 {
        self.pos
    }

    fn quality_of(rx: &Rx) -> (f32, u8) {
        let n = (2 * rx.n.max(1)) as f32;
        let snr_db = (10.0 * log10f(rx.m1_sum / n + 1e-6)).min(60.0);
        let q = (rx.conf_sum / rx.n.max(1) as f32 * 100.0).clamp(0.0, 100.0);
        (snr_db, q as u8)
    }

    // ---------------------------------------------------------------- helpers

    /// The part of `[start, start + len)` that is in the ring: `(first index into the
    /// window, ring index of it, count)`.
    fn span(&self, start: i64, len: usize) -> (usize, usize, usize) {
        let oldest = (self.pos as i64 - RING as i64).max(0);
        let newest = self.pos as i64;
        let a = start.max(oldest);
        let b = (start + len as i64).min(newest);
        if b <= a {
            return (0, 0, 0);
        }
        // ring index of absolute sample `a`: `wr` is the index of `pos`
        let back = (newest - a) as usize;
        let idx = (self.wr + RING - back % RING) % RING;
        ((a - start) as usize, idx, (b - a) as usize)
    }

    /// Copy `DEMOD_WIN` samples starting at absolute index `start` into `scratch`,
    /// multiplied by the demodulation window. Samples outside the ring's history read as
    /// zero.
    fn load_windowed(&mut self, start: i64) {
        let (off, mut idx, cnt) = self.span(start, DEMOD_WIN);
        self.scratch.fill(0.0);
        for j in off..off + cnt {
            self.scratch[j] = self.ring[idx] as f32 * self.hann_demod[j];
            idx += 1;
            if idx == RING {
                idx = 0;
            }
        }
    }

    /// Goertzel energy of `len` unwindowed samples from absolute index `start` (full scale = 1).
    fn energy_raw(&self, start: i64, len: usize, coef: f32) -> f32 {
        let (_, mut idx, cnt) = self.span(start, len);
        let mut s1 = 0.0f32;
        let mut s2 = 0.0f32;
        for _ in 0..cnt {
            let s0 = self.ring[idx] as f32 + coef * s1 - s2;
            s2 = s1;
            s1 = s0;
            idx += 1;
            if idx == RING {
                idx = 0;
            }
        }
        (s1 * s1 + s2 * s2 - coef * s1 * s2) * (1.0 / (32768.0 * 32768.0))
    }

    /// The onset detector of a note (Goertzel coefficient `coef`) at absolute sample `t`.
    fn onset(&self, t: i64, coef: f32) -> f32 {
        self.energy_raw(t, ONSET_WIN, coef) - self.energy_raw(t - ONSET_WIN as i64, ONSET_WIN, coef)
    }

    // ------------------------------------------------------------ per-hop work

    fn on_hop(&mut self) -> Option<Frame> {
        // input level meter
        let p = self.blk_sq as f32 / HOP as f32;
        self.level += 0.25 * (p - self.level);
        if self.blk_peak >= 32700 {
            self.clip_hold = 50;
        } else if self.clip_hold > 0 {
            self.clip_hold -= 1;
        }
        self.blk_sq = 0;
        self.blk_peak = 0;

        if self.pos >= ACQ_WIN as u64 {
            self.acquire();
        }

        // a candidate frame that still has to prove itself with a valid header
        while let Some(mut cand) = self.pending.take() {
            if (self.pos as i64) < (cand.t >> 16) + SYM_LEN as i64 + EL_SHIFT + 2 {
                self.pending = Some(cand);
                break;
            }
            match self.demod_symbol(&mut cand) {
                Step::Continue => self.pending = Some(cand),
                Step::HeaderOk => {
                    if self.rx.is_some() {
                        self.frames_failed += 1; // the frame in progress is abandoned
                    }
                    self.syncs += 1;
                    self.rx = Some(cand);
                }
                Step::HeaderBad | Step::Done => {}
            }
        }

        let mut out = None;
        while let Some(mut rx) = self.rx.take() {
            if (self.pos as i64) < (rx.t >> 16) + SYM_LEN as i64 + EL_SHIFT + 2 {
                self.rx = Some(rx);
                break;
            }
            match self.demod_symbol(&mut rx) {
                Step::Continue | Step::HeaderOk => self.rx = Some(rx),
                Step::HeaderBad => {}
                Step::Done => {
                    let (snr_db, quality) = Self::quality_of(&rx);
                    self.snr_db = snr_db;
                    self.quality = quality;
                    if let Some(f) = self.finish_frame(&rx, snr_db) {
                        out = Some(f);
                    }
                }
            }
        }
        out
    }

    // ------------------------------------------------------------- acquisition

    fn acquire(&mut self) {
        let start = self.pos as i64 - ACQ_WIN as i64;
        let (_, mut idx, _) = self.span(start, ACQ_WIN);
        for j in 0..ACQ_WIN {
            self.scratch[j] = self.ring[idx] as f32 * self.hann_acq[j];
            idx += 1;
            if idx == RING {
                idx = 0;
            }
        }
        let w = self.pos / HOP as u64 - 2;
        let row = (w as usize % ACQ_ROWS) * N_NOTES;
        for k in 0..N_NOTES {
            // The row that leaves the history (0.64 s old) feeds the per-note
            // background estimate: it is older than any preamble hypothesis.
            if w >= ACQ_ROWS as u64 {
                self.acq_nf[k] += ACQ_NF_ALPHA * (self.acq[row + k] - self.acq_nf[k]);
            }
            self.acq[row + k] = goertzel(&self.scratch[..ACQ_WIN], self.acq_coef[k]);
        }
        if self.holdoff > 0 {
            self.holdoff -= 1;
            return;
        }
        if w < ACQ_SPAN {
            return;
        }
        let h = w - ACQ_SPAN;
        let (rho, frac) = self.acq_metric(h);
        let score = if rho > ACQ_THRESHOLD { rho * frac } else { 0.0 };
        match self.cand {
            Some((best, _, _)) if score > best => self.cand = Some((score, h, 0)),
            Some((best, bh, age)) => {
                if age >= 2 {
                    self.cand = None;
                    self.holdoff = ACQ_HOLDOFF;
                    trace!("fire: score={:.2} h={}", best, bh);
                    self.detections += 1;
                    self.try_sync((bh * HOP as u64 + HOP as u64 / 2) as i64);
                } else {
                    self.cand = Some((best, bh, age + 1));
                }
            }
            None => {
                if score > 0.0 {
                    self.cand = Some((score, h, 0));
                }
            }
        }
    }

    /// Match the melody starting at hop `h` against the spectrogram.
    ///
    /// Every note is first divided by its background level (so coloured noise and steady
    /// whistles are whitened). Returns `(contrast, fraction)`: the mean over the 8 melody
    /// notes of `expected note / strongest other note` (clipped, so that a few loud notes
    /// cannot fake a detection; the notes of the two preceding melody symbols are not
    /// counted as "other" because they still ring, nor are the expected note's neighbours,
    /// which its 20 ms window cannot separate from it), and the fraction of the total
    /// energy that sits on the expected notes (used to pick the best alignment when the
    /// contrast saturates).
    fn acq_metric(&self, h: u64) -> (f32, f32) {
        let mut inv = [0.0f32; N_NOTES];
        let mut sorted = self.acq_nf;
        let typical = median(&mut sorted);
        for (i, &nf) in inv.iter_mut().zip(&self.acq_nf) {
            *i = 1.0 / (nf + 0.1 * typical + ACQ_FLOOR);
        }
        let mut total = 0.0f32;
        let mut on_all = 0.0f32;
        let mut sum_all = 0.0f32;
        for i in 0..PREAMBLE_SYMS {
            let mut cell = [0.0f32; N_NOTES];
            for j in ACQ_CELL {
                let r = ((h + 6 * i as u64 + j) as usize % ACQ_ROWS) * N_NOTES;
                for (c, &v) in cell.iter_mut().zip(&self.acq[r..r + N_NOTES]) {
                    *c += v;
                }
            }
            let cur = PREAMBLE[i] as usize;
            let p1 = if i >= 1 { PREAMBLE[i - 1] as usize } else { N_NOTES };
            let p2 = if i >= 2 { PREAMBLE[i - 2] as usize } else { N_NOTES };
            let on = cell[cur] * inv[cur];
            let mut max_off = 0.0f32;
            let mut sum = 0.0f32;
            for k in 0..N_NOTES {
                let v = cell[k] * inv[k];
                sum += v;
                if k.abs_diff(cur) > 1 && k != p1 && k != p2 && v > max_off {
                    max_off = v;
                }
            }
            total += (on / (max_off + 0.5)).min(ACQ_CAP);
            on_all += on;
            sum_all += sum;
        }
        (total * (1.0 / PREAMBLE_SYMS as f32), on_all / (sum_all + 0.5))
    }

    /// Refine a coarse detection at sample `s0` (estimated melody start) and, if it holds
    /// up, start receiving the frame.
    fn try_sync(&mut self, s0: i64) -> bool {

        // --- 1. clock offset: maximise the melody's energy over frequency scalings
        let mut g = [0.0f32; EPS_STEPS];
        for (i, &note) in PREAMBLE.iter().enumerate() {
            self.load_windowed(s0 + (i * SYM_LEN) as i64 + DEMOD_OFF);
            for (m, acc) in g.iter_mut().enumerate() {
                let gamma = 1.0 + (m as f32 - (EPS_STEPS / 2) as f32) * EPS_STEP;
                *acc += goertzel(&self.scratch, note_coef(note as usize, gamma));
            }
        }
        let (m, frac) = peak_interp(&g);
        let gamma = 1.0 + (m as f32 - (EPS_STEPS / 2) as f32 + frac) * EPS_STEP;
        // symbol period seen by the receiver, Q16
        let step = ((SYM_LEN as f32) * 65536.0 / gamma) as i64;
        let mut coef = [0.0f32; N_NOTES];
        for (k, c) in coef.iter_mut().enumerate() {
            *c = note_coef(k, gamma);
        }

        // --- 2. timing: the moment the notes are struck
        let melody_energy = |me: &Self, d: i64| -> f32 {
            let mut acc = 0.0;
            for (i, &note) in PREAMBLE.iter().enumerate() {
                acc += me.onset(s0 + d + ((i as i64 * step + Q / 2) >> 16), coef[note as usize]);
            }
            acc
        };
        let mut q = [0.0f32; TIMING_STEPS];
        for (k, acc) in q.iter_mut().enumerate() {
            *acc = melody_energy(self, (k as i64 - (TIMING_STEPS / 2) as i64) * TIMING_STEP);
        }
        let (k, _) = peak_interp(&q);
        let coarse = (k as i64 - (TIMING_STEPS / 2) as i64) * TIMING_STEP;
        let mut q = [0.0f32; FINE_STEPS];
        for (k, acc) in q.iter_mut().enumerate() {
            *acc = melody_energy(self, coarse + (k as i64 - (FINE_STEPS / 2) as i64) * FINE_STEP);
        }
        let (k, frac) = peak_interp(&q);
        let d = coarse as f32 + (k as f32 - (FINE_STEPS / 2) as f32 + frac) * FINE_STEP as f32;
        let t0 = s0 * Q + (d * 65536.0) as i64;

        // --- 3. every note's level and background, final check, the ring
        let mut spec = [[0.0f32; N_NOTES]; PREAMBLE_SYMS];
        for (i, row) in spec.iter_mut().enumerate() {
            self.load_windowed(((t0 + i as i64 * step + Q / 2) >> 16) + DEMOD_OFF);
            for (k, e) in row.iter_mut().enumerate() {
                *e = goertzel(&self.scratch, coef[k]);
            }
        }
        let mut acc = [0.0f32; N_NOTES];
        let mut cnt = [0u8; N_NOTES];
        for (i, row) in spec.iter().enumerate() {
            let cur = PREAMBLE[i] as usize;
            let p1 = if i >= 1 { PREAMBLE[i - 1] as usize } else { usize::MAX / 2 };
            let p2 = if i >= 2 { PREAMBLE[i - 2] as usize } else { usize::MAX / 2 };
            for k in 0..N_NOTES {
                if k.abs_diff(cur) <= 1 || k == p1 || k == p2 {
                    continue;
                }
                acc[k] += row[k];
                cnt[k] += 1;
            }
        }
        let mut raw = [0.0f32; N_NOTES];
        for k in 0..N_NOTES {
            raw[k] = acc[k] / cnt[k].max(1) as f32;
        }
        // keep a floor relative to the typical level (median, so that a loud
        // whistle does not raise everybody's floor)
        let mut sorted = raw;
        let typical = median(&mut sorted) + NOISE_ABS_FLOOR;
        let mut noise = [0.0f32; N_NOTES];
        for k in 0..N_NOTES {
            noise[k] = raw[k].max(0.25 * typical);
        }
        let mut contrast = 0.0f32;
        let mut dominant = 0;
        let mut sig = [0.0f32; N_NOTES];
        for (i, row) in spec.iter().enumerate() {
            let cur = PREAMBLE[i] as usize;
            let r_on = row[cur] / noise[cur];
            contrast += r_on.min(REFINE_CAP);
            // Dominance: the expected note stands out of its own background more than
            // every other note does (except the two that still ring and the neighbours).
            // This is what tells a real melody from data symbols or leakage that happen to
            // resemble the pattern when there is no noise at all.
            let p1 = if i >= 1 { PREAMBLE[i - 1] as usize } else { usize::MAX / 2 };
            let p2 = if i >= 2 { PREAMBLE[i - 2] as usize } else { usize::MAX / 2 };
            if (0..N_NOTES).all(|k| k.abs_diff(cur) <= 1 || k == p1 || k == p2 || row[k] / noise[k] < r_on) {
                dominant += 1;
            }
            // a melody note is struck twice as hard as a data note
            sig[cur] = 0.25 * (row[cur] - noise[cur]).max(noise[cur]);
        }
        contrast *= 1.0 / PREAMBLE_SYMS as f32;
        trace!(
            "sync? pos={} s0={} gamma={:.5} d={:.1} contrast={:.2} dominant={}",
            self.pos,
            s0,
            gamma,
            d,
            contrast,
            dominant
        );
        if contrast < REFINE_THRESHOLD || dominant < REFINE_MIN_DOMINANT {
            return false;
        }
        // The notes the melody leaves out: a quarter of the weaker neighbour. Too low an
        // estimate corrects itself (the note scores high when it sounds, is decided, and its
        // level is tracked); too high an estimate would not (the note would lose to the ring
        // of others, and never be decided).
        for k in [1usize, 4, 7, 10] {
            sig[k] = 0.25 * sig[k - 1].min(sig[k + 1]);
        }
        // the ring: the energy a melody note leaves in the next symbol's window
        let mut each = [0.0f32; PREAMBLE_SYMS - 1];
        for i in 1..PREAMBLE_SYMS {
            let p = PREAMBLE[i - 1] as usize;
            each[i - 1] = ((spec[i][p] - noise[p]) / spec[i - 1][p]).clamp(0.0, RING_MAX);
        }
        let mut sorted = each;
        let mut ring = [median(&mut sorted); N_NOTES];
        for i in 1..PREAMBLE_SYMS {
            ring[PREAMBLE[i - 1] as usize] = each[i - 1];
        }

        // --- accepted
        let last = PREAMBLE[PREAMBLE_SYMS - 1];
        let cand = Rx {
            t: t0 + PREAMBLE_SYMS as i64 * step,
            step,
            n: 0,
            total: 0,
            len: 0,
            m1_sum: 0.0,
            conf_sum: 0.0,
            gamma,
            coef,
            sig,
            noise,
            prev: spec[PREAMBLE_SYMS - 1],
            prev_pair: (last, last),
            ring,
            tail: 1.0,
            gain: 1.0,
            slip: (0, 0),
        };
        match &self.rx {
            // Data of another frame is being received: let the newcomer
            // prove itself with a valid header first.
            Some(rx) if rx.total != 0 => self.pending = Some(cand),
            _ => {
                self.syncs += 1;
                self.pending = None;
                self.rx = Some(cand);
            }
        }
        true
    }

    // ------------------------------------------------------------ demodulation

    /// Demodulate the next symbol of `rx` (the caller made sure its samples
    /// are in the ring buffer).
    fn demod_symbol(&mut self, rx: &mut Rx) -> Step {
        let n = rx.n;
        let base = (rx.t + Q / 2) >> 16;

        // the notes' ring just before this symbol is struck
        let (pa, pb) = (rx.prev_pair.0 as usize, rx.prev_pair.1 as usize);
        let mut before = [0.0f32; N_NOTES];
        {
            let (off, mut idx, cnt) = self.span(base - ACQ_WIN as i64, ACQ_WIN);
            self.scratch[..ACQ_WIN].fill(0.0);
            for j in off..off + cnt {
                self.scratch[j] = self.ring[idx] as f32 * self.hann_acq[j];
                idx += 1;
                if idx == RING {
                    idx = 0;
                }
            }
            for k in 0..N_NOTES {
                if k != pa && k != pb {
                    before[k] = goertzel(&self.scratch[..ACQ_WIN], rx.coef[k]);
                }
            }
        }
        self.load_windowed(base + DEMOD_OFF);
        let mut e = [0.0f32; N_NOTES];
        let mut llr = [0.0f32; N_NOTES];
        let mut nf = [0.0f32; N_NOTES];
        for k in 0..N_NOTES {
            e[k] = goertzel(&self.scratch, rx.coef[k]);
            // The ring of earlier notes is background: of the previous symbol's notes, as a
            // fraction of their energy then; of the others, from their energy just before.
            nf[k] = rx.noise[k] + rx.ring[k] * rx.prev[k] + rx.tail * before[k];
        }
        // The sound's level relative to the notes' tracked levels: a hand that moves, a
        // phone's limiter, a step in the gain. Within a factor of two it is the notes'
        // levels that follow (slowly, robust to the room's ring); beyond, decide with the
        // level of the symbol before, measure this symbol's level on the notes decided, and
        // decide again with it if it differs that much.
        let mut gain = if rx.gain > 2.0 || rx.gain < 0.5 { rx.gain } else { 1.0 };
        for pass in 0..2 {
            for k in 0..N_NOTES {
                llr[k] = note_llr(e[k], gain * rx.sig[k], nf[k]);
            }
            let ((a, b), _, _) = best_pair(&llr);
            // (both notes must agree: one note's level may be off by itself)
            let (ra, rb) = ((e[a] - nf[a]).max(0.0) / rx.sig[a], (e[b] - nf[b]).max(0.0) / rx.sig[b]);
            let g = if ra > 1.0 && rb > 1.0 {
                ra.min(rb)
            } else if ra < 1.0 && rb < 1.0 {
                ra.max(rb)
            } else {
                1.0
            }
            .clamp(GAIN_MIN, GAIN_MAX);
            rx.gain = g;
            let ratio = g / gain;
            if pass == 1 || (ratio < 4.0 && ratio > 0.25) {
                break;
            }
            gain = g;
        }
        let ((a, b), margin, post) = best_pair(&llr);
        let conf = (margin * (1.0 / 16.0)).min(1.0);
        rx.conf_sum += conf;
        rx.m1_sum += (e[a] / nf[a]).min(1e6) + (e[b] / nf[b]).min(1e6);
        if n < HEADER_SYMS {
            self.hdr[n] = llr;
        }

        // Track the notes' levels, their backgrounds and the ring, each weighted by how sure
        // the decision is: a note whose level is wrong then still corrects it (with hard
        // decisions a note thought too loud would never be decided, and stay wrong).
        for k in 0..N_NOTES {
            let p = post[k];
            if p > 0.0 {
                let s = &mut rx.sig[k];
                *s += p * SIG_ALPHA * (((e[k] - nf[k]) / gain).clamp(0.25 * *s, 4.0 * *s) - *s);
            }
            let q = 1.0 - p;
            if q < 0.5 {
                continue;
            }
            if k == pa || k == pb {
                let r = ((e[k] - rx.noise[k]) / (rx.prev[k] + 1e-12)).clamp(0.0, RING_MAX);
                rx.ring[k] += q * RING_ALPHA * (r - rx.ring[k]);
            } else if before[k] > 4.0 * rx.noise[k] {
                let r = ((e[k] - rx.noise[k]) / before[k]).clamp(0.0, TAIL_MAX);
                rx.tail += q * TAIL_ALPHA * (r - rx.tail);
            }
            let x = (e[k] - rx.ring[k] * rx.prev[k] - rx.tail * before[k]).max(NOISE_ABS_FLOOR);
            rx.noise[k] += q * NOISE_ALPHA * (x.min(4.0 * rx.noise[k]) - rx.noise[k]);
        }
        rx.prev = e;
        rx.prev_pair = (a as u8, b as u8);

        // symbol clock: where the struck notes' onset peaks
        let mut o = [0.0f32; 3];
        for (j, v) in o.iter_mut().enumerate() {
            let t = base + (j as i64 - 1) * EL_SHIFT;
            *v = self.onset(t, rx.coef[a]) + self.onset(t, rx.coef[b]);
        }
        let (j, frac) = peak_interp(&o);
        let err = (j as f32 - 1.0 + frac) * EL_SHIFT as f32;
        let adj = (conf * err * LOOP_GAIN).clamp(-LOOP_MAX_STEP, LOOP_MAX_STEP);
        rx.t += rx.step + (adj * 65536.0) as i64;
        // Samples the audio driver lost make every later strike come early. When the onset
        // keeps rising towards earlier moments, look further back; three symbols in a row that
        // find the strike at the same much earlier moment move the clock there at once.
        let mut slip = 0;
        if j == 0 {
            let mut best = (o[0].max(0.0), 0i64);
            let mut d = -2 * EL_SHIFT;
            while d >= -SLIP_MAX {
                let v = self.onset(base + d, rx.coef[a]) + self.onset(base + d, rx.coef[b]);
                if v > best.0 {
                    best = (v, d);
                }
                d -= EL_SHIFT;
            }
            if best.1 <= -SLIP_MIN && best.0 > SLIP_RATIO * o[1].max(0.0) {
                slip = best.1;
            }
        }
        if slip != 0 && rx.slip.1 > 0 && (slip - rx.slip.0).abs() <= 2 * EL_SHIFT {
            rx.slip.1 += 1;
            if rx.slip.1 >= SLIP_COUNT {
                rx.t += ((slip + rx.slip.0) / 2) << 16;
                rx.slip = (0, 0);
            }
        } else {
            rx.slip = (slip, (slip != 0) as u8);
        }
        rx.n += 1;

        if n >= HEADER_SYMS {
            // (a valid pair: `best_pair` only returns those)
            let v = pair_value(a, b).unwrap_or(0) as u8 ^ whiten(n);
            self.vals[n - HEADER_SYMS] = v;
            self.rel[n - HEADER_SYMS] = (margin * REL_SCALE).clamp(0.0, 255.0) as u8;
        }

        trace!(
            "sym {} base={} pair=({},{}) margin={:.1} ring={:.3} adj={:.2}\n  e/S {:?}\n  nf/S {:?}",
            n,
            base,
            a,
            b,
            margin,
            rx.ring[a].max(rx.ring[b]),
            adj,
            core::array::from_fn::<i32, N_NOTES, _>(|k| (10.0 * log10f(e[k] / rx.sig[k] + 1e-9)) as i32),
            core::array::from_fn::<i32, N_NOTES, _>(|k| (10.0 * log10f(nf[k] / rx.sig[k] + 1e-9)) as i32)
        );
        if rx.n == HEADER_SYMS {
            return match self.decode_header() {
                Some(len) => {
                    rx.len = len;
                    rx.total = HEADER_SYMS + data_symbols(len) + parity_symbols(len);
                    Step::HeaderOk
                }
                None => Step::HeaderBad,
            };
        }
        if rx.total != 0 && rx.n == rx.total {
            Step::Done
        } else {
            Step::Continue
        }
    }

    /// Soft-decision search over all allowed payload lengths.
    fn decode_header(&self) -> Option<usize> {
        let mut hard = [(0usize, 0usize); HEADER_SYMS];
        for (h, llr) in hard.iter_mut().zip(&self.hdr) {
            *h = best_pair(llr).0;
        }
        let mut best_len = 0usize;
        let mut best_metric = f32::NEG_INFINITY;
        let mut best_match = 0usize;
        let mut n_allowed = 0usize;
        for len in 1..=MAX_PAYLOAD {
            if !self.is_allowed(len) {
                continue;
            }
            n_allowed += 1;
            let code = header_symbols(len as u8);
            let mut metric = 0.0f32;
            let mut matches = 0usize;
            for i in 0..HEADER_SYMS {
                let (a, b) = PAIRS[((code[i] ^ whiten(i)) & 63) as usize];
                let (a, b) = (a as usize, b as usize);
                metric += self.hdr[i][a] + self.hdr[i][b];
                let (ha, hb) = hard[i];
                matches += (ha == a || hb == a) as usize + (ha == b || hb == b) as usize;
            }
            if metric > best_metric {
                best_metric = metric;
                best_len = len;
                best_match = matches;
            }
        }
        trace!("header: len={} match={} hard={:?}", best_len, best_match, hard);
        let need = if n_allowed <= 8 { HEADER_MIN_MATCH_FEW } else { HEADER_MIN_MATCH_MANY };
        if best_len != 0 && best_match >= need {
            Some(best_len)
        } else {
            None
        }
    }

    // ---------------------------------------------------------------- decoding

    fn finish_frame(&mut self, rx: &Rx, snr_db: f32) -> Option<Frame> {
        let len = rx.len;
        let n = data_symbols(len) + parity_symbols(len);
        let clock_ppm = ((rx.gamma - 1.0) * 1e6) as i32;

        let mut cw = [0u8; MAX_CODED];
        let mut result = Self::try_decode(len, &self.vals[..n], &self.rel[..n], &mut cw);
        let mut combined = false;
        let prev_ok = self.prev_n == n && self.pos - self.prev_pos < COMBINE_MAX_AGE;
        if result.is_none() && prev_ok {
            // Combine with the previous failed attempt: per symbol keep the
            // more confident decision (agreeing decisions reinforce each other).
            for i in 0..n {
                let (v0, r0) = (self.prev_vals[i], self.prev_rel[i]);
                let (v1, r1) = (self.vals[i], self.rel[i]);
                if v0 == v1 {
                    self.prev_rel[i] = r0.max(r1).saturating_add(r0.min(r1) / 2);
                } else if r1 > r0 {
                    self.prev_vals[i] = v1;
                    self.prev_rel[i] = r1 - r0 / 2;
                } else {
                    self.prev_rel[i] = r0 - r1 / 2;
                }
            }
            result = Self::try_decode(len, &self.prev_vals[..n], &self.prev_rel[..n], &mut cw);
            combined = result.is_some();
        }
        match result {
            Some((corrected, erased)) => {
                self.prev_n = 0;
                self.frames_ok += 1;
                self.last = Some(FrameInfo {
                    modem: Modem::Chime,
                    len: len as u8,
                    corrected: corrected.min(255) as u8,
                    erased: erased.min(255) as u8,
                    combined,
                    snr_db,
                    clock_ppm,
                });
                let mut f = Frame::new();
                let mut bytes = [0u8; MAX_PAYLOAD];
                for (b, out) in bytes[..len].iter_mut().enumerate() {
                    let mut v = 0u8;
                    for j in 0..8 {
                        let bit = 8 * b + j;
                        v = v << 1 | (cw[bit / BITS_PER_SYM] >> (BITS_PER_SYM - 1 - bit % BITS_PER_SYM)) & 1;
                    }
                    *out = v;
                }
                f.extend(&bytes[..len]);
                Some(f)
            }
            None => {
                if !prev_ok {
                    self.prev_vals[..n].copy_from_slice(&self.vals[..n]);
                    self.prev_rel[..n].copy_from_slice(&self.rel[..n]);
                }
                self.prev_n = n;
                self.prev_pos = self.pos;
                self.frames_failed += 1;
                None
            }
        }
    }

    /// Reed-Solomon decoding of every interleaved code word, with successive erasure of the
    /// least reliable symbols. `vals`/`rel` are the coded symbols in air order (data then
    /// parity). On success `out[..d]` holds the corrected data symbols and the result is
    /// `(symbols corrected, symbols erased)`.
    fn try_decode(len: usize, vals: &[u8], rel: &[u8], out: &mut [u8; MAX_CODED]) -> Option<(usize, usize)> {
        let (d, p, k) = (data_symbols(len), parity_symbols(len), codewords(len));
        let (mut corrected, mut erased) = (0, 0);
        let mut word = [0u8; MAX_CODEWORD_LEN];
        let mut wrel = [0u8; MAX_CODEWORD_LEN];
        let mut work = [0u8; MAX_CODEWORD_LEN];
        for c in 0..k {
            let (dc, pc) = (words_data(d, k, c), words_data(p, k, c));
            let nc = dc + pc;
            for i in 0..d + p {
                let (cc, j) = coded_position(i, d, k);
                if cc == c {
                    word[j] = vals[i];
                    wrel[j] = rel[i];
                }
            }
            let (fixed, f) = Self::decode_word(&word[..nc], &wrel[..nc], pc, &mut work[..nc])?;
            corrected += fixed;
            erased += f;
            for j in 0..dc {
                out[c + j * k] = work[j];
            }
        }
        // the padding bits after the payload are zero
        let pad = d * BITS_PER_SYM - 8 * len;
        if out[d - 1] & ((1u8 << pad) - 1) != 0 {
            return None;
        }
        Some((corrected, erased))
    }

    /// One code word: errors only, then erasing more and more of the least reliable
    /// symbols. Keeps 16 parity symbols (or half of them) for errors, so that a wrong code
    /// word is never produced by erasure filling alone.
    fn decode_word(vals: &[u8], rel: &[u8], p: usize, cw: &mut [u8]) -> Option<(usize, usize)> {
        let n = vals.len();
        cw.copy_from_slice(vals);
        if let Ok(c) = rs::decode::<Gf64>(cw, p, &[]) {
            return Some((c, 0));
        }
        // indices sorted by ascending reliability (insertion sort, n <= 62)
        let mut order = [0u8; MAX_CODEWORD_LEN];
        for i in 0..n {
            let mut j = i;
            while j > 0 && rel[order[j - 1] as usize] > rel[i] {
                order[j] = order[j - 1];
                j -= 1;
            }
            order[j] = i as u8;
        }
        let max_erase = if p >= 32 { p - 16 } else { p / 2 };
        let stride = (p / 8).max(2);
        let mut f = stride;
        while f <= max_erase {
            cw.copy_from_slice(vals);
            if let Ok(c) = rs::decode::<Gf64>(cw, p, &order[..f]) {
                return Some((c, f));
            }
            f += stride;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ln_i0_matches_series() {
        // I0(x) = Σ (x/2)^(2m) / (m!)²
        for &x in &[0.0f32, 0.5, 1.0, 2.0, 3.7, 3.8, 5.0, 10.0, 30.0] {
            let mut sum = 0.0f64;
            let mut term = 1.0f64;
            for m in 0..200 {
                if m > 0 {
                    term *= (x as f64 / 2.0).powi(2) / (m as f64 * m as f64);
                }
                sum += term;
            }
            let want = sum.ln() as f32;
            assert!((ln_i0(x) - want).abs() < 2e-3 * (1.0 + want), "{x}: {} vs {want}", ln_i0(x));
        }
    }

    #[test]
    fn best_pair_skips_unused_pairs() {
        let mut llr = [0.0f32; N_NOTES];
        llr[9] = 10.0;
        llr[11] = 9.0;
        llr[3] = 1.0;
        let ((a, b), _, _) = best_pair(&llr);
        assert!(pair_value(a, b).is_some());
        assert_eq!((a, b), (3, 9));
        llr[2] = 8.0;
        assert_eq!(best_pair(&llr).0, (2, 9));
    }
}

//! Streaming receiver: 16 kHz PCM → frame bytes.
//!
//! Processing is organised around a ring buffer of the last 8192 samples.
//!
//! 1. **Acquisition** (always running, once per 7.5 ms hop): Goertzel
//!    energies of the 16 preamble tones over a 15 ms Hann window form a small
//!    spectrogram; the preamble's time/frequency pattern is matched against
//!    it with a clipped per-symbol contrast metric (CFAR-like, gain
//!    independent).
//! 2. **Refinement** (once per detection, on the buffered preamble): the
//!    sample-clock offset is found by a grid search over frequency scalings,
//!    then the symbol timing by a grid search over shifts, then the per-tone
//!    background is measured and the detection is double-checked. A
//!    detection made while the data of another frame is being received only
//!    takes over once its header has decoded.
//! 3. **Demodulation** (once per symbol): 4 × 4 Goertzel filters over a
//!    32 ms Hann window pick the tone in each band; an early/late detector on
//!    the winning tones tracks the symbol clock.
//! 4. **Decoding**: header by exhaustive soft search, data by
//!    errors-and-erasures Reed-Solomon with successive erasure of the least
//!    reliable symbols; a failed frame is kept and combined with the next
//!    attempt of the same length ("replay" diversity).

use alloc::boxed::Box;
use alloc::vec;
use libm::{cosf, log10f, sqrtf};

use super::{
    band_tone, header_nibbles, parity_len, preamble_slot_tone, preamble_slots, preamble_tones, scramble, tone_set,
    BANDS, HEADER_SYMS, MAX_CODEWORD, MAX_PAYLOAD, N_TONES, PREAMBLE_SYMS, SYM_LEN, TONE_DIV, TONE_FIRST,
};
use crate::modem::{FrameInfo, Modem, RxPhase, RxStatus};
use crate::rs::{self, Gf256};
use crate::Frame;

const RING: usize = 8192;
const RING_MASK: u64 = RING as u64 - 1;

/// Acquisition hop (7.5 ms) and window (15 ms).
const HOP: usize = SYM_LEN / 6;
const ACQ_WIN: usize = 2 * HOP;
const ACQ_ROWS: usize = 64;
const ACQ_TONES: usize = 16;
/// Offset (in rows) of the last spectrogram row used by a preamble hypothesis.
const ACQ_SPAN: u64 = 6 * (PREAMBLE_SYMS as u64 - 1) + 4;
/// A single (symbol, band) cell contributes at most this much contrast.
const ACQ_CAP: f32 = 4.0;
/// Detection threshold on the mean clipped contrast (noise alone gives ≈ 0.6;
/// at least 8 of the 16 cells must be strong to get here).
const ACQ_THRESHOLD: f32 = 2.0;
/// Absolute per-row energy floor (≈ quantisation noise) so digital silence is quiet.
const ACQ_FLOOR: f32 = 1e-7;
/// Smoothing of the per-tone background level used to whiten the spectrogram.
const ACQ_NF_ALPHA: f32 = 1.0 / 32.0;
/// Rows to skip after a detection fired.
const ACQ_HOLDOFF: u8 = 8;

/// Demodulation window (32 ms, Hann) and its position inside the symbol.
const DEMOD_WIN: usize = 512;
const DEMOD_OFF: i64 = ((SYM_LEN - DEMOD_WIN) / 2 + 24) as i64;

/// Clock-offset search: ±0.8 % in 0.1 % steps.
const EPS_STEPS: usize = 17;
const EPS_STEP: f32 = 0.001;
/// Timing search: ±240 samples in steps of 40.
const TIMING_STEPS: usize = 13;
const TIMING_STEP: i64 = 40;
/// Minimum mean clipped tone-to-noise ratio of the preamble after refinement.
const REFINE_THRESHOLD: f32 = 4.0;
const REFINE_CAP: f32 = 8.0;
/// Minimum number of (sampled symbol, half band) cells, of 8, in which the
/// expected preamble tone dominates every other tone.
const REFINE_MIN_DOMINANT: usize = 6;
/// Absolute per-tone noise floor (Hann-512 energy of ~1 LSB of noise).
const NOISE_ABS_FLOOR: f32 = 2e-8;

/// Timing loop gain (fraction of the measured error corrected per symbol).
const LOOP_GAIN: f32 = 0.1;
/// Largest timing correction per symbol, in samples.
const LOOP_MAX_STEP: f32 = 12.0;
/// Noise tracker time constant (symbols).
const NOISE_ALPHA: f32 = 1.0 / 16.0;
/// Per-tone noise estimates only matter above this fraction of the signal
/// tone energy (-3 dB). Below it decisions are plain "strongest tone wins":
/// the simulations show that whitening by a (necessarily noisy) noise
/// estimate hurts in every scenario except strong steady interferers
/// (whistles, beeps), which is exactly what stays normalised.
const NOISE_SIG_FLOOR: f32 = 0.5;

/// Number of (symbol, band) cells in the header.
const HEADER_CELLS: usize = HEADER_SYMS * BANDS;
/// Minimum number of header cells (of 16) whose hard decision must agree
/// with the chosen length: when few / many lengths are allowed.
const HEADER_MIN_MATCH_FEW: usize = 10;
const HEADER_MIN_MATCH_MANY: usize = 12;
/// A failed frame is combined with a newer one only if it is younger than this.
const COMBINE_MAX_AGE: u64 = 60 * 16_000;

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
    /// Start of the next symbol, absolute sample index in Q16.
    t: i64,
    /// Nominal symbol period in Q16.
    step: i64,
    /// Next symbol index (0 = first header symbol).
    n: usize,
    /// Total symbols in the frame (header + codeword), 0 until the header is decoded.
    total: usize,
    /// Payload length (valid once `total != 0`).
    len: usize,
    m1_sum: f32,
    conf_sum: f32,
    /// Running estimate of the energy of a received data tone.
    sig: f32,
    /// Frequency scale (clock offset) estimated from the preamble.
    gamma: f32,
    /// Goertzel coefficients of all tones for `gamma`.
    coef: [f32; N_TONES],
    /// Per-tone background energy.
    noise: [f32; N_TONES],
}

enum Step {
    /// Symbol consumed, frame continues.
    Continue,
    /// The fourth header symbol was consumed and the header is valid.
    HeaderOk,
    /// The header is invalid: drop this reception.
    HeaderBad,
    /// Last symbol consumed: decode the frame.
    Done,
}

/// The streaming receiver (see the [classic modem documentation](crate::classic) for the signal format).
///
/// All working memory (~30 KB) is allocated once in [`Receiver::new`];
/// [`Receiver::push`] does not allocate.
pub struct Receiver {
    ring: Box<[i16]>,
    pos: u64,
    hop_left: usize,
    scratch: Box<[f32]>,
    hann_acq: Box<[f32]>,
    hann_demod: Box<[f32]>,
    acq: Box<[f32]>,
    acq_coef: [f32; ACQ_TONES],
    acq_nf: [f32; ACQ_TONES],
    cand: Option<(f32, u64, u8)>,
    holdoff: u8,
    /// The frame being received.
    rx: Option<Rx>,
    /// A newly detected preamble while `rx` is already receiving data: it
    /// replaces `rx` only once its header has been verified, so a spurious
    /// detection cannot destroy a good frame.
    pending: Option<Rx>,
    hdr: Box<[f32]>,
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

/// Goertzel coefficient `2·cos(ω)` for tone `k` with frequency scale `gamma`.
#[inline]
fn tone_coef(k: usize, gamma: f32) -> f32 {
    let w = 2.0 * core::f32::consts::PI * (TONE_FIRST as usize + k) as f32 * gamma / TONE_DIV as f32;
    2.0 * cosf(w)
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

impl Default for Receiver {
    fn default() -> Self {
        Self::new()
    }
}

impl Receiver {
    /// Create a receiver (allocates its buffers, ~30 KB).
    pub fn new() -> Self {
        let mut acq_coef = [0.0f32; ACQ_TONES];
        for (s, c) in acq_coef.iter_mut().enumerate() {
            *c = tone_coef(preamble_slot_tone(s), 1.0);
        }
        Self {
            ring: vec![0i16; RING].into_boxed_slice(),
            pos: 0,
            hop_left: HOP,
            scratch: vec![0.0f32; SYM_LEN].into_boxed_slice(),
            hann_acq: hann(ACQ_WIN, 1.0 / 32768.0),
            hann_demod: hann(DEMOD_WIN, 1.0 / 32768.0),
            acq: vec![0.0f32; ACQ_ROWS * ACQ_TONES].into_boxed_slice(),
            acq_coef,
            acq_nf: [0.0; ACQ_TONES],
            cand: None,
            holdoff: 0,
            rx: None,
            pending: None,
            hdr: vec![0.0f32; HEADER_CELLS * 4].into_boxed_slice(),
            vals: vec![0u8; MAX_CODEWORD].into_boxed_slice(),
            rel: vec![0u8; MAX_CODEWORD].into_boxed_slice(),
            prev_vals: vec![0u8; MAX_CODEWORD].into_boxed_slice(),
            prev_rel: vec![0u8; MAX_CODEWORD].into_boxed_slice(),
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
        self.acq_nf = [0.0; ACQ_TONES];
        self.pos = 0;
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
            self.ring[(self.pos & RING_MASK) as usize] = s;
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
        let n = (BANDS * rx.n.max(1)) as f32;
        let snr_db = (10.0 * log10f(rx.m1_sum / n + 1e-6)).min(60.0);
        let q = (rx.conf_sum / n * 100.0).clamp(0.0, 100.0);
        (snr_db, q as u8)
    }

    // ---------------------------------------------------------------- helpers

    /// Copy `len` samples starting at absolute index `start` into `scratch`,
    /// multiplied by `window` (or by 1/32768 if `window` is `None`).
    /// Samples outside the ring's history read as zero.
    fn load(&mut self, start: i64, len: usize, windowed: bool) {
        let oldest = self.pos as i64 - RING as i64;
        let newest = self.pos as i64;
        if start >= oldest.max(0) && start + len as i64 <= newest {
            let s = start as u64;
            if windowed {
                for j in 0..len {
                    self.scratch[j] = self.ring[((s + j as u64) & RING_MASK) as usize] as f32 * self.hann_demod[j];
                }
            } else {
                for j in 0..len {
                    self.scratch[j] = self.ring[((s + j as u64) & RING_MASK) as usize] as f32 * (1.0 / 32768.0);
                }
            }
        } else {
            for j in 0..len {
                let a = start + j as i64;
                let v = if a >= oldest.max(0) && a < newest {
                    self.ring[(a as u64 & RING_MASK) as usize] as f32
                } else {
                    0.0
                };
                self.scratch[j] = v * if windowed { self.hann_demod[j] } else { 1.0 / 32768.0 };
            }
        }
    }

    // ------------------------------------------------------------ per-hop work

    fn on_hop(&mut self) -> Option<Frame> {
        // input level meter
        let p = self.blk_sq as f32 / HOP as f32;
        self.level += 0.25 * (p - self.level);
        if self.blk_peak >= 32700 {
            self.clip_hold = 60;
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
            if (self.pos as i64) < (cand.t >> 16) + SYM_LEN as i64 + 2 {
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
            if (self.pos as i64) < (rx.t >> 16) + SYM_LEN as i64 + 2 {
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
        let start = self.pos - ACQ_WIN as u64;
        for j in 0..ACQ_WIN {
            self.scratch[j] = self.ring[((start + j as u64) & RING_MASK) as usize] as f32 * self.hann_acq[j];
        }
        let w = self.pos / HOP as u64 - 2;
        let row = (w as usize % ACQ_ROWS) * ACQ_TONES;
        for k in 0..ACQ_TONES {
            // The row that leaves the history (0.5 s old) feeds the per-tone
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
                    // The metric is flat for a start anywhere in [bh, bh+1] hops.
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

    /// Match the preamble pattern starting at hop `h` against the spectrogram.
    ///
    /// Every tone is first divided by its background level (so coloured
    /// noise and steady whistles are whitened). Returns `(contrast,
    /// fraction)`: the mean over the 16 (symbol, band) cells of `expected
    /// tone / strongest other tone` (clipped, so that a few loud cells cannot
    /// fake a detection; the tones of the two preceding preamble symbols are
    /// not counted as "other" because their reverberation is expected), and
    /// the fraction of the total energy that sits on the expected tones (used
    /// to pick the best alignment when the contrast saturates).
    fn acq_metric(&self, h: u64) -> (f32, f32) {
        let mut inv = [0.0f32; ACQ_TONES];
        let mut sorted = self.acq_nf;
        let typical = median(&mut sorted);
        for (i, &nf) in inv.iter_mut().zip(&self.acq_nf) {
            *i = 1.0 / (nf + 0.1 * typical + ACQ_FLOOR);
        }
        let mut total = 0.0f32;
        let mut on_all = 0.0f32;
        let mut sum_all = 0.0f32;
        for i in 0..PREAMBLE_SYMS {
            let mut cell = [0.0f32; ACQ_TONES];
            for j in 1..=4u64 {
                let r = ((h + 6 * i as u64 + j) as usize % ACQ_ROWS) * ACQ_TONES;
                for (c, &v) in cell.iter_mut().zip(&self.acq[r..r + ACQ_TONES]) {
                    *c += v;
                }
            }
            let cur = preamble_slots(i);
            let p1 = if i >= 1 { preamble_slots(i - 1) } else { (8, 8) };
            let p2 = if i >= 2 { preamble_slots(i - 2) } else { (8, 8) };
            for (band, slot, x1, x2) in [(0usize, cur.0, p1.0, p2.0), (1usize, cur.1, p1.1, p2.1)] {
                let on = cell[band * 8 + slot] * inv[band * 8 + slot];
                let mut max_off = 0.0f32;
                let mut sum = 0.0f32;
                for k in 0..8 {
                    let v = cell[band * 8 + k] * inv[band * 8 + k];
                    sum += v;
                    if k != slot && k != x1 && k != x2 && v > max_off {
                        max_off = v;
                    }
                }
                total += (on / (max_off + 0.5)).min(ACQ_CAP);
                on_all += on;
                sum_all += sum;
            }
        }
        (total * (1.0 / (2 * PREAMBLE_SYMS) as f32), on_all / (sum_all + 0.5))
    }

    /// Refine a coarse detection at sample `s0` (estimated preamble start) and,
    /// if it holds up, start receiving the frame.
    fn try_sync(&mut self, s0: i64) -> bool {
        // --- 1. clock offset: maximise preamble tone energy over frequency scalings
        let mut g = [0.0f32; EPS_STEPS];
        for i in 0..PREAMBLE_SYMS {
            let start = s0 + (i * SYM_LEN + (SYM_LEN - DEMOD_WIN) / 2) as i64;
            self.load(start, DEMOD_WIN, true);
            let (ta, tb) = preamble_tones(i);
            for (m, acc) in g.iter_mut().enumerate() {
                let gamma = 1.0 + (m as f32 - (EPS_STEPS / 2) as f32) * EPS_STEP;
                *acc += goertzel(&self.scratch[..DEMOD_WIN], tone_coef(ta, gamma))
                    + goertzel(&self.scratch[..DEMOD_WIN], tone_coef(tb, gamma));
            }
        }
        let (m, frac) = peak_interp(&g);
        let gamma = 1.0 + (m as f32 - (EPS_STEPS / 2) as f32 + frac) * EPS_STEP;
        // symbol period seen by the receiver, Q16
        let step = (SYM_LEN as i64) * Q - ((SYM_LEN as f32) * 65536.0 * (1.0 - 1.0 / gamma)) as i64;

        // --- 2. timing: maximise full-symbol tone energy over shifts
        let mut pre_coef = [(0.0f32, 0.0f32); PREAMBLE_SYMS];
        for (i, c) in pre_coef.iter_mut().enumerate() {
            let (ta, tb) = preamble_tones(i);
            *c = (tone_coef(ta, gamma), tone_coef(tb, gamma));
        }
        let mut q = [0.0f32; TIMING_STEPS];
        for (k, acc) in q.iter_mut().enumerate() {
            let d = (k as i64 - (TIMING_STEPS / 2) as i64) * TIMING_STEP;
            for (i, c) in pre_coef.iter().enumerate() {
                let start = s0 + d + ((i as i64 * step + Q / 2) >> 16);
                self.load(start, SYM_LEN, false);
                *acc += goertzel(&self.scratch[..SYM_LEN], c.0) + goertzel(&self.scratch[..SYM_LEN], c.1);
            }
        }
        let (k, frac) = peak_interp(&q);
        let d = (k as f32 - (TIMING_STEPS / 2) as f32 + frac) * TIMING_STEP as f32;
        let t0 = s0 * Q + (d * 65536.0) as i64;

        // --- 3. per-tone noise floor and final check
        let mut coef = [0.0f32; N_TONES];
        for (kk, c) in coef.iter_mut().enumerate() {
            *c = tone_coef(kk, gamma);
        }
        let mut acc = [0.0f32; N_TONES];
        let mut cnt = [0u8; N_TONES];
        let mut on = [0.0f32; 2 * PREAMBLE_SYMS];
        // energies of the other tones in the symbols sampled for the noise floor
        let mut spec = [[0.0f32; N_TONES]; PREAMBLE_SYMS / 2];
        for i in 0..PREAMBLE_SYMS {
            let start = ((t0 + i as i64 * step + Q / 2) >> 16) + DEMOD_OFF;
            self.load(start, DEMOD_WIN, true);
            let (ta, tb) = preamble_tones(i);
            const NONE: (usize, usize) = (usize::MAX / 2, usize::MAX / 2);
            let (pa, pb) = if i > 0 { preamble_tones(i - 1) } else { NONE };
            let (qa, qb) = if i > 1 { preamble_tones(i - 2) } else { NONE };
            on[2 * i] = goertzel(&self.scratch[..DEMOD_WIN], coef[ta]);
            on[2 * i + 1] = goertzel(&self.scratch[..DEMOD_WIN], coef[tb]);
            if i % 2 == 0 {
                continue; // the noise floor is sampled on every other symbol (CPU)
            }
            for kk in 0..N_TONES {
                let near = |t: usize, r: usize| kk.abs_diff(t) <= r;
                if near(ta, 2) || near(tb, 2) || near(pa, 1) || near(pb, 1) || near(qa, 0) || near(qb, 0) {
                    continue;
                }
                let e = goertzel(&self.scratch[..DEMOD_WIN], coef[kk]);
                spec[i / 2][kk] = e;
                acc[kk] += e;
                cnt[kk] += 1;
            }
        }
        let mut raw = [0.0f32; N_TONES];
        for kk in 0..N_TONES {
            raw[kk] = acc[kk] / cnt[kk].max(1) as f32;
        }
        // keep a floor relative to the typical level (median, so that a loud
        // whistle does not raise everybody's floor)
        let mut sorted = raw;
        let typical = median(&mut sorted) + NOISE_ABS_FLOOR;
        let mut noise = [0.0f32; N_TONES];
        for kk in 0..N_TONES {
            noise[kk] = raw[kk].max(0.25 * typical);
        }
        // a data tone has a quarter of the power of a preamble tone
        let mut on_sorted = on;
        let sig = 0.25 * median(&mut on_sorted);
        let mut contrast = 0.0f32;
        for (j, &e) in on.iter().enumerate() {
            let band = j & 1;
            let t = if band == 0 { preamble_tones(j / 2).0 } else { preamble_tones(j / 2).1 };
            contrast += (e / noise[t]).min(REFINE_CAP);
        }
        contrast *= 1.0 / on.len() as f32;
        // Dominance: in the sampled symbols the expected tone must stand out
        // of its own background more than any other tone of its half of the
        // band does. (A tone that is present in only one of the sampled
        // symbols reaches at most 4 here; a steady whistle about 1.) This is
        // what tells a real preamble from data symbols or leakage that
        // happen to resemble the pattern when there is no noise at all.
        let mut dominant = 0;
        for (si, row) in spec.iter().enumerate() {
            let i = 2 * si + 1;
            let (ta, tb) = preamble_tones(i);
            for (half, t_on) in [(0usize, ta), (1usize, tb)] {
                let r_on = on[2 * i + half] / noise[t_on];
                let others = half * 32..half * 32 + 32;
                if others.clone().all(|kk| row[kk] / noise[kk] < r_on) {
                    dominant += 1;
                }
            }
        }
        trace!(
            "sync? pos={} s0={} gamma={:.5} d={:.1} contrast={:.2} dominant={}",
            self.pos, s0, gamma, d, contrast, dominant
        );
        if contrast < REFINE_THRESHOLD || dominant < REFINE_MIN_DOMINANT {
            return false;
        }

        // --- accepted
        let cand = Rx {
            t: t0 + PREAMBLE_SYMS as i64 * step,
            step,
            n: 0,
            total: 0,
            len: 0,
            m1_sum: 0.0,
            conf_sum: 0.0,
            sig,
            gamma,
            coef,
            noise,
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
        let set = tone_set(n);
        let scr = scramble(n);

        self.load(base + DEMOD_OFF, DEMOD_WIN, true);
        let mut win = [0usize; BANDS];
        let mut conf = [0.0f32; BANDS];
        let mut min_conf = 1.0f32;
        for band in 0..BANDS {
            let mut e = [0.0f32; 4];
            let mut m = [0.0f32; 4];
            let floor = NOISE_SIG_FLOOR * rx.sig;
            for v in 0..4 {
                let tone = band_tone(band, v, set);
                e[v] = goertzel(&self.scratch[..DEMOD_WIN], rx.coef[tone]);
                // Ordinary tones (background below the floor): plain
                // "energy / floor". A tone sitting on a steady interferer
                // (background above the floor) only scores with what it has
                // in excess of its usual level, and in units of that level.
                let nf = rx.noise[tone];
                m[v] = (e[v] - (nf - floor).max(0.0)).max(0.0) / nf.max(floor);
            }
            let (mut i1, mut i2) = if m[1] > m[0] { (1, 0) } else { (0, 1) };
            for v in 2..4 {
                if m[v] > m[i1] {
                    i2 = i1;
                    i1 = v;
                } else if m[v] > m[i2] {
                    i2 = v;
                }
            }
            win[band] = i1;
            conf[band] = if m[i1] > 0.0 { 1.0 - m[i2] / m[i1] } else { 0.0 };
            // follow slow level changes, ignore outliers
            rx.sig += (1.0 / 16.0) * (e[i1].clamp(0.25 * rx.sig, 4.0 * rx.sig) - rx.sig);
            min_conf = min_conf.min(conf[band]);
            rx.m1_sum += e[i1] / rx.noise[band_tone(band, i1, set)];
            rx.conf_sum += conf[band];
            // track the noise floor on the two tones that lost clearly
            for v in 0..4 {
                if v != i1 && v != i2 {
                    let nf = &mut rx.noise[band_tone(band, v, set)];
                    *nf += NOISE_ALPHA * (e[v] - *nf);
                    if *nf < NOISE_ABS_FLOOR {
                        *nf = NOISE_ABS_FLOOR;
                    }
                }
            }
            if n < HEADER_SYMS {
                let o = (n * BANDS + band) * 4;
                self.hdr[o..o + 4].copy_from_slice(&m);
            }
        }

        // early/late timing detector on the winning tones
        self.load(base, SYM_LEN, false);
        let half = SYM_LEN / 2;
        let mut err = 0.0f32;
        for band in 0..BANDS {
            let c = rx.coef[band_tone(band, win[band], set)];
            let early = goertzel(&self.scratch[..half], c);
            let late = goertzel(&self.scratch[half..SYM_LEN], c);
            err += conf[band] * (late - early) / (late + early + 1e-20);
        }
        let adj = (err * (1.0 / BANDS as f32) * LOOP_GAIN * half as f32).clamp(-LOOP_MAX_STEP, LOOP_MAX_STEP);
        rx.t += rx.step + (adj * 65536.0) as i64;
        rx.n += 1;

        if n >= HEADER_SYMS {
            let mut byte = 0u8;
            for (band, &w) in win.iter().enumerate() {
                let shift = 6 - 2 * band;
                byte |= ((w as u8).wrapping_sub(scr >> shift) & 3) << shift;
            }
            self.vals[n - HEADER_SYMS] = byte;
            self.rel[n - HEADER_SYMS] = (min_conf * 255.0) as u8;
        }

        trace!("sym {} base={} win={:?} conf={:.2?} adj={:.2}", n, base, win, conf, adj);
        if rx.n == HEADER_SYMS {
            return match self.decode_header() {
                Some(len) => {
                    rx.len = len;
                    rx.total = HEADER_SYMS + len + parity_len(len);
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
        let mut amp = [0.0f32; HEADER_CELLS * 4];
        for (a, &e) in amp.iter_mut().zip(self.hdr.iter()) {
            *a = sqrtf(e);
        }
        // hard decisions per (symbol, band) cell
        let mut hard = [0u8; HEADER_CELLS];
        for (j, h) in hard.iter_mut().enumerate() {
            let cell = &amp[j * 4..j * 4 + 4];
            let mut best = 0;
            for v in 1..4 {
                if cell[v] > cell[best] {
                    best = v;
                }
            }
            *h = best as u8;
        }
        let mut best_len = 0usize;
        let mut best_metric = -1.0f32;
        let mut best_match = 0usize;
        let mut n_allowed = 0usize;
        for len in 1..=MAX_PAYLOAD {
            if !self.is_allowed(len) {
                continue;
            }
            n_allowed += 1;
            let code = header_nibbles(len as u8);
            let mut metric = 0.0f32;
            let mut matches = 0usize;
            for i in 0..HEADER_SYMS {
                let s = scramble(i);
                let byte = code[2 * i] << 4 | code[2 * i + 1];
                for band in 0..BANDS {
                    let shift = 6 - 2 * band;
                    let v = ((byte >> shift).wrapping_add(s >> shift) & 3) as usize;
                    let cell = i * BANDS + band;
                    metric += amp[cell * 4 + v];
                    matches += (hard[cell] as usize == v) as usize;
                }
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
        let p = parity_len(len);
        let n = len + p;
        let clock_ppm = ((rx.gamma - 1.0) * 1e6) as i32;

        let mut cw = [0u8; MAX_CODEWORD];
        let mut result = Self::try_decode(&self.vals[..n], &self.rel[..n], p, &mut cw);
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
            result = Self::try_decode(&self.prev_vals[..n], &self.prev_rel[..n], p, &mut cw);
            combined = result.is_some();
        }
        match result {
            Some((corrected, erased)) => {
                self.prev_n = 0;
                self.frames_ok += 1;
                self.last = Some(FrameInfo {
                    modem: Modem::Classic,
                    len: len as u8,
                    corrected: corrected as u8,
                    erased: erased as u8,
                    combined,
                    snr_db,
                    clock_ppm,
                });
                Frame::from_slice(&cw[..len])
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

    /// Reed-Solomon decoding with successive erasure of the least reliable
    /// symbols. On success `cw[..n]` holds the corrected codeword and the
    /// result is `(symbols corrected, symbols erased)`.
    fn try_decode(vals: &[u8], rel: &[u8], p: usize, cw: &mut [u8; MAX_CODEWORD]) -> Option<(usize, usize)> {
        let n = vals.len();
        cw[..n].copy_from_slice(vals);
        if let Ok(c) = rs::decode::<Gf256>(&mut cw[..n], p, &[]) {
            return Some((c, 0));
        }
        // indices sorted by ascending reliability (insertion sort, n <= 254)
        let mut order = [0u8; MAX_CODEWORD];
        for i in 0..n {
            let mut j = i;
            while j > 0 && rel[order[j - 1] as usize] > rel[i] {
                order[j] = order[j - 1];
                j -= 1;
            }
            order[j] = i as u8;
        }
        // Keep some parity in reserve for genuine errors so that a wrong
        // codeword is never accepted by pure erasure filling.
        let max_erase = if p >= 32 { p - 16 } else { p / 2 };
        let stride = (p / 10).max(2);
        let mut f = stride;
        while f <= max_erase {
            cw[..n].copy_from_slice(vals);
            if let Ok(c) = rs::decode::<Gf256>(&mut cw[..n], p, &order[..f]) {
                return Some((c, f));
            }
            f += stride;
        }
        None
    }
}

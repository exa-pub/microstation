//! Acoustic echo canceller for full-duplex calls: the microphone stays open while the bot
//! speaks, and what the speaker played is taken out of the microphone signal before it goes to
//! the server, whose voice detector would otherwise hear the bot and interrupt it.
//!
//! The caller gives, every 8 ms (128 samples at 16 kHz), the microphone block and the
//! sample-aligned block of what the speaker played (the reference: on the ES8311 the DAC
//! signal returned in the right I2S slot, decimated exactly like the microphone). Out comes
//! the microphone with the echo removed.
//!
//! Two stages:
//!
//! * **Linear canceller**: a multidelay block frequency-domain adaptive filter (MDF,
//!   partitioned-block frequency-domain NLMS, Soo & Pang 1990), rewritten from speexdsp's
//!   `mdf.c` (Jean-Marc Valin, BSD-3-Clause; copyright notice below) for one microphone and
//!   one speaker, in `f32`. It models `tail_ms` of the echo path (speaker, enclosure, room) in
//!   partitions of 8 ms, with the 256-point real FFT of [`fft`]. What makes it usable in a
//!   conversation is speexdsp's learning-rate control (Valin 2007): the step size of every
//!   frequency bin follows an estimate of how much of the error is still echo (the "leak"
//!   between filter output and error), so near-end speech, which is not echo, slows adaptation
//!   down instead of driving the filter away (double talk). On top of that two filters run: a
//!   background filter that adapts and a foreground filter that produces the output; the
//!   background one is copied over only when it is significantly better, and reset to the
//!   foreground when it got significantly worse. A DC notch and pre-emphasis (0.9) are
//!   applied as in speexdsp.
//! * **Residual echo suppressor** (our own, after speexdsp's `speex_echo_get_residual` and the
//!   echo part of its preprocessor): what the linear filter cannot remove (tail beyond the
//!   filter, speaker non-linearity, misadjustment) is estimated per frequency bin as
//!   `2 x max(leak, -13 dB) x |echo estimate|^2`, held with a decay for the reverberation, and
//!   taken out with a Wiener gain (decision-directed a-priori SNR, floor `suppress_db`) in a
//!   256-point STFT (square-root Hann, 50 % overlap). It adds one block (8 ms) of delay. No
//!   noise suppression: bins without echo pass unchanged.
//!
//! Where this differs from speexdsp, all for cost or found in the tests (`tests/aec.rs`):
//! the gradient constraint runs on one partition every fourth block (speexdsp: two per
//! block); the echo estimate's power spectrum comes from the background filter's circular
//! product instead of one more FFT; the leak estimate may move 4 x faster (`BETA_MAX`); the
//! filter leaves its initial fast-adaptation phase after a fixed amount of adaptation even if
//! the leak is already below 0.03 (speexdsp would then never leave it, and that phase does
//! not slow down for double talk). Divisions per bin use a reciprocal approximation; on the
//! ESP32 the multiply-adds are fused (`madd.s`).
//!
//! The filter state stays when a call ends; keep the canceller between calls so the next call
//! starts converged (the echo path of the device on the desk changes little). [`Aec::reset`]
//! forgets it.
//!
//! Storage: all arrays live in caller storage of [`Aec::storage_len`] `f32`s (30 kB for the
//! default 32 ms tail, + 6.2 kB per further 16 ms; internal RAM on the device: it is read
//! several times per block); the struct itself is about 100 bytes. No allocation, no `f64`.
//! Cost on the ESP32 (m5emu, default settings): 19.9 M instructions per second of audio,
//! 8.3 % of a 240 MHz core; about 14.5 % with the emulator's pipeline model (FPU latency,
//! branches).
//!
//! ```text
//! Copyright (C) 2003-2008 Jean-Marc Valin
//! Redistribution and use in source and binary forms, with or without modification, are
//! permitted provided that the following conditions are met: 1. Redistributions of source code
//! must retain the above copyright notice, this list of conditions and the following
//! disclaimer. 2. Redistributions in binary form must reproduce the above copyright notice,
//! this list of conditions and the following disclaimer in the documentation and/or other
//! materials provided with the distribution. 3. The name of the author may not be used to
//! endorse or promote products derived from this software without specific prior written
//! permission. THIS SOFTWARE IS PROVIDED BY THE AUTHOR "AS IS" AND ANY EXPRESS OR IMPLIED
//! WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND
//! FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
//! ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING,
//! BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
//! PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
//! CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY
//! OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
//! ```

pub mod fft;

use fft::{madd, BINS, N, SPEC, TWIDDLES};

/// Sample rate the canceller runs at.
pub const RATE: u32 = 16_000;
/// Samples per block (8 ms).
pub const BLOCK: usize = 128;
const B: usize = BLOCK;

const PREEMPH: f32 = 0.9;
/// DC notch radius at 16 kHz (speexdsp).
const NOTCH_RADIUS: f32 = 0.982;
/// Smallest leak (residual echo / echo): the filter is never trusted beyond about 23 dB.
const MIN_LEAK: f32 = 0.005;
/// Time constants of the leak estimate. speexdsp: frame / rate, 2 x, 0.5 x; the last one here
/// is 2 x as well: the leak follows a change of the echo path in about 0.5 s instead of 2 s
/// (faster reconvergence in the tests, double talk unchanged).
const SPEC_AVERAGE: f32 = B as f32 / RATE as f32;
const BETA0: f32 = 2.0 * B as f32 / RATE as f32;
const BETA_MAX: f32 = 2.0 * B as f32 / RATE as f32;
/// Foreground / background decision (speexdsp).
const VAR1_SMOOTH: f32 = 0.36;
const VAR2_SMOOTH: f32 = 0.7225;
const VAR1_UPDATE: f32 = 0.5;
const VAR2_UPDATE: f32 = 0.25;
const VAR_BACKTRACK: f32 = 4.0;
/// Residual echo suppressor: decision-directed smoothing; decay of the echo estimate per block
/// (holds it over the reverberation the estimate misses: -1 dB per 8 ms); over-estimation of
/// the residual; the smallest leak it assumes (-13 dB: the leak estimate does not see a
/// residual that is reverberation, such as the room tail after the device was moved).
const RES_DD: f32 = 0.9;
const RES_DECAY: f32 = 0.8;
const RES_OVER: f32 = 2.0;
const RES_LEAK_FLOOR: f32 = 0.05;

/// Settings of an [`Aec`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AecConfig {
    /// Length of the echo path the filter models, rounded up to whole blocks (8 ms). Echo
    /// arriving later is left to the suppressor. Cost and storage grow with it.
    pub tail_ms: u16,
    /// Residual echo suppression on (the product) or off (diagnosis: linear filter only, and
    /// no extra delay).
    pub suppress: bool,
    /// Most attenuation the suppressor applies to a bin, dB.
    pub suppress_db: f32,
}

impl Default for AecConfig {
    fn default() -> Self {
        Self {
            tail_ms: 32,
            suppress: true,
            suppress_db: 40.0,
        }
    }
}

impl AecConfig {
    /// Filter partitions (blocks of tail).
    pub const fn partitions(&self) -> usize {
        let m = (self.tail_ms as usize).div_ceil(B * 1000 / RATE as usize);
        if m < 2 {
            2
        } else {
            m
        }
    }
}

/// Diagnostics of an [`Aec`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AecStats {
    /// Echo return loss enhancement: microphone power over output power, smoothed over the
    /// last ~0.5 s in which the reference was active, dB. Meaningful while only the far end
    /// talks; near-end speech (double talk) lowers it.
    pub erle_db: f32,
    /// The filter's own estimate of the echo it leaves (residual over echo), dB: about
    /// `-erle` of the linear stage once converged, near 0 before. Not fooled by double talk.
    pub leak_db: f32,
    /// The filter has passed its initial adaptation.
    pub adapted: bool,
    /// Times the canceller found itself diverged and reset itself.
    pub resets: u32,
    /// RMS of the echo the linear filter estimated (and took out) in the block that was output
    /// last, in sample units: computed from the reference through the filter, so a voice at
    /// the microphone (double talk) does not change it. With the leak, an estimate of the
    /// echo the output can still hold, independent of what the microphone hears.
    pub echo_rms: f32,
}

/// The echo canceller. `S` is the storage: `&mut [f32]`, `Box<[f32]>`, `Vec<f32>`, ... of at
/// least [`Aec::storage_len`] values.
pub struct Aec<S: AsMut<[f32]>> {
    storage: S,
    core: Core,
}

/// Everything of an [`Aec`] but its storage. Not generic, so that a block's work is compiled
/// in this crate, at its optimisation level, whichever crate instantiates `Aec` (the
/// firmware builds the station and itself for size).
struct Core {
    m: usize,
    suppress: bool,
    min_gain: f32,
    /// Blocks processed.
    count: u32,
    /// Newest reference spectrum in the history ring of `m + 1`.
    head: usize,
    notch: [f32; 2],
    mem_x: f32,
    mem_d: f32,
    mem_e: f32,
    /// De-emphasis state of the echo estimate; its mean square in the newest block and in
    /// the block before (the suppressor's output is one block late).
    mem_y: f32,
    echo_ms: [f32; 2],
    /// Blocks during which adaptation stays frozen (saturated microphone).
    saturated: u32,
    screwed_up: u32,
    adapted: bool,
    sum_adapt: f32,
    pey: f32,
    pyy: f32,
    leak: f32,
    davg1: f32,
    davg2: f32,
    dvar1: f32,
    dvar2: f32,
    erle_in: f32,
    erle_out: f32,
    resets: u32,
}

/// The arrays, carved from the storage.
struct Parts<'a> {
    /// Background (adapting) filter, `m` spectra.
    w: &'a mut [[f32; SPEC]],
    /// Foreground (output) filter, `m` spectra.
    fg: &'a mut [[f32; SPEC]],
    /// Reference spectra, ring of `m + 1`.
    xh: &'a mut [[f32; SPEC]],
    tw: &'a mut [f32],
    /// Square-root Hann window, 256.
    win: &'a mut [f32],
    /// De-emphasis power gain per bin, `1 / |1 - 0.9 e^-iw|^2`.
    deemph: &'a mut [f32],
    /// Pre-emphasised reference, last two blocks.
    x: &'a mut [f32],
    /// Error / foreground output (time), 256.
    e: &'a mut [f32],
    /// Background output (time), 256.
    y: &'a mut [f32],
    /// Microphone block after notch and pre-emphasis; the output block at the end.
    input: &'a mut [f32],
    /// Error spectrum of the last block (adapts the filter in the next one).
    ef: &'a mut [f32],
    t1: &'a mut [f32],
    t2: &'a mut [f32],
    /// Smoothed reference power per bin.
    power: &'a mut [f32],
    /// Step size per bin.
    power_1: &'a mut [f32],
    eh: &'a mut [f32],
    yh: &'a mut [f32],
    rf: &'a mut [f32],
    yf: &'a mut [f32],
    /// Step size per partition.
    prop: &'a mut [f32],
    /// Suppressor: last two blocks of the linear output, overlap-add tail, residual echo
    /// power per bin, and the last block's `gain^2 x posterior SNR`.
    res_out: &'a mut [f32],
    ola: &'a mut [f32],
    echo_psd: &'a mut [f32],
    prior: &'a mut [f32],
}

fn take<'a>(rest: &mut &'a mut [f32], n: usize) -> &'a mut [f32] {
    let (a, b) = core::mem::take(rest).split_at_mut(n);
    *rest = b;
    a
}

fn take_spectra<'a>(rest: &mut &'a mut [f32], n: usize) -> &'a mut [[f32; SPEC]] {
    take(rest, n * SPEC).as_chunks_mut::<SPEC>().0
}

/// Storage besides the filters and the reference history (see [`parts`]).
const FIXED_LEN: usize = TWIDDLES + 5 * N + 2 * B + 3 * SPEC + 9 * BINS;

fn parts(storage: &mut [f32], m: usize) -> Parts<'_> {
    let mut r = storage;
    Parts {
        w: take_spectra(&mut r, m),
        fg: take_spectra(&mut r, m),
        xh: take_spectra(&mut r, m + 1),
        tw: take(&mut r, TWIDDLES),
        win: take(&mut r, N),
        deemph: take(&mut r, BINS),
        x: take(&mut r, N),
        e: take(&mut r, N),
        y: take(&mut r, N),
        input: take(&mut r, B),
        ef: take(&mut r, SPEC),
        t1: take(&mut r, SPEC),
        t2: take(&mut r, SPEC),
        power: take(&mut r, BINS),
        power_1: take(&mut r, BINS),
        eh: take(&mut r, BINS),
        yh: take(&mut r, BINS),
        rf: take(&mut r, BINS),
        yf: take(&mut r, BINS),
        prop: take(&mut r, m),
        res_out: take(&mut r, N),
        ola: take(&mut r, B),
        echo_psd: take(&mut r, BINS),
        prior: take(&mut r, BINS),
    }
}

#[inline]
fn dot(a: &[f32], b: &[f32]) -> f32 {
    // Two sums: independent chains for the FPU's pipeline.
    let (a, b) = (a.as_chunks::<2>().0, b.as_chunks::<2>().0);
    let (s0, s1) = a.iter().zip(b).fold((0.0, 0.0), |(s0, s1), (x, y)| {
        (madd(x[0], y[0], s0), madd(x[1], y[1], s1))
    });
    s0 + s1
}

#[inline(never)]
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
fn power_spectrum(spec: &[f32], out: &mut [f32]) {
    for (o, c) in out.iter_mut().zip(spec.as_chunks::<2>().0) {
        *o = madd(c[0], c[0], c[1] * c[1]);
    }
}

/// Output spectrum of a filter: `acc = sum over j of x[slot j] * f[j]` (complex, per bin),
/// partition `j` of the reference history at `(head + j) % (m + 1)`.
#[inline(never)]
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
fn filter(acc: &mut [f32], xh: &[[f32; SPEC]], f: &[[f32; SPEC]], head: usize) {
    let n = xh.len();
    let acc = acc.as_chunks_mut::<2>().0;
    for (j, fj) in f.iter().enumerate() {
        let xj = xh[(head + j) % n].as_chunks::<2>().0;
        let it = acc.iter_mut().zip(xj).zip(fj.as_chunks::<2>().0);
        if j == 0 {
            for ((o, x), w) in it {
                *o = [x[0] * w[0] - x[1] * w[1], x[0] * w[1] + x[1] * w[0]];
            }
        } else {
            for ((o, x), w) in it {
                o[0] = madd(x[0], w[0], madd(-x[1], w[1], o[0]));
                o[1] = madd(x[0], w[1], madd(x[1], w[0], o[1]));
            }
        }
    }
}

/// The background filter's block: for every partition `j`, the gradient step
/// `w[j] += prop[j] x step x conj(x[slot j + 1]) x e` (complex, per bin; skipped if `step` is
/// `None`), the gradient constraint on partition `constrain` (zero its second half in time:
/// it must stay one block long), then its share of the output spectrum `acc += x[slot j] x
/// w[j]` and its energy. Returns into `prop` the step size per partition for the next block,
/// from those energies (speexdsp's `mdf_adjust_prop`: partitions with more of the echo path,
/// usually the early ones, adapt faster).
#[allow(clippy::too_many_arguments)]
#[inline(never)]
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
fn adapt_and_filter(
    w: &mut [[f32; SPEC]],
    xh: &[[f32; SPEC]],
    head: usize,
    step: Option<(&[f32], &[f32])>,
    constrain: Option<usize>,
    acc: &mut [f32],
    prop: &mut [f32],
    t: &mut [f32],
    tw: &[f32],
) {
    let n = xh.len();
    let acc = acc.as_chunks_mut::<2>().0;
    acc.fill([0.0; 2]);
    let mut max_sum = 1.0f32;
    for (j, wj) in w.iter_mut().enumerate() {
        if let Some((e, step)) = step {
            let p = prop[j];
            let xj = xh[(head + j + 1) % n].as_chunks::<2>().0;
            let it = wj
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(xj)
                .zip(e.as_chunks::<2>().0);
            for (((w, x), e), s) in it.zip(step) {
                let g = p * s;
                w[0] = madd(g, madd(x[0], e[0], x[1] * e[1]), w[0]);
                w[1] = madd(g, madd(x[0], e[1], -(x[1] * e[0])), w[1]);
            }
        }
        if constrain == Some(j) {
            fft::inverse(wj, t, tw);
            t[B..N].fill(0.0);
            fft::forward(t, wj, tw);
        }
        let xj = xh[(head + j) % n].as_chunks::<2>().0;
        // (two sums: independent chains for the FPU's pipeline)
        let (mut e0, mut e1) = (1.0, 0.0);
        for ((o, x), w) in acc.iter_mut().zip(xj).zip(wj.as_chunks::<2>().0) {
            o[0] = madd(x[0], w[0], madd(-x[1], w[1], o[0]));
            o[1] = madd(x[0], w[1], madd(x[1], w[0], o[1]));
            e0 = madd(w[0], w[0], e0);
            e1 = madd(w[1], w[1], e1);
        }
        prop[j] = libm::sqrtf(e0 + e1);
        max_sum = max_sum.max(prop[j]);
    }
    let mut sum = 1.0;
    for q in prop.iter_mut() {
        *q += 0.1 * max_sum;
        sum += *q;
    }
    let k = 0.99 / sum;
    for q in prop.iter_mut() {
        *q *= k;
    }
}

/// Rounded and saturated (`as` saturates).
fn clamp16(v: f32) -> i16 {
    (v + if v >= 0.0 { 0.5 } else { -0.5 }) as i16
}

/// `1 / x` for `x > 0` (normal), relative error below 1e-4: an estimate from the bit pattern
/// and two Newton steps. The FPU has no divide: a division costs ~150 cycles in software.
#[inline]
fn recip(x: f32) -> f32 {
    let mut y = f32::from_bits(0x7EF3_11C7u32.wrapping_sub(x.to_bits()));
    y *= 2.0 - x * y;
    y * (2.0 - x * y)
}

/// The microphone block through the DC notch (`notch` state, speexdsp's `filter_dc_notch16`)
/// and pre-emphasis into `input`. Returns the power of the notched block and whether the
/// microphone clipped.
#[inline(never)]
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
fn mic_in(mic: &[i16], input: &mut [f32], notch: &mut [f32; 2], mem_d: &mut f32) -> (f32, bool) {
    let den2 = NOTCH_RADIUS * NOTCH_RADIUS + 0.7 * (1.0 - NOTCH_RADIUS) * (1.0 - NOTCH_RADIUS);
    let [mut n0, mut n1] = *notch;
    let mut md = *mem_d;
    let mut pow = 0.0;
    let mut clipped = false;
    for (o, &s) in input.iter_mut().zip(mic) {
        clipped |= !(-32000..32000).contains(&s);
        let vin = f32::from(s);
        let vout = n0 + vin;
        n0 = n1 + 2.0 * (NOTCH_RADIUS * vout - vin);
        n1 = vin - den2 * vout;
        let d = NOTCH_RADIUS * vout;
        pow += d * d;
        *o = d - PREEMPH * md;
        md = d;
    }
    *notch = [n0, n1];
    *mem_d = md;
    (pow, clipped)
}

/// The reference block, pre-emphasised, into `x` (after the previous one). Returns its power.
#[inline(never)]
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
fn ref_in(reference: &[i16], x: &mut [f32], mem_x: &mut f32) -> f32 {
    x.copy_within(B.., 0);
    let mut mx = *mem_x;
    let mut pow = 0.0;
    for (o, &s) in x[B..].iter_mut().zip(reference) {
        let r = f32::from(s);
        let v = r - PREEMPH * mx;
        pow += v * v;
        *o = v;
        mx = r;
    }
    *mem_x = mx;
    pow
}

/// `out[i] = a[i] - b[i]`, returns the power of `out`.
#[inline(never)]
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
fn diff(out: &mut [f32], a: &[f32], b: &[f32]) -> f32 {
    for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
        *o = a - b;
    }
    dot(out, out)
}

impl<S: AsMut<[f32]>> Aec<S> {
    /// `f32` values of storage needed for `cfg`.
    pub const fn storage_len(cfg: &AecConfig) -> usize {
        let m = cfg.partitions();
        (3 * m + 1) * SPEC + m + FIXED_LEN
    }

    /// A canceller over `storage`. Panics if the storage is shorter than [`Self::storage_len`].
    pub fn new(cfg: AecConfig, storage: S) -> Self {
        let m = cfg.partitions();
        let mut aec = Self {
            storage,
            core: Core {
                m,
                suppress: cfg.suppress,
                min_gain: libm::powf(10.0, -cfg.suppress_db.abs() / 20.0),
                count: 0,
                head: 0,
                notch: [0.0; 2],
                mem_x: 0.0,
                mem_d: 0.0,
                mem_e: 0.0,
                mem_y: 0.0,
                echo_ms: [0.0; 2],
                saturated: 0,
                screwed_up: 0,
                adapted: false,
                sum_adapt: 0.0,
                pey: 1.0,
                pyy: 1.0,
                leak: 1.0,
                davg1: 0.0,
                davg2: 0.0,
                dvar1: 0.0,
                dvar2: 0.0,
                erle_in: 0.0,
                erle_out: 0.0,
                resets: 0,
            },
        };
        assert!(
            aec.storage.as_mut().len() >= Self::storage_len(&cfg),
            "Aec: storage too short"
        );
        let p = parts(aec.storage.as_mut(), m);
        fft::twiddles(p.tw);
        for (i, w) in p.win.iter_mut().enumerate() {
            *w = libm::sinf(core::f32::consts::PI * i as f32 / N as f32);
        }
        for (k, g) in p.deemph.iter_mut().enumerate() {
            let c = libm::cosf(core::f32::consts::PI * k as f32 / (BINS - 1) as f32);
            *g = 1.0 / (1.0 + PREEMPH * PREEMPH - 2.0 * PREEMPH * c);
        }
        aec.reset();
        aec
    }

    /// Forgets the echo path and all signal history (the tables stay).
    pub fn reset(&mut self) {
        self.core.reset(self.storage.as_mut());
    }

    /// Diagnostics.
    pub fn stats(&self) -> AecStats {
        self.core.stats()
    }

    /// Delay of the output against the microphone, samples (one block with suppression).
    pub fn delay(&self) -> usize {
        self.core.delay()
    }

    /// One block: `mic` and `reference` (what the speaker played, sample-aligned with the
    /// microphone) in, the microphone without echo out. All three are [`BLOCK`] samples.
    pub fn process(&mut self, mic: &[i16], reference: &[i16], out: &mut [i16]) {
        self.core
            .process(self.storage.as_mut(), mic, reference, out);
    }
}

impl Core {
    /// Forgets the echo path and all signal history (the tables stay).
    fn reset(&mut self, storage: &mut [f32]) {
        let p = parts(storage, self.m);
        for s in [p.w, p.fg, p.xh] {
            s.as_flattened_mut().fill(0.0);
        }
        for s in [
            p.x, p.e, p.y, p.input, p.ef, p.t1, p.t2, p.power, p.eh, p.yh, p.rf, p.yf, p.res_out,
            p.ola, p.echo_psd, p.prior,
        ] {
            s.fill(0.0);
        }
        p.power_1.fill(1.0);
        // Ratio of about 10 between the step sizes of the first and the last partition.
        let decay = libm::expf(-2.4 / self.m as f32);
        let mut v = 0.7;
        let mut sum = 0.0;
        for q in p.prop.iter_mut() {
            *q = v;
            sum += v;
            v *= decay;
        }
        for q in p.prop.iter_mut() {
            *q *= 0.8 / sum;
        }
        self.count = 0;
        self.head = 0;
        self.notch = [0.0; 2];
        self.mem_x = 0.0;
        self.mem_d = 0.0;
        self.mem_e = 0.0;
        self.mem_y = 0.0;
        self.echo_ms = [0.0; 2];
        self.saturated = 0;
        self.screwed_up = 0;
        self.adapted = false;
        self.sum_adapt = 0.0;
        self.pey = 1.0;
        self.pyy = 1.0;
        self.leak = 1.0;
        self.davg1 = 0.0;
        self.davg2 = 0.0;
        self.dvar1 = 0.0;
        self.dvar2 = 0.0;
        self.erle_in = 0.0;
        self.erle_out = 0.0;
    }

    /// Diagnostics.
    fn stats(&self) -> AecStats {
        AecStats {
            erle_db: if self.erle_out > 0.0 {
                10.0 * libm::log10f(self.erle_in / self.erle_out)
            } else {
                0.0
            },
            leak_db: 10.0 * libm::log10f(self.leak.max(1e-6)),
            adapted: self.adapted,
            resets: self.resets,
            echo_rms: libm::sqrtf(self.echo_ms[usize::from(self.suppress)]),
        }
    }

    /// Delay of the output against the microphone, samples (one block with suppression).
    fn delay(&self) -> usize {
        if self.suppress {
            B
        } else {
            0
        }
    }

    /// One block: `mic` and `reference` (what the speaker played, sample-aligned with the
    /// microphone) in, the microphone without echo out. All three are [`BLOCK`] samples.
    #[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
    #[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
    #[inline(never)]
    fn process(&mut self, storage: &mut [f32], mic: &[i16], reference: &[i16], out: &mut [i16]) {
        assert!(
            mic.len() == B && reference.len() == B && out.len() == B,
            "Aec: blocks are 128 samples"
        );
        let m = self.m;
        self.count = self.count.wrapping_add(1);
        let count = self.count as usize;
        let ss = 0.35 / m as f32;
        // The head moves back one slot: partition j is at (head + j) % (m + 1).
        self.head = (self.head + m) % (m + 1);
        let head = self.head;
        let mut p = parts(storage, m);

        // ---- input: DC notch and pre-emphasis of the microphone, pre-emphasis of the
        // reference and the spectrum of its last two blocks
        let (mic_pow, clipped) = mic_in(mic, p.input, &mut self.notch, &mut self.mem_d);
        let sxx = ref_in(reference, p.x, &mut self.mem_x);
        fft::forward(p.x, &mut p.xh[head], p.tw);

        // ---- foreground filter: output and error
        filter(p.t1, p.xh, p.fg, head);
        fft::inverse(p.t1, p.e, p.tw);
        let (e_lo, e_hi) = p.e.split_at_mut(B);
        let sff = diff(e_lo, p.input, e_hi);

        // ---- background filter: adapt with the last block's error, output. Gradient
        // constraint as speexdsp's AUMDF variant, but on one partition every fourth block:
        // partition 0 (which adapts most) and the others in turn. speexdsp does partition 0
        // and one other in every block: 3.5 FFTs more per block for 1 to 1.5 dB more linear
        // ERLE in the tests.
        let step = if self.saturated == 0 {
            Some((&p.ef[..], &p.power_1[..]))
        } else {
            self.saturated -= 1;
            None
        };
        let constrain = count.is_multiple_of(4).then(|| {
            if count.is_multiple_of(8) {
                0
            } else {
                1 + (count / 8) % (m - 1)
            }
        });
        adapt_and_filter(p.w, p.xh, head, step, constrain, p.t1, p.prop, p.t2, p.tw);
        // The echo estimate's power spectrum, from the circular product (its zero-padded
        // block's spectrum would cost an FFT; half the power of the circular one is close).
        power_spectrum(p.t1, p.yf);
        p.yf.iter_mut().for_each(|v| *v *= 0.5);
        fft::inverse(p.t1, p.y, p.tw);
        let (e_lo, e_hi) = p.e.split_at_mut(B);
        let dbf = 10.0 + diff(e_lo, e_hi, &p.y[B..]);
        let mut see = diff(e_lo, p.input, &p.y[B..]);

        // ---- foreground / background
        let d = sff - see;
        self.davg1 = 0.6 * self.davg1 + 0.4 * d;
        self.davg2 = 0.85 * self.davg2 + 0.15 * d;
        self.dvar1 = VAR1_SMOOTH * self.dvar1 + 0.16 * sff * dbf;
        self.dvar2 = VAR2_SMOOTH * self.dvar2 + 0.0225 * sff * dbf;
        // A statistically significant reduction of the residual (not Gaussian: careful with
        // the longer tail).
        let update_fg = d * d.abs() > sff * dbf
            || self.davg1 * self.davg1.abs() > VAR1_UPDATE * self.dvar1
            || self.davg2 * self.davg2.abs() > VAR2_UPDATE * self.dvar2;
        let backtrack = !update_fg
            && (-d * d.abs() > VAR_BACKTRACK * sff * dbf
                || -self.davg1 * self.davg1.abs() > VAR_BACKTRACK * self.dvar1
                || -self.davg2 * self.davg2.abs() > VAR_BACKTRACK * self.dvar2);
        if update_fg {
            p.fg.copy_from_slice(p.w);
            // Cross-fade from the old foreground output to the new one.
            for ((e, y), w) in p.e[B..].iter_mut().zip(&p.y[B..]).zip(p.win.iter()) {
                let w = w * w;
                *e = (1.0 - w) * *e + w * y;
            }
        } else if backtrack {
            // The background filter got significantly worse: back to the foreground.
            p.w.copy_from_slice(p.fg);
            p.y[B..].copy_from_slice(&p.e[B..]);
            let (e_lo, e_hi) = p.e.split_at_mut(B);
            diff(e_lo, p.input, e_hi);
            see = sff;
        }
        if update_fg || backtrack {
            self.davg1 = 0.0;
            self.davg2 = 0.0;
            self.dvar1 = 0.0;
            self.dvar2 = 0.0;
        }

        // ---- output of the linear stage (de-emphasis), into the suppressor's frame
        p.res_out.copy_within(B.., 0);
        let (mut mem_e, mut mem_y, mut yy) = (self.mem_e, self.mem_y, 0.0);
        for ((o, x), e) in p.res_out[B..].iter_mut().zip(p.input.iter()).zip(&p.e[B..]) {
            mem_e = x - e + PREEMPH * mem_e;
            *o = mem_e;
            mem_y = e + PREEMPH * mem_y;
            yy = madd(mem_y, mem_y, yy);
        }
        self.mem_e = mem_e;
        self.mem_y = mem_y;
        self.echo_ms = [yy * (1.0 / B as f32), self.echo_ms[0]];
        // Error of the background filter, zero-padded, for the next adaptation; spectra of
        // it and of the background output.
        p.e.copy_within(..B, B);
        p.e[..B].fill(0.0);
        let sey = dot(&p.e[B..], &p.y[B..]);
        let syy = dot(&p.y[B..], &p.y[B..]);
        let sdd = dot(p.input, p.input);
        fft::forward(p.e, p.ef, p.tw);
        power_spectrum(p.ef, p.rf);

        // ---- sanity
        let nf = N as f32;
        let broken = !(syy >= 0.0 && sxx >= 0.0 && see >= 0.0)
            || !(sff < nf * 1e9 && syy < nf * 1e9 && sxx < nf * 1e9);
        if broken {
            // NaN or overflow: reset at once (below).
            self.screwed_up += 50;
        } else if sff / 4.0 > sdd + nf * 10_000.0 / 64.0 {
            // The canceller adds echo instead of removing it; see whether it recovers.
            self.screwed_up += 1;
        } else {
            self.screwed_up = 0;
        }
        if self.screwed_up >= 50 {
            let resets = self.resets + 1;
            self.reset(storage);
            self.resets = resets;
            out.fill(0);
            return;
        }
        see = see.max(nf * 100.0 / 64.0);
        let see_1 = 1.0 / see;

        // ---- reference power per bin; leak: linear regression of the error's power
        // fluctuations on the echo estimate's, per bin, smoothed
        let (mut pey, mut pyy) = (0.0f32, 0.0f32);
        let x0 = p.xh[head].as_chunks::<2>().0;
        let it = p
            .power
            .iter_mut()
            .zip(x0)
            .zip(p.eh.iter_mut())
            .zip(p.yh.iter_mut());
        for ((((pw, c), eh), yh), (&rf, &yf)) in it.zip(p.rf.iter().zip(p.yf.iter())) {
            *pw = (1.0 - ss) * *pw + 1.0 + ss * (c[0] * c[0] + c[1] * c[1]);
            let de = rf - *eh;
            let dy = yf - *yh;
            pey += de * dy;
            pyy += dy * dy;
            *eh = (1.0 - SPEC_AVERAGE) * *eh + SPEC_AVERAGE * rf;
            *yh = (1.0 - SPEC_AVERAGE) * *yh + SPEC_AVERAGE * yf;
        }
        let pyy = libm::sqrtf(pyy);
        let pey = if pyy > 0.0 { pey / pyy } else { 0.0 };
        let alpha = (BETA0 * syy).min(BETA_MAX * see) * see_1;
        self.pey = (1.0 - alpha) * self.pey + alpha * pey;
        self.pyy = ((1.0 - alpha) * self.pyy + alpha * pyy).max(1.0);
        self.pey = self.pey.clamp(MIN_LEAK * self.pyy, self.pyy);
        let leak = self.pey / self.pyy;
        self.leak = leak;

        // Residual to error ratio, at least the echo estimate still found in the error.
        let floor = sey * sey / (1.0 + see * syy);
        let rer = ((0.0001 * sxx + 3.0 * leak * syy) * see_1)
            .max(floor)
            .min(0.5);
        // speexdsp also asks for leak > 0.03 here. A filter that is better than that before the
        // initial phase ends (an echo path as linear as the board's) would then never leave
        // it, and the initial step does not slow down for double talk.
        if !self.adapted && self.sum_adapt > m as f32 {
            self.adapted = true;
        }
        if self.adapted {
            // Step per bin from the part of the error that is still echo.
            let it = p
                .power_1
                .iter_mut()
                .zip(p.power.iter())
                .zip(p.rf.iter().zip(p.yf.iter()));
            for ((p1, pw), (rf, yf)) in it {
                let e = rf + 1.0;
                let r = 0.7 * (leak * yf).min(0.5 * e) + 0.3 * rer * e;
                *p1 = r * recip(e * (pw + 10.0));
            }
        } else {
            // Not adapted yet: a step from the reference-to-error energy ratio.
            let mut rate = 0.0;
            if sxx > nf * 1000.0 / 64.0 {
                rate = (0.25 * sxx).min(0.25 * see) * see_1;
            }
            for (p1, pw) in p.power_1.iter_mut().zip(p.power.iter()) {
                *p1 = rate * recip(pw + 10.0);
            }
            self.sum_adapt += rate;
        }

        // ---- residual echo suppression, or the linear output as it is
        let res = if self.suppress {
            suppress_residual(&mut p, leak, self.min_gain);
            &p.input[..]
        } else {
            &p.res_out[B..]
        };
        let mut pout = 1.0;
        for (o, v) in out.iter_mut().zip(res) {
            *o = clamp16(*v);
            pout += v * v;
        }
        if clipped {
            self.saturated = self.saturated.max(1);
        }

        // ---- ERLE for the diagnostics, while the reference plays
        if sxx > nf * 1000.0 / 64.0 {
            self.erle_in = 0.95 * self.erle_in + 0.05 * (mic_pow + 1.0);
            self.erle_out = 0.95 * self.erle_out + 0.05 * pout;
        }
    }
}

/// Residual echo suppression of the newest block, result in `p.input` (one block late).
/// The echo estimate is the background filter's (`p.yf`, de-emphasised per bin).
#[inline(never)]
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
fn suppress_residual(p: &mut Parts<'_>, leak: f32, min_gain: f32) {
    for ((o, v), w) in p.e.iter_mut().zip(p.res_out.iter()).zip(p.win.iter()) {
        *o = v * w;
    }
    fft::forward(p.e, p.t1, p.tw);
    let l = RES_OVER * leak.max(RES_LEAK_FLOOR);
    let bins =
        p.t1.as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(p.yf.iter().zip(p.deemph.iter()));
    for ((s, (yf, de)), (psd, prior)) in bins.zip(p.echo_psd.iter_mut().zip(p.prior.iter_mut())) {
        let ps = s[0] * s[0] + s[1] * s[1];
        let echo = (RES_DECAY * *psd).max(l * yf * de);
        *psd = echo;
        let gamma = ps * recip(echo + 1e-3);
        let xi = RES_DD * *prior + (1.0 - RES_DD) * (gamma - 1.0).max(0.0);
        let g = (xi * recip(1.0 + xi)).max(min_gain);
        *prior = g * g * gamma;
        s[0] *= g;
        s[1] *= g;
    }
    fft::inverse(p.t1, p.e, p.tw);
    let (lo, hi) = p.e.split_at(B);
    let (wlo, whi) = p.win.split_at(B);
    let it = p
        .input
        .iter_mut()
        .zip(p.ola.iter_mut())
        .zip(lo.iter().zip(hi))
        .zip(wlo.iter().zip(whi));
    for (((o, ola), (a, b)), (wa, wb)) in it {
        *o = *ola + a * wa;
        *ola = b * wb;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn recip_is_close() {
        let mut x = 1e-3f32;
        while x < 1e12 {
            let r = super::recip(x) * x;
            assert!((r - 1.0).abs() < 1e-4, "{x}: {r}");
            x *= 1.37;
        }
    }
}

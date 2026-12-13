//! Fixed-point feature front-end: 16 kHz PCM in, one vector of 32 normalised log-mel features
//! (int8) out per 20 ms.
//!
//! Everything is integer arithmetic with defined rounding, so the features are bit-identical on
//! every target and in the NumPy reference used by the trainer (`tools/wakeword-train/ref.py`).
//!
//! Chain, per sample: DC blocker (one pole, corner about 80 Hz; the PDM microphone path has no
//! high-pass). Per hop of 320 samples: 512-sample window (flat top with 192-sample raised-cosine
//! tapers, which sum to one at this hop), real FFT through a 256-point complex FFT, power
//! spectrum, 32 triangular mel filters between 125 Hz and 7.5 kHz, log2, then subtraction of a
//! running mean per channel (time constant 1.3 s). The last step removes the microphone gain and
//! any fixed frequency response, since both are additive constants per channel in the log domain.

use crate::tables::{BITREV, LOG2_FRAC, MEL_SEG, MEL_W, TAPER, TWIDDLE};

/// Samples per second expected by the detector.
pub const SAMPLE_RATE: u32 = 16_000;
/// Samples between two feature frames (20 ms).
pub const HOP: usize = 320;
/// Analysis window length in samples (32 ms).
pub const FRAME: usize = 512;
/// Number of mel channels per feature frame.
pub const N_MEL: usize = 32;

const TAPER_LEN: usize = 192;
const BIN_LO: usize = 4;
const BIN_HI: usize = 240;
/// Added to every mel energy: the level below which a channel counts as silent.
const FLOOR: u64 = 1 << 16;
/// Running mean: `mean += (x - mean) >> NORM_SHIFT` per frame.
const NORM_SHIFT: u32 = 6;
/// Normalised log2 (Q8) to feature units: one unit is 1/8 of a power octave (0.376 dB).
const FEAT_SHIFT: u32 = 5;
const DC_SHIFT: u32 = 5;

/// What the front-end knows about a frame besides the features.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameInfo {
    /// Mean over the channels of log2(mel energy), Q8: 256 units are a factor of two in power
    /// (3.01 dB). Not normalised: it follows the input level and feeds the energy gate.
    pub level_q8: i32,
}

/// Streaming feature extractor. About 3.3 kB of state, no allocation.
#[derive(Clone)]
pub struct Frontend {
    /// DC blocker: previous input sample and the filter state in Q8.
    dc_prev: i32,
    dc_acc: i32,
    /// The last `FRAME` filtered samples; `fill` of them are valid from index `FRAME - HOP`.
    buf: [i16; FRAME],
    fill: usize,
    re: [i32; 256],
    im: [i32; 256],
    /// Running mean of the log energies, Q(8 + NORM_SHIFT).
    mean: [i32; N_MEL],
    primed: bool,
}

impl Default for Frontend {
    fn default() -> Self {
        Self::new()
    }
}

impl Frontend {
    /// A front-end in its start state (as after [`Frontend::reset`]).
    pub const fn new() -> Self {
        Self {
            dc_prev: 0,
            dc_acc: 0,
            buf: [0; FRAME],
            fill: 0,
            re: [0; 256],
            im: [0; 256],
            mean: [0; N_MEL],
            primed: false,
        }
    }

    /// Forgets all history. The first frame after a reset has all-zero features (the running
    /// mean starts at that frame's energies); features settle within about a second.
    pub fn reset(&mut self) {
        self.dc_prev = 0;
        self.dc_acc = 0;
        self.buf = [0; FRAME];
        self.fill = 0;
        self.mean = [0; N_MEL];
        self.primed = false;
    }

    /// Consumes samples until a frame is complete or the input ends. Returns how many samples
    /// were consumed and, when a frame completed, its info (the features are then in `out`).
    pub fn push(&mut self, samples: &[i16], out: &mut [i8; N_MEL]) -> (usize, Option<FrameInfo>) {
        let take = (HOP - self.fill).min(samples.len());
        let base = FRAME - HOP + self.fill;
        let mut prev = self.dc_prev;
        let mut acc = self.dc_acc;
        for (dst, &s) in self.buf[base..base + take].iter_mut().zip(&samples[..take]) {
            let x = s as i32;
            acc += ((x - prev) << 8) - (acc >> DC_SHIFT);
            prev = x;
            *dst = (acc >> 8).clamp(-32768, 32767) as i16;
        }
        self.dc_prev = prev;
        self.dc_acc = acc;
        self.fill += take;
        if self.fill < HOP {
            return (take, None);
        }
        let info = self.frame(out);
        self.buf.copy_within(HOP.., 0);
        self.fill = 0;
        (take, Some(info))
    }

    fn frame(&mut self, out: &mut [i8; N_MEL]) -> FrameInfo {
        self.window();
        fft256(&mut self.re, &mut self.im);
        let mut mel = [0u64; N_MEL];
        self.mel(&mut mel);
        let mut level = 0i32;
        for ((m, mean), o) in mel.iter().zip(self.mean.iter_mut()).zip(out.iter_mut()) {
            let l = log2_q8(*m + FLOOR);
            level += l;
            if !self.primed {
                *mean = l << NORM_SHIFT;
            }
            let d = l - (*mean >> NORM_SHIFT);
            *mean += d;
            *o = ((d + (1 << (FEAT_SHIFT - 1))) >> FEAT_SHIFT).clamp(-127, 127) as i8;
        }
        self.primed = true;
        FrameInfo {
            level_q8: level / N_MEL as i32,
        }
    }

    /// Windows `buf` (Q4 result) and scatters it, as 256 complex numbers made of sample pairs,
    /// into bit-reversed order.
    #[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
    #[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
    #[inline(never)]
    fn window(&mut self) {
        let buf = &self.buf;
        for (n, &r) in BITREV.iter().enumerate() {
            let r = r as usize;
            self.re[r] = windowed(buf, 2 * n);
            self.im[r] = windowed(buf, 2 * n + 1);
        }
    }

    /// Power spectrum of the real FFT for the bins in use, folded into the mel filters.
    #[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
    #[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
    #[inline(never)]
    fn mel(&self, mel: &mut [u64; N_MEL]) {
        for k in BIN_LO..=BIN_HI {
            let (a, b) = (self.re[k], self.im[k]);
            let (c, d) = (self.re[256 - k], self.im[256 - k]);
            let (sr, di, si, dr) = (a + c, b - d, b + d, a - c);
            let (cs, sn) = (TWIDDLE[2 * k], TWIDDLE[2 * k + 1]);
            // Twice the spectrum of the real input: X = E + w O, from Z = E + jO.
            let xr = sr + mulq31(cs, si) - mulq31(sn, dr);
            let xi = di - mulq31(cs, dr) - mulq31(sn, si);
            let p = ((xr as i64 * xr as i64) as u64 + (xi as i64 * xi as i64) as u64) >> 12;
            let j = MEL_SEG[k - BIN_LO] as usize;
            let w = MEL_W[k - BIN_LO] as u64;
            if j < N_MEL {
                mel[j] += w * p;
            }
            if j > 0 {
                mel[j - 1] += (256 - w) * p;
            }
        }
    }
}

#[inline(always)]
fn windowed(buf: &[i16; FRAME], i: usize) -> i32 {
    let x = buf[i] as i32;
    if i < TAPER_LEN {
        (x * TAPER[i] as i32) >> 11
    } else if i >= FRAME - TAPER_LEN {
        (x * TAPER[FRAME - 1 - i] as i32) >> 11
    } else {
        x << 4
    }
}

/// `(v * w) >> 31` with a Q31 factor, rounding down. On Xtensa this is one `mulsh` plus shifts.
#[inline(always)]
fn mulq31(w: i32, v: i32) -> i32 {
    ((v as i64 * w as i64) >> 31) as i32
}

/// In-place 256-point complex FFT (forward), input in bit-reversed order, no scaling.
/// With inputs below 2^19.5 in magnitude the result stays below 2^27.5.
#[cfg_attr(feature = "ram-hot", allow(unsafe_code))]
#[cfg_attr(feature = "ram-hot", link_section = ".rwtext")]
#[inline(never)]
fn fft256(re: &mut [i32; 256], im: &mut [i32; 256]) {
    // Length 2: w = 1.
    for i in (0..256).step_by(2) {
        let (ar, ai, br, bi) = (re[i], im[i], re[i + 1], im[i + 1]);
        re[i] = ar + br;
        im[i] = ai + bi;
        re[i + 1] = ar - br;
        im[i + 1] = ai - bi;
    }
    // Length 4: w = 1 and -j.
    for i in (0..256).step_by(4) {
        let (ar, ai, br, bi) = (re[i], im[i], re[i + 2], im[i + 2]);
        re[i] = ar + br;
        im[i] = ai + bi;
        re[i + 2] = ar - br;
        im[i + 2] = ai - bi;
        let (ar, ai, br, bi) = (re[i + 1], im[i + 1], re[i + 3], im[i + 3]);
        re[i + 1] = ar + bi;
        im[i + 1] = ai - br;
        re[i + 3] = ar - bi;
        im[i + 3] = ai + br;
    }
    let mut half = 4;
    while half < 256 {
        let step = 256 / half; // index step into the 512th roots
        for j in 0..half {
            let cs = TWIDDLE[2 * j * step];
            let sn = TWIDDLE[2 * j * step + 1];
            let mut a = j;
            while a < 256 {
                let b = a + half;
                let (br, bi) = (re[b], im[b]);
                let tr = mulq31(cs, br) + mulq31(sn, bi);
                let ti = mulq31(cs, bi) - mulq31(sn, br);
                let (ar, ai) = (re[a], im[a]);
                re[a] = ar + tr;
                im[a] = ai + ti;
                re[b] = ar - tr;
                im[b] = ai - ti;
                a += 2 * half;
            }
        }
        half *= 2;
    }
}

/// log2 of a positive integer in Q8, from the position of the leading bit and a 64-entry table.
#[inline]
fn log2_q8(e: u64) -> i32 {
    let lz = e.leading_zeros();
    let exp = 63 - lz as i32;
    // The six bits below the leading one.
    let idx = ((e << lz) >> 57) & 63;
    (exp << 8) + LOG2_FRAC[idx as usize] as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log2_matches_float() {
        for &e in &[
            1u64 << 16,
            65_537,
            100_000,
            123_456_789,
            1 << 40,
            (1 << 50) + 12_345,
            u64::MAX >> 2,
        ] {
            let got = log2_q8(e) as f64 / 256.0;
            let want = (e as f64).log2();
            assert!((got - want).abs() < 0.012, "{e}: {got} vs {want}");
        }
    }

    #[test]
    fn fft_of_a_tone() {
        // A complex exponential at bin 5 lands in bin 5 only.
        let mut re = [0i32; 256];
        let mut im = [0i32; 256];
        for n in 0..256 {
            let ph = 2.0 * core::f64::consts::PI * 5.0 * n as f64 / 256.0;
            re[BITREV[n] as usize] = (ph.cos() * 100_000.0) as i32;
            im[BITREV[n] as usize] = (ph.sin() * 100_000.0) as i32;
        }
        fft256(&mut re, &mut im);
        for k in 0..256 {
            let mag = ((re[k] as f64).powi(2) + (im[k] as f64).powi(2)).sqrt();
            if k == 5 {
                assert!((mag - 25_600_000.0).abs() < 2_000.0, "{mag}");
            } else {
                assert!(mag < 600.0, "bin {k}: {mag}");
            }
        }
    }
}

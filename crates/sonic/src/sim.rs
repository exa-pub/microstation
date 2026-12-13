//! Acoustic channel simulator (host only, feature `sim`).
//!
//! Models the path *phone loudspeaker → room → MEMS microphone → ADC*:
//! speaker non-linearity and band-pass, sample-clock mismatch (by resampling),
//! reverberation (synthetic impulse response), additive noise and
//! interference of several kinds, gain changes, drop-outs, clicks, DC offset
//! and clipping at the ADC.

use std::f64::consts::PI;
use std::vec;
use std::vec::Vec;

use crate::modem::{FrameInfo, Modem, RxStatus, SAMPLE_RATE};
use crate::{chime, classic, modem, Frame};

/// Small deterministic PRNG (xoshiro256**), good enough for simulations.
#[derive(Clone, Debug)]
pub struct SimRng {
    s: [u64; 4],
}

impl SimRng {
    /// Seeded generator.
    pub fn new(seed: u64) -> Self {
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut s = [0u64; 4];
        for v in &mut s {
            z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut x = z;
            x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            *v = x ^ (x >> 31);
        }
        Self { s }
    }
    /// Next 64 random bits.
    pub fn next_u64(&mut self) -> u64 {
        let r = self.s[1].wrapping_mul(5).rotate_left(7).wrapping_mul(9);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        r
    }
    /// Uniform in `[0, 1)`.
    pub fn uniform(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }
    /// Uniform in `[a, b)`.
    pub fn range(&mut self, a: f32, b: f32) -> f32 {
        a + (b - a) * self.uniform()
    }
    /// Uniform integer in `[0, n)`.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
    /// Standard normal.
    pub fn gauss(&mut self) -> f32 {
        let u1 = (self.uniform() as f64).max(1e-12);
        let u2 = self.uniform() as f64;
        ((-2.0 * u1.ln()).sqrt() * (2.0 * PI * u2).cos()) as f32
    }
    /// Random bytes.
    pub fn bytes(&mut self, out: &mut [u8]) {
        for b in out {
            *b = (self.next_u64() >> 32) as u8;
        }
    }
}

// ------------------------------------------------------------------ DSP tools

/// Resample by `ratio = out_rate / in_rate` with a windowed-sinc filter
/// (also used with ratios near 1 to model sample-clock mismatch).
pub fn resample(x: &[f32], ratio: f64) -> Vec<f32> {
    const ZC: f64 = 16.0; // zero crossings on each side
    const SUB: usize = 512; // table resolution per input sample (at fc = 1)
    let fc = if ratio < 1.0 { ratio * 0.94 } else { 0.94 };
    let half = ZC / fc; // support in input samples
    let tlen = (half * SUB as f64).ceil() as usize + 2;
    let mut table = vec![0.0f32; tlen];
    for (i, t) in table.iter_mut().enumerate() {
        let d = i as f64 / SUB as f64; // distance in input samples
        if d >= half {
            break;
        }
        let a = PI * fc * d;
        let sinc = if a.abs() < 1e-9 { 1.0 } else { a.sin() / a };
        let w = d / half;
        // Blackman-Harris-ish window
        let win = 0.42 + 0.5 * (PI * w).cos() + 0.08 * (2.0 * PI * w).cos();
        *t = (fc * sinc * win) as f32;
    }
    let n_out = (x.len() as f64 * ratio).floor() as usize;
    let mut y = Vec::with_capacity(n_out);
    let h = half.ceil() as i64;
    for m in 0..n_out {
        let pos = m as f64 / ratio;
        let c = pos.floor() as i64;
        let mut acc = 0.0f32;
        let lo = (c - h + 1).max(0);
        let hi = (c + h).min(x.len() as i64 - 1);
        for k in lo..=hi {
            let d = (pos - k as f64).abs() * SUB as f64;
            let i = d as usize;
            if i + 1 >= tlen {
                continue;
            }
            let f = (d - i as f64) as f32;
            acc += x[k as usize] * (table[i] + f * (table[i + 1] - table[i]));
        }
        y.push(acc);
    }
    y
}

/// A biquad section (RBJ cookbook), direct form I, processing in place.
#[derive(Clone, Copy, Debug)]
pub struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
}

impl Biquad {
    /// 2nd-order high-pass.
    pub fn highpass(fs: f64, f0: f64, q: f64) -> Self {
        let w = 2.0 * PI * f0 / fs;
        let (s, c) = w.sin_cos();
        let al = s / (2.0 * q);
        let a0 = 1.0 + al;
        Self { b: [(1.0 + c) / 2.0 / a0, -(1.0 + c) / a0, (1.0 + c) / 2.0 / a0], a: [-2.0 * c / a0, (1.0 - al) / a0] }
    }
    /// 2nd-order low-pass.
    pub fn lowpass(fs: f64, f0: f64, q: f64) -> Self {
        let w = 2.0 * PI * f0 / fs;
        let (s, c) = w.sin_cos();
        let al = s / (2.0 * q);
        let a0 = 1.0 + al;
        Self { b: [(1.0 - c) / 2.0 / a0, (1.0 - c) / a0, (1.0 - c) / 2.0 / a0], a: [-2.0 * c / a0, (1.0 - al) / a0] }
    }
    /// Peaking EQ (`gain_db` may be negative for a dip).
    pub fn peak(fs: f64, f0: f64, q: f64, gain_db: f64) -> Self {
        let w = 2.0 * PI * f0 / fs;
        let (s, c) = w.sin_cos();
        let aa = 10f64.powf(gain_db / 40.0);
        let al = s / (2.0 * q);
        let a0 = 1.0 + al / aa;
        Self { b: [(1.0 + al * aa) / a0, -2.0 * c / a0, (1.0 - al * aa) / a0], a: [-2.0 * c / a0, (1.0 - al / aa) / a0] }
    }
    /// Band-pass with 0 dB peak gain.
    pub fn bandpass(fs: f64, f0: f64, q: f64) -> Self {
        let w = 2.0 * PI * f0 / fs;
        let (s, c) = w.sin_cos();
        let al = s / (2.0 * q);
        let a0 = 1.0 + al;
        Self { b: [al / a0, 0.0, -al / a0], a: [-2.0 * c / a0, (1.0 - al) / a0] }
    }
    /// Filter `x` in place.
    pub fn run(&self, x: &mut [f32]) {
        let (mut x1, mut x2, mut y1, mut y2) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for v in x.iter_mut() {
            let x0 = *v as f64;
            let y0 = self.b[0] * x0 + self.b[1] * x1 + self.b[2] * x2 - self.a[0] * y1 - self.a[1] * y2;
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
            *v = y0 as f32;
        }
    }
}

/// A phone's loudspeaker with its low cut at [`PHONE_LOW_CUT_HZ`] (see [`speaker_filter_cut`]).
pub fn speaker_filter(x: &mut [f32], fs: f64) {
    speaker_filter_cut(x, fs, PHONE_LOW_CUT_HZ);
}

/// The low cut of a phone's loudspeaker in the typical room, Hz: phones roll off below
/// 300–500 Hz; the upper end of that range.
pub const PHONE_LOW_CUT_HZ: f32 = 500.0;

/// Small-loudspeaker frequency response: a steep (4th-order) roll-off below `cut_hz`, a
/// resonance, a cabinet dip and a gentle top-end roll-off. `cut_hz = 900` is a tiny speaker
/// (the model this simulator used before the chime), 300–500 a phone's.
pub fn speaker_filter_cut(x: &mut [f32], fs: f64, cut_hz: f32) {
    let cut = cut_hz as f64;
    Biquad::highpass(fs, cut, 0.8).run(x);
    Biquad::highpass(fs, cut * 0.78, 0.7).run(x);
    Biquad::peak(fs, 3200.0, 2.0, 6.0).run(x);
    Biquad::peak(fs, 4600.0, 4.0, -9.0).run(x);
    Biquad::lowpass(fs, (0.44 * fs).min(7000.0), 0.7).run(x);
}

fn fft(re: &mut [f64], im: &mut [f64], inverse: bool) {
    let n = re.len();
    debug_assert!(n.is_power_of_two());
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= n {
        let ang = 2.0 * PI / len as f64 * if inverse { 1.0 } else { -1.0 };
        let (ws, wc) = ang.sin_cos();
        for start in (0..n).step_by(len) {
            let (mut cr, mut ci) = (1.0f64, 0.0f64);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let tr = re[b] * cr - im[b] * ci;
                let ti = re[b] * ci + im[b] * cr;
                re[b] = re[a] - tr;
                im[b] = im[a] - ti;
                re[a] += tr;
                im[a] += ti;
                let ncr = cr * wc - ci * ws;
                ci = cr * ws + ci * wc;
                cr = ncr;
            }
        }
        len <<= 1;
    }
    if inverse {
        let s = 1.0 / n as f64;
        for v in re.iter_mut() {
            *v *= s;
        }
        for v in im.iter_mut() {
            *v *= s;
        }
    }
}

/// Convolve `x` with impulse response `h` (FFT based); output has `x.len()` samples.
pub fn convolve(x: &[f32], h: &[f32]) -> Vec<f32> {
    let n = (x.len() + h.len()).next_power_of_two();
    let mut xr = vec![0.0f64; n];
    let mut xi = vec![0.0f64; n];
    let mut hr = vec![0.0f64; n];
    let mut hi = vec![0.0f64; n];
    for (d, &s) in xr.iter_mut().zip(x) {
        *d = s as f64;
    }
    for (d, &s) in hr.iter_mut().zip(h) {
        *d = s as f64;
    }
    fft(&mut xr, &mut xi, false);
    fft(&mut hr, &mut hi, false);
    for i in 0..n {
        let r = xr[i] * hr[i] - xi[i] * hi[i];
        let im = xr[i] * hi[i] + xi[i] * hr[i];
        xr[i] = r;
        xi[i] = im;
    }
    fft(&mut xr, &mut xi, true);
    xr[..x.len()].iter().map(|&v| v as f32).collect()
}

/// Room reverberation parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reverb {
    /// Reverberation time (60 dB decay) in seconds.
    pub rt60: f32,
    /// Direct-to-reverberant energy ratio in dB (large = dry; around 0 dB at
    /// the room's critical distance; negative = mostly reverberant).
    pub drr_db: f32,
    /// Add a few strong discrete early reflections (table top, device body).
    pub early: bool,
}

/// Synthetic room impulse response: unit direct path, optional early
/// reflections, exponentially decaying Gaussian tail.
pub fn reverb_ir(rng: &mut SimRng, fs: f32, rv: Reverb) -> Vec<f32> {
    let len = (rv.rt60 * fs * 1.1) as usize + 64;
    let mut h = vec![0.0f32; len];
    let gap = (0.002 * fs) as usize;
    let k = 6.908 / (rv.rt60 * fs);
    let mut energy = 0.0f64;
    for (n, v) in h.iter_mut().enumerate().skip(gap) {
        *v = rng.gauss() * (-k * (n - gap) as f32).exp();
        energy += (*v as f64) * (*v as f64);
    }
    let scale = (10f64.powf(-rv.drr_db as f64 / 10.0) / energy).sqrt() as f32;
    for v in h.iter_mut() {
        *v *= scale;
    }
    h[0] = 1.0;
    if rv.early {
        for _ in 0..4 {
            let d = (rng.range(0.0006, 0.012) * fs) as usize;
            let g = rng.range(0.25, 0.7) * if rng.uniform() < 0.5 { -1.0 } else { 1.0 };
            h[d] += g;
        }
    }
    h
}

/// Kinds of additive noise / interference.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NoiseKind {
    /// White Gaussian noise.
    White,
    /// Pink (1/f) noise, typical for room/ventilation noise.
    Pink,
    /// One synthetic talker (voiced formant synthesis + fricatives + pauses).
    Speech,
    /// Three synthetic talkers at once.
    Babble,
    /// Music-like: sustained harmonic notes changing a few times per second.
    Music,
}

fn normalize_power(x: &mut [f32]) {
    let p: f64 = x.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / x.len().max(1) as f64;
    if p > 0.0 {
        let s = (1.0 / p).sqrt() as f32;
        for v in x.iter_mut() {
            *v *= s;
        }
    }
}

fn speech_voice(rng: &mut SimRng, n: usize, fs: f32) -> Vec<f32> {
    let mut src = vec![0.0f32; n];
    let mut fric = vec![0.0f32; n];
    let mut out = vec![0.0f32; n];
    let mut i = 0;
    let mut phase = 0.0f32;
    let base_f0 = rng.range(95.0, 230.0);
    while i < n {
        // one segment: vowel, fricative or pause
        let kind = rng.uniform();
        let dur = (rng.range(0.06, 0.28) * fs) as usize;
        let end = (i + dur).min(n);
        if kind < 0.2 {
            // pause
        } else if kind < 0.38 {
            let amp = rng.range(0.15, 0.6);
            for (j, v) in fric[i..end].iter_mut().enumerate() {
                let e = (PI as f32 * j as f32 / dur as f32).sin();
                *v = amp * e * rng.gauss();
            }
        } else {
            let f0a = base_f0 * rng.range(0.85, 1.25);
            let f0b = f0a * rng.range(0.85, 1.15);
            let amp = rng.range(0.5, 1.0);
            let formants = [rng.range(280.0, 850.0), rng.range(900.0, 2400.0), rng.range(2400.0, 3400.0), rng.range(3400.0, 4300.0)];
            let gains = [1.0f32, 0.7, 0.45, 0.2];
            let mut seg = vec![0.0f32; end - i];
            for (j, v) in seg.iter_mut().enumerate() {
                let x = j as f32 / dur as f32;
                let f0 = f0a + (f0b - f0a) * x;
                phase += f0 / fs;
                if phase >= 1.0 {
                    phase -= 1.0;
                    *v = 1.0; // glottal pulse
                }
                // soften the source a little (spectral tilt)
                *v += -0.02;
            }
            for (f, g) in formants.iter().zip(gains) {
                let mut band = seg.clone();
                Biquad::bandpass(fs as f64, *f as f64, 6.0).run(&mut band);
                for (j, b) in band.iter().enumerate() {
                    let x = j as f32 / dur as f32;
                    let e = (PI as f32 * x).sin().powf(0.5);
                    src[i + j] += amp * g * e * b;
                }
            }
        }
        i = end;
    }
    // fricatives live mostly at 2.5 .. 7 kHz
    Biquad::highpass(fs as f64, 2500.0, 0.7).run(&mut fric);
    Biquad::lowpass(fs as f64, (0.44 * fs as f64).min(7000.0), 0.7).run(&mut fric);
    normalize_power(&mut src);
    for (o, (s, f)) in out.iter_mut().zip(src.iter().zip(fric.iter())) {
        *o = s + 0.5 * f;
    }
    out
}

fn music(rng: &mut SimRng, n: usize, fs: f32) -> Vec<f32> {
    let mut out = vec![0.0f32; n];
    for _voice in 0..3 {
        let mut i = 0;
        while i < n {
            let dur = (rng.range(0.15, 0.6) * fs) as usize;
            let end = (i + dur).min(n);
            let note = 220.0 * 2f32.powf(rng.below(36) as f32 / 12.0);
            let amp = rng.range(0.3, 1.0);
            for j in 0..end - i {
                let t = j as f32 / fs;
                let env = (-3.0 * t).exp() * (1.0 - (-200.0 * t).exp());
                let mut v = 0.0;
                for h in 1..=8 {
                    let f = note * h as f32;
                    if f < 0.45 * fs {
                        v += (2.0 * PI as f32 * f * t).sin() / h as f32;
                    }
                }
                out[i + j] += amp * env * v;
            }
            i = end;
        }
    }
    out
}

/// Generate `n` samples of unit-power noise of the given kind.
pub fn make_noise(rng: &mut SimRng, kind: NoiseKind, n: usize, fs: f32) -> Vec<f32> {
    let mut x = match kind {
        NoiseKind::White => (0..n).map(|_| rng.gauss()).collect::<Vec<f32>>(),
        NoiseKind::Pink => {
            // Paul Kellet's economy pink filter
            let (mut b0, mut b1, mut b2) = (0.0f32, 0.0f32, 0.0f32);
            (0..n)
                .map(|_| {
                    let w = rng.gauss();
                    b0 = 0.99765 * b0 + w * 0.0990460;
                    b1 = 0.96300 * b1 + w * 0.2965164;
                    b2 = 0.57000 * b2 + w * 1.0526913;
                    b0 + b1 + b2 + w * 0.1848
                })
                .collect()
        }
        NoiseKind::Speech => speech_voice(rng, n, fs),
        NoiseKind::Babble => {
            let mut acc = vec![0.0f32; n];
            for _ in 0..3 {
                let v = speech_voice(rng, n, fs);
                let g = rng.range(0.5, 1.0);
                for (a, b) in acc.iter_mut().zip(v) {
                    *a += g * b;
                }
            }
            acc
        }
        NoiseKind::Music => music(rng, n, fs),
    };
    normalize_power(&mut x);
    x
}

// -------------------------------------------------------------------- channel

/// Description of one simulated acoustic channel. `Channel::default()` is a
/// clean loop-back (only random leading/trailing silence and quantisation).
#[derive(Clone, Debug, PartialEq)]
pub struct Channel {
    /// Sample rate the modulator runs at (the phone's output rate).
    pub tx_rate: u32,
    /// Sample-clock mismatch in ppm; positive = tones arrive higher and the
    /// frame shorter (transmitter fast / receiver slow).
    pub clock_ppm: f32,
    /// Apply the small-loudspeaker frequency response.
    pub speaker: bool,
    /// The loudspeaker's low cut, Hz.
    pub speaker_cut_hz: f32,
    /// Loudspeaker/amplifier saturation: `tanh` soft clipping with this drive
    /// (1 = mild, 3 = heavy) applied before the speaker filter.
    pub drive: Option<f32>,
    /// Room reverberation.
    pub reverb: Option<Reverb>,
    /// Additive noise: kind and SNR in dB (signal power over the frame vs.
    /// long-term noise power, full 0‥8 kHz band).
    pub noise: Option<(NoiseKind, f32)>,
    /// A second, independent interferer.
    pub noise2: Option<(NoiseKind, f32)>,
    /// Peak level of the received signal relative to ADC full scale, dB.
    /// Values above 0 clip at the ADC.
    pub level_dbfs: f32,
    /// Periodic gain variation (hand movement / AGC pumping): depth 0‥1 and rate in Hz.
    pub fade: Option<(f32, f32)>,
    /// Abrupt gain change in dB at a random point inside the frame.
    pub gain_step_db: Option<f32>,
    /// Audio drop-out of this many milliseconds at a random point inside the frame.
    pub dropout_ms: Option<f32>,
    /// Loud clicks (per second on average).
    pub clicks_per_s: f32,
    /// Continuous sine interferer: frequency in Hz and level relative to the signal in dB.
    pub jammer: Option<(f32, f32)>,
    /// Range of the random leading noise-only time, seconds.
    pub lead_s: (f32, f32),
    /// Trailing noise-only time, seconds.
    pub tail_s: f32,
    /// DC offset as a fraction of full scale.
    pub dc: f32,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            tx_rate: SAMPLE_RATE,
            clock_ppm: 0.0,
            speaker: false,
            speaker_cut_hz: PHONE_LOW_CUT_HZ,
            drive: None,
            reverb: None,
            noise: None,
            noise2: None,
            level_dbfs: -12.0,
            fade: None,
            gain_step_db: None,
            dropout_ms: None,
            clicks_per_s: 0.0,
            jammer: None,
            lead_s: (0.3, 1.2),
            tail_s: 0.4,
            dc: 0.0,
        }
    }
}

impl Channel {
    /// Pass a transmitted waveform (at `self.tx_rate`, full scale ±1) through
    /// the channel; returns what the device's ADC delivers at 16 kHz.
    pub fn apply(&self, tx: &[f32], rng: &mut SimRng) -> Vec<i16> {
        let fs = SAMPLE_RATE as f32;
        let mut x: Vec<f32> = tx.to_vec();
        if let Some(d) = self.drive {
            let norm = 1.0 / d.tanh();
            for v in x.iter_mut() {
                *v = (d * *v).tanh() * norm;
            }
        }
        let ratio = SAMPLE_RATE as f64 / self.tx_rate as f64 / (1.0 + self.clock_ppm as f64 * 1e-6);
        let mut x = if (ratio - 1.0).abs() < 1e-9 { x } else { resample(&x, ratio) };
        if self.speaker {
            speaker_filter_cut(&mut x, fs as f64, self.speaker_cut_hz);
        }
        if let Some(rv) = self.reverb {
            let h = reverb_ir(rng, fs, rv);
            x.extend(std::iter::repeat_n(0.0, (rv.rt60 * fs * 0.5) as usize));
            x = convolve(&x, &h);
        }
        let n_sig = x.len();
        if let Some((depth, rate)) = self.fade {
            let ph = rng.range(0.0, std::f32::consts::TAU);
            for (i, v) in x.iter_mut().enumerate() {
                let m = 0.5 + 0.5 * (2.0 * PI as f32 * rate * i as f32 / fs + ph).sin();
                *v *= 1.0 - depth * m;
            }
        }
        // normalise the signal: peak = 1
        let peak = x.iter().fold(0.0f32, |m, v| m.max(v.abs())).max(1e-9);
        for v in x.iter_mut() {
            *v /= peak;
        }
        let p_sig: f64 = x.iter().map(|&v| (v as f64) * (v as f64)).sum::<f64>() / n_sig as f64;
        if let Some(db) = self.gain_step_db {
            let at = (rng.range(0.2, 0.8) * n_sig as f32) as usize;
            let g = 10f32.powf(db / 20.0);
            for v in x[at..].iter_mut() {
                *v *= g;
            }
        }
        if let Some(ms) = self.dropout_ms {
            let len = (ms * fs / 1000.0) as usize;
            let at = (rng.range(0.15, 0.8) * n_sig as f32) as usize;
            for v in x.iter_mut().skip(at).take(len) {
                *v = 0.0;
            }
        }

        let lead = (rng.range(self.lead_s.0, self.lead_s.1) * fs) as usize;
        let tail = (self.tail_s * fs) as usize;
        let total = lead + n_sig + tail;
        let mut y = vec![0.0f32; total];
        y[lead..lead + n_sig].copy_from_slice(&x);

        for nz in [self.noise, self.noise2].into_iter().flatten() {
            let (kind, snr_db) = nz;
            let noise = make_noise(rng, kind, total, fs);
            let g = (p_sig / 10f64.powf(snr_db as f64 / 10.0)).sqrt() as f32;
            for (v, n) in y.iter_mut().zip(noise) {
                *v += g * n;
            }
        }
        if let Some((hz, db)) = self.jammer {
            let g = (2.0 * p_sig).sqrt() as f32 * 10f32.powf(db / 20.0);
            let ph = rng.range(0.0, std::f32::consts::TAU);
            for (i, v) in y.iter_mut().enumerate() {
                *v += g * (2.0 * PI as f32 * hz * i as f32 / fs + ph).sin();
            }
        }
        if self.clicks_per_s > 0.0 {
            let count = (self.clicks_per_s * total as f32 / fs).round() as usize;
            for _ in 0..count {
                let at = rng.below(total);
                let amp = rng.range(1.0, 3.0) * if rng.uniform() < 0.5 { -1.0 } else { 1.0 };
                let len = (rng.range(0.0005, 0.004) * fs) as usize;
                for (j, v) in y.iter_mut().skip(at).take(len).enumerate() {
                    *v += amp * (-(j as f32) / (0.3 * len as f32)).exp() * if j % 2 == 0 { 1.0 } else { -0.7 };
                }
            }
        }
        let g = 10f32.powf(self.level_dbfs / 20.0);
        y.iter()
            .map(|&v| ((v * g + self.dc) * 32767.0).round().clamp(-32768.0, 32767.0) as i16)
            .collect()
    }
}

/// Outcome of one simulated transmission.
#[derive(Clone, Debug)]
pub struct Trial {
    /// The payload was received bit-exact.
    pub ok: bool,
    /// A frame was delivered but its content was wrong (should never happen).
    pub wrong: bool,
    /// Diagnostics of the decoded frame, if any.
    pub info: Option<FrameInfo>,
    /// Receiver status after the whole recording was consumed.
    pub status: RxStatus,
}

/// A receiver the simulator can feed: the chime's, the classic one or both at once.
pub trait Listen {
    /// [`chime::Receiver::push`] and its siblings.
    fn listen(&mut self, pcm: &[i16]) -> Option<Frame>;
}

impl Listen for chime::Receiver {
    fn listen(&mut self, pcm: &[i16]) -> Option<Frame> {
        self.push(pcm)
    }
}

impl Listen for classic::Receiver {
    fn listen(&mut self, pcm: &[i16]) -> Option<Frame> {
        self.push(pcm)
    }
}

impl Listen for modem::Receiver {
    fn listen(&mut self, pcm: &[i16]) -> Option<Frame> {
        self.push(pcm)
    }
}

/// Feed a recording to a receiver in randomly sized chunks, like a real
/// audio driver would; returns every decoded frame.
pub fn feed<R: Listen>(rx: &mut R, pcm: &[i16], rng: &mut SimRng) -> Vec<crate::Frame> {
    let mut frames = Vec::new();
    let mut i = 0;
    while i < pcm.len() {
        let n = (64 + rng.below(1000)).min(pcm.len() - i);
        if let Some(f) = rx.listen(&pcm[i..i + n]) {
            frames.push(f);
        }
        i += n;
    }
    frames
}

/// Send one random payload of `len` bytes through `ch` with the chime and try to receive it
/// with the chime's receiver.
pub fn run_trial(ch: &Channel, len: usize, rng: &mut SimRng) -> Trial {
    let mut payload = vec![0u8; len];
    rng.bytes(&mut payload);
    let tx: Vec<f32> = chime::Modulator::new(&payload, ch.tx_rate).expect("valid payload").collect();
    let pcm = ch.apply(&tx, rng);
    let mut rx = chime::Receiver::new();
    let frames = feed(&mut rx, &pcm, rng);
    let ok = frames.iter().any(|f| f.as_bytes() == &payload[..]);
    let wrong = frames.iter().any(|f| f.as_bytes() != &payload[..]);
    Trial { ok, wrong, info: rx.last_frame_info(), status: rx.status() }
}

/// Like [`run_trial`], with `modem`'s sound and the station's receiver: both receivers at once.
pub fn run_trial_dual(modem: Modem, ch: &Channel, len: usize, rng: &mut SimRng) -> Trial {
    let mut payload = vec![0u8; len];
    rng.bytes(&mut payload);
    let tx: Vec<f32> = modem.modulator(&payload, ch.tx_rate).expect("valid payload").collect();
    let pcm = ch.apply(&tx, rng);
    let mut rx = modem::Receiver::new();
    let frames = feed(&mut rx, &pcm, rng);
    let ok = frames.iter().any(|f| f.as_bytes() == &payload[..]);
    let wrong = frames.iter().any(|f| f.as_bytes() != &payload[..]);
    Trial { ok, wrong, info: rx.last_frame_info(), status: rx.status() }
}

// ------------------------------------------------------------------ scenarios

/// A named channel configuration of the robustness test matrix.
#[derive(Clone, Debug)]
pub struct Scenario {
    /// Group heading (one table per group in the report).
    pub group: &'static str,
    /// Short description.
    pub name: std::string::String,
    /// The channel.
    pub channel: Channel,
    /// Payload length in bytes (56 = password up to 15 chars, 105 = up to 64).
    pub len: usize,
    /// Success rate (percent) the regression test insists on for this scenario.
    pub min_ok: u8,
}

fn sc(group: &'static str, name: impl Into<std::string::String>, len: usize, f: impl FnOnce(&mut Channel)) -> Scenario {
    let mut channel = Channel::default();
    f(&mut channel);
    Scenario { group, name: name.into(), channel, len, min_ok: 100 }
}

/// A "phone near the device in a normal room" baseline used by several groups.
pub fn typical_room() -> Channel {
    Channel {
        tx_rate: 48_000,
        speaker: true,
        drive: Some(1.0),
        reverb: Some(Reverb { rt60: 0.4, drr_db: 3.0, early: true }),
        noise: Some((NoiseKind::Pink, 20.0)),
        clock_ppm: 300.0,
        ..Channel::default()
    }
}

/// The full robustness matrix (see the design document for measured results).
pub fn scenarios() -> Vec<Scenario> {
    use std::format;
    let mut v = Vec::new();
    v.push(sc("baseline", "clean loop-back, 16 kHz", 56, |_| {}));
    v.push(sc("baseline", "clean loop-back, 105-byte frame", 105, |_| {}));
    v.push(sc("baseline", "phone at 48 kHz", 56, |c| c.tx_rate = 48_000));
    v.push(sc("baseline", "phone at 44.1 kHz", 56, |c| c.tx_rate = 44_100));
    v.push(sc("baseline", "typical room (48 kHz, speaker, reverb 0.4 s, pink 20 dB, +300 ppm)", 56, |c| *c = typical_room()));
    v.push(sc("baseline", "typical room, 105-byte frame", 105, |c| *c = typical_room()));

    for snr in [10.0, 5.0, 0.0, -3.0, -6.0, -9.0, -12.0] {
        v.push(sc("white noise", format!("white noise, SNR {snr:+} dB"), 56, |c| c.noise = Some((NoiseKind::White, snr))));
    }
    for snr in [0.0, -6.0, -9.0] {
        v.push(sc("white noise", format!("white noise, SNR {snr:+} dB, 105-byte frame"), 105, |c| {
            c.noise = Some((NoiseKind::White, snr))
        }));
    }
    for snr in [10.0, 0.0, -10.0, -15.0, -20.0] {
        v.push(sc("pink noise", format!("pink noise, SNR {snr:+} dB"), 56, |c| c.noise = Some((NoiseKind::Pink, snr))));
    }

    for ppm in [-7000.0, -5000.0, -2500.0, 2500.0, 5000.0, 7000.0] {
        v.push(sc("clock offset", format!("clock offset {:+.2} %", ppm / 1e4), 56, |c| c.clock_ppm = ppm));
    }
    for ppm in [-5000.0, 5000.0] {
        v.push(sc("clock offset", format!("clock offset {:+.2} %, 105-byte frame, white 3 dB", ppm / 1e4), 105, |c| {
            c.clock_ppm = ppm;
            c.noise = Some((NoiseKind::White, 3.0));
        }));
        v.push(sc("clock offset", format!("clock offset {:+.2} %, 44.1 kHz, typical room", ppm / 1e4), 56, |c| {
            *c = typical_room();
            c.tx_rate = 44_100;
            c.clock_ppm = ppm;
        }));
    }

    for cut in [300.0, 400.0, 500.0, 700.0] {
        v.push(sc("speaker", format!("typical room, phone speaker with a low cut at {cut} Hz"), 56, |c| {
            *c = typical_room();
            c.speaker_cut_hz = cut;
        }));
    }
    v.push(sc("speaker", "typical room, tiny speaker with a low cut at 900 Hz", 56, |c| {
        *c = typical_room();
        c.speaker_cut_hz = 900.0;
    }));
    v.push(sc("speaker", "speaker band-pass", 56, |c| c.speaker = true));
    v.push(sc("speaker", "speaker band-pass + mild saturation", 56, |c| {
        c.speaker = true;
        c.drive = Some(1.0)
    }));
    v.push(sc("speaker", "speaker band-pass + heavy saturation (drive 4)", 56, |c| {
        c.speaker = true;
        c.drive = Some(4.0)
    }));
    for lvl in [6.0, 12.0, 24.0] {
        v.push(sc("levels", format!("ADC clipping, signal {lvl:+} dB over full scale"), 56, |c| c.level_dbfs = lvl));
    }
    for lvl in [-40.0, -60.0, -70.0] {
        v.push(sc("levels", format!("quiet signal, peak {lvl} dBFS"), 56, |c| c.level_dbfs = lvl));
    }
    v.push(sc("levels", "DC offset 20 % FS + pink 10 dB", 56, |c| {
        c.dc = 0.2;
        c.noise = Some((NoiseKind::Pink, 10.0))
    }));

    for (rt60, drr) in [(0.3, 6.0), (0.3, 0.0), (0.5, 0.0), (0.5, -3.0), (0.8, 0.0), (0.8, -6.0), (1.2, -3.0)] {
        v.push(sc("reverb", format!("reverb RT60 {rt60} s, DRR {drr:+} dB, early reflections"), 56, |c| {
            c.reverb = Some(Reverb { rt60, drr_db: drr, early: true });
            c.speaker = true;
        }));
    }
    v.push(sc("reverb", "reverb RT60 0.5 s, DRR -3 dB, 105-byte frame, white 10 dB", 105, |c| {
        c.reverb = Some(Reverb { rt60: 0.5, drr_db: -3.0, early: true });
        c.speaker = true;
        c.noise = Some((NoiseKind::White, 10.0));
    }));

    // A phone at a distance in a living room (RT60 0.5 s, critical distance ~1 m): the direct
    // sound falls by 6 dB per doubling of the distance, the room's reverberation and noise
    // stay.
    for (m, drr, snr) in [(0.25, 12.0, 30.0), (0.5, 6.0, 24.0), (1.0, 0.0, 18.0), (2.0, -6.0, 12.0), (3.0, -9.5, 8.5)] {
        v.push(sc("distance", format!("distance {m} m (DRR {drr:+} dB, pink noise {snr:+} dB)"), 56, |c| {
            *c = typical_room();
            c.reverb = Some(Reverb { rt60: 0.5, drr_db: drr, early: true });
            c.noise = Some((NoiseKind::Pink, snr));
        }));
    }

    for (depth, rate) in [(0.7, 2.0), (0.9, 6.0)] {
        v.push(sc("gain", format!("gain wobble depth {depth}, {rate} Hz"), 56, |c| c.fade = Some((depth, rate))));
    }
    for db in [-20.0, 20.0] {
        v.push(sc("gain", format!("abrupt gain step {db:+} dB mid-frame"), 56, |c| {
            c.gain_step_db = Some(db);
            c.level_dbfs = -30.0;
            c.noise = Some((NoiseKind::White, 15.0));
        }));
    }
    for ms in [100.0, 400.0, 900.0] {
        v.push(sc("gain", format!("drop-out {ms} ms"), 56, |c| c.dropout_ms = Some(ms)));
    }

    for (kind, name) in [(NoiseKind::Speech, "speech"), (NoiseKind::Babble, "babble"), (NoiseKind::Music, "music")] {
        for snr in [10.0, 0.0, -6.0] {
            v.push(sc("interference", format!("{name}, SNR {snr:+} dB"), 56, |c| c.noise = Some((kind, snr))));
        }
    }
    v.push(sc("interference", "clicks 5/s (3x signal peak)", 56, |c| c.clicks_per_s = 5.0));
    v.push(sc("interference", "clicks 20/s (3x signal peak)", 56, |c| c.clicks_per_s = 20.0));
    for db in [0.0, 20.0] {
        v.push(sc("interference", format!("sine jammer on a data tone (3 kHz), {db:+} dB"), 56, |c| {
            c.jammer = Some((3000.0, db));
            c.level_dbfs = -30.0;
        }));
    }

    v.push(sc("interference", "sine jammer between tones (3333 Hz), +20 dB", 56, |c| {
        c.jammer = Some((3333.0, 20.0));
        c.level_dbfs = -30.0;
    }));
    // the same within the chime's band: on the note C6, and between A5 and C6
    for db in [0.0, 20.0] {
        v.push(sc("interference", format!("sine jammer on a note (1046.5 Hz), {db:+} dB"), 56, |c| {
            c.jammer = Some((1046.5, db));
            c.level_dbfs = -30.0;
        }));
    }
    v.push(sc("interference", "sine jammer between notes (960 Hz), +20 dB", 56, |c| {
        c.jammer = Some((960.0, 20.0));
        c.level_dbfs = -30.0;
    }));

    v.push(sc("combined", "typical room + speech 5 dB", 56, |c| {
        *c = typical_room();
        c.noise2 = Some((NoiseKind::Speech, 5.0));
    }));
    v.push(sc("combined", "hard: reverb 0.6 s DRR -3 dB, babble 3 dB, -0.5 %, saturation", 56, |c| {
        *c = typical_room();
        c.reverb = Some(Reverb { rt60: 0.6, drr_db: -3.0, early: true });
        c.noise = Some((NoiseKind::Babble, 3.0));
        c.clock_ppm = -5000.0;
        c.drive = Some(2.5);
    }));
    v.push(sc("combined", "hard, 105-byte frame", 105, |c| {
        *c = typical_room();
        c.reverb = Some(Reverb { rt60: 0.6, drr_db: -3.0, early: true });
        c.noise = Some((NoiseKind::Babble, 3.0));
        c.clock_ppm = -5000.0;
        c.drive = Some(2.5);
    }));
    v.push(sc("combined", "far & noisy: reverb 0.8 s DRR -6 dB, pink 0 dB, music 6 dB, +0.5 %, ADC clipping", 56, |c| {
        *c = typical_room();
        c.reverb = Some(Reverb { rt60: 0.8, drr_db: -6.0, early: true });
        c.noise = Some((NoiseKind::Pink, 0.0));
        c.noise2 = Some((NoiseKind::Music, 6.0));
        c.clock_ppm = 5000.0;
        c.level_dbfs = 6.0;
    }));

    // Scenarios beyond the design envelope document where the modem breaks down; the
    // regression test only demands what they reliably deliver (a little under what the
    // pentatonic chime measured, crates/sonic/README.md). The chime's notes are struck again and
    // again, so a reverberant room's ring of the last notes competes with the next ones
    // (the reverberation rows), and its band is where speech and music are loudest.
    const LIMITS: [(&str, u8); 20] = [
        ("SNR -12 dB", 0),
        ("pink noise, SNR -15", 0),
        ("pink noise, SNR -20", 0),
        ("music, SNR -6", 0),
        ("far & noisy", 0),
        ("hard, 105", 35),
        ("hard", 30),
        ("RT60 1.2", 25),
        ("RT60 0.8 s, DRR -6", 55),
        ("RT60 0.8 s, DRR +0", 80),
        ("RT60 0.5 s, DRR -3", 75),
        ("distance 3 m", 60),
        ("distance 2 m", 60),
        ("distance 1 m", 85),
        ("speech, SNR -6", 60),
        ("babble, SNR -6", 60),
        ("music, SNR +0", 70),
        ("on a note (1046.5 Hz), +20", 85),
        ("white noise, SNR -9", 85),
        ("+24 dB", 85),
    ];
    for s in v.iter_mut() {
        s.min_ok = LIMITS.iter().find(|(k, _)| s.name.contains(k)).map_or(100, |&(_, m)| m);
    }
    v
}

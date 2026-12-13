//! Speech-like and noise test signals (feature `synth`).
//!
//! No recordings are needed to test voice code: [`speech`] is a small formant synthesiser
//! (pitch pulses through three vowel resonators, fricative noise bursts, syllable envelopes,
//! pauses between words) that has what detectors key on: syllabic energy modulation, voiced
//! harmonic structure, a speech-shaped spectrum and silent gaps. It does not sound like a
//! person and no recogniser would transcribe it. The exact positions of the words are returned
//! as ground truth.
//!
//! Deterministic for a given seed; `f32` only.

use alloc::vec;
use alloc::vec::Vec;

use crate::filter::Biquad;

/// Small deterministic generator (xorshift32).
#[derive(Debug, Clone)]
pub struct Rng(u32);

impl Rng {
    pub fn new(seed: u32) -> Self {
        Self(seed.wrapping_mul(2_654_435_761).max(1))
    }

    pub fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }

    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f32 {
        (self.next_u32() >> 8) as f32 / (1u32 << 24) as f32
    }

    /// Uniform in `[lo, hi)`.
    pub fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    /// Roughly Gaussian with unit variance (sum of four uniforms).
    pub fn gauss(&mut self) -> f32 {
        let s = self.unit() + self.unit() + self.unit() + self.unit();
        (s - 2.0) * 1.732
    }
}

/// A synthetic utterance and where its words are.
#[derive(Debug, Clone)]
pub struct Utterance {
    pub sample_rate: u32,
    pub samples: Vec<i16>,
    /// Sample ranges `[start, end)` of the words. Between them is silence.
    pub words: Vec<(usize, usize)>,
}

impl Utterance {
    /// Per-sample ground truth: true inside a word.
    pub fn mask(&self) -> Vec<bool> {
        let mut m = vec![false; self.samples.len()];
        for &(a, b) in &self.words {
            m[a..b].fill(true);
        }
        m
    }

    /// First sample of the first word and one past the last sample of the last word.
    pub fn span(&self) -> (usize, usize) {
        (
            self.words.first().map_or(0, |w| w.0),
            self.words.last().map_or(0, |w| w.1),
        )
    }
}

const VOWELS: [[f32; 3]; 5] = [
    [730.0, 1090.0, 2440.0],
    [270.0, 2290.0, 3010.0],
    [300.0, 870.0, 2240.0],
    [530.0, 1840.0, 2480.0],
    [570.0, 840.0, 2410.0],
];
const VOWEL_GAINS: [f32; 3] = [1.0, 0.5, 0.25];
/// Centre frequencies of the fricatives ("s", "sh", "f").
const FRICATIVES: [(f32, f32, f32); 3] = [
    (5200.0, 2.0, 0.25),
    (2600.0, 1.5, 0.35),
    (3800.0, 0.7, 0.12),
];

fn raised_cos(x: f32) -> f32 {
    0.5 - 0.5 * libm::cosf(core::f32::consts::PI * x.clamp(0.0, 1.0))
}

/// Synthesises `words` words with `lead_ms` of silence before, `tail_ms` after, and pauses of
/// 80..250 ms between them. The RMS over the words is `level_rms`.
pub fn speech(
    sample_rate: u32,
    seed: u32,
    words: usize,
    level_rms: u16,
    lead_ms: u32,
    tail_ms: u32,
) -> Utterance {
    let rate = sample_rate as f32;
    let ms = |m: f32| (rate * m / 1000.0) as usize;
    let mut rng = Rng::new(seed);
    let mut x: Vec<f32> = vec![0.0; ms(lead_ms as f32)];
    let mut spans = Vec::new();
    // Speaker: base pitch between a low male and a high female voice.
    let base_f0 = rng.range(95.0, 230.0);
    let nyq = rate * 0.45;
    for w in 0..words {
        let start = x.len();
        let syllables = 1 + (rng.next_u32() % 3) as usize;
        for s in 0..syllables {
            // Optional fricative onset.
            if rng.unit() < 0.45 {
                let (fc, q, gain) = FRICATIVES[(rng.next_u32() % 3) as usize];
                let mut bp = Biquad::bandpass(sample_rate, fc.min(nyq), q);
                let n = ms(rng.range(50.0, 110.0));
                for i in 0..n {
                    let env = raised_cos(i as f32 / (n as f32 * 0.3))
                        * raised_cos((n - i) as f32 / (n as f32 * 0.3));
                    x.push(bp.step(rng.gauss()) * gain * env);
                }
            }
            // Vowel: glottal pulses through three resonators.
            let v = VOWELS[(rng.next_u32() % 5) as usize];
            let mut res = [
                Biquad::bandpass(sample_rate, v[0].min(nyq), v[0] / 90.0),
                Biquad::bandpass(sample_rate, v[1].min(nyq), v[1] / 110.0),
                Biquad::bandpass(sample_rate, v[2].min(nyq), v[2] / 170.0),
            ];
            let mut tilt = Biquad::lowpass(sample_rate, 900.0, 0.7);
            let n = ms(rng.range(110.0, 260.0));
            // Pitch falls over the word, with a little jitter.
            let f0_start = base_f0 * rng.range(0.95, 1.2) * (1.0 - 0.08 * s as f32);
            let f0_end = f0_start * rng.range(0.8, 0.95);
            let stress = rng.range(0.6, 1.0);
            let mut phase = 0.0f32;
            for i in 0..n {
                let t = i as f32 / n as f32;
                let f0 = f0_start + (f0_end - f0_start) * t;
                phase += f0 / rate;
                let pulse = if phase >= 1.0 {
                    phase -= 1.0;
                    1.0 + 0.1 * rng.gauss()
                } else {
                    0.0
                };
                // Pulse plus a little aspiration noise, tilted like a glottal source.
                let src = tilt.step(pulse * 12.0 + 0.02 * rng.gauss());
                let mut y = 0.0;
                for (r, g) in res.iter_mut().zip(VOWEL_GAINS) {
                    y += r.step(src) * g;
                }
                let env = raised_cos(t / 0.15) * raised_cos((1.0 - t) / 0.3);
                x.push(y * env * stress);
            }
        }
        spans.push((start, x.len()));
        if w + 1 < words {
            let gap = ms(rng.range(80.0, 250.0));
            x.resize(x.len() + gap, 0.0);
        }
    }
    x.resize(x.len() + ms(tail_ms as f32), 0.0);
    // Normalise the level over the words.
    let (mut sum, mut count) = (0.0f32, 0usize);
    for &(a, b) in &spans {
        for v in &x[a..b] {
            sum += v * v;
        }
        count += b - a;
    }
    let scale = if count > 0 && sum > 0.0 {
        f32::from(level_rms) / libm::sqrtf(sum / count as f32)
    } else {
        0.0
    };
    let samples = x
        .iter()
        .map(|v| libm::roundf(v * scale).clamp(-32768.0, 32767.0) as i16)
        .collect();
    Utterance {
        sample_rate,
        samples,
        words: spans,
    }
}

/// Background noise types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoiseKind {
    /// Flat spectrum (hiss).
    White,
    /// -3 dB per octave (room, traffic).
    Pink,
    /// Mains hum: 50 Hz and harmonics with a little hiss.
    Hum,
    /// Fan: low-passed noise with blade tones.
    Fan,
}

/// `len` samples of stationary noise at `level_rms`.
pub fn noise(kind: NoiseKind, sample_rate: u32, seed: u32, len: usize, level_rms: u16) -> Vec<i16> {
    let mut rng = Rng::new(seed ^ 0x5EED_0000);
    let rate = sample_rate as f32;
    let tau = core::f32::consts::TAU;
    let mut x: Vec<f32> = Vec::with_capacity(len);
    match kind {
        NoiseKind::White => x.extend((0..len).map(|_| rng.gauss())),
        NoiseKind::Pink => {
            // Paul Kellet's economy filter.
            let (mut b0, mut b1, mut b2) = (0.0f32, 0.0f32, 0.0f32);
            for _ in 0..len {
                let w = rng.gauss();
                b0 = 0.99765 * b0 + w * 0.0990460;
                b1 = 0.96300 * b1 + w * 0.2965164;
                b2 = 0.57000 * b2 + w * 1.0526913;
                x.push(b0 + b1 + b2 + w * 0.1848);
            }
        }
        NoiseKind::Hum => {
            for i in 0..len {
                let t = i as f32 / rate;
                let mut v = 0.0;
                for (h, g) in [(1.0, 1.0), (2.0, 0.6), (3.0, 0.5), (5.0, 0.25), (7.0, 0.1)] {
                    v += g * libm::sinf(tau * 50.0 * h * t + h);
                }
                x.push(v + 0.05 * rng.gauss());
            }
        }
        NoiseKind::Fan => {
            let mut lp = Biquad::lowpass(sample_rate, 500.0, 0.7);
            for i in 0..len {
                let t = i as f32 / rate;
                let tones =
                    0.5 * libm::sinf(tau * 118.0 * t) + 0.3 * libm::sinf(tau * 236.0 * t + 1.0);
                x.push(lp.step(rng.gauss()) * 2.5 + tones + 0.15 * rng.gauss());
            }
        }
    }
    let sum: f32 = x.iter().map(|v| v * v).sum();
    let scale = if sum > 0.0 {
        f32::from(level_rms) / libm::sqrtf(sum / len.max(1) as f32)
    } else {
        0.0
    };
    x.iter()
        .map(|v| libm::roundf(v * scale).clamp(-32768.0, 32767.0) as i16)
        .collect()
}

/// `count` short clicks (door, key, handling noise) of the given peak at random places.
pub fn clicks(sample_rate: u32, seed: u32, len: usize, count: usize, peak: u16) -> Vec<i16> {
    let mut rng = Rng::new(seed ^ 0xC11C_0000);
    let mut x = vec![0i16; len];
    let dur = (sample_rate / 500).max(4) as usize; // 2 ms
    for _ in 0..count {
        if len <= dur {
            break;
        }
        let at = (rng.next_u32() as usize) % (len - dur);
        for (i, s) in x[at..at + dur].iter_mut().enumerate() {
            let env = 1.0 - i as f32 / dur as f32;
            *s = (rng.gauss() * 0.5 * env * f32::from(peak)).clamp(-32768.0, 32767.0) as i16;
        }
    }
    x
}

/// Adds `src` to `dst` (saturating), from sample `at` on.
pub fn mix(dst: &mut [i16], at: usize, src: &[i16]) {
    for (d, s) in dst.iter_mut().skip(at).zip(src) {
        *d = d.saturating_add(*s);
    }
}

/// `src` scaled by `gain` (linear).
pub fn scaled(src: &[i16], gain: f32) -> Vec<i16> {
    src.iter()
        .map(|s| libm::roundf(f32::from(*s) * gain).clamp(-32768.0, 32767.0) as i16)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::level::rms;

    #[test]
    fn speech_is_deterministic_bursty_and_at_the_requested_level() {
        let a = speech(16_000, 7, 6, 3000, 300, 500);
        let b = speech(16_000, 7, 6, 3000, 300, 500);
        assert_eq!(a.samples, b.samples);
        assert_ne!(a.samples, speech(16_000, 8, 6, 3000, 300, 500).samples);
        assert_eq!(a.words.len(), 6);
        assert_eq!(a.span().0, 4800);
        assert!(a.samples[..4800].iter().all(|s| *s == 0));
        let active: Vec<i16> = a
            .words
            .iter()
            .flat_map(|&(s, e)| a.samples[s..e].iter().copied())
            .collect();
        assert!((2900..=3100).contains(&rms(&active)), "{}", rms(&active));
        for pair in a.words.windows(2) {
            let gap = &a.samples[pair[0].1..pair[1].0];
            assert!(gap.len() >= 16 * 80 && gap.iter().all(|s| *s == 0));
        }
        assert_eq!(a.mask().iter().filter(|m| **m).count(), active.len());
        // Works at the call rate too.
        assert_eq!(speech(24_000, 1, 2, 2000, 0, 0).sample_rate, 24_000);
    }

    #[test]
    fn noises_have_the_requested_level() {
        for kind in [
            NoiseKind::White,
            NoiseKind::Pink,
            NoiseKind::Hum,
            NoiseKind::Fan,
        ] {
            let n = noise(kind, 16_000, 3, 32_000, 500);
            assert!((480..=520).contains(&rms(&n)), "{kind:?}: {}", rms(&n));
        }
        let c = clicks(16_000, 1, 16_000, 5, 20_000);
        assert!(c.iter().filter(|s| **s != 0).count() <= 5 * 32);
        let mut d = [30_000i16; 4];
        mix(&mut d, 2, &[10_000, -100]);
        assert_eq!(d, [30_000, 30_000, 32_767, 29_900]);
        assert_eq!(scaled(&[100, -100], 0.5), [50, -50]);
    }
}

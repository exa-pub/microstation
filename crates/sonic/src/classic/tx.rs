//! Transmitter: frame bytes → PCM samples at any sample rate.

use alloc::vec::Vec;
use libm::{cosf, sinf};

use super::{
    build_symbols, ModemError, BANDS, LEAD_LEN, MAX_SYMS, NO_TONE, SAMPLE_RATE, SYM_LEN, TAIL_LEN, TONE_DIV, TONE_FIRST,
};

/// Peak amplitude of the sum of all tones of a symbol (full scale = 1.0).
const PEAK_AMPLITUDE: f32 = 0.9;
/// Peak amplitude of the lead-in tone.
const LEAD_AMPLITUDE: f32 = 0.25;
/// Grid index of the lead-in tone (16 · 62.5 Hz = 1000 Hz, below the data band).
const LEAD_GRID: u64 = 16;
/// Raised-cosine edge of every symbol, in receiver samples (4 ms).
const RAMP: f32 = 64.0;
/// Fade-in / fade-out of the lead-in tone, in receiver samples.
const LEAD_FADE_IN: f32 = 800.0;
const LEAD_FADE_OUT: f32 = 320.0;

const PI: f32 = core::f32::consts::PI;

/// Streaming modulator. Produces `f32` samples in `[-0.9, 0.9]`.
///
/// The waveform is synthesised directly at the requested output rate (use the
/// audio device's native rate, typically 48000 or 44100 Hz, so that no
/// resampler is needed).
#[derive(Clone)]
pub struct Modulator {
    syms: [[u8; BANDS]; MAX_SYMS],
    n_syms: usize,
    rate: u64,
    pos: u64,
    total: u64,
}

impl Modulator {
    /// Prepare the waveform of a frame carrying `payload` (1‥127 bytes).
    pub fn new(payload: &[u8], sample_rate: u32) -> Result<Self, ModemError> {
        if !(8000..=192_000).contains(&sample_rate) {
            return Err(ModemError::BadSampleRate);
        }
        let mut syms = [[NO_TONE; BANDS]; MAX_SYMS];
        let n_syms = build_symbols(payload, &mut syms)?;
        let rate = sample_rate as u64;
        let rx_samples = (LEAD_LEN + n_syms * SYM_LEN + TAIL_LEN) as u64;
        let total = (rx_samples * rate).div_ceil(SAMPLE_RATE as u64);
        Ok(Self { syms, n_syms, rate, pos: 0, total })
    }

    /// Total number of samples the modulator will produce.
    pub fn total_samples(&self) -> usize {
        self.total as usize
    }

    /// Samples not yet produced.
    pub fn remaining(&self) -> usize {
        (self.total - self.pos) as usize
    }

    /// Output sample rate.
    pub fn sample_rate(&self) -> u32 {
        self.rate as u32
    }

    #[inline]
    fn tone(&self, grid: u64, num: u64) -> f32 {
        // phase in turns = grid · num / (TONE_DIV · rate), computed exactly
        let den = TONE_DIV as u64 * self.rate;
        let rem = (grid * num) % den;
        sinf(2.0 * PI * (rem as f32 / den as f32))
    }

    fn sample_at(&self, i: u64) -> f32 {
        // time in units of 1/(SAMPLE_RATE · rate) seconds
        let t = i * SAMPLE_RATE as u64;
        let lead_end = LEAD_LEN as u64 * self.rate;
        if t < lead_end {
            let u = t as f32 / self.rate as f32; // receiver samples
            let left = LEAD_LEN as f32 - u;
            let env = if u < LEAD_FADE_IN {
                0.5 - 0.5 * cosf(PI * u / LEAD_FADE_IN)
            } else if left < LEAD_FADE_OUT {
                0.5 - 0.5 * cosf(PI * left / LEAD_FADE_OUT)
            } else {
                1.0
            };
            return LEAD_AMPLITUDE * env * self.tone(LEAD_GRID, t);
        }
        let rel = t - lead_end;
        let sym_units = SYM_LEN as u64 * self.rate;
        let s = (rel / sym_units) as usize;
        if s >= self.n_syms {
            return 0.0;
        }
        let num = rel - s as u64 * sym_units;
        let u = num as f32 / self.rate as f32;
        let left = SYM_LEN as f32 - u;
        let env = if u < RAMP {
            0.5 - 0.5 * cosf(PI * u / RAMP)
        } else if left < RAMP {
            0.5 - 0.5 * cosf(PI * left / RAMP)
        } else {
            1.0
        };
        let mut acc = 0.0f32;
        let mut count = 0u32;
        for &t in &self.syms[s] {
            if t != NO_TONE {
                acc += self.tone(TONE_FIRST as u64 + t as u64, num);
                count += 1;
            }
        }
        PEAK_AMPLITUDE / count as f32 * env * acc
    }

    /// Fill `out` with the next samples; returns how many were written
    /// (less than `out.len()` only at the end of the waveform).
    pub fn fill(&mut self, out: &mut [f32]) -> usize {
        let n = out.len().min(self.remaining());
        for o in &mut out[..n] {
            *o = self.sample_at(self.pos);
            self.pos += 1;
        }
        n
    }
}

impl Iterator for Modulator {
    type Item = f32;
    fn next(&mut self) -> Option<f32> {
        if self.pos >= self.total {
            return None;
        }
        let v = self.sample_at(self.pos);
        self.pos += 1;
        Some(v)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining(), Some(self.remaining()))
    }
}

impl ExactSizeIterator for Modulator {}

/// Modulate a frame into `f32` samples (range ±0.9).
pub fn modulate_f32(payload: &[u8], sample_rate: u32) -> Result<Vec<f32>, ModemError> {
    Ok(Modulator::new(payload, sample_rate)?.collect())
}

/// Modulate a frame into 16-bit PCM.
pub fn modulate_i16(payload: &[u8], sample_rate: u32) -> Result<Vec<i16>, ModemError> {
    Ok(Modulator::new(payload, sample_rate)?.map(|v| (v * 32767.0) as i16).collect())
}

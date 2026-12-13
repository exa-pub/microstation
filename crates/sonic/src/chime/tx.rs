//! Transmitter: frame bytes → PCM samples at any sample rate.

use alloc::vec::Vec;
use libm::{cosf, expf, sinf};

use super::{
    build_symbols, ModemError, ATTACK, DECAY, LEAD_LEN, MAX_SYMS, NOTE_GAIN, NOTE_HZ, NO_NOTE, RING_CUT, SAMPLE_RATE,
    SYM_LEN, TAIL_LEN,
};

/// Amplitude of a note of gain 1 struck alone (a preamble note); a data symbol's two notes
/// get half of it each. The highest peak of 3000 random frames is 0.89 (with the ring of the
/// previous notes); a rarer one is limited to ±0.9.
const AMPLITUDE: f32 = 0.82;
/// Peak limit of the waveform.
const PEAK: f32 = 0.9;
/// Peak amplitude of the lead-in tone (relative to [`AMPLITUDE`]).
const LEAD_LEVEL: f32 = 0.24;
/// The lead-in tone: C5, the melody's first note.
const LEAD_HZ: f32 = NOTE_HZ[0];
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
    syms: [(u8, u8); MAX_SYMS],
    n_syms: usize,
    rate: u64,
    pos: u64,
    total: u64,
}

/// `sin(2π·hz·u / 16000)` for `u` receiver samples (phase reduced before `sinf`).
#[inline]
fn osc(hz: f32, u: f32) -> f32 {
    let turns = hz * (1.0 / SAMPLE_RATE as f32) * u;
    sinf(2.0 * PI * (turns - (turns as u32) as f32))
}

/// Sum of the notes of one symbol, `u` receiver samples after it was struck.
#[inline]
fn notes(sym: (u8, u8), u: f32) -> f32 {
    if sym.1 == NO_NOTE {
        let n = sym.0 as usize;
        NOTE_GAIN[n] * osc(NOTE_HZ[n], u)
    } else {
        let (a, b) = (sym.0 as usize, sym.1 as usize);
        0.5 * (NOTE_GAIN[a] * osc(NOTE_HZ[a], u) + NOTE_GAIN[b] * osc(NOTE_HZ[b], u))
    }
}

impl Modulator {
    /// Prepare the waveform of a frame carrying `payload` (1‥127 bytes).
    pub fn new(payload: &[u8], sample_rate: u32) -> Result<Self, ModemError> {
        if !(8000..=192_000).contains(&sample_rate) {
            return Err(ModemError::BadSampleRate);
        }
        let mut syms = [(NO_NOTE, NO_NOTE); MAX_SYMS];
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
            return AMPLITUDE * LEAD_LEVEL * env * osc(LEAD_HZ, u);
        }
        let rel = t - lead_end;
        let sym_units = SYM_LEN as u64 * self.rate;
        let s = (rel / sym_units) as usize;
        let u = (rel - s as u64 * sym_units) as f32 / self.rate as f32;
        let sym = SYM_LEN as f32;
        let mut acc = 0.0f32;
        if s < self.n_syms {
            // the symbol's notes: struck, then decaying
            let mut env = expf(-u / DECAY);
            if u < ATTACK {
                env *= 0.5 - 0.5 * cosf(PI * u / ATTACK);
            }
            acc += env * notes(self.syms[s], u);
            // the ring of the previous symbol's notes, cut by a short fade
            if s > 0 && u < RING_CUT {
                let env = expf(-(u + sym) / DECAY) * (0.5 + 0.5 * cosf(PI * u / RING_CUT));
                acc += env * notes(self.syms[s - 1], u + sym);
            }
        } else if s == self.n_syms && u < TAIL_LEN as f32 {
            // the last notes ring out and fade to silence
            let env = expf(-(u + sym) / DECAY) * (0.5 + 0.5 * cosf(PI * u / TAIL_LEN as f32));
            acc += env * notes(self.syms[s - 1], u + sym);
        }
        (AMPLITUDE * acc).clamp(-PEAK, PEAK)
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

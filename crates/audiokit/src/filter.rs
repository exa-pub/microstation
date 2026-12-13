//! DC blocker and biquad filters.
//!
//! The ESP32 PDM microphone path has no hardware high-pass: its output carries a DC offset and
//! low-frequency drift, which upsets level-based decisions (VAD, AGC, barge-in). Run
//! [`DcBlocker`] (or a 2nd-order [`Biquad::highpass`]) first.

use core::f32::consts::PI;

/// First-order high-pass in fixed point: `y[n] = g (x[n] - x[n-1]) + a y[n-1]`.
/// 16 bytes of state, two 32x32 multiplications per sample, no FPU.
#[derive(Debug, Clone)]
pub struct DcBlocker {
    a_q15: i32,
    g_q15: i32,
    x1: i32,
    /// Previous output with 12 fractional bits (keeps the filter free of DC limit cycles).
    y1: i32,
}

impl DcBlocker {
    /// `cutoff_hz` is the -3 dB point; 60..120 Hz suits a voice microphone.
    pub fn new(sample_rate: u32, cutoff_hz: u16) -> Self {
        let k = libm::tanf(PI * f32::from(cutoff_hz.max(1)) / sample_rate.max(1) as f32);
        let a = ((1.0 - k) / (1.0 + k)).clamp(0.0, 0.99997);
        let g = (1.0 + a) / 2.0;
        Self {
            a_q15: (a * 32768.0 + 0.5) as i32,
            g_q15: (g * 32768.0 + 0.5) as i32,
            x1: 0,
            y1: 0,
        }
    }

    /// Filters a block in place.
    pub fn process(&mut self, frame: &mut [i16]) {
        let (a, g) = (i64::from(self.a_q15), i64::from(self.g_q15));
        let (mut x1, mut y1) = (self.x1, self.y1);
        for s in frame {
            let x = i32::from(*s);
            let d = i64::from((x - x1) << 12);
            let y = ((g * d + a * i64::from(y1)) >> 15) as i32;
            x1 = x;
            y1 = y;
            *s = ((y + (1 << 11)) >> 12).clamp(-32768, 32767) as i16;
        }
        self.x1 = x1;
        self.y1 = y1;
    }

    pub fn reset(&mut self) {
        self.x1 = 0;
        self.y1 = 0;
    }
}

/// Second-order section in `f32` (transposed direct form II). 28 bytes.
#[derive(Debug, Clone)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    /// From normalised coefficients (`a0 = 1`).
    pub const fn from_coefficients(b0: f32, b1: f32, b2: f32, a1: f32, a2: f32) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn design(sample_rate: u32, freq_hz: f32, q: f32) -> (f32, f32) {
        let w = 2.0 * PI * freq_hz / sample_rate.max(1) as f32;
        (libm::cosf(w), libm::sinf(w) / (2.0 * q.max(0.05)))
    }

    /// High-pass; `q = 0.7071` is Butterworth.
    pub fn highpass(sample_rate: u32, freq_hz: f32, q: f32) -> Self {
        let (c, alpha) = Self::design(sample_rate, freq_hz, q);
        let a0 = 1.0 + alpha;
        Self::from_coefficients(
            (1.0 + c) / 2.0 / a0,
            -(1.0 + c) / a0,
            (1.0 + c) / 2.0 / a0,
            -2.0 * c / a0,
            (1.0 - alpha) / a0,
        )
    }

    /// Low-pass; `q = 0.7071` is Butterworth.
    pub fn lowpass(sample_rate: u32, freq_hz: f32, q: f32) -> Self {
        let (c, alpha) = Self::design(sample_rate, freq_hz, q);
        let a0 = 1.0 + alpha;
        Self::from_coefficients(
            (1.0 - c) / 2.0 / a0,
            (1.0 - c) / a0,
            (1.0 - c) / 2.0 / a0,
            -2.0 * c / a0,
            (1.0 - alpha) / a0,
        )
    }

    /// Band-pass with unity gain at the centre.
    pub fn bandpass(sample_rate: u32, freq_hz: f32, q: f32) -> Self {
        let (c, alpha) = Self::design(sample_rate, freq_hz, q);
        let a0 = 1.0 + alpha;
        Self::from_coefficients(
            alpha / a0,
            0.0,
            -alpha / a0,
            -2.0 * c / a0,
            (1.0 - alpha) / a0,
        )
    }

    #[inline]
    pub fn step(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    /// Filters a block in place (saturating).
    pub fn process(&mut self, frame: &mut [i16]) {
        for s in frame {
            let y = self.step(f32::from(*s));
            *s = libm::roundf(y).clamp(-32768.0, 32767.0) as i16;
        }
    }

    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::level::rms;
    use std::vec::Vec;

    fn sine(rate: u32, hz: f64, amp: f64, dc: f64, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| {
                (dc + amp * (i as f64 * hz * std::f64::consts::TAU / f64::from(rate)).sin()).round()
                    as i16
            })
            .collect()
    }

    #[test]
    fn dc_blocker_removes_offset_and_keeps_speech_band() {
        let mut f = DcBlocker::new(16_000, 80);
        let mut x = sine(16_000, 1000.0, 5000.0, 3000.0, 16_000);
        f.process(&mut x);
        let tail = &x[8000..];
        let mean: f64 = tail.iter().map(|s| f64::from(*s)).sum::<f64>() / tail.len() as f64;
        assert!(mean.abs() < 1.0, "DC left: {mean}");
        let want = 5000.0 / 2f64.sqrt();
        assert!(
            (f64::from(rms(tail)) - want).abs() < want * 0.01,
            "1 kHz gain: {}",
            rms(tail)
        );
        // -3 dB at the cutoff, about -12 dB at a quarter of it.
        for (hz, lo, hi) in [(80.0, -3.4, -2.6), (20.0, -13.0, -11.5), (300.0, -0.4, 0.0)] {
            f.reset();
            let mut x = sine(16_000, hz, 8000.0, 0.0, 32_000);
            f.process(&mut x);
            let db = 20.0 * (f64::from(rms(&x[16_000..])) / (8000.0 / 2f64.sqrt())).log10();
            assert!((lo..=hi).contains(&db), "{hz} Hz: {db:.2} dB");
        }
    }

    #[test]
    fn dc_blocker_settles_to_exact_zero_and_survives_full_scale_steps() {
        let mut f = DcBlocker::new(16_000, 100);
        let mut x = [32767i16; 16_000];
        f.process(&mut x);
        assert!((f64::from(x[0]) - 32767.0 * f64::from(f.g_q15) / 32768.0).abs() <= 1.0);
        assert!(x[15_000..].iter().all(|s| *s == 0), "no limit cycle");
        let mut y = [-32768i16; 4];
        f.process(&mut y);
        assert_eq!(y[0], -32768, "a 2x step saturates instead of wrapping");
    }

    #[test]
    fn biquad_responses() {
        let gain_db = |f: &mut Biquad, hz: f64| {
            f.reset();
            let mut x = sine(16_000, hz, 8000.0, 0.0, 16_000);
            f.process(&mut x);
            20.0 * (f64::from(rms(&x[8000..])) / (8000.0 / 2f64.sqrt())).log10()
        };
        let mut hp = Biquad::highpass(16_000, 100.0, core::f32::consts::FRAC_1_SQRT_2);
        assert!((gain_db(&mut hp, 100.0) + 3.0).abs() < 0.2);
        assert!(gain_db(&mut hp, 25.0) < -23.0);
        assert!(gain_db(&mut hp, 1000.0).abs() < 0.1);
        let mut lp = Biquad::lowpass(16_000, 2000.0, core::f32::consts::FRAC_1_SQRT_2);
        assert!((gain_db(&mut lp, 2000.0) + 3.0).abs() < 0.2);
        assert!(gain_db(&mut lp, 200.0).abs() < 0.1);
        assert!(gain_db(&mut lp, 7000.0) < -20.0);
        let mut bp = Biquad::bandpass(16_000, 1000.0, 4.0);
        assert!(gain_db(&mut bp, 1000.0).abs() < 0.2);
        assert!(gain_db(&mut bp, 250.0) < -15.0);
    }
}

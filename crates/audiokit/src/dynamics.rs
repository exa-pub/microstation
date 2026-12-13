//! Level control: soft clip, peak limiter, automatic gain control.

use crate::level::{db_to_ratio, peak, rms};

/// Level at which [`soft_clip`] starts to bend.
pub const SOFT_CLIP_KNEE: i32 = 24_000;

/// Maps any `i32` sample value to `i16`: linear up to [`SOFT_CLIP_KNEE`], then a parabola that
/// reaches full scale smoothly (continuous slope), flat beyond. Odd-symmetric.
#[inline]
pub fn soft_clip(x: i32) -> i16 {
    const R: i32 = 32_767 - SOFT_CLIP_KNEE;
    let mag = x.unsigned_abs().min(i32::MAX as u32) as i32;
    if mag <= SOFT_CLIP_KNEE {
        return x as i16;
    }
    // y = K + R (1 - (1 - t)^2), t = (|x| - K) / 2R clamped to 1.
    let over = (mag - SOFT_CLIP_KNEE).min(2 * R);
    let rem = 2 * R - over; // (1 - t) * 2R
    let y = SOFT_CLIP_KNEE + R - ((i64::from(rem) * i64::from(rem)) / i64::from(4 * R)) as i32;
    if x < 0 {
        -y as i16
    } else {
        y as i16
    }
}

/// Applies a Q12 gain with soft clipping.
pub fn gain_soft_clip(frame: &mut [i16], gain_q12: i32) {
    for s in frame {
        *s = soft_clip((i32::from(*s) * gain_q12) >> 12);
    }
}

/// Peak limiter without look-ahead: instant attack, exponential release. Peaks above the
/// threshold are scaled down to it; what the attack misses is caught by [`soft_clip`].
/// 12 bytes of state.
#[derive(Debug, Clone)]
pub struct Limiter {
    threshold: u32,
    release_q15: u32,
    env: u32,
}

impl Limiter {
    /// `threshold`: peak ceiling (e.g. 28000); `release_ms`: time for the gain reduction to
    /// fall to 37 %.
    pub fn new(sample_rate: u32, threshold: u16, release_ms: u16) -> Self {
        let n = (sample_rate.max(1) as f32) * f32::from(release_ms.max(1)) / 1000.0;
        let r = libm::expf(-1.0 / n);
        Self {
            threshold: u32::from(threshold.max(1)),
            release_q15: (r * 32768.0) as u32,
            env: 0,
        }
    }

    pub fn process(&mut self, frame: &mut [i16]) {
        for s in frame {
            let mag = u32::from(s.unsigned_abs());
            let decayed = (self.env * self.release_q15) >> 15;
            self.env = mag.max(decayed);
            if self.env > self.threshold {
                let y = (i64::from(*s) * i64::from(self.threshold)) / i64::from(self.env);
                *s = soft_clip(y as i32);
            }
        }
    }

    /// Current gain reduction as a Q15 factor (32768 = none).
    pub fn reduction_q15(&self) -> u32 {
        if self.env > self.threshold {
            (self.threshold << 15) / self.env
        } else {
            1 << 15
        }
    }

    pub fn reset(&mut self) {
        self.env = 0;
    }
}

/// Settings of [`Agc`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgcConfig {
    /// RMS level speech is brought to (3000 is about -21 dBFS).
    pub target_rms: u16,
    /// Largest and smallest gain.
    pub max_gain_db: f32,
    pub min_gain_db: f32,
    /// Blocks quieter than this (after the current gain is removed, i.e. at the input) are
    /// taken for background noise: the gain is held, not raised.
    pub gate_rms: u16,
    /// How fast the gain falls when the signal is too loud, and rises when it is too quiet.
    pub attack_db_per_s: f32,
    pub release_db_per_s: f32,
    /// Output peaks never exceed this: the gain is cut at once for a block that would.
    pub ceiling: u16,
}

impl Default for AgcConfig {
    fn default() -> Self {
        Self {
            target_rms: 3000,
            max_gain_db: 24.0,
            min_gain_db: -20.0,
            gate_rms: 120,
            attack_db_per_s: 60.0,
            release_db_per_s: 8.0,
            ceiling: 29_000,
        }
    }
}

/// Slow automatic gain control for a microphone, block based. The gain moves towards
/// `target / block RMS` at a limited rate, is held during silence so that noise is not pumped
/// up, and is cut immediately when a block would exceed the ceiling. The gain is ramped
/// linearly inside each block. About 40 bytes of state.
///
/// Feed blocks of 10..30 ms. Do not run it in front of the echo logic of
/// [`crate::turn::TurnManager`] (a varying gain changes the speaker-to-microphone coupling it
/// learns); run it on what is sent to the server.
#[derive(Debug, Clone)]
pub struct Agc {
    cfg: AgcConfig,
    sample_rate: u32,
    gain_db: f32,
    /// Gain at the end of the previous block, Q12.
    gain_q12: i32,
}

impl Agc {
    pub fn new(sample_rate: u32, cfg: AgcConfig) -> Self {
        Self {
            cfg,
            sample_rate: sample_rate.max(1),
            gain_db: 0.0,
            gain_q12: 1 << 12,
        }
    }

    /// Current gain in dB.
    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }

    /// Sets the gain (the value a stream starts with; default 0 dB).
    pub fn set_gain_db(&mut self, db: f32) {
        self.gain_db = db.clamp(self.cfg.min_gain_db, self.cfg.max_gain_db);
        self.gain_q12 = (db_to_ratio(self.gain_db) * 4096.0) as i32;
    }

    /// Changes the largest gain and the gate while the stream runs: for a caller that
    /// measures the background noise (a gate just above it, and no more gain than keeps it
    /// quiet). A gain above the new limit comes down with the next blocks, at the attack rate.
    pub fn set_limits(&mut self, max_gain_db: f32, gate_rms: u16) {
        self.cfg.max_gain_db = max_gain_db.max(self.cfg.min_gain_db);
        self.cfg.gate_rms = gate_rms;
    }

    pub fn reset(&mut self) {
        self.gain_db = 0.0;
        self.gain_q12 = 1 << 12;
    }

    pub fn process(&mut self, frame: &mut [i16]) {
        if frame.is_empty() {
            return;
        }
        let level = rms(frame);
        let block_s = frame.len() as f32 / self.sample_rate as f32;
        if self.gain_db > self.cfg.max_gain_db {
            // (the limit was lowered: see `set_limits`)
            self.gain_db =
                (self.gain_db - self.cfg.attack_db_per_s * block_s).max(self.cfg.max_gain_db);
        }
        if level > self.cfg.gate_rms {
            let want_db = (20.0
                * libm::log10f(f32::from(self.cfg.target_rms.max(1)) / f32::from(level)))
            .clamp(self.cfg.min_gain_db, self.cfg.max_gain_db);
            if want_db < self.gain_db {
                self.gain_db = (self.gain_db - self.cfg.attack_db_per_s * block_s).max(want_db);
            } else {
                self.gain_db = (self.gain_db + self.cfg.release_db_per_s * block_s).min(want_db);
            }
        }
        let mut gain = db_to_ratio(self.gain_db);
        // Never let this block clip.
        let pk = f32::from(peak(frame));
        if pk * gain > f32::from(self.cfg.ceiling) {
            gain = f32::from(self.cfg.ceiling) / pk;
            self.gain_db = 20.0 * libm::log10f(gain);
        }
        let end = (gain * 4096.0) as i32;
        let start = self
            .gain_q12
            .min((f32::from(self.cfg.ceiling) / pk.max(1.0) * 4096.0) as i32);
        // Linear ramp from the previous gain, with 8 more fractional bits (no division per
        // sample).
        let step = ((end - start) << 8) / frame.len() as i32;
        let mut g = start << 8;
        for s in frame.iter_mut() {
            g += step;
            *s = soft_clip((i32::from(*s) * (g >> 8)) >> 12);
        }
        self.gain_q12 = end;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn sine(amp: f64, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| (amp * (i as f64 * 440.0 * std::f64::consts::TAU / 16_000.0).sin()) as i16)
            .collect()
    }

    #[test]
    fn soft_clip_is_linear_then_smooth_and_bounded() {
        for x in [-24_000, -1, 0, 1, 12_345, 24_000] {
            assert_eq!(i32::from(soft_clip(x)), x);
        }
        assert_eq!(soft_clip(i32::MAX), 32_767);
        assert_eq!(soft_clip(i32::MIN), -32_767);
        assert_eq!(soft_clip(24_000 + 2 * 8767), 32_767);
        let mut prev = soft_clip(20_000);
        for x in (20_000..60_000).step_by(7) {
            let y = soft_clip(x);
            assert!(y >= prev, "monotonic at {x}");
            assert!(i32::from(y) <= x);
            assert_eq!(soft_clip(-x), -y);
            prev = y;
        }
        // Slope just above the knee is close to 1.
        assert!(soft_clip(24_100) >= 24_099);
    }

    #[test]
    fn limiter_holds_the_ceiling() {
        let mut lim = Limiter::new(16_000, 20_000, 50);
        let mut quiet = sine(10_000.0, 1600);
        let copy = quiet.clone();
        lim.process(&mut quiet);
        assert_eq!(quiet, copy, "below the threshold nothing changes");
        let mut loud = sine(32_000.0, 3200);
        lim.process(&mut loud);
        assert!(peak(&loud) <= 20_000);
        assert!(
            peak(&loud[1600..]) >= 19_000,
            "steady state sits at the threshold"
        );
        assert!(lim.reduction_q15() < 32_768);
        // Release: after silence the gain is back.
        lim.process(&mut [0i16; 16_000]);
        assert_eq!(lim.reduction_q15(), 32_768);
    }

    #[test]
    fn agc_brings_quiet_and_loud_speech_to_the_target() {
        for amp in [600.0, 4000.0, 30_000.0] {
            let mut agc = Agc::new(16_000, AgcConfig::default());
            let mut last = 0;
            for _ in 0..250 {
                let mut block = sine(amp, 320);
                agc.process(&mut block);
                last = rms(&block);
                assert!(peak(&block) <= 29_100);
            }
            assert!(
                (2700..=3300).contains(&last),
                "input {amp}: output rms {last}, gain {} dB",
                agc.gain_db()
            );
        }
    }

    #[test]
    fn agc_does_not_pump_up_silence_and_never_clips_a_sudden_shout() {
        let mut agc = Agc::new(16_000, AgcConfig::default());
        for _ in 0..100 {
            agc.process(&mut sine(500.0, 320));
        }
        let raised = agc.gain_db();
        assert!(raised > 10.0);
        for _ in 0..200 {
            let mut noise = sine(60.0, 320);
            agc.process(&mut noise);
        }
        assert_eq!(agc.gain_db(), raised, "gain is held below the gate");
        let mut shout = sine(30_000.0, 320);
        agc.process(&mut shout);
        assert!(peak(&shout) <= 29_100, "peak {}", peak(&shout));
        agc.reset();
        assert_eq!(agc.gain_db(), 0.0);
    }
}

//! Speaker volume: a perceptual volume curve that reaches above unity gain, and the look-ahead
//! peak limiter that keeps the boosted signal below full scale.
//!
//! The service's speech is mastered well below full scale (calls: speech at -19 dBFS RMS,
//! peaks at -1.2 dBFS; spoken replies -21.6 / -4.8 dBFS, measured on the Core2). Unity gain at
//! the top of the volume range leaves a small speaker quiet; more gain needs a limiter, or the
//! peaks clip. [`gain_q12`] maps 0..=100 % to a cubic curve that ends at +12 dB (unity at
//! 63 %); [`VolumeLimiter`] applies that gain and pulls the peaks down to [`CEILING`].
//!
//! ```
//! use audiokit::volume::{gain_q12, VolumeLimiter, CEILING};
//!
//! let mut out = VolumeLimiter::new(24_000, gain_q12(100));
//! let loud = [30_000i16, -30_000].repeat(400);
//! let y: Vec<i16> = loud.iter().map(|&s| out.sample(s)).collect();
//! assert!(y.iter().all(|s| s.unsigned_abs() <= CEILING as u16));
//! ```

/// The gain at 100 %: x4 (+12.0 dB), Q12.
pub const MAX_GAIN_Q12: i32 = 4 * 4096;

/// Peak ceiling of the limiter's output: -0.77 dBFS. Above the sonic modem's peaks (0.9 of
/// full scale), so data tones at unity gain pass untouched.
pub const CEILING: i32 = 30_000;

/// Samples per gain step. The gain ramps linearly across one block (the attack time).
pub const BLOCK: usize = 32;

/// The limiter's delay in samples (its look-ahead): 2.7 ms at 24 kHz, 4 ms at 16 kHz.
pub const DELAY: usize = 2 * BLOCK;

/// After a block that needed less gain, the gain is held this long before it rises again:
/// longer than half a period down to 50 Hz, so a steady loud tone or vowel sees a constant
/// gain (no ripple, no distortion).
const HOLD_MS: u32 = 10;

/// Time constant of the release (the gain's approach back to the volume).
const RELEASE_MS: u32 = 60;

/// The volume curve: `percent` (0..=100) to a linear gain in Q12 (4096 = unity).
///
/// `gain = 4 (v / 100)^3`: a cubic law (as PulseAudio's volume), +12 dB at 100 %, unity at
/// 63 %, -6 dB at 50 %, -24 dB at 25 %, silent at 0.
pub fn gain_q12(percent: u8) -> i32 {
    let v = u64::from(percent.min(100));
    (v * v * v * MAX_GAIN_Q12 as u64 / 1_000_000) as i32
}

/// Volume gain followed by a look-ahead peak limiter, sample by sample, in integer math.
///
/// The input is delayed by [`DELAY`] samples. For every [`BLOCK`] the gain that keeps the
/// block's peak at [`CEILING`] is known one block ahead; the applied gain ramps linearly from
/// block edge to block edge, and both edges of a block stay at or below that block's gain, so
/// no output sample exceeds the ceiling (exact, not approximate) and the gain never steps
/// (no clicks). It falls within one block (attack 1.3 ms at 24 kHz), is held for 10 ms, and
/// rises back towards the volume with a 60 ms time constant. A signal whose peaks stay below
/// the ceiling after the volume gain comes out as `(x * gain) >> 12`, bit-exact.
///
/// Cost: per sample one multiply and about a dozen simple operations; per block one division
/// when the block is limited. State: 128 bytes of delay line and 28 bytes.
#[derive(Debug, Clone)]
pub struct VolumeLimiter {
    ring: [i16; DELAY],
    pos: usize,
    /// Largest |input| of the block being taken in.
    peak: i32,
    /// The volume, Q12: the gain when nothing is limited.
    vol: i32,
    /// Applied gain (Q20) and its per-sample step.
    g: i32,
    step: i32,
    /// The gain at the end of the current ramp (Q12).
    target: i32,
    /// The allowed gain (Q12) of the newest complete block.
    next: i32,
    hold: u16,
    hold_blocks: u16,
    /// Fraction of the remaining distance to the volume recovered per block, Q15.
    release_q15: i32,
}

impl VolumeLimiter {
    /// `gain_q12`: the volume gain (see [`gain_q12`]), at most x8.
    pub fn new(sample_rate: u32, gain_q12: i32) -> Self {
        let rate = sample_rate.max(1);
        let vol = gain_q12.clamp(0, 8 * 4096 - 1);
        let hold = (rate * HOLD_MS).div_ceil(1000 * BLOCK as u32);
        let release = (BLOCK as u32 * 32_768 * 1000) / (rate * RELEASE_MS);
        Self {
            ring: [0; DELAY],
            pos: 0,
            peak: 0,
            vol,
            g: vol << 8,
            step: 0,
            target: vol,
            next: vol,
            hold: 0,
            hold_blocks: hold.min(u32::from(u16::MAX)) as u16,
            release_q15: release.clamp(1, 32_768) as i32,
        }
    }

    /// Takes one input sample, returns the output sample [`DELAY`] samples behind it.
    #[inline]
    pub fn sample(&mut self, x: i16) -> i16 {
        let i = self.pos & (DELAY - 1);
        let old = self.ring[i];
        self.ring[i] = x;
        let mag = i32::from(x).abs();
        if mag > self.peak {
            self.peak = mag;
        }
        let y = (i32::from(old) * (self.g >> 8)) >> 12;
        self.g += self.step;
        self.pos = (i + 1) & (DELAY - 1);
        if self.pos & (BLOCK - 1) == 0 {
            self.block();
        }
        y as i16
    }

    /// In place: every sample through [`Self::sample`].
    pub fn process(&mut self, frame: &mut [i16]) {
        for s in frame {
            *s = self.sample(*s);
        }
    }

    /// A block has been taken in: the gain ramp for the block that comes out next (the one
    /// before it).
    #[cold]
    fn block(&mut self) {
        let p = core::mem::take(&mut self.peak);
        let room = CEILING << 12;
        // the gain this block allows (p * vol fits: 32768 * 32767)
        let allowed = if p * self.vol <= room {
            self.vol
        } else {
            room / p
        };
        // the block coming out next and the one after it
        let lim = self.next.min(allowed);
        self.next = allowed;
        let cur = self.target;
        let t = if lim <= cur {
            // (also when the limit only holds the gain where it is: a steady tone)
            self.hold = self.hold_blocks;
            lim
        } else if self.hold > 0 {
            self.hold -= 1;
            cur
        } else if cur < self.vol {
            let up = (((self.vol - cur) * self.release_q15) >> 15).max(1);
            (cur + up).min(lim)
        } else {
            cur
        };
        self.g = cur << 8;
        // (an arithmetic shift rounds down: the ramp never ends above `t`)
        self.step = ((t - cur) << 8) >> BLOCK.trailing_zeros();
        self.target = t;
    }

    /// The gain at the end of the current ramp, Q12 (the volume when nothing is limited).
    pub fn gain_q12(&self) -> i32 {
        self.target
    }

    /// Clears the delay line (its samples are dropped) and returns to the volume gain.
    pub fn reset(&mut self) {
        *self = Self {
            ring: [0; DELAY],
            pos: 0,
            peak: 0,
            g: self.vol << 8,
            step: 0,
            target: self.vol,
            next: self.vol,
            hold: 0,
            ..self.clone()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    fn sine(amp: f64, hz: f64, rate: f64, n: usize) -> Vec<i16> {
        (0..n)
            .map(|i| (amp * (i as f64 * hz * std::f64::consts::TAU / rate).sin()).round() as i16)
            .collect()
    }

    /// A deterministic speech-like test signal: noise bursts with a syllable envelope and
    /// isolated spikes, scaled so that its peak is `peak`.
    fn speechy(n: usize, peak: f64) -> Vec<i16> {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0
        };
        let mut lp = 0.0;
        let x: Vec<f64> = (0..n)
            .map(|i| {
                let syl = (i as f64 / 24_000.0 * 4.0 * std::f64::consts::PI)
                    .sin()
                    .abs();
                lp = 0.7 * lp + 0.3 * rnd();
                let spike = if i % 997 == 0 { 3.0 } else { 1.0 };
                syl * syl * lp * spike
            })
            .collect();
        let top = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        x.iter().map(|v| (v * peak / top).round() as i16).collect()
    }

    fn run(lim: &mut VolumeLimiter, x: &[i16]) -> Vec<i16> {
        // the delay line's contents come out after the input: feed silence to flush it
        let mut y: Vec<i16> = x.iter().map(|&s| lim.sample(s)).collect();
        y.extend((0..DELAY).map(|_| lim.sample(0)));
        y.split_off(DELAY)
    }

    fn max_abs(y: &[i16]) -> i32 {
        y.iter()
            .map(|s| i32::from(s.unsigned_abs()))
            .max()
            .unwrap_or(0)
    }

    /// Largest change between neighbouring samples.
    fn max_slew(y: &[i16]) -> i32 {
        y.windows(2)
            .map(|w| (i32::from(w[1]) - i32::from(w[0])).abs())
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn the_curve_is_cubic_with_unity_at_63_percent() {
        assert_eq!(gain_q12(0), 0);
        assert_eq!(gain_q12(63), 4096);
        assert_eq!(gain_q12(100), MAX_GAIN_Q12);
        assert_eq!(gain_q12(200), MAX_GAIN_Q12);
        assert_eq!(gain_q12(50), 2048);
        assert_eq!(gain_q12(25), 256);
        for v in 1..=100u8 {
            assert!(gain_q12(v) >= gain_q12(v - 1));
        }
    }

    #[test]
    fn signals_below_the_ceiling_pass_unchanged() {
        // unity: bit-exact, only delayed
        let x = speechy(48_000, f64::from(CEILING));
        assert_eq!(max_abs(&x), CEILING);
        let mut lim = VolumeLimiter::new(24_000, 4096);
        assert_eq!(run(&mut lim, &x), x);
        // x2 on a signal that stays below the ceiling after the gain: exactly x2
        let x = speechy(48_000, 14_000.0);
        let mut lim = VolumeLimiter::new(24_000, 8192);
        let y = run(&mut lim, &x);
        assert!(y
            .iter()
            .zip(&x)
            .all(|(&y, &x)| i32::from(y) == 2 * i32::from(x)));
        assert_eq!(lim.gain_q12(), 8192);
    }

    #[test]
    fn the_delay_is_two_blocks() {
        let mut lim = VolumeLimiter::new(16_000, 4096);
        let mut x = std::vec![0i16; 200];
        x[0] = 1000;
        let y: Vec<i16> = x.iter().map(|&s| lim.sample(s)).collect();
        assert_eq!(y.iter().position(|&s| s != 0), Some(DELAY));
        assert_eq!(y[DELAY], 1000);
    }

    #[test]
    fn no_sample_exceeds_the_ceiling() {
        let full = [i16::MIN, i16::MAX, i16::MIN, -1, 0, i16::MAX];
        let mut signals: Vec<Vec<i16>> = std::vec![
            full.repeat(2000),
            speechy(96_000, 32_767.0),
            sine(32_767.0, 997.0, 24_000.0, 24_000),
            sine(32_767.0, 50.0, 16_000.0, 16_000),
            sine(20_000.0, 7_900.0, 16_000.0, 16_000),
        ];
        // isolated full-scale clicks in silence, at every phase of the blocks
        let mut clicks = std::vec![0i16; 4096];
        for k in 0..60 {
            clicks[k * 67] = if k % 2 == 0 { i16::MIN } else { i16::MAX };
        }
        signals.push(clicks);
        for rate in [16_000, 24_000] {
            for vol in [4096, 9000, MAX_GAIN_Q12, 8 * 4096 - 1] {
                for x in &signals {
                    let mut lim = VolumeLimiter::new(rate, vol);
                    let y = run(&mut lim, x);
                    assert!(
                        max_abs(&y) <= CEILING,
                        "rate {rate} gain {vol}: {}",
                        max_abs(&y)
                    );
                }
            }
        }
    }

    #[test]
    fn a_loud_burst_is_limited_without_clicks() {
        // a quiet 1 kHz tone, then the same tone 30 dB louder (x4 volume: 10x over the
        // ceiling), then quiet again: the gain falls and rises in ramps, so the output never
        // moves faster than a full-ceiling sine of that frequency would
        let rate = 24_000.0;
        let mut x = sine(1_000.0, 1_000.0, rate, 4_800);
        x.extend(sine(31_000.0, 1_000.0, rate, 4_800));
        x.extend(sine(1_000.0, 1_000.0, rate, 9_600));
        let mut lim = VolumeLimiter::new(24_000, MAX_GAIN_Q12);
        let y = run(&mut lim, &x);
        let bound = f64::from(CEILING) * 2.0 * (std::f64::consts::PI * 1_000.0 / rate).sin();
        assert!(
            f64::from(max_slew(&y)) <= bound * 1.02,
            "slew {} > {bound}",
            max_slew(&y)
        );
        assert!(max_abs(&y) <= CEILING);
        // the limited part sits right below the ceiling
        assert!(max_abs(&y[5_000..9_000]) >= CEILING - 200);
        // and after the burst the gain comes back to the volume (60 ms time constant)
        assert!(lim.gain_q12() >= MAX_GAIN_Q12 - 40, "{}", lim.gain_q12());
        let tail = &y[y.len() - 2_400..];
        assert!(
            (3_950..=4_000).contains(&max_abs(tail)),
            "{}",
            max_abs(tail)
        );
    }

    #[test]
    fn a_steady_loud_tone_gets_a_constant_gain() {
        // 100 Hz (a voice's pitch) at full scale: once the limiter has settled, the gain does
        // not move with the waveform (no ripple, so no distortion)
        for rate in [16_000u32, 24_000] {
            let mut lim = VolumeLimiter::new(rate, MAX_GAIN_Q12);
            let x = sine(30_000.0, 100.0, f64::from(rate), rate as usize);
            let mut gains = Vec::new();
            for (k, &s) in x.iter().enumerate() {
                lim.sample(s);
                if k > rate as usize / 10 {
                    gains.push(lim.gain_q12());
                }
            }
            let (lo, hi) = (gains.iter().min().unwrap(), gains.iter().max().unwrap());
            assert_eq!(lo, hi, "rate {rate}");
            assert!((*lo - (CEILING << 12) / 30_000).abs() <= 2);
        }
    }

    #[test]
    fn reset_drops_the_delay_line_and_the_reduction() {
        let mut lim = VolumeLimiter::new(16_000, MAX_GAIN_Q12);
        for s in sine(32_000.0, 300.0, 16_000.0, 1_000) {
            lim.sample(s);
        }
        assert!(lim.gain_q12() < MAX_GAIN_Q12);
        lim.reset();
        assert_eq!(lim.gain_q12(), MAX_GAIN_Q12);
        assert!((0..DELAY).all(|_| lim.sample(0) == 0));
    }
}

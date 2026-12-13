//! Signal level: RMS, peak, and a meter with attack/release for the UI.

/// Integer square root (floor).
pub fn isqrt(n: u64) -> u32 {
    if n == 0 {
        return 0;
    }
    // Newton's iteration from an estimate that is never below the root.
    let mut x = 1u64 << (64 - n.leading_zeros()).div_ceil(2);
    loop {
        let y = (x + n / x) >> 1;
        if y >= x {
            return x as u32;
        }
        x = y;
    }
}

/// Sum of squares of a block.
pub fn energy(frame: &[i16]) -> u64 {
    let mut acc = 0u64;
    for s in frame {
        let v = i32::from(*s);
        acc += u64::from((v * v) as u32);
    }
    acc
}

/// Root mean square of a block, 0..=32768.
pub fn rms(frame: &[i16]) -> u16 {
    if frame.is_empty() {
        return 0;
    }
    isqrt(energy(frame) / frame.len() as u64).min(u32::from(u16::MAX)) as u16
}

/// Largest absolute sample of a block, 0..=32768.
pub fn peak(frame: &[i16]) -> u16 {
    frame.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0)
}

/// Level in dB relative to full scale (32768), for display. Silence is -96 dB.
pub fn dbfs(level: u16) -> f32 {
    if level == 0 {
        return -96.0;
    }
    (20.0 * libm::log10f(f32::from(level) / 32768.0)).max(-96.0)
}

/// Linear amplitude ratio for a gain in dB.
pub fn db_to_ratio(db: f32) -> f32 {
    libm::powf(10.0, db / 20.0)
}

/// Peak and RMS meter with instant attack and exponential release. 16 bytes of state.
#[derive(Debug, Clone)]
pub struct LevelMeter {
    sample_rate: u32,
    /// Release time constant, as the time for the reading to fall by 20 dB.
    release_ms: u16,
    peak: f32,
    rms: f32,
}

impl LevelMeter {
    /// `release_ms`: time for the reading to fall by 20 dB after the signal stops (300 is a
    /// good value for a bar on screen).
    pub fn new(sample_rate: u32, release_ms: u16) -> Self {
        Self {
            sample_rate: sample_rate.max(1),
            release_ms: release_ms.max(1),
            peak: 0.0,
            rms: 0.0,
        }
    }

    /// Feeds one block.
    pub fn update(&mut self, frame: &[i16]) {
        if frame.is_empty() {
            return;
        }
        self.update_measured(frame.len(), peak(frame), rms(frame));
    }

    /// Feeds one block by its length, [`peak`] and [`rms`] (measured elsewhere: the reading
    /// is the same as [`LevelMeter::update`]'s with the block itself).
    pub fn update_measured(&mut self, samples: usize, peak: u16, rms: u16) {
        if samples == 0 {
            return;
        }
        let block_ms = samples as f32 * 1000.0 / self.sample_rate as f32;
        // 20 dB in release_ms -> factor 0.1 per release_ms.
        let decay = libm::powf(0.1, block_ms / f32::from(self.release_ms));
        let p = f32::from(peak);
        let r = f32::from(rms);
        self.peak = if p > self.peak { p } else { self.peak * decay };
        self.rms = if r > self.rms {
            r
        } else {
            self.rms * decay + r * (1.0 - decay)
        };
    }

    /// Held peak, 0..=32768.
    pub fn peak(&self) -> u16 {
        self.peak as u16
    }

    /// Smoothed RMS, 0..=32768.
    pub fn rms(&self) -> u16 {
        self.rms as u16
    }

    /// The RMS reading mapped to 0..=`steps` over a `range_db` wide scale ending at 0 dBFS,
    /// for a bar graph (e.g. `bar(60.0, 10)`).
    pub fn bar(&self, range_db: f32, steps: u8) -> u8 {
        let db = dbfs(self.rms as u16);
        let x = ((db + range_db) / range_db).clamp(0.0, 1.0);
        (x * f32::from(steps) + 0.5) as u8
    }

    pub fn reset(&mut self) {
        self.peak = 0.0;
        self.rms = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    #[test]
    fn isqrt_is_exact() {
        for n in [
            0u64,
            1,
            2,
            3,
            4,
            15,
            16,
            17,
            1 << 30,
            (1 << 30) + 1,
            u64::from(u32::MAX) * u64::from(u32::MAX),
            u64::MAX,
        ] {
            let r = u64::from(isqrt(n));
            assert!(r * r <= n, "{n}");
            assert!((r + 1).checked_mul(r + 1).is_none_or(|sq| sq > n), "{n}");
        }
    }

    #[test]
    fn rms_and_peak() {
        assert_eq!(rms(&[]), 0);
        assert_eq!(rms(&[1000; 64]), 1000);
        assert_eq!(rms(&[-32768; 64]), 32768);
        assert_eq!(peak(&[5, -32768, 7]), 32768);
        // A full-scale sine has an RMS of 32767 / sqrt(2).
        let sine: std::vec::Vec<i16> = (0..480)
            .map(|i| (32767.0 * (i as f64 * std::f64::consts::TAU / 48.0).sin()) as i16)
            .collect();
        assert!((i32::from(rms(&sine)) - 23169).abs() <= 2);
        assert!((dbfs(rms(&sine)) + 3.01).abs() < 0.02);
        assert_eq!(dbfs(0), -96.0);
        assert!((db_to_ratio(-6.0) - 0.501).abs() < 0.001);
    }

    #[test]
    fn meter_attacks_at_once_and_releases_slowly() {
        let mut m = LevelMeter::new(16_000, 300);
        m.update(&vec![8000i16; 320]);
        assert_eq!((m.peak(), m.rms()), (8000, 8000));
        // 300 ms of silence: down by 20 dB.
        for _ in 0..15 {
            m.update(&vec![0i16; 320]);
        }
        assert!((750..=850).contains(&m.peak()), "{}", m.peak());
        assert!(m.rms() < 900);
        assert_eq!(m.bar(60.0, 10), ((dbfs(m.rms()) + 60.0) / 6.0 + 0.5) as u8);
        m.reset();
        assert_eq!(m.peak(), 0);
    }
}

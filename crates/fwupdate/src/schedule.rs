//! When to ask the update source: a pure schedule over the station's uptime in seconds.
//! First check a few minutes after boot, then at a jittered interval; after a failed check a
//! doubling delay. No wall clock is needed (the station may not have one).

/// Schedule parameters, seconds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScheduleConfig {
    /// The first check after boot falls between these two.
    pub first_min_s: u32,
    pub first_max_s: u32,
    /// Regular distance between checks.
    pub interval_s: u32,
    /// Each regular distance is stretched or shrunk by up to this many percent.
    pub jitter_pct: u8,
    /// Delay after the first failed check; doubles with every further failure.
    pub retry_base_s: u32,
    /// Longest delay after a failure.
    pub retry_max_s: u32,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        ScheduleConfig {
            first_min_s: 120,
            first_max_s: 600,
            interval_s: 12 * 3600,
            jitter_pct: 10,
            retry_base_s: 300,
            retry_max_s: 6 * 3600,
        }
    }
}

/// The schedule of the periodic check.
#[derive(Clone, Copy, Debug)]
pub struct Scheduler {
    cfg: ScheduleConfig,
    rng: u32,
    next_s: u32,
    failures: u8,
}

impl Scheduler {
    /// `seed`: anything that differs between stations (a hardware random number, the MAC):
    /// it spreads the stations' checks over time. `now_s`: uptime in seconds, here and in
    /// every other method.
    pub fn new(cfg: ScheduleConfig, seed: u32, now_s: u32) -> Self {
        let mut s = Scheduler {
            cfg,
            rng: seed | 1,
            next_s: 0,
            failures: 0,
        };
        let span = cfg.first_max_s.saturating_sub(cfg.first_min_s);
        s.next_s = now_s
            .saturating_add(cfg.first_min_s)
            .saturating_add(s.random(span.saturating_add(1)));
        s
    }

    fn random(&mut self, below: u32) -> u32 {
        // xorshift32
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        if below == 0 { 0 } else { self.rng % below }
    }

    /// Uptime second of the next check.
    pub fn next_s(&self) -> u32 {
        self.next_s
    }

    pub fn due(&self, now_s: u32) -> bool {
        now_s >= self.next_s
    }

    /// Consecutive failed checks.
    pub fn failures(&self) -> u8 {
        self.failures
    }

    /// The source answered (whether or not there was an update).
    pub fn on_success(&mut self, now_s: u32) {
        self.failures = 0;
        let base = self.cfg.interval_s;
        let swing = base / 100 * self.cfg.jitter_pct.min(100) as u32;
        self.next_s = now_s
            .saturating_add(base - swing)
            .saturating_add(self.random(2 * swing + 1));
    }

    /// The check (or the download it started) failed: back off.
    pub fn on_failure(&mut self, now_s: u32) {
        let shift = self.failures.min(16) as u32;
        self.failures = self.failures.saturating_add(1);
        let delay = self
            .cfg
            .retry_base_s
            .saturating_mul(1 << shift)
            .min(self.cfg.retry_max_s);
        // between 100 % and 125 %, so that stations do not retry in step
        self.next_s = now_s
            .saturating_add(delay)
            .saturating_add(self.random(delay / 4 + 1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_check_then_interval_with_jitter() {
        let cfg = ScheduleConfig::default();
        let mut firsts = [0u32; 50];
        for (seed, slot) in firsts.iter_mut().enumerate() {
            let mut s = Scheduler::new(cfg, seed as u32 * 7919 + 3, 10);
            assert!(!s.due(10 + 119));
            assert!((130..=610).contains(&s.next_s()), "{}", s.next_s());
            *slot = s.next_s();
            s.on_success(1000);
            let d = s.next_s() - 1000;
            assert!((38_880..=47_520).contains(&d), "{d}");
            assert!(s.due(1000 + 47_520));
        }
        firsts.sort_unstable();
        let distinct = firsts.windows(2).filter(|w| w[0] != w[1]).count();
        assert!(distinct > 30, "stations spread out ({distinct})");
    }

    #[test]
    fn failures_back_off_and_recover() {
        let mut s = Scheduler::new(ScheduleConfig::default(), 42, 0);
        let mut now = 1000u32;
        let mut last = 0;
        for n in 0..12 {
            s.on_failure(now);
            let d = s.next_s() - now;
            let nominal = (300u32 << n).min(6 * 3600);
            assert!(d >= nominal && d <= nominal + nominal / 4, "{n}: {d}");
            assert!(d >= last || nominal == 6 * 3600);
            last = d;
            now = s.next_s();
        }
        assert_eq!(s.failures(), 12);
        s.on_success(now);
        assert_eq!(s.failures(), 0);
        s.on_failure(now);
        assert!(s.next_s() - now <= 375);
    }
}

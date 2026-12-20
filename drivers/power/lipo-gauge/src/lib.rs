//! A single LiPo cell's state of charge from its voltage, for boards without a fuel gauge.
//!
//! The caller measures the cell (an ADC behind a divider, or a power chip) and feeds
//! millivolts at the cell into a [`Gauge`]: it smooths them, maps them to a percentage on a
//! LiPo discharge curve and keeps the report from flickering.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// Above this the cell is on the charger (a resting LiPo does not exceed ≈ 4.2 V).
pub const CHARGING_ABOVE_MV: u32 = 4_250;
/// Below this no cell is connected (a divider's pin floats to ground).
pub const ABSENT_BELOW_MV: u32 = 2_000;

/// Open-circuit voltage → state of charge for a single LiPo cell at a light load, as
/// `(millivolts, percent)` knots.
pub const LIPO_CURVE: [(u16, u8); 11] = [
    (3_300, 0),
    (3_500, 5),
    (3_600, 10),
    (3_680, 20),
    (3_730, 30),
    (3_770, 40),
    (3_820, 50),
    (3_880, 60),
    (3_960, 70),
    (4_040, 80),
    (4_150, 100),
];

/// State of charge 0..=100 from the cell voltage, by linear interpolation in [`LIPO_CURVE`].
pub fn percent_lipo(mv: u32) -> u8 {
    let first = LIPO_CURVE[0];
    if mv <= first.0 as u32 {
        return first.1;
    }
    for pair in LIPO_CURVE.windows(2) {
        let (v0, p0) = (pair[0].0 as u32, pair[0].1 as u32);
        let (v1, p1) = (pair[1].0 as u32, pair[1].1 as u32);
        if mv <= v1 {
            return (p0 + (mv - v0) * (p1 - p0) / (v1 - v0)) as u8;
        }
    }
    100
}

/// What can be said about the battery from the voltage alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    /// Smoothed cell voltage.
    pub millivolts: u16,
    /// State of charge 0..=100.
    pub percent: u8,
    /// The voltage is above what a resting cell reaches: external power is charging it (or no
    /// cell is fitted and the charger's output is being measured).
    pub charging: bool,
}

/// Smooths the voltage and keeps the percentage from flickering — on e-paper every change of
/// the battery indicator costs a refresh.
///
/// The voltage is low-pass filtered (new = old + (sample − old) / 4); the percentage only moves
/// when the filtered value has left the current step by more than [`Self::HYSTERESIS`] points,
/// and is reported in steps of [`Self::STEP`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Gauge {
    filtered_mv: Option<u32>,
    shown: Option<u8>,
}

impl Gauge {
    /// Reported granularity in percent.
    pub const STEP: u8 = 5;
    /// Extra points the estimate has to move beyond a step boundary before the report changes.
    pub const HYSTERESIS: u8 = 2;

    /// An empty gauge.
    pub const fn new() -> Self {
        Self {
            filtered_mv: None,
            shown: None,
        }
    }

    /// Feed one voltage sample (millivolts at the cell). `None` when no battery is connected.
    pub fn update(&mut self, sample_mv: u32) -> Option<Reading> {
        if sample_mv < ABSENT_BELOW_MV {
            *self = Self::new();
            return None;
        }
        let f = match self.filtered_mv {
            None => sample_mv,
            Some(old) => (old * 3 + sample_mv + 2) / 4,
        };
        self.filtered_mv = Some(f);
        let exact = percent_lipo(f);
        let rounded =
            |p: u8| ((p as u16 + Self::STEP as u16 / 2) / Self::STEP as u16) as u8 * Self::STEP;
        let shown = match self.shown {
            None => rounded(exact),
            Some(s) => {
                let half = Self::STEP / 2 + Self::HYSTERESIS;
                if exact.abs_diff(s) > half {
                    rounded(exact)
                } else {
                    s
                }
            }
        };
        self.shown = Some(shown);
        Some(Reading {
            millivolts: f.min(u16::MAX as u32) as u16,
            percent: shown.min(100),
            charging: f > CHARGING_ABOVE_MV,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lipo_curve_is_monotonic_and_hits_its_knots() {
        let mut last = 0;
        for mv in (3_000..4_300).step_by(5) {
            let p = percent_lipo(mv);
            assert!(p >= last, "{mv}");
            assert!(p <= 100);
            last = p;
        }
        for (mv, p) in LIPO_CURVE {
            assert_eq!(percent_lipo(mv as u32), p);
        }
        assert_eq!(percent_lipo(0), 0);
        assert_eq!(percent_lipo(9_999), 100);
    }

    #[test]
    fn gauge_filters_and_holds_its_step() {
        let mut g = Gauge::new();
        assert_eq!(g.update(500), None);
        let r = g.update(3_820).unwrap();
        assert_eq!((r.millivolts, r.percent, r.charging), (3_820, 50, false));
        // noise of ±15 mV does not move the report
        for i in 0..50 {
            let mv = 3_820 + if i % 2 == 0 { 15 } else { -15 };
            assert_eq!(g.update(mv as u32).unwrap().percent, 50);
        }
        // a real drop does, eventually, and monotonically
        let mut last = 50;
        for _ in 0..40 {
            let p = g.update(3_700).unwrap().percent;
            assert!(p <= last);
            last = p;
        }
        assert_eq!(last, 25);
        // on the charger
        for _ in 0..20 {
            g.update(4_320);
        }
        let r = g.update(4_320).unwrap();
        assert!(r.charging);
        assert_eq!(r.percent, 100);
        // battery unplugged
        assert_eq!(g.update(100), None);
    }
}

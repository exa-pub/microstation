//! A rotary encoder: two contacts to ground with pull-ups, A (CLK) and B (DT), both open (high)
//! at a detent. A detent clockwise is a full quadrature cycle with A leading: A low, B low,
//! A high, B high; anticlockwise B leads.
//!
//! [`Encoder::update`] takes the levels after every edge and returns the detents completed:
//! a step counts when the contacts are back at rest after at least half a cycle in one
//! direction, so a lost edge or a bounce in the middle of a turn does not count twice. A change
//! of both levels at once (an edge missed) is no step.

/// The encoder's position within a detent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoder {
    /// The last levels, `a << 1 | b`.
    last: u8,
    /// Quarter steps since the last rest: positive clockwise.
    acc: i8,
}

/// The rest state: both contacts open.
const REST: u8 = 0b11;

impl Encoder {
    /// An encoder whose contacts read `a` and `b` now (high = open).
    pub const fn new(a: bool, b: bool) -> Self {
        Self {
            last: (a as u8) << 1 | b as u8,
            acc: 0,
        }
    }

    /// The levels after an edge (high = open): +1 for a detent clockwise, −1 anticlockwise,
    /// 0 for none.
    pub fn update(&mut self, a: bool, b: bool) -> i8 {
        let now = (a as u8) << 1 | b as u8;
        if now == self.last {
            return 0;
        }
        // clockwise: 11 → 01 → 00 → 10 → 11
        let quarter = match (self.last, now) {
            (0b11, 0b01) | (0b01, 0b00) | (0b00, 0b10) | (0b10, 0b11) => 1,
            (0b11, 0b10) | (0b10, 0b00) | (0b00, 0b01) | (0b01, 0b11) => -1,
            _ => 0,
        };
        self.last = now;
        self.acc = self.acc.saturating_add(quarter);
        if now != REST {
            return 0;
        }
        let step = match self.acc {
            a if a >= 2 => 1,
            a if a <= -2 => -1,
            _ => 0,
        };
        self.acc = 0;
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CW: [(bool, bool); 4] = [(false, true), (false, false), (true, false), (true, true)];
    const CCW: [(bool, bool); 4] = [(true, false), (false, false), (false, true), (true, true)];

    fn turn(e: &mut Encoder, phases: &[(bool, bool)]) -> i32 {
        phases.iter().map(|&(a, b)| e.update(a, b) as i32).sum()
    }

    #[test]
    fn a_cycle_is_one_detent_each_way() {
        let mut e = Encoder::new(true, true);
        assert_eq!(turn(&mut e, &CW), 1);
        assert_eq!(turn(&mut e, &CW), 1);
        assert_eq!(turn(&mut e, &CCW), -1);
    }

    #[test]
    fn a_turn_given_up_halfway_is_nothing() {
        let mut e = Encoder::new(true, true);
        // A closes and opens again
        assert_eq!(turn(&mut e, &[(false, true), (true, true)]), 0);
        // bounce on A within a step
        assert_eq!(
            turn(
                &mut e,
                &[
                    (false, true),
                    (true, true),
                    (false, true),
                    (false, false),
                    (true, false),
                    (true, true)
                ]
            ),
            1
        );
    }

    #[test]
    fn a_missed_edge_still_counts_the_detent() {
        let mut e = Encoder::new(true, true);
        // 01 missed: 00 straight after 11 is no quarter, the two after it are half a cycle
        assert_eq!(
            turn(&mut e, &[(false, false), (true, false), (true, true)]),
            1
        );
        // one quarter only, then back: nothing
        assert_eq!(turn(&mut e, &[(true, false), (true, true)]), 0);
    }
}

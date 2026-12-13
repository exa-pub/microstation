//! When is a new image "healthy"? A pure decision: the station feeds in what it has reached
//! and how long it has been up, and gets back confirm / reject / keep waiting.
//!
//! The rule: **the new image must get as far as the old one was when it installed the
//! update**, within a deadline, and stay up for a short settle time.
//!
//! * The old image records the level it had at activation ([`Level`]): signed in and talking
//!   to the backend, on WiFi only, or neither.
//! * The new image confirms once the UI runs and that level is reached again (and it has been
//!   up for `settle_s`).
//! * If the deadline passes first, the new image rejects itself and the station returns to
//!   the old one — which is known to work in exactly this situation. Nothing is lost: an
//!   offline station is as offline on the old image, and the update is offered again later.
//! * A station that had no network when it installed (a package from a file) expects none:
//!   UI up + settle time is enough. It can therefore never be rolled back, let alone bricked,
//!   merely for being offline.
//! * An image that does not get as far as running this code is caught by the boot counter
//!   ([`crate::boot_check`]).

/// How far a station has come up. Ordered.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum Level {
    /// The home screen (or whichever screen the station starts on) is drawn and input is
    /// served.
    Ui = 0,
    /// Joined the WiFi network and has an address.
    Wifi = 1,
    /// One authenticated exchange with the backend succeeded.
    Backend = 2,
}

impl Level {
    /// From the stored number; an unknown (newer) level counts as the highest known.
    pub const fn from_u8(n: u8) -> Level {
        match n {
            0 => Level::Ui,
            1 => Level::Wifi,
            _ => Level::Backend,
        }
    }
}

/// Timing of the health decision.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HealthConfig {
    /// The image must have been up this long before it is confirmed (seconds).
    pub settle_s: u32,
    /// Without the expected level by this uptime the image is rejected (seconds).
    pub deadline_s: u32,
}

impl Default for HealthConfig {
    fn default() -> Self {
        HealthConfig {
            settle_s: 30,
            deadline_s: 600,
        }
    }
}

/// What to do with the image on trial.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// Keep watching.
    Wait,
    /// Healthy: call [`crate::Updater::confirm`].
    Confirm,
    /// Not healthy in time: call [`crate::Updater::reject`] and reset when idle.
    Reject,
}

/// Collects what the image on trial has reached.
#[derive(Clone, Copy, Debug)]
pub struct HealthMonitor {
    cfg: HealthConfig,
    expect: Level,
    ui: bool,
    best: Option<Level>,
}

impl HealthMonitor {
    /// `expect`: the level from [`crate::BootReport::Trial`].
    pub fn new(expect: u8, cfg: HealthConfig) -> Self {
        HealthMonitor {
            cfg,
            expect: Level::from_u8(expect),
            ui: false,
            best: None,
        }
    }

    pub fn expect(&self) -> Level {
        self.expect
    }

    /// The station has reached `level` (call it for each level when it happens; order and
    /// repetition do not matter).
    pub fn reached(&mut self, level: Level) {
        if level == Level::Ui {
            self.ui = true;
        }
        if self.best.is_none_or(|b| level > b) {
            self.best = Some(level);
        }
    }

    /// Decide, `uptime_s` seconds after boot.
    pub fn poll(&self, uptime_s: u32) -> Verdict {
        let far_enough = self.ui && self.best.is_some_and(|b| b >= self.expect);
        if far_enough && uptime_s >= self.cfg.settle_s {
            Verdict::Confirm
        } else if uptime_s >= self.cfg.deadline_s.max(self.cfg.settle_s) && !far_enough {
            Verdict::Reject
        } else {
            Verdict::Wait
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_station_confirms_at_backend() {
        let mut m = HealthMonitor::new(Level::Backend as u8, HealthConfig::default());
        assert_eq!(m.poll(5), Verdict::Wait);
        m.reached(Level::Ui);
        m.reached(Level::Wifi);
        assert_eq!(m.poll(100), Verdict::Wait);
        m.reached(Level::Backend);
        assert_eq!(m.poll(10), Verdict::Wait, "settle time");
        assert_eq!(m.poll(30), Verdict::Confirm);
    }

    #[test]
    fn no_network_after_update_goes_back() {
        let mut m = HealthMonitor::new(Level::Wifi as u8, HealthConfig::default());
        m.reached(Level::Ui);
        assert_eq!(m.poll(599), Verdict::Wait);
        assert_eq!(m.poll(600), Verdict::Reject);
        // the network arriving late still counts if nobody acted on the reject yet
        m.reached(Level::Wifi);
        assert_eq!(m.poll(601), Verdict::Confirm);
    }

    #[test]
    fn offline_install_expects_no_network() {
        let mut m = HealthMonitor::new(Level::Ui as u8, HealthConfig::default());
        assert_eq!(m.poll(40), Verdict::Wait, "no UI yet");
        m.reached(Level::Ui);
        assert_eq!(m.poll(29), Verdict::Wait);
        assert_eq!(m.poll(30), Verdict::Confirm);
        assert_eq!(m.poll(100_000), Verdict::Confirm);
    }

    #[test]
    fn network_without_ui_is_not_healthy() {
        let mut m = HealthMonitor::new(Level::Wifi as u8, HealthConfig::default());
        m.reached(Level::Backend);
        assert_eq!(m.poll(100), Verdict::Wait);
        assert_eq!(m.poll(600), Verdict::Reject);
        // an unknown stored level is the strictest known one
        assert_eq!(
            HealthMonitor::new(9, HealthConfig::default()).expect(),
            Level::Backend
        );
    }
}

//! When to refresh the panel, and how: a pure state machine over a millisecond clock.
//!
//! An e-paper partial update is fast but leaves traces (ghosting); a full update cleans the
//! glass but flashes and takes seconds. The policy decides, for every request to bring changes
//! to the glass, between the two, and it paces partial updates:
//!
//! * **never while BUSY** — a request that arrives while the controller works is answered with
//!   [`Decision::Busy`] ([`crate::panel::Panel`] simply waits instead);
//! * **full** when there is no valid base image (first picture, after sleep or an error), when
//!   the caller forces it, after [`PolicyConfig::full_after_partials`] partial updates, or when
//!   [`PolicyConfig::full_after_ms`] have passed since the last full refresh *and* partial
//!   updates happened since (a screen that never changed has no ghosts to clear);
//! * **partial** otherwise, not earlier than [`PolicyConfig::min_partial_gap_ms`] after the end
//!   of the previous refresh.
//!
//! [`RefreshPolicy::idle_action`] adds housekeeping for quiet times: switch the booster off,
//! clean the glass while nobody is pressing keys, put the controller to sleep.
//!
//! Time is whatever monotonic millisecond counter the caller has (`embassy_time::Instant::
//! as_millis()` in the firmware, a counter in tests).

/// Tuning. All times in milliseconds; 0 disables a rule unless said otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PolicyConfig {
    /// Minimum pause between the end of a refresh and the start of the next partial update.
    /// A single key press after a pause is never delayed; a stream of changes (a level meter, a
    /// timer) is held to one update per `refresh time + gap`.
    pub min_partial_gap_ms: u32,
    /// Force a full refresh after this many partial updates (0 = never by count).
    pub full_after_partials: u16,
    /// Force a full refresh when the last one is this long ago and at least one partial update
    /// happened since (0 = never by time).
    pub full_after_ms: u32,
    /// Housekeeping: when the screen has been quiet this long and at least
    /// [`Self::idle_full_min_partials`] partial updates have accumulated, clean up with a full
    /// refresh now rather than in the middle of the next interaction (0 = off).
    pub idle_full_after_ms: u32,
    /// See [`Self::idle_full_after_ms`].
    pub idle_full_min_partials: u16,
    /// Housekeeping: quiet time after which a booster left running is switched off (only
    /// relevant with [`crate::panel::PartialPower::StayOn`]).
    pub analog_off_after_ms: u32,
    /// Housekeeping: quiet time after which the controller is put into deep sleep (0 = never).
    /// The next refresh after a sleep is a full one, so keep this at least as long as
    /// [`Self::full_after_ms`].
    pub sleep_after_idle_ms: u32,
}

impl PolicyConfig {
    /// Conservative defaults for a keys-only UI. The counts are a starting point: how much
    /// ghosting 24 partial updates leave has to be judged on the real glass.
    pub const DEFAULT: PolicyConfig = PolicyConfig {
        min_partial_gap_ms: 250,
        full_after_partials: 24,
        full_after_ms: 15 * 60 * 1000,
        idle_full_after_ms: 0,
        idle_full_min_partials: 8,
        analog_off_after_ms: 2_000,
        sleep_after_idle_ms: 0,
    };
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The two kinds of refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshKind {
    /// Differential update with the partial waveform.
    Partial,
    /// Whole-screen update with the full waveform.
    Full,
}

/// Answer to "may I refresh now?".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The controller is busy: do nothing now, ask again when BUSY is low.
    Busy,
    /// Do a partial update after waiting `wait_ms` (0 = now).
    Partial {
        /// Remaining part of the minimum gap.
        wait_ms: u32,
    },
    /// Do a full refresh now.
    Full,
}

/// Housekeeping to do while nothing changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdleAction {
    /// Nothing.
    None,
    /// Switch the booster off.
    PowerOffAnalog,
    /// Clean the glass with a full refresh of the current picture.
    FullRefresh,
    /// Put the controller into deep sleep.
    Sleep,
}

/// A quiet period that must have passed before the time-based full refresh runs as
/// housekeeping (so it does not cut into a burst of key presses).
pub const IDLE_QUIET_MS: u64 = 2_000;

/// The state machine. See the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshPolicy {
    cfg: PolicyConfig,
    base_valid: bool,
    partials: u16,
    last_full_ms: u64,
    last_end_ms: Option<u64>,
    analog_on: bool,
    asleep: bool,
    total_partials: u32,
    total_fulls: u32,
}

impl RefreshPolicy {
    /// A policy for a panel whose content is unknown (the first refresh will be full).
    pub const fn new(cfg: PolicyConfig) -> Self {
        Self {
            cfg,
            base_valid: false,
            partials: 0,
            last_full_ms: 0,
            last_end_ms: None,
            analog_on: false,
            asleep: false,
            total_partials: 0,
            total_fulls: 0,
        }
    }

    /// The configuration.
    pub fn config(&self) -> &PolicyConfig {
        &self.cfg
    }

    /// Replace the configuration (counters are kept).
    pub fn set_config(&mut self, cfg: PolicyConfig) {
        self.cfg = cfg;
    }

    /// Partial updates since the last full refresh.
    pub fn partials_since_full(&self) -> u16 {
        self.partials
    }

    /// `(partial, full)` refreshes since start.
    pub fn totals(&self) -> (u32, u32) {
        (self.total_partials, self.total_fulls)
    }

    /// Whether the controller holds a picture that partial updates can build on.
    pub fn base_valid(&self) -> bool {
        self.base_valid
    }

    /// Whether the controller was put to sleep.
    pub fn asleep(&self) -> bool {
        self.asleep
    }

    /// Whether the booster was left running.
    pub fn analog_on(&self) -> bool {
        self.analog_on
    }

    /// What to do with a request to refresh at `now_ms`. `busy` is the controller's BUSY line;
    /// `force_full` asks for a clean picture regardless of the counters.
    pub fn decide(&self, now_ms: u64, busy: bool, force_full: bool) -> Decision {
        if busy {
            return Decision::Busy;
        }
        if force_full || !self.base_valid {
            return Decision::Full;
        }
        if self.cfg.full_after_partials > 0 && self.partials >= self.cfg.full_after_partials {
            return Decision::Full;
        }
        if self.full_due_by_time(now_ms) {
            return Decision::Full;
        }
        let wait_ms = match self.last_end_ms {
            Some(end) => {
                let earliest = end + self.cfg.min_partial_gap_ms as u64;
                earliest.saturating_sub(now_ms).min(u32::MAX as u64) as u32
            }
            None => 0,
        };
        Decision::Partial { wait_ms }
    }

    fn full_due_by_time(&self, now_ms: u64) -> bool {
        self.cfg.full_after_ms > 0
            && self.partials > 0
            && now_ms.saturating_sub(self.last_full_ms) >= self.cfg.full_after_ms as u64
    }

    /// A refresh of `kind` finished at `end_ms`.
    pub fn note_refresh(&mut self, kind: RefreshKind, end_ms: u64, analog_left_on: bool) {
        match kind {
            RefreshKind::Full => {
                self.partials = 0;
                self.last_full_ms = end_ms;
                self.base_valid = true;
                self.total_fulls = self.total_fulls.saturating_add(1);
            }
            RefreshKind::Partial => {
                self.partials = self.partials.saturating_add(1);
                self.total_partials = self.total_partials.saturating_add(1);
            }
        }
        self.last_end_ms = Some(end_ms);
        self.analog_on = analog_left_on;
        self.asleep = false;
    }

    /// The booster was switched off.
    pub fn note_analog_off(&mut self) {
        self.analog_on = false;
    }

    /// The controller went to sleep, lost power or failed: the next refresh must be a full one.
    pub fn note_lost(&mut self, asleep: bool) {
        self.base_valid = false;
        self.analog_on = false;
        self.asleep = asleep;
    }

    /// Housekeeping due at `now_ms`, most urgent first. Call it when nothing has changed for a
    /// while (see [`Self::next_idle_deadline`]); after doing what it says, call it again.
    pub fn idle_action(&self, now_ms: u64) -> IdleAction {
        let Some(end) = self.last_end_ms else {
            return IdleAction::None;
        };
        let idle = now_ms.saturating_sub(end);
        if self.analog_on && idle >= self.cfg.analog_off_after_ms as u64 {
            return IdleAction::PowerOffAnalog;
        }
        if self.asleep {
            return IdleAction::None;
        }
        if self.base_valid && self.partials > 0 {
            let quick = self.cfg.idle_full_after_ms > 0
                && self.partials >= self.cfg.idle_full_min_partials
                && idle >= self.cfg.idle_full_after_ms as u64;
            let timed = self.full_due_by_time(now_ms) && idle >= IDLE_QUIET_MS;
            if quick || timed {
                return IdleAction::FullRefresh;
            }
        }
        if self.cfg.sleep_after_idle_ms > 0 && idle >= self.cfg.sleep_after_idle_ms as u64 {
            return IdleAction::Sleep;
        }
        IdleAction::None
    }

    /// The earliest time at which [`Self::idle_action`] can return something other than
    /// [`IdleAction::None`], given that no refresh happens until then. `None` = nothing pending.
    pub fn next_idle_deadline(&self) -> Option<u64> {
        let end = self.last_end_ms?;
        let mut best: Option<u64> = None;
        let mut consider = |t: u64| {
            best = Some(best.map_or(t, |b| b.min(t)));
        };
        if self.analog_on {
            consider(end + self.cfg.analog_off_after_ms as u64);
        }
        if !self.asleep {
            if self.base_valid && self.partials > 0 {
                if self.cfg.idle_full_after_ms > 0
                    && self.partials >= self.cfg.idle_full_min_partials
                {
                    consider(end + self.cfg.idle_full_after_ms as u64);
                }
                if self.cfg.full_after_ms > 0 {
                    let due = self.last_full_ms + self.cfg.full_after_ms as u64;
                    consider(due.max(end + IDLE_QUIET_MS));
                }
            }
            if self.cfg.sleep_after_idle_ms > 0 {
                consider(end + self.cfg.sleep_after_idle_ms as u64);
            }
        }
        best
    }
}

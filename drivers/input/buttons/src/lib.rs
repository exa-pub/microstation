//! Two push buttons: debounce, short and long presses, and a power-off hold on one of them.
//!
//! The *navigation* button maps to key **A**, the *power* button to key **B**
//! ([`ButtonConfig::swap_keys`] turns it around). Holding the power button for
//! [`ButtonConfig::power_off_ms`] reports [`Event::PowerOff`]; with the power button on B its
//! long press (a menu, 0.6 s) comes first, so the user's place is kept until the device goes
//! dark.
//!
//! ## What comes out
//!
//! [`Buttons::update`] takes the raw levels and the time and returns [`Timed`] events:
//!
//! * [`Event::Down`] / [`Event::Up`] — debounced edges, stamped with the time the level
//!   changed (not the time the debounce interval ended, and not the time of the call). A UI
//!   measures long presses itself between the two.
//! * [`Event::Short`] / [`Event::Long`] — the same classification (long after
//!   [`ButtonConfig::long_ms`]), for uses that do not go through a UI (crash screen, boot menu).
//! * [`Event::PowerOff`] — the power button held for [`ButtonConfig::power_off_ms`].
//!
//! A button that is already down when the firmware starts (the user still holds the power
//! button after switching on) is ignored until it has been released once.
//!
//! The state machine is pure: no pins, no timers. The caller waits for an edge on either
//! pin or for [`Buttons::next_deadline`], then calls `update`.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

/// A UI key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// Next / back.
    A,
    /// Activate / menu.
    B,
}

/// The physical buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    /// The navigation button.
    Nav,
    /// The power button (power-off hold).
    Power,
}

/// Timing and mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ButtonConfig {
    /// A level must hold this long to count.
    pub debounce_ms: u32,
    /// Hold time for a long press. Keep equal to the UI's (600 ms).
    pub long_ms: u32,
    /// Hold time of the power button for [`Event::PowerOff`] (0 = never).
    pub power_off_ms: u32,
    /// Map the navigation button to B and the power button to A instead.
    pub swap_keys: bool,
}

impl ButtonConfig {
    /// 20 ms debounce, 600 ms long press, 3 s power-off hold, navigation = A, power = B.
    pub const DEFAULT: ButtonConfig = ButtonConfig {
        debounce_ms: 20,
        long_ms: 600,
        power_off_ms: 3_000,
        swap_keys: false,
    };
}

impl Default for ButtonConfig {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// A key went down (debounced).
    Down(Key),
    /// A key went up (debounced).
    Up(Key),
    /// A key was released before the long-press time.
    Short(Key),
    /// A key has been held for the long-press time (reported once, while still held).
    Long(Key),
    /// The power button has been held for the power-off time.
    PowerOff,
}

/// An event and the time it happened (same clock as the `now_ms` passed to
/// [`Buttons::update`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timed {
    /// The event.
    pub event: Event,
    /// When.
    pub at_ms: u64,
}

/// Up to six events from one [`Buttons::update`] call, in the order they happened per button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Events {
    items: [Option<Timed>; 6],
    len: usize,
}

impl Events {
    fn push(&mut self, event: Event, at_ms: u64) {
        if self.len < self.items.len() {
            self.items[self.len] = Some(Timed { event, at_ms });
            self.len += 1;
        }
    }

    /// Number of events.
    pub fn len(&self) -> usize {
        self.len
    }

    /// No events.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The events in order.
    pub fn iter(&self) -> impl Iterator<Item = Timed> + '_ {
        self.items[..self.len].iter().flatten().copied()
    }
}

impl IntoIterator for Events {
    type Item = Timed;
    type IntoIter = core::iter::Flatten<core::array::IntoIter<Option<Timed>, 6>>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter().flatten()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct One {
    /// Debounced state.
    down: bool,
    /// A raw level different from `down` has been seen since this time.
    pending_since: Option<u64>,
    /// When the current press began.
    down_at: u64,
    long_fired: bool,
    off_fired: bool,
    /// False until the button has been seen released once.
    armed: bool,
    seen: bool,
}

impl One {
    const NEW: One = One {
        down: false,
        pending_since: None,
        down_at: 0,
        long_fired: false,
        off_fired: false,
        armed: false,
        seen: false,
    };

    fn update(
        &mut self,
        now: u64,
        raw_down: bool,
        key: Key,
        cfg: &ButtonConfig,
        power_off_ms: u32,
        out: &mut Events,
    ) {
        if !self.seen {
            // first sample: a button held since before start is not a press
            self.seen = true;
            self.down = raw_down;
            self.armed = !raw_down;
            self.down_at = now;
            return;
        }
        // debounce: `changed_at` is set when a different level has been stable long enough
        let mut changed_at = None;
        if raw_down == self.down {
            self.pending_since = None;
        } else {
            let since = *self.pending_since.get_or_insert(now);
            if now.saturating_sub(since) >= cfg.debounce_ms as u64 {
                changed_at = Some(since);
                self.pending_since = None;
            }
        }
        // timers of a press in progress, up to the moment it ended (or now)
        if self.down && self.armed {
            let held_until = changed_at.unwrap_or(now);
            let long_at = self.down_at + cfg.long_ms as u64;
            if !self.long_fired && held_until >= long_at {
                self.long_fired = true;
                out.push(Event::Long(key), long_at);
            }
            let off_at = self.down_at + power_off_ms as u64;
            if power_off_ms > 0 && !self.off_fired && held_until >= off_at {
                self.off_fired = true;
                out.push(Event::PowerOff, off_at);
            }
        }
        if let Some(at) = changed_at {
            self.down = raw_down;
            if raw_down {
                self.down_at = at;
                self.long_fired = false;
                self.off_fired = false;
                if self.armed {
                    out.push(Event::Down(key), at);
                }
            } else if self.armed {
                out.push(Event::Up(key), at);
                if !self.long_fired {
                    out.push(Event::Short(key), at);
                }
            } else {
                self.armed = true;
            }
        }
    }

    fn deadline(&self, cfg: &ButtonConfig, power_off_ms: u32) -> Option<u64> {
        let mut best = self.pending_since.map(|s| s + cfg.debounce_ms as u64);
        let mut consider = |t: u64| best = Some(best.map_or(t, |b: u64| b.min(t)));
        if self.down && self.armed {
            if !self.long_fired {
                consider(self.down_at + cfg.long_ms as u64);
            }
            if power_off_ms > 0 && !self.off_fired {
                consider(self.down_at + power_off_ms as u64);
            }
        }
        best
    }
}

/// Both buttons. See the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Buttons {
    cfg: ButtonConfig,
    nav: One,
    power: One,
}

impl Buttons {
    /// A fresh state machine. The first [`Self::update`] only records the levels.
    pub const fn new(cfg: ButtonConfig) -> Self {
        Self {
            cfg,
            nav: One::NEW,
            power: One::NEW,
        }
    }

    /// The key a button is mapped to.
    pub const fn key_of(&self, button: Button) -> Key {
        match (button, self.cfg.swap_keys) {
            (Button::Nav, false) | (Button::Power, true) => Key::A,
            _ => Key::B,
        }
    }

    /// Feed the current raw levels (`true` = pressed, i.e. the pin reads **low**) at `now_ms`.
    /// Call on every pin edge and at [`Self::next_deadline`].
    pub fn update(&mut self, now_ms: u64, nav_pressed: bool, power_pressed: bool) -> Events {
        let mut out = Events::default();
        let (ka, kb) = (self.key_of(Button::Nav), self.key_of(Button::Power));
        self.nav
            .update(now_ms, nav_pressed, ka, &self.cfg, 0, &mut out);
        self.power.update(
            now_ms,
            power_pressed,
            kb,
            &self.cfg,
            self.cfg.power_off_ms,
            &mut out,
        );
        out
    }

    /// When [`Self::update`] wants to be called again even without an edge (end of a debounce
    /// interval, long-press or power-off time of a held button). `None` = only on an edge.
    pub fn next_deadline(&self) -> Option<u64> {
        let a = self.nav.deadline(&self.cfg, 0);
        let b = self.power.deadline(&self.cfg, self.cfg.power_off_ms);
        match (a, b) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Debounced state of a button (`true` = down). A button held since start reads `true`
    /// here although it produces no events until released.
    pub fn is_down(&self, button: Button) -> bool {
        match button {
            Button::Nav => self.nav.down,
            Button::Power => self.power.down,
        }
    }

    /// Whether the power button was down at start and has not been released yet (the firmware was started by
    /// the key and the user is still holding it).
    pub fn power_held_since_start(&self) -> bool {
        self.power.seen && !self.power.armed
    }
}

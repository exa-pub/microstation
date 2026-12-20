//! Key gestures: a pure state machine fed with the time-stamped key edges of the board and the
//! ticks it asks for (the e-paper profile's recogniser, for up to three keys).
//!
//! * **Long** fires while a key with a long binding is held, [`LONG_MS`] after its key-down;
//!   the release then gives [`Gesture::LongUp`]. A key without one held as long is nothing at
//!   all (it may be the hardware's power switch), not even a single press.
//! * **Double** fires at the second key-down within [`DOUBLE_MS`] of the first release, where
//!   the key has a double binding. The rest of that press is swallowed, and so is a third press
//!   within the window after it.
//! * **Single** fires when it can no longer become anything else: at the key-down on an
//!   *eager* key ([`Gesture::Press`]), at the release on a key without a double binding, and
//!   when the window has expired on a key with one.
//! * A press of another key while a single is pending commits that single first.
//!
//! What a key means is the screen's ([`Bind`]); it is taken at each key-down and kept for that
//! press. Times are milliseconds on any wrapping clock.

use alloc::vec::Vec;

use uimodel::Key;

/// The single / long boundary.
pub const LONG_MS: u32 = 600;
/// From the first release to the second key-down (measured on the e-paper board: taps last
/// 106–179 ms, the gap inside a double press 124–261 ms).
pub const DOUBLE_MS: u32 = 300;

/// What a key means on the current screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Bind {
    /// A double press means something (a single press waits for the window).
    pub double: bool,
    /// The single press acts at the key-down ([`Gesture::Press`]).
    pub eager: bool,
    /// Holding the key means something ([`Gesture::Long`]).
    pub long: bool,
}

impl Bind {
    /// Single at the release, nothing else.
    pub const PLAIN: Bind = Bind {
        double: false,
        eager: false,
        long: false,
    };
}

/// A recognised gesture, by key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    /// Key-down on an eager key.
    Press(Key),
    /// A single press.
    Single(Key),
    /// A double press (at its second key-down).
    Double(Key),
    /// The key has been held [`LONG_MS`].
    Long(Key),
    /// ... and is released.
    LongUp(Key),
}

#[derive(Debug, Clone, Copy, Default)]
struct Track {
    down: bool,
    at: u32,
    bind: Bind,
    /// The rest of this press means nothing.
    swallow: bool,
    /// This press was the second of a double.
    second: bool,
    long: bool,
}

/// A released key whose next key-down may still make a double.
#[derive(Debug, Clone, Copy)]
struct Window {
    key: Key,
    at: u32,
    /// The single press waits for the window (not an eager key).
    single: bool,
}

/// The recogniser.
#[derive(Debug, Clone, Default)]
pub struct Recogniser {
    keys: [Track; 3],
    window: Option<Window>,
    /// The last double: a press of the same key within the window is swallowed.
    after_double: Option<(Key, u32)>,
}

fn idx(k: Key) -> usize {
    match k {
        Key::A => 0,
        Key::B => 1,
        Key::C => 2,
    }
}

const KEYS: [Key; 3] = [Key::A, Key::B, Key::C];

/// `now` is at or after `at` (wrapping clock).
pub fn reached(now: u32, at: u32) -> bool {
    now.wrapping_sub(at) as i32 >= 0
}

impl Recogniser {
    /// Nothing pressed.
    pub fn new() -> Self {
        Self::default()
    }

    /// A key edge at time `t`, with what the key means on the screen now. Gestures in order.
    pub fn edge(&mut self, t: u32, key: Key, down: bool, bind: Bind) -> Vec<Gesture> {
        let mut out = self.tick(t);
        if down {
            self.down(t, key, bind, &mut out);
        } else {
            self.up(t, key, &mut out);
        }
        out
    }

    fn down(&mut self, t: u32, key: Key, bind: Bind, out: &mut Vec<Gesture>) {
        if self.keys[idx(key)].down {
            // (no release in between: a lost edge, or a repeat)
            return;
        }
        // Another key: a pending single is committed first.
        if let Some(w) = self.window {
            if w.key != key {
                self.window = None;
                if w.single {
                    out.push(Gesture::Single(w.key));
                }
            }
        }
        if self.after_double.is_some_and(|(k, _)| k != key) {
            self.after_double = None;
        }
        let mut tr = Track {
            down: true,
            at: t,
            bind,
            ..Track::default()
        };
        if let Some((_, at)) = self.after_double.take() {
            // a third press of the same key: nothing
            if t.wrapping_sub(at) < DOUBLE_MS {
                tr.swallow = true;
                tr.second = true;
                self.keys[idx(key)] = tr;
                return;
            }
        }
        // (only a key that had a double binding at its first press leaves a window)
        if self.window.take().is_some() {
            tr.swallow = true;
            tr.second = true;
            self.keys[idx(key)] = tr;
            out.push(Gesture::Double(key));
            return;
        }
        self.keys[idx(key)] = tr;
        if bind.eager {
            out.push(Gesture::Press(key));
        }
    }

    fn up(&mut self, t: u32, key: Key, out: &mut Vec<Gesture>) {
        let tr = &mut self.keys[idx(key)];
        if !tr.down {
            // (held when the recogniser started: ignored until released)
            return;
        }
        tr.down = false;
        if tr.swallow {
            if tr.second {
                self.after_double = Some((key, t));
            }
            return;
        }
        if tr.long {
            out.push(Gesture::LongUp(key));
            return;
        }
        if t.wrapping_sub(tr.at) >= LONG_MS {
            // held without a meaning (a power switch): not a single press
            return;
        }
        let bind = tr.bind;
        if bind.double {
            self.window = Some(Window {
                key,
                at: t,
                single: !bind.eager,
            });
        } else if !bind.eager {
            out.push(Gesture::Single(key));
        }
    }

    /// Let time pass: the window that expired, the long press that is due.
    pub fn tick(&mut self, now: u32) -> Vec<Gesture> {
        let mut due: Vec<(u32, Gesture)> = Vec::new();
        if let Some(w) = self.window {
            let at = w.at.wrapping_add(DOUBLE_MS);
            if reached(now, at) {
                self.window = None;
                if w.single {
                    due.push((at, Gesture::Single(w.key)));
                }
            }
        }
        if self
            .after_double
            .is_some_and(|(_, at)| reached(now, at.wrapping_add(DOUBLE_MS)))
        {
            self.after_double = None;
        }
        for key in KEYS {
            let tr = &mut self.keys[idx(key)];
            if tr.down && tr.bind.long && !tr.swallow && !tr.long {
                let at = tr.at.wrapping_add(LONG_MS);
                if reached(now, at) {
                    tr.long = true;
                    due.push((at, Gesture::Long(key)));
                }
            }
        }
        // (in the order they happened)
        due.sort_by_key(|(at, _)| at.wrapping_sub(now) as i32);
        due.into_iter().map(|(_, g)| g).collect()
    }

    /// When [`Recogniser::tick`] has something to do, if ever.
    pub fn next_deadline(&self) -> Option<u32> {
        let window = self.window.map(|w| w.at.wrapping_add(DOUBLE_MS));
        let longs = self
            .keys
            .iter()
            .filter(|tr| tr.down && tr.bind.long && !tr.swallow && !tr.long)
            .map(|tr| tr.at.wrapping_add(LONG_MS));
        window
            .into_iter()
            .chain(longs)
            .reduce(|a, b| if reached(b, a) { a } else { b })
    }

    /// The rest of the key's current press means nothing (it was used up at its key-down).
    pub fn swallow(&mut self, key: Key) {
        let tr = &mut self.keys[idx(key)];
        if tr.down {
            tr.swallow = true;
        }
        if self.window.is_some_and(|w| w.key == key) {
            self.window = None;
        }
    }

    /// When the key went down, while it is down.
    pub fn pressed_at(&self, key: Key) -> Option<u32> {
        let tr = &self.keys[idx(key)];
        tr.down.then_some(tr.at)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: Bind = Bind {
        double: true,
        eager: false,
        long: true,
    };

    #[test]
    fn single_double_long() {
        let mut r = Recogniser::new();
        assert!(r.edge(0, Key::A, true, D).is_empty());
        assert!(r.edge(100, Key::A, false, D).is_empty());
        assert_eq!(r.tick(400), [Gesture::Single(Key::A)]);
        r.edge(1000, Key::A, true, D);
        r.edge(1100, Key::A, false, D);
        assert_eq!(r.edge(1250, Key::A, true, D), [Gesture::Double(Key::A)]);
        assert!(r.edge(1350, Key::A, false, D).is_empty());
        r.edge(3000, Key::A, true, D);
        assert_eq!(r.next_deadline(), Some(3600));
        assert_eq!(r.tick(3600), [Gesture::Long(Key::A)]);
        assert_eq!(r.edge(4000, Key::A, false, D), [Gesture::LongUp(Key::A)]);
    }

    #[test]
    fn a_long_press_without_a_meaning_is_nothing() {
        let mut r = Recogniser::new();
        r.edge(0, Key::B, true, Bind::PLAIN);
        assert!(r.tick(700).is_empty());
        assert!(r.edge(900, Key::B, false, Bind::PLAIN).is_empty());
    }

    #[test]
    fn another_key_commits_the_pending_single() {
        let mut r = Recogniser::new();
        r.edge(0, Key::A, true, D);
        r.edge(80, Key::A, false, D);
        assert_eq!(
            r.edge(150, Key::C, true, Bind::PLAIN),
            [Gesture::Single(Key::A)]
        );
        assert_eq!(
            r.edge(200, Key::C, false, Bind::PLAIN),
            [Gesture::Single(Key::C)]
        );
    }
}

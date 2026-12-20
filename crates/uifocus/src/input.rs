//! What the keys, a knob and taps mean: every input becomes an [`Intent`], the same for every
//! profile. The keys' meaning follows their number (`uimodel::Keys`):
//!
//! | Keys | Next | Select | Back | Home / talk |
//! | --- | --- | --- | --- | --- |
//! | One (A) | A | A twice | (Home) | A held |
//! | Two (A, B) | A | B | A twice | A held |
//! | Three (A, B, C) | A | B | C | A held |
//! | Knob (A ⟲, B push, C ⟳) | C (A: previous) | B | B twice | B held |
//!
//! The held key goes Home from anywhere and talks to the main bot on Home (push-to-talk). With
//! one key there is no Back of its own: a screen's own options lead back, the hold goes Home.

use uimodel::{Key, Keys};

use crate::gesture::{Bind, Gesture};

/// What the user asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// The next item (wraps around).
    Next,
    /// The previous item (a knob, a swipe).
    Prev,
    /// Do what the focused item says.
    Select,
    /// One level up.
    Back,
    /// The home key is held: Home, or push-to-talk on Home.
    Hold,
    /// ... and released.
    HoldUp,
    /// Item `i` was tapped: focus it and select it.
    Pick(usize),
}

/// What the screen asks of the keys at a key-down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Want {
    /// Act at the key-down (a call's interrupt, push-to-talk's stop, the wake card's cancel).
    pub eager: bool,
    /// The screen has a Back (a key whose double press is Back waits for it only then).
    pub back: bool,
}

/// What `key` means on a board with `keys`.
pub fn bind(keys: Keys, key: Key, w: Want) -> Bind {
    let plain = Bind {
        eager: w.eager,
        ..Bind::PLAIN
    };
    match (keys, key) {
        (Keys::One, Key::A) => Bind {
            double: true,
            long: true,
            ..plain
        },
        (Keys::Two, Key::A) => Bind {
            double: w.back,
            long: true,
            ..plain
        },
        (Keys::Three | Keys::Abc, Key::A) => Bind {
            long: true,
            ..plain
        },
        (Keys::Knob, Key::B) => Bind {
            double: w.back,
            long: true,
            ..plain
        },
        (Keys::Knob, _) => Bind {
            eager: true,
            ..Bind::PLAIN
        },
        _ => plain,
    }
}

/// What a gesture means on a board with `keys`.
pub fn intent(keys: Keys, g: Gesture) -> Option<Intent> {
    use Gesture::*;
    use Intent::*;
    Some(match (keys, g) {
        (Keys::None, _) => return None,
        (_, Long(_)) => Hold,
        (_, LongUp(_)) => HoldUp,
        (Keys::One, Press(_) | Single(_)) => Next,
        (Keys::One, Double(_)) => Select,
        (Keys::Two, Press(Key::A) | Single(Key::A)) => Next,
        (Keys::Two, Double(Key::A)) => Back,
        (Keys::Two, Press(_) | Single(_)) => Select,
        (Keys::Three | Keys::Abc, Press(k) | Single(k)) => match k {
            Key::A => Next,
            Key::B => Select,
            Key::C => Back,
        },
        (Keys::Knob, Press(Key::A) | Single(Key::A)) => Prev,
        (Keys::Knob, Press(Key::C) | Single(Key::C)) => Next,
        (Keys::Knob, Press(_) | Single(_)) => Select,
        (Keys::Knob, Double(_)) => Back,
        (_, Double(_)) => return None,
    })
}

/// The key that is held for Home and push-to-talk.
pub fn home_key(keys: Keys) -> Key {
    match keys {
        Keys::Knob => Key::B,
        _ => Key::A,
    }
}

/// How the keys are named in the buttons card: (key, what a press does, twice, held).
pub fn legend(keys: Keys) -> &'static [(&'static str, &'static str, &'static str, &'static str)] {
    match keys {
        Keys::None => &[],
        Keys::One => &[("Key", "Next", "Select", "Home · Talk")],
        Keys::Two => &[
            ("Key 1", "Next", "Back", "Home · Talk"),
            ("Key 2", "Select", "", ""),
        ],
        Keys::Three | Keys::Abc => &[
            ("Key 1", "Next", "", "Home · Talk"),
            ("Key 2", "Select", "", ""),
            ("Key 3", "Back", "", ""),
        ],
        Keys::Knob => &[
            ("Turn", "Next · Previous", "", ""),
            ("Push", "Select", "Back", "Home · Talk"),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_count_reaches_every_intent() {
        let g = |k| [Gesture::Single(k), Gesture::Double(k), Gesture::Long(k)];
        for keys in [Keys::One, Keys::Two, Keys::Three, Keys::Knob] {
            let all: alloc::vec::Vec<Intent> = [Key::A, Key::B, Key::C]
                .into_iter()
                .flat_map(g)
                .filter_map(|x| intent(keys, x))
                .collect();
            for want in [Intent::Next, Intent::Select, Intent::Hold] {
                assert!(all.contains(&want), "{keys:?}: {want:?}");
            }
            if keys != Keys::One {
                assert!(all.contains(&Intent::Back), "{keys:?}");
            }
        }
    }
}

//! What the status light shows: a [`Light`] and the time give each LED's colour. Colour
//! lights carry the state in hue and motion, a plain LED (on or off) in its rhythm.

use alloc::vec::Vec;

/// The state the light shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Light {
    /// Nothing to show.
    Off,
    /// Starting.
    Boot,
    /// The station waits for the user: Wi‑Fi setup, the sign-in code.
    Setup,
    /// The password by sound is coming in (its progress, once known).
    Hearing(Option<u8>),
    /// Joining the network, reaching the service, getting a code.
    Connecting,
    /// The microphone is the user's.
    Listening,
    /// The bot prepares its answer.
    Thinking,
    /// The bot speaks.
    Speaking,
    /// Something failed (shown for [`crate::ERROR_MS`]).
    Error,
    /// No connection to the service.
    Offline,
    /// A firmware download (its progress).
    Updating(u8),
}

impl Light {
    /// The picture changes with time (an animation or a rhythm).
    pub fn moves(self, mono: bool) -> bool {
        match self {
            Light::Off | Light::Listening => false,
            Light::Boot => !mono,
            // (a colour light's progress is a still picture)
            Light::Hearing(Some(_)) | Light::Updating(_) => mono,
            // (in colour it follows the voice, not the clock)
            Light::Speaking => mono,
            _ => true,
        }
    }

    /// It follows the audio levels.
    pub fn follows_sound(self) -> bool {
        matches!(self, Light::Listening | Light::Speaking)
    }
}

/// An RGB colour, 8 bits a channel.
pub type Rgb = (u8, u8, u8);

/// The colours: the touch UI's state colours (`uikit::DARK`).
pub const WHITE: Rgb = (0xF5, 0xF5, 0xF5);
pub const BLUE: Rgb = (0x18, 0x84, 0xFC);
pub const GREEN: Rgb = (0x14, 0xC3, 0x70);
pub const AMBER: Rgb = (0xF6, 0x94, 0x12);
pub const RED: Rgb = (0xF7, 0x36, 0x43);
pub const BLACK: Rgb = (0, 0, 0);

/// `c` at `k`/255.
fn dim(c: Rgb, k: u32) -> Rgb {
    let f = |v: u8| (v as u32 * k.min(255) / 255) as u8;
    (f(c.0), f(c.1), f(c.2))
}

/// A triangle wave over `period` ms, 0..=255.
fn wave(t: u32, period: u32) -> u32 {
    let p = t % period;
    let half = period / 2;
    if p < half {
        p * 255 / half
    } else {
        (period - p) * 255 / half
    }
}

/// Breathing: from a fifth to full.
fn breathe(c: Rgb, t: u32, period: u32) -> Rgb {
    dim(c, 51 + wave(t, period) * 204 / 255)
}

/// A comet turning round `n` LEDs once in `period` ms: LED `i`'s share of the light.
fn comet(i: usize, n: usize, t: u32, period: u32) -> u32 {
    let head = (t % period) as u64 * n as u64 * 256 / period as u64;
    // (how far LED i is behind the head, in 1/256 of an LED)
    let pos = i as u64 * 256;
    let behind = (head + n as u64 * 256 - pos) % (n as u64 * 256);
    let tail = (n as u64 * 256 / 2).max(256);
    if behind >= tail {
        12
    } else {
        (12 + (tail - behind) * 243 / tail) as u32
    }
}

/// `n` LEDs filled to `pct` %, the edge LED in proportion.
fn fill(i: usize, n: usize, pct: u8) -> u32 {
    let lit = n as u32 * pct.min(100) as u32 * 255 / 100;
    let from = i as u32 * 255;
    if lit >= from + 255 {
        255
    } else if lit > from {
        (lit - from).max(30)
    } else {
        12
    }
}

/// A voice level 0..=100 as brightness: never below a third.
fn voice(level: u8) -> u32 {
    85 + level.min(100) as u32 * 170 / 100
}

/// The colours of `n` LEDs showing `light` at `t` ms, with the voice at `level` (0..=100).
pub fn colors(light: Light, n: usize, t: u32, level: u8) -> Vec<Rgb> {
    // (fewer than three LEDs cannot show a comet: they breathe instead)
    let ring = n >= 3;
    (0..n)
        .map(|i| match light {
            Light::Off => BLACK,
            Light::Boot if ring => dim(WHITE, comet(i, n, t, 1_600) / 2),
            Light::Boot => breathe(dim(WHITE, 128), t, 1_600),
            Light::Setup => breathe(AMBER, t, 3_000),
            Light::Hearing(Some(p)) => dim(AMBER, fill(i, n, p)),
            Light::Hearing(None) if ring => dim(AMBER, comet(i, n, t, 800)),
            Light::Hearing(None) => breathe(AMBER, t, 600),
            Light::Connecting if ring => dim(BLUE, comet(i, n, t, 1_200)),
            Light::Connecting => breathe(BLUE, t, 1_200),
            Light::Listening => dim(BLUE, voice(level)),
            Light::Thinking if ring => dim(WHITE, comet(i, n, t, 700)),
            Light::Thinking => breathe(WHITE, t, 500),
            Light::Speaking => dim(GREEN, voice(level)),
            Light::Error => {
                if (t / 250).is_multiple_of(2) {
                    RED
                } else {
                    BLACK
                }
            }
            Light::Offline => breathe(dim(RED, 160), t, 4_000),
            Light::Updating(p) => dim(WHITE, fill(i, n, p) / 2),
        })
        .collect()
}

/// A plain LED showing `light` at `t` ms: lit or not.
pub fn lit(light: Light, t: u32) -> bool {
    // (on, off) in ms, repeated
    let blink = |on: u32, off: u32| t % (on + off) < on;
    match light {
        Light::Off => false,
        Light::Boot | Light::Listening => true,
        Light::Setup => blink(1_000, 1_000),
        Light::Hearing(_) | Light::Connecting | Light::Thinking | Light::Updating(_) => {
            blink(200, 200)
        }
        Light::Speaking => blink(450, 150),
        Light::Error => blink(250, 250),
        // three flashes, then a pause
        Light::Offline => t % 2_500 < 1_500 && blink(250, 250),
    }
}

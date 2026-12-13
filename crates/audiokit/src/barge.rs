//! The caller talking over the bot, as a full-duplex call's own detector hears it: first a
//! *suspicion*, then a *confirmation*.
//!
//! A voice detector that follows the room ([`VadConfig::barge_in`]) reports speech after 80 ms
//! of activity. That is quick, but level alone: a door, a rustle or a burst of broadband noise
//! satisfies it as well as a word does, and cutting the bot off on it makes the bot stumble
//! over nothing. So the start of speech only makes a suspicion ([`BargeEvent::Suspect`]: the
//! call ducks the bot's playback, which it can undo), and the bot is cut only when the sound
//! goes on like speech: [`CONFIRM_ACTIVE_MS`] more of activity, [`CONFIRM_VOICED_MS`] and at
//! least half of it more predictable than the background (voiced: [`Vad::speech_like`]), within
//! [`SUSPECT_MS`] ([`BargeEvent::Confirmed`]). Otherwise the suspicion is dropped
//! ([`BargeEvent::Dropped`]: playback back to full). The server's own detector confirms as well
//! (the call does that; it is not seen here).
//!
//! Measured (`crates/callaudio/tests/echo.rs`, the Waveshare board's echo path): a recorded
//! voice over the bot at −30 to −40 dBFS is confirmed; 300 ms of broadband noise up to
//! −30 dBFS is not.

use crate::vad::{Vad, VadConfig, VadEvent};

/// Activity after the start of speech that confirms it (with [`CONFIRM_VOICED_MS`]).
pub const CONFIRM_ACTIVE_MS: u32 = 160;
/// ... of which this much speech-like.
pub const CONFIRM_VOICED_MS: u32 = 80;
/// A suspicion not confirmed within this long is dropped.
pub const SUSPECT_MS: u32 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BargeEvent {
    /// Speech may have begun over the bot.
    Suspect,
    /// It has not: the suspicion lasted `ms`.
    Dropped { ms: u32 },
    /// It has: confirmed `ms` after the suspicion began.
    Confirmed { ms: u32 },
}

#[derive(Debug, Clone, Copy)]
struct Suspicion {
    ms: u32,
    active: u32,
    voiced: u32,
}

/// The detector: a [`Vad`] and the suspicion it may have raised. About 150 bytes.
#[derive(Debug, Clone)]
pub struct BargeIn {
    vad: Vad,
    suspect: Option<Suspicion>,
}

impl BargeIn {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            vad: Vad::new(sample_rate, VadConfig::barge_in()),
            suspect: None,
        }
    }

    /// The voice detector (fed with every sample).
    pub fn vad(&self) -> &Vad {
        &self.vad
    }

    /// A suspicion is running.
    pub fn suspecting(&self) -> bool {
        self.suspect.is_some()
    }

    /// Forgets the suspicion (the bot was cut, or stopped by itself).
    pub fn clear(&mut self) {
        self.suspect = None;
    }

    /// Feeds the microphone's audio (every sample, whatever the turn). `armed`: the bot is
    /// speaking, a start of speech raises a suspicion. Pieces of up to 10 ms see every event.
    pub fn process(&mut self, pcm: &[i16], armed: bool) -> Option<BargeEvent> {
        let frames = self.vad.frames();
        let started = self.vad.process(pcm) == Some(VadEvent::SpeechStart);
        if self.vad.frames() == frames {
            return None;
        }
        let Some(s) = self.suspect.as_mut() else {
            if started && armed {
                self.suspect = Some(Suspicion {
                    ms: 0,
                    active: 0,
                    voiced: 0,
                });
                return Some(BargeEvent::Suspect);
            }
            return None;
        };
        s.ms += 20;
        if self.vad.frame_active() {
            s.active += 20;
            if self.vad.speech_like() {
                s.voiced += 20;
            }
        }
        let ms = s.ms;
        // (voiced for at least half of it: a burst of broadband noise is active and flat, and
        // what follows it — the room, low-frequency and predictable — can add a few voiced
        // frames; measured on the Waveshare board)
        if s.active >= CONFIRM_ACTIVE_MS
            && s.voiced >= CONFIRM_VOICED_MS
            && 2 * s.voiced >= s.active
        {
            self.suspect = None;
            return Some(BargeEvent::Confirmed { ms });
        }
        if !armed || !self.vad.is_speech() || ms >= SUSPECT_MS {
            self.suspect = None;
            return Some(BargeEvent::Dropped { ms });
        }
        None
    }
}

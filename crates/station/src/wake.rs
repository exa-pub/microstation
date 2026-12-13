//! "Hey Grok": the wake word.
//!
//! ```text
//!  audio task (UI core)                                cloud side (network core)
//!  nothing else has the microphone, and Settings
//!  says on → microphone 16 kHz → wakeword::Detector
//!     keeps the last two seconds in a ring
//!  detection → microphone off → chime ─ WakeEvent ─►  signed in, online, no call?
//!     (listening again afterwards)                     "Calling <main bot>…" countdown, and in
//!                                                      parallel the clip → speech-to-text:
//!                                                      not the phrase → countdown withdrawn
//!                                                      UI: WakeCallGo → the call starts
//! ```
//!
//! The detector hears only when nothing else owns the microphone (dictation, a call, the
//! password-by-sound receiver, the shell's `rec`, an app) and the speaker is silent: the audio
//! task does one thing at a time, and listening is what it does when it has nothing to do.
//!
//! This module holds the policy and the pure parts; the listening loop is in `audio/wake.rs`,
//! the countdown and the confirmation in `voice/wake.rs`.

use alloc::boxed::Box;
use alloc::string::String;

use embassy_time::{Duration, Instant};

/// "Hey Grok" out of the box: on, in message mode (owner's decision, 2026-12-12).
pub const WAKE_DEFAULT_ON: bool = true;

/// Confirm a local detection with the speech-to-text service before the call starts (the clip
/// of the last two seconds is sent). The detector then runs one step more sensitive, because a
/// wrong trigger is caught by the service instead of the user.
pub const CLOUD_CONFIRM: bool = true;

/// The ring of what the microphone heard last: two seconds at 16 kHz (64 kB).
pub const CLIP_SAMPLES: usize = 32_000;

/// At most one confirmation request in this time (one per countdown: a user who was not
/// understood and says it again right away is still checked) ...
pub const CONFIRM_MIN_GAP: Duration = Duration::from_secs(4);
/// ... and this many in 24 hours; beyond that detections are confirmed by the user alone.
pub const CONFIRM_DAILY_CAP: u32 = 200;

/// What the user chose in Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WakeSettings {
    /// Listen for the phrase.
    pub enabled: bool,
    /// 0 = relaxed, 1 = default, 2 = strict.
    pub sensitivity: u8,
    /// What "Hey Grok" does: false = a call with the main bot, true = what is said next is
    /// sent to the main bot as a message and its reply is spoken (the default).
    pub message: bool,
}

impl Default for WakeSettings {
    fn default() -> Self {
        Self {
            enabled: WAKE_DEFAULT_ON,
            sensitivity: 1,
            message: true,
        }
    }
}

/// The audio task's listening mode (`Shared::wake_mode`): 0 = do not listen, else the
/// detector's preset + 1.
pub fn wake_mode(settings: WakeSettings, armed: bool, confirm: bool) -> u8 {
    if !settings.enabled || !armed {
        return 0;
    }
    // with a confirmation behind it the detector may be one step more eager
    let step = settings.sensitivity.min(2).saturating_sub(confirm as u8);
    step + 1
}

/// The detector preset of a listening mode.
pub fn sensitivity(mode: u8) -> wakeword::Sensitivity {
    match mode {
        0 | 1 => wakeword::Sensitivity::Relaxed,
        2 => wakeword::Sensitivity::Default,
        _ => wakeword::Sensitivity::Strict,
    }
}

/// The detector and the last two seconds it heard. Built once, on the network core (see
/// [`WakeState::boxed`]), then owned by the audio task.
pub struct WakeState {
    pub(crate) det: wakeword::Detector,
    ring: alloc::vec::Vec<i16>,
    /// Where the next sample goes.
    head: usize,
    /// Samples in the ring.
    len: usize,
}

impl WakeState {
    /// Allocate and build. The detector is 12 kB of plain data and comes out of its
    /// constructor by value: this function's frame holds it for a moment, so it is its own
    /// function, called where the stack has room.
    #[inline(never)]
    pub fn boxed() -> Box<Self> {
        let mut b = Box::<Self>::new_uninit();
        let p = b.as_mut_ptr();
        // SAFETY: every field is written exactly once before `assume_init`
        unsafe {
            core::ptr::addr_of_mut!((*p).det)
                .write(wakeword::Detector::new(wakeword::Config::default()));
            core::ptr::addr_of_mut!((*p).ring).write(alloc::vec![0; CLIP_SAMPLES]);
            core::ptr::addr_of_mut!((*p).head).write(0);
            core::ptr::addr_of_mut!((*p).len).write(0);
            b.assume_init()
        }
    }

    /// Listening begins (again): forget what was heard, take the mode's preset.
    pub(crate) fn restart(&mut self, mode: u8) {
        self.det.reset();
        self.det.set_config(wakeword::Config {
            sensitivity: sensitivity(mode),
            ..wakeword::Config::default()
        });
        (self.head, self.len) = (0, 0);
    }

    pub(crate) fn hear(&mut self, pcm: &[i16]) {
        for &s in pcm {
            self.ring[self.head] = s;
            self.head = (self.head + 1) % CLIP_SAMPLES;
        }
        self.len = (self.len + pcm.len()).min(CLIP_SAMPLES);
    }

    /// What is in the ring, oldest first.
    pub(crate) fn clip(&self) -> Box<[i16]> {
        let start = (self.head + CLIP_SAMPLES - self.len) % CLIP_SAMPLES;
        // (two copies, not a loop with a modulo: the microphone waits meanwhile)
        let first = (CLIP_SAMPLES - start).min(self.len);
        let mut out = alloc::vec::Vec::with_capacity(self.len);
        out.extend_from_slice(&self.ring[start..start + first]);
        out.extend_from_slice(&self.ring[..self.len - first]);
        out.into_boxed_slice()
    }
}

/// A detection, from the audio task. The microphone is still on: what it hears from here on
/// goes into `speech` until the cloud side ends that with `AudioCmd::Stop` (or reads it as the
/// first microphone stream of the call it starts).
pub struct WakeEvent {
    /// The detector's score, 0..=255.
    pub score: u8,
    /// The last two seconds the microphone heard (16 kHz), oldest first: the phrase, for the
    /// service's confirmation.
    pub clip: Box<[i16]>,
    /// What the user says next.
    pub speech: alloc::sync::Arc<callaudio::preroll::PreRoll>,
}

/// Which bot "Hey Grok" calls: the first of the list the conversations show, which is the
/// account's main bot when it has one.
pub fn wake_target(bots: &[uimodel::BotItem]) -> Option<(u32, String)> {
    #[cfg(feature = "bringup")]
    if let Some(bot) = bringup_target(bots) {
        return Some(bot);
    }
    bots.first().map(|b| (b.id, b.name.clone()))
}

/// Hardware bring-up: the bot "Hey Grok" goes to instead of the main one, by name (the
/// firmware's console `wakebot NAME`; applied when the bots list is next read) — so that the
/// wake word can be tested on a bench without talking to the owner's main bot.
#[cfg(feature = "bringup")]
pub static BRINGUP_TARGET: embassy_sync::blocking_mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    core::cell::RefCell<String>,
> = embassy_sync::blocking_mutex::Mutex::new(core::cell::RefCell::new(String::new()));

#[cfg(feature = "bringup")]
fn bringup_target(bots: &[uimodel::BotItem]) -> Option<(u32, String)> {
    let name = BRINGUP_TARGET.lock(|n| n.borrow().clone());
    let bot = bots.iter().find(|b| !name.is_empty() && b.name == name)?;
    Some((bot.id, bot.name.clone()))
}

const HEY: &[&str] = &["hey", "hay", "hei", "heyy", "эй", "хей", "хэй", "ей", "эи"];
const GROK: &[&str] = &[
    "grok", "grock", "grog", "groc", "grokk", "crock", "croc", "грок", "грог", "крок",
];

/// Where the wake phrase is in a transcript: the number of words in front of it, and the byte
/// offset behind it. Strict about the first word ("hey" as recognisers spell it, also in
/// Cyrillic), lenient about the second (recognisers do not know the name, and the sound of it
/// has already been established by the detector); "heygrok" as one word counts. The phrase
/// must begin within the first three words.
fn find_wake_phrase(transcript: &str) -> Option<(usize, usize)> {
    // the words (runs of letters and digits) with where they end
    let mut words: alloc::vec::Vec<(String, usize)> = alloc::vec::Vec::new();
    let mut start = None;
    for (i, c) in transcript.char_indices() {
        match (c.is_alphanumeric(), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                words.push((transcript[s..i].to_lowercase(), i));
                start = None;
            }
            _ => {}
        }
        if words.len() == 4 {
            break;
        }
    }
    if let (Some(s), true) = (start, words.len() < 4) {
        words.push((transcript[s..].to_lowercase(), transcript.len()));
    }
    for i in 0..words.len().min(3) {
        let (word, end) = (&words[i].0, words[i].1);
        // "heygrok" as one word
        let joined = HEY.iter().any(|hey| {
            hey.chars().count() > 1
                && word
                    .strip_prefix(hey)
                    .is_some_and(|rest| GROK.contains(&rest))
        });
        if joined {
            return Some((i, end));
        }
        if HEY.contains(&word.as_str()) {
            if let Some((next, end)) = words.get(i + 1) {
                if GROK.contains(&next.as_str()) {
                    return Some((i, *end));
                }
            }
        }
    }
    None
}

/// Does a transcript of the clip say the wake phrase? The clip is the last two seconds the
/// microphone heard when the detector fired: at most two other words may come before the
/// phrase, and at most two after it (the user may talk on without a pause, and the clip ends
/// up to 0.3 s behind the phrase).
pub fn is_wake_phrase(transcript: &str) -> bool {
    find_wake_phrase(transcript).is_some_and(|(_, end)| {
        transcript[end..]
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .count()
            <= 2
    })
}

/// "Hey Grok, <message>" as the recogniser heard it → the message: the transcript must
/// begin with the phrase (as [`is_wake_phrase`] finds it; this is the confirmation of the
/// local detection), and what follows it is returned without the punctuation in between.
/// `Some("")`: the phrase and nothing else.
pub fn strip_wake_phrase(transcript: &str) -> Option<&str> {
    let (_, end) = find_wake_phrase(transcript)?;
    Some(
        transcript[end..]
            .trim_start_matches(|c: char| !c.is_alphanumeric())
            .trim_end(),
    )
}

/// The rate limit of confirmation requests.
#[derive(Default)]
pub struct ConfirmLimiter {
    last: Option<Instant>,
    day: Option<Instant>,
    in_day: u32,
    /// Requests sent since start.
    pub sent: u32,
    /// Detections that were not sent because of the limit.
    pub skipped: u32,
}

impl ConfirmLimiter {
    /// May a request be sent now? Counts it if so.
    pub fn allow(&mut self, now: Instant) -> bool {
        if self
            .day
            .is_none_or(|d| now.duration_since(d) >= Duration::from_secs(24 * 3600))
        {
            self.day = Some(now);
            self.in_day = 0;
        }
        let spaced = self
            .last
            .is_none_or(|l| now.duration_since(l) >= CONFIRM_MIN_GAP);
        if spaced && self.in_day < CONFIRM_DAILY_CAP {
            self.last = Some(now);
            self.in_day += 1;
            self.sent += 1;
            true
        } else {
            self.skipped += 1;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_phrase_in_the_spellings_a_recogniser_produces() {
        for yes in [
            "hey grok",
            "Hey, Grok.",
            "Hey Grok!",
            "hay grok",
            "hey grock",
            "Hey, Grock?",
            "HEY GROK",
            "heygrok",
            "Hey-Grok",
            "эй грок",
            "Эй, Грок!",
            "хей грок",
            "хэй, грок",
            "um hey grok",
            "ok so hey grok",
            " hey   grok \n",
        ] {
            assert!(is_wake_phrase(yes), "{yes:?}");
        }
    }

    #[test]
    fn other_speech_is_not_the_phrase() {
        for no in [
            "",
            "grok",
            "hey",
            "hey google",
            "hey rock",
            "hey grok what is the weather today",
            "they said hey grok is a model and",
            "I told him hey and then grok",
            "grok hey",
            "what a great book",
            "эй, друг",
            "a",
            "hey grok hey there you all",
        ] {
            assert!(!is_wake_phrase(no), "{no:?}");
        }
        // the user talked on: the clip ends a little behind the phrase
        for yes in [
            "Hey Grok, what",
            "hey grok let's",
            "Hey, Grok. Hey",
            "эй, грок, какая",
        ] {
            assert!(is_wake_phrase(yes), "{yes:?}");
        }
    }

    #[test]
    fn the_message_behind_the_phrase() {
        for (heard, message) in [
            ("Hey Grok, let's chat.", "let's chat."),
            (
                "Hey, Grok! What is the weather today?",
                "What is the weather today?",
            ),
            (
                "hey grock remind me to water the plants",
                "remind me to water the plants",
            ),
            ("HeyGrok: lights off", "lights off"),
            ("Um, hey Grok — are you there?", "are you there?"),
            ("Эй, Грок, какая погода?", "какая погода?"),
            ("Хей грог. Привет", "Привет"),
            ("Hey Grok.", ""),
            (" hey grok \n", ""),
        ] {
            assert_eq!(strip_wake_phrase(heard), Some(message), "{heard:?}");
        }
        for not in [
            "",
            "What is the weather today?",
            "Hey Google, what is the weather today?",
            "hey, what does grok say",
            "So I told them that hey Grok is a product",
            "Grok, hey, listen",
            "эй, друг, привет",
        ] {
            assert_eq!(strip_wake_phrase(not), None, "{not:?}");
        }
    }

    #[test]
    fn listening_modes() {
        let on = |sensitivity| WakeSettings {
            enabled: true,
            sensitivity,
            message: false,
        };
        assert!(
            wake_mode(WakeSettings::default(), true, true) != 0,
            "on by default"
        );
        assert!(WakeSettings::default().message, "messages by default");
        assert_eq!(wake_mode(on(1), false, true), 0, "not armed");
        // with the confirmation: one step more eager, never below relaxed
        assert_eq!(wake_mode(on(1), true, true), 1);
        assert_eq!(wake_mode(on(2), true, true), 2);
        assert_eq!(wake_mode(on(0), true, true), 1);
        // without: as set
        assert_eq!(wake_mode(on(0), true, false), 1);
        assert_eq!(wake_mode(on(1), true, false), 2);
        assert_eq!(wake_mode(on(2), true, false), 3);
        assert_eq!(sensitivity(1), wakeword::Sensitivity::Relaxed);
        assert_eq!(sensitivity(2), wakeword::Sensitivity::Default);
        assert_eq!(sensitivity(3), wakeword::Sensitivity::Strict);
    }

    #[test]
    fn confirmations_are_spaced_and_capped() {
        let t0 = Instant::from_secs(1000);
        let mut l = ConfirmLimiter::default();
        assert!(l.allow(t0));
        assert!(!l.allow(t0 + Duration::from_secs(3)), "too soon");
        assert!(l.allow(t0 + Duration::from_secs(5)));
        assert_eq!((l.sent, l.skipped), (2, 1));
        // the daily cap
        let mut l = ConfirmLimiter::default();
        let mut t = t0;
        for _ in 0..CONFIRM_DAILY_CAP {
            assert!(l.allow(t));
            t += Duration::from_secs(11);
        }
        assert!(!l.allow(t), "capped");
        assert!(
            l.allow(t0 + Duration::from_secs(24 * 3600 + 1)),
            "a new day"
        );
    }
}

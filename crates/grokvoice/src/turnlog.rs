//! The turn record of the last call: what decided, step by step, who had the turn — the
//! server's events, the turn states, what the station's own voice detector heard and how
//! loud, and the end-of-turn fallbacks (`audiokit::turn`, "the end of the user's turn").
//!
//! For a call that "got stuck": the record says whether the server never reported the end of
//! the caller's speech (`server speech_started` and no `speech_stopped`, while the station
//! heard the caller stop and the room at some level), never answered (`speech_stopped`, no
//! `response.created`), cancelled its answer (`response.done cancelled`), or whether the
//! microphone stopped (`mic lost`).
//!
//! The last [`LEN`] entries, in RAM (12 bytes each, a static of under 1 kB), readable from
//! any task: the firmware's console prints them (`lastcall`), during a call or after it,
//! until the next call begins. Recording is a critical section of a few instructions, a few
//! times per turn.

use core::cell::RefCell;
use core::fmt;

use critical_section::Mutex;
use embassy_time::Instant;

/// Entries kept: about the last six turns.
pub const LEN: usize = 64;

/// What an entry records; `a` and `b` as described.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum What {
    /// The call is being dialled.
    Dial,
    /// The line is up.
    Ready,
    /// The turn state became `a` (0 idle, 1 listening, 2 user speaking, 3 thinking, 4 bot
    /// speaking).
    State,
    /// Server: `input_audio_buffer.speech_started`.
    SpeechStarted,
    /// Server: `input_audio_buffer.speech_stopped`.
    SpeechStopped,
    /// Server: `response.created`.
    ResponseCreated,
    /// Server: `response.done`; `a` its status (1 completed, 2 cancelled, 3 failed,
    /// 4 incomplete, 0 other).
    ResponseDone,
    /// The first audio of a reply.
    BotAudio,
    /// Server: the caller's words, recognised; `a` bytes of text.
    UserText,
    /// Server: `error`.
    Error,
    /// The station's detector began to hear the caller: `a` the frame's RMS, `b` the loudest
    /// frame of the quiet before it (the room, as sent).
    CallerOn,
    /// ... stopped hearing the caller: `a` the frame's RMS, `b` the loudest frame of the speech.
    CallerOff,
    /// The end-of-turn assist began (frames go out as silence): `a` the loudest frame since
    /// the caller was last heard — what the server took for speech.
    AssistOn,
    AssistOff,
    /// The station ended the user's turn: commit and `response.create` sent.
    EndTurn,
    /// No reply came: listening again.
    NoReply,
    /// The reply was cut: `a` 0 tap, 1 barge-in the server heard (`speech_started`), 2 barge-in
    /// the station heard (its own detector, confirmed: see `LocalConfirmed`).
    Interrupted,
    /// The microphone was opened (its stream obtained) / lost.
    MicOpen,
    MicLost,
    /// The call ended; `a` the `EndReason` (0 hung up, 1 bot, 2 refused, 3 concurrent,
    /// 4 limit, 5 closed, 6 dropped).
    Ended,
    /// The echo gate (full-duplex boards) opened for a voice over the bot: `a` ms of its start
    /// that had waited in the gate's look-ahead and went out with it.
    GateOpen,
    /// ... weighed a sound over the bot that was not a voice: `a` ms above the threshold.
    GateReject,
    /// ... shut again after the voice.
    GateShut,
    /// The station's detector suspects the caller talks over the bot: playback ducked; `a` the
    /// frame's RMS.
    Suspect,
    /// ... the suspicion came to nothing: playback back to full; `a` ms it lasted.
    SuspectDropped,
    /// ... confirmed by the station's own detector (sustained, speech-like): a cut; `a` ms
    /// since the suspicion began.
    LocalConfirmed,
    /// Server `speech_started` about speech the station already cut the bot for, while a newer
    /// answer plays: ignored; `a` ms between the speech's start and that cut.
    StaleStart,
    /// The station's own barge-in was never confirmed by the server: no commit, listening
    /// again.
    Unconfirmed,
    /// The truncation of a cut answer: `a` ms heard of the item being played, `b` items
    /// truncated (later ones to 0 ms).
    Truncate,
    /// Microphone blocks the call did not take in time and that were lost: `a` so far in this
    /// recording.
    MicDropped,
}

impl What {
    fn name(self) -> &'static str {
        match self {
            What::Dial => "dial",
            What::Ready => "ready",
            What::State => "state",
            What::SpeechStarted => "server speech_started",
            What::SpeechStopped => "server speech_stopped",
            What::ResponseCreated => "server response.created",
            What::ResponseDone => "server response.done",
            What::BotAudio => "reply audio",
            What::UserText => "server transcript",
            What::Error => "server error",
            What::CallerOn => "caller heard",
            What::CallerOff => "caller quiet",
            What::AssistOn => "assist on: sending silence",
            What::AssistOff => "assist off",
            What::EndTurn => "turn ended here: commit + response.create",
            What::NoReply => "no reply: listening again",
            What::Interrupted => "interrupted",
            What::MicOpen => "mic open",
            What::MicLost => "mic lost",
            What::Ended => "ended",
            What::GateOpen => "echo gate open",
            What::GateReject => "echo gate: not a voice",
            What::GateShut => "echo gate shut",
            What::Suspect => "caller suspected over the bot: ducked",
            What::SuspectDropped => "suspicion dropped",
            What::LocalConfirmed => "caller confirmed by the station",
            What::StaleStart => "server speech_started for an earlier cut: ignored",
            What::Unconfirmed => "station barge-in never confirmed: listening again",
            What::Truncate => "truncate",
            What::MicDropped => "mic blocks lost",
        }
    }
}

/// One entry: milliseconds since the call was dialled, what, and two numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub ms: u32,
    pub what: What,
    pub a: u16,
    pub b: u16,
}

fn level(f: &mut fmt::Formatter<'_>, rms: u16) -> fmt::Result {
    if rms == 0 {
        f.write_str("0")
    } else {
        write!(f, "{rms} ({:.0} dBFS)", audiokit::level::dbfs(rms))
    }
}

impl fmt::Display for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:>4}.{:03} {}", self.ms / 1000, self.ms % 1000, self.what.name())?;
        match self.what {
            What::State => f.write_str(match self.a {
                0 => " idle",
                1 => " listening",
                2 => " user speaking",
                3 => " thinking",
                4 => " bot speaking",
                _ => " ?",
            }),
            What::ResponseDone => f.write_str(match self.a {
                1 => " completed",
                2 => " cancelled",
                3 => " failed",
                4 => " incomplete",
                _ => "",
            }),
            What::UserText => write!(f, " ({} bytes)", self.a),
            What::CallerOn => {
                f.write_str(" at ")?;
                level(f, self.a)?;
                f.write_str(", room before at most ")?;
                level(f, self.b)
            }
            What::CallerOff => {
                f.write_str(" at ")?;
                level(f, self.a)?;
                f.write_str(", speech at most ")?;
                level(f, self.b)
            }
            What::AssistOn => {
                f.write_str(", the room at most ")?;
                level(f, self.a)
            }
            What::Interrupted => f.write_str(match self.a {
                0 => " (tap)",
                1 => " (barge-in, server)",
                _ => " (barge-in, station)",
            }),
            What::GateOpen => write!(f, ", {} ms of its start kept", self.a),
            What::GateReject => write!(f, " ({} ms over)", self.a),
            What::Suspect => {
                f.write_str(" at ")?;
                level(f, self.a)
            }
            What::SuspectDropped | What::LocalConfirmed => write!(f, " after {} ms", self.a),
            What::StaleStart => write!(f, " ({} ms before the cut)", self.a),
            What::Truncate => write!(f, " at {} ms ({} items)", self.a, self.b),
            What::MicDropped => write!(f, ": {}", self.a),
            What::Ended => write!(f, " (reason {})", self.a),
            _ => Ok(()),
        }
    }
}

/// A ring of entries.
#[derive(Clone)]
pub struct TurnLog {
    entries: [Entry; LEN],
    /// Entries written in all; the newest is at `(count - 1) % LEN`.
    count: usize,
    start: u64,
}

const EMPTY: Entry = Entry {
    ms: 0,
    what: What::Dial,
    a: 0,
    b: 0,
};

impl Default for TurnLog {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnLog {
    pub const fn new() -> Self {
        Self {
            entries: [EMPTY; LEN],
            count: 0,
            start: 0,
        }
    }

    /// Empties it; times count from `now_ms`.
    pub fn begin(&mut self, now_ms: u64) {
        self.count = 0;
        self.start = now_ms;
    }

    pub fn note(&mut self, now_ms: u64, what: What, a: u16, b: u16) {
        self.entries[self.count % LEN] = Entry {
            ms: now_ms.saturating_sub(self.start).min(u64::from(u32::MAX)) as u32,
            what,
            a,
            b,
        };
        self.count += 1;
    }

    /// Entries written since `begin` (more than [`LEN`]: the oldest are gone).
    pub fn count(&self) -> usize {
        self.count
    }

    /// The entries kept, oldest first.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        let kept = self.count.min(LEN);
        (self.count - kept..self.count).map(move |i| &self.entries[i % LEN])
    }
}

static LOG: Mutex<RefCell<TurnLog>> = Mutex::new(RefCell::new(TurnLog::new()));

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// A new call: the record starts over.
pub fn begin() {
    critical_section::with(|cs| LOG.borrow_ref_mut(cs).begin(now_ms()));
}

/// Adds an entry to the record of the call.
pub fn note(what: What, a: u16, b: u16) {
    tracehook::ev(tracehook::kind::TURN, what as u16, u32::from(a), u32::from(b), 0);
    let now = now_ms();
    critical_section::with(|cs| LOG.borrow_ref_mut(cs).note(now, what, a, b));
}

/// A copy of the record (about 0.5 kB; for the console and tests).
pub fn snapshot() -> TurnLog {
    critical_section::with(|cs| LOG.borrow_ref(cs).clone())
}

/// Hands the record to `line`, one entry per call, oldest first, behind a heading.
pub fn print(mut line: impl FnMut(fmt::Arguments<'_>)) {
    let log = snapshot();
    let lost = log.count().saturating_sub(LEN);
    line(format_args!(
        "last call: {} turn events{}",
        log.count(),
        if lost > 0 { " (the oldest are gone)" } else { "" }
    ));
    for e in log.entries() {
        line(format_args!("{e}"));
    }
}

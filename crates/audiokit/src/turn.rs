//! Turn manager for voice calls: who may talk, and when the microphone audio may reach the
//! server.
//!
//! The realtime voice service does its own voice activity detection and assumes that the client
//! has an echo canceller. The station has none, so what the speaker plays would come back
//! through the microphone, be taken for the user talking, and make the bot interrupt itself.
//! The turn manager prevents that for three classes of hardware:
//!
//! * [`Duplex::Half`] (M5Stack Core2: microphone clock and speaker word clock share a pin).
//!   Strict turns. While the bot speaks the microphone is off ([`TurnManager::mic_wanted`] is
//!   false, frames are dropped). When the reply has been played out the microphone reopens
//!   after a short hold-off. The user interrupts with a tap ([`TurnManager::tap`]).
//! * [`Duplex::FullNoAec`] (ES8311 boards: microphone and speaker run together, no echo
//!   canceller). The microphone stays on, but while the speaker plays (and for an echo tail
//!   afterwards) its frames are replaced by silence, unless the near-end level clearly exceeds
//!   the level expected from the echo: then it is a barge-in, the bot is interrupted and the
//!   audio passes.
//! * [`Duplex::Full`] (headset, or a real echo canceller in front): nothing is gated.
//!
//! It is a pure state machine: the caller passes a monotonic time in milliseconds, reports
//! what the server said and what the speaker path is doing, runs every microphone frame
//! through [`TurnManager::mic`], and drains [`TurnManager::poll`].
//!
//! # The end of the user's turn
//!
//! The server decides it (`server_vad`): `speech_started` makes the state `UserSpeaking`,
//! `speech_stopped` makes it `Thinking`, and the server then answers by itself (the client
//! sends no `commit`, no `response.create`). Its detector needs to *hear* the end: some
//! silence in the audio that follows the speech. A room noise it takes for speech, or audio
//! that stops arriving, leaves it waiting, and the call would stay in `UserSpeaking` for good
//! ("stuck listening"). When the embedder reports what its own detector hears
//! ([`TurnManager::caller`], a VAD that follows the room's noise floor), three bounded
//! fallbacks apply, none of which changes anything while the server does its part:
//!
//! 1. `UserSpeaking`, and the caller has not been heard for `end_assist_ms`: the microphone
//!    frames go out as silence ([`MicAction::Silence`]) until the caller is heard again. The
//!    server's detector gets the quiet it waits for (what the desktop app does on mute).
//! 2. Still `UserSpeaking` `end_force_ms` later, and the caller was heard in this turn: the
//!    turn ends here, [`TurnEvent::EndTurn`] (commit the audio, ask for the reply), `Thinking`.
//!    Only for a turn the server has begun (`speech_started`): a turn that only the station's
//!    own detector began ([`TurnManager::barge_in`]) is never committed — the server heard no
//!    speech in it, and a commit would make the bot answer nothing. It ends there instead,
//!    [`TurnEvent::Unconfirmed`], back to `Listening`.
//! 3. `Thinking` and no reply begins ([`TurnManager::reply_started`], reply audio) within
//!    `reply_timeout_ms` (six times that once a reply has begun without audio yet: a tool at
//!    work): [`TurnEvent::NoReply`], back to `Listening`.
//!
//! # Limits of the full-duplex mode (read this before relying on it)
//!
//! This is an echo *suppressor* (a gate), not a canceller.
//!
//! * While the bot speaks the server hears silence. Barge-in is decided locally from levels
//!   only: the microphone RMS must exceed `playback level x coupling x margin` for
//!   `barge_in_min_ms`. With a loud speaker close to the microphone the echo is as loud as
//!   normal speech and the user has to raise their voice (or tap).
//! * The first `barge_in_min_ms` of an interruption are not sent (keep a pre-roll buffer and
//!   send it when `Interrupt(BargeIn)` arrives if that matters).
//! * The speaker-to-microphone coupling is learned while the bot speaks (a slowly decaying
//!   maximum of microphone level / playback level). It starts from `initial_coupling_db`; if
//!   that is too optimistic for the enclosure the first reply can interrupt itself once. A
//!   changing playback volume changes the coupling: report the level *after* the volume
//!   control, or call [`TurnManager::set_coupling_db`].
//! * Non-linear distortion of a small speaker at high volume, and a noisy room, both eat into
//!   the margin. Loud, sudden room noise counts as a barge-in.

use crate::level::{db_to_ratio, rms};

/// What the audio hardware can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Duplex {
    /// Microphone and speaker cannot run at the same time.
    Half,
    /// They can, but the microphone hears the speaker.
    FullNoAec,
    /// They can, and echo is not a problem (headset, hardware AEC).
    Full,
}

/// State of the conversation, for the UI and the audio routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnState {
    /// No call.
    Idle,
    /// The microphone is live and nobody is talking.
    Listening,
    /// The server (or the local barge-in detector) hears the user.
    UserSpeaking,
    /// The user stopped; the reply has not started.
    Thinking,
    /// Reply audio is arriving or being played.
    BotSpeaking,
}

/// What to do with a microphone frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicAction {
    /// Send it.
    Send,
    /// The frame was zeroed (echo suppression). Send the silence or skip it.
    Silence,
    /// Do not send (microphone off, or hold-off after playback).
    Drop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptReason {
    /// The user tapped.
    Tap,
    /// The user talked over the bot (local detector in `FullNoAec`, server VAD in `Full`).
    BargeIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEvent {
    State(TurnState),
    /// Stop the reply now: flush the playout buffer, cancel the response and tell the server
    /// how much was played.
    Interrupt(InterruptReason),
    /// A reply was played to its end (server-run calls report this to the server).
    PlaybackDone,
    /// The end-of-turn assist began (`true`: microphone frames are now sent as silence) or
    /// ended (see the module's "end of the user's turn").
    EndAssist(bool),
    /// The user's turn is over as far as the station can tell, and the server's voice
    /// detection has not ended it: commit the input audio and ask for the reply. The state
    /// is now `Thinking`.
    EndTurn,
    /// `Thinking`, and no reply began in time: the state is `Listening` again.
    NoReply,
    /// A user turn that only the station's own detector began ([`TurnManager::barge_in`]) was
    /// never confirmed by the server and is over: nothing is committed, the state is
    /// `Listening` again.
    Unconfirmed,
}

/// Settings of a [`TurnManager`]. Start from [`TurnConfig::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnConfig {
    pub duplex: Duplex,
    /// Sample rate of the microphone frames given to [`TurnManager::mic`].
    pub sample_rate: u32,
    /// `Half`: microphone audio discarded after playback ends (speaker tail, amplifier
    /// switch-over, PDM microphone settling).
    pub holdoff_ms: u16,
    /// `FullNoAec`: how long after the speaker went quiet the microphone is still treated as
    /// carrying echo (room reverberation plus the latency of the speaker path).
    pub echo_tail_ms: u16,
    /// `FullNoAec`: how far the microphone level must be above the expected echo to count as
    /// the user talking.
    pub barge_in_margin_db: u8,
    /// `FullNoAec`: for how long.
    pub barge_in_min_ms: u16,
    /// `FullNoAec`: assumed speaker-to-microphone coupling (microphone RMS relative to the
    /// reported playback RMS) before it has been learned. Pessimistic (high) is safe.
    pub initial_coupling_db: i8,
    /// `FullNoAec`: the microphone RMS a barge-in needs at least, whatever the echo estimate.
    pub barge_in_floor: u16,
    /// A finished reply counts as played out only when the speaker has been reported idle
    /// this long after the last reply audio arrived (covers audio still on its way to the
    /// playout buffer).
    pub drain_guard_ms: u16,
    /// `BotSpeaking` without any audio arriving or playing for this long returns to
    /// `Listening` even though the server never said the reply was done (lost event).
    pub stall_timeout_ms: u16,
    /// `UserSpeaking` while the caller has not been heard ([`TurnManager::caller`]) for this
    /// long: frames go out as silence until the caller is heard again. 0: never. (Longer than
    /// the server's own silence rule plus the local detector's hangover, so that it acts only
    /// where the server does not.)
    pub end_assist_ms: u16,
    /// ... and if the server has not ended the turn this much later, the turn ends here
    /// ([`TurnEvent::EndTurn`]), provided the caller was heard in it. 0: never.
    pub end_force_ms: u16,
    /// `Thinking` without a reply beginning for this long: back to `Listening`
    /// ([`TurnEvent::NoReply`]). 0: never.
    pub reply_timeout_ms: u16,
}

impl TurnConfig {
    /// Defaults for a duplex class.
    pub fn new(duplex: Duplex, sample_rate: u32) -> Self {
        Self {
            duplex,
            sample_rate,
            holdoff_ms: if duplex == Duplex::Half { 150 } else { 0 },
            echo_tail_ms: 250,
            barge_in_margin_db: 10,
            barge_in_min_ms: 120,
            initial_coupling_db: 0,
            barge_in_floor: 500,
            drain_guard_ms: 60,
            stall_timeout_ms: 1500,
            end_assist_ms: 1000,
            end_force_ms: 3000,
            reply_timeout_ms: 10_000,
        }
    }
}

const QUEUE: usize = 6;

/// The caller heard this long before the server's `speech_started` counts for that turn.
const CALLER_LEAD_MS: u64 = 1500;

/// How fast the learned coupling may rise and fall, in dB per second.
const COUPLING_RISE_DB_S: f32 = 6.0;
const COUPLING_FALL_DB_S: f32 = 3.0;
/// Playback levels below this teach nothing about the coupling.
const LEARN_MIN_PLAY: u16 = 300;
/// The playback level envelope holds a peak this long, then falls by the factor below per
/// millisecond (20 dB in about 150 ms).
const PLAY_ENV_HOLD_MS: u64 = 100;
const PLAY_ENV_DECAY_PER_MS: f32 = 0.985;

/// The turn state machine. About 150 bytes.
#[derive(Debug, Clone)]
pub struct TurnManager {
    cfg: TurnConfig,
    state: TurnState,
    events: [Option<TurnEvent>; QUEUE],
    /// A reply is in progress: audio was received and it has not been played out or cut.
    reply_active: bool,
    /// The server finished the reply; waiting for the speaker to drain.
    done_pending: bool,
    last_bot_audio_ms: u64,
    /// Last time reply audio arrived or the speaker was busy.
    last_activity_ms: u64,
    /// `Half`: frames are dropped until then.
    holdoff_until_ms: u64,
    /// `FullNoAec`: the microphone carries echo until then.
    echo_until_ms: u64,
    last_playback_ms: u64,
    last_mic_ms: u64,
    play_env: f32,
    play_hold_until_ms: u64,
    coupling_db: f32,
    over_ms: u32,
    /// A barge-in was granted for the current reply: frames pass although echo may remain.
    barged: bool,
    // The end of the user's turn (see the module).
    /// The embedder reports the caller's speech ([`Self::caller`]): the fallbacks may act.
    caller_reported: bool,
    /// When the caller was last heard (or the user's turn began).
    caller_heard_ms: u64,
    /// The caller was heard in the current user turn.
    caller_in_turn: bool,
    /// The server began the current user turn, or confirmed it (`speech_started`).
    server_turn: bool,
    /// Frames are sent as silence (fallback 1).
    assisting: bool,
    /// Since when `Thinking`, or since the reply began.
    thinking_since_ms: u64,
    /// The server began a reply (`response.created`) that has no audio yet.
    responding: bool,
}

impl TurnManager {
    pub fn new(cfg: TurnConfig) -> Self {
        Self {
            cfg,
            state: TurnState::Idle,
            events: [None; QUEUE],
            reply_active: false,
            done_pending: false,
            last_bot_audio_ms: 0,
            last_activity_ms: 0,
            holdoff_until_ms: 0,
            echo_until_ms: 0,
            last_playback_ms: 0,
            last_mic_ms: 0,
            play_env: 0.0,
            play_hold_until_ms: 0,
            coupling_db: f32::from(cfg.initial_coupling_db),
            over_ms: 0,
            barged: false,
            caller_reported: false,
            caller_heard_ms: 0,
            caller_in_turn: false,
            server_turn: false,
            assisting: false,
            thinking_since_ms: 0,
            responding: false,
        }
    }

    pub fn config(&self) -> &TurnConfig {
        &self.cfg
    }

    pub fn state(&self) -> TurnState {
        self.state
    }

    pub fn duplex(&self) -> Duplex {
        self.cfg.duplex
    }

    /// False: a half-duplex board must have its speaker direction active now.
    pub fn mic_wanted(&self) -> bool {
        match self.cfg.duplex {
            Duplex::Half => !matches!(self.state, TurnState::Idle | TurnState::BotSpeaking),
            _ => self.state != TurnState::Idle,
        }
    }

    /// The learned speaker-to-microphone coupling in dB (`FullNoAec`).
    pub fn coupling_db(&self) -> f32 {
        self.coupling_db
    }

    /// Overrides the coupling estimate (e.g. restored from settings, or after a volume change).
    pub fn set_coupling_db(&mut self, db: f32) {
        self.coupling_db = db;
    }

    fn push(&mut self, event: TurnEvent) {
        if let Some(slot) = self.events.iter_mut().find(|e| e.is_none()) {
            *slot = Some(event);
            return;
        }
        // Full: give up the oldest state change (a newer one follows), else the oldest event.
        let victim = self
            .events
            .iter()
            .position(|e| matches!(e, Some(TurnEvent::State(_))))
            .unwrap_or(0);
        self.events.copy_within(victim + 1.., victim);
        self.events[QUEUE - 1] = Some(event);
    }

    fn set_state(&mut self, state: TurnState) {
        if self.state != state {
            self.state = state;
            self.push(TurnEvent::State(state));
        }
    }

    /// Next pending event.
    pub fn poll(&mut self) -> Option<TurnEvent> {
        let first = self.events[0].take()?;
        self.events.copy_within(1.., 0);
        self.events[QUEUE - 1] = None;
        Some(first)
    }

    /// The line is ready: `Idle` -> `Listening`.
    pub fn start(&mut self, now_ms: u64) {
        if self.state == TurnState::Idle {
            self.reply_active = false;
            self.done_pending = false;
            self.barged = false;
            self.over_ms = 0;
            self.play_env = 0.0;
            self.holdoff_until_ms = now_ms;
            self.echo_until_ms = now_ms;
            self.last_activity_ms = now_ms;
            self.last_mic_ms = now_ms;
            self.last_playback_ms = now_ms;
            self.end_of_turn_reset();
            self.set_state(TurnState::Listening);
        }
    }

    /// The call is over: -> `Idle`.
    pub fn stop(&mut self) {
        self.reply_active = false;
        self.done_pending = false;
        self.barged = false;
        self.end_of_turn_reset();
        self.set_state(TurnState::Idle);
    }

    fn end_of_turn_reset(&mut self) {
        self.caller_in_turn = false;
        self.server_turn = false;
        self.assisting = false;
        self.responding = false;
    }

    /// The server heard the user start talking.
    pub fn user_speech_started(&mut self, now_ms: u64) {
        match (self.state, self.cfg.duplex) {
            (TurnState::Idle, _) => {}
            // With the microphone off this can only be late news about audio sent before the
            // reply started; the server cancels the reply itself and `bot_done` follows.
            (TurnState::BotSpeaking, Duplex::Half) => {}
            (TurnState::BotSpeaking, _) => {
                // Server-side barge-in: the server has already dropped the reply.
                self.interrupt(InterruptReason::BargeIn, TurnState::UserSpeaking);
                self.user_turn_began(now_ms);
                self.server_turn = true;
            }
            // (the server confirms a turn the station's detector began)
            (TurnState::UserSpeaking, _) => self.server_turn = true,
            _ => {
                // (a reply the server had begun is cancelled by the server: `bot_done` follows)
                self.responding = false;
                self.set_state(TurnState::UserSpeaking);
                self.user_turn_began(now_ms);
                self.server_turn = true;
            }
        }
    }

    /// The station's own detector heard the user talk over the bot, and is sure enough to cut
    /// it off (`BotSpeaking` only; a full-duplex board): [`TurnEvent::Interrupt`], then
    /// `UserSpeaking` — a turn the server has not begun until its `speech_started` confirms it
    /// (see the module: it is never committed by the station).
    pub fn barge_in(&mut self, now_ms: u64) {
        if self.state == TurnState::BotSpeaking && self.cfg.duplex != Duplex::Half {
            self.interrupt(InterruptReason::BargeIn, TurnState::UserSpeaking);
            self.user_turn_began(now_ms);
            self.server_turn = false;
        }
    }

    /// The state became `UserSpeaking`.
    fn user_turn_began(&mut self, now_ms: u64) {
        // The server reports the start of speech late (its own detector, then the network):
        // a caller heard shortly before counts for this turn.
        self.caller_in_turn = now_ms.saturating_sub(self.caller_heard_ms) < CALLER_LEAD_MS;
        self.caller_heard_ms = self.caller_heard_ms.max(now_ms);
    }

    /// The server heard the user stop.
    pub fn user_speech_stopped(&mut self, now_ms: u64) {
        if self.state == TurnState::UserSpeaking {
            self.thinking(now_ms);
        }
    }

    fn thinking(&mut self, now_ms: u64) {
        self.thinking_since_ms = now_ms;
        self.set_assist(false);
        self.set_state(TurnState::Thinking);
    }

    /// The server began a reply (`response.created`). A reply that has begun is waited for
    /// longer than one that has not (see `reply_timeout_ms`).
    pub fn reply_started(&mut self, now_ms: u64) {
        if self.state != TurnState::Idle && !self.reply_active {
            self.responding = true;
            self.thinking_since_ms = now_ms;
        }
    }

    /// What the call's own voice detector makes of the microphone frame being sent: `speech`
    /// if it hears the caller in it (a detector relative to the room's noise floor, like
    /// `vad::VadConfig::barge_in()`: its decision for the frame alone or its smoothed one, so
    /// that a word that begins while the assist is on gets through at once). Call it for
    /// every frame, before [`Self::mic`]; without it the end-of-turn fallbacks stay off.
    pub fn caller(&mut self, now_ms: u64, speech: bool) {
        self.caller_reported = true;
        if speech {
            self.caller_heard_ms = now_ms;
            if self.state == TurnState::UserSpeaking {
                self.caller_in_turn = true;
            }
        }
        self.check_turn_end(now_ms);
    }

    /// Frames are being sent as silence to let the server end the user's turn.
    pub fn end_assist(&self) -> bool {
        self.assisting
    }

    fn set_assist(&mut self, on: bool) {
        if self.assisting != on {
            self.assisting = on;
            self.push(TurnEvent::EndAssist(on));
        }
    }

    /// The fallbacks for an end of turn that the server does not find (see the module).
    fn check_turn_end(&mut self, now_ms: u64) {
        match self.state {
            TurnState::UserSpeaking if self.caller_reported && self.cfg.end_assist_ms > 0 => {
                let quiet = now_ms.saturating_sub(self.caller_heard_ms);
                let assist = u64::from(self.cfg.end_assist_ms);
                if self.cfg.end_force_ms > 0 && quiet >= assist + u64::from(self.cfg.end_force_ms)
                {
                    if !self.server_turn {
                        // (the station's detector alone began it: nothing to commit)
                        self.push(TurnEvent::Unconfirmed);
                        self.set_assist(false);
                        self.end_of_turn_reset();
                        self.set_state(TurnState::Listening);
                    } else if self.caller_in_turn {
                        self.push(TurnEvent::EndTurn);
                        self.thinking(now_ms);
                    } else {
                        self.set_assist(true);
                    }
                } else {
                    self.set_assist(quiet >= assist);
                }
            }
            TurnState::Thinking if self.cfg.reply_timeout_ms > 0 => {
                let limit = u64::from(self.cfg.reply_timeout_ms) * if self.responding { 6 } else { 1 };
                if now_ms.saturating_sub(self.thinking_since_ms) >= limit {
                    self.responding = false;
                    self.push(TurnEvent::NoReply);
                    self.set_state(TurnState::Listening);
                }
            }
            _ => self.set_assist(false),
        }
    }

    /// Reply audio arrived (first or further chunk).
    pub fn bot_audio(&mut self, now_ms: u64) {
        if self.state == TurnState::Idle {
            return;
        }
        if !self.reply_active {
            self.reply_active = true;
            self.done_pending = false;
            self.barged = false;
            self.over_ms = 0;
        }
        self.last_bot_audio_ms = now_ms;
        self.last_activity_ms = now_ms;
        self.responding = false;
        self.set_assist(false);
        self.set_state(TurnState::BotSpeaking);
    }

    /// The server finished the reply: no more audio will come for it.
    pub fn bot_done(&mut self, now_ms: u64) {
        if self.state == TurnState::Idle {
            return;
        }
        self.responding = false;
        if self.reply_active {
            self.done_pending = true;
        } else {
            // A reply without audio (tool call, cancelled before it spoke).
            if self.state == TurnState::Thinking {
                self.set_state(TurnState::Listening);
            }
            self.last_activity_ms = now_ms;
        }
    }

    /// Reports the speaker path: samples still queued, whether it is idle (nothing queued and
    /// nothing sounding), and the RMS level of what is being played. Call it for every
    /// speaker block, or every 10..50 ms.
    pub fn playback(&mut self, now_ms: u64, queued_samples: usize, idle: bool, level: u16) {
        let dt = now_ms.saturating_sub(self.last_playback_ms).min(1000) as i32;
        self.last_playback_ms = now_ms;
        // Peak-hold envelope of the playback level: the echo of a sound reaches the microphone
        // later than its level report and rings on.
        let lv = f32::from(level);
        if lv >= self.play_env {
            self.play_env = lv;
            self.play_hold_until_ms = now_ms + PLAY_ENV_HOLD_MS;
        } else if now_ms > self.play_hold_until_ms {
            self.play_env = (self.play_env * libm::powf(PLAY_ENV_DECAY_PER_MS, dt as f32)).max(lv);
        }
        if !idle || queued_samples > 0 || level > 0 {
            self.last_activity_ms = now_ms;
            self.echo_until_ms = now_ms + u64::from(self.cfg.echo_tail_ms);
        }
        if self.reply_active
            && self.done_pending
            && idle
            && queued_samples == 0
            && now_ms.saturating_sub(self.last_bot_audio_ms) >= u64::from(self.cfg.drain_guard_ms)
        {
            self.reply_active = false;
            self.done_pending = false;
            self.push(TurnEvent::PlaybackDone);
            if self.state == TurnState::BotSpeaking {
                self.back_to_listening(now_ms);
            }
            self.barged = false;
        }
        self.check_stall(now_ms);
        self.check_turn_end(now_ms);
    }

    fn back_to_listening(&mut self, now_ms: u64) {
        self.holdoff_until_ms = now_ms + u64::from(self.cfg.holdoff_ms);
        self.set_state(TurnState::Listening);
    }

    fn check_stall(&mut self, now_ms: u64) {
        if self.state == TurnState::BotSpeaking
            && !self.done_pending
            && now_ms.saturating_sub(self.last_activity_ms) >= u64::from(self.cfg.stall_timeout_ms)
        {
            // The reply went quiet without an end. Do not keep the microphone shut.
            self.reply_active = false;
            self.back_to_listening(now_ms);
        }
    }

    fn interrupt(&mut self, reason: InterruptReason, next: TurnState) {
        self.reply_active = false;
        self.done_pending = false;
        self.barged = true;
        self.over_ms = 0;
        self.push(TurnEvent::Interrupt(reason));
        self.set_state(next);
    }

    /// "Tap to interrupt": while the bot speaks, cuts the reply and returns to `Listening`.
    /// Ignored in other states.
    pub fn tap(&mut self, now_ms: u64) {
        if self.state == TurnState::BotSpeaking || self.reply_active {
            self.interrupt(InterruptReason::Tap, TurnState::Listening);
            self.holdoff_until_ms = now_ms + u64::from(self.cfg.holdoff_ms);
        }
    }

    /// Run every microphone frame through this. It may zero the frame.
    pub fn mic(&mut self, now_ms: u64, frame: &mut [i16]) -> MicAction {
        let dt_ms = now_ms.saturating_sub(self.last_mic_ms).min(1000) as u32;
        self.last_mic_ms = now_ms;
        self.check_stall(now_ms);
        self.check_turn_end(now_ms);
        let action = match (self.state, self.cfg.duplex) {
            (TurnState::Idle, _) => MicAction::Drop,
            (_, Duplex::Full) => MicAction::Send,
            (TurnState::BotSpeaking, Duplex::Half) => MicAction::Drop,
            (_, Duplex::Half) => {
                if now_ms < self.holdoff_until_ms {
                    MicAction::Drop
                } else {
                    MicAction::Send
                }
            }
            (_, Duplex::FullNoAec) => self.mic_no_aec(now_ms, dt_ms, frame),
        };
        if action == MicAction::Send && self.assisting {
            // The server waits for the end of a turn the caller has finished: let it hear the
            // quiet (an empty `frame` is the caller's to replace: the session's wire path).
            frame.fill(0);
            return MicAction::Silence;
        }
        action
    }

    fn mic_no_aec(&mut self, now_ms: u64, dt_ms: u32, frame: &mut [i16]) -> MicAction {
        let echo_possible = now_ms < self.echo_until_ms;
        if !echo_possible {
            self.over_ms = 0;
            return MicAction::Send;
        }
        if self.barged {
            // The user has the floor; the caller is flushing the speaker.
            return MicAction::Send;
        }
        let level = rms(frame);
        let echo = self.play_env * db_to_ratio(self.coupling_db);
        let threshold = (echo * db_to_ratio(f32::from(self.cfg.barge_in_margin_db)))
            .max(f32::from(self.cfg.barge_in_floor));
        let frame_ms = if self.cfg.sample_rate > 0 {
            (frame.len() as u64 * 1000 / u64::from(self.cfg.sample_rate)) as u32
        } else {
            dt_ms
        };
        if f32::from(level) > threshold {
            self.over_ms += frame_ms.max(1);
            if self.over_ms >= u32::from(self.cfg.barge_in_min_ms) {
                let was_speaking = self.state == TurnState::BotSpeaking || self.reply_active;
                if was_speaking {
                    self.interrupt(InterruptReason::BargeIn, TurnState::UserSpeaking);
                    self.user_turn_began(now_ms);
                    self.server_turn = false;
                } else {
                    // Only the echo tail was left: nothing to interrupt, just let the user through.
                    self.barged = true;
                    self.over_ms = 0;
                }
                return MicAction::Send;
            }
        } else {
            self.over_ms = self.over_ms.saturating_sub(frame_ms.max(1));
            // Learn the coupling from frames that are plausibly echo only.
            if self.over_ms == 0 && self.play_env >= f32::from(LEARN_MIN_PLAY) && level > 0 {
                let ratio_db = 20.0 * libm::log10f(f32::from(level) / self.play_env);
                let dt = dt_ms.max(1) as f32 / 1000.0;
                if ratio_db > self.coupling_db {
                    self.coupling_db = (self.coupling_db + COUPLING_RISE_DB_S * dt).min(ratio_db);
                } else {
                    self.coupling_db = (self.coupling_db - COUPLING_FALL_DB_S * dt).max(ratio_db);
                }
            }
        }
        frame.fill(0);
        MicAction::Silence
    }
}

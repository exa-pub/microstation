//! Realtime voice call (protocol spec §4.7): a WebSocket to the realtime endpoint carrying
//! JSON events with base64 PCM16 24 kHz mono in both directions, server VAD turn taking.
//!
//! [`CallSession`] is one object owned by one task. The embedder drives it:
//!
//! ```text
//! loop {
//!     match select(call.next_event(), mic_frames.receive()).await {
//!         First(event) => ui.handle(event),           // TurnState, captions, Ended, ...
//!         Second(frame) => call.push_mic(&frame).await?,
//!     }
//!     // speaker task (same executor): call.sink().pop(&mut i2s_block)
//! }
//! ```
//!
//! * Bot audio is decoded incrementally (JSON string → base64 → PCM → optional resampling)
//!   straight into the [`PlayoutSink`]; when the sink is full the session stops reading from
//!   the socket, so the jitter buffer bounds memory and TCP applies back-pressure.
//! * Microphone audio goes through the [`TurnManager`] (half-duplex gating, ducking, local
//!   barge-in), is resampled to 24 kHz if needed and sent in bounded
//!   `input_audio_buffer.append` frames built in place in the transmit buffer.
//! * `next_event` is cancel-safe (see [`Connector`]).
//!
//! * The receive side (WebSocket, JSON, base64 → playout) is a [`Downlink`] fed plaintext in
//!   pieces of any size. The session runs it over what it reads, or hands it to the stream's
//!   platform ([`CallSession::offload_rx`]), which runs it where the data arrives (the station:
//!   in the radio's frames on the second core). Either way, what the session acts on comes to
//!   it through a small queue of records.
//!
//! Heap use: 2 kB for that queue, the size of the hold buffer for the last event's text and
//! about 1.7 kB for the receive side's state, taken when the call starts (and what the
//! connector's stream needs). The other buffers are
//! supplied by the caller ([`CallBuffers`]) and can live in PSRAM.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::fmt::{self, Write as _};

use audiokit::b64;
use audiokit::pcm::samples_to_le;
use audiokit::resample::Resampler;
use audiokit::turn::{
    Duplex, InterruptReason, MicAction, TurnConfig, TurnEvent, TurnManager, TurnState,
};
use audiokit::barge::{BargeEvent, BargeIn};
use embassy_futures::select::{select, Either};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use embedded_io_async::{ErrorKind, Read, Write};

use crate::downlink::{tag, Downlink, OffloadJob, Queue, RECORD_MAX};
use crate::json::escape_into;
use crate::net::{
    utf8_prefix, Clock, Connector, FixedStr, Rng, RxBuf, RxOffload, SliceWriter, TxBuf, Url,
};
use crate::realtime::EventKind;
use crate::turnlog::{self, What};
use crate::ws::{self, HandshakeError, Upgrade, MAX_HEADER, OP_CLOSE, OP_PONG, OP_TEXT};

/// (the playout types' old home: convo, station, the firmware and grokctl name them here)
pub use crate::playout::{CsPlayout, PlayoutSink, SharedPlayout};

/// Sample rate of the realtime endpoint's answer, and of the caller's audio unless the
/// microphone is 16 kHz (see [`uplink_rate`]).
pub const WIRE_RATE: u32 = 24_000;

/// The rate the caller's audio goes to the service at, for a microphone of `mic_rate`: as
/// captured when the service takes that rate (16 or 24 kHz: no resampling, and a third fewer
/// bytes than 24 kHz for 16 kHz audio), otherwise [`WIRE_RATE`].
pub const fn uplink_rate(mic_rate: u32) -> u32 {
    match mic_rate {
        16_000 => 16_000,
        _ => WIRE_RATE,
    }
}

const APPEND_PREFIX: &[u8] = br#"{"type":"input_audio_buffer.append","audio":""#;
const APPEND_SUFFIX: &[u8] = br#""}"#;
/// Room kept in the transmit buffer for one control message behind an audio frame.
const CTL_RESERVE: usize = 320;
/// Silence (ducked or gated frames) is still sent for this long, so that the server VAD sees
/// the end of the turn; after that nothing is sent until there is sound again.
const SILENCE_TAIL_MS: u32 = 800;
/// A write to the socket that makes no progress for this long ends the call as dropped.
const SEND_TIMEOUT: Duration = Duration::from_secs(5);
/// Audio that has waited this long in the playout for more of its kind is played as it is.
const HELD_TIMEOUT: Duration = Duration::from_millis(1500);
/// A hang-up is done this long after it was asked for, at the latest (the close frame written,
/// and the server's answer to it if it comes that soon).
const HANG_UP_LINGER: Duration = Duration::from_millis(150);
/// Captions are handed out in pieces of at most this many bytes.
const TEXT_CAP: usize = 256;
/// The queue from the receive side to the session (records of events, captions, pings).
const QUEUE_BYTES: usize = 2048;

/// The microphone's way to the wire as far as it needs no session: resampling to the wire
/// rate and base64. For an embedder that prepares the caller's audio away from the session
/// (on another core) and hands it over with [`CallSession::push_mic_wire`]; the result is
/// what [`CallSession::push_mic`] makes of the same samples.
pub struct MicEncoder {
    rs: Option<Resampler>,
    /// Up to two samples at the wire rate that did not make a whole base64 group (three
    /// samples) with their block; they go first with the next block.
    carry: [i16; 2],
    carried: usize,
}

impl MicEncoder {
    /// `None` if `mic_rate` cannot be converted to the wire rate ([`uplink_rate`]).
    pub fn new(mic_rate: u32) -> Option<Self> {
        Self::with_wire_rate(mic_rate, uplink_rate(mic_rate))
    }

    /// The same for an explicit wire rate (the session's [`CallConfig::wire_mic_rate`]).
    pub fn with_wire_rate(mic_rate: u32, wire_rate: u32) -> Option<Self> {
        resampler(mic_rate, wire_rate).ok().map(|rs| Self {
            rs,
            carry: [0; 2],
            carried: 0,
        })
    }

    /// Characters a block of `samples` at the microphone's rate needs in `out`.
    pub fn chars(&self, samples: usize) -> usize {
        let wire = match &self.rs {
            None => samples,
            Some(rs) => rs.max_output(samples),
        };
        b64::encoded_len(wire * 2)
    }

    /// Encodes one block (30 ms at most). Returns (characters written, samples at the wire
    /// rate they stand for). The session puts the blocks one behind the other, so each makes a
    /// whole number of base64 groups (three samples): up to two samples are kept back for the
    /// next block (a 20 ms block at 16 kHz is 320 samples). `None` for an `out` that is too
    /// small (the block is lost).
    pub fn encode(&mut self, pcm: &[i16], out: &mut [u8]) -> Option<(usize, usize)> {
        let mut wire = [0i16; 722];
        wire[..self.carried].copy_from_slice(&self.carry[..self.carried]);
        let at = self.carried;
        let made = match &mut self.rs {
            None => {
                let n = pcm.len().min(wire.len() - at);
                wire[at..at + n].copy_from_slice(&pcm[..n]);
                n
            }
            Some(rs) => rs.process(pcm, &mut wire[at..]).1,
        };
        let all = at + made;
        let samples = all / 3 * 3;
        if out.len() < b64::encoded_len(samples * 2) {
            return None;
        }
        self.carried = all - samples;
        self.carry[..self.carried].copy_from_slice(&wire[samples..all]);
        let mut enc = b64::Encoder::new();
        let mut bytes = [0u8; 96];
        let mut at = 0;
        for block in wire[..samples].chunks(48) {
            let n = samples_to_le(block, &mut bytes);
            at += enc.encode(&bytes[..n], &mut out[at..]).1;
        }
        Some((at, samples))
    }
}

/// The credential that accompanies the client secret of a server-run call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndUserCredential<'a> {
    None,
    PartnerToken(&'a str),
    CursorGrant(&'a str),
}

/// The answer of `GrokBotService/MintSandVoiceCallSecret` (the embedder mints through
/// `grokclient`; a secret is good for one dial).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceSecret<'a> {
    /// `wss://api.x.ai/v1/realtime[/bots/<id>]`.
    pub websocket_url: &'a str,
    pub model: &'a str,
    pub client_secret: &'a str,
    pub credential: EndUserCredential<'a>,
    pub expires_at_unix_seconds: i64,
    /// `true`: the server runs prompt and tools; the client only moves audio.
    pub server_run: bool,
}

impl<'a> VoiceSecret<'a> {
    pub fn from_mint(resp: &'a grokpb::aiserver::v1::MintSandVoiceCallSecretResponse) -> Self {
        use grokpb::aiserver::v1::mint_sand_voice_call_secret_response::EndUserCredential as E;
        Self {
            websocket_url: &resp.websocket_url,
            model: &resp.model,
            client_secret: &resp.client_secret,
            credential: match &resp.end_user_credential {
                Some(E::XaiPartnerToken(t)) => EndUserCredential::PartnerToken(t),
                Some(E::CursorGrant(g)) => EndUserCredential::CursorGrant(g),
                None => EndUserCredential::None,
            },
            expires_at_unix_seconds: resp.expires_at_unix_seconds,
            server_run: resp.server_run,
        }
    }

    /// `true` if the clock is set and the secret's lifetime is over.
    pub fn is_expired(&self, clock: &impl Clock) -> bool {
        let now = clock.unix_millis();
        now != 0
            && self.expires_at_unix_seconds > 0
            && now / 1000 >= self.expires_at_unix_seconds as u64
    }

    /// The desktop only dials `wss://api.x.ai/…`; production builds should check this.
    pub fn is_production_host(&self) -> bool {
        self.websocket_url.starts_with("wss://api.x.ai/")
    }
}

/// Settings of a call.
#[derive(Debug, Clone)]
pub struct CallConfig<'a> {
    /// Duplex class of the board (`BoardCaps`): half-duplex, full-duplex without echo
    /// cancellation, or full-duplex with AEC / headset.
    pub duplex: Duplex,
    /// Sample rate of the frames given to `push_mic`: 16000 or 24000.
    pub mic_rate: u32,
    /// Sample rate of the caller's audio on the wire (`session.update`'s input format):
    /// [`uplink_rate`] of `mic_rate` unless set otherwise; 16000 or 24000.
    pub wire_mic_rate: u32,
    /// Sample rate delivered to the sink: 24000 or 16000.
    pub speaker_rate: u32,
    /// `agent.voice_id`, if the bot has one.
    pub voice: Option<&'a str>,
    /// Transcription language hint (two-letter code); `None` for automatic.
    pub language_hint: Option<&'a str>,
    /// `agent.voice_speed`.
    pub speed: Option<f32>,
    /// App-run calls only: prompt from `VoiceCallHarnessSession`.
    pub instructions: Option<&'a str>,
    /// App-run calls only: the `tools` array as JSON text.
    pub tools_json: Option<&'a str>,
    /// Audio per `input_audio_buffer.append` frame, in milliseconds (bounded by the transmit
    /// buffer).
    pub mic_chunk_ms: u16,
    /// Extra headers for the WebSocket upgrade (the desktop is a browser and sends `Origin`).
    pub extra_headers: &'a [(&'a str, &'a str)],
    /// Budget for connecting and upgrading.
    pub dial_timeout: Duration,
    /// After the first `ping` event, this long without any frame means the path is dead.
    pub silence_timeout: Duration,
    /// Turn manager tuning; `None`: `TurnConfig::new(duplex, mic_rate)`.
    pub turn: Option<TurnConfig>,
    /// `Duplex::Full` only: also detect the user talking over the bot locally (a VAD on the
    /// clean microphone signal) and stop playback at once, instead of waiting for the server's
    /// `speech_started`. That event travels in the same stream as the audio and can sit
    /// behind seconds of it while the playout buffer is full.
    pub local_barge_in: bool,
}

impl CallConfig<'_> {
    pub fn new(duplex: Duplex, mic_rate: u32, speaker_rate: u32) -> Self {
        Self {
            duplex,
            mic_rate,
            wire_mic_rate: uplink_rate(mic_rate),
            speaker_rate,
            voice: None,
            language_hint: None,
            speed: None,
            instructions: None,
            tools_json: None,
            mic_chunk_ms: 40,
            extra_headers: &[],
            dial_timeout: Duration::from_secs(15),
            silence_timeout: Duration::from_secs(20),
            turn: None,
            local_barge_in: true,
        }
    }
}

/// Hold buffer of a call whose tools the client runs: the longest tool arguments it takes
/// whole (longer ones come with `truncated`). A `send_task` request may have 2000 characters
/// (`harness::TASK_REQUEST_MAX`); written as `\uXXXX` each — a server may escape what is not
/// ASCII; Cyrillic as plain UTF-8 is 2 bytes — that is 12 000 bytes, and 4 kB remain for the
/// rest of the arguments. The session keeps a second buffer of this size for the event's text.
pub const CALL_HOLD: usize = 16 * 1024;

/// Caller-supplied memory of a call. Sizes: `rx` ≥ 512 (2 kB recommended: it is the unit in
/// which socket data is read), `tx` ≥ 1024 (4 kB recommended: 40 ms audio frames need 2.7 kB;
/// an app-run `session.update` with a long prompt must fit), `hold` ≥ 256 (1 kB recommended:
/// the longest caption, user transcript or tool arguments handed out in one piece;
/// [`CALL_HOLD`] when the client runs the tools).
pub struct CallBuffers<'b> {
    pub rx: &'b mut [u8],
    pub tx: &'b mut [u8],
    pub hold: &'b mut [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallError {
    /// The URL of the secret cannot be parsed.
    BadUrl,
    SecretExpired,
    /// `mic_rate` / `speaker_rate` cannot be converted to and from 24 kHz.
    UnsupportedRate,
    /// A buffer is below its minimum, or a message does not fit the transmit buffer.
    BufferTooSmall,
    /// The connector could not open the stream.
    Connect,
    Timeout,
    Handshake(HandshakeError),
    Io(ErrorKind),
    /// The call is over (see the `Ended` event).
    Ended,
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::BadUrl => f.write_str("call: bad websocket url"),
            CallError::SecretExpired => f.write_str("call: the voice secret has expired"),
            CallError::UnsupportedRate => f.write_str("call: unsupported sample rate"),
            CallError::BufferTooSmall => f.write_str("call: buffer too small"),
            CallError::Connect => f.write_str("call: cannot connect"),
            CallError::Timeout => f.write_str("call: timeout"),
            CallError::Handshake(e) => e.fmt(f),
            CallError::Io(kind) => write!(f, "call: i/o error {kind:?}"),
            CallError::Ended => f.write_str("call: ended"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for CallError {}

/// Why a call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// We hung up (close code 1000 from our side).
    HungUp,
    /// The bot ended the call (4435).
    BotEnded,
    /// The server refused the call; `detail` holds the refusal code (`bot_call_unavailable`
    /// means: fall back to an app-run call).
    Refused,
    /// Policy close: another session of the account is active.
    ConcurrentSession,
    /// Policy close: the session length limit.
    MinuteLimit,
    /// Another terminal close (1000 from the server, 4000–4999).
    Closed,
    /// The connection dropped, went silent or broke the protocol.
    Dropped,
}

/// What happens in a call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CallEvent<'a> {
    /// The line is ready: the session is configured, the microphone may be fed.
    Ready,
    /// Bot audio was queued into the sink (`samples` at the speaker rate).
    BotAudio { samples: usize },
    /// A piece of what the bot is saying (caption). Append it.
    BotTranscriptDelta(&'a str),
    /// The caption of the current answer is complete.
    BotTranscriptDone,
    /// What the user said, as recognised by the server. `is_final == false`: interim text
    /// that the next one replaces.
    UserTranscript { text: &'a str, is_final: bool },
    /// The turn changed. On a half-duplex board: `BotSpeaking` = switch to the speaker,
    /// anything else = microphone.
    ///
    /// The server's voice detection shows here: `UserSpeaking` is its
    /// `input_audio_buffer.speech_started`, the state that follows `UserSpeaking` (`Thinking`)
    /// its `speech_stopped`. An embedder that waits for the caller to speak first (the
    /// greeting of an app-run call) holds its timer on the one and restarts it on the other.
    TurnState(TurnState),
    /// Playback was cut: by `interrupt()` (tap) or because the user talked over the bot.
    Interrupted(InterruptReason),
    /// App-run calls: the voice model calls a tool. Answer with `send_tool_result`.
    /// `truncated`: `arguments` did not fit the hold buffer and is cut (not usable JSON):
    /// answer with an error.
    ToolCall {
        call_id: &'a str,
        name: &'a str,
        arguments: &'a str,
        truncated: bool,
    },
    /// An `error` event. The call goes on unless `Ended` follows.
    Error { code: &'a str, message: &'a str },
    /// The call is over. `code` is the WebSocket close code (0 if there was none), `detail`
    /// the close reason or refusal code.
    Ended {
        reason: EndReason,
        code: u16,
        detail: &'a str,
    },
}

const REFUSALS: [&str; 10] = [
    "bot_call_unavailable",
    "bot_not_visible",
    "bot_call_not_enabled",
    "call_not_found",
    "call_bot_mismatch",
    "voice_dial_invalid_bot_id",
    "voice_dial_invalid_call_id",
    "rate_limited",
    "permission_denied",
    "unauthenticated",
];

/// Small events that carry no borrowed data, queued between `next_event` calls.
#[derive(Clone, Copy, PartialEq)]
enum Pend {
    Ready,
    Turn(TurnState),
    Interrupted(InterruptReason),
    TranscriptDone,
}

/// What a processing step produced (owned; the borrowed event is built from it afterwards).
#[derive(Clone, Copy, PartialEq)]
enum Out {
    BotAudio(usize),
    /// Caption text in `text`.
    BotText,
    /// Caption text in the parser's hold buffer.
    BotTextHeld,
    UserTranscript(bool),
    /// `true`: the arguments were cut.
    ToolCall(bool),
    Error,
}

enum Step {
    /// Nothing more can be done without new input.
    NeedInput,
    /// The sink is full: wait for the speaker.
    Blocked,
    Out(Out),
    /// State changed (pending events, end of call): go around.
    Again,
}

/// Spans of queued audio kept for a truncation (see `CallSession::items`): the item being
/// played and one queued behind it (an answer is one item; the next answer's audio may
/// already be queued behind the last of the one playing).
const SPANS: usize = 2;

/// A server start of speech no later than this after the input position of a cut by the
/// station's own detector is about the speech that cut was for.
const MATCH_MS: u32 = 500;

/// Audio of one item's content part, queued for the speaker: its samples are played while the
/// sink's `played()` count goes from `start` to `end`.
#[derive(Clone, Copy)]
struct Span {
    item: FixedStr<48>,
    content: u8,
    start: u64,
    end: u64,
}

/// What a cut has to know about the bot's audio (see `CallSession::items`).
struct Items {
    /// The audio queued for the speaker, by item and content part: where each span begins
    /// and ends on the sink's `played()` count, oldest first.
    spans: [Option<Span>; SPANS],
    /// Truncations to send (`Ctl::Truncate`): item, content index, milliseconds heard; a ring.
    cuts: [(FixedStr<48>, u8, u32); SPANS],
    next_cut: usize,
}

/// Control messages decided in synchronous code, sent at the next opportunity.
#[derive(Clone, Copy, PartialEq)]
enum Ctl {
    Pong,
    Cancel,
    /// `conversation.item.truncate`: `Items::cuts[i]`.
    Truncate(u8),
    PlaybackCompleted,
    /// `input_audio_buffer.commit` and `response.create`: the station ends the user's turn
    /// (`TurnEvent::EndTurn`).
    Commit,
    Respond,
    Close(u16),
}

/// Where the session's time goes while the rest of an answer that was cut off is read: one
/// log line a second (times in microseconds).
#[derive(Default)]
struct Reading {
    /// Start of the second being counted.
    since: Option<Instant>,
    bytes: u32,
    /// In the stream's `read`: waiting for bytes, and whatever the stream does to deliver
    /// them (TLS).
    read_us: u32,
    /// Frames and events of what was read.
    step_us: u32,
    /// The microphone: `push_mic` as a whole, and how many blocks.
    mic_us: u32,
    mic_blocks: u32,
    /// Writes to the stream (microphone frames and control messages).
    send_us: u32,
    sends: u32,
}

/// Adds the time it lives to a counter (also when the future that holds it is dropped).
struct Timed<'a>(&'a mut u32, Instant);

impl Drop for Timed<'_> {
    fn drop(&mut self) {
        *self.0 = self.0.saturating_add(self.1.elapsed().as_micros() as u32);
    }
}

/// A realtime voice call.
///
/// Its receive side (WebSocket, JSON, base64 → playout) is a [`Downlink`] that either the
/// session runs over what it reads, or — after [`CallSession::offload_rx`] — the platform runs
/// where the data arrives; either way what the session acts on comes through a [`Queue`].
pub struct CallSession<'b, S: RxOffload, R, P> {
    stream: S,
    rng: R,
    sink: P,
    rx: RxBuf<'b>,
    tx: TxBuf<'b>,
    /// The receive side, while the session runs it (`None` once offloaded). Boxed, as is
    /// `inbox`: an embedder's call future moves the session around, and its frames hold it.
    down: Option<Box<Downlink<'b>>>,
    q: Arc<Queue>,
    inbox: Box<Inbox>,
    /// The text of the last event (transcript, tool arguments, error message), and whether a
    /// new one has begun.
    evtext: Box<[u8]>,
    evtext_len: usize,
    evtext_done: bool,
    /// `response.created` events seen (the downlink counts the same way: see `interrupt_now`).
    resp_seq: u32,
    /// Samples of the audio event being received so far (`AUDIO` records).
    cur_samples: usize,
    /// The downlink's byte count when last looked at.
    fed_seen: u32,
    turn: TurnManager,
    /// Local barge-in detector of full-duplex boards: a suspicion ducks the bot, a
    /// confirmation cuts it (`audiokit::barge`).
    barge: Option<BargeIn>,
    /// The caller's audio sent so far, in samples at the wire rate: the input's own time, in
    /// which the server's `speech_started` says where the speech began.
    input_samples: u64,
    /// Replies whose audio began so far (the reply being played is the latest).
    reply_gen: u32,
    /// The last cut the station's own detector made and the server has not reported speech
    /// for yet: the input position then (ms) and the reply it cut.
    local_cut: Option<(u32, u32)>,
    mic_rs: Option<Resampler>,
    b64enc: b64::Encoder,
    server_run: bool,
    silence_timeout: Duration,
    /// Samples (24 kHz) per audio frame.
    chunk_samples: usize,
    /// Bytes of the audio frame being built in `tx.spare()` after the header room (0: none).
    mic_len: usize,
    mic_samples: usize,
    /// Milliseconds of silence sent since the last frame with sound.
    silence_ms: u32,
    mic_rate: u32,
    wire_mic_rate: u32,
    speaker_rate: u32,
    muted: bool,
    /// The call's own detector hears the caller (for the turn record), and the loudest frame
    /// since that last changed.
    caller_on: bool,
    caller_loudest: u16,
    ready: bool,
    end_flushed: bool,
    pend: [Option<Pend>; 8],
    ctl: [Option<Ctl>; 6],
    pong: FixedStr<125>,
    text: [u8; TEXT_CAP],
    text_len: usize,
    text_emitted: usize,
    /// A response is in progress (between `response.created` and `response.done`).
    response_active: bool,
    /// The current (or last) response has spoken: audio or a caption of it arrived.
    response_spoke: bool,
    response_id: FixedStr<48>,
    /// The response of the audio that is playing (or played last).
    audio_response: FixedStr<48>,
    /// The audio queued for the speaker by item, and the truncations owed (see
    /// `truncate_spans`). Boxed: it is the largest part of the session.
    items: Box<Items>,
    /// A cut fell into audio whose item was not known yet (its delta still arriving): the
    /// samples of it that were heard, for the item that delta turns out to be.
    owed_truncate: Option<u64>,
    /// Audio of the current response is discarded (it was interrupted).
    drop_audio: bool,
    had_caption_delta: bool,
    /// `playback_completed` is owed for `audio_response` once it has played out.
    playback_owed: bool,
    /// Queued and played samples of the sink when they last changed, and since when they
    /// have not (see `service_turn`).
    held_mark: (usize, u64),
    held_since: Instant,
    conversation: FixedStr<64>,
    refusal: FixedStr<48>,
    close_sent: bool,
    ended: Option<(EndReason, u16)>,
    detail: FixedStr<64>,
    cancel_seq: u32,
    /// When a frame last came from the server (the dead-path watchdog), and the downlink's
    /// byte count then.
    last_rx: Instant,
    fed_alive: u32,
    ping_seen: bool,
    /// Since when the rest of an answer that was cut off is being read, and its bytes so far.
    cut: Option<(Instant, u32)>,
    reading: Reading,
}

fn now_ms() -> u64 {
    Instant::now().as_millis()
}

fn resampler(from: u32, to: u32) -> Result<Option<Resampler>, CallError> {
    if from == to {
        return Ok(None);
    }
    Resampler::new(from, to)
        .map(Some)
        .ok_or(CallError::UnsupportedRate)
}

impl<'b, S: Read + Write + RxOffload, R: Rng, P: PlayoutSink> CallSession<'b, S, R, P> {
    /// Connects to the realtime endpoint named by the secret, upgrades to WebSocket and sends
    /// `session.update`. The call is usable when `next_event` reports [`CallEvent::Ready`].
    pub async fn dial<C: Connector<Stream = S>>(
        connector: &mut C,
        secret: &VoiceSecret<'_>,
        cfg: &CallConfig<'_>,
        bufs: CallBuffers<'b>,
        rng: R,
        sink: P,
        clock: &impl Clock,
    ) -> Result<Self, CallError> {
        Self::dial_on(connector, None, secret, cfg, bufs, rng, sink, clock).await
    }

    /// As [`Self::dial`], over `early` if given: a stream already connected to the host and
    /// port the secret names (opened while the secret was being minted).
    // (one function for both: the session it returns is large, and every future it passes
    // through on its way out is room for it on the stack)
    #[allow(clippy::too_many_arguments)]
    pub async fn dial_on<C: Connector<Stream = S>>(
        connector: &mut C,
        early: Option<S>,
        secret: &VoiceSecret<'_>,
        cfg: &CallConfig<'_>,
        bufs: CallBuffers<'b>,
        rng: R,
        sink: P,
        clock: &impl Clock,
    ) -> Result<Self, CallError> {
        if secret.is_expired(clock) {
            return Err(CallError::SecretExpired);
        }
        let url = Url::parse(secret.websocket_url).ok_or(CallError::BadUrl)?;
        let deadline = Instant::now() + cfg.dial_timeout;
        let stream = match early {
            Some(stream) => stream,
            None => with_timeout(cfg.dial_timeout, connector.connect(&url.target(&[])))
                .await
                .map_err(|_| CallError::Timeout)?
                .map_err(|e| {
                    log::warn!("voice call: connect failed: {e:?}");
                    CallError::Connect
                })?,
        };
        let left = deadline.saturating_duration_since(Instant::now());
        with_timeout(left, Self::start(stream, secret, cfg, bufs, rng, sink))
            .await
            .map_err(|_| CallError::Timeout)?
    }

    /// As [`Self::dial`], over a stream that is already connected to the endpoint's host.
    pub async fn start(
        mut stream: S,
        secret: &VoiceSecret<'_>,
        cfg: &CallConfig<'_>,
        bufs: CallBuffers<'b>,
        mut rng: R,
        sink: P,
    ) -> Result<Self, CallError> {
        let CallBuffers { rx, tx, hold } = bufs;
        if rx.len() < 512 || tx.len() < 1024 || hold.len() < 64 {
            return Err(CallError::BufferTooSmall);
        }
        turnlog::begin();
        turnlog::note(What::Dial, 0, 0);
        let url = Url::parse(secret.websocket_url).ok_or(CallError::BadUrl)?;
        if !matches!(cfg.wire_mic_rate, 16_000 | 24_000) {
            return Err(CallError::UnsupportedRate);
        }
        let mic_rs = resampler(cfg.mic_rate, cfg.wire_mic_rate)?;
        let spk_rs = resampler(WIRE_RATE, cfg.speaker_rate)?;

        // Subprotocols carry the credentials (spec §4.7 step 2).
        let mut sub_buf = [0u8; 1400];
        let (first, second) = {
            let mut w = SliceWriter::new(&mut sub_buf);
            let _ = write!(w, "xai-client-secret.{}", secret.client_secret);
            let split = w.len();
            match secret.credential {
                EndUserCredential::None => {}
                EndUserCredential::PartnerToken(t) => {
                    let _ = write!(w, "xai-partner-token.{t}");
                }
                EndUserCredential::CursorGrant(g) => {
                    let _ = write!(w, "xai-cursor-grant.{g}");
                }
            }
            if w.overflowed() {
                return Err(CallError::BufferTooSmall);
            }
            let end = w.len();
            let (a, b) = sub_buf[..end].split_at(split);
            (
                core::str::from_utf8(a).unwrap_or(""),
                core::str::from_utf8(b).unwrap_or(""),
            )
        };
        let both = [first, second];
        let subprotocols: &[&str] = if second.is_empty() { &both[..1] } else { &both };
        let query = [("model", secret.model)];
        let upgrade = Upgrade {
            authority: url.authority,
            path: url.path,
            query: &query,
            subprotocols,
            headers: cfg.extra_headers,
        };
        let mut rx = RxBuf::new(rx);
        ws::handshake(&mut stream, &mut rng, &upgrade, tx, &mut rx)
            .await
            .map_err(CallError::Handshake)?;

        let tx_cap = tx.len();
        // Largest audio frame that leaves room for a control message behind it.
        let overhead = MAX_HEADER + APPEND_PREFIX.len() + APPEND_SUFFIX.len() + 4;
        let max_bytes = (tx_cap.saturating_sub(CTL_RESERVE + overhead)) / 4 * 3;
        let want = cfg.mic_chunk_ms.max(10) as usize * (cfg.wire_mic_rate as usize / 1000);
        let chunk_samples = want.min(max_bytes / 2).min(16_000) / 3 * 3;
        if chunk_samples < 120 {
            return Err(CallError::BufferTooSmall);
        }
        let turn_cfg = cfg
            .turn
            .unwrap_or_else(|| TurnConfig::new(cfg.duplex, cfg.mic_rate));
        let q = Arc::new(Queue::new(QUEUE_BYTES));
        let evtext = alloc::vec![0u8; hold.len()].into_boxed_slice();
        let down = Downlink::boxed(hold, spk_rs, q.clone());
        let mut session = Self {
            stream,
            rng,
            sink,
            rx,
            tx: TxBuf::new(tx),
            down: Some(down),
            q,
            inbox: Inbox::boxed(),
            evtext,
            evtext_len: 0,
            evtext_done: true,
            resp_seq: 0,
            cur_samples: 0,
            fed_seen: 0,
            turn: TurnManager::new(turn_cfg),
            barge: (cfg.duplex == Duplex::Full && cfg.local_barge_in)
                .then(|| BargeIn::new(cfg.mic_rate)),
            input_samples: 0,
            reply_gen: 0,
            local_cut: None,
            mic_rs,
            b64enc: b64::Encoder::new(),
            server_run: secret.server_run,
            silence_timeout: cfg.silence_timeout,
            chunk_samples,
            mic_len: 0,
            mic_samples: 0,
            silence_ms: SILENCE_TAIL_MS,
            mic_rate: cfg.mic_rate,
            wire_mic_rate: cfg.wire_mic_rate,
            speaker_rate: cfg.speaker_rate,
            muted: false,
            caller_on: false,
            caller_loudest: 0,
            ready: false,
            end_flushed: false,
            pend: [None; 8],
            ctl: [None; 6],
            pong: FixedStr::new(),
            text: [0; TEXT_CAP],
            text_len: 0,
            text_emitted: 0,
            response_active: false,
            response_spoke: false,
            response_id: FixedStr::new(),
            audio_response: FixedStr::new(),
            items: Box::new(Items {
                spans: [None; SPANS],
                cuts: [(FixedStr::new(), 0, 0); SPANS],
                next_cut: 0,
            }),
            owed_truncate: None,
            drop_audio: false,
            had_caption_delta: false,
            playback_owed: false,
            held_mark: (0, 0),
            held_since: Instant::now(),
            conversation: FixedStr::new(),
            refusal: FixedStr::new(),
            close_sent: false,
            ended: None,
            detail: FixedStr::new(),
            cancel_seq: 0,
            last_rx: Instant::now(),
            fed_alive: 0,
            ping_seen: false,
            cut: None,
            reading: Reading::default(),
        };
        session.send_session_update(cfg).await?;
        Ok(session)
    }

    async fn send_session_update(&mut self, cfg: &CallConfig<'_>) -> Result<(), CallError> {
        let server_run = self.server_run;
        self.send_json(|w| {
            w.push_str(r#"{"type":"session.update","session":{"#);
            if let Some(voice) = cfg.voice {
                w.push_str(r#""voice":""#);
                escape_into(voice, &mut |b| w.push(b));
                w.push_str(r#"","#);
            }
            if !server_run {
                w.push_str(r#""resumption":{"enabled":true},"#);
                if let Some(text) = cfg.instructions {
                    w.push_str(r#""instructions":""#);
                    escape_into(text, &mut |b| w.push(b));
                    w.push_str(r#"","#);
                }
                if let Some(tools) = cfg.tools_json {
                    let _ = write!(w, r#""tools":{tools},"#);
                }
            }
            w.push_str(r#""turn_detection":{"type":"server_vad"},"audio":{"input":{"format":{"type":"audio/pcm","rate":"#);
            let _ = write!(w, "{}", cfg.wire_mic_rate);
            w.push_str(r#"},"transcription":{"model":"grok-transcribe""#);
            if let Some(lang) = cfg.language_hint {
                w.push_str(r#","language_hint":""#);
                escape_into(lang, &mut |b| w.push(b));
                w.push_str("\"");
            }
            let _ = write!(w, r#"}}}},"output":{{"format":{{"type":"audio/pcm","rate":24000}},"speed":{}}}}}}}}}"#, cfg.speed.unwrap_or(1.0));
        })
        .await
    }

    // --- accessors --------------------------------------------------------------------------

    /// The playout sink (the speaker path pops from it).
    pub fn sink(&mut self) -> &mut P {
        &mut self.sink
    }

    pub fn turn_state(&self) -> TurnState {
        self.turn.state()
    }

    /// `false` while a half-duplex board must have its speaker direction active.
    pub fn mic_wanted(&self) -> bool {
        self.turn.mic_wanted() && !self.muted
    }

    /// The turn manager (tuning, learned echo coupling).
    pub fn turn(&mut self) -> &mut TurnManager {
        &mut self.turn
    }

    /// The server's `conversation.id` of this call.
    pub fn conversation_id(&self) -> &str {
        self.conversation.as_str()
    }

    pub fn is_ended(&self) -> bool {
        self.ended.is_some()
    }

    // --- what an app-run call's tools need to know (see `send_tool_result`) ----------------

    /// A response is in progress (`response.created` seen, its `response.done` not yet).
    pub fn response_active(&self) -> bool {
        self.response_active
    }

    /// How many responses the server has begun in this call: a later value than one taken
    /// before means that a response began since.
    pub fn responses_begun(&self) -> u32 {
        self.resp_seq
    }

    /// The current response (or, between responses, the last one) has said something: audio
    /// or a caption of it arrived. (The desktop's `spokeThisResponse`: a tool result that
    /// would be announced is not announced again.)
    pub fn spoke_this_response(&self) -> bool {
        self.response_spoke
    }

    /// Nothing holds the line: no response in progress, the caller is not speaking (as the
    /// server hears it), nothing of the bot waits in the playout. A `response.create` asked
    /// for now is heard as an answer of its own.
    pub fn line_free(&self) -> bool {
        self.ended.is_none()
            && !self.response_active
            && self.turn.state() != TurnState::UserSpeaking
            && self.sink.is_idle()
            && self.sink.queued() == 0
    }

    // --- small queues -----------------------------------------------------------------------

    fn push_pend(&mut self, p: Pend) {
        if let Some(slot) = self.pend.iter_mut().find(|s| s.is_none()) {
            *slot = Some(p);
            return;
        }
        // Full: drop the oldest turn change (the newest state wins anyway).
        if let Some(i) = self
            .pend
            .iter()
            .position(|s| matches!(s, Some(Pend::Turn(_))))
        {
            self.pend.copy_within(i + 1.., i);
            self.pend[7] = Some(p);
        }
    }

    fn pop_pend(&mut self) -> Option<Pend> {
        let first = self.pend[0].take()?;
        self.pend.copy_within(1.., 0);
        self.pend[7] = None;
        Some(first)
    }

    fn push_ctl(&mut self, c: Ctl) {
        if self.ctl.contains(&Some(c)) {
            return;
        }
        if let Some(slot) = self.ctl.iter_mut().find(|s| s.is_none()) {
            *slot = Some(c);
        }
    }

    fn end(&mut self, reason: EndReason, code: u16, detail: &[u8]) {
        if self.ended.is_none() {
            turnlog::note(What::Ended, reason as u16, code);
            self.ended = Some((reason, code));
            self.detail.clear();
            self.detail.push_bytes(detail);
            self.turn.stop();
        }
    }

    // --- turn manager -----------------------------------------------------------------------

    /// Reports the speaker path to the turn manager and acts on what it decides.
    fn service_turn(&mut self) {
        let now = now_ms();
        // Audio that waits in the playout for more of its kind (it starts with a reserve in
        // hand) and gets none, although nothing says that the answer is over: play it. Queued
        // audio counts as activity for the turn manager, so without this the bot's turn —
        // and with it a half-duplex board's closed microphone — would last for ever.
        let mark = (self.sink.queued(), self.sink.played());
        if mark.0 == 0 || mark != self.held_mark {
            self.held_mark = mark;
            self.held_since = Instant::now();
        } else if self.held_since.elapsed() >= HELD_TIMEOUT {
            log::info!(
                "voice call: {} samples waited for more that did not come: played",
                mark.0
            );
            self.sink.end_of_stream();
            self.held_since = Instant::now();
        }
        self.turn.playback(
            now,
            self.sink.queued(),
            self.sink.is_idle(),
            self.sink.level(),
        );
        self.drain_turn(true);
    }

    /// Acts on the turn manager's decisions. `cancel`: an interruption found here is news to
    /// the server (a local decision), so the response must be cancelled.
    fn drain_turn(&mut self, cancel: bool) {
        while let Some(event) = self.turn.poll() {
            match event {
                TurnEvent::State(state) => {
                    turnlog::note(What::State, state as u16, 0);
                    self.push_pend(Pend::Turn(state))
                }
                TurnEvent::Interrupt(reason) => self.interrupt_now(reason, cancel),
                TurnEvent::PlaybackDone => {
                    if core::mem::take(&mut self.playback_owed) && self.server_run {
                        self.push_ctl(Ctl::PlaybackCompleted);
                    }
                }
                // The server waits for the end of a turn that the caller has finished (see
                // `audiokit::turn`, "the end of the user's turn").
                TurnEvent::EndAssist(on) => {
                    if on {
                        log::info!("voice call: the caller is quiet and the server still hears speech: sending silence");
                        turnlog::note(What::AssistOn, self.caller_loudest, 0);
                    } else {
                        turnlog::note(What::AssistOff, 0, 0);
                    }
                }
                TurnEvent::EndTurn => {
                    log::warn!("voice call: the server did not end the caller's turn: ending it here");
                    turnlog::note(What::EndTurn, 0, 0);
                    self.push_ctl(Ctl::Commit);
                    self.push_ctl(Ctl::Respond);
                }
                TurnEvent::NoReply => {
                    log::warn!("voice call: no reply to the caller's turn: listening again");
                    turnlog::note(What::NoReply, 0, 0);
                }
                TurnEvent::Unconfirmed => {
                    log::info!("voice call: the server never heard the speech the station cut the bot for: listening again");
                    turnlog::note(What::Unconfirmed, 0, 0);
                }
            }
        }
    }

    fn samples_ms(&self, samples: u64) -> u32 {
        (samples * 1000 / u64::from(self.speaker_rate.max(1))).min(u64::from(u32::MAX)) as u32
    }

    /// The caller's audio sent so far, ms (the input's own time).
    fn input_ms(&self) -> u32 {
        (self.input_samples * 1000 / u64::from(self.wire_mic_rate.max(1))) as u32
    }

    /// Notes a completed audio delta of `samples` at the sink's count `start`.
    /// Queues a `conversation.item.truncate`.
    fn push_truncate(&mut self, item: FixedStr<48>, content: u8, ms: u32) {
        let at = self.items.next_cut;
        self.items.cuts[at] = (item, content, ms);
        self.items.next_cut = (at + 1) % SPANS;
        self.push_ctl(Ctl::Truncate(at as u8));
    }

    fn add_span(&mut self, item: FixedStr<48>, content: u8, start: u64, samples: u64) {
        let end = start + samples;
        if let Some(s) = self.items.spans.iter_mut().rev().flatten().next() {
            if s.item == item && s.content == content && start <= s.end {
                s.end = s.end.max(end);
                return;
            }
        }
        // (oldest first, without the spans played out; the oldest goes if all are queued)
        let played = self.sink.played();
        let mut kept = 0;
        for k in 0..SPANS {
            if let Some(s) = self.items.spans[k].take().filter(|s| s.end > played) {
                self.items.spans[kept] = Some(s);
                kept += 1;
            }
        }
        if kept == SPANS {
            self.items.spans.rotate_left(1);
            kept -= 1;
        }
        self.items.spans[kept] = Some(Span {
            item,
            content,
            start,
            end,
        });
    }

    /// The truncations for a cut at the sink's count `heard`: the span being played (or the
    /// latest) is cut where it was heard, spans queued behind it (not heard at all) at 0. What `played()`
    /// counts has left the playout; on a board whose driver queues more (the Waveshare's
    /// speaker queue and DMA, about 200 ms) that tail still sounds after the cut and counts
    /// as heard. (What the station's own speaker channel held is dropped by the cut: up to
    /// 43 ms counted as heard that were not.) Audio whose delta was still arriving has no
    /// item yet: see `owed_truncate`. Returns the items truncated.
    fn truncate_spans(&mut self, heard: u64) -> u16 {
        let (mut n, mut first) = (0, 0);
        let spans = core::mem::take(&mut self.items.spans);
        let last = spans.iter().flatten().count();
        for (k, s) in spans.into_iter().flatten().enumerate() {
            // (an item heard to its end is left alone, unless it is the latest: more of it
            // may still have been coming)
            if s.end <= heard && k + 1 < last {
                continue;
            }
            let ms = self.samples_ms(heard.saturating_sub(s.start));
            if n == 0 {
                first = ms;
            }
            self.push_truncate(s.item, s.content, ms);
            n += 1;
        }
        if n > 0 {
            turnlog::note(What::Truncate, first.min(u32::from(u16::MAX)) as u16, n);
        }
        n
    }

    /// Cuts the bot off: flush playback, tell the server how much was heard, discard the
    /// rest of the response. `cancel`: the server does not know yet (local decision: a tap,
    /// or the station's own detector).
    fn interrupt_now(&mut self, reason: InterruptReason, cancel: bool) {
        if !self.response_active && self.sink.is_idle() && self.sink.queued() == 0 {
            // Nothing is playing or coming.
            return;
        }
        let who = match (reason, cancel) {
            (InterruptReason::Tap, _) => 0,
            (_, false) => 1,
            (_, true) => 2,
        };
        turnlog::note(What::Interrupted, who, 0);
        // (snapshot before the flush: what has left the playout was heard)
        let heard = self.sink.played();
        let arriving = self.sink.played() + self.sink.queued() as u64;
        let arriving = arriving.saturating_sub(self.cur_samples as u64);
        self.cut_and_flush();
        self.sink.duck(false);
        if let Some(b) = self.barge.as_mut() {
            b.clear();
        }
        if self.response_active {
            self.drop_audio = true;
            self.cut = Some((Instant::now(), 0));
            if cancel {
                self.push_ctl(Ctl::Cancel);
            }
        }
        let n = self.truncate_spans(heard);
        self.owed_truncate =
            (n == 0 && self.cur_samples > 0 && heard >= arriving).then(|| heard - arriving);
        self.playback_owed = false;
        self.push_pend(Pend::Interrupted(reason));
    }

    // --- sending ----------------------------------------------------------------------------

    /// Completes the WebSocket frame whose payload sits at `spare[MAX_HEADER..][..len]` and
    /// stages it.
    fn commit_frame(&mut self, opcode: u8, len: usize) {
        let mut mask = [0u8; 4];
        self.rng.fill(&mut mask);
        let mut header = [0u8; MAX_HEADER];
        let n = ws::encode_header(opcode, true, len, mask, &mut header);
        let spare = self.tx.spare();
        ws::apply_mask(&mut spare[MAX_HEADER..MAX_HEADER + len], mask, 0);
        spare.copy_within(MAX_HEADER..MAX_HEADER + len, n);
        spare[..n].copy_from_slice(&header[..n]);
        self.tx.commit(n + len);
    }

    /// Closes the audio frame under construction, if any, and stages it.
    fn close_mic_frame(&mut self) {
        if self.mic_len == 0 {
            return;
        }
        let mut len = self.mic_len;
        let spare = self.tx.spare();
        len += self.b64enc.finish(&mut spare[MAX_HEADER + len..]);
        spare[MAX_HEADER + len..MAX_HEADER + len + APPEND_SUFFIX.len()]
            .copy_from_slice(APPEND_SUFFIX);
        len += APPEND_SUFFIX.len();
        self.mic_len = 0;
        self.mic_samples = 0;
        self.tx.set_pinned(false);
        self.commit_frame(OP_TEXT, len);
    }

    /// Room an audio frame needs in the transmit buffer.
    fn mic_frame_room(&self) -> usize {
        MAX_HEADER
            + APPEND_PREFIX.len()
            + b64::encoded_len(self.chunk_samples * 2)
            + APPEND_SUFFIX.len()
            + 4
    }

    /// Appends samples at the wire rate to the audio frame under construction. The caller made sure
    /// there is room for a whole frame.
    fn mic_append(&mut self, samples: &[i16]) {
        let mut bytes = [0u8; 96];
        for block in samples.chunks(48) {
            if self.mic_len == 0 {
                self.tx.set_pinned(true);
                let spare = self.tx.spare();
                spare[MAX_HEADER..MAX_HEADER + APPEND_PREFIX.len()].copy_from_slice(APPEND_PREFIX);
                self.mic_len = APPEND_PREFIX.len();
            }
            let n = samples_to_le(block, &mut bytes);
            let at = MAX_HEADER + self.mic_len;
            let (_, written) = self.b64enc.encode(&bytes[..n], &mut self.tx.spare()[at..]);
            self.mic_len += written;
            self.mic_samples += block.len();
            self.input_samples += block.len() as u64;
            if self.mic_samples >= self.chunk_samples {
                self.close_mic_frame();
            }
        }
    }

    async fn drain(&mut self) -> Result<(), CallError> {
        // A path that takes nothing any more (the link is gone, or the other side has stopped
        // reading) must not hold the call for as long as the socket is patient: whoever
        // drives the session sits in this write, and neither events nor a hang-up nor the
        // dead-path watchdog of `next_event` get their turn.
        let sent = {
            self.reading.sends += 1;
            let _timed = Timed(&mut self.reading.send_us, Instant::now());
            with_timeout(SEND_TIMEOUT, self.tx.drain(&mut self.stream)).await
        };
        match sent {
            Ok(Ok(())) => Ok(()),
            Ok(Err(kind)) => {
                self.end(EndReason::Dropped, 0, b"write failed");
                Err(CallError::Io(kind))
            }
            Err(_) => {
                log::warn!(
                    "voice call: nothing could be sent for {} s",
                    SEND_TIMEOUT.as_secs()
                );
                self.end(EndReason::Dropped, 0, b"write timed out");
                Err(CallError::Io(ErrorKind::TimedOut))
            }
        }
    }

    /// Makes `need` bytes available in the transmit buffer: closes the open audio frame and
    /// writes out what is staged if necessary.
    async fn make_room(&mut self, need: usize) -> Result<(), CallError> {
        if self.tx.free() < need || self.mic_len > 0 {
            self.close_mic_frame();
            self.tx.rewind();
            if self.tx.free() < need {
                self.drain().await?;
            }
        }
        if self.tx.free() < need {
            return Err(CallError::BufferTooSmall);
        }
        Ok(())
    }

    /// Builds a JSON text message in place and sends it.
    async fn send_json(
        &mut self,
        build: impl FnOnce(&mut SliceWriter<'_>),
    ) -> Result<(), CallError> {
        self.close_mic_frame();
        if !self.tx.is_empty() {
            self.drain().await?;
        }
        self.tx.rewind();
        let spare = self.tx.spare();
        let mut w = SliceWriter::new(&mut spare[MAX_HEADER..]);
        build(&mut w);
        if w.overflowed() {
            return Err(CallError::BufferTooSmall);
        }
        let len = w.len();
        self.commit_frame(OP_TEXT, len);
        self.drain().await
    }

    /// Sends the queued control messages. Cancel-safe: a message leaves the queue only when it
    /// is staged, and staged bytes are written with the cursor discipline of [`TxBuf`].
    async fn service_ctl(&mut self) -> Result<(), CallError> {
        while self.ctl[0].is_some() {
            self.make_room(CTL_RESERVE).await?;
            self.stage_ctl();
        }
        if !self.tx.is_empty() {
            self.drain().await?;
        }
        Ok(())
    }

    /// Stages the queued control messages as far as the send buffer has room for them now,
    /// without waiting (what [`Self::make_room`] does before it would wait).
    fn stage_ctl(&mut self) {
        while let Some(ctl) = self.ctl[0] {
            if self.tx.free() < CTL_RESERVE || self.mic_len > 0 {
                self.close_mic_frame();
                self.tx.rewind();
                if self.tx.free() < CTL_RESERVE {
                    return;
                }
            }
            let spare = self.tx.spare();
            let (opcode, len) = match ctl {
                Ctl::Pong => {
                    let p = self.pong.as_bytes();
                    spare[MAX_HEADER..MAX_HEADER + p.len()].copy_from_slice(p);
                    (OP_PONG, p.len())
                }
                Ctl::Close(code) => {
                    spare[MAX_HEADER..MAX_HEADER + 2].copy_from_slice(&code.to_be_bytes());
                    self.close_sent = true;
                    (OP_CLOSE, 2)
                }
                Ctl::Cancel => {
                    self.cancel_seq += 1;
                    let mut w = SliceWriter::new(&mut spare[MAX_HEADER..]);
                    let _ = write!(
                        w,
                        r#"{{"type":"response.cancel","event_id":"response_cancel.{}"}}"#,
                        self.cancel_seq
                    );
                    (OP_TEXT, w.len())
                }
                Ctl::Truncate(i) => {
                    let (item, content, ms) = self.items.cuts[usize::from(i)];
                    let mut w = SliceWriter::new(&mut spare[MAX_HEADER..]);
                    let _ = write!(
                        w,
                        r#"{{"type":"conversation.item.truncate","item_id":"{}","content_index":{content},"audio_end_ms":{ms}}}"#,
                        item.as_str()
                    );
                    (OP_TEXT, w.len())
                }
                Ctl::PlaybackCompleted => {
                    let mut w = SliceWriter::new(&mut spare[MAX_HEADER..]);
                    let _ = write!(
                        w,
                        r#"{{"type":"response.audio.delta.playback_completed","response_id":"{}"}}"#,
                        self.audio_response.as_str()
                    );
                    (OP_TEXT, w.len())
                }
                Ctl::Commit => {
                    let m = br#"{"type":"input_audio_buffer.commit"}"#;
                    spare[MAX_HEADER..MAX_HEADER + m.len()].copy_from_slice(m);
                    (OP_TEXT, m.len())
                }
                Ctl::Respond => {
                    let m = br#"{"type":"response.create"}"#;
                    spare[MAX_HEADER..MAX_HEADER + m.len()].copy_from_slice(m);
                    (OP_TEXT, m.len())
                }
            };
            self.commit_frame(opcode, len);
            self.ctl.copy_within(1.., 0);
            self.ctl[5] = None;
        }
    }

    /// What the call's own voice detector makes of the microphone frame about to be pushed:
    /// `speech` its smoothed decision, `active` its decision for this frame alone (a
    /// detector that follows the room's noise floor: `VadConfig::barge_in()`), `level` the
    /// frame's RMS. Call it for every frame before `push_mic` / `push_mic_wire`, also while
    /// muted (with `false`). It lets the turn manager end a turn the server's voice detection
    /// does not end (`audiokit::turn`, "the end of the user's turn"), and goes into the turn
    /// record ([`turnlog`]).
    pub fn caller_heard(&mut self, speech: bool, active: bool, level: u16) {
        if self.ended.is_some() {
            return;
        }
        if speech != self.caller_on {
            let what = if speech { What::CallerOn } else { What::CallerOff };
            turnlog::note(what, level, self.caller_loudest);
            self.caller_on = speech;
            self.caller_loudest = 0;
        }
        // (the room: frames the detector does not take for the caller, also not the first
        // frames of a word before its smoothed decision follows)
        if speech || !active {
            self.caller_loudest = self.caller_loudest.max(level);
        }
        if self.ready {
            self.turn.caller(now_ms(), speech || active);
            self.drain_turn(true);
        }
    }

    /// Feeds microphone audio (mono, at `mic_rate`). Frames of 10–40 ms are ideal; any length
    /// works. The turn manager decides what is sent: nothing while a half-duplex bot speaks,
    /// silence while a full-duplex-without-AEC bot speaks (unless the user barges in).
    pub async fn push_mic(&mut self, pcm: &[i16]) -> Result<(), CallError> {
        if self.ended.is_some() {
            return Err(CallError::Ended);
        }
        let began = Instant::now();
        let done = self.push_mic_blocks(pcm).await;
        self.reading.mic_blocks += 1;
        self.reading.mic_us = self
            .reading
            .mic_us
            .saturating_add(began.elapsed().as_micros() as u32);
        done
    }

    async fn push_mic_blocks(&mut self, pcm: &[i16]) -> Result<(), CallError> {
        // (what a tap queued goes out before the audio that follows it)
        if self.ctl[0].is_some() {
            self.service_ctl().await?;
        }
        let block_len = (self.mic_rate / 100).clamp(80, 240) as usize;
        let mut block = [0i16; 240];
        let mut wire = [0i16; 384];
        for piece in pcm.chunks(block_len) {
            if self.muted {
                // A muted microphone is no microphone: nothing is sent and nothing it picks
                // up counts as the user talking over the bot.
                break;
            }
            let block = &mut block[..piece.len()];
            block.copy_from_slice(piece);
            // The user may talk over the bot: a suspicion ducks it, a confirmation cuts it (the
            // turn manager makes it a barge-in), else it plays on at full volume.
            let armed = self.turn.state() == TurnState::BotSpeaking;
            match self.barge.as_mut().and_then(|b| b.process(block, armed)) {
                Some(BargeEvent::Suspect) => {
                    self.sink.duck(true);
                    turnlog::note(What::Suspect, audiokit::level::rms(block), 0);
                }
                Some(BargeEvent::Dropped { ms }) => {
                    self.sink.duck(false);
                    turnlog::note(What::SuspectDropped, ms as u16, 0);
                }
                Some(BargeEvent::Confirmed { ms }) => {
                    turnlog::note(What::LocalConfirmed, ms as u16, 0);
                    self.local_cut = Some((self.input_ms(), self.reply_gen));
                    self.turn.barge_in(now_ms());
                }
                None => {}
            }
            let action = if self.ready {
                self.turn.mic(now_ms(), block)
            } else {
                MicAction::Drop
            };
            self.drain_turn(true);
            let ms = (piece.len() as u32 * 1000) / self.mic_rate.max(1);
            match action {
                MicAction::Drop => continue,
                MicAction::Silence => {
                    // (the end-of-turn assist sends its silence for as long as it lasts: the
                    // server's detector needs as much of it as its rule asks for)
                    if self.silence_ms >= SILENCE_TAIL_MS && !self.turn.end_assist() {
                        continue;
                    }
                    self.silence_ms = self.silence_ms.saturating_add(ms);
                }
                MicAction::Send => self.silence_ms = 0,
            }
            let samples = match &mut self.mic_rs {
                None => &block[..],
                Some(rs) => {
                    let (_, produced) = rs.process(block, &mut wire);
                    &wire[..produced]
                }
            };
            // Hand over in frame-sized pieces, making room first.
            let mut rest = samples;
            while !rest.is_empty() {
                if self.mic_len == 0 {
                    self.tx.rewind();
                    if self.tx.free() < self.mic_frame_room() {
                        self.drain().await?;
                    }
                }
                let take = rest.len().min(self.chunk_samples - self.mic_samples);
                self.mic_append(&rest[..take]);
                rest = &rest[take..];
            }
        }
        self.service_ctl().await
    }

    /// Feeds microphone audio that is ready for the wire: the characters a [`MicEncoder`]
    /// made of a block, and how many samples at the wire rate they are. Half-duplex calls
    /// only (the other classes decide by the samples what is sent): what `push_mic` would
    /// do with the block the characters were made of.
    pub async fn push_mic_wire(&mut self, chars: &[u8], samples: usize) -> Result<(), CallError> {
        if self.ended.is_some() {
            return Err(CallError::Ended);
        }
        let began = Instant::now();
        let t = tracehook::now();
        let done = self.push_wire_block(chars, samples).await;
        tracehook::ev(
            tracehook::kind::MIC_WRITE,
            0,
            chars.len() as u32,
            samples as u32,
            tracehook::since(t),
        );
        self.reading.mic_blocks += 1;
        self.reading.mic_us = self
            .reading
            .mic_us
            .saturating_add(began.elapsed().as_micros() as u32);
        done
    }

    async fn push_wire_block(&mut self, chars: &[u8], samples: usize) -> Result<(), CallError> {
        // (what a tap queued goes out before the audio that follows it)
        if self.ctl[0].is_some() {
            self.service_ctl().await?;
        }
        if !self.muted && !chars.is_empty() {
            let action = if self.ready {
                self.turn.mic(now_ms(), &mut [])
            } else {
                MicAction::Drop
            };
            self.drain_turn(true);
            if action != MicAction::Drop {
                if action == MicAction::Send {
                    self.silence_ms = 0;
                }
                if self.mic_len == 0 {
                    self.tx.rewind();
                    if self.tx.free() < self.mic_frame_room().max(chars.len() + CTL_RESERVE) {
                        self.drain().await?;
                    }
                    self.tx.set_pinned(true);
                    let spare = self.tx.spare();
                    spare[MAX_HEADER..MAX_HEADER + APPEND_PREFIX.len()]
                        .copy_from_slice(APPEND_PREFIX);
                    self.mic_len = APPEND_PREFIX.len();
                }
                let at = MAX_HEADER + self.mic_len;
                let spare = self.tx.spare();
                // (a block that would not fit the frame's room is not sent: blocks are
                // 20 ms, a frame holds 40)
                if at + chars.len() + APPEND_SUFFIX.len() + 4 <= spare.len() {
                    if action == MicAction::Silence {
                        // The end-of-turn assist: the same samples as silence. The block is
                        // whole base64 groups, and "AAAA" is three zero bytes.
                        spare[at..at + chars.len()].fill(b'A');
                    } else {
                        spare[at..at + chars.len()].copy_from_slice(chars);
                    }
                    self.mic_len += chars.len();
                    self.mic_samples += samples;
                    self.input_samples += samples as u64;
                }
                if self.mic_samples >= self.chunk_samples {
                    self.close_mic_frame();
                }
            }
        }
        self.service_ctl().await
    }

    /// Mutes or unmutes the microphone. On muting, half a second of silence is appended once
    /// so that the server VAD closes the turn (what the desktop does).
    pub async fn mute(&mut self, on: bool) -> Result<(), CallError> {
        tracehook::ev(tracehook::kind::MUTE, 0, u32::from(on), 0, 0);
        if on && !self.muted && self.ready && self.ended.is_none() {
            let zeros = [0i16; 240];
            let mut left = self.wire_mic_rate as usize / 2;
            while left > 0 {
                if self.mic_len == 0 {
                    self.tx.rewind();
                    if self.tx.free() < self.mic_frame_room() {
                        self.drain().await?;
                    }
                }
                let take = left
                    .min(zeros.len())
                    .min(self.chunk_samples - self.mic_samples);
                self.mic_append(&zeros[..take]);
                left -= take;
            }
            self.close_mic_frame();
            self.drain().await?;
        }
        self.muted = on;
        Ok(())
    }

    /// The rest of an answer that was cut off is still coming in and being thrown away.
    ///
    /// The service makes an answer as a whole and sends it as fast as the connection takes
    /// it; what has not been played when the user interrupts still has to be read, and
    /// whatever the service says next — that it hears the caller, its next answer — waits
    /// behind it in the stream. (The rest is read as fast as the link and the reader go: on a
    /// Core2 near its access point about 1 MB/s, some sixteen times the 64 kB/s of the
    /// answer's base64 audio; much slower on a weak
    /// link.) Until this is over the call is not really listening, although the caller's
    /// audio is sent and will be answered.
    pub fn catching_up(&self) -> bool {
        self.drop_audio
    }

    /// The rest of a cut-off answer has been read: says how much it was and how long it took
    /// (the time in which the call heard nothing new).
    fn caught_up(&mut self) {
        if let Some((since, bytes)) = self.cut.take() {
            self.report_reading();
            let ms = since.elapsed().as_millis().max(1);
            log::info!(
                "voice call: the rest of the answer that was cut off: {} kB read in {ms} ms ({} kB/s)",
                bytes / 1000,
                bytes as u64 / ms
            );
        }
    }

    /// One line for the second that has passed of reading the rest of a cut-off answer:
    /// what was read, and where the session's time went, in milliseconds: in the stream's
    /// `read` (waiting for bytes, and TLS), in frames and events, in the microphone's path
    /// (`push_mic`, and how many blocks), in the stream's `write` (how many; part of the
    /// microphone's time, and control messages), and outside the session ("caller").
    fn report_reading(&mut self) {
        let r = core::mem::take(&mut self.reading);
        let Some(since) = r.since else {
            return;
        };
        let us = since.elapsed().as_micros().max(1) as u32;
        let ms = |us: u32| us / 1000;
        // (a short line: on a device the log is a serial line, and a second of it is 11 kB)
        log::info!(
            "voice call: the rest: {} kB in {} ms; of them in the stream's read {}, events {}, microphone {} ({} blocks), write {} ({}), caller {}",
            r.bytes / 1000,
            ms(us),
            ms(r.read_us),
            ms(r.step_us),
            ms(r.mic_us),
            r.mic_blocks,
            ms(r.send_us),
            r.sends,
            ms(us.saturating_sub(r.read_us + r.step_us + r.mic_us)),
        );
    }

    /// "Tap to interrupt": stops the bot now. Playback is flushed, the response cancelled and
    /// the server told how much of it was heard. An [`CallEvent::Interrupted`] follows.
    pub async fn interrupt(&mut self) -> Result<(), CallError> {
        self.interrupt_local()?;
        self.service_ctl().await
    }

    /// [`Self::interrupt`] without waiting for the network: the answer is cut and the playout
    /// flushed at once, [`CallEvent::Interrupted`] is the next event, and the cancel and the
    /// truncation are staged if the send buffer has room — else they go out with the next
    /// [`Self::next_event`] or before the next microphone audio. A tap must not wait behind
    /// a write that the network holds up (audit S6).
    pub fn interrupt_local(&mut self) -> Result<(), CallError> {
        if self.ended.is_some() {
            return Err(CallError::Ended);
        }
        let was = self
            .pend
            .iter()
            .flatten()
            .filter(|p| matches!(p, Pend::Interrupted(_)))
            .count();
        self.turn.tap(now_ms());
        self.service_turn();
        let now = self
            .pend
            .iter()
            .flatten()
            .filter(|p| matches!(p, Pend::Interrupted(_)))
            .count();
        if now == was && (self.response_active || !self.sink.is_idle()) {
            // The turn manager had nothing to interrupt (the bot was still thinking, or its
            // audio had not started): cancel all the same.
            self.interrupt_now(InterruptReason::Tap, true);
        }
        self.stage_ctl();
        Ok(())
    }

    /// App-run calls: answers a [`CallEvent::ToolCall`] (`output` is the JSON text of the
    /// result) — the model then speaks.
    pub async fn send_tool_result(&mut self, call_id: &str, output: &str) -> Result<(), CallError> {
        self.send_json(|w| {
            w.push_str(r#"{"type":"conversation.item.create","item":{"type":"function_call_output","call_id":""#);
            escape_into(call_id, &mut |b| w.push(b));
            w.push_str(r#"","output":""#);
            escape_into(output, &mut |b| w.push(b));
            w.push_str(r#""}}"#);
        })
        .await
    }

    /// Asks the model to speak (`response.create`), optionally with instructions (the greeting
    /// of an app-run call).
    pub async fn request_response(&mut self, instructions: Option<&str>) -> Result<(), CallError> {
        self.send_json(|w| {
            w.push_str(r#"{"type":"response.create""#);
            if let Some(text) = instructions {
                w.push_str(r#","response":{"instructions":""#);
                escape_into(text, &mut |b| w.push(b));
                w.push_str(r#""}"#);
            }
            w.push_str("}");
        })
        .await
    }

    /// App-run calls: news for the model while the call goes on, as the desktop delivers
    /// landed work (`async_update.add`, topic `work_landed`): the service decides when to speak
    /// it and begins that response itself (`response.metadata.trigger` = `async_update`) — no
    /// `response.create` goes with it. `event_id` must be unique in the call; `timestamp_ms`:
    /// Unix time of the news.
    pub async fn send_async_update(
        &mut self,
        event_id: &str,
        topic: &str,
        text: &str,
        timestamp_ms: u64,
    ) -> Result<(), CallError> {
        self.send_json(|w| {
            w.push_str(r#"{"type":"async_update.add","event_id":""#);
            escape_into(event_id, &mut |b| w.push(b));
            w.push_str(r#"","async_update":{"topic":""#);
            escape_into(topic, &mut |b| w.push(b));
            w.push_str(r#"","payload":[{"message":{"type":"text","content":""#);
            escape_into(text, &mut |b| w.push(b));
            let _ = write!(w, r#""}},"timestampMs":{timestamp_ms}}}]}}}}"#);
        })
        .await
    }

    /// Hangs up: close code 1000, done within [`HANG_UP_LINGER`] in every state of the call. The
    /// session reports `Ended { reason: HungUp }` afterwards; drop it to close the connection.
    pub async fn hang_up(&mut self) {
        if self.ended.is_some() {
            return;
        }
        self.cut_and_flush();
        self.mic_len = 0;
        self.mic_samples = 0;
        self.tx.set_pinned(false);
        self.push_ctl(Ctl::Close(1000));
        // The close frame goes out, and the call has ended within a moment, whatever it was
        // doing. The server's answer to the close is waited for only that moment: the real
        // service does not answer within seconds, and while an answer streams (or the rest of
        // one that a tap cut off: on a board, megabytes at network speed) whatever answer
        // there is comes only behind all of it. The moment lets the frame leave before the
        // caller drops the session — and with it the connection (a reset, which takes with it
        // what has not been sent), its reader and the playout. A path that takes nothing any
        // more gets the same moment for the frame, not more.
        let began = Instant::now();
        let sent = with_timeout(HANG_UP_LINGER, self.service_ctl()).await;
        if matches!(sent, Ok(Ok(()))) {
            let rest = HANG_UP_LINGER.checked_sub(began.elapsed()).unwrap_or_default();
            let _ = with_timeout(rest, async {
                while self.ended.is_none() {
                    match self.rx_step() {
                        Step::NeedInput | Step::Blocked => {
                            match self.wait_input(Duration::from_millis(20)).await {
                                Input::Closed | Input::Failed(_) => break,
                                Input::Bytes(_) | Input::Timeout => {}
                            }
                        }
                        // Nobody takes events any more: what was found is dropped. (Left in
                        // place, a full caption buffer or a full event queue came back from
                        // every step without a wait in between — a loop that no time-out
                        // ends: seen on the device as a watchdog reset 8 s after hanging up
                        // a call with a backlog.)
                        Step::Out(_) | Step::Again => {
                            self.text_len = 0;
                            self.text_emitted = 0;
                            self.pend = [None; 8];
                        }
                    }
                }
            })
            .await;
        }
        turnlog::note(What::Ended, EndReason::HungUp as u16, 1000);
        self.ended = Some((EndReason::HungUp, 1000));
        self.detail.clear();
        self.turn.stop();
    }

    // --- receiving --------------------------------------------------------------------------

    /// Hands the receive side to the stream (see [`RxOffload`]): from now on the stream's
    /// platform runs it where the data arrives, bot audio going into `sink` — a second handle
    /// on the session's playout that is usable from there (on the station: the other core,
    /// [`CsPlayout`]). Returns `false` if the stream cannot, or if bytes it already read are
    /// still waiting for room (call again later). Calling it is optional; without it the
    /// session runs the receive side over what it reads, as before.
    // (not inlined: the receive side moves through this function's frame by value, and the
    // embedder's call future — alive for the whole call — would keep that room otherwise)
    #[inline(never)]
    pub fn offload_rx<Q: PlayoutSink + Send>(&mut self, mut sink: Q) -> bool {
        let Some(down) = self.down.as_mut() else {
            return false;
        };
        // what was read already (the upgrade's answer may have brought events) goes first
        while !self.rx.is_empty() {
            let n = down.feed(self.rx.data_mut(), &mut sink);
            if n == 0 {
                return false;
            }
            self.rx.consume(n);
        }
        let job = OffloadJob {
            down: *self.down.take().expect("checked above"),
            sink,
        };
        // SAFETY: the job refers to the hold buffer (`'b`, which outlives the session), the
        // queue (shared ownership) and the playout through `sink`, which the caller hands over
        // as usable from the platform's reader; `Drop for CallSession` takes the job back
        // before any of it can go away. A session is never leaked.
        #[allow(unsafe_code)]
        match unsafe { self.stream.offload(job) } {
            Ok(()) => true,
            Err(job) => {
                self.down = Some(Box::new(job.down));
                false
            }
        }
    }

    /// The receive side runs elsewhere.
    pub fn is_offloaded(&self) -> bool {
        self.down.is_none()
    }

    /// Drops what the playout holds, and the rest of the current response's audio: the cut
    /// and the flush in one critical section, so that the receive side (perhaps on another
    /// core) either queued its audio before, and it is flushed with the rest, or sees the cut
    /// and queues no more of this response.
    fn cut_and_flush(&mut self) {
        let (q, sink) = (&self.q, &mut self.sink);
        let seq = if self.response_active {
            self.resp_seq
        } else {
            0
        };
        critical_section::with(|_| {
            if seq != 0 {
                q.cut.store(seq, core::sync::atomic::Ordering::Release);
            }
            sink.flush();
        });
    }

    /// One step over the receive side's records (and, while the session runs the receive side
    /// itself, over what was read). Synchronous: everything it touches is in memory.
    fn rx_step(&mut self) -> Step {
        // Drop the caption text handed out by the previous event.
        if self.text_emitted > 0 {
            self.text.copy_within(self.text_emitted..self.text_len, 0);
            self.text_len -= self.text_emitted;
            self.text_emitted = 0;
        }
        loop {
            if self.ended.is_some() {
                return Step::Again;
            }
            if self.text_len > TEXT_CAP - crate::realtime::TEXT_PIECE_MAX - 4 {
                return Step::Out(Out::BotText);
            }
            let Some((t, len, next)) = self.q.peek(&mut self.inbox.rec) else {
                // Nothing queued. While the session runs the receive side: work through what
                // was read.
                if let Some(down) = self.down.as_mut() {
                    if !self.rx.is_empty() {
                        let n = down.feed(self.rx.data_mut(), &mut self.sink);
                        self.rx.consume(n);
                        if n > 0 || !self.q.is_empty() {
                            continue;
                        }
                        // The jitter buffer is full: let the speaker play.
                        return Step::Blocked;
                    }
                }
                if let Some(failed) = self.q.ended() {
                    if failed {
                        log::warn!("voice call: the connection failed");
                        self.end(EndReason::Dropped, 0, b"read failed");
                    } else {
                        self.end(EndReason::Dropped, 0, b"connection closed");
                    }
                    return Step::Again;
                }
                return Step::NeedInput;
            };
            self.q.commit(next);
            let rec = &self.inbox.rec[..len];
            match t {
                tag::AUDIO => {
                    // Audio that started to arrive: the bot speaks.
                    self.cur_samples =
                        u32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as usize;
                    if !self.drop_audio {
                        self.bot_audio_started();
                    }
                }
                tag::CAPTION => {
                    // (nor are the captions of a cut-off answer shown)
                    if !self.drop_audio {
                        let take = rec.len().min(TEXT_CAP - self.text_len);
                        self.text[self.text_len..self.text_len + take]
                            .copy_from_slice(&rec[..take]);
                        self.text_len += take;
                    }
                }
                tag::TEXT => {
                    if core::mem::take(&mut self.evtext_done) {
                        self.evtext_len = 0;
                    }
                    let take = len.min(self.evtext.len() - self.evtext_len);
                    self.evtext[self.evtext_len..self.evtext_len + take]
                        .copy_from_slice(&self.inbox.rec[..take]);
                    self.evtext_len += take;
                }
                tag::EVENT => {
                    let ev = RxEvent::parse(rec);
                    // (its text came in the `TEXT` records before it)
                    if !ev.has_text {
                        self.evtext_len = 0;
                    }
                    self.evtext_done = true;
                    self.inbox.ev_id = ev.id;
                    self.inbox.ev_code = ev.code;
                    self.inbox.ev_name = ev.name;
                    if ev.stray {
                        log::warn!(
                            "voice call: audio streamed for an event that was no audio delta"
                        );
                    }
                    if let Some(out) = self.on_event(&ev) {
                        return Step::Out(out);
                    }
                    if self.pend[0].is_some() {
                        return Step::Again;
                    }
                }
                tag::PING => {
                    self.pong.clear();
                    let mut p = [0u8; 125];
                    let n = len.min(125);
                    p[..n].copy_from_slice(&rec[..n]);
                    self.pong.push_bytes(&p[..n]);
                    self.push_ctl(Ctl::Pong);
                }
                tag::CLOSE => {
                    let code = u16::from_le_bytes([rec[0], rec[1]]);
                    let mut detail = FixedStr::<64>::new();
                    detail.push_bytes(&rec[2..]);
                    self.on_close(code, detail);
                    return Step::Again;
                }
                tag::WS_ERROR => {
                    self.push_ctl(Ctl::Close(1002));
                    self.end(EndReason::Dropped, 1002, b"websocket protocol error");
                    return Step::Again;
                }
                _ => {}
            }
        }
    }

    /// Waits for input (or `tick`): what the receive side's queue or the stream brings.
    async fn wait_input(&mut self, tick: Duration) -> Input {
        if self.down.is_none() {
            if let Either::Second(()) = select(self.q.wait(), Timer::after(tick)).await {
                return Input::Timeout;
            }
            let fed = self.q.fed.load(core::sync::atomic::Ordering::Relaxed);
            let n = fed.wrapping_sub(core::mem::replace(&mut self.fed_seen, fed));
            return Input::Bytes(n as usize);
        }
        if self.rx.is_full() {
            // (the receive side is blocked: nothing to read into)
            Timer::after(tick).await;
            return Input::Timeout;
        }
        match select(self.rx.fill(&mut self.stream), Timer::after(tick)).await {
            Either::First(Ok(0)) => Input::Closed,
            Either::First(Ok(n)) => Input::Bytes(n),
            Either::First(Err(kind)) => Input::Failed(kind),
            Either::Second(()) => Input::Timeout,
        }
    }

    fn bot_audio_started(&mut self) {
        if !self.playback_owed {
            // First audio of this response: it starts after whatever is still queued.
            self.playback_owed = true;
            self.reply_gen = self.reply_gen.wrapping_add(1);
            turnlog::note(What::BotAudio, 0, 0);
        }
        self.turn.bot_audio(now_ms());
    }

    fn on_close(&mut self, code: u16, detail: FixedStr<64>) {
        let text = detail.as_str();
        let refusal = REFUSALS.contains(&text) || (!self.refusal.is_empty() && !self.ready);
        let reason = if self.close_sent {
            EndReason::HungUp
        } else if refusal {
            EndReason::Refused
        } else {
            match code {
                4435 => EndReason::BotEnded,
                1008 if text.contains("concurrent") => EndReason::ConcurrentSession,
                1008 if text.contains("minute limit") => EndReason::MinuteLimit,
                1000 | 4000..=4999 => EndReason::Closed,
                _ => EndReason::Dropped,
            }
        };
        if !self.close_sent {
            // Complete the closing handshake with the same code.
            self.push_ctl(Ctl::Close(
                if (1000..5000).contains(&code) && code != 1005 && code != 1006 {
                    code
                } else {
                    1000
                },
            ));
        }
        let detail_bytes: FixedStr<64> = if text.is_empty() && reason == EndReason::Refused {
            FixedStr::from_text(self.refusal.as_str())
        } else {
            detail
        };
        self.end(reason, code, detail_bytes.as_bytes());
    }

    /// Acts on a complete server event. Returns what to report, if anything.
    fn on_event(&mut self, ev: &RxEvent) -> Option<Out> {
        let (kind, has_text) = (ev.kind, ev.has_text);
        let (item_id, response_id, id, code) = (&ev.item_id, &ev.response_id, &ev.id, &ev.code);
        let now = now_ms();
        tracehook::ev(
            tracehook::kind::EVENT,
            0,
            kind as u32,
            ev.samples as u32,
            ev.ms.map_or(0, |ms| ms.saturating_add(1)),
        );
        match kind {
            EventKind::SessionCreated | EventKind::SessionUpdated => {
                if !self.ready {
                    turnlog::note(What::Ready, 0, 0);
                    self.ready = true;
                    self.turn.start(now);
                    self.push_pend(Pend::Ready);
                }
            }
            EventKind::ConversationCreated => {
                if !id.is_empty() {
                    self.conversation = *id;
                }
            }
            EventKind::ResponseCreated => {
                turnlog::note(What::ResponseCreated, 0, 0);
                self.turn.reply_started(now);
                self.resp_seq = self.resp_seq.wrapping_add(1);
                self.response_active = true;
                self.response_spoke = false;
                self.response_id = *response_id;
                self.caught_up();
                self.drop_audio = false;
                self.had_caption_delta = false;
            }
            EventKind::AudioDelta => {
                let samples = ev.samples;
                self.cur_samples = 0;
                if let Some(heard) = self.owed_truncate.take() {
                    // (a cut fell into this delta while it arrived)
                    if !item_id.is_empty() {
                        let ms = self.samples_ms(heard);
                        turnlog::note(What::Truncate, ms.min(u32::from(u16::MAX)) as u16, 1);
                        self.push_truncate(*item_id, ev.content_index, ms);
                    }
                }
                if self.drop_audio {
                    return None;
                }
                if !item_id.is_empty() && samples > 0 {
                    // (its audio is the last `samples` the playout had queued at the event's end)
                    let end = ev.played + ev.queued;
                    self.add_span(
                        *item_id,
                        ev.content_index,
                        end.saturating_sub(samples as u64),
                        samples as u64,
                    );
                }
                if !response_id.is_empty() {
                    self.audio_response = *response_id;
                } else if !self.response_id.is_empty() {
                    self.audio_response = self.response_id;
                }
                if samples > 0 {
                    self.response_spoke = true;
                    self.bot_audio_started();
                    return Some(Out::BotAudio(samples));
                }
            }
            EventKind::AudioDone => self.sink.end_of_stream(),
            EventKind::TranscriptDelta => {
                self.had_caption_delta = true;
                self.response_spoke |= !self.drop_audio;
                if self.drop_audio {
                    self.text_len = 0;
                } else if self.text_len > 0 {
                    return Some(Out::BotText);
                }
            }
            EventKind::TranscriptDone => {
                if self.drop_audio {
                    return None;
                }
                self.push_pend(Pend::TranscriptDone);
                if !self.had_caption_delta && has_text {
                    return Some(Out::BotTextHeld);
                }
            }
            EventKind::ResponseDone => {
                let status = match code.as_str() {
                    "completed" => 1,
                    "cancelled" => 2,
                    "failed" => 3,
                    "incomplete" => 4,
                    _ => 0,
                };
                turnlog::note(What::ResponseDone, status, 0);
                self.response_active = false;
                self.caught_up();
                self.drop_audio = false;
                self.sink.end_of_stream();
                self.turn.bot_done(now);
            }
            EventKind::SpeechStarted => {
                // If the bot is speaking on a board whose microphone stays open, this is a
                // barge-in: the server has already cancelled its response; playback stops at
                // once and the server is told how much was heard (spec §4.7).
                turnlog::note(What::SpeechStarted, 0, 0);
                // ... unless it is about speech the station has already cut the bot for, and a
                // newer answer plays by now: that answer is not cut for it.
                if let Some((cut_ms, reply)) = self.local_cut.take() {
                    let same = ev.ms.is_none_or(|at| at <= cut_ms.saturating_add(MATCH_MS));
                    if same && reply != self.reply_gen {
                        let before = cut_ms.saturating_sub(ev.ms.unwrap_or(cut_ms));
                        turnlog::note(What::StaleStart, before.min(u32::from(u16::MAX)) as u16, 0);
                        return None;
                    }
                }
                self.turn.user_speech_started(now);
                self.drain_turn(false);
            }
            EventKind::SpeechStopped => {
                turnlog::note(What::SpeechStopped, 0, 0);
                self.turn.user_speech_stopped(now)
            }
            EventKind::UserTranscript => {
                turnlog::note(What::UserText, self.evtext_len as u16, 0);
                return has_text.then_some(Out::UserTranscript(true));
            }
            EventKind::UserTranscriptPartial => {
                return has_text.then_some(Out::UserTranscript(false))
            }
            EventKind::ToolCall => return Some(Out::ToolCall(ev.truncated)),
            EventKind::Error => {
                turnlog::note(What::Error, 0, 0);
                if REFUSALS.iter().any(|r| *code == *r) || *code == "usage_exhausted" {
                    self.refusal = *code;
                }
                return Some(Out::Error);
            }
            EventKind::Ping => self.ping_seen = true,
            EventKind::UserTranscriptFailed
            | EventKind::ItemAdded
            | EventKind::ItemTruncated
            | EventKind::Other => {}
        }
        // Turn changes caused by this event.
        self.drain_turn(true);
        None
    }

    fn make_event(&mut self, out: Out) -> CallEvent<'_> {
        match out {
            Out::BotAudio(samples) => CallEvent::BotAudio { samples },
            Out::BotText => {
                let text = utf8_prefix(&self.text[..self.text_len]);
                // An incomplete character at the end waits for its remaining bytes; anything
                // else that is not UTF-8 is dropped.
                self.text_emitted = if text.len() + 4 <= self.text_len {
                    self.text_len
                } else {
                    text.len()
                };
                CallEvent::BotTranscriptDelta(text)
            }
            Out::BotTextHeld => {
                CallEvent::BotTranscriptDelta(utf8_prefix(&self.evtext[..self.evtext_len]))
            }
            Out::UserTranscript(is_final) => CallEvent::UserTranscript {
                text: utf8_prefix(&self.evtext[..self.evtext_len]),
                is_final,
            },
            Out::ToolCall(truncated) => CallEvent::ToolCall {
                call_id: self.inbox.ev_id.as_str(),
                name: self.inbox.ev_name.as_str(),
                arguments: utf8_prefix(&self.evtext[..self.evtext_len]),
                truncated,
            },
            Out::Error => CallEvent::Error {
                code: self.inbox.ev_code.as_str(),
                message: utf8_prefix(&self.evtext[..self.evtext_len]),
            },
        }
    }

    /// The next event of the call. Cancel-safe: dropping the future loses nothing.
    ///
    /// Call it continuously; it is also what moves bot audio from the socket into the sink,
    /// watches the playback for the end of the bot's turn and keeps the connection alive.
    /// After `Ended` it keeps returning `Ended`.
    pub async fn next_event(&mut self) -> CallEvent<'_> {
        let out = loop {
            if let Some(p) = self.pop_pend() {
                return match p {
                    Pend::Ready => CallEvent::Ready,
                    Pend::Turn(state) => CallEvent::TurnState(state),
                    Pend::Interrupted(reason) => CallEvent::Interrupted(reason),
                    Pend::TranscriptDone => CallEvent::BotTranscriptDone,
                };
            }
            if let Some((reason, code)) = self.ended {
                // Best effort, once: the close reply.
                if !core::mem::replace(&mut self.end_flushed, true)
                    && (self.ctl[0].is_some() || !self.tx.is_empty())
                {
                    let _ = with_timeout(Duration::from_millis(500), self.service_ctl()).await;
                    self.ctl = [None; 6];
                }
                return CallEvent::Ended {
                    reason,
                    code,
                    detail: self.detail.as_str(),
                };
            }
            // A path that brings nothing any more. (Looked at on every pass, not when the wait
            // below times out: a caller who has other things to wait for — the microphone,
            // every 20 ms — starts this function again before any timer in it has run out,
            // and with an open microphone the rule never applied.)
            // Every byte the downlink took counts, wherever it was taken: with the receive
            // side offloaded, a frame that arrives while the caller is busy elsewhere (the
            // microphone's audio is sent every 20 ms) is worked through by `rx_step` at the
            // start of the next call, never by the wait below; counted there only, the pings
            // of a quiet line went unseen at random and a live call ended as dropped.
            let fed = self.q.fed.load(core::sync::atomic::Ordering::Relaxed);
            if fed != self.fed_alive {
                self.fed_alive = fed;
                self.last_rx = Instant::now();
            }
            if self.ping_seen && self.last_rx.elapsed() > self.silence_timeout {
                self.end(EndReason::Dropped, 0, b"no frames from the server");
                continue;
            }
            if self.ready {
                self.service_turn();
                if self.pend[0].is_some() {
                    continue;
                }
            }
            match self.service_ctl().await {
                Ok(()) => {}
                Err(CallError::BufferTooSmall) => self.ctl = [None; 6],
                Err(_) => continue,
            }
            // (while the rest of a cut-off answer is read: where the time goes, once a second)
            if self.cut.is_some() {
                match self.reading.since {
                    None => {
                        self.reading = Reading::default();
                        self.reading.since = Some(Instant::now());
                    }
                    Some(since) if since.elapsed() >= Duration::from_secs(1) => {
                        self.report_reading();
                        self.reading.since = Some(Instant::now());
                    }
                    Some(_) => {}
                }
            }
            let stepped = Instant::now();
            let step = self.rx_step();
            self.reading.step_us = self
                .reading
                .step_us
                .saturating_add(stepped.elapsed().as_micros() as u32);
            match step {
                Step::Out(out) => break out,
                Step::Again => continue,
                Step::Blocked => {
                    // The jitter buffer is full: let the speaker play.
                    Timer::after(Duration::from_millis(10)).await;
                    continue;
                }
                Step::NeedInput => {}
            }
            // Wait for input, but look at the playback regularly while the bot's turn is
            // being played out, and watch for a dead path.
            let tick = if self.turn.state() == TurnState::BotSpeaking || !self.sink.is_idle() {
                Duration::from_millis(20)
            } else {
                Duration::from_millis(1000)
            };
            let began = Instant::now();
            // (the session's own reads directly: a frame less on the stack under the TLS read)
            let input = if self.down.is_some() && !self.rx.is_full() {
                match select(self.rx.fill(&mut self.stream), Timer::after(tick)).await {
                    Either::First(Ok(0)) => Input::Closed,
                    Either::First(Ok(n)) => Input::Bytes(n),
                    Either::First(Err(kind)) => Input::Failed(kind),
                    Either::Second(()) => Input::Timeout,
                }
            } else {
                self.wait_input(tick).await
            };
            self.reading.read_us = self
                .reading
                .read_us
                .saturating_add(began.elapsed().as_micros() as u32);
            match input {
                Input::Closed => self.end(EndReason::Dropped, 0, b"connection closed"),
                Input::Bytes(n) => {
                    self.last_rx = Instant::now();
                    if let Some((_, bytes)) = &mut self.cut {
                        *bytes = bytes.saturating_add(n as u32);
                        self.reading.bytes += n as u32;
                    }
                    // An answer arrives faster than it is played, so there is input again and
                    // again without a wait: give way before each piece is worked through, or
                    // whoever shares the executor (the speaker's pump) waits until the playout
                    // buffer is full — on the device a second without a pause, and the
                    // speaker ran dry half a second into the answer.
                    // (Not while the rest of an answer that was cut off is thrown away:
                    // nothing is played then, and everything the service says next waits
                    // behind it. On the board that rest is through a quarter sooner.)
                    if !self.drop_audio && self.down.is_some() {
                        embassy_futures::yield_now().await;
                    }
                }
                Input::Failed(kind) => {
                    log::warn!("voice call: read failed: {kind:?}");
                    self.end(EndReason::Dropped, 0, b"read failed");
                }
                Input::Timeout => {}
            }
        };
        self.make_event(out)
    }
}

/// The record being looked at, and the ids of the last event (for the borrowed `CallEvent`).
struct Inbox {
    rec: [u8; RECORD_MAX],
    ev_id: FixedStr<64>,
    ev_code: FixedStr<48>,
    ev_name: FixedStr<48>,
}

impl Inbox {
    #[inline(never)]
    fn boxed() -> Box<Self> {
        Box::new(Self {
            rec: [0; RECORD_MAX],
            ev_id: FixedStr::new(),
            ev_code: FixedStr::new(),
            ev_name: FixedStr::new(),
        })
    }
}

impl<S: RxOffload, R, P> Drop for CallSession<'_, S, R, P> {
    /// Takes the receive side back from the stream's platform before anything it uses goes.
    fn drop(&mut self) {
        self.stream.take_back();
    }
}

/// What the session's wait for input brought.
enum Input {
    Timeout,
    /// Bytes read (or taken by the offloaded receive side since the last look).
    Bytes(usize),
    Closed,
    Failed(ErrorKind),
}

/// A server event as the receive side reports it (`downlink::tag::EVENT`).
#[derive(Clone, Copy)]
struct RxEvent {
    kind: EventKind,
    stray: bool,
    has_text: bool,
    /// The text did not fit the hold buffer.
    truncated: bool,
    /// Samples queued for this event (audio deltas).
    samples: usize,
    /// The playout when the event ended: played and queued samples.
    played: u64,
    queued: u64,
    /// `audio_start_ms` / `audio_end_ms`.
    ms: Option<u32>,
    content_index: u8,
    item_id: FixedStr<48>,
    response_id: FixedStr<48>,
    id: FixedStr<64>,
    code: FixedStr<48>,
    name: FixedStr<48>,
}

impl RxEvent {
    fn parse(rec: &[u8]) -> Self {
        let u64_at = |i: usize| {
            let mut b = [0u8; 8];
            b.copy_from_slice(&rec[i..i + 8]);
            u64::from_le_bytes(b)
        };
        let mut at = crate::downlink::HEAD;
        let mut next = || {
            let n = usize::from(rec[at]);
            let s = &rec[at + 1..at + 1 + n];
            at += 1 + n;
            s
        };
        let (item_id, response_id, id, code, name) = (next(), next(), next(), next(), next());
        let fs48 = |b: &[u8]| {
            let mut f = FixedStr::<48>::new();
            f.push_bytes(b);
            f
        };
        let mut idf = FixedStr::<64>::new();
        idf.push_bytes(id);
        Self {
            kind: EventKind::from_u8(rec[0]),
            stray: rec[1] & 1 != 0,
            has_text: rec[1] & 2 != 0,
            truncated: rec[1] & 4 != 0,
            samples: u32::from_le_bytes([rec[2], rec[3], rec[4], rec[5]]) as usize,
            played: u64_at(6),
            queued: u64_at(14),
            ms: Some(u32::from_le_bytes([rec[22], rec[23], rec[24], rec[25]]))
                .filter(|&ms| ms != u32::MAX),
            content_index: rec[26],
            item_id: fs48(item_id),
            response_id: fs48(response_id),
            id: idf,
            code: fs48(code),
            name: fs48(name),
        }
    }
}

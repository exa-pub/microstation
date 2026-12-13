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

mod config;
mod events;
mod interrupt;
mod turns;
mod uplink;

use events::Input;

pub use config::{CallBuffers, CallConfig, EndUserCredential, VoiceSecret, CALL_HOLD};
pub use uplink::MicEncoder;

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

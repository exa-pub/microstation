//! Voice calls.
//!
//! ```text
//! mic ─ DcBlocker ─▶ CallSession::push_mic ─ (16k→24k) ─ WebSocket ─▶ realtime endpoint
//! realtime endpoint ─▶ CallSession ─ (24k→16k) ─▶ Playout (caller's memory) ─▶ speaker
//! ```
//!
//! Three things run side by side for the length of a call, in one task: the session
//! ([`CallCtl`]: events, microphone, commands), the speaker pump (`speaker_pump`: playout
//! buffer → speaker lease) and the tool worker (`call_tools`: an app-run call's tool calls →
//! `VoiceCallHarnessTool`, and the bot's answers to work handed on in the call). On a half-duplex board the microphone
//! and the speaker are never held together: each side claims its device only while the other
//! has let go, and the playout buffer and the turn manager's hold-off absorb the time the
//! switch takes.
//!
//! The backend's part follows the desktop app (`grokvoice::harness`): prompt and tools from
//! the harness, an empty mint, the call record and a farewell afterwards.
//!
//! The tools of an app-run call, as the desktop runs them:
//!
//! * an ordinary tool (`search_conversations`, ...): the harness runs it, its output goes into
//!   the call and the bot is asked to speak (`response.create`) once the line is free — one
//!   request for results that come together, none if the service began an answer meanwhile;
//! * `send_task`: the request is checked and answered at once with the session's receipt
//!   (spoken unless the bot already spoke in that response); the harness relays it to the bot
//!   separately. What the bot then writes to the call's channel (`voice:<call id>`) in its chat
//!   is read while work is outstanding and passed into the call as news (`async_update.add`):
//!   the service begins that answer itself. A relay that fails is such news at once;
//! * `end_the_call`: the harness is told (best effort), nothing goes back into the call, the
//!   good-bye is played out (at most [`GOODBYE`]) and the call hung up here (close 1000).

use alloc::collections::VecDeque;
use alloc::string::String;
use core::cell::{Cell, RefCell};
use core::future::pending;

use audiokit::level::LevelMeter;
use audiokit::playout::{Grow, Playout, PlayoutConfig};
use audiokit::turn::{Duplex, TurnConfig, TurnState};
use callaudio::MicFront;
use embassy_futures::select::{select, select3, select4, Either, Either3, Either4};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use grokclient::chats::{ChatRef, Chats};
use grokclient::connect::{CallMeta, CallOpts};
use grokclient::grokpb::aiserver::v1 as pb;
use grokclient::http::Connector;
use grokclient::session::TokenStore;
use grokclient::transcript::{RowBody, RowLimits};
use grokclient::{Code, Error};
use grokvoice::call::{
    CallBuffers, CallError, CallEvent, CallSession, CsPlayout, EndReason, VoiceSecret,
};
use grokvoice::harness::{self, CallRecorder, Line, Relay};
use uimodel::{AudioState, CallEnd, CallModel, CallPhase, Caption, Model, Speaker, ToastKind};

use super::{ahead, level_pct, pick_rate};
use crate::cmds::{ChatCmd, ListCmd, VoiceCmd};
use crate::config::CallMode;
use crate::ctx::{Conversations, Mem};
use crate::platform::{
    AudioError, AudioIn, AudioOut, MicStream, Outbox, Platform, ServiceEvent, SpeakerStream,
    VoiceClock, VoiceRng,
};
use crate::sync::Notify;

/// What the microphone's stream handed out: samples collected into the frame, or a frame
/// that the stream has prepared for the wire itself.
enum MicIn {
    Samples(usize),
    Wire(callaudio::WireFrame),
}

/// Bytes of a caption kept (the UI shows its tail).
const CAPTION_BYTES: usize = 480;

/// What a call needs to know of its bot.
struct CallInfo {
    agent_id: String,
    /// The chat the call was made from (`""`: the bot's main chat): where the bot answers.
    session_id: String,
    name: String,
    voice_id: Option<String>,
    voice_speed: Option<f32>,
    voice_language: Option<String>,
}

/// The backend's answers that precede the dial.
struct Setup {
    minted: pb::MintSandVoiceCallSecretResponse,
    /// App-run: the prompt and the tools of `session.update`.
    instructions: Option<String>,
    tools: Option<String>,
    /// App-run: how to greet a caller who says nothing.
    greeting: Option<Greeting>,
    /// App-run: the session offers `end_the_call`.
    offers_end: bool,
    /// App-run: the output that answers a `send_task` at once, and the instructions with
    /// which it is spoken (`harness::receipt`).
    receipt: (String, Option<String>),
}

/// The greeting of an app-run call (the harness session's `greeting` and
/// `user_first_grace_ms`): what the desktop does when the caller does not speak first.
struct Greeting {
    /// Instructions for the `response.create` that makes the bot greet; `None`: a plain one.
    direction: Option<String>,
    /// How long the caller gets to speak first.
    grace: Duration,
}

/// This much of the caller's speech (clearly above the room, as the call's own detector
/// hears it) while it is the caller's turn and the service has not reacted in any way — no
/// "speech started", no transcript, no answer — ends the call as lost, with a message. A
/// call that looks alive and does not hear is worse than one that has ended: calling again
/// is one tap. (Known ways into that state: a rest of a cut-off answer that takes longer to
/// read than this, see `CallSession::catching_up`; speech too quiet for the service.)
const UNHEARD_MS: u32 = 8000;

/// `user_first_grace_ms` when the harness names none (the desktop's default).
const DEFAULT_GRACE_MS: u32 = 5000;

/// A tool the voice model called (app-run).
struct ToolCall {
    call_id: String,
    name: String,
    arguments: String,
    /// The arguments did not fit the call's hold buffer: they are cut.
    truncated: bool,
    line: Line,
}

/// What the tool worker does for the call.
enum Job {
    /// An ordinary harness tool: its output goes back into the call.
    Tool(ToolCall),
    /// `send_task`, answered with the receipt already: the request goes to the bot.
    Relay { request: String, line: Line },
    /// `end_the_call`: the harness is told; nothing goes back into the call.
    Notice(ToolCall),
}

/// Where the harness's notice of an `end_the_call` is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Notice {
    None,
    Queued,
    Sent,
    Done,
}

/// The output of a tool call, to go back into the call.
struct Reply {
    call_id: String,
    output: String,
    speak: Speak,
}

/// Whether the bot is asked to speak after a tool output.
enum Speak {
    No,
    Plain,
    /// With these instructions (the receipt's).
    With(String),
}

/// A spoken answer owed after tool output: one `response.create` when the line is free —
/// none if the service began a response since (`since`: `CallSession::responses_begun` when
/// it was owed).
struct Owed {
    since: u32,
    instructions: Option<String>,
}

/// How long the bot's good-bye may take when it ended the call (`end_the_call`): the
/// response, the playout and the speaker's own queue. Then the line is closed all the same.
const GOODBYE: Duration = Duration::from_secs(15);
/// The harness's notice of an `end_the_call` still on its way at the hang-up gets this long.
const NOTICE_WAIT: Duration = Duration::from_secs(5);
/// Tool calls that may wait for the worker; another one is refused (with an error output).
const JOBS_MAX: usize = 4;
/// While handed-on work is outstanding the newest rows of the bot's chat are read
/// (`CallConfig::news_poll`) for its answer, ...
const NEWS_ROWS: u32 = 5;
/// ... and for this long after an answer came (more of the same work).
const NEWS_LINGER: Duration = Duration::from_secs(20);
/// Bytes of a row's text read, characters of an answer passed into the call (the desktop's
/// limit for text into a call), rows remembered as looked at.
const NEWS_BYTES: usize = 2048;
const NEWS_CHARS: usize = 2000;
const NEWS_SEEN: usize = 32;

/// What the three sides of a running call share.
struct Shared {
    notify: Notify,
    /// The bot has the turn (or the board is full-duplex): the speaker should be open.
    want_speaker: Cell<bool>,
    speaker_claimed: Cell<bool>,
    mic_claimed: Cell<bool>,
    /// Drop what the speaker has queued (the user interrupted).
    flush: Cell<bool>,
    speaker_failed: Cell<bool>,
    jobs: RefCell<VecDeque<Job>>,
    results: RefCell<VecDeque<Reply>>,
    /// What handed-on work came to, to be passed into the call (`async_update.add`).
    news: RefCell<VecDeque<String>>,
    /// Hand-offs the bot accepted whose answer has not come yet.
    outstanding: Cell<u8>,
    /// The worker runs an ordinary tool.
    working: Cell<bool>,
    notice: Cell<Notice>,
    /// The good-bye: the session wants the speaker's own queue played out, and the pump
    /// says when it is.
    drain: Cell<bool>,
    drained: Cell<bool>,
}

/// How a call ended, for everybody who has to know.
struct Outcome {
    end: CallEnd,
    toast: Option<&'static str>,
    carried: Option<VoiceCmd>,
    /// The line was up, for this long.
    connected: Option<u64>,
    /// App-run: what to store and say afterwards.
    after: Option<(
        pb::RecordGrokBotVoiceCallRequest,
        Option<pb::VoiceCallHarnessToolRequest>,
    )>,
    /// The harness's notice of an `end_the_call` that did not go out during the call.
    notice: Option<pb::VoiceCallHarnessToolRequest>,
}

/// What is left of a call when it is over on screen: the record and the farewell for the
/// backend, the call's row for the chat.
pub(crate) struct AfterCall {
    connected: Option<u64>,
    after: Option<(
        pb::RecordGrokBotVoiceCallRequest,
        Option<pb::VoiceCallHarnessToolRequest>,
    )>,
    notice: Option<pb::VoiceCallHarnessToolRequest>,
}

impl Outcome {
    fn early(end: CallEnd, toast: Option<&'static str>) -> Self {
        Self {
            end,
            toast,
            carried: None,
            connected: None,
            after: None,
            notice: None,
        }
    }
}

/// An event of the call, with nothing borrowed from the session.
enum Seen {
    Nothing,
    Ready,
    Turn(TurnState),
    BotCaption,
    /// What the caller said; `true`: the final text of a turn.
    UserCaption(bool),
    Interrupted,
    Tool(ToolCall),
    Ended(EndReason),
}

#[derive(Default)]
struct Captions {
    bot: String,
    bot_done: bool,
    user: String,
    last_error: String,
    user_spoke_last: bool,
    /// The answer being received, for the log: samples, and when its audio began and ended
    /// to arrive.
    answer_samples: u32,
    answer_began: Option<Instant>,
    answer_ended: Option<Instant>,
    /// How far the service was behind the clock at worst, in samples: the time since the
    /// answer's first piece minus the speech that had arrived when a later piece came (the
    /// service sends pieces of 0.06 to 1.9 s; what the playout must have in hand). For an
    /// answer longer than the playout buffer this includes the time the station made the
    /// service wait: it says something about the first seconds of an answer only.
    answer_behind: u32,
}

/// A call starts with an access token that lasts at least this long (calls are shorter).
const REFRESH_AHEAD: Duration = Duration::from_secs(3600);

fn keep_tail(text: &mut String, max: usize) {
    if text.len() > max {
        let mut cut = text.len() - max;
        while !text.is_char_boundary(cut) {
            cut += 1;
        }
        text.drain(..cut);
    }
}

fn mint_failure(e: &grokclient::voice::MintError) -> (CallEnd, Option<&'static str>) {
    if e.refusal.is_some() {
        return (CallEnd::Refused, None);
    }
    match &e.error {
        Error::Rpc(rpc) if rpc.code == Code::ResourceExhausted => (CallEnd::Limit, None),
        Error::Rpc(rpc)
            if matches!(
                rpc.code,
                Code::PermissionDenied
                    | Code::FailedPrecondition
                    | Code::NotFound
                    | Code::Unimplemented
                    | Code::InvalidArgument
            ) =>
        {
            (CallEnd::Refused, None)
        }
        e if e.needs_login() => (CallEnd::Refused, None),
        _ => (CallEnd::Lost, None),
    }
}

impl<'s, 'a, C: Connector, T: TokenStore, P: Platform> Conversations<'s, 'a, C, T, P> {
    async fn call_ui(&self, phase: CallPhase, muted: bool) {
        self.ui(Model::Call(CallModel { phase, muted })).await
    }

    /// One call, from `CallStart` to its end on screen. Returns a command that still has to
    /// be acted on, and what is left to do once the call's memory has been given back
    /// ([`Conversations::after_call`]).
    pub(crate) async fn call<V: grokvoice::Connector>(
        &self,
        net: &mut V,
        mem: &mut Mem<'_>,
        bot: u32,
        session: u32,
    ) -> (Option<VoiceCmd>, AfterCall) {
        let started = Instant::now();
        self.call_ui(CallPhase::Connecting, false).await;
        let roster = self.roster.borrow();
        let session_id = roster.session_id(bot, session).unwrap_or_default();
        let info = roster.find(bot).map(|rec| CallInfo {
            agent_id: rec.agent_id.clone(),
            session_id,
            name: rec.name.clone(),
            voice_id: rec.voice_id.clone(),
            voice_speed: rec.voice_speed,
            voice_language: rec.voice_language.clone(),
        });
        drop(roster);
        let outcome = match info {
            None => Outcome::early(CallEnd::Refused, None),
            Some(_) if !self.usable() => Outcome::early(CallEnd::Lost, None),
            Some(info) => {
                // No token refresh during the call: a refresh signs a DPoP proof, which takes
                // the core that runs the network for ~90 ms. A token that would come due
                // within the hour is refreshed now; the timed refresh waits for the call's end.
                if let Err(e) = self.session.refresh_ahead(REFRESH_AHEAD).await {
                    log::info!("convo: no token refresh before the call: {e}");
                }
                let _hold = self.session.hold_refreshes();
                // The transcript watch and the background refreshes make room.
                self.in_call.set(true);
                self.state_changed.notify();
                self.service(ServiceEvent::CallActive(true)).await;
                let outcome = self.call_run(net, mem, &info, started).await;
                self.in_call.set(false);
                self.state_changed.notify();
                outcome
            }
        };
        self.p.out().level(0, 0);
        self.call_ui(CallPhase::Ended(outcome.end), false).await;
        if let Some(text) = outcome.toast {
            self.ui(Model::Toast(ToastKind::Error, text.into())).await;
        }
        self.service(ServiceEvent::Audio(AudioState::Idle)).await;
        self.service(ServiceEvent::CallActive(false)).await;
        (
            outcome.carried,
            AfterCall {
                connected: outcome.connected,
                after: outcome.after,
                notice: outcome.notice,
            },
        )
    }

    /// What the desktop does after a call: store its record (the chat then shows the call)
    /// and tell the bot that the line is closed.
    pub(crate) async fn after_call(&self, done: AfterCall) {
        let mut recorded = false;
        if let Some(notice) = done.notice {
            if let Err(e) = self.harness_tool(&notice).await {
                log::info!("convo: the harness did not hear that the bot ended the call: {e}");
            }
        }
        if let Some((record, farewell)) = done.after {
            let timeout = self.cfg.call.rpc_timeout;
            let stored = self
                .session
                .unary::<_, pb::RecordGrokBotVoiceCallResponse>(
                    pb::grok_bot_service::RECORD_GROK_BOT_VOICE_CALL,
                    &record,
                    timeout,
                )
                .await;
            self.note(&stored);
            match stored {
                Ok(_) => recorded = true,
                Err(e) => log::info!("convo: the call record was not stored: {e}"),
            }
            if let Some(farewell) = farewell {
                if let Err(e) = self.harness_tool(&farewell).await {
                    log::info!("convo: the farewell was not delivered: {e}");
                }
            }
        }
        if let Some(duration_ms) = done.connected {
            // The chat the call came from shows it.
            let _ = self.chat_cmds.try_send(ChatCmd::CallEnded {
                duration_ms,
                recorded,
            });
        }
        self.request_list(ListCmd::Refresh);
    }

    /// `VoiceCallHarnessTool`.
    async fn harness_tool(
        &self,
        request: &pb::VoiceCallHarnessToolRequest,
    ) -> Result<pb::VoiceCallHarnessToolResponse, Error> {
        self.session
            .unary::<_, pb::VoiceCallHarnessToolResponse>(
                pb::grok_bot_service::VOICE_CALL_HARNESS_TOOL,
                request,
                self.cfg.call.rpc_timeout,
            )
            .await
    }

    /// What the bot said into the call's channel (`channel`) since the last look: answers to
    /// work handed on in the call. The newest rows of the chat, each finished row looked at
    /// once (`seen`); a row whose body did not come with the page is read by itself.
    async fn call_news(
        &self,
        chats: &Chats<'s, 'a, C, T>,
        chat: &ChatRef,
        channel: &str,
        seen: &mut VecDeque<String>,
    ) -> alloc::vec::Vec<String> {
        let limits = RowLimits {
            max_text: NEWS_BYTES,
        };
        let mut news = alloc::vec::Vec::new();
        let page = match chats.list_rows(chat, None, NEWS_ROWS, &limits).await {
            Ok(page) => page,
            Err(e) => {
                log::info!("convo: the chat was not read for the call: {e}");
                return news;
            }
        };
        for row in page.rows {
            if row.streaming || seen.contains(&row.id) {
                continue;
            }
            let row = if row.body == RowBody::Omitted {
                match chats.fetch_row(chat, row.seq, &limits).await {
                    Ok(Some(full)) if !full.streaming => full,
                    Ok(Some(_)) => continue,
                    Ok(None) => row,
                    Err(e) => {
                        log::info!("convo: a long row was not read for the call: {e}");
                        continue;
                    }
                }
            } else {
                row
            };
            if seen.len() >= NEWS_SEEN {
                seen.pop_front();
            }
            seen.push_back(row.id.clone());
            let text = row.text.trim();
            if row.entry_kind == "send-message"
                && row.channel == channel
                && row.detail.is_empty()
                && row.body == RowBody::Inline
                && !text.is_empty()
            {
                let end = text
                    .char_indices()
                    .nth(NEWS_CHARS)
                    .map_or(text.len(), |(at, _)| at);
                news.push(text[..end].into());
            }
        }
        news
    }

    /// Waits for the hang-up (or the abort: the same thing before the line is up, nothing
    /// has happened yet that would leave a trace) while the call is being set up.
    async fn hangup_cmd(&self) -> Option<VoiceCmd> {
        loop {
            // Nothing else makes sense before the line is up.
            if let VoiceCmd::CallHangUp | VoiceCmd::CallAbort = self.voice_cmds.receive().await {
                return None;
            }
        }
    }

    /// The backend's part before the dial: harness session and mint (app-run), or a mint
    /// that asks for a server-run call.
    async fn call_setup(
        &self,
        info: &CallInfo,
        call_id: &str,
    ) -> Result<Setup, (CallEnd, Option<&'static str>)> {
        let timeout = self.cfg.call.rpc_timeout;
        let prefer_server = self.cfg.call.mode == CallMode::PreferServerRun;
        let mut minted = None;
        if prefer_server {
            let request = harness::server_run_mint_request(&info.agent_id, call_id, 0);
            let answer = self.session.mint_voice_call_secret(&request).await;
            let answer = answer.map_err(|e| {
                log::info!("convo: no voice secret: {} ({:?})", e.error, e.refusal);
                self.note::<()>(&Err(e.error.clone()));
                mint_failure(&e)
            })?;
            if answer.server_run {
                return Ok(Setup {
                    minted: answer,
                    instructions: None,
                    tools: None,
                    greeting: None,
                    offers_end: false,
                    receipt: (String::new(), None),
                });
            }
            // Not granted: the secret is good for an app-run call.
            minted = Some(answer);
        }
        // Prompt and tools of the call.
        let zone = self.session.config().timezone.clone();
        let zone_header;
        let extra: &[(&str, &str)] = match &zone {
            Some(zone) => {
                zone_header = [("x-cursor-timezone", zone.as_str())];
                &zone_header
            }
            None => &[],
        };
        let opts = CallOpts {
            timeout: Some(timeout),
            extra,
            ..CallOpts::default()
        };
        let request = harness::session_request(&info.agent_id, &info.name, None, None);
        let session: Result<pb::VoiceCallHarnessSessionResponse, Error> = self
            .session
            .unary_with(
                pb::grok_bot_service::VOICE_CALL_HARNESS_SESSION,
                &request,
                &opts,
                &mut CallMeta::default(),
            )
            .await;
        self.note(&session);
        let session = session.map_err(|e| {
            log::info!("convo: no voice session: {e}");
            match &e {
                Error::Rpc(rpc)
                    if !matches!(rpc.code, Code::Unavailable | Code::DeadlineExceeded) =>
                {
                    (CallEnd::Refused, None)
                }
                _ => (CallEnd::Lost, None),
            }
        })?;
        if let Err(problem) = harness::check_session(&session) {
            log::warn!("convo: unusable voice session: {problem:?}");
            return Err((CallEnd::Refused, None));
        }
        let minted = match minted {
            Some(minted) => minted,
            None => {
                let answer = self
                    .session
                    .mint_voice_call_secret(&harness::mint_request())
                    .await;
                answer.map_err(|e| {
                    log::info!("convo: no voice secret: {} ({:?})", e.error, e.refusal);
                    self.note::<()>(&Err(e.error.clone()));
                    mint_failure(&e)
                })?
            }
        };
        let greeting = Greeting {
            direction: session
                .greeting
                .as_ref()
                .map(|g| g.direction.clone())
                .filter(|d| !d.trim().is_empty()),
            grace: Duration::from_millis(u64::from(
                session.user_first_grace_ms.unwrap_or(DEFAULT_GRACE_MS),
            )),
        };
        Ok(Setup {
            minted,
            tools: Some(harness::session_tools_json(&session.tools)),
            offers_end: session
                .tools
                .iter()
                .any(|t| t.name == harness::END_THE_CALL),
            receipt: harness::receipt(&session),
            instructions: Some(session.instructions),
            greeting: Some(greeting),
        })
    }

    async fn call_run<V: grokvoice::Connector>(
        &self,
        net: &mut V,
        mem: &mut Mem<'_>,
        info: &CallInfo,
        started: Instant,
    ) -> Outcome {
        let call_id = grokclient::voice::new_call_id(self.session.rng());
        // (the setup's phases, ms since the call began: what a faster start has to beat)
        let since = || started.elapsed().as_millis();
        // (the voice host's connection opens meanwhile: `ahead`)
        let origin = self.cfg.call.realtime_origin.as_deref();
        let setup = ahead::with_line(self.call_setup(info, &call_id), &mut *net, origin);
        let (setup, early) = match select(setup, self.hangup_cmd()).await {
            Either::First((Ok(setup), early)) => (setup, early),
            Either::First((Err((end, toast)), _)) => return Outcome::early(end, toast),
            Either::Second(carried) => {
                return Outcome {
                    carried,
                    ..Outcome::early(CallEnd::Normal, None)
                }
            }
        };
        log::info!("convo: call: the backend's part done at {} ms", since());
        let app_run = !setup.minted.server_run;
        // Only an app-run call greets by itself (a server-run call is the server's business).
        let greeting = setup
            .greeting
            .as_ref()
            .filter(|_| app_run && self.cfg.call.greeting);

        // Audio: what the board has.
        let caps = self.p.caps();
        let half = caps.duplex == Duplex::Half;
        let (mic, speaker) = (self.p.mic(), self.p.speaker());
        // (uplink 16 kHz, downlink 24 kHz: settled)
        let rates = pick_rate(mic.rates(), &[16_000, 24_000])
            .zip(pick_rate(speaker.rates(), &[24_000, 16_000]));
        let Some((mic_rate, speaker_rate)) = rates else {
            log::warn!("convo: the audio devices offer no usable sample rate");
            return Outcome::early(CallEnd::Refused, Some("No audio for calls on this device"));
        };
        // (shared with the call's receive side, which the platform may run on another core:
        // every access in a critical section)
        let playout = critical_section::Mutex::new(RefCell::new(Playout::new(
            Grow::new(&mut *mem.playout),
            PlayoutConfig {
                sample_rate: speaker_rate,
                prebuffer_ms: self.cfg.call.prebuffer_ms,
                ..PlayoutConfig::default()
            },
        )));
        let playout = CsPlayout(&playout);

        // Dial.
        let mut config = grokvoice::call::CallConfig::new(caps.duplex, mic_rate, speaker_rate);
        config.voice = info.voice_id.as_deref().filter(|v| !v.is_empty());
        config.speed = info.voice_speed;
        config.language_hint = self.cfg.call.language_hint.as_deref().or(info
            .voice_language
            .as_deref()
            .filter(|l| *l != "auto" && !l.is_empty()));
        config.mic_chunk_ms = self.cfg.call.mic_chunk_ms;
        config.instructions = setup.instructions.as_deref();
        config.tools_json = setup.tools.as_deref();
        if let Some(db) = caps.coupling_db {
            let mut turn = TurnConfig::new(caps.duplex, mic_rate);
            turn.initial_coupling_db = db;
            config.turn = Some(turn);
        }
        let secret = VoiceSecret::from_mint(&setup.minted);
        let clock = VoiceClock(self.p.clock());
        let early = ahead::for_url(early, origin, secret.websocket_url);
        let dial = CallSession::dial_on(
            &mut *net,
            early,
            &secret,
            &config,
            CallBuffers {
                rx: &mut mem.rx[..],
                tx: &mut mem.tx[..],
                hold: &mut mem.hold[..],
            },
            VoiceRng(self.session.rng()),
            playout,
            &clock,
        );
        let mut call = match select(dial, self.hangup_cmd()).await {
            Either::First(Ok(call)) => {
                log::info!("convo: call: dialled at {} ms", since());
                call
            }
            Either::First(Err(e)) => {
                log::info!("convo: the call could not be dialled: {e}");
                return match e {
                    CallError::BufferTooSmall => {
                        Outcome::early(CallEnd::Refused, Some("The call could not be set up"))
                    }
                    CallError::UnsupportedRate | CallError::BadUrl => {
                        Outcome::early(CallEnd::Refused, None)
                    }
                    _ => Outcome::early(CallEnd::Lost, None),
                };
            }
            Either::Second(carried) => {
                return Outcome {
                    carried,
                    ..Outcome::early(CallEnd::Normal, None)
                }
            }
        };

        // The receive side runs where the data arrives, if the platform can (the station: in
        // the radio's frames on the second core); otherwise the session runs it.
        if call.offload_rx(playout) {
            log::info!("convo: the call's receive side runs on the platform's reader");
        }

        let shared = Shared {
            notify: Notify::new(),
            want_speaker: Cell::new(false),
            speaker_claimed: Cell::new(false),
            mic_claimed: Cell::new(false),
            flush: Cell::new(false),
            speaker_failed: Cell::new(false),
            jobs: RefCell::new(VecDeque::new()),
            results: RefCell::new(VecDeque::new()),
            news: RefCell::new(VecDeque::new()),
            outstanding: Cell::new(0),
            working: Cell::new(false),
            notice: Cell::new(Notice::None),
            drain: Cell::new(false),
            drained: Cell::new(false),
        };
        let sh = &shared;

        // The speaker's pump is polled first: whenever this task runs, the speaker gets what
        // it can take before the session starts on the next piece of the socket (decoding one
        // TLS record keeps the device's core for 30 to 50 ms).
        let pump = self.speaker_pump(sh, playout, speaker_rate, half);
        let tools = self.call_tools(sh, info, &call_id, app_run);
        let session = CallCtl::<C, T, P, V>::new(
            self,
            sh,
            &mut call,
            playout,
            started,
            (half, mic_rate, speaker_rate),
            (app_run, app_run && setup.offers_end, &setup.receipt),
            (info.agent_id.as_str(), call_id.as_str()),
            greeting,
        )
        .run();
        match select3(pump, session, tools).await {
            Either3::Second(outcome) => outcome,
            Either3::First(()) | Either3::Third(()) => unreachable!("the pumps never finish"),
        }
    }

    /// The speaker's side of a call: the playout buffer into the speaker's lease while the
    /// session wants the speaker; on a half-duplex board only while the microphone is let go.
    async fn speaker_pump<X: audiokit::playout::Samples>(
        &self,
        sh: &Shared,
        playout: CsPlayout<'_, X>,
        speaker_rate: u32,
        half: bool,
    ) {
        let speaker = self.p.speaker();
        let mut block = [0i16; 480];
        let n = (speaker_rate / 50) as usize;
        let mut failures = 0u32;
        loop {
            sh.notify
                .until(|| (sh.want_speaker.get() && !(half && sh.mic_claimed.get())).then_some(()))
                .await;
            // Claimed before the lease is asked for: the microphone side stays away.
            sh.speaker_claimed.set(true);
            let mut stream = match speaker.acquire(speaker_rate).await {
                Ok(stream) => stream,
                Err(e) => {
                    sh.speaker_claimed.set(false);
                    sh.notify.notify();
                    failures += 1;
                    if failures > 40 && e != AudioError::Busy || failures > 200 {
                        log::warn!("convo: no speaker for the call: {e:?}");
                        sh.speaker_failed.set(true);
                        sh.notify.notify();
                        pending::<()>().await;
                    }
                    Timer::after(Duration::from_millis(25)).await;
                    continue;
                }
            };
            failures = 0;
            let mut flushed = false;
            loop {
                if sh.flush.replace(false) {
                    stream.flush();
                    flushed = true;
                    if !sh.want_speaker.get() && !playout.with(|p| p.is_idle()) {
                        // The turn is over as well: the few milliseconds the playout kept
                        // to fade out will not be played now, and must not come out in
                        // front of the next answer (nothing of that one can be here yet).
                        playout.with(|p| p.pop(&mut block[..n]));
                    }
                }
                if !sh.want_speaker.get() {
                    break;
                }
                if playout.with(|p| p.is_idle()) {
                    if sh.drain.get() && !sh.drained.get() {
                        // The bot's good-bye: what the speaker still holds is heard
                        // before the line closes.
                        stream.drain().await;
                        sh.drained.set(true);
                        sh.notify.notify();
                        continue;
                    }
                    // Nothing to play: the speaker stays open (full duplex) and quiet.
                    select(Timer::after(Duration::from_millis(10)), sh.notify.wait()).await;
                    continue;
                }
                flushed = false;
                sh.drained.set(false);
                playout.with(|p| {
                    let real = p.pop(&mut block[..n]);
                    tracehook::ev(
                        tracehook::kind::PLAY_POP,
                        p.level(),
                        n as u32,
                        p.len() as u32,
                        real as u32 | p.underruns() << 16,
                    );
                });
                if stream.write(&block[..n]).await.is_err() {
                    break;
                }
            }
            if !flushed {
                // The tail of the reply is heard before the microphone opens.
                stream.drain().await;
            }
            drop(stream);
            sh.speaker_claimed.set(false);
            sh.notify.notify();
        }
    }

    /// The tools of an app-run call to the harness, and the bot's answers to work handed on
    /// in the call back into it (through `Shared`).
    async fn call_tools(&self, sh: &Shared, info: &CallInfo, call_id: &str, app_run: bool) {
        let agent_id = info.agent_id.as_str();
        let call_id_ref = call_id;
        let chats = Chats::new(self.session);
        let chat = ChatRef {
            agent_id: info.agent_id.clone(),
            session_id: info.session_id.clone(),
        };
        let channel = harness::call_channel(call_id_ref);
        let mut seen = VecDeque::new();
        let mut next_look = Instant::now();
        let mut linger_until: Option<Instant> = None;
        loop {
            // While work is outstanding the chat is read for its answer, between jobs.
            let watching = sh.outstanding.get() > 0
                || linger_until.is_some_and(|until| Instant::now() < until);
            let next = sh.notify.until(|| sh.jobs.borrow_mut().pop_front());
            let job = if watching {
                match select(next, Timer::at(next_look)).await {
                    Either::First(job) => Some(job),
                    Either::Second(()) => None,
                }
            } else {
                Some(next.await)
            };
            let Some(job) = job else {
                next_look = Instant::now() + self.cfg.call.news_poll;
                for text in self.call_news(&chats, &chat, &channel, &mut seen).await {
                    log::info!(
                        "convo: the bot answered into the call ({} bytes): passed on",
                        text.len()
                    );
                    sh.outstanding.set(sh.outstanding.get().saturating_sub(1));
                    linger_until = Some(Instant::now() + NEWS_LINGER);
                    sh.news.borrow_mut().push_back(text);
                    sh.notify.notify();
                }
                continue;
            };
            match job {
                Job::Tool(job) => {
                    sh.working.set(true);
                    let request = harness::tool_request(
                        agent_id,
                        call_id_ref,
                        &job.name,
                        &job.arguments,
                        job.line,
                    );
                    let output = match self.harness_tool(&request).await {
                        Ok(answer) => harness::tool_output(&answer),
                        Err(e) => {
                            log::info!("convo: the tool call failed: {e}");
                            harness::tool_failure_output("the bot could not be reached")
                        }
                    };
                    sh.results.borrow_mut().push_back(Reply {
                        call_id: job.call_id,
                        output,
                        speak: if app_run { Speak::Plain } else { Speak::No },
                    });
                    sh.working.set(false);
                }
                Job::Relay { request, line } => {
                    let request = harness::relay_request(agent_id, call_id_ref, &request, line);
                    let relay = match self.harness_tool(&request).await {
                        Ok(answer) => harness::relay_outcome(&answer),
                        Err(e) => {
                            log::info!("convo: the hand-off did not reach the bot: {e}");
                            Relay::Declined(harness::RELAY_UNREACHABLE.into())
                        }
                    };
                    match relay {
                        Relay::Accepted => {
                            log::info!("convo: the bot took the hand-off: its answer is awaited in the chat");
                            sh.outstanding.set(sh.outstanding.get().saturating_add(1));
                            next_look = Instant::now() + self.cfg.call.news_poll;
                        }
                        Relay::Declined(text) => {
                            log::info!("convo: the hand-off was declined: the call is told");
                            sh.news.borrow_mut().push_back(text);
                        }
                    }
                }
                Job::Notice(job) => {
                    sh.notice.set(Notice::Sent);
                    let request = harness::tool_request(
                        agent_id,
                        call_id_ref,
                        &job.name,
                        &job.arguments,
                        job.line,
                    );
                    if let Err(e) = self.harness_tool(&request).await {
                        log::info!(
                            "convo: the harness did not hear that the bot ended the call: {e}"
                        );
                    }
                    sh.notice.set(Notice::Done);
                }
            }
            sh.notify.notify();
        }
    }
}

/// How a call's session ended: how, a toast, a command still to act on, and whether the
/// caller hung up.
type Ending = (CallEnd, Option<&'static str>, Option<VoiceCmd>, bool);

/// The session side of a running call: events, microphone, commands. Its loop
/// ([`CallCtl::run`]) does what is due, waits for the next thing that happens (the session's
/// event, a microphone frame, a command, the clock) and hands it to a named step.
struct CallCtl<'c, 's, 'a, 'b, 'r, 'p, 'm, C: Connector, T: TokenStore, P: Platform, V>
where
    V: grokvoice::Connector,
{
    cv: &'c Conversations<'s, 'a, C, T, P>,
    sh: &'c Shared,
    call: &'c mut CallSession<'b, V::Stream, VoiceRng<'r>, CsPlayout<'p, Grow<'m>>>,
    playout: CsPlayout<'p, Grow<'m>>,
    mic: &'c P::Mic,
    mic_stream: Option<<P::Mic as AudioIn>::Stream<'c>>,
    /// When the call began (the log's set-up times).
    started: Instant,
    half: bool,
    mic_rate: u32,
    speaker_rate: u32,
    app_run: bool,
    /// The session offers `end_the_call`; what answers a `send_task` at once.
    offers_end: bool,
    receipt: &'c (String, Option<String>),
    agent_id: &'c str,
    call_id_ref: &'c str,
    /// The high-pass and the call's own detector (also for the caller's speech that the
    /// service has not reacted to, see `UNHEARD_MS`).
    front: MicFront,
    meter: LevelMeter,
    frame: [i16; 480],
    frame_len: usize,
    /// Samples of the frame that is being collected (see `run`).
    frame_fill: usize,
    /// The microphone's stream prepares the uplink itself (`MicStream::wire`): its frames
    /// come as characters into `wire`; whether this call has asked before.
    wired: bool,
    wire_asked: bool,
    wire: [u8; 1408],
    captions: Captions,
    recorder: Option<CallRecorder>,
    ready_at: Option<Instant>,
    audio_seen: bool,
    phase: CallPhase,
    muted: bool,
    bot_turn: bool,
    mic_retry: Instant,
    next_level: Instant,
    audio_state: AudioState,
    /// The greeting wait: `greet` until it is settled for this call, `greet_at` while the
    /// wait runs, `caller_sound` while the server hears the caller.
    greet: Option<&'c Greeting>,
    greet_at: Option<Instant>,
    caller_sound: bool,
    mic_opened: bool,
    /// What the call screen was told last (see `show_phase` for what it is told).
    shown: CallPhase,
    unheard_ms: u32,
    /// `CallAbort`: the call ends as if it had never been made.
    aborted: bool,
    /// Tools: a spoken answer owed after tool output; news passed in and a receipt asked
    /// for, neither spoken yet (the line state the harness is told); the end of the good-bye
    /// once the bot has ended the call.
    owed: Option<Owed>,
    news_owed: bool,
    receipt_owed: bool,
    ending: Option<Instant>,
}

impl<'c, 's, 'a, 'b, 'r, 'p, 'm, C, T, P, V> CallCtl<'c, 's, 'a, 'b, 'r, 'p, 'm, C, T, P, V>
where
    C: Connector,
    T: TokenStore,
    P: Platform,
    V: grokvoice::Connector,
{
    #[allow(clippy::too_many_arguments)]
    fn new(
        cv: &'c Conversations<'s, 'a, C, T, P>,
        sh: &'c Shared,
        call: &'c mut CallSession<'b, V::Stream, VoiceRng<'r>, CsPlayout<'p, Grow<'m>>>,
        playout: CsPlayout<'p, Grow<'m>>,
        started: Instant,
        (half, mic_rate, speaker_rate): (bool, u32, u32),
        (app_run, offers_end, receipt): (bool, bool, &'c (String, Option<String>)),
        (agent_id, call_id_ref): (&'c str, &'c str),
        greet: Option<&'c Greeting>,
    ) -> Self {
        let phase = CallPhase::Connecting;
        Self {
            cv,
            sh,
            call,
            playout,
            mic: cv.p.mic(),
            mic_stream: None,
            started,
            half,
            mic_rate,
            speaker_rate,
            app_run,
            offers_end,
            receipt,
            agent_id,
            call_id_ref,
            front: MicFront::new(mic_rate),
            meter: LevelMeter::new(mic_rate, 200),
            frame: [0i16; 480],
            frame_len: (mic_rate / 50) as usize,
            frame_fill: 0,
            wired: false,
            wire_asked: false,
            wire: [0u8; 1408],
            captions: Captions::default(),
            recorder: None,
            ready_at: None,
            audio_seen: false,
            phase,
            muted: false,
            bot_turn: false,
            mic_retry: Instant::now(),
            next_level: Instant::now() + cv.cfg.level_period,
            audio_state: AudioState::Idle,
            greet,
            greet_at: None,
            caller_sound: false,
            mic_opened: false,
            shown: phase,
            unheard_ms: 0,
            aborted: false,
            owed: None,
            news_owed: false,
            receipt_owed: false,
            ending: None,
        }
    }

    /// Milliseconds since the call began.
    fn since(&self) -> u64 {
        self.started.elapsed().as_millis()
    }

    async fn run(mut self) -> Outcome {
        let ending = loop {
            // (the readiness the level report goes by: as at the top of this round)
            let ready = self.ready_at.is_some();
            self.show_phase().await;
            let want_mic = self.step_leases().await;
            if self.sh.speaker_failed.get() {
                self.call.hang_up().await;
                break (
                    CallEnd::Lost,
                    Some("The speaker is not available"),
                    None,
                    false,
                );
            }
            if let Some(ending) = self.step_goodbye().await {
                break ending;
            }
            self.step_greeting().await;
            if self.send_tool_result().await || self.pass_news().await || self.ask_owed().await {
                continue;
            }
            // The next thing that is due by the clock: a level report, the greeting,
            // another try for the microphone — the last only while the microphone is
            // wanted and not held. (A deadline that has passed and is not acted on
            // above would make the timer fire at once, every time round: the loop
            // would never sleep.)
            let mut wake_at = self.next_level;
            if want_mic && self.mic_stream.is_none() {
                wake_at = wake_at.min(self.mic_retry);
            }
            if let Some(at) = self.greet_at.filter(|_| self.greet.is_some()) {
                wake_at = wake_at.min(at);
            }
            // A command first: during a flood of events (the rest of an answer that a tap
            // cut off arrives at network speed) the event is always ready, and the select
            // below would come to the commands only after it.
            let step = if let Ok(cmd) = self.cv.voice_cmds.try_receive() {
                Either4::Third(cmd)
            } else {
                let Self {
                    cv,
                    sh,
                    call,
                    captions,
                    speaker_rate,
                    mic_stream,
                    wired,
                    wire,
                    frame,
                    frame_fill,
                    frame_len,
                    ..
                } = &mut self;
                let event = async {
                    let event = call.next_event().await;
                    see(event, captions, *speaker_rate)
                };
                // The microphone's audio is taken on in whole frames of 20 ms. A stream
                // hands out what it has, and a platform's driver may have little at a
                // time: the Core2's comes in pieces of 5 ms, and every piece taken on by
                // itself went through this loop, the call's detectors and the session
                // on its own and stopped the session's reading to do so — 200 times a
                // second instead of 50, on the core that also reads the line. (Measured
                // on the board while the rest of a cut-off answer was read, 2026-12-10:
                // 240 ms of every second in the session for the microphone and 140 ms
                // in this loop, and the rest was read at 163 kB/s.)
                let mic_frame = async {
                    match mic_stream.as_mut() {
                        Some(stream) if *wired => stream.read_wire(wire).await.map(MicIn::Wire),
                        Some(stream) => loop {
                            match stream.read(&mut frame[*frame_fill..*frame_len]).await {
                                Ok(n) => {
                                    *frame_fill += n;
                                    if *frame_fill >= *frame_len {
                                        break Ok(MicIn::Samples(core::mem::take(frame_fill)));
                                    }
                                }
                                Err(e) => {
                                    *frame_fill = 0;
                                    break Err(e);
                                }
                            }
                        },
                        None => pending().await,
                    }
                };
                let tick = async {
                    select(Timer::at(wake_at), sh.notify.wait()).await;
                };
                select4(event, mic_frame, cv.voice_cmds.receive(), tick).await
            };
            let ended = match step {
                Either4::First(seen) => self.on_event(seen).await,
                Either4::Second(Ok(got)) => self.on_mic(got).await,
                Either4::Second(Err(e)) => {
                    self.on_mic_lost(e);
                    None
                }
                Either4::Third(cmd) => self.on_cmd(cmd).await,
                Either4::Fourth(()) => self.on_tick().await,
            };
            if let Some(ending) = ended {
                break ending;
            }
            self.report_level(ready).await;
        };
        self.finish(ending).await
    }

    /// The phase on screen.
    async fn show_phase(&mut self) {
        // While the rest of an answer that the user cut off is still coming in, the call is
        // not listening yet, whatever the turn says: what is said now is sent, but its answer
        // waits behind that rest. Nor while a tool runs whose answer the bot is to speak.
        let tool_busy =
            (self.sh.working.get() || self.owed.is_some() || !self.sh.results.borrow().is_empty())
                && self.call.turn_state() != TurnState::UserSpeaking;
        let want = if self.phase == CallPhase::Listening && (self.call.catching_up() || tool_busy) {
            CallPhase::Thinking
        } else {
            self.phase
        };
        if want != self.shown {
            self.shown = want;
            self.cv.call_ui(self.shown, self.muted).await;
        }
    }

    /// The leases: the microphone when it is wanted (half duplex: only while the bot does not
    /// have the turn and the speaker side has let go). Whether it is wanted.
    async fn step_leases(&mut self) -> bool {
        let ready = self.ready_at.is_some();
        let want_mic = ready && !(self.half && (self.bot_turn || self.sh.speaker_claimed.get()));
        if !want_mic && self.mic_stream.take().is_some() {
            self.sh.mic_claimed.set(false);
            self.sh.notify.notify();
        }
        if want_mic && self.mic_stream.is_none() && Instant::now() >= self.mic_retry {
            self.sh.mic_claimed.set(true);
            match with_timeout(Duration::from_secs(1), self.mic.acquire(self.mic_rate)).await {
                Ok(Ok(stream)) => {
                    let mut stream = stream;
                    // (what is sent is decided by the samples on boards whose
                    // microphone stays open while the bot speaks: those calls work
                    // on the samples themselves)
                    self.wired = self.half && stream.wire(!self.wire_asked);
                    self.wire_asked = true;
                    self.mic_stream = Some(stream);
                    self.mic_opened = true;
                    grokvoice::turnlog::note(grokvoice::turnlog::What::MicOpen, 0, 0);
                    self.front.reopened();
                    self.frame_fill = 0;
                }
                _ => {
                    self.sh.mic_claimed.set(false);
                    self.sh.notify.notify();
                    self.mic_retry = Instant::now() + Duration::from_millis(40);
                }
            }
        }
        want_mic
    }

    /// The bot ended the call: once its response is over and its good-bye has been heard (the
    /// speaker's own queue too), or the caller speaks, or it takes too long, the line is closed
    /// here — as the caller's hang-up would close it.
    async fn step_goodbye(&mut self) -> Option<Ending> {
        if let Some(deadline) = self.ending {
            let heard = !self.call.response_active()
                && self.playout.with(|p| p.is_idle())
                && !(self.half && self.bot_turn)
                && (!self.sh.speaker_claimed.get() || self.sh.drained.get());
            let caller = self.call.turn_state() == TurnState::UserSpeaking;
            let late = Instant::now() >= deadline;
            if heard || caller || late {
                log::info!(
                    "convo: the bot's good-bye is over{}: hanging up",
                    if heard {
                        ""
                    } else if caller {
                        " (the caller speaks)"
                    } else {
                        " (time is up)"
                    }
                );
                self.call.hang_up().await;
                return Some((CallEnd::ByBot, None, None, true));
            }
        }
        None
    }

    /// The caller has not spoken: after the grace period the bot is asked to greet. The wait is
    /// held (and afterwards starts again as a whole) while the server hears sound, while the
    /// microphone still holds speech from before the call, and until the microphone could be
    /// opened at all.
    async fn step_greeting(&mut self) {
        let ready = self.ready_at.is_some();
        if let Some(plan) = self.greet.filter(|_| ready) {
            let held = self.caller_sound
                || !self.mic_opened
                || self.mic_stream.as_ref().is_some_and(|s| s.speech_pending());
            let now = Instant::now();
            match self.greet_at {
                _ if held => self.greet_at = None,
                None => self.greet_at = Some(now + plan.grace),
                Some(at) if now >= at => {
                    self.greet = None;
                    log::info!("convo: the caller is silent: asking the bot to greet");
                    if let Err(e) = self.call.request_response(plan.direction.as_deref()).await {
                        log::info!("convo: the greeting was not asked for: {e}");
                    }
                }
                Some(_) => {}
            }
        }
    }

    /// A tool result goes back into the call. Whether one did.
    async fn send_tool_result(&mut self) -> bool {
        let result = self.sh.results.borrow_mut().pop_front();
        if let Some(reply) = result {
            let mut sent = self
                .call
                .send_tool_result(&reply.call_id, &reply.output)
                .await;
            if sent == Err(CallError::BufferTooSmall) {
                log::warn!(
                        "convo: a tool result of {} bytes does not fit into the call: the model is told",
                        reply.output.len()
                    );
                let refusal =
                    harness::error_output("the result is too large to pass into the call");
                sent = self.call.send_tool_result(&reply.call_id, &refusal).await;
            }
            match (sent, reply.speak) {
                (Err(e), _) => log::info!("convo: the tool result was not sent: {e}"),
                (Ok(()), Speak::No) => {}
                (Ok(()), speak) => {
                    let instructions = match speak {
                        Speak::With(text) => Some(text),
                        _ => None,
                    };
                    // (results that come together are answered together)
                    match &mut self.owed {
                        Some(o) => {
                            if o.instructions.is_none() {
                                o.instructions = instructions;
                            }
                        }
                        None => {
                            self.owed = Some(Owed {
                                since: self.call.responses_begun(),
                                instructions,
                            })
                        }
                    }
                }
            }
            return true;
        }
        false
    }

    /// What handed-on work came to: news for the model, which the service speaks when it sees
    /// fit (no `response.create` of ours). Whether some went in.
    async fn pass_news(&mut self) -> bool {
        let news = self.sh.news.borrow_mut().pop_front();
        if let Some(text) = news {
            let id = alloc::format!(
                "seeded-nudge-{}",
                grokclient::session::uuid_v4(self.cv.session.rng())
            );
            let at = self.cv.now_ms().unwrap_or(0);
            match self
                .call
                .send_async_update(&id, harness::WORK_LANDED, &text, at)
                .await
            {
                Ok(()) => self.news_owed = true,
                Err(e) => log::info!("convo: the news was not passed into the call: {e}"),
            }
            return true;
        }
        false
    }

    /// The spoken answer owed after tool output: once the response that called the tool is over
    /// and the line is free — unless the service began a response since, which carries the
    /// result. Whether it was asked for.
    async fn ask_owed(&mut self) -> bool {
        if let Some(o) = self.owed.as_ref().filter(|_| self.ending.is_none()) {
            if self.call.responses_begun() != o.since {
                log::info!("convo: a response began after the tool output: no request of ours");
                self.owed = None;
            } else if self.call.line_free() {
                let o = self.owed.take().expect("checked");
                if let Err(e) = self.call.request_response(o.instructions.as_deref()).await {
                    log::info!("convo: the answer to the tool output was not asked for: {e}");
                }
                return true;
            }
        }
        false
    }

    /// An event of the session.
    async fn on_event(&mut self, seen: Seen) -> Option<Ending> {
        if !self.audio_seen && self.captions.answer_began.is_some() {
            self.audio_seen = true;
            log::info!("convo: call: first audio at {} ms", self.since());
        }
        let now_ms = self.cv.now_ms().unwrap_or(0);
        match seen {
            Seen::Nothing => {}
            Seen::Ready => {
                log::info!("convo: call: ready at {} ms", self.since());
                self.ready_at = Some(Instant::now());
                self.recorder = Some(CallRecorder::new(now_ms, 96));
                self.phase = CallPhase::Listening;
                if !self.half {
                    self.sh.want_speaker.set(true);
                    self.sh.notify.notify();
                }
            }
            Seen::Turn(state) => {
                if let Some(recorder) = &mut self.recorder {
                    recorder.turn(now_ms, state);
                }
                if self.bot_turn && state != TurnState::BotSpeaking {
                    // (how the service delivered the answer, and whether the
                    // playout ever waited for it)
                    let began = self.captions.answer_began.take();
                    let ended = self.captions.answer_ended.take();
                    let samples = core::mem::take(&mut self.captions.answer_samples);
                    let behind = core::mem::take(&mut self.captions.answer_behind);
                    log::info!(
                            "call: the answer: {} ms of speech arrived within {} ms (at worst {} ms behind the clock), played out {} ms after its first audio; the playout ran dry {} times so far",
                            u64::from(samples) * 1000 / u64::from(self.speaker_rate),
                            began.zip(ended).map_or(0, |(b, e)| (e - b).as_millis()),
                            u64::from(behind) * 1000 / u64::from(self.speaker_rate),
                            began.map_or(0, |b| b.elapsed().as_millis()),
                            self.playout.with(|p| p.underruns())
                        );
                }
                log::info!("call: {state:?}");
                self.bot_turn = state == TurnState::BotSpeaking;
                if self.bot_turn {
                    self.news_owed = false;
                    self.receipt_owed = false;
                }
                // `UserSpeaking` is the server's `speech_started`, the
                // state after it its `speech_stopped`.
                self.caller_sound = state == TurnState::UserSpeaking;
                if self.bot_turn {
                    self.greet = None;
                }
                self.captions.user_spoke_last |= state == TurnState::UserSpeaking;
                self.captions.user_spoke_last &= !self.bot_turn;
                if self.half {
                    self.sh.want_speaker.set(self.bot_turn);
                    self.sh.notify.notify();
                }
                let next = match state {
                    TurnState::Idle => self.phase,
                    TurnState::Listening | TurnState::UserSpeaking => CallPhase::Listening,
                    TurnState::Thinking => CallPhase::Thinking,
                    TurnState::BotSpeaking => CallPhase::Speaking,
                };
                self.phase = next;
                self.unheard_ms = 0;
            }
            Seen::BotCaption => {
                self.greet = None;
                self.unheard_ms = 0;
                self.cv
                    .ui(Model::Caption(Caption {
                        who: Speaker::Bot,
                        text: self.captions.bot.clone(),
                    }))
                    .await
            }
            Seen::UserCaption(recognised) => {
                self.unheard_ms = 0;
                if recognised {
                    // A caller turn: the bot answers it, no greeting.
                    self.greet = None;
                }
                self.cv
                    .ui(Model::Caption(Caption {
                        who: Speaker::User,
                        text: self.captions.user.clone(),
                    }))
                    .await
            }
            Seen::Interrupted => {
                if let Some(recorder) = &mut self.recorder {
                    recorder.interrupted(now_ms);
                }
                self.sh.flush.set(true);
                self.sh.notify.notify();
                self.cv.ui(Model::CallCut).await
            }
            Seen::Tool(mut tool) => {
                self.greet = None;
                tool.line = Line {
                    they_just_talked: self.captions.user_spoke_last,
                    already_spoke_this_turn: self
                        .recorder
                        .as_ref()
                        .is_some_and(CallRecorder::agent_spoke_this_turn),
                    news_owed: self.news_owed,
                    receipt_owed: self.receipt_owed,
                };
                let refuse = |tool: ToolCall, why: &str| Reply {
                    call_id: tool.call_id,
                    output: harness::error_output(why),
                    speak: Speak::Plain,
                };
                let full = self.sh.jobs.borrow().len() >= JOBS_MAX;
                let reply = if self.ending.is_some() {
                    log::info!("convo: {} called while the call ends: ignored", tool.name);
                    None
                } else if tool.truncated {
                    log::warn!(
                        "convo: the arguments of {} were cut at {} bytes: refused",
                        tool.name,
                        tool.arguments.len()
                    );
                    Some(refuse(tool, "the arguments were cut off: too long for this device, say it in fewer words"))
                } else if tool.name == harness::END_THE_CALL && self.offers_end {
                    // Once: the harness hears of it, nothing goes back, and the
                    // line is closed after the good-bye.
                    log::info!("convo: the bot ends the call");
                    self.ending = Some(Instant::now() + GOODBYE);
                    self.owed = None;
                    self.sh.drained.set(false);
                    self.sh.drain.set(true);
                    self.sh.notice.set(Notice::Queued);
                    self.sh.jobs.borrow_mut().push_front(Job::Notice(tool));
                    None
                } else if full {
                    log::warn!(
                        "convo: {JOBS_MAX} tool calls wait already: {} is refused",
                        tool.name
                    );
                    Some(refuse(
                        tool,
                        "too many tool calls at once; try again in a moment",
                    ))
                } else if tool.name == harness::SEND_TASK && self.app_run {
                    match harness::task_request(&tool.arguments) {
                        Err(why) => Some(refuse(tool, why)),
                        Ok(request) => {
                            // The receipt closes the call at once; it is spoken
                            // unless the bot spoke in this response already.
                            let spoke = self.call.spoke_this_response();
                            self.receipt_owed |= !spoke;
                            let mut line = tool.line;
                            line.receipt_owed = self.receipt_owed;
                            self.sh
                                .jobs
                                .borrow_mut()
                                .push_back(Job::Relay { request, line });
                            Some(Reply {
                                call_id: tool.call_id,
                                output: self.receipt.0.clone(),
                                speak: match (&self.receipt.1, spoke) {
                                    (_, true) => Speak::No,
                                    (Some(text), false) => Speak::With(text.clone()),
                                    (None, false) => Speak::Plain,
                                },
                            })
                        }
                    }
                } else {
                    if tool.name == harness::END_THE_CALL {
                        log::warn!(
                            "convo: the bot called end_the_call, which this call does not offer"
                        );
                    }
                    self.sh.jobs.borrow_mut().push_back(Job::Tool(tool));
                    None
                };
                if let Some(reply) = reply {
                    self.sh.results.borrow_mut().push_back(reply);
                }
                self.sh.notify.notify();
            }
            Seen::Ended(reason) => {
                let (end, toast) = match reason {
                    EndReason::HungUp => (CallEnd::Normal, None),
                    EndReason::BotEnded => (CallEnd::ByBot, None),
                    EndReason::Refused => (CallEnd::Refused, None),
                    EndReason::ConcurrentSession => {
                        (CallEnd::Refused, Some("Another call is already active"))
                    }
                    EndReason::MinuteLimit => (CallEnd::Limit, None),
                    EndReason::Closed if self.captions.last_error == "usage_exhausted" => {
                        (CallEnd::Limit, None)
                    }
                    EndReason::Closed => (CallEnd::Normal, None),
                    EndReason::Dropped => (CallEnd::Lost, None),
                };
                return Some((end, toast, None, false));
            }
        }
        None
    }

    /// A frame of the microphone.
    async fn on_mic(&mut self, got: MicIn) -> Option<Ending> {
        let (n, sent, speech) = match got {
            MicIn::Samples(n) => {
                self.front.filter(&mut self.frame[..n]);
                self.meter.update(&self.frame[..n]);
                self.front.hear(&self.frame[..n]);
                // (what the call's detector hears goes with the frame: the
                // end of a turn that the server does not find)
                self.call.caller_heard(
                    self.front.speech() && !self.muted,
                    self.front.active() && !self.muted,
                    audiokit::level::rms(&self.frame[..n]),
                );
                let sent = self.call.push_mic(&self.frame[..n]).await;
                (n, sent, self.front.speech())
            }
            // (the same, done by the stream: `callaudio::MicPath`)
            MicIn::Wire(f) => {
                self.meter
                    .update_measured(f.samples as usize, f.peak, f.rms);
                self.call
                    .caller_heard(f.speech && !self.muted, f.active && !self.muted, f.rms);
                let chars = &self.wire[..(f.chars as usize).min(self.wire.len())];
                let sent = self
                    .call
                    .push_mic_wire(chars, f.wire_samples as usize)
                    .await;
                (f.samples as usize, sent, f.speech)
            }
        };
        match sent {
            Ok(()) | Err(CallError::Ended) => {}
            Err(e) => log::debug!("convo: microphone audio not sent: {e}"),
        }
        // The caller speaks, it is the caller's turn, and the service says nothing about it —
        // no "speech started", no transcript, no answer: for whatever reason, this call does
        // not hear. It must not look as if it did.
        if speech && self.phase == CallPhase::Listening && !self.caller_sound && !self.muted {
            self.unheard_ms += n as u32 * 1000 / self.mic_rate.max(1);
        }
        if self.unheard_ms >= UNHEARD_MS {
            log::warn!(
                "convo: {} ms of the caller's speech and no sign of it from the service: the call ends",
                self.unheard_ms
            );
            self.call.hang_up().await;
            return Some((
                CallEnd::Lost,
                Some("The bot does not hear you"),
                None,
                false,
            ));
        }
        None
    }

    /// The lease was lost: ask again.
    fn on_mic_lost(&mut self, e: AudioError) {
        log::info!("convo: the microphone was lost during the call: {e:?}");
        grokvoice::turnlog::note(grokvoice::turnlog::What::MicLost, 0, 0);
        self.mic_stream = None;
        self.sh.mic_claimed.set(false);
        self.sh.notify.notify();
        self.mic_retry = Instant::now() + Duration::from_millis(100);
    }

    /// A command from the screen.
    async fn on_cmd(&mut self, cmd: VoiceCmd) -> Option<Ending> {
        match cmd {
            VoiceCmd::CallInterrupt => {
                // (the cut at once; the cancel goes out with the next event's
                // writing or before the next microphone audio)
                if let Err(e) = self.call.interrupt_local() {
                    log::debug!("convo: interrupt: {e}");
                }
            }
            VoiceCmd::CallMute(on) => {
                self.muted = on;
                if let Err(e) = self.call.mute(on).await {
                    log::debug!("convo: mute: {e}");
                }
                self.cv.call_ui(self.shown, self.muted).await;
            }
            VoiceCmd::CallHangUp => {
                self.call.hang_up().await;
                return Some((CallEnd::Normal, None, None, true));
            }
            VoiceCmd::CallAbort => {
                self.call.hang_up().await;
                self.aborted = true;
                return Some((CallEnd::Normal, None, None, false));
            }
            cmd @ VoiceCmd::DictateStart => {
                // The call screen was left without a hang-up.
                self.call.hang_up().await;
                return Some((CallEnd::Normal, None, Some(cmd), true));
            }
            _ => {}
        }
        None
    }

    /// The clock, or news from the other sides.
    async fn on_tick(&mut self) -> Option<Ending> {
        if !self.cv.online.get() {
            // The network is gone: no point in waiting for the watchdog.
            self.call.hang_up().await;
            return Some((CallEnd::Lost, None, None, false));
        }
        None
    }

    /// The level meters and the audio state, when due.
    async fn report_level(&mut self, ready: bool) {
        if Instant::now() >= self.next_level {
            self.next_level = Instant::now() + self.cv.cfg.level_period;
            let mic_level = if self.mic_stream.is_some() && !self.muted {
                level_pct(self.meter.rms())
            } else {
                self.meter.reset();
                0
            };
            let speaker_level = if self.sh.speaker_claimed.get() {
                level_pct(self.playout.with(|p| p.level()))
            } else {
                0
            };
            self.cv.p.out().level(mic_level, speaker_level);
            let state = if !ready {
                AudioState::Idle
            } else if self.bot_turn {
                AudioState::Playing
            } else {
                AudioState::Recording
            };
            if state != self.audio_state {
                self.audio_state = state;
                self.cv.service(ServiceEvent::Audio(state)).await;
            }
        }
    }

    /// The call is over here: the harness's notice of an `end_the_call`, and the record and
    /// the farewell for afterwards.
    async fn finish(mut self, (end, toast, carried, by_caller): Ending) -> Outcome {
        self.mic_stream = None;
        let (cv, agent_id, call_id_ref) = (self.cv, self.agent_id, self.call_id_ref);
        // The harness's notice of an `end_the_call` (best effort, once): not yet on its
        // way, it goes after the call; on its way, it gets a moment.
        let mut notice = None;
        match self.sh.notice.get() {
            Notice::Queued => {
                let mut jobs = self.sh.jobs.borrow_mut();
                if let Some(at) = jobs.iter().position(|j| matches!(j, Job::Notice(_))) {
                    if let Some(Job::Notice(job)) = jobs.remove(at) {
                        notice = Some(harness::tool_request(
                            agent_id,
                            call_id_ref,
                            &job.name,
                            &job.arguments,
                            job.line,
                        ));
                    }
                }
            }
            Notice::Sent => {
                let done = || (self.sh.notice.get() == Notice::Done).then_some(());
                let _ = with_timeout(NOTICE_WAIT, self.sh.notify.until(done)).await;
            }
            Notice::None | Notice::Done => {}
        }
        let aborted = self.aborted;
        let connected = self
            .ready_at
            .filter(|_| !aborted)
            .map(|at| at.elapsed().as_millis());
        let after = self
            .recorder
            .take()
            .filter(|_| self.app_run && cv.cfg.call.record && !aborted)
            .map(|recorder| {
                let ended = cv.now_ms().unwrap_or(0);
                let ending = match end {
                    _ if by_caller => "caller",
                    CallEnd::ByBot => "agent",
                    CallEnd::Lost => "dropped",
                    _ => "ended",
                };
                (
                    recorder.request(agent_id, call_id_ref, ended, ending),
                    by_caller.then(|| {
                        harness::farewell_request(
                            agent_id,
                            call_id_ref,
                            recorder.agent_spoke_this_turn(),
                        )
                    }),
                )
            });
        Outcome {
            end,
            toast,
            carried,
            connected,
            after,
            notice,
        }
    }
}

/// Reads an event of the call into owned state (captions are accumulated here, so that
/// nothing borrowed from the session has to leave the `select`).
fn see(event: CallEvent<'_>, captions: &mut Captions, rate: u32) -> Seen {
    match event {
        CallEvent::Ready => Seen::Ready,
        CallEvent::BotAudio { samples } => {
            let now = Instant::now();
            let began = *captions.answer_began.get_or_insert(now);
            let due = (now - began).as_millis() as u32 * (rate / 1000);
            captions.answer_behind = captions
                .answer_behind
                .max(due.saturating_sub(captions.answer_samples));
            captions.answer_samples += samples as u32;
            captions.answer_ended = Some(now);
            Seen::Nothing
        }
        CallEvent::BotTranscriptDelta(text) => {
            if core::mem::take(&mut captions.bot_done) {
                captions.bot.clear();
            }
            captions.bot.push_str(text);
            keep_tail(&mut captions.bot, CAPTION_BYTES);
            Seen::BotCaption
        }
        CallEvent::BotTranscriptDone => {
            captions.bot_done = true;
            Seen::Nothing
        }
        CallEvent::UserTranscript { text, is_final } => {
            captions.user.clear();
            captions.user.push_str(text);
            keep_tail(&mut captions.user, CAPTION_BYTES);
            Seen::UserCaption(is_final)
        }
        CallEvent::TurnState(state) => Seen::Turn(state),
        CallEvent::Interrupted(_) => {
            captions.bot_done = true;
            Seen::Interrupted
        }
        CallEvent::ToolCall {
            call_id,
            name,
            arguments,
            truncated,
        } => Seen::Tool(ToolCall {
            call_id: call_id.into(),
            name: name.into(),
            arguments: arguments.into(),
            truncated,
            line: Line::default(),
        }),
        CallEvent::Error { code, message } => {
            log::info!("convo: the call reports an error: {code}: {message}");
            captions.last_error.clear();
            captions.last_error.push_str(code);
            Seen::Nothing
        }
        CallEvent::Ended {
            reason,
            code,
            detail,
        } => {
            log::info!("convo: the call ended: {reason:?} (close code {code}, {detail:?})");
            Seen::Ended(reason)
        }
    }
}

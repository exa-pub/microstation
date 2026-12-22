//! "Hey Grok" on the cloud side (see `crate::wake` and `callaudio::preroll` for the whole picture).
//!
//! * **Call**: the call's set-up and the speech service's confirmation of the phrase start at
//!   once, side by side, under a cancellable "Calling …" card. When the line is up *and* the
//!   phrase is confirmed, what the user said meanwhile goes out first (at a pause), the live
//!   microphone follows without a gap, and the card gives way to the call screen with a buzz.
//!   Not the phrase → everything is withdrawn without a word.
//! * **Message**: what follows the phrase is recorded until the user stops; phrase and
//!   utterance go to the speech service as one recording; the text behind the phrase is sent
//!   to the main bot, whose replies are spoken (all of them, as they come: `super::speech`).
//! * The shell's `call` command (the bot calls its user) goes through the same card.
//! * **Push-to-talk** (a key held on the e-paper board's Home, `Action::TalkStart` …
//!   `TalkEnd`): the message path without the phrase. What is said while the key is held is
//!   recorded, recognised and sent to the main bot; its replies are spoken. `Model::Talk` tells
//!   the frontend where the exchange is: `Answering` from the first reply until the replies
//!   end (the bot may say more), then `Answered`.

use alloc::string::String;

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::sync::Arc;

use convo::{AudioIn, MicStream};
use embassy_futures::select::{select, select3, select4, Either, Either3, Either4};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use grokclient::http::Connector;
use grokclient::session::{Session, TokenStore};
use grokvoice::dictation::{DictationConfig, DictationPath};
use uimodel::{Action, Model, TalkFail, TalkModel, ToastKind};

use super::chat::{Mic, VoiceNet};
use super::{TalkKey, TalkState, Voice};
use crate::hub::{AudioOwner, ChatPort};
use crate::ui_port::UiPort;
use crate::platform::Platform;
use callaudio::preroll::{self, PreRoll};
use crate::wake::{is_wake_phrase, strip_wake_phrase, WakeEvent, CLOUD_CONFIRM};
use crate::AudioCmd;

/// The speech service's verdict on the phrase is waited for this long; without one the call
/// goes ahead (the user can still cancel).
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(8);
/// A call that is neither up nor over after this long is given up.
const SETUP_TIMEOUT: Duration = Duration::from_secs(60);
/// The speech service gets this long for a message.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(20);
/// Silence kept behind the last word of a message.
const MESSAGE_TAIL_MS: u32 = 300;
/// Push-to-talk records at most this long (the frontend sends at its 20 s first).
const TALK_MAX: Duration = Duration::from_secs(21);
/// Less recording than this is nothing (the frontend drops holds shorter than 1 s).
const TALK_MIN_SAMPLES: usize = preroll::RATE as usize * 3 / 10;


/// Send speech (16 kHz mono, given in pieces that follow each other) to the speech-to-text
/// service as one recording and return what it heard. The unary call (`TranscribeAudio` with
/// a WAV body over HTTP/1.1): it is what production serves word for word, and it needs no
/// HTTP/2.
pub(super) async fn transcribe<C: Connector, T: TokenStore, N: grokvoice::Connector>(
    session: &Session<'_, C, T>,
    mut net: N,
    early: Option<N::Stream>,
    pieces: &[&[i16]],
) -> Result<String, ()> {
    let auth = convo::SessionAuth::new(session);
    auth.refresh().await.map_err(|e| {
        log::info!("wake: no session for the speech-to-text request: {e}");
    })?;
    let api = session.config().api_base.clone();
    let url = grokvoice::Url::parse(&api).ok_or(())?;
    let cfg = DictationConfig::new(url, DictationPath::Unary);
    let mut rx = alloc::vec![0u8; 1024];
    let mut tx = alloc::vec![0u8; 2048];
    grokvoice::dictation::transcribe_on(&mut net, early, &auth, &cfg, pieces, &mut rx, &mut tx)
        .await
        .map_err(|e| log::info!("wake: speech-to-text: {e}"))
}

/// Open the connection of a [`transcribe`] that will follow, while the user still speaks (the
/// handshake takes 0.7 to 0.9 s on the device). `None`: not now; `transcribe` connects itself.
async fn connect_ahead<C: Connector, T: TokenStore, N: grokvoice::Connector>(
    session: &Session<'_, C, T>,
    net: &mut N,
) -> Option<N::Stream> {
    let api = session.config().api_base.clone();
    let url = grokvoice::Url::parse(&api)?;
    let cfg = DictationConfig::new(url, DictationPath::Unary);
    grokvoice::dictation::connect_ahead(net, &cfg).await
}

/// What the shell's `call` command asks of the voice features.
pub(crate) enum CallRequest {
    /// Call a bot (by name; `None`: the main bot).
    Start(Option<String>),
    /// Hang up.
    End,
}

/// How the "Calling …" card ended.
enum CallOutcome {
    /// The line is up and the user is live.
    Live,
    /// The speech service did not hear the phrase.
    Rejected,
    /// The user cancelled.
    Cancelled,
    /// The call ended before it was live (refused, no network, ...).
    Over,
}

/// "Hey Grok", push-to-talk and the shell's `call` at work: the state and what they use.
pub(crate) struct Wake<'a, 's, P: Platform, C: Connector, T: TokenStore> {
    voice: &'a Voice<P>,
    ui: UiPort<'static>,
    session: &'a Session<'s, C, T>,
    chat: &'a dyn ChatPort,
    /// The microphone of the voice features (push-to-talk records through it).
    mic: &'a Mic<P>,
}

impl<'a, 's, P: Platform, C: Connector, T: TokenStore> Wake<'a, 's, P, C, T> {
    pub(crate) fn new(
        voice: &'a Voice<P>,
        session: &'a Session<'s, C, T>,
        chat: &'a dyn ChatPort,
        mic: &'a Mic<P>,
    ) -> Self {
        Self {
            voice,
            ui: UiPort::new(voice.hub.shared),
            session,
            chat,
            mic,
        }
    }
}

impl<P: Platform> Voice<P> {
    /// The frontend's push-to-talk actions (`TalkStart` / `TalkEnd` / `TalkCancel`).
    pub(super) fn talk_action(&self, chat: &dyn ChatPort, action: &Action) {
        match action {
            Action::TalkStart => {
                // (the replies to the exchange before end; the frontend has moved on)
                {
                    let mut talk = self.talk.borrow_mut();
                    if matches!(
                        *talk,
                        TalkState::Waiting { .. } | TalkState::Answering { .. }
                    ) {
                        *talk = TalkState::Idle;
                    }
                }
                super::speech::end_chain(self, chat, "push-to-talk");
                self.talk_keys.clear();
                self.talk_key(TalkKey::Start);
            }
            Action::TalkEnd => self.talk_key(TalkKey::End),
            Action::TalkCancel => {
                let state = self.talk.borrow().clone();
                match state {
                    // closed while the bot works on it, or the replies stopped: no more of
                    // them are spoken (they still land in the chat)
                    TalkState::Waiting { .. } => {
                        *self.talk.borrow_mut() = TalkState::Idle;
                        super::speech::end_chain(self, chat, "closed by the user");
                    }
                    TalkState::Answering { .. } => {
                        super::speech::end_chain(self, chat, "stopped by the user")
                    }
                    // (`Idle`: a recording just asked for may not have begun yet)
                    TalkState::Busy | TalkState::Idle => self.talk_key(TalkKey::Cancel),
                }
            }
            _ => {}
        }
    }

    fn talk_key(&self, key: TalkKey) {
        if self.talk_keys.try_send(key).is_err() {
            log::warn!("talk: key queue full");
        }
    }
}

impl<P: Platform, C: Connector, T: TokenStore> Wake<'_, '_, P, C, T> {
    /// May a call or a message be started right now?
    fn wake_possible(&self) -> bool {
        let view = self.voice.hub.view.borrow();
        view.account.is_some()
            && view.cloud == uimodel::CloudState::Online
            && view.audio == uimodel::AudioState::Idle
            && !self.voice.hub.in_call.get()
    }

    /// Turn detections into calls or messages, serve the shell's `call` and push-to-talk.
    /// Never returns.
    pub(crate) async fn wake_loop(&self) -> ! {
        let hub = &self.voice.hub;
        let voice = self.voice;
        loop {
            match select3(
                hub.shared.wake_events.receive(),
                voice.call_requests.receive(),
                voice.talk_keys.receive(),
            )
            .await
            {
                Either3::First(event) => self.on_wake(event).await,
                Either3::Second(request) => self.on_call_request(request).await,
                Either3::Third(TalkKey::Start) => while self.talk().await {},
                // (nothing records any more)
                Either3::Third(TalkKey::End | TalkKey::Cancel) => {}
            }
        }
    }

    /// End the recording behind the phrase and give the devices back.
    fn end_capture(&self) {
        self.voice.wake_speech.borrow_mut().take();
        let _ = self.voice.hub.shared.audio_cmd.try_send(AudioCmd::Stop);
        self.voice.hub.audio_release(AudioOwner::Voice);
    }

    async fn on_wake(&self, event: WakeEvent) {
        let hub = &self.voice.hub;
        let voice = self.voice;
        let WakeEvent {
            score,
            clip,
            speech,
        } = event;
        hub.wake_stats.borrow_mut().heard += 1;
        let target = voice.wake_target.borrow().clone();
        let (Some((bot, name)), true) = (target, self.wake_possible()) else {
            log::info!("wake: heard (score {score}), but nothing can be started now");
            hub.wake_stats.borrow_mut().ignored += 1;
            let _ = hub.shared.audio_cmd.try_send(AudioCmd::Stop);
            return;
        };
        // the recording that runs since the phrase is ours now
        if speech.is_closed() || !hub.audio_adopt_voice() {
            log::info!("wake: heard (score {score}), but the microphone went to somebody else");
            hub.wake_stats.borrow_mut().ignored += 1;
            return;
        }
        // (the radio is awake before the first connection for what was said is opened)
        hub.net_wanted_first().await;
        voice.wake_reply.reset();
        if hub.view.borrow().wake.message {
            self.wake_message(bot, name, &clip, &speech).await;
        } else {
            self.wake_call(bot, name, Some((&clip, speech))).await;
        }
    }

    /// Does the speech service hear the phrase in the clip? `None`: no verdict (not asked, no
    /// answer in time): the call goes ahead.
    async fn confirm(&self, clip: &[i16]) -> Option<bool> {
        let hub = &self.voice.hub;
        let voice = self.voice;
        if !CLOUD_CONFIRM {
            return None;
        }
        if !voice.wake_limiter.borrow_mut().allow(Instant::now()) {
            log::info!("wake: not confirmed by the speech service (rate limit)");
            hub.wake_stats.borrow_mut().unsent += 1;
            return None;
        }
        hub.wake_stats.borrow_mut().sent += 1;
        log::info!("wake: asking the speech service ({} samples)", clip.len());
        let heard = with_timeout(
            CONFIRM_TIMEOUT,
            transcribe(self.session, VoiceNet(hub.clone()), None, &[clip]),
        )
        .await;
        match heard {
            Ok(Ok(text)) if is_wake_phrase(&text) => {
                log::info!("wake: confirmed by the speech service");
                hub.wake_stats.borrow_mut().confirmed += 1;
                Some(true)
            }
            Ok(Ok(_)) => {
                // (what was heard instead is nobody's business: it is not logged)
                log::info!("wake: not the phrase, says the speech service");
                hub.wake_stats.borrow_mut().rejected += 1;
                Some(false)
            }
            _ => {
                log::info!("wake: no answer from the speech service: going ahead");
                hub.wake_stats.borrow_mut().unanswered += 1;
                None
            }
        }
    }

    /// "Calling <bot> …": set the call up, under a card the user can cancel, and hand it what
    /// was said meanwhile. `wake`: the phrase's clip and the recording behind it ("Hey
    /// Grok"); `None`: the bot asked for the call.
    async fn wake_call(
        &self,
        bot: u32,
        name: alloc::string::String,
        wake: Option<(&[i16], Arc<PreRoll>)>,
    ) {
        let hub = &self.voice.hub;
        let voice = self.voice;
        log::info!("wake: calling {name:?}");
        super::speech::end_chain(self.voice, self.chat, "a call");
        voice.wake_live.reset();
        voice.call_over.reset();
        voice.wake_buffered_ms.set(0);
        voice.wake_confirmed.set(wake.is_none().then_some(true));
        let clip = wake.as_ref().map(|(clip, _)| *clip);
        let speech = wake.map(|(_, speech)| speech);
        *voice.wake_speech.borrow_mut() = speech.clone();
        // (the UI refuses the card under "Restart to update?": that question waits)
        hub.upd.withdraw_for_voice(hub.shared);
        self.ui
            .model(Model::WakeCall(Some(uimodel::WakeCall {
                bot,
                name,
                seconds: 0,
                kind: uimodel::WakeAction::Call,
            })))
            .await;
        // set-up and confirmation side by side; the acknowledgement is the card and a buzz
        let _ = self.chat.action(Action::CallStart { bot, session: 0 });
        hub.nudge().await;
        let confirm = async {
            match clip {
                Some(clip) => self.confirm(clip).await,
                None => Some(true),
            }
        };
        let mut confirm = core::pin::pin!(confirm);
        let mut confirmed = clip.is_none();
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let outcome = loop {
            let verdict = async {
                if confirmed {
                    core::future::pending().await
                } else {
                    confirm.as_mut().await
                }
            };
            let step = select4(
                verdict,
                voice.wake_reply.wait(),
                voice.wake_live.wait(),
                select(voice.call_over.wait(), Timer::at(deadline)),
            )
            .await;
            match step {
                Either4::First(Some(false)) => break CallOutcome::Rejected,
                Either4::First(_) => {
                    // from here on the buffered speech may leave the station
                    confirmed = true;
                    voice.wake_confirmed.set(Some(true));
                    voice.wake_news.signal(());
                }
                Either4::Second(false) => break CallOutcome::Cancelled,
                Either4::Second(true) => {}
                Either4::Third(()) => break CallOutcome::Live,
                Either4::Fourth(_) => break CallOutcome::Over,
            }
        };
        match outcome {
            CallOutcome::Live => {
                let buffered = voice.wake_buffered_ms.get();
                log::info!("wake: the call is live");
                {
                    let mut stats = hub.wake_stats.borrow_mut();
                    stats.calls += 1;
                    stats.last_buffered_ms = buffered;
                }
                // "you are live": the call screen and a buzz — never a sound, the
                // microphone is open
                self.ui.model(Model::WakeProceed).await;
                hub.nudge().await;
            }
            CallOutcome::Rejected => {
                // nothing of what was said has left the station, and nothing is shown
                voice.wake_confirmed.set(Some(false));
                self.chat.abort_call();
                self.end_capture();
                self.ui.model(Model::WakeCall(None)).await;
            }
            CallOutcome::Cancelled => {
                log::info!("wake: cancelled by the user");
                hub.wake_stats.borrow_mut().cancelled += 1;
                self.chat.abort_call();
                self.end_capture();
            }
            CallOutcome::Over => {
                log::info!("wake: the call did not come about");
                self.chat.abort_call();
                self.end_capture();
                self.ui.model(Model::WakeCall(None)).await;
                self.ui
                    .toast(ToastKind::Error, "The call could not be set up")
                    .await;
            }
        }
        voice.wake_confirmed.set(None);
    }

    /// "Listening …": record until the user has finished, have phrase and utterance
    /// recognised as one recording, send what follows the phrase to the bot.
    async fn wake_message(
        &self,
        bot: u32,
        name: alloc::string::String,
        clip: &[i16],
        speech: &PreRoll,
    ) {
        let hub = &self.voice.hub;
        let voice = self.voice;
        log::info!("wake: a message for {name:?}");
        super::speech::end_chain(self.voice, self.chat, "a new message");
        hub.upd.withdraw_for_voice(hub.shared);
        self.ui
            .model(Model::WakeCall(Some(uimodel::WakeCall {
                bot,
                name,
                seconds: 0,
                kind: uimodel::WakeAction::Message,
            })))
            .await;
        hub.nudge().await;
        // until the user stops (`MESSAGE_END_MS` of silence), says nothing at all, or the cap
        let listen = async {
            while !speech.message_over() {
                let _ =
                    with_timeout(Duration::from_millis(200), hub.shared.preroll_fed.wait()).await;
            }
        };
        // (the request's connection is opened meanwhile; a cancelled message does not wait
        // for it)
        let mut net = VoiceNet(hub.clone());
        let (cancelled, early) = {
            let mut listen = core::pin::pin!(select(listen, voice.wake_reply.wait()));
            let mut connect = core::pin::pin!(connect_ahead(self.session, &mut net));
            let mut early = None;
            let mut connecting = true;
            let ended = loop {
                let connected = async {
                    if connecting {
                        connect.as_mut().await
                    } else {
                        core::future::pending().await
                    }
                };
                match select(listen.as_mut(), connected).await {
                    Either::First(ended) => break ended,
                    Either::Second(stream) => {
                        early = stream;
                        connecting = false;
                    }
                }
            };
            let cancelled = matches!(ended, Either::Second(false));
            if connecting && !cancelled {
                early = connect.await;
            }
            (cancelled, early)
        };
        // the utterance without the lead-in it shares with the clip
        let lead = (preroll::RATE * preroll::LEAD_IN_MS / 1000) as usize;
        let heard = speech.heard_speech();
        let mut said = speech.utterance(MESSAGE_TAIL_MS);
        said.drain(..lead.min(said.len()));
        self.end_capture();
        if cancelled {
            log::info!("wake: cancelled by the user");
            hub.wake_stats.borrow_mut().cancelled += 1;
            return;
        }
        if said.is_empty() {
            log::info!("wake: nothing was said behind the phrase");
            hub.wake_stats.borrow_mut().empty += 1;
            self.ui.model(Model::WakeCall(None)).await;
            self.ui.toast(ToastKind::Info, "Didn't catch that").await;
            return;
        }
        if !voice.wake_limiter.borrow_mut().allow(Instant::now()) {
            log::info!("wake: message not sent to the speech service (rate limit)");
            hub.wake_stats.borrow_mut().unsent += 1;
            self.ui.model(Model::WakeCall(None)).await;
            self.ui
                .toast(ToastKind::Info, "Try again in a moment")
                .await;
            return;
        }
        hub.wake_stats.borrow_mut().sent += 1;
        // One gain for the whole recording brings it to a normal level (the microphone has
        // none of its own, and the user may be across the room): the loudest sample to half
        // of full scale, at most 30 dB.
        let mut clip = clip.to_vec();
        let peak = clip
            .iter()
            .chain(said.iter())
            .map(|s| s.unsigned_abs())
            .max()
            .unwrap_or(0)
            .max(1);
        let gain_q12 = ((16_384 << 12) / i32::from(peak)).clamp(1 << 12, 32 << 12);
        audiokit::dynamics::gain_soft_clip(&mut clip, gain_q12);
        audiokit::dynamics::gain_soft_clip(&mut said, gain_q12);
        log::info!(
            "wake: asking the speech service (the phrase and {} ms behind it{}; peak {peak}, gain x{})",
            said.len() as u32 * 1000 / preroll::RATE,
            if heard {
                ""
            } else {
                ": no speech was detected there, the service decides"
            },
            gain_q12 >> 12
        );
        let pieces = [&clip[..], &said[..]];
        let request = with_timeout(
            MESSAGE_TIMEOUT,
            transcribe(self.session, net, early, &pieces),
        );
        let heard = match select(request, voice.wake_reply.wait()).await {
            Either::First(heard) => heard,
            Either::Second(_) => {
                log::info!("wake: cancelled by the user");
                hub.wake_stats.borrow_mut().cancelled += 1;
                return;
            }
        };
        let Ok(Ok(text)) = heard else {
            hub.wake_stats.borrow_mut().unanswered += 1;
            self.ui.model(Model::WakeCall(None)).await;
            self.ui
                .toast(ToastKind::Error, "The speech service did not answer")
                .await;
            return;
        };
        match strip_wake_phrase(&text) {
            // the recording does not begin with the phrase: a false alarm, withdrawn
            // without a word
            None => {
                log::info!("wake: not the phrase, says the speech service");
                hub.wake_stats.borrow_mut().rejected += 1;
                self.ui.model(Model::WakeCall(None)).await;
            }
            Some("") => {
                log::info!("wake: the phrase and nothing else");
                {
                    let mut stats = hub.wake_stats.borrow_mut();
                    stats.confirmed += 1;
                    stats.empty += 1;
                }
                self.ui.model(Model::WakeCall(None)).await;
                self.ui.toast(ToastKind::Info, "Didn't catch that").await;
            }
            Some(message) => {
                log::info!("wake: a message of {} bytes for the bot", message.len());
                {
                    let mut stats = hub.wake_stats.borrow_mut();
                    stats.confirmed += 1;
                    stats.messages += 1;
                }
                super::speech::start_chain(self.voice, self.chat, bot);
                self.chat.send_voice(bot, message.into());
                self.ui.model(Model::WakeProceed).await;
            }
        }
    }

    // ------------------------------------------------------------------------ push-to-talk

    /// Push-to-talk: record until `TalkEnd` (or the cap), recognise, send to the main bot. Its
    /// replies are spoken ([`spoken_reply`]). `TalkCancel` drops it on the way. True: so did
    /// another `TalkStart`, which is to be served now.
    async fn talk(&self) -> bool {
        let hub = &self.voice.hub;
        let voice = self.voice;
        let fail = async |why: TalkFail| {
            *voice.talk.borrow_mut() = TalkState::Idle;
            self.ui
                .model(Model::Talk(Some(TalkModel::Failed(why))))
                .await;
            false
        };
        let online = {
            let view = hub.view.borrow();
            view.account.is_some() && view.cloud == uimodel::CloudState::Online
        };
        let target = voice.wake_target.borrow().clone();
        let Some((bot, name)) = target.filter(|_| online && !hub.in_call.get()) else {
            log::info!("talk: nothing can be sent now (offline, signed out or in a call)");
            return fail(TalkFail::Offline).await;
        };
        *voice.talk.borrow_mut() = TalkState::Busy;
        // (a reply still being spoken gives way: the microphone is the voice features')
        let mut lease = match self.mic.acquire(preroll::RATE).await {
            Ok(lease) => lease,
            Err(e) => {
                log::warn!("talk: no microphone: {e:?}");
                return fail(TalkFail::NoSpeech).await;
            }
        };
        log::info!("talk: recording a message for {name:?}");
        // the cue: the LED (the glass follows 0.6 s later)
        hub.nudge().await;
        let mut pcm: alloc::vec::Vec<i16> = alloc::vec::Vec::new();
        let mut buf = [0i16; 320];
        let cap = Timer::after(TALK_MAX);
        let mut cap = core::pin::pin!(cap);
        let end = loop {
            match select3(lease.read(&mut buf), voice.talk_keys.receive(), cap.as_mut()).await {
                Either3::First(Ok(n)) => pcm.extend_from_slice(&buf[..n]),
                Either3::First(Err(e)) => {
                    log::warn!("talk: microphone: {e:?}");
                    break None;
                }
                Either3::Second(key) => break Some(key),
                Either3::Third(()) => break Some(TalkKey::End),
            }
        };
        drop(lease);
        let ms = pcm.len() as u32 * 1000 / preroll::RATE;
        match end {
            Some(TalkKey::End) if pcm.len() >= TALK_MIN_SAMPLES => {}
            Some(key @ (TalkKey::Cancel | TalkKey::Start)) => {
                log::info!("talk: cancelled by the user ({ms} ms recorded)");
                *voice.talk.borrow_mut() = TalkState::Idle;
                return key == TalkKey::Start;
            }
            _ => {
                log::info!("talk: nothing to send ({ms} ms recorded)");
                return fail(TalkFail::NoSpeech).await;
            }
        }
        self.ui
            .model(Model::Talk(Some(TalkModel::Recognising)))
            .await;
        // (the microphone's stream has its level already: `callaudio::uplink`)
        log::info!("talk: asking the speech service ({ms} ms)");
        let pieces = [&pcm[..]];
        let request = with_timeout(
            MESSAGE_TIMEOUT,
            transcribe(self.session, VoiceNet(hub.clone()), None, &pieces),
        );
        let stop = async {
            loop {
                // (released after the cap had ended the recording: nothing new)
                match voice.talk_keys.receive().await {
                    TalkKey::End => {}
                    key => break key,
                }
            }
        };
        let heard = match select(request, stop).await {
            Either::First(heard) => heard,
            Either::Second(key) => {
                log::info!("talk: cancelled by the user");
                *voice.talk.borrow_mut() = TalkState::Idle;
                return key == TalkKey::Start;
            }
        };
        let text = match heard {
            Ok(Ok(text)) => alloc::string::String::from(text.trim()),
            _ => {
                log::info!("talk: the speech service did not answer");
                return fail(TalkFail::Offline).await;
            }
        };
        if text.is_empty() {
            log::info!("talk: nothing was recognised");
            return fail(TalkFail::NoSpeech).await;
        }
        log::info!("talk: a message of {} bytes for the bot", text.len());
        super::speech::start_chain(self.voice, self.chat, bot);
        *voice.talk.borrow_mut() = TalkState::Waiting {
            bot,
            heard: text.clone(),
        };
        self.ui
            .model(Model::Talk(Some(TalkModel::Thinking {
                heard: text.clone(),
            })))
            .await;
        self.chat.send_voice(bot, text);
        false
    }

    // --------------------------------------------------------------------- the `call` command

    async fn on_call_request(&self, request: CallRequest) {
        let hub = &self.voice.hub;
        let voice = self.voice;
        let reply = |status: i32, text: &str| voice.call_reply.signal((status, text.into()));
        match request {
            CallRequest::End => {
                if hub.in_call.get() {
                    let _ = self.chat.action(Action::CallHangUp);
                    reply(0, "call: hanging up");
                } else {
                    reply(1, "call: no call is on");
                }
            }
            CallRequest::Start(wanted) => {
                let target = {
                    let bots = voice.bots.borrow();
                    match &wanted {
                        None => bots.first().cloned().ok_or_else(|| "no bot to call".into()),
                        Some(name) => bots
                            .iter()
                            .find(|(_, n)| n.eq_ignore_ascii_case(name))
                            .cloned()
                            .ok_or_else(|| {
                                let names: alloc::vec::Vec<&str> =
                                    bots.iter().map(|(_, n)| n.as_str()).collect();
                                alloc::format!("no bot named {name:?} (bots: {})", names.join(", "))
                            }),
                    }
                };
                let (bot, name) = match target {
                    Ok(t) => t,
                    Err(why) => return reply(1, &alloc::format!("call: {why}")),
                };
                if hub.in_call.get() {
                    return reply(1, "call: the station is in a call");
                }
                if !self.wake_possible() || !hub.audio_try_claim(AudioOwner::Voice) {
                    return reply(1, "call: the station is busy or not online");
                }
                voice.wake_reply.reset();
                reply(
                    0,
                    &alloc::format!("call: calling {name}; the user can cancel it on the station"),
                );
                self.wake_call(bot, name, None).await;
            }
        }
    }
}

/// `call [BOT]` / `call end`: the bot opens a voice call with its user (or ends it). The call
/// goes through the same card as one that "Hey Grok" started: the user sees who is calling
/// and can cancel. It answers at once; the call takes its course on the station.
pub(crate) struct CallCommand<P: Platform> {
    pub voice: Rc<Voice<P>>,
}

#[shell::async_trait(?Send)]
impl<P: Platform> shell::ExternalCommand for CallCommand<P> {
    fn name(&self) -> &str {
        "call"
    }

    fn help(&self) -> &str {
        "call [BOT]|end   voice call with the user: start (the main bot, or BOT) or hang up"
    }

    async fn run(&self, args: shell::ExtArgs<'_>) -> i32 {
        let request = match args.argv.get(1).map(alloc::string::String::as_str) {
            Some("-h" | "--help") => {
                let _ = args
                    .stdout
                    .write_all(b"usage: call [BOT]   start a voice call with the user\n       call end     hang up\n")
                    .await;
                return 0;
            }
            Some("end") => CallRequest::End,
            Some(_) => CallRequest::Start(Some(args.argv[1..].join(" "))),
            None => CallRequest::Start(None),
        };
        let voice = &self.voice;
        voice.call_reply.reset();
        if voice.call_requests.try_send(request).is_err() {
            let _ = args.stderr.write_all(b"call: busy\n").await;
            return 1;
        }
        let answer = with_timeout(Duration::from_secs(10), voice.call_reply.wait()).await;
        let (status, text) = answer.unwrap_or((1, "call: the station is busy".into()));
        let out = if status == 0 {
            args.stdout
        } else {
            args.stderr
        };
        let _ = out.write_all(text.as_bytes()).await;
        let _ = out.write_all(b"\n").await;
        status
    }
}

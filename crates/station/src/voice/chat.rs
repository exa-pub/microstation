//! `crates/convo` on the station: the platform it asks for (microphone and speaker through the
//! audio task on the other core, the way to the UI, the clock, the voice connector).
//!
//! ```text
//!   convo (this core)                                   audio task (UI core)
//!   MicLease::read  ◄── Shared::pcm_in  (128-sample blocks) ◄── microphone driver
//!   SpeakerLease::write ──► Shared::pcm_out ──────────────────► speaker driver
//!   acquire / drop  ──► Shared::audio_cmd (RecStart / RecStop, PlayStart / PlayDrain / PlayStop)
//! ```
//!
//! The two leases are the audio task's two streams. On a half-duplex board one of them runs at
//! a time, and the call's turn manager switches between them; on a full-duplex board a call
//! holds both. Who may have the devices at all (the shell's `rec` / `play`, a dictation, a
//! call) is settled by [`Hub::voice_claim`].

use alloc::rc::Rc;
use alloc::sync::Arc;

use convo::{
    AudioError, AudioIn, AudioOut, MicStream, Outbox, Output, ServiceEvent, SpeakerStream,
};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use uimodel::Model;

use super::Voice;
use crate::hub::{AudioOwner, Hub};
use crate::platform::{AudioDir, Endpoint, Net, NetError, Platform, Security};
use callaudio::preroll::{self, PreRoll};
use crate::{AudioCmd, PcmBlock, UiMsg};

const EMPTY: PcmBlock = PcmBlock {
    len: 0,
    data: [0; PcmBlock::CAP],
};

// ------------------------------------------------------------------------------ microphone

pub(crate) struct Mic<P: Platform> {
    pub hub: Rc<Hub<P>>,
    /// Where a call that "Hey Grok" started finds what was said behind the phrase.
    pub voice: Rc<Voice<P>>,
    /// The rates offered to the conversations (what the board's driver can do).
    pub rates: &'static [u32],
    /// The level control of what the conversations read (`callaudio::uplink`); it lives as long
    /// as the station, so that its noise estimate carries over from stream to stream.
    /// `None`: switched off (`CloudConfig::uplink_level`).
    pub uplink: Option<core::cell::RefCell<Option<callaudio::uplink::Uplink>>>,
}

pub(crate) struct MicLease<'m, P: Platform> {
    hub: &'m Hub<P>,
    uplink: Option<&'m core::cell::RefCell<Option<callaudio::uplink::Uplink>>>,
    rate: u32,
    /// Samples handed out (for the log line at the end).
    samples: u32,
    block: PcmBlock,
    pos: usize,
    /// The stream begins with what was said behind the wake phrase.
    pre: Option<Pre<'m, P>>,
    /// The audio task prepares a call's frames (`callaudio::wire`), and they are read here.
    wired: bool,
    /// The stream left the recording behind the wake phrase and is to go on as an ordinary
    /// one (full-duplex boards, see [`MicLease::read_raw`]).
    relive: bool,
}

/// The first microphone stream of a call that "Hey Grok" started: the audio task has been
/// recording since the phrase, and this stream reads that recording — the buffered speech
/// back to back, then what the microphone hears now, without a gap in between.
struct Pre<'m, P: Platform> {
    /// Where the phrase's confirmation and the hand-over are told.
    voice: &'m Voice<P>,
    speech: Arc<PreRoll>,
    /// When the stream was first asked for audio (the wait for a pause counts from here).
    asked: Option<Instant>,
    /// Reading has begun; samples of buffered speech still to hand out.
    left: Option<usize>,
}

impl<P: Platform> AudioIn for Mic<P> {
    type Stream<'m>
        = MicLease<'m, P>
    where
        Self: 'm;

    fn rates(&self) -> &[u32] {
        // what was said behind the wake phrase was recorded at the detector's rate
        if self.voice.wake_speech.borrow().is_some() && self.rates.contains(&preroll::RATE) {
            return &[preroll::RATE];
        }
        self.rates
    }

    async fn acquire(&self, rate: u32) -> Result<MicLease<'_, P>, AudioError> {
        let hub = &*self.hub;
        let voice = &*self.voice;
        if !hub.caps.audio.mic || !self.rates.contains(&rate) {
            return Err(AudioError::Unsupported);
        }
        // "Hey Grok" started this call: the audio task is recording already, for us
        let waiting = voice.wake_speech.borrow_mut().take();
        if let Some(speech) = waiting.filter(|s| !s.is_closed() && rate == preroll::RATE) {
            return Ok(MicLease {
                hub,
                uplink: self.uplink.as_ref(),
                rate,
                samples: 0,
                block: EMPTY,
                pos: 0,
                wired: false,
                relive: false,
                pre: Some(Pre {
                    voice,
                    speech,
                    asked: None,
                    left: None,
                }),
            });
        }
        if !hub.voice_claim(AudioDir::In).await {
            return Err(AudioError::Busy);
        }
        hub.voice_leases.set(hub.voice_leases.get() + 1);
        while hub.shared.pcm_in.try_receive().is_ok() {}
        hub.shared.audio_cmd.send(AudioCmd::RecStart { rate }).await;
        // (for a call that the bot started: its line is up)
        voice.wake_live.signal(());
        Ok(MicLease {
            hub,
            uplink: self.uplink.as_ref(),
            rate,
            samples: 0,
            block: EMPTY,
            pos: 0,
            wired: false,
            relive: false,
            pre: None,
        })
    }
}

impl<P: Platform> MicLease<'_, P> {
    /// Audio of a stream that began behind the wake phrase. Cancel-safe: every wait in here
    /// can be dropped and taken up again.
    async fn read_pre(&mut self, buf: &mut [i16]) -> Result<usize, AudioError> {
        let hub = self.hub;
        let Some(pre) = self.pre.as_mut() else {
            return Err(AudioError::Lost);
        };
        let voice = pre.voice;
        if pre.left.is_none() {
            // Nothing of it leaves the station before the service has heard the phrase
            // (a rejection ends the call: this stream is dropped while it waits here).
            while voice.wake_confirmed.get() != Some(true) {
                voice.wake_news.wait().await;
            }
            // The seam between buffered and live audio belongs into a pause: a seam inside
            // a word makes the service's caption repeat the word. Wait for one — but not
            // long, and not at all when the recording has stopped at its cap.
            let asked = *pre.asked.get_or_insert_with(Instant::now);
            while !(pre.speech.in_pause()
                || pre.speech.capped()
                || pre.speech.is_closed()
                || asked.elapsed() >= Duration::from_millis(preroll::PAUSE_WAIT_MS as u64))
            {
                Timer::after(Duration::from_millis(20)).await;
            }
            let plan = pre.speech.plan();
            log::info!(
                "wake: the line is up: {} ms of buffered speech first (waited {} ms for a pause{})",
                plan.speech as u32 * 1000 / preroll::RATE,
                asked.elapsed().as_millis(),
                if pre.speech.capped() {
                    ", the recording had stopped at its cap"
                } else {
                    ""
                }
            );
            voice.wake_buffered_ms
                .set(plan.speech as u32 * 1000 / preroll::RATE);
            pre.left = Some(plan.speech);
            if plan.speech == 0 {
                voice.wake_live.signal(());
            }
        }
        loop {
            let n = pre.speech.read(buf);
            if n > 0 {
                if let Some(left) = pre.left.filter(|l| *l > 0) {
                    let left = left.saturating_sub(n);
                    pre.left = Some(left);
                    if left == 0 {
                        // everything that was buffered is on its way: the user is live
                        voice.wake_live.signal(());
                    }
                }
                return Ok(n);
            }
            if pre.speech.is_closed() {
                return Err(AudioError::Lost);
            }
            hub.shared.preroll_fed.wait().await;
        }
    }
}

impl<P: Platform> MicStream for MicLease<'_, P> {
    async fn read(&mut self, buf: &mut [i16]) -> Result<usize, AudioError> {
        let n = self.read_raw(buf).await?;
        self.samples += n as u32;
        // what is sent on has a normal level, whatever the distance to the microphone
        let Some(uplink) = self.uplink else {
            return Ok(n);
        };
        let mut uplink = uplink.borrow_mut();
        if uplink.as_ref().is_none_or(|u| u.rate() != self.rate) {
            *uplink = Some(callaudio::uplink::Uplink::new(self.rate));
        }
        if let Some(uplink) = uplink.as_mut() {
            // (the level control wants blocks of 30 ms at most)
            for block in buf[..n].chunks_mut((self.rate / 50).max(1) as usize) {
                uplink.process(block);
            }
        }
        Ok(n)
    }

    fn raw(&mut self) {
        self.uplink = None;
    }

    fn wire(&mut self, new_call: bool) -> bool {
        // (speech from behind the wake phrase is in a recording of samples: that stream
        // stays as it is; and a frame is 20 ms of whole samples)
        if self.pre.is_some() || callaudio::MicPath::new(self.rate).is_none() {
            return false;
        }
        use callaudio::wire::{LEVEL, NEW, REOPENED};
        let mut flags = REOPENED;
        if new_call {
            flags |= NEW;
        }
        if self.uplink.is_some() {
            flags |= LEVEL;
        }
        self.hub.shared.mic_wire.start(flags);
        // (samples from before the switch)
        while self.hub.shared.pcm_in.try_receive().is_ok() {}
        self.pos = self.block.len as usize;
        self.wired = true;
        true
    }

    async fn read_wire(&mut self, out: &mut [u8]) -> Result<callaudio::WireFrame, AudioError> {
        let frame = self.hub.shared.mic_wire.pop(out).await;
        if frame.samples == 0 {
            return Err(AudioError::Lost);
        }
        self.samples += u32::from(frame.samples);
        Ok(frame)
    }

    fn speech_pending(&self) -> bool {
        // (also while the phrase is not confirmed yet: no greeting before that)
        self.pre
            .as_ref()
            .is_some_and(|pre| pre.left.is_none() || pre.speech.speech_pending())
    }
}

impl<P: Platform> MicLease<'_, P> {
    /// The microphone's samples as they are. Cancel-safe.
    async fn read_raw(&mut self, buf: &mut [i16]) -> Result<usize, AudioError> {
        let hub = self.hub;
        if let Some(pre) = &self.pre {
            // A full-duplex call wants its speaker while the microphone is still the wake
            // word's recording, which runs alone. Once what was buffered has been handed out
            // (the seam lies in the pause the plan waited for), the stream goes on as an
            // ordinary one. Half-duplex boards keep reading the recording to the end of the
            // turn, as before.
            if !(hub.caps.audio.full_duplex && pre.left == Some(0)) {
                return self.read_pre(buf).await;
            }
            self.pre = None;
            hub.voice_leases.set(hub.voice_leases.get() + 1);
            self.relive = true;
            if hub.shared.audio_cmd.try_send(AudioCmd::RecStop).is_err() {
                log::warn!("audio: stop request could not be queued");
            }
            log::info!("wake: the call's microphone goes on as a stream of its own");
        }
        if self.relive {
            if !hub.voice_claim(AudioDir::In).await {
                return Err(AudioError::Busy);
            }
            while hub.shared.pcm_in.try_receive().is_ok() {}
            hub.shared
                .audio_cmd
                .send(AudioCmd::RecStart { rate: self.rate })
                .await;
            self.relive = false;
        }
        if self.pos >= self.block.len as usize {
            // (cancel-safe: a block is either taken whole or not at all)
            let block = self.hub.shared.pcm_in.receive().await;
            if block.len == 0 {
                // the audio task's "the capture has ended"
                return Err(AudioError::Lost);
            }
            self.block = block;
            self.pos = 0;
        }
        let n = buf.len().min(self.block.len as usize - self.pos);
        buf[..n].copy_from_slice(&self.block.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl<P: Platform> Drop for MicLease<'_, P> {
    fn drop(&mut self) {
        // (what the listener got, for whoever wonders why it did not hear: a gain at its
        // limit and a low noise floor is a speaker who is far away or very quiet)
        if self.wired {
            self.hub.shared.mic_wire.stop();
            let (lost, gain, floor) = self.hub.shared.mic_wire.stats();
            log::info!(
                "mic: {} ms heard; uplink gain {gain} dB, noise floor {floor} (RMS){}",
                u64::from(self.samples) * 1000 / u64::from(self.rate.max(1)),
                if lost > 0 {
                    alloc::format!("; {lost} frames of 20 ms were not taken in time and are lost")
                } else {
                    alloc::string::String::new()
                }
            );
        } else if let Some(Some(uplink)) = self.uplink.map(|u| u.borrow()).as_deref() {
            log::info!(
                "mic: {} ms heard; uplink gain {} dB, noise floor {} (RMS)",
                u64::from(self.samples) * 1000 / u64::from(self.rate.max(1)),
                uplink.gain_db() as i32,
                uplink.noise_floor()
            );
        }
        // (a lease that read the recording behind the wake phrase held no stream of its own:
        // that recording is the wake word's, and ends with `RecStop` as a stream does)
        if self.pre.is_none() {
            self.hub.voice_leases.set(self.hub.voice_leases.get() - 1);
        }
        stop(self.hub, AudioCmd::RecStop);
    }
}

/// End one stream of the audio task for the conversations (a destructor cannot wait: if the
/// command queue is full right now, the task sees the request with its next block).
fn stop<P: Platform>(hub: &Hub<P>, cmd: AudioCmd) {
    if hub.shared.audio_cmd.try_send(cmd).is_err() {
        log::warn!("audio: stop request could not be queued");
    }
    hub.audio_release(AudioOwner::Voice);
}

// --------------------------------------------------------------------------------- speaker

pub(crate) struct Speaker<P: Platform> {
    pub hub: Rc<Hub<P>>,
    pub rates: &'static [u32],
}

pub(crate) struct SpeakerLease<'m, P: Platform> {
    hub: &'m Hub<P>,
    /// Until when what is written is dropped: after an interruption the playout still hands
    /// over the fade-out of the answer that was cut. The speaker has already stopped by then
    /// (its queue was emptied), so those few milliseconds would come out in front of the next
    /// answer.
    mute_until: Option<embassy_time::Instant>,
}

impl<P: Platform> AudioOut for Speaker<P> {
    type Stream<'m>
        = SpeakerLease<'m, P>
    where
        Self: 'm;

    fn rates(&self) -> &[u32] {
        self.rates
    }

    async fn acquire(&self, rate: u32) -> Result<SpeakerLease<'_, P>, AudioError> {
        let hub = &*self.hub;
        if !hub.caps.audio.speaker || !self.rates.contains(&rate) {
            return Err(AudioError::Unsupported);
        }
        if !hub.voice_claim(AudioDir::Out).await {
            return Err(AudioError::Busy);
        }
        hub.voice_leases.set(hub.voice_leases.get() + 1);
        while hub.shared.pcm_out.try_receive().is_ok() {}
        hub.shared.audio_done.reset();
        hub.shared
            .audio_cmd
            .send(AudioCmd::PlayStart { rate })
            .await;
        Ok(SpeakerLease {
            hub,
            mute_until: None,
        })
    }
}

impl<P: Platform> SpeakerStream for SpeakerLease<'_, P> {
    async fn write(&mut self, samples: &[i16]) -> Result<(), AudioError> {
        let shared = self.hub.shared;
        if let Some(until) = self.mute_until {
            if embassy_time::Instant::now() < until {
                return Ok(());
            }
            self.mute_until = None;
        }
        for chunk in samples.chunks(PcmBlock::CAP) {
            // the audio task reports a speaker that does not open (or fails) there
            if shared.audio_done.try_take() == Some(false) {
                return Err(AudioError::Lost);
            }
            let mut block = EMPTY;
            block.len = chunk.len() as u8;
            block.data[..chunk.len()].copy_from_slice(chunk);
            // waits while the queue is full: this paces the playback
            shared.pcm_out.send(block).await;
        }
        Ok(())
    }

    fn flush(&mut self) {
        // what has not reached the driver yet is dropped (an interruption)
        while self.hub.shared.pcm_out.try_receive().is_ok() {}
        self.mute_until = Some(embassy_time::Instant::now() + Duration::from_millis(60));
    }

    async fn drain(&mut self) {
        let shared = self.hub.shared;
        shared.audio_done.reset();
        shared.audio_cmd.send(AudioCmd::PlayDrain).await;
        let _ = with_timeout(Duration::from_secs(10), shared.audio_done.wait()).await;
    }
}

impl<P: Platform> Drop for SpeakerLease<'_, P> {
    fn drop(&mut self) {
        while self.hub.shared.pcm_out.try_receive().is_ok() {}
        self.hub.voice_leases.set(self.hub.voice_leases.get() - 1);
        stop(self.hub, AudioCmd::PlayStop);
    }
}

// ----------------------------------------------------------------------------- the way out

/// Outputs of the conversations: view models go to the UI task (moved, and on the firmware
/// re-allocated in internal RAM first), service events change what the station shows itself.
pub(crate) struct Out<P: Platform> {
    pub hub: Rc<Hub<P>>,
    pub voice: Rc<Voice<P>>,
}

impl<P: Platform> Outbox for Out<P> {
    fn try_send(&self, out: Output) -> Result<(), Output> {
        let shared = self.hub.shared;
        match out {
            Output::Ui(model) => {
                if shared.to_ui.is_full() {
                    return Err(Output::Ui(model));
                }
                self.ui(model);
            }
            Output::Service(event) => {
                // may add a model of its own: keep one place free for it
                if shared.to_ui.is_full() {
                    return Err(Output::Service(event));
                }
                self.service(event);
            }
        }
        Ok(())
    }

    async fn ready(&self) {
        while self.hub.shared.to_ui.is_full() {
            Timer::after(Duration::from_millis(5)).await;
        }
    }

    fn level(&self, mic: u8, speaker: u8) {
        self.hub.shared.mic_level.signal((mic, speaker));
    }
}

impl<P: Platform> Out<P> {
    fn ui(&self, model: Model) {
        let shared = self.hub.shared;
        if let Model::Bots(uimodel::Listing::Items(bots)) = &model {
            // whom "Hey Grok" calls, and whom the shell's `call` can name
            let target = crate::wake::wake_target(bots);
            if *self.voice.wake_target.borrow() != target {
                if let Some((_, name)) = &target {
                    log::info!("wake: \"Hey Grok\" goes to \"{name}\"");
                }
            }
            *self.voice.wake_target.borrow_mut() = target;
            *self.voice.bots.borrow_mut() = bots.iter().map(|b| (b.id, b.name.clone())).collect();
        }
        if let Model::BotAvatar {
            avatar: uimodel::Avatar::Image(picture),
            ..
        } = &model
        {
            // (the one thing in a view model that the cores share: see `crosscore`)
            crate::crosscore::check_counts("a bot's picture", picture.pixels.counts_addr());
        }
        if matches!(model, Model::Chat(_)) {
            // a chat loads, a message is on its way, a reply grows: the radio stays awake
            self.hub.net_wanted();
        }
        if !shared.try_send_ui(UiMsg::Model(model)) {
            log::warn!("chat: a view model was lost (queue full)");
        }
    }

    fn service(&self, event: ServiceEvent) {
        let hub = &*self.hub;
        match event {
            ServiceEvent::Unread(n) => {
                let home = {
                    let mut view = hub.view.borrow_mut();
                    if view.home.unread == n {
                        return;
                    }
                    view.home.unread = n;
                    view.home.clone()
                };
                self.ui(Model::Home(home));
            }
            ServiceEvent::NewMessage { bot } => log::info!("chat: new message from bot {bot}"),
            ServiceEvent::Audio(state) => {
                hub.view.borrow_mut().audio = state;
                hub.poke.signal(());
            }
            ServiceEvent::CallActive(on) => {
                log::info!("chat: call {}", if on { "began" } else { "ended" });
                hub.set_in_call(on);
                if !on {
                    self.voice.call_over.signal(());
                }
            }
            ServiceEvent::Reachable(ok) => log::info!("chat: backend reachable: {ok}"),
            ServiceEvent::NeedsLogin => {
                // the session's upkeep notices the same and leads back to sign-in
                log::warn!("chat: the session is no longer accepted");
            }
            // spoken in its turn while the replies to the message are wanted (`super::speech`),
            // else only shown in the chat
            ServiceEvent::SpokenReply { bot, text } => {
                super::speech::chain_reply(hub, bot, text);
            }
        }
    }
}

// ----------------------------------------------------------------------------------- clock

pub(crate) struct ChatClock<P: Platform>(pub Rc<Hub<P>>);

impl<P: Platform> convo::Clock for ChatClock<P> {
    fn unix_ms(&self) -> Option<u64> {
        self.0.now_unix_ms()
    }

    fn utc_offset_minutes(&self) -> i32 {
        self.0.view.borrow().utc_offset_min as i32
    }
}

// --------------------------------------------------------------------------- voice sockets

/// `grokvoice`'s connector on the platform's `Net` (TLS with ALPN for the dictation stream).
pub(crate) struct VoiceNet<P: Platform>(pub Rc<Hub<P>>);

impl<P: Platform> grokvoice::Connector for VoiceNet<P> {
    type Stream = <P::Net as Net>::Conn;
    type Error = NetError;

    async fn connect(&mut self, to: &grokvoice::Target<'_>) -> Result<Self::Stream, NetError> {
        let security = if to.tls {
            Security::Tls { alpn: to.alpn }
        } else {
            Security::Plain
        };
        let r = self
            .0
            .net
            .connect(&Endpoint {
                host: to.host,
                port: to.port,
                security,
            })
            .await;
        if let Err(e) = &r {
            log::warn!("voice: connect {}:{}: {e}", to.host, to.port);
        }
        r
    }
}

// ------------------------------------------------------------------------------ blob cache

/// Decoded avatar pictures on the flash filesystem (8 kB each): a bot's picture is downloaded
/// and decoded once, not at every start.
pub(crate) struct Blobs<'a>(pub &'a shell::Session);

/// Where the cache lives (on the flash filesystem, outside what the bot is told about).
const BLOB_DIR: &str = "/var/cache/chat";

fn blob_path(key: &str) -> alloc::string::String {
    use core::fmt::Write as _;
    // keys are long (a picture is keyed by its URL without the query): the file name is a
    // digest of the whole key, with the key's readable end for whoever looks at the directory
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut path = alloc::string::String::from(BLOB_DIR);
    let _ = write!(path, "/{h:016x}-");
    let tail = key.len().saturating_sub(40);
    for c in key[key.ceil_char_boundary(tail)..].chars() {
        path.push(if c.is_ascii_alphanumeric() || matches!(c, '.' | '-') {
            c
        } else {
            '_'
        });
    }
    path
}

impl convo::BlobCache for Blobs<'_> {
    async fn get(&self, key: &str, buf: &mut [u8]) -> Option<usize> {
        let mut file = self.0.open_for_download(&blob_path(key)).await.ok()?;
        let mut len = 0;
        while len < buf.len() {
            match file.read(&mut buf[len..]).await {
                Ok(0) => return Some(len),
                Ok(n) => len += n,
                Err(_) => return None,
            }
        }
        // longer than the caller expects: not what it stored
        let mut one = [0u8; 1];
        matches!(file.read(&mut one).await, Ok(0)).then_some(len)
    }

    async fn put(&self, key: &str, data: &[u8]) -> bool {
        let Ok(mut file) = self.0.write_file(&blob_path(key)).await else {
            return false;
        };
        if file.write(data).await.is_err() {
            return false;
        }
        file.commit().await.is_ok()
    }
}

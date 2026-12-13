//! The station speaks: the shell's `say <text>` and the bot's replies to a spoken message.
//!
//! ```text
//!  shell: say TEXT ───────────────┐                        ┌─ AiService/TextToSpeech (MP3)
//!  SpokenReply ─► chain (1 + 4) ──┴─► queue (2) ─► worker ─┤  socket ─► spool ─► decoder ─► playout
//!                                                          └─ playout ─► Shared::pcm_out ─► audio
//! ```
//!
//! **The chain.** A bot often answers a spoken message in several messages ("let me look",
//! then the answer after a search), idle in between. Each one is spoken as it comes, one
//! after the other, never two at once: the replies that come while one is spoken wait in the
//! chain, which hands the next one to the queue when the one before has ended. The chain
//! begins when the message is sent ([`start_chain`]) and ends when the bot has been silent
//! for [`REPLY_QUIET`] after the last reply was spoken, when the user touches the screen or
//! presses a key while a reply is spoken, at the next spoken message or push-to-talk, and
//! when the user closes the exchange ([`end_chain`]); the conversations are told
//! (`end_spoken`), so that the chat stops showing the bot at work. Whether the bot is idle
//! says nothing here: it is idle between the messages of one answer.
//!
//! One request at a time. The worker ([`run`], beside the conversations on the network core)
//! takes the audio devices as [`AudioOwner::Speech`], asks the service, and plays the clip
//! while it arrives (`grokvoice::tts::speak`): the encoded clip waits in the *spool*, is
//! decoded frame by frame as the playout buffer makes room, and the playout buffer is fed to
//! the audio task at the speaker's pace. All of that memory is allocated when a request starts
//! and freed when it ends ([`Mem`]): nothing of it exists while the station is quiet.
//!
//! Who else wants the devices: `say` is refused while dictation or a call has them and while
//! anything else plays or records (the shell's `tone` / `play` / `rec`, an app, the wake
//! word's chime); a spoken reply is skipped then, without a word. A call or a dictation that
//! begins while the station speaks stops it ([`Hub::audio_claim`] waits for that).
//!
//! `say` returns when the last sample has left the speaker. Dropping its future (the bot
//! cancelled the request, the shell's time-out) stops the speech: the worker looks every
//! 20 ms, the audio task drops what is queued.

use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;
use core::sync::atomic::Ordering;

use audiokit::playout::{Playout, PlayoutConfig};
use embassy_futures::select::{select, Either};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use grokclient::http::Connector;
use grokclient::session::{Session, TokenStore};
use grokclient::Error as GError;
use grokvoice::call::SharedPlayout;
use grokvoice::tts::{speak, TtsBuffers, TtsConfig, TtsError, TtsInfo, TtsRequest, MAX_TEXT_CHARS};

use super::chat::VoiceNet;
use super::Voice;
use crate::hub::speech::{voice_first, Job, Stop};
use crate::hub::{AudioOwner, ChatPort, Hub};
use crate::config::SPEAK_REPLIES;
use crate::platform::Platform;
use crate::{AudioCmd, PcmBlock};

/// The smallest spool (a clip of a few words).
const SPOOL_MIN_BYTES: usize = 8 * 1024;
/// What a character of text costs in the spool: 80 ms of speech at 64 kbit/s (the service
/// speaks 12–15 characters a second).
const SPOOL_BYTES_PER_CHAR: usize = 640;
/// The clip's rate (and the speaker's, where the board offers it).
const CLIP_RATE: u32 = 24_000;
/// The playout buffer: decoded audio on its way to the speaker.
const PLAYOUT_MS: u32 = 1000;
/// The speaker path (the queue to the audio task, the driver's buffer) takes about 100 ms at
/// once: speech starts with twice that in hand, as a call's answer does.
const PREBUFFER_MS: u16 = 200;
/// How often the worker looks whether it must stop (a cancelled `say`, a call).
const WATCH: Duration = Duration::from_millis(20);


/// A spoken message to `bot` was sent (`convo::Conversations::send_voice` follows): its
/// replies are to be spoken. Ends the chain before (see [`end_chain`]).
pub(crate) fn start_chain<P: Platform>(voice: &Voice<P>, chat: &dyn ChatPort, bot: u32) {
    if let Some(old) = voice.hub.speech.chain_start(bot) {
        log::info!("speech: the replies of bot {old} end (a new message)");
        chat.end_spoken();
        voice.talk_over();
    }
}

/// No more replies to the spoken message: the one being spoken stops, the conversations stop
/// handing them out, a push-to-talk exchange shows that it is over.
pub(crate) fn end_chain<P: Platform>(voice: &Voice<P>, chat: &dyn ChatPort, why: &str) {
    if let Some(bot) = voice.hub.speech.chain_end() {
        log::info!("speech: the replies of bot {bot} end ({why})");
        chat.end_spoken();
        voice.talk_over();
    }
}

/// A bot's reply to a spoken message (`convo::ServiceEvent::SpokenReply`): spoken when those
/// before it have been, if the chain still wants it; else not at all. False: not spoken.
pub(crate) fn chain_reply<P: Platform>(hub: &Hub<P>, bot: u32, text: String) -> bool {
    let now = Instant::now();
    if !hub.speech.chain_wants(bot, now) {
        log::info!("speech: the reply of bot {bot} is not spoken (no spoken message waits for it)");
        return false;
    }
    let skip = if !SPEAK_REPLIES {
        Some("switched off")
    } else if !hub.caps.audio.speaker {
        Some("no speaker")
    } else if voice_first(hub).is_some() {
        Some("a call or a dictation is on")
    } else {
        None
    };
    if let Some(why) = skip {
        log::info!("speech: the reply of bot {bot} is not spoken ({why})");
        hub.speech.chain_skipped(now);
        return false;
    }
    // (the conversations cut a reply far below the service's limit; make sure of it)
    let text: String = text.trim().chars().take(MAX_TEXT_CHARS).collect();
    if text.is_empty() {
        hub.speech.chain_skipped(now);
        return false;
    }
    log::info!(
        "speech: the reply of bot {bot} is to be spoken ({} bytes)",
        text.len()
    );
    hub.speech.chain_offer(text, now);
    true
}

// ------------------------------------------------------------------------------------------
// Speaking

/// The memory of one request.
struct Mem {
    rx: Vec<u8>,
    tx: Vec<u8>,
    spool: Vec<u8>,
    pcm: Vec<i16>,
    playout: Vec<i16>,
}

fn zeroed<T: Clone + Default>(len: usize) -> Result<Vec<T>, Stop> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| Stop::Memory)?;
    v.resize(len, T::default());
    Ok(v)
}

/// The spool for a text of `chars` characters.
pub(crate) fn spool_bytes(chars: usize, cap: usize) -> usize {
    (chars * SPOOL_BYTES_PER_CHAR + 4096)
        .max(SPOOL_MIN_BYTES)
        .min(cap.max(2048))
}

impl Mem {
    fn take(chars: usize, rate: u32, spool_cap: usize) -> Result<Self, Stop> {
        Ok(Self {
            rx: zeroed(1024)?,
            // (the request's head with the bearer token)
            tx: zeroed(2048)?,
            spool: zeroed(spool_bytes(chars, spool_cap))?,
            // one decoded frame
            pcm: zeroed(1152)?,
            playout: zeroed((rate * PLAYOUT_MS / 1000) as usize)?,
        })
    }

    fn bytes(&self) -> usize {
        self.rx.len() + self.tx.len() + self.spool.len() + 2 * (self.pcm.len() + self.playout.len())
    }
}

/// The speaker's rate for a clip of [`CLIP_RATE`]: that one where the board has it, else the
/// best below it (the clip is resampled then).
fn speaker_rate(offered: &[u32]) -> Option<u32> {
    let below = offered.iter().copied().filter(|r| *r <= CLIP_RATE).max();
    below.or(offered.iter().copied().min())
}

/// The audio devices, held for a request.
struct Devices<'h, P: Platform>(&'h Hub<P>);

impl<P: Platform> Drop for Devices<'_, P> {
    fn drop(&mut self) {
        self.0.audio_release(AudioOwner::Speech);
    }
}

/// The audio task's playback, running for a request.
struct Playback<'h, P: Platform> {
    hub: &'h Hub<P>,
    /// The audio task may still be playing: tell it to stop when this goes.
    open: bool,
}

impl<'h, P: Platform> Playback<'h, P> {
    async fn start(hub: &'h Hub<P>, rate: u32) -> Self {
        let shared = hub.shared;
        while shared.pcm_out.try_receive().is_ok() {}
        shared.audio_done.reset();
        // (made first: a request cancelled right here still ends the playback)
        let playback = Self { hub, open: true };
        shared.audio_cmd.send(AudioCmd::PlayStart { rate }).await;
        playback
    }

    async fn write(&mut self, samples: &[i16]) -> Result<(), Stop> {
        let shared = self.hub.shared;
        for chunk in samples.chunks(PcmBlock::CAP) {
            // the audio task reports a speaker that does not open (or fails) there
            if shared.audio_done.try_take() == Some(false) {
                return Err(Stop::Speaker);
            }
            let mut block = PcmBlock {
                len: chunk.len() as u8,
                data: [0; PcmBlock::CAP],
            };
            block.data[..chunk.len()].copy_from_slice(chunk);
            // waits while the queue is full: this paces the playback
            shared.pcm_out.send(block).await;
        }
        Ok(())
    }

    /// Everything has been queued: wait until it has been played.
    async fn finish(mut self) -> Result<(), Stop> {
        let shared = self.hub.shared;
        shared.audio_cmd.send(AudioCmd::PlayEnd).await;
        match with_timeout(Duration::from_secs(10), shared.audio_done.wait()).await {
            Ok(ok) => {
                // (the audio task has closed the speaker itself)
                self.open = false;
                ok.then_some(()).ok_or(Stop::Speaker)
            }
            Err(_) => Err(Stop::Speaker),
        }
    }
}

impl<P: Platform> Drop for Playback<'_, P> {
    fn drop(&mut self) {
        if self.open {
            // what has not reached the driver is not played
            let shared = self.hub.shared;
            while shared.pcm_out.try_receive().is_ok() {}
            if shared.audio_cmd.try_send(AudioCmd::Stop).is_err() {
                log::warn!("speech: stop request could not be queued");
            }
        }
    }
}

/// The worker: speaks what is asked for, one request after the other, and ends the chain of
/// replies when the bot has fallen silent. Never returns.
pub(crate) async fn run<P: Platform, C: Connector, T: TokenStore>(
    voice: &Voice<P>,
    session: &Session<'_, C, T>,
    chat: &dyn ChatPort,
    spool_cap: usize,
    quiet: Duration,
) -> ! {
    let hub = &voice.hub;
    let port = &hub.speech;
    port.quiet.set(quiet);
    loop {
        let job = loop {
            let next = port.queue.borrow_mut().pop();
            if let Some((_, job)) = next {
                break job;
            }
            match port.chain_ends() {
                Some(at) => {
                    if let Either::Second(()) = select(port.poke.wait(), Timer::at(at)).await {
                        end_chain(voice, chat, "the bot is silent");
                    }
                }
                None => port.poke.wait().await,
            }
        };
        if job.cancelled.get() {
            continue;
        }
        let started = Instant::now();
        let chars = job.text.chars().count();
        // a reply of the chain: shown while it is spoken, stopped by a touch or a key
        let chained = port.chain_current(&job);
        if chained {
            voice.talk_speaking(&job.text);
        }
        let presses = chained.then(|| hub.shared.presses.load(Ordering::Relaxed));
        let result = speak_one(hub, session, &job, spool_cap, presses).await;
        match &result {
            Ok(said) => log::info!(
                "speech: {:?}: {chars} characters = {} ms of {:?} ({} B at {} Hz) played in {} ms; {} B of buffers",
                job.kind,
                said.ms,
                said.info.kind,
                said.info.clip_bytes,
                said.info.clip_rate,
                started.elapsed().as_millis(),
                said.mem,
            ),
            Err(why) => log::info!(
                "speech: {:?} of {chars} characters not spoken to its end after {} ms: {why}",
                job.kind,
                started.elapsed().as_millis()
            ),
        }
        let pressed = result.as_ref().err() == Some(&Stop::Pressed);
        job.done.signal(result.map(|_| ()));
        if pressed {
            end_chain(voice, chat, "stopped by the user");
        } else {
            port.chain_done(&job, Instant::now());
        }
    }
}

/// What was said.
struct Said {
    info: TtsInfo,
    /// Length of the speech in milliseconds.
    ms: u32,
    /// Bytes of buffers the request held.
    mem: usize,
}

/// One request, from the claim of the devices to the last sample. `presses`: the count of
/// touches and key presses when it began, if one stops it.
async fn speak_one<P: Platform, C: Connector, T: TokenStore>(
    hub: &Rc<Hub<P>>,
    session: &Session<'_, C, T>,
    job: &Job,
    spool_cap: usize,
    presses: Option<u32>,
) -> Result<Said, Stop> {
    let rate = speaker_rate(hub.caps.audio.speaker_rates).ok_or(Stop::Speaker)?;
    if let Some(why) = voice_first(hub) {
        return Err(why);
    }
    // (waits a moment for the audio task to finish what was said before this)
    if !hub.audio_claim(AudioOwner::Speech).await {
        return Err(voice_first(hub).unwrap_or(Stop::Busy));
    }
    let _devices = Devices(&**hub);
    let work = async {
        let auth = convo::SessionAuth::new(session);
        auth.refresh().await.map_err(|e| match e {
            e if e.needs_login() => Stop::NotSignedIn,
            GError::Connect | GError::Io => Stop::Offline,
            GError::Timeout => Stop::Timeout,
            other => Stop::Service(other.to_string()),
        })?;
        let api = session.config().api_base.clone();
        let url = grokvoice::Url::parse(&api).ok_or(Stop::Offline)?;
        let cfg = TtsConfig::new(url, rate);
        let request = TtsRequest {
            text: &job.text,
            voice_id: None,
            language: None,
            speed: None,
        };
        let mut mem = Mem::take(job.text.chars().count(), rate, spool_cap)?;
        let mem_bytes = mem.bytes();
        let playout = RefCell::new(Playout::new(
            core::mem::take(&mut mem.playout),
            PlayoutConfig {
                sample_rate: rate,
                prebuffer_ms: PREBUFFER_MS,
                ..PlayoutConfig::default()
            },
        ));
        // the clip's end (or the request's failure): from then on the playout runs empty
        let fetched: RefCell<Option<Result<TtsInfo, TtsError>>> = RefCell::new(None);
        let fetch = async {
            let mut sink = SharedPlayout(&playout);
            let mut net = VoiceNet(hub.clone());
            let mut headers = &auth;
            let bufs = TtsBuffers {
                rx: &mut mem.rx,
                tx: &mut mem.tx,
                spool: &mut mem.spool,
                pcm: &mut mem.pcm,
            };
            let r = speak(&mut net, &mut headers, &cfg, &request, &mut sink, bufs).await;
            *fetched.borrow_mut() = Some(r);
            // (the playback ends the request, also when the speaker fails half-way)
            core::future::pending::<core::convert::Infallible>().await
        };
        let play = async {
            // the speaker opens when there is something to play
            while playout.borrow().is_idle() {
                if fetched.borrow().is_some() {
                    return Ok(());
                }
                Timer::after(Duration::from_millis(10)).await;
            }
            let mut playback = Playback::start(hub, rate).await;
            let mut block = [0i16; PcmBlock::CAP];
            loop {
                if playout.borrow().is_idle() {
                    if fetched.borrow().is_some() {
                        break;
                    }
                    Timer::after(Duration::from_millis(5)).await;
                    continue;
                }
                {
                    let mut p = playout.borrow_mut();
                    let real = p.pop(&mut block);
                    tracehook::ev(
                        tracehook::kind::PLAY_POP,
                        1,
                        block.len() as u32,
                        p.len() as u32,
                        real as u32 | p.underruns() << 16,
                    );
                }
                playback.write(&block).await?;
            }
            playback.finish().await
        };
        let played = match select(fetch, play).await {
            Either::First(never) => match never {},
            Either::Second(played) => played,
        };
        let fetched = fetched.borrow_mut().take();
        played?;
        let info = fetched.ok_or(Stop::Speaker)??;
        Ok(Said {
            info,
            ms: (info.samples as u64 * 1000 / rate as u64) as u32,
            mem: mem_bytes,
        })
    };
    let watch = async {
        loop {
            Timer::after(WATCH).await;
            if job.cancelled.get() {
                return Stop::Cancelled;
            }
            if presses.is_some_and(|p| hub.shared.presses.load(Ordering::Relaxed) != p) {
                return Stop::Pressed;
            }
            match voice_first(hub) {
                Some(Stop::InCall) => return Stop::Interrupted("a call"),
                Some(_) => return Stop::Interrupted("a dictation"),
                None => {}
            }
        }
    };
    match select(work, watch).await {
        Either::First(result) => result,
        Either::Second(stop) => Err(stop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SPOOL_MAX_BYTES;

    #[test]
    fn the_spool_follows_the_text_up_to_its_cap() {
        assert_eq!(spool_bytes(5, SPOOL_MAX_BYTES), SPOOL_MIN_BYTES);
        assert_eq!(spool_bytes(100, SPOOL_MAX_BYTES), 68_096);
        // the longest text the service takes: 100 s of speech, 800 kB of MP3
        assert_eq!(
            spool_bytes(MAX_TEXT_CHARS, SPOOL_MAX_BYTES),
            SPOOL_MAX_BYTES
        );
        assert_eq!(spool_bytes(1000, 64 * 1024), 64 * 1024);
        assert_eq!(spool_bytes(1000, 0), 2048);
        // everything a request of the longest text holds: the spool, a second of playout,
        // one frame, the two heads
        let mem = Mem::take(MAX_TEXT_CHARS, 24_000, SPOOL_MAX_BYTES).unwrap();
        assert_eq!(mem.bytes(), 262_144 + 48_000 + 2304 + 1024 + 2048);
    }

    #[test]
    fn the_speaker_rate_is_the_clips_where_the_board_has_it() {
        assert_eq!(speaker_rate(&[16_000, 24_000]), Some(24_000));
        assert_eq!(speaker_rate(&[16_000]), Some(16_000));
        assert_eq!(speaker_rate(&[16_000, 48_000]), Some(16_000));
        assert_eq!(speaker_rate(&[44_100, 48_000]), Some(44_100));
        assert_eq!(speaker_rate(&[]), None);
    }

}

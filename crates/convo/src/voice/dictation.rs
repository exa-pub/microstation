//! Dictation: record from the microphone, recognise, hand the text to the dictation sheet.
//!
//! ```text
//! mic (16 kHz, or 24/48 kHz resampled) ─ DcBlocker ─┬─ level meter ─▶ UI
//!                                                   └─▶ grokvoice::Dictation ─▶ text
//! ```
//!
//! Tap-to-start / tap-to-stop and hold-to-talk are the same to this side: the UI sends
//! `DictateStart` and `DictateStop`. The recording also ends by itself when the speaker has
//! finished (local VAD), when the longest duration is reached, or when the recording buffer is
//! full; what was recorded until then is recognised.
//!
//! Recognition is `TranscribeAudio` with a WAV body: the recording is kept in `Mem::audio`
//! (32 kB per second) and uploaded when it is complete.

use alloc::string::String;
use audiokit::filter::DcBlocker;
use audiokit::level::LevelMeter;
use audiokit::resample::Resampler;
use audiokit::vad::VadConfig;
use embassy_futures::select::{select, select4, Either, Either4};
use embassy_time::{Instant, Timer};
use grokclient::http::Connector;
use grokclient::session::TokenStore;
use grokvoice::dictation::{
    Dictation, DictationBuffers, DictationConfig, DictationError, DictationEvent, Grow,
};
use grokvoice::Url;
use uimodel::{AudioState, DictationFail, DictationModel, Model, ToastKind};

use super::{level_pct, pick_rate};
use crate::cmds::VoiceCmd;
use crate::ctx::{Conversations, Mem};
use crate::platform::{AudioIn, MicStream, Outbox, Platform, ServiceEvent, SessionAuth};

/// What dictation audio is recognised at.
const RATE: u32 = 16_000;
/// The microphone front end: resampling to 16 kHz if the device cannot capture at it, the
/// high-pass the PDM microphone lacks, the level for the meter.
struct Front {
    resampler: Option<Resampler>,
    hpf: DcBlocker,
    meter: LevelMeter,
    out: [i16; 512],
}

impl Front {
    fn new(mic_rate: u32) -> Option<Self> {
        let resampler = if mic_rate == RATE {
            None
        } else {
            Some(Resampler::new(mic_rate, RATE)?)
        };
        Some(Self {
            resampler,
            hpf: DcBlocker::new(RATE, 80),
            meter: LevelMeter::new(RATE, 300),
            out: [0; 512],
        })
    }

    /// Up to 480 captured samples in, 16 kHz samples out.
    fn process(&mut self, frame: &[i16]) -> &[i16] {
        let n = match &mut self.resampler {
            Some(resampler) => resampler.process(frame, &mut self.out).1,
            None => {
                let n = frame.len().min(self.out.len());
                self.out[..n].copy_from_slice(&frame[..n]);
                n
            }
        };
        let out = &mut self.out[..n];
        self.hpf.process(out);
        self.meter.update(out);
        out
    }
}

/// How a recording ended.
enum End {
    /// The user tapped "Done" (or let go).
    Stop,
    /// It ended by itself: the UI still shows "recording".
    Auto,
    Cancel(Option<VoiceCmd>),
    Failed(DictationFail),
}

impl<'s, 'a, C: Connector, T: TokenStore, P: Platform> Conversations<'s, 'a, C, T, P> {
    async fn dictation_ui(&self, model: DictationModel) {
        self.ui(Model::Dictation(model)).await
    }

    /// One dictation, from `DictateStart` to the text on the sheet. Returns a command that
    /// ended it and still has to be acted on.
    pub(crate) async fn dictate<V: grokvoice::Connector>(
        &self,
        net: &mut V,
        mem: &mut Mem<'_>,
    ) -> Option<VoiceCmd> {
        if !self.usable() {
            self.dictation_ui(DictationModel::Failed(DictationFail::Network))
                .await;
            return None;
        }
        let mic = self.p.mic();
        let front = pick_rate(mic.rates(), &[RATE, 24_000, 48_000])
            .and_then(|rate| Some((rate, Front::new(rate)?)));
        let Some((mic_rate, mut front)) = front else {
            log::warn!("convo: the microphone offers no usable sample rate");
            self.dictation_ui(DictationModel::Failed(DictationFail::Other))
                .await;
            return None;
        };
        // The lease: refused while the speaker is busy on a half-duplex board.
        let mut stream = match mic.acquire(mic_rate).await {
            Ok(stream) => stream,
            Err(e) => {
                log::info!("convo: no microphone for dictation: {e:?}");
                self.dictation_ui(DictationModel::Failed(DictationFail::Other))
                    .await;
                self.ui(Model::Toast(
                    ToastKind::Error,
                    "The microphone is busy".into(),
                ))
                .await;
                return None;
            }
        };
        // (the recording is brought to a normal level as a whole, when it is complete)
        stream.raw();
        self.service(ServiceEvent::Audio(AudioState::Recording))
            .await;

        let auth = SessionAuth::new(self.session);
        let api = self.session.config().api_base.clone();
        let path = self.cfg.dictation.path;
        let mut dcfg = match Url::parse(&api) {
            Some(url) => DictationConfig::new(url, path),
            None => {
                drop(stream);
                return self.dictation_failed(DictationFail::Other).await;
            }
        };
        dcfg.language = self.cfg.dictation.language.as_deref();
        dcfg.vad = self.cfg.dictation.auto_stop.then(VadConfig::dictation);

        // Memory: the recording (the buffer's capacity, written for the first time as the
        // recording arrives — not zeroed before).
        let bufs = DictationBuffers {
            rx: &mut mem.rx[..],
            tx: &mut mem.tx[..],
            audio: Grow::new(mem.audio),
        };

        let period = self.cfg.level_period;
        let mut next_level = Instant::now() + period;
        let mut frame = [0i16; 480];
        let started = Instant::now();
        // Nothing is sent before the recording is complete: the request takes its headers
        // then, and no word is lost to a token refresh now.
        let mut dictation = match Dictation::start(&mut *net, &auth, &dcfg, bufs).await {
            Ok(d) => d,
            Err(e) => {
                log::info!("convo: dictation could not start: {e}");
                drop(stream);
                return self.dictation_failed(DictationFail::Network).await;
            }
        };
        let mut failed = false;

        // Recording.
        let deadline = started + self.cfg.dictation.max_duration;
        let end = loop {
            if failed {
                break End::Failed(DictationFail::Network);
            }
            let event = async {
                match dictation.next_event().await {
                    DictationEvent::EndOfSpeech => true,
                    DictationEvent::SpeechStarted => false,
                }
            };
            match select4(
                event,
                stream.read(&mut frame),
                self.voice_cmds.receive(),
                Timer::at(deadline),
            )
            .await
            {
                Either4::First(true) => break End::Auto,
                Either4::First(false) => {}
                Either4::Second(Ok(n)) => {
                    let pcm = front.process(&frame[..n]);
                    failed = dictation.push_audio(pcm).await.is_err();
                    if Instant::now() >= next_level {
                        next_level = Instant::now() + period;
                        self.p.out().level(level_pct(front.meter.rms()), 0);
                    }
                }
                Either4::Second(Err(e)) => {
                    log::info!("convo: the microphone was lost: {e:?}");
                    break End::Auto;
                }
                Either4::Third(VoiceCmd::DictateStop) => break End::Stop,
                Either4::Third(VoiceCmd::DictateCancel | VoiceCmd::ChatClosed) => {
                    break End::Cancel(None)
                }
                Either4::Third(cmd @ VoiceCmd::CallStart { .. }) => break End::Cancel(Some(cmd)),
                Either4::Third(_) => {}
                Either4::Fourth(()) => break End::Auto,
            }
        };
        // The microphone is free again before the network is waited for.
        drop(stream);
        log::info!(
            "dictation: the recording ended after {} ms ({})",
            started.elapsed().as_millis(),
            match end {
                End::Stop => "stopped by the user",
                End::Auto if dictation.is_full() => "the buffer is full",
                End::Auto => "the speaker has finished, or the longest duration",
                End::Cancel(_) => "cancelled",
                End::Failed(_) => "failed",
            }
        );
        let ended = Instant::now();
        self.p.out().level(0, 0);
        self.service(ServiceEvent::Audio(AudioState::Idle)).await;

        match end {
            End::Cancel(carried) => {
                dictation.cancel().await;
                self.dictation_ui(DictationModel::Idle).await;
                return carried;
            }
            End::Failed(why) => {
                dictation.cancel().await;
                self.dictation_ui(DictationModel::Failed(why)).await;
                return None;
            }
            End::Auto => self.dictation_ui(DictationModel::Recognising).await,
            End::Stop => {}
        }
        if u64::from(dictation.duration_ms()) < self.cfg.dictation.min_duration.as_millis() {
            dictation.cancel().await;
            self.dictation_ui(DictationModel::Failed(DictationFail::NoSpeech))
                .await;
            return None;
        }

        // Recognising. The request is only sent now: fresh headers.
        let recognise = async {
            if let Err(e) = auth.refresh().await {
                log::info!("convo: no session for the recognition: {e}");
                self.note::<()>(&Err(e));
                return Err(DictationError::Rpc(grokvoice::connect::RpcError::Connect));
            }
            dictation.finish().await.map(String::from)
        };
        let result = match select(recognise, self.dictation_abort()).await {
            Either::First(result) => result,
            Either::Second(carried) => {
                // The request is dropped with its connection.
                self.dictation_ui(DictationModel::Idle).await;
                return carried;
            }
        };
        log::info!(
            "dictation: the speech service answered {} ms after the recording ended",
            ended.elapsed().as_millis()
        );
        let model = match result {
            Ok(text) if !text.trim().is_empty() => DictationModel::Result(text.trim().into()),
            Ok(_) | Err(DictationError::NoAudio) => DictationModel::Failed(DictationFail::NoSpeech),
            Err(DictationError::Rpc(e)) => {
                log::info!("convo: recognition failed: {e}");
                if e.is_unauthenticated() {
                    // So that "Redo" works.
                    let refreshed = self.session.refresh_now().await;
                    self.note(&refreshed);
                }
                DictationModel::Failed(DictationFail::Network)
            }
            Err(e) => {
                log::info!("convo: recognition failed: {e}");
                DictationModel::Failed(DictationFail::Other)
            }
        };
        self.dictation_ui(model).await;
        None
    }

    /// The recording never got going.
    async fn dictation_failed(&self, why: DictationFail) -> Option<VoiceCmd> {
        self.p.out().level(0, 0);
        self.service(ServiceEvent::Audio(AudioState::Idle)).await;
        self.dictation_ui(DictationModel::Failed(why)).await;
        None
    }

    /// Waits for a command that ends a running recognition.
    async fn dictation_abort(&self) -> Option<VoiceCmd> {
        loop {
            match self.voice_cmds.receive().await {
                VoiceCmd::DictateCancel | VoiceCmd::ChatClosed => return None,
                cmd @ VoiceCmd::CallStart { .. } => return Some(cmd),
                _ => {}
            }
        }
    }
}

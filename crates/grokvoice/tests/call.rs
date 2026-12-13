//! Full voice calls against the in-process emulator, with a simulated board: a 20 ms audio
//! tick that plays the playout buffer into a "speaker" and feeds a scripted "microphone",
//! including the acoustic echo of the speaker on full-duplex boards.

mod common;

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use audiokit::playout::{Playout, PlayoutConfig};
use audiokit::resample::Resampler;
use audiokit::turn::{Duplex, InterruptReason, TurnState};
use common::*;
use fakegrok::sim::{Profile, SimDevice};
use fakegrok::speech::beeps;
use fakegrok::voice::{CallCommand, VoiceScript};
use fakegrok::Fake;
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::grok_bot_service as svc;
use grokvoice::call::{
    CallBuffers, CallConfig, CallError, CallEvent, CallSession, EndReason, PlayoutSink,
    VoiceSecret, CALL_HOLD,
};
use grokvoice::harness::{task_request, TASK_REQUEST_MAX};
use grokvoice::Connector as _;
use serde_json::json;

const MAIN: &str = "bot_main_0001";

async fn mint(d: &SimDevice, call_id: &str, attempt: u32) -> pb::MintSandVoiceCallSecretResponse {
    let req = pb::MintSandVoiceCallSecretRequest {
        call_id: call_id.to_owned(),
        agent_id: MAIN.into(),
        start_surface: pb::SandVoiceCallStartSurface::DesktopButton as i32,
        attempt: Some(attempt),
        accepts_server_run: true,
        accepts_server_run_cursor_grant: true,
        ..Default::default()
    };
    d.call(Profile::User, svc::MINT_SAND_VOICE_CALL_SECRET, &req)
        .await
        .expect("mint")
}

fn new_call_id() -> String {
    format!("call-{}", uuid::Uuid::new_v4())
}

/// A playout buffer that also records what was queued and how it was controlled.
/// The test's playout: a handle (shared with the receive side when that is offloaded to a
/// task of its own) on a playout that records what was pushed.
#[derive(Clone)]
struct RecSink(Arc<critical_section::Mutex<RefCell<Rec>>>);

struct Rec {
    playout: Playout<Vec<i16>>,
    pushed: Vec<i16>,
    flushes: usize,
    ends: usize,
}

impl RecSink {
    fn new(rate: u32, seconds: f32) -> Self {
        let storage = vec![0i16; (rate as f32 * seconds) as usize];
        Self(Arc::new(critical_section::Mutex::new(RefCell::new(Rec {
            playout: Playout::new(
                storage,
                PlayoutConfig {
                    sample_rate: rate,
                    ..Default::default()
                },
            ),
            pushed: Vec::new(),
            flushes: 0,
            ends: 0,
        }))))
    }

    fn with<R>(&self, f: impl FnOnce(&mut Rec) -> R) -> R {
        critical_section::with(|cs| f(&mut self.0.borrow_ref_mut(cs)))
    }

    fn pushed(&self) -> Vec<i16> {
        self.with(|r| r.pushed.clone())
    }

    fn pop(&self, out: &mut [i16]) {
        self.with(|r| r.playout.pop(out));
    }
}

impl PlayoutSink for RecSink {
    fn free(&self) -> usize {
        self.with(|r| r.playout.free())
    }
    fn push(&mut self, samples: &[i16]) {
        self.with(|r| {
            assert!(
                samples.len() <= r.playout.free(),
                "the session respects the sink's capacity"
            );
            r.pushed.extend_from_slice(samples);
            r.playout.push(samples);
        })
    }
    fn end_of_stream(&mut self) {
        self.with(|r| {
            r.ends += 1;
            r.playout.end_of_stream();
        })
    }
    fn flush(&mut self) {
        self.with(|r| {
            r.flushes += 1;
            r.playout.flush();
        })
    }
    fn queued(&self) -> usize {
        self.with(|r| r.playout.len())
    }
    fn played(&self) -> u64 {
        self.with(|r| r.playout.played())
    }
    fn is_idle(&self) -> bool {
        self.with(|r| r.playout.is_idle())
    }
    fn level(&self) -> u16 {
        self.with(|r| r.playout.level())
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Ev {
    Ready,
    BotAudio(usize),
    BotText(String),
    BotTextDone,
    User(String, bool),
    Turn(TurnState),
    Interrupted(InterruptReason),
    Tool(String, String, String),
    Error(String, String),
    Ended(EndReason, u16, String),
}

fn own(e: CallEvent<'_>) -> Ev {
    match e {
        CallEvent::Ready => Ev::Ready,
        CallEvent::BotAudio { samples } => Ev::BotAudio(samples),
        CallEvent::BotTranscriptDelta(t) => Ev::BotText(t.to_owned()),
        CallEvent::BotTranscriptDone => Ev::BotTextDone,
        CallEvent::UserTranscript { text, is_final } => Ev::User(text.to_owned(), is_final),
        CallEvent::TurnState(s) => Ev::Turn(s),
        CallEvent::Interrupted(r) => Ev::Interrupted(r),
        CallEvent::ToolCall {
            call_id,
            name,
            arguments,
            ..
        } => Ev::Tool(call_id.to_owned(), name.to_owned(), arguments.to_owned()),
        CallEvent::Error { code, message } => Ev::Error(code.to_owned(), message.to_owned()),
        CallEvent::Ended {
            reason,
            code,
            detail,
        } => Ev::Ended(reason, code, detail.to_owned()),
    }
}

/// What the simulated board does.
struct Board {
    mic_rate: u32,
    speaker_rate: u32,
    /// The microphone is physically off while the speaker plays (Core2).
    half_duplex: bool,
    /// The user's voice on a timeline that starts at `Ready` (mic rate).
    voice: Vec<i16>,
    /// Speaker-to-microphone coupling: gain and delay in milliseconds.
    echo: Option<(f32, u32)>,
    /// Tap "interrupt" at these times (ms after `Ready`).
    taps_ms: Vec<u64>,
    hang_up_ms: u64,
    /// Called every tick with the time since `Ready`; for control commands to the emulator.
    hook: Option<Box<dyn FnMut(u64)>>,
    /// The receive side runs in a task of its own (`CallSession::offload_rx`), as on the
    /// station's second core.
    offload: bool,
}

#[derive(Default)]
struct Trace {
    /// Events with the time (ms after `Ready`) at which they were seen.
    events: Vec<(u64, Ev)>,
    /// What the speaker emitted, on the timeline (speaker rate).
    speaker: Vec<i16>,
    /// What was given to `push_mic`, on the timeline (zeros where the mic was off).
    mic: Vec<i16>,
    /// Per tick: was the microphone on?
    mic_on: Vec<bool>,
}

impl Trace {
    fn turns(&self) -> Vec<TurnState> {
        self.events
            .iter()
            .filter_map(|(_, e)| if let Ev::Turn(s) = e { Some(*s) } else { None })
            .collect()
    }

    fn time_of(&self, pred: impl Fn(&Ev) -> bool) -> Option<u64> {
        self.events.iter().find(|(_, e)| pred(e)).map(|(t, _)| *t)
    }

    fn bot_text(&self) -> String {
        self.events
            .iter()
            .filter_map(|(_, e)| {
                if let Ev::BotText(t) = e {
                    Some(t.as_str())
                } else {
                    None
                }
            })
            .collect()
    }
}

type Session<'b> = CallSession<'b, Stream, TestRng, RecSink>;

/// Runs the call until it ends, in real time.
async fn run(call: &mut Session<'_>, mut board: Board) -> Trace {
    if board.offload {
        let sink = call.sink().clone();
        assert!(call.offload_rx(sink), "the receive side is offloaded");
    }
    let mut trace = Trace::default();
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let mic_frame = (board.mic_rate / 50) as usize;
    let spk_frame = (board.speaker_rate / 50) as usize;
    let mut to_mic = Resampler::new(board.speaker_rate, board.mic_rate);
    let delay = board
        .echo
        .map_or(0, |(_, ms)| (board.mic_rate * ms / 1000) as usize);
    let mut echo_line: std::collections::VecDeque<i16> = std::iter::repeat_n(0, delay).collect();
    let mut ready = false;
    let mut t_ms = 0u64;
    let mut hung_up = false;
    let started = std::time::Instant::now();
    loop {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the scenario does not end; events so far: {:#?}",
            trace.events
        );
        tokio::select! {
            event = call.next_event() => {
                let event = own(event);
                match &event {
                    Ev::Ready => ready = true,
                    Ev::Ended(..) => {
                        trace.events.push((t_ms, event));
                        return trace;
                    }
                    _ => {}
                }
                trace.events.push((t_ms, event));
            }
            _ = tick.tick() => {
                if !ready || hung_up {
                    continue;
                }
                // Speaker: one block from the playout buffer.
                let mut spk = vec![0i16; spk_frame];
                call.sink().pop(&mut spk);
                trace.speaker.extend_from_slice(&spk);
                // Microphone: the user's voice plus the room's echo of the speaker.
                let at = trace.mic.len();
                let mut frame: Vec<i16> = (at..at + mic_frame).map(|i| board.voice.get(i).copied().unwrap_or(0)).collect();
                if let Some((gain, _)) = board.echo {
                    let mut at_mic_rate = vec![0i16; mic_frame + 8];
                    let n = match &mut to_mic {
                        Some(rs) => rs.process(&spk, &mut at_mic_rate).1,
                        None => {
                            at_mic_rate[..spk.len()].copy_from_slice(&spk);
                            spk.len()
                        }
                    };
                    echo_line.extend(at_mic_rate[..n].iter().copied());
                    for s in frame.iter_mut() {
                        let e = echo_line.pop_front().unwrap_or(0) as f32 * gain;
                        *s = (*s as f32 + e).clamp(-32768.0, 32767.0) as i16;
                    }
                }
                let mic_on = !board.half_duplex || call.mic_wanted();
                trace.mic_on.push(mic_on);
                if mic_on {
                    match call.push_mic(&frame).await {
                        Ok(()) | Err(CallError::Ended) | Err(CallError::Io(_)) => {}
                        Err(e) => panic!("push_mic: {e}"),
                    }
                    trace.mic.extend_from_slice(&frame);
                } else {
                    trace.mic.extend(std::iter::repeat_n(0, mic_frame));
                }
                t_ms += 20;
                if let Some(hook) = &mut board.hook {
                    hook(t_ms);
                }
                if board.taps_ms.first().is_some_and(|t| *t <= t_ms) {
                    board.taps_ms.remove(0);
                    // (as the station taps: the cut at once, the cancel with what follows)
                    let _ = call.interrupt_local();
                }
                if t_ms >= board.hang_up_ms {
                    hung_up = true;
                    call.hang_up().await;
                }
            }
        }
    }
}

/// The user's timeline: silence with utterances at the given offsets (ms).
fn timeline(rate: u32, total_ms: u32, utterances: &[(u32, &[i16])]) -> Vec<i16> {
    let mut out = vec![0i16; (rate as u64 * total_ms as u64 / 1000) as usize];
    for (at_ms, samples) in utterances {
        let at = (rate as u64 * *at_ms as u64 / 1000) as usize;
        out[at..at + samples.len()].copy_from_slice(samples);
    }
    out
}

fn resample(samples: &[i16], from: u32, to: u32) -> Vec<i16> {
    if from == to {
        return samples.to_vec();
    }
    let mut rs = Resampler::new(from, to).expect("ratio");
    let mut out = vec![0i16; rs.max_output(samples.len()) + 64];
    let (used, n) = rs.process(samples, &mut out);
    assert_eq!(used, samples.len());
    out.truncate(n);
    out
}

struct Setup {
    fake: Fake,
    device: SimDevice,
}

async fn setup(patch: serde_json::Value) -> Setup {
    let fake = start_fake_with(patch).await;
    let device = logged_in(&fake).await;
    Setup { fake, device }
}

/// Scales a signal to the given RMS (clipping what does not fit).
fn at_rms(samples: Vec<i16>, target: f64) -> Vec<i16> {
    let gain = (target / rms(&samples).max(1.0)) as f32;
    loud(samples, gain)
}

fn loud(samples: Vec<i16>, gain: f32) -> Vec<i16> {
    samples
        .into_iter()
        .map(|s| (s as f32 * gain).clamp(-32000.0, 32000.0) as i16)
        .collect()
}

/// Half-duplex board (Core2): 16 kHz microphone, 24 kHz speaker, never both. The user speaks,
/// the bot answers, the user taps to interrupt, speaks again, hears the whole second answer
/// and hangs up.
#[tokio::test]
async fn half_duplex_call_with_tap_to_interrupt() {
    half_duplex_call_with_tap_to_interrupt_with(false).await
}

/// As [`half_duplex_call_with_tap_to_interrupt`], with the receive side offloaded to a task of its own (another thread).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn half_duplex_call_with_tap_to_interrupt_offloaded() {
    half_duplex_call_with_tap_to_interrupt_with(true).await
}

async fn half_duplex_call_with_tap_to_interrupt_with(offload: bool) {
    // Slow pace so that the first answer is still being sent when the user taps.
    let s = setup(json!({"voice_pace": 1.5, "voice_delta_ms": 200})).await;
    s.fake.script_voice(VoiceScript {
        user_transcript: Some("what is the weather like".into()),
        reply_transcript: Some("It is sunny, with a light breeze from the west, and it will stay dry until the evening.".into()),
        reply_ms: Some(4000),
        ..Default::default()
    });
    s.fake.script_voice(VoiceScript {
        user_transcript: Some("thank you".into()),
        reply_transcript: Some("You are welcome — «пожалуйста»!".into()),
        reply_ms: Some(1200),
        ..Default::default()
    });

    let minted = mint(&s.device, &new_call_id(), 0).await;
    let secret = VoiceSecret::from_mint(&minted);
    assert!(secret.server_run);
    let mut connector = TestConnector::new(s.fake.ca_der());
    connector.offloadable = offload;
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 1024]);
    let mut cfg = CallConfig::new(Duplex::Half, 16_000, 24_000);
    cfg.voice = Some("ara");
    cfg.language_hint = Some("en");
    let bufs = CallBuffers {
        rx: &mut rx,
        tx: &mut tx,
        hold: &mut hold,
    };
    let mut call: Session<'_> = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        bufs,
        TestRng(7),
        RecSink::new(24_000, 1.0),
        &SystemClock,
    )
    .await
    .expect("dial");
    assert_eq!(connector.log.len(), 1);
    assert!(
        connector.log[0].ends_with("tls=true alpn=[]"),
        "{:?}",
        connector.log
    );

    let first = loud(speech_like(16_000, 1400, 11), 2.0);
    let second = loud(speech_like(16_000, 900, 12), 2.0);
    // The second utterance starts after the tap (at 4.2 s) and the hold-off.
    let voice = timeline(16_000, 12_000, &[(300, &first), (4700, &second)]);
    let board = Board {
        mic_rate: 16_000,
        speaker_rate: 24_000,
        half_duplex: true,
        voice,
        echo: None,
        taps_ms: vec![4200],
        hang_up_ms: 9500,
        hook: None,
        offload,
    };
    let trace = run(&mut call, board).await;

    // --- what the user saw ---------------------------------------------------------------
    let turns = trace.turns();
    use TurnState::*;
    assert_eq!(
        turns,
        [
            Listening,
            UserSpeaking,
            Thinking,
            BotSpeaking,
            Listening,
            UserSpeaking,
            Thinking,
            BotSpeaking,
            Listening
        ],
        "{:#?}",
        trace.events
    );
    let finals: Vec<&str> = trace
        .events
        .iter()
        .filter_map(|(_, e)| {
            if let Ev::User(t, true) = e {
                Some(t.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(finals, ["what is the weather like", "thank you"]);
    assert!(
        trace
            .bot_text()
            .ends_with("You are welcome — «пожалуйста»!"),
        "captions: {:?}",
        trace.bot_text()
    );
    assert!(trace.bot_text().starts_with("It is sunny"));
    let interrupted: Vec<&Ev> = trace
        .events
        .iter()
        .map(|(_, e)| e)
        .filter(|e| matches!(e, Ev::Interrupted(_)))
        .collect();
    assert_eq!(interrupted, [&Ev::Interrupted(InterruptReason::Tap)]);
    assert!(
        matches!(
            trace.events.last(),
            Some((_, Ev::Ended(EndReason::HungUp, 1000, _)))
        ),
        "{:?}",
        trace.events.last()
    );

    // --- the microphone was off while the bot spoke -----------------------------------------
    let speaking_from = trace.time_of(|e| *e == Ev::Turn(BotSpeaking)).unwrap();
    let tapped = trace.time_of(|e| matches!(e, Ev::Interrupted(_))).unwrap();
    assert!((4200..=4300).contains(&tapped), "tap handled at {tapped}");
    for (i, on) in trace.mic_on.iter().enumerate() {
        let t = i as u64 * 20;
        if t > speaking_from + 40 && t < tapped - 20 {
            assert!(
                !on,
                "mic on at {t} ms while the bot speaks ({speaking_from}..{tapped})"
            );
        }
    }

    // --- what reached the bot -------------------------------------------------------------
    let rec = s
        .fake
        .wait_recording("voice_call", T)
        .await
        .expect("call recording");
    // (a 16 kHz microphone goes to the wire as it is: `uplink_rate`)
    assert_eq!(rec.sample_rate, 16_000);
    let heard = bytes_to_samples(&rec.pcm);
    for (name, utterance) in [("first", &first), ("second", &second)] {
        let want = utterance.to_vec();
        let pos = find_by_correlation(&heard, &want);
        let (c, _) = correlation(
            &want,
            &heard[pos.saturating_sub(64)..(pos + want.len() + 64).min(heard.len())],
            128,
        );
        assert!(
            c > 0.98,
            "{name} utterance arrived (correlation {c:.3} at {pos})"
        );
    }
    // The microphone was streamed while it was on (minus the hold-off after each switch back
    // to listening), and nothing was sent while the bot spoke.
    let sent_ms = heard.len() as u64 * 1000 / u64::from(rec.sample_rate);
    let on_ms = trace.mic_on.iter().filter(|on| **on).count() as u64 * 20;
    assert!(
        sent_ms <= on_ms && sent_ms + 500 >= on_ms,
        "{sent_ms} ms of audio were sent, the mic was on for {on_ms} ms"
    );
    assert!(
        on_ms < 9500 - 2000 - 1000,
        "the mic was off during both answers ({on_ms} ms on)"
    );

    // --- what reached the user --------------------------------------------------------------
    let sink = call.sink().pushed();
    let reply1 = beeps(24_000, 4000);
    let reply2 = beeps(24_000, 1200);
    // The second answer arrived whole and sample-exact; of the first one only the part before
    // the tap was queued.
    let at2 = sink.len() - reply2.len();
    assert_eq!(&sink[at2..], &reply2[..], "second answer, sample-exact");
    let part1 = &sink[..at2];
    assert!(
        !part1.is_empty() && part1.len() < reply1.len(),
        "first answer was cut ({} of {})",
        part1.len(),
        reply1.len()
    );
    assert_eq!(
        part1,
        &reply1[..part1.len()],
        "the part of the first answer that was queued is exact"
    );
    assert_eq!(call.sink().with(|r| r.flushes), 2, "tap, hang-up");
    // The speaker really emitted both: the second one completely.
    let played2 = find_by_correlation(&trace.speaker, &reply2);
    let (c, _) = correlation(
        &reply2,
        &trace.speaker
            [played2.saturating_sub(64)..(played2 + reply2.len() + 64).min(trace.speaker.len())],
        128,
    );
    assert!(c > 0.99, "second answer was played (correlation {c:.3})");
    // After the tap the speaker went quiet within the fade.
    let tap_sample = (tapped as usize + 60) * 24;
    assert!(
        rms(&trace.speaker[tap_sample..tap_sample + 4800]) < 1.0,
        "silence after the tap"
    );

    // --- what the server saw of the protocol ------------------------------------------------
    let record = s.fake.calls().pop().unwrap();
    assert_eq!(
        (
            record.turns,
            record.interruptions,
            record.playback_completed
        ),
        (2, 0, 1)
    );
    assert_eq!(record.truncations.len(), 1, "{:?}", record.truncations);
    let heard_ms = record.truncations[0]["audio_end_ms"].as_u64().unwrap();
    let played_ms = tapped - speaking_from;
    assert!(
        heard_ms.abs_diff(played_ms) <= 200,
        "truncated at {heard_ms} ms, played for about {played_ms} ms"
    );
    assert_eq!(
        (record.closed_by.as_deref(), record.close_code),
        (Some("client"), Some(1000))
    );
    assert_eq!(record.session["voice"], "ara");
    assert_eq!(
        record.session["audio"]["input"]["transcription"]["language_hint"],
        "en"
    );
    assert_eq!(record.session["audio"]["input"]["format"]["rate"], 16_000);
    assert_eq!(record.session["audio"]["output"]["format"]["rate"], 24_000);
    assert!(record.session.get("instructions").is_none());
    let types: Vec<&str> = record
        .client_events
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    assert_eq!(
        types,
        [
            "session.update",
            "response.cancel",
            "conversation.item.truncate",
            "response.audio.delta.playback_completed"
        ],
        "client events"
    );
    assert!(
        record
            .server_events
            .contains(&"response.cancelled".to_owned()),
        "{:?}",
        record.server_events
    );
    assert_clean(&s.fake);
}

/// Offset in `hay` where `needle` correlates best (coarse search on a decimated envelope,
/// then refined).
fn find_by_correlation(hay: &[i16], needle: &[i16]) -> usize {
    assert!(
        hay.len() >= needle.len(),
        "recording ({}) shorter than the utterance ({})",
        hay.len(),
        needle.len()
    );
    let step = 16;
    let probe: Vec<f64> = needle.iter().step_by(step).map(|&s| s as f64).collect();
    let mut best = (f64::MIN, 0usize);
    let mut offset = 0;
    while offset + needle.len() <= hay.len() {
        let mut dot = 0.0;
        let mut energy = 1.0;
        for (k, p) in probe.iter().enumerate() {
            let h = hay[offset + k * step] as f64;
            dot += h * p;
            energy += h * h;
        }
        let score = dot / energy.sqrt();
        if score > best.0 {
            best = (score, offset);
        }
        offset += 4;
    }
    best.1
}

/// Full-duplex board without echo cancellation (ES8311 codec): the microphone hears the
/// speaker. The echo must not reach the server (its VAD would cut the bot off), yet the user
/// can talk over the bot.
#[tokio::test]
async fn full_duplex_without_aec_ducks_the_echo_and_detects_barge_in() {
    full_duplex_without_aec_ducks_the_echo_and_detects_barge_in_with(false).await
}

/// As [`full_duplex_without_aec_ducks_the_echo_and_detects_barge_in`], with the receive side offloaded to a task of its own (another thread).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_duplex_without_aec_ducks_the_echo_and_detects_barge_in_offloaded() {
    full_duplex_without_aec_ducks_the_echo_and_detects_barge_in_with(true).await
}

async fn full_duplex_without_aec_ducks_the_echo_and_detects_barge_in_with(offload: bool) {
    let s = setup(json!({"voice_pace": 1.5, "voice_type_first": true})).await;
    s.fake.script_voice(VoiceScript {
        user_transcript: Some("tell me a long story".into()),
        reply_transcript: Some("Once upon a time there was a station.".into()),
        reply_ms: Some(5000),
        ..Default::default()
    });
    s.fake.script_voice(VoiceScript {
        user_transcript: Some("stop, something else".into()),
        reply_transcript: Some("All right.".into()),
        reply_ms: Some(1000),
        ..Default::default()
    });

    let minted = mint(&s.device, &new_call_id(), 0).await;
    let secret = VoiceSecret::from_mint(&minted);
    let mut connector = TestConnector::new(s.fake.ca_der());
    connector.offloadable = offload;
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 1024]);
    let mut cfg = CallConfig::new(Duplex::FullNoAec, 16_000, 24_000);
    // The board's calibration: its speaker couples into the microphone at about -12 dB.
    let mut turn = audiokit::turn::TurnConfig::new(Duplex::FullNoAec, 16_000);
    turn.initial_coupling_db = -12;
    cfg.turn = Some(turn);
    let bufs = CallBuffers {
        rx: &mut rx,
        tx: &mut tx,
        hold: &mut hold,
    };
    let mut call: Session<'_> = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        bufs,
        TestRng(8),
        RecSink::new(24_000, 2.0),
        &SystemClock,
    )
    .await
    .expect("dial");

    let first = at_rms(speech_like(16_000, 1200, 21), 3000.0);
    // The interruption is spoken with a raised voice.
    let barge = at_rms(speech_like(16_000, 1200, 22), 9000.0);
    let voice = timeline(16_000, 12_000, &[(300, &first), (3600, &barge)]);
    // The speaker couples into the microphone at -14 dB with 20 ms of delay.
    let board = Board {
        mic_rate: 16_000,
        speaker_rate: 24_000,
        half_duplex: false,
        voice,
        echo: Some((0.2, 20)),
        taps_ms: vec![],
        hang_up_ms: 8500,
        hook: None,
        offload,
    };
    let trace = run(&mut call, board).await;

    use TurnState::*;
    let speaking_from = trace
        .time_of(|e| *e == Ev::Turn(BotSpeaking))
        .expect("the bot spoke");
    let barged = trace
        .time_of(|e| *e == Ev::Interrupted(InterruptReason::BargeIn))
        .unwrap_or_else(|| panic!("barge-in detected; events: {:#?}", trace.events));
    assert!(
        (3600..=4000).contains(&barged),
        "barge-in detected at {barged} ms (speech from 3600)"
    );
    assert!(speaking_from < 3000);
    // The echo really was there: the microphone picked up the bot.
    let echo_window =
        &trace.mic[(speaking_from as usize + 300) * 16..(speaking_from as usize + 900) * 16];
    assert!(
        rms(echo_window) > 300.0,
        "echo at the microphone: rms {:.0}",
        rms(echo_window)
    );

    let record = s.fake.calls().pop().unwrap();
    // The server VAD never heard the echo: it saw exactly the two user turns and never had to
    // interrupt a reply itself (the local barge-in cancelled it first).
    assert_eq!(
        (record.turns, record.interruptions),
        (2, 0),
        "server events: {:?}",
        record.server_events
    );
    assert_eq!(record.truncations.len(), 1);
    let heard_ms = record.truncations[0]["audio_end_ms"].as_u64().unwrap();
    assert!(
        heard_ms.abs_diff(barged - speaking_from) <= 250,
        "truncated at {heard_ms}, played about {}",
        barged - speaking_from
    );
    let finals: Vec<&str> = trace
        .events
        .iter()
        .filter_map(|(_, e)| {
            if let Ev::User(t, true) = e {
                Some(t.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(finals, ["tell me a long story", "stop, something else"]);
    assert_eq!(
        trace.turns().iter().filter(|t| **t == BotSpeaking).count(),
        2,
        "{:?}",
        trace.turns()
    );

    // The second answer played to its end although the microphone heard it all the time.
    let sink = call.sink().pushed();
    let reply2 = beeps(24_000, 1000);
    assert_eq!(&sink[sink.len() - reply2.len()..], &reply2[..]);
    let rec = s.fake.wait_recording("voice_call", T).await.unwrap();
    let heard = bytes_to_samples(&rec.pcm);
    // The interrupting utterance reached the server, apart from its first moments (detection
    // time) — compare from 300 ms in.
    assert_eq!(rec.sample_rate, 16_000);
    let want = barge[4800..].to_vec();
    let pos = find_by_correlation(&heard, &want);
    let (c, _) = correlation(
        &want,
        &heard[pos.saturating_sub(64)..(pos + want.len() + 64).min(heard.len())],
        128,
    );
    assert!(c > 0.9, "the interruption arrived (correlation {c:.3})");
    assert_clean(&s.fake);
}

/// Full duplex with echo cancellation or a headset: nothing is gated. What the microphone
/// records is what the server gets, sample for sample. When the user talks over the bot a
/// local VAD stops playback at once, although the playout buffer is tiny (0.5 s), the audio
/// deltas huge (2 s each) and the server's own `speech_started` therefore stuck behind seconds
/// of audio. Also: `type` first, and the older event names.
#[tokio::test]
async fn full_duplex_is_sample_exact_and_follows_server_barge_in() {
    full_duplex_is_sample_exact_and_follows_server_barge_in_with(false).await
}

/// As [`full_duplex_is_sample_exact_and_follows_server_barge_in`], with the receive side offloaded to a task of its own (another thread).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_duplex_is_sample_exact_and_follows_server_barge_in_offloaded() {
    full_duplex_is_sample_exact_and_follows_server_barge_in_with(true).await
}

async fn full_duplex_is_sample_exact_and_follows_server_barge_in_with(offload: bool) {
    let s = setup(json!({"voice_pace": 1.5, "voice_delta_ms": 2000, "voice_type_first": true, "voice_legacy_event_names": true})).await;
    s.fake.script_voice(VoiceScript {
        reply_ms: Some(6000),
        ..Default::default()
    });
    s.fake.script_voice(VoiceScript {
        reply_ms: Some(800),
        reply_transcript: Some("ok".into()),
        ..Default::default()
    });
    let minted = mint(&s.device, &new_call_id(), 0).await;
    let secret = VoiceSecret::from_mint(&minted);
    let mut connector = TestConnector::new(s.fake.ca_der());
    connector.offloadable = offload;
    // Small buffers: 512-byte reads, 20 ms audio frames, a 64-byte hold buffer.
    let (mut rx, mut tx, mut hold) = (vec![0u8; 512], vec![0u8; 1024], vec![0u8; 64]);
    let cfg = CallConfig::new(Duplex::Full, 24_000, 24_000);
    let bufs = CallBuffers {
        rx: &mut rx,
        tx: &mut tx,
        hold: &mut hold,
    };
    let mut call: Session<'_> = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        bufs,
        TestRng(9),
        RecSink::new(24_000, 0.5),
        &SystemClock,
    )
    .await
    .expect("dial");

    let first = loud(speech_like(24_000, 1000, 31), 2.0);
    let over = loud(speech_like(24_000, 900, 32), 2.0);
    let voice = timeline(24_000, 12_000, &[(200, &first), (3400, &over)]);
    let board = Board {
        mic_rate: 24_000,
        speaker_rate: 24_000,
        half_duplex: false,
        voice,
        echo: None,
        taps_ms: vec![],
        hang_up_ms: 7000,
        hook: None,
        offload,
    };
    let trace = run(&mut call, board).await;

    let barged = trace
        .time_of(|e| *e == Ev::Interrupted(InterruptReason::BargeIn))
        .expect("barge-in");
    assert!((3400..=3800).contains(&barged), "interrupted at {barged}");
    assert_eq!(
        trace
            .events
            .iter()
            .filter(|(_, e)| matches!(e, Ev::Interrupted(_)))
            .count(),
        1,
        "reported once"
    );
    let record = s.fake.calls().pop().unwrap();
    assert_eq!((record.turns, record.truncations.len()), (2, 1));
    assert!(record.interruptions <= 1);
    let types: Vec<&str> = record
        .client_events
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    assert_eq!(
        types,
        [
            "session.update",
            "response.cancel",
            "conversation.item.truncate",
            "response.audio.delta.playback_completed"
        ],
        "local barge-in"
    );
    assert!(
        record
            .server_events
            .contains(&"response.audio.delta".to_owned()),
        "legacy names in use: {:?}",
        record.server_events
    );

    // Sample-exact uplink: the recording is the microphone signal, except for the last
    // unfinished frame.
    let rec = s.fake.wait_recording("voice_call", T).await.unwrap();
    let heard = bytes_to_samples(&rec.pcm);
    assert!(
        heard.len() <= trace.mic.len() && heard.len() + 24 * 60 >= trace.mic.len(),
        "{} of {} samples",
        heard.len(),
        trace.mic.len()
    );
    assert!(
        heard == trace.mic[..heard.len()],
        "uplink audio is sample-exact"
    );

    // Downlink: the first answer is cut, the second complete and exact; the 0.5 s playout
    // buffer was never overrun although deltas carry 2 s each (RecSink::push asserts it).
    let sink = call.sink().pushed();
    let reply2 = beeps(24_000, 800);
    let at2 = sink.len() - reply2.len();
    assert_eq!(&sink[at2..], &reply2[..]);
    let reply1 = beeps(24_000, 6000);
    assert!(at2 > 24_000 && at2 < reply1.len());
    assert_eq!(&sink[..at2], &reply1[..at2]);
    assert!(trace.bot_text().ends_with("ok"));
    assert_clean(&s.fake);
}

/// Tiny TLS records, a server slower than real time, and a 16 kHz speaker.
#[tokio::test]
async fn tiny_chunks_slow_server_and_a_16k_speaker() {
    tiny_chunks_slow_server_and_a_16k_speaker_with(false).await
}

/// As [`tiny_chunks_slow_server_and_a_16k_speaker`], with the receive side offloaded to a task of its own (another thread).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tiny_chunks_slow_server_and_a_16k_speaker_offloaded() {
    tiny_chunks_slow_server_and_a_16k_speaker_with(true).await
}

async fn tiny_chunks_slow_server_and_a_16k_speaker_with(offload: bool) {
    let s = setup(json!({"voice_pace": 4.0, "voice_delta_ms": 100})).await;
    s.fake.script_voice(VoiceScript {
        reply_ms: Some(1500),
        reply_transcript: Some("Короткий ответ.".into()),
        ..Default::default()
    });
    let minted = mint(&s.device, &new_call_id(), 0).await;
    let secret = VoiceSecret::from_mint(&minted);
    let mut connector = TestConnector::new(s.fake.ca_der());
    connector.offloadable = offload;
    // The client reads 3 bytes at a time and writes 5 at a time, too.
    connector.read_chunk = 3;
    connector.write_chunk = 5;
    let (mut rx, mut tx, mut hold) = (vec![0u8; 1024], vec![0u8; 2048], vec![0u8; 256]);
    let cfg = CallConfig::new(Duplex::Half, 16_000, 16_000);
    let bufs = CallBuffers {
        rx: &mut rx,
        tx: &mut tx,
        hold: &mut hold,
    };
    let mut call: Session<'_> = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        bufs,
        TestRng(10),
        RecSink::new(16_000, 1.0),
        &SystemClock,
    )
    .await
    .expect("dial");
    // 64-byte TLS records with a pause after each: about half real-time for the audio.
    s.fake.set_net_faults(fakegrok::state::NetFaultsConfig {
        write_chunk: 64,
        tcp_chunk: 0,
        chunk_delay_ms: 1,
    });

    let first = loud(speech_like(16_000, 800, 41), 2.0);
    let voice = timeline(16_000, 12_000, &[(200, &first)]);
    let board = Board {
        mic_rate: 16_000,
        speaker_rate: 16_000,
        half_duplex: true,
        voice,
        echo: None,
        taps_ms: vec![],
        hang_up_ms: 9000,
        hook: None,
        offload,
    };
    let trace = run(&mut call, board).await;

    let sink = call.sink().pushed();
    let want = resample(&beeps(24_000, 1500), 24_000, 16_000);
    assert_eq!(sink.len(), want.len());
    assert!(
        sink == want,
        "bot audio resampled to 16 kHz in a stream equals the offline conversion"
    );
    assert_eq!(trace.bot_text(), "Короткий ответ.");
    use TurnState::*;
    assert_eq!(
        trace.turns(),
        [Listening, UserSpeaking, Thinking, BotSpeaking, Listening],
        "{:#?}",
        trace.events
    );
    let record = s.fake.calls().pop().unwrap();
    assert_eq!((record.turns, record.playback_completed), (1, 1));
    assert_clean(&s.fake);
}

/// Hanging up while an answer is still coming in: what is found on the way to the close frame
/// is nobody's any more. (It used to stay where it was — and a caption buffer that nobody
/// empties came back from every step at once: a loop without a wait, which no time-out ends.
/// On the device: a watchdog reset 8 s after hanging up.)
#[test]
fn hanging_up_while_an_answer_arrives_comes_back() {
    let (done, finished) = std::sync::mpsc::channel();
    // (in a thread of its own: a loop without a wait cannot be timed out from inside)
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // The answer is sent ten times faster than it is spoken, and the playout holds three
            // seconds: the rest of it, captions included, waits in the socket when the user
            // hangs up — and hanging up makes room for three more seconds of it.
            let s = setup(json!({"voice_pace": 10.0, "voice_delta_ms": 100})).await;
            s.fake.script_voice(VoiceScript {
                user_transcript: Some("tell me a long story".into()),
                reply_transcript: Some("Once upon a time there was a station on a desk that listened to everything that was said to it, and answered at great length, one sentence after the other, without ever taking a breath, until somebody had enough of it and hung up in the middle of a word. ".repeat(3)),
                reply_ms: Some(8000),
                ..Default::default()
            });
            let minted = mint(&s.device, &new_call_id(), 0).await;
            let secret = VoiceSecret::from_mint(&minted);
            let mut connector = TestConnector::new(s.fake.ca_der());
            let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 1024]);
            let cfg = CallConfig::new(Duplex::Half, 16_000, 24_000);
            let mut call: Session<'_> = CallSession::dial(
                &mut connector,
                &secret,
                &cfg,
                CallBuffers {
                    rx: &mut rx,
                    tx: &mut tx,
                    hold: &mut hold,
                },
                TestRng(7),
                RecSink::new(24_000, 3.0),
                &SystemClock,
            )
            .await
            .expect("dial");
            let first = loud(speech_like(16_000, 1400, 11), 2.0);
            let board = Board {
                mic_rate: 16_000,
                speaker_rate: 24_000,
                half_duplex: true,
                voice: timeline(16_000, 8_000, &[(300, &first)]),
                echo: None,
                taps_ms: vec![],
                // (the bot begins about 2.3 s in)
                hang_up_ms: 3300,
                hook: None,
                offload: false,
            };
            let trace = run(&mut call, board).await;
            assert!(
                trace.turns().contains(&TurnState::BotSpeaking),
                "{:?}",
                trace.events
            );
            assert!(
                matches!(trace.events.last(), Some((_, Ev::Ended(EndReason::HungUp, 1000, _)))),
                "{:?}",
                trace.events.last()
            );
        });
        let _ = done.send(());
    });
    finished
        .recv_timeout(Duration::from_secs(30))
        .expect("hanging up never came back");
}

async fn dial_plain<'b>(
    s: &Setup,
    attempt: u32,
    call_id: &str,
    bufs: CallBuffers<'b>,
    cfg: &CallConfig<'_>,
) -> Result<Session<'b>, CallError> {
    let minted = mint(&s.device, call_id, attempt).await;
    let secret = VoiceSecret::from_mint(&minted);
    let mut connector = TestConnector::new(s.fake.ca_der());
    CallSession::dial(
        &mut connector,
        &secret,
        cfg,
        bufs,
        TestRng(attempt as u64 + 100),
        RecSink::new(24_000, 1.0),
        &SystemClock,
    )
    .await
}

async fn until_ended(call: &mut Session<'_>) -> (Vec<Ev>, Ev) {
    let mut seen = Vec::new();
    loop {
        let event = own(tokio::time::timeout(T, call.next_event())
            .await
            .expect("event in time"));
        if matches!(event, Ev::Ended(..)) {
            return (seen, event);
        }
        seen.push(event);
    }
}

async fn until_ready(call: &mut Session<'_>) {
    loop {
        if own(tokio::time::timeout(T, call.next_event())
            .await
            .expect("event in time"))
            == Ev::Ready
        {
            return;
        }
    }
}

/// A call that can no longer send, or that hears nothing from the server any more, ends as
/// dropped — it does not go on looking alive.
#[tokio::test]
async fn a_dead_path_ends_the_call() {
    // (the server pings often, so that the watchdog of the receiving side is armed at once)
    let s = setup(json!({"voice_ping_interval_ms": 200})).await;
    for dead in ["send", "receive"] {
        let call_id = new_call_id();
        let mut cfg = CallConfig::new(Duplex::Half, 24_000, 24_000);
        cfg.silence_timeout = embassy_time::Duration::from_secs(2);
        let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
        let minted = mint(&s.device, &call_id, 0).await;
        let secret = VoiceSecret::from_mint(&minted);
        let mut connector = TestConnector::new(s.fake.ca_der());
        let mut call: Session<'_> = CallSession::dial(
            &mut connector,
            &secret,
            &cfg,
            CallBuffers {
                rx: &mut rx,
                tx: &mut tx,
                hold: &mut hold,
            },
            TestRng(7),
            RecSink::new(24_000, 1.0),
            &SystemClock,
        )
        .await
        .unwrap();
        until_ready(&mut call).await;
        // (the line is watched once the server has pinged: let some pings arrive)
        let _ = tokio::time::timeout(Duration::from_millis(700), async {
            loop {
                call.next_event().await;
            }
        })
        .await;
        let began = std::time::Instant::now();
        let stats = connector.last_stats.clone();
        if dead == "send" {
            stats
                .stall_writes
                .store(true, std::sync::atomic::Ordering::Relaxed);
            // the microphone goes on; the session's buffer fills, and then the write waits
            let mut failed = false;
            for _ in 0..400 {
                if call.push_mic(&[1000i16; 480]).await.is_err() {
                    failed = true;
                    break;
                }
            }
            assert!(failed, "the microphone's audio was taken for ever");
            assert!(
                began.elapsed() < Duration::from_secs(8),
                "{:?}",
                began.elapsed()
            );
        } else {
            stats
                .stall_reads
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        // The call goes on as a station runs it: the microphone delivers a block every 20 ms,
        // and each time the wait for the next event starts again. (A rule that only applies
        // when a timer inside that wait has run out never applies then.)
        let ended = loop {
            assert!(
                began.elapsed() < Duration::from_secs(8),
                "{dead}: the call goes on"
            );
            match tokio::time::timeout(Duration::from_millis(20), call.next_event()).await {
                Ok(event) => {
                    if let Ev::Ended(..) = own(event) {
                        break own(call.next_event().await);
                    }
                }
                Err(_) => {
                    let _ = call.push_mic(&[0i16; 480]).await;
                }
            }
        };
        let Ev::Ended(reason, code, _) = ended else {
            unreachable!()
        };
        assert_eq!((reason, code), (EndReason::Dropped, 0), "{dead}");
        assert!(
            began.elapsed() < Duration::from_secs(8),
            "{dead}: {:?}",
            began.elapsed()
        );
        assert!(matches!(
            call.push_mic(&[0i16; 480]).await,
            Err(CallError::Ended)
        ));
    }
}

/// A dropped connection is reported as such, and stays so.
#[tokio::test]
async fn drop_mid_call() {
    let s = setup(json!({})).await;
    let cfg = CallConfig::new(Duplex::Half, 24_000, 24_000);
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
    let mut call = dial_plain(
        &s,
        0,
        &new_call_id(),
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        &cfg,
    )
    .await
    .unwrap();
    until_ready(&mut call).await;
    call.push_mic(&[0i16; 480]).await.unwrap();
    s.fake.call_command(None, CallCommand::Drop).unwrap();
    let (_, ended) = until_ended(&mut call).await;
    let Ev::Ended(reason, code, _) = ended else {
        unreachable!()
    };
    assert_eq!((reason, code), (EndReason::Dropped, 0));
    assert!(matches!(
        call.push_mic(&[0i16; 480]).await,
        Err(CallError::Ended)
    ));
    // It keeps saying so.
    assert!(matches!(
        own(call.next_event().await),
        Ev::Ended(EndReason::Dropped, ..)
    ));
    assert_clean(&s.fake);
}

#[tokio::test]
async fn close_codes_refusals_and_dial_errors() {
    let s = setup(json!({})).await;
    let cfg = CallConfig::new(Duplex::Half, 24_000, 24_000);

    for (code, reason, want) in [
        (1008u16, "concurrent session", EndReason::ConcurrentSession),
        (1008, "minute limit reached", EndReason::MinuteLimit),
        (4999, "custom", EndReason::Closed),
        (1000, "", EndReason::Closed),
        (1011, "internal error", EndReason::Dropped),
    ] {
        let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
        let mut call = dial_plain(
            &s,
            0,
            &new_call_id(),
            CallBuffers {
                rx: &mut rx,
                tx: &mut tx,
                hold: &mut hold,
            },
            &cfg,
        )
        .await
        .unwrap();
        until_ready(&mut call).await;
        s.fake
            .call_command(
                None,
                CallCommand::Close {
                    code,
                    reason: reason.into(),
                },
            )
            .unwrap();
        let (_, ended) = until_ended(&mut call).await;
        assert_eq!(ended, Ev::Ended(want, code, reason.to_owned()));
    }

    // Refused at the door: an error event, then close 4435 with the refusal code.
    s.fake
        .inner
        .st()
        .voice
        .dial_refusals
        .push_back("bot_call_unavailable".into());
    {
        let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
        let mut call = dial_plain(
            &s,
            0,
            &new_call_id(),
            CallBuffers {
                rx: &mut rx,
                tx: &mut tx,
                hold: &mut hold,
            },
            &cfg,
        )
        .await
        .unwrap();
        let (seen, ended) = until_ended(&mut call).await;
        assert!(
            matches!(&seen[..], [Ev::Error(code, _)] if code == "bot_call_unavailable"),
            "{seen:?}"
        );
        assert_eq!(
            ended,
            Ev::Ended(EndReason::Refused, 4435, "bot_call_unavailable".into())
        );
    }
    s.fake.clear_violations();

    // An error event during the call is reported and the call goes on.
    {
        let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
        let mut call = dial_plain(
            &s,
            0,
            &new_call_id(),
            CallBuffers {
                rx: &mut rx,
                tx: &mut tx,
                hold: &mut hold,
            },
            &cfg,
        )
        .await
        .unwrap();
        until_ready(&mut call).await;
        s.fake
            .call_command(
                None,
                CallCommand::Error {
                    code: "usage_exhausted".into(),
                    message: "You are out of voice minutes.".into(),
                },
            )
            .unwrap();
        loop {
            match own(tokio::time::timeout(T, call.next_event()).await.unwrap()) {
                Ev::Error(code, message) => {
                    assert_eq!(
                        (code.as_str(), message.as_str()),
                        ("usage_exhausted", "You are out of voice minutes.")
                    );
                    break;
                }
                Ev::Ended(..) => panic!("ended"),
                _ => {}
            }
        }
        call.hang_up().await;
        assert!(matches!(
            own(call.next_event().await),
            Ev::Ended(EndReason::HungUp, 1000, _)
        ));
    }

    // A secret is good for one dial; the second one is refused as unauthenticated.
    let minted = mint(&s.device, &new_call_id(), 0).await;
    let secret = VoiceSecret::from_mint(&minted);
    for round in 0..2 {
        let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
        let mut connector = TestConnector::new(s.fake.ca_der());
        let mut call: Session<'_> = CallSession::dial(
            &mut connector,
            &secret,
            &cfg,
            CallBuffers {
                rx: &mut rx,
                tx: &mut tx,
                hold: &mut hold,
            },
            TestRng(5),
            RecSink::new(24_000, 1.0),
            &SystemClock,
        )
        .await
        .unwrap();
        if round == 0 {
            until_ready(&mut call).await;
            call.hang_up().await;
        } else {
            let (_, ended) = until_ended(&mut call).await;
            assert_eq!(
                ended,
                Ev::Ended(EndReason::Refused, 4435, "unauthenticated".into())
            );
        }
    }
    s.fake.clear_violations();

    // An expired secret is not even dialled; nor is a bad URL; a wrong path fails the upgrade.
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
    let mut connector = TestConnector::new(s.fake.ca_der());
    let expired = VoiceSecret {
        expires_at_unix_seconds: 1_600_000_000,
        ..secret
    };
    let r: Result<Session<'_>, _> = CallSession::dial(
        &mut connector,
        &expired,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        TestRng(5),
        RecSink::new(24_000, 1.0),
        &SystemClock,
    )
    .await;
    assert_eq!(r.err(), Some(CallError::SecretExpired));
    let bad = VoiceSecret {
        websocket_url: "api.x.ai/v1/realtime",
        ..secret
    };
    let r: Result<Session<'_>, _> = CallSession::dial(
        &mut connector,
        &bad,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        TestRng(5),
        RecSink::new(24_000, 1.0),
        &SystemClock,
    )
    .await;
    assert_eq!(r.err(), Some(CallError::BadUrl));
    assert!(connector.log.is_empty());
    let url = format!("{}/v1/elsewhere", s.fake.urls().xai_ws);
    let wrong = VoiceSecret {
        websocket_url: &url,
        ..secret
    };
    let r: Result<Session<'_>, _> = CallSession::dial(
        &mut connector,
        &wrong,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        TestRng(5),
        RecSink::new(24_000, 1.0),
        &SystemClock,
    )
    .await;
    assert!(matches!(
        r.err(),
        Some(CallError::Handshake(
            grokvoice::ws::HandshakeError::Status { status: 404, .. }
        ))
    ));
    // The plain probe answer of the realtime URL is reported with its body.
    let nobody = TestConnector::new(s.fake.ca_der())
        .connect(&grokvoice::Target {
            host: "127.0.0.1",
            port: 1,
            tls: false,
            alpn: &[],
        })
        .await;
    assert!(nobody.is_err());
    let unreachable = VoiceSecret {
        websocket_url: "ws://127.0.0.1:1/v1/realtime",
        ..secret
    };
    let r: Result<Session<'_>, _> = CallSession::dial(
        &mut connector,
        &unreachable,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        TestRng(5),
        RecSink::new(24_000, 1.0),
        &SystemClock,
    )
    .await;
    assert_eq!(r.err(), Some(CallError::Connect));
    let small = CallBuffers {
        rx: &mut [0u8; 100],
        tx: &mut [0u8; 4096],
        hold: &mut [0u8; 512],
    };
    let minted = mint(&s.device, &new_call_id(), 0).await;
    let r: Result<Session<'_>, _> = CallSession::dial(
        &mut connector,
        &VoiceSecret::from_mint(&minted),
        &cfg,
        small,
        TestRng(5),
        RecSink::new(24_000, 1.0),
        &SystemClock,
    )
    .await;
    assert_eq!(r.err(), Some(CallError::BufferTooSmall));
    let odd = CallConfig::new(Duplex::Half, 22_050, 24_000);
    let minted = mint(&s.device, &new_call_id(), 0).await;
    let r: Result<Session<'_>, _> = CallSession::dial(
        &mut connector,
        &VoiceSecret::from_mint(&minted),
        &odd,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        TestRng(5),
        RecSink::new(24_000, 1.0),
        &SystemClock,
    )
    .await;
    assert_eq!(r.err(), Some(CallError::UnsupportedRate));
}

/// App-run call: the client supplies prompt and tools, asks for the greeting, and answers the
/// model's tool call.
#[tokio::test]
async fn app_run_call_with_a_tool_round_trip() {
    let s = setup(json!({"voice_pace": 8.0})).await;
    let minted: pb::MintSandVoiceCallSecretResponse = s
        .device
        .call(
            Profile::User,
            svc::MINT_SAND_VOICE_CALL_SECRET,
            &pb::MintSandVoiceCallSecretRequest::default(),
        )
        .await
        .unwrap();
    let secret = VoiceSecret::from_mint(&minted);
    assert!(!secret.server_run);
    let mut connector = TestConnector::new(s.fake.ca_der());
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
    let mut cfg = CallConfig::new(Duplex::Full, 24_000, 24_000);
    cfg.instructions = Some("You are \"Grok\".\nKeep answers short.");
    cfg.tools_json =
        Some(r#"[{"type":"function","name":"send_task","parameters":{"type":"object"}}]"#);
    let mut call: Session<'_> = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        TestRng(3),
        RecSink::new(24_000, 30.0),
        &SystemClock,
    )
    .await
    .unwrap();
    until_ready(&mut call).await;

    // The greeting.
    s.fake.script_voice(VoiceScript {
        reply_ms: Some(300),
        reply_transcript: Some("Hi!".into()),
        ..Default::default()
    });
    call.request_response(Some("Greet the user in one short sentence."))
        .await
        .unwrap();
    // Then the user asks for something that needs a tool.
    s.fake.script_voice(VoiceScript {
        tool_name: Some("send_task".into()),
        tool_arguments: Some(r#"{"request":"water the plants"}"#.into()),
        ..Default::default()
    });
    s.fake.script_voice(VoiceScript {
        reply_ms: Some(300),
        reply_transcript: Some("Done.".into()),
        ..Default::default()
    });
    let mut said = String::new();
    let mut tool = None;
    let mut spoke = false;
    let speech = loud(speech_like(24_000, 500, 5), 2.0);
    let mut fed = false;
    let deadline = tokio::time::Instant::now() + T;
    while !(said.ends_with("Done.") && spoke) {
        let event = own(tokio::time::timeout_at(deadline, call.next_event())
            .await
            .expect("event in time"));
        match event {
            Ev::BotText(t) => said.push_str(&t),
            Ev::BotAudio(_) => spoke = true,
            Ev::BotTextDone if !fed => {
                fed = true;
                spoke = false;
                call.push_mic(&speech).await.unwrap();
                call.push_mic(&vec![0i16; 24_000]).await.unwrap();
            }
            Ev::Tool(call_id, name, arguments) => {
                assert_eq!(
                    (name.as_str(), arguments.as_str()),
                    ("send_task", r#"{"request":"water the plants"}"#)
                );
                call.send_tool_result(&call_id, r#"{"ok":true,"note":"line1\nline2"}"#)
                    .await
                    .unwrap();
                tool = Some(call_id);
            }
            Ev::Ended(..) => panic!("ended: {event:?}"),
            _ => {}
        }
    }
    assert_eq!(said, "Hi!Done.");
    assert!(tool.is_some());
    call.hang_up().await;
    let record = s.fake.calls().pop().unwrap();
    assert_eq!(
        record.session["instructions"],
        "You are \"Grok\".\nKeep answers short."
    );
    assert_eq!(record.session["tools"][0]["name"], "send_task");
    assert_eq!(record.session["resumption"]["enabled"], true);
    let created: Vec<&serde_json::Value> = record
        .client_events
        .iter()
        .filter(|e| e["type"] == "conversation.item.create")
        .collect();
    assert_eq!(
        created[0]["item"]["output"],
        "{\"ok\":true,\"note\":\"line1\\nline2\"}"
    );
    assert_eq!(
        record.client_events[1]["response"]["instructions"],
        "Greet the user in one short sentence."
    );
    assert_eq!(
        record.playback_completed, 0,
        "app-run calls do not report playback"
    );
    assert_clean(&s.fake);
}

/// What an app-run call's tools need to know of the session: whether the response that
/// called a tool has spoken, when the line is free for a `response.create` of the client's,
/// how many responses began; arguments cut by the hold buffer are flagged; news goes in as
/// `async_update.add` and the service answers it with a response of its own.
#[tokio::test]
async fn what_the_tools_of_a_call_see() {
    let s = setup(json!({"voice_pace": 8.0, "voice_strict_tools": true})).await;
    let minted: pb::MintSandVoiceCallSecretResponse = s
        .device
        .call(
            Profile::User,
            svc::MINT_SAND_VOICE_CALL_SECRET,
            &pb::MintSandVoiceCallSecretRequest::default(),
        )
        .await
        .unwrap();
    let secret = VoiceSecret::from_mint(&minted);
    let mut connector = TestConnector::new(s.fake.ca_der());
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
    let mut cfg = CallConfig::new(Duplex::Full, 24_000, 24_000);
    cfg.instructions = Some("You are Grok.");
    cfg.tools_json = Some(r#"[{"type":"function","name":"search_conversations","parameters":{"type":"object"}}]"#);
    let sink = RecSink::new(24_000, 30.0);
    let speaker = sink.clone();
    let mut call: Session<'_> = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        TestRng(9),
        sink,
        &SystemClock,
    )
    .await
    .unwrap();
    until_ready(&mut call).await;
    assert!(call.line_free() && !call.spoke_this_response());

    // The bot says something, then calls a tool in the same response.
    s.fake.script_voice(VoiceScript {
        reply_ms: Some(400),
        reply_transcript: Some("One moment.".into()),
        tool_name: Some("search_conversations".into()),
        tool_arguments: Some(r#"{"query":"x"}"#.into()),
        speak_then_call: true,
        ..Default::default()
    });
    call.request_response(None).await.unwrap();
    let deadline = tokio::time::Instant::now() + T;
    let mut block = [0i16; 480];
    let begun = loop {
        let event = tokio::time::timeout_at(deadline, call.next_event())
            .await
            .expect("the tool call in time");
        if let CallEvent::ToolCall { truncated, .. } = event {
            assert!(!truncated);
            break call.responses_begun();
        }
        speaker.pop(&mut block);
    };
    assert!(call.spoke_this_response(), "the response spoke before the call");
    assert!(call.response_active() && !call.line_free());
    // The response ends and its audio is played: the line is free.
    while !call.line_free() {
        if let Ok(e) = tokio::time::timeout(std::time::Duration::from_millis(10), call.next_event()).await {
            assert!(!matches!(e, CallEvent::Ended { .. }));
        }
        speaker.pop(&mut block);
        assert!(tokio::time::Instant::now() < deadline, "the line is free in time");
    }
    assert_eq!(call.responses_begun(), begun, "the strict service did not answer by itself");

    // News: the service begins a response of its own for it.
    call.send_async_update("seeded-nudge-1", "work_landed", "The \"answer\" is 42.", 1_234)
        .await
        .unwrap();
    while call.responses_begun() == begun || call.response_active() {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(10), call.next_event()).await;
        speaker.pop(&mut block);
        assert!(tokio::time::Instant::now() < deadline, "the news is spoken in time");
    }
    let updates = s.fake.inner.st().voice.async_updates.clone();
    assert_eq!(
        updates,
        [json!({"type": "async_update.add", "event_id": "seeded-nudge-1", "async_update": {
            "topic": "work_landed",
            "payload": [{"message": {"type": "text", "content": "The \"answer\" is 42."}, "timestampMs": 1234}]}})]
    );

    // Arguments longer than the hold buffer arrive cut, and say so.
    s.fake.script_voice(VoiceScript {
        tool_name: Some("search_conversations".into()),
        tool_arguments: Some(format!(r#"{{"query":"{}"}}"#, "x".repeat(700))),
        ..Default::default()
    });
    call.request_response(None).await.unwrap();
    loop {
        let event = tokio::time::timeout_at(deadline, call.next_event())
            .await
            .expect("the second tool call in time");
        if let CallEvent::ToolCall { truncated, arguments, .. } = event {
            assert!(truncated && arguments.len() <= 512, "{} bytes", arguments.len());
            break;
        }
    }
    call.hang_up().await;
    let record = s.fake.calls().pop().unwrap();
    assert_eq!(
        record.client_events.iter().filter(|e| e["type"] == "response.create").count(),
        2
    );
    assert_clean(&s.fake);
}

/// The longest `send_task` request, in Russian, reaches the tools whole through a hold buffer
/// of [`CALL_HOLD`]: as plain UTF-8 with JSON escapes, and with every character a `\uXXXX`
/// (the worst case, 12 kB). One byte more than the buffer is still cut, and says so.
#[tokio::test]
async fn a_long_russian_task_fits_the_call_hold() {
    let s = setup(json!({"voice_pace": 8.0})).await;
    let minted: pb::MintSandVoiceCallSecretResponse = s
        .device
        .call(
            Profile::User,
            svc::MINT_SAND_VOICE_CALL_SECRET,
            &pb::MintSandVoiceCallSecretRequest::default(),
        )
        .await
        .unwrap();
    let secret = VoiceSecret::from_mint(&minted);
    let mut connector = TestConnector::new(s.fake.ca_der());
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; CALL_HOLD]);
    let mut cfg = CallConfig::new(Duplex::Full, 24_000, 24_000);
    cfg.instructions = Some("You are Grok.");
    cfg.tools_json = Some(r#"[{"type":"function","name":"send_task","parameters":{"type":"object"}}]"#);
    let sink = RecSink::new(24_000, 30.0);
    let mut call: Session<'_> = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        TestRng(9),
        sink,
        &SystemClock,
    )
    .await
    .unwrap();
    until_ready(&mut call).await;

    // 2000 characters: Cyrillic, quotes, line breaks, a backslash
    let phrase = "Напиши \"отчёт\" о погоде\nв Москве \\ и ";
    let request: String = phrase.chars().cycle().take(TASK_REQUEST_MAX).collect::<String>();
    let request = request.trim().to_string();
    let plain = serde_json::to_string(&json!({"request": request})).unwrap();
    // every character escaped, as a server that writes ASCII only would
    let mut escaped = String::from(r#"{"request":""#);
    for u in request.encode_utf16() {
        escaped.push_str(&format!("\\u{u:04x}"));
    }
    escaped.push_str(r#""}"#);
    assert!(escaped.len() > 11_900, "{}", escaped.len());
    let too_long = format!(r#"{{"request":"x{}"}}"#, "я".repeat((CALL_HOLD - 14) / 2));
    assert_eq!(too_long.len(), CALL_HOLD + 1);

    let deadline = tokio::time::Instant::now() + T;
    for (what, sent, whole) in [("plain", &plain, true), ("escaped", &escaped, true), ("too long", &too_long, false)] {
        s.fake.script_voice(VoiceScript {
            tool_name: Some("send_task".into()),
            tool_arguments: Some(sent.clone()),
            ..Default::default()
        });
        call.request_response(None).await.unwrap();
        loop {
            let event = tokio::time::timeout_at(deadline, call.next_event())
                .await
                .expect("the tool call in time");
            if let CallEvent::ToolCall { name, arguments, truncated, .. } = event {
                assert_eq!(name, "send_task");
                if whole {
                    assert!(!truncated, "{what}");
                    assert_eq!(arguments, sent.as_str(), "{what}");
                    assert_eq!(task_request(arguments).as_deref(), Ok(request.as_str()), "{what}");
                } else {
                    assert!(truncated, "{what}");
                    assert!(sent.starts_with(arguments) && arguments.len() <= CALL_HOLD, "{what}");
                }
                break;
            }
            assert!(!matches!(event, CallEvent::Ended { .. }), "{what}: {event:?}");
        }
    }
    call.hang_up().await;
    assert_clean(&s.fake);
}

/// Without local detection the client follows the server's VAD: `speech_started` during a
/// reply stops playback and the client reports how much was heard; it does not cancel (the
/// server already did).
#[tokio::test]
async fn server_side_barge_in() {
    server_side_barge_in_with(false).await
}

/// As [`server_side_barge_in`], with the receive side offloaded to a task of its own (another thread).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_side_barge_in_offloaded() {
    server_side_barge_in_with(true).await
}

async fn server_side_barge_in_with(offload: bool) {
    let s = setup(json!({"voice_pace": 1.2})).await;
    s.fake.script_voice(VoiceScript {
        reply_ms: Some(5000),
        ..Default::default()
    });
    s.fake.script_voice(VoiceScript {
        reply_ms: Some(400),
        ..Default::default()
    });
    let minted = mint(&s.device, &new_call_id(), 0).await;
    let secret = VoiceSecret::from_mint(&minted);
    let mut connector = TestConnector::new(s.fake.ca_der());
    connector.offloadable = offload;
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
    let mut cfg = CallConfig::new(Duplex::Full, 24_000, 24_000);
    cfg.local_barge_in = false;
    let bufs = CallBuffers {
        rx: &mut rx,
        tx: &mut tx,
        hold: &mut hold,
    };
    let mut call: Session<'_> = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        bufs,
        TestRng(12),
        RecSink::new(24_000, 10.0),
        &SystemClock,
    )
    .await
    .expect("dial");
    let first = at_rms(speech_like(24_000, 800, 51), 4000.0);
    let over = at_rms(speech_like(24_000, 700, 52), 4000.0);
    let voice = timeline(24_000, 12_000, &[(200, &first), (3000, &over)]);
    let board = Board {
        mic_rate: 24_000,
        speaker_rate: 24_000,
        half_duplex: false,
        voice,
        echo: None,
        taps_ms: vec![],
        hang_up_ms: 6000,
        hook: None,
        offload,
    };
    let trace = run(&mut call, board).await;
    let barged = trace
        .time_of(|e| *e == Ev::Interrupted(InterruptReason::BargeIn))
        .expect("server barge-in");
    assert!((3000..=3400).contains(&barged), "interrupted at {barged}");
    let record = s.fake.calls().pop().unwrap();
    assert_eq!(
        (record.turns, record.interruptions, record.truncations.len()),
        (2, 1, 1)
    );
    let types: Vec<&str> = record
        .client_events
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    assert_eq!(
        types,
        [
            "session.update",
            "conversation.item.truncate",
            "response.audio.delta.playback_completed"
        ],
        "the server cancelled; the client only truncates"
    );
    let speaking_from = trace
        .time_of(|e| *e == Ev::Turn(TurnState::BotSpeaking))
        .unwrap();
    let heard_ms = record.truncations[0]["audio_end_ms"].as_u64().unwrap();
    assert!(
        heard_ms.abs_diff(barged - speaking_from) <= 250,
        "truncated at {heard_ms}, played about {}",
        barged - speaking_from
    );
    assert_clean(&s.fake);
}

/// Push-to-talk with `mute`: on muting, half a second of silence is appended once so that the
/// server VAD closes the turn; while muted nothing is sent.
#[tokio::test]
async fn mute_closes_the_turn_and_stops_the_uplink() {
    let s = setup(json!({"voice_pace": 8.0})).await;
    s.fake.script_voice(VoiceScript {
        user_transcript: Some("push to talk".into()),
        reply_ms: Some(300),
        ..Default::default()
    });
    let cfg = CallConfig::new(Duplex::Full, 24_000, 24_000);
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 512]);
    let bufs = CallBuffers {
        rx: &mut rx,
        tx: &mut tx,
        hold: &mut hold,
    };
    let mut call = dial_plain(&s, 0, &new_call_id(), bufs, &cfg).await.unwrap();
    until_ready(&mut call).await;

    // The button is held for 0.8 s of speech and released: no trailing silence is recorded.
    let speech = at_rms(speech_like(24_000, 800, 61), 4000.0);
    for frame in speech.chunks(480) {
        call.push_mic(frame).await.unwrap();
    }
    call.mute(true).await.unwrap();
    assert!(!call.mic_wanted());
    // Whatever the microphone picks up while muted stays here.
    for _ in 0..50 {
        call.push_mic(&[3000i16; 480]).await.unwrap();
    }
    // The server took the turn from the appended silence alone.
    let mut heard = None;
    let deadline = tokio::time::Instant::now() + T;
    while heard.is_none() {
        match own(tokio::time::timeout_at(deadline, call.next_event())
            .await
            .expect("the turn ends"))
        {
            Ev::User(text, true) => heard = Some(text),
            Ev::Ended(..) => panic!("ended"),
            _ => {}
        }
    }
    assert_eq!(heard.as_deref(), Some("push to talk"));
    // Muting twice adds nothing; unmuting lets audio through again.
    call.mute(true).await.unwrap();
    call.mute(false).await.unwrap();
    assert!(call.mic_wanted());
    call.push_mic(&[7i16; 960]).await.unwrap();
    call.hang_up().await;

    let rec = s.fake.wait_recording("voice_call", T).await.unwrap();
    let got = bytes_to_samples(&rec.pcm);
    let mut want = speech.clone();
    want.extend(std::iter::repeat_n(0i16, 12_000));
    want.extend(std::iter::repeat_n(7i16, 960));
    assert_eq!(
        got.len(),
        want.len(),
        "speech + 0.5 s of silence + what followed the unmute"
    );
    assert!(got == want, "sample-exact");
    assert_clean(&s.fake);
}

/// The whole app-run sequence in the order the desktop (1.9.0) was seen to use
/// (ground truth §4.5): harness session, an empty mint, the call with a tool round trip
/// through the harness, then the call record and the farewell.
#[tokio::test]
async fn app_run_call_as_the_desktop_does_it() {
    use grokvoice::harness::{self, CallRecorder, Line};
    use grokvoice::Clock as _;
    let s = setup(json!({"voice_pace": 8.0})).await;
    // 1. Prompt and tools.
    let session: pb::VoiceCallHarnessSessionResponse = s
        .device
        .call(
            Profile::User,
            svc::VOICE_CALL_HARNESS_SESSION,
            &harness::session_request(MAIN, "Grok", Some("Station Tester"), None),
        )
        .await
        .unwrap();
    harness::check_session(&session).unwrap();
    assert!(
        session.receipt.is_some(),
        "the emulator answers what the desktop's schema requires"
    );
    let tools = harness::session_tools_json(&session.tools);

    // 2. The mint: an empty request.
    let minted: pb::MintSandVoiceCallSecretResponse = s
        .device
        .call(
            Profile::User,
            svc::MINT_SAND_VOICE_CALL_SECRET,
            &harness::mint_request(),
        )
        .await
        .unwrap();
    let secret = VoiceSecret::from_mint(&minted);
    assert!(!secret.server_run);

    // 3. The call. No greeting is requested (the desktop sent no `response.create`).
    let mut connector = TestConnector::new(s.fake.ca_der());
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 8192], vec![0u8; 512]);
    let mut cfg = CallConfig::new(Duplex::Full, 24_000, 24_000);
    cfg.voice = Some("ara");
    cfg.instructions = Some(&session.instructions);
    cfg.tools_json = Some(&tools);
    let mut call: Session<'_> = CallSession::dial(
        &mut connector,
        &secret,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        TestRng(5),
        RecSink::new(24_000, 30.0),
        &SystemClock,
    )
    .await
    .unwrap();
    until_ready(&mut call).await;
    let call_id = new_call_id();
    let mut recorder = CallRecorder::new(SystemClock.unix_millis(), 64);

    s.fake.script_voice(VoiceScript {
        tool_name: Some("send_task".into()),
        tool_arguments: Some(r#"{"request":"water the plants"}"#.into()),
        ..Default::default()
    });
    s.fake.script_voice(VoiceScript {
        reply_ms: Some(300),
        reply_transcript: Some("Done.".into()),
        ..Default::default()
    });
    call.push_mic(&loud(speech_like(24_000, 500, 5), 2.0))
        .await
        .unwrap();
    call.push_mic(&vec![0i16; 24_000]).await.unwrap();
    let mut said = String::new();
    let mut served = false;
    let deadline = tokio::time::Instant::now() + T;
    while !(said.ends_with("Done.") && recorder.agent_spoke_this_turn()) {
        let event = own(tokio::time::timeout_at(deadline, call.next_event())
            .await
            .expect("event in time"));
        match event {
            Ev::BotText(t) => said.push_str(&t),
            Ev::Turn(state) => recorder.turn(SystemClock.unix_millis(), state),
            Ev::Interrupted(_) => recorder.interrupted(SystemClock.unix_millis()),
            Ev::Tool(tool_call, name, arguments) => {
                // The harness runs the tool; its output goes back as the desktop writes it.
                let line = Line {
                    they_just_talked: true,
                    already_spoke_this_turn: recorder.agent_spoke_this_turn(),
                    ..Line::default()
                };
                let answer: pb::VoiceCallHarnessToolResponse = s
                    .device
                    .call(
                        Profile::User,
                        svc::VOICE_CALL_HARNESS_TOOL,
                        &harness::tool_request(MAIN, &call_id, &name, &arguments, line),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    answer.kind,
                    pb::VoiceCallHarnessToolOutcomeKind::Served as i32
                );
                call.send_tool_result(&tool_call, &harness::tool_output(&answer))
                    .await
                    .unwrap();
                served = true;
            }
            Ev::Ended(..) => panic!("ended: {event:?}"),
            _ => {}
        }
    }
    assert!(served);

    // 4. Hang up, store the record, say good-bye.
    call.hang_up().await;
    let _: pb::RecordGrokBotVoiceCallResponse = s
        .device
        .call(
            Profile::User,
            svc::RECORD_GROK_BOT_VOICE_CALL,
            &recorder.request(MAIN, &call_id, SystemClock.unix_millis(), "caller"),
        )
        .await
        .unwrap();
    let bye: pb::VoiceCallHarnessToolResponse = s
        .device
        .call(
            Profile::User,
            svc::VOICE_CALL_HARNESS_TOOL,
            &harness::farewell_request(MAIN, &call_id, recorder.agent_spoke_this_turn()),
        )
        .await
        .unwrap();
    assert_eq!(bye.kind, pb::VoiceCallHarnessToolOutcomeKind::Served as i32);

    // What the emulator saw.
    let mints = s.fake.voice_mints();
    assert_eq!(
        (
            mints[0]["agent_id"].as_str(),
            mints[0]["call_id"].as_str(),
            mints[0]["accepts_server_run"].as_bool()
        ),
        (Some(""), Some(""), Some(false)),
        "the app-run mint is an empty message"
    );
    let record = s.fake.calls().pop().unwrap();
    assert_eq!(
        record.session["instructions"],
        session.instructions.as_str()
    );
    assert_eq!(
        (
            record.session["tools"][0]["name"].as_str(),
            record.session["tools"][0]["type"].as_str(),
            record.session["tools"][0]["parameters"]["required"][0].as_str()
        ),
        (Some("send_task"), Some("function"), Some("request"))
    );
    assert_eq!(
        (
            record.session["resumption"]["enabled"].as_bool(),
            record.session["voice"].as_str(),
            record.session["turn_detection"]["type"].as_str()
        ),
        (Some(true), Some("ara"), Some("server_vad"))
    );
    assert!(
        !record
            .client_events
            .iter()
            .any(|e| e["type"] == "response.create"),
        "no greeting was requested"
    );
    assert_eq!(
        (record.close_code, record.closed_by.as_deref()),
        (Some(1000), Some("client"))
    );
    let output = record
        .client_events
        .iter()
        .find(|e| e["type"] == "conversation.item.create")
        .expect("the tool result");
    assert_eq!(output["item"]["output"], r#"{"relay":"accepted"}"#);
    let tool_calls = s.fake.voice_tool_calls();
    assert_eq!(tool_calls.len(), 2);
    assert_eq!(
        (
            tool_calls[0]["input"]["request"].as_str(),
            tool_calls[0]["call_id"].as_str(),
            tool_calls[0]["line"]["they_just_talked"].as_bool()
        ),
        (Some("water the plants"), Some(call_id.as_str()), Some(true))
    );
    assert_eq!(
        (
            tool_calls[1]["ended"].as_str(),
            tool_calls[1]["input"]["request"].as_str(),
            tool_calls[1]["line"]["already_spoke_this_turn"].as_bool()
        ),
        (Some("caller"), Some(harness::FAREWELL), Some(true))
    );
    let records = s.fake.voice_records();
    assert_eq!(records.len(), 1);
    let stored = &records[0]["record"];
    assert_eq!(
        (
            records[0]["call_id"].as_str(),
            stored["ending"].as_str(),
            stored["events"][0]["kind"].as_str()
        ),
        (
            Some(call_id.as_str()),
            Some("hung-up"),
            Some("caller-speech-started")
        )
    );
    assert!(stored["startedAtMs"].as_f64().unwrap() > 1.0e12);
    assert!(stored["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "agent-speech-started"));
    // The chat shows the call, and after it — as production stores it — the farewell: a
    // message with the user's role in the call's channel.
    let transcript = s.fake.transcript(MAIN, "");
    let rows = transcript["rows"].as_array().unwrap();
    let (call_row, last) = (&rows[rows.len() - 2], rows.last().unwrap());
    assert_eq!(
        (
            call_row["entry_kind"].as_str(),
            call_row["body"]["call"]["callId"].as_str(),
            call_row["body"]["call"]["ending"].as_str()
        ),
        (Some("voice-call"), Some(call_id.as_str()), Some("hung-up"))
    );
    assert_eq!(
        (
            last["body"]["role"].as_str(),
            last["body"]["channel"].as_str(),
            last["body"]["content"].as_str()
        ),
        (
            Some("user"),
            Some(format!("voice:{call_id}").as_str()),
            Some(harness::FAREWELL)
        )
    );
    assert_clean(&s.fake);
}

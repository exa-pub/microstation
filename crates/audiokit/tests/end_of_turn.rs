//! The end of the user's turn in a half-duplex call ("stuck listening"): the server decides it
//! (`server_vad`), and a server whose detector takes the room's noise for speech never does.
//! Simulated in 20 ms frames, in simulated time: synthetic speech followed by steady room
//! noise at realistic levels, the call's own detector (`VadConfig::barge_in()`, what the
//! station runs on the uplink), the turn manager, and a model of the server's detector — an
//! energy gate with an absolute threshold, like the emulator's.

use audiokit::level::rms;
use audiokit::synth::{mix, noise, speech, NoiseKind};
use audiokit::turn::{
    Duplex, InterruptReason, MicAction, TurnConfig, TurnEvent, TurnManager, TurnState,
};
use audiokit::vad::{Vad, VadConfig};

const RATE: u32 = 16_000;
const FRAME: usize = 320;

/// The server's voice detection, as far as this needs it: speech while the RMS of what it
/// receives is at or above `threshold`; the end after `silence_ms` below it. `deaf`: it never
/// reports an end (a server that does not follow its own rule, or no audio that it uses).
struct ServerVad {
    threshold: u16,
    silence_ms: u32,
    deaf: bool,
    speaking: bool,
    quiet_ms: u32,
}

enum Heard {
    Started,
    Stopped,
}

impl ServerVad {
    fn new(threshold: u16) -> Self {
        Self {
            threshold,
            silence_ms: 500,
            deaf: false,
            speaking: false,
            quiet_ms: 0,
        }
    }

    fn feed(&mut self, frame: &[i16]) -> Option<Heard> {
        if rms(frame) >= self.threshold {
            self.quiet_ms = 0;
            if !self.speaking {
                self.speaking = true;
                return Some(Heard::Started);
            }
        } else if self.speaking {
            self.quiet_ms += 20;
            if self.quiet_ms >= self.silence_ms && !self.deaf {
                self.speaking = false;
                return Some(Heard::Stopped);
            }
        }
        None
    }
}

struct Run {
    /// (ms, event) of the turn manager.
    events: Vec<(u64, TurnEvent)>,
    /// Frames that went to the server, and how many of them as silence.
    sent: usize,
    silenced: usize,
    /// Silenced frames in which the caller's speech was (should be none).
    speech_silenced: usize,
}

impl Run {
    fn first(&self, want: TurnEvent) -> Option<u64> {
        self.events.iter().find(|e| e.1 == want).map(|e| e.0)
    }
}

/// Runs `mic` through the call: the local detector (unless `report` is false: an embedder
/// that does not report), the turn manager, the server's detector. `speech` marks the frames
/// that carry the caller's words (ground truth).
fn call(cfg: TurnConfig, server: &mut ServerVad, mic: &[i16], speech: &[bool], report: bool) -> Run {
    let mut t = TurnManager::new(cfg);
    let mut vad = Vad::new(RATE, VadConfig::barge_in());
    let mut run = Run {
        events: Vec::new(),
        sent: 0,
        silenced: 0,
        speech_silenced: 0,
    };
    t.start(0);
    for (i, chunk) in mic.chunks(FRAME).enumerate() {
        let now = (i as u64 + 1) * 20;
        let mut frame = chunk.to_vec();
        vad.process(&frame);
        if report {
            // (as the station reports it: the detector's decision for this very frame, or its
            // smoothed one: a word that begins while the assist is on is let through at once)
            t.caller(now, vad.is_speech() || vad.frame_active());
        }
        let action = t.mic(now, &mut frame);
        if action != MicAction::Drop {
            run.sent += 1;
            if action == MicAction::Silence {
                run.silenced += 1;
                assert!(frame.iter().all(|&s| s == 0));
                if speech[i * FRAME..(i * FRAME + FRAME).min(speech.len())]
                    .iter()
                    .any(|&s| s)
                {
                    run.speech_silenced += 1;
                }
            }
            match server.feed(&frame) {
                Some(Heard::Started) => t.user_speech_started(now),
                Some(Heard::Stopped) => t.user_speech_stopped(now),
                None => {}
            }
        }
        // (the speaker side is idle: nothing plays)
        t.playback(now, 0, true, 0);
        while let Some(e) = t.poll() {
            run.events.push((now, e));
        }
    }
    run
}

/// A second of room noise, the caller's words (at -21 dBFS: what the uplink's level control
/// makes of speech), then `tail_ms` of room noise. Returns the samples, the ground truth and
/// the end of the speech in ms.
fn scene(kind: NoiseKind, noise_rms: u16, words: usize, tail_ms: u32, seed: u32) -> (Vec<i16>, Vec<bool>, u64) {
    let u = speech(RATE, seed, words, 3000, 1000, tail_ms);
    let mut x = u.samples.clone();
    let room = noise(kind, RATE, seed, x.len(), noise_rms);
    mix(&mut x, 0, &room);
    let end_ms = (u.span().1 as u64) * 1000 / u64::from(RATE);
    (x, u.mask(), end_ms)
}

fn cfg() -> TurnConfig {
    TurnConfig::new(Duplex::Half, RATE)
}

fn off() -> TurnConfig {
    TurnConfig {
        end_assist_ms: 0,
        end_force_ms: 0,
        reply_timeout_ms: 0,
        ..cfg()
    }
}

/// The reproduction. A fan at -38 dBFS (after the uplink's level control: a loud one, or a
/// room the control could not hold down) is above the server's threshold: the server hears
/// "speech" for as long as the fan runs. Without the fallbacks the call stays in
/// `UserSpeaking` — on the screen, "Listening" — after the caller has finished.
#[test]
fn steady_noise_the_server_takes_for_speech_keeps_the_turn_open_without_the_fallbacks() {
    let (mic, truth, _end) = scene(NoiseKind::Fan, 400, 8, 12_000, 5);
    let run = call(off(), &mut ServerVad::new(300), &mic, &truth, true);
    assert!(run.first(TurnEvent::State(TurnState::UserSpeaking)).is_some());
    assert_eq!(run.first(TurnEvent::State(TurnState::Thinking)), None, "{:?}", run.events);
    assert_eq!(run.silenced, 0);
}

/// The fix, fallback 1: the station's detector, which follows the room's noise floor, hears
/// the caller stop; a second later what goes to the server is silence, and the server's own
/// rule ends the turn. Nothing of the caller's speech is silenced.
#[test]
fn steady_noise_after_speech_the_server_hears_the_quiet_and_ends_the_turn() {
    for (kind, level) in [
        (NoiseKind::Fan, 400u16),
        (NoiseKind::Pink, 500),
        (NoiseKind::White, 350),
        (NoiseKind::Hum, 600),
    ] {
        for seed in 1..4 {
            let (mic, truth, end) = scene(kind, level, 8, 8000, seed);
            let run = call(cfg(), &mut ServerVad::new(300), &mic, &truth, true);
            let thinking = run
                .first(TurnEvent::State(TurnState::Thinking))
                .unwrap_or_else(|| panic!("{kind:?} {level} seed {seed}: no end of turn: {:?}", run.events));
            let after = thinking - end;
            // hangover 0.24 s + assist 1 s + the server's 0.5 s, and a frame or two
            assert!((1500..=2000).contains(&after), "{kind:?} {level} seed {seed}: {after} ms");
            assert_eq!(run.first(TurnEvent::EndTurn), None, "the server ended it");
            // (at most the first 20 ms of a word that began while the noise alone kept the
            // server's turn open: the frame in which the detector first hears it)
            assert!(run.speech_silenced <= 1, "{kind:?} {level} seed {seed}: {}", run.speech_silenced);
            assert!(run.events.contains(&(thinking, TurnEvent::EndAssist(false))));
        }
    }
}

/// Speech that keeps going, with the pauses of speech, to a server with a long silence rule
/// (it does not end the turn in the pauses either): the assist never cuts in.
#[test]
fn a_long_turn_with_pauses_is_not_touched() {
    let (mic, truth, end) = scene(NoiseKind::Pink, 200, 60, 4000, 9);
    assert!(end > 15_000, "{end}");
    let mut server = ServerVad::new(300);
    server.silence_ms = 1500;
    let run = call(cfg(), &mut server, &mic, &truth, true);
    let first = run.first(TurnEvent::EndAssist(true)).expect("assisted after the speech");
    assert!(first > end, "assist at {first} ms, speech until {end} ms");
    assert_eq!(run.speech_silenced, 0);
}

/// In a quiet room nothing changes: the server ends the turn half a second after the speech,
/// before the assist would.
#[test]
fn a_quiet_room_is_left_to_the_server() {
    let (mic, truth, end) = scene(NoiseKind::Pink, 30, 8, 3000, 2);
    let run = call(cfg(), &mut ServerVad::new(300), &mic, &truth, true);
    let thinking = run.first(TurnEvent::State(TurnState::Thinking)).unwrap();
    assert!(thinking - end < 800, "{} ms", thinking - end);
    assert_eq!(run.silenced, 0);
    assert_eq!(run.first(TurnEvent::EndAssist(true)), None);
}

/// Fallback 2: a server that does not end the turn even on silence (or no audio reaches
/// it). After the assist's second and three more seconds the station ends the turn itself.
#[test]
fn a_server_that_never_ends_the_turn_is_bounded() {
    let (mic, truth, end) = scene(NoiseKind::Fan, 400, 8, 6000, 3);
    let mut server = ServerVad::new(300);
    server.deaf = true;
    let run = call(cfg(), &mut server, &mic, &truth, true);
    let forced = run.first(TurnEvent::EndTurn).expect("the turn ends");
    // hangover 0.24 s + 1 s + 3 s
    assert!((4200..=4400).contains(&(forced - end)), "{} ms", forced - end);
    assert!(run.events.contains(&(forced, TurnEvent::State(TurnState::Thinking))));
    // the silence was sent until then, and stops with the turn
    assert!(run.silenced > 0);
    assert!(run.events.contains(&(forced, TurnEvent::EndAssist(false))));
}

/// Fallback 2 only ends turns in which the caller was heard: noise alone that the server took
/// for a turn gets the silence (the server can end it) but no reply asked for.
#[test]
fn noise_alone_is_not_made_into_a_turn() {
    let len = (RATE * 10) as usize;
    let mut mic = vec![0i16; len];
    // the room is quiet, then a machine starts at 4 s; the server takes it for speech
    mix(&mut mic, (RATE * 4) as usize, &noise(NoiseKind::Fan, RATE, 1, len - (RATE * 4) as usize, 400));
    let mut server = ServerVad::new(300);
    server.deaf = true;
    let run = call(cfg(), &mut server, &mic, &vec![false; len], true);
    assert!(run.first(TurnEvent::State(TurnState::UserSpeaking)).is_some());
    assert!(run.first(TurnEvent::EndAssist(true)).is_some());
    assert_eq!(run.first(TurnEvent::EndTurn), None);
}

/// An embedder that does not report what its detector hears gets the old behaviour.
#[test]
fn without_reports_the_fallbacks_stay_off() {
    let (mic, truth, _) = scene(NoiseKind::Fan, 400, 8, 6000, 4);
    let run = call(cfg(), &mut ServerVad::new(300), &mic, &truth, false);
    assert_eq!(run.silenced, 0);
    assert_eq!(run.first(TurnEvent::State(TurnState::Thinking)), None);
}

/// Fallback 3: `Thinking` and no reply begins: back to `Listening` after ten seconds; a reply
/// that has begun (a tool at work) is waited for six times as long.
#[test]
fn thinking_without_a_reply_is_bounded() {
    let mut t = TurnManager::new(cfg());
    t.start(0);
    t.user_speech_started(1000);
    t.user_speech_stopped(2000);
    t.playback(11_980, 0, true, 0);
    assert_eq!(t.state(), TurnState::Thinking);
    t.playback(12_000, 0, true, 0);
    assert_eq!(t.state(), TurnState::Listening);
    let events: Vec<_> = std::iter::from_fn(|| t.poll()).collect();
    assert!(events.contains(&TurnEvent::NoReply), "{events:?}");

    t.user_speech_started(20_000);
    t.user_speech_stopped(21_000);
    t.reply_started(21_300);
    t.playback(31_300, 0, true, 0);
    assert_eq!(t.state(), TurnState::Thinking, "a reply has begun");
    t.playback(81_300, 0, true, 0);
    assert_eq!(t.state(), TurnState::Listening);

    // the usual way out: a reply without audio (a tool call), or audio
    t.user_speech_started(90_000);
    t.user_speech_stopped(91_000);
    t.reply_started(91_100);
    t.bot_done(91_500);
    assert_eq!(t.state(), TurnState::Listening);
}

/// The station's detector itself in steady noise ("relative to the room"): the end of the
/// caller's speech is found within the hangover when the noise was there before, and within
/// the stationarity rule (2 s) when it starts as the caller stops — for every kind of noise
/// up to 4 dB below the speech.
#[test]
fn the_local_detector_finds_the_end_of_speech_in_steady_noise() {
    for kind in [NoiseKind::White, NoiseKind::Pink, NoiseKind::Hum, NoiseKind::Fan] {
        for level in [33u16, 184, 582, 1000] {
            for starts_at_the_end in [false, true] {
                let u = speech(RATE, 7, 12, 1640, 1500, 8000);
                let end = u.span().1;
                let mut x = u.samples.clone();
                let n = noise(kind, RATE, 3, x.len(), level);
                let len = x.len();
                if starts_at_the_end {
                    mix(&mut x, end, &n[..len - end]);
                } else {
                    mix(&mut x, 0, &n);
                }
                let mut vad = Vad::new(RATE, VadConfig::barge_in());
                let mut quiet_at = None;
                for (i, f) in x.chunks(FRAME).enumerate() {
                    vad.process(f);
                    let at = i * FRAME + FRAME;
                    if at > end {
                        if quiet_at.is_none() && !vad.is_speech() {
                            quiet_at = Some((at - end) * 1000 / RATE as usize);
                        }
                        if quiet_at.is_some() {
                            assert!(!vad.is_speech(), "{kind:?} {level}: speech again at {at}");
                        }
                    }
                }
                let ms = quiet_at.unwrap_or(usize::MAX);
                let limit = if starts_at_the_end { 2700 } else { 300 };
                assert!(ms <= limit, "{kind:?} {level} starts_at_the_end={starts_at_the_end}: {ms} ms");
            }
        }
    }
}

/// A cut that only the station's own detector made (a noise taken for the caller) never turns
/// into a turn of its own: the server heard no speech, so nothing is committed and no answer
/// asked for; the call listens again. Once the server confirms (`speech_started`), the usual
/// fallbacks apply. (Before 2026-12-13 the unconfirmed turn was committed 4 s later and the
/// bot answered nothing.)
#[test]
fn a_turn_only_the_station_heard_is_never_committed() {
    fn events(t: &mut TurnManager) -> Vec<TurnEvent> {
        std::iter::from_fn(|| t.poll()).collect()
    }
    for confirmed in [false, true] {
        let mut t = TurnManager::new(TurnConfig::new(Duplex::Full, RATE));
        t.start(0);
        t.bot_audio(2000);
        t.caller(2100, true);
        t.barge_in(2100);
        if confirmed {
            t.user_speech_started(2300);
        }
        t.bot_done(2150);
        assert!(events(&mut t).contains(&TurnEvent::Interrupt(InterruptReason::BargeIn)));
        t.caller(3100, false);
        assert_eq!(events(&mut t), [TurnEvent::EndAssist(true)]);
        t.caller(6100, false);
        let after = events(&mut t);
        if confirmed {
            assert!(after.contains(&TurnEvent::EndTurn), "{after:?}");
            assert_eq!(t.state(), TurnState::Thinking);
        } else {
            assert_eq!(
                after,
                [
                    TurnEvent::Unconfirmed,
                    TurnEvent::EndAssist(false),
                    TurnEvent::State(TurnState::Listening)
                ]
            );
        }
    }
    // a server start that comes after all, late: an ordinary turn
    let mut t = TurnManager::new(TurnConfig::new(Duplex::Full, RATE));
    t.start(0);
    t.bot_audio(2000);
    t.barge_in(2100);
    t.caller(6200, false);
    events(&mut t);
    assert_eq!(t.state(), TurnState::Listening);
    t.user_speech_started(9500);
    assert_eq!(t.state(), TurnState::UserSpeaking);
}

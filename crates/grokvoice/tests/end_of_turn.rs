//! The end of the caller's turn through a whole session ("stuck listening"), against a server
//! in memory whose voice detection is an energy gate (like the emulator's): a steady room
//! noise above its threshold is "speech" to it, so it never reports `speech_stopped` while
//! the noise reaches it. A half-duplex call at 16 kHz, both microphone paths (samples, and
//! frames prepared for the wire), the local detector the station runs (`barge_in()`), in real
//! time with short fallback times. What is checked is what goes on the wire.

mod offline;

use std::cell::RefCell;
use std::rc::Rc;

use audiokit::level::rms;
use audiokit::turn::{Duplex, TurnConfig, TurnState};
use audiokit::vad::{Vad, VadConfig};
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use grokvoice::call::{
    CallBuffers, CallConfig, CallEvent, CallSession, EndUserCredential, MicEncoder, PlayoutSink,
    VoiceSecret,
};
use grokvoice::turnlog::What;
use offline::{NoClock, OneShot, Xorshift};

const RATE: u32 = 16_000;
const FRAME: usize = 320;

// --- the server -----------------------------------------------------------------------------

/// What the server does about the end of a turn.
#[derive(Clone, Copy, PartialEq)]
enum Server {
    /// Its rule: 200 ms below the threshold.
    Vad,
    /// Never reports an end (whatever it hears).
    Deaf,
}

#[derive(Default)]
struct Seen {
    /// Samples received, and how many of them in frames of zeros.
    samples: usize,
    zero_frames: usize,
    commits: usize,
    creates: usize,
    stopped: usize,
}

struct State {
    mode: Server,
    upgraded: bool,
    carry: Vec<u8>,
    pcm: Vec<i16>,
    speaking: bool,
    quiet_ms: u32,
    seen: Seen,
    replies: u32,
}

const THRESHOLD: u16 = 300;

fn ws_text(out: &mut Vec<u8>, text: &str) {
    out.push(0x81);
    match text.len() {
        n if n < 126 => out.push(n as u8),
        n => {
            out.push(126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
    }
    out.extend_from_slice(text.as_bytes());
}

impl State {
    fn reply(&mut self, out: &mut Vec<u8>) {
        self.replies += 1;
        let id = self.replies;
        ws_text(out, &format!(r#"{{"type":"response.created","response":{{"id":"r{id}"}}}}"#));
        let pcm: Vec<u8> = (0..2400i32)
            .flat_map(|i| ((i * 91 % 12_000 - 6000) as i16).to_le_bytes())
            .collect();
        let b64 = grokpb::b64::encode(&pcm);
        ws_text(
            out,
            &format!(
                r#"{{"type":"response.output_audio.delta","response_id":"r{id}","item_id":"i{id}","delta":"{b64}"}}"#
            ),
        );
        ws_text(out, &format!(r#"{{"type":"response.done","response":{{"id":"r{id}","status":"completed"}}}}"#));
    }

    fn on_event(&mut self, text: &str, out: &mut Vec<u8>) {
        let v: serde_json::Value = serde_json::from_str(text).expect("json");
        match v["type"].as_str().unwrap_or("") {
            "input_audio_buffer.append" => {
                let bytes = grokpb::b64::decode(v["audio"].as_str().unwrap()).expect("base64");
                self.pcm.extend(bytes.chunks(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
                while self.pcm.len() >= FRAME {
                    let frame: Vec<i16> = self.pcm.drain(..FRAME).collect();
                    self.seen.samples += FRAME;
                    if frame.iter().all(|&s| s == 0) {
                        self.seen.zero_frames += 1;
                    }
                    if rms(&frame) >= THRESHOLD {
                        self.quiet_ms = 0;
                        if !self.speaking {
                            self.speaking = true;
                            ws_text(out, r#"{"type":"input_audio_buffer.speech_started","item_id":"u"}"#);
                        }
                    } else if self.speaking {
                        self.quiet_ms += 20;
                        if self.quiet_ms >= 200 && self.mode == Server::Vad {
                            self.speaking = false;
                            self.seen.stopped += 1;
                            ws_text(out, r#"{"type":"input_audio_buffer.speech_stopped","item_id":"u"}"#);
                            self.reply(out);
                        }
                    }
                }
            }
            "input_audio_buffer.commit" => self.seen.commits += 1,
            "response.create" => {
                self.seen.creates += 1;
                self.reply(out);
            }
            _ => {}
        }
    }

    /// Client frames (masked text frames; whole frames per write, but carried anyway).
    fn on_write(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        if !self.upgraded {
            let text = String::from_utf8_lossy(bytes);
            let Some(at) = text.find("Sec-WebSocket-Key: ") else {
                return;
            };
            let key = &text[at + 19..at + 19 + 24];
            let accept = grokvoice::ws::accept_key(key.as_bytes());
            out.extend_from_slice(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", std::str::from_utf8(&accept).unwrap()).as_bytes());
            ws_text(out, r#"{"type":"session.created","session":{"id":"s"}}"#);
            self.upgraded = true;
            return;
        }
        self.carry.extend_from_slice(bytes);
        loop {
            let b = &self.carry;
            if b.len() < 2 {
                return;
            }
            let (mut len, mut at) = (usize::from(b[1] & 0x7f), 2);
            if len == 126 {
                if b.len() < 4 {
                    return;
                }
                len = usize::from(u16::from_be_bytes([b[2], b[3]]));
                at = 4;
            } else if len == 127 {
                if b.len() < 10 {
                    return;
                }
                len = u64::from_be_bytes(b[2..10].try_into().unwrap()) as usize;
                at = 10;
            }
            if b.len() < at + 4 + len {
                return;
            }
            let op = b[0] & 0x0f;
            let mask = [b[at], b[at + 1], b[at + 2], b[at + 3]];
            let payload: Vec<u8> = b[at + 4..at + 4 + len]
                .iter()
                .enumerate()
                .map(|(i, x)| x ^ mask[i % 4])
                .collect();
            self.carry.drain(..at + 4 + len);
            match op {
                1 => self.on_event(std::str::from_utf8(&payload).unwrap(), out),
                8 => out.extend_from_slice(&[0x88, 0x02, 0x03, 0xE8]),
                _ => {}
            }
        }
    }
}

// --- an in-memory stream to it --------------------------------------------------------------

struct MemStream {
    state: Rc<RefCell<State>>,
    input: Vec<u8>,
    pos: usize,
}

impl grokvoice::RxOffload for MemStream {}

#[derive(Debug)]
struct Never;
impl embedded_io_async::Error for Never {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        embedded_io_async::ErrorKind::Other
    }
}
impl core::fmt::Display for Never {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("never")
    }
}
impl std::error::Error for Never {}
impl embedded_io_async::ErrorType for MemStream {
    type Error = Never;
}

impl embedded_io_async::Read for MemStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Never> {
        if self.pos == self.input.len() {
            // A quiet socket (the caller's loop starts the read anew every 20 ms).
            core::future::pending::<()>().await;
        }
        let n = buf.len().min(self.input.len() - self.pos);
        buf[..n].copy_from_slice(&self.input[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl embedded_io_async::Write for MemStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Never> {
        self.state.borrow_mut().on_write(buf, &mut self.input);
        Ok(buf.len())
    }
    async fn flush(&mut self) -> Result<(), Never> {
        Ok(())
    }
}

/// The speaker: plays everything at once.
#[derive(Default)]
struct Speaker(u64);

impl PlayoutSink for Speaker {
    fn free(&self) -> usize {
        1 << 20
    }
    fn push(&mut self, samples: &[i16]) {
        self.0 += samples.len() as u64;
    }
    fn end_of_stream(&mut self) {}
    fn flush(&mut self) {}
    fn queued(&self) -> usize {
        0
    }
    fn played(&self) -> u64 {
        self.0
    }
    fn is_idle(&self) -> bool {
        true
    }
}

// --- the microphone -------------------------------------------------------------------------

/// Frame `i`: room noise (white, RMS 400 — above the server's threshold) throughout, and the
/// caller's "speech" (syllables of a voiced tone at RMS 3000) from 0.2 s to 1.0 s.
fn mic(i: usize, buf: &mut [i16; FRAME], seed: &mut u32) {
    for (k, s) in buf.iter_mut().enumerate() {
        let n = i * FRAME + k;
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        let noise = (*seed as f32 / u32::MAX as f32 * 2.0 - 1.0) * 400.0 / 0.577;
        let t = n as f32 / RATE as f32;
        let voiced = (0.2..1.0).contains(&t) && (n % 4000) < 2800;
        let tone = if voiced {
            (core::f32::consts::TAU * 180.0 * t).sin() * 3000.0 * 1.41
                + (core::f32::consts::TAU * 540.0 * t).sin() * 900.0
        } else {
            0.0
        };
        *s = (noise + tone).clamp(-32768.0, 32767.0) as i16;
    }
}

struct Outcome {
    seen: Seen,
    /// Turn states, with the milliseconds since the line was up.
    turns: Vec<(u64, TurnState)>,
}

/// One call: `seconds` of microphone, through `push_mic` or (`wire`) `push_mic_wire`.
fn run(mode: Server, turn: Option<TurnConfig>, wire: bool, seconds: f32) -> Outcome {
    let state = Rc::new(RefCell::new(State {
        mode,
        upgraded: false,
        carry: Vec::new(),
        pcm: Vec::new(),
        speaking: false,
        quiet_ms: 0,
        seen: Seen::default(),
        replies: 0,
    }));
    let mut connector = OneShot(Some(MemStream {
        state: state.clone(),
        input: Vec::new(),
        pos: 0,
    }));
    let secret = VoiceSecret {
        websocket_url: "ws://bot.test/v1/realtime/bots/b1",
        model: "grok-voice",
        client_secret: "s",
        credential: EndUserCredential::None,
        expires_at_unix_seconds: 0,
        server_run: true,
    };
    let mut cfg = CallConfig::new(Duplex::Half, RATE, 24_000);
    cfg.turn = turn;
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 1024]);
    let turns = embassy_futures::block_on(async {
        let bufs = CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        };
        let mut call = CallSession::dial(&mut connector, &secret, &cfg, bufs, Xorshift(3), Speaker::default(), &NoClock)
            .await
            .expect("dial");
        let mut vad = Vad::new(RATE, VadConfig::barge_in());
        let mut enc = MicEncoder::new(RATE).unwrap();
        let mut seed = 0x1234_5678u32;
        let mut frame = [0i16; FRAME];
        let mut chars = [0u8; 1408];
        let mut turns = Vec::new();
        let mut ready: Option<Instant> = None;
        let mut i = 0usize;
        let frames = (seconds * 50.0) as usize;
        let mut next = Instant::now();
        while i < frames {
            match select(call.next_event(), Timer::at(next)).await {
                Either::First(CallEvent::Ready) => ready = Some(Instant::now()),
                Either::First(CallEvent::TurnState(s)) => {
                    let at = ready.map_or(0, |r| r.elapsed().as_millis());
                    turns.push((at, s))
                }
                Either::First(CallEvent::Ended { reason, .. }) => panic!("ended: {reason:?}"),
                Either::First(_) => {}
                Either::Second(()) => {
                    next += Duration::from_millis(20);
                    if ready.is_none() || !call.mic_wanted() {
                        continue;
                    }
                    mic(i, &mut frame, &mut seed);
                    i += 1;
                    vad.process(&frame);
                    call.caller_heard(vad.is_speech(), vad.frame_active(), rms(&frame));
                    if wire {
                        let (n, samples) = enc.encode(&frame, &mut chars).unwrap();
                        call.push_mic_wire(&chars[..n], samples).await.unwrap();
                    } else {
                        call.push_mic(&frame).await.unwrap();
                    }
                }
            }
        }
        call.hang_up().await;
        turns
    });
    let seen = std::mem::take(&mut state.borrow_mut().seen);
    Outcome { seen, turns }
}

fn fast() -> TurnConfig {
    TurnConfig {
        end_assist_ms: 300,
        end_force_ms: 500,
        ..TurnConfig::new(Duplex::Half, RATE)
    }
}

fn off() -> TurnConfig {
    TurnConfig {
        end_assist_ms: 0,
        end_force_ms: 0,
        ..TurnConfig::new(Duplex::Half, RATE)
    }
}

fn reached(o: &Outcome, s: TurnState) -> Option<u64> {
    o.turns.iter().find(|t| t.1 == s).map(|t| t.0)
}

/// The reproduction: noise the server takes for speech, and the call never leaves
/// `UserSpeaking` ("Listening" on the screen) after the caller has finished.
#[test]
fn without_the_fallbacks_the_turn_never_ends() {
    let o = run(Server::Vad, Some(off()), false, 2.2);
    assert!(reached(&o, TurnState::UserSpeaking).is_some(), "{:?}", o.turns);
    assert_eq!(reached(&o, TurnState::Thinking), None, "{:?}", o.turns);
    assert_eq!(o.seen.zero_frames, 0);
}

/// The fix, through both microphone paths: what the server gets turns to silence once the
/// caller has been quiet a while, the server's own rule ends the turn, the reply plays.
#[test]
fn the_server_hears_the_quiet_and_ends_the_turn() {
    for wire in [false, true] {
        let o = run(Server::Vad, Some(fast()), wire, 2.2);
        let thinking = reached(&o, TurnState::Thinking).unwrap_or_else(|| panic!("wire {wire}: {:?}", o.turns));
        assert!(reached(&o, TurnState::BotSpeaking).is_some(), "wire {wire}: {:?}", o.turns);
        assert!(o.seen.zero_frames >= 10, "wire {wire}: {} silent frames", o.seen.zero_frames);
        assert_eq!((o.seen.commits, o.seen.creates), (0, 0), "the server ended it");
        // (speech until 1.0 s, the detector's hangover, the assist, the server's rule)
        assert!((1300..2000).contains(&thinking), "wire {wire}: {thinking} ms");
    }
}

/// A server that never ends the turn: the station ends it (commit, response.create) and the
/// reply plays. The record of the call shows what happened.
#[test]
fn a_server_that_never_ends_the_turn_is_answered_after_all() {
    let o = run(Server::Deaf, Some(fast()), true, 2.6);
    assert_eq!((o.seen.commits, o.seen.creates), (1, 1), "{:?}", o.turns);
    assert!(reached(&o, TurnState::BotSpeaking).is_some(), "{:?}", o.turns);
    // (another test may have run a call since: only look if the record is this call's)
    let log = grokvoice::turnlog::snapshot();
    let whats: Vec<What> = log.entries().map(|e| e.what).collect();
    if whats.contains(&What::EndTurn) {
        for want in [What::Dial, What::Ready, What::SpeechStarted, What::CallerOn, What::CallerOff, What::AssistOn] {
            assert!(whats.contains(&want), "{want:?} in {whats:?}");
        }
        let mut text = String::new();
        grokvoice::turnlog::print(|l| text.push_str(&format!("{l}\n")));
        assert!(text.contains("turn ended here"), "{text}");
        assert!(text.contains("dBFS"), "{text}");
    }
}

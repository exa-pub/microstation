//! The user talks over the bot on a board whose microphone stays open: the server's voice
//! detector says `speech_started` while an answer plays. The call cuts the bot off as a tap
//! would — the playout is flushed, the server is told how much was heard (truncate; no
//! cancel: the server has cancelled the answer itself) and the rest of that answer is
//! dropped as it arrives. On a half-duplex board (microphone closed while the bot speaks) the
//! same event is late news and changes nothing. A canned server in memory: no sockets, no
//! real time; milliseconds.

mod offline;

use std::cell::RefCell;
use std::rc::Rc;

use audiokit::turn::{Duplex, InterruptReason, TurnState};
use grokvoice::call::{
    CallBuffers, CallConfig, CallEvent, CallSession, EndUserCredential, PlayoutSink, VoiceSecret,
};
use offline::{NoClock, OneShot, Xorshift};

// --- a scripted stream ----------------------------------------------------------------------

/// What the client sent, as text frames (unmasked).
type Sent = Rc<RefCell<Vec<String>>>;

struct MemStream {
    input: Vec<u8>,
    pos: usize,
    script: Option<Vec<u8>>,
    /// Bytes the client wrote after the upgrade, not yet whole frames.
    partial: Vec<u8>,
    sent: Sent,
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
            // the script is over: a quiet line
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
        if let Some(script) = self.script.take() {
            let text = String::from_utf8_lossy(buf);
            let at = text.find("Sec-WebSocket-Key: ").expect("the upgrade");
            let key = &text[at + 19..at + 19 + 24];
            let accept = grokvoice::ws::accept_key(key.as_bytes());
            self.input.extend_from_slice(
                format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                    std::str::from_utf8(&accept).unwrap()
                )
                .as_bytes(),
            );
            self.input.extend_from_slice(&script);
            return Ok(buf.len());
        }
        self.partial.extend_from_slice(buf);
        // whole client frames (always masked)
        loop {
            let b = &self.partial;
            if b.len() < 2 {
                break;
            }
            let (len, mut at) = match b[1] & 0x7F {
                126 if b.len() >= 4 => (u16::from_be_bytes([b[2], b[3]]) as usize, 4),
                127 if b.len() >= 10 => (
                    u64::from_be_bytes(b[2..10].try_into().unwrap()) as usize,
                    10,
                ),
                126 | 127 => break,
                n => (n as usize, 2),
            };
            if b.len() < at + 4 + len {
                break;
            }
            let mask = [b[at], b[at + 1], b[at + 2], b[at + 3]];
            at += 4;
            let payload: Vec<u8> = b[at..at + len]
                .iter()
                .enumerate()
                .map(|(i, x)| x ^ mask[i % 4])
                .collect();
            if b[0] & 0x0F == 1 {
                self.sent
                    .borrow_mut()
                    .push(String::from_utf8_lossy(&payload).into_owned());
            }
            self.partial.drain(..at + len);
        }
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Never> {
        Ok(())
    }
}

/// A speaker that plays what it is given at once (or up to `limit` samples in all: the rest
/// stays queued); counts what it got, the flushes and the ducks.
#[derive(Default)]
struct Sink {
    pushed: u64,
    /// Samples pushed after the first flush.
    after_flush: u64,
    flushes: u32,
    limit: Option<u64>,
    /// Played when last flushed.
    flushed_at: u64,
    ducked: bool,
    ducks: u32,
}

impl Sink {
    fn played(&self) -> u64 {
        self.limit.map_or(self.pushed, |l| self.pushed.min(l))
    }
}

/// (shared with the test, which looks at it after the call)
struct Shared(Rc<RefCell<Sink>>);

impl PlayoutSink for Shared {
    fn free(&self) -> usize {
        1 << 20
    }
    fn push(&mut self, samples: &[i16]) {
        let mut s = self.0.borrow_mut();
        s.pushed += samples.len() as u64;
        if s.flushes > 0 {
            s.after_flush += samples.len() as u64;
        }
    }
    fn end_of_stream(&mut self) {}
    fn flush(&mut self) {
        let mut s = self.0.borrow_mut();
        s.flushes += 1;
        // (what was queued is gone: the count goes on from what was played)
        s.flushed_at = s.played();
        s.pushed = s.flushed_at;
    }
    fn queued(&self) -> usize {
        let s = self.0.borrow();
        (s.pushed - s.played()) as usize
    }
    fn played(&self) -> u64 {
        self.0.borrow().played()
    }
    fn is_idle(&self) -> bool {
        false
    }
    fn duck(&mut self, on: bool) {
        let mut s = self.0.borrow_mut();
        s.ducks += u32::from(on && !s.ducked);
        s.ducked = on;
    }
}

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

/// The server: an answer of which 0.6 s arrive, then the user's voice is detected, then the
/// rest of the answer still comes (it was on its way), then the answer is over and the user
/// stops talking.
fn server(sent: Sent) -> MemStream {
    let mut script = Vec::new();
    ws_text(
        &mut script,
        r#"{"type":"session.created","session":{"id":"sess_1"}}"#,
    );
    ws_text(
        &mut script,
        r#"{"type":"conversation.created","conversation":{"id":"conv_1"}}"#,
    );
    ws_text(
        &mut script,
        r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#,
    );
    // 100 ms of 24 kHz audio per delta
    let pcm: Vec<u8> = (0..2400i32)
        .flat_map(|i| ((i * 91 % 12_000 - 6000) as i16).to_le_bytes())
        .collect();
    let delta = format!(
        r#"{{"type":"response.output_audio.delta","response_id":"resp_1","item_id":"item_1","content_index":0,"delta":"{}"}}"#,
        grokpb::b64::encode(&pcm)
    );
    for _ in 0..6 {
        ws_text(&mut script, &delta);
    }
    ws_text(
        &mut script,
        r#"{"type":"input_audio_buffer.speech_started","audio_start_ms":4200,"item_id":"item_u"}"#,
    );
    for _ in 0..4 {
        ws_text(&mut script, &delta);
    }
    ws_text(
        &mut script,
        r#"{"type":"response.done","response":{"id":"resp_1","status":"cancelled"}}"#,
    );
    ws_text(
        &mut script,
        r#"{"type":"input_audio_buffer.speech_stopped","audio_end_ms":5200,"item_id":"item_u"}"#,
    );
    MemStream {
        input: Vec::new(),
        pos: 0,
        script: Some(script),
        partial: Vec::new(),
        sent,
    }
}

struct Seen {
    interrupted: Vec<InterruptReason>,
    turns: Vec<TurnState>,
    sink: Sink,
    sent: Vec<String>,
}

/// A call of class `duplex` against [`server`], until the line is quiet.
fn call(duplex: Duplex) -> Seen {
    let sent: Sent = Rc::default();
    let mut connector = OneShot(Some(server(sent.clone())));
    let secret = VoiceSecret {
        websocket_url: "ws://bot.test/v1/realtime/bots/b1",
        model: "grok-voice",
        client_secret: "secret",
        credential: EndUserCredential::CursorGrant("grant"),
        expires_at_unix_seconds: 0,
        server_run: true,
    };
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 1024]);
    let mut cfg = CallConfig::new(duplex, 16_000, 24_000);
    // (the server's detector alone decides: no local one)
    cfg.local_barge_in = false;
    let sink = Rc::new(RefCell::new(Sink::default()));
    let (mut interrupted, mut turns) = (Vec::new(), Vec::new());
    embassy_futures::block_on(async {
        let bufs = CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        };
        let mut call = CallSession::dial(
            &mut connector,
            &secret,
            &cfg,
            bufs,
            Xorshift(5),
            Shared(sink.clone()),
            &NoClock,
        )
        .await
        .expect("dial");
        let quiet = embassy_time::Duration::from_millis(300);
        while let Ok(event) = embassy_time::with_timeout(quiet, call.next_event()).await {
            match event {
                CallEvent::Interrupted(reason) => interrupted.push(reason),
                CallEvent::TurnState(state) => turns.push(state),
                CallEvent::Ended { reason, .. } => panic!("ended: {reason:?}"),
                _ => {}
            }
        }
    });
    let sink = Rc::try_unwrap(sink).ok().unwrap().into_inner();
    let sent = sent.borrow().clone();
    Seen {
        interrupted,
        turns,
        sink,
        sent,
    }
}

fn types(sent: &[String]) -> Vec<String> {
    sent.iter()
        .map(|t| {
            let v: serde_json::Value = serde_json::from_str(t).unwrap();
            v["type"].as_str().unwrap_or("").to_string()
        })
        .collect()
}

/// E-paper board (full duplex): the server hears the user over the bot, and the bot stops.
#[test]
fn speech_started_while_the_bot_speaks_cuts_it_off() {
    for duplex in [Duplex::Full, Duplex::FullNoAec] {
        let seen = call(duplex);
        assert_eq!(seen.interrupted, [InterruptReason::BargeIn], "{duplex:?}");
        assert_eq!(seen.sink.flushes, 1, "the playout was cut ({duplex:?})");
        // (the receive side decodes ahead of the events: a little of what followed may have
        // reached the playout before the cut, and the flush dropped it)
        assert!(
            (6 * 2400..7 * 2400).contains(&seen.sink.pushed),
            "{} samples reached the playout ({duplex:?})",
            seen.sink.pushed
        );
        assert_eq!(
            seen.sink.after_flush, 0,
            "the rest of the answer was dropped ({duplex:?})"
        );
        assert!(
            seen.turns.contains(&TurnState::UserSpeaking),
            "{:?}",
            seen.turns
        );
        let types = types(&seen.sent);
        assert!(
            !types.iter().any(|t| t == "response.cancel"),
            "the server cancelled: {types:?}"
        );
        let truncate = seen
            .sent
            .iter()
            .find(|t| t.contains("conversation.item.truncate"))
            .unwrap_or_else(|| panic!("no truncate: {types:?}"));
        let v: serde_json::Value = serde_json::from_str(truncate).unwrap();
        assert_eq!(v["item_id"], "item_1");
        let heard = v["audio_end_ms"].as_u64().unwrap();
        assert!((400..=700).contains(&heard), "what was heard: {heard} ms");
    }
}

/// Core2 (half duplex): the microphone was closed while the bot spoke; the event changes
/// nothing, the answer plays whole.
#[test]
fn speech_started_on_a_half_duplex_board_changes_nothing() {
    let seen = call(Duplex::Half);
    assert!(seen.interrupted.is_empty(), "{:?}", seen.interrupted);
    assert_eq!(seen.sink.flushes, 0);
    assert_eq!(seen.sink.pushed, 10 * 2400, "the whole answer");
    let types = types(&seen.sent);
    assert!(
        !types
            .iter()
            .any(|t| t == "conversation.item.truncate" || t == "response.cancel"),
        "{types:?}"
    );
}

// --- the station's own detector (full duplex, `local_barge_in`) -----------------------------

/// 100 ms of the bot's audio (24 kHz) of `item` in `resp`.
fn delta(resp: &str, item: &str) -> String {
    let pcm: Vec<u8> = (0..2400i32)
        .flat_map(|i| ((i * 91 % 12_000 - 6000) as i16).to_le_bytes())
        .collect();
    format!(
        r#"{{"type":"response.output_audio.delta","response_id":"{resp}","item_id":"{item}","content_index":0,"delta":"{}"}}"#,
        grokpb::b64::encode(&pcm)
    )
}

fn stream(sent: Sent, events: &[String]) -> MemStream {
    let mut script = Vec::new();
    ws_text(
        &mut script,
        r#"{"type":"session.created","session":{"id":"sess_1"}}"#,
    );
    for e in events {
        ws_text(&mut script, e);
    }
    MemStream {
        input: Vec::new(),
        pos: 0,
        script: Some(script),
        partial: Vec::new(),
        sent,
    }
}

type Call<'b> = CallSession<'b, MemStream, Xorshift, Shared>;

/// A full-duplex call with the station's detector on, against `events`; `body` drives it.
fn local_call(
    events: &[String],
    sink: Sink,
    body: impl AsyncFnOnce(&mut Call<'_>),
) -> (Sink, Vec<String>) {
    let sent: Sent = Rc::default();
    let mut connector = OneShot(Some(stream(sent.clone(), events)));
    let secret = VoiceSecret {
        websocket_url: "ws://bot.test/v1/realtime/bots/b1",
        model: "grok-voice",
        client_secret: "secret",
        credential: EndUserCredential::CursorGrant("grant"),
        expires_at_unix_seconds: 0,
        server_run: true,
    };
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 1024]);
    let cfg = CallConfig::new(Duplex::Full, 16_000, 24_000);
    assert!(cfg.local_barge_in);
    let sink = Rc::new(RefCell::new(sink));
    embassy_futures::block_on(async {
        let bufs = CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        };
        let mut call = CallSession::dial(
            &mut connector,
            &secret,
            &cfg,
            bufs,
            Xorshift(5),
            Shared(sink.clone()),
            &NoClock,
        )
        .await
        .expect("dial");
        body(&mut call).await;
    });
    let sink = Rc::try_unwrap(sink).ok().unwrap().into_inner();
    let sent = sent.borrow().clone();
    (sink, sent)
}

/// Reads events until the bot's audio of the next answer arrives.
async fn until_bot_audio(call: &mut Call<'_>) {
    loop {
        if matches!(call.next_event().await, CallEvent::BotAudio { .. }) {
            return;
        }
    }
}

/// Reads what the server has sent so far; the interruptions among it.
async fn read_all(call: &mut Call<'_>) -> Vec<InterruptReason> {
    let mut cuts = Vec::new();
    let quiet = embassy_time::Duration::from_millis(100);
    while let Ok(event) = embassy_time::with_timeout(quiet, call.next_event()).await {
        if let CallEvent::Interrupted(r) = event {
            cuts.push(r);
        }
    }
    cuts
}

/// `ms` of the microphone in 20 ms frames: the room (white noise, amplitude 150), with `loud`
/// from `at` ms on: a noise burst (white, amplitude 920) or a voice (150 Hz and harmonics, RMS
/// about 3000). Stops at the first interruption; returns its time, ms.
async fn talk(call: &mut Call<'_>, ms: u32, at: u32, voice: bool) -> Option<u32> {
    let mut rng = 891u32;
    for frame in 0..ms / 20 {
        let mut pcm = [0i16; 320];
        for (i, s) in pcm.iter_mut().enumerate() {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            let t = frame * 20;
            let amp = if t >= at && !voice { 920 } else { 150 };
            let mut v = (rng % (2 * amp + 1)) as i32 - amp as i32;
            if voice && t >= at {
                let x = (frame * 320 + i as u32) as f32 / 16_000.0;
                let h: f32 = (1..=20)
                    .map(|h| (std::f32::consts::TAU * 150.0 * h as f32 * x).sin() / h as f32)
                    .sum();
                v += (h * 3400.0) as i32;
            }
            *s = v as i16;
        }
        call.push_mic(&pcm).await.unwrap();
        if call.turn_state() != TurnState::BotSpeaking {
            return Some(frame * 20 + 20);
        }
    }
    None
}

/// A rustle over the bot: the station's detector hears speech starting (level alone) and
/// ducks the bot for a moment, but it does not go on like speech: no cut, no cancel, the bot
/// plays on at full volume. (Before 2026-12-13 80 ms of it cut the bot: flush, cancel,
/// truncate, a turn of nothing.)
#[test]
fn a_noise_burst_over_the_bot_ducks_it_and_does_not_cut_it() {
    let mut events = vec![
        r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#
            .to_string(),
    ];
    events.extend((0..30).map(|_| delta("resp_1", "item_1")));
    let (sink, sent) = local_call(&events, Sink::default(), async |call| {
        until_bot_audio(call).await;
        // a second of the room, then 300 ms of noise, then the room
        let cut = talk(call, 1000, 1000, false).await;
        assert_eq!(cut, None);
        let mut rng = 7u32;
        for _ in 0..40 {
            let pcm: Vec<i16> = (0..320)
                .map(|_| {
                    rng ^= rng << 13;
                    rng ^= rng >> 17;
                    rng ^= rng << 5;
                    let amp = 920;
                    ((rng % (2 * amp + 1)) as i32 - amp as i32) as i16
                })
                .take(320)
                .collect();
            call.push_mic(&pcm).await.unwrap();
            if call.turn_state() != TurnState::BotSpeaking {
                break;
            }
        }
        assert_eq!(call.turn_state(), TurnState::BotSpeaking);
        assert_eq!(talk(call, 1000, 10_000, false).await, None);
    });
    assert_eq!(sink.flushes, 0);
    assert!(
        sink.ducks >= 1 && !sink.ducked,
        "ducked {} times, now {}",
        sink.ducks,
        sink.ducked
    );
    let types = types(&sent);
    assert!(
        !types
            .iter()
            .any(|t| t == "response.cancel" || t.contains("truncate")),
        "{types:?}"
    );
}

/// The caller talks over the bot: the station's detector confirms it within half a second
/// and cuts the bot once (cancel, truncate of the item being played). The server's
/// `speech_started` for that speech arrives late, when the bot's next answer already plays:
/// it does not cut that answer. A start of new speech does.
#[test]
fn a_voice_cuts_the_bot_once_and_a_late_start_does_not_cut_the_next_answer() {
    for late_is_new in [false, true] {
        let mut events = vec![
            r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#
                .to_string(),
        ];
        events.extend((0..30).map(|_| delta("resp_1", "item_1")));
        events.push(
            r#"{"type":"response.done","response":{"id":"resp_1","status":"cancelled"}}"#.into(),
        );
        events.push(
            r#"{"type":"response.created","response":{"id":"resp_2","status":"in_progress"}}"#
                .into(),
        );
        events.extend((0..3).map(|_| delta("resp_2", "item_2")));
        // (the speech began at 1.0 s of input; the cut came at about 1.3 s)
        let at = if late_is_new { 5000 } else { 1000 };
        events.push(format!(
            r#"{{"type":"input_audio_buffer.speech_started","audio_start_ms":{at},"item_id":"item_u"}}"#
        ));
        events.extend((0..3).map(|_| delta("resp_2", "item_2")));
        let (sink, sent) = local_call(&events, Sink::default(), async |call| {
            until_bot_audio(call).await;
            let cut = talk(call, 2000, 1000, true).await.expect("never cut");
            println!("cut {} ms after the voice began", cut - 1000);
            assert!((1000..=1500).contains(&cut), "cut at {cut} ms");
            assert_eq!(call.turn_state(), TurnState::UserSpeaking);
            // (the rest: the first answer's end, the second answer, the late start)
            let cuts = read_all(call).await;
            if late_is_new {
                assert_eq!(
                    cuts,
                    [InterruptReason::BargeIn; 2],
                    "and the server's cut of the second"
                );
            } else {
                assert_eq!(cuts, [InterruptReason::BargeIn], "the station's cut only");
                assert_eq!(
                    call.turn_state(),
                    TurnState::BotSpeaking,
                    "the second answer plays"
                );
            }
        });
        let types = types(&sent);
        let cancels = types.iter().filter(|t| *t == "response.cancel").count();
        assert_eq!(cancels, 1, "{types:?}");
        let truncates: Vec<serde_json::Value> = sent
            .iter()
            .filter(|t| t.contains("conversation.item.truncate"))
            .map(|t| serde_json::from_str(t).unwrap())
            .collect();
        assert_eq!(truncates[0]["item_id"], "item_1");
        assert_eq!(truncates[0]["content_index"], 0);
        // (what had reached the speaker of it: the session read no more while it listened)
        let heard = truncates[0]["audio_end_ms"].as_u64().unwrap();
        assert!((100..=1000).contains(&heard), "{heard}");
        assert_eq!(sink.flushes, if late_is_new { 2 } else { 1 });
    }
}

/// A cut while one item plays and the next is queued: the one playing is truncated where it
/// was heard, the queued one at 0.
#[test]
fn a_cut_truncates_the_item_being_played() {
    let mut events = vec![
        r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#
            .to_string(),
    ];
    events.extend((0..10).map(|_| delta("resp_1", "item_1")));
    events.extend((0..20).map(|_| delta("resp_1", "item_2")));
    let mut sink = Sink::default();
    sink.limit = Some(12_000);
    let (_, sent) = local_call(&events, sink, async |call| {
        until_bot_audio(call).await;
        // (all of it arrives, half a second of it is played)
        for _ in 0..40 {
            let _ = embassy_time::with_timeout(
                embassy_time::Duration::from_millis(20),
                call.next_event(),
            )
            .await;
        }
        call.interrupt().await.unwrap();
    });
    let truncates: Vec<serde_json::Value> = sent
        .iter()
        .filter(|t| t.contains("conversation.item.truncate"))
        .map(|t| serde_json::from_str(t).unwrap())
        .collect();
    assert_eq!(truncates.len(), 2, "{sent:?}");
    assert_eq!(truncates[0]["item_id"], "item_1");
    assert_eq!(truncates[0]["audio_end_ms"], 500);
    assert_eq!(truncates[1]["item_id"], "item_2");
    assert_eq!(truncates[1]["audio_end_ms"], 0);
}

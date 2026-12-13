//! How a call's line ends: by itself, or by the caller.
//!
//! * The dead-path watchdog (`CallConfig::silence_timeout`: after the server's first `ping`,
//!   this long without any frame ends the call as dropped) with the receive side offloaded, as
//!   on the station: the frames go into a queue on the other core, and the session works
//!   through that queue at the start of every `next_event` — which the station starts again
//!   after every microphone frame (20 ms). A frame that arrives while the session is busy
//!   elsewhere is taken from the queue there, not in the wait that used to note the time of
//!   the last frame.
//! * A hang-up acts at once, also while the rest of an answer that a tap cut off is still
//!   arriving (on a board, megabytes at network speed): the server's answer to the close frame
//!   comes only behind all of it.
//!
//! In memory, real time, a few seconds.

mod offline;

use std::cell::RefCell;
use std::rc::Rc;

use audiokit::turn::Duplex;
use embassy_futures::select::{select, Either};
use embassy_time::{Duration, Instant, Timer};
use grokvoice::call::{
    CallBuffers, CallConfig, CallEvent, CallSession, EndReason, EndUserCredential, PlayoutSink,
    VoiceSecret,
};
use grokvoice::PlainRx;
use offline::{NoClock, OneShot, Xorshift};

type Job = Rc<RefCell<Option<Box<dyn PlainRx>>>>;

/// The server's side: a scripted start, then whatever the test feeds the offloaded receiver.
struct MemStream {
    input: Vec<u8>,
    pos: usize,
    script: Option<Vec<u8>>,
    job: Job,
    /// Once the script is read: this frame again and again, without end (the rest of a long
    /// answer). `None`: a quiet line.
    flood: Option<Vec<u8>>,
    /// What the client wrote after the upgrade.
    written: Rc<RefCell<Vec<u8>>>,
}

#[allow(unsafe_code)]
impl grokvoice::RxOffload for MemStream {
    unsafe fn offload<J: PlainRx + Send>(&mut self, job: J) -> Result<(), J> {
        let boxed: Box<dyn PlainRx + '_> = Box::new(job);
        // SAFETY: the session outlives every use of the job in this test (the test drops the
        // job before the session's buffers)
        let boxed: Box<dyn PlainRx> = unsafe { std::mem::transmute(boxed) };
        *self.job.borrow_mut() = Some(boxed);
        Ok(())
    }

    fn take_back(&mut self) {
        self.job.borrow_mut().take();
    }
}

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
            match &self.flood {
                Some(frame) => {
                    self.input.extend_from_slice(frame);
                    // (as a socket that always has more: the reader never waits)
                    embassy_futures::yield_now().await;
                }
                None => core::future::pending::<()>().await,
            }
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
        } else {
            self.written.borrow_mut().extend_from_slice(buf);
        }
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Never> {
        Ok(())
    }
}

/// Nothing ever plays in these calls.
struct Quiet;
impl PlayoutSink for Quiet {
    fn free(&self) -> usize {
        1 << 20
    }
    fn push(&mut self, _samples: &[i16]) {}
    fn end_of_stream(&mut self) {}
    fn flush(&mut self) {}
    fn queued(&self) -> usize {
        0
    }
    fn played(&self) -> u64 {
        0
    }
    fn is_idle(&self) -> bool {
        true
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

fn secret() -> VoiceSecret<'static> {
    VoiceSecret {
        websocket_url: "ws://bot.test/v1/realtime/bots/b1",
        model: "grok-voice",
        client_secret: "secret",
        credential: EndUserCredential::CursorGrant("grant"),
        expires_at_unix_seconds: 0,
        server_run: true,
    }
}

fn line(script: Vec<u8>, flood: Option<Vec<u8>>) -> (MemStream, Job, Rc<RefCell<Vec<u8>>>) {
    let job: Job = Rc::default();
    let written: Rc<RefCell<Vec<u8>>> = Rc::default();
    let stream = MemStream {
        input: Vec::new(),
        pos: 0,
        script: Some(script),
        job: job.clone(),
        flood,
        written: written.clone(),
    };
    (stream, job, written)
}

fn start_script() -> Vec<u8> {
    let mut script = Vec::new();
    ws_text(
        &mut script,
        r#"{"type":"session.created","session":{"id":"sess_1"}}"#,
    );
    ws_text(
        &mut script,
        r#"{"type":"conversation.created","conversation":{"id":"conv_1"}}"#,
    );
    script
}

/// Runs a call for `secs` the way the station does (a microphone frame every 20 ms, and the
/// wait for the next event started again after each), while the server pings every 100 ms
/// for `pinging` of that time. The pings arrive while the session is busy with the
/// microphone. Returns when and why the call ended, if it did.
fn call(duplex: Duplex, secs: f32, pinging: f32) -> Option<(f32, EndReason)> {
    let (stream, job, _) = line(start_script(), None);
    let mut connector = OneShot(Some(stream));
    let secret = secret();
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 8192], vec![0u8; 1024]);
    let mut cfg = CallConfig::new(duplex, 16_000, 24_000);
    cfg.silence_timeout = Duration::from_millis(400);
    let mut ping = Vec::new();
    ws_text(&mut ping, r#"{"type":"ping","timestamp":1}"#);
    let ended = embassy_futures::block_on(async {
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
            Quiet,
            &NoClock,
        )
        .await
        .expect("dial");
        while !matches!(call.next_event().await, CallEvent::Ready) {}
        assert!(call.offload_rx(Quiet), "the receive side is offloaded");
        let began = Instant::now();
        let mut next_ping = began;
        let ended = loop {
            let t = began.elapsed().as_millis() as f32 / 1000.0;
            if t >= secs {
                break None;
            }
            // (the server's frame comes in while the session sends the microphone's audio)
            if Instant::now() >= next_ping && t < pinging {
                next_ping += Duration::from_millis(100);
                let mut frame = ping.clone();
                let took = job
                    .borrow_mut()
                    .as_mut()
                    .expect("offloaded")
                    .feed(&mut frame);
                assert_eq!(took, frame.len());
            }
            let _ = call.push_mic(&[0i16; 320]).await;
            // the wait for the next event, until the next microphone frame is there
            let next = select(call.next_event(), Timer::after(Duration::from_millis(20))).await;
            if let Either::First(CallEvent::Ended { reason, .. }) = next {
                break Some((began.elapsed().as_millis() as f32 / 1000.0, reason));
            }
        };
        job.borrow_mut().take();
        ended
    });
    ended
}

/// The server pings every 100 ms, the watchdog's limit is 400 ms: the call stays up, on every
/// class of board.
#[test]
fn pings_that_arrive_while_the_session_is_busy_keep_the_call_alive() {
    for duplex in [Duplex::Half, Duplex::Full] {
        assert_eq!(call(duplex, 1.5, 1.5), None, "{duplex:?}");
    }
}

/// And a line that stops bringing anything still ends, within the limit.
#[test]
fn a_line_that_goes_quiet_still_ends_as_dropped() {
    let (at, reason) = call(Duplex::Full, 2.0, 0.5).expect("the call ended");
    assert_eq!(reason, EndReason::Dropped);
    assert!((0.8..1.2).contains(&at), "ended at {at} s");
}

/// A speaker that takes everything and has always just played it (the bot is heard speaking).
struct Playing(Rc<RefCell<u64>>);
impl PlayoutSink for Playing {
    fn free(&self) -> usize {
        1 << 20
    }
    fn push(&mut self, samples: &[i16]) {
        *self.0.borrow_mut() += samples.len() as u64;
    }
    fn end_of_stream(&mut self) {}
    fn flush(&mut self) {}
    fn queued(&self) -> usize {
        0
    }
    fn played(&self) -> u64 {
        *self.0.borrow()
    }
    fn is_idle(&self) -> bool {
        false
    }
}

/// The caller taps while the bot tells a long story, and hangs up while the rest of the story
/// still arrives (here: without end, as from a server that has minutes of it in flight). The
/// hang-up is done at once: the close frame goes out and the call has ended within 150 ms — it
/// does not wait for the server's answer to the close, which would come only behind all of
/// that rest (it waited 1.5 s).
#[test]
fn a_hang_up_while_the_rest_of_a_cut_answer_arrives_acts_at_once() {
    let mut script = start_script();
    ws_text(
        &mut script,
        r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#,
    );
    // 100 ms of 24 kHz audio per delta
    let pcm: Vec<u8> = (0..2400i32)
        .flat_map(|i| ((i * 91 % 12_000 - 6000) as i16).to_le_bytes())
        .collect();
    let mut delta = Vec::new();
    ws_text(
        &mut delta,
        &format!(
            r#"{{"type":"response.output_audio.delta","response_id":"resp_1","item_id":"item_1","content_index":0,"delta":"{}"}}"#,
            grokpb::b64::encode(&pcm)
        ),
    );
    let (stream, _job, written) = line(script, Some(delta));
    let mut connector = OneShot(Some(stream));
    let secret = secret();
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 8192], vec![0u8; 1024]);
    let played = Rc::new(RefCell::new(0u64));
    let cfg = CallConfig::new(Duplex::Full, 16_000, 24_000);
    let (took, reason) = embassy_futures::block_on(async {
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
            Playing(played.clone()),
            &NoClock,
        )
        .await
        .expect("dial");
        // the bot speaks
        let began = Instant::now();
        while *played.borrow() < 24_000 {
            assert!(began.elapsed() < Duration::from_secs(5), "no answer");
            let _ = select(call.next_event(), Timer::after(Duration::from_millis(20))).await;
        }
        // the tap; the rest goes on arriving
        call.interrupt_local().expect("the tap");
        let cut = Instant::now();
        while cut.elapsed() < Duration::from_millis(200) {
            let _ = select(call.next_event(), Timer::after(Duration::from_millis(20))).await;
        }
        assert!(call.catching_up(), "the rest of the answer is being read");
        // the hang-up
        let t = Instant::now();
        call.hang_up().await;
        let took = t.elapsed();
        let reason = match call.next_event().await {
            CallEvent::Ended { reason, .. } => reason,
            other => panic!("{other:?}"),
        };
        (took, reason)
    });
    assert_eq!(reason, EndReason::HungUp);
    assert!(
        took < Duration::from_millis(250),
        "the hang-up took {} ms",
        took.as_millis()
    );
    // (the close frame, code 1000, went out: client frames are masked)
    let w = written.borrow();
    let close = w
        .windows(2)
        .position(|b| b == [0x88, 0x82])
        .expect("a close frame");
    let mask = &w[close + 2..close + 6];
    let code = [w[close + 6] ^ mask[0], w[close + 7] ^ mask[1]];
    assert_eq!(u16::from_be_bytes(code), 1000);
}

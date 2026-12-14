//! Bring-up: a call's session without the service and without an account
//! (`scall SECONDS [TAP_MS] [REST_KB] [nomic]`).
//!
//! The real `grokvoice::call::CallSession` runs over a stream that is half real and half made
//! up. Every byte it reads is first read from a TLS download of a public speed-test host (so
//! the radio, the stack and the record layer do the work of a call's line, at the pace of
//! that line) and then replaced by the next byte of a made-up realtime conversation: the
//! answer to the upgrade, `session.created`, and — two seconds after the line is ready — an
//! answer that never ends by itself, in `response.output_audio.delta` events of the size the
//! service sends (90 kB of base64 silence in one WebSocket frame). Everything the session
//! writes — `session.update`, the microphone's frames, the messages of an interruption —
//! goes into the body of a TLS upload to the same host.
//!
//! Around it, what the call controller does: the playout buffer of a call (6 s, a second in
//! hand) emptied at the pace of a speaker, a microphone block every 20 ms while the turn
//! lets it (noise, through the high-pass, the meter, the level control and the detector the
//! controller runs), a tap `TAP_MS` into the answer. `REST_KB` after the tap the made-up
//! answer ends (`response.done`), and the session's own log says how fast the rest was
//! read; `NET` lines (see `netstat`) and the session's line say where the time went.
//!
//! When the download's connection can run the call's receive side where the data arrives
//! (`RxOffload`: our own TLS records, opened in the frames on the APP core), the made-up
//! conversation goes with it: the download's plaintext is replaced in place, in the frame,
//! before the call's receive side parses it.
//!
//! What it does not have: the service, one socket for both directions (here two), the call
//! screen, the real microphone and speaker.
use alloc::{format, vec, vec::Vec};
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use audiokit::{
    filter::DcBlocker,
    level::LevelMeter,
    playout::{Playout, PlayoutConfig},
    turn::{Duplex, TurnState},
    vad::{Vad, VadConfig},
};
use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer};
use embedded_io_async::{ErrorType, Read, Write};
use grokvoice::call::{
    CallBuffers, CallConfig, CallEvent, CallSession, CsPlayout, EndUserCredential, VoiceSecret,
};
use grokvoice::{PlainRx, RxOffload};
use station::platform::{Connection, Endpoint, Net, NetError, Security};

use crate::net::tls::{Conn, EspNet};

/// The speed-test host (`STATION_BENCH_HOST` / `STATION_BENCH_PORT` at build time: a local
/// stand-in with the same two paths, when the way to the public host is slower than the
/// station).
pub(crate) const HOST: &str = match option_env!("STATION_BENCH_HOST") {
    Some(h) => h,
    None => "speed.cloudflare.com",
};
pub(crate) const PORT: u16 = match option_env!("STATION_BENCH_PORT") {
    Some(p) => {
        let (p, mut n, mut i) = (p.as_bytes(), 0u16, 0);
        while i < p.len() {
            n = n * 10 + (p[i] - b'0') as u16;
            i += 1;
        }
        n
    }
    None => 443,
};
/// Base64 characters of one audio event (1.4 s of speech; the service's are 4 to 125 kB).
const DELTA_CHARS: usize = 90_000;
const DELTA_HEAD: &[u8] = br#"{"type":"response.output_audio.delta","event_id":"e","response_id":"resp_1","item_id":"item_1","output_index":0,"content_index":0,"delta":""#;
const DELTA_TAIL: &[u8] = br#""}"#;

/// One WebSocket text frame from the server.
fn frame(out: &mut Vec<u8>, text: &[u8]) {
    frame_head(out, text.len());
    out.extend_from_slice(text);
}

fn frame_head(out: &mut Vec<u8>, len: usize) {
    out.push(0x81);
    if len < 126 {
        out.push(len as u8);
    } else if len < 65_536 {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
}

/// The made-up server side.
struct Script<'a> {
    /// Bytes that are delivered at once (they cost no network).
    ready: Vec<u8>,
    upgraded: bool,
    /// The answer begins then (`None`: not yet known).
    answer_at: Option<Instant>,
    answering: bool,
    /// Position in the audio event being delivered, and what is in front of its characters.
    at: usize,
    head: Vec<u8>,
    /// Bytes of the answer delivered so far, and where it ends (set by the tap).
    answer_bytes: usize,
    ends_at: Option<usize>,
    done: bool,
    tapped: &'a AtomicBool,
    rest: usize,
}

impl Script<'_> {
    /// Looks at what the session writes: the upgrade request carries the key to answer.
    fn sent(&mut self, data: &[u8]) {
        if self.upgraded {
            return;
        }
        const KEY: &[u8] = b"Sec-WebSocket-Key: ";
        let Some(at) = data.windows(KEY.len()).position(|w| w == KEY) else {
            return;
        };
        let key = &data[at + KEY.len()..];
        let key = &key[..key.iter().position(|b| *b == b'\r').unwrap_or(key.len())];
        let accept = grokvoice::ws::accept_key(key);
        self.upgraded = true;
        self.ready.extend_from_slice(
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                core::str::from_utf8(&accept).unwrap_or("")
            )
            .as_bytes(),
        );
        frame(
            &mut self.ready,
            br#"{"type":"session.created","event_id":"e","session":{"id":"sess_1","model":"m","object":"realtime.session"}}"#,
        );
        frame(
            &mut self.ready,
            br#"{"type":"conversation.created","conversation":{"id":"conv_1","object":"realtime.conversation"}}"#,
        );
        frame(
            &mut self.ready,
            br#"{"type":"session.updated","event_id":"e","session":{"id":"sess_1"}}"#,
        );
        self.answer_at = Some(Instant::now() + Duration::from_secs(2));
    }

    /// Fills `buf` with the next bytes of the answer.
    fn answer(&mut self, buf: &mut [u8]) {
        let total = self.head.len() + DELTA_CHARS + DELTA_TAIL.len();
        let mut done = 0;
        while done < buf.len() {
            let (h, c) = (self.head.len(), self.head.len() + DELTA_CHARS);
            let n = if self.at < h {
                let n = (h - self.at).min(buf.len() - done);
                buf[done..done + n].copy_from_slice(&self.head[self.at..self.at + n]);
                n
            } else if self.at < c {
                let n = (c - self.at).min(buf.len() - done);
                buf[done..done + n].fill(b'A');
                n
            } else {
                let n = (total - self.at).min(buf.len() - done);
                buf[done..done + n].copy_from_slice(&DELTA_TAIL[self.at - c..self.at - c + n]);
                n
            };
            self.at = (self.at + n) % total;
            done += n;
        }
        self.answer_bytes += buf.len();
    }

    /// How many bytes the event that is being delivered still has.
    fn event_left(&self) -> usize {
        match self.at {
            0 => 0,
            at => self.head.len() + DELTA_CHARS + DELTA_TAIL.len() - at,
        }
    }
}

/// The session's stream: reads cost a download, writes are an upload.
struct Synth<'a> {
    down: &'a mut Conn,
    up: &'a mut Conn,
    /// (with the receive side once that is offloaded)
    script: Option<Script<'a>>,
}

/// The call's receive side as the download's connection runs it, behind the made-up
/// conversation: the download's plaintext replaced in place.
struct ScriptJob<'a, J> {
    inner: J,
    script: Script<'a>,
    /// Bytes at the front of what is offered next that were replaced already (offered, not
    /// taken).
    ahead: usize,
}

impl<J: PlainRx> PlainRx for ScriptJob<'_, J> {
    fn feed(&mut self, data: &mut [u8]) -> usize {
        if self.ahead > 0 {
            let n = self.inner.feed(&mut data[..self.ahead]);
            self.ahead -= n;
            return n;
        }
        loop {
            let s = &mut self.script;
            if !s.ready.is_empty() {
                let n = self.inner.feed(&mut s.ready[..]);
                s.ready.drain(..n);
                if !s.ready.is_empty() {
                    return 0;
                }
            }
            if s.done {
                // (nothing more is read: the download waits)
                return 0;
            }
            if !s.answering {
                match s.answer_at {
                    Some(at) if Instant::now() >= at => {
                        s.answering = true;
                        frame(
                            &mut s.ready,
                            br#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#,
                        );
                        continue;
                    }
                    _ => return 0,
                }
            }
            if s.ends_at.is_none() && s.tapped.load(Ordering::Relaxed) {
                s.ends_at = Some(s.answer_bytes + s.rest);
            }
            let mut want = data.len();
            if s.ends_at.is_some_and(|end| s.answer_bytes >= end) {
                want = want.min(s.event_left());
                if want == 0 {
                    s.done = true;
                    frame(
                        &mut s.ready,
                        br#"{"type":"response.done","response":{"id":"resp_1","status":"cancelled"}}"#,
                    );
                    continue;
                }
            }
            s.answer(&mut data[..want]);
            let n = self.inner.feed(&mut data[..want]);
            self.ahead = want - n;
            return n;
        }
    }

    fn end(&mut self, failed: bool) {
        self.inner.end(failed)
    }

    /// Nothing before the answer is due and after its end (the script takes nothing then: in
    /// a call the service sends nothing), else what the call's receive side can take.
    fn room(&mut self) -> usize {
        let s = &self.script;
        let due = s.answering || s.answer_at.is_some_and(|at| Instant::now() >= at);
        if !due || s.done { 0 } else { self.inner.room() }
    }
}

#[allow(unsafe_code)]
impl RxOffload for Synth<'_> {
    unsafe fn offload<J: PlainRx + Send>(&mut self, job: J) -> Result<(), J> {
        let Some(script) = self.script.take() else {
            return Err(job);
        };
        let job = ScriptJob {
            inner: job,
            script,
            ahead: 0,
        };
        // SAFETY: the caller's (the script lives as long as the session's buffers)
        match unsafe { self.down.offload(job) } {
            Ok(()) => Ok(()),
            Err(job) => {
                self.script = Some(job.script);
                Err(job.inner)
            }
        }
    }

    fn take_back(&mut self) {
        self.down.take_back();
    }
}

impl ErrorType for Synth<'_> {
    type Error = NetError;
}

impl Read for Synth<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        loop {
            let Some(s) = self.script.as_mut() else {
                // (offloaded: everything goes to the receive side)
                return core::future::pending().await;
            };
            if !s.ready.is_empty() {
                let n = s.ready.len().min(buf.len());
                buf[..n].copy_from_slice(&s.ready[..n]);
                s.ready.drain(..n);
                return Ok(n);
            }
            if s.done {
                return core::future::pending().await;
            }
            if !s.answering {
                match s.answer_at {
                    None => Timer::after(Duration::from_millis(20)).await,
                    Some(at) => {
                        Timer::at(at).await;
                        s.answering = true;
                        frame(
                            &mut s.ready,
                            br#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#,
                        );
                    }
                }
                continue;
            }
            // The answer ends `rest` bytes after the tap, at the end of an event.
            if s.ends_at.is_none() && s.tapped.load(Ordering::Relaxed) {
                s.ends_at = Some(s.answer_bytes + s.rest);
            }
            let mut want = buf.len();
            if s.ends_at.is_some_and(|end| s.answer_bytes >= end) {
                want = want.min(s.event_left());
                if want == 0 {
                    s.done = true;
                    frame(
                        &mut s.ready,
                        br#"{"type":"response.done","response":{"id":"resp_1","status":"cancelled"}}"#,
                    );
                    continue;
                }
            }
            let n = self.down.read(&mut buf[..want]).await?;
            if n == 0 {
                return Ok(0);
            }
            if let Some(s) = self.script.as_mut() {
                s.answer(&mut buf[..n]);
            }
            return Ok(n);
        }
    }
}

impl Write for Synth<'_> {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, NetError> {
        if let Some(s) = self.script.as_mut() {
            s.sent(buf);
        }
        self.up.write(buf).await
    }

    async fn flush(&mut self) -> Result<(), NetError> {
        self.up.flush().await
    }
}

struct Lcg(u32);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0 >> 8
    }
}

impl grokvoice::Rng for Lcg {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            *b = self.next() as u8;
        }
    }
}

pub async fn run(
    net: &EspNet,
    secs: u64,
    tap_ms: u64,
    rest_kb: usize,
    // 0: no microphone; 1: as in a call; 2: without the controller's part of its path
    mic: u8,
    rx_len: usize,
    // microphone blocks that are worked through together
    batch: u32,
) {
    let open = || async {
        net.connect(&Endpoint {
            host: HOST,
            port: PORT,
            security: Security::Tls {
                alpn: &["http/1.1"],
            },
        })
        .await
    };
    crate::mem::reset_watermarks();
    let ext0 = crate::mem::external_free();
    let radio = super::net::RadioCount::now();
    // (the download is the connection whose seconds are counted: `NET` lines)
    crate::probe::netstat::WATCH_NEXT.store(true, core::sync::atomic::Ordering::Relaxed);
    let (Ok(mut down), Ok(mut up)) = (open().await, open().await) else {
        log::info!("console: scall: connect failed");
        return;
    };
    let post = format!(
        "POST /__up HTTP/1.1\r\nHost: {HOST}\r\nUser-Agent: curl/8.5.0\r\nAccept: */*\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        secs * 100_000
    );
    // (no more than can be read in the time: the host counts what is asked for)
    let get = format!(
        "GET /__down?bytes={} HTTP/1.1\r\nHost: {HOST}\r\nUser-Agent: curl/8.5.0\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        secs * 700_000
    );
    let started = async {
        up.write_all(post.as_bytes()).await?;
        down.write_all(get.as_bytes()).await?;
        down.flush().await
    }
    .await;
    if let Err(e) = started {
        log::info!("console: scall: {e}");
        return;
    }

    let tapped = AtomicBool::new(false);
    let mut head = Vec::new();
    frame_head(&mut head, DELTA_HEAD.len() + DELTA_CHARS + DELTA_TAIL.len());
    head.extend_from_slice(DELTA_HEAD);
    let synth = Synth {
        down: &mut down,
        up: &mut up,
        script: Some(Script {
            ready: Vec::new(),
            upgraded: false,
            answer_at: None,
            answering: false,
            at: 0,
            head,
            answer_bytes: 0,
            ends_at: None,
            done: false,
            tapped: &tapped,
            rest: rest_kb * 1000,
        }),
    };
    // The memory of a call as the station gives it (`station::cloud`, `convo::Mem`).
    let (mut rx, mut tx, mut hold) = (vec![0u8; rx_len], vec![0u8; 48 * 1024], vec![0u8; 1024]);
    let playout = critical_section::Mutex::new(RefCell::new(Playout::new(
        vec![0i16; 24_000 * 6],
        PlayoutConfig {
            sample_rate: 24_000,
            prebuffer_ms: 1000,
            ..Default::default()
        },
    )));
    let playout = CsPlayout(&playout);
    let cfg = CallConfig::new(Duplex::Half, 16_000, 24_000);
    let secret = VoiceSecret {
        websocket_url: "wss://speed.cloudflare.com/v1/realtime",
        model: "m",
        client_secret: "s",
        credential: EndUserCredential::None,
        expires_at_unix_seconds: 0,
        server_run: true,
    };
    let mut call = match CallSession::start(
        synth,
        &secret,
        &cfg,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        Lcg(1),
        playout,
    )
    .await
    {
        Ok(call) => call,
        Err(e) => {
            log::info!("console: scall: {e}");
            return;
        }
    };
    let offloaded = call.offload_rx(playout);
    log::info!(
        "scall: the receive side runs {}",
        if offloaded {
            "on the APP core, in the frames"
        } else {
            "in the session"
        }
    );
    #[cfg(feature = "bringup")]
    let _ = super::net::reader_stats(true);

    // What the call controller runs on the microphone's blocks.
    let mut hpf = DcBlocker::new(16_000, 80);
    let mut meter = LevelMeter::new(16_000, 200);
    let mut level = callaudio::uplink::Uplink::new(16_000);
    let mut heard = Vad::new(16_000, VadConfig::barge_in());
    let mut noise = Lcg(7);
    let mut frame_pcm = [0i16; 320];
    let mut block = [0i16; 480];

    let t0 = Instant::now();
    let stop = t0 + Duration::from_secs(secs);
    let mut tick = t0;
    let (mut bot_began, mut tap_at, mut through): (Option<Instant>, Option<Instant>, bool) =
        (None, None, false);
    let (mut late_ms, mut blocks) = (0u64, 0u32);
    let (mut due, mut batching) = (0u32, false);
    // (µs in the stages of the microphone's path that the controller runs)
    let mut stage = [0u32; 5];
    let lap = |since: &mut Instant, sum: &mut u32| {
        *sum += since.elapsed().as_micros() as u32;
        *since = Instant::now();
    };
    {
        let t = Instant::now();
        for _ in 0..1000 {
            core::hint::black_box(Instant::now());
        }
        log::info!(
            "scall: 1000 readings of the clock take {} us",
            t.elapsed().as_micros()
        );
    }
    let mut end = stop;
    loop {
        let event = async {
            match call.next_event().await {
                CallEvent::TurnState(state) => Some(Ok(state)),
                CallEvent::Ended { .. } => Some(Err(())),
                _ => None,
            }
        };
        match select(event, Timer::at(tick.min(end))).await {
            Either::First(Some(Err(()))) => break,
            Either::First(Some(Ok(state))) => {
                log::info!("scall: {state:?}");
                if state == TurnState::BotSpeaking {
                    bot_began.get_or_insert(Instant::now());
                }
            }
            Either::First(None) => {}
            Either::Second(()) => {
                if Instant::now() >= end {
                    break;
                }
                late_ms = late_ms.max(tick.elapsed().as_millis());
                tick += Duration::from_millis(20);
                // the speaker
                playout.with(|p| {
                    if !p.is_idle() {
                        p.pop(&mut block);
                    }
                });
                // the microphone
                if mic != 0 && call.mic_wanted() {
                    due += 1;
                }
                let mut failed = false;
                while due >= batch.max(1) || (due > 0 && batching) {
                    batching = true;
                    due -= 1;
                    let mut since = Instant::now();
                    for s in &mut frame_pcm {
                        *s = (noise.next() % 400) as i16 - 200;
                    }
                    lap(&mut since, &mut stage[0]);
                    if mic == 1 {
                        hpf.process(&mut frame_pcm);
                        lap(&mut since, &mut stage[1]);
                        meter.update(&frame_pcm);
                        lap(&mut since, &mut stage[2]);
                        level.process(&mut frame_pcm);
                        lap(&mut since, &mut stage[3]);
                        heard.process(&frame_pcm);
                        lap(&mut since, &mut stage[4]);
                    }
                    blocks += 1;
                    if call.push_mic(&frame_pcm).await.is_err() {
                        failed = true;
                        break;
                    }
                }
                batching = false;
                if failed {
                    break;
                }
                if tap_at.is_none()
                    && bot_began.is_some_and(|t| t.elapsed() >= Duration::from_millis(tap_ms))
                {
                    log::info!("scall: tap");
                    // (an image with the profiler samples the reading of the rest)
                    #[cfg(feature = "prof")]
                    crate::prof::arm();
                    tap_at = Some(Instant::now());
                    tapped.store(true, Ordering::Relaxed);
                    if call.interrupt().await.is_err() {
                        break;
                    }
                }
                if tap_at.is_some() && !through && !call.catching_up() {
                    through = true;
                    end = Instant::now() + Duration::from_millis(300);
                }
            }
        }
    }
    log::info!(
        "console: scall: {} s; the rest was through {} ms after the tap ({}); {blocks} microphone blocks, a 20 ms tick was at most {late_ms} ms late; internal heap lowest {} B",
        t0.elapsed().as_secs(),
        tap_at.map_or(0, |t| t.elapsed().as_millis()),
        if through {
            "read to its end"
        } else {
            "NOT read to its end"
        },
        crate::mem::watermarks().0,
    );
    log::info!(
        "console: scall: psram {ext0} B free before, lowest {} B; {}",
        crate::mem::watermarks().1,
        radio.since()
    );
    let per = |us: u32| us / blocks.max(1);
    log::info!(
        "console: scall: per microphone block of 20 ms, in us: noise {}, high-pass {}, meter {}, level control {}, speech detector {}",
        per(stage[0]),
        per(stage[1]),
        per(stage[2]),
        per(stage[3]),
        per(stage[4]),
    );
    #[cfg(feature = "bringup")]
    log::info!("console: scall: {}", super::net::reader_stats(false));
    drop(call);
    up.close().await;
    down.close().await;
}

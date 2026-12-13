//! Heap and CPU measurements of the sessions, against canned servers in memory (no sockets,
//! no emulator): what `grokvoice`, `audiokit` and `grokpb` allocate, and how long the hot
//! paths take on the host. The numbers are printed (`cargo test --test memory -- --nocapture`)
//! and bounded by assertions; README.md quotes them.

mod offline;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

use audiokit::turn::Duplex;
use grokpb::aiserver::v1 as pb;
use grokpb::Message;
use grokvoice::call::{
    CallBuffers, CallConfig, CallEvent, CallSession, EndUserCredential, PlayoutSink, VoiceSecret,
};
use grokvoice::dictation::{Dictation, DictationBuffers, DictationConfig, DictationPath};
use grokvoice::tts::{self, TtsBuffers, TtsConfig, TtsRequest};
use grokvoice::{AuthProvider, Url};
use offline::{NoClock, OneShot, Xorshift};

// --- a counting allocator: only what the measured code allocates on this thread -------------

struct Counting;

static CURRENT: AtomicIsize = AtomicIsize::new(0);
static PEAK: AtomicIsize = AtomicIsize::new(0);
static COUNT: AtomicUsize = AtomicUsize::new(0);
static LARGEST: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ON.try_with(Cell::get).unwrap_or(false) {
            let now = CURRENT.fetch_add(layout.size() as isize, Ordering::Relaxed)
                + layout.size() as isize;
            PEAK.fetch_max(now, Ordering::Relaxed);
            COUNT.fetch_add(1, Ordering::Relaxed);
            LARGEST.fetch_max(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ON.try_with(Cell::get).unwrap_or(false) {
            CURRENT.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        }
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Runs embedder-side code without counting its allocations.
fn uncounted<T>(f: impl FnOnce() -> T) -> T {
    let was = ON.replace(false);
    let out = f();
    ON.set(was);
    out
}

#[derive(Debug, Clone, Copy)]
struct Heap {
    /// In use right now.
    current: isize,
    peak: isize,
    allocations: usize,
    largest: usize,
}

fn heap() -> Heap {
    Heap {
        current: CURRENT.load(Ordering::Relaxed),
        peak: PEAK.load(Ordering::Relaxed),
        allocations: COUNT.load(Ordering::Relaxed),
        largest: LARGEST.load(Ordering::Relaxed),
    }
}

/// The counters are global: one measurement at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn start_counting() {
    // The host's time driver allocates when it is first used; that is the platform's memory.
    embassy_futures::block_on(embassy_time::Timer::after(
        embassy_time::Duration::from_millis(1),
    ));
    CURRENT.store(0, Ordering::Relaxed);
    PEAK.store(0, Ordering::Relaxed);
    COUNT.store(0, Ordering::Relaxed);
    LARGEST.store(0, Ordering::Relaxed);
    ON.set(true);
}

// --- a scripted stream ----------------------------------------------------------------------

/// Called with what the client wrote; may append to the server's bytes.
type OnWrite = Box<dyn FnMut(&[u8], &mut Vec<u8>)>;

/// Serves prepared bytes; reacts to what the client writes through `on_write`.
struct MemStream {
    input: Vec<u8>,
    pos: usize,
    written: usize,
    on_write: OnWrite,
}

impl grokvoice::RxOffload for MemStream {}

impl Drop for MemStream {
    fn drop(&mut self) {
        // The script was allocated outside the measurement; free it outside, too.
        uncounted(|| {
            self.input = Vec::new();
            self.on_write = Box::new(|_, _| {});
        });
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
            // Nothing more for now: a quiet socket.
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
        self.written += buf.len();
        uncounted(|| (self.on_write)(buf, &mut self.input));
        Ok(buf.len())
    }

    async fn flush(&mut self) -> Result<(), Never> {
        Ok(())
    }
}

/// A user-RPC header set of realistic size (the access token is a JWT of about 600 bytes).
struct Headers;
impl AuthProvider for Headers {
    fn request_headers(&mut self, emit: &mut dyn FnMut(&str, &str)) {
        emit("user-agent", "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Sand/1.9.0 Safari/537.36");
        emit("x-cursor-client-type", "sand");
        emit("x-cursor-client-version", "1.9.0");
        emit("x-cursor-client-os", "linux");
        emit("x-cursor-client-app", "grok-bot-desktop");
        emit("x-cursor-client-source", "sand-desktop");
        emit("x-sand-box-namespace", "prod");
        let token = format!("Bearer {}", "t".repeat(600));
        emit("authorization", &token);
        emit(
            "x-cursor-checksum",
            "RQQGHwNK00000000-0000-4000-8000-000000000000",
        );
        emit("x-ghost-mode", "true");
        emit("x-request-id", "00000000-0000-4000-8000-000000000001");
    }
}

/// A sink that takes everything at once (the speaker is not what is measured).
#[derive(Default)]
struct NullSink {
    samples: u64,
}

impl PlayoutSink for NullSink {
    fn free(&self) -> usize {
        1 << 20
    }
    fn push(&mut self, samples: &[i16]) {
        self.samples += samples.len() as u64;
    }
    fn end_of_stream(&mut self) {}
    fn flush(&mut self) {}
    fn queued(&self) -> usize {
        0
    }
    fn played(&self) -> u64 {
        self.samples
    }
    fn is_idle(&self) -> bool {
        true
    }
}

fn ws_text(out: &mut Vec<u8>, text: &str) {
    out.push(0x81);
    match text.len() {
        n if n < 126 => out.push(n as u8),
        n if n <= 0xFFFF => {
            out.push(126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(text.as_bytes());
}

/// The server side of a call: answers the upgrade, then plays `seconds` of bot audio in
/// 100 ms deltas with captions; answers a close frame with a close frame.
fn call_server(seconds: u32) -> MemStream {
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
    let pcm: Vec<u8> = (0..2400i32)
        .flat_map(|i| ((i * 91 % 12_000 - 6000) as i16).to_le_bytes())
        .collect();
    let b64 = grokpb::b64::encode(&pcm);
    for i in 0..seconds * 10 {
        ws_text(
            &mut script,
            &format!(
                r#"{{"type":"response.output_audio_transcript.delta","response_id":"resp_1","item_id":"item_1","delta":"word{i} "}}"#
            ),
        );
        ws_text(
            &mut script,
            &format!(
                r#"{{"type":"response.output_audio.delta","response_id":"resp_1","item_id":"item_1","content_index":0,"delta":"{b64}"}}"#
            ),
        );
    }
    ws_text(
        &mut script,
        r#"{"type":"response.done","response":{"id":"resp_1","status":"completed"}}"#,
    );
    ws_text(
        &mut script,
        r#"{"type":"input_audio_buffer.speech_started","item_id":"item_u"}"#,
    );
    let mut upgraded = false;
    let mut script = Some(script);
    MemStream {
        input: Vec::new(),
        pos: 0,
        written: 0,
        on_write: Box::new(move |bytes, input| {
            if !upgraded {
                let text = String::from_utf8_lossy(bytes);
                let Some(at) = text.find("Sec-WebSocket-Key: ") else {
                    return;
                };
                let key = &text[at + 19..at + 19 + 24];
                let accept = grokvoice::ws::accept_key(key.as_bytes());
                input.extend_from_slice(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n", std::str::from_utf8(&accept).unwrap()).as_bytes());
                input.extend_from_slice(&script.take().unwrap());
                upgraded = true;
            } else if bytes.first() == Some(&0x88) {
                input.extend_from_slice(&[0x88, 0x02, 0x03, 0xE8]);
            }
        }),
    }
}

#[test]
fn call_heap_and_cpu() {
    let _serial = serial();
    const SECONDS: u32 = 60;
    let mut connector = OneShot(Some(call_server(SECONDS)));
    let url = "ws://bot.test/v1/realtime/bots/b1";
    let secret = VoiceSecret {
        websocket_url: url,
        model: "grok-voice",
        client_secret: &"s".repeat(60),
        credential: EndUserCredential::CursorGrant(&"g".repeat(600)),
        expires_at_unix_seconds: 0,
        server_run: true,
    };
    let (mut rx, mut tx, mut hold) = (vec![0u8; 2048], vec![0u8; 4096], vec![0u8; 1024]);
    let cfg = CallConfig::new(Duplex::Full, 16_000, 24_000);
    let mic: Vec<i16> = (0..320i32)
        .map(|i| ((i * 331) % 8000 - 4000) as i16)
        .collect();

    start_counting();
    let (after_dial, steady, downlink, uplink, session_size) = embassy_futures::block_on(async {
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
            NullSink::default(),
            &NoClock,
        )
        .await
        .expect("dial");
        let after_dial = heap();
        // Downlink: the whole scripted answer.
        let started = std::time::Instant::now();
        let mut samples = 0usize;
        let mut captions = 0usize;
        loop {
            match call.next_event().await {
                CallEvent::BotAudio { samples: n } => samples += n,
                CallEvent::BotTranscriptDelta(t) => captions += t.len(),
                // The scripted speech_started at the end.
                CallEvent::TurnState(audiokit::turn::TurnState::UserSpeaking) => break,
                CallEvent::Ended { reason, .. } => panic!("ended: {reason:?}"),
                _ => {}
            }
        }
        let downlink = started.elapsed();
        assert_eq!(samples as u32, SECONDS * 24_000);
        assert!(captions > 0);
        let steady = heap();
        // Uplink: the same amount of microphone audio (16 kHz in, resampled to 24 kHz).
        let started = std::time::Instant::now();
        for _ in 0..SECONDS * 50 {
            call.push_mic(&mic).await.expect("push_mic");
        }
        let uplink = started.elapsed();
        call.hang_up().await;
        let size = std::mem::size_of_val(&call);
        (after_dial, steady, downlink, uplink, size)
    });
    ON.set(false);
    let end = heap();
    println!(
        "call: session struct {session_size} B (+ caller buffers rx 2048, tx 4096, hold 1024)"
    );
    println!(
        "call: heap after dial {} B, steady {} B, peak {} B, {} allocations (largest {} B)",
        after_dial.current, steady.current, end.peak, end.allocations, end.largest
    );
    println!(
        "call: host CPU per second of audio: downlink (JSON + base64 + PCM) {:.1} us, uplink (turn + resample 16k->24k + base64 + mask) {:.1} us",
        downlink.as_secs_f64() * 1e6 / SECONDS as f64,
        uplink.as_secs_f64() * 1e6 / SECONDS as f64
    );
    // The heap a call holds: the queue between its receive side and the session (2 kB), the
    // text of the last event (the hold buffer's size) and the receive side's state (boxed so
    // that the session, which embedders' futures move around, stays small), taken when it
    // starts.
    assert_eq!(
        steady.current, after_dial.current,
        "a running call's heap does not grow"
    );
    assert!(
        steady.current <= 2048 + 1024 + 2048,
        "a running call holds {} B of heap",
        steady.current
    );
    assert!(end.peak <= 6144, "peak heap of a call: {} B", end.peak);
    assert_eq!(
        steady.allocations, after_dial.allocations,
        "no allocation per event or per audio frame"
    );
    assert!(session_size <= 2048, "CallSession is {session_size} bytes");
}

#[test]
fn dictation_heap() {
    let _serial = serial();
    let pcm: Vec<i16> = (0..320i32)
        .map(|i| ((i * 331) % 8000 - 4000) as i16)
        .collect();
    let api = Url::parse("https://api2.cursor.sh").unwrap();

    let response = pb::TranscribeAudioResponse {
        text: "word ".repeat(120),
        transcription_time_ms: 900,
    }
    .encode_to_vec();
    let mut canned = format!("HTTP/1.1 200 OK\r\ncontent-type: application/proto\r\ncontent-length: {}\r\ndate: Wed, 09 Dec 2026 10:00:00 GMT\r\n\r\n", response.len()).into_bytes();
    canned.extend_from_slice(&response);
    let mut canned = Some(canned);
    let stream = MemStream {
        input: Vec::new(),
        pos: 0,
        written: 0,
        on_write: Box::new(move |_, input| {
            if let Some(c) = canned.take() {
                input.extend_from_slice(&c);
            }
        }),
    };
    let (mut rx, mut tx, mut audio) = (vec![0u8; 1024], vec![0u8; 2048], vec![0u8; 30 * 32_000]);
    let cfg = DictationConfig::new(api, DictationPath::Unary);
    let mut connector = OneShot(Some(stream));
    start_counting();
    let (recording, size) = embassy_futures::block_on(async {
        let bufs = DictationBuffers {
            rx: &mut rx,
            tx: &mut tx,
            audio: &mut audio,
        };
        let mut d = Dictation::start(&mut connector, Headers, &cfg, bufs)
            .await
            .expect("start");
        for _ in 0..1500 {
            d.push_audio(&pcm).await.expect("push");
        }
        let recording = heap();
        let size = std::mem::size_of_val(&d);
        assert_eq!(d.finish().await.expect("text").len(), 600);
        (recording, size)
    });
    ON.set(false);
    let end = heap();
    println!("dictation/unary: struct {size} B (+ caller buffers rx 1024, tx 2048, audio = the recording, 32 kB per second)");
    println!("dictation/unary: heap while recording {} B, peak {} B (during the upload), {} allocations (largest {} B)", recording.current, end.peak, end.allocations, end.largest);
    assert!(
        recording.current <= 256,
        "heap while recording: {} B",
        recording.current
    );
    assert!(
        end.peak <= 4096,
        "peak heap of a unary dictation: {} B",
        end.peak
    );
}

#[test]
fn tts_heap_and_cpu() {
    let _serial = serial();
    let clip = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../audiokit/tests/data/speech_24k_mono_64k.mp3"
    ))
    .expect("fixture");
    let response = pb::TextToSpeechResponse {
        audio: clip.clone(),
        mime_type: "audio/mpeg".into(),
        synthesis_time_ms: 700,
        ..Default::default()
    }
    .encode_to_vec();
    let mut canned = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/proto\r\ncontent-length: {}\r\n\r\n",
        response.len()
    )
    .into_bytes();
    canned.extend_from_slice(&response);
    let mut canned = Some(canned);
    let stream = MemStream {
        input: Vec::new(),
        pos: 0,
        written: 0,
        on_write: Box::new(move |_, input| {
            if let Some(c) = canned.take() {
                input.extend_from_slice(&c);
            }
        }),
    };
    let api = Url::parse("https://api2.cursor.sh").unwrap();
    let cfg = TtsConfig::new(api, 24_000);
    let (mut rx, mut tx, mut spool, mut pcm) = (
        vec![0u8; 1024],
        vec![0u8; 2048],
        vec![0u8; 4096],
        vec![0i16; 1152],
    );
    let mut connector = OneShot(Some(stream));
    let mut sink = NullSink::default();
    start_counting();
    let started = std::time::Instant::now();
    let info = embassy_futures::block_on(async {
        let bufs = TtsBuffers {
            rx: &mut rx,
            tx: &mut tx,
            spool: &mut spool,
            pcm: &mut pcm,
        };
        tts::speak(
            &mut connector,
            &mut Headers,
            &cfg,
            &TtsRequest {
                text: "Read this aloud.",
                voice_id: None,
                language: None,
                speed: None,
            },
            &mut sink,
            bufs,
        )
        .await
        .expect("played")
    });
    let elapsed = started.elapsed();
    ON.set(false);
    let end = heap();
    let seconds = info.samples as f64 / 24_000.0;
    println!("tts/mp3: {:.1} s clip of {} B; heap peak {} B, {} allocations (largest {} B = the MP3 decoder state); caller buffers rx 1024, tx 2048, spool 4096, pcm 2304", seconds, clip.len(), end.peak, end.allocations, end.largest);
    println!(
        "tts/mp3: host CPU per second of audio (HTTP + protobuf walk + MP3 decode): {:.1} us",
        elapsed.as_secs_f64() * 1e6 / seconds
    );
    assert_eq!(end.current, 0, "everything is freed afterwards");
    assert!(
        end.peak <= 40 * 1024,
        "peak heap of MP3 playback: {} B",
        end.peak
    );
}

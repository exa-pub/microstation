//! The test rig: an in-process fakegrok on its own threads, tokio connectors for `grokclient`
//! and `grokvoice`, a simulated board (scripted microphone, recording speaker, lease rules),
//! an in-memory blob cache, and a mini station that feeds this crate's outputs into the real
//! `ui_touch_rect::Ui` and the UI's actions back.
#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::io::Read as _;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use convo::{
    AudioError, AudioIn, AudioOut, BlobCache, BoardCaps, Clock, Conversations, Duplex, Mem,
    MemPool, MemUse, MicStream, Outbox, Output, Parts, Platform, ServiceEvent, SpeakerStream,
};
use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{OriginDimensions, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::{Pixel, RawData};
use embedded_graphics_core::primitives::Rectangle;
use embedded_io_adapters::tokio_1::FromTokio;
use fakegrok::{Fake, Options};
use grokclient::http::{ConnRole, Connector, Endpoint};
use grokclient::session::{ClientConfig, Rng, Session, StoreError, StoredSession, TokenStore};
use ui_touch_rect::Ui;
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use uimodel::{Action, Event, Key, Model, Route, ScreenDesc, TouchPhase};

/// Generous timeout for things that should happen at once.
pub const T: Duration = Duration::from_secs(20);

// --- the emulator, on its own threads ------------------------------------------------------------

pub struct Server {
    pub rt: tokio::runtime::Runtime,
    pub fake: Fake,
}

impl Server {
    pub fn start(patch: Value) -> Server {
        init_log();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("emulator runtime");
        let fake = rt.block_on(async {
            let mut opts = Options::for_tests();
            let mut config = json!({"reply_delay_ms": 60, "reply_chunk_delay_ms": 25});
            for (k, v) in patch.as_object().cloned().unwrap_or_default() {
                config[k] = v;
            }
            opts.config = opts.config.patched(&config).expect("valid config patch");
            Fake::start(opts).await.expect("emulator starts")
        });
        Server { rt, fake }
    }

    /// Runs `f` in the emulator's runtime (for calls that spawn its tasks).
    pub fn on<R>(&self, f: impl FnOnce(&Fake) -> R) -> R {
        let _guard = self.rt.enter();
        f(&self.fake)
    }

    pub fn seed(&self, spec: Value) {
        self.fake
            .seed_chats(serde_json::from_value(spec).expect("seed spec"))
            .expect("seeded");
    }

    pub fn say(&self, agent_id: &str, text: &str) {
        self.on(|f| {
            f.say(
                agent_id,
                "",
                fakegrok::chats::ReplyScript {
                    text: Some(text.into()),
                    ..Default::default()
                },
            )
        })
        .expect("the bot exists");
    }

    pub fn assert_clean(&self) {
        let v = self.fake.violations();
        assert!(v.is_empty(), "unexpected protocol violations: {v:#?}");
    }

    /// Requests whose path contains `needle`.
    pub fn calls(&self, needle: &str) -> usize {
        self.fake.log_of(needle).len()
    }
}

/// Runs a single-threaded client: the test body.
pub fn run<F: std::future::Future>(body: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("client runtime")
        .block_on(body)
}

// --- grokclient's side: connector, clock, rng, token store ----------------------------------------

enum Wire {
    Plain(FromTokio<TcpStream>),
    Tls(Box<FromTokio<TlsStream<TcpStream>>>),
}

/// A connection that dies with the network: while `offline` is set, reads and writes fail.
pub struct Stream {
    wire: Wire,
    offline: Rc<Cell<bool>>,
}

impl embedded_io_async::ErrorType for Stream {
    type Error = std::io::Error;
}

impl embedded_io_async::Read for Stream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        loop {
            if self.offline.get() {
                return Err(std::io::Error::other("offline"));
            }
            // tokio's reads are cancel-safe: looking at the switch now and then loses nothing.
            let read = async {
                match &mut self.wire {
                    Wire::Plain(s) => s.read(buf).await,
                    Wire::Tls(s) => s.read(buf).await,
                }
            };
            if let Ok(done) = tokio::time::timeout(Duration::from_millis(40), read).await {
                return done;
            }
        }
    }
}

impl embedded_io_async::Write for Stream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        if self.offline.get() {
            return Err(std::io::Error::other("offline"));
        }
        match &mut self.wire {
            Wire::Plain(s) => s.write(buf).await,
            Wire::Tls(s) => s.write(buf).await,
        }
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        match &mut self.wire {
            Wire::Plain(s) => s.flush().await,
            Wire::Tls(s) => s.flush().await,
        }
    }
}

pub struct TokioConnector {
    tls: Option<tokio_rustls::TlsConnector>,
    pub roles: RefCell<Vec<ConnRole>>,
    /// While set, connecting fails and open connections break (the network is down).
    pub offline: Rc<Cell<bool>>,
}

impl TokioConnector {
    pub fn new(ca_der: &[u8]) -> Self {
        let tls = (!ca_der.is_empty()).then(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots
                .add(rustls::pki_types::CertificateDer::from(ca_der.to_vec()))
                .expect("CA");
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("versions")
                .with_root_certificates(roots)
                .with_no_client_auth();
            tokio_rustls::TlsConnector::from(Arc::new(config))
        });
        Self {
            tls,
            roles: RefCell::new(Vec::new()),
            offline: Rc::new(Cell::new(false)),
        }
    }

    pub fn count(&self, role: ConnRole) -> usize {
        self.roles.borrow().iter().filter(|r| **r == role).count()
    }
}

impl Connector for TokioConnector {
    type Conn = Stream;
    type Error = std::io::Error;

    async fn connect(&self, endpoint: &Endpoint<'_>) -> Result<Stream, std::io::Error> {
        if self.offline.get() {
            return Err(std::io::Error::other("offline"));
        }
        self.roles.borrow_mut().push(endpoint.role);
        let tcp = TcpStream::connect((endpoint.host, endpoint.port)).await?;
        tcp.set_nodelay(true)?;
        let offline = self.offline.clone();
        if !endpoint.tls {
            return Ok(Stream {
                wire: Wire::Plain(FromTokio::new(tcp)),
                offline,
            });
        }
        let connector = self
            .tls
            .as_ref()
            .ok_or_else(|| std::io::Error::other("no CA configured"))?;
        let name = rustls::pki_types::ServerName::try_from(endpoint.host.to_owned())
            .map_err(std::io::Error::other)?;
        let tls = connector.connect(name, tcp).await?;
        Ok(Stream {
            wire: Wire::Tls(Box::new(FromTokio::new(tls))),
            offline,
        })
    }
}

pub fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64
}

pub struct SysClock;

impl grokclient::time::Clock for SysClock {
    fn now_unix_ms(&self) -> Option<u64> {
        Some(unix_ms())
    }
}

pub struct OsRng;

impl Rng for OsRng {
    fn fill(&self, buf: &mut [u8]) {
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(buf))
            .expect("urandom");
    }
}

#[derive(Default)]
pub struct MemStore {
    pub record: RefCell<Option<StoredSession>>,
}

impl TokenStore for MemStore {
    async fn load(&self) -> Result<Option<StoredSession>, StoreError> {
        Ok(self.record.borrow().clone())
    }

    async fn save(&self, session: &StoredSession) -> Result<(), StoreError> {
        *self.record.borrow_mut() = Some(session.clone());
        Ok(())
    }

    async fn clear(&self) -> Result<(), StoreError> {
        *self.record.borrow_mut() = None;
        Ok(())
    }
}

// --- grokvoice's side: connector ------------------------------------------------------------------

pub trait Io: AsyncRead + AsyncWrite + Unpin {}
impl<T: AsyncRead + AsyncWrite + Unpin> Io for T {}

pub struct VoiceStream(Box<dyn Io>, Rc<Cell<bool>>);

#[derive(Debug)]
pub struct IoError(pub std::io::Error);

impl embedded_io_async::Error for IoError {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        embedded_io_async::ErrorKind::Other
    }
}

impl core::fmt::Display for IoError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for IoError {}

impl grokvoice::RxOffload for VoiceStream {}

impl embedded_io_async::ErrorType for VoiceStream {
    type Error = IoError;
}

impl embedded_io_async::Read for VoiceStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, IoError> {
        loop {
            if self.1.get() {
                return Err(IoError(std::io::Error::other("offline")));
            }
            if let Ok(done) =
                tokio::time::timeout(Duration::from_millis(40), self.0.read(buf)).await
            {
                return done.map_err(IoError);
            }
        }
    }
}

impl embedded_io_async::Write for VoiceStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, IoError> {
        if self.1.get() {
            return Err(IoError(std::io::Error::other("offline")));
        }
        self.0.write(buf).await.map_err(IoError)
    }

    async fn flush(&mut self) -> Result<(), IoError> {
        self.0.flush().await.map_err(IoError)
    }
}

/// Opens the connections of `grokvoice` (the realtime socket, the dictation stream).
pub struct VoiceConnector<'r> {
    pub ca_der: Vec<u8>,
    /// What was asked for: `host:port tls alpn`.
    pub log: &'r RefCell<Vec<String>>,
    pub offline: Rc<Cell<bool>>,
}

impl grokvoice::Connector for VoiceConnector<'_> {
    type Stream = VoiceStream;
    type Error = String;

    async fn connect(&mut self, target: &grokvoice::Target<'_>) -> Result<VoiceStream, String> {
        if self.offline.get() {
            return Err("offline".into());
        }
        self.log.borrow_mut().push(format!(
            "{}:{} tls={} alpn={:?}",
            target.host, target.port, target.tls, target.alpn
        ));
        let tcp = TcpStream::connect((target.host, target.port))
            .await
            .map_err(|e| format!("connect: {e}"))?;
        let _ = tcp.set_nodelay(true);
        if !target.tls {
            return Ok(VoiceStream(Box::new(tcp), self.offline.clone()));
        }
        let config = fakegrok::tls::client_config(&self.ca_der, target.alpn)?;
        let name = rustls::pki_types::ServerName::try_from(target.host.to_owned())
            .map_err(|e| e.to_string())?;
        let tls = tokio_rustls::TlsConnector::from(config)
            .connect(name, tcp)
            .await
            .map_err(|e| format!("TLS: {e}"))?;
        Ok(VoiceStream(Box::new(tls), self.offline.clone()))
    }
}

// --- the board: microphone, speaker, leases -------------------------------------------------------

/// A simulated audio board. The microphone plays scripted clips in real time, one per lease
/// (a clip may start with silence); the speaker records what it is given at playback pace. On
/// a half-duplex board a lease is refused while the other device is open, and every refusal
/// is counted: the code under test is supposed to never ask.
pub struct Board {
    pub half: bool,
    /// Time a lease takes (re-clocking the bus).
    pub switch: Duration,
    pub mic_rates: Vec<u32>,
    pub speaker_rates: Vec<u32>,
    mic_open: Cell<bool>,
    speaker_open: Cell<bool>,
    /// Refuse the next microphone leases (something else holds it).
    pub mic_busy: Cell<u32>,
    pub refusals: Cell<u32>,
    /// A clip, and how many of its first samples were "recorded before the lease".
    clips: RefCell<VecDeque<(Vec<i16>, usize)>>,
    pub mic_leases: Cell<u32>,
    pub speaker_leases: Cell<u32>,
    /// Everything the speaker was given, and how often it was flushed.
    pub played: RefCell<Vec<i16>>,
    pub flushes: Cell<u32>,
    /// When the last sample given to the speaker is heard (Unix time, ms).
    pub audible_end_ms: Cell<u64>,
    /// Everything the microphone handed out.
    pub heard: RefCell<Vec<i16>>,
    /// Keep `played` and `heard` (off for the memory test).
    pub record: Cell<bool>,
}

impl Board {
    pub fn new(caps: BoardCaps) -> Self {
        Self {
            half: caps.duplex == Duplex::Half,
            switch: Duration::from_millis(25),
            mic_rates: vec![16_000],
            speaker_rates: vec![24_000, 16_000],
            mic_open: Cell::new(false),
            speaker_open: Cell::new(false),
            mic_busy: Cell::new(0),
            refusals: Cell::new(0),
            clips: RefCell::new(VecDeque::new()),
            mic_leases: Cell::new(0),
            speaker_leases: Cell::new(0),
            played: RefCell::new(Vec::new()),
            flushes: Cell::new(0),
            audible_end_ms: Cell::new(0),
            heard: RefCell::new(Vec::new()),
            record: Cell::new(true),
        }
    }

    /// What the next microphone lease hears (at the first microphone rate); silence after it.
    pub fn say(&self, clip: Vec<i16>) {
        self.clips.borrow_mut().push_back((clip, 0));
    }

    /// As [`Board::say`], with a stream that reports `speech_pending()` until the first
    /// `pending` samples of the clip have been read.
    pub fn say_with_pending(&self, clip: Vec<i16>, pending: usize) {
        self.clips.borrow_mut().push_back((clip, pending));
    }

    pub fn mic(&self) -> TestMic<'_> {
        TestMic(self)
    }

    pub fn speaker(&self) -> TestSpeaker<'_> {
        TestSpeaker(self)
    }

    pub fn mic_is_open(&self) -> bool {
        self.mic_open.get()
    }

    pub fn speaker_is_open(&self) -> bool {
        self.speaker_open.get()
    }
}

pub struct TestMic<'b>(&'b Board);

pub struct MicLease<'b> {
    board: &'b Board,
    clip: Vec<i16>,
    /// `speech_pending()` until this many samples have been read.
    pending: usize,
    at: usize,
    rate: u32,
    start: tokio::time::Instant,
}

impl AudioIn for TestMic<'_> {
    type Stream<'m>
        = MicLease<'m>
    where
        Self: 'm;

    fn rates(&self) -> &[u32] {
        &self.0.mic_rates
    }

    async fn acquire(&self, rate: u32) -> Result<MicLease<'_>, AudioError> {
        let board = self.0;
        if !board.mic_rates.contains(&rate) {
            return Err(AudioError::Unsupported);
        }
        if board.mic_busy.get() > 0 {
            board.mic_busy.set(board.mic_busy.get() - 1);
            return Err(AudioError::Busy);
        }
        if board.mic_open.get() || (board.half && board.speaker_open.get()) {
            board.refusals.set(board.refusals.get() + 1);
            return Err(AudioError::Busy);
        }
        board.mic_open.set(true);
        let (clip, pending) = board.clips.borrow_mut().pop_front().unwrap_or_default();
        let lease = MicLease {
            board,
            clip,
            pending,
            at: 0,
            rate,
            start: tokio::time::Instant::now() + board.switch,
        };
        board.mic_leases.set(board.mic_leases.get() + 1);
        // Dropping the lease here (a cancelled acquire) releases the device again.
        tokio::time::sleep(board.switch).await;
        Ok(lease)
    }
}

impl MicStream for MicLease<'_> {
    async fn read(&mut self, buf: &mut [i16]) -> Result<usize, AudioError> {
        // 20 ms at a time, when the clock says they have been captured.
        let n = buf.len().min(self.rate as usize / 50);
        let due = self.start
            + Duration::from_micros((self.at + n) as u64 * 1_000_000 / u64::from(self.rate));
        tokio::time::sleep_until(due).await;
        for (i, sample) in buf[..n].iter_mut().enumerate() {
            *sample = self.clip.get(self.at + i).copied().unwrap_or(0);
        }
        self.at += n;
        if self.board.record.get() {
            self.board.heard.borrow_mut().extend_from_slice(&buf[..n]);
        }
        Ok(n)
    }

    fn speech_pending(&self) -> bool {
        self.at < self.pending
    }
}

impl Drop for MicLease<'_> {
    fn drop(&mut self) {
        self.board.mic_open.set(false);
    }
}

pub struct TestSpeaker<'b>(&'b Board);

pub struct SpeakerLease<'b> {
    board: &'b Board,
    rate: u32,
    /// When what is queued will have been played.
    until: tokio::time::Instant,
}

impl AudioOut for TestSpeaker<'_> {
    type Stream<'m>
        = SpeakerLease<'m>
    where
        Self: 'm;

    fn rates(&self) -> &[u32] {
        &self.0.speaker_rates
    }

    async fn acquire(&self, rate: u32) -> Result<SpeakerLease<'_>, AudioError> {
        let board = self.0;
        if !board.speaker_rates.contains(&rate) {
            return Err(AudioError::Unsupported);
        }
        if board.speaker_open.get() || (board.half && board.mic_open.get()) {
            board.refusals.set(board.refusals.get() + 1);
            return Err(AudioError::Busy);
        }
        board.speaker_open.set(true);
        let lease = SpeakerLease {
            board,
            rate,
            until: tokio::time::Instant::now(),
        };
        board.speaker_leases.set(board.speaker_leases.get() + 1);
        tokio::time::sleep(board.switch).await;
        Ok(lease)
    }
}

impl SpeakerStream for SpeakerLease<'_> {
    async fn write(&mut self, samples: &[i16]) -> Result<(), AudioError> {
        // A driver queue of 40 ms: writing waits while it is full.
        let now = tokio::time::Instant::now();
        let room_at = self
            .until
            .checked_sub(Duration::from_millis(40))
            .unwrap_or(now);
        if room_at > now {
            tokio::time::sleep_until(room_at).await;
        }
        let now = tokio::time::Instant::now();
        self.until = self.until.max(now)
            + Duration::from_micros(samples.len() as u64 * 1_000_000 / u64::from(self.rate));
        if self.board.record.get() {
            self.board.played.borrow_mut().extend_from_slice(samples);
        }
        let ahead = self
            .until
            .saturating_duration_since(tokio::time::Instant::now());
        let unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        self.board
            .audible_end_ms
            .set((unix + ahead).as_millis() as u64);
        Ok(())
    }

    fn flush(&mut self) {
        self.until = tokio::time::Instant::now();
        self.board.flushes.set(self.board.flushes.get() + 1);
    }

    async fn drain(&mut self) {
        tokio::time::sleep_until(self.until).await;
    }
}

impl Drop for SpeakerLease<'_> {
    fn drop(&mut self) {
        self.board.speaker_open.set(false);
    }
}

// --- blob cache, wall clock, outbox ----------------------------------------------------------------

#[derive(Default)]
pub struct MemBlobs {
    pub blobs: RefCell<HashMap<String, Vec<u8>>>,
    pub gets: Cell<u32>,
    pub hits: Cell<u32>,
    pub puts: Cell<u32>,
}

impl BlobCache for MemBlobs {
    async fn get(&self, key: &str, buf: &mut [u8]) -> Option<usize> {
        self.gets.set(self.gets.get() + 1);
        let blobs = self.blobs.borrow();
        let blob = blobs.get(key)?;
        let out = buf.get_mut(..blob.len())?;
        out.copy_from_slice(blob);
        self.hits.set(self.hits.get() + 1);
        Some(blob.len())
    }

    async fn put(&self, key: &str, data: &[u8]) -> bool {
        self.puts.set(self.puts.get() + 1);
        self.blobs
            .borrow_mut()
            .insert(key.to_owned(), data.to_vec());
        true
    }
}

/// The wall clock the conversations see: the host's, or a fixed moment (for pictures that
/// must not depend on the day they are taken).
pub struct Wall {
    pub fixed: Cell<Option<u64>>,
    pub offset_min: Cell<i32>,
}

impl Clock for Wall {
    fn unix_ms(&self) -> Option<u64> {
        Some(self.fixed.get().unwrap_or_else(unix_ms))
    }

    fn utc_offset_minutes(&self) -> i32 {
        self.offset_min.get()
    }
}

pub struct TestOut {
    pub queue: RefCell<VecDeque<Output>>,
    /// Outputs taken per `try_send` budget; `usize::MAX`: unbounded.
    pub room: Cell<usize>,
    pub level: Cell<Option<(u8, u8)>>,
    pub levels_seen: Cell<u32>,
    pub max_mic_level: Cell<u8>,
    pub max_speaker_level: Cell<u8>,
    notify: tokio::sync::Notify,
}

impl Default for TestOut {
    fn default() -> Self {
        Self {
            queue: RefCell::new(VecDeque::new()),
            room: Cell::new(usize::MAX),
            level: Cell::new(None),
            levels_seen: Cell::new(0),
            max_mic_level: Cell::new(0),
            max_speaker_level: Cell::new(0),
            notify: tokio::sync::Notify::new(),
        }
    }
}

impl Outbox for TestOut {
    fn try_send(&self, out: Output) -> Result<(), Output> {
        if self.queue.borrow().len() >= self.room.get() {
            return Err(out);
        }
        self.queue.borrow_mut().push_back(out);
        Ok(())
    }

    async fn ready(&self) {
        self.notify.notified().await
    }

    fn level(&self, mic: u8, speaker: u8) {
        self.level.set(Some((mic, speaker)));
        self.levels_seen.set(self.levels_seen.get() + 1);
        self.max_mic_level.set(self.max_mic_level.get().max(mic));
        self.max_speaker_level
            .set(self.max_speaker_level.get().max(speaker));
    }
}

// --- everything a test borrows ---------------------------------------------------------------------

pub struct Rig {
    pub connector: TokioConnector,
    pub clock: SysClock,
    pub rng: OsRng,
    pub store: MemStore,
    pub machine_id: String,
    pub board: Board,
    pub blobs: MemBlobs,
    pub wall: Wall,
    pub out: TestOut,
    pub caps: BoardCaps,
    pub ca_der: Vec<u8>,
    pub api: String,
    pub website: String,
    pub voice_log: RefCell<Vec<String>>,
    /// Size of `Mem::audio`, the dictation buffer (ten seconds unless a test changes it).
    pub audio_bytes: Cell<usize>,
}

pub type TestSession<'a> = Session<'a, TokioConnector, MemStore>;
pub type TestParts<'a> = Parts<'a, TestMic<'a>, TestSpeaker<'a>, MemBlobs, Wall, TestOut>;

impl Rig {
    /// Over TLS, as the firmware talks to the service.
    pub fn new(server: &Server, caps: BoardCaps) -> Rig {
        Self::with(server, caps, true)
    }

    /// Over plain TCP (the memory test: no TLS library in the picture).
    pub fn plain(server: &Server, caps: BoardCaps) -> Rig {
        Self::with(server, caps, false)
    }

    fn with(server: &Server, caps: BoardCaps, tls: bool) -> Rig {
        let urls = server.fake.urls();
        let ca_der = if tls {
            server.fake.ca_der().to_vec()
        } else {
            Vec::new()
        };
        Rig {
            connector: TokioConnector::new(&ca_der),
            clock: SysClock,
            rng: OsRng,
            store: MemStore::default(),
            machine_id: grokclient::session::uuid_v4(&OsRng),
            board: Board::new(caps),
            blobs: MemBlobs::default(),
            wall: Wall {
                fixed: Cell::new(None),
                offset_min: Cell::new(0),
            },
            out: TestOut::default(),
            caps,
            ca_der,
            api: if tls { urls.api } else { urls.api_plain },
            website: if tls {
                urls.website
            } else {
                urls.website_plain
            },
            voice_log: RefCell::new(Vec::new()),
            audio_bytes: Cell::new(10 * 32_000),
        }
    }

    pub fn session(&self) -> TestSession<'_> {
        let config = ClientConfig {
            api_base: self.api.clone(),
            website_base: self.website.clone(),
            ..ClientConfig::default()
        };
        Session::new(
            &self.connector,
            &self.clock,
            &self.rng,
            &self.store,
            &self.machine_id,
            config,
        )
        .expect("session")
    }

    pub async fn login(&self, server: &Server, session: &TestSession<'_>) {
        let mut login = session.begin_login().await.expect("login intent");
        let code = login.short_code.clone().expect("short code");
        assert!(server.fake.approve_code(&code), "the login is approved");
        session
            .wait_login(&mut login)
            .await
            .expect("login completes");
    }

    pub fn voice_net(&self) -> VoiceConnector<'_> {
        VoiceConnector {
            ca_der: self.ca_der.clone(),
            log: &self.voice_log,
            offline: self.connector.offline.clone(),
        }
    }

    /// The network goes away (or comes back): open connections break, new ones fail.
    pub fn set_offline(&self, offline: bool) {
        self.connector.offline.set(offline);
    }
}

/// The platform of a rig. (The devices borrow the board, so they live beside the `Parts`.)
pub struct Devices<'r> {
    pub mic: TestMic<'r>,
    pub speaker: TestSpeaker<'r>,
}

impl<'r> Devices<'r> {
    pub fn new(rig: &'r Rig) -> Self {
        Self {
            mic: rig.board.mic(),
            speaker: rig.board.speaker(),
        }
    }

    pub fn parts(&'r self, rig: &'r Rig) -> TestParts<'r> {
        Parts {
            mic: &self.mic,
            speaker: &self.speaker,
            blobs: &rig.blobs,
            clock: &rig.wall,
            out: &rig.out,
            caps: rig.caps,
        }
    }
}

/// The memory a station gives the voice features.
pub struct Buffers {
    pub rx: Vec<u8>,
    pub tx: Vec<u8>,
    pub hold: Vec<u8>,
    pub audio: Vec<u8>,
    pub playout: Vec<i16>,
}

impl Buffers {
    /// Ten seconds of dictation, ten seconds of jitter buffer.
    pub fn new() -> Self {
        Self {
            rx: vec![0; 2048],
            tx: vec![0; 16 * 1024],
            hold: vec![0; 1024],
            audio: vec![0; 10 * 32_000],
            playout: vec![0; 10 * 24_000],
        }
    }

    pub fn mem(&mut self) -> Mem<'_> {
        Mem {
            rx: &mut self.rx,
            tx: &mut self.tx,
            hold: &mut self.hold,
            audio: &mut self.audio,
            playout: &mut self.playout,
        }
    }
}

/// The voice memory handed out on demand: allocated when a dictation or a call starts, freed
/// when it has ended — and only the buffers that use reads: a call gets no dictation buffer,
/// a dictation neither a playout nor a hold buffer (empty slices). Counts what happens to it.
pub struct Pool {
    buffers: Option<Buffers>,
    /// Size of the dictation buffer handed out.
    audio_bytes: usize,
    pub stats: Rc<PoolStats>,
}

#[derive(Default)]
pub struct PoolStats {
    pub takes: Cell<u32>,
    pub gives: Cell<u32>,
    /// What it was taken for, in order.
    pub uses: RefCell<Vec<MemUse>>,
    /// The buffers exist right now.
    pub out: Cell<bool>,
}

impl MemPool for Pool {
    fn take(&mut self, what: MemUse) -> Mem<'_> {
        assert!(!self.stats.out.get(), "the memory was taken twice");
        self.stats.takes.set(self.stats.takes.get() + 1);
        self.stats.uses.borrow_mut().push(what);
        self.stats.out.set(true);
        let mut buffers = Buffers::new();
        match what {
            MemUse::Dictation => {
                buffers.audio = vec![0; self.audio_bytes];
                buffers.hold = Vec::new();
                buffers.playout = Vec::new();
            }
            MemUse::Call => buffers.audio = Vec::new(),
        }
        self.buffers.insert(buffers).mem()
    }

    fn give_back(&mut self) {
        assert!(
            self.stats.out.get(),
            "the memory was given back without being taken"
        );
        self.stats.gives.set(self.stats.gives.get() + 1);
        self.stats.out.set(false);
        self.buffers = None;
    }
}

/// Runs a future behind one waker of its own and counts how often it is polled.
///
/// The count is what shows a loop that wakes itself (a timer whose deadline lies in the past):
/// hundreds of thousands of polls per second. The waker is what makes the count mean
/// something on the host: embassy's wait queues wake the task they hold when a *different*
/// waker registers (`Waker::will_wake`), and the wakers tokio hands to a `block_on` future do
/// not reliably compare equal to their own clones — polled with those, every channel
/// `receive` wakes itself, which a device's executor never does.
pub struct Polled<'f, T> {
    inner: std::pin::Pin<Box<dyn std::future::Future<Output = T> + 'f>>,
    forward: Arc<Forward>,
    waker: std::task::Waker,
    pub polls: Rc<Cell<u64>>,
}

struct Forward(std::sync::Mutex<Option<std::task::Waker>>);

impl std::task::Wake for Forward {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref()
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let outer = self.0.lock().expect("waker").clone();
        if let Some(outer) = outer {
            outer.wake();
        }
    }
}

impl<'f, T> Polled<'f, T> {
    pub fn new(inner: impl std::future::Future<Output = T> + 'f) -> Self {
        let forward = Arc::new(Forward(std::sync::Mutex::new(None)));
        Self {
            inner: Box::pin(inner),
            waker: std::task::Waker::from(forward.clone()),
            forward,
            polls: Rc::default(),
        }
    }
}

impl<T> std::future::Future for Polled<'_, T> {
    type Output = T;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<T> {
        *self.forward.0.lock().expect("waker") = Some(cx.waker().clone());
        self.polls.set(self.polls.get() + 1);
        let this = &mut *self;
        let mut inner_cx = std::task::Context::from_waker(&this.waker);
        this.inner.as_mut().poll(&mut inner_cx)
    }
}

/// What the mini station needs of the conversations.
pub trait Act {
    fn act(&self, action: Action) -> Option<Action>;
    fn abort_call(&self);
    fn send_voice(&self, bot: u32, text: &str);
    fn end_spoken(&self);
    fn online(&self, online: bool);
    fn idle(&self, idle: bool);
    fn reset(&self);
    fn unread(&self) -> u16;
}

impl<C: Connector, T: TokenStore, P: Platform> Act for Conversations<'_, '_, C, T, P> {
    fn act(&self, action: Action) -> Option<Action> {
        self.action(action)
    }

    fn abort_call(&self) {
        Conversations::abort_call(self)
    }

    fn send_voice(&self, bot: u32, text: &str) {
        Conversations::send_voice(self, bot, text.into())
    }

    fn end_spoken(&self) {
        Conversations::end_spoken(self)
    }

    fn online(&self, online: bool) {
        self.set_online(online)
    }

    fn idle(&self, idle: bool) {
        self.set_idle(idle)
    }

    fn reset(&self) {
        Conversations::reset(self)
    }

    fn unread(&self) -> u16 {
        Conversations::unread(self)
    }
}

/// What a scenario script gets.
pub struct Ctx<'x> {
    pub server: &'x Server,
    pub rig: &'x Rig,
    pub session: &'x TestSession<'x>,
    pub convo: &'x dyn Act,
    pub st: &'x Station<'x>,
    /// The voice memory: every scenario hands it out on demand.
    pub pool: &'x PoolStats,
    /// How often `Conversations::run` has been polled.
    pub polls: &'x Cell<u64>,
}

impl Ctx<'_> {
    /// The network goes away for new and (as far as the client can tell) open connections.
    pub fn network(&self, up: bool) {
        self.rig.set_offline(!up);
        self.convo.online(up);
    }
}

pub const CORE2_V13: (&str, ScreenDesc) = ("core2", ScreenDesc::CORE2_V13);
/// The Core2's screen on a full-duplex board: the class of the e-paper board, whose screens
/// are the e-paper board's (the scenarios drive `ui_touch_rect::Ui`).
pub const DUPLEX: (&str, ScreenDesc) = (
    "duplex",
    ScreenDesc {
        full_duplex: true,
        ..ScreenDesc::CORE2_V13
    },
);

/// Runs a scenario: a signed-in session, the conversations, the board and the real UI, with
/// `script` driving them. The board class follows the screen (the Core2 is half-duplex,
/// [`DUPLEX`] full-duplex without echo cancellation, as the e-paper board).
pub fn scenario(
    server: &Server,
    board: (&'static str, ScreenDesc),
    config: convo::Config,
    script: impl AsyncFnOnce(&Ctx<'_>),
) {
    let caps = if board.1.full_duplex {
        // A calibrated board: the microphone hears the speaker 26 dB down.
        BoardCaps {
            coupling_db: Some(-26),
            ..BoardCaps::FULL_DUPLEX_NO_AEC
        }
    } else {
        BoardCaps::HALF_DUPLEX
    };
    scenario_on(server, Rig::new(server, caps), board, config, script)
}

/// As [`scenario`], on a rig prepared by the test.
pub fn scenario_on(
    server: &Server,
    rig: Rig,
    board: (&'static str, ScreenDesc),
    config: convo::Config,
    script: impl AsyncFnOnce(&Ctx<'_>),
) {
    run(async {
        let session = rig.session();
        rig.login(server, &session).await;
        let devices = Devices::new(&rig);
        let parts = devices.parts(&rig);
        let convo = Conversations::new(&session, &parts, config);
        let pool = Pool {
            buffers: None,
            audio_bytes: rig.audio_bytes.get(),
            stats: Rc::default(),
        };
        let stats = pool.stats.clone();
        let polls = Rc::new(Cell::new(0));
        let station = Station::new(board.0, board.1, &rig.out, &convo);
        let ctx = Ctx {
            server,
            rig: &rig,
            session: &session,
            convo: &convo,
            st: &station,
            pool: &stats,
            polls: &polls,
        };
        // The conversations and the session's maintainer as one task, as on the device.
        let mut running = Polled::new(async {
            tokio::select! {
                _ = convo.run(rig.voice_net(), pool) => panic!("the conversations ended before the test script"),
                _ = session.maintain() => panic!("the session maintainer ended before the test script"),
            }
        });
        running.polls = polls.clone();
        with_background(running, std::future::pending::<()>(), script(&ctx)).await;
    })
}

/// Runs `script` while the background futures are being polled.
pub async fn with_background<A, B, S>(a: A, b: B, script: S) -> S::Output
where
    A: std::future::Future,
    B: std::future::Future,
    S: std::future::Future,
{
    tokio::pin!(a);
    tokio::pin!(b);
    tokio::pin!(script);
    tokio::select! {
        _ = &mut a => panic!("the conversations ended before the test script"),
        _ = &mut b => panic!("the session maintainer ended before the test script"),
        out = &mut script => out,
    }
}

// --- the screen ------------------------------------------------------------------------------------

/// An RGB565 framebuffer.
pub struct Fb {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u16>,
}

impl Fb {
    pub fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            px: vec![0xF81F; w * h],
        }
    }

    pub fn rgb(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.w * self.h * 3);
        for &p in &self.px {
            let (r, g, b) = uikit::Color(p).to_rgb888();
            out.extend_from_slice(&[r, g, b]);
        }
        out
    }
}

impl OriginDimensions for Fb {
    fn size(&self) -> Size {
        Size::new(self.w as u32, self.h as u32)
    }
}

impl DrawTarget for Fb {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I: IntoIterator<Item = Pixel<Rgb565>>>(
        &mut self,
        pixels: I,
    ) -> Result<(), Self::Error> {
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && (p.x as usize) < self.w && (p.y as usize) < self.h {
                self.px[p.y as usize * self.w + p.x as usize] = RawU16::from(c).into_inner();
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Rgb565) -> Result<(), Self::Error> {
        let c = RawU16::from(color).into_inner();
        let x0 = area.top_left.x.max(0) as usize;
        let y0 = area.top_left.y.max(0) as usize;
        let x1 = ((area.top_left.x + area.size.width as i32).max(0) as usize).min(self.w);
        let y1 = ((area.top_left.y + area.size.height as i32).max(0) as usize).min(self.h);
        for y in y0..y1 {
            if x1 > x0 {
                self.px[y * self.w + x0..y * self.w + x1].fill(c);
            }
        }
        Ok(())
    }
}

pub fn snapshot_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("snapshots")
}

fn write_png(path: &std::path::Path, w: usize, h: usize, rgb: &[u8]) {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).expect("snapshot directory");
    }
    let file = std::io::BufWriter::new(std::fs::File::create(path).expect("snapshot file"));
    let mut enc = png::Encoder::new(file, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(png::Compression::Best);
    let mut writer = enc.write_header().expect("png header");
    writer.write_image_data(rgb).expect("png data");
}

fn read_png(path: &std::path::Path) -> Option<(usize, usize, Vec<u8>)> {
    let decoder = png::Decoder::new(std::fs::File::open(path).ok()?);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    Some((info.width as usize, info.height as usize, buf))
}

/// Zone ids of the UI's screens (`ui_touch_rect::Ui::targets`).
pub mod zone {
    pub const BACK: u16 = ui_touch_rect::Ui::TARGET_BACK;
    /// Row `i` of a list.
    pub const fn row(i: u16) -> u16 {
        0x100 + i
    }
    pub const LIST_RELOAD: u16 = 1;
    pub const CHAT_DICTATE: u16 = 1;
    pub const CHAT_CALL: u16 = 2;
    pub const SHEET_CANCEL: u16 = 5;
    pub const SHEET_REDO: u16 = 6;
    pub const SHEET_SEND: u16 = 7;
    pub const SHEET_STOP: u16 = 8;
    pub const CHAT_THREADS: u16 = 9;
    pub const CALL_MUTE: u16 = 1;
    pub const CALL_HANGUP: u16 = 2;
    pub const CALL_INTERRUPT: u16 = 3;
}

/// The mini station: the real UI, fed with this crate's outputs; its actions go back.
pub struct Station<'r> {
    pub name: &'static str,
    pub desc: ScreenDesc,
    pub ui: RefCell<Ui>,
    fb: RefCell<Fb>,
    out: &'r TestOut,
    act: &'r dyn Act,
    /// UI time in milliseconds: advances only when the script says so.
    now: Cell<u32>,
    /// Every output seen, in order.
    pub seen: RefCell<Vec<Output>>,
    /// Actions the UI produced, and those nobody took.
    pub actions: RefCell<Vec<Action>>,
    pub unhandled: RefCell<Vec<Action>>,
    pub unread: Cell<u16>,
    status: Cell<uimodel::Status>,
    /// Feed audio levels into the UI as they come (off while a picture is being taken).
    pub live_levels: Cell<bool>,
    /// Model of the UI's chat window: rows, and whether newer rows dropped out of it.
    window: RefCell<(Vec<uimodel::ChatRow>, bool)>,
}

impl<'r> Station<'r> {
    /// `name`: the board's snapshot directory (`core2`).
    pub fn new(name: &'static str, desc: ScreenDesc, out: &'r TestOut, act: &'r dyn Act) -> Self {
        let station = Self {
            name,
            desc,
            ui: RefCell::new(Ui::new(desc, uimodel::Lang::En)),
            fb: RefCell::new(Fb::new(desc.width as usize, desc.height as usize)),
            out,
            act,
            now: Cell::new(1000),
            seen: RefCell::new(Vec::new()),
            actions: RefCell::new(Vec::new()),
            unhandled: RefCell::new(Vec::new()),
            unread: Cell::new(0),
            status: Cell::new(uimodel::Status::default()),
            live_levels: Cell::new(true),
            window: RefCell::new((Vec::new(), false)),
        };
        station.event(Event::Tick(1000));
        station
    }

    /// Feeds one event into the UI; what it wants done goes to the conversations.
    pub fn event(&self, event: Event) {
        let action = self.ui.borrow_mut().handle(event);
        if let Some(action) = action {
            self.actions.borrow_mut().push(action.clone());
            if let Some(left) = self.act.act(action) {
                self.unhandled.borrow_mut().push(left);
            }
        }
    }

    pub fn go(&self, route: Route) {
        self.event(Event::Go(route));
    }

    pub fn route(&self) -> Route {
        self.ui.borrow().route()
    }

    /// Takes what the conversations have produced so far.
    pub fn pump(&self) {
        loop {
            let next = self.out.queue.borrow_mut().pop_front();
            let Some(out) = next else { break };
            self.out.notify.notify_waiters();
            self.seen.borrow_mut().push(out.clone());
            match out {
                Output::Ui(model) => {
                    if let Model::Chat(update) = &model {
                        self.track(update);
                    }
                    self.event(Event::Model(model))
                }
                Output::Service(ServiceEvent::Unread(n)) => {
                    self.unread.set(n);
                    self.event(Event::Model(Model::Home(uimodel::HomeModel {
                        app: None,
                        unread: n,
                    })));
                }
                Output::Service(ServiceEvent::Audio(audio)) => {
                    let mut status = self.status.get();
                    status.audio = audio;
                    self.status.set(status);
                    self.event(Event::Model(Model::Status(status)));
                }
                Output::Service(_) => {}
            }
        }
        if let Some((mic, speaker)) = self.out.level.take() {
            if self.live_levels.get() {
                self.event(Event::Model(Model::AudioLevel { mic, speaker }));
            }
        }
    }

    /// Lets everything run for a while.
    pub async fn settle(&self, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            self.pump();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        self.pump();
    }

    /// Waits until `check` holds (it sees the station after every pump).
    pub async fn wait(&self, what: &str, mut check: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + T;
        loop {
            self.pump();
            if check(self) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; route {:?}; last outputs: {:#?}",
                self.route(),
                self.seen.borrow().iter().rev().take(8).collect::<Vec<_>>()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Waits for an output that `check` accepts.
    pub async fn wait_for(&self, what: &str, check: impl Fn(&Output) -> bool) {
        self.wait(what, |s| s.seen.borrow().iter().any(&check))
            .await
    }

    pub fn saw(&self, check: impl Fn(&Output) -> bool) -> bool {
        self.seen.borrow().iter().any(check)
    }

    pub fn count(&self, check: impl Fn(&Output) -> bool) -> usize {
        self.seen.borrow().iter().filter(|o| check(o)).count()
    }

    /// Forgets the outputs seen so far (the next `wait_for` looks at new ones only).
    pub fn forget(&self) {
        self.seen.borrow_mut().clear();
    }

    /// UI time passes.
    pub fn advance(&self, ms: u32) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(50);
            left -= step;
            self.now.set(self.now.get() + step);
            self.event(Event::Tick(self.now.get()));
        }
    }

    pub fn touch(&self, phase: TouchPhase, x: i16, y: i16) {
        self.event(Event::Touch { phase, x, y });
    }

    pub fn tap(&self, x: i16, y: i16) {
        self.touch(TouchPhase::Down, x, y);
        self.advance(50);
        self.touch(TouchPhase::Up, x, y);
    }

    fn zone_rect(&self, id: u16) -> uimodel::Rect {
        let targets = self.ui.borrow_mut().targets();
        targets
            .iter()
            .find(|(zone, _)| *zone == id)
            .map(|(_, r)| *r)
            .unwrap_or_else(|| panic!("no target {id:#x} on {:?}: {targets:?}", self.route()))
    }

    pub fn has_zone(&self, id: u16) -> bool {
        self.ui.borrow_mut().targets().iter().any(|(z, _)| *z == id)
    }

    /// Activates a target: a tap on its centre.
    pub fn press(&self, id: u16) {
        let r = self.zone_rect(id);
        self.tap((r.x + r.w / 2) as i16, (r.y + r.h / 2) as i16);
    }

    pub fn key(&self, key: Key) {
        self.event(Event::Key { key, down: true });
        self.advance(50);
        self.event(Event::Key { key, down: false });
    }

    /// A drag from one point to another, slow enough not to fling.
    pub fn drag(&self, from: (i16, i16), to: (i16, i16)) {
        self.touch(TouchPhase::Down, from.0, from.1);
        for step in 1..=8 {
            self.advance(30);
            let x = from.0 + (to.0 - from.0) * step / 8;
            let y = from.1 + (to.1 - from.1) * step / 8;
            self.touch(TouchPhase::Move, x, y);
        }
        self.advance(200);
        self.touch(TouchPhase::Up, to.0, to.1);
        self.advance(100);
    }

    /// Fixes the level meters at given values (they keep a history of the last levels).
    pub fn calm(&self, mic: u8, speaker: u8) {
        self.live_levels.set(false);
        for _ in 0..40 {
            self.event(Event::Model(Model::AudioLevel { mic, speaker }));
        }
        self.advance(800);
        self.event(Event::Model(Model::AudioLevel { mic, speaker }));
    }

    /// Renders the screen and compares it with `snapshots/<board>/<name>.png`. A missing
    /// picture is written; `CONVO_SNAPSHOTS=update` rewrites all of them.
    pub fn snapshot(&self, name: &str) {
        let (w, h, rgb) = {
            let mut ui = self.ui.borrow_mut();
            let mut fb = self.fb.borrow_mut();
            ui.invalidate_all();
            ui.render(&mut *fb).expect("render");
            (fb.w, fb.h, fb.rgb())
        };
        let path = snapshot_dir().join(self.name).join(format!("{name}.png"));
        let update = std::env::var_os("CONVO_SNAPSHOTS").is_some_and(|v| v == "update");
        match read_png(&path) {
            Some(stored) if !update => {
                if stored != (w, h, rgb.clone()) {
                    let actual = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("target/snapshot-diff")
                        .join(format!("{}-{name}.png", self.name));
                    write_png(&actual, w, h, &rgb);
                    panic!(
                        "the screen differs from {}; what was drawn is in {}",
                        path.display(),
                        actual.display()
                    );
                }
            }
            _ => write_png(&path, w, h, &rgb),
        }
    }
}

impl Station<'_> {
    /// Applies a chat update to the model of the UI's window: the rules of the UI's chat
    /// screen (replace a known id, append an unknown one at the live end, at most
    /// `uimodel::MAX_CHAT_ROWS` rows).
    fn track(&self, update: &uimodel::ChatUpdate) {
        use uimodel::ChatUpdate as U;
        let max = uimodel::MAX_CHAT_ROWS;
        let mut window = self.window.borrow_mut();
        let (rows, more_newer) = &mut *window;
        match update {
            U::Open { rows: new, .. } => {
                *rows = new.clone();
                let extra = rows.len().saturating_sub(max);
                rows.drain(..extra);
                *more_newer = false;
            }
            U::Older { rows: new, .. } => {
                let mut all = new.clone();
                all.append(rows);
                if all.len() > max {
                    all.truncate(max);
                    *more_newer = true;
                }
                *rows = all;
            }
            U::Newer {
                rows: new,
                more_newer: more,
            } => {
                rows.extend(new.iter().cloned());
                let extra = rows.len().saturating_sub(max);
                rows.drain(..extra);
                *more_newer = *more;
            }
            U::Upsert(row) => match rows.iter_mut().find(|r| r.id == row.id) {
                Some(known) => *known = row.clone(),
                None if !*more_newer => {
                    rows.push(row.clone());
                    if rows.len() > max {
                        rows.remove(0);
                    }
                }
                None => {}
            },
            U::Remove(id) => rows.retain(|r| r.id != *id),
            _ => {}
        }
    }

    /// The transcript as the UI holds it. Panics if it is out of order or has a row twice.
    pub fn transcript(&self) -> Vec<uimodel::ChatRow> {
        let rows = self.window.borrow().0.clone();
        for pair in rows.windows(2) {
            assert!(
                pair[0].id < pair[1].id,
                "the transcript is out of order or has a row twice: {rows:#?}"
            );
        }
        rows
    }

    /// The texts of the transcript rows of the given kinds.
    pub fn texts(&self, kinds: &[uimodel::RowKind]) -> Vec<String> {
        self.transcript()
            .into_iter()
            .filter(|r| kinds.contains(&r.kind))
            .map(|r| r.text)
            .collect()
    }

    /// The bots list as last sent.
    pub fn bots(&self) -> Vec<uimodel::BotItem> {
        self.seen
            .borrow()
            .iter()
            .rev()
            .find_map(|out| match out {
                Output::Ui(Model::Bots(uimodel::Listing::Items(items))) => Some(items.clone()),
                _ => None,
            })
            .unwrap_or_default()
    }
}

// --- signals ---------------------------------------------------------------------------------------

/// Speech-like test signal: a pulse train through three formant resonators with a syllable
/// envelope. Deterministic.
pub fn speech_like(rate: u32, ms: u32, seed: u64) -> Vec<i16> {
    let n = (rate as u64 * ms as u64 / 1000) as usize;
    let mut rng = seed | 1;
    let mut next = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut out = Vec::with_capacity(n);
    let formants = [(700.0f64, 80.0f64), (1220.0, 90.0), (2600.0, 120.0)];
    let mut state = [[0.0f64; 2]; 3];
    let mut phase = 0.0f64;
    let dt = 1.0 / rate as f64;
    for i in 0..n {
        let t = i as f64 * dt;
        let pitch = 120.0 + 25.0 * (t * 2.1).sin() + 10.0 * (t * 5.3).sin();
        phase += pitch * dt;
        let mut excitation = 0.0;
        if phase >= 1.0 {
            phase -= 1.0;
            excitation = 1.0;
        }
        excitation += ((next() >> 40) as f64 / (1u64 << 24) as f64 - 0.5) * 0.02;
        let envelope = (0.55 + 0.45 * (t * 4.0 * std::f64::consts::TAU).sin()).max(0.0);
        let mut sample = 0.0;
        for (k, (freq, bw)) in formants.iter().enumerate() {
            let r = (-std::f64::consts::PI * bw * dt).exp();
            let c = 2.0 * r * (std::f64::consts::TAU * freq * dt).cos();
            let y = excitation + c * state[k][0] - r * r * state[k][1];
            state[k][1] = state[k][0];
            state[k][0] = y;
            sample += y / (k + 1) as f64;
        }
        out.push((sample * envelope * 5000.0).clamp(-30000.0, 30000.0) as i16);
    }
    let fade = (rate / 100) as usize;
    for i in 0..fade.min(n / 2) {
        let g = i as f64 / fade as f64;
        out[i] = (out[i] as f64 * g) as i16;
        out[n - 1 - i] = (out[n - 1 - i] as f64 * g) as i16;
    }
    out
}

/// A clip for the microphone: silence, speech, silence.
pub fn utterance(rate: u32, lead_ms: u32, speech_ms: u32, tail_ms: u32, seed: u64) -> Vec<i16> {
    let mut clip = vec![0i16; (rate * lead_ms / 1000) as usize];
    clip.extend(speech_like(rate, speech_ms, seed));
    clip.extend(std::iter::repeat_n(0, (rate * tail_ms / 1000) as usize));
    clip
}

pub fn rms(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    (samples
        .iter()
        .map(|&s| (s as f64) * (s as f64))
        .sum::<f64>()
        / samples.len() as f64)
        .sqrt()
}

pub fn bytes_to_samples(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect()
}

/// Normalised cross-correlation of two signals at the best lag within `max_lag` samples.
pub fn correlation(a: &[i16], b: &[i16], max_lag: usize) -> (f64, isize) {
    let mut best = (f64::MIN, 0isize);
    for lag in -(max_lag as isize)..=(max_lag as isize) {
        let (mut ab, mut aa, mut bb) = (0.0f64, 0.0f64, 0.0f64);
        for (i, &x) in a.iter().enumerate() {
            let j = i as isize + lag;
            if j < 0 || j as usize >= b.len() {
                continue;
            }
            let (x, y) = (x as f64, b[j as usize] as f64);
            ab += x * y;
            aa += x * x;
            bb += y * y;
        }
        let c = if aa > 0.0 && bb > 0.0 {
            ab / (aa.sqrt() * bb.sqrt())
        } else {
            0.0
        };
        if c > best.0 {
            best = (c, lag);
        }
    }
    best
}

struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        eprintln!("[{}] {}", record.level(), record.args());
    }
    fn flush(&self) {}
}

/// Prints the client's log to stderr when `CONVO_TEST_LOG` is set.
pub fn init_log() {
    if std::env::var_os("CONVO_TEST_LOG").is_some() {
        let _ = log::set_logger(&StderrLog);
        log::set_max_level(log::LevelFilter::Debug);
    }
}

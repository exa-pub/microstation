//! Dictation: speech to text, to be sent as a chat message (protocol spec §4.6).
//!
//! `AiService/TranscribeAudio` over HTTP/1.1 with a WAV body: the utterance is recorded into a
//! caller-supplied buffer (PSRAM) and uploaded when the user is done; there are no interim
//! texts. A local VAD can report the end of the utterance.
//!
//! ```text
//! let mut d = Dictation::start(connector, auth, &cfg, bufs).await?;
//! loop {
//!     match select(d.next_event(), mic.receive()).await {
//!         First(DictationEvent::EndOfSpeech) => break,          // or the user taps "done"
//!         Second(frame) => d.push_audio(&frame).await?,
//!         ...
//!     }
//! }
//! let text = d.finish().await?;
//! ```

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;
use core::future::Future;
use core::pin::Pin;

use audiokit::pcm::samples_to_le;
use audiokit::vad::{Vad, VadConfig, VadEvent};
use embassy_time::{with_timeout, Duration, Instant};
use embedded_io_async::Write;
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::ai_service;
use grokpb::Message;

use crate::connect::{self, RpcError};
use crate::net::{AuthProvider, Connector, RxBuf, Url};
use crate::pbstream::{len_field_size, put_varint};

/// The transport of a dictation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictationPath {
    /// `TranscribeAudio`: one HTTP/1.1 request with a WAV body, the only transport. What
    /// production was verified with word for word (live, 2026-12).
    Unary,
}

#[derive(Debug, Clone)]
pub struct DictationConfig<'a> {
    /// Base URL of the backend (`https://api2.cursor.sh`).
    pub api: Url<'a>,
    pub path: DictationPath,
    /// Two-letter language code; `None`: let the server detect it.
    pub language: Option<&'a str>,
    /// Sample rate of the audio given to `push_audio`.
    pub sample_rate: u32,
    /// End-of-utterance detection; `None`: off (the user ends the dictation).
    pub vad: Option<VadConfig>,
    pub connect_timeout: Duration,
    /// How long `finish` waits for the result (the desktop waits 60 s for the unary call).
    pub result_timeout: Duration,
}

impl<'a> DictationConfig<'a> {
    pub fn new(api: Url<'a>, path: DictationPath) -> Self {
        Self {
            api,
            path,
            language: None,
            sample_rate: 16_000,
            vad: Some(VadConfig::dictation()),
            connect_timeout: Duration::from_secs(15),
            result_timeout: Duration::from_secs(60),
        }
    }
}

/// Caller-supplied memory.
///
/// * `rx` ≥ 1024: socket reads and the response head.
/// * `tx` ≥ 2048: the request head (with the bearer token).
/// * `audio` ([`Recording`]: a slice, or [`Grow`]): the recording itself, PCM16 as bytes — its
///   size is the longest dictation (32 kB per second at 16 kHz), so it belongs in PSRAM.
pub struct DictationBuffers<'b, S = &'b mut [u8]> {
    pub rx: &'b mut [u8],
    pub tx: &'b mut [u8],
    pub audio: S,
}

/// The storage of a dictation's audio: a slice that is all there from the start (`&mut [u8]`,
/// `Vec<u8>`, … — every `AsRef<[u8]> + AsMut<[u8]>`), or [`Grow`], memory that is written for
/// the first time as the recording arrives (a 20 s recording buffer, 640 kB of PSRAM, need
/// not be zeroed before a dictation). The dictation writes it in order from the start, so
/// what it has written is always the beginning of the storage, and it reads only that.
pub trait Recording {
    /// Bytes it can hold.
    fn capacity(&self) -> usize;
    /// The bytes written so far: the first `written().len()` of `capacity()`.
    fn written(&self) -> &[u8];
    fn written_mut(&mut self) -> &mut [u8];
    /// Appends after [`Recording::written`] (no more than `capacity()` in all).
    fn append(&mut self, bytes: &[u8]);
}

impl<S: AsRef<[u8]> + AsMut<[u8]>> Recording for S {
    fn capacity(&self) -> usize {
        self.as_ref().len()
    }

    fn written(&self) -> &[u8] {
        self.as_ref()
    }

    fn written_mut(&mut self) -> &mut [u8] {
        self.as_mut()
    }

    fn append(&mut self, _: &[u8]) {
        // (written from the start: nothing is ever appended to it)
    }
}

/// A `Vec`'s spare capacity (allocated, not initialised) as a [`Recording`]: it becomes the
/// recording where the dictation first writes. What the vector already holds is the start of
/// the storage.
pub struct Grow<'a> {
    v: &'a mut Vec<u8>,
    cap: usize,
}

impl<'a> Grow<'a> {
    pub fn new(v: &'a mut Vec<u8>) -> Self {
        // (`Vec`'s: a `&mut Vec<u8>` is itself a `Recording`, whose capacity is its length)
        let cap = Vec::capacity(v);
        Self { v, cap }
    }
}

impl Recording for Grow<'_> {
    fn capacity(&self) -> usize {
        self.cap
    }

    fn written(&self) -> &[u8] {
        self.v
    }

    fn written_mut(&mut self) -> &mut [u8] {
        self.v
    }

    fn append(&mut self, bytes: &[u8]) {
        // (within the capacity: no reallocation)
        let n = bytes.len().min(self.cap - self.v.len());
        self.v.extend_from_slice(&bytes[..n]);
    }
}

/// Writes `bytes` at `at` of `rec`, which has been written up to at least `at`.
fn put<S: Recording>(rec: &mut S, at: usize, bytes: &[u8]) {
    let written = rec.written().len();
    debug_assert!(at <= written);
    let over = bytes.len().min(written.saturating_sub(at));
    rec.written_mut()[at..at + over].copy_from_slice(&bytes[..over]);
    rec.append(&bytes[over..]);
}

/// Writes `pcm` as s16le at `at` of `rec` (see [`put`]).
fn put_samples<S: Recording>(rec: &mut S, mut at: usize, pcm: &[i16]) {
    let mut bytes = [0u8; 512];
    for block in pcm.chunks(bytes.len() / 2) {
        let n = samples_to_le(block, &mut bytes);
        put(rec, at, &bytes[..n]);
        at += n;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationError {
    Rpc(RpcError),
    BufferTooSmall,
    /// Nothing was recorded.
    NoAudio,
    /// The dictation is over (finished, cancelled or failed).
    Closed,
}

impl fmt::Display for DictationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DictationError::Rpc(e) => e.fmt(f),
            DictationError::BufferTooSmall => f.write_str("dictation: buffer too small"),
            DictationError::NoAudio => f.write_str("dictation: no audio"),
            DictationError::Closed => f.write_str("dictation: closed"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for DictationError {}

impl From<RpcError> for DictationError {
    fn from(e: RpcError) -> Self {
        DictationError::Rpc(e)
    }
}

/// What happens during a dictation (the local VAD's view of the recording).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictationEvent {
    /// The local VAD heard the user start to speak.
    SpeechStarted,
    /// The local VAD heard the end of the utterance (or the recording buffer is full): time to
    /// call [`Dictation::finish`].
    EndOfSpeech,
}

/// The connector, and the connection of the upload: it is opened while the user still speaks
/// (a TLS handshake takes 0.7 to 0.9 s on the device, and nothing else can be done ahead: the
/// request's length is only known when the recording is complete).
enum Link<'b, C: Connector> {
    Idle(C, Option<C::Stream>),
    /// Connecting; the connector comes back with the outcome.
    Opening(Opening<'b, C>),
}

/// A connection being opened: the connector and, if it worked, the stream.
type Opening<'b, C> = Pin<Box<dyn Future<Output = (C, Option<<C as Connector>::Stream>)> + 'b>>;

impl<C: Connector> Link<'_, C> {
    /// Waits for the connection attempt to end, if one runs. Cancel-safe.
    async fn settle(&mut self) {
        if let Link::Opening(opening) = self {
            let (connector, stream) = opening.as_mut().await;
            *self = Link::Idle(connector, stream);
        }
    }
}

/// One dictation.
pub struct Dictation<'b, C: Connector + 'b, A, S = &'b mut [u8]> {
    link: Link<'b, C>,
    auth: A,
    rx: &'b mut [u8],
    tx: &'b mut [u8],
    audio: S,
    /// Bytes of audio in `audio`.
    audio_len: usize,
    vad: Option<Vad>,
    sample_rate: u32,
    result_timeout: Duration,
    connect_timeout: Duration,
    authority_tls: bool,
    api_host: String,
    api_authority: String,
    api_port: u16,
    language: Option<String>,
    text: String,
    samples: u64,
    speech_started_pending: bool,
    eos_pending: bool,
    closed: bool,
    full: bool,
}

impl<'b, C: Connector + 'b, A: AuthProvider, S: Recording> Dictation<'b, C, A, S> {
    /// Starts a dictation. Nothing is sent until `finish`; the connection for it is opened
    /// meanwhile, by [`Dictation::next_event`].
    ///
    /// `connector` and `auth` may be `&mut` references.
    pub async fn start(
        mut connector: C,
        auth: A,
        cfg: &DictationConfig<'_>,
        bufs: DictationBuffers<'b, S>,
    ) -> Result<Self, DictationError> {
        let DictationBuffers { rx, tx, audio } = bufs;
        if rx.len() < 512 || tx.len() < 1024 {
            return Err(DictationError::BufferTooSmall);
        }
        if audio.capacity() < 2 * cfg.sample_rate as usize / 4 {
            return Err(DictationError::BufferTooSmall);
        }
        let (host, tls, port) = (String::from(cfg.api.host), cfg.api.tls, cfg.api.port);
        let timeout = cfg.connect_timeout;
        let link = Link::Opening(Box::pin(async move {
            let began = Instant::now();
            let target = crate::net::Target {
                host: &host,
                port,
                tls,
                alpn: &[],
            };
            let stream = match with_timeout(timeout, connector.connect(&target)).await {
                Ok(Ok(stream)) => {
                    log::info!(
                        "dictation: connected ahead in {} ms",
                        began.elapsed().as_millis()
                    );
                    Some(stream)
                }
                // (the upload tries again when the recording is complete)
                _ => None,
            };
            (connector, stream)
        }));
        Ok(Self {
            link,
            auth,
            rx,
            tx,
            audio,
            audio_len: 0,
            vad: cfg.vad.map(|v| Vad::new(cfg.sample_rate, v)),
            sample_rate: cfg.sample_rate,
            result_timeout: cfg.result_timeout,
            connect_timeout: cfg.connect_timeout,
            authority_tls: cfg.api.tls,
            api_host: String::from(cfg.api.host),
            api_authority: String::from(cfg.api.authority),
            api_port: cfg.api.port,
            language: cfg.language.map(String::from),
            text: String::new(),
            samples: 0,
            speech_started_pending: false,
            eos_pending: false,
            closed: false,
            full: false,
        })
    }

    /// Milliseconds of audio pushed so far.
    pub fn duration_ms(&self) -> u32 {
        (self.samples * 1000 / u64::from(self.sample_rate.max(1))) as u32
    }

    /// The transcript (empty until `finish` has returned it).
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The recording buffer is full; further audio is ignored.
    pub fn is_full(&self) -> bool {
        self.full
    }

    /// The next event. Cancel-safe. Only the local VAD produces events, so this waits until
    /// `push_audio` has caused one; meanwhile it opens the upload's connection.
    pub async fn next_event(&mut self) -> DictationEvent {
        if core::mem::take(&mut self.speech_started_pending) {
            return DictationEvent::SpeechStarted;
        }
        if core::mem::take(&mut self.eos_pending) {
            return DictationEvent::EndOfSpeech;
        }
        self.link.settle().await;
        core::future::pending().await
    }

    /// Feeds microphone audio (mono PCM16 at `sample_rate`), any amount at a time.
    pub async fn push_audio(&mut self, pcm: &[i16]) -> Result<(), DictationError> {
        if self.closed {
            return Err(DictationError::Closed);
        }
        if self.full {
            // The recording is over; the embedder has been told (`EndOfSpeech`).
            return Ok(());
        }
        if let Some(vad) = &mut self.vad {
            for block in pcm.chunks((self.sample_rate / 50).max(1) as usize) {
                match vad.process(block) {
                    Some(VadEvent::SpeechStart) => self.speech_started_pending = true,
                    Some(VadEvent::SpeechEnd) => self.eos_pending = true,
                    None => {}
                }
            }
        }
        self.samples += pcm.len() as u64;
        let room = (self.audio.capacity() - self.audio_len) / 2;
        let take = pcm.len().min(room);
        put_samples(&mut self.audio, self.audio_len, &pcm[..take]);
        self.audio_len += take * 2;
        if take < pcm.len() {
            self.full = true;
            self.eos_pending = true;
        }
        Ok(())
    }

    /// Ends the dictation: uploads the recording and returns the transcript.
    pub async fn finish(&mut self) -> Result<&str, DictationError> {
        if self.closed {
            return Err(DictationError::Closed);
        }
        self.closed = true;
        if self.audio_len == 0 {
            return Err(DictationError::NoAudio);
        }
        normalise(&mut self.audio.written_mut()[..self.audio_len]);
        let text = with_timeout(self.result_timeout, self.transcribe())
            .await
            .map_err(|_| RpcError::Timeout)??;
        self.text = text;
        Ok(&self.text)
    }

    /// Abandons the dictation: nothing has been sent, so nothing is.
    pub async fn cancel(&mut self) {
        self.closed = true;
    }

    /// The upload of the recording.
    async fn transcribe(&mut self) -> Result<String, DictationError> {
        let api = Url {
            tls: self.authority_tls,
            host: &self.api_host,
            port: self.api_port,
            authority: &self.api_authority,
            path: "/",
        };
        let upload = Upload {
            api: &api,
            sample_rate: self.sample_rate,
            language: self.language.as_deref(),
            connect_timeout: self.connect_timeout,
        };
        self.link.settle().await;
        let Link::Idle(connector, early) = &mut self.link else {
            // (`settle` leaves nothing else)
            return Err(RpcError::Connect.into());
        };
        upload
            .send(
                connector,
                early.take(),
                &mut self.auth,
                &[&self.audio.written()[..self.audio_len]],
                &mut *self.rx,
                &mut *self.tx,
            )
            .await
    }
}

/// Brings a complete recording (s16le) to a normal level with one gain: its loudest sample to
/// half of full scale, by at most 30 dB, never down. (A microphone without a gain of its own
/// delivers a speaker across the room at -55 dBFS; one gain for the whole recording leaves
/// the room's noise where it is relative to the speech, and the end-of-speech detector has
/// seen the recording as it was.)
fn normalise(audio: &mut [u8]) {
    let peak = audio
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b).unsigned_abs())
        .max()
        .unwrap_or(0)
        .max(1);
    let gain_q12 = ((16_384 << 12) / i32::from(peak)).clamp(1 << 12, 32 << 12);
    if gain_q12 == 1 << 12 {
        return;
    }
    for b in audio.as_chunks_mut::<2>().0 {
        let s = i32::from(i16::from_le_bytes(*b));
        let s = audiokit::dynamics::soft_clip((s * gain_q12) >> 12);
        b.copy_from_slice(&s.to_le_bytes());
    }
}

/// A piece of a recording: PCM16 mono as samples, or as little-endian bytes.
trait Pcm {
    /// Bytes of s16le audio.
    fn byte_len(&self) -> usize;
    async fn write<S: Write>(&self, stream: &mut S) -> Result<(), RpcError>;
}

impl Pcm for &[u8] {
    fn byte_len(&self) -> usize {
        self.len() & !1
    }

    async fn write<S: Write>(&self, stream: &mut S) -> Result<(), RpcError> {
        for piece in self[..self.byte_len()].chunks(1024) {
            connect::write_body(stream, piece).await?;
        }
        Ok(())
    }
}

impl Pcm for &[i16] {
    fn byte_len(&self) -> usize {
        self.len() * 2
    }

    async fn write<S: Write>(&self, stream: &mut S) -> Result<(), RpcError> {
        let mut bytes = [0u8; 1024];
        for piece in self.chunks(bytes.len() / 2) {
            let n = samples_to_le(piece, &mut bytes);
            connect::write_body(stream, &bytes[..n]).await?;
        }
        Ok(())
    }
}

/// One `TranscribeAudio` call: `TranscribeAudioRequest { audio: <WAV>, mime_type, language }`
/// over HTTP/1.1, the WAV written straight from the pieces of the recording (nothing is
/// copied together first).
struct Upload<'a> {
    api: &'a Url<'a>,
    sample_rate: u32,
    language: Option<&'a str>,
    connect_timeout: Duration,
}

impl Upload<'_> {
    /// `early`: a connection opened ahead for this request. If the request fails on it (it
    /// may have gone stale while the user spoke) it is made once more on a new one.
    async fn send<C: Connector, P: Pcm>(
        &self,
        connector: &mut C,
        early: Option<C::Stream>,
        auth: &mut dyn AuthProvider,
        pieces: &[P],
        rx: &mut [u8],
        tx: &mut [u8],
    ) -> Result<String, DictationError> {
        let pcm_len: usize = pieces.iter().map(Pcm::byte_len).sum();
        if pcm_len == 0 {
            return Err(DictationError::NoAudio);
        }
        let began = Instant::now();
        if let Some(stream) = early {
            match self.send_on(stream, began, auth, pieces, rx, tx).await {
                // (a connection that was closed under us while the user spoke; anything the
                // server said, and a time-out, stand)
                Err(DictationError::Rpc(e @ (RpcError::Closed | RpcError::Io(_)))) => {
                    log::info!("dictation: the connection opened ahead failed ({e}); once more");
                }
                done => return done,
            }
        }
        let began = Instant::now();
        let stream = with_timeout(
            self.connect_timeout,
            connector.connect(&self.api.target(&[])),
        )
        .await
        .map_err(|_| RpcError::Timeout)?
        .map_err(|e| {
            log::warn!("dictation: connect failed: {e:?}");
            RpcError::Connect
        })?;
        self.send_on(stream, began, auth, pieces, rx, tx).await
    }

    /// The request on an open connection; `began`: since when the caller waits for it.
    async fn send_on<S: embedded_io_async::Read + Write, P: Pcm>(
        &self,
        mut stream: S,
        began: Instant,
        auth: &mut dyn AuthProvider,
        pieces: &[P],
        rx: &mut [u8],
        tx: &mut [u8],
    ) -> Result<String, DictationError> {
        const MIME: &str = "audio/wav";
        let pcm_len: usize = pieces.iter().map(Pcm::byte_len).sum();
        let connected = began.elapsed();
        let wav_len = audiokit::wav::HEADER_LEN + pcm_len;
        let body_len = len_field_size(wav_len)
            + len_field_size(MIME.len())
            + self.language.map_or(0, |l| len_field_size(l.len()));
        connect::send_unary_head(
            &mut stream,
            auth,
            self.api,
            ai_service::TRANSCRIBE_AUDIO,
            body_len as u64,
            tx,
        )
        .await?;
        let mut small = [0u8; 12];
        small[0] = 0x0A;
        let n = 1 + put_varint(&mut small[1..], wav_len as u64);
        connect::write_body(&mut stream, &small[..n]).await?;
        connect::write_body(
            &mut stream,
            &audiokit::wav::header(self.sample_rate, pcm_len as u32),
        )
        .await?;
        for piece in pieces {
            piece.write(&mut stream).await?;
        }
        connect::write_body(&mut stream, &[0x12, MIME.len() as u8]).await?;
        connect::write_body(&mut stream, MIME.as_bytes()).await?;
        if let Some(language) = self.language {
            small[0] = 0x1A;
            let n = 1 + put_varint(&mut small[1..], language.len() as u64);
            connect::write_body(&mut stream, &small[..n]).await?;
            connect::write_body(&mut stream, language.as_bytes()).await?;
        }
        connect::end_request(&mut stream).await?;
        let sent = began.elapsed();

        let mut rx = RxBuf::new(rx);
        let (_, mut body) = connect::read_unary_head(&mut stream, &mut rx).await?;
        log::info!(
            "dictation: {} ms of speech: connected in {} ms, sent in {} ms, answered after {} ms",
            pcm_len as u64 * 500 / u64::from(self.sample_rate),
            connected.as_millis(),
            (sent - connected).as_millis(),
            (began.elapsed() - sent).as_millis()
        );
        let mut response: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 256];
        loop {
            let n = body
                .read(&mut stream, &mut rx, &mut chunk)
                .await
                .map_err(RpcError::from)?;
            if n == 0 {
                break;
            }
            if response.len() + n > 64 * 1024 {
                return Err(RpcError::Protocol("TranscribeAudio response too large").into());
            }
            response.extend_from_slice(&chunk[..n]);
        }
        let decoded = pb::TranscribeAudioResponse::decode(&response[..])
            .map_err(|_| RpcError::Protocol("undecodable TranscribeAudioResponse"))?;
        Ok(decoded.text)
    }
}

/// Transcribes a finished recording with one unary call (`AiService/TranscribeAudio`, a WAV
/// body over HTTP/1.1: no HTTP/2, no ALPN) and returns the text.
///
/// `pieces` are the recording in order — mono PCM16 at `cfg.sample_rate` (16000 unless
/// changed) — and are sent as **one** WAV without being copied together: a clip and what
/// followed it from two ring buffers, the two halves of a ring that wrapped, ... Empty pieces
/// are fine; no audio at all is [`DictationError::NoAudio`] (nothing is sent).
///
/// Of `cfg` this uses `api`, `sample_rate`, `language`, `connect_timeout` and
/// `result_timeout` (the budget for the whole call; 60 s with
/// `DictationConfig::new(url, DictationPath::Unary)`); `vad` plays no part.
/// `rx` ≥ 512 (1 kB recommended) takes the response, `tx` ≥ 1024 (2 kB recommended) the
/// request head with the bearer token. `connector` and `auth` may be `&mut` references. The
/// call owns its connection: dropping the future drops it.
pub async fn transcribe<C: Connector, A: AuthProvider>(
    connector: C,
    auth: A,
    cfg: &DictationConfig<'_>,
    pieces: &[&[i16]],
    rx: &mut [u8],
    tx: &mut [u8],
) -> Result<String, DictationError> {
    transcribe_on(connector, None, auth, cfg, pieces, rx, tx).await
}

/// Opens the connection of a [`transcribe_on`] that will follow: while the user still speaks,
/// so that the handshake (0.7 to 0.9 s on the device) is not waited for afterwards. `None`: it
/// could not be opened now; `transcribe_on` then connects by itself.
pub async fn connect_ahead<C: Connector>(
    connector: &mut C,
    cfg: &DictationConfig<'_>,
) -> Option<C::Stream> {
    with_timeout(cfg.connect_timeout, connector.connect(&cfg.api.target(&[])))
        .await
        .ok()?
        .ok()
}

/// [`transcribe`] on a connection opened ahead with [`connect_ahead`] (`None`: connect now).
/// Should the request fail on that connection, it is made once more on a new one.
pub async fn transcribe_on<C: Connector, A: AuthProvider>(
    mut connector: C,
    early: Option<C::Stream>,
    mut auth: A,
    cfg: &DictationConfig<'_>,
    pieces: &[&[i16]],
    rx: &mut [u8],
    tx: &mut [u8],
) -> Result<String, DictationError> {
    if rx.len() < 512 || tx.len() < 1024 {
        return Err(DictationError::BufferTooSmall);
    }
    let upload = Upload {
        api: &cfg.api,
        sample_rate: cfg.sample_rate,
        language: cfg.language,
        connect_timeout: cfg.connect_timeout,
    };
    with_timeout(
        cfg.result_timeout,
        upload.send(&mut connector, early, &mut auth, pieces, rx, tx),
    )
    .await
    .map_err(|_| RpcError::Timeout)?
}

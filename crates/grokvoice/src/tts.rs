//! Reading text aloud: `AiService/TextToSpeech` (protocol spec §4.6) → audio clip → decoder →
//! resampler → playout sink.
//!
//! The response is one protobuf message that holds the whole clip (MP3 as far as known; the
//! request has no way to ask for another format, so the format is sniffed from the data and
//! WAV is accepted as well). The clip is never held decoded: encoded bytes go from the socket
//! through a streaming protobuf walker into a caller-supplied *spool* ring and are decoded
//! frame by frame as the playout sink makes room. With a spool as large as the clip
//! (≈ 8 kB per second of MP3) the download finishes at network speed and the connection is
//! not held open for the length of the playback; with a small spool the socket is read at
//! playback pace.
//!
//! To stop reading aloud, drop the future and flush the sink.

use core::fmt;

use audiokit::clip::{ClipDecoder, ClipError, ClipInfo, ClipKind};
use audiokit::resample::Resampler;
use embassy_futures::select::{select, Either};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use embedded_io_async::{Read, Write};
use grokpb::aiserver::v1::ai_service;
use grokpb::connect::Code;

use crate::playout::PlayoutSink;
use crate::connect::{self, RpcError};
use crate::net::{AuthProvider, Connector, FixedStr, RxBuf, Url};
use crate::pbstream::{len_field_size, put_varint, PbError, PbItem, PbWalker};

/// The desktop cuts the text at this many characters.
pub const MAX_TEXT_CHARS: usize = 1500;

#[derive(Debug, Clone, Copy)]
pub struct TtsRequest<'a> {
    /// What to say (trimmed; at most [`MAX_TEXT_CHARS`] characters).
    pub text: &'a str,
    pub voice_id: Option<&'a str>,
    pub language: Option<&'a str>,
    pub speed: Option<f32>,
}

#[derive(Debug, Clone, Copy)]
pub struct TtsConfig<'a> {
    /// Base URL of the backend (`https://api2.cursor.sh`).
    pub api: Url<'a>,
    /// Sample rate of the sink.
    pub speaker_rate: u32,
    pub connect_timeout: Duration,
    /// Budget for the synthesis: from the request to the first byte of the answer.
    pub response_timeout: Duration,
    /// Longest pause inside the response body.
    pub idle_timeout: Duration,
}

impl<'a> TtsConfig<'a> {
    pub fn new(api: Url<'a>, speaker_rate: u32) -> Self {
        Self {
            api,
            speaker_rate,
            connect_timeout: Duration::from_secs(15),
            response_timeout: Duration::from_secs(60),
            idle_timeout: Duration::from_secs(20),
        }
    }
}

/// Caller-supplied memory. `rx` ≥ 1024 (response head), `tx` ≥ 2048 (request head with the
/// bearer token), `spool` ≥ 2048 (encoded audio waiting to be decoded; make it as large as a
/// clip, in PSRAM, to finish the download early), `pcm` ≥ 1152 samples (one decoded frame).
pub struct TtsBuffers<'b> {
    pub rx: &'b mut [u8],
    pub tx: &'b mut [u8],
    pub spool: &'b mut [u8],
    pub pcm: &'b mut [i16],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtsError {
    EmptyText,
    TextTooLong,
    /// The plan has no speech synthesis (`permission_denied`).
    NotAvailable,
    Rpc(RpcError),
    /// The clip cannot be decoded (unknown format, or MP3 without the `mp3` feature).
    Clip(ClipError),
    /// The clip's sample rate cannot be converted to the speaker's.
    UnsupportedRate(u32),
    BufferTooSmall,
}

impl fmt::Display for TtsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TtsError::EmptyText => f.write_str("tts: nothing to say"),
            TtsError::TextTooLong => f.write_str("tts: text too long"),
            TtsError::NotAvailable => f.write_str("tts: speech synthesis is not part of the plan"),
            TtsError::Rpc(e) => e.fmt(f),
            TtsError::Clip(e) => e.fmt(f),
            TtsError::UnsupportedRate(rate) => write!(f, "tts: cannot play a {rate} Hz clip"),
            TtsError::BufferTooSmall => f.write_str("tts: buffer too small"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for TtsError {}

impl From<RpcError> for TtsError {
    fn from(e: RpcError) -> Self {
        if e.code() == Some(Code::PermissionDenied) {
            TtsError::NotAvailable
        } else {
            TtsError::Rpc(e)
        }
    }
}

impl From<PbError> for TtsError {
    fn from(_: PbError) -> Self {
        TtsError::Rpc(RpcError::Protocol("malformed TextToSpeech response"))
    }
}

/// What was played.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsInfo {
    pub kind: ClipKind,
    /// Sample rate and channels of the clip itself.
    pub clip_rate: u32,
    pub channels: u8,
    /// Size of the encoded clip.
    pub clip_bytes: u32,
    /// Samples queued into the sink (at the speaker rate).
    pub samples: u32,
    /// `mime_type` of the response.
    pub mime: FixedStr<24>,
    /// When the download was complete and when the last sample was queued, in milliseconds
    /// since the request.
    pub downloaded_ms: u32,
    pub queued_ms: u32,
}

/// Synthesises `req.text` and plays it into `sink`. Returns when all audio is queued (the
/// sink then still holds up to its capacity of it).
pub async fn speak<C: Connector, P: PlayoutSink>(
    connector: &mut C,
    auth: &mut dyn AuthProvider,
    cfg: &TtsConfig<'_>,
    req: &TtsRequest<'_>,
    sink: &mut P,
    bufs: TtsBuffers<'_>,
) -> Result<TtsInfo, TtsError> {
    check_text(req.text)?;
    let mut stream = with_timeout(cfg.connect_timeout, connector.connect(&cfg.api.target(&[])))
        .await
        .map_err(|_| RpcError::Timeout)?
        .map_err(|e| {
            log::warn!("tts: connect failed: {e:?}");
            RpcError::Connect
        })?;
    speak_on(&mut stream, auth, cfg, req, sink, bufs).await
}

fn check_text(text: &str) -> Result<&str, TtsError> {
    let text = text.trim();
    if text.is_empty() {
        return Err(TtsError::EmptyText);
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(TtsError::TextTooLong);
    }
    Ok(text)
}

/// The spool: a ring of encoded bytes.
struct Spool<'b> {
    buf: &'b mut [u8],
    head: usize,
    len: usize,
}

impl Spool<'_> {
    fn free(&self) -> usize {
        self.buf.len() - self.len
    }

    fn push(&mut self, mut data: &[u8]) {
        debug_assert!(data.len() <= self.free());
        while !data.is_empty() {
            let at = (self.head + self.len) % self.buf.len();
            let run = (self.buf.len() - at).min(data.len());
            self.buf[at..at + run].copy_from_slice(&data[..run]);
            self.len += run;
            data = &data[run..];
        }
    }

    /// The contiguous run at the read position.
    fn front(&self) -> &[u8] {
        let run = (self.buf.len() - self.head).min(self.len);
        &self.buf[self.head..self.head + run]
    }

    fn consume(&mut self, n: usize) {
        self.head = (self.head + n) % self.buf.len();
        self.len -= n;
    }
}

/// As [`speak`], over a stream that is already connected to the backend (for instance a
/// kept-alive connection). The response is read to its end, so the stream stays usable.
pub async fn speak_on<S: Read + Write, P: PlayoutSink>(
    stream: &mut S,
    auth: &mut dyn AuthProvider,
    cfg: &TtsConfig<'_>,
    req: &TtsRequest<'_>,
    sink: &mut P,
    bufs: TtsBuffers<'_>,
) -> Result<TtsInfo, TtsError> {
    let text = check_text(req.text)?;
    let TtsBuffers { rx, tx, spool, pcm } = bufs;
    if rx.len() < 512 || tx.len() < 512 || spool.len() < 1024 || pcm.len() < ClipDecoder::MIN_OUT {
        return Err(TtsError::BufferTooSmall);
    }
    let started = Instant::now();

    // --- request: TextToSpeechRequest, encoded by hand so that the text is not copied -------
    let mut small = [0u8; 16];
    let opt = |s: Option<&str>| s.map_or(0, |v| len_field_size(v.len()));
    let body_len = len_field_size(text.len())
        + opt(req.voice_id)
        + opt(req.language)
        + if req.speed.is_some() { 5 } else { 0 }
        + 2;
    connect::send_unary_head(
        stream,
        auth,
        &cfg.api,
        ai_service::TEXT_TO_SPEECH,
        body_len as u64,
        tx,
    )
    .await?;
    for (tag, value) in [
        (0x0Au8, Some(text)),
        (0x12, req.voice_id),
        (0x1A, req.language),
    ] {
        let Some(value) = value else { continue };
        small[0] = tag;
        let n = 1 + put_varint(&mut small[1..], value.len() as u64);
        connect::write_body(stream, &small[..n]).await?;
        connect::write_body(stream, value.as_bytes()).await?;
    }
    if let Some(speed) = req.speed {
        small[0] = 0x25;
        small[1..5].copy_from_slice(&speed.to_le_bytes());
        connect::write_body(stream, &small[..5]).await?;
    }
    // with_timestamps = false, explicitly: the timestamps would double the response.
    connect::write_body(stream, &[0x28, 0x00]).await?;
    connect::end_request(stream).await?;

    // --- response ---------------------------------------------------------------------------
    let mut rx = RxBuf::new(rx);
    let (_, mut body) = with_timeout(
        cfg.response_timeout,
        connect::read_unary_head(stream, &mut rx),
    )
    .await
    .map_err(|_| RpcError::Timeout)??;
    let mut spool = Spool {
        buf: spool,
        head: 0,
        len: 0,
    };
    let mut walker = PbWalker::new();
    let mut clip = ClipDecoder::new();
    let mut resampler: Option<Resampler> = None;
    let mut info: Option<ClipInfo> = None;
    let mut mime = FixedStr::<24>::new();
    let mut clip_bytes = 0u32;
    let mut samples = 0u32;
    let mut downloaded_ms = 0u32;
    // The decoded frame waiting for room in the sink: `pcm[pending.0..pending.1]`.
    let mut pending = (0usize, 0usize);
    let mut body_done = false;
    let mut flushed = false;
    let mut last_data = Instant::now();
    let mut chunk = [0u8; 256];
    let mut out = [0i16; 256];
    loop {
        // 1. Move decoded audio into the sink, and decode more, while there is room.
        loop {
            if pending.0 < pending.1 {
                if info.is_none() {
                    let i = clip
                        .info()
                        .ok_or(TtsError::Clip(ClipError::UnknownFormat))?;
                    if i.sample_rate != cfg.speaker_rate {
                        resampler = Some(
                            Resampler::new(i.sample_rate, cfg.speaker_rate)
                                .ok_or(TtsError::UnsupportedRate(i.sample_rate))?,
                        );
                    }
                    info = Some(i);
                }
                let room = sink.free();
                let before = pending.0;
                match &mut resampler {
                    None => {
                        let take = (pending.1 - pending.0).min(room);
                        sink.push(&pcm[pending.0..pending.0 + take]);
                        tracehook::ev(
                            tracehook::kind::PLAY_PUSH,
                            1,
                            take as u32,
                            sink.queued() as u32,
                            0,
                        );
                        pending.0 += take;
                        samples += take as u32;
                    }
                    Some(rs) => {
                        let take = (pending.1 - pending.0).min(64);
                        if room >= rs.max_output(take) {
                            let t = tracehook::now();
                            let (used, made) =
                                rs.process(&pcm[pending.0..pending.0 + take], &mut out);
                            tracehook::ev(
                                tracehook::kind::RESAMPLE,
                                0,
                                used as u32,
                                made as u32,
                                tracehook::since(t),
                            );
                            sink.push(&out[..made]);
                            tracehook::ev(
                                tracehook::kind::PLAY_PUSH,
                                1,
                                made as u32,
                                sink.queued() as u32,
                                0,
                            );
                            pending.0 += used;
                            samples += made as u32;
                        }
                    }
                }
                if pending.0 == before {
                    // The sink is full.
                    break;
                }
                continue;
            }
            // Nothing decoded is waiting: decode the next frame.
            let made = if spool.len > 0 {
                let front = spool.front();
                let t = tracehook::now();
                let (used, made) = clip.decode(front, pcm).map_err(TtsError::Clip)?;
                tracehook::ev(
                    tracehook::kind::MP3,
                    spool.len.min(65535) as u16,
                    used as u32,
                    made as u32,
                    tracehook::since(t),
                );
                spool.consume(used);
                if used == 0 && made == 0 {
                    break;
                }
                made
            } else if body_done && !flushed {
                let made = clip.finish(pcm).map_err(TtsError::Clip)?;
                flushed = made == 0;
                made
            } else {
                break;
            };
            pending = (0, made);
            // Let whoever plays the sink have its turn after each frame (7 ms of a core on
            // the Core2): with the clip already in the spool this loop would otherwise decode
            // until the sink is full, and the player — a sibling future of this one — would
            // start a second of audio late instead of once its prebuffer is there.
            if made > 0 {
                embassy_futures::yield_now().await;
            }
        }
        if body_done && flushed && pending.0 == pending.1 && spool.len == 0 {
            break;
        }
        // 2. Read more of the response while the spool has room; otherwise wait for the
        //    speaker.
        if !body_done && spool.free() >= chunk.len() {
            let wait = if pending.0 < pending.1 || spool.len > 0 {
                Duration::from_millis(10)
            } else {
                Duration::from_millis(250)
            };
            match select(body.read(stream, &mut rx, &mut chunk), Timer::after(wait)).await {
                Either::First(read) => {
                    let n = read.map_err(RpcError::from)?;
                    tracehook::ev(tracehook::kind::BODY, 0, n as u32, spool.len as u32, 0);
                    last_data = Instant::now();
                    if n == 0 {
                        walker.finish()?;
                        body_done = true;
                        downloaded_ms = started.elapsed().as_millis() as u32;
                        continue;
                    }
                    let mut rest = &chunk[..n];
                    loop {
                        let (used, item) = walker.feed(rest)?;
                        rest = &rest[used..];
                        match item {
                            PbItem::NeedMore => break,
                            PbItem::Bytes { field: 1, data } => {
                                clip_bytes += data.len() as u32;
                                spool.push(data);
                            }
                            PbItem::Bytes { field: 2, data } => mime.push_bytes(data),
                            _ => {}
                        }
                    }
                }
                Either::Second(()) => {
                    if last_data.elapsed() > cfg.idle_timeout {
                        return Err(RpcError::Timeout.into());
                    }
                }
            }
        } else {
            Timer::after(Duration::from_millis(10)).await;
        }
    }
    sink.end_of_stream();
    let info = info
        .or(clip.info())
        .ok_or(TtsError::Clip(ClipError::UnknownFormat))?;
    Ok(TtsInfo {
        kind: info.kind,
        clip_rate: info.sample_rate,
        channels: info.channels,
        clip_bytes,
        samples,
        mime,
        downloaded_ms,
        queued_ms: started.elapsed().as_millis() as u32,
    })
}

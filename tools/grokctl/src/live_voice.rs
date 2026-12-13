//! The voice steps of `grokctl live`: dictation, the call secret and its socket, one short
//! call, one synthesis. They drive the protocol code of `crates/grokvoice` (and `grokclient`
//! for the unary calls) with a host connector; what is recorded are timings, sizes, event
//! names and audio parameters. The bot's speech and its captions are counted, never stored.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;

use audiokit::playout::{Playout, PlayoutConfig};
use audiokit::turn::{Duplex, TurnState};
use embassy_time::{with_timeout, Duration, Instant};
use embedded_io_adapters::tokio_1::FromTokio;
use embedded_io_async::{ErrorType, Read, Write};
use grokclient::chats::{ChatRef, Chats};
use grokclient::connect::CallOpts;
use grokclient::grokpb::aiserver::v1 as pb;
use grokclient::grokpb::prost::Message;
use grokclient::transcript::{RowKind, RowLimits};
use grokvoice::call::{
    CallBuffers, CallConfig, CallError, CallEvent, CallSession, SharedPlayout, VoiceSecret,
};
use grokvoice::harness::{self, CallRecorder, Line};
use grokvoice::net::{RxBuf, Target as NetTarget};
use grokvoice::ws::{handshake, HandshakeError, Upgrade};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

use crate::live::{target, Run, Sess};
use crate::net;
use crate::probe::{describe, sanitize, show};
use crate::store::OsRng;
use crate::wiretap::{Frames, Tap, WireStats};

// ---------------------------------------------------------------------------------------------
// The connector of the voice paths
// ---------------------------------------------------------------------------------------------

/// What came in on the last voice connection: bytes, and the names of the realtime events.
#[derive(Default)]
struct Seen {
    bytes: u64,
    /// The end of the previous read, for names split across reads.
    carry: Vec<u8>,
    events: Vec<(f64, String)>,
    /// (event, member, milliseconds) of the speech events that say where the speech is.
    placed: Vec<(String, &'static str, u64)>,
    since: Option<std::time::Instant>,
    /// Bytes received per half second since the first byte.
    halves: Vec<u64>,
    /// `status` members found right after a `response.done` (completed, cancelled, …).
    statuses: Vec<String>,
}

impl Seen {
    /// Finds `"type":"<name>"` in the stream and keeps the names that are event names (they
    /// have a dot, or are `error` / `ping` / `pong`): nested `type` members are not events.
    fn scan(&mut self, data: &[u8]) {
        self.bytes += data.len() as u64;
        let since = *self.since.get_or_insert_with(std::time::Instant::now);
        let half = (since.elapsed().as_millis() / 500) as usize;
        if self.halves.len() <= half {
            self.halves.resize(half + 1, 0);
        }
        self.halves[half] += data.len() as u64;
        let mut text = std::mem::take(&mut self.carry);
        text.extend_from_slice(data);
        const KEY: &[u8] = b"\"type\":\"";
        let mut at = 0;
        while let Some(found) = text[at..].windows(KEY.len()).position(|w| w == KEY) {
            let start = at + found + KEY.len();
            match text[start..].iter().take(80).position(|b| *b == b'"') {
                Some(len) => {
                    let name = &text[start..start + len];
                    let is_name = name
                        .iter()
                        .all(|b| b.is_ascii_lowercase() || matches!(b, b'.' | b'_'));
                    let is_event =
                        name.contains(&b'.') || matches!(name, b"error" | b"ping" | b"pong");
                    if is_name && is_event {
                        let name = String::from_utf8_lossy(name).into_owned();
                        let t = since.elapsed().as_secs_f64();
                        // Where the server's voice detection places the speech in the audio
                        // it was sent (milliseconds from the start of the input).
                        let mut placed = String::new();
                        if name.starts_with("input_audio_buffer.speech_") {
                            let tail = &text[start + len..(start + len + 400).min(text.len())];
                            for key in ["audio_start_ms", "audio_end_ms"] {
                                let found = tail
                                    .windows(key.len())
                                    .position(|w| w == key.as_bytes())
                                    .map(|at| &tail[at + key.len()..])
                                    .and_then(|rest| {
                                        let digits: String = rest
                                            .iter()
                                            .skip_while(|b| matches!(b, b'"' | b':' | b' '))
                                            .take_while(|b| b.is_ascii_digit())
                                            .map(|b| *b as char)
                                            .collect();
                                        digits.parse::<u64>().ok()
                                    });
                                if let Some(ms) = found {
                                    placed.push_str(&format!(" {key} {ms}"));
                                    self.placed.push((name.clone(), key, ms));
                                }
                            }
                        }
                        if name == "response.done" {
                            let tail = &text[start + len..(start + len + 600).min(text.len())];
                            const STATUS: &[u8] = b"\"status\":\"";
                            if let Some(at) = tail.windows(STATUS.len()).position(|w| w == STATUS) {
                                let value: String = tail[at + STATUS.len()..]
                                    .iter()
                                    .take_while(|b| b.is_ascii_lowercase() || **b == b'_')
                                    .take(24)
                                    .map(|b| *b as char)
                                    .collect();
                                placed.push_str(&format!(" status {value}"));
                                self.statuses.push(value);
                            }
                        }
                        net::trace_note(&format!("realtime event {name}{placed}"));
                        self.events.push((t, name));
                    }
                    at = start + len;
                }
                None => {
                    at += found;
                    break;
                }
            }
        }
        // Enough of the tail to complete a name that is cut here.
        let keep = text.len().saturating_sub(at).min(100);
        self.carry = text[text.len() - keep..].to_vec();
    }
}

enum Wire {
    Plain(FromTokio<Tap>),
    Tls(Box<FromTokio<TlsStream<Tap>>>),
}

pub struct VoiceStream {
    wire: Wire,
    seen: Rc<RefCell<Seen>>,
    shape: Rc<RefCell<WireStats>>,
    frames: Frames,
}

impl ErrorType for VoiceStream {
    type Error = std::io::Error;
}

impl Read for VoiceStream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let n = match &mut self.wire {
            Wire::Plain(s) => s.read(buf).await,
            Wire::Tls(s) => s.read(buf).await,
        }?;
        self.seen.borrow_mut().scan(&buf[..n]);
        self.frames.feed(&mut self.shape.borrow_mut(), &buf[..n]);
        Ok(n)
    }
}

impl Write for VoiceStream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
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

/// tokio + rustls behind `grokvoice::Connector`: the web roots plus the emulator's CA if one
/// was given, ALPN as the caller asks.
struct VoiceNet {
    extra_ca: Option<Vec<u8>>,
    seen: Rc<RefCell<Seen>>,
    /// The last connection on the wire (`wiretap`), and how it is read: at most so many
    /// kB/s, with a receive buffer of so many bytes (`None`: unlimited, the system's own).
    shape: Rc<RefCell<WireStats>>,
    read_kbps: Option<u32>,
    rcvbuf: Option<u32>,
}

impl VoiceNet {
    fn new(extra_ca: Option<&[u8]>) -> Self {
        Self {
            extra_ca: extra_ca.map(<[u8]>::to_vec),
            seen: Rc::default(),
            shape: Rc::default(),
            read_kbps: None,
            rcvbuf: None,
        }
    }

    fn fresh(&self) {
        *self.seen.borrow_mut() = Seen::default();
    }
}

impl grokvoice::RxOffload for VoiceStream {}

impl grokvoice::Connector for VoiceNet {
    type Stream = VoiceStream;
    type Error = std::io::Error;

    async fn connect(&mut self, to: &NetTarget<'_>) -> Result<VoiceStream, std::io::Error> {
        let started = std::time::Instant::now();
        let tcp = match self.rcvbuf {
            None => TcpStream::connect((to.host, to.port)).await?,
            // (set before the connection is made: it bounds the window that is announced)
            Some(bytes) => {
                let addr = tokio::net::lookup_host((to.host, to.port))
                    .await?
                    .find(|a| a.is_ipv4())
                    .ok_or_else(|| std::io::Error::other("no IPv4 address"))?;
                let socket = tokio::net::TcpSocket::new_v4()?;
                socket.set_recv_buffer_size(bytes)?;
                socket.connect(addr).await?
            }
        };
        tcp.set_nodelay(true)?;
        let seen = self.seen.clone();
        *self.shape.borrow_mut() = WireStats::default();
        let shape = self.shape.clone();
        let tcp = Tap::new(tcp, shape.clone(), self.read_kbps);
        if !to.tls {
            return Ok(VoiceStream {
                wire: Wire::Plain(FromTokio::new(tcp)),
                seen,
                shape,
                frames: Frames::default(),
            });
        }
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(raw) = &self.extra_ca {
            let der = if raw.starts_with(b"-----BEGIN") {
                let text = String::from_utf8_lossy(raw);
                let body: String = text.lines().filter(|l| !l.starts_with("-----")).collect();
                grokclient::grokpb::b64::decode(&body).unwrap_or_default()
            } else {
                raw.clone()
            };
            roots
                .add(rustls::pki_types::CertificateDer::from(der))
                .map_err(std::io::Error::other)?;
        }
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(std::io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = to.alpn.iter().map(|p| p.as_bytes().to_vec()).collect();
        let name = rustls::pki_types::ServerName::try_from(to.host.to_owned())
            .map_err(std::io::Error::other)?;
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await?;
        {
            let (_, session) = tls.get_ref();
            net::trace_note(&format!(
                "voice connection to {}: {:?}, {:?}, ALPN offered {:?}, selected {:?}, {} ms",
                to.host,
                session.protocol_version(),
                session.negotiated_cipher_suite().map(|s| s.suite()),
                to.alpn,
                session
                    .alpn_protocol()
                    .map(|p| String::from_utf8_lossy(p).into_owned()),
                started.elapsed().as_millis()
            ));
        }
        Ok(VoiceStream {
            wire: Wire::Tls(Box::new(FromTokio::new(tls))),
            seen,
            shape,
            frames: Frames::default(),
        })
    }
}

struct Random;

impl grokvoice::Rng for Random {
    fn fill(&mut self, buf: &mut [u8]) {
        grokclient::session::Rng::fill(&OsRng, buf);
    }
}

struct WallClock;

impl grokvoice::Clock for WallClock {
    fn unix_millis(&self) -> u64 {
        now_ms()
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The samples of a 16 kHz mono PCM16 WAV file.
fn wav_16k(path: &std::path::Path) -> Result<(Vec<u8>, Vec<i16>), String> {
    let file = std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let bad = || format!("{} is not a 16 kHz mono PCM16 WAV file", path.display());
    if file.len() < 44 || &file[..4] != b"RIFF" || &file[8..12] != b"WAVE" {
        return Err(bad());
    }
    let (mut at, mut format_ok, mut data) = (12, false, None);
    while at + 8 <= file.len() {
        let size =
            u32::from_le_bytes([file[at + 4], file[at + 5], file[at + 6], file[at + 7]]) as usize;
        let body = file
            .get(at + 8..(at + 8 + size).min(file.len()))
            .ok_or_else(bad)?;
        match &file[at..at + 4] {
            b"fmt " if body.len() >= 16 => {
                format_ok = body[..2] == [1, 0]
                    && body[2..4] == [1, 0]
                    && u32::from_le_bytes([body[4], body[5], body[6], body[7]]) == 16_000
                    && body[14..16] == [16, 0];
            }
            b"data" => data = Some(body),
            _ => {}
        }
        at += 8 + size + (size & 1);
    }
    let data = data.filter(|_| format_ok).ok_or_else(bad)?;
    let samples = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    Ok((file, samples))
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// How much of the expected sentence the recognised text has: (words found, words expected).
fn score(expected: &str, got: &str) -> (usize, usize) {
    let (want, have) = (words(expected), words(got));
    (want.iter().filter(|w| have.contains(w)).count(), want.len())
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    values.get(values.len() / 2).copied().unwrap_or(f64::NAN)
}

fn count_events(seen: &Seen) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for (_, name) in &seen.events {
        *counts.entry(name.clone()).or_default() += 1;
    }
    counts
}

/// Only for emulator runs may the socket be anywhere else than the production voice host.
fn socket_allowed(session: &Sess<'_>, secret: &VoiceSecret<'_>) -> bool {
    secret.is_production_host() || session.origin().base() != "https://api2.cursor.sh"
}

// ---------------------------------------------------------------------------------------------
// Step 2: dictation
// ---------------------------------------------------------------------------------------------

pub async fn stt(
    session: &Sess<'_>,
    run: &Run,
    expect: &str,
) -> Result<(), String> {
    run.begin("2-stt")?;
    run.guard()?;
    let (wav, samples) = wav_16k(&run.dir.join("dictation-16k.wav"))?;
    run.spend("dictations", 1)?;
    run.say(&format!(
        "test recording: {:.2} s at 16 kHz ({} bytes as WAV); expected text {expect:?}",
        samples.len() as f64 / 16_000.0,
        wav.len()
    ));

    // The audio as one WAV in a unary call.
    let request = pb::TranscribeAudioRequest {
        audio: wav.clone(),
        mime_type: "audio/wav".into(),
        language: None,
    };
    let started = Instant::now();
    let answer: Result<pb::TranscribeAudioResponse, _> = session
        .unary_with(
            pb::ai_service::TRANSCRIBE_AUDIO,
            &request,
            &CallOpts {
                timeout: Some(Duration::from_secs(60)),
                ..CallOpts::default()
            },
            &mut Default::default(),
        )
        .await;
    let unary_text = match &answer {
        Ok(resp) => {
            let (hit, of) = score(expect, &resp.text);
            run.say(&format!(
                "TranscribeAudio (audio/wav, {} bytes): ok in {} ms, server time {} ms; text {:?} ({hit} of {of} expected words)",
                wav.len(),
                started.elapsed().as_millis(),
                resp.transcription_time_ms,
                resp.text
            ));
            Some(resp.text.clone())
        }
        Err(e) => {
            run.say(&format!(
                "TranscribeAudio (audio/wav, {} bytes): {} after {} ms",
                wav.len(),
                describe(e),
                started.elapsed().as_millis()
            ));
            None
        }
    };
    run.guard()?;
    match unary_text {
        Some(_) => {
            run.say("stt: ok");
            Ok(())
        }
        None => Err("TranscribeAudio produced no text".into()),
    }
}

// ---------------------------------------------------------------------------------------------
// Step 3a: the secret and the socket
// ---------------------------------------------------------------------------------------------

fn describe_mint(run: &Run, minted: &pb::MintSandVoiceCallSecretResponse) {
    let secret = VoiceSecret::from_mint(minted);
    let url = grokvoice::Url::parse(secret.websocket_url);
    let path = url.map_or("", |u| u.path).split('?').next().unwrap_or("");
    let plain_path = path.len() <= 40
        && path
            .bytes()
            .all(|b| b.is_ascii_lowercase() || matches!(b, b'/' | b'0'..=b'9' | b'_' | b'-'))
        && !path.bytes().any(|b| b.is_ascii_digit() && path.len() > 24);
    run.say(&format!(
        "mint: secret {} bytes; model {}; socket host {}, path {}; query in the URL: {}; expires in {} s; server_run {}; end-user credential {}",
        secret.client_secret.len(),
        show(Some(secret.model)),
        url.map_or("?", |u| u.host),
        if plain_path { path.to_owned() } else { format!("<{} bytes>", path.len()) },
        secret.websocket_url.contains('?'),
        secret.expires_at_unix_seconds - (now_ms() / 1000) as i64,
        secret.server_run,
        match secret.credential {
            grokvoice::call::EndUserCredential::None => "none",
            grokvoice::call::EndUserCredential::PartnerToken(_) => "partner token",
            grokvoice::call::EndUserCredential::CursorGrant(_) => "cursor grant",
        }
    ));
}

async fn mint_secret(
    session: &Sess<'_>,
    run: &Run,
) -> Result<pb::MintSandVoiceCallSecretResponse, String> {
    let started = Instant::now();
    match session
        .mint_voice_call_secret(&harness::mint_request())
        .await
    {
        Ok(minted) => {
            run.note(&format!(
                "MintSandVoiceCallSecret (empty request): ok in {} ms",
                started.elapsed().as_millis()
            ));
            describe_mint(run, &minted);
            Ok(minted)
        }
        Err(e) => Err(format!(
            "MintSandVoiceCallSecret: {}; refusal header {}",
            describe(&e.error),
            show(e.refusal.as_deref())
        )),
    }
}

pub async fn mint(
    session: &Sess<'_>,
    run: &Run,
    ca: Option<&[u8]>,
    offer_extensions: Option<&str>,
    probe_out_rate: Option<u32>,
) -> Result<(), String> {
    run.begin("3a-mint")?;
    run.guard()?;
    run.spend("mints", 2)?;
    let minted = mint_secret(session, run)
        .await
        .inspect_err(|e| run.say(e))?;
    let secret = VoiceSecret::from_mint(&minted);
    if !socket_allowed(session, &secret) {
        return Err("the socket URL is not on wss://api.x.ai/: not dialled".into());
    }
    let url = grokvoice::Url::parse(secret.websocket_url).ok_or("the socket URL does not parse")?;
    let mut net_ = VoiceNet::new(ca);
    let started = Instant::now();
    let mut stream = grokvoice::Connector::connect(&mut net_, &url.target(&[]))
        .await
        .map_err(|e| format!("cannot connect to the voice host: {e}"))?;
    let connected = started.elapsed().as_millis();
    let first = format!("xai-client-secret.{}", secret.client_secret);
    let second = match secret.credential {
        grokvoice::call::EndUserCredential::None => String::new(),
        grokvoice::call::EndUserCredential::PartnerToken(t) => format!("xai-partner-token.{t}"),
        grokvoice::call::EndUserCredential::CursorGrant(g) => format!("xai-cursor-grant.{g}"),
    };
    let both = [first.as_str(), second.as_str()];
    // `--offer-extensions`: does the server select a WebSocket extension when one is offered?
    // (`handshake` refuses an answer that selects one: that refusal is the "yes".)
    let offered = offer_extensions.map(|value| ("Sec-WebSocket-Extensions", value));
    let request = Upgrade {
        authority: url.authority,
        path: url.path,
        query: &[("model", secret.model)],
        subprotocols: if second.is_empty() { &both[..1] } else { &both },
        headers: match &offered {
            Some(header) => std::slice::from_ref(header),
            None => &[],
        },
    };
    let mut tx = vec![0u8; 4096];
    let mut rx_storage = vec![0u8; 4096];
    let mut rx = RxBuf::new(&mut rx_storage);
    let result = with_timeout(
        Duration::from_secs(15),
        handshake(&mut stream, &mut Random, &request, &mut tx, &mut rx),
    )
    .await;
    let outcome = match result {
        Err(_) => Err("no answer to the upgrade within 15 s".to_owned()),
        Ok(Err(HandshakeError::Status { status, body })) => {
            net::note_status(status);
            Err(format!(
                "upgrade refused: HTTP {status}; body starts {:?}",
                sanitize(body.as_str())
            ))
        }
        Ok(Err(HandshakeError::BadNegotiation)) if offered.is_some() => {
            run.say(&format!(
                "upgrade: 101, and the server SELECTED an extension of the offer {:?} (or a subprotocol that was not offered)",
                offer_extensions.unwrap_or("")
            ));
            Err("the upgrade selected an extension: this client cannot go on".to_owned())
        }
        Ok(Err(e)) => Err(format!("upgrade failed: {e}")),
        Ok(Ok(up)) => {
            if let Some(value) = offer_extensions {
                run.say(&format!(
                    "upgrade: the offer `Sec-WebSocket-Extensions: {value}` was NOT taken up (101 without an extension)"
                ));
            }
            run.say(&format!(
                "upgrade: 101 after {} ms (TCP + TLS {connected} ms); subprotocol echoed: {}",
                started.elapsed().as_millis(),
                match up.subprotocol {
                    Some(0) => "the client-secret one",
                    Some(_) => "the credential one",
                    None => "none",
                }
            ));
            Ok(())
        }
    };
    if outcome.is_ok() {
        // What the server says unasked in the first 1.5 s, then a normal close.
        let mut scratch = [0u8; 2048];
        let until = Instant::now() + Duration::from_millis(1500);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match with_timeout(left, stream.read(&mut scratch)).await {
                Ok(Ok(n)) if n > 0 => {}
                _ => break,
            }
        }
        // `--probe-out-rate`: ask for the bot's audio at another rate, read the answer
        if let Some(rate) = probe_out_rate {
            let text = format!(
                r#"{{"type":"session.update","session":{{"turn_detection":{{"type":"server_vad"}},"audio":{{"input":{{"format":{{"type":"audio/pcm","rate":24000}}}},"output":{{"format":{{"type":"audio/pcm","rate":{rate}}}}}}}}}}}"#
            );
            let mask = [0x1b, 0x2c, 0x3d, 0x4e];
            let mut frame = vec![0x81, 0x80 | 126, (text.len() >> 8) as u8, text.len() as u8];
            frame.extend_from_slice(&mask);
            frame.extend(text.bytes().enumerate().map(|(i, b)| b ^ mask[i % 4]));
            let _ = stream.write_all(&frame).await;
            let _ = stream.flush().await;
            let before = net_.seen.borrow().events.len();
            let mut got = Vec::new();
            let until = Instant::now() + Duration::from_millis(3000);
            while let Some(left) = until.checked_duration_since(Instant::now()) {
                match with_timeout(left, stream.read(&mut scratch)).await {
                    Ok(Ok(n)) if n > 0 => got.extend_from_slice(&scratch[..n]),
                    _ => break,
                }
            }
            // the rates the server's answer names (numbers only), and its event names
            let body = String::from_utf8_lossy(&got);
            let rates: Vec<&str> = body
                .match_indices(r#""rate":"#)
                .filter_map(|(i, m)| {
                    let rest = &body[i + m.len()..];
                    let end = rest
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(rest.len());
                    (end > 0).then(|| &rest[..end])
                })
                .collect();
            let codes: Vec<&str> = body
                .match_indices(r#""code":""#)
                .filter_map(|(i, m)| {
                    let rest = &body[i + m.len()..];
                    rest.find('"').map(|end| &rest[..end])
                })
                .collect();
            let seen = net_.seen.borrow();
            run.say(&format!(
                "probe: session.update asking for the bot's audio at {rate} Hz: events after it {:?}; rates named in the answer {rates:?}; error codes {codes:?}",
                seen.events[before.min(seen.events.len())..]
                    .iter()
                    .map(|(_, n)| n.as_str())
                    .collect::<Vec<_>>()
            ));
        }
        let mask = [0x5a, 0xa5, 0x3c, 0xc3];
        let mut close = vec![0x88, 0x80 | 2];
        close.extend_from_slice(&mask);
        close.extend([0x03 ^ mask[0], 0xe8 ^ mask[1]]);
        let _ = stream.write_all(&close).await;
        let _ = stream.flush().await;
        let closed = with_timeout(Duration::from_secs(2), async {
            loop {
                match stream.read(&mut scratch).await {
                    Ok(n) if n > 0 => {}
                    _ => break,
                }
            }
        })
        .await
        .is_ok();
        let seen = net_.seen.borrow();
        run.say(&format!(
            "after the upgrade, without sending anything: {} bytes, events {:?}; close 1000 sent, the server closed in turn: {closed}",
            seen.bytes,
            seen.events.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>()
        ));
    }
    run.guard()?;
    outcome.inspect_err(|e| run.say(e))?;
    run.say("mint: ok");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Step 3b: one call
// ---------------------------------------------------------------------------------------------

/// What `question-16k.wav` says.
const QUESTION_TEXT: &str = "What is two plus two? Answer in one short sentence.";

/// Lower-case words, digits spelled as the recording says them.
fn spoken_words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| match w {
            "2" => "two".to_owned(),
            "4" => "four".to_owned(),
            w => w.to_lowercase(),
        })
        .collect()
}

/// Words of `want` found in `got` in the same order (longest common subsequence), and how
/// many `want` has.
fn words_matched(got: &str, want: &str) -> (usize, usize) {
    let (g, w) = (spoken_words(got), spoken_words(want));
    let mut t = vec![vec![0usize; w.len() + 1]; g.len() + 1];
    for i in 0..g.len() {
        for j in 0..w.len() {
            t[i + 1][j + 1] = if g[i] == w[j] {
                t[i][j] + 1
            } else {
                t[i][j + 1].max(t[i + 1][j])
            };
        }
    }
    (t[g.len()][w.len()], w.len())
}

#[allow(clippy::too_many_arguments)]
pub async fn call(
    session: &Sess<'_>,
    run: &Run,
    ca: Option<&[u8]>,
    tap_after_ms: u64,
    burst_ms: u64,
    linger_ms: u64,
    read_kbps: Option<u32>,
    rcvbuf: Option<u32>,
    in_rate: u32,
) -> Result<(), String> {
    run.begin("3b-call")?;
    run.guard()?;
    let (_, question) = wav_16k(&run.dir.join("question-16k.wav"))?;
    let target = target(session, run).await?;
    let chats = Chats::new(session);
    let chat = ChatRef::main(&target.agent_id);
    let before = chats
        .list_rows(&chat, None, 5, &RowLimits { max_text: 64 })
        .await
        .map_err(|e| describe(&e))?;
    let last_seq = before.rows.last().map_or(0, |r| r.seq);
    run.spend("calls", 1)?;

    // The app-run sequence of the desktop: harness session, empty mint, socket.
    let call_id = grokclient::voice::new_call_id(session.rng());
    let started = Instant::now();
    let harness_session: pb::VoiceCallHarnessSessionResponse = session
        .unary(
            pb::grok_bot_service::VOICE_CALL_HARNESS_SESSION,
            &harness::session_request(&target.agent_id, &target.name, None, None),
            Duration::from_secs(20),
        )
        .await
        .map_err(|e| {
            let text = format!("VoiceCallHarnessSession: {}", describe(&e));
            run.say(&text);
            text
        })?;
    let tools_json = harness::session_tools_json(&harness_session.tools);
    run.say(&format!(
        "VoiceCallHarnessSession: ok in {} ms; instructions {} bytes; {} tool(s) {:?}, as JSON {} bytes; receipt present {}; greeting present {}; has_overheard {}; user_first_grace_ms {:?}; sound_cancels_greeting {}",
        started.elapsed().as_millis(),
        harness_session.instructions.len(),
        harness_session.tools.len(),
        harness_session.tools.iter().map(|t| show(Some(&t.name))).collect::<Vec<_>>(),
        tools_json.len(),
        harness_session.receipt.is_some(),
        harness_session.greeting.is_some(),
        harness_session.has_overheard,
        harness_session.user_first_grace_ms,
        harness_session.sound_cancels_greeting,
    ));
    harness::check_session(&harness_session)
        .map_err(|p| format!("the harness session is unusable: {p:?}"))?;
    let minted = mint_secret(session, run)
        .await
        .inspect_err(|e| run.say(e))?;
    let secret = VoiceSecret::from_mint(&minted);
    if !socket_allowed(session, &secret) {
        return Err("the socket URL is not on wss://api.x.ai/: not dialled".into());
    }

    let (mic_rate, speaker_rate) = (16_000u32, 24_000u32);
    let mut config = CallConfig::new(Duplex::Half, mic_rate, speaker_rate);
    config.wire_mic_rate = in_rate;
    run.say(&format!(
        "caller's audio on the wire at {in_rate} Hz ({})",
        if in_rate == mic_rate {
            "as recorded, no resampling"
        } else {
            "resampled from the 16 kHz recording"
        }
    ));
    config.instructions = Some(&harness_session.instructions);
    config.tools_json = Some(&tools_json);
    // As the device does: the bot's own voice and language, if it has them.
    config.voice = target.voice_id.as_deref();
    config.language_hint = target.voice_language.as_deref();
    let playout = RefCell::new(Playout::new(
        vec![0i16; speaker_rate as usize * 40],
        PlayoutConfig {
            sample_rate: speaker_rate,
            ..Default::default()
        },
    ));
    let tx_size = (harness_session.instructions.len() + tools_json.len()) * 2 + 16 * 1024;
    let (mut rx, mut tx, mut hold) = (vec![0u8; 4096], vec![0u8; tx_size], vec![0u8; 1024]);
    let mut net_ = VoiceNet::new(ca);
    net_.fresh();
    net_.read_kbps = read_kbps;
    net_.rcvbuf = rcvbuf;
    let dialled = Instant::now();
    let mut session_call = match CallSession::dial(
        &mut net_,
        &secret,
        &config,
        CallBuffers {
            rx: &mut rx,
            tx: &mut tx,
            hold: &mut hold,
        },
        Random,
        SharedPlayout(&playout),
        &WallClock,
    )
    .await
    {
        Ok(call) => call,
        Err(e) => {
            if let CallError::Handshake(HandshakeError::Status { status, .. }) = &e {
                net::note_status(*status);
            }
            let text = format!(
                "the call could not be dialled: {}",
                sanitize(&e.to_string())
            );
            run.say(&text);
            let _ = run.guard();
            return Err(text);
        }
    };
    run.say(&format!(
        "socket up and session.update sent after {} ms (transmit buffer {tx_size} bytes)",
        dialled.elapsed().as_millis()
    ));

    let ms = |t: Instant| t.elapsed().as_millis();
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(20));
    let (mic_frame, spk_frame) = ((mic_rate / 50) as usize, (speaker_rate / 50) as usize);
    let mut ready_at: Option<Instant> = None;
    let mut recorder: Option<CallRecorder> = None;
    let mut mic_at = 0usize;
    let mut audio: Vec<(u64, usize)> = Vec::new();
    let (mut bot_caption_bytes, mut caption_deltas, mut user_final, mut tool_calls) =
        (0usize, 0u32, String::new(), 0u32);
    let (mut bot_began, mut bot_done_at, mut tapped, mut hung_up): (
        Option<Instant>,
        Option<Instant>,
        bool,
        Option<Instant>,
    ) = (None, None, false, None);
    let mut turns: Vec<(u64, String)> = Vec::new();
    let ended;
    let mut pending_tool: Option<(String, String, String)> = None;
    let mut underruns_seen = 0u32;
    // When the last sample of the question went out, and what was said, for the record.
    let (mut question_sent_at, mut bot_caption, mut burst_note): (
        Option<u64>,
        String,
        Option<String>,
    ) = (None, String::new(), None);
    let mut burst_left = (burst_ms as usize * mic_rate as usize / 1000).min(question.len());
    // (dial clock ms, bytes received so far, ms since the socket's first byte) at the tap
    let mut tapped_at: Option<(u64, u64, u128)> = None;
    // Where the answer begins on the wire's own clock, and when its rest was through.
    let mut answer_from = 0u32;
    let mut through_at: Option<Instant> = None;
    loop {
        tokio::select! {
            event = session_call.next_event() => match event {
                CallEvent::Ready => {
                    ready_at = Some(Instant::now());
                    recorder = Some(CallRecorder::new(now_ms(), 96));
                    net::trace_note(&format!("+{:6} ms line ready", ms(dialled)));
                }
                CallEvent::BotAudio { samples } => audio.push((ms(dialled), samples)),
                CallEvent::BotTranscriptDelta(text) => {
                    caption_deltas += 1;
                    bot_caption_bytes += text.len();
                    if bot_caption.len() < 2000 {
                        bot_caption.push_str(text);
                    }
                }
                CallEvent::BotTranscriptDone => net::trace_note(&format!("+{:6} ms bot caption complete ({bot_caption_bytes} bytes so far)", ms(dialled))),
                CallEvent::UserTranscript { text, is_final } => {
                    net::trace_note(&format!("+{:6} ms caller transcript, final {is_final}, {} bytes", ms(dialled), text.len()));
                    if is_final {
                        user_final = text.to_owned();
                        if let Some(r) = recorder.as_mut() {
                            r.said(now_ms(), true, text);
                        }
                    }
                }
                CallEvent::TurnState(state) => {
                    net::trace_note(&format!("+{:6} ms turn: {state:?}", ms(dialled)));
                    turns.push((ms(dialled), format!("{state:?}")));
                    if let Some(r) = recorder.as_mut() {
                        r.turn(now_ms(), state);
                    }
                    match state {
                        TurnState::BotSpeaking => {
                            if bot_began.is_none() {
                                answer_from = net_.shape.borrow().ms();
                            }
                            bot_began.get_or_insert(Instant::now());
                            bot_done_at = None;
                        }
                        TurnState::Listening if bot_began.is_some() => bot_done_at = Some(Instant::now()),
                        _ => {}
                    }
                }
                CallEvent::Interrupted(reason) => {
                    net::trace_note(&format!("+{:6} ms interrupted ({reason:?})", ms(dialled)));
                    if let Some(r) = recorder.as_mut() {
                        r.interrupted(now_ms());
                    }
                }
                CallEvent::ToolCall { call_id, name, arguments, .. } => {
                    tool_calls += 1;
                    net::trace_note(&format!("+{:6} ms tool call {} with {} bytes of arguments", ms(dialled), show(Some(name)), arguments.len()));
                    pending_tool = Some((call_id.to_owned(), name.to_owned(), arguments.to_owned()));
                }
                CallEvent::Error { code, message } => net::trace_note(&format!("+{:6} ms error event: code {}, message {} bytes", ms(dialled), show(Some(code)), message.len())),
                CallEvent::Ended { reason, code, detail } => {
                    ended = format!("{reason:?}, close code {code}, detail {}", show(Some(detail)));
                    break;
                }
            },
            _ = tick.tick() => {
                let Some(ready) = ready_at else {
                    if ms(dialled) > 20_000 {
                        ended = "the line never became ready (20 s)".into();
                        break;
                    }
                    continue;
                };
                let mut block = vec![0i16; spk_frame];
                playout.borrow_mut().pop(&mut block);
                underruns_seen = playout.borrow().underruns();
                // Speech that was buffered while the call was set up: sent in one go, as fast
                // as the socket takes it, in the same frames as live audio; the live
                // microphone follows without a gap.
                if burst_left > 0 {
                    let began = Instant::now();
                    let mut failed = None;
                    while burst_left > 0 && failed.is_none() {
                        let n = mic_frame.min(burst_left);
                        let frame: Vec<i16> = (mic_at..mic_at + n).map(|i| question.get(i).copied().unwrap_or(0)).collect();
                        mic_at += n;
                        burst_left -= n;
                        if let Err(e) = session_call.push_mic(&frame).await {
                            failed = Some(e.to_string());
                        }
                    }
                    burst_left = 0;
                    let note = format!(
                        "burst: {} ms of the question sent in {} ms, {} after the line came up{}",
                        mic_at as u64 * 1000 / u64::from(mic_rate),
                        ms(began),
                        ms(ready),
                        failed.map_or(String::new(), |e| format!("; FAILED: {}", sanitize(&e)))
                    );
                    net::trace_note(&format!("+{:6} ms {note}", ms(dialled)));
                    burst_note = Some(note);
                }
                if session_call.mic_wanted() {
                    let frame: Vec<i16> = (mic_at..mic_at + mic_frame).map(|i| question.get(i).copied().unwrap_or(0)).collect();
                    mic_at += mic_frame;
                    let _ = session_call.push_mic(&frame).await;
                    if question_sent_at.is_none() && mic_at >= question.len() {
                        question_sent_at = Some(ms(dialled));
                        net::trace_note(&format!("+{:6} ms the last sample of the question is sent", ms(dialled)));
                    }
                }
                // A long answer is cut once, as a tap on the screen would.
                if tap_after_ms > 0 && !tapped && bot_done_at.is_none() && bot_began.is_some_and(|t| ms(t) >= tap_after_ms) {
                    tapped = true;
                    tapped_at = Some((ms(dialled), net_.seen.borrow().bytes, net_.seen.borrow().since.map_or(0, |s| s.elapsed().as_millis())));
                    net::trace_note(&format!("+{:6} ms tap: interrupt()", ms(dialled)));
                    let _ = session_call.interrupt().await;
                    bot_done_at = Some(Instant::now());
                }
                // (after a tap: a second after the rest of the answer has been read)
                if tapped && through_at.is_none() && !session_call.catching_up() {
                    net::trace_note(&format!("+{:6} ms the rest of the cut-off answer is through", ms(dialled)));
                    through_at = Some(Instant::now());
                }
                let answered = bot_done_at.is_some_and(|t| ms(t) >= linger_ms)
                    || through_at.is_some_and(|t| ms(t) >= 1000);
                // The hard stop: 30 s after the line came up.
                let over = ms(ready) >= 30_000;
                if hung_up.is_none() && (answered || over) {
                    net::trace_note(&format!("+{:6} ms hanging up ({})", ms(dialled), if over { "the 30 s limit" } else { "the answer is over" }));
                    hung_up = Some(Instant::now());
                    session_call.hang_up().await;
                }
                if hung_up.is_some_and(|t| ms(t) > 3000) || ms(dialled) > 50_000 {
                    ended = "no end event within 3 s of hanging up".into();
                    break;
                }
            }
        }
        if let Some((tool_call_id, name, arguments)) = pending_tool.take() {
            let line = Line {
                they_just_talked: bot_began.is_none() || bot_done_at.is_some(),
                already_spoke_this_turn: recorder
                    .as_ref()
                    .is_some_and(CallRecorder::agent_spoke_this_turn),
                ..Line::default()
            };
            let asked = Instant::now();
            let answer: Result<pb::VoiceCallHarnessToolResponse, _> = session
                .unary(
                    pb::grok_bot_service::VOICE_CALL_HARNESS_TOOL,
                    &harness::tool_request(&target.agent_id, &call_id, &name, &arguments, line),
                    Duration::from_secs(20),
                )
                .await;
            let output = match &answer {
                Ok(resp) => harness::tool_output(resp),
                Err(_) => harness::tool_failure_output("the bot could not be reached"),
            };
            net::trace_note(&format!(
                "+{:6} ms VoiceCallHarnessTool {}: {} in {} ms; output {} bytes",
                ms(dialled),
                show(Some(&name)),
                match &answer {
                    Ok(resp) => format!("kind {}", resp.kind),
                    Err(e) => describe(e),
                },
                ms(asked),
                output.len()
            ));
            let _ = session_call.send_tool_result(&tool_call_id, &output).await;
        }
    }
    if let Some(r) = recorder.as_mut() {
        r.set_conversation_id(session_call.conversation_id());
        r.said(now_ms(), false, &bot_caption);
    }
    drop(session_call);
    drop(bot_caption);
    let line_ms = ready_at.map(ms);
    run.say(&format!(
        "call ended: {ended}; line up for {line_ms:?} ms; hung up by us: {}",
        hung_up.is_some()
    ));

    if let Some(note) = &burst_note {
        run.say(note);
    }
    run.say(&format!(
        "question: last sample sent at {question_sent_at:?} ms; first answer audio at {:?} ms; from the one to the other {:?} ms (the recording ends with 250 ms of silence)",
        audio.first().map(|a| a.0),
        question_sent_at.zip(audio.first()).map(|(sent, first)| first.0 as i64 - sent as i64)
    ));
    {
        let seen = net_.seen.borrow();
        run.say(&format!(
            "where the server places the speech in what it was sent: {:?}",
            seen.placed
                .iter()
                .map(|(event, key, at)| format!(
                    "{} {key} {at}",
                    event.trim_start_matches("input_audio_buffer.")
                ))
                .collect::<Vec<_>>()
        ));
    }

    // What came down.
    let total: usize = audio.iter().map(|(_, n)| n).sum();
    let mut sizes: Vec<f64> = audio.iter().map(|(_, n)| *n as f64).collect();
    let mut gaps: Vec<f64> = audio.windows(2).map(|w| (w[1].0 - w[0].0) as f64).collect();
    let span = audio.last().map_or(0, |l| l.0) - audio.first().map_or(0, |f| f.0);
    let (max_gap, max_size) = (
        gaps.iter().cloned().fold(0.0, f64::max),
        sizes.iter().cloned().fold(0.0, f64::max),
    );
    run.say(&format!(
        "downlink audio: {} chunks, {:.2} s at {speaker_rate} Hz (the wire rate, no resampling); chunk size median {} / max {} samples; arrival gap median {} / max {} ms; delivered over {span} ms (faster than real time: {}); playout underruns {underruns_seen}",
        audio.len(),
        total as f64 / f64::from(speaker_rate),
        median(&mut sizes),
        max_size,
        median(&mut gaps),
        max_gap,
        (total as f64 / f64::from(speaker_rate) * 1000.0) > span as f64,
    ));
    for (at, samples) in &audio {
        run.note(&format!("audio +{at} ms {samples} samples"));
    }
    // (the recognised words are compared with the question's, not shown)
    let (same, of) = words_matched(&user_final, QUESTION_TEXT);
    run.say(&format!(
        "captions: bot {caption_deltas} delta(s), {bot_caption_bytes} bytes (not stored); caller, as recognised: {same} of {of} words of the question in order ({}; {} words recognised); tool calls {tool_calls}; tapped {tapped}",
        if same == of && spoken_words(&user_final).len() == of {
            "match"
        } else {
            "MISMATCH"
        },
        spoken_words(&user_final).len()
    ));
    run.say(&format!("turns: {turns:?}"));
    {
        let seen = net_.seen.borrow();
        run.say(&format!(
            "realtime events received ({} bytes): {:?}",
            seen.bytes,
            count_events(&seen)
        ));
        run.say(&format!(
            "downlink per half second from the socket's first byte, kB: {:?}",
            seen.halves.iter().map(|b| b / 1000).collect::<Vec<_>>()
        ));
        run.say(&format!(
            "response.done statuses: {:?}; tap: {}",
            seen.statuses,
            match tapped_at {
                Some((at, bytes, since)) => format!(
                    "at +{at} ms ({since} ms after the socket's first byte), {bytes} bytes had been received by then, {} after it",
                    seen.bytes - bytes
                ),
                None => "none".to_owned(),
            }
        ));
        for line in crate::wiretap::report(&net_.shape.borrow(), answer_from) {
            run.say(&line);
        }
        let order: Vec<&str> =
            seen.events
                .iter()
                .map(|(_, n)| n.as_str())
                .fold(Vec::new(), |mut acc, n| {
                    if acc.last() != Some(&n) {
                        acc.push(n);
                    }
                    acc
                });
        run.note(&format!("event order (repeats folded): {order:?}"));
    }

    // What the desktop does after a call: the record, and the farewell to the bot.
    if let Some(recorder) = &recorder {
        let record = recorder.request(&target.agent_id, &call_id, now_ms(), "caller");
        let stored: Result<pb::RecordGrokBotVoiceCallResponse, _> = session
            .unary(
                pb::grok_bot_service::RECORD_GROK_BOT_VOICE_CALL,
                &record,
                Duration::from_secs(20),
            )
            .await;
        run.say(&format!(
            "RecordGrokBotVoiceCall ({} bytes, {} line events): {}",
            record.encoded_len(),
            recorder.events().len(),
            match &stored {
                Ok(_) => "ok".to_owned(),
                Err(e) => describe(e),
            }
        ));
        let farewell: Result<pb::VoiceCallHarnessToolResponse, _> = session
            .unary(
                pb::grok_bot_service::VOICE_CALL_HARNESS_TOOL,
                &harness::farewell_request(
                    &target.agent_id,
                    &call_id,
                    recorder.agent_spoke_this_turn(),
                ),
                Duration::from_secs(20),
            )
            .await;
        run.say(&format!(
            "farewell (VoiceCallHarnessTool, ended: caller): {}",
            match &farewell {
                Ok(resp) => format!("ok, kind {}", resp.kind),
                Err(e) => describe(e),
            }
        ));
    } else {
        run.say("no call record was sent: the line never came up");
    }
    // The call's row in the chat.
    embassy_time::Timer::after(Duration::from_secs(3)).await;
    match chats
        .list_rows(&chat, None, 8, &RowLimits { max_text: 64 })
        .await
    {
        Ok(page) => {
            let rows: Vec<String> = page
                .rows
                .iter()
                .filter(|r| r.seq > last_seq)
                .map(|r| {
                    format!(
                        "{:?}{}",
                        r.kind,
                        if r.kind == RowKind::VoiceCall {
                            format!(" ({} ms)", r.duration_ms)
                        } else {
                            String::new()
                        }
                    )
                })
                .collect();
            run.say(&format!("new rows in the chat after the call: {rows:?}"));
        }
        Err(e) => run.say(&format!(
            "reading the chat after the call: {}",
            describe(&e)
        )),
    }
    run.guard()?;
    if ready_at.is_some() && !audio.is_empty() {
        run.say("call: ok");
        Ok(())
    } else if ready_at.is_some() {
        Err("the line came up but the bot sent no audio".into())
    } else {
        Err("the call did not come up".into())
    }
}

// ---------------------------------------------------------------------------------------------
// Step 3c: one synthesis
// ---------------------------------------------------------------------------------------------

/// What an audio clip is, from its bytes: container, codec parameters, duration.
pub(crate) fn describe_clip(clip: &[u8]) -> (String, &'static str) {
    if clip.len() >= 12 && &clip[..4] == b"RIFF" && &clip[8..12] == b"WAVE" {
        let mut at = 12;
        let mut text = "WAV".to_owned();
        while at + 8 <= clip.len() {
            let size = u32::from_le_bytes([clip[at + 4], clip[at + 5], clip[at + 6], clip[at + 7]])
                as usize;
            let body = &clip[(at + 8).min(clip.len())..(at + 8 + size).min(clip.len())];
            if &clip[at..at + 4] == b"fmt " && body.len() >= 16 {
                text.push_str(&format!(
                    ", format tag {}, {} channel(s), {} Hz, {} bits",
                    u16::from_le_bytes([body[0], body[1]]),
                    u16::from_le_bytes([body[2], body[3]]),
                    u32::from_le_bytes([body[4], body[5], body[6], body[7]]),
                    u16::from_le_bytes([body[14], body[15]])
                ));
            } else if &clip[at..at + 4] == b"data" {
                text.push_str(&format!(", {size} bytes of samples"));
            }
            at += 8 + size + (size & 1);
        }
        return (text, "wav");
    }
    if clip.starts_with(b"OggS") {
        let codec = if clip.windows(8).any(|w| w == b"OpusHead") {
            "Opus"
        } else {
            "another codec"
        };
        return (format!("Ogg, {codec}"), "ogg");
    }
    if clip.starts_with(b"fLaC") {
        return ("FLAC".into(), "flac");
    }
    // MP3: an optional ID3v2 tag, then frames.
    let mut at = 0;
    let mut id3 = 0;
    if clip.len() > 10 && &clip[..3] == b"ID3" {
        id3 = 10
            + (usize::from(clip[6] & 0x7f) << 21
                | usize::from(clip[7] & 0x7f) << 14
                | usize::from(clip[8] & 0x7f) << 7
                | usize::from(clip[9] & 0x7f));
        at = id3;
    }
    let (mut frames, mut samples, mut first) = (0u32, 0u64, None);
    let mut bitrates = std::collections::BTreeSet::new();
    while at + 4 <= clip.len() {
        let h = u32::from_be_bytes([clip[at], clip[at + 1], clip[at + 2], clip[at + 3]]);
        if h >> 21 != 0x7ff {
            break;
        }
        let (version, layer) = ((h >> 19) & 3, (h >> 17) & 3);
        let (bitrate_index, rate_index, padding, mode) =
            ((h >> 12) & 15, (h >> 10) & 3, (h >> 9) & 1, (h >> 6) & 3);
        if version == 1
            || layer != 1
            || bitrate_index == 0
            || bitrate_index == 15
            || rate_index == 3
        {
            break;
        }
        let mpeg1 = version == 3;
        let kbps = if mpeg1 {
            [
                0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
            ][bitrate_index as usize]
        } else {
            [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160][bitrate_index as usize]
        };
        let rate = [44_100u32, 48_000, 32_000][rate_index as usize]
            >> match version {
                3 => 0,
                2 => 1,
                _ => 2,
            };
        let per_frame = if mpeg1 { 1152 } else { 576 };
        let length = (per_frame / 8 * kbps * 1000 / rate + padding) as usize;
        if length < 24 {
            break;
        }
        first.get_or_insert((version, rate, mode));
        bitrates.insert(kbps);
        frames += 1;
        samples += u64::from(per_frame);
        at += length;
    }
    match first {
        Some((version, rate, mode)) if frames >= 2 => (
            format!(
                "MP3 (MPEG-{} Layer III), {rate} Hz, {}, bitrate(s) {bitrates:?} kbit/s, {frames} frames = {:.2} s, ID3v2 tag {id3} bytes, {} bytes after the last frame",
                match version { 3 => "1", 2 => "2", _ => "2.5" },
                if mode == 3 { "mono" } else { "stereo" },
                samples as f64 / f64::from(rate),
                clip.len() - at.min(clip.len())
            ),
            "mp3",
        ),
        _ => (
            format!("unknown; first bytes {:02x?}", &clip[..clip.len().min(8)]),
            "bin",
        ),
    }
}

pub async fn tts(session: &Sess<'_>, run: &Run, text: &str) -> Result<(), String> {
    run.begin("3c-tts")?;
    run.guard()?;
    run.spend("syntheses", 1)?;
    let request = pb::TextToSpeechRequest {
        text: text.into(),
        voice_id: None,
        language: None,
        speed: None,
        with_timestamps: Some(false),
    };
    run.say(&format!(
        "TextToSpeech: {} characters, with_timestamps false, no voice (the request has no field for format or rate)",
        text.chars().count()
    ));
    let started = Instant::now();
    let mut lease = session
        .unary_open(
            pb::ai_service::TEXT_TO_SPEECH,
            &request,
            &CallOpts {
                timeout: Some(Duration::from_secs(60)),
                ..CallOpts::default()
            },
        )
        .await
        .map_err(|e| {
            let text = format!(
                "TextToSpeech: {} after {} ms",
                describe(&e),
                started.elapsed().as_millis()
            );
            run.say(&text);
            let _ = run.guard();
            text
        })?;
    let head_ms = started.elapsed().as_millis();
    let (mut body, mut pieces) = (Vec::new(), 0u32);
    loop {
        let piece = lease.fill().await.map_err(|e| describe(&e))?;
        let n = piece.len();
        if n == 0 {
            break;
        }
        if body.len() + n > 16 * 1024 * 1024 {
            return Err("the clip is larger than 16 MiB".into());
        }
        body.extend_from_slice(piece);
        lease.consume(n);
        pieces += 1;
    }
    drop(lease);
    let total_ms = started.elapsed().as_millis();
    let resp = pb::TextToSpeechResponse::decode(body.as_slice())
        .map_err(|_| "the answer does not decode")?;
    let (what, ext) = describe_clip(&resp.audio);
    run.say(&format!(
        "answer: head after {head_ms} ms, whole body ({} bytes, one message with a content-length, read in {pieces} pieces) after {total_ms} ms; mime_type {:?}; synthesis_time_ms {}; timestamps {} / {}",
        body.len(),
        resp.mime_type,
        resp.synthesis_time_ms,
        resp.char_start_ms.len(),
        resp.char_end_ms.len()
    ));
    run.say(&format!("clip: {} bytes: {what}", resp.audio.len()));
    let path = run.dir.join(format!("tts-clip.{ext}"));
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut f| f.write_all(&resp.audio))
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    }
    run.say(&format!(
        "clip saved as {} (our own test sentence)",
        path.display()
    ));
    run.guard()?;
    if resp.audio.is_empty() {
        return Err("the answer holds no audio".into());
    }
    run.say("tts: ok");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_names_are_found_across_reads() {
        let mut seen = Seen::default();
        seen.scan(br#"{"event_id":"e1","type":"session.created","session":{"turn_detection":{"type":"server_vad"}}}{"ty"#);
        seen.scan(br#"pe":"response.output_audio.delta","delta":"AAAA"}{"type":"error","error":{"type":"invalid_request_error"}}"#);
        let names: Vec<&str> = seen.events.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(
            names,
            ["session.created", "response.output_audio.delta", "error"]
        );
    }

    #[test]
    fn clips_are_recognised() {
        let mut wav = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00\xc0\x5d\x00\x00\x80\xbb\x00\x00\x02\x00\x10\x00data\x04\x00\x00\x00".to_vec();
        wav.extend([0u8; 4]);
        assert!(describe_clip(&wav).0.contains("24000 Hz, 16 bits"));
        // Two MPEG-2 Layer III frames, 24 kHz, 32 kbit/s, mono: 96 bytes each.
        let mut mp3 = Vec::new();
        for _ in 0..2 {
            mp3.extend([0xff, 0xf3, 0x44, 0xc4]);
            mp3.extend([0u8; 92]);
        }
        let (text, ext) = describe_clip(&mp3);
        assert_eq!(ext, "mp3");
        assert!(
            text.contains("MPEG-2") && text.contains("24000 Hz") && text.contains("mono"),
            "{text}"
        );
    }

    #[test]
    fn recognised_text_is_scored_by_words() {
        assert_eq!(
            score("The quick brown fox.", "the quick, brown FOX"),
            (4, 4)
        );
        assert_eq!(score("The quick brown fox.", "a quick fax"), (1, 4));
    }
}

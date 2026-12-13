//! The platform side of `grokclient::http::Connector` on a host: tokio TCP + rustls.
//!
//! With [`Trace`] the connector also reports what travels on the wire, for the live
//! verification of the protocol: the negotiated TLS parameters, the request and response
//! heads (values of credential-bearing headers are never printed) and the sizes of the TLS
//! records the server sends.

use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use embedded_io_adapters::tokio_1::FromTokio;
use grokclient::http::{Connector, Endpoint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

/// Where the `[wire]` lines go: stderr, or a file (the trace of a `grokctl live` step), each
/// line then prefixed with the seconds since the trace began.
static SINK: Mutex<Option<(std::fs::File, std::time::Instant)>> = Mutex::new(None);
/// Answers with status 401 or 403 seen so far, and whether a 429 was seen.
static REFUSED: AtomicU32 = AtomicU32::new(0);
static LIMITED: AtomicBool = AtomicBool::new(false);

/// Sends the trace to `file` from now on.
pub fn trace_to(file: std::fs::File) {
    if let Ok(mut sink) = SINK.lock() {
        *sink = Some((file, std::time::Instant::now()));
    }
}

/// Adds a line to the trace file, if there is one (for the callers' own events).
pub fn trace_note(text: &str) {
    if let Ok(mut sink) = SINK.lock() {
        if let Some((file, since)) = sink.as_mut() {
            use std::io::Write as _;
            let _ = writeln!(file, "{:9.3} {text}", since.elapsed().as_secs_f64());
        }
    }
}

fn wire_line(args: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    match SINK.lock() {
        Ok(mut sink) => match sink.as_mut() {
            Some((file, since)) => {
                let _ = writeln!(file, "{:9.3} {args}", since.elapsed().as_secs_f64());
            }
            None => eprintln!("{args}"),
        },
        Err(_) => eprintln!("{args}"),
    }
}

macro_rules! wire {
    ($($arg:tt)*) => { wire_line(format_args!($($arg)*)) };
}

/// The reason to stop talking to the service, once there is one: two answers with status 401
/// or 403, or one 429, on any connection of this process.
pub fn alarm() -> Option<&'static str> {
    if LIMITED.load(Ordering::Relaxed) {
        Some("the service answered 429 (rate limited)")
    } else if REFUSED.load(Ordering::Relaxed) >= 2 {
        Some("the service answered 401/403 twice")
    } else {
        None
    }
}

/// Counts a response status towards [`alarm`].
pub fn note_status(status: u16) {
    match status {
        401 | 403 => {
            REFUSED.fetch_add(1, Ordering::Relaxed);
        }
        429 => LIMITED.store(true, Ordering::Relaxed),
        _ => {}
    }
}

/// What the connector reports on stderr (lines starting with `[wire]`).
#[derive(Debug, Clone, Copy, Default)]
pub struct Trace {
    /// Request and response heads, with secrets and identifiers replaced by their length.
    pub heads: bool,
    /// TLS version, cipher suite, and a histogram of the server's record sizes per connection.
    pub tls: bool,
}

// ---------------------------------------------------------------------------------------------
// TLS record sizes (below TLS: the record headers are not encrypted)
// ---------------------------------------------------------------------------------------------

/// Sizes of the TLS records one connection received.
#[derive(Debug, Default, Clone)]
struct RecordStats {
    records: u64,
    bytes: u64,
    max: usize,
    /// Records of at most 1024, 4096, 8192, 16384 bytes, and larger ones.
    buckets: [u64; 5],
    /// Bytes of the header collected so far, then payload bytes left to skip.
    header: [u8; 5],
    have: usize,
    skip: usize,
}

impl RecordStats {
    fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.skip > 0 {
                let n = self.skip.min(data.len());
                self.skip -= n;
                data = &data[n..];
                continue;
            }
            self.header[self.have] = data[0];
            self.have += 1;
            data = &data[1..];
            if self.have == 5 {
                self.have = 0;
                let len = usize::from(u16::from_be_bytes([self.header[3], self.header[4]]));
                self.skip = len;
                self.records += 1;
                self.bytes += len as u64;
                self.max = self.max.max(len);
                let bucket = match len {
                    0..=1024 => 0,
                    1025..=4096 => 1,
                    4097..=8192 => 2,
                    8193..=16384 => 3,
                    _ => 4,
                };
                self.buckets[bucket] += 1;
            }
        }
    }
}

/// A TCP stream that looks at the record headers passing by.
pub struct RecordTap {
    tcp: TcpStream,
    stats: Arc<Mutex<RecordStats>>,
}

impl AsyncRead for RecordTap {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.tcp).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            if let Ok(mut stats) = self.stats.lock() {
                stats.feed(&buf.filled()[before..]);
            }
        }
        result
    }
}

impl AsyncWrite for RecordTap {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------------------------------------
// Request and response heads
// ---------------------------------------------------------------------------------------------

/// Headers whose values say nothing about the account.
const PLAIN_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-language",
    "accept-ranges",
    "access-control-allow-origin",
    "age",
    "alt-svc",
    "cache-control",
    "connect-accept-encoding",
    "connect-content-encoding",
    "connect-protocol-version",
    "connect-timeout-ms",
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "date",
    "expires",
    "grpc-accept-encoding",
    "grpc-encoding",
    "keep-alive",
    "last-modified",
    "retry-after",
    "sec-fetch-mode",
    "sec-websocket-version",
    "server",
    "strict-transport-security",
    "transfer-encoding",
    "upgrade",
    "user-agent",
    "vary",
    "via",
    "x-cache",
    "x-content-type-options",
    "x-cursor-client-app",
    "x-cursor-client-os",
    "x-cursor-client-source",
    "x-cursor-client-type",
    "x-cursor-client-version",
    "x-ghost-mode",
    "x-grok-bot-refusal",
    "x-sand-box-namespace",
];

/// Prints a head with everything that could identify the account reduced to its length.
fn print_head(direction: &str, host: &str, head: &[u8]) {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or("");
    let first = if direction == ">" {
        // "POST /path?query HTTP/1.1": RPC and auth paths are protocol constants; anything else
        // (avatar paths, queries) may hold identifiers.
        let mut parts = first.splitn(3, ' ');
        let (method, target, version) = (
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
        );
        let path = target.split('?').next().unwrap_or("");
        let known = ["/aiserver.v1.", "/agent.v1.", "/auth/", "/oauth/"]
            .iter()
            .any(|p| path.starts_with(p));
        let shown = if known {
            let query = if target.contains('?') { "?<query>" } else { "" };
            format!("{path}{query}")
        } else {
            format!("<path, {} bytes>", target.len())
        };
        format!("{method} {shown} {version}")
    } else {
        if let Some(status) = first.split(' ').nth(1).and_then(|s| s.parse::<u16>().ok()) {
            note_status(status);
        }
        first.to_owned()
    };
    wire!("[wire] {direction} {host}: {first}");
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let lower = name.to_ascii_lowercase();
        if PLAIN_HEADERS.contains(&lower.as_str()) {
            wire!("[wire] {direction}   {name}: {value}");
        } else if lower == "location" {
            // Host only: the path of a redirect may be signed.
            let host = value
                .split("://")
                .nth(1)
                .and_then(|rest| rest.split('/').next())
                .unwrap_or("<relative>");
            wire!(
                "[wire] {direction}   {name}: <host {host}, {} bytes>",
                value.len()
            );
        } else {
            wire!("[wire] {direction}   {name}: <{} bytes>", value.len());
        }
    }
}

/// Follows one connection's plaintext and prints each request and response head once.
struct HeadTap {
    host: String,
    tx: Vec<u8>,
    rx: Vec<u8>,
    tx_open: bool,
    rx_open: bool,
    /// The request under way is the token refresh: the shape of its answer is of interest.
    token_call: bool,
    /// Body bytes of the token answer still to come, and what has arrived.
    body_left: usize,
    body: Vec<u8>,
}

/// The members of the token endpoint's JSON answer: names, types and lengths, never values.
/// For the two tokens also the first bytes of a SHA-256, so that "the same token again" can be
/// told from "a new token" without showing either.
fn print_token_answer(body: &[u8]) {
    let Ok(serde_json::Value::Object(map)) = serde_json::from_slice::<serde_json::Value>(body)
    else {
        wire!(
            "[wire] <   (the token answer is not a JSON object, {} bytes)",
            body.len()
        );
        return;
    };
    for (key, value) in &map {
        let what = match value {
            serde_json::Value::String(s) if key.ends_with("oken") && key != "token_type" => {
                let digest = grokclient::session::sha256_hex(s.as_bytes());
                format!("string, {} bytes, sha256 {}…", s.len(), &digest[..8])
            }
            serde_json::Value::String(s) if s.len() <= 16 && key == "token_type" => {
                format!("string {s:?}")
            }
            serde_json::Value::String(s) => format!("string, {} bytes", s.len()),
            serde_json::Value::Number(n) => format!("number {n}"),
            serde_json::Value::Bool(b) => format!("bool {b}"),
            serde_json::Value::Null => "null".to_owned(),
            serde_json::Value::Array(a) => format!("array of {}", a.len()),
            serde_json::Value::Object(o) => format!("object with {} members", o.len()),
        };
        let key = if key.len() <= 32 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            key.as_str()
        } else {
            "<key>"
        };
        wire!("[wire] <   body member {key}: {what}");
    }
}

fn head_end(data: &[u8]) -> Option<usize> {
    data.windows(4).position(|w| w == b"\r\n\r\n")
}

impl HeadTap {
    fn new(host: &str) -> Self {
        Self {
            host: host.to_owned(),
            tx: Vec::new(),
            rx: Vec::new(),
            tx_open: true,
            rx_open: false,
            token_call: false,
            body_left: 0,
            body: Vec::new(),
        }
    }

    fn wrote(&mut self, data: &[u8]) {
        if !self.tx_open {
            return;
        }
        self.tx.extend_from_slice(data);
        if let Some(end) = head_end(&self.tx) {
            print_head(">", &self.host, &self.tx[..end]);
            self.token_call = self.tx.starts_with(b"POST /oauth/token ");
            self.tx.clear();
            self.tx_open = false;
            self.rx_open = true;
            self.rx.clear();
        } else if self.tx.len() > 64 * 1024 {
            self.tx.clear();
            self.tx_open = false;
        }
    }

    fn token_body(&mut self, data: &[u8]) {
        let n = data.len().min(self.body_left);
        self.body.extend_from_slice(&data[..n]);
        self.body_left -= n;
        if self.body_left == 0 {
            print_token_answer(&self.body);
            self.body.clear();
        }
    }

    fn read(&mut self, data: &[u8]) {
        if self.body_left > 0 {
            self.token_body(data);
            return;
        }
        if !self.rx_open {
            return;
        }
        self.rx.extend_from_slice(data);
        if let Some(end) = head_end(&self.rx) {
            print_head("<", &self.host, &self.rx[..end]);
            let informational =
                self.rx.starts_with(b"HTTP/1.1 1") && !self.rx.starts_with(b"HTTP/1.1 101");
            let length = String::from_utf8_lossy(&self.rx[..end])
                .split("\r\n")
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, v)| v.trim().parse::<usize>().ok());
            let rest = self.rx.split_off(end + 4);
            self.rx.clear();
            if informational {
                // The real head follows.
                self.read(&rest);
            } else {
                self.rx_open = false;
                self.tx_open = true;
                if std::mem::take(&mut self.token_call) {
                    self.body_left = length.filter(|n| *n <= 64 * 1024).unwrap_or(0);
                    if self.body_left > 0 {
                        self.token_body(&rest);
                    }
                }
            }
        } else if self.rx.len() > 64 * 1024 {
            self.rx.clear();
            self.rx_open = false;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The stream
// ---------------------------------------------------------------------------------------------

enum Inner {
    Plain(FromTokio<TcpStream>),
    Tls(Box<FromTokio<TlsStream<RecordTap>>>),
}

/// A stream to the server: plain TCP (for `http://` bases) or TLS.
pub struct Stream {
    inner: Inner,
    heads: Option<HeadTap>,
    records: Option<(String, Arc<Mutex<RecordStats>>)>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some((host, stats)) = &self.records {
            if let Ok(s) = stats.lock() {
                wire!(
                    "[wire] {host}: connection closed; TLS records received: {} ({} bytes), largest {} bytes; by size ≤1k/≤4k/≤8k/≤16k/larger: {}/{}/{}/{}/{}",
                    s.records, s.bytes, s.max, s.buckets[0], s.buckets[1], s.buckets[2], s.buckets[3], s.buckets[4]
                );
            }
        }
    }
}

impl embedded_io_async::ErrorType for Stream {
    type Error = std::io::Error;
}

impl embedded_io_async::Read for Stream {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, Self::Error> {
        let n = match &mut self.inner {
            Inner::Plain(s) => s.read(buf).await,
            Inner::Tls(s) => s.read(buf).await,
        }?;
        if let Some(tap) = &mut self.heads {
            tap.read(&buf[..n]);
        }
        Ok(n)
    }
}

impl embedded_io_async::Write for Stream {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, Self::Error> {
        let n = match &mut self.inner {
            Inner::Plain(s) => s.write(buf).await,
            Inner::Tls(s) => s.write(buf).await,
        }?;
        if let Some(tap) = &mut self.heads {
            tap.wrote(&buf[..n]);
        }
        Ok(n)
    }

    async fn flush(&mut self) -> Result<(), Self::Error> {
        match &mut self.inner {
            Inner::Plain(s) => s.flush().await,
            Inner::Tls(s) => s.flush().await,
        }
    }
}

/// Opens connections with tokio; TLS trusts the public web roots plus an optional extra CA
/// (the emulator's). No ALPN is offered: the protocol is HTTP/1.1 only.
pub struct TokioConnector {
    tls: tokio_rustls::TlsConnector,
    trace: Trace,
}

impl TokioConnector {
    /// `extra_ca`: a certificate in PEM or DER to trust in addition to the web roots.
    pub fn new(extra_ca: Option<&[u8]>, trace: Trace) -> Result<Self, String> {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(raw) = extra_ca {
            let der = if raw.starts_with(b"-----BEGIN") {
                pem_to_der(raw).ok_or("the CA file is not a PEM certificate")?
            } else {
                raw.to_vec()
            };
            roots
                .add(rustls::pki_types::CertificateDer::from(der))
                .map_err(|e| format!("cannot use the CA certificate: {e}"))?;
        }
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            tls: tokio_rustls::TlsConnector::from(Arc::new(config)),
            trace,
        })
    }
}

/// The first certificate of a PEM file.
fn pem_to_der(pem: &[u8]) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(pem).ok()?;
    let start = text.find("-----BEGIN CERTIFICATE-----")? + "-----BEGIN CERTIFICATE-----".len();
    let end = text[start..].find("-----END CERTIFICATE-----")? + start;
    let b64: String = text[start..end]
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    grokclient::grokpb::b64::decode(&b64)
}

impl Connector for TokioConnector {
    type Conn = Stream;
    type Error = std::io::Error;

    async fn connect(&self, endpoint: &Endpoint<'_>) -> Result<Stream, std::io::Error> {
        let tcp = TcpStream::connect((endpoint.host, endpoint.port)).await?;
        tcp.set_nodelay(true)?;
        let heads = self.trace.heads.then(|| HeadTap::new(endpoint.host));
        if !endpoint.tls {
            return Ok(Stream {
                inner: Inner::Plain(FromTokio::new(tcp)),
                heads,
                records: None,
            });
        }
        let name = rustls::pki_types::ServerName::try_from(endpoint.host.to_owned())
            .map_err(std::io::Error::other)?;
        let stats = Arc::new(Mutex::new(RecordStats::default()));
        let tap = RecordTap {
            tcp,
            stats: stats.clone(),
        };
        let tls = self.tls.connect(name, tap).await?;
        if self.trace.tls {
            let (_, session) = tls.get_ref();
            wire!(
                "[wire] {}: connected; {:?}, {:?}, ALPN {:?}",
                endpoint.host,
                session.protocol_version(),
                session.negotiated_cipher_suite().map(|s| s.suite()),
                session
                    .alpn_protocol()
                    .map(|p| String::from_utf8_lossy(p).into_owned()),
            );
        }
        Ok(Stream {
            inner: Inner::Tls(Box::new(FromTokio::new(tls))),
            heads,
            records: self.trace.tls.then(|| (endpoint.host.to_owned(), stats)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_sizes_are_counted_across_split_reads() {
        let mut stats = RecordStats::default();
        // Two records: 3 bytes and 5000 bytes, fed in awkward pieces.
        let mut wire = vec![22, 3, 3, 0, 3, 1, 2, 3];
        wire.extend_from_slice(&[23, 3, 3, 0x13, 0x88]);
        wire.extend(std::iter::repeat_n(0u8, 5000));
        for piece in wire.chunks(7) {
            stats.feed(piece);
        }
        assert_eq!((stats.records, stats.bytes, stats.max), (2, 5003, 5000));
        assert_eq!(stats.buckets, [1, 0, 1, 0, 0]);
    }

    #[test]
    fn heads_are_found_once_per_exchange() {
        let mut tap = HeadTap::new("example");
        tap.wrote(b"POST /aiserver.v1.X/Y HTTP/1.1\r\nAuthorization: Bearer abc\r\n");
        assert!(tap.tx_open);
        tap.wrote(b"\r\nbody");
        assert!(!tap.tx_open && tap.rx_open);
        tap.read(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        assert!(tap.tx_open && !tap.rx_open);
    }
}

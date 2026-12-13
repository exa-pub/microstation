//! A compact HTTP/1.1 client over a platform-supplied byte stream.
//!
//! * [`Connector`]: the one thing the platform implements — open a TLS (or plain) stream.
//! * [`HttpConn`]: one keep-alive connection with a fixed receive and transmit buffer. Requests
//!   are written with `Content-Length` or chunked bodies ([`RequestBody`]); responses are parsed
//!   incrementally and the body is exposed as a [`ByteStream`] (content-length, chunked or
//!   close-delimited). Nothing is buffered beyond the two fixed buffers.
//! * [`Pool`]: the "one connection for all unary calls" rule, with an optional transient
//!   overflow connection for the time the main one is stuck in a long transfer.
//!
//! Every network await is bounded by the connection's inactivity timeout and, if set, by the
//! call's deadline.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::fmt::{self, Write as _};
use core::ops::{Deref, DerefMut};

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::{Mutex, MutexGuard};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use embedded_io_async::{Read, Write};

use crate::error::{Error, ProtocolError, Result};
use crate::stream::ByteStream;

/// What a connection is for. Lets the platform place buffers (or pick a TLS slot) per role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnRole {
    /// The long-lived computer Watch stream.
    Watch,
    /// The keep-alive connection all unary calls share.
    Unary,
    /// A transient second unary connection, open only while the main one is busy for long.
    Overflow,
    /// The long-lived transcript watch of an open chat.
    ChatWatch,
    /// A one-off download from an arbitrary host (avatars, blobs).
    Fetch,
}

/// Where to connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint<'a> {
    pub host: &'a str,
    pub port: u16,
    /// TLS (with SNI = `host` and certificate verification) or plain TCP.
    pub tls: bool,
    pub role: ConnRole,
}

/// Opens byte streams. Implemented by the platform (TCP + TLS stack) and by tests.
pub trait Connector {
    /// The stream. Dropping it closes the connection.
    type Conn: Read + Write;
    type Error: fmt::Debug;

    async fn connect(
        &self,
        endpoint: &Endpoint<'_>,
    ) -> core::result::Result<Self::Conn, Self::Error>;
}

/// Scheme, host and port of a base URL such as `https://api2.cursor.sh`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub tls: bool,
    /// Lower-case host without brackets.
    pub host: String,
    pub port: u16,
    /// `host[:port]` as sent in the `Host` header (default port omitted).
    pub authority: String,
}

impl Origin {
    /// Parses `http(s)://host[:port]` (a trailing path is ignored).
    pub fn parse(url: &str) -> Result<Origin> {
        Ok(split_url(url)?.0)
    }

    /// `scheme://authority`, lower-case, default port removed (the base of a DPoP `htu`).
    pub fn base(&self) -> String {
        let mut out = String::from(if self.tls { "https://" } else { "http://" });
        out.push_str(&self.authority);
        out
    }

    fn default_port(tls: bool) -> u16 {
        if tls {
            443
        } else {
            80
        }
    }
}

/// Splits an absolute URL into its origin and the path with query (`/` if absent).
pub fn split_url(url: &str) -> Result<(Origin, &str)> {
    const BAD: Error = Error::Config("URL must be http(s)://host[:port][/path]");
    let (tls, rest) = if let Some(r) = strip_prefix_ci(url, "https://") {
        (true, r)
    } else if let Some(r) = strip_prefix_ci(url, "http://") {
        (false, r)
    } else {
        return Err(BAD);
    };
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(auth_end);
    if authority.contains('@') || authority.is_empty() {
        return Err(BAD);
    }
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let close = v6.find(']').ok_or(BAD)?;
        let port = match &v6[close + 1..] {
            "" => None,
            p => Some(p.strip_prefix(':').ok_or(BAD)?),
        };
        (&v6[..close], port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if host.is_empty() || host.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return Err(BAD);
    }
    let port = match port {
        Some(p) => p.parse::<u16>().map_err(|_| BAD)?,
        None => Origin::default_port(tls),
    };
    let host = host.to_ascii_lowercase();
    let mut auth = String::new();
    if host.contains(':') {
        let _ = write!(auth, "[{host}]");
    } else {
        auth.push_str(&host);
    }
    if port != Origin::default_port(tls) {
        let _ = write!(auth, ":{port}");
    }
    let path = match tail.find('#') {
        Some(i) => &tail[..i],
        None => tail,
    };
    Ok((
        Origin {
            tls,
            host,
            port,
            authority: auth,
        },
        path,
    ))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    (s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix))
    .then(|| &s[prefix.len()..])
}

/// Sizes and timeouts of one connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnConfig {
    /// Receive buffer. Must hold the largest response head; also the largest piece a body read
    /// returns.
    pub rx_buf: usize,
    /// Transmit buffer. Must hold the largest request head (about 1.7 kB with a bearer token).
    pub tx_buf: usize,
    /// A read or write that makes no progress for this long fails with [`Error::Timeout`].
    pub io_timeout: Duration,
    /// Limit for opening a connection (TCP + TLS handshake).
    pub connect_timeout: Duration,
    /// A kept-alive connection idle for longer is closed instead of reused (load balancers drop
    /// idle connections after about a minute).
    pub max_idle: Duration,
}

impl Default for ConnConfig {
    fn default() -> Self {
        Self {
            rx_buf: 4096,
            tx_buf: 4096,
            io_timeout: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(20),
            max_idle: Duration::from_secs(45),
        }
    }
}

/// HTTP request methods used by the protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// Writes request header lines into the connection's transmit buffer.
pub struct HeadWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
    overflow: bool,
}

impl HeadWriter<'_> {
    fn raw(&mut self, data: &[u8]) {
        if self.len + data.len() > self.buf.len() {
            self.overflow = true;
            return;
        }
        self.buf[self.len..self.len + data.len()].copy_from_slice(data);
        self.len += data.len();
    }

    /// Bytes that could break out of a header line are replaced by spaces.
    fn clean(&mut self, text: &str) {
        let start = self.len;
        self.raw(text.as_bytes());
        if !self.overflow {
            for b in &mut self.buf[start..self.len] {
                if *b < 0x20 || *b == 0x7f {
                    *b = b' ';
                }
            }
        }
    }

    /// Adds one header line.
    pub fn header(&mut self, name: &str, value: &str) {
        self.clean(name);
        self.raw(b": ");
        self.clean(value);
        self.raw(b"\r\n");
    }

    /// Adds one header line with a formatted value.
    pub fn header_fmt(&mut self, name: &str, value: fmt::Arguments<'_>) {
        self.clean(name);
        self.raw(b": ");
        let _ = self.write_fmt(value);
        self.raw(b"\r\n");
    }
}

impl fmt::Write for HeadWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.clean(s);
        Ok(())
    }
}

/// Receives the bytes of a request body.
pub trait BodyWrite {
    async fn write(&mut self, data: &[u8]) -> Result<()>;
}

/// A request body that writes itself, possibly in many pieces.
pub trait RequestBody {
    /// The exact length if known (sent as `Content-Length`); `None` sends the body chunked.
    fn content_length(&self) -> Option<u64>;
    /// Whether [`RequestBody::write_to`] can run a second time (needed to retry on a stale
    /// keep-alive connection).
    fn replayable(&self) -> bool {
        true
    }
    async fn write_to<W: BodyWrite>(&mut self, out: &mut W) -> Result<()>;
}

/// No body (`Content-Length: 0` on POST).
pub struct NoBody;

impl RequestBody for NoBody {
    fn content_length(&self) -> Option<u64> {
        Some(0)
    }
    async fn write_to<W: BodyWrite>(&mut self, _out: &mut W) -> Result<()> {
        Ok(())
    }
}

impl RequestBody for &[u8] {
    fn content_length(&self) -> Option<u64> {
        Some(<[u8]>::len(self) as u64)
    }
    async fn write_to<W: BodyWrite>(&mut self, out: &mut W) -> Result<()> {
        out.write(self).await
    }
}

/// Two slices sent back to back (an envelope prefix and its message, for example).
pub struct Pair<'a>(pub &'a [u8], pub &'a [u8]);

impl RequestBody for Pair<'_> {
    fn content_length(&self) -> Option<u64> {
        Some((self.0.len() + self.1.len()) as u64)
    }
    async fn write_to<W: BodyWrite>(&mut self, out: &mut W) -> Result<()> {
        out.write(self.0).await?;
        out.write(self.1).await
    }
}

/// One request, minus its body.
pub struct Request<'a> {
    pub method: Method,
    /// Path with query, starting with `/`.
    pub path: &'a str,
    /// Adds the request's own header lines. `Host`, `Content-Length` and `Transfer-Encoding`
    /// are added by the connection. May be called twice (retry on a stale connection).
    pub headers: &'a dyn Fn(&mut HeadWriter<'_>),
    /// Up to two response headers (lower-case names, `""` = unused) whose values are returned
    /// in [`ResponseHead::captured`].
    pub capture: [&'a str; 2],
}

/// `Content-Type` of a response, as far as the protocol cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentType {
    Proto,
    ConnectProto,
    Json,
    Other,
}

/// Status and the interesting headers of a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseHead {
    pub status: u16,
    pub content_type: ContentType,
    /// The body is compressed (`Content-Encoding` other than identity).
    pub encoded: bool,
    pub content_length: Option<u64>,
    /// The server's clock: the `Date` header in Unix seconds.
    pub date: Option<u64>,
    /// `Retry-After` in seconds.
    pub retry_after: Option<u32>,
    /// Values of the headers named in [`Request::capture`] (cut to 1024 bytes).
    pub captured: [Option<String>; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Chunk {
    Size,
    Data(u64),
    DataEnd,
    Trailer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyState {
    /// No response body is pending.
    Idle,
    Length(u64),
    Chunked(Chunk),
    /// Until the server closes the connection.
    Close,
}

/// Counters of one connection object, for tests and diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ConnStats {
    /// Connections opened.
    pub connects: u32,
    /// Requests sent (including retried ones).
    pub requests: u32,
}

/// One HTTP/1.1 connection to a fixed origin, reconnecting as needed.
pub struct HttpConn<'c, C: Connector> {
    connector: &'c C,
    origin: Origin,
    role: ConnRole,
    cfg: ConnConfig,
    stream: Option<C::Conn>,
    rx: Box<[u8]>,
    rx_start: usize,
    rx_end: usize,
    tx: Box<[u8]>,
    tx_len: usize,
    body: BodyState,
    keep_alive: bool,
    /// A request was started and its response head not read yet. Still set at the start of
    /// the next request if the future of the previous one was dropped half-way.
    in_flight: bool,
    deadline: Option<Instant>,
    last_used: Instant,
    generation: u32,
    stats: ConnStats,
}

impl<'c, C: Connector> HttpConn<'c, C> {
    /// A connection object with freshly allocated buffers of the configured sizes. Nothing is
    /// connected until the first request.
    pub fn new(connector: &'c C, origin: Origin, role: ConnRole, cfg: ConnConfig) -> Self {
        let rx = vec![0u8; cfg.rx_buf.max(256)].into_boxed_slice();
        let tx = vec![0u8; cfg.tx_buf.max(256)].into_boxed_slice();
        Self::with_buffers(connector, origin, role, cfg, rx, tx)
    }

    /// As [`HttpConn::new`] with buffers supplied by the caller (for explicit placement).
    pub fn with_buffers(
        connector: &'c C,
        origin: Origin,
        role: ConnRole,
        cfg: ConnConfig,
        rx: Box<[u8]>,
        tx: Box<[u8]>,
    ) -> Self {
        Self {
            connector,
            origin,
            role,
            cfg,
            stream: None,
            rx,
            rx_start: 0,
            rx_end: 0,
            tx,
            tx_len: 0,
            body: BodyState::Idle,
            keep_alive: false,
            in_flight: false,
            deadline: None,
            last_used: Instant::now(),
            generation: 0,
            stats: ConnStats::default(),
        }
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    pub fn stats(&self) -> ConnStats {
        self.stats
    }

    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// Heap held by this connection object (its two buffers).
    pub fn buffer_bytes(&self) -> usize {
        self.rx.len() + self.tx.len()
    }

    /// Closes the connection (the next request reconnects).
    pub fn close(&mut self) {
        self.stream = None;
        self.in_flight = false;
        self.body = BodyState::Idle;
        self.rx_start = 0;
        self.rx_end = 0;
        self.tx_len = 0;
    }

    /// Sets (or clears) the instant by which the current call must make all its progress.
    pub fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }

    /// Sets the deadline to `timeout` from now.
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.deadline = timeout.map(|t| Instant::now() + t);
    }

    fn op_timeout(&self) -> Result<Duration> {
        let mut t = self.cfg.io_timeout;
        if let Some(deadline) = self.deadline {
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout);
            }
            t = t.min(deadline - now);
        }
        Ok(t)
    }

    fn fail<T>(&mut self, e: Error) -> Result<T> {
        self.close();
        Err(e)
    }

    async fn open(&mut self) -> Result<()> {
        self.close();
        let timeout = self.op_timeout()?.min(self.cfg.connect_timeout);
        let endpoint = Endpoint {
            host: &self.origin.host,
            port: self.origin.port,
            tls: self.origin.tls,
            role: self.role,
        };
        match with_timeout(timeout, self.connector.connect(&endpoint)).await {
            Ok(Ok(stream)) => {
                self.stream = Some(stream);
                self.stats.connects += 1;
                self.keep_alive = true;
                Ok(())
            }
            Ok(Err(e)) => {
                log::debug!("connect to {} failed: {:?}", self.origin.authority, e);
                Err(Error::Connect)
            }
            Err(_) => Err(Error::Timeout),
        }
    }

    async fn write_raw(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let timeout = match self.op_timeout() {
                Ok(t) => t,
                Err(e) => return self.fail(e),
            };
            let Some(stream) = self.stream.as_mut() else {
                return Err(Error::Io);
            };
            match with_timeout(timeout, stream.write(data)).await {
                Ok(Ok(0)) | Ok(Err(_)) => return self.fail(Error::Io),
                Ok(Ok(n)) => data = &data[n.min(data.len())..],
                Err(_) => return self.fail(Error::Timeout),
            }
        }
        Ok(())
    }

    async fn flush_tx(&mut self) -> Result<()> {
        if self.tx_len > 0 {
            let len = core::mem::take(&mut self.tx_len);
            // The buffer is moved out for the duration of the write to satisfy the borrow rules.
            let tx = core::mem::take(&mut self.tx);
            let r = self.write_raw(&tx[..len]).await;
            self.tx = tx;
            r?;
        }
        Ok(())
    }

    async fn flush_stream(&mut self) -> Result<()> {
        self.flush_tx().await?;
        let timeout = match self.op_timeout() {
            Ok(t) => t,
            Err(e) => return self.fail(e),
        };
        let Some(stream) = self.stream.as_mut() else {
            return Err(Error::Io);
        };
        match with_timeout(timeout, stream.flush()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) => self.fail(Error::Io),
            Err(_) => self.fail(Error::Timeout),
        }
    }

    /// Buffered write of body or head bytes.
    async fn write_buffered(&mut self, data: &[u8]) -> Result<()> {
        if data.len() <= self.tx.len() - self.tx_len {
            self.tx[self.tx_len..self.tx_len + data.len()].copy_from_slice(data);
            self.tx_len += data.len();
            return Ok(());
        }
        self.flush_tx().await?;
        if data.len() >= self.tx.len() {
            // Large pieces go out directly.
            self.write_raw(data).await
        } else {
            self.tx[..data.len()].copy_from_slice(data);
            self.tx_len = data.len();
            Ok(())
        }
    }

    fn buffered(&self) -> usize {
        self.rx_end - self.rx_start
    }

    /// Reads more bytes into the receive buffer. `Ok(0)`: the peer closed the connection.
    async fn read_more(&mut self) -> Result<usize> {
        if self.rx_start == self.rx_end {
            self.rx_start = 0;
            self.rx_end = 0;
        } else if self.rx_end == self.rx.len() && self.rx_start > 0 {
            self.rx.copy_within(self.rx_start..self.rx_end, 0);
            self.rx_end -= self.rx_start;
            self.rx_start = 0;
        }
        if self.rx_end == self.rx.len() {
            // Only lines (head, chunk sizes) ever need more than the buffer holds.
            return self.fail(ProtocolError::HeadTooLarge.into());
        }
        let timeout = match self.op_timeout() {
            Ok(t) => t,
            Err(e) => return self.fail(e),
        };
        let Some(stream) = self.stream.as_mut() else {
            return Err(Error::Io);
        };
        match with_timeout(timeout, stream.read(&mut self.rx[self.rx_end..])).await {
            Ok(Ok(n)) => {
                self.rx_end = (self.rx_end + n).min(self.rx.len());
                Ok(n)
            }
            Ok(Err(_)) => self.fail(Error::Io),
            Err(_) => self.fail(Error::Timeout),
        }
    }

    fn build_head(&mut self, req: &Request<'_>, body_len: Option<u64>) -> Result<()> {
        let authority = core::mem::take(&mut self.origin.authority);
        let mut w = HeadWriter {
            buf: &mut self.tx,
            len: 0,
            overflow: false,
        };
        w.raw(match req.method {
            Method::Get => b"GET ",
            Method::Post => b"POST ",
        });
        w.clean(req.path);
        w.raw(b" HTTP/1.1\r\n");
        w.header("Host", &authority);
        (req.headers)(&mut w);
        match body_len {
            Some(0) if req.method == Method::Get => {}
            Some(n) => w.header_fmt("Content-Length", format_args!("{n}")),
            None => w.header("Transfer-Encoding", "chunked"),
        }
        w.raw(b"\r\n");
        let (len, overflow) = (w.len, w.overflow);
        self.origin.authority = authority;
        if overflow {
            return Err(Error::Config("request head exceeds the transmit buffer"));
        }
        self.tx_len = len;
        Ok(())
    }

    async fn send<B: RequestBody>(&mut self, req: &Request<'_>, body: &mut B) -> Result<()> {
        let len = body.content_length();
        self.build_head(req, len)?;
        self.stats.requests += 1;
        let mut sink = TxSink {
            conn: self,
            chunked: len.is_none(),
            remaining: len.unwrap_or(0),
        };
        body.write_to(&mut sink).await?;
        let (chunked, remaining) = (sink.chunked, sink.remaining);
        if chunked {
            self.write_buffered(b"0\r\n\r\n").await?;
        } else if remaining != 0 {
            return self.fail(Error::Config(
                "request body shorter than its announced length",
            ));
        }
        self.flush_stream().await
    }

    /// Sends a request and reads the response head. The body is then read with
    /// [`HttpConn::fill`] / [`HttpConn::consume`] (or the helpers built on them); a body left
    /// unread makes the next request open a new connection.
    ///
    /// If a kept-alive connection turns out to be dead before any byte of the response arrived
    /// and the body is replayable, the request is sent once more on a new connection.
    pub async fn request<B: RequestBody>(
        &mut self,
        req: &Request<'_>,
        body: &mut B,
    ) -> Result<ResponseHead> {
        let reusable = self.stream.is_some()
            && !self.in_flight
            && self.body == BodyState::Idle
            && self.keep_alive
            && self.buffered() == 0
            && self.last_used.elapsed() <= self.cfg.max_idle;
        if !reusable {
            self.open().await?;
        }
        let mut reused = reusable;
        self.in_flight = true;
        loop {
            let sent = self.send(req, body).await;
            let result = match sent {
                Ok(()) => self.read_head(req).await,
                Err(e) => Err(e),
            };
            match result {
                Ok(head) => {
                    self.last_used = Instant::now();
                    self.in_flight = false;
                    return Ok(head);
                }
                Err(Error::Io) if reused && body.replayable() => {
                    log::debug!(
                        "kept-alive connection to {} was stale; reconnecting",
                        self.origin.authority
                    );
                    reused = false;
                    self.open().await?;
                }
                Err(e) => return self.fail(e),
            }
        }
    }

    async fn read_head(&mut self, req: &Request<'_>) -> Result<ResponseHead> {
        loop {
            let end = loop {
                if let Some(end) = find_head_end(&self.rx[self.rx_start..self.rx_end]) {
                    break end;
                }
                if self.read_more().await? == 0 {
                    // Closed before a complete head: with nothing received at all this is the
                    // signature of a stale keep-alive connection.
                    let nothing = self.buffered() == 0;
                    self.close();
                    return Err(if nothing {
                        Error::Io
                    } else {
                        ProtocolError::Truncated.into()
                    });
                }
            };
            let start = self.rx_start;
            self.rx_start += end;
            let parsed = parse_head(&self.rx[start..start + end], req);
            let (head, framing) = match parsed {
                Ok(v) => v,
                Err(e) => return self.fail(e.into()),
            };
            if (100..200).contains(&head.status) {
                // Interim response (100 Continue): the real one follows.
                continue;
            }
            self.keep_alive = !framing.close;
            self.body = if head.status == 204 || head.status == 304 {
                BodyState::Idle
            } else if framing.chunked {
                BodyState::Chunked(Chunk::Size)
            } else if let Some(n) = head.content_length {
                if n == 0 {
                    BodyState::Idle
                } else {
                    BodyState::Length(n)
                }
            } else {
                self.keep_alive = false;
                BodyState::Close
            };
            return Ok(head);
        }
    }

    /// Takes one line (without its terminator) off the receive buffer, reading as needed.
    async fn line(&mut self) -> Result<(usize, usize)> {
        loop {
            if let Some(nl) = self.rx[self.rx_start..self.rx_end]
                .iter()
                .position(|&b| b == b'\n')
            {
                let start = self.rx_start;
                self.rx_start += nl + 1;
                let mut end = start + nl;
                if end > start && self.rx[end - 1] == b'\r' {
                    end -= 1;
                }
                return Ok((start, end));
            }
            if self.buffered() > 256 {
                return self.fail(ProtocolError::BadFraming.into());
            }
            if self.read_more().await? == 0 {
                return self.fail(ProtocolError::Truncated.into());
            }
        }
    }

    /// Makes body bytes available and returns how many of them start at `rx_start`
    /// (0: the body is complete).
    async fn prepare(&mut self) -> Result<usize> {
        loop {
            match self.body {
                BodyState::Idle => return Ok(0),
                BodyState::Length(rem) | BodyState::Chunked(Chunk::Data(rem)) if rem > 0 => {
                    if self.buffered() == 0 && self.read_more().await? == 0 {
                        return self.fail(ProtocolError::Truncated.into());
                    }
                    return Ok((self.buffered() as u64).min(rem) as usize);
                }
                BodyState::Length(_) => {
                    self.body = BodyState::Idle;
                    return Ok(0);
                }
                BodyState::Close => {
                    if self.buffered() == 0 && self.read_more().await? == 0 {
                        self.close();
                        return Ok(0);
                    }
                    return Ok(self.buffered());
                }
                BodyState::Chunked(Chunk::Size) => {
                    let (start, end) = self.line().await?;
                    let text = &self.rx[start..end];
                    let digits = text
                        .iter()
                        .position(|&b| b == b';' || b == b' ' || b == b'\t')
                        .unwrap_or(text.len());
                    let size = match parse_hex(&text[..digits]) {
                        Some(n) => n,
                        None => return self.fail(ProtocolError::BadFraming.into()),
                    };
                    self.body = BodyState::Chunked(if size == 0 {
                        Chunk::Trailer
                    } else {
                        Chunk::Data(size)
                    });
                }
                BodyState::Chunked(Chunk::Data(_)) => {
                    self.body = BodyState::Chunked(Chunk::DataEnd)
                }
                BodyState::Chunked(Chunk::DataEnd) => {
                    let (start, end) = self.line().await?;
                    if start != end {
                        return self.fail(ProtocolError::BadFraming.into());
                    }
                    self.body = BodyState::Chunked(Chunk::Size);
                }
                BodyState::Chunked(Chunk::Trailer) => {
                    let (start, end) = self.line().await?;
                    if start == end {
                        self.body = BodyState::Idle;
                        return Ok(0);
                    }
                }
            }
        }
    }

    /// The next available piece of the response body; empty at its end.
    pub async fn fill(&mut self) -> Result<&[u8]> {
        let n = self.prepare().await?;
        Ok(&self.rx[self.rx_start..self.rx_start + n])
    }

    /// Marks `n` bytes of the piece returned by the last [`HttpConn::fill`] as used.
    pub fn consume(&mut self, n: usize) {
        let n = n.min(self.buffered());
        match &mut self.body {
            BodyState::Length(rem) | BodyState::Chunked(Chunk::Data(rem)) => {
                let n = (n as u64).min(*rem);
                *rem -= n;
                self.rx_start += n as usize;
            }
            BodyState::Close => self.rx_start += n,
            _ => {}
        }
    }

    /// True once the response body was read to its end.
    pub fn body_done(&self) -> bool {
        self.body == BodyState::Idle
    }

    /// Reads the rest of the body into `out`, failing with [`Error::TooLarge`] beyond `max`
    /// bytes in total.
    pub async fn read_to_end(&mut self, out: &mut Vec<u8>, max: usize) -> Result<()> {
        loop {
            let piece = self.fill().await?;
            let n = piece.len();
            if n == 0 {
                return Ok(());
            }
            if out.len() + n > max {
                return self.fail(Error::TooLarge);
            }
            out.extend_from_slice(piece);
            self.consume(n);
        }
    }

    /// Reads and drops the rest of the body, up to `max` bytes; a longer rest closes the
    /// connection instead.
    pub async fn discard(&mut self, max: u64) -> Result<()> {
        let mut seen = 0u64;
        loop {
            let n = self.fill().await?.len();
            if n == 0 {
                return Ok(());
            }
            seen += n as u64;
            if seen > max {
                self.close();
                return Ok(());
            }
            self.consume(n);
        }
    }
}

struct TxSink<'a, 'c, C: Connector> {
    conn: &'a mut HttpConn<'c, C>,
    chunked: bool,
    remaining: u64,
}

impl<C: Connector> BodyWrite for TxSink<'_, '_, C> {
    async fn write(&mut self, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if self.chunked {
            let mut head = [0u8; 18];
            let n = write_hex(&mut head, data.len() as u64);
            head[n] = b'\r';
            head[n + 1] = b'\n';
            self.conn.write_buffered(&head[..n + 2]).await?;
            self.conn.write_buffered(data).await?;
            self.conn.write_buffered(b"\r\n").await
        } else {
            if data.len() as u64 > self.remaining {
                return self.conn.fail(Error::Config(
                    "request body longer than its announced length",
                ));
            }
            self.remaining -= data.len() as u64;
            self.conn.write_buffered(data).await
        }
    }
}

impl<C: Connector> ByteStream for HttpConn<'_, C> {
    async fn fill(&mut self) -> Result<&[u8]> {
        HttpConn::fill(self).await
    }

    fn consume(&mut self, n: usize) {
        HttpConn::consume(self, n);
    }
}

fn write_hex(out: &mut [u8], mut n: u64) -> usize {
    let mut tmp = [0u8; 16];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b"0123456789abcdef"[(n & 15) as usize];
        n >>= 4;
        if n == 0 {
            break;
        }
    }
    let len = tmp.len() - i;
    out[..len].copy_from_slice(&tmp[i..]);
    len
}

fn parse_hex(text: &[u8]) -> Option<u64> {
    if text.is_empty() || text.len() > 16 {
        return None;
    }
    let mut n = 0u64;
    for &b in text {
        let v = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        n = (n << 4) | u64::from(v);
    }
    Some(n)
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    let mut i = 0;
    while let Some(nl) = buf[i..].iter().position(|&b| b == b'\n') {
        let at = i + nl;
        match buf.get(at + 1) {
            Some(b'\n') => return Some(at + 2),
            Some(b'\r') if buf.get(at + 2) == Some(&b'\n') => return Some(at + 3),
            _ => i = at + 1,
        }
    }
    None
}

struct Framing {
    chunked: bool,
    close: bool,
}

fn trim(mut s: &[u8]) -> &[u8] {
    while let [b' ' | b'\t' | b'\r', rest @ ..] = s {
        s = rest;
    }
    while let [rest @ .., b' ' | b'\t' | b'\r'] = s {
        s = rest;
    }
    s
}

fn contains_token(value: &[u8], token: &[u8]) -> bool {
    value
        .split(|&b| b == b',')
        .any(|part| trim(part).eq_ignore_ascii_case(token))
}

fn parse_head(
    head: &[u8],
    req: &Request<'_>,
) -> core::result::Result<(ResponseHead, Framing), ProtocolError> {
    let mut lines = head.split(|&b| b == b'\n');
    let status_line = trim(lines.next().ok_or(ProtocolError::BadHead)?);
    // "HTTP/1.1 200 OK"
    if status_line.len() < 12 || !status_line.starts_with(b"HTTP/1.") || status_line[8] != b' ' {
        return Err(ProtocolError::BadHead);
    }
    let http10 = status_line[7] == b'0';
    let code = &status_line[9..12];
    if !code.iter().all(u8::is_ascii_digit) || status_line.get(12).is_some_and(|&b| b != b' ') {
        return Err(ProtocolError::BadHead);
    }
    let status = code.iter().fold(0u16, |n, &d| n * 10 + u16::from(d - b'0'));
    let mut out = ResponseHead {
        status,
        content_type: ContentType::Other,
        encoded: false,
        content_length: None,
        date: None,
        retry_after: None,
        captured: [None, None],
    };
    let mut framing = Framing {
        chunked: false,
        close: http10,
    };
    for line in lines {
        let line = trim(line);
        if line.is_empty() {
            continue;
        }
        let colon = line
            .iter()
            .position(|&b| b == b':')
            .ok_or(ProtocolError::BadHead)?;
        let (name, value) = (trim(&line[..colon]), trim(&line[colon + 1..]));
        if name.is_empty() {
            return Err(ProtocolError::BadHead);
        }
        let is = |n: &str| name.eq_ignore_ascii_case(n.as_bytes());
        if is("content-length") {
            let text = core::str::from_utf8(value).map_err(|_| ProtocolError::BadFraming)?;
            let n = text.parse::<u64>().map_err(|_| ProtocolError::BadFraming)?;
            if out.content_length.is_some_and(|have| have != n) {
                return Err(ProtocolError::BadFraming);
            }
            out.content_length = Some(n);
        } else if is("transfer-encoding") {
            if contains_token(value, b"chunked") {
                framing.chunked = true;
            } else if !value.eq_ignore_ascii_case(b"identity") {
                return Err(ProtocolError::BadFraming);
            }
        } else if is("connection") {
            if contains_token(value, b"close") {
                framing.close = true;
            } else if contains_token(value, b"keep-alive") {
                framing.close = false;
            }
        } else if is("content-type") {
            let main = trim(value.split(|&b| b == b';').next().unwrap_or(value));
            out.content_type = if main.eq_ignore_ascii_case(b"application/proto") {
                ContentType::Proto
            } else if main.eq_ignore_ascii_case(b"application/connect+proto") {
                ContentType::ConnectProto
            } else if main.eq_ignore_ascii_case(b"application/json") {
                ContentType::Json
            } else {
                ContentType::Other
            };
        } else if is("content-encoding") {
            out.encoded = !value.is_empty() && !value.eq_ignore_ascii_case(b"identity");
        } else if is("date") {
            out.date = core::str::from_utf8(value)
                .ok()
                .and_then(crate::time::parse_http_date);
        } else if is("retry-after") {
            out.retry_after = core::str::from_utf8(value)
                .ok()
                .and_then(|v| v.parse::<u32>().ok());
        }
        for (slot, want) in out.captured.iter_mut().zip(req.capture) {
            if !want.is_empty() && is(want) {
                let cut = &value[..value.len().min(1024)];
                *slot = Some(String::from_utf8_lossy(cut).into_owned());
            }
        }
    }
    if framing.chunked {
        out.content_length = None;
    }
    Ok((out, framing))
}

// ---------------------------------------------------------------------------------------------
// The unary connection pool
// ---------------------------------------------------------------------------------------------

/// The connections unary calls run on: one kept-alive main connection on which calls are
/// strictly serialised, plus (optionally) one transient overflow connection that is opened only
/// when a call has waited for the main one longer than `overflow_after` (a multi-megabyte
/// upload arriving in a Poll response would otherwise starve keep-alives and the UI's calls for
/// a minute). The overflow connection and its buffers are dropped as soon as the main one is
/// free again.
pub struct Pool<'c, C: Connector> {
    connector: &'c C,
    origin: Origin,
    cfg: ConnConfig,
    overflow_after: Option<Duration>,
    main: Mutex<NoopRawMutex, HttpConn<'c, C>>,
    overflow: Mutex<NoopRawMutex, Option<HttpConn<'c, C>>>,
    generation: Cell<u32>,
}

/// Exclusive use of one pooled connection for one call.
pub struct Lease<'p, 'c, C: Connector> {
    pool: &'p Pool<'c, C>,
    main: Option<MutexGuard<'p, NoopRawMutex, HttpConn<'c, C>>>,
    overflow: Option<MutexGuard<'p, NoopRawMutex, Option<HttpConn<'c, C>>>>,
}

impl<'c, C: Connector> Pool<'c, C> {
    pub fn new(
        connector: &'c C,
        origin: Origin,
        cfg: ConnConfig,
        overflow_after: Option<Duration>,
    ) -> Self {
        let main = HttpConn::new(connector, origin.clone(), ConnRole::Unary, cfg);
        Self {
            connector,
            origin,
            cfg,
            overflow_after,
            main: Mutex::new(main),
            overflow: Mutex::new(None),
            generation: Cell::new(0),
        }
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    pub fn connector(&self) -> &'c C {
        self.connector
    }

    pub fn conn_config(&self) -> ConnConfig {
        self.cfg
    }

    /// Marks every pooled connection as suspect (the network probably changed): each is closed
    /// before its next use.
    pub fn reset(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    /// Waits for a connection. Calls are served by the main connection in arrival order; a
    /// caller that has waited `overflow_after` may take the overflow connection instead.
    pub async fn acquire(&self) -> Lease<'_, 'c, C> {
        let generation = self.generation.get();
        let lease = match self.overflow_after {
            None => Lease {
                pool: self,
                main: Some(self.main.lock().await),
                overflow: None,
            },
            Some(after) => {
                let patient = async {
                    Timer::after(after).await;
                    self.overflow.lock().await
                };
                match embassy_futures::select::select(self.main.lock(), patient).await {
                    embassy_futures::select::Either::First(main) => Lease {
                        pool: self,
                        main: Some(main),
                        overflow: None,
                    },
                    embassy_futures::select::Either::Second(mut overflow) => {
                        if overflow.is_none() {
                            *overflow = Some(HttpConn::new(
                                self.connector,
                                self.origin.clone(),
                                ConnRole::Overflow,
                                self.cfg,
                            ));
                        }
                        Lease {
                            pool: self,
                            main: None,
                            overflow: Some(overflow),
                        }
                    }
                }
            }
        };
        let mut lease = lease;
        let conn: &mut HttpConn<'c, C> = &mut lease;
        if conn.generation != generation {
            conn.close();
            conn.generation = generation;
        }
        conn.set_deadline(None);
        lease
    }

    /// Statistics of the main connection, if it is not in use right now.
    pub fn main_stats(&self) -> Option<ConnStats> {
        self.main.try_lock().ok().map(|c| c.stats())
    }

    /// Whether the overflow connection currently exists (diagnostics).
    pub fn overflow_open(&self) -> bool {
        self.overflow
            .try_lock()
            .map(|o| o.is_some())
            .unwrap_or(true)
    }

    /// Closes the kept-alive main connection if it is idle (before a long sleep, for example).
    pub fn close_idle(&self) {
        if let Ok(mut main) = self.main.try_lock() {
            main.close();
        }
    }
}

impl<'c, C: Connector> Lease<'_, 'c, C> {
    /// True if this call runs on the transient overflow connection.
    pub fn is_overflow(&self) -> bool {
        self.main.is_none()
    }
}

impl<'c, C: Connector> Deref for Lease<'_, 'c, C> {
    type Target = HttpConn<'c, C>;

    fn deref(&self) -> &Self::Target {
        match (&self.main, &self.overflow) {
            (Some(main), _) => main,
            (None, Some(overflow)) => match overflow.as_ref() {
                Some(conn) => conn,
                None => unreachable!("overflow lease without a connection"),
            },
            (None, None) => unreachable!("empty lease"),
        }
    }
}

impl<'c, C: Connector> DerefMut for Lease<'_, 'c, C> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match (&mut self.main, &mut self.overflow) {
            (Some(main), _) => main,
            (None, Some(overflow)) => match overflow.as_mut() {
                Some(conn) => conn,
                None => unreachable!("overflow lease without a connection"),
            },
            (None, None) => unreachable!("empty lease"),
        }
    }
}

impl<C: Connector> Drop for Lease<'_, '_, C> {
    fn drop(&mut self) {
        // The overflow connection (and its buffers) lives only while the main one is busy.
        match self.overflow.as_mut() {
            Some(overflow) => {
                if self.pool.main.try_lock().is_ok() {
                    **overflow = None;
                }
            }
            // The main connection is being released: an idle overflow connection goes too.
            None => {
                if let Ok(mut overflow) = self.pool.overflow.try_lock() {
                    *overflow = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{block_on, MockConnector, Script};
    use alloc::format;
    use alloc::string::ToString;

    fn get<'a>(path: &'a str, headers: &'a dyn Fn(&mut HeadWriter<'_>)) -> Request<'a> {
        Request {
            method: Method::Get,
            path,
            headers,
            capture: ["", ""],
        }
    }

    fn origin() -> Origin {
        Origin::parse("http://example.test:8080").unwrap()
    }

    async fn body_of<C: Connector>(conn: &mut HttpConn<'_, C>) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        conn.read_to_end(&mut out, 1 << 20).await?;
        Ok(out)
    }

    #[test]
    fn urls() {
        let (o, path) = split_url("HTTPS://Api2.Cursor.SH/auth/poll?x=1#frag").unwrap();
        assert_eq!(
            (o.tls, o.host.as_str(), o.port, o.authority.as_str(), path),
            (
                true,
                "api2.cursor.sh",
                443,
                "api2.cursor.sh",
                "/auth/poll?x=1"
            )
        );
        assert_eq!(o.base(), "https://api2.cursor.sh");
        let (o, path) = split_url("http://127.0.0.1:8080").unwrap();
        assert_eq!(
            (o.tls, o.port, o.authority.as_str(), path),
            (false, 8080, "127.0.0.1:8080", "")
        );
        let (o, _) = split_url("https://[::1]:8443/x").unwrap();
        assert_eq!(
            (o.host.as_str(), o.port, o.authority.as_str()),
            ("::1", 8443, "[::1]:8443")
        );
        assert_eq!(split_url("http://h:80/").unwrap().0.authority, "h");
        for bad in [
            "",
            "ftp://x",
            "https://",
            "https://user@host/",
            "http://h:99999",
            "http://[::1",
            "http://a b/",
        ] {
            assert!(split_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn content_length_chunked_and_close_bodies() {
        let script = Script::new(&[
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nDate: Sun, 06 Nov 1994 08:49:37 GMT\r\nContent-Type: application/proto\r\n\r\nhello",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Thing: abc\r\n\r\n3\r\nfoo\r\n4;ext=1\r\nbar!\r\n0\r\nTrailer: x\r\n\r\n",
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 404 Not Found\r\nContent-Type: application/json; charset=utf-8\r\nRetry-After: 7\r\n\r\nuntil close",
        ]);
        for piece in [1usize, 2, 3, 5, 17, 4096] {
            let connector = MockConnector::new(script.clone(), piece);
            block_on(async {
                let mut conn =
                    HttpConn::new(&connector, origin(), ConnRole::Unary, ConnConfig::default());
                let none = |_: &mut HeadWriter<'_>| {};
                let head = conn.request(&get("/a", &none), &mut NoBody).await.unwrap();
                assert_eq!(
                    (
                        head.status,
                        head.content_type,
                        head.content_length,
                        head.date
                    ),
                    (200, ContentType::Proto, Some(5), Some(784_111_777))
                );
                assert_eq!(body_of(&mut conn).await.unwrap(), b"hello");

                let req = Request {
                    method: Method::Post,
                    path: "/b",
                    headers: &none,
                    capture: ["x-thing", "x-none"],
                };
                let head = conn.request(&req, &mut &b"body"[..]).await.unwrap();
                assert_eq!(head.captured, [Some("abc".to_string()), None]);
                assert_eq!(body_of(&mut conn).await.unwrap(), b"foobar!");
                assert!(conn.body_done());

                let head = conn.request(&get("/c", &none), &mut NoBody).await.unwrap();
                assert_eq!(
                    (head.status, head.content_type, head.retry_after),
                    (404, ContentType::Json, Some(7))
                );
                assert_eq!(body_of(&mut conn).await.unwrap(), b"until close");
                assert!(!conn.is_connected());
                // All three on one connection.
                assert_eq!(
                    conn.stats(),
                    ConnStats {
                        connects: 1,
                        requests: 3
                    }
                );
            });
            let sent = connector.sent(0);
            let text = String::from_utf8_lossy(&sent);
            assert!(text.starts_with("GET /a HTTP/1.1\r\nHost: example.test:8080\r\n\r\nPOST /b HTTP/1.1\r\nHost: example.test:8080\r\nContent-Length: 4\r\n\r\nbodyGET /c"), "{text}");
        }
    }

    struct Chunky(u8);

    impl RequestBody for Chunky {
        fn content_length(&self) -> Option<u64> {
            None
        }
        async fn write_to<W: BodyWrite>(&mut self, out: &mut W) -> Result<()> {
            for i in 0..self.0 {
                out.write(format!("part{i}").as_bytes()).await?;
            }
            out.write(&[b'z'; 5000]).await
        }
    }

    #[test]
    fn chunked_request_body_and_header_sanitising() {
        let connector = MockConnector::new(Script::new(&[b"HTTP/1.1 204 No Content\r\n\r\n"]), 64);
        block_on(async {
            let mut conn = HttpConn::new(
                &connector,
                origin(),
                ConnRole::Unary,
                ConnConfig {
                    tx_buf: 512,
                    ..ConnConfig::default()
                },
            );
            let headers = |h: &mut HeadWriter<'_>| {
                h.header("X-Evil", "a\r\nInjected: 1");
                h.header_fmt("X-Num", format_args!("{}", 42));
            };
            let req = Request {
                method: Method::Post,
                path: "/up",
                headers: &headers,
                capture: ["", ""],
            };
            let head = conn.request(&req, &mut Chunky(2)).await.unwrap();
            assert_eq!(head.status, 204);
            assert!(conn.body_done());
        });
        let sent = connector.sent(0);
        let text = String::from_utf8_lossy(&sent);
        assert!(text.contains("X-Evil: a  Injected: 1\r\nX-Num: 42\r\nTransfer-Encoding: chunked\r\n\r\n5\r\npart0\r\n5\r\npart1\r\n1388\r\nzzzz"), "{text}");
        assert!(text.ends_with("zzz\r\n0\r\n\r\n"));
    }

    #[test]
    fn stale_keepalive_connection_is_retried_once() {
        // First connection: one response, then the server goes away without a word.
        let script = Script::per_connection(&[
            &[b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\na"],
            &[b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nb"],
        ]);
        let connector = MockConnector::new(script, 100);
        block_on(async {
            let mut conn =
                HttpConn::new(&connector, origin(), ConnRole::Unary, ConnConfig::default());
            let none = |_: &mut HeadWriter<'_>| {};
            conn.request(&get("/1", &none), &mut NoBody).await.unwrap();
            assert_eq!(body_of(&mut conn).await.unwrap(), b"a");
            conn.request(&get("/2", &none), &mut NoBody).await.unwrap();
            assert_eq!(body_of(&mut conn).await.unwrap(), b"b");
            assert_eq!(
                conn.stats(),
                ConnStats {
                    connects: 2,
                    requests: 3
                }
            );
            // Nothing left to serve a third connection.
            assert_eq!(
                conn.request(&get("/3", &none), &mut NoBody)
                    .await
                    .unwrap_err(),
                Error::Connect
            );
        });
    }

    #[test]
    fn unread_body_forces_a_new_connection() {
        let script = Script::per_connection(&[
            &[b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789"],
            &[b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n"],
        ]);
        let connector = MockConnector::new(script, 100);
        block_on(async {
            let mut conn =
                HttpConn::new(&connector, origin(), ConnRole::Unary, ConnConfig::default());
            let none = |_: &mut HeadWriter<'_>| {};
            conn.request(&get("/1", &none), &mut NoBody).await.unwrap();
            let n = conn.fill().await.unwrap().len();
            assert!(n > 0);
            conn.request(&get("/2", &none), &mut NoBody).await.unwrap();
            assert_eq!(conn.stats().connects, 2);
        });
    }

    #[test]
    fn a_request_dropped_half_way_poisons_the_connection() {
        // The first connection never answers; the caller gives up (drops the future). The
        // next request must not read the late answer of the first one.
        let script =
            Script::per_connection(&[&[b""], &[b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"]]);
        let connector = MockConnector::new(script, 100);
        block_on(async {
            let mut conn =
                HttpConn::new(&connector, origin(), ConnRole::Unary, ConnConfig::default());
            let none = |_: &mut HeadWriter<'_>| {};
            {
                let req = get("/slow", &none);
                let mut body = NoBody;
                let pending = conn.request(&req, &mut body);
                assert!(with_timeout(Duration::from_millis(30), pending)
                    .await
                    .is_err());
            }
            assert!(conn.is_connected());
            conn.request(&get("/next", &none), &mut NoBody)
                .await
                .unwrap();
            assert_eq!(body_of(&mut conn).await.unwrap(), b"ok");
            assert_eq!(conn.stats().connects, 2);
        });
    }

    #[test]
    fn malformed_responses_are_errors() {
        let cases: [(&[u8], Error); 8] = [
            (b"garbage\r\n\r\n", ProtocolError::BadHead.into()),
            (b"HTTP/1.1 2x0 OK\r\n\r\n", ProtocolError::BadHead.into()),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: nope\r\n\r\n",
                ProtocolError::BadFraming.into(),
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n",
                ProtocolError::BadFraming.into(),
            ),
            (
                b"HTTP/1.1 200 OK\r\nno colon here\r\n\r\n",
                ProtocolError::BadHead.into(),
            ),
            (
                b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort",
                ProtocolError::Truncated.into(),
            ),
            (
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
                ProtocolError::BadFraming.into(),
            ),
            (
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXX\r\n",
                ProtocolError::BadFraming.into(),
            ),
        ];
        for (wire, want) in cases {
            let connector = MockConnector::new(Script::new(&[wire]), 7);
            let got = block_on(async {
                let mut conn =
                    HttpConn::new(&connector, origin(), ConnRole::Unary, ConnConfig::default());
                let none = |_: &mut HeadWriter<'_>| {};
                conn.request(&get("/", &none), &mut NoBody).await?;
                body_of(&mut conn).await
            });
            assert_eq!(got.unwrap_err(), want, "{}", String::from_utf8_lossy(wire));
        }
        // A head larger than the receive buffer.
        let big = format!("HTTP/1.1 200 OK\r\nX-Pad: {}\r\n\r\n", "x".repeat(600));
        let connector = MockConnector::new(Script::new(&[big.as_bytes()]), 50);
        let got = block_on(async {
            let mut conn = HttpConn::new(
                &connector,
                origin(),
                ConnRole::Unary,
                ConnConfig {
                    rx_buf: 256,
                    ..ConnConfig::default()
                },
            );
            let none = |_: &mut HeadWriter<'_>| {};
            conn.request(&get("/", &none), &mut NoBody).await
        });
        assert_eq!(got.unwrap_err(), ProtocolError::HeadTooLarge.into());
    }

    #[test]
    fn timeouts_and_deadlines() {
        // The server accepts the request and never answers.
        let connector = MockConnector::new(Script::silent(), 10);
        block_on(async {
            let cfg = ConnConfig {
                io_timeout: Duration::from_millis(40),
                ..ConnConfig::default()
            };
            let mut conn = HttpConn::new(&connector, origin(), ConnRole::Unary, cfg);
            let none = |_: &mut HeadWriter<'_>| {};
            let t0 = Instant::now();
            assert_eq!(
                conn.request(&get("/", &none), &mut NoBody)
                    .await
                    .unwrap_err(),
                Error::Timeout
            );
            assert!(t0.elapsed() < Duration::from_millis(1000));
            assert!(!conn.is_connected());
            conn.set_timeout(Some(Duration::from_millis(0)));
            assert_eq!(
                conn.request(&get("/", &none), &mut NoBody)
                    .await
                    .unwrap_err(),
                Error::Timeout
            );
        });
    }

    #[test]
    fn pool_overflow_opens_only_while_main_is_busy() {
        let script = Script::per_connection(&[
            &[b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\na"],
            &[b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\nb"],
        ]);
        let connector = MockConnector::new(script, 100);
        block_on(async {
            let pool = Pool::new(
                &connector,
                origin(),
                ConnConfig::default(),
                Some(Duration::from_millis(30)),
            );
            let none = |_: &mut HeadWriter<'_>| {};
            let mut first = pool.acquire().await;
            assert!(!first.is_overflow());
            first.request(&get("/1", &none), &mut NoBody).await.unwrap();
            // Main is held: a second caller gets the overflow connection after the grace time.
            {
                let mut second = pool.acquire().await;
                assert!(second.is_overflow());
                second
                    .request(&get("/2", &none), &mut NoBody)
                    .await
                    .unwrap();
                assert_eq!(body_of(&mut second).await.unwrap(), b"b");
            }
            // Main is still busy, so the overflow connection is kept for the next call.
            assert!(pool.overflow_open());
            drop(first);
            assert!(
                !pool.overflow_open(),
                "released together with the main connection"
            );
            drop(pool.acquire().await);
            let again = pool.acquire().await;
            assert!(!again.is_overflow());
            drop(again);
            // Once a lease on the overflow connection ends while main is free, it is dropped.
            let held = pool.acquire().await;
            let over = pool.acquire().await;
            assert!(over.is_overflow());
            drop(held);
            drop(over);
            assert!(!pool.overflow_open());
        });
    }
}

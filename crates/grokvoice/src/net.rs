//! What the crate needs from its environment: a way to open byte streams, the current request
//! headers of the signed-in user, randomness and wall-clock time. The firmware (`crates/station`)
//! adapts its TLS stack and `grokclient` to these traits; host tests use tokio + rustls.

use embedded_io_async::{ErrorKind, Read, Write};

/// Where to connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target<'a> {
    pub host: &'a str,
    pub port: u16,
    /// `false` only for plain-TCP bring-up against the emulator; production is always TLS.
    pub tls: bool,
    /// ALPN protocols to offer. Empty: send no ALPN extension (HTTP/1.1 and WebSocket; the
    /// backend selects `h2` if it is offered, spec §2.2).
    pub alpn: &'a [&'a str],
}

/// Opens (TLS) byte streams.
///
/// Requirements on the returned stream:
/// * `read` must be **cancel-safe**: a `read` future that is dropped before it completes must
///   not have consumed data. The sessions of this crate are driven by `select(next_event, …)`
///   in the embedder and drop pending reads all the time. (embassy-net sockets and the usual
///   TLS wrappers satisfy this: their state lives in the socket/session object.)
/// * `read` returning `Ok(0)` means the peer closed the connection.
/// * `flush` pushes buffered bytes to the network; the crate calls it after every message.
/// * [`RxOffload`]: optional (its methods have defaults) — a call hands its receive side to
///   the stream's platform where that can run it where the data arrives.
#[allow(async_fn_in_trait)]
pub trait Connector {
    type Stream: Read + Write + RxOffload;
    type Error: core::fmt::Debug;

    async fn connect(&mut self, target: &Target<'_>) -> Result<Self::Stream, Self::Error>;
}

impl<C: Connector> Connector for &mut C {
    type Stream = C::Stream;
    type Error = C::Error;

    async fn connect(&mut self, target: &Target<'_>) -> Result<Self::Stream, Self::Error> {
        (**self).connect(target).await
    }
}

/// The headers that authenticate a user RPC (protocol spec §2.5, profile B).
pub trait AuthProvider {
    /// Calls `emit(name, value)` for every header of a user RPC **except** `host`,
    /// `content-type`, `content-length`/`transfer-encoding` and `connect-protocol-version`
    /// (the transport adds those): `user-agent`, the `x-cursor-client-*` set,
    /// `x-sand-box-namespace`, `authorization: Bearer <access token>`, `x-cursor-checksum`,
    /// `x-ghost-mode`, a fresh `x-request-id`, and `x-cursor-team-id` if a team is selected.
    ///
    /// Called once per request, so per-request values (request id, checksum time bucket) are
    /// fresh. Names may be in any case.
    ///
    /// The provider hands out the *current* access token. When a call fails with
    /// `unauthenticated` this crate reports it and the embedder refreshes (through
    /// `grokclient`) and retries.
    fn request_headers(&mut self, emit: &mut dyn FnMut(&str, &str));
}

impl<A: AuthProvider + ?Sized> AuthProvider for &mut A {
    fn request_headers(&mut self, emit: &mut dyn FnMut(&str, &str)) {
        (**self).request_headers(emit)
    }
}

/// Random bytes (WebSocket key and frame masks). Need not be cryptographic for the protocol to
/// work, but the hardware RNG is the right source on the device.
pub trait Rng {
    fn fill(&mut self, buf: &mut [u8]);
}

impl<R: Rng + ?Sized> Rng for &mut R {
    fn fill(&mut self, buf: &mut [u8]) {
        (**self).fill(buf)
    }
}

/// Wall-clock time (expiry of the minted voice secret).
pub trait Clock {
    /// Unix time in milliseconds; 0 if the device has no idea yet.
    fn unix_millis(&self) -> u64;
}

impl<C: Clock + ?Sized> Clock for &C {
    fn unix_millis(&self) -> u64 {
        (**self).unix_millis()
    }
}

/// A parsed `scheme://host[:port][/path?query]` URL (`https`, `http`, `wss`, `ws`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Url<'a> {
    pub tls: bool,
    pub host: &'a str,
    pub port: u16,
    /// `host` or `host:port` as written (the `Host` header / `:authority`).
    pub authority: &'a str,
    /// Path with query, at least `/`.
    pub path: &'a str,
}

impl<'a> Url<'a> {
    pub fn parse(url: &'a str) -> Option<Self> {
        let (scheme, rest) = url.split_once("://")?;
        let tls = match scheme {
            "https" | "wss" => true,
            "http" | "ws" => false,
            _ => return None,
        };
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], &rest[i..]),
            // "host?query" has an empty path; keep it simple and refuse it.
            Some(_) => return None,
            None => (rest, "/"),
        };
        if authority.is_empty() || authority.contains('@') {
            return None;
        }
        let default_port = if tls { 443 } else { 80 };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, after) = v6.split_once(']')?;
            let port = match after.strip_prefix(':') {
                Some(p) => p.parse().ok()?,
                None if after.is_empty() => default_port,
                None => return None,
            };
            (h, port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h, p.parse().ok()?),
                None => (authority, default_port),
            }
        };
        if host.is_empty() {
            return None;
        }
        Some(Self {
            tls,
            host,
            port,
            authority,
            path,
        })
    }

    pub fn target(&self, alpn: &'a [&'a str]) -> Target<'a> {
        Target {
            host: self.host,
            port: self.port,
            tls: self.tls,
            alpn,
        }
    }
}

/// A receiver of a stream's bytes that runs where they arrive (see [`RxOffload`]).
pub trait PlainRx {
    /// The next received bytes, in order; they may be changed in place. Returns how many were
    /// taken: fewer than `data.len()` means "full for now", and the rest is offered again later.
    fn feed(&mut self, data: &mut [u8]) -> usize;
    /// The stream has ended: `false` the peer closed it, `true` it failed.
    fn end(&mut self, failed: bool);

    /// How many more bytes it can take soon without being full (a call: the playout's room).
    /// The platform may offer the sender no more than that (the TCP window), so that nothing
    /// is in flight that could only wait in the radio's buffers.
    fn room(&mut self) -> usize {
        usize::MAX
    }
}

/// A stream whose receive side can be handed to a receiver that runs where the data arrives
/// — on the station, the TLS records of a call opened in the radio's frames on the second core
/// and parsed there, so that a frame is given back within a millisecond of its arrival. Every
/// method has a default: a stream that cannot simply says so.
#[allow(unsafe_code)]
pub trait RxOffload {
    /// Hands the receive side to `job`: from now on everything this stream receives goes to
    /// `job` (possibly on another core), and `read` is not called any more. `Err(job)`: this
    /// stream cannot.
    ///
    /// # Safety
    ///
    /// `job` may be used until [`RxOffload::take_back`] has returned (or the stream is dropped),
    /// possibly from another core: everything it refers to must stay valid and usable from
    /// there until then, and the caller must not leak the stream.
    unsafe fn offload<J: PlainRx + Send>(&mut self, job: J) -> Result<(), J> {
        Err(job)
    }

    /// Ends an offload: waits until the receiver has let go of the job, and drops it.
    fn take_back(&mut self) {}
}

#[allow(unsafe_code)]
impl<T: RxOffload> RxOffload for &mut T {
    unsafe fn offload<J: PlainRx + Send>(&mut self, job: J) -> Result<(), J> {
        // SAFETY: the caller's
        unsafe { (**self).offload(job) }
    }

    fn take_back(&mut self) {
        (**self).take_back()
    }
}

/// A fixed-capacity receive buffer (caller-supplied storage) with a read window, filled from a
/// stream.
pub struct RxBuf<'b> {
    buf: &'b mut [u8],
    start: usize,
    end: usize,
}

impl<'b> RxBuf<'b> {
    pub fn new(buf: &'b mut [u8]) -> Self {
        Self {
            buf,
            start: 0,
            end: 0,
        }
    }

    pub fn data(&self) -> &[u8] {
        &self.buf[self.start..self.end]
    }

    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.buf[self.start..self.end]
    }

    pub fn len(&self) -> usize {
        self.end - self.start
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    pub fn consume(&mut self, n: usize) {
        debug_assert!(n <= self.len());
        self.start += n;
        if self.start == self.end {
            self.start = 0;
            self.end = 0;
        }
    }

    pub fn clear(&mut self) {
        self.start = 0;
        self.end = 0;
    }

    /// Puts bytes in front of the next read (leftovers of an earlier parser).
    pub fn preload(&mut self, bytes: &[u8]) -> bool {
        self.compact();
        if bytes.len() > self.buf.len() - self.end {
            return false;
        }
        self.buf[self.end..self.end + bytes.len()].copy_from_slice(bytes);
        self.end += bytes.len();
        true
    }

    fn compact(&mut self) {
        if self.start > 0 {
            self.buf.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
    }

    /// `true` if no more bytes fit even after compaction.
    pub fn is_full(&self) -> bool {
        self.len() == self.buf.len()
    }

    /// One `read` into the free space. `Ok(0)`: the peer closed (or the buffer is full, which
    /// callers rule out first). Cancel-safe if the stream's `read` is.
    pub async fn fill<R: Read>(&mut self, stream: &mut R) -> Result<usize, ErrorKind> {
        if self.end == self.buf.len() {
            self.compact();
        }
        let n = stream
            .read(&mut self.buf[self.end..])
            .await
            .map_err(|e| embedded_io_async::Error::kind(&e))?;
        self.end += n;
        Ok(n)
    }
}

/// A staging buffer for everything that is sent (caller-supplied storage).
///
/// Messages are appended whole and written out by [`TxBuf::drain`], which keeps a cursor in
/// the buffer instead of in its future. If a `drain` future is dropped in the middle (the
/// sessions are driven by `select`), the next `drain` calls `write` again with the very same
/// bytes. That is correct for sockets whose `write` is cancel-safe and for TLS stacks with
/// mbedTLS semantics ("call again with the same arguments").
pub struct TxBuf<'b> {
    buf: &'b mut [u8],
    /// Start of the bytes not yet written.
    start: usize,
    /// End of the slice handed to `write` (frozen while a write is in flight).
    mid: usize,
    /// End of the staged bytes.
    end: usize,
    needs_flush: bool,
    /// A message is being built in the spare area: the offsets must not move.
    pinned: bool,
}

impl<'b> TxBuf<'b> {
    pub fn new(buf: &'b mut [u8]) -> Self {
        Self {
            buf,
            start: 0,
            mid: 0,
            end: 0,
            needs_flush: false,
            pinned: false,
        }
    }

    /// While pinned, [`Self::spare`] keeps its position across `drain` (a message is being
    /// built there over several calls).
    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    /// Moves the write position back to the start of the buffer if nothing is staged.
    pub fn rewind(&mut self) {
        if self.start == self.end && !self.pinned {
            self.start = 0;
            self.mid = 0;
            self.end = 0;
        }
    }

    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// Bytes that can be staged right now.
    pub fn free(&self) -> usize {
        self.buf.len() - self.end
    }

    /// `true` if nothing is waiting to be written.
    pub fn is_empty(&self) -> bool {
        self.start == self.end && !self.needs_flush
    }

    /// Appends bytes; `false` (and nothing staged) if they do not fit.
    pub fn stage(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() > self.free() {
            return false;
        }
        self.buf[self.end..self.end + bytes.len()].copy_from_slice(bytes);
        self.end += bytes.len();
        true
    }

    /// The free tail, to build a message in place; follow with [`Self::commit`].
    pub fn spare(&mut self) -> &mut [u8] {
        &mut self.buf[self.end..]
    }

    /// Stages the first `n` bytes of [`Self::spare`].
    pub fn commit(&mut self, n: usize) {
        debug_assert!(n <= self.free());
        self.end += n;
    }

    /// Writes everything staged and flushes the stream.
    pub async fn drain<W: Write>(&mut self, stream: &mut W) -> Result<(), ErrorKind> {
        loop {
            if self.start == self.mid {
                if self.mid == self.end {
                    self.rewind();
                    if self.needs_flush {
                        stream
                            .flush()
                            .await
                            .map_err(|e| embedded_io_async::Error::kind(&e))?;
                        self.needs_flush = false;
                    }
                    return Ok(());
                }
                self.mid = self.end;
            }
            let n = stream
                .write(&self.buf[self.start..self.mid])
                .await
                .map_err(|e| embedded_io_async::Error::kind(&e))?;
            if n == 0 {
                return Err(ErrorKind::WriteZero);
            }
            self.start += n;
            self.needs_flush = true;
        }
    }
}

pub(crate) async fn write_all<W: Write>(stream: &mut W, bytes: &[u8]) -> Result<(), ErrorKind> {
    stream
        .write_all(bytes)
        .await
        .map_err(|e| embedded_io_async::Error::kind(&e))
}

pub(crate) async fn flush<W: Write>(stream: &mut W) -> Result<(), ErrorKind> {
    stream
        .flush()
        .await
        .map_err(|e| embedded_io_async::Error::kind(&e))
}

/// A bounded writer into a byte slice that remembers overflow instead of panicking.
pub(crate) struct SliceWriter<'a> {
    buf: &'a mut [u8],
    len: usize,
    overflow: bool,
}

impl<'a> SliceWriter<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        Self {
            buf,
            len: 0,
            overflow: false,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        if bytes.len() > self.buf.len() - self.len {
            self.overflow = true;
            return;
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
    }

    pub fn push_str(&mut self, s: &str) {
        self.push(s.as_bytes());
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn overflowed(&self) -> bool {
        self.overflow
    }

    pub fn written(&mut self) -> &mut [u8] {
        &mut self.buf[..self.len]
    }
}

impl core::fmt::Write for SliceWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        self.push(s.as_bytes());
        Ok(())
    }
}

/// A fixed-capacity string for captured identifiers. Longer input is cut (and flagged).
#[derive(Clone, Copy)]
pub struct FixedStr<const N: usize> {
    buf: [u8; N],
    len: u8,
    truncated: bool,
}

impl<const N: usize> Default for FixedStr<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> FixedStr<N> {
    pub const fn new() -> Self {
        assert!(N <= 255);
        Self {
            buf: [0; N],
            len: 0,
            truncated: false,
        }
    }

    pub fn from_text(s: &str) -> Self {
        let mut out = Self::new();
        out.push_bytes(s.as_bytes());
        out
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.truncated = false;
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) {
        let room = N - self.len as usize;
        let take = bytes.len().min(room);
        self.buf[self.len as usize..self.len as usize + take].copy_from_slice(&bytes[..take]);
        self.len += take as u8;
        if take < bytes.len() {
            self.truncated = true;
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len as usize]
    }

    /// The text; a multi-byte character cut by truncation is dropped.
    pub fn as_str(&self) -> &str {
        utf8_prefix(self.as_bytes())
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }
}

impl<const N: usize> core::fmt::Debug for FixedStr<N> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl<const N: usize> PartialEq for FixedStr<N> {
    fn eq(&self, other: &Self) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl<const N: usize> Eq for FixedStr<N> {}

impl<const N: usize> PartialEq<&str> for FixedStr<N> {
    fn eq(&self, other: &&str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

/// The longest valid UTF-8 prefix of `bytes`.
pub(crate) fn utf8_prefix(bytes: &[u8]) -> &str {
    match core::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => core::str::from_utf8(&bytes[..e.valid_up_to()]).unwrap_or(""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = Url::parse("wss://api.x.ai/v1/realtime/bots/b1?x=1").unwrap();
        assert_eq!(
            (u.tls, u.host, u.port, u.authority, u.path),
            (
                true,
                "api.x.ai",
                443,
                "api.x.ai",
                "/v1/realtime/bots/b1?x=1"
            )
        );
        let u = Url::parse("ws://127.0.0.1:8080").unwrap();
        assert_eq!(
            (u.tls, u.host, u.port, u.authority, u.path),
            (false, "127.0.0.1", 8080, "127.0.0.1:8080", "/")
        );
        let u = Url::parse("https://[::1]:8443/a").unwrap();
        assert_eq!(
            (u.host, u.port, u.authority, u.path),
            ("::1", 8443, "[::1]:8443", "/a")
        );
        assert_eq!(Url::parse("http://[::1]/").unwrap().port, 80);
        for bad in [
            "api.x.ai/v1",
            "ftp://x/",
            "wss:///x",
            "wss://u@h/",
            "wss://h:port/",
            "wss://h?x",
            "wss://[::1/x",
        ] {
            assert!(Url::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn fixed_str_truncates_on_char_boundary() {
        let mut s = FixedStr::<5>::new();
        s.push_bytes("abcdé".as_bytes());
        assert!(s.is_truncated());
        assert_eq!(s.as_str(), "abcd");
        assert_eq!(FixedStr::<8>::from_text("id_1"), "id_1");
    }

    #[test]
    fn slice_writer_flags_overflow() {
        let mut buf = [0u8; 4];
        let mut w = SliceWriter::new(&mut buf);
        w.push(b"abc");
        assert!(!w.overflowed());
        w.push(b"de");
        assert!(w.overflowed());
        assert_eq!(w.written(), b"abc");
    }
}

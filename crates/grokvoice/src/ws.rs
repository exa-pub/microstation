//! WebSocket client (RFC 6455) over a [`Connector`](crate::net::Connector) stream.
//!
//! * [`FrameDecoder`]: sans-IO, incremental. Payload of data frames is handed out as slices of
//!   the input, so a message of any size passes through without being buffered; only control
//!   frames (≤ 125 bytes) are assembled.
//! * [`encode_header`] / [`apply_mask`]: the sending side (client frames are always masked).
//! * [`handshake`]: the HTTP/1.1 upgrade with subprotocols, checked `Sec-WebSocket-Accept`.
//!
//! Not implemented: extensions (none are offered, so `permessage-deflate` cannot be
//! negotiated), UTF-8 validation of text messages (the JSON parser above rejects bad input).

use core::fmt::{self, Write as _};

use embedded_io_async::{ErrorKind, Read, Write};

use crate::http1::{self, HeadError, ResponseHead};
use crate::net::{flush, write_all, Rng, RxBuf, SliceWriter};
use crate::sha1::sha1;

pub const OP_CONTINUATION: u8 = 0x0;
pub const OP_TEXT: u8 = 0x1;
pub const OP_BINARY: u8 = 0x2;
pub const OP_CLOSE: u8 = 0x8;
pub const OP_PING: u8 = 0x9;
pub const OP_PONG: u8 = 0xA;

/// Largest frame header: 2 + 8 (length) + 4 (mask).
pub const MAX_HEADER: usize = 14;

const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsError {
    /// Reserved bits set (an extension we did not negotiate).
    Reserved,
    /// Unknown opcode.
    Opcode,
    /// The server sent a masked frame (RFC 6455 §5.1: the client must fail the connection).
    Masked,
    /// Control frame fragmented or longer than 125 bytes.
    ControlFrame,
    /// Continuation without a message, or a new message inside a fragmented one.
    Fragmentation,
    /// 64-bit length with the top bit set, or a close frame with a 1-byte payload.
    Length,
}

impl fmt::Display for WsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            WsError::Reserved => "websocket: reserved bits set",
            WsError::Opcode => "websocket: unknown opcode",
            WsError::Masked => "websocket: masked frame from the server",
            WsError::ControlFrame => "websocket: bad control frame",
            WsError::Fragmentation => "websocket: bad fragmentation",
            WsError::Length => "websocket: bad length",
        })
    }
}

#[cfg(feature = "std")]
impl std::error::Error for WsError {}

/// What [`FrameDecoder::feed`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum WsItem<'a> {
    /// All input consumed, nothing complete yet.
    NeedMore,
    /// A piece of the payload of the current data message.
    Data {
        text: bool,
        data: &'a [u8],
    },
    /// The current data message is complete.
    MessageEnd {
        text: bool,
    },
    Ping(&'a [u8]),
    Pong(&'a [u8]),
    /// Close frame; code 1005 if the frame carried none.
    Close {
        code: u16,
        reason: &'a [u8],
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum St {
    Header,
    Data,
    Control,
    /// A final data frame ended; report `MessageEnd` next.
    End,
}

/// Incremental decoder of server-to-client frames.
pub struct FrameDecoder {
    st: St,
    hdr: [u8; MAX_HEADER],
    hdr_len: u8,
    remaining: u64,
    opcode: u8,
    fin: bool,
    /// Opcode of the data message in progress (0: none).
    msg_op: u8,
    ctl: [u8; 125],
    ctl_len: u8,
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameDecoder {
    pub const fn new() -> Self {
        Self {
            st: St::Header,
            hdr: [0; MAX_HEADER],
            hdr_len: 0,
            remaining: 0,
            opcode: 0,
            fin: false,
            msg_op: 0,
            ctl: [0; 125],
            ctl_len: 0,
        }
    }

    /// `true` between messages: no frame is partially read and no data message is open.
    pub fn is_idle(&self) -> bool {
        self.st == St::Header && self.hdr_len == 0 && self.msg_op == 0
    }

    /// Consumes input up to the next item. Returns `(bytes consumed, item)`; call again with
    /// the rest. After an error the connection must be failed (close code 1002).
    pub fn feed<'a>(&'a mut self, input: &'a [u8]) -> Result<(usize, WsItem<'a>), WsError> {
        let mut pos = 0;
        loop {
            match self.st {
                St::End => {
                    self.st = St::Header;
                    let text = self.msg_op == OP_TEXT;
                    self.msg_op = 0;
                    tracehook::ev(tracehook::kind::WS_END, 0, u32::from(text), 0, 0);
                    return Ok((pos, WsItem::MessageEnd { text }));
                }
                St::Header => {
                    // Two bytes tell how long the header is.
                    while pos < input.len() && (self.hdr_len as usize) < self.header_need() {
                        self.hdr[self.hdr_len as usize] = input[pos];
                        self.hdr_len += 1;
                        pos += 1;
                    }
                    if (self.hdr_len as usize) < self.header_need() {
                        return Ok((pos, WsItem::NeedMore));
                    }
                    self.parse_header()?;
                    tracehook::ev(
                        tracehook::kind::WS_FRAME,
                        0,
                        self.remaining as u32,
                        u32::from(self.opcode) | u32::from(self.fin) << 8,
                        0,
                    );
                }
                St::Data => {
                    if self.remaining == 0 {
                        self.st = if self.fin { St::End } else { St::Header };
                        continue;
                    }
                    if pos == input.len() {
                        return Ok((pos, WsItem::NeedMore));
                    }
                    let take = (input.len() - pos)
                        .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
                    self.remaining -= take as u64;
                    let data = &input[pos..pos + take];
                    return Ok((
                        pos + take,
                        WsItem::Data {
                            text: self.msg_op == OP_TEXT,
                            data,
                        },
                    ));
                }
                St::Control => {
                    let take = (input.len() - pos).min(self.remaining as usize);
                    let at = self.ctl_len as usize;
                    self.ctl[at..at + take].copy_from_slice(&input[pos..pos + take]);
                    self.ctl_len += take as u8;
                    self.remaining -= take as u64;
                    pos += take;
                    if self.remaining > 0 {
                        return Ok((pos, WsItem::NeedMore));
                    }
                    self.st = St::Header;
                    let payload = &self.ctl[..self.ctl_len as usize];
                    let item = match self.opcode {
                        OP_PING => WsItem::Ping(payload),
                        OP_PONG => WsItem::Pong(payload),
                        _ => match payload.len() {
                            0 => WsItem::Close {
                                code: 1005,
                                reason: &[],
                            },
                            1 => return Err(WsError::Length),
                            _ => WsItem::Close {
                                code: u16::from_be_bytes([payload[0], payload[1]]),
                                reason: &payload[2..],
                            },
                        },
                    };
                    return Ok((pos, item));
                }
            }
        }
    }

    fn header_need(&self) -> usize {
        if self.hdr_len < 2 {
            return 2;
        }
        let mask = if self.hdr[1] & 0x80 != 0 { 4 } else { 0 };
        2 + mask
            + match self.hdr[1] & 0x7F {
                126 => 2,
                127 => 8,
                _ => 0,
            }
    }

    fn parse_header(&mut self) -> Result<(), WsError> {
        let (b0, b1) = (self.hdr[0], self.hdr[1]);
        self.hdr_len = 0;
        if b0 & 0x70 != 0 {
            return Err(WsError::Reserved);
        }
        if b1 & 0x80 != 0 {
            return Err(WsError::Masked);
        }
        self.fin = b0 & 0x80 != 0;
        self.opcode = b0 & 0x0F;
        self.remaining = match b1 & 0x7F {
            126 => u64::from(u16::from_be_bytes([self.hdr[2], self.hdr[3]])),
            127 => {
                let mut len = [0u8; 8];
                len.copy_from_slice(&self.hdr[2..10]);
                let len = u64::from_be_bytes(len);
                if len >> 63 != 0 {
                    return Err(WsError::Length);
                }
                len
            }
            n => u64::from(n),
        };
        match self.opcode {
            OP_CONTINUATION => {
                if self.msg_op == 0 {
                    return Err(WsError::Fragmentation);
                }
                self.st = St::Data;
            }
            OP_TEXT | OP_BINARY => {
                if self.msg_op != 0 {
                    return Err(WsError::Fragmentation);
                }
                self.msg_op = self.opcode;
                self.st = St::Data;
            }
            OP_CLOSE | OP_PING | OP_PONG => {
                if !self.fin || self.remaining > 125 {
                    return Err(WsError::ControlFrame);
                }
                self.ctl_len = 0;
                self.st = St::Control;
            }
            _ => return Err(WsError::Opcode),
        }
        Ok(())
    }
}

/// Writes the header of a masked client frame; returns its length.
pub fn encode_header(
    opcode: u8,
    fin: bool,
    len: usize,
    mask: [u8; 4],
    out: &mut [u8; MAX_HEADER],
) -> usize {
    out[0] = (if fin { 0x80 } else { 0 }) | (opcode & 0x0F);
    let mut n = 2;
    if len < 126 {
        out[1] = 0x80 | len as u8;
    } else if len <= 0xFFFF {
        out[1] = 0x80 | 126;
        out[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        n = 4;
    } else {
        out[1] = 0x80 | 127;
        out[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        n = 10;
    }
    out[n..n + 4].copy_from_slice(&mask);
    n + 4
}

/// XORs `data` with the mask; `offset` is the position of `data[0]` in the frame payload.
pub fn apply_mask(data: &mut [u8], mask: [u8; 4], offset: usize) {
    for (i, b) in data.iter_mut().enumerate() {
        *b ^= mask[(offset + i) & 3];
    }
}

/// `Sec-WebSocket-Accept` for a `Sec-WebSocket-Key`.
pub fn accept_key(key: &[u8]) -> [u8; 28] {
    let mut input = [0u8; 24 + 36];
    let n = key.len().min(24);
    input[..n].copy_from_slice(&key[..n]);
    input[n..n + GUID.len()].copy_from_slice(GUID);
    let digest = sha1(&input[..n + GUID.len()]);
    let text = grokpb::b64::encode(&digest);
    let mut out = [0u8; 28];
    out.copy_from_slice(text.as_bytes());
    out
}

/// Why a dial failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandshakeError {
    Io(ErrorKind),
    /// The connection closed before the response head was complete.
    Closed,
    /// The request or the response head does not fit the buffer.
    BufferTooSmall,
    /// Not an HTTP response.
    Malformed,
    /// The server answered something other than `101`. `body` holds the start of its body
    /// (e.g. a JSON error, or "not available in your region").
    Status {
        status: u16,
        body: crate::net::FixedStr<96>,
    },
    /// `101` without a valid `Upgrade`/`Connection`/`Sec-WebSocket-Accept`.
    BadUpgrade,
    /// The server selected a subprotocol that was not offered, or an extension.
    BadNegotiation,
}

impl fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HandshakeError::Io(kind) => write!(f, "websocket dial: i/o error {kind:?}"),
            HandshakeError::Closed => f.write_str("websocket dial: connection closed"),
            HandshakeError::BufferTooSmall => {
                f.write_str("websocket dial: head does not fit the buffer")
            }
            HandshakeError::Malformed => f.write_str("websocket dial: malformed response"),
            HandshakeError::Status { status, body } => {
                write!(f, "websocket dial: HTTP {status} {}", body.as_str())
            }
            HandshakeError::BadUpgrade => f.write_str("websocket dial: invalid upgrade response"),
            HandshakeError::BadNegotiation => {
                f.write_str("websocket dial: server selected something that was not offered")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for HandshakeError {}

impl From<HeadError> for HandshakeError {
    fn from(e: HeadError) -> Self {
        match e {
            HeadError::Io(kind) => HandshakeError::Io(kind),
            HeadError::Closed => HandshakeError::Closed,
            HeadError::TooLarge => HandshakeError::BufferTooSmall,
            HeadError::Malformed => HandshakeError::Malformed,
        }
    }
}

/// The request of [`handshake`].
pub struct Upgrade<'a> {
    /// `Host` header: `host` or `host:port`.
    pub authority: &'a str,
    /// Path with query.
    pub path: &'a str,
    /// More query parameters `(name, value)`, appended to `path` (values are sent as they are:
    /// identifiers only).
    pub query: &'a [(&'a str, &'a str)],
    /// `Sec-WebSocket-Protocol` values, in order of preference.
    pub subprotocols: &'a [&'a str],
    /// Additional headers (`Origin`, `User-Agent`, …).
    pub headers: &'a [(&'a str, &'a str)],
}

/// What the server answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Upgraded {
    /// Index into `subprotocols` of the one the server selected, if any. The realtime endpoint
    /// carries credentials there, so the value itself is deliberately not kept.
    pub subprotocol: Option<usize>,
}

/// Performs the opening handshake. `tx` is scratch for the request head (it must hold all of
/// it); response bytes after the head (the first frames) stay in `rx`.
pub async fn handshake<S: Read + Write, R: Rng>(
    stream: &mut S,
    rng: &mut R,
    req: &Upgrade<'_>,
    tx: &mut [u8],
    rx: &mut RxBuf<'_>,
) -> Result<Upgraded, HandshakeError> {
    let mut nonce = [0u8; 16];
    rng.fill(&mut nonce);
    let key = grokpb::b64::encode(&nonce);

    let mut w = SliceWriter::new(tx);
    w.push_str("GET ");
    w.push_str(req.path);
    let mut sep = if req.path.contains('?') { '&' } else { '?' };
    for (name, value) in req.query {
        let _ = write!(w, "{sep}{name}={value}");
        sep = '&';
    }
    let _ = write!(w, " HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n", req.authority);
    if !req.subprotocols.is_empty() {
        w.push_str("Sec-WebSocket-Protocol: ");
        for (i, p) in req.subprotocols.iter().enumerate() {
            if i > 0 {
                w.push_str(", ");
            }
            w.push_str(p);
        }
        w.push_str("\r\n");
    }
    for (name, value) in req.headers {
        let _ = write!(w, "{name}: {value}\r\n");
    }
    w.push_str("\r\n");
    if w.overflowed() {
        return Err(HandshakeError::BufferTooSmall);
    }
    write_all(stream, w.written())
        .await
        .map_err(HandshakeError::Io)?;
    flush(stream).await.map_err(HandshakeError::Io)?;

    let expect = accept_key(key.as_bytes());
    let mut upgrade_ok = false;
    let mut connection_ok = false;
    let mut accept_ok = false;
    let mut subprotocol: Option<usize> = None;
    let mut bad = false;
    rx.clear();
    let head: ResponseHead = http1::read_head(stream, rx, &mut |name, value| {
        if name.eq_ignore_ascii_case("upgrade") {
            upgrade_ok = value.eq_ignore_ascii_case("websocket");
        } else if name.eq_ignore_ascii_case("connection") {
            connection_ok = value
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("upgrade"));
        } else if name.eq_ignore_ascii_case("sec-websocket-accept") {
            accept_ok = value.as_bytes() == expect;
        } else if name.eq_ignore_ascii_case("sec-websocket-protocol") {
            match req.subprotocols.iter().position(|p| *p == value) {
                Some(i) => subprotocol = Some(i),
                None => bad = true,
            }
        } else if name.eq_ignore_ascii_case("sec-websocket-extensions") && !value.trim().is_empty()
        {
            bad = true;
        }
    })
    .await?;
    if head.status != 101 {
        // Keep the start of the body for the error text.
        let mut body = crate::net::FixedStr::<96>::new();
        let mut reader = http1::BodyReader::new(&head);
        let mut chunk = [0u8; 64];
        while !body.is_truncated() {
            match reader.read(stream, rx, &mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => body.push_bytes(&chunk[..n]),
            }
        }
        return Err(HandshakeError::Status {
            status: head.status,
            body,
        });
    }
    if !(upgrade_ok && connection_ok && accept_ok) {
        return Err(HandshakeError::BadUpgrade);
    }
    if bad {
        return Err(HandshakeError::BadNegotiation);
    }
    Ok(Upgraded { subprotocol })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    /// An unmasked server frame.
    pub(crate) fn server_frame(opcode: u8, fin: bool, payload: &[u8]) -> Vec<u8> {
        let mut out = std::vec![(if fin { 0x80 } else { 0 }) | opcode];
        if payload.len() < 126 {
            out.push(payload.len() as u8);
        } else if payload.len() <= 0xFFFF {
            out.push(126);
            out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        } else {
            out.push(127);
            out.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        out.extend_from_slice(payload);
        out
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Got {
        Msg(bool, Vec<u8>),
        Ping(Vec<u8>),
        Pong(Vec<u8>),
        Close(u16, Vec<u8>),
    }

    fn run(stream: &[u8], chunk: usize) -> Result<Vec<Got>, WsError> {
        let mut dec = FrameDecoder::new();
        let mut out = Vec::new();
        let mut cur = Vec::new();
        for piece in stream.chunks(chunk) {
            let mut rest = piece;
            loop {
                let (n, item) = dec.feed(rest)?;
                rest = &rest[n..];
                match item {
                    WsItem::NeedMore => break,
                    WsItem::Data { data, .. } => cur.extend_from_slice(data),
                    WsItem::MessageEnd { text } => {
                        out.push(Got::Msg(text, std::mem::take(&mut cur)))
                    }
                    WsItem::Ping(p) => out.push(Got::Ping(p.to_vec())),
                    WsItem::Pong(p) => out.push(Got::Pong(p.to_vec())),
                    WsItem::Close { code, reason } => out.push(Got::Close(code, reason.to_vec())),
                }
            }
        }
        assert!(cur.is_empty() || !dec.is_idle());
        Ok(out)
    }

    #[test]
    fn accept_key_of_the_rfc() {
        assert_eq!(
            &accept_key(b"dGhlIHNhbXBsZSBub25jZQ=="),
            b"s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn frames_of_every_length_class_and_any_chunking() {
        let big: Vec<u8> = (0..70_000u32).map(|i| (i * 7) as u8).collect();
        let mut stream = Vec::new();
        stream.extend(server_frame(OP_TEXT, true, b"hello"));
        stream.extend(server_frame(OP_TEXT, true, b""));
        stream.extend(server_frame(OP_BINARY, true, &big[..300]));
        // A fragmented message with a ping in the middle.
        stream.extend(server_frame(OP_TEXT, false, &big[..1000]));
        stream.extend(server_frame(OP_PING, true, b"p1"));
        stream.extend(server_frame(OP_CONTINUATION, false, b""));
        stream.extend(server_frame(OP_CONTINUATION, true, &big[1000..]));
        stream.extend(server_frame(OP_PONG, true, b""));
        stream.extend(server_frame(
            OP_CLOSE,
            true,
            &[0x11, 0x53, b'b', b'y', b'e'],
        ));
        let want = std::vec![
            Got::Msg(true, b"hello".to_vec()),
            Got::Msg(true, Vec::new()),
            Got::Msg(false, big[..300].to_vec()),
            Got::Ping(b"p1".to_vec()),
            Got::Msg(true, big.clone()),
            Got::Pong(Vec::new()),
            Got::Close(4435, b"bye".to_vec()),
        ];
        for chunk in [1, 2, 3, 7, 13, 125, 126, 1000, 65_536, stream.len()] {
            assert_eq!(run(&stream, chunk).unwrap(), want, "chunk {chunk}");
        }
    }

    #[test]
    fn close_without_code_and_protocol_errors() {
        assert_eq!(
            run(&server_frame(OP_CLOSE, true, b""), 1).unwrap(),
            [Got::Close(1005, Vec::new())]
        );
        assert_eq!(
            run(&server_frame(OP_CLOSE, true, b"x"), 1),
            Err(WsError::Length)
        );
        assert_eq!(run(&[0x81, 0x80, 0, 0, 0, 0], 1), Err(WsError::Masked));
        assert_eq!(run(&[0xC1, 0x00], 1), Err(WsError::Reserved));
        assert_eq!(run(&[0x83, 0x00], 1), Err(WsError::Opcode));
        assert_eq!(
            run(&server_frame(OP_CONTINUATION, true, b"x"), 1),
            Err(WsError::Fragmentation)
        );
        let mut nested = server_frame(OP_TEXT, false, b"a");
        nested.extend(server_frame(OP_TEXT, true, b"b"));
        assert_eq!(run(&nested, 1), Err(WsError::Fragmentation));
        assert_eq!(
            run(&server_frame(OP_PING, false, b"x"), 1),
            Err(WsError::ControlFrame)
        );
        assert_eq!(
            run(&server_frame(OP_PING, true, &[0; 126]), 1),
            Err(WsError::ControlFrame)
        );
        assert_eq!(
            run(&[0x82, 127, 0x80, 0, 0, 0, 0, 0, 0, 0], 1),
            Err(WsError::Length)
        );
    }

    #[test]
    fn client_frames_are_masked() {
        let mut hdr = [0u8; MAX_HEADER];
        let mask = [1, 2, 3, 4];
        assert_eq!(encode_header(OP_TEXT, true, 5, mask, &mut hdr), 6);
        assert_eq!(&hdr[..6], &[0x81, 0x85, 1, 2, 3, 4]);
        assert_eq!(encode_header(OP_BINARY, false, 126, mask, &mut hdr), 8);
        assert_eq!(&hdr[..8], &[0x02, 0xFE, 0, 126, 1, 2, 3, 4]);
        assert_eq!(encode_header(OP_TEXT, true, 70_000, mask, &mut hdr), 14);
        assert_eq!(&hdr[..10], &[0x81, 0xFF, 0, 0, 0, 0, 0, 1, 0x11, 0x70]);
        let mut data = *b"Hello";
        apply_mask(&mut data, [0x37, 0xfa, 0x21, 0x3d], 0);
        // The masked "Hello" of RFC 6455 §5.7.
        assert_eq!(data, [0x7f, 0x9f, 0x4d, 0x51, 0x58]);
        let mut split = *b"Hello";
        let (a, b) = split.split_at_mut(2);
        apply_mask(a, [0x37, 0xfa, 0x21, 0x3d], 0);
        apply_mask(b, [0x37, 0xfa, 0x21, 0x3d], 2);
        assert_eq!(split, data);
    }
}

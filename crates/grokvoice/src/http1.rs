//! The little HTTP/1.1 this crate needs: a request head writer, an incremental response head
//! parser and a body reader (`Content-Length`, chunked, or until close). Used by the WebSocket
//! upgrade and by the unary Connect calls (`TranscribeAudio`, `TextToSpeech`), whose bodies are
//! streamed in both directions.

use core::fmt::Write as _;

use embedded_io_async::{ErrorKind, Read};

use crate::net::{AuthProvider, RxBuf, SliceWriter};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadError {
    Io(ErrorKind),
    /// The connection closed before the head was complete.
    Closed,
    /// The head does not fit the receive buffer.
    TooLarge,
    Malformed,
}

/// What kind of body a response announces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentType {
    /// `application/proto`: a unary Connect response.
    Proto,
    /// `application/connect+proto`: an enveloped Connect stream.
    ConnectProto,
    /// `application/json`: a Connect error.
    Json,
    Other,
}

impl ContentType {
    pub(crate) fn parse(value: &str) -> Self {
        let essence = value.split(';').next().unwrap_or("").trim();
        if essence.eq_ignore_ascii_case("application/proto") {
            ContentType::Proto
        } else if essence.eq_ignore_ascii_case("application/connect+proto") {
            ContentType::ConnectProto
        } else if essence.eq_ignore_ascii_case("application/json") {
            ContentType::Json
        } else {
            ContentType::Other
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponseHead {
    pub status: u16,
    pub content_length: Option<u64>,
    pub chunked: bool,
    /// `Connection: close` (or HTTP/1.0): the connection cannot be reused.
    pub close: bool,
    pub content_type: ContentType,
    /// A `Content-Encoding` other than `identity` was sent although none was advertised.
    pub encoded: bool,
}

fn find_head_end(data: &[u8]) -> Option<usize> {
    data.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}

/// Parses a complete head (`data` ends with the empty line).
fn parse_head(
    data: &[u8],
    on_header: &mut dyn FnMut(&str, &str),
) -> Result<ResponseHead, HeadError> {
    let text = core::str::from_utf8(data).map_err(|_| HeadError::Malformed)?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().ok_or(HeadError::Malformed)?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().ok_or(HeadError::Malformed)?;
    if !version.starts_with("HTTP/1.") {
        return Err(HeadError::Malformed);
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or(HeadError::Malformed)?;
    if !(100..=599).contains(&status) {
        return Err(HeadError::Malformed);
    }
    let mut head = ResponseHead {
        status,
        content_length: None,
        chunked: false,
        close: version == "HTTP/1.0",
        content_type: ContentType::Other,
        encoded: false,
    };
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or(HeadError::Malformed)?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            head.content_length = Some(value.parse().map_err(|_| HeadError::Malformed)?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            head.chunked = value
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("chunked"));
        } else if name.eq_ignore_ascii_case("connection") {
            if value
                .split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("close"))
            {
                head.close = true;
            }
        } else if name.eq_ignore_ascii_case("content-type") {
            head.content_type = ContentType::parse(value);
        } else if name.eq_ignore_ascii_case("content-encoding") {
            head.encoded = !value.eq_ignore_ascii_case("identity");
        }
        on_header(name, value);
    }
    Ok(head)
}

/// Reads a response head into `rx` and parses it. Informational responses (`100 Continue`,
/// `103`) are skipped. Body bytes that arrived with the head stay in `rx`.
pub async fn read_head<S: Read>(
    stream: &mut S,
    rx: &mut RxBuf<'_>,
    on_header: &mut dyn FnMut(&str, &str),
) -> Result<ResponseHead, HeadError> {
    loop {
        let end = loop {
            if let Some(end) = find_head_end(rx.data()) {
                break end;
            }
            if rx.is_full() {
                return Err(HeadError::TooLarge);
            }
            if rx.fill(stream).await.map_err(HeadError::Io)? == 0 {
                return Err(HeadError::Closed);
            }
        };
        let head = parse_head(&rx.data()[..end], on_header)?;
        rx.consume(end);
        if head.status >= 200 || head.status == 101 {
            return Ok(head);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyError {
    Io(ErrorKind),
    /// The connection closed inside the body.
    Truncated,
    /// Bad chunk framing.
    Malformed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodySt {
    /// `Content-Length` body: bytes left.
    Fixed(u64),
    ChunkSize {
        value: u64,
        digits: u8,
        in_ext: bool,
    },
    ChunkData(u64),
    /// CR LF after a chunk's data: bytes still to skip.
    ChunkEnd(u8),
    /// Trailer section: `line_len` counts the bytes of the current line.
    Trailers {
        line_len: u32,
    },
    UntilClose,
    Done,
}

/// Incremental reader of a response body.
pub struct BodyReader {
    st: BodySt,
}

impl BodyReader {
    pub fn new(head: &ResponseHead) -> Self {
        let st = if head.status == 204 || head.status == 304 {
            BodySt::Done
        } else if head.chunked {
            BodySt::ChunkSize {
                value: 0,
                digits: 0,
                in_ext: false,
            }
        } else {
            match head.content_length {
                Some(0) => BodySt::Done,
                Some(n) => BodySt::Fixed(n),
                None => BodySt::UntilClose,
            }
        };
        Self { st }
    }

    pub fn is_done(&self) -> bool {
        self.st == BodySt::Done
    }

    /// Reads body bytes into `out`. `Ok(0)` means the body is complete.
    pub async fn read<S: Read>(
        &mut self,
        stream: &mut S,
        rx: &mut RxBuf<'_>,
        out: &mut [u8],
    ) -> Result<usize, BodyError> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if self.st == BodySt::Done {
                return Ok(0);
            }
            if rx.is_empty() {
                let n = rx.fill(stream).await.map_err(BodyError::Io)?;
                if n == 0 {
                    return if self.st == BodySt::UntilClose {
                        self.st = BodySt::Done;
                        Ok(0)
                    } else {
                        Err(BodyError::Truncated)
                    };
                }
            }
            let (used, wrote) = self.step(rx.data(), out)?;
            rx.consume(used);
            if wrote > 0 {
                return Ok(wrote);
            }
        }
    }

    /// Sans-IO core: consumes framing and copies data. Returns `(input used, output written)`.
    pub fn step(&mut self, input: &[u8], out: &mut [u8]) -> Result<(usize, usize), BodyError> {
        let mut pos = 0;
        while pos < input.len() {
            match &mut self.st {
                BodySt::Done => break,
                BodySt::Fixed(left) | BodySt::ChunkData(left) => {
                    let take = (input.len() - pos)
                        .min(out.len())
                        .min(usize::try_from(*left).unwrap_or(usize::MAX));
                    out[..take].copy_from_slice(&input[pos..pos + take]);
                    *left -= take as u64;
                    if *left == 0 {
                        self.st = if matches!(self.st, BodySt::Fixed(_)) {
                            BodySt::Done
                        } else {
                            BodySt::ChunkEnd(2)
                        };
                    }
                    return Ok((pos + take, take));
                }
                BodySt::UntilClose => {
                    let take = (input.len() - pos).min(out.len());
                    out[..take].copy_from_slice(&input[pos..pos + take]);
                    return Ok((pos + take, take));
                }
                BodySt::ChunkSize {
                    value,
                    digits,
                    in_ext,
                } => {
                    let c = input[pos];
                    pos += 1;
                    match c {
                        b'\n' => {
                            if *digits == 0 {
                                return Err(BodyError::Malformed);
                            }
                            self.st = if *value == 0 {
                                BodySt::Trailers { line_len: 0 }
                            } else {
                                BodySt::ChunkData(*value)
                            };
                        }
                        b'\r' => {}
                        b';' => *in_ext = true,
                        _ if *in_ext => {}
                        b' ' | b'\t' => {}
                        _ => {
                            let d = (c as char).to_digit(16).ok_or(BodyError::Malformed)?;
                            if *digits >= 15 {
                                return Err(BodyError::Malformed);
                            }
                            *value = (*value << 4) | u64::from(d);
                            *digits += 1;
                        }
                    }
                }
                BodySt::ChunkEnd(left) => {
                    let c = input[pos];
                    pos += 1;
                    if (*left == 2 && c != b'\r') || (*left == 1 && c != b'\n') {
                        return Err(BodyError::Malformed);
                    }
                    *left -= 1;
                    if *left == 0 {
                        self.st = BodySt::ChunkSize {
                            value: 0,
                            digits: 0,
                            in_ext: false,
                        };
                    }
                }
                BodySt::Trailers { line_len } => {
                    let c = input[pos];
                    pos += 1;
                    match c {
                        b'\n' => {
                            if *line_len == 0 {
                                self.st = BodySt::Done;
                            } else {
                                *line_len = 0;
                            }
                        }
                        b'\r' => {}
                        _ => *line_len += 1,
                    }
                }
            }
        }
        Ok((pos, 0))
    }
}

/// A request head.
pub struct RequestHead<'a> {
    pub method: &'a str,
    pub path: &'a str,
    /// `Host` header.
    pub authority: &'a str,
    pub content_type: &'a str,
    /// `None`: `Transfer-Encoding: chunked`.
    pub content_length: Option<u64>,
}

/// Writes the request head of a Connect call: request line, `Host`, the provider's headers,
/// `Connect-Protocol-Version`, `Content-Type` and the body framing. No `Accept-Encoding`, so the
/// response must come uncompressed (spec §2.4). Returns `false` if it did not fit.
pub fn write_request_head(
    buf: &mut [u8],
    head: &RequestHead<'_>,
    auth: &mut dyn AuthProvider,
) -> Option<usize> {
    let mut w = SliceWriter::new(buf);
    let _ = write!(
        w,
        "{} {} HTTP/1.1\r\nHost: {}\r\n",
        head.method, head.path, head.authority
    );
    auth.request_headers(&mut |name, value| {
        // The transport owns these.
        let skip = [
            "host",
            "content-type",
            "content-length",
            "transfer-encoding",
            "connect-protocol-version",
            "connection",
        ];
        if skip.iter().any(|s| name.eq_ignore_ascii_case(s)) {
            return;
        }
        let _ = write!(w, "{name}: {value}\r\n");
    });
    let _ = write!(
        w,
        "connect-protocol-version: 1\r\ncontent-type: {}\r\n",
        head.content_type
    );
    match head.content_length {
        Some(n) => {
            let _ = write!(w, "content-length: {n}\r\n");
        }
        None => w.push_str("transfer-encoding: chunked\r\n"),
    }
    w.push_str("\r\n");
    (!w.overflowed()).then_some(w.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::borrow::ToOwned;
    use std::vec::Vec;

    fn body_of(
        head: &ResponseHead,
        wire: &[u8],
        chunk: usize,
        out_size: usize,
    ) -> Result<Vec<u8>, BodyError> {
        let mut reader = BodyReader::new(head);
        let mut got = Vec::new();
        let mut out = std::vec![0u8; out_size];
        for piece in wire.chunks(chunk) {
            let mut rest = piece;
            while !rest.is_empty() && !reader.is_done() {
                let (used, wrote) = reader.step(rest, &mut out)?;
                got.extend_from_slice(&out[..wrote]);
                rest = &rest[used..];
            }
        }
        assert!(
            reader.is_done() || reader.st == BodySt::UntilClose,
            "{:?}",
            reader.st
        );
        Ok(got)
    }

    #[test]
    fn heads() {
        let mut seen = Vec::new();
        let raw = b"HTTP/1.1 200 OK\r\nContent-Type: application/proto\r\nContent-Length: 12\r\nX-Other:  v \r\n\r\n";
        let head = parse_head(raw, &mut |n, v| seen.push((n.to_owned(), v.to_owned()))).unwrap();
        assert_eq!(
            head,
            ResponseHead {
                status: 200,
                content_length: Some(12),
                chunked: false,
                close: false,
                content_type: ContentType::Proto,
                encoded: false
            }
        );
        assert_eq!(seen[2], ("X-Other".to_owned(), "v".to_owned()));
        let head = parse_head(b"HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json; charset=utf-8\r\ntransfer-encoding: chunked\r\nconnection: close\r\ncontent-encoding: gzip\r\n\r\n", &mut |_, _| {}).unwrap();
        assert_eq!(
            (
                head.status,
                head.chunked,
                head.close,
                head.content_type,
                head.encoded
            ),
            (401, true, true, ContentType::Json, true)
        );
        assert!(
            parse_head(b"HTTP/1.0 200 OK\r\n\r\n", &mut |_, _| {})
                .unwrap()
                .close
        );
        for bad in [
            &b"SSH-2.0\r\n\r\n"[..],
            b"HTTP/1.1 abc\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nnocolon\r\n\r\n",
            b"HTTP/1.1 99 x\r\n\r\n",
            b"HTTP/1.1 200 OK\r\ncontent-length: x\r\n\r\n",
        ] {
            assert_eq!(parse_head(bad, &mut |_, _| {}), Err(HeadError::Malformed));
        }
    }

    #[test]
    fn bodies() {
        let fixed = ResponseHead {
            status: 200,
            content_length: Some(5),
            chunked: false,
            close: false,
            content_type: ContentType::Other,
            encoded: false,
        };
        let chunked = ResponseHead {
            content_length: None,
            chunked: true,
            ..fixed
        };
        let wire =
            b"4\r\nWiki\r\n6;ext=1\r\npedia \r\nE\r\nin \r\n\r\nchunks.\r\n0\r\nTrailer: x\r\n\r\n";
        for chunk in [1, 2, 3, 5, 64] {
            for out in [1, 3, 64] {
                assert_eq!(
                    body_of(&fixed, b"helloEXTRA", chunk, out).unwrap(),
                    b"hello"
                );
                assert_eq!(
                    body_of(&chunked, wire, chunk, out).unwrap(),
                    b"Wikipedia in \r\n\r\nchunks."
                );
            }
        }
        assert_eq!(body_of(&chunked, b"0\r\n\r\n", 1, 8).unwrap(), b"");
        assert_eq!(
            body_of(&chunked, b"zz\r\n", 1, 8),
            Err(BodyError::Malformed)
        );
        assert_eq!(
            body_of(&chunked, b"1\r\naXX", 1, 8),
            Err(BodyError::Malformed)
        );
        let until_close = ResponseHead {
            content_length: None,
            ..fixed
        };
        assert_eq!(body_of(&until_close, b"abc", 2, 8).unwrap(), b"abc");
        assert!(BodyReader::new(&ResponseHead {
            status: 204,
            ..until_close
        })
        .is_done());
    }

    struct Auth;
    impl AuthProvider for Auth {
        fn request_headers(&mut self, emit: &mut dyn FnMut(&str, &str)) {
            emit("Authorization", "Bearer t");
            emit("Content-Type", "text/plain");
            emit("x-request-id", "r1");
        }
    }

    #[test]
    fn request_head() {
        let mut buf = [0u8; 256];
        let head = RequestHead {
            method: "POST",
            path: "/svc/M",
            authority: "h:1",
            content_type: "application/proto",
            content_length: Some(3),
        };
        let n = write_request_head(&mut buf, &head, &mut Auth).unwrap();
        assert_eq!(
            core::str::from_utf8(&buf[..n]).unwrap(),
            "POST /svc/M HTTP/1.1\r\nHost: h:1\r\nAuthorization: Bearer t\r\nx-request-id: r1\r\nconnect-protocol-version: 1\r\ncontent-type: application/proto\r\ncontent-length: 3\r\n\r\n"
        );
        assert!(write_request_head(&mut buf[..40], &head, &mut Auth).is_none());
        let n = write_request_head(
            &mut buf,
            &RequestHead {
                content_length: None,
                ..head
            },
            &mut Auth,
        )
        .unwrap();
        assert!(core::str::from_utf8(&buf[..n])
            .unwrap()
            .ends_with("transfer-encoding: chunked\r\n\r\n"));
    }
}

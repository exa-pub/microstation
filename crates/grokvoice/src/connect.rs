//! Connect-protocol plumbing shared by dictation and TTS: the error type, and unary calls
//! over HTTP/1.1 whose request and response bodies are streamed (protocol spec §2.3).

use core::fmt;

use alloc::vec::Vec;
use embedded_io_async::{ErrorKind, Read, Write};
use grokpb::connect::{Code, ConnectError};

use crate::http1::{
    self, BodyError, BodyReader, ContentType, HeadError, RequestHead, ResponseHead,
};
use crate::net::{flush, write_all, AuthProvider, FixedStr, RxBuf, Url};

/// Why an RPC failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    /// The connector could not open the stream.
    Connect,
    Timeout,
    Io(ErrorKind),
    /// The connection closed before the response was complete.
    Closed,
    /// The peer sent something that is not the protocol (the text says what).
    Protocol(&'static str),
    /// A caller-supplied buffer is too small for the request or response head.
    BufferTooSmall,
    /// The server answered with a Connect error. `code` is authoritative; `http` is the status
    /// it came with (200 for an error in a stream trailer).
    Status {
        code: Code,
        http: u16,
        message: FixedStr<96>,
    },
}

impl RpcError {
    /// The Connect code, if the server answered with an error.
    pub fn code(&self) -> Option<Code> {
        match self {
            RpcError::Status { code, .. } => Some(*code),
            _ => None,
        }
    }

    /// The access token was rejected: refresh it (through `grokclient`) and retry.
    pub fn is_unauthenticated(&self) -> bool {
        self.code() == Some(Code::Unauthenticated)
    }

    pub(crate) fn from_connect(e: &ConnectError, http: u16) -> Self {
        RpcError::Status {
            code: e.code,
            http,
            message: FixedStr::from_text(&e.message),
        }
    }
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RpcError::Connect => f.write_str("rpc: cannot connect"),
            RpcError::Timeout => f.write_str("rpc: timeout"),
            RpcError::Io(kind) => write!(f, "rpc: i/o error {kind:?}"),
            RpcError::Closed => f.write_str("rpc: connection closed"),
            RpcError::Protocol(what) => write!(f, "rpc: protocol error: {what}"),
            RpcError::BufferTooSmall => f.write_str("rpc: buffer too small"),
            RpcError::Status {
                code,
                http,
                message,
            } => write!(f, "rpc: {code} (HTTP {http}): {}", message.as_str()),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for RpcError {}

impl From<HeadError> for RpcError {
    fn from(e: HeadError) -> Self {
        match e {
            HeadError::Io(kind) => RpcError::Io(kind),
            HeadError::Closed => RpcError::Closed,
            HeadError::TooLarge => RpcError::BufferTooSmall,
            HeadError::Malformed => RpcError::Protocol("malformed HTTP response"),
        }
    }
}

impl From<BodyError> for RpcError {
    fn from(e: BodyError) -> Self {
        match e {
            BodyError::Io(kind) => RpcError::Io(kind),
            BodyError::Truncated => RpcError::Closed,
            BodyError::Malformed => RpcError::Protocol("malformed chunked body"),
        }
    }
}

/// Sends the head of a unary Connect request whose body has `content_length` bytes. The
/// caller writes the body next. `scratch` holds the head while it is written.
pub(crate) async fn send_unary_head<S: Write>(
    stream: &mut S,
    auth: &mut dyn AuthProvider,
    api: &Url<'_>,
    path: &str,
    content_length: u64,
    scratch: &mut [u8],
) -> Result<(), RpcError> {
    let head = RequestHead {
        method: "POST",
        path,
        authority: api.authority,
        content_type: grokpb::connect::CONTENT_TYPE_PROTO,
        content_length: Some(content_length),
    };
    let n = http1::write_request_head(scratch, &head, auth).ok_or(RpcError::BufferTooSmall)?;
    write_all(stream, &scratch[..n]).await.map_err(RpcError::Io)
}

pub(crate) async fn write_body<S: Write>(stream: &mut S, bytes: &[u8]) -> Result<(), RpcError> {
    write_all(stream, bytes).await.map_err(RpcError::Io)
}

pub(crate) async fn end_request<S: Write>(stream: &mut S) -> Result<(), RpcError> {
    flush(stream).await.map_err(RpcError::Io)
}

/// Reads the response head of a unary call. Anything but `200` with a protobuf body becomes
/// an error: the Connect error of the body if there is one, else the code inferred from the
/// HTTP status (spec §2.3).
pub(crate) async fn read_unary_head<S: Read>(
    stream: &mut S,
    rx: &mut RxBuf<'_>,
) -> Result<(ResponseHead, BodyReader), RpcError> {
    rx.clear();
    let head = http1::read_head(stream, rx, &mut |_, _| {}).await?;
    let mut body = BodyReader::new(&head);
    if head.status == 200 && head.content_type == ContentType::Proto {
        if head.encoded {
            return Err(RpcError::Protocol(
                "compressed response although none was accepted",
            ));
        }
        return Ok((head, body));
    }
    // An error: its body is small JSON (or a load balancer's page). Keep the start of it.
    let mut text: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 128];
    while text.len() < 2048 {
        match body.read(stream, rx, &mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => text.extend_from_slice(&chunk[..n]),
        }
    }
    if head.status == 200 {
        return Err(RpcError::Protocol("unexpected content type"));
    }
    Err(RpcError::from_connect(
        &ConnectError::from_http_response(head.status, &text),
        head.status,
    ))
}

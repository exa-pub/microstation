//! Pure helpers of the Connect protocol (connectrpc.com) as Grok Bot uses it: binary protobuf,
//! unary calls as plain `POST`, streams framed with 5-byte envelopes (protocol spec §2.3).
//!
//! Nothing here does I/O. Three layers for reading a stream:
//!
//! * [`EnvelopeParser`]: zero-copy, allocation-free state machine. Feed it whatever bytes the
//!   transport delivered; it hands back the header, borrowed payload pieces and the end of each
//!   envelope. This is what a device uses to stream a huge payload straight to storage.
//! * [`EnvelopeDecoder`]: buffers each payload (with a size limit) on top of the parser and
//!   yields whole [`Envelope`]s.
//! * [`Envelope::decode`] / [`EndStream::parse`]: turn a payload into a message or the trailer.

use alloc::borrow::ToOwned;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt;

use prost::Message;
use serde_json::{Map, Value};

use crate::aiserver::v1::ErrorDetails;
use crate::{b64, type_names};

/// `Content-Type` of unary requests and successful unary responses.
pub const CONTENT_TYPE_PROTO: &str = "application/proto";
/// `Content-Type` of streaming requests and responses.
pub const CONTENT_TYPE_CONNECT_PROTO: &str = "application/connect+proto";
/// `Content-Type` of failed unary responses.
pub const CONTENT_TYPE_JSON: &str = "application/json";
/// Header every Connect request carries, with value [`PROTOCOL_VERSION`].
pub const PROTOCOL_VERSION_HEADER: &str = "connect-protocol-version";
pub const PROTOCOL_VERSION: &str = "1";
/// Optional request deadline in milliseconds.
pub const TIMEOUT_HEADER: &str = "connect-timeout-ms";

/// Envelope flag: the payload is compressed with `Connect-Content-Encoding`.
pub const FLAG_COMPRESSED: u8 = 0x01;
/// Envelope flag: last envelope of a response; its payload is the JSON trailer.
pub const FLAG_END_STREAM: u8 = 0x02;
/// Size of the envelope prefix: `flags: u8`, `length: u32` big-endian.
pub const ENVELOPE_HEADER_LEN: usize = 5;

// -------------------------------------------------------------------------------------------
// Codes
// -------------------------------------------------------------------------------------------

/// Connect error codes. The discriminants are the gRPC status numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Code {
    Canceled = 1,
    Unknown = 2,
    InvalidArgument = 3,
    DeadlineExceeded = 4,
    NotFound = 5,
    AlreadyExists = 6,
    PermissionDenied = 7,
    ResourceExhausted = 8,
    FailedPrecondition = 9,
    Aborted = 10,
    OutOfRange = 11,
    Unimplemented = 12,
    Internal = 13,
    Unavailable = 14,
    DataLoss = 15,
    Unauthenticated = 16,
}

impl Code {
    /// All codes, in numeric order.
    pub const ALL: [Code; 16] = [
        Code::Canceled,
        Code::Unknown,
        Code::InvalidArgument,
        Code::DeadlineExceeded,
        Code::NotFound,
        Code::AlreadyExists,
        Code::PermissionDenied,
        Code::ResourceExhausted,
        Code::FailedPrecondition,
        Code::Aborted,
        Code::OutOfRange,
        Code::Unimplemented,
        Code::Internal,
        Code::Unavailable,
        Code::DataLoss,
        Code::Unauthenticated,
    ];

    /// The snake_case name used in error JSON.
    pub const fn as_str(self) -> &'static str {
        match self {
            Code::Canceled => "canceled",
            Code::Unknown => "unknown",
            Code::InvalidArgument => "invalid_argument",
            Code::DeadlineExceeded => "deadline_exceeded",
            Code::NotFound => "not_found",
            Code::AlreadyExists => "already_exists",
            Code::PermissionDenied => "permission_denied",
            Code::ResourceExhausted => "resource_exhausted",
            Code::FailedPrecondition => "failed_precondition",
            Code::Aborted => "aborted",
            Code::OutOfRange => "out_of_range",
            Code::Unimplemented => "unimplemented",
            Code::Internal => "internal",
            Code::Unavailable => "unavailable",
            Code::DataLoss => "data_loss",
            Code::Unauthenticated => "unauthenticated",
        }
    }

    /// Parses the snake_case name. Unknown names give `None`; clients then use
    /// [`Code::Unknown`].
    pub fn parse(name: &str) -> Option<Code> {
        Code::ALL.into_iter().find(|c| c.as_str() == name)
    }

    /// The HTTP status a Connect server sends with a unary error of this code.
    pub const fn http_status(self) -> u16 {
        match self {
            Code::Canceled => 499,
            Code::Unknown | Code::Internal | Code::DataLoss => 500,
            Code::InvalidArgument | Code::FailedPrecondition | Code::OutOfRange => 400,
            Code::DeadlineExceeded => 504,
            Code::NotFound => 404,
            Code::AlreadyExists | Code::Aborted => 409,
            Code::PermissionDenied => 403,
            Code::ResourceExhausted => 429,
            Code::Unimplemented => 501,
            Code::Unavailable => 503,
            Code::Unauthenticated => 401,
        }
    }

    /// The code a client infers from an HTTP status when the body is not a Connect error
    /// (for example an answer of a load balancer).
    pub const fn from_http_status(status: u16) -> Code {
        match status {
            400 => Code::Internal,
            401 => Code::Unauthenticated,
            403 => Code::PermissionDenied,
            404 => Code::Unimplemented,
            429 | 502 | 503 | 504 => Code::Unavailable,
            _ => Code::Unknown,
        }
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// -------------------------------------------------------------------------------------------
// Errors
// -------------------------------------------------------------------------------------------

/// One typed detail of an error: a protobuf message and its fully qualified type name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorDetail {
    pub type_name: String,
    pub value: Vec<u8>,
}

/// A Connect error, as carried by a failed unary response body and by a stream trailer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectError {
    pub code: Code,
    pub message: String,
    pub details: Vec<ErrorDetail>,
}

impl ConnectError {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), details: Vec::new() }
    }

    /// Adds a typed detail.
    pub fn with_detail(mut self, type_name: &str, message: &impl Message) -> Self {
        self.details.push(ErrorDetail { type_name: type_name.to_owned(), value: message.encode_to_vec() });
        self
    }

    /// Adds an `aiserver.v1.ErrorDetails` detail with the given `Error` enum number.
    pub fn with_error_details(self, error: i32) -> Self {
        self.with_detail(type_names::ERROR_DETAILS, &ErrorDetails { error, details: None, is_expected: None })
    }

    /// Decodes the first detail of the given type.
    pub fn detail<M: Message + Default>(&self, type_name: &str) -> Option<M> {
        self.details.iter().find(|d| d.type_name == type_name).and_then(|d| M::decode(d.value.as_slice()).ok())
    }

    /// Whether a detail of the given type is attached.
    pub fn has_detail(&self, type_name: &str) -> bool {
        self.details.iter().any(|d| d.type_name == type_name)
    }

    /// `ErrorDetails.error` of the first `aiserver.v1.ErrorDetails` detail, or 0.
    pub fn error_details_code(&self) -> i32 {
        self.detail::<ErrorDetails>(type_names::ERROR_DETAILS).map_or(0, |d| d.error)
    }

    /// An `unauthenticated` error that is about a GitHub credential (`ErrorDetails.error`
    /// 46..=49) and therefore must not trigger a token refresh.
    pub fn is_foreign_auth(&self) -> bool {
        self.code == Code::Unauthenticated && (46..=49).contains(&self.error_details_code())
    }

    /// Parses the JSON body of a failed unary response. `None` if it is not a JSON object.
    /// A missing or unknown `code` becomes [`Code::Unknown`].
    pub fn from_json(body: &[u8]) -> Option<Self> {
        match serde_json::from_slice::<Value>(body).ok()? {
            Value::Object(map) => Some(Self::from_object(&map, Code::Unknown)),
            _ => None,
        }
    }

    /// The error of a failed unary response: the JSON body if it is one (the code in the body
    /// wins over the status), otherwise the code inferred from the HTTP status.
    pub fn from_http_response(status: u16, body: &[u8]) -> Self {
        let fallback = Code::from_http_status(status);
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(map)) => Self::from_object(&map, fallback),
            _ => Self::new(fallback, alloc::format!("HTTP status {status}")),
        }
    }

    fn from_object(map: &Map<String, Value>, fallback: Code) -> Self {
        let code = map.get("code").and_then(Value::as_str).and_then(Code::parse).unwrap_or(fallback);
        let message = map.get("message").and_then(Value::as_str).unwrap_or_default().to_owned();
        let mut details = Vec::new();
        if let Some(Value::Array(items)) = map.get("details") {
            for item in items {
                let (Some(type_name), Some(value)) =
                    (item.get("type").and_then(Value::as_str), item.get("value").and_then(Value::as_str))
                else {
                    continue;
                };
                if let Some(value) = b64::decode(value) {
                    details.push(ErrorDetail { type_name: type_name.to_owned(), value });
                }
            }
        }
        Self { code, message, details }
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("code".to_owned(), Value::String(self.code.as_str().to_owned()));
        if !self.message.is_empty() {
            map.insert("message".to_owned(), Value::String(self.message.clone()));
        }
        if !self.details.is_empty() {
            let details = self
                .details
                .iter()
                .map(|d| {
                    let mut m = Map::new();
                    m.insert("type".to_owned(), Value::String(d.type_name.clone()));
                    m.insert("value".to_owned(), Value::String(b64::encode_nopad(&d.value)));
                    Value::Object(m)
                })
                .collect();
            map.insert("details".to_owned(), Value::Array(details));
        }
        Value::Object(map)
    }

    /// The JSON body of a failed unary response (server side).
    pub fn to_json(&self) -> String {
        self.to_value().to_string()
    }
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.message.is_empty() {
            write!(f, "{}", self.code)
        } else {
            write!(f, "{}: {}", self.code, self.message)
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ConnectError {}

/// The JSON payload of the end-of-stream envelope: `{}` for a clean end, otherwise an error
/// and optional trailing metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EndStream {
    pub error: Option<ConnectError>,
    /// Trailing metadata: header name and its values.
    pub metadata: Vec<(String, Vec<String>)>,
}

/// The end-of-stream payload was not a JSON object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidEndStream;

impl fmt::Display for InvalidEndStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("end-of-stream payload is not a JSON object")
    }
}

#[cfg(feature = "std")]
impl std::error::Error for InvalidEndStream {}

impl EndStream {
    /// A clean end.
    pub fn ok() -> Self {
        Self::default()
    }

    /// An end with an error.
    pub fn error(error: ConnectError) -> Self {
        Self { error: Some(error), metadata: Vec::new() }
    }

    /// Parses the payload of an envelope with [`FLAG_END_STREAM`]. An empty payload counts as
    /// a clean end.
    pub fn parse(payload: &[u8]) -> Result<Self, InvalidEndStream> {
        if payload.iter().all(u8::is_ascii_whitespace) {
            return Ok(Self::default());
        }
        let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(payload) else {
            return Err(InvalidEndStream);
        };
        let error = match map.get("error") {
            Some(Value::Object(e)) => Some(ConnectError::from_object(e, Code::Unknown)),
            _ => None,
        };
        let mut metadata = Vec::new();
        if let Some(Value::Object(m)) = map.get("metadata") {
            for (key, values) in m {
                let values = match values {
                    Value::Array(items) => items.iter().filter_map(Value::as_str).map(ToOwned::to_owned).collect(),
                    Value::String(s) => alloc::vec![s.clone()],
                    _ => Vec::new(),
                };
                metadata.push((key.clone(), values));
            }
        }
        Ok(Self { error, metadata })
    }

    /// First value of a trailing metadata key (case-insensitive).
    pub fn metadata_value(&self, key: &str) -> Option<&str> {
        self.metadata
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .and_then(|(_, v)| v.first())
            .map(String::as_str)
    }

    /// The JSON payload (server side).
    pub fn to_json(&self) -> String {
        let mut map = Map::new();
        if let Some(error) = &self.error {
            map.insert("error".to_owned(), error.to_value());
        }
        if !self.metadata.is_empty() {
            let mut m = Map::new();
            for (key, values) in &self.metadata {
                m.insert(key.clone(), Value::Array(values.iter().cloned().map(Value::String).collect()));
            }
            map.insert("metadata".to_owned(), Value::Object(m));
        }
        Value::Object(map).to_string()
    }

    /// `Ok(())` for a clean end, the error otherwise.
    pub fn into_result(self) -> Result<(), ConnectError> {
        self.error.map_or(Ok(()), Err)
    }
}

// -------------------------------------------------------------------------------------------
// Envelope encoding
// -------------------------------------------------------------------------------------------

/// The 5-byte prefix of an envelope.
pub const fn envelope_header(flags: u8, len: u32) -> [u8; ENVELOPE_HEADER_LEN] {
    let l = len.to_be_bytes();
    [flags, l[0], l[1], l[2], l[3]]
}

/// Appends one envelope with the given flags and payload.
///
/// # Panics
/// If the payload is 4 GiB or longer.
pub fn encode_envelope(flags: u8, payload: &[u8], out: &mut Vec<u8>) {
    let len = u32::try_from(payload.len()).expect("envelope payload over 4 GiB");
    out.extend_from_slice(&envelope_header(flags, len));
    out.extend_from_slice(payload);
}

/// Appends one uncompressed data envelope holding `message`.
pub fn encode_message(message: &impl Message, out: &mut Vec<u8>) {
    let len = message.encoded_len();
    out.reserve(ENVELOPE_HEADER_LEN + len);
    out.extend_from_slice(&envelope_header(0, u32::try_from(len).expect("message over 4 GiB")));
    message.encode_raw(out);
}

/// One uncompressed data envelope holding `message`: the whole body of a server-streaming
/// request.
pub fn message_envelope(message: &impl Message) -> Vec<u8> {
    let mut out = Vec::new();
    encode_message(message, &mut out);
    out
}

/// Appends the end-of-stream envelope (server side).
pub fn encode_end_stream(end: &EndStream, out: &mut Vec<u8>) {
    encode_envelope(FLAG_END_STREAM, end.to_json().as_bytes(), out);
}

// -------------------------------------------------------------------------------------------
// Envelope decoding
// -------------------------------------------------------------------------------------------

/// What [`EnvelopeParser::feed`] found at the start of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeEvent<'a> {
    /// The 5-byte prefix of a new envelope is complete.
    Header { flags: u8, len: u32 },
    /// The next piece of the current payload, borrowed from the input. Never empty.
    Data(&'a [u8]),
    /// The current envelope is complete (also reported for an empty payload).
    End { flags: u8 },
}

/// Allocation-free incremental parser of an envelope stream. Works on arbitrary splits of the
/// byte stream: envelope boundaries and transport chunk boundaries are unrelated.
///
/// ```
/// use grokpb::connect::{EnvelopeEvent, EnvelopeParser};
/// let wire = [0u8, 0, 0, 0, 3, b'a', b'b', b'c'];
/// let mut parser = EnvelopeParser::new();
/// let mut payload = Vec::new();
/// for chunk in wire.chunks(2) {
///     let mut rest = chunk;
///     while !rest.is_empty() {
///         let (used, event) = parser.feed(rest);
///         rest = &rest[used..];
///         if let Some(EnvelopeEvent::Data(piece)) = event {
///             payload.extend_from_slice(piece);
///         }
///     }
/// }
/// assert_eq!(payload, b"abc");
/// assert!(parser.at_boundary());
/// ```
#[derive(Debug, Clone, Default)]
pub struct EnvelopeParser {
    header: [u8; ENVELOPE_HEADER_LEN],
    header_len: u8,
    in_payload: bool,
    remaining: u32,
}

impl EnvelopeParser {
    pub const fn new() -> Self {
        Self { header: [0; ENVELOPE_HEADER_LEN], header_len: 0, in_payload: false, remaining: 0 }
    }

    /// Consumes a prefix of `input` and reports at most one event. Returns the number of bytes
    /// consumed; call again with the rest until it is empty. `(0, None)` is returned only for
    /// an empty input.
    pub fn feed<'a>(&mut self, input: &'a [u8]) -> (usize, Option<EnvelopeEvent<'a>>) {
        if self.in_payload {
            if self.remaining == 0 {
                // The payload is complete (or empty): report the end without consuming input.
                return (0, self.take_end());
            }
            if input.is_empty() {
                return (0, None);
            }
            let take = input.len().min(self.remaining as usize);
            self.remaining -= take as u32;
            return (take, Some(EnvelopeEvent::Data(&input[..take])));
        }
        let have = self.header_len as usize;
        let take = input.len().min(ENVELOPE_HEADER_LEN - have);
        self.header[have..have + take].copy_from_slice(&input[..take]);
        self.header_len += take as u8;
        if (self.header_len as usize) < ENVELOPE_HEADER_LEN {
            return (take, None);
        }
        let len = u32::from_be_bytes([self.header[1], self.header[2], self.header[3], self.header[4]]);
        self.remaining = len;
        self.in_payload = true;
        (take, Some(EnvelopeEvent::Header { flags: self.header[0], len }))
    }

    /// Reports the [`EnvelopeEvent::End`] that is due once the last payload byte was consumed,
    /// if any. [`EnvelopeParser::feed`] reports it on its next call anyway; this lets a caller
    /// act on a complete envelope at once when the transport has no more bytes for now.
    pub fn take_end(&mut self) -> Option<EnvelopeEvent<'static>> {
        if self.in_payload && self.remaining == 0 {
            self.in_payload = false;
            self.header_len = 0;
            Some(EnvelopeEvent::End { flags: self.header[0] })
        } else {
            None
        }
    }

    /// True between envelopes: a stream that ends here was not cut inside an envelope.
    /// (Whether it ended properly is a separate question: the last envelope must have had
    /// [`FLAG_END_STREAM`].)
    pub fn at_boundary(&self) -> bool {
        if self.in_payload {
            self.remaining == 0
        } else {
            self.header_len == 0
        }
    }
}

/// A complete envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub flags: u8,
    pub payload: Vec<u8>,
}

impl Envelope {
    pub fn is_end_stream(&self) -> bool {
        self.flags & FLAG_END_STREAM != 0
    }

    pub fn is_compressed(&self) -> bool {
        self.flags & FLAG_COMPRESSED != 0
    }

    /// Decodes the payload of a data envelope.
    pub fn decode<M: Message + Default>(&self) -> Result<M, prost::DecodeError> {
        M::decode(self.payload.as_slice())
    }

    /// Parses the trailer of an end-of-stream envelope.
    pub fn end_stream(&self) -> Result<EndStream, InvalidEndStream> {
        EndStream::parse(&self.payload)
    }
}

/// Why an envelope stream could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvelopeError {
    /// An envelope announced a payload longer than the decoder's limit.
    TooLarge { len: u32, max: u32 },
    /// The stream ended inside an envelope.
    Truncated,
}

impl fmt::Display for EnvelopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EnvelopeError::TooLarge { len, max } => write!(f, "envelope of {len} bytes exceeds the limit of {max}"),
            EnvelopeError::Truncated => f.write_str("stream ended inside an envelope"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for EnvelopeError {}

/// Buffering decoder: collects each payload and yields whole envelopes.
#[derive(Debug, Clone)]
pub struct EnvelopeDecoder {
    parser: EnvelopeParser,
    payload: Vec<u8>,
    max_len: u32,
    queue: Vec<u8>,
}

impl EnvelopeDecoder {
    /// A decoder that refuses envelopes longer than `max_len` bytes.
    pub fn new(max_len: u32) -> Self {
        Self { parser: EnvelopeParser::new(), payload: Vec::new(), max_len, queue: Vec::new() }
    }

    /// Consumes a prefix of `input`, at most up to the end of one envelope. Returns the number
    /// of bytes consumed and the envelope if one was completed. Call again with the rest.
    pub fn feed(&mut self, input: &[u8]) -> Result<(usize, Option<Envelope>), EnvelopeError> {
        let mut used = 0;
        loop {
            let (n, event) = self.parser.feed(&input[used..]);
            used += n;
            match event {
                Some(EnvelopeEvent::Header { len, .. }) => {
                    if len > self.max_len {
                        return Err(EnvelopeError::TooLarge { len, max: self.max_len });
                    }
                    self.payload = Vec::with_capacity(len as usize);
                }
                Some(EnvelopeEvent::Data(piece)) => self.payload.extend_from_slice(piece),
                Some(EnvelopeEvent::End { flags }) => {
                    let payload = core::mem::take(&mut self.payload);
                    return Ok((used, Some(Envelope { flags, payload })));
                }
                None => {}
            }
            if used == input.len() {
                if let Some(EnvelopeEvent::End { flags }) = self.parser.take_end() {
                    let payload = core::mem::take(&mut self.payload);
                    return Ok((used, Some(Envelope { flags, payload })));
                }
                return Ok((used, None));
            }
        }
    }

    /// Queues `input` for [`EnvelopeDecoder::next_envelope`]. Convenience for callers that
    /// prefer a push/pull interface over [`EnvelopeDecoder::feed`]; it copies the input once.
    pub fn push(&mut self, input: &[u8]) {
        self.queue.extend_from_slice(input);
    }

    /// The next complete envelope from the bytes queued with [`EnvelopeDecoder::push`].
    pub fn next_envelope(&mut self) -> Result<Option<Envelope>, EnvelopeError> {
        let queue = core::mem::take(&mut self.queue);
        let mut used = 0;
        let mut found = None;
        while used < queue.len() && found.is_none() {
            let (n, envelope) = self.feed(&queue[used..])?;
            used += n;
            found = envelope;
        }
        self.queue = queue[used..].to_vec();
        Ok(found)
    }

    /// Call when the transport reports the end of the body: an error if it ended inside an
    /// envelope.
    pub fn finish(&self) -> Result<(), EnvelopeError> {
        if self.parser.at_boundary() && self.queue.is_empty() {
            Ok(())
        } else {
            Err(EnvelopeError::Truncated)
        }
    }
}

/// Splits a complete body into envelopes. For tests and small buffered responses.
pub fn decode_envelopes(body: &[u8], max_len: u32) -> Result<Vec<Envelope>, EnvelopeError> {
    let mut decoder = EnvelopeDecoder::new(max_len);
    let mut out = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let (used, envelope) = decoder.feed(rest)?;
        rest = &rest[used..];
        out.extend(envelope);
    }
    decoder.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aiserver::v1 as pb;
    use alloc::vec;

    fn watch_event(pending: u32) -> pb::WatchGrokBotUserComputerRequestsEvent {
        use pb::watch_grok_bot_user_computer_requests_event::Event;
        pb::WatchGrokBotUserComputerRequestsEvent {
            event: Some(Event::Heartbeat(pb::WatchGrokBotUserComputerHeartbeat { pending_request_count: pending })),
        }
    }

    fn sample_stream() -> Vec<u8> {
        let mut wire = Vec::new();
        encode_message(&watch_event(0), &mut wire); // heartbeat with default field: 2-byte body
        encode_message(&watch_event(300), &mut wire);
        encode_envelope(0, &[], &mut wire); // empty payload
        encode_envelope(0, &vec![0xAB; 70_000], &mut wire); // larger than any chunk
        encode_end_stream(&EndStream::ok(), &mut wire);
        wire
    }

    #[test]
    fn code_names_and_statuses() {
        for code in Code::ALL {
            assert_eq!(Code::parse(code.as_str()), Some(code));
        }
        assert_eq!(Code::parse("nope"), None);
        let statuses: Vec<u16> = Code::ALL.iter().map(|c| c.http_status()).collect();
        assert_eq!(statuses, [499, 500, 400, 504, 404, 409, 403, 429, 400, 409, 400, 501, 500, 503, 500, 401]);
        assert_eq!(Code::from_http_status(400), Code::Internal);
        assert_eq!(Code::from_http_status(401), Code::Unauthenticated);
        assert_eq!(Code::from_http_status(403), Code::PermissionDenied);
        assert_eq!(Code::from_http_status(404), Code::Unimplemented);
        for s in [429, 502, 503, 504] {
            assert_eq!(Code::from_http_status(s), Code::Unavailable);
        }
        assert_eq!(Code::from_http_status(500), Code::Unknown);
        assert_eq!(Code::Unauthenticated as u8, 16);
    }

    #[test]
    fn header_layout() {
        assert_eq!(envelope_header(2, 0x0102_0304), [2, 1, 2, 3, 4]);
        let mut out = Vec::new();
        encode_envelope(0, b"xyz", &mut out);
        assert_eq!(out, [0, 0, 0, 0, 3, b'x', b'y', b'z']);
        // The request of a server-streaming call: exactly one envelope with flags 0.
        let req = pb::PollGrokBotUserComputerRequestsRequest { machine_id: "m".into(), limit: 64, ..Default::default() };
        let body = message_envelope(&req);
        assert_eq!(body[0], 0);
        assert_eq!(u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize, body.len() - 5);
        assert_eq!(pb::PollGrokBotUserComputerRequestsRequest::decode(&body[5..]).unwrap(), req);
    }

    #[test]
    fn decoder_handles_every_split() {
        let wire = sample_stream();
        let whole = decode_envelopes(&wire, 1 << 20).unwrap();
        assert_eq!(whole.len(), 5);
        assert_eq!(whole[0].decode::<pb::WatchGrokBotUserComputerRequestsEvent>().unwrap(), watch_event(0));
        assert_eq!(whole[1].decode::<pb::WatchGrokBotUserComputerRequestsEvent>().unwrap(), watch_event(300));
        assert!(whole[2].payload.is_empty() && !whole[2].is_end_stream());
        assert_eq!(whole[3].payload.len(), 70_000);
        assert!(whole[4].is_end_stream());
        assert_eq!(whole[4].end_stream().unwrap(), EndStream::ok());

        for chunk in [1usize, 2, 3, 4, 5, 6, 7, 11, 64, 4096, 65_536] {
            let mut decoder = EnvelopeDecoder::new(1 << 20);
            let mut got = Vec::new();
            for piece in wire.chunks(chunk) {
                let mut rest = piece;
                while !rest.is_empty() {
                    let (used, envelope) = decoder.feed(rest).unwrap();
                    rest = &rest[used..];
                    got.extend(envelope);
                }
            }
            decoder.finish().unwrap();
            assert_eq!(got, whole, "chunk size {chunk}");
        }
    }

    #[test]
    fn decoder_completes_an_envelope_without_waiting_for_more_bytes() {
        // A watch event must be delivered as soon as its last byte arrives, not when the next
        // envelope starts: the stream may then be silent for seconds.
        let mut wire = Vec::new();
        encode_message(&watch_event(7), &mut wire);
        let mut decoder = EnvelopeDecoder::new(1024);
        let (used, envelope) = decoder.feed(&wire[..wire.len() - 1]).unwrap();
        assert_eq!((used, envelope), (wire.len() - 1, None));
        let (used, envelope) = decoder.feed(&wire[wire.len() - 1..]).unwrap();
        assert_eq!(used, 1);
        assert_eq!(envelope.unwrap().decode::<pb::WatchGrokBotUserComputerRequestsEvent>().unwrap(), watch_event(7));
        decoder.finish().unwrap();
        // Same for an empty payload: complete with the fifth header byte.
        let (used, envelope) = decoder.feed(&[0, 0, 0, 0, 0]).unwrap();
        assert_eq!(used, 5);
        assert_eq!(envelope, Some(Envelope { flags: 0, payload: vec![] }));
    }

    #[test]
    fn push_pull_interface() {
        let wire = sample_stream();
        let mut decoder = EnvelopeDecoder::new(1 << 20);
        let mut count = 0;
        for piece in wire.chunks(1000) {
            decoder.push(piece);
            while let Some(envelope) = decoder.next_envelope().unwrap() {
                count += 1;
                if count == 5 {
                    assert!(envelope.is_end_stream());
                }
            }
        }
        assert_eq!(count, 5);
        decoder.finish().unwrap();
    }

    #[test]
    fn parser_streams_large_payloads_without_buffering() {
        let wire = sample_stream();
        for chunk in [1usize, 5, 13, 1500, 16_384] {
            let mut parser = EnvelopeParser::new();
            let mut headers = Vec::new();
            let mut ends = Vec::new();
            let mut sizes: Vec<usize> = Vec::new();
            for piece in wire.chunks(chunk) {
                let mut rest = piece;
                loop {
                    let (used, event) = parser.feed(rest);
                    rest = &rest[used..];
                    match event {
                        Some(EnvelopeEvent::Header { flags, len }) => {
                            headers.push((flags, len));
                            sizes.push(0);
                        }
                        Some(EnvelopeEvent::Data(d)) => {
                            assert!(!d.is_empty() && d.len() <= chunk);
                            *sizes.last_mut().unwrap() += d.len();
                        }
                        Some(EnvelopeEvent::End { flags }) => ends.push(flags),
                        None => {}
                    }
                    if rest.is_empty() && event.is_none() {
                        break;
                    }
                }
            }
            assert_eq!(headers.len(), 5, "chunk {chunk}");
            assert_eq!(headers[3], (0, 70_000));
            assert_eq!(sizes, [2, 5, 0, 70_000, 2]);
            assert_eq!(ends, [0, 0, 0, 0, FLAG_END_STREAM]);
            assert!(parser.at_boundary());
        }
    }

    #[test]
    fn truncation_and_limits() {
        let wire = sample_stream();
        assert_eq!(decode_envelopes(&wire[..wire.len() - 1], 1 << 20), Err(EnvelopeError::Truncated));
        assert_eq!(decode_envelopes(&wire[..3], 1 << 20), Err(EnvelopeError::Truncated));
        assert_eq!(decode_envelopes(&wire, 1000), Err(EnvelopeError::TooLarge { len: 70_000, max: 1000 }));
        assert_eq!(decode_envelopes(&[], 10), Ok(vec![]));
        let mut parser = EnvelopeParser::new();
        assert_eq!(parser.feed(&[]), (0, None));
        assert!(parser.at_boundary());
        parser.feed(&[0, 0]);
        assert!(!parser.at_boundary());
    }

    #[test]
    fn end_stream_trailers() {
        assert_eq!(EndStream::parse(b"{}").unwrap(), EndStream::ok());
        assert_eq!(EndStream::parse(b"").unwrap(), EndStream::ok());
        assert_eq!(EndStream::parse(b"[]"), Err(InvalidEndStream));
        assert_eq!(EndStream::parse(b"{\"error\""), Err(InvalidEndStream));

        let text = br#"{"error":{"code":"unauthenticated","message":"credential rejected","details":[
            {"type":"aiserver.v1.ErrorDetails","value":"CB4","debug":{"error":"ERROR_OUTDATED_CLIENT"}},
            {"type":"x","value":"***"},{"type":7}]},
            "metadata":{"x-grok-bot-refusal":["voice_mint_rejected_429"],"Retry-After":["30","60"],"odd":"one"}}"#;
        let end = EndStream::parse(text).unwrap();
        let error = end.error.clone().unwrap();
        assert_eq!(error.code, Code::Unauthenticated);
        assert_eq!(error.message, "credential rejected");
        assert_eq!(error.details.len(), 1);
        assert_eq!(error.error_details_code(), 30);
        assert_eq!(end.metadata_value("retry-after"), Some("30"));
        assert_eq!(end.metadata_value("X-Grok-Bot-Refusal"), Some("voice_mint_rejected_429"));
        assert_eq!(end.metadata_value("odd"), Some("one"));
        assert_eq!(end.metadata_value("missing"), None);
        assert_eq!(end.clone().into_result(), Err(error));

        // Server side: what we write parses back to the same value.
        let again = EndStream::parse(end.to_json().as_bytes()).unwrap();
        assert_eq!(again.error, end.error);
        assert_eq!(again.metadata_value("retry-after"), Some("30"));
        assert_eq!(EndStream::ok().to_json(), "{}");
        let mut wire = Vec::new();
        encode_end_stream(&EndStream::error(ConnectError::new(Code::Unavailable, "")), &mut wire);
        assert_eq!(wire[0], FLAG_END_STREAM);
        assert_eq!(&wire[5..], br#"{"error":{"code":"unavailable"}}"#);
    }

    #[test]
    fn unary_errors() {
        let removed = ConnectError::new(Code::FailedPrecondition, "computer removed")
            .with_detail(type_names::COMPUTER_REMOVED, &pb::GrokBotUserComputerRemovedDetail {});
        let json = removed.to_json();
        assert_eq!(
            json,
            r#"{"code":"failed_precondition","details":[{"type":"aiserver.v1.GrokBotUserComputerRemovedDetail","value":""}],"message":"computer removed"}"#
        );
        let parsed = ConnectError::from_json(json.as_bytes()).unwrap();
        assert_eq!(parsed, removed);
        assert!(parsed.has_detail(type_names::COMPUTER_REMOVED));
        assert!(parsed.detail::<pb::GrokBotUserComputerRemovedDetail>(type_names::COMPUTER_REMOVED).is_some());

        // The code in the body wins over the HTTP status.
        let e = ConnectError::from_http_response(503, br#"{"code":"resource_exhausted","message":"slow down"}"#);
        assert_eq!((e.code, e.message.as_str()), (Code::ResourceExhausted, "slow down"));
        // No Connect body: infer from the status.
        assert_eq!(ConnectError::from_http_response(502, b"<html>bad gateway</html>").code, Code::Unavailable);
        assert_eq!(ConnectError::from_http_response(404, b"").code, Code::Unimplemented);
        // A JSON object without a code keeps the inferred one.
        assert_eq!(ConnectError::from_http_response(401, br#"{"error":"invalid_dpop_proof"}"#).code, Code::Unauthenticated);
        assert_eq!(ConnectError::from_json(b"not json"), None);
        assert_eq!(ConnectError::from_json(br#"{"code":"martian"}"#).unwrap().code, Code::Unknown);

        // GitHub errors are "foreign": no token refresh.
        for n in 46..=49 {
            assert!(ConnectError::new(Code::Unauthenticated, "").with_error_details(n).is_foreign_auth());
        }
        assert!(!ConnectError::new(Code::Unauthenticated, "").with_error_details(30).is_foreign_auth());
        assert!(!ConnectError::new(Code::Unauthenticated, "").is_foreign_auth());
        assert!(!ConnectError::new(Code::PermissionDenied, "").with_error_details(46).is_foreign_auth());
        assert_eq!(alloc::format!("{}", ConnectError::new(Code::Internal, "boom")), "internal: boom");
    }

    #[test]
    fn padded_detail_values_are_accepted() {
        let details = pb::ErrorDetails { error: 46, details: None, is_expected: Some(true) };
        let padded = b64::encode(&details.encode_to_vec());
        assert!(padded.ends_with('='));
        let body = alloc::format!(r#"{{"code":"unauthenticated","details":[{{"type":"aiserver.v1.ErrorDetails","value":"{padded}"}}]}}"#);
        let e = ConnectError::from_json(body.as_bytes()).unwrap();
        assert_eq!(e.detail::<pb::ErrorDetails>(type_names::ERROR_DETAILS), Some(details));
        assert!(e.is_foreign_auth());
    }
}

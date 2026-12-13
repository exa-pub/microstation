//! The Connect protocol as the Grok Bot backend uses it (spec §2.3–§2.5): unary calls with
//! binary protobuf bodies, server-streaming calls with 5-byte envelopes, the JSON error body,
//! and the request-header profiles.

use alloc::string::String;
use alloc::vec::Vec;

use embassy_time::Duration;
use grokpb::connect::{self as wire, Code, ConnectError, EndStream, EnvelopeEvent, EnvelopeParser};
use grokpb::{profile, Message};

use crate::error::{Error, ProtocolError, Result};
use crate::http::{
    Connector, ContentType, HeadWriter, HttpConn, Method, Pair, Request, RequestBody, ResponseHead,
};
use crate::time::TimeBase;

/// Largest error body read from a failed call.
const MAX_ERROR_BODY: usize = 16 * 1024;
/// Largest end-of-stream trailer accepted.
const MAX_TRAILER: u32 = 16 * 1024;

/// The identity the client presents in its headers. Both values are runtime settings: the
/// version follows the service's protocol releases.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    /// `x-cursor-client-version`: the desktop version whose protocol is spoken (`1.9.0`).
    pub version: String,
    /// `x-cursor-client-os` (`linux`).
    pub os: String,
    user_agent: String,
}

impl ClientInfo {
    /// `version` is cut to `MAJOR.MINOR.PATCH` (a pre-release suffix is dropped).
    pub fn new(version: &str, os: &str) -> Self {
        let version: String = version.split(['-', '+']).next().unwrap_or(version).into();
        let user_agent = profile::rpc_user_agent(&version);
        Self {
            version,
            os: os.into(),
            user_agent,
        }
    }

    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }
}

/// The per-call values of header profile B (user RPCs).
#[derive(Clone, PartialEq, Eq)]
pub struct UserHeaders {
    pub token: String,
    pub team_id: Option<i64>,
    pub checksum: String,
    pub ghost_mode: bool,
    pub request_id: String,
}

impl core::fmt::Debug for UserHeaders {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UserHeaders")
            .field("token", &"<redacted>")
            .field("team_id", &self.team_id)
            .field("checksum", &"<redacted>")
            .field("ghost_mode", &self.ghost_mode)
            .field("request_id", &self.request_id)
            .finish()
    }
}

/// Which header profile a call carries.
#[derive(Debug, Clone, Copy)]
pub enum Auth<'a> {
    /// Profile A: the computer channel. Authentication is the credential in the body; no
    /// user-scoped header may be present.
    Computer,
    /// Profile B: bearer token, checksum, ghost mode, request id.
    User(&'a UserHeaders),
}

/// Writes the header lines of profile A or B (everything except `Host` and the body framing).
pub fn write_profile(
    h: &mut HeadWriter<'_>,
    info: &ClientInfo,
    auth: &Auth<'_>,
    content_type: &str,
) {
    h.header("User-Agent", &info.user_agent);
    h.header("X-Cursor-Client-Type", profile::CLIENT_TYPE);
    h.header("X-Cursor-Client-Version", &info.version);
    h.header("X-Cursor-Client-Os", &info.os);
    h.header("X-Cursor-Client-App", profile::CLIENT_APP);
    h.header("X-Cursor-Client-Source", profile::CLIENT_SOURCE);
    h.header("X-Sand-Box-Namespace", profile::BOX_NAMESPACE);
    h.header("Connect-Protocol-Version", wire::PROTOCOL_VERSION);
    h.header("Content-Type", content_type);
    if let Auth::User(u) = auth {
        h.header_fmt("Authorization", format_args!("Bearer {}", u.token));
        if let Some(team) = u.team_id.filter(|t| *t > 0) {
            h.header_fmt("X-Cursor-Team-Id", format_args!("{team}"));
        }
        h.header("X-Cursor-Checksum", &u.checksum);
        h.header("X-Ghost-Mode", if u.ghost_mode { "true" } else { "false" });
        h.header("X-Request-Id", &u.request_id);
    }
}

/// Options of one call.
#[derive(Debug, Clone, Copy)]
pub struct CallOpts<'a> {
    /// Deadline for the whole call (for calls whose response is streamed by the caller: up to
    /// the response head).
    pub timeout: Option<Duration>,
    /// Largest response message accepted by the buffering variants.
    pub max_response: usize,
    /// Additional request headers (`x-cursor-timezone`, ...).
    pub extra: &'a [(&'a str, &'a str)],
    /// A response header (lower-case name) to return in [`CallMeta::captured`]; `""` = none.
    pub capture: &'a str,
}

impl Default for CallOpts<'_> {
    fn default() -> Self {
        Self {
            timeout: Some(Duration::from_secs(20)),
            max_response: 64 * 1024,
            extra: &[],
            capture: "",
        }
    }
}

impl CallOpts<'_> {
    pub fn timeout_secs(secs: u64) -> Self {
        Self {
            timeout: Some(Duration::from_secs(secs)),
            ..Self::default()
        }
    }
}

/// What a call's response headers said, also for failed calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallMeta {
    /// `Retry-After` in seconds.
    pub retry_after: Option<u32>,
    /// Value of the header named by [`CallOpts::capture`].
    pub captured: Option<String>,
    /// How far (ms) the response's `Date` header moved the client's clock estimate;
    /// `u64::MAX` if the time was unknown before.
    pub clock_moved_ms: u64,
}

/// Shared context of all calls.
#[derive(Clone, Copy)]
pub struct Rpc<'a> {
    pub info: &'a ClientInfo,
    pub time: &'a TimeBase<'a>,
}

impl Rpc<'_> {
    fn note(&self, head: &ResponseHead, meta: &mut CallMeta) {
        meta.retry_after = head.retry_after;
        meta.captured = head.captured[0].clone();
        meta.clock_moved_ms = head.date.map_or(0, |d| self.time.observe_date_ms(d));
    }

    /// Sends a unary call and reads the response head. On success the response message is the
    /// connection's pending body, to be read (streamed) by the caller; the deadline is cleared
    /// so that only the inactivity timeout applies to it. Failures are fully consumed and
    /// returned as [`Error::Rpc`].
    pub async fn open_unary<C: Connector, B: RequestBody>(
        &self,
        conn: &mut HttpConn<'_, C>,
        auth: &Auth<'_>,
        path: &str,
        body: &mut B,
        opts: &CallOpts<'_>,
        meta: &mut CallMeta,
    ) -> Result<ResponseHead> {
        conn.set_timeout(opts.timeout);
        let headers = |h: &mut HeadWriter<'_>| {
            write_profile(h, self.info, auth, wire::CONTENT_TYPE_PROTO);
            for (name, value) in opts.extra {
                h.header(name, value);
            }
        };
        let req = Request {
            method: Method::Post,
            path,
            headers: &headers,
            capture: [opts.capture, ""],
        };
        let head = conn.request(&req, body).await?;
        self.note(&head, meta);
        if head.status != 200 {
            return Err(read_error(conn, &head).await);
        }
        if head.content_type != ContentType::Proto {
            conn.close();
            return Err(ProtocolError::UnexpectedContentType.into());
        }
        if head.encoded {
            conn.close();
            return Err(ProtocolError::UnsupportedEncoding.into());
        }
        // The caller streams the body: from here on only the inactivity timeout applies.
        conn.set_deadline(None);
        Ok(head)
    }

    /// A unary call with an already encoded request, returning the encoded response.
    pub async fn unary_bytes<C: Connector, B: RequestBody>(
        &self,
        conn: &mut HttpConn<'_, C>,
        auth: &Auth<'_>,
        path: &str,
        body: &mut B,
        opts: &CallOpts<'_>,
        meta: &mut CallMeta,
    ) -> Result<Vec<u8>> {
        let head = self.open_unary(conn, auth, path, body, opts, meta).await?;
        // The deadline of the call also covers reading a buffered response.
        conn.set_timeout(opts.timeout);
        let mut out = Vec::new();
        if let Some(n) = head.content_length {
            if n > opts.max_response as u64 {
                conn.close();
                return Err(Error::TooLarge);
            }
        }
        conn.read_to_end(&mut out, opts.max_response).await?;
        conn.set_deadline(None);
        Ok(out)
    }

    /// A unary call with typed request and response.
    pub async fn unary<C: Connector, Req: Message, Resp: Message + Default>(
        &self,
        conn: &mut HttpConn<'_, C>,
        auth: &Auth<'_>,
        path: &str,
        req: &Req,
        opts: &CallOpts<'_>,
        meta: &mut CallMeta,
    ) -> Result<Resp> {
        let body = req.encode_to_vec();
        let raw = self
            .unary_bytes(conn, auth, path, &mut body.as_slice(), opts, meta)
            .await?;
        Resp::decode(raw.as_slice()).map_err(|_| ProtocolError::BadProto.into())
    }

    /// Opens a server-streaming call: sends the single request message and reads the response
    /// head. Afterwards the envelopes are read with [`next_envelope`]. `timeout` bounds the
    /// time until the response head; reads after that are bounded by the caller.
    pub async fn open_stream<C: Connector, Req: Message>(
        &self,
        conn: &mut HttpConn<'_, C>,
        auth: &Auth<'_>,
        path: &str,
        req: &Req,
        timeout: Duration,
    ) -> Result<()> {
        conn.set_timeout(Some(timeout));
        let message = req.encode_to_vec();
        let prefix = wire::envelope_header(0, message.len() as u32);
        let headers = |h: &mut HeadWriter<'_>| {
            write_profile(h, self.info, auth, wire::CONTENT_TYPE_CONNECT_PROTO)
        };
        let request = Request {
            method: Method::Post,
            path,
            headers: &headers,
            capture: ["", ""],
        };
        let head = conn.request(&request, &mut Pair(&prefix, &message)).await?;
        let mut meta = CallMeta::default();
        self.note(&head, &mut meta);
        if head.status != 200 {
            return Err(read_error(conn, &head).await);
        }
        if head.content_type != ContentType::ConnectProto {
            conn.close();
            return Err(ProtocolError::UnexpectedContentType.into());
        }
        if head.encoded {
            conn.close();
            return Err(ProtocolError::UnsupportedEncoding.into());
        }
        conn.set_deadline(None);
        Ok(())
    }
}

/// Reads the body of a failed response and turns it into the error to report.
async fn read_error<C: Connector>(conn: &mut HttpConn<'_, C>, head: &ResponseHead) -> Error {
    let mut body = Vec::new();
    if head.encoded {
        conn.close();
    } else if let Err(e) = conn.read_to_end(&mut body, MAX_ERROR_BODY).await {
        if e != Error::TooLarge {
            return e;
        }
        body.clear();
    }
    conn.set_deadline(None);
    Error::Rpc(ConnectError::from_http_response(head.status, &body))
}

/// One envelope header of a server stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvelopeHead {
    pub flags: u8,
    pub len: u32,
}

impl EnvelopeHead {
    pub fn is_end(&self) -> bool {
        self.flags & wire::FLAG_END_STREAM != 0
    }
}

/// Reads the next envelope header of a server stream. The payload (`len` bytes) is then the
/// next thing on the connection's body: read it with [`read_message`], [`read_end`], or as a
/// stream via [`crate::stream::Take`]. A stream that closes between envelopes without an
/// end-of-stream envelope is reported as `unavailable`, as is one cut inside a header.
pub async fn next_envelope<C: Connector>(conn: &mut HttpConn<'_, C>) -> Result<EnvelopeHead> {
    let mut parser = EnvelopeParser::new();
    loop {
        let piece = conn.fill().await?;
        if piece.is_empty() {
            return Err(Error::Rpc(ConnectError::new(
                Code::Unavailable,
                "stream closed without end-of-stream",
            )));
        }
        // Only the five header bytes go through the parser; the payload stays on the stream.
        let take = piece.len().min(wire::ENVELOPE_HEADER_LEN);
        let (used, header) = match parser.feed(&piece[..take]) {
            (used, Some(EnvelopeEvent::Header { flags, len })) => (used, Some((flags, len))),
            (used, _) => (used, None),
        };
        conn.consume(used);
        if let Some((flags, len)) = header {
            if flags & wire::FLAG_COMPRESSED != 0 {
                conn.close();
                return Err(ProtocolError::UnsupportedEncoding.into());
            }
            return Ok(EnvelopeHead { flags, len });
        }
    }
}

async fn read_payload<C: Connector>(
    conn: &mut HttpConn<'_, C>,
    len: u32,
    max: u32,
    out: &mut Vec<u8>,
) -> Result<()> {
    if len > max {
        conn.close();
        return Err(Error::TooLarge);
    }
    out.clear();
    let mut remaining = len as usize;
    while remaining > 0 {
        let piece = conn.fill().await?;
        if piece.is_empty() {
            return Err(ProtocolError::Truncated.into());
        }
        let n = piece.len().min(remaining);
        out.extend_from_slice(&piece[..n]);
        conn.consume(n);
        remaining -= n;
    }
    Ok(())
}

/// Reads and decodes the payload of a data envelope of at most `max` bytes.
pub async fn read_message<C: Connector, M: Message + Default>(
    conn: &mut HttpConn<'_, C>,
    len: u32,
    max: u32,
) -> Result<M> {
    let mut raw = Vec::new();
    read_payload(conn, len, max, &mut raw).await?;
    M::decode(raw.as_slice()).map_err(|_| ProtocolError::BadProto.into())
}

/// Reads the trailer of the end-of-stream envelope: `Ok` for a clean end, the server's error
/// otherwise.
pub async fn read_end<C: Connector>(conn: &mut HttpConn<'_, C>, len: u32) -> Result<()> {
    let mut raw = Vec::new();
    read_payload(conn, len, MAX_TRAILER, &mut raw).await?;
    // Nothing may follow the trailer; the connection is not reused for another call.
    conn.close();
    let end = EndStream::parse(&raw).map_err(|_| Error::Protocol(ProtocolError::BadEnvelope))?;
    end.into_result().map_err(Error::Rpc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{ConnConfig, ConnRole, Origin};
    use crate::testutil::{block_on, MockConnector, NoClock, Script};
    use alloc::format;
    use alloc::string::ToString;
    use grokpb::aiserver::v1 as pb;

    fn response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn chunked(content_type: &str, body: &[u8], piece: usize) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nTransfer-Encoding: chunked\r\n\r\n"
        )
        .into_bytes();
        for c in body.chunks(piece) {
            out.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
            out.extend_from_slice(c);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"0\r\n\r\n");
        out
    }

    fn user() -> UserHeaders {
        UserHeaders {
            token: "s3cr3t".into(),
            team_id: Some(7),
            checksum: "sum".into(),
            ghost_mode: true,
            request_id: "rid".into(),
        }
    }

    #[test]
    fn unary_success_error_and_profiles() {
        let ok = response(
            "200 OK",
            "application/proto",
            &pb::GetMeResponse {
                auth_id: "me".into(),
                ..Default::default()
            }
            .encode_to_vec(),
        );
        let err = response(
            "401 Unauthorized",
            "application/json",
            ConnectError::new(Code::Unauthenticated, "expired")
                .with_error_details(46)
                .to_json()
                .as_bytes(),
        );
        let lb = response("502 Bad Gateway", "text/html", b"<html>bad gateway</html>");
        let gz = b"HTTP/1.1 200 OK\r\nContent-Type: application/proto\r\nContent-Encoding: gzip\r\nContent-Length: 3\r\n\r\nabc".to_vec();
        let connector = MockConnector::new(Script::per_connection(&[&[&ok, &err, &lb, &gz]]), 13);
        let clock = NoClock;
        let time = TimeBase::new(&clock);
        let info = ClientInfo::new("1.9.0-beta.2", "linux");
        assert_eq!(info.version, "1.9.0");
        let rpc = Rpc {
            info: &info,
            time: &time,
        };
        block_on(async {
            let mut conn = HttpConn::new(
                &connector,
                Origin::parse("https://api.test").unwrap(),
                ConnRole::Unary,
                ConnConfig::default(),
            );
            let mut meta = CallMeta::default();
            let u = user();
            let me: pb::GetMeResponse = rpc
                .unary(
                    &mut conn,
                    &Auth::User(&u),
                    "/aiserver.v1.DashboardService/GetMe",
                    &pb::GetMeRequest::default(),
                    &CallOpts::default(),
                    &mut meta,
                )
                .await
                .unwrap();
            assert_eq!(me.auth_id, "me");

            let e = rpc
                .unary::<_, _, pb::GetMeResponse>(
                    &mut conn,
                    &Auth::Computer,
                    "/x",
                    &pb::GetMeRequest::default(),
                    &CallOpts::default(),
                    &mut meta,
                )
                .await
                .unwrap_err();
            let Error::Rpc(e) = e else { panic!("{e:?}") };
            assert_eq!(
                (e.code, e.message.as_str(), e.is_foreign_auth()),
                (Code::Unauthenticated, "expired", true)
            );

            let e = rpc
                .unary::<_, _, pb::GetMeResponse>(
                    &mut conn,
                    &Auth::Computer,
                    "/x",
                    &pb::GetMeRequest::default(),
                    &CallOpts::default(),
                    &mut meta,
                )
                .await
                .unwrap_err();
            assert!(e.is_code(Code::Unavailable), "{e:?}");

            let e = rpc
                .unary::<_, _, pb::GetMeResponse>(
                    &mut conn,
                    &Auth::Computer,
                    "/x",
                    &pb::GetMeRequest::default(),
                    &CallOpts::default(),
                    &mut meta,
                )
                .await
                .unwrap_err();
            assert_eq!(e, Error::Protocol(ProtocolError::UnsupportedEncoding));
        });
        let sent = String::from_utf8_lossy(&connector.sent(0)).to_string();
        let (first, rest) = sent.split_once("POST /x").unwrap();
        for line in [
            "POST /aiserver.v1.DashboardService/GetMe HTTP/1.1\r\n",
            "Host: api.test\r\n",
            "User-Agent: Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Sand/1.9.0 Safari/537.36\r\n",
            "X-Cursor-Client-Type: sand\r\n",
            "X-Cursor-Client-Version: 1.9.0\r\n",
            "X-Cursor-Client-Os: linux\r\n",
            "X-Cursor-Client-App: grok-bot-desktop\r\n",
            "X-Cursor-Client-Source: sand-desktop\r\n",
            "X-Sand-Box-Namespace: prod\r\n",
            "Connect-Protocol-Version: 1\r\n",
            "Content-Type: application/proto\r\n",
            "Authorization: Bearer s3cr3t\r\n",
            "X-Cursor-Team-Id: 7\r\n",
            "X-Cursor-Checksum: sum\r\n",
            "X-Ghost-Mode: true\r\n",
            "X-Request-Id: rid\r\n",
            "Content-Length: 0\r\n",
        ] {
            assert!(first.contains(line), "missing {line:?} in {first}");
        }
        assert!(!first.to_ascii_lowercase().contains("accept-encoding"));
        // Profile A carries none of the user headers.
        let lower = rest.to_ascii_lowercase();
        for name in [
            "authorization",
            "x-cursor-team-id",
            "x-cursor-checksum",
            "x-ghost-mode",
            "x-request-id",
        ] {
            assert!(!lower.contains(name), "{name} leaked into profile A");
        }
        assert!(format!("{:?}", user()).contains("redacted"));
        assert!(!format!("{:?}", user()).contains("s3cr3t"));
    }

    #[test]
    fn server_stream_envelopes_and_trailers() {
        use pb::watch_grok_bot_user_computer_requests_event::Event;
        let event = |e: Event| pb::WatchGrokBotUserComputerRequestsEvent { event: Some(e) };
        let mut body = Vec::new();
        wire::encode_message(
            &event(Event::Connected(pb::WatchGrokBotUserComputerConnected {
                pending_request_count: 3,
            })),
            &mut body,
        );
        wire::encode_message(
            &event(Event::Notify(pb::WatchGrokBotUserComputerNotify {})),
            &mut body,
        );
        let mut clean = body.clone();
        wire::encode_end_stream(&EndStream::ok(), &mut clean);
        let mut failed = body.clone();
        wire::encode_end_stream(
            &EndStream::error(ConnectError::new(
                Code::Unauthenticated,
                "credential rejected",
            )),
            &mut failed,
        );

        for piece in [1usize, 3, 7, 1000] {
            let script = Script::per_connection(&[
                &[&chunked("application/connect+proto", &clean, piece)],
                &[&chunked("application/connect+proto", &failed, piece)],
                &[&chunked("application/connect+proto", &body, piece)],
                &[&response(
                    "401 Unauthorized",
                    "application/json",
                    br#"{"code":"unauthenticated","message":"no"}"#,
                )],
            ]);
            let connector = MockConnector::new(script, piece + 2);
            let clock = NoClock;
            let time = TimeBase::new(&clock);
            let info = ClientInfo::new("1.9.0", "linux");
            let rpc = Rpc {
                info: &info,
                time: &time,
            };
            block_on(async {
                let origin = Origin::parse("http://api.test").unwrap();
                let req = pb::WatchGrokBotUserComputerRequestsRequest {
                    machine_id: "m".into(),
                    ..Default::default()
                };
                let mut ends = Vec::new();
                for _ in 0..3 {
                    let mut conn = HttpConn::new(
                        &connector,
                        origin.clone(),
                        ConnRole::Watch,
                        ConnConfig::default(),
                    );
                    rpc.open_stream(
                        &mut conn,
                        &Auth::Computer,
                        "/watch",
                        &req,
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap();
                    let mut events = 0;
                    let end = loop {
                        let head = match next_envelope(&mut conn).await {
                            Ok(h) => h,
                            Err(e) => break Err(e),
                        };
                        if head.is_end() {
                            break read_end(&mut conn, head.len).await;
                        }
                        let ev: pb::WatchGrokBotUserComputerRequestsEvent =
                            read_message(&mut conn, head.len, 1024).await.unwrap();
                        assert!(ev.event.is_some());
                        events += 1;
                    };
                    assert_eq!(events, 2);
                    ends.push(end);
                }
                assert_eq!(ends[0], Ok(()));
                assert!(
                    matches!(&ends[1], Err(Error::Rpc(e)) if e.code == Code::Unauthenticated && e.message == "credential rejected")
                );
                assert!(matches!(&ends[2], Err(Error::Rpc(e)) if e.code == Code::Unavailable));
                let mut conn =
                    HttpConn::new(&connector, origin, ConnRole::Watch, ConnConfig::default());
                let e = rpc
                    .open_stream(
                        &mut conn,
                        &Auth::Computer,
                        "/watch",
                        &req,
                        Duration::from_secs(5),
                    )
                    .await
                    .unwrap_err();
                assert!(e.is_code(Code::Unauthenticated));
            });
            let sent = connector.sent(0);
            let text = String::from_utf8_lossy(&sent);
            assert!(text.contains("Content-Type: application/connect+proto\r\n"));
            assert!(text.contains("Content-Length: 8\r\n"), "{text}");
            assert!(sent.ends_with(&[0, 0, 0, 0, 3, 0x0a, 0x01, b'm']));
        }
    }
}

//! HTTP plumbing shared by every handler: the request context, the router, fault application,
//! the request log, and the server side of the Connect protocol (unary and streaming answers).

use std::fmt::Debug;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use grokpb::aiserver::v1::{ai_service, dashboard_service, grok_bot_service};
use grokpb::connect::{self, Code, ConnectError, EndStream};
use grokpb::{type_names, Message};
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode, Version};
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Body as HttpBody, Frame, Incoming, SizeHint};
use tokio::sync::mpsc;

use crate::config::Compression;
use crate::state::{clip, FaultAction, FaultRule, Inner, LogEntry, RequestClass};
use crate::{auth, chats, computer, control, dashboard, speech, voice, web};

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type Body = UnsyncBoxBody<Bytes, BoxError>;

/// Largest request body read into memory.
pub const MAX_BODY: usize = 128 * 1024 * 1024;

pub fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed_unsync()
}

pub fn empty() -> Body {
    full(Bytes::new())
}

/// Which production host a listener stands in for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// `api2.cursor.sh`: auth REST and all RPCs.
    Api,
    /// `cursor.com`: the login page.
    Web,
    /// `api.x.ai`: the realtime voice WebSocket.
    Xai,
    /// The control API (localhost).
    Control,
}

#[derive(Debug)]
pub struct ListenerInfo {
    pub name: String,
    pub tls: bool,
    pub roles: Vec<Role>,
    pub addr: SocketAddr,
}

/// Connect code of an error answer, kept in the response extensions for the log.
#[derive(Clone, Copy)]
struct LoggedCode(Code);

/// Everything a handler may want to know about the request, minus the body.
pub struct Ctx {
    pub inner: Arc<Inner>,
    /// Id of the request in the log.
    pub id: u64,
    pub listener: Arc<ListenerInfo>,
    pub peer: SocketAddr,
    pub method: Method,
    pub path: String,
    pub query: String,
    pub version: Version,
    pub headers: HeaderMap,
    authority: String,
}

impl Ctx {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn scheme(&self) -> &'static str {
        if self.listener.tls {
            "https"
        } else {
            "http"
        }
    }

    /// The host (and port) the client addressed: `Host`, or `:authority` over HTTP/2.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// `scheme://host[:port]` as the client sees this server, lower-case, default port removed:
    /// the form a DPoP `htu` uses.
    pub fn origin(&self) -> String {
        let mut host = self.authority.to_ascii_lowercase();
        let default_port = if self.listener.tls { ":443" } else { ":80" };
        if let Some(stripped) = host.strip_suffix(default_port) {
            host = stripped.to_owned();
        }
        format!("{}://{}", self.scheme(), host)
    }

    pub fn query_param(&self, key: &str) -> Option<String> {
        parse_query(&self.query).into_iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn violation(&self, rule: &str, detail: impl Into<String>) {
        self.inner.violation(self.id, &self.path, rule, detail);
    }

    /// Appends a remark to the request's log entry.
    pub fn note(&self, text: impl AsRef<str>) {
        let mut st = self.inner.st();
        if let Some(entry) = st.log_mut(self.id) {
            if !entry.note.is_empty() {
                entry.note.push_str("; ");
            }
            entry.note.push_str(text.as_ref());
        }
    }

    /// Stores a short rendering of the decoded request in the log.
    pub fn summarize(&self, request: &impl Debug) {
        let text = clip(&format!("{request:?}"), 1500);
        if let Some(entry) = self.inner.st().log_mut(self.id) {
            entry.request = text;
        }
    }

    /// Whether a unary response body should be gzip-compressed.
    pub fn gzip_unary(&self) -> bool {
        self.gzip_for("accept-encoding")
    }

    /// Whether stream messages should be gzip-compressed.
    pub fn gzip_stream(&self) -> bool {
        self.gzip_for("connect-accept-encoding")
    }

    fn gzip_for(&self, header: &str) -> bool {
        match self.inner.cfg().compression {
            Compression::Never => false,
            Compression::Always => true,
            Compression::Advertised => self
                .header(header)
                .is_some_and(|v| v.split(',').any(|e| e.trim().split(';').next() == Some("gzip"))),
        }
    }
}

pub fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

pub fn percent_decode(text: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push(hi << 4 | lo);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(data).expect("gzip to memory");
    enc.finish().expect("gzip to memory")
}

// -------------------------------------------------------------------------------------------
// Connect, server side
// -------------------------------------------------------------------------------------------

/// A Connect error plus response headers (error metadata such as `Retry-After`).
#[derive(Debug, Clone)]
pub struct RpcError {
    pub error: ConnectError,
    pub headers: Vec<(String, String)>,
}

impl RpcError {
    pub fn new(code: Code, message: impl Into<String>) -> Self {
        ConnectError::new(code, message).into()
    }

    pub fn with_header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_owned(), value.into()));
        self
    }
}

impl From<ConnectError> for RpcError {
    fn from(error: ConnectError) -> Self {
        Self { error, headers: Vec::new() }
    }
}

pub type RpcResult<T> = Result<T, RpcError>;

fn response(status: StatusCode, content_type: &str, body: impl Into<Bytes>) -> Response<Body> {
    let mut resp = Response::new(full(body));
    *resp.status_mut() = status;
    if !content_type.is_empty() {
        resp.headers_mut().insert(http::header::CONTENT_TYPE, HeaderValue::from_str(content_type).expect("content type"));
    }
    resp
}

pub fn text_response(status: u16, text: impl Into<String>) -> Response<Body> {
    response(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), "text/plain; charset=utf-8", text.into())
}

pub fn json_response(status: u16, value: &serde_json::Value) -> Response<Body> {
    response(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), "application/json", value.to_string())
}

pub fn html_response(status: u16, html: impl Into<String>) -> Response<Body> {
    response(StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR), "text/html; charset=utf-8", html.into())
}

pub fn bytes_response(content_type: &str, data: impl Into<Bytes>) -> Response<Body> {
    response(StatusCode::OK, content_type, data)
}

fn add_headers(resp: &mut Response<Body>, headers: &[(String, String)]) {
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value)) {
            resp.headers_mut().insert(n, v);
        }
    }
}

/// The unary-style answer for a Connect error: status from the code, JSON body.
pub fn error_response(err: &RpcError) -> Response<Body> {
    let status = StatusCode::from_u16(err.error.code.http_status()).expect("connect status");
    let mut resp = response(status, connect::CONTENT_TYPE_JSON, err.error.to_json());
    add_headers(&mut resp, &err.headers);
    resp.extensions_mut().insert(LoggedCode(err.error.code));
    resp
}

/// A successful unary answer.
pub fn proto_response(ctx: &Ctx, message: &impl Message) -> Response<Body> {
    let raw = message.encode_to_vec();
    if ctx.gzip_unary() && !raw.is_empty() {
        let mut resp = response(StatusCode::OK, connect::CONTENT_TYPE_PROTO, gzip(&raw));
        resp.headers_mut().insert(http::header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        resp
    } else {
        response(StatusCode::OK, connect::CONTENT_TYPE_PROTO, raw)
    }
}

/// Checks the request framing of a Connect call and returns the decoded request message.
fn decode_unary<Req: Message + Default + Debug>(ctx: &Ctx, body: &Bytes) -> Result<Req, Response<Body>> {
    if ctx.method != Method::POST {
        let mut resp = text_response(405, "Connect calls are POST");
        resp.headers_mut().insert(http::header::ALLOW, HeaderValue::from_static("POST"));
        return Err(resp);
    }
    let content_type = ctx.header("content-type").unwrap_or_default();
    if content_type != connect::CONTENT_TYPE_PROTO {
        ctx.violation("connect/content-type", format!("unary call with content-type {content_type:?}, want application/proto"));
        let mut resp = text_response(415, "unsupported content type");
        resp.headers_mut().insert("accept-post", HeaderValue::from_static("application/proto"));
        return Err(resp);
    }
    check_protocol_version(ctx);
    if let Some(enc) = ctx.header("content-encoding").filter(|e| *e != "identity") {
        ctx.violation("connect/request-compressed", format!("request has content-encoding {enc:?}; clients never compress"));
        return Err(error_response(&RpcError::new(Code::Unimplemented, format!("unknown compression {enc:?}"))));
    }
    match Req::decode(body.as_ref()) {
        Ok(req) => {
            ctx.summarize(&req);
            Ok(req)
        }
        Err(e) => {
            ctx.violation("connect/undecodable-request", e.to_string());
            Err(error_response(&RpcError::new(Code::InvalidArgument, format!("cannot decode request: {e}"))))
        }
    }
}

fn check_protocol_version(ctx: &Ctx) {
    if ctx.header(connect::PROTOCOL_VERSION_HEADER) != Some(connect::PROTOCOL_VERSION) {
        ctx.violation("connect/protocol-version", "missing header Connect-Protocol-Version: 1");
    }
}

/// Serves a unary Connect call with a synchronous handler.
pub fn unary<Req, Resp>(ctx: &Ctx, body: &Bytes, handler: impl FnOnce(&Ctx, Req) -> RpcResult<Resp>) -> Response<Body>
where
    Req: Message + Default + Debug,
    Resp: Message,
{
    let req = match decode_unary::<Req>(ctx, body) {
        Ok(req) => req,
        Err(resp) => return resp,
    };
    match handler(ctx, req) {
        Ok(resp) => proto_response(ctx, &resp),
        Err(err) => error_response(&err),
    }
}

/// Reads the single request message of a server-streaming call.
pub fn decode_stream_request<Req: Message + Default + Debug>(ctx: &Ctx, body: &Bytes) -> Result<Req, Response<Body>> {
    if ctx.method != Method::POST {
        return Err(text_response(405, "Connect calls are POST"));
    }
    let content_type = ctx.header("content-type").unwrap_or_default();
    if content_type != connect::CONTENT_TYPE_CONNECT_PROTO {
        ctx.violation(
            "connect/content-type",
            format!("streaming call with content-type {content_type:?}, want application/connect+proto"),
        );
        return Err(text_response(415, "unsupported content type"));
    }
    check_protocol_version(ctx);
    let envelopes = match connect::decode_envelopes(body, MAX_BODY as u32) {
        Ok(e) => e,
        Err(e) => {
            ctx.violation("connect/bad-envelope", e.to_string());
            return Err(stream_error_response(ctx, RpcError::new(Code::InvalidArgument, format!("bad request envelope: {e}"))));
        }
    };
    if envelopes.len() != 1 || envelopes[0].flags != 0 {
        ctx.violation(
            "connect/request-envelopes",
            format!("server-streaming request must be exactly one envelope with flags 0, got {}", envelopes.len()),
        );
        return Err(stream_error_response(ctx, RpcError::new(Code::InvalidArgument, "expected exactly one request message")));
    }
    match envelopes[0].decode::<Req>() {
        Ok(req) => {
            ctx.summarize(&req);
            Ok(req)
        }
        Err(e) => Err(stream_error_response(ctx, RpcError::new(Code::InvalidArgument, format!("cannot decode request: {e}")))),
    }
}

/// A streaming response that consists only of the end-of-stream envelope carrying `err`:
/// how connect servers report an error of a streaming handler (HTTP status 200).
pub fn stream_error_response(ctx: &Ctx, err: RpcError) -> Response<Body> {
    let mut wire = Vec::new();
    let mut end = EndStream::error(err.error.clone());
    for (k, v) in &err.headers {
        end.metadata.push((k.clone(), vec![v.clone()]));
    }
    connect::encode_end_stream(&end, &mut wire);
    let mut resp = response(StatusCode::OK, connect::CONTENT_TYPE_CONNECT_PROTO, wire);
    stream_headers(ctx, &mut resp, false);
    resp.extensions_mut().insert(LoggedCode(err.error.code));
    resp
}

fn stream_headers(ctx: &Ctx, resp: &mut Response<Body>, gzip: bool) {
    let _ = ctx;
    if gzip {
        resp.headers_mut().insert("connect-content-encoding", HeaderValue::from_static("gzip"));
    }
    resp.headers_mut().insert("connect-accept-encoding", HeaderValue::from_static("gzip"));
}

/// Sending half of a streaming response.
pub struct StreamTx {
    tx: mpsc::Sender<Result<Frame<Bytes>, BoxError>>,
    gzip: bool,
}

impl StreamTx {
    /// Sends one message. `false` once the client is gone.
    pub async fn send(&self, message: &impl Message) -> bool {
        let raw = message.encode_to_vec();
        let mut wire = Vec::with_capacity(raw.len() + connect::ENVELOPE_HEADER_LEN);
        if self.gzip && !raw.is_empty() {
            connect::encode_envelope(connect::FLAG_COMPRESSED, &gzip(&raw), &mut wire);
        } else {
            connect::encode_envelope(0, &raw, &mut wire);
        }
        self.send_raw(wire).await
    }

    /// Sends bytes as they are (for tests of odd framing).
    pub async fn send_raw(&self, wire: Vec<u8>) -> bool {
        self.tx.send(Ok(Frame::data(Bytes::from(wire)))).await.is_ok()
    }

    /// Ends the stream with the end-of-stream envelope.
    pub async fn end(self, end: EndStream) {
        let mut wire = Vec::new();
        connect::encode_end_stream(&end, &mut wire);
        let _ = self.tx.send(Ok(Frame::data(Bytes::from(wire)))).await;
    }

    /// Cuts the connection without an end-of-stream envelope.
    pub async fn abort(self) {
        // Let what was sent so far reach the client; an immediate reset could overtake it.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = self.tx.send(Err("fakegrok: stream aborted on purpose".into())).await;
    }

    /// Resolves when the client has gone away.
    pub async fn closed(&self) {
        self.tx.closed().await;
    }
}

struct ChannelBody {
    rx: mpsc::Receiver<Result<Frame<Bytes>, BoxError>>,
}

impl HttpBody for ChannelBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        self.rx.poll_recv(cx)
    }
}

/// Starts a streaming response. The handler keeps the [`StreamTx`] and writes from a task.
pub fn stream_response(ctx: &Ctx) -> (Response<Body>, StreamTx) {
    let (tx, rx) = mpsc::channel(64);
    let gzip = ctx.gzip_stream();
    let mut resp = Response::new(ChannelBody { rx }.boxed_unsync());
    resp.headers_mut().insert(http::header::CONTENT_TYPE, HeaderValue::from_static(connect::CONTENT_TYPE_CONNECT_PROTO));
    stream_headers(ctx, &mut resp, gzip);
    (resp, StreamTx { tx, gzip })
}

/// A body that fails after `limit` bytes, which makes hyper drop the connection mid-body.
struct TruncatedBody {
    inner: Body,
    left: u64,
    /// Runs before the cut, so that what was written reaches the client first (an immediate
    /// reset could overtake it).
    linger: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl TruncatedBody {
    fn new(inner: Body, after_bytes: u64) -> Self {
        Self { inner, left: after_bytes, linger: None }
    }

    fn poll_cut(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let linger = self.linger.get_or_insert_with(|| Box::pin(tokio::time::sleep(Duration::from_millis(120))));
        match linger.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Some(Err("fakegrok: body truncated on purpose".into()))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl HttpBody for TruncatedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if self.left == 0 {
            return self.poll_cut(cx);
        }
        match Pin::new(&mut self.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                Ok(mut data) => {
                    if data.len() as u64 > self.left {
                        data.truncate(self.left as usize);
                    }
                    self.left -= data.len() as u64;
                    Poll::Ready(Some(Ok(Frame::data(data))))
                }
                Err(frame) => Poll::Ready(Some(Ok(frame))),
            },
            // The body ended before the cut: still end it abruptly.
            Poll::Ready(None) => {
                self.left = 0;
                self.poll_cut(cx)
            }
            other => other,
        }
    }

    fn size_hint(&self) -> SizeHint {
        // Keep the announced Content-Length of the full body so that the cut is visible.
        self.inner.size_hint()
    }
}

// -------------------------------------------------------------------------------------------
// Router
// -------------------------------------------------------------------------------------------

const COMPUTER_RPCS: [&str; 4] = [
    grok_bot_service::WATCH_GROK_BOT_USER_COMPUTER_REQUESTS,
    grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS,
    grok_bot_service::SUBMIT_GROK_BOT_USER_COMPUTER_RESPONSES,
    grok_bot_service::WITHDRAW_GROK_BOT_USER_COMPUTER_PRESENCE,
];

fn classify(path: &str) -> RequestClass {
    if COMPUTER_RPCS.contains(&path) {
        RequestClass::ComputerRpc
    } else if path.starts_with("/aiserver.v1.") {
        RequestClass::UserRpc
    } else {
        RequestClass::Other
    }
}

fn role_of(path: &str) -> Role {
    if path.starts_with("/control") {
        Role::Control
    } else if path.starts_with("/v1/realtime") {
        Role::Xai
    } else if path.starts_with("/loginDeepControl") || path == "/" || path == "/favicon.ico" {
        Role::Web
    } else {
        Role::Api
    }
}

fn fault_response(ctx: &Ctx, rule: &FaultRule, streaming: bool) -> Option<Response<Body>> {
    match &rule.action {
        FaultAction::Connect { code, message, error_details, removed_detail, headers } => {
            let code = Code::parse(code).unwrap_or(Code::Unknown);
            let mut error = ConnectError::new(code, message.clone());
            if let Some(n) = error_details {
                error = error.with_error_details(*n);
            }
            if *removed_detail {
                error = error.with_detail(type_names::COMPUTER_REMOVED, &grokpb::aiserver::v1::GrokBotUserComputerRemovedDetail {});
            }
            let err = RpcError { error, headers: headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect() };
            Some(if streaming { stream_error_response(ctx, err) } else { error_response(&err) })
        }
        FaultAction::Http { status, body, content_type, headers } => {
            let ct = content_type.clone().unwrap_or_else(|| {
                if body.trim_start().starts_with('{') { "application/json".into() } else { "text/plain".into() }
            });
            let mut resp = response(StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY), &ct, body.clone());
            let headers: Vec<(String, String)> = headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            add_headers(&mut resp, &headers);
            Some(resp)
        }
        FaultAction::Pass | FaultAction::Close | FaultAction::Truncate { .. } => None,
    }
}

fn is_streaming_rpc(path: &str) -> bool {
    path == grok_bot_service::WATCH_GROK_BOT_USER_COMPUTER_REQUESTS
        || path == grok_bot_service::WATCH_GROK_BOT_TRANSCRIPTS
}

/// Entry point of every listener.
pub async fn handle(
    inner: Arc<Inner>,
    listener: Arc<ListenerInfo>,
    peer: SocketAddr,
    req: Request<Incoming>,
) -> Result<Response<Body>, BoxError> {
    let started = Instant::now();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().unwrap_or_default().to_owned();
    let authority = req
        .uri()
        .authority()
        .map(|a| a.as_str().to_owned())
        .or_else(|| req.headers().get(http::header::HOST).and_then(|h| h.to_str().ok()).map(str::to_owned))
        .unwrap_or_default();
    let id = {
        let time_ms = inner.now_ms();
        let mut st = inner.st();
        let id = st.next_id();
        st.push_log(LogEntry {
            id,
            time_ms,
            listener: listener.name.clone(),
            tls: listener.tls,
            peer: peer.to_string(),
            http_version: format!("{:?}", req.version()),
            method: req.method().to_string(),
            path: path.clone(),
            query: query.clone(),
            headers: req
                .headers()
                .iter()
                .map(|(k, v)| (k.as_str().to_owned(), String::from_utf8_lossy(v.as_bytes()).into_owned()))
                .collect(),
            request_bytes: 0,
            request: String::new(),
            status: 0,
            code: String::new(),
            response_bytes: 0,
            duration_ms: 0,
            note: String::new(),
        });
        id
    };
    let ctx = Ctx {
        inner: inner.clone(),
        id,
        listener: listener.clone(),
        peer,
        method: req.method().clone(),
        path: path.clone(),
        query,
        version: req.version(),
        headers: req.headers().clone(),
        authority,
    };

    let result = route(&ctx, req).await;
    let verbose = inner.verbose;
    match result {
        Ok(mut resp) => {
            // The Date header follows the (possibly skewed) server clock; clients seed their
            // DPoP clock from it.
            let date = httpdate::fmt_http_date(inner.now_system());
            resp.headers_mut().insert(http::header::DATE, HeaderValue::from_str(&date).expect("date"));
            let code = resp.extensions().get::<LoggedCode>().map(|c| c.0.as_str().to_owned()).unwrap_or_default();
            let bytes = resp.body().size_hint().exact().unwrap_or(0);
            let mut line = String::new();
            if let Some(entry) = inner.st().log_mut(id) {
                entry.status = resp.status().as_u16();
                entry.code = code;
                entry.response_bytes = bytes;
                entry.duration_ms = started.elapsed().as_millis() as u64;
                if verbose && entry.listener != "control" {
                    line = format!(
                        "fakegrok: [{}] {} {} -> {} {} ({} ms) {}",
                        entry.listener, entry.method, entry.path, entry.status, entry.code, entry.duration_ms, entry.note
                    );
                }
            }
            if !line.is_empty() {
                eprintln!("{line}");
            }
            inner.bump();
            Ok(resp)
        }
        Err(e) => {
            if let Some(entry) = inner.st().log_mut(id) {
                entry.duration_ms = started.elapsed().as_millis() as u64;
                if entry.note.is_empty() {
                    entry.note = format!("connection closed without a response: {e}");
                }
            }
            if verbose {
                eprintln!("fakegrok: [{}] {} -> connection closed ({e})", listener.name, path);
            }
            inner.bump();
            Err(e)
        }
    }
}

async fn route(ctx: &Ctx, req: Request<Incoming>) -> Result<Response<Body>, BoxError> {
    let path = ctx.path.as_str();
    let role = role_of(path);
    if !ctx.listener.roles.contains(&role) {
        if role != Role::Control {
            ctx.violation(
                "host/wrong-listener",
                format!("{} was sent to the {:?} listener {:?}, which does not serve it", path, ctx.listener.roles, ctx.listener.name),
            );
        }
        return Ok(text_response(404, "not served by this host"));
    }
    if role == Role::Control {
        let body = read_body(ctx, req).await?;
        return Ok(control::handle(ctx, body).await);
    }

    // Injected faults.
    let class = classify(path);
    let fault = ctx.inner.take_fault(path, class);
    let mut truncate = None;
    if let Some(rule) = &fault {
        ctx.note(format!("fault #{}: {}", rule.id, serde_json::to_string(&rule.action).unwrap_or_default()));
        let deadline = ctx.header(connect::TIMEOUT_HEADER).and_then(|v| v.parse::<u64>().ok());
        match deadline {
            Some(ms) if rule.delay_ms > ms && class != RequestClass::Other => {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                let err = RpcError::new(Code::DeadlineExceeded, "the request timed out (Connect-Timeout-Ms)");
                return Ok(if is_streaming_rpc(path) { stream_error_response(ctx, err) } else { error_response(&err) });
            }
            _ => tokio::time::sleep(Duration::from_millis(rule.delay_ms)).await,
        }
        match &rule.action {
            FaultAction::Close => return Err("fakegrok: connection closed on purpose".into()),
            FaultAction::Truncate { after_bytes } => truncate = Some(*after_bytes),
            _ => {
                if let Some(resp) = fault_response(ctx, rule, is_streaming_rpc(path)) {
                    return Ok(resp);
                }
            }
        }
    }

    // Production's transcript watch is silent (no response head either) until its first frame
    // is ready.
    if path == grok_bot_service::WATCH_GROK_BOT_TRANSCRIPTS {
        let delay = ctx.inner.cfg().transcript_watch_delay_ms;
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }

    let resp = dispatch(ctx, req).await?;
    Ok(match truncate {
        Some(after) => resp.map(|inner| TruncatedBody::new(inner, after).boxed_unsync()),
        None => resp,
    })
}

async fn read_body(ctx: &Ctx, req: Request<Incoming>) -> Result<Bytes, BoxError> {
    let body = Limited::new(req.into_body(), MAX_BODY).collect().await?.to_bytes();
    if let Some(entry) = ctx.inner.st().log_mut(ctx.id) {
        entry.request_bytes = body.len() as u64;
    }
    Ok(body)
}

async fn dispatch(ctx: &Ctx, req: Request<Incoming>) -> Result<Response<Body>, BoxError> {
    let path = ctx.path.as_str();

    // Handlers that need the request itself (upgrade, streamed request body).
    if path.starts_with("/v1/realtime") {
        return Ok(voice::realtime(ctx, req).await);
    }

    let body = read_body(ctx, req).await?;
    let body = &body;
    Ok(match path {
        // Auth REST (header profile C).
        "/auth/login_intent" => auth::login_intent(ctx, body),
        "/auth/poll" => auth::poll(ctx, body),
        "/oauth/token" => auth::refresh(ctx, body),
        "/auth/logout" => auth::logout(ctx),

        // The login page (website host).
        "/" => web::index(ctx),
        "/loginDeepControl" => web::login_page(ctx),
        "/loginDeepControl/approve" => web::decide(ctx, body, true),
        "/loginDeepControl/deny" => web::decide(ctx, body, false),
        "/favicon.ico" => text_response(404, ""),

        // DashboardService (profile B).
        dashboard_service::GET_ME => unary(ctx, body, dashboard::get_me),
        dashboard_service::GET_USER_PRIVACY_MODE => unary(ctx, body, dashboard::get_user_privacy_mode),
        dashboard_service::REGISTER_SAND_MACHINE => unary(ctx, body, dashboard::register_sand_machine),
        dashboard_service::UPDATE_SAND_MACHINE_LOCAL_TOOL_PERMISSION => unary(ctx, body, dashboard::update_permission),

        // Computer channel.
        grok_bot_service::ISSUE_GROK_BOT_USER_COMPUTER_CREDENTIAL => unary(ctx, body, computer::issue_credential),
        grok_bot_service::WATCH_GROK_BOT_USER_COMPUTER_REQUESTS => computer::watch(ctx, body),
        grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS => unary(ctx, body, computer::poll),
        grok_bot_service::SUBMIT_GROK_BOT_USER_COMPUTER_RESPONSES => unary(ctx, body, computer::submit),
        grok_bot_service::WITHDRAW_GROK_BOT_USER_COMPUTER_PRESENCE => unary(ctx, body, computer::withdraw),

        // Chats.
        grok_bot_service::LIST_GROK_BOT_AGENTS => unary(ctx, body, chats::list_agents),
        grok_bot_service::LIST_GROK_BOT_AGENT_STATUSES => unary(ctx, body, chats::list_statuses),
        grok_bot_service::LIST_GROK_BOT_AGENT_SESSIONS => unary(ctx, body, chats::list_sessions),
        grok_bot_service::SET_GROK_BOT_AGENT_CLIENT_STATE => unary(ctx, body, chats::set_client_state),
        grok_bot_service::GET_GROK_BOT_USER_RUNTIME_SETTINGS => unary(ctx, body, chats::runtime_settings),
        grok_bot_service::ENSURE_GROK_BOT_DEFAULT_MAIN_AGENT => unary(ctx, body, chats::ensure_main_agent),
        grok_bot_service::LIST_GROK_BOT_TRANSCRIPT_ENTRIES => unary(ctx, body, chats::list_entries),
        grok_bot_service::WATCH_GROK_BOT_TRANSCRIPTS => chats::watch(ctx, body),
        grok_bot_service::PRESIGN_SAND_BOX_STORE_READS => unary(ctx, body, chats::presign_reads),
        grok_bot_service::SEND_GROK_BOT_USER_MESSAGE => unary(ctx, body, chats::send_message),
        grok_bot_service::GET_GROK_BOT_SEND_STATUS => unary(ctx, body, chats::send_status),
        grok_bot_service::INTERRUPT_GROK_BOT_AGENT_RUN => unary(ctx, body, chats::interrupt),
        grok_bot_service::START_FRESH_GROK_BOT_CONVERSATION => unary(ctx, body, chats::start_fresh),
        grok_bot_service::REPORT_GROK_BOT_CLIENT_PRESENCE => unary(ctx, body, chats::report_presence),
        grok_bot_service::RESOLVE_GROK_BOT_LOCAL_TOOL_PERMISSION => unary(ctx, body, chats::resolve_permission),
        grok_bot_service::ADD_GROK_BOT_AGENT_SKILL => unary(ctx, body, crate::skills::add),
        grok_bot_service::UPDATE_GROK_BOT_AGENT_SKILL => unary(ctx, body, crate::skills::update),
        grok_bot_service::REMOVE_GROK_BOT_AGENT_SKILL => unary(ctx, body, crate::skills::remove),
        grok_bot_service::LIST_GROK_BOT_AGENT_BOT_SKILLS => unary(ctx, body, crate::skills::list),

        // Speech.
        ai_service::TRANSCRIBE_AUDIO => unary(ctx, body, speech::transcribe_audio),
        ai_service::TEXT_TO_SPEECH => unary(ctx, body, speech::text_to_speech),
        grok_bot_service::GET_DICTATION_VOCABULARY => unary(ctx, body, speech::dictation_vocabulary),

        // Voice.
        grok_bot_service::MINT_SAND_VOICE_CALL_SECRET => unary(ctx, body, voice::mint),
        grok_bot_service::VOICE_CALL_HARNESS_SESSION => unary(ctx, body, voice::harness_session),
        grok_bot_service::VOICE_CALL_HARNESS_TOOL => unary(ctx, body, voice::harness_tool),
        grok_bot_service::RECORD_GROK_BOT_VOICE_CALL => unary(ctx, body, voice::record_call),

        // The desktop's feature gates (Connect JSON codec; a station never asks).
        crate::statsig::BOOTSTRAP_STATSIG => crate::statsig::bootstrap(ctx),

        _ if path.starts_with("/blobs/") => chats::blob(ctx),
        _ => {
            ctx.violation("http/unknown-path", format!("{} {}", ctx.method, path));
            if path.starts_with("/aiserver.v1.") {
                // What a Connect server answers for a method it does not have.
                text_response(404, "404 page not found\n")
            } else {
                text_response(404, "not found")
            }
        }
    })
}

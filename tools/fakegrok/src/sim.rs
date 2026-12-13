//! A minimal client of the emulated services, for tests: it does what the firmware has to do,
//! in the simplest possible way, and is deliberately independent of the server-side code paths
//! (it builds every request by hand from the protocol spec).
//!
//! * [`Transport`]: one request per connection over HTTP/1.1 (TLS without ALPN, like the
//!   device), streaming responses.
//! * [`SimDevice`]: login (intent, DPoP poll), refresh, the user and computer header profiles,
//!   typed unary calls, server streams.
//! * [`connect_ws`]: a WebSocket client for the realtime endpoint.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::{dashboard_service, grok_bot_service};
use grokpb::connect::{self, Code, ConnectError, EndStream, EnvelopeDecoder};
use grokpb::{b64, checksum, profile, Message};
use http::{HeaderMap, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use rustls::pki_types::ServerName;
use rustls::ClientConfig;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::WebSocketStream;

use crate::state::host_now_ms;
use crate::tls;

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send + 'static {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Io for T {}
pub type BoxIo = Box<dyn Io>;

/// A parsed base URL (`http[s]://host[:port]` or `ws[s]://...`).
#[derive(Debug, Clone)]
pub struct Endpoint {
    pub tls: bool,
    pub host: String,
    pub port: u16,
    /// `scheme://authority`, as given (without a trailing slash).
    pub origin: String,
}

impl Endpoint {
    pub fn parse(url: &str) -> Result<Self, String> {
        let url = url.trim_end_matches('/');
        let (scheme, rest) = url.split_once("://").ok_or_else(|| format!("{url:?} is not a URL"))?;
        let tls = match scheme {
            "https" | "wss" => true,
            "http" | "ws" => false,
            other => return Err(format!("unsupported scheme {other:?}")),
        };
        let authority = rest.split('/').next().unwrap_or_default();
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(']') || p.chars().all(|c| c.is_ascii_digit()) => {
                (h.to_owned(), p.parse::<u16>().map_err(|_| format!("bad port in {url:?}"))?)
            }
            _ => (authority.to_owned(), if tls { 443 } else { 80 }),
        };
        Ok(Self { tls, host: host.trim_matches(['[', ']']).to_owned(), port, origin: format!("{scheme}://{authority}") })
    }

    pub fn authority(&self) -> String {
        self.origin.split_once("://").map(|(_, a)| a.to_owned()).unwrap_or_default()
    }
}

/// A unary HTTP response.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// Opens one connection per request.
#[derive(Clone)]
pub struct Transport {
    pub endpoint: Endpoint,
    tls: Option<Arc<ClientConfig>>,
}

impl Transport {
    /// `ca_der`: the CA to trust for an `https` base URL.
    pub fn new(base_url: &str, ca_der: Option<&[u8]>) -> Result<Self, String> {
        let endpoint = Endpoint::parse(base_url)?;
        let tls = if endpoint.tls {
            let ca = ca_der.ok_or("an https base URL needs the CA certificate")?;
            // No ALPN, like the device.
            Some(tls::client_config(ca, &[])?)
        } else {
            None
        };
        Ok(Self { endpoint, tls })
    }

    /// Uses another TLS client configuration (cipher-suite tests).
    pub fn with_tls_config(mut self, config: Arc<ClientConfig>) -> Self {
        self.tls = Some(config);
        self
    }

    pub async fn connect(&self) -> Result<BoxIo, String> {
        let tcp = TcpStream::connect((self.endpoint.host.as_str(), self.endpoint.port)).await.map_err(|e| format!("connect: {e}"))?;
        let _ = tcp.set_nodelay(true);
        match &self.tls {
            Some(config) => {
                let name = ServerName::try_from(self.endpoint.host.clone()).map_err(|e| e.to_string())?;
                let stream = tokio_rustls::TlsConnector::from(config.clone()).connect(name, tcp).await.map_err(|e| format!("TLS: {e}"))?;
                Ok(Box::new(stream))
            }
            None => Ok(Box::new(tcp)),
        }
    }

    fn request(&self, method: &str, path: &str, headers: &[(String, String)]) -> http::request::Builder {
        let mut builder = Request::builder().method(method).uri(path).header("host", self.endpoint.authority());
        for (name, value) in headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        builder
    }

    /// Sends a request over a fresh HTTP/1.1 connection and returns the response head and the
    /// body as a stream.
    pub async fn open(&self, method: &str, path: &str, headers: &[(String, String)], body: Vec<u8>) -> Result<(StatusCode, HeaderMap, Incoming), String> {
        let io = self.connect().await?;
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io)).await.map_err(|e| format!("handshake: {e}"))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = self.request(method, path, headers).body(Full::new(Bytes::from(body))).map_err(|e| e.to_string())?;
        let resp = sender.send_request(req).await.map_err(|e| format!("request: {e}"))?;
        let (parts, body) = resp.into_parts();
        Ok((parts.status, parts.headers, body))
    }

    /// Sends a request and reads the whole response.
    pub async fn send(&self, method: &str, path: &str, headers: &[(String, String)], body: Vec<u8>) -> Result<Reply, String> {
        let (status, headers, body) = self.open(method, path, headers, body).await?;
        let body = body.collect().await.map_err(|e| format!("body: {e}"))?.to_bytes();
        Ok(Reply { status: status.as_u16(), headers, body })
    }
}

/// The response side of a Connect stream.
pub struct ServerStream<M> {
    body: Incoming,
    decoder: EnvelopeDecoder,
    pending: Vec<u8>,
    gzip: bool,
    ended: Option<EndStream>,
    _marker: std::marker::PhantomData<M>,
}

/// One step of a stream.
#[derive(Debug)]
pub enum StreamItem<M> {
    Message(M),
    /// The end-of-stream envelope.
    End(EndStream),
    /// The connection closed without an end-of-stream envelope.
    Cut,
    /// Nothing arrived in time.
    Timeout,
}

fn gunzip(data: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(data).read_to_end(&mut out).map_err(|e| format!("gzip: {e}"))?;
    Ok(out)
}

impl<M: Message + Default> ServerStream<M> {
    pub fn new(headers: &HeaderMap, body: Incoming) -> Self {
        let gzip = headers.get("connect-content-encoding").is_some_and(|v| v == "gzip");
        Self { body, decoder: EnvelopeDecoder::new(64 * 1024 * 1024), pending: Vec::new(), gzip, ended: None, _marker: std::marker::PhantomData }
    }

    /// The next message, the end of the stream, or a timeout.
    pub async fn next(&mut self, timeout: Duration) -> StreamItem<M> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if let Some(end) = self.ended.take() {
                return StreamItem::End(end);
            }
            while !self.pending.is_empty() {
                let pending = std::mem::take(&mut self.pending);
                let Ok((used, envelope)) = self.decoder.feed(&pending) else { return StreamItem::Cut };
                self.pending = pending[used..].to_vec();
                let Some(envelope) = envelope else { continue };
                if envelope.is_end_stream() {
                    return StreamItem::End(envelope.end_stream().unwrap_or_default());
                }
                let payload = if envelope.is_compressed() {
                    assert!(self.gzip, "compressed envelope without Connect-Content-Encoding");
                    gunzip(&envelope.payload).expect("valid gzip payload")
                } else {
                    envelope.payload
                };
                return StreamItem::Message(M::decode(payload.as_slice()).expect("decodable stream message"));
            }
            match tokio::time::timeout_at(deadline, self.body.frame()).await {
                Err(_) => return StreamItem::Timeout,
                Ok(None) | Ok(Some(Err(_))) => return StreamItem::Cut,
                Ok(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        self.pending.extend_from_slice(&data);
                    }
                }
            }
        }
    }

    /// The next message; panics on anything else.
    pub async fn message(&mut self, timeout: Duration) -> M {
        match self.next(timeout).await {
            StreamItem::Message(m) => m,
            StreamItem::End(end) => panic!("stream ended: {end:?}"),
            StreamItem::Cut => panic!("stream was cut"),
            StreamItem::Timeout => panic!("no stream message within {timeout:?}"),
        }
    }
}

/// A login that is waiting for the user.
#[derive(Debug, Clone)]
pub struct PendingLogin {
    pub uuid: String,
    pub verifier: String,
    pub challenge: String,
    /// The URL for the QR code.
    pub url: String,
    /// Empty for the legacy flow.
    pub short_code: String,
    pub dpop: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PollResult {
    Pending,
    Done,
    PolicyViolation,
    InvalidProof,
    Other(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshResult {
    Refreshed,
    ShouldLogout,
    InvalidProof,
    Failed(u16),
}

/// Which header profile a call uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// Credential in the body, no user headers.
    Computer,
    /// Bearer token, checksum, ghost mode, request id.
    User,
}

/// The device side of the protocol.
pub struct SimDevice {
    pub transport: Transport,
    /// Base URL of the login website (for the QR URL).
    pub website: String,
    pub machine_id: String,
    pub client_version: String,
    pub key: SigningKey,
    pub access_token: String,
    pub refresh_token: String,
    pub auth_id: String,
    pub team_id: Option<i64>,
    pub credential: String,
    pub credential_expires_at_ms: i64,
    pub server_authoritative: bool,
    pub presence_token: String,
    /// What the device adds to its own clock to get server time (learned from `Date`).
    pub clock_offset_secs: i64,
    /// Simulated error of the device's own clock.
    pub clock_error_secs: i64,
    /// Advertise gzip (the desktop does; an MCU would not).
    pub accept_gzip: bool,
    /// Extra headers added to every RPC (for negative tests).
    pub extra_headers: Vec<(String, String)>,
}

fn random_b64url(n: usize) -> String {
    let bytes: Vec<u8> = (0..n).map(|_| rand::random::<u8>()).collect();
    b64::encode_url_nopad(&bytes)
}

impl SimDevice {
    pub fn new(api_base: &str, website: &str, ca_der: Option<&[u8]>) -> Result<Self, String> {
        Ok(Self {
            transport: Transport::new(api_base, ca_der)?,
            website: website.trim_end_matches('/').to_owned(),
            machine_id: uuid::Uuid::new_v4().to_string(),
            client_version: profile::PROTOCOL_VERSION.to_owned(),
            key: SigningKey::random(&mut rand::thread_rng()),
            access_token: String::new(),
            refresh_token: String::new(),
            auth_id: String::new(),
            team_id: None,
            credential: String::new(),
            credential_expires_at_ms: 0,
            server_authoritative: false,
            presence_token: uuid::Uuid::new_v4().to_string(),
            clock_offset_secs: 0,
            clock_error_secs: 0,
            accept_gzip: false,
            extra_headers: Vec::new(),
        })
    }

    /// The device's idea of server time, in Unix milliseconds.
    pub fn now_ms(&self) -> i64 {
        host_now_ms() + (self.clock_error_secs + self.clock_offset_secs) * 1000
    }

    /// Learns the clock offset from a response's `Date` header.
    pub fn observe_date(&mut self, reply: &Reply) {
        if let Some(date) = reply.header("date").and_then(|d| httpdate::parse_http_date(d).ok()) {
            let server_secs = date.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            let local_secs = (host_now_ms() + self.clock_error_secs * 1000) / 1000;
            self.clock_offset_secs = server_secs - local_secs;
        }
    }

    fn jwk_xy(&self) -> (String, String) {
        let point = self.key.verifying_key().to_encoded_point(false);
        (b64::encode_url_nopad(point.x().expect("x")), b64::encode_url_nopad(point.y().expect("y")))
    }

    /// RFC 7638 thumbprint of the DPoP key.
    pub fn thumbprint(&self) -> String {
        let (x, y) = self.jwk_xy();
        let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
        b64::encode_url_nopad(&Sha256::digest(canonical.as_bytes()))
    }

    /// A DPoP proof for `POST <origin><path>`.
    pub fn proof(&self, path: &str) -> String {
        let (x, y) = self.jwk_xy();
        let header = format!(r#"{{"typ":"dpop+jwt","alg":"ES256","jwk":{{"kty":"EC","crv":"P-256","x":"{x}","y":"{y}"}}}}"#);
        let htu = format!("{}{}", self.transport.endpoint.origin, path);
        let claims = json!({"jti": uuid::Uuid::new_v4().to_string(), "htm": "POST", "htu": htu, "iat": self.now_ms() / 1000});
        let input = format!("{}.{}", b64::encode_url_nopad(header.as_bytes()), b64::encode_url_nopad(claims.to_string().as_bytes()));
        let sig: Signature = self.key.sign(input.as_bytes());
        format!("{input}.{}", b64::encode_url_nopad(&sig.to_bytes()))
    }

    fn rest_headers(&self, refresh: bool) -> Vec<(String, String)> {
        let mut h = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("user-agent".to_owned(), if refresh { profile::REFRESH_USER_AGENT } else { profile::AUTH_USER_AGENT }.to_owned()),
            ("accept".to_owned(), "*/*".to_owned()),
            ("accept-language".to_owned(), "*".to_owned()),
            ("sec-fetch-mode".to_owned(), "cors".to_owned()),
        ];
        if !refresh {
            h.push(("x-cursor-client-app".to_owned(), profile::CLIENT_APP.to_owned()));
        }
        h
    }

    fn new_login(&self) -> PendingLogin {
        let verifier = random_b64url(32);
        let challenge = b64::encode_url_nopad(&Sha256::digest(verifier.as_bytes()));
        let uuid = uuid::Uuid::new_v4().to_string();
        let url = format!(
            "{}/loginDeepControl?challenge={challenge}&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid={uuid}",
            self.website
        );
        PendingLogin { uuid, verifier, challenge, url, short_code: String::new(), dpop: false }
    }

    /// Registers a login intent (DPoP flow). Falls back to a legacy login if the server does
    /// not take it, like the desktop.
    pub async fn start_login(&mut self) -> Result<PendingLogin, String> {
        let mut login = self.new_login();
        let body = json!({
            "uuid": login.uuid, "challenge": login.challenge, "deviceName": "MicroStation (sim)",
            "platform": "linux", "dpop_jkt": self.thumbprint(),
        });
        let reply = self.transport.send("POST", "/auth/login_intent", &self.rest_headers(false), body.to_string().into_bytes()).await?;
        self.observe_date(&reply);
        match reply.json()["shortCode"].as_str() {
            Some(code) if (200..300).contains(&reply.status) => {
                login.short_code = code.to_owned();
                login.dpop = true;
                Ok(login)
            }
            _ => Ok(self.new_login()),
        }
    }

    /// A legacy login (no intent, GET polls).
    pub fn start_legacy_login(&self) -> PendingLogin {
        self.new_login()
    }

    /// One poll of a pending login.
    pub async fn poll_login(&mut self, login: &PendingLogin) -> Result<PollResult, String> {
        let reply = if login.dpop {
            let mut headers = self.rest_headers(false);
            headers.push(("dpop".to_owned(), self.proof("/auth/poll")));
            let body = json!({"uuid": login.uuid, "verifier": login.verifier});
            self.transport.send("POST", "/auth/poll", &headers, body.to_string().into_bytes()).await?
        } else {
            let path = format!("/auth/poll?uuid={}&verifier={}", login.uuid, login.verifier);
            self.transport.send("GET", &path, &self.rest_headers(false), Vec::new()).await?
        };
        let before = self.clock_offset_secs;
        self.observe_date(&reply);
        let v = reply.json();
        Ok(match reply.status {
            404 => PollResult::Pending,
            200..=299 => {
                self.access_token = v["accessToken"].as_str().unwrap_or_default().to_owned();
                self.refresh_token = v["refreshToken"].as_str().unwrap_or_default().to_owned();
                self.auth_id = v["authId"].as_str().unwrap_or_default().to_owned();
                self.team_id = v["selectedTeamId"].as_i64().filter(|n| *n > 0);
                if self.access_token.is_empty() || self.refresh_token.is_empty() {
                    return Err("login answered without tokens".into());
                }
                PollResult::Done
            }
            401 if v["error"] == "invalid_dpop_proof" => {
                // The caller retries once if the clock moved by a second or more.
                let _ = before;
                PollResult::InvalidProof
            }
            403 if v["error"] == "sign_in_policy_violation" => PollResult::PolicyViolation,
            other => PollResult::Other(other),
        })
    }

    /// Whether the session is bound to the DPoP key.
    pub fn bound(&self) -> bool {
        self.refresh_token.starts_with("session_rt_")
    }

    /// `POST /oauth/token`. A rotated refresh token replaces the stored one.
    pub async fn refresh(&mut self) -> Result<RefreshResult, String> {
        let mut headers = self.rest_headers(true);
        if self.bound() {
            headers.push(("dpop".to_owned(), self.proof("/oauth/token")));
        }
        let body = json!({"grant_type": "refresh_token", "refresh_token": self.refresh_token});
        let reply = self.transport.send("POST", "/oauth/token", &headers, body.to_string().into_bytes()).await?;
        self.observe_date(&reply);
        let v = reply.json();
        if !(200..300).contains(&reply.status) {
            return Ok(if reply.status == 401 && v["error"] == "invalid_dpop_proof" { RefreshResult::InvalidProof } else { RefreshResult::Failed(reply.status) });
        }
        if v["shouldLogout"] == true {
            self.access_token.clear();
            self.refresh_token.clear();
            return Ok(RefreshResult::ShouldLogout);
        }
        let Some(access) = v["access_token"].as_str().filter(|t| !t.is_empty()) else {
            return Ok(RefreshResult::Failed(reply.status));
        };
        // Persist the new refresh token before anything else.
        if let Some(next) = v["refresh_token"].as_str().filter(|t| !t.is_empty()) {
            self.refresh_token = next.to_owned();
        }
        self.access_token = access.to_owned();
        Ok(RefreshResult::Refreshed)
    }

    /// The `exp` claim of the access token (read without verifying, as clients do).
    pub fn access_exp(&self) -> Option<i64> {
        let payload = self.access_token.split('.').nth(1)?;
        serde_json::from_slice::<Value>(&b64::decode(payload)?).ok()?["exp"].as_i64()
    }

    /// The request headers of a profile.
    pub fn headers(&self, profile_kind: Profile, streaming: bool) -> Vec<(String, String)> {
        let v = &self.client_version;
        let mut h = vec![
            ("user-agent".to_owned(), profile::rpc_user_agent(v)),
            ("x-cursor-client-type".to_owned(), profile::CLIENT_TYPE.to_owned()),
            ("x-cursor-client-version".to_owned(), v.clone()),
            ("x-cursor-client-os".to_owned(), "linux".to_owned()),
            ("x-cursor-client-app".to_owned(), profile::CLIENT_APP.to_owned()),
            ("x-cursor-client-source".to_owned(), profile::CLIENT_SOURCE.to_owned()),
            ("x-sand-box-namespace".to_owned(), profile::BOX_NAMESPACE.to_owned()),
            (connect::PROTOCOL_VERSION_HEADER.to_owned(), connect::PROTOCOL_VERSION.to_owned()),
            (
                "content-type".to_owned(),
                if streaming { connect::CONTENT_TYPE_CONNECT_PROTO } else { connect::CONTENT_TYPE_PROTO }.to_owned(),
            ),
        ];
        if self.accept_gzip {
            h.push((if streaming { "connect-accept-encoding" } else { "accept-encoding" }.to_owned(), "gzip".to_owned()));
        }
        if profile_kind == Profile::User {
            h.push(("authorization".to_owned(), format!("Bearer {}", self.access_token)));
            if let Some(team) = self.team_id {
                h.push(("x-cursor-team-id".to_owned(), team.to_string()));
            }
            h.push(("x-cursor-checksum".to_owned(), checksum::encode(self.now_ms().max(0) as u64, &self.machine_id)));
            h.push(("x-ghost-mode".to_owned(), "true".to_owned()));
            h.push(("x-request-id".to_owned(), uuid::Uuid::new_v4().to_string()));
        }
        h.extend(self.extra_headers.iter().cloned());
        h
    }

    /// A unary Connect call; also returns the raw reply for header checks.
    pub async fn call_raw<Req: Message>(&self, profile_kind: Profile, path: &str, req: &Req) -> Result<Reply, String> {
        self.transport.send("POST", path, &self.headers(profile_kind, false), req.encode_to_vec()).await
    }

    /// A unary Connect call.
    pub async fn call<Req: Message, Resp: Message + Default>(&self, profile_kind: Profile, path: &str, req: &Req) -> Result<Resp, ConnectError> {
        let reply = self.call_raw(profile_kind, path, req).await.map_err(|e| ConnectError::new(Code::Unavailable, e))?;
        decode_unary(&reply)
    }

    /// A server-streaming Connect call over HTTP/1.1.
    pub async fn stream<Req: Message, Resp: Message + Default>(&self, profile_kind: Profile, path: &str, req: &Req) -> Result<ServerStream<Resp>, ConnectError> {
        let body = connect::message_envelope(req);
        let (status, headers, body) = self
            .transport
            .open("POST", path, &self.headers(profile_kind, true), body)
            .await
            .map_err(|e| ConnectError::new(Code::Unavailable, e))?;
        if status != StatusCode::OK {
            let bytes = body.collect().await.map(|b| b.to_bytes()).unwrap_or_default();
            return Err(ConnectError::from_http_response(status.as_u16(), &bytes));
        }
        Ok(ServerStream::new(&headers, body))
    }

    // --- the start-up sequence of a computer ---------------------------------------------------

    pub async fn get_me(&self) -> Result<pb::GetMeResponse, ConnectError> {
        self.call(Profile::User, dashboard_service::GET_ME, &pb::GetMeRequest::default()).await
    }

    pub async fn register(&self, label: &str, permission: &str) -> Result<pb::RegisterSandMachineResponse, ConnectError> {
        let req = pb::RegisterSandMachineRequest { label: label.to_owned(), local_tool_permission: Some(permission.to_owned()), ..Default::default() };
        self.call(Profile::User, dashboard_service::REGISTER_SAND_MACHINE, &req).await
    }

    pub async fn issue_credential(&mut self) -> Result<(), ConnectError> {
        let req = pb::IssueGrokBotUserComputerCredentialRequest { machine_id: self.machine_id.clone(), credential: String::new() };
        let resp: pb::IssueGrokBotUserComputerCredentialResponse =
            self.call(Profile::User, grok_bot_service::ISSUE_GROK_BOT_USER_COMPUTER_CREDENTIAL, &req).await?;
        self.credential = resp.credential;
        self.credential_expires_at_ms = resp.expires_at_ms;
        self.server_authoritative = resp.server_authoritative;
        Ok(())
    }

    /// The hello of a computer client.
    pub fn hello(&self, label: &str) -> pb::GrokBotUserComputerHello {
        pb::GrokBotUserComputerHello {
            label: label.to_owned(),
            local_root: "/sd".into(),
            terminals_folder: "/sd/terminals".into(),
            standing: if self.server_authoritative { String::new() } else { "always".into() },
            supervised: false,
            variant: "sand".into(),
            server_authoritative: self.server_authoritative,
            capabilities: Some(pb::GrokBotUserComputerCapabilities { messages_op_generation: Some(4), ai_tool_setup: Some(true), ..Default::default() }),
            kind: String::new(),
        }
    }

    pub async fn watch(&self, label: &str) -> Result<ServerStream<pb::WatchGrokBotUserComputerRequestsEvent>, ConnectError> {
        let req = pb::WatchGrokBotUserComputerRequestsRequest {
            machine_id: self.machine_id.clone(),
            credential: self.credential.clone(),
            hello: Some(self.hello(label)),
            presence_token: self.presence_token.clone(),
        };
        self.stream(Profile::Computer, grok_bot_service::WATCH_GROK_BOT_USER_COMPUTER_REQUESTS, &req).await
    }

    pub async fn poll(&self, ack_ids: Vec<String>, limit: u32) -> Result<pb::PollGrokBotUserComputerRequestsResponse, ConnectError> {
        let req = pb::PollGrokBotUserComputerRequestsRequest { machine_id: self.machine_id.clone(), credential: self.credential.clone(), ack_ids, limit };
        self.call(Profile::Computer, grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, &req).await
    }

    pub async fn submit(&self, frames: Vec<pb::GrokBotUserComputerResponseFrame>) -> Result<pb::SubmitGrokBotUserComputerResponsesResponse, ConnectError> {
        let req = pb::SubmitGrokBotUserComputerResponsesRequest { machine_id: self.machine_id.clone(), credential: self.credential.clone(), frames };
        self.call(Profile::Computer, grok_bot_service::SUBMIT_GROK_BOT_USER_COMPUTER_RESPONSES, &req).await
    }

    /// Login (approved through `approve`), then register and get a credential.
    pub async fn bring_up(&mut self, approve: impl FnOnce(&PendingLogin), label: &str) -> Result<(), String> {
        let login = self.start_login().await?;
        approve(&login);
        match self.poll_login(&login).await? {
            PollResult::Done => {}
            other => return Err(format!("login did not complete: {other:?}")),
        }
        self.register(label, "always").await.map_err(|e| e.to_string())?;
        self.issue_credential().await.map_err(|e| e.to_string())
    }
}

/// Decodes a unary reply: the message on 200, the Connect error otherwise.
pub fn decode_unary<Resp: Message + Default>(reply: &Reply) -> Result<Resp, ConnectError> {
    if reply.status != 200 {
        return Err(ConnectError::from_http_response(reply.status, &reply.body));
    }
    let body = if reply.header("content-encoding") == Some("gzip") {
        gunzip(&reply.body).map_err(|e| ConnectError::new(Code::Internal, e))?
    } else {
        reply.body.to_vec()
    };
    Resp::decode(body.as_slice()).map_err(|e| ConnectError::new(Code::Internal, e.to_string()))
}

/// A response frame carrying an exec client message.
pub fn client_frame(request_id: &str, message: Value) -> pb::GrokBotUserComputerResponseFrame {
    use pb::grok_bot_user_computer_response_frame::Frame;
    pb::GrokBotUserComputerResponseFrame {
        request_id: request_id.to_owned(),
        frame: Some(Frame::Client(pb::GrokBotUserComputerClientMessage { message_json: message.to_string() })),
    }
}

/// A response frame carrying an exec control message.
pub fn control_frame(request_id: &str, message: Value, cwd_state: Option<&str>) -> pb::GrokBotUserComputerResponseFrame {
    use pb::grok_bot_user_computer_response_frame::Frame;
    pb::GrokBotUserComputerResponseFrame {
        request_id: request_id.to_owned(),
        frame: Some(Frame::Control(pb::GrokBotUserComputerControlMessage { message_json: message.to_string(), cwd_state: cwd_state.map(str::to_owned) })),
    }
}

/// Dials a WebSocket (`ws://` or `wss://` with the given CA) offering the subprotocols.
pub async fn connect_ws(
    url: &str,
    subprotocols: &[String],
    ca_der: Option<&[u8]>,
) -> Result<(WebSocketStream<BoxIo>, http::Response<Option<Vec<u8>>>), String> {
    let endpoint = Endpoint::parse(url)?;
    let tcp = TcpStream::connect((endpoint.host.as_str(), endpoint.port)).await.map_err(|e| format!("connect: {e}"))?;
    let io: BoxIo = if endpoint.tls {
        let config = tls::client_config(ca_der.ok_or("wss needs the CA certificate")?, &[])?;
        let name = ServerName::try_from(endpoint.host.clone()).map_err(|e| e.to_string())?;
        Box::new(tokio_rustls::TlsConnector::from(config).connect(name, tcp).await.map_err(|e| format!("TLS: {e}"))?)
    } else {
        Box::new(tcp)
    };
    let mut request = url.into_client_request().map_err(|e| e.to_string())?;
    if !subprotocols.is_empty() {
        request.headers_mut().insert("sec-websocket-protocol", subprotocols.join(", ").parse().map_err(|_| "bad subprotocol".to_owned())?);
    }
    tokio_tungstenite::client_async(request, io).await.map_err(|e| format!("websocket: {e}"))
}

// -------------------------------------------------------------------------------------------
// A simulated computer
// -------------------------------------------------------------------------------------------

/// The refusal texts of the desktop (protocol spec §3.6, §3.8).
pub const TEXT_NOT_UNDERSTOOD: &str = "This computer's local-exec daemon does not understand that request frame; update the desktop app.";
pub const TEXT_NOT_APPROVED: &str = "That action was not approved on the user's computer, so nothing ran. Ask the user to approve it (or to set Settings → Bot → Execution on Local Computer to \"Always allow\"), and use your own computer (Shell, Read, AwaitShell) in the meantime.";
pub const TEXT_CANCELLED_BEFORE_START: &str = "Cancelled before it started on the user's computer.";

/// A computer that serves the channel the way a small device would: an in-memory file system
/// and a handful of built-in shell commands (`echo`, `cat`, `ls`, `sleep`, `exit`, `uname`,
/// `help`). It follows the protocol (exec ids, heartbeats, acks in the next poll, refusals by
/// frame kind), so it doubles as a worked example of the device side.
pub struct SimComputer {
    pub device: Arc<SimDevice>,
    pub label: String,
    pub files: Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    cancels: Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Notify>>>>,
    next_exec: Arc<std::sync::atomic::AtomicU32>,
    /// Bytes of file data per download chunk.
    pub chunk: usize,
}

impl SimComputer {
    pub fn new(device: SimDevice, label: &str) -> Self {
        Self {
            device: Arc::new(device),
            label: label.to_owned(),
            files: Arc::default(),
            cancels: Arc::default(),
            next_exec: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            chunk: 16 * 1024,
        }
    }

    /// Serves until the Watch stream cannot be re-established (credential rejected).
    pub async fn run(&self) {
        let mut acks: Vec<String> = Vec::new();
        let mut seen: std::collections::VecDeque<String> = std::collections::VecDeque::new();
        loop {
            let Ok(mut watch) = self.device.watch(&self.label).await else { return };
            loop {
                let poll_now = match watch.next(Duration::from_secs(15)).await {
                    StreamItem::Message(m) => match m.event {
                        Some(pb::watch_grok_bot_user_computer_requests_event::Event::Heartbeat(h)) => h.pending_request_count > 0,
                        Some(_) => true,
                        None => false,
                    },
                    StreamItem::End(end) if end.error.as_ref().is_some_and(|e| e.code == Code::Unauthenticated) => return,
                    // Ended, cut or silent: redial.
                    _ => break,
                };
                if !poll_now {
                    continue;
                }
                // Poll again right after a poll that returned something, to deliver the acks.
                loop {
                    let Ok(polled) = self.device.poll(std::mem::take(&mut acks), 4).await else { break };
                    if polled.requests.is_empty() {
                        break;
                    }
                    for item in polled.requests {
                        acks.push(item.id.clone());
                        if seen.contains(&item.id) {
                            continue; // a redelivery
                        }
                        seen.push_back(item.id);
                        if seen.len() > 4096 {
                            seen.pop_front();
                        }
                        if let Some(frame) = item.frame {
                            self.admit(frame);
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn admit(&self, frame: pb::GrokBotUserComputerRequestFrame) {
        use pb::grok_bot_user_computer_request_frame::Frame;
        let id = frame.request_id.clone();
        if matches!(frame.frame, Some(Frame::Cancel(_))) {
            if let Some(n) = self.cancels.lock().expect("cancels").get(&id) {
                n.notify_one();
            }
            return;
        }
        if matches!(frame.frame, Some(Frame::RetireApproval(_))) {
            return;
        }
        let cancel = Arc::new(tokio::sync::Notify::new());
        self.cancels.lock().expect("cancels").insert(id.clone(), cancel.clone());
        let (device, files, cancels, next_exec, chunk) = (self.device.clone(), self.files.clone(), self.cancels.clone(), self.next_exec.clone(), self.chunk);
        tokio::spawn(async move {
            let worker = Worker { device, files, next_exec, chunk, request_id: id.clone(), cancel };
            worker.serve(frame.frame).await;
            cancels.lock().expect("cancels").remove(&id);
        });
    }
}

struct Worker {
    device: Arc<SimDevice>,
    files: Arc<std::sync::Mutex<std::collections::BTreeMap<String, Vec<u8>>>>,
    next_exec: Arc<std::sync::atomic::AtomicU32>,
    chunk: usize,
    request_id: String,
    cancel: Arc<tokio::sync::Notify>,
}

impl Worker {
    async fn send(&self, frames: Vec<pb::GrokBotUserComputerResponseFrame>) {
        let _ = self.device.submit(frames).await;
    }

    fn frame(&self, frame: pb::grok_bot_user_computer_response_frame::Frame) -> pb::GrokBotUserComputerResponseFrame {
        pb::GrokBotUserComputerResponseFrame { request_id: self.request_id.clone(), frame: Some(frame) }
    }

    fn throw0(&self, text: &str) -> pb::GrokBotUserComputerResponseFrame {
        control_frame(&self.request_id, json!({"throw": {"error": text}}), None)
    }

    fn file_error(&self, text: &str) -> pb::GrokBotUserComputerResponseFrame {
        self.frame(pb::grok_bot_user_computer_response_frame::Frame::FileError(pb::GrokBotUserComputerFileError { error: text.to_owned() }))
    }

    /// Under a server-authoritative credential, run exactly what the server authorised.
    fn allowed(&self, standing: bool, approval: bool) -> bool {
        !self.device.server_authoritative || standing || approval
    }

    fn path(&self, path: &str) -> String {
        if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/sd/{path}")
        }
    }

    async fn serve(&self, frame: Option<pb::grok_bot_user_computer_request_frame::Frame>) {
        use pb::grok_bot_user_computer_request_frame::Frame;
        use pb::grok_bot_user_computer_response_frame::Frame as Out;
        match frame {
            Some(Frame::Exec(exec)) => {
                if !self.allowed(exec.authorized_by_standing, exec.authorized_by_approval) {
                    return self.send(vec![self.throw0(TEXT_NOT_APPROVED)]).await;
                }
                self.exec(&exec.server_message_json).await;
            }
            Some(Frame::Upload(up)) => {
                if !self.allowed(up.authorized_by_standing, up.authorized_by_approval) {
                    return self.send(vec![self.file_error(TEXT_NOT_APPROVED)]).await;
                }
                self.files.lock().expect("files").insert(self.path(&up.path), up.data);
                self.send(vec![self.frame(Out::File(pb::GrokBotUserComputerFile { data: Vec::new(), seq: 0, last: true }))]).await;
            }
            Some(Frame::Download(down)) => {
                if !self.allowed(down.authorized_by_standing, down.authorized_by_approval) {
                    return self.send(vec![self.file_error(TEXT_NOT_APPROVED)]).await;
                }
                let data = self.files.lock().expect("files").get(&self.path(&down.path)).cloned();
                match data {
                    None => self.send(vec![self.file_error(&format!("No such file: {}", down.path))]).await,
                    Some(data) if data.is_empty() => self.send(vec![self.frame(Out::File(pb::GrokBotUserComputerFile { data, seq: 0, last: true }))]).await,
                    Some(data) => {
                        let chunks: Vec<&[u8]> = data.chunks(self.chunk.max(1)).collect();
                        // One chunk per Submit, in order.
                        for (i, chunk) in chunks.iter().enumerate() {
                            let file = pb::GrokBotUserComputerFile { data: chunk.to_vec(), seq: i as u32, last: i + 1 == chunks.len() };
                            self.send(vec![self.frame(Out::File(file))]).await;
                        }
                    }
                }
            }
            Some(Frame::MessagesOp(_)) => {
                let e = pb::GrokBotUserComputerMessagesError { error: TEXT_NOT_UNDERSTOOD.into(), error_code: None };
                self.send(vec![self.frame(Out::MessagesError(e))]).await;
            }
            Some(Frame::LocalTool(tool)) => {
                let r = pb::GrokBotUserComputerLocalToolResult {
                    status: "failed".into(),
                    error: format!("This computer has no \"{}\" tool.", tool.tool_id),
                    ..Default::default()
                };
                self.send(vec![self.frame(Out::LocalToolResult(r))]).await;
            }
            Some(Frame::DiscoverAiTool(_)) => self.send(vec![self.file_error(TEXT_NOT_UNDERSTOOD)]).await,
            Some(Frame::DesktopMcpOp(_)) => {
                let r = pb::GrokBotUserComputerDesktopMcpResult {
                    result_json: r#"{"kind":"error","error":"Desktop MCP host is not available on this computer."}"#.into(),
                };
                self.send(vec![self.frame(Out::DesktopMcpResult(r))]).await;
            }
            Some(Frame::PutFileToUrl(_) | Frame::GetFileFromUrl(_)) | None => self.send(vec![self.throw0(TEXT_NOT_UNDERSTOOD)]).await,
            Some(Frame::Cancel(_) | Frame::RetireApproval(_)) => {}
        }
    }

    async fn exec(&self, server_message_json: &str) {
        let message: Value = serde_json::from_str(server_message_json).unwrap_or(Value::Null);
        // The computer assigns its own exec id; the server's id is not echoed.
        let exec_id = self.next_exec.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let started = std::time::Instant::now();
        let id = &self.request_id;
        let client = |case: &str, body: Value| client_frame(id, json!({"id": exec_id, "localExecutionTimeMs": started.elapsed().as_millis() as u64, case: body}));
        let close = || control_frame(id, json!({"streamClose": {"id": exec_id}}), None);

        if let Some(args) = message.get("shellStreamArgs") {
            let command = args["command"].as_str().unwrap_or_default().trim().to_owned();
            if args["requestedSandboxPolicy"]["type"].as_str().is_some_and(|t| t.starts_with("TYPE_WORKSPACE")) {
                let unsupported = json!({"sandboxUnsupported": {"command": command, "sandboxPolicyType": args["requestedSandboxPolicy"]["type"], "reason": "Sandbox binary path was not configured"}});
                return self.send(vec![client("shellStream", unsupported), close()]).await;
            }
            if args["adminCommandDenylist"].as_array().is_some_and(|l| !l.is_empty()) {
                // A device that cannot evaluate a denylist must reject the command.
                let rejected = json!({"rejected": {"command": command, "reason": "This device cannot evaluate the administrator's command denylist."}});
                return self.send(vec![client("shellStream", rejected), close()]).await;
            }
            self.send(vec![client("shellStream", json!({"start": {"sandboxPolicy": {"type": "TYPE_INSECURE_NONE"}}}))]).await;
            let (stdout, stderr, code, aborted) = self.shell(&command, exec_id).await;
            let mut frames = Vec::new();
            if !stdout.is_empty() {
                frames.push(client("shellStream", json!({"stdout": {"data": stdout}})));
            }
            if !stderr.is_empty() {
                frames.push(client("shellStream", json!({"stderr": {"data": stderr}})));
            }
            let mut exit = json!({"cwd": "/sd", "localExecutionTimeMs": started.elapsed().as_millis() as u64});
            if aborted {
                exit["code"] = json!(4_294_967_295u32);
                exit["aborted"] = json!(true);
                exit["abortReason"] = json!("SHELL_ABORT_REASON_USER_ABORT");
            } else if code != 0 {
                exit["code"] = json!(code);
            }
            frames.push(client("shellStream", json!({"exit": exit})));
            frames.push(close());
            self.send(frames).await;
        } else if let Some(args) = message.get("readArgs") {
            let path = self.path(args["path"].as_str().unwrap_or_default());
            let data = self.files.lock().expect("files").get(&path).cloned();
            let result = match data.map(String::from_utf8) {
                None => json!({"fileNotFound": {"path": path}}),
                Some(Err(_)) => json!({"invalidFile": {"path": path, "reason": "File content is binary data, not text"}}),
                Some(Ok(text)) => json!({"success": {
                    "path": path, "content": text, "totalLines": text.split('\n').count(),
                    // 64-bit integers are decimal strings in proto3 JSON.
                    "fileSize": text.len().to_string(),
                }}),
            };
            self.send(vec![client("readResult", result), close()]).await;
        } else if let Some(args) = message.get("lsArgs") {
            let dir = self.path(args["path"].as_str().unwrap_or_default()).trim_end_matches('/').to_owned();
            let prefix = format!("{dir}/");
            let names: Vec<Value> = self
                .files
                .lock()
                .expect("files")
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .filter(|rest| !rest.contains('/'))
                .map(|name| json!({"name": name}))
                .collect();
            let root = json!({"absPath": dir, "childrenFiles": names, "childrenWereProcessed": true});
            self.send(vec![client("lsResult", json!({"success": {"directoryTreeRoot": root}})), close()]).await;
        } else {
            let case = message.as_object().and_then(|o| o.keys().find(|k| k.ends_with("Args") || k.ends_with("Request"))).cloned().unwrap_or_else(|| "unknown".into());
            let throw = control_frame(id, json!({"throw": {"id": exec_id, "error": format!("No handler found for server message of type {case}")}}), Some("unset"));
            self.send(vec![throw, close()]).await;
        }
    }

    /// The built-in commands. Returns stdout, stderr, exit code, aborted.
    async fn shell(&self, command: &str, exec_id: u32) -> (String, String, u32, bool) {
        let (name, rest) = command.split_once(char::is_whitespace).unwrap_or((command, ""));
        let rest = rest.trim();
        match name {
            "echo" => (format!("{rest}\n"), String::new(), 0, false),
            "true" | ":" => (String::new(), String::new(), 0, false),
            "false" => (String::new(), String::new(), 1, false),
            "exit" => (String::new(), String::new(), rest.parse().unwrap_or(0), false),
            "uname" => ("M5Stack Core2 (fakegrok simulated device)\n".into(), String::new(), 0, false),
            "help" => ("Built-in commands: echo, cat, ls, sleep, exit, true, false, uname, help. There is no bash.\n".into(), String::new(), 0, false),
            "cat" => match self.files.lock().expect("files").get(&self.path(rest)) {
                Some(data) => (String::from_utf8_lossy(data).into_owned(), String::new(), 0, false),
                None => (String::new(), format!("cat: {rest}: No such file or directory\n"), 1, false),
            },
            "ls" => {
                let names: Vec<String> = self.files.lock().expect("files").keys().filter_map(|k| k.strip_prefix("/sd/")).map(str::to_owned).collect();
                (names.iter().map(|n| format!("{n}\n")).collect(), String::new(), 0, false)
            }
            "sleep" => {
                let total = Duration::from_secs_f64(rest.parse().unwrap_or(1.0));
                let deadline = tokio::time::Instant::now() + total;
                let mut beat = tokio::time::interval_at(tokio::time::Instant::now() + Duration::from_secs(3), Duration::from_secs(3));
                loop {
                    tokio::select! {
                        () = tokio::time::sleep_until(deadline) => return (String::new(), String::new(), 0, false),
                        () = self.cancel.notified() => return (String::new(), String::new(), 0, true),
                        // A running exec proves it is alive every 3 s.
                        _ = beat.tick() => self.send(vec![control_frame(&self.request_id, json!({"heartbeat": {"id": exec_id}}), None)]).await,
                    }
                }
            }
            other => (String::new(), format!("sh: {other}: command not found (run `help`)\n"), 127, false),
        }
    }
}

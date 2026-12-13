//! Sign-in, token refresh and authenticated calls (spec §1, §2.5 profile B and C).
//!
//! A [`Session`] owns the unary connection pool, the clock estimate and the tokens. Everything
//! else in the crate (computer channel, chats, voice mint) goes through its
//! [`Session::unary`] family, which adds the user header profile, refreshes the access token
//! five minutes before it expires, and answers an `unauthenticated` with one forced refresh and
//! one retry.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::fmt::Write as _;

use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use grokpb::aiserver::v1 as pb;
use grokpb::connect::Code;
use grokpb::{b64, checksum, profile, Message};
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use sha2::{Digest, Sha256};

use crate::connect::{Auth, CallMeta, CallOpts, ClientInfo, Rpc, UserHeaders};
use crate::error::{Error, ProtocolError, Result};
use crate::http::{
    ConnConfig, Connector, HeadWriter, Lease, Method, NoBody, Origin, Pool, Request, RequestBody,
};
use crate::json::{self, Scalar};
use crate::time::{Clock, TimeBase};

/// Deadline of every auth REST call and of the profile check.
const REST_TIMEOUT: Duration = Duration::from_secs(20);
/// Refresh when the access token has less than this left.
const REFRESH_MARGIN_MS: u64 = 5 * 60 * 1000;
/// A token rejected by the server triggers at most one forced refresh per this period.
const FORCED_REFRESH_COOLDOWN: Duration = Duration::from_secs(5 * 60);
/// While refreshes are held ([`Session::hold_refreshes`]), the timed refresh waits until the
/// access token has no more than this left.
const HELD_FLOOR_MS: u64 = 60 * 1000;
const MAX_LOGIN_POLLS: u32 = 150;
const MAX_LOGIN_WAIT: Duration = Duration::from_secs(20 * 60);
const BOUND_PREFIX: &str = "session_rt_";

/// A source of cryptographically secure random bytes (the hardware RNG).
pub trait Rng {
    fn fill(&self, buf: &mut [u8]);
}

/// A random UUIDv4, lower-case with dashes.
pub fn uuid_v4(rng: &dyn Rng) -> String {
    let mut b = [0u8; 16];
    rng.fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let mut out = String::with_capacity(36);
    for (i, byte) in b.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Lower-case hex of SHA-256.
pub fn sha256_hex(data: &[u8]) -> String {
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(data) {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The P-256 key a session is bound to (RFC 9449). The private scalar is what is stored; the
/// signing key and the public key's coordinates are derived from it once, when the key is made
/// or restored: each derivation is a scalar multiplication in software (~90 ms on the
/// station's PRO core, whose executor also runs the network), and a proof needed two of them
/// besides its signature's.
#[derive(Clone)]
pub struct DpopKey {
    secret: [u8; 32],
    key: SigningKey,
    /// The public key's coordinates, base64url (the proof's `jwk`).
    x: String,
    y: String,
}

impl PartialEq for DpopKey {
    fn eq(&self, other: &Self) -> bool {
        self.secret == other.secret
    }
}

impl Eq for DpopKey {}

impl core::fmt::Debug for DpopKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("DpopKey(<redacted>)")
    }
}

impl DpopKey {
    /// A fresh key from the RNG.
    pub fn generate(rng: &dyn Rng) -> Self {
        let mut secret = [0u8; 32];
        loop {
            rng.fill(&mut secret);
            // Rejects zero and values at or above the group order (probability 2^-32).
            if let Some(key) = Self::from_secret(secret) {
                return key;
            }
        }
    }

    /// Restores a key from its stored private scalar.
    pub fn from_secret(secret: [u8; 32]) -> Option<Self> {
        let key = SigningKey::from_slice(&secret).ok()?;
        let point = key.verifying_key().to_encoded_point(false);
        let coord = |c: Option<&p256::FieldBytes>| {
            c.map(|c| b64::encode_url_nopad(&c[..])).unwrap_or_default()
        };
        let (x, y) = (coord(point.x()), coord(point.y()));
        Some(Self { secret, key, x, y })
    }

    /// The private scalar, for the token store.
    pub fn secret(&self) -> [u8; 32] {
        self.secret
    }

    #[cfg(test)]
    fn signing_key(&self) -> Option<SigningKey> {
        Some(self.key.clone())
    }

    /// RFC 7638 thumbprint of the public key (`dpop_jkt`).
    pub fn thumbprint(&self) -> String {
        let (x, y) = (&self.x, &self.y);
        let jwk = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
        b64::encode_url_nopad(&Sha256::digest(jwk.as_bytes()))
    }

    /// A DPoP proof (compact JWS, ES256 with an `r‖s` signature) for one request.
    pub fn proof(&self, htm: &str, htu: &str, iat_secs: u64, jti: &str) -> String {
        let (x, y) = (&self.x, &self.y);
        let header = format!(
            r#"{{"typ":"dpop+jwt","alg":"ES256","jwk":{{"kty":"EC","crv":"P-256","x":"{x}","y":"{y}"}}}}"#
        );
        let claims = format!(r#"{{"jti":"{jti}","htm":"{htm}","htu":"{htu}","iat":{iat_secs}}}"#);
        let mut out = b64::encode_url_nopad(header.as_bytes());
        out.push('.');
        out.push_str(&b64::encode_url_nopad(claims.as_bytes()));
        let signature: Signature = self.key.sign(out.as_bytes());
        out.push('.');
        out.push_str(&b64::encode_url_nopad(&signature.to_bytes()));
        out
    }
}

/// `exp` (Unix seconds) and `sub` of a JWT, read without verifying anything.
pub fn jwt_claims(token: &str) -> (Option<u64>, Option<String>) {
    let mut parts = token.split('.');
    let (Some(_), Some(payload)) = (parts.next(), parts.next()) else {
        return (None, None);
    };
    let Some(raw) = b64::decode(payload) else {
        return (None, None);
    };
    let Ok(found) = json::extract(&raw, &["exp", "sub"], 256) else {
        return (None, None);
    };
    let exp = found[0]
        .as_ref()
        .and_then(Scalar::as_f64)
        .filter(|e| *e > 0.0)
        .map(|e| e as u64);
    let sub = found[1].as_ref().and_then(Scalar::as_str).map(String::from);
    (exp, sub)
}

/// What is persisted of a session.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct StoredSession {
    pub access_token: String,
    pub refresh_token: String,
    /// Private scalar of the DPoP key of a bound session. Must live exactly as long as the
    /// refresh token.
    pub dpop_key: Option<[u8; 32]>,
    pub auth_id: Option<String>,
    /// The selected team (a positive number) if the login named one.
    pub team_id: Option<i64>,
    pub email: Option<String>,
    /// Expiry of the access token from the refresh answer's `expires_in`, for tokens without
    /// an `exp` claim.
    pub expires_at_ms: Option<u64>,
}

impl core::fmt::Debug for StoredSession {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StoredSession")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("dpop_key", &self.dpop_key.map(|_| "<redacted>"))
            .field("auth_id", &self.auth_id)
            .field("team_id", &self.team_id)
            .field("email", &self.email.as_ref().map(|_| "<redacted>"))
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

impl StoredSession {
    /// A compact binary form for key-value stores (NVS): one record holds everything, so one
    /// atomic write replaces refresh token and key together.
    pub fn to_bytes(&self) -> Vec<u8> {
        fn field(out: &mut Vec<u8>, tag: u8, data: &[u8]) {
            out.push(tag);
            out.extend_from_slice(&(data.len() as u16).to_le_bytes());
            out.extend_from_slice(data);
        }
        let mut out = Vec::with_capacity(self.access_token.len() + self.refresh_token.len() + 160);
        out.push(1); // format version
        field(&mut out, 1, self.access_token.as_bytes());
        field(&mut out, 2, self.refresh_token.as_bytes());
        if let Some(key) = &self.dpop_key {
            field(&mut out, 3, key);
        }
        if let Some(v) = &self.auth_id {
            field(&mut out, 4, v.as_bytes());
        }
        if let Some(v) = self.team_id {
            field(&mut out, 5, &v.to_le_bytes());
        }
        if let Some(v) = &self.email {
            field(&mut out, 6, v.as_bytes());
        }
        if let Some(v) = self.expires_at_ms {
            field(&mut out, 7, &v.to_le_bytes());
        }
        out
    }

    /// Reverses [`StoredSession::to_bytes`]. `None` for anything else.
    pub fn from_bytes(mut data: &[u8]) -> Option<Self> {
        if data.first() != Some(&1) {
            return None;
        }
        data = &data[1..];
        let mut out = Self::default();
        while !data.is_empty() {
            if data.len() < 3 {
                return None;
            }
            let (tag, len) = (data[0], u16::from_le_bytes([data[1], data[2]]) as usize);
            let value = data.get(3..3 + len)?;
            data = &data[3 + len..];
            let text = || core::str::from_utf8(value).ok().map(String::from);
            match tag {
                1 => out.access_token = text()?,
                2 => out.refresh_token = text()?,
                3 => out.dpop_key = Some(value.try_into().ok()?),
                4 => out.auth_id = Some(text()?),
                5 => out.team_id = Some(i64::from_le_bytes(value.try_into().ok()?)),
                6 => out.email = Some(text()?),
                7 => out.expires_at_ms = Some(u64::from_le_bytes(value.try_into().ok()?)),
                _ => {}
            }
        }
        (!out.access_token.is_empty() || !out.refresh_token.is_empty()).then_some(out)
    }

    fn is_bound(&self) -> bool {
        self.dpop_key.is_some()
    }
}

/// The persistent store failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreError;

/// Persistence of the session. `save` must be atomic (write the new record, then switch) and
/// durable when it returns: the refresh token rotates on every refresh and the server
/// invalidates the old one, so a lost write logs the device out.
pub trait TokenStore {
    async fn load(&self) -> core::result::Result<Option<StoredSession>, StoreError>;
    async fn save(&self, session: &StoredSession) -> core::result::Result<(), StoreError>;
    async fn clear(&self) -> core::result::Result<(), StoreError>;
}

/// Who is signed in.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Account {
    pub auth_id: String,
    pub email: Option<String>,
    pub team_id: Option<i64>,
}

/// Settings of a [`Session`].
#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Base URL of the backend (`https://api2.cursor.sh`).
    pub api_base: String,
    /// Base URL of the login page the user's phone opens (`https://cursor.com`).
    pub website_base: String,
    /// `x-cursor-client-version`, also inside the `User-Agent`. Keep it a runtime setting: the
    /// server has an "outdated client" error.
    pub client_version: String,
    /// `x-cursor-client-os` and the login intent's `platform`. See the README for why a
    /// station should say `linux`.
    pub client_os: String,
    /// `deviceName` of the login intent, presumably shown on the sign-in page.
    pub device_name: String,
    /// `x-ghost-mode`. `true` is the safe minimum (the server then treats the account as
    /// privacy-mode on).
    pub ghost_mode: bool,
    /// IANA time zone for `x-cursor-timezone` on message sends, if known.
    pub timezone: Option<String>,
    /// Buffers and timeouts of the unary connection(s).
    pub conn: ConnConfig,
    /// A unary call that has waited this long for the main connection may open the transient
    /// overflow connection. `None`: never more than one unary connection.
    pub overflow_after: Option<Duration>,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            api_base: "https://api2.cursor.sh".into(),
            website_base: "https://cursor.com".into(),
            client_version: profile::PROTOCOL_VERSION.into(),
            client_os: "linux".into(),
            device_name: "MicroStation".into(),
            ghost_mode: true,
            timezone: None,
            conn: ConnConfig::default(),
            overflow_after: Some(Duration::from_secs(2)),
        }
    }
}

/// A login in progress: what to show (QR code of [`Login::url`], [`Login::short_code`] as the
/// verification code) and the material for polling.
pub struct Login {
    /// The login URL for the QR code (193 bytes with the production website).
    pub url: String,
    /// The verification code the sign-in page shows for this login. `None` in the legacy flow.
    pub short_code: Option<String>,
    uuid: String,
    verifier: String,
    key: Option<DpopKey>,
    polls: u32,
    failures: u8,
    started: Instant,
}

impl core::fmt::Debug for Login {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Login")
            .field("url", &self.url)
            .field("short_code", &self.short_code)
            .field("legacy", &self.key.is_none())
            .field("polls", &self.polls)
            .finish_non_exhaustive()
    }
}

impl Login {
    /// True for the fallback flow without DPoP key and verification code.
    pub fn is_legacy(&self) -> bool {
        self.key.is_none()
    }

    /// Polls made so far.
    pub fn polls(&self) -> u32 {
        self.polls
    }

    /// How long to sleep before the next poll: `min(1 s × 1.2ⁿ, 10 s)` after poll *n*.
    pub fn next_delay(&self) -> Duration {
        let mut ms = 1000u64;
        for _ in 1..self.polls {
            ms = ms * 6 / 5;
            if ms >= 10_000 {
                ms = 10_000;
                break;
            }
        }
        Duration::from_millis(ms)
    }
}

/// Result of one login poll.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginPoll {
    /// Not signed in yet: sleep [`Login::next_delay`] and poll again.
    Pending,
    Done(Account),
}

struct AuthState {
    session: Option<StoredSession>,
    /// Bumped whenever the access token changes.
    seq: u32,
    last_forced: Option<Instant>,
}

struct RestReply {
    status: u16,
    body: Vec<u8>,
    clock_moved_ms: u64,
}

/// The authenticated client core. Shared by reference between the tasks of one executor.
pub struct Session<'a, C: Connector, T: TokenStore> {
    cfg: ClientConfig,
    info: ClientInfo,
    origin: Origin,
    pool: Pool<'a, C>,
    time: TimeBase<'a>,
    rng: &'a dyn Rng,
    store: &'a T,
    machine_id: RefCell<String>,
    state: RefCell<AuthState>,
    refresh_lock: Mutex<NoopRawMutex, ()>,
    /// Set while [`Session::maintain`] runs: refreshes are then left to it.
    maintained: Cell<bool>,
    refresh_wanted: Signal<NoopRawMutex, ()>,
    /// Counts finished refresh attempts of the maintainer and holds the last outcome.
    refresh_round: Cell<u32>,
    refresh_outcome: RefCell<Result<()>>,
    /// Sequence number of a token a stream was refused with.
    rejected: Cell<Option<u32>>,
    /// The machine id is known to the server as a registered computer.
    registered: Cell<bool>,
    /// Holds of the timed refresh ([`Session::hold_refreshes`]), and the end of the last one.
    held: Cell<u32>,
    hold_over: Signal<NoopRawMutex, ()>,
}

/// While it lives, [`Session::maintain`] does not refresh the access token on its timer (only
/// when the token is about to run out, or a caller needs it). See [`Session::hold_refreshes`].
pub struct RefreshHold<'s> {
    held: &'s Cell<u32>,
    over: &'s Signal<NoopRawMutex, ()>,
}

impl Drop for RefreshHold<'_> {
    fn drop(&mut self) {
        self.held.set(self.held.get().saturating_sub(1));
        if self.held.get() == 0 {
            self.over.signal(());
        }
    }
}

struct MaintainGuard<'s>(&'s Cell<bool>);

impl Drop for MaintainGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

impl<'a, C: Connector, T: TokenStore> Session<'a, C, T> {
    /// Creates the client. `machine_id` is the station's persistent UUID (it is part of the
    /// `x-cursor-checksum` of every user RPC); see [`crate::computer::load_or_create_machine`].
    pub fn new(
        connector: &'a C,
        clock: &'a dyn Clock,
        rng: &'a dyn Rng,
        store: &'a T,
        machine_id: &str,
        cfg: ClientConfig,
    ) -> Result<Self> {
        let origin = Origin::parse(&cfg.api_base)?;
        Origin::parse(&cfg.website_base)?;
        let info = ClientInfo::new(&cfg.client_version, &cfg.client_os);
        let pool = Pool::new(connector, origin.clone(), cfg.conn, cfg.overflow_after);
        Ok(Self {
            cfg,
            info,
            origin,
            pool,
            time: TimeBase::new(clock),
            rng,
            store,
            machine_id: RefCell::new(machine_id.into()),
            state: RefCell::new(AuthState {
                session: None,
                seq: 0,
                last_forced: None,
            }),
            refresh_lock: Mutex::new(()),
            maintained: Cell::new(false),
            refresh_wanted: Signal::new(),
            refresh_round: Cell::new(0),
            refresh_outcome: RefCell::new(Ok(())),
            rejected: Cell::new(None),
            registered: Cell::new(false),
            held: Cell::new(0),
            hold_over: Signal::new(),
        })
    }

    pub fn config(&self) -> &ClientConfig {
        &self.cfg
    }

    pub fn client_info(&self) -> &ClientInfo {
        &self.info
    }

    /// The clock estimate (embedder clock corrected by server `Date` headers).
    pub fn time(&self) -> &TimeBase<'a> {
        &self.time
    }

    /// The unary connection pool.
    pub fn pool(&self) -> &Pool<'a, C> {
        &self.pool
    }

    pub fn rng(&self) -> &'a dyn Rng {
        self.rng
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    pub fn machine_id(&self) -> String {
        self.machine_id.borrow().clone()
    }

    /// Records whether the machine id is registered as a computer of the account (the broker
    /// does this). Only then do chat messages name it as the computer the user is at.
    pub fn set_machine_registered(&self, registered: bool) {
        self.registered.set(registered);
    }

    pub fn machine_registered(&self) -> bool {
        self.registered.get()
    }

    pub(crate) fn rpc(&self) -> Rpc<'_> {
        Rpc {
            info: &self.info,
            time: &self.time,
        }
    }

    // --- state --------------------------------------------------------------------------------

    /// Loads the stored session, if any. Returns whether the client is signed in.
    pub async fn restore(&self) -> Result<bool> {
        let loaded = self.store.load().await.map_err(|_| Error::Store)?;
        let session = loaded.filter(|s| !s.access_token.is_empty() || !s.refresh_token.is_empty());
        let mut st = self.state.borrow_mut();
        st.seq = st.seq.wrapping_add(1);
        st.session = session;
        Ok(st.session.is_some())
    }

    pub fn is_signed_in(&self) -> bool {
        self.state.borrow().session.is_some()
    }

    /// The signed-in account, from the stored session.
    pub fn account(&self) -> Option<Account> {
        let st = self.state.borrow();
        let s = st.session.as_ref()?;
        let auth_id = s
            .auth_id
            .clone()
            .or_else(|| jwt_claims(&s.access_token).1)
            .unwrap_or_default();
        Some(Account {
            auth_id,
            email: s.email.clone(),
            team_id: s.team_id,
        })
    }

    /// `sha256(sub + "\0" + team_id)`: what a cached computer credential is scoped to.
    pub fn account_scope(&self) -> Option<String> {
        let account = self.account()?;
        let team = account.team_id.map(|t| t.to_string()).unwrap_or_default();
        Some(sha256_hex(
            format!("{}\0{}", account.auth_id, team).as_bytes(),
        ))
    }

    /// Unix milliseconds at which the access token expires, if known.
    pub fn access_expires_at_ms(&self) -> Option<u64> {
        let st = self.state.borrow();
        let s = st.session.as_ref()?;
        jwt_claims(&s.access_token)
            .0
            .map(|e| e.saturating_mul(1000))
            .or(s.expires_at_ms)
    }

    fn needs_refresh(&self) -> bool {
        self.needs_refresh_within(0)
    }

    /// The access token is due for a refresh `ahead_ms` from now.
    fn needs_refresh_within(&self, ahead_ms: u64) -> bool {
        match (self.access_expires_at_ms(), self.time.now_ms()) {
            (Some(exp), Some(now)) => {
                exp < now
                    .saturating_add(REFRESH_MARGIN_MS)
                    .saturating_add(ahead_ms)
            }
            // A token of unknown lifetime (or an unknown clock) is used until the server
            // rejects it.
            _ => self
                .state
                .borrow()
                .session
                .as_ref()
                .is_some_and(|s| s.access_token.is_empty()),
        }
    }

    /// Forgets the session locally and in the store. Best effort towards the server.
    pub async fn logout(&self) -> Result<()> {
        let token = self
            .state
            .borrow()
            .session
            .as_ref()
            .map(|s| s.access_token.clone());
        self.wipe().await?;
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            let headers = |h: &mut HeadWriter<'_>| {
                h.header("Content-Type", "application/json");
                h.header("User-Agent", profile::AUTH_USER_AGENT);
                h.header_fmt("Authorization", format_args!("Bearer {token}"));
            };
            let req = Request {
                method: Method::Post,
                path: "/auth/logout",
                headers: &headers,
                capture: ["", ""],
            };
            let mut lease = self.pool.acquire().await;
            lease.set_timeout(Some(Duration::from_secs(15)));
            if lease.request(&req, &mut &b"{}"[..]).await.is_ok() {
                let _ = lease.discard(4096).await;
            }
            lease.set_deadline(None);
        }
        Ok(())
    }

    async fn wipe(&self) -> Result<()> {
        {
            let mut st = self.state.borrow_mut();
            st.session = None;
            st.seq = st.seq.wrapping_add(1);
            // the cooldown belongs to the session that is gone: the next one must be able to
            // refresh at once when its token is rejected
            st.last_forced = None;
        }
        self.store.clear().await.map_err(|_| Error::Store)
    }

    // --- auth REST (profile C) --------------------------------------------------------------------

    async fn rest(
        &self,
        method: Method,
        path: &str,
        refresh: bool,
        dpop: Option<&str>,
        body: &[u8],
    ) -> Result<RestReply> {
        let headers = |h: &mut HeadWriter<'_>| {
            h.header("Content-Type", "application/json");
            h.header(
                "User-Agent",
                if refresh {
                    profile::REFRESH_USER_AGENT
                } else {
                    profile::AUTH_USER_AGENT
                },
            );
            if !refresh {
                h.header("X-Cursor-Client-App", profile::CLIENT_APP);
            }
            if let Some(proof) = dpop {
                h.header("DPoP", proof);
            }
            h.header("Accept", "*/*");
            h.header("Accept-Language", "*");
            h.header("Sec-Fetch-Mode", "cors");
        };
        let req = Request {
            method,
            path,
            headers: &headers,
            capture: ["", ""],
        };
        let mut lease = self.pool.acquire().await;
        if refresh {
            // A refresh must never be replayed on a guess (the token rotates): no reuse of a
            // kept-alive connection that might be stale, hence no automatic retry.
            lease.close();
        }
        lease.set_timeout(Some(REST_TIMEOUT));
        let head = if method == Method::Get {
            lease.request(&req, &mut NoBody).await?
        } else {
            lease.request(&req, &mut &body[..]).await?
        };
        let clock_moved_ms = head.date.map_or(0, |d| self.time.observe_date_ms(d));
        let mut out = Vec::new();
        if head.encoded {
            lease.close();
            return Err(ProtocolError::UnsupportedEncoding.into());
        }
        lease.read_to_end(&mut out, 16 * 1024).await?;
        lease.set_deadline(None);
        Ok(RestReply {
            status: head.status,
            body: out,
            clock_moved_ms,
        })
    }

    fn htu(&self, path: &str) -> String {
        let mut out = self.origin.base();
        out.push_str(path);
        out
    }

    fn proof(&self, key: &DpopKey, path: &str) -> String {
        let iat = self.time.now_ms_or_zero() / 1000;
        key.proof("POST", &self.htu(path), iat, &uuid_v4(self.rng))
    }

    /// A POST with a DPoP proof (if `key` is given), following the rule "401
    /// `invalid_dpop_proof` whose `Date` moves the clock by a second or more is retried once".
    async fn rest_with_proof(
        &self,
        path: &str,
        refresh: bool,
        key: Option<&DpopKey>,
        body: &[u8],
    ) -> Result<RestReply> {
        let mut retried = false;
        loop {
            let proof = key.map(|k| self.proof(k, path));
            let reply = self
                .rest(Method::Post, path, refresh, proof.as_deref(), body)
                .await?;
            if reply.status == 401
                && key.is_some()
                && !retried
                && reply.clock_moved_ms >= 1000
                && json_error_is(&reply.body, "invalid_dpop_proof")
            {
                log::info!(
                    "DPoP proof refused; clock corrected from the server's Date header, retrying"
                );
                retried = true;
                continue;
            }
            return Ok(reply);
        }
    }

    /// Learns the server's time without credentials: a poll for a login that does not exist
    /// answers 404 with a `Date` header. Only needed when the device has no clock and no
    /// response has been seen yet (it is called automatically before the first user RPC then).
    pub async fn sync_time(&self) -> Result<()> {
        let mut verifier = [0u8; 32];
        self.rng.fill(&mut verifier);
        let path = format!(
            "/auth/poll?uuid={}&verifier={}",
            uuid_v4(self.rng),
            b64::encode_url_nopad(&verifier)
        );
        self.rest(Method::Get, &path, false, None, &[]).await?;
        if self.time.is_synced() {
            Ok(())
        } else {
            Err(ProtocolError::BadHead.into())
        }
    }

    // --- login --------------------------------------------------------------------------------

    fn login_url(&self, challenge: &str, uuid: &str) -> String {
        format!(
            "{}/loginDeepControl?challenge={challenge}&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid={uuid}",
            self.cfg.website_base.trim_end_matches('/')
        )
    }

    fn login_material(&self) -> (String, String, String) {
        let mut raw = [0u8; 32];
        self.rng.fill(&mut raw);
        let verifier = b64::encode_url_nopad(&raw);
        let challenge = b64::encode_url_nopad(&Sha256::digest(verifier.as_bytes()));
        (uuid_v4(self.rng), verifier, challenge)
    }

    /// Starts a login: registers a login intent bound to a fresh P-256 key and returns the URL
    /// and verification code to display. If the intent cannot be registered the legacy flow
    /// (no key, no code) is used, as the desktop does; a policy refusal (403) ends the login.
    pub async fn begin_login(&self) -> Result<Login> {
        let (uuid, verifier, challenge) = self.login_material();
        let key = DpopKey::generate(self.rng);
        let mut body = Vec::new();
        let mut o = json::Obj::begin(&mut body);
        o.str("uuid", &uuid)
            .str("challenge", &challenge)
            .str("deviceName", &device_name(&self.cfg.device_name))
            .str("platform", &self.cfg.client_os)
            .str("dpop_jkt", &key.thumbprint());
        o.end();
        match self
            .rest(Method::Post, "/auth/login_intent", false, None, &body)
            .await
        {
            Ok(reply) if (200..300).contains(&reply.status) => {
                let code = json::extract(&reply.body, &["shortCode"], 64)
                    .ok()
                    .and_then(|mut v| v.pop().flatten());
                if let Some(Scalar::Str(code)) =
                    code.filter(|c| c.as_str().is_some_and(|s| !s.is_empty()))
                {
                    return Ok(Login {
                        url: self.login_url(&challenge, &uuid),
                        short_code: Some(code),
                        uuid,
                        verifier,
                        key: Some(key),
                        polls: 0,
                        failures: 0,
                        started: Instant::now(),
                    });
                }
                log::warn!("login intent answered without a short code; using the legacy login");
            }
            Ok(reply) if reply.status == 403 => return Err(Error::LoginDenied),
            Ok(reply) => log::warn!(
                "login intent refused with status {}; using the legacy login",
                reply.status
            ),
            Err(e) => log::warn!("login intent failed ({e}); using the legacy login"),
        }
        // A new login: new uuid and verifier, no key, no short code.
        let (uuid, verifier, challenge) = self.login_material();
        Ok(Login {
            url: self.login_url(&challenge, &uuid),
            short_code: None,
            uuid,
            verifier,
            key: None,
            polls: 0,
            failures: 0,
            started: Instant::now(),
        })
    }

    /// Polls once. On `Pending`, sleep [`Login::next_delay`] and call again. Three consecutive
    /// failures, 150 polls or 20 minutes end the login with [`Error::LoginFailed`].
    pub async fn poll_login(&self, login: &mut Login) -> Result<LoginPoll> {
        if login.polls >= MAX_LOGIN_POLLS || login.started.elapsed() > MAX_LOGIN_WAIT {
            return Err(Error::LoginFailed);
        }
        login.polls += 1;
        let reply = match &login.key {
            Some(key) => {
                let mut body = Vec::new();
                let mut o = json::Obj::begin(&mut body);
                o.str("uuid", &login.uuid).str("verifier", &login.verifier);
                o.end();
                self.rest_with_proof("/auth/poll", false, Some(key), &body)
                    .await
            }
            None => {
                // Never logged: the query holds the verifier.
                let path = format!("/auth/poll?uuid={}&verifier={}", login.uuid, login.verifier);
                self.rest(Method::Get, &path, false, None, &[]).await
            }
        };
        let failure = match reply {
            Ok(reply) if reply.status == 404 => {
                login.failures = 0;
                return Ok(LoginPoll::Pending);
            }
            Ok(reply) if (200..300).contains(&reply.status) => {
                match self.accept_tokens(login, &reply.body).await {
                    Ok(account) => return Ok(LoginPoll::Done(account)),
                    Err(Error::Store) => return Err(Error::Store),
                    Err(e) => e,
                }
            }
            Ok(reply)
                if reply.status == 403
                    && json_error_is(&reply.body, "sign_in_policy_violation") =>
            {
                return Err(Error::LoginDenied)
            }
            Ok(reply) => Error::Http(reply.status),
            Err(e) => e,
        };
        login.failures += 1;
        log::warn!("login poll failed ({failure}), {} in a row", login.failures);
        if login.failures >= 3 {
            return Err(Error::LoginFailed);
        }
        Ok(LoginPoll::Pending)
    }

    /// Polls with the protocol's schedule until the user has signed in.
    pub async fn wait_login(&self, login: &mut Login) -> Result<Account> {
        loop {
            match self.poll_login(login).await? {
                LoginPoll::Done(account) => return Ok(account),
                LoginPoll::Pending => Timer::after(login.next_delay()).await,
            }
        }
    }

    async fn accept_tokens(&self, login: &Login, body: &[u8]) -> Result<Account> {
        let keys = [
            "accessToken",
            "refreshToken",
            "token_type",
            "tokenType",
            "authId",
            "selectedTeamId",
        ];
        let mut found = json::extract(body, &keys, 4096)
            .map_err(|_| Error::Protocol(ProtocolError::BadJson))?;
        let mut text = |i: usize| match found[i].take() {
            Some(Scalar::Str(s)) if !s.is_empty() => Some(s),
            _ => None,
        };
        let (Some(access), Some(refresh)) = (text(0), text(1)) else {
            return Err(ProtocolError::BadJson.into());
        };
        let token_type = text(2).or_else(|| text(3));
        let auth_id = text(4).or_else(|| jwt_claims(&access).1);
        // Kept only if it is a JSON number that is a positive safe integer.
        let team_id = found[5]
            .as_ref()
            .and_then(Scalar::as_f64)
            .filter(|t| *t >= 1.0 && *t <= 9_007_199_254_740_991.0 && *t == (*t as i64) as f64)
            .map(|t| t as i64);
        let bound = token_type.as_deref() == Some("DPoP") || refresh.starts_with(BOUND_PREFIX);
        let dpop_key = match (&login.key, bound) {
            (Some(key), true) => Some(key.secret()),
            (None, true) => {
                log::warn!("the server bound the session to a key this login does not have");
                None
            }
            _ => None,
        };
        let mut session = StoredSession {
            access_token: access,
            refresh_token: refresh,
            dpop_key,
            auth_id: auth_id.clone(),
            team_id,
            email: None,
            expires_at_ms: None,
        };
        // Saved before the profile check.
        self.store.save(&session).await.map_err(|_| Error::Store)?;
        self.adopt(session.clone());
        self.state.borrow_mut().last_forced = None;
        let mut account = Account {
            auth_id: auth_id.unwrap_or_default(),
            email: None,
            team_id,
        };
        match self.get_me().await {
            Ok(me) => {
                if !me.auth_id.is_empty() {
                    account.auth_id = me.auth_id.clone();
                    session.auth_id = Some(me.auth_id);
                }
                account.email = me.email.clone();
                session.email = me.email;
                // The access token may have been refreshed meanwhile: only the profile is new.
                let merged = {
                    let st = self.state.borrow();
                    st.session.as_ref().map(|current| StoredSession {
                        auth_id: session.auth_id.clone(),
                        email: session.email.clone(),
                        ..current.clone()
                    })
                };
                if let Some(merged) = merged {
                    self.store.save(&merged).await.map_err(|_| Error::Store)?;
                    self.state.borrow_mut().session = Some(merged);
                }
            }
            Err(e) => log::warn!("tokens saved; profile verification failed: {e}"),
        }
        Ok(account)
    }

    fn adopt(&self, session: StoredSession) {
        let mut st = self.state.borrow_mut();
        st.session = Some(session);
        st.seq = st.seq.wrapping_add(1);
    }

    // --- refresh ------------------------------------------------------------------------------

    /// Refreshes the access token now (single flight). The rotated refresh token is persisted
    /// before the new access token is used for anything.
    pub async fn refresh_now(&self) -> Result<()> {
        let seq = self.state.borrow().seq;
        self.refresh(seq).await
    }

    /// Refreshes the access token now if it would come due within `ahead` (single flight, by
    /// the maintainer if it runs). Before something that should not be interrupted by a
    /// refresh — a call: a refresh signs a DPoP proof, which takes the network's core for a
    /// moment ([`DpopKey`]) — together with [`Session::hold_refreshes`].
    pub async fn refresh_ahead(&self, ahead: Duration) -> Result<()> {
        self.ensure_fresh_ahead(None, ahead.as_millis())
            .await
            .map(|_| ())
    }

    /// Holds the maintainer's timed refresh while the returned guard lives: it waits for the
    /// guard's end unless the token is about to run out (a minute left). Refreshes asked for by
    /// a call that needs a token, or forced by a rejected one, still happen.
    pub fn hold_refreshes(&self) -> RefreshHold<'_> {
        self.held.set(self.held.get() + 1);
        RefreshHold {
            held: &self.held,
            over: &self.hold_over,
        }
    }

    /// One refresh, unless the token changed since the caller looked (`seen_seq`).
    async fn refresh(&self, seen_seq: u32) -> Result<()> {
        let _flight = self.refresh_lock.lock().await;
        let (current, token, key) = {
            let st = self.state.borrow();
            let Some(s) = st.session.as_ref() else {
                return Err(Error::NotLoggedIn);
            };
            let key = s.dpop_key.and_then(DpopKey::from_secret);
            // An unbound session sends the longer-lived of its two tokens.
            let token = if s.is_bound() || s.refresh_token.is_empty() {
                s.refresh_token.clone()
            } else {
                longer_lived(&s.access_token, &s.refresh_token).into()
            };
            (st.seq, token, key)
        };
        if current != seen_seq {
            // Somebody else refreshed while this caller waited for the lock.
            return Ok(());
        }
        if token.is_empty() {
            return Err(Error::NotLoggedIn);
        }
        let mut body = Vec::new();
        let mut o = json::Obj::begin(&mut body);
        o.str("grant_type", "refresh_token")
            .str("refresh_token", &token);
        o.end();
        drop(token);
        let reply = self
            .rest_with_proof("/oauth/token", true, key.as_ref(), &body)
            .await?;
        body.clear();
        if !(200..300).contains(&reply.status) {
            // Transient, whatever the body says: keep the session and retry later.
            return Err(Error::Http(reply.status));
        }
        let keys = [
            "access_token",
            "refresh_token",
            "expires_in",
            "shouldLogout",
        ];
        let mut found = json::extract(&reply.body, &keys, 4096)
            .map_err(|_| Error::Protocol(ProtocolError::BadJson))?;
        if found[3] == Some(Scalar::Bool(true)) {
            log::warn!("the server revoked the session");
            self.wipe().await?;
            return Err(Error::SessionRevoked);
        }
        let Some(Scalar::Str(access)) = found[0]
            .take()
            .filter(|a| a.as_str().is_some_and(|s| !s.is_empty()))
        else {
            return Err(ProtocolError::BadJson.into());
        };
        let new_refresh = match found[1].take() {
            Some(Scalar::Str(r)) if !r.is_empty() => Some(r),
            _ => None,
        };
        let expires_in = found[2]
            .as_ref()
            .and_then(Scalar::as_f64)
            .filter(|e| *e > 0.0);
        let next = {
            let st = self.state.borrow();
            let Some(old) = st.session.as_ref() else {
                return Err(Error::NotLoggedIn);
            };
            let refresh_token = match new_refresh {
                Some(r) => r,
                None if old.is_bound() => old.refresh_token.clone(),
                None => longer_lived(&access, &old.refresh_token).into(),
            };
            let expires_at_ms = expires_in
                .and_then(|secs| self.time.now_ms().map(|now| now + (secs * 1000.0) as u64));
            StoredSession {
                access_token: access,
                refresh_token,
                expires_at_ms,
                ..old.clone()
            }
        };
        // Persist first: the old refresh token is dead from now on.
        if self.store.save(&next).await.is_err() {
            log::error!("could not persist the rotated refresh token; retrying once");
            if self.store.save(&next).await.is_err() {
                log::error!("the rotated refresh token is not persisted: the next restart will need a new login");
            }
        }
        self.adopt(next);
        Ok(())
    }

    /// Makes sure the access token is usable; `rejected` forces a refresh of the token with
    /// sequence number `seq` (subject to the five-minute cool-down). Returns false if a forced
    /// refresh was not allowed.
    async fn ensure_fresh(&self, rejected: Option<u32>) -> Result<bool> {
        self.ensure_fresh_ahead(rejected, 0).await
    }

    /// [`Session::ensure_fresh`], for a token that is to last `ahead_ms` longer.
    async fn ensure_fresh_ahead(&self, rejected: Option<u32>, ahead_ms: u64) -> Result<bool> {
        if !self.is_signed_in() {
            return Err(Error::NotLoggedIn);
        }
        let seq = match rejected {
            Some(seq) => {
                let mut st = self.state.borrow_mut();
                if st.seq != seq {
                    return Ok(true);
                }
                if st
                    .last_forced
                    .is_some_and(|t| t.elapsed() < FORCED_REFRESH_COOLDOWN)
                {
                    return Ok(false);
                }
                st.last_forced = Some(Instant::now());
                seq
            }
            None => {
                if !self.needs_refresh_within(ahead_ms) {
                    return Ok(true);
                }
                self.state.borrow().seq
            }
        };
        if self.maintained.get() {
            // Leave it to the maintenance task, whose future nobody drops half-way.
            let round = self.refresh_round.get();
            self.refresh_wanted.signal(());
            while self.refresh_round.get() == round && self.maintained.get() {
                if self.state.borrow().seq != seq && self.is_signed_in() {
                    return Ok(true);
                }
                Timer::after(Duration::from_millis(25)).await;
            }
            if self.refresh_round.get() != round {
                return self.refresh_outcome.borrow().clone().map(|()| true);
            }
        }
        self.refresh(seq).await.map(|()| true)
    }

    /// Keeps the session fresh: refreshes five minutes before the access token expires and
    /// performs the refreshes other calls ask for. Run it in a long-lived task; refreshes then
    /// never die with a cancelled caller ("never abort a refresh that has been sent"). Returns
    /// only when the session is gone ([`Error::SessionRevoked`], [`Error::NotLoggedIn`]).
    pub async fn maintain(&self) -> Error {
        self.maintained.set(true);
        let _guard = MaintainGuard(&self.maintained);
        let mut backoff = Duration::from_secs(30);
        loop {
            if !self.is_signed_in() {
                return Error::NotLoggedIn;
            }
            let wait = match (self.access_expires_at_ms(), self.time.now_ms()) {
                (Some(exp), Some(now)) => {
                    Duration::from_millis(exp.saturating_sub(now).saturating_sub(REFRESH_MARGIN_MS))
                }
                _ => Duration::from_secs(3600),
            };
            let asked = match embassy_futures::select::select(
                Timer::after(wait.min(Duration::from_secs(3600))),
                self.refresh_wanted.wait(),
            )
            .await
            {
                embassy_futures::select::Either::First(()) => false,
                embassy_futures::select::Either::Second(()) => true,
            };
            if !asked && !self.needs_refresh() {
                continue;
            }
            if !asked && self.held.get() > 0 {
                // held (a call is on): wait for the hold's end, as long as the token lasts
                let left = match (self.access_expires_at_ms(), self.time.now_ms()) {
                    (Some(exp), Some(now)) => exp.saturating_sub(now),
                    _ => 0,
                };
                if left > HELD_FLOOR_MS {
                    match embassy_futures::select::select3(
                        self.hold_over.wait(),
                        Timer::after(Duration::from_millis(left - HELD_FLOOR_MS)),
                        self.refresh_wanted.wait(),
                    )
                    .await
                    {
                        // a caller needs a fresh token now
                        embassy_futures::select::Either3::Third(()) => {}
                        _ => continue,
                    }
                }
            }
            let seq = self.state.borrow().seq;
            let outcome = self.refresh(seq).await;
            *self.refresh_outcome.borrow_mut() = outcome.clone();
            self.refresh_round
                .set(self.refresh_round.get().wrapping_add(1));
            match outcome {
                Ok(()) => backoff = Duration::from_secs(30),
                Err(e) if e.needs_login() => return e,
                Err(e) => {
                    log::warn!(
                        "token refresh failed ({e}); next try in {} s",
                        backoff.as_secs()
                    );
                    // Do not spin on the expiry timer while the server is unreachable; a caller
                    // that needs a token may still ask for an earlier attempt.
                    embassy_futures::select::select(
                        Timer::after(backoff),
                        self.refresh_wanted.wait(),
                    )
                    .await;
                    backoff = (backoff * 2).min(Duration::from_secs(600));
                }
            }
        }
    }

    // --- authenticated calls (profile B) ------------------------------------------------------

    async fn headers_for_call(&self) -> Result<(UserHeaders, u32)> {
        if self.time.now_ms().is_none() {
            // No clock at all: the checksum and expiry checks need one.
            if let Err(e) = self.sync_time().await {
                log::warn!("cannot learn the time from the server: {e}");
            }
        }
        self.ensure_fresh(None).await?;
        let st = self.state.borrow();
        let Some(s) = st.session.as_ref() else {
            return Err(Error::NotLoggedIn);
        };
        let headers = UserHeaders {
            token: s.access_token.clone(),
            team_id: s.team_id.filter(|t| *t > 0),
            checksum: checksum::encode(self.time.now_ms_or_zero(), &self.machine_id.borrow()),
            ghost_mode: self.cfg.ghost_mode,
            request_id: uuid_v4(self.rng),
        };
        Ok((headers, st.seq))
    }

    /// Header values for a call that this module does not send itself (the transcript watch).
    pub(crate) async fn user_headers_for_stream(&self) -> Result<(UserHeaders, u32)> {
        let rejected = self.rejected.take();
        if let Some(seq) = rejected {
            // A stream was refused with this token: refresh before the next dial.
            match self.ensure_fresh(Some(seq)).await {
                Ok(true) => {}
                // Refused again within the cool-down: the caller decides when to try again.
                Ok(false) => {
                    return Err(Error::Rpc(crate::error::ConnectError::new(
                        Code::Unauthenticated,
                        "the access token was rejected",
                    )))
                }
                Err(e) if e.needs_login() => return Err(e),
                Err(e) => log::warn!("token refresh failed: {e}"),
            }
        }
        self.headers_for_call().await
    }

    /// Remembers that the token with this sequence number was refused.
    pub(crate) fn note_rejected(&self, seq: u32) {
        self.rejected.set(Some(seq));
    }

    /// A currently valid access token (refreshed first if it is about to expire).
    pub async fn access_token(&self) -> Result<String> {
        Ok(self.headers_for_call().await?.0.token)
    }

    /// The complete header profile of a user RPC with a fresh token, for clients that bring
    /// their own transport (dictation, WebSocket). Never log the values.
    pub async fn user_headers(&self, content_type: &str) -> Result<Vec<(&'static str, String)>> {
        let (u, _) = self.headers_for_call().await?;
        let mut out: Vec<(&'static str, String)> = alloc::vec![
            ("user-agent", self.info.user_agent().into()),
            ("x-cursor-client-type", profile::CLIENT_TYPE.into()),
            ("x-cursor-client-version", self.info.version.clone()),
            ("x-cursor-client-os", self.info.os.clone()),
            ("x-cursor-client-app", profile::CLIENT_APP.into()),
            ("x-cursor-client-source", profile::CLIENT_SOURCE.into()),
            ("x-sand-box-namespace", profile::BOX_NAMESPACE.into()),
            ("connect-protocol-version", "1".into()),
            ("content-type", content_type.into()),
            ("authorization", format!("Bearer {}", u.token)),
            ("x-cursor-checksum", u.checksum),
            (
                "x-ghost-mode",
                if u.ghost_mode { "true" } else { "false" }.into()
            ),
            ("x-request-id", u.request_id),
        ];
        if let Some(team) = u.team_id {
            out.push(("x-cursor-team-id", team.to_string()));
        }
        Ok(out)
    }

    /// Decides what to do with a failed user RPC: `Ok(())` = try once more.
    async fn recover(&self, err: &Error, seq: u32, meta: &CallMeta, attempt: u32) -> Result<()> {
        if attempt > 0 {
            return Err(err.clone());
        }
        match err {
            Error::Rpc(e) if e.code == Code::Unauthenticated && !e.is_foreign_auth() => {
                match self.ensure_fresh(Some(seq)).await {
                    Ok(true) => Ok(()),
                    Ok(false) => Err(err.clone()),
                    Err(refresh_error) if refresh_error.needs_login() => Err(refresh_error),
                    Err(_) => Err(err.clone()),
                }
            }
            // The call went out with a badly wrong clock (stale time bucket in the checksum)
            // and the answer's Date header has just corrected it.
            Error::Rpc(_) if meta.clock_moved_ms >= 5 * 60 * 1000 => Ok(()),
            _ => Err(err.clone()),
        }
    }

    /// A user RPC with a replayable request body, returning the encoded response.
    pub async fn unary_raw<B: RequestBody>(
        &self,
        path: &str,
        body: &mut B,
        opts: &CallOpts<'_>,
        meta: &mut CallMeta,
    ) -> Result<Vec<u8>> {
        let mut attempt = 0;
        loop {
            let (headers, seq) = self.headers_for_call().await?;
            let result = {
                let mut lease = self.pool.acquire().await;
                self.rpc()
                    .unary_bytes(&mut lease, &Auth::User(&headers), path, body, opts, meta)
                    .await
            };
            match result {
                Ok(raw) => return Ok(raw),
                Err(e) if body.replayable() => self.recover(&e, seq, meta, attempt).await?,
                Err(e) => return Err(e),
            }
            attempt += 1;
        }
    }

    /// A typed user RPC with explicit options.
    pub async fn unary_with<Req: Message, Resp: Message + Default>(
        &self,
        path: &str,
        req: &Req,
        opts: &CallOpts<'_>,
        meta: &mut CallMeta,
    ) -> Result<Resp> {
        let body = req.encode_to_vec();
        let raw = self
            .unary_raw(path, &mut body.as_slice(), opts, meta)
            .await?;
        Resp::decode(raw.as_slice()).map_err(|_| ProtocolError::BadProto.into())
    }

    /// A typed user RPC: the generic authenticated unary call (any method of any service of the
    /// backend, e.g. the skills RPCs or `MintSandVoiceCallSecret`).
    pub async fn unary<Req: Message, Resp: Message + Default>(
        &self,
        path: &str,
        req: &Req,
        timeout: Duration,
    ) -> Result<Resp> {
        let opts = CallOpts {
            timeout: Some(timeout),
            ..CallOpts::default()
        };
        self.unary_with(path, req, &opts, &mut CallMeta::default())
            .await
    }

    /// A user RPC whose request body is produced as a stream (a WAV recording in PSRAM inside a
    /// `TranscribeAudioRequest`, say) and whose response is decoded as `Resp`. A body that is
    /// not replayable is sent once: an `unauthenticated` answer still refreshes the token, but
    /// the caller repeats the call.
    pub async fn unary_streamed<B: RequestBody, Resp: Message + Default>(
        &self,
        path: &str,
        body: &mut B,
        opts: &CallOpts<'_>,
        meta: &mut CallMeta,
    ) -> Result<Resp> {
        let seq = self.state.borrow().seq;
        match self.unary_raw(path, body, opts, meta).await {
            Ok(raw) => Resp::decode(raw.as_slice()).map_err(|_| ProtocolError::BadProto.into()),
            Err(e) => {
                if !body.replayable() && e.is_code(Code::Unauthenticated) {
                    let _ = self.ensure_fresh(Some(seq)).await;
                }
                Err(e)
            }
        }
    }

    /// Opens a user RPC and hands out the connection with the response message pending on it,
    /// for stream parsing (`crate::pbstream::PbReader::new(&mut *lease)`). The request must be
    /// small; token refresh and the retry rules apply as for [`Session::unary`].
    pub async fn unary_open<Req: Message>(
        &self,
        path: &str,
        req: &Req,
        opts: &CallOpts<'_>,
    ) -> Result<Lease<'_, 'a, C>> {
        let body = req.encode_to_vec();
        let mut attempt = 0;
        loop {
            let (headers, seq) = self.headers_for_call().await?;
            let mut lease = self.pool.acquire().await;
            let mut meta = CallMeta::default();
            match self
                .rpc()
                .open_unary(
                    &mut lease,
                    &Auth::User(&headers),
                    path,
                    &mut body.as_slice(),
                    opts,
                    &mut meta,
                )
                .await
            {
                Ok(_) => return Ok(lease),
                Err(e) => {
                    drop(lease);
                    self.recover(&e, seq, &meta, attempt).await?;
                }
            }
            attempt += 1;
        }
    }

    /// `DashboardService/GetMe`: the profile check after a login.
    pub async fn get_me(&self) -> Result<pb::GetMeResponse> {
        self.unary(
            pb::dashboard_service::GET_ME,
            &pb::GetMeRequest::default(),
            REST_TIMEOUT,
        )
        .await
    }
}

fn json_error_is(body: &[u8], want: &str) -> bool {
    matches!(json::extract(body, &["error"], 64).ok().and_then(|mut v| v.pop().flatten()), Some(Scalar::Str(s)) if s == want)
}

/// The token with the later `exp` claim; a token without one counts as shortest-lived.
fn longer_lived<'t>(a: &'t str, b: &'t str) -> &'t str {
    let exp = |t: &str| jwt_claims(t).0.unwrap_or(0);
    if exp(b) >= exp(a) {
        b
    } else {
        a
    }
}

/// `deviceName` as the desktop cleans it: control and format characters removed, trimmed, at
/// most 120 UTF-16 units, `Cursor CLI` if nothing is left.
fn device_name(raw: &str) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in raw.trim().chars().filter(|c| !c.is_control() && !matches!(*c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}')) {
        units += c.len_utf16();
        if units > 120 {
            break;
        }
        out.push(c);
    }
    let out = out.trim();
    if out.is_empty() {
        "Cursor CLI".into()
    } else {
        out.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Verifier;

    struct Counter(Cell<u32>);

    impl Rng for Counter {
        fn fill(&self, buf: &mut [u8]) {
            for b in buf {
                self.0.set(
                    self.0
                        .get()
                        .wrapping_mul(1_664_525)
                        .wrapping_add(1_013_904_223),
                );
                *b = (self.0.get() >> 24) as u8;
            }
        }
    }

    #[test]
    fn uuid_shape() {
        let rng = Counter(Cell::new(1));
        let a = uuid_v4(&rng);
        let b = uuid_v4(&rng);
        assert_ne!(a, b);
        assert_eq!(a.len(), 36);
        let bytes = a.as_bytes();
        assert_eq!(
            (bytes[8], bytes[13], bytes[18], bytes[23], bytes[14]),
            (b'-', b'-', b'-', b'-', b'4')
        );
        assert!(matches!(bytes[19], b'8' | b'9' | b'a' | b'b'));
        assert!(a
            .chars()
            .all(|c| c == '-' || c.is_ascii_digit() || ('a'..='f').contains(&c)));
    }

    #[test]
    fn dpop_proof_verifies_and_has_the_specified_shape() {
        let rng = Counter(Cell::new(9));
        let key = DpopKey::generate(&rng);
        let proof = key.proof(
            "POST",
            "https://api2.cursor.sh/auth/poll",
            1_765_000_000,
            "jti-1",
        );
        let parts: Vec<&str> = proof.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header = String::from_utf8(b64::decode(parts[0]).unwrap()).unwrap();
        let claims = String::from_utf8(b64::decode(parts[1]).unwrap()).unwrap();
        assert!(
            header.starts_with(
                r#"{"typ":"dpop+jwt","alg":"ES256","jwk":{"kty":"EC","crv":"P-256","x":""#
            ),
            "{header}"
        );
        assert_eq!(
            claims,
            r#"{"jti":"jti-1","htm":"POST","htu":"https://api2.cursor.sh/auth/poll","iat":1765000000}"#
        );
        let sig = b64::decode(parts[2]).unwrap();
        assert_eq!(sig.len(), 64);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let verifying = *key.signing_key().unwrap().verifying_key();
        verifying
            .verify(
                signing_input.as_bytes(),
                &Signature::from_slice(&sig).unwrap(),
            )
            .unwrap();
        assert_eq!(key.thumbprint().len(), 43);
        assert_eq!(DpopKey::from_secret(key.secret()).unwrap(), key);
        assert!(DpopKey::from_secret([0; 32]).is_none());
        assert_eq!(format!("{key:?}"), "DpopKey(<redacted>)");
    }

    #[test]
    fn jwt_and_token_choice() {
        let jwt = |exp: u64| {
            format!(
                "h.{}.s",
                b64::encode_url_nopad(format!(r#"{{"sub":"user_1","exp":{exp}}}"#).as_bytes())
            )
        };
        assert_eq!(jwt_claims(&jwt(1234)), (Some(1234), Some("user_1".into())));
        assert_eq!(jwt_claims("opaque"), (None, None));
        assert_eq!(jwt_claims("a.!!!.c"), (None, None));
        let (short, long) = (jwt(10), jwt(20));
        assert_eq!(longer_lived(&short, &long), long);
        assert_eq!(longer_lived(&long, &short), long);
        assert_eq!(longer_lived(&short, "opaque"), short);
    }

    #[test]
    fn stored_session_round_trip_and_redaction() {
        let s = StoredSession {
            access_token: "ACCESS".into(),
            refresh_token: "session_rt_REFRESH".into(),
            dpop_key: Some([7; 32]),
            auth_id: Some("user_1".into()),
            team_id: Some(42),
            email: Some("a@b.c".into()),
            expires_at_ms: Some(1_765_000_000_000),
        };
        assert_eq!(StoredSession::from_bytes(&s.to_bytes()), Some(s.clone()));
        let minimal = StoredSession {
            access_token: "A".into(),
            ..Default::default()
        };
        assert_eq!(
            StoredSession::from_bytes(&minimal.to_bytes()),
            Some(minimal)
        );
        let bytes = s.to_bytes();
        for cut in 0..bytes.len() {
            // Truncated records are refused or decode to a prefix; never a panic.
            let _ = StoredSession::from_bytes(&bytes[..cut]);
        }
        assert_eq!(StoredSession::from_bytes(&[]), None);
        assert_eq!(StoredSession::from_bytes(&[9, 1, 0, 0]), None);
        let debug = format!("{s:?}");
        assert!(
            !debug.contains("ACCESS") && !debug.contains("REFRESH") && !debug.contains("a@b.c"),
            "{debug}"
        );
    }

    #[test]
    fn device_names_and_poll_schedule() {
        assert_eq!(device_name("  Micro\u{0}Station\u{200b} "), "MicroStation");
        assert_eq!(device_name(" \t "), "Cursor CLI");
        assert_eq!(device_name(&"x".repeat(300)).len(), 120);
        let mut login = Login {
            url: String::new(),
            short_code: None,
            uuid: String::new(),
            verifier: "SECRET".into(),
            key: None,
            polls: 0,
            failures: 0,
            started: Instant::now(),
        };
        let mut delays = Vec::new();
        for n in 1..=16 {
            login.polls = n;
            delays.push(login.next_delay().as_millis());
        }
        assert_eq!(&delays[..4], &[1000, 1200, 1440, 1728]);
        assert!((8900..8920).contains(&delays[12]));
        assert_eq!(&delays[13..], &[10_000, 10_000, 10_000]);
        assert!(!format!("{login:?}").contains("SECRET"));
    }
}

//! Authentication (protocol spec §1): login intent, DPoP and legacy polls, token refresh with
//! rotation, logout, and the access tokens every user RPC presents.
//!
//! Deviations from what is known about production are marked `ASSUMPTION`.

use std::collections::{BTreeMap, VecDeque};

use bytes::Bytes;
use grokpb::b64;
use grokpb::connect::{Code, ConnectError};
use hmac::{Hmac, Mac};
use http::{Method, Response};
use p256::ecdsa::signature::Verifier;
use p256::ecdsa::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::headers::{check_profile_c, RestCall};
use crate::http::{json_response, Body, Ctx};
use crate::state::{random_token, Inner};

/// Refresh tokens of DPoP-bound sessions start with this (54 characters in total).
pub const BOUND_REFRESH_PREFIX: &str = "session_rt_";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    /// The user has not signed in yet: polls answer 404.
    Pending,
    /// Approved; the next valid poll gets tokens.
    Approved,
    /// Refused by the organisation's device policy: polls answer 403.
    Denied,
    /// Tokens were handed out.
    Completed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Login {
    pub uuid: String,
    /// PKCE challenge; unknown for a legacy login until its page is opened.
    pub challenge: Option<String>,
    /// Thumbprint of the DPoP key from the intent; `None` for the legacy flow.
    pub dpop_jkt: Option<String>,
    pub short_code: String,
    pub device_name: String,
    pub platform: String,
    pub state: LoginState,
    pub created_ms: i64,
    pub polls: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub auth_id: String,
    pub dpop_jkt: Option<String>,
    #[serde(skip_serializing)]
    pub refresh_token: String,
    pub revoked: bool,
    pub created_ms: i64,
    pub refresh_count: u32,
    /// Access tokens minted before this are refused (control: "expire access tokens").
    pub not_before_ms: i64,
    pub team_id: Option<i64>,
    pub device_name: String,
}

#[derive(Default)]
pub struct AuthState {
    pub logins: BTreeMap<String, Login>,
    pub sessions: BTreeMap<String, Session>,
    /// Current refresh token -> session id.
    refresh_index: BTreeMap<String, String>,
    /// Rotated-out refresh tokens -> session id, for reuse detection.
    retired: BTreeMap<String, String>,
    seen_jti: VecDeque<String>,
}

/// The caller of a user RPC.
#[derive(Debug, Clone)]
pub struct User {
    pub auth_id: String,
    pub session_id: String,
    pub team_id: Option<i64>,
}

type HmacSha256 = Hmac<Sha256>;

fn sign(secret: &[u8; 32], input: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret).expect("hmac key");
    mac.update(input.as_bytes());
    b64::encode_url_nopad(&mac.finalize().into_bytes())
}

/// Mints an access token shaped like production's: a JWT (HS256) with the claims seen there.
fn mint_jwt(inner: &Inner, session: &Session, kind: &str, ttl_secs: f64) -> String {
    let now_ms = inner.now_ms();
    let exp = now_ms.div_euclid(1000) + ttl_secs.ceil() as i64;
    let header = b64::encode_url_nopad(br#"{"alg":"HS256","typ":"JWT"}"#);
    let claims = json!({
        "sub": session.auth_id,
        "time": now_ms.to_string(),
        "randomness": uuid::Uuid::new_v4().to_string(),
        "exp": exp,
        "iss": "https://authentication.cursor.sh",
        "scope": "openid profile email offline_access",
        "aud": "https://cursor.com",
        "type": kind,
        "refreshFamilyId": session.id,
        "refreshEpoch": session.refresh_count,
        "mintContext": "fakegrok",
    });
    let input = format!("{header}.{}", b64::encode_url_nopad(claims.to_string().as_bytes()));
    let sig = sign(&inner.secret, &input);
    format!("{input}.{sig}")
}

fn verify_jwt(inner: &Inner, token: &str) -> Option<Value> {
    let (input, sig) = token.rsplit_once('.')?;
    if sign(&inner.secret, input) != sig {
        return None;
    }
    let (_, claims) = input.split_once('.')?;
    serde_json::from_slice(&b64::decode(claims)?).ok()
}

fn unauthenticated(message: &str) -> ConnectError {
    ConnectError::new(Code::Unauthenticated, message)
}

/// Validates the access token of a user RPC.
pub fn check_bearer(inner: &Inner, token: &str) -> Result<User, ConnectError> {
    let claims = verify_jwt(inner, token).ok_or_else(|| unauthenticated("invalid access token"))?;
    if claims["type"] != "session" {
        return Err(unauthenticated("not an access token"));
    }
    if claims["exp"].as_i64().unwrap_or(0) <= inner.now_secs() {
        return Err(unauthenticated("access token expired"));
    }
    let sid = claims["refreshFamilyId"].as_str().unwrap_or_default();
    let minted_ms = claims["time"].as_str().and_then(|t| t.parse::<i64>().ok()).unwrap_or(0);
    let st = inner.st();
    let session = st.auth.sessions.get(sid).ok_or_else(|| unauthenticated("unknown session"))?;
    if session.revoked {
        return Err(unauthenticated("session revoked"));
    }
    if minted_ms < session.not_before_ms {
        return Err(unauthenticated("access token no longer valid"));
    }
    Ok(User { auth_id: session.auth_id.clone(), session_id: session.id.clone(), team_id: session.team_id })
}

// -------------------------------------------------------------------------------------------
// DPoP (RFC 9449)
// -------------------------------------------------------------------------------------------

#[derive(Deserialize)]
struct ProofHeader {
    #[serde(default)]
    typ: String,
    #[serde(default)]
    alg: String,
    #[serde(default)]
    jwk: ProofJwk,
}

#[derive(Deserialize, Default)]
struct ProofJwk {
    #[serde(default)]
    kty: String,
    #[serde(default)]
    crv: String,
    #[serde(default)]
    x: String,
    #[serde(default)]
    y: String,
}

#[derive(Deserialize)]
struct ProofClaims {
    #[serde(default)]
    jti: String,
    #[serde(default)]
    htm: String,
    #[serde(default)]
    htu: String,
    #[serde(default)]
    iat: Option<f64>,
}

/// RFC 7638 thumbprint of a P-256 public key given as base64url coordinates.
pub fn jwk_thumbprint(x: &str, y: &str) -> String {
    let canonical = format!(r#"{{"crv":"P-256","kty":"EC","x":"{x}","y":"{y}"}}"#);
    b64::encode_url_nopad(&Sha256::digest(canonical.as_bytes()))
}

/// What a valid proof says.
#[derive(Debug)]
pub struct Proof {
    pub jkt: String,
    pub jti: String,
}

/// Verifies a DPoP proof: structure, thumbprint, method, URL, `iat` against the server clock
/// and the ES256 signature (IEEE P1363 `r||s`).
pub fn check_proof(proof: &str, method: &str, url: &str, want_jkt: Option<&str>, now_secs: i64, tolerance: i64) -> Result<Proof, String> {
    let parts: Vec<&str> = proof.split('.').collect();
    if parts.len() != 3 {
        return Err("not a compact JWS (three dot-separated parts)".into());
    }
    if parts.iter().any(|p| p.contains('=')) {
        return Err("segments must be base64url without padding".into());
    }
    let decode = |seg: &str, what: &str| b64::decode(seg).ok_or_else(|| format!("{what} is not base64url"));
    let header: ProofHeader =
        serde_json::from_slice(&decode(parts[0], "header")?).map_err(|e| format!("header is not JSON: {e}"))?;
    let claims: ProofClaims =
        serde_json::from_slice(&decode(parts[1], "claims")?).map_err(|e| format!("claims are not JSON: {e}"))?;
    if header.typ != "dpop+jwt" || header.alg != "ES256" {
        return Err(format!("header typ/alg {:?}/{:?}, want dpop+jwt/ES256", header.typ, header.alg));
    }
    if header.jwk.kty != "EC" || header.jwk.crv != "P-256" {
        return Err(format!("jwk kty/crv {:?}/{:?}, want EC/P-256", header.jwk.kty, header.jwk.crv));
    }
    let (x, y) = (decode(&header.jwk.x, "jwk.x")?, decode(&header.jwk.y, "jwk.y")?);
    if x.len() != 32 || y.len() != 32 || header.jwk.x.len() != 43 || header.jwk.y.len() != 43 {
        return Err("jwk x/y must be 32-byte big-endian coordinates (43 base64url characters)".into());
    }
    let jkt = jwk_thumbprint(&header.jwk.x, &header.jwk.y);
    if let Some(want) = want_jkt {
        if jkt != want {
            return Err(format!("proof key thumbprint {jkt} is not the bound key {want}"));
        }
    }
    if claims.jti.is_empty() {
        return Err("missing jti".into());
    }
    if claims.htm != method {
        return Err(format!("htm {:?}, want {method:?}", claims.htm));
    }
    if claims.htu != url {
        return Err(format!("htu {:?}, want {url:?}", claims.htu));
    }
    let iat = claims.iat.ok_or("missing iat")?;
    let skew = now_secs - iat as i64;
    if skew.abs() > tolerance {
        return Err(format!("iat is {skew} s away from the server clock (tolerance {tolerance} s)"));
    }
    let sig = decode(parts[2], "signature")?;
    if sig.len() != 64 {
        return Err(format!("signature is {} bytes; ES256 in a JWS is 64 bytes r||s (IEEE P1363), not DER", sig.len()));
    }
    let point = p256::EncodedPoint::from_affine_coordinates(x.as_slice().into(), y.as_slice().into(), false);
    let key = VerifyingKey::from_encoded_point(&point).map_err(|_| "jwk is not a point on P-256".to_owned())?;
    let signature = Signature::from_slice(&sig).map_err(|_| "malformed signature".to_owned())?;
    let signed = format!("{}.{}", parts[0], parts[1]);
    key.verify(signed.as_bytes(), &signature).map_err(|_| "signature does not verify".to_owned())?;
    Ok(Proof { jkt, jti: claims.jti })
}

fn invalid_proof(ctx: &Ctx, why: String) -> Response<Body> {
    ctx.note(format!("invalid_dpop_proof: {why}"));
    json_response(401, &json!({"error": "invalid_dpop_proof", "fakegrok_detail": why}))
}

/// Checks the `DPoP` header of a request to `path`.
fn check_request_proof(ctx: &Ctx, path: &str, want_jkt: Option<&str>) -> Result<Proof, Response<Body>> {
    let Some(proof) = ctx.header("dpop") else {
        return Err(invalid_proof(ctx, "missing DPoP header".into()));
    };
    let cfg = ctx.inner.cfg();
    let url = format!("{}{}", ctx.origin(), path);
    let proof = check_proof(proof, "POST", &url, want_jkt, ctx.inner.now_secs(), cfg.dpop_iat_tolerance_secs)
        .map_err(|why| invalid_proof(ctx, why))?;
    let mut st = ctx.inner.st();
    if st.auth.seen_jti.contains(&proof.jti) {
        drop(st);
        ctx.violation("dpop/jti-reused", format!("jti {} was used before; every proof needs a fresh jti", proof.jti));
    } else {
        st.auth.seen_jti.push_back(proof.jti.clone());
        if st.auth.seen_jti.len() > 4096 {
            st.auth.seen_jti.pop_front();
        }
    }
    Ok(proof)
}

// -------------------------------------------------------------------------------------------
// REST handlers
// -------------------------------------------------------------------------------------------

fn bad_request(ctx: &Ctx, rule: &str, detail: String) -> Response<Body> {
    ctx.violation(rule, detail.clone());
    json_response(400, &json!({"error": "invalid_request", "fakegrok_detail": detail}))
}

fn is_b64url(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}

fn is_uuid_v4(text: &str) -> bool {
    text.len() == 36
        && text == text.to_ascii_lowercase()
        && uuid::Uuid::parse_str(text).is_ok_and(|u| u.get_version_num() == 4)
}

fn new_short_code(inner: &Inner) -> String {
    use rand::Rng;
    if let Some(code) = inner.cfg().fixed_short_code {
        return code;
    }
    const LETTERS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut rng = rand::thread_rng();
    let letters: String = (0..4).map(|_| LETTERS[rng.gen_range(0..LETTERS.len())] as char).collect();
    format!("{letters}-{:04}", rng.gen_range(0..10_000))
}

/// `POST /auth/login_intent`.
pub fn login_intent(ctx: &Ctx, body: &Bytes) -> Response<Body> {
    check_profile_c(ctx, RestCall::LoginIntent);
    if !ctx.inner.cfg().login_intent_enabled {
        return json_response(404, &json!({"error": "not_found"}));
    }
    if ctx.method != Method::POST {
        return bad_request(ctx, "auth/intent-method", format!("{} /auth/login_intent, want POST", ctx.method));
    }
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return bad_request(ctx, "auth/intent-body", "body is not JSON".into());
    };
    let field = |name: &str| v[name].as_str().unwrap_or_default().to_owned();
    let (uuid, challenge, device_name, platform, jkt) =
        (field("uuid"), field("challenge"), field("deviceName"), field("platform"), field("dpop_jkt"));
    for (name, value) in [("uuid", &uuid), ("challenge", &challenge), ("deviceName", &device_name), ("platform", &platform), ("dpop_jkt", &jkt)] {
        if value.is_empty() {
            return bad_request(ctx, "auth/intent-body", format!("missing or empty field {name:?}"));
        }
    }
    if !is_uuid_v4(&uuid) {
        ctx.violation("auth/intent-uuid", format!("uuid {uuid:?} is not a lower-case UUIDv4"));
    }
    if !is_b64url(&challenge, 43) {
        ctx.violation("auth/intent-challenge", "challenge must be base64url_nopad(SHA-256(verifier)), 43 characters");
    }
    if !is_b64url(&jkt, 43) {
        ctx.violation("auth/intent-jkt", "dpop_jkt must be an RFC 7638 thumbprint, 43 base64url characters");
    }
    if device_name.encode_utf16().count() > 120 {
        ctx.violation("auth/intent-device-name", "deviceName is longer than 120 UTF-16 units");
    }
    let short_code = new_short_code(&ctx.inner);
    let created_ms = ctx.inner.now_ms();
    ctx.inner.st().auth.logins.insert(
        uuid.clone(),
        Login {
            uuid,
            challenge: Some(challenge),
            dpop_jkt: Some(jkt),
            short_code: short_code.clone(),
            device_name,
            platform,
            state: LoginState::Pending,
            created_ms,
            polls: 0,
        },
    );
    json_response(200, &json!({"shortCode": short_code}))
}

fn pkce_matches(verifier: &str, challenge: &str) -> bool {
    b64::encode_url_nopad(&Sha256::digest(verifier.as_bytes())) == challenge
}

/// `/auth/poll`: `POST` with a DPoP proof for a login with an intent, `GET` for the legacy flow.
pub fn poll(ctx: &Ctx, body: &Bytes) -> Response<Body> {
    check_profile_c(ctx, RestCall::Poll);
    let cfg = ctx.inner.cfg();
    let dpop_flow = ctx.method == Method::POST;
    let (uuid, verifier) = if dpop_flow {
        let Ok(v) = serde_json::from_slice::<Value>(body) else {
            return bad_request(ctx, "auth/poll-body", "body is not JSON".into());
        };
        (v["uuid"].as_str().unwrap_or_default().to_owned(), v["verifier"].as_str().unwrap_or_default().to_owned())
    } else if ctx.method == Method::GET {
        if ctx.headers.contains_key("dpop") {
            ctx.violation("auth/legacy-poll-dpop", "the legacy GET poll carries no DPoP proof");
        }
        (ctx.query_param("uuid").unwrap_or_default(), ctx.query_param("verifier").unwrap_or_default())
    } else {
        return bad_request(ctx, "auth/poll-method", format!("{} /auth/poll, want POST or GET", ctx.method));
    };
    if uuid.is_empty() || verifier.is_empty() {
        return bad_request(ctx, "auth/poll-body", "uuid and verifier are required".into());
    }
    if !is_b64url(&verifier, 43) {
        ctx.violation("auth/poll-verifier", "verifier must be base64url_nopad(32 random bytes), 43 characters");
    }

    let known = ctx.inner.st().auth.logins.get(&uuid).cloned();
    let login = match known {
        Some(mut login) => {
            if let Some(entry) = ctx.inner.st().auth.logins.get_mut(&uuid) {
                entry.polls += 1;
            }
            if dpop_flow != login.dpop_jkt.is_some() {
                ctx.violation(
                    "auth/poll-flow-mismatch",
                    if dpop_flow { "POST poll for a login without an intent" } else { "legacy GET poll for a login bound to a DPoP key; the fallback starts a new login" },
                );
                return json_response(404, &json!({"error": "not_found"}));
            }
            if cfg.auto_approve && login.state == LoginState::Pending {
                login.state = LoginState::Approved;
            }
            login
        }
        // A legacy login is unknown to the server until the user opens its page; with
        // auto_approve it completes at once, like the Go fakesand.
        None if !dpop_flow && cfg.auto_approve => Login {
            uuid: uuid.clone(),
            challenge: None,
            dpop_jkt: None,
            short_code: String::new(),
            device_name: String::new(),
            platform: String::new(),
            state: LoginState::Approved,
            created_ms: ctx.inner.now_ms(),
            polls: 1,
        },
        None => return json_response(404, &json!({"error": "not_found"})),
    };

    // The proof is checked on every poll, also while the login is pending.
    if dpop_flow {
        if let Err(resp) = check_request_proof(ctx, "/auth/poll", login.dpop_jkt.as_deref()) {
            return resp;
        }
    }
    match login.state {
        LoginState::Pending | LoginState::Completed => return json_response(404, &json!({"error": "not_found"})),
        LoginState::Denied => return json_response(403, &json!({"error": "sign_in_policy_violation"})),
        LoginState::Approved => {}
    }
    if let Some(challenge) = &login.challenge {
        if !pkce_matches(&verifier, challenge) {
            // ASSUMPTION: production's answer to a wrong verifier is unknown.
            return bad_request(ctx, "auth/poll-pkce", "SHA-256 of the verifier string does not match the login's challenge".into());
        }
    }

    let session = Session {
        id: uuid::Uuid::new_v4().to_string(),
        auth_id: cfg.auth_id.clone(),
        dpop_jkt: login.dpop_jkt.clone(),
        refresh_token: String::new(),
        revoked: false,
        created_ms: ctx.inner.now_ms(),
        refresh_count: 0,
        not_before_ms: 0,
        team_id: cfg.team_id,
        device_name: login.device_name.clone(),
    };
    let access = mint_jwt(&ctx.inner, &session, "session", cfg.access_ttl_secs);
    let refresh = if dpop_flow {
        format!("{BOUND_REFRESH_PREFIX}{}", random_token(43))
    } else {
        // Unbound sessions use a long-lived JWT as refresh token.
        mint_jwt(&ctx.inner, &session, "refresh", 60.0 * 86400.0)
    };
    let mut answer = json!({"accessToken": access, "refreshToken": refresh, "authId": cfg.auth_id});
    if dpop_flow {
        answer["token_type"] = json!("DPoP");
    }
    if let Some(team) = cfg.team_id {
        answer["selectedTeamId"] = json!(team);
    }
    let mut st = ctx.inner.st();
    st.auth.refresh_index.insert(refresh.clone(), session.id.clone());
    st.auth.sessions.insert(session.id.clone(), Session { refresh_token: refresh, ..session });
    match st.auth.logins.get_mut(&uuid) {
        Some(entry) => entry.state = LoginState::Completed,
        None => {
            st.auth.logins.insert(uuid, Login { state: LoginState::Completed, ..login });
        }
    }
    drop(st);
    json_response(200, &answer)
}

fn should_logout(ctx: &Ctx, why: &str) -> Response<Body> {
    ctx.note(format!("shouldLogout: {why}"));
    json_response(200, &json!({"shouldLogout": true}))
}

/// `POST /oauth/token`: refresh with rotation.
pub fn refresh(ctx: &Ctx, body: &Bytes) -> Response<Body> {
    check_profile_c(ctx, RestCall::Refresh);
    if ctx.method != Method::POST {
        return bad_request(ctx, "auth/refresh-method", format!("{} /oauth/token, want POST", ctx.method));
    }
    let Ok(v) = serde_json::from_slice::<Value>(body) else {
        return bad_request(ctx, "auth/refresh-body", "body is not JSON".into());
    };
    if v["grant_type"] != "refresh_token" {
        return bad_request(ctx, "auth/refresh-body", "grant_type must be \"refresh_token\"".into());
    }
    if v.get("client_id").is_some() {
        ctx.violation("auth/refresh-client-id", "client_id is no longer sent since desktop 1.6");
    }
    let token = v["refresh_token"].as_str().unwrap_or_default().to_owned();
    if token.is_empty() {
        return bad_request(ctx, "auth/refresh-body", "refresh_token is required".into());
    }
    if token.starts_with("dpop:v1:") {
        ctx.violation("auth/refresh-wrapped-token", "the stored dpop:v1: wrapper was sent instead of the raw refresh token");
    }
    let cfg = ctx.inner.cfg();

    let (sid, retired) = {
        let st = ctx.inner.st();
        match (st.auth.refresh_index.get(&token), st.auth.retired.get(&token)) {
            (Some(sid), _) => (Some(sid.clone()), false),
            (None, Some(sid)) => (Some(sid.clone()), true),
            (None, None) => (None, false),
        }
    };
    let Some(sid) = sid else {
        // ASSUMPTION: an unknown refresh token ends the session the documented way.
        return should_logout(ctx, "unknown refresh token");
    };
    if retired {
        // ASSUMPTION: reuse of a rotated-out token revokes the whole session, as refresh-token
        // rotation schemes do. A device that lost the answer of a refresh ends up here.
        if let Some(s) = ctx.inner.st().auth.sessions.get_mut(&sid) {
            s.revoked = true;
        }
        ctx.violation("auth/refresh-token-reuse", "a rotated-out refresh token was presented; the new one was not persisted");
        return should_logout(ctx, "refresh token reuse");
    }
    let session = ctx.inner.st().auth.sessions.get(&sid).cloned();
    let Some(mut session) = session else {
        return should_logout(ctx, "session gone");
    };
    if session.revoked {
        return should_logout(ctx, "session revoked");
    }
    if let Some(jkt) = &session.dpop_jkt {
        if let Err(resp) = check_request_proof(ctx, "/oauth/token", Some(jkt)) {
            return resp;
        }
    } else if ctx.headers.contains_key("dpop") {
        ctx.violation("auth/refresh-unbound-dpop", "DPoP proof on the refresh of an unbound session");
    }

    session.refresh_count += 1;
    let access = mint_jwt(&ctx.inner, &session, "session", cfg.access_ttl_secs);
    let mut answer = json!({"access_token": access});
    if cfg.refresh_sends_expires_in {
        answer["expires_in"] = json!(cfg.access_ttl_secs);
    }
    let mut st = ctx.inner.st();
    if cfg.refresh_rotates && session.dpop_jkt.is_some() {
        let next = format!("{BOUND_REFRESH_PREFIX}{}", random_token(43));
        st.auth.refresh_index.remove(&token);
        st.auth.retired.insert(token, sid.clone());
        st.auth.refresh_index.insert(next.clone(), sid.clone());
        answer["refresh_token"] = json!(next);
        session.refresh_token = next;
    }
    st.auth.sessions.insert(sid, session);
    drop(st);
    json_response(200, &answer)
}

/// `POST /auth/logout` (best effort on the desktop).
pub fn logout(ctx: &Ctx) -> Response<Body> {
    let Some(token) = ctx.header("authorization").and_then(|v| v.strip_prefix("Bearer ")) else {
        return json_response(401, &json!({"error": "unauthenticated"}));
    };
    match check_bearer(&ctx.inner, token) {
        Ok(user) => {
            if let Some(s) = ctx.inner.st().auth.sessions.get_mut(&user.session_id) {
                s.revoked = true;
            }
            json_response(200, &json!({}))
        }
        Err(_) => json_response(401, &json!({"error": "unauthenticated"})),
    }
}

// -------------------------------------------------------------------------------------------
// Control operations
// -------------------------------------------------------------------------------------------

/// Which pending logins a decision applies to.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LoginSelector {
    #[serde(default, alias = "shortCode")]
    pub short_code: Option<String>,
    #[serde(default)]
    pub uuid: Option<String>,
    /// Every pending login.
    #[serde(default)]
    pub all: bool,
}

impl AuthState {
    /// Approves or denies pending logins; returns the affected uuids.
    pub fn decide(&mut self, selector: &LoginSelector, approve: bool) -> Vec<String> {
        let mut hit = Vec::new();
        for login in self.logins.values_mut() {
            if login.state != LoginState::Pending {
                continue;
            }
            let matches = selector.all
                || selector.uuid.as_deref() == Some(login.uuid.as_str())
                || selector.short_code.as_deref().is_some_and(|c| !c.is_empty() && c.eq_ignore_ascii_case(&login.short_code));
            if matches {
                login.state = if approve { LoginState::Approved } else { LoginState::Denied };
                hit.push(login.uuid.clone());
            }
        }
        hit
    }

    /// Registers a legacy login when its page is opened (the server learns uuid and challenge
    /// from the login URL). Returns the login as it is now.
    pub fn open_page(&mut self, uuid: &str, challenge: &str, now_ms: i64) -> Login {
        self.logins
            .entry(uuid.to_owned())
            .or_insert_with(|| Login {
                uuid: uuid.to_owned(),
                challenge: Some(challenge.to_owned()),
                dpop_jkt: None,
                short_code: String::new(),
                device_name: String::new(),
                platform: String::new(),
                state: LoginState::Pending,
                created_ms: now_ms,
                polls: 0,
            })
            .clone()
    }

    /// Revokes sessions (all of them, or one by id): the next refresh answers `shouldLogout`.
    pub fn revoke(&mut self, session_id: Option<&str>) -> usize {
        let mut n = 0;
        for s in self.sessions.values_mut() {
            if !s.revoked && session_id.is_none_or(|id| id == s.id) {
                s.revoked = true;
                n += 1;
            }
        }
        n
    }

    /// Invalidates every access token minted so far; refresh tokens stay valid. User RPCs then
    /// answer `unauthenticated`, which forces a refresh.
    pub fn expire_access_tokens(&mut self, now_ms: i64) -> usize {
        for s in self.sessions.values_mut() {
            // Tokens carry millisecond mint times; anything minted up to now is stale.
            s.not_before_ms = now_ms + 1;
        }
        self.sessions.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Signer;
    use p256::ecdsa::SigningKey;

    pub(crate) fn make_proof(key: &SigningKey, htm: &str, htu: &str, iat: i64) -> String {
        let point = key.verifying_key().to_encoded_point(false);
        let (x, y) = (b64::encode_url_nopad(point.x().unwrap()), b64::encode_url_nopad(point.y().unwrap()));
        let header = format!(r#"{{"typ":"dpop+jwt","alg":"ES256","jwk":{{"kty":"EC","crv":"P-256","x":"{x}","y":"{y}"}}}}"#);
        let claims = format!(r#"{{"jti":"{}","htm":"{htm}","htu":"{htu}","iat":{iat}}}"#, uuid::Uuid::new_v4());
        let input = format!("{}.{}", b64::encode_url_nopad(header.as_bytes()), b64::encode_url_nopad(claims.as_bytes()));
        let sig: Signature = key.sign(input.as_bytes());
        format!("{input}.{}", b64::encode_url_nopad(&sig.to_bytes()))
    }

    fn thumbprint(key: &SigningKey) -> String {
        let point = key.verifying_key().to_encoded_point(false);
        jwk_thumbprint(&b64::encode_url_nopad(point.x().unwrap()), &b64::encode_url_nopad(point.y().unwrap()))
    }

    #[test]
    fn proof_verification() {
        let key = SigningKey::random(&mut rand::thread_rng());
        let other = SigningKey::random(&mut rand::thread_rng());
        let url = "https://api2.cursor.sh/auth/poll";
        let now = 1_765_000_000;
        let jkt = thumbprint(&key);
        let good = make_proof(&key, "POST", url, now);
        let proof = check_proof(&good, "POST", url, Some(&jkt), now, 60).unwrap();
        assert_eq!(proof.jkt, jkt);
        assert!(!proof.jti.is_empty());
        // Clock skew within and beyond the tolerance.
        assert!(check_proof(&good, "POST", url, Some(&jkt), now + 60, 60).is_ok());
        assert!(check_proof(&good, "POST", url, Some(&jkt), now + 61, 60).unwrap_err().contains("iat"));
        assert!(check_proof(&good, "POST", url, Some(&jkt), now - 300, 60).unwrap_err().contains("iat"));
        // Wrong method, URL, key.
        assert!(check_proof(&good, "GET", url, Some(&jkt), now, 60).unwrap_err().contains("htm"));
        assert!(check_proof(&good, "POST", "https://api2.cursor.sh/oauth/token", Some(&jkt), now, 60).unwrap_err().contains("htu"));
        assert!(check_proof(&good, "POST", url, Some(&thumbprint(&other)), now, 60).unwrap_err().contains("thumbprint"));
        // Tampered claims break the signature.
        let parts: Vec<&str> = good.split('.').collect();
        let forged_claims = b64::encode_url_nopad(
            format!(r#"{{"jti":"x","htm":"POST","htu":"{url}","iat":{now}}}"#).as_bytes(),
        );
        let forged = format!("{}.{}.{}", parts[0], forged_claims, parts[2]);
        assert!(check_proof(&forged, "POST", url, Some(&jkt), now, 60).unwrap_err().contains("verify"));
        // A DER signature is the classic mistake.
        let der_sig: Signature = key.sign(format!("{}.{}", parts[0], parts[1]).as_bytes());
        let der = format!("{}.{}.{}", parts[0], parts[1], b64::encode_url_nopad(der_sig.to_der().as_bytes()));
        assert!(check_proof(&der, "POST", url, Some(&jkt), now, 60).unwrap_err().contains("P1363"));
        assert!(check_proof("a.b", "POST", url, None, now, 60).is_err());
        assert!(check_proof(&format!("{good}="), "POST", url, None, now, 60).unwrap_err().contains("padding"));
    }

    #[test]
    fn thumbprint_matches_rfc7638_shape() {
        // Members in lexical order, no whitespace.
        let jkt = jwk_thumbprint("AAAA", "BBBB");
        let want = b64::encode_url_nopad(&Sha256::digest(br#"{"crv":"P-256","kty":"EC","x":"AAAA","y":"BBBB"}"#));
        assert_eq!(jkt, want);
        assert_eq!(jkt.len(), 43);
    }

    #[test]
    fn pkce_hashes_the_verifier_string() {
        let verifier = b64::encode_url_nopad(&[7u8; 32]);
        let challenge = b64::encode_url_nopad(&Sha256::digest(verifier.as_bytes()));
        assert!(pkce_matches(&verifier, &challenge));
        // Hashing the raw bytes instead of the string is the classic mistake.
        let wrong = b64::encode_url_nopad(&Sha256::digest([7u8; 32]));
        assert!(!pkce_matches(&verifier, &wrong));
    }

    #[test]
    fn access_tokens() {
        let inner = Inner::new(crate::config::Config::default(), false);
        let session = Session {
            id: "s1".into(),
            auth_id: "acct".into(),
            dpop_jkt: None,
            refresh_token: "r".into(),
            revoked: false,
            created_ms: 0,
            refresh_count: 0,
            not_before_ms: 0,
            team_id: Some(7),
            device_name: String::new(),
        };
        inner.st().auth.sessions.insert("s1".into(), session.clone());
        let token = mint_jwt(&inner, &session, "session", 60.0);
        assert_eq!(token.split('.').count(), 3);
        let user = check_bearer(&inner, &token).unwrap();
        assert_eq!((user.auth_id.as_str(), user.team_id), ("acct", Some(7)));
        // Clients read exp and sub from the payload without verifying.
        let payload: Value = serde_json::from_slice(&b64::decode(token.split('.').nth(1).unwrap()).unwrap()).unwrap();
        assert_eq!(payload["sub"], "acct");
        assert!(payload["exp"].as_i64().unwrap() > inner.now_secs());

        assert_eq!(check_bearer(&inner, &format!("{token}x")).unwrap_err().code, Code::Unauthenticated);
        assert!(check_bearer(&inner, &mint_jwt(&inner, &session, "refresh", 60.0)).is_err());
        assert!(check_bearer(&inner, &mint_jwt(&inner, &session, "session", -5.0)).is_err(), "expired");
        let now = inner.now_ms();
        inner.st().auth.expire_access_tokens(now);
        assert!(check_bearer(&inner, &token).is_err(), "expired by control");
        inner.st().auth.sessions.get_mut("s1").unwrap().not_before_ms = 0;
        inner.st().auth.revoke(None);
        assert!(check_bearer(&inner, &token).is_err(), "revoked");
    }
}

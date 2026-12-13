//! Validation of the three request-header profiles (protocol spec §2.5).
//!
//! * Profile A: computer channel (Watch, Poll, Submit, Withdraw). Authenticated by the
//!   credential in the body; must not carry any user-scoped header.
//! * Profile B: user RPCs. Profile A plus bearer token, checksum, ghost mode, request id.
//! * Profile C: auth REST. None of the client headers; fixed `User-Agent`s.
//!
//! A broken rule is recorded as a violation. With `strict_headers` the call is refused as
//! well; what production does in each case is unknown, so strict mode answers
//! `invalid_argument` with a message that names the rule. Authentication failures are always
//! refused with `unauthenticated`.

use grokpb::connect::{Code, ConnectError};
use grokpb::{checksum, profile};

use crate::auth::{self, User};
use crate::config::ChecksumMode;
use crate::http::{Ctx, RpcError, RpcResult};

/// Records a violation and, in strict mode, refuses the call.
fn broken(ctx: &Ctx, rule: &str, detail: String) -> RpcResult<()> {
    ctx.violation(rule, detail.clone());
    if ctx.inner.cfg().strict_headers {
        Err(RpcError::new(Code::InvalidArgument, format!("fakegrok strict_headers: {rule}: {detail}")))
    } else {
        Ok(())
    }
}

fn expect(ctx: &Ctx, profile: &str, name: &str, want: &str) -> RpcResult<()> {
    match ctx.header(name) {
        Some(v) if v == want => Ok(()),
        Some(v) => broken(ctx, &format!("{profile}/{name}"), format!("{name}: {v:?}, want {want:?}")),
        None => broken(ctx, &format!("{profile}/{name}"), format!("missing header {name}: {want}")),
    }
}

/// `MAJOR.MINOR.PATCH`.
pub fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let mut parts = v.split('.');
    let out = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
    if parts.next().is_some() || v.chars().any(|c| !(c.is_ascii_digit() || c == '.')) {
        return None;
    }
    Some(out)
}

/// The headers common to profiles A and B.
fn check_client_headers(ctx: &Ctx, profile_name: &str) -> RpcResult<()> {
    expect(ctx, profile_name, "x-cursor-client-type", profile::CLIENT_TYPE)?;
    expect(ctx, profile_name, "x-cursor-client-app", profile::CLIENT_APP)?;
    expect(ctx, profile_name, "x-cursor-client-source", profile::CLIENT_SOURCE)?;
    expect(ctx, profile_name, "x-sand-box-namespace", profile::BOX_NAMESPACE)?;
    if ctx.header("x-cursor-client-os").is_none_or(str::is_empty) {
        broken(ctx, &format!("{profile_name}/x-cursor-client-os"), "missing header x-cursor-client-os".into())?;
    }
    let version = ctx.header("x-cursor-client-version").unwrap_or_default();
    match parse_version(version) {
        None => broken(
            ctx,
            &format!("{profile_name}/x-cursor-client-version"),
            format!("x-cursor-client-version: {version:?}, want MAJOR.MINOR.PATCH"),
        )?,
        Some(have) => {
            let want_agent = profile::rpc_user_agent(version);
            if ctx.header("user-agent") != Some(want_agent.as_str()) {
                broken(
                    ctx,
                    &format!("{profile_name}/user-agent"),
                    format!("user-agent: {:?}, want {want_agent:?}", ctx.header("user-agent").unwrap_or_default()),
                )?;
            }
            if let Some(min) = ctx.inner.cfg().min_client_version.as_deref().and_then(parse_version) {
                if have < min {
                    // Always enforced: this is the server's own decision, not a header-profile rule.
                    return Err(ConnectError::new(
                        Code::FailedPrecondition,
                        format!("client version {version} is no longer supported; update the app"),
                    )
                    .with_error_details(30)
                    .into());
                }
            }
        }
    }
    Ok(())
}

/// Profile A: the credential-authenticated computer channel.
pub fn check_profile_a(ctx: &Ctx) -> RpcResult<()> {
    check_client_headers(ctx, "profile-a")?;
    for name in ["authorization", "x-cursor-team-id", "x-cursor-checksum", "x-ghost-mode", "x-request-id"] {
        if ctx.headers.contains_key(name) {
            broken(ctx, &format!("profile-a/{name}-present"), format!("the computer channel must not carry {name}"))?;
        }
    }
    Ok(())
}

/// What profile B established about the caller.
#[derive(Debug, Clone)]
pub struct UserCall {
    pub user: User,
    /// Machine id from `x-cursor-checksum`, if the header was usable.
    pub machine_id: Option<String>,
}

/// Profile B: bearer-authenticated user RPCs.
pub fn check_profile_b(ctx: &Ctx) -> RpcResult<UserCall> {
    check_client_headers(ctx, "profile-b")?;

    let token = match ctx.header("authorization").and_then(|v| v.strip_prefix("Bearer ")) {
        Some(t) if !t.is_empty() => t,
        _ => {
            ctx.violation("profile-b/authorization", "missing Authorization: Bearer <access token>");
            return Err(RpcError::new(Code::Unauthenticated, "not logged in"));
        }
    };
    let user = auth::check_bearer(&ctx.inner, token)?;

    match ctx.header("x-ghost-mode") {
        Some("true" | "false") => {}
        other => broken(ctx, "profile-b/x-ghost-mode", format!("x-ghost-mode: {other:?}, want \"true\" or \"false\""))?,
    }
    match ctx.header("x-request-id") {
        Some(v) if uuid::Uuid::parse_str(v).is_ok() => {}
        other => broken(ctx, "profile-b/x-request-id", format!("x-request-id: {other:?}, want a fresh UUIDv4"))?,
    }
    if let Some(team) = ctx.header("x-cursor-team-id") {
        if !team.parse::<i64>().is_ok_and(|n| n > 0) {
            broken(ctx, "profile-b/x-cursor-team-id", format!("x-cursor-team-id: {team:?}, want a positive integer or no header"))?;
        }
    }

    let mode = ctx.inner.cfg().checksum;
    let mut machine_id = None;
    match ctx.header("x-cursor-checksum").map(|h| (h, checksum::decode(h))) {
        None => {
            if mode != ChecksumMode::Off {
                broken(ctx, "profile-b/x-cursor-checksum", "missing header x-cursor-checksum".into())?;
            }
        }
        Some((raw, None)) => {
            if mode != ChecksumMode::Off {
                broken(ctx, "profile-b/x-cursor-checksum", format!("x-cursor-checksum {raw:?} does not decode"))?;
            }
        }
        Some((raw, Some(sum))) => {
            if uuid::Uuid::parse_str(sum.machine_id).is_ok() {
                machine_id = Some(sum.machine_id.to_owned());
            } else if mode != ChecksumMode::Off {
                broken(ctx, "profile-b/x-cursor-checksum", format!("x-cursor-checksum {raw:?} does not end in a machine UUID"))?;
            }
            let skew = sum.bucket_skew(ctx.inner.now_ms().max(0) as u64);
            if skew > 1 && mode != ChecksumMode::Off {
                let detail = format!(
                    "x-cursor-checksum time bucket is {skew} buckets (~{} min) away from the server clock",
                    u64::from(skew) * checksum::BUCKET_MILLIS / 60_000
                );
                ctx.violation("profile-b/x-cursor-checksum-time", detail.clone());
                if mode == ChecksumMode::Strict {
                    return Err(RpcError::new(Code::InvalidArgument, format!("fakegrok checksum=strict: {detail}")));
                }
            }
        }
    }
    Ok(UserCall { user, machine_id })
}

/// Which auth REST request is being checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestCall {
    LoginIntent,
    Poll,
    Refresh,
}

/// Profile C: auth REST. Only records violations; REST calls are never refused for headers.
pub fn check_profile_c(ctx: &Ctx, call: RestCall) {
    let want_agent = if call == RestCall::Refresh { profile::REFRESH_USER_AGENT } else { profile::AUTH_USER_AGENT };
    if ctx.header("user-agent") != Some(want_agent) {
        ctx.violation(
            "profile-c/user-agent",
            format!("user-agent: {:?}, want {want_agent:?}", ctx.header("user-agent").unwrap_or_default()),
        );
    }
    if ctx.header("content-type") != Some("application/json") {
        ctx.violation(
            "profile-c/content-type",
            format!("content-type: {:?}, want application/json", ctx.header("content-type").unwrap_or_default()),
        );
    }
    let app = ctx.header("x-cursor-client-app");
    if call == RestCall::Refresh {
        if app.is_some() {
            ctx.violation("profile-c/x-cursor-client-app", "the token refresh must not carry x-cursor-client-app");
        }
    } else if app != Some(profile::CLIENT_APP) {
        ctx.violation("profile-c/x-cursor-client-app", format!("x-cursor-client-app: {app:?}, want {:?}", profile::CLIENT_APP));
    }
    for name in [
        "authorization",
        "x-cursor-checksum",
        "x-cursor-client-type",
        "x-cursor-client-version",
        "x-ghost-mode",
        "x-request-id",
        "connect-protocol-version",
    ] {
        if ctx.headers.contains_key(name) {
            ctx.violation(&format!("profile-c/{name}-present"), format!("auth REST requests must not carry {name}"));
        }
    }
    if call == RestCall::LoginIntent && ctx.headers.contains_key("dpop") {
        ctx.violation("profile-c/dpop-present", "the login intent carries no DPoP proof");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("1.9.0"), Some((1, 9, 0)));
        assert_eq!(parse_version("0.75.8"), Some((0, 75, 8)));
        assert!(parse_version("1.9.0") > parse_version("1.7.12"));
        assert_eq!(parse_version("1.9"), None);
        assert_eq!(parse_version("1.9.0-beta.1"), None);
        assert_eq!(parse_version("1.9.0.1"), None);
        assert_eq!(parse_version(""), None);
    }
}

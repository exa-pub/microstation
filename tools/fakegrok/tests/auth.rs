//! Authentication: login intent, DPoP and legacy polls, refresh with rotation, expiry.

mod common;

use common::*;
use fakegrok::auth::{LoginSelector, LoginState};
use fakegrok::sim::{PollResult, Profile, RefreshResult, Transport};
use grokpb::aiserver::v1::dashboard_service;
use grokpb::connect::Code;
use serde_json::json;

#[tokio::test]
async fn dpop_login_waits_for_approval() {
    let fake = start().await;
    let mut d = device(&fake);
    let pending = d.start_login().await.unwrap();
    assert!(pending.dpop);
    assert_eq!(pending.short_code.len(), 9, "ABCD-1234 form: {}", pending.short_code);
    assert_eq!(pending.url.len() - fake.urls().website.len(), "/loginDeepControl?challenge=&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid=".len() + 43 + 36);

    // Not signed in yet: 404, as often as the device asks.
    for _ in 0..3 {
        assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Pending);
    }
    let seen = fake.wait_pending_login(T).await.expect("the control API sees the login");
    assert_eq!((seen.short_code.as_str(), seen.device_name.as_str(), seen.polls), (pending.short_code.as_str(), "MicroStation (sim)", 3));

    // A wrong code approves nothing.
    assert!(!fake.approve_code("ZZZZ-0000"));
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Pending);
    assert!(fake.approve_code(&pending.short_code.to_lowercase()), "codes compare case-insensitively");
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Done);

    assert!(d.bound(), "the refresh token of a DPoP login starts with session_rt_");
    assert_eq!(d.refresh_token.len(), 54);
    assert_eq!(d.access_token.split('.').count(), 3);
    assert!(d.access_exp().unwrap() > d.now_ms() / 1000 + 24 * 3600, "25 h by default");
    assert_eq!(d.auth_id, fake.config().auth_id);

    let me = d.get_me().await.unwrap();
    assert_eq!(me.email.as_deref(), Some(fake.config().email.as_str()));
    assert_eq!(me.auth_id, d.auth_id);
    // The login is used up.
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Pending);
    assert_eq!(fake.logins()[0].state, LoginState::Completed);
    assert_clean(&fake);
}

#[tokio::test]
async fn login_page_shows_the_code_and_approves() {
    let fake = start().await;
    let mut d = device(&fake);
    let pending = d.start_login().await.unwrap();
    // The phone opens the QR URL on the website host.
    let web = Transport::new(&fake.urls().website, Some(fake.ca_der())).unwrap();
    let path = pending.url.strip_prefix(&fake.urls().website).unwrap();
    let page = web.send("GET", path, &[], Vec::new()).await.unwrap();
    assert_eq!(page.status, 200);
    let html = String::from_utf8_lossy(&page.body).into_owned();
    assert!(html.contains(&pending.short_code), "the page shows the verification code");
    assert!(html.contains("MicroStation (sim)"));
    assert!(html.contains("action=\"/loginDeepControl/approve\""));
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Pending, "opening the page approves nothing");

    let form = vec![("content-type".to_owned(), "application/x-www-form-urlencoded".to_owned())];
    let done = web.send("POST", "/loginDeepControl/approve", &form, format!("uuid={}", pending.uuid).into_bytes()).await.unwrap();
    assert!(String::from_utf8_lossy(&done.body).contains("Signed in"));
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Done);
    assert_clean(&fake);
}

#[tokio::test]
async fn denied_login_is_a_policy_violation() {
    let fake = start().await;
    let mut d = device(&fake);
    let pending = d.start_login().await.unwrap();
    assert_eq!(fake.decide_login(&LoginSelector { uuid: Some(pending.uuid.clone()), ..Default::default() }, false).len(), 1);
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::PolicyViolation);
}

#[tokio::test]
async fn clock_skew_is_healed_from_the_date_header() {
    // The server's clock is ten minutes ahead of the device's.
    let fake = start_with(json!({"clock_offset_secs": 600})).await;
    let mut d = device(&fake);
    // A device without any idea of the time: it has not seen a Date header yet.
    let pending = {
        let mut probe = device(&fake);
        probe.key = d.key.clone();
        let p = probe.start_login().await.unwrap();
        assert_eq!(probe.clock_offset_secs, 600, "the intent's Date header seeds the offset");
        p
    };
    fake.approve_all();
    assert_eq!(d.clock_offset_secs, 0);
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::InvalidProof, "iat is 600 s off");
    assert!((599..=601).contains(&d.clock_offset_secs), "the 401 carried a Date header: {}", d.clock_offset_secs);
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Done, "the immediate retry succeeds");
    let note = fake.log_of("/auth/poll").into_iter().map(|e| e.note).collect::<Vec<_>>().join("|");
    assert!(note.contains("invalid_dpop_proof: iat is 60"), "{note}");
}

#[tokio::test]
async fn wrong_key_and_wrong_verifier_are_refused() {
    let fake = start().await;
    let mut d = device(&fake);
    let pending = d.start_login().await.unwrap();
    fake.approve_all();
    // Another key than the one of the intent.
    let mut thief = device(&fake);
    assert_eq!(thief.poll_login(&pending).await.unwrap(), PollResult::InvalidProof);
    // The right key but a verifier that does not hash to the challenge.
    let mut wrong = pending.clone();
    wrong.verifier = "A".repeat(43);
    assert_eq!(d.poll_login(&wrong).await.unwrap(), PollResult::Other(400));
    assert!(rules(&fake).contains(&"auth/poll-pkce".to_owned()));
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Done, "the login is still there");
}

#[tokio::test]
async fn legacy_flow_without_intent() {
    let fake = start_with(json!({"login_intent_enabled": false})).await;
    let mut d = device(&fake);
    // The intent is refused, so the device falls back to a login without key and code.
    let pending = d.start_login().await.unwrap();
    assert!(!pending.dpop && pending.short_code.is_empty());
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Pending, "unknown until the page is opened");
    assert!(fake.logins().is_empty());

    let web = Transport::new(&fake.urls().website, Some(fake.ca_der())).unwrap();
    let page = web.send("GET", pending.url.strip_prefix(&fake.urls().website).unwrap(), &[], Vec::new()).await.unwrap();
    assert!(String::from_utf8_lossy(&page.body).contains("no verification code"));
    assert_eq!(fake.approve_all(), 1);
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Done);
    assert!(!d.bound(), "legacy tokens are not bound to a key");

    // Refresh without a proof; the refresh token is not rotated for an unbound session.
    let before = (d.access_token.clone(), d.refresh_token.clone());
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::Refreshed);
    assert_ne!(d.access_token, before.0);
    assert_eq!(d.refresh_token, before.1);
    d.get_me().await.unwrap();
    assert_clean(&fake);
}

#[tokio::test]
async fn auto_approve_completes_at_the_first_poll() {
    let fake = start_with(json!({"auto_approve": true, "fixed_short_code": "ABCD-1234", "team_id": 77})).await;
    let mut d = device(&fake);
    let pending = d.start_login().await.unwrap();
    assert_eq!(pending.short_code, "ABCD-1234");
    assert_eq!(d.poll_login(&pending).await.unwrap(), PollResult::Done);
    assert_eq!(d.team_id, Some(77), "selectedTeamId is a JSON number");
    assert_eq!(d.get_me().await.unwrap().team_id, Some(77));
    // Legacy logins complete at once too.
    let mut legacy = device(&fake);
    let pending = legacy.start_legacy_login();
    assert_eq!(legacy.poll_login(&pending).await.unwrap(), PollResult::Done);
    assert_clean(&fake);
}

#[tokio::test]
async fn refresh_rotates_and_reuse_ends_the_session() {
    let fake = start().await;
    let mut d = logged_in(&fake).await;
    let first_refresh = d.refresh_token.clone();
    let first_access = d.access_token.clone();

    assert_eq!(d.refresh().await.unwrap(), RefreshResult::Refreshed);
    assert_ne!(d.refresh_token, first_refresh, "the refresh token rotates");
    assert!(d.bound());
    assert_ne!(d.access_token, first_access);
    d.get_me().await.unwrap();
    // The refresh call has its own header profile: User-Agent "node", no client-app header.
    assert_clean(&fake);

    // A device that lost the answer presents the old token: the session is gone.
    let current = std::mem::replace(&mut d.refresh_token, first_refresh);
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::ShouldLogout);
    assert!(rules(&fake).contains(&"auth/refresh-token-reuse".to_owned()));
    d.refresh_token = current;
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::ShouldLogout, "the whole session was revoked");
    d.access_token = first_access;
    assert_eq!(d.get_me().await.unwrap_err().code, Code::Unauthenticated);
}

#[tokio::test]
async fn refresh_needs_a_proof_of_the_bound_key() {
    let fake = start().await;
    let mut d = logged_in(&fake).await;
    let good_key = d.key.clone();
    d.key = p256::ecdsa::SigningKey::random(&mut rand::thread_rng());
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::InvalidProof);
    d.key = good_key;
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::Refreshed, "a refused proof does not burn the refresh token");
}

#[tokio::test]
async fn short_lived_access_tokens_expire_and_refresh() {
    let fake = start_with(json!({"access_ttl_secs": 1})).await;
    let mut d = logged_in(&fake).await;
    assert!(d.access_exp().unwrap() - d.now_ms() / 1000 <= 2);
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(d.get_me().await.unwrap_err().code, Code::Unauthenticated);
    // The new token lives long enough to be used however slow the machine is (one of a
    // second can expire before the next request).
    fake.update_config(json!({"access_ttl_secs": 3600})).unwrap();
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::Refreshed);
    d.get_me().await.unwrap();
}

#[tokio::test]
async fn control_can_expire_tokens_and_revoke_sessions() {
    let fake = start().await;
    let mut d = logged_in(&fake).await;
    d.get_me().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    assert_eq!(fake.expire_access_tokens(), 1);
    assert_eq!(d.get_me().await.unwrap_err().code, Code::Unauthenticated);
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::Refreshed);
    d.get_me().await.unwrap();

    assert_eq!(fake.revoke_sessions(), 1);
    assert_eq!(d.get_me().await.unwrap_err().code, Code::Unauthenticated);
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::ShouldLogout);
    assert!(d.refresh_token.is_empty());
}

#[tokio::test]
async fn refresh_failures_can_be_injected() {
    let fake = start().await;
    let mut d = logged_in(&fake).await;
    fake.add_fault_json(json!({"target": "/oauth/token", "times": 1, "action": "http", "status": 503, "body": "{\"error\":\"temporarily_unavailable\"}"})).unwrap();
    let token = d.refresh_token.clone();
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::Failed(503));
    assert_eq!(d.refresh_token, token, "a failed refresh keeps the session");
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::Refreshed);
}

#[tokio::test]
async fn plain_http_listener_works_for_bring_up() {
    let fake = start().await;
    let mut d = plain_device(&fake);
    login(&fake, &mut d).await;
    // The DPoP htu is the http:// URL the device used.
    d.get_me().await.unwrap();
    assert_eq!(d.refresh().await.unwrap(), RefreshResult::Refreshed);
    let raw = d.call_raw(Profile::User, dashboard_service::GET_ME, &grokpb::aiserver::v1::GetMeRequest::default()).await.unwrap();
    assert_eq!(raw.status, 200);
    assert!(raw.header("date").is_some());
    assert_clean(&fake);
}

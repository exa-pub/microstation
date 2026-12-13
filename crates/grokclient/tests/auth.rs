//! Sign-in, refresh and authenticated calls against the in-process emulator.

mod common;

use std::time::Duration;

use common::{eventually, with_background, Rig, T};
use grokclient::session::{LoginPoll, TokenStore};
use grokclient::{Code, Error};
use serde_json::json;

#[tokio::test]
async fn dpop_login_shows_url_and_code_then_signs_in() {
    let rig = Rig::start(json!({})).await;
    let session = rig.session();
    assert!(!session.restore().await.unwrap());
    assert!(matches!(session.get_me().await, Err(Error::NotLoggedIn)));

    let mut login = session.begin_login().await.unwrap();
    assert!(!login.is_legacy());
    let code = login.short_code.clone().unwrap();
    assert!(login.url.starts_with(&format!(
        "{}/loginDeepControl?challenge=",
        rig.fake.urls().website
    )));
    assert!(login
        .url
        .contains("&mode=login&redirectTarget=sand&supportsSelectedTeamLogin=true&uuid="));
    // With the production website the URL is 193 bytes (the spec says 192: off by one).
    let prod = login
        .url
        .replacen(&rig.fake.urls().website, "https://cursor.com", 1);
    assert_eq!(prod.len(), 193);

    // Not approved yet: pending, with the specified schedule.
    assert_eq!(
        session.poll_login(&mut login).await.unwrap(),
        LoginPoll::Pending
    );
    assert_eq!(
        login.next_delay(),
        embassy_time::Duration::from_millis(1000)
    );
    assert_eq!(
        session.poll_login(&mut login).await.unwrap(),
        LoginPoll::Pending
    );
    assert_eq!(
        login.next_delay(),
        embassy_time::Duration::from_millis(1200)
    );

    let pending = rig.fake.wait_pending_login(T).await.unwrap();
    assert_eq!(pending.short_code, code);
    assert_eq!(pending.device_name, "MicroStation");
    assert!(rig.fake.approve_code(&code));
    let LoginPoll::Done(account) = session.poll_login(&mut login).await.unwrap() else {
        panic!("still pending")
    };
    assert_eq!(account.email.as_deref(), Some("station@example.invalid"));
    assert_eq!(account.auth_id, rig.fake.config().auth_id);

    // Persisted: bound session with its key, profile included.
    let stored = rig.store.record.borrow().clone().unwrap();
    assert!(stored.refresh_token.starts_with("session_rt_"));
    assert!(stored.dpop_key.is_some());
    assert_eq!(stored.email.as_deref(), Some("station@example.invalid"));
    assert!(session.account_scope().unwrap().len() == 64);
    assert!(session.access_expires_at_ms().unwrap() > common::unix_ms());

    // A new client object picks the session up from the store.
    let again = rig.session();
    assert!(again.restore().await.unwrap());
    assert_eq!(again.get_me().await.unwrap().auth_id, account.auth_id);
    rig.assert_clean();
}

#[tokio::test]
async fn legacy_login_when_the_intent_endpoint_is_gone() {
    let rig = Rig::start(json!({"login_intent_enabled": false, "auto_approve": true})).await;
    let session = rig.session();
    let mut login = session.begin_login().await.unwrap();
    assert!(login.is_legacy());
    assert_eq!(login.short_code, None);
    let account = session.wait_login(&mut login).await.unwrap();
    assert_eq!(account.auth_id, rig.fake.config().auth_id);
    let stored = rig.store.record.borrow().clone().unwrap();
    assert!(stored.dpop_key.is_none());
    // An unbound session refreshes without a proof, sending its longer-lived token.
    session.refresh_now().await.unwrap();
    assert!(session.get_me().await.is_ok());
    rig.assert_clean();
}

#[tokio::test]
async fn policy_refusal_and_failure_budget() {
    let rig = Rig::start(json!({})).await;
    let session = rig.session();
    let mut login = session.begin_login().await.unwrap();
    let code = login.short_code.clone().unwrap();
    rig.fake.decide_login(
        &fakegrok::auth::LoginSelector {
            short_code: Some(code),
            ..Default::default()
        },
        false,
    );
    assert_eq!(
        session.poll_login(&mut login).await.unwrap_err(),
        Error::LoginDenied
    );

    // Three consecutive failures abort; a 404 in between resets the count.
    let mut login = session.begin_login().await.unwrap();
    rig.fake
        .add_fault_json(
            json!({"target": "/auth/poll", "times": 2, "action": "http", "status": 500}),
        )
        .unwrap();
    assert_eq!(
        session.poll_login(&mut login).await.unwrap(),
        LoginPoll::Pending
    );
    assert_eq!(
        session.poll_login(&mut login).await.unwrap(),
        LoginPoll::Pending
    );
    assert_eq!(
        session.poll_login(&mut login).await.unwrap(),
        LoginPoll::Pending
    ); // 404: reset
    rig.fake
        .add_fault_json(
            json!({"target": "/auth/poll", "times": 3, "action": "http", "status": 502}),
        )
        .unwrap();
    assert_eq!(
        session.poll_login(&mut login).await.unwrap(),
        LoginPoll::Pending
    );
    assert_eq!(
        session.poll_login(&mut login).await.unwrap(),
        LoginPoll::Pending
    );
    assert_eq!(
        session.poll_login(&mut login).await.unwrap_err(),
        Error::LoginFailed
    );
    rig.assert_clean();
}

#[tokio::test]
async fn refresh_rotates_and_persists_before_use() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    let before = rig.store.record.borrow().clone().unwrap();
    let saves = rig.store.saves.get();
    session.refresh_now().await.unwrap();
    let after = rig.store.record.borrow().clone().unwrap();
    assert_ne!(before.refresh_token, after.refresh_token);
    assert_ne!(before.access_token, after.access_token);
    assert_eq!(before.dpop_key, after.dpop_key);
    assert_eq!(after.email, before.email);
    assert_eq!(rig.store.saves.get(), saves + 1);
    assert!(session.get_me().await.is_ok());
    assert_eq!(rig.fake.sessions()[0].refresh_count, 1);
    rig.assert_clean();
}

#[tokio::test]
async fn power_loss_between_rotation_and_use_keeps_the_session() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    // The next save writes the record and then "loses power": the refresh never returns.
    rig.store.hang_after_save.set(rig.store.saves.get() + 1);
    {
        let refresh = session.refresh_now();
        tokio::pin!(refresh);
        tokio::select! {
            _ = &mut refresh => panic!("the refresh must hang in the store"),
            () = rig.store.hung.notified() => {}
        }
        // Dropped here, before the new access token was used for anything.
    }
    drop(session);
    rig.store.hang_after_save.set(0);

    // "Reboot": a new client restores from the store and is still signed in, and its next
    // refresh presents the rotated token (the emulator would flag a reuse of the old one).
    let reborn = rig.session();
    assert!(reborn.restore().await.unwrap());
    assert!(reborn.get_me().await.is_ok());
    reborn.refresh_now().await.unwrap();
    assert!(reborn.get_me().await.is_ok());
    assert_eq!(rig.fake.sessions()[0].refresh_count, 2);
    assert!(!rig.fake.sessions()[0].revoked);
    rig.assert_clean();
}

#[tokio::test]
async fn expired_access_token_is_refreshed_and_the_call_retried_once() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    assert_eq!(rig.fake.expire_access_tokens(), 1);
    let saves = rig.store.saves.get();
    // 401 -> refresh -> retry: the caller only sees the success.
    assert!(session.get_me().await.is_ok());
    assert_eq!(rig.store.saves.get(), saves + 1);
    assert_eq!(rig.fake.log_of("/oauth/token").len(), 1);
    // A second rejection within five minutes does not refresh again.
    rig.fake.expire_access_tokens();
    let err = session.get_me().await.unwrap_err();
    assert!(err.is_code(Code::Unauthenticated), "{err:?}");
    assert_eq!(rig.fake.log_of("/oauth/token").len(), 1);
    rig.assert_clean();
}

#[tokio::test]
async fn proactive_refresh_inside_the_five_minute_margin() {
    // Tokens that live 200 s are always inside the margin: every call refreshes first.
    let rig = Rig::start(json!({"access_ttl_secs": 200})).await;
    let session = rig.signed_in().await;
    let n = rig.fake.log_of("/oauth/token").len();
    assert!(n >= 1, "GetMe at login already needed a refresh");
    assert!(session.get_me().await.is_ok());
    assert_eq!(rig.fake.log_of("/oauth/token").len(), n + 1);
    // Nothing was ever answered 401: the refresh came first.
    assert!(rig.fake.log_of("GetMe").iter().all(|e| e.status == 200));
    rig.assert_clean();
}

#[tokio::test]
async fn maintainer_owns_refreshes_while_it_runs() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    rig.fake.expire_access_tokens();
    let before = rig.store.record.borrow().clone().unwrap().refresh_token;
    with_background(session.maintain(), async {
        // The 401 asks the maintainer for a refresh and waits for it.
        assert!(session.get_me().await.is_ok());
    })
    .await;
    assert_ne!(
        rig.store.record.borrow().clone().unwrap().refresh_token,
        before
    );
    rig.assert_clean();
}

#[tokio::test]
async fn a_call_refreshes_ahead_and_holds_the_timed_refresh() {
    // Tokens that live 5 min 2 s: the maintainer would refresh each 2 s after it is issued.
    let rig = Rig::start(json!({"access_ttl_secs": 302})).await;
    let session = rig.signed_in().await;
    let refreshes = || rig.fake.log_of("/oauth/token").len();
    // Before a call: a token that lasts the call is left alone, one that would come due in it
    // is refreshed at once.
    let n = refreshes();
    session
        .refresh_ahead(embassy_time::Duration::from_secs(1))
        .await
        .unwrap();
    assert_eq!(refreshes(), n);
    session
        .refresh_ahead(embassy_time::Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(refreshes(), n + 1);
    // During the call the timer's refresh waits for the hold's end (a DPoP proof would take the
    // network's core for a moment), then happens.
    let hold = session.hold_refreshes();
    with_background(session.maintain(), async {
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(refreshes(), n + 1, "no refresh while held");
        drop(hold);
        eventually("the refresh after the hold", T, || {
            (refreshes() == n + 2).then_some(())
        })
        .await;
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn revoked_session_is_wiped() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    assert_eq!(rig.fake.revoke_sessions(), 1);
    assert_eq!(
        session.refresh_now().await.unwrap_err(),
        Error::SessionRevoked
    );
    assert!(!session.is_signed_in());
    assert!(rig.store.record.borrow().is_none());
    assert_eq!(rig.store.clears.get(), 1);
    assert_eq!(session.get_me().await.unwrap_err(), Error::NotLoggedIn);
    assert!(rig.store.load().await.unwrap().is_none());

    // The maintainer reports the loss of the session instead of spinning.
    let rig2 = Rig::start(json!({})).await;
    let session = rig2.signed_in().await;
    rig2.fake.revoke_sessions();
    rig2.fake.expire_access_tokens();
    let maintain = session.maintain();
    tokio::pin!(maintain);
    let call = session.get_me();
    tokio::pin!(call);
    let ended = tokio::time::timeout(T, async {
        let (m, c) = tokio::join!(&mut maintain, &mut call);
        (m, c)
    })
    .await
    .expect("both end");
    assert_eq!(ended.0, Error::SessionRevoked);
    assert_eq!(ended.1.unwrap_err(), Error::SessionRevoked);
    rig.assert_clean();
    rig2.assert_clean();
}

#[tokio::test]
async fn transient_refresh_failures_keep_the_session() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    rig.fake.add_fault_json(json!({"target": "/oauth/token", "times": 1, "action": "http", "status": 503, "body": "{\"shouldLogout\":true}"})).unwrap();
    assert_eq!(session.refresh_now().await.unwrap_err(), Error::Http(503));
    assert!(session.is_signed_in());
    rig.fake
        .add_fault_json(json!({"target": "/oauth/token", "times": 1, "action": "close"}))
        .unwrap();
    assert!(session.refresh_now().await.is_err());
    assert!(session.is_signed_in());
    session.refresh_now().await.unwrap();
    rig.assert_clean();
}

#[tokio::test]
async fn skewed_clock_is_corrected_from_the_date_header() {
    // The server's clock is 10 minutes ahead of the device's: the first proof is refused, the
    // Date header corrects the offset and the poll is repeated once.
    let rig = Rig::start(json!({"clock_offset_secs": 600})).await;
    let session = rig.signed_in().await;
    let now = session.time().now_ms().unwrap();
    assert!(
        now.abs_diff(common::unix_ms() + 600_000) < 3000,
        "clock follows the server"
    );
    assert!(
        rig.clock.server_time.get() > 0,
        "the embedder is told the server time"
    );
    session.refresh_now().await.unwrap();
    assert!(session.get_me().await.is_ok());
    // The proofs refused for their iat are not protocol violations of the client; nothing else
    // may have been recorded.
    let rules = rig.rules();
    assert!(rules.iter().all(|r| r == "dpop/iat"), "{rules:?}");
}

#[tokio::test]
async fn device_without_a_clock_bootstraps_time_from_the_server() {
    let rig = Rig::start(json!({})).await;
    {
        let session = rig.signed_in().await;
        assert!(session.get_me().await.is_ok());
    }
    rig.fake.clear_log();
    // Reboot without RTC: the stored session is used, time comes from a Date header.
    rig.clock.known.set(false);
    let session = rig.session();
    assert!(session.restore().await.unwrap());
    assert_eq!(session.time().now_ms(), None);
    assert!(session.get_me().await.is_ok());
    assert!(session.time().is_synced());
    assert!(session.time().now_ms().unwrap().abs_diff(common::unix_ms()) < 3000);
    let log = rig.fake.log();
    assert_eq!(
        log[0].path, "/auth/poll",
        "one unauthenticated request for the Date header"
    );
    assert_eq!(log[0].status, 404);
    // And a login from scratch works without a clock too.
    session.logout().await.unwrap();
    let fresh = rig.session();
    rig.login(&fresh).await;
    rig.assert_clean();
}

#[tokio::test]
async fn generic_unary_and_header_export() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    use grokpb::aiserver::v1 as pb;
    let me: pb::GetMeResponse = session
        .unary(
            pb::dashboard_service::GET_ME,
            &pb::GetMeRequest::default(),
            embassy_time::Duration::from_secs(5),
        )
        .await
        .unwrap();
    assert!(!me.auth_id.is_empty());
    let headers = session.user_headers("application/proto").await.unwrap();
    let get = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v.clone())
    };
    assert!(get("authorization").unwrap().starts_with("Bearer "));
    assert!(get("x-cursor-checksum").unwrap().ends_with(&rig.machine_id));
    assert_eq!(get("x-ghost-mode").as_deref(), Some("true"));
    assert_eq!(get("x-cursor-client-version").as_deref(), Some("1.9.0"));
    assert_eq!(
        session.access_token().await.unwrap(),
        get("authorization").unwrap()["Bearer ".len()..]
    );
    // An unknown method is a clean error.
    let err = session
        .unary::<_, pb::GetMeResponse>(
            "/aiserver.v1.DashboardService/NoSuchMethod",
            &pb::GetMeRequest::default(),
            embassy_time::Duration::from_secs(5),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Rpc(_)), "{err:?}");
    // Unary calls shared one kept-alive connection.
    eventually("pool idle", Duration::from_secs(1), || {
        session.pool().main_stats()
    })
    .await;
    assert_eq!(rig.connector.connects.get(), 1);
}

#[tokio::test]
async fn outdated_client_and_compressed_answers_are_clean_errors() {
    let rig = Rig::start(json!({})).await;
    let session = rig.signed_in().await;
    rig.fake
        .update_config(json!({"min_client_version": "2.0.0"}))
        .unwrap();
    let err = session.get_me().await.unwrap_err();
    let Error::Rpc(e) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(
        (e.code, e.error_details_code()),
        (Code::FailedPrecondition, 30)
    );
    // The version is a runtime setting.
    let mut cfg = rig.config();
    cfg.client_version = "2.1.0".into();
    let newer = rig.session_with(cfg);
    assert!(newer.restore().await.unwrap());
    assert!(newer.get_me().await.is_ok());

    rig.fake
        .update_config(json!({"min_client_version": null, "compression": "always"}))
        .unwrap();
    assert_eq!(
        session.get_me().await.unwrap_err(),
        Error::Protocol(grokclient::ProtocolError::UnsupportedEncoding)
    );
    rig.fake
        .update_config(json!({"compression": "advertised"}))
        .unwrap();
    assert!(
        session.get_me().await.is_ok(),
        "nothing is advertised, so nothing is compressed"
    );
    rig.assert_clean();
}

//! Header profiles, checksum modes, client-version checks, host roles.

mod common;

use common::*;
use fakegrok::sim::{Profile, Transport};
use fakegrok::{Fake, Options};
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::{dashboard_service, grok_bot_service};
use grokpb::connect::Code;
use grokpb::type_names;
use serde_json::json;

#[tokio::test]
async fn computer_channel_must_not_carry_user_headers() {
    let fake = start().await;
    let mut d = computer(&fake).await;
    d.extra_headers.push(("authorization".into(), format!("Bearer {}", d.access_token)));
    d.extra_headers.push(("x-request-id".into(), uuid::Uuid::new_v4().to_string()));
    // Lenient: served, but recorded.
    d.poll(vec![], 64).await.unwrap();
    assert_eq!(rules(&fake), ["profile-a/authorization-present", "profile-a/x-request-id-present"]);
    // Strict: refused.
    fake.update_config(json!({"strict_headers": true})).unwrap();
    let err = d.poll(vec![], 64).await.unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);
    assert!(err.message.contains("profile-a/authorization-present"), "{}", err.message);
}

#[tokio::test]
async fn user_rpcs_need_the_full_profile() {
    let fake = start().await;
    let good = logged_in(&fake).await;
    good.get_me().await.unwrap();
    assert_clean(&fake);

    // No bearer token: always unauthenticated.
    let mut anon = device(&fake);
    assert_eq!(anon.get_me().await.unwrap_err().code, Code::Unauthenticated);
    anon.access_token = "not.a.token".into();
    assert_eq!(anon.get_me().await.unwrap_err().code, Code::Unauthenticated);
    fake.clear_violations();

    // A stale client: wrong user agent and a missing namespace header.
    let headers: Vec<(String, String)> = good
        .headers(Profile::User, false)
        .into_iter()
        .filter(|(k, _)| k != "x-sand-box-namespace" && k != "x-ghost-mode")
        .map(|(k, v)| if k == "user-agent" { (k, "esp-idf/5".to_owned()) } else { (k, v) })
        .collect();
    let reply = good.transport.send("POST", dashboard_service::GET_ME, &headers, Vec::new()).await.unwrap();
    assert_eq!(reply.status, 200, "lenient mode serves it");
    let mut got = rules(&fake);
    got.sort();
    assert_eq!(got, ["profile-b/user-agent", "profile-b/x-ghost-mode", "profile-b/x-sand-box-namespace"]);

    fake.update_config(json!({"strict_headers": true})).unwrap();
    let reply = good.transport.send("POST", dashboard_service::GET_ME, &headers, Vec::new()).await.unwrap();
    assert_eq!(reply.status, 400);
    assert_eq!(reply.json()["code"], "invalid_argument");
}

#[tokio::test]
async fn checksum_modes() {
    let fake = start().await;
    let mut d = logged_in(&fake).await;

    // A device whose clock is two hours off: the checksum's time bucket is stale.
    d.clock_error_secs = -7200;
    d.get_me().await.unwrap();
    assert_eq!(rules(&fake), ["profile-b/x-cursor-checksum-time"], "lenient: recorded only");
    fake.clear_violations();
    fake.update_config(json!({"checksum": "strict"})).unwrap();
    let err = d.get_me().await.unwrap_err();
    assert_eq!(err.code, Code::InvalidArgument);
    assert!(err.message.contains("time bucket"), "{}", err.message);
    // With the offset from a Date header the same device is fine.
    d.clock_offset_secs = 7200;
    d.get_me().await.unwrap();

    // Off: nothing about the header matters, except for registration.
    fake.update_config(json!({"checksum": "off"})).unwrap();
    fake.clear_violations();
    let headers: Vec<(String, String)> = d.headers(Profile::User, false).into_iter().filter(|(k, _)| k != "x-cursor-checksum").collect();
    assert_eq!(d.transport.send("POST", dashboard_service::GET_ME, &headers, Vec::new()).await.unwrap().status, 200);
    assert_clean(&fake);
    let register = pb::RegisterSandMachineRequest { label: "x".into(), ..Default::default() };
    let reply = d.transport.send("POST", dashboard_service::REGISTER_SAND_MACHINE, &headers, grokpb::Message::encode_to_vec(&register)).await.unwrap();
    assert_eq!(reply.status, 400, "registration learns the machine id from the checksum header");
    assert_eq!(rules(&fake), ["register/checksum"]);
}

#[tokio::test]
async fn outdated_clients_are_told_so() {
    let fake = start_with(json!({"min_client_version": "1.8.0"})).await;
    let mut d = logged_in(&fake).await;
    d.get_me().await.unwrap();
    d.client_version = "1.7.0".into();
    let err = d.get_me().await.unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);
    assert_eq!(err.error_details_code(), pb::error_details::Error::OutdatedClient as i32);
    assert!(err.has_detail(type_names::ERROR_DETAILS));
    // The computer channel carries the version too.
    d.client_version = "1.9.0".into();
    d.register("station", "always").await.unwrap();
    d.issue_credential().await.unwrap();
    d.client_version = "1.7.0".into();
    assert_eq!(d.poll(vec![], 1).await.unwrap_err().error_details_code(), 30);
}

#[tokio::test]
async fn connect_framing_is_checked() {
    let fake = start().await;
    let d = computer(&fake).await;
    // A unary call with the streaming content type, and one without the protocol version.
    let mut headers = d.headers(Profile::Computer, true);
    let body = grokpb::Message::encode_to_vec(&pb::PollGrokBotUserComputerRequestsRequest {
        machine_id: d.machine_id.clone(),
        credential: d.credential.clone(),
        ..Default::default()
    });
    let reply = d.transport.send("POST", grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, &headers, body.clone()).await.unwrap();
    assert_eq!(reply.status, 415);
    headers = d.headers(Profile::Computer, false).into_iter().filter(|(k, _)| k != "connect-protocol-version").collect();
    let reply = d.transport.send("POST", grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, &headers, body.clone()).await.unwrap();
    assert_eq!(reply.status, 200);
    // Garbage instead of a message; a GET; an unknown method.
    let headers = d.headers(Profile::Computer, false);
    let reply = d.transport.send("POST", grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, &headers, vec![0xff; 9]).await.unwrap();
    assert_eq!((reply.status, reply.json()["code"].as_str()), (400, Some("invalid_argument")));
    let reply = d.transport.send("GET", grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, &headers, Vec::new()).await.unwrap();
    assert_eq!(reply.status, 405);
    let reply = d.transport.send("POST", "/aiserver.v1.GrokBotService/NoSuchMethod", &headers, Vec::new()).await.unwrap();
    assert_eq!(reply.status, 404);
    let got = rules(&fake);
    for rule in ["connect/content-type", "connect/protocol-version", "connect/undecodable-request", "http/unknown-path"] {
        assert!(got.contains(&rule.to_owned()), "missing {rule} in {got:?}");
    }
    // A Watch request must be exactly one envelope.
    let headers = d.headers(Profile::Computer, true);
    let reply = d.transport.send("POST", grok_bot_service::WATCH_GROK_BOT_USER_COMPUTER_REQUESTS, &headers, body).await.unwrap();
    assert_eq!(reply.status, 200, "stream errors come in the trailer");
    let envelopes = grokpb::connect::decode_envelopes(&reply.body, 1 << 20).unwrap();
    assert_eq!(envelopes.len(), 1);
    assert_eq!(envelopes[0].end_stream().unwrap().error.unwrap().code, Code::InvalidArgument);
}

#[tokio::test]
async fn split_listeners_serve_only_their_host() {
    let mut opts = Options::for_tests();
    opts.web_tls_port = Some(0);
    opts.xai_tls_port = Some(0);
    let fake = Fake::start(opts).await.unwrap();
    let urls = fake.urls();
    assert_ne!(urls.api, urls.website);
    assert!(urls.xai_ws.starts_with("wss://") && !urls.api.ends_with(urls.xai_ws.rsplit(':').next().unwrap()));

    // The device logs in on the API host; the login page lives on the website host only.
    let mut d = device(&fake);
    let pending = d.start_login().await.unwrap();
    assert!(pending.url.starts_with(&urls.website));
    let api = Transport::new(&urls.api, Some(fake.ca_der())).unwrap();
    let web = Transport::new(&urls.website, Some(fake.ca_der())).unwrap();
    let path = pending.url.strip_prefix(&urls.website).unwrap();
    assert_eq!(api.send("GET", path, &[], Vec::new()).await.unwrap().status, 404);
    assert_eq!(web.send("GET", path, &[], Vec::new()).await.unwrap().status, 200);
    // And an RPC sent to the website host is a client bug.
    assert_eq!(web.send("POST", dashboard_service::GET_ME, &[], Vec::new()).await.unwrap().status, 404);
    assert_eq!(rules(&fake), ["host/wrong-listener", "host/wrong-listener"]);
}

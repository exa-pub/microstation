//! Fault injection, compression switches and the TLS profile.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use fakegrok::computer::EnqueueSpec;
use fakegrok::sim::{Profile, StreamItem, Transport};
use fakegrok::state::NetFaultsConfig;
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::watch_grok_bot_user_computer_requests_event::Event;
use grokpb::aiserver::v1::{dashboard_service, grok_bot_service};
use grokpb::connect::{self, Code};
use rustls::pki_types::CertificateDer;
use rustls::{ClientConfig, RootCertStore};
use serde_json::json;

#[tokio::test]
async fn rpc_failures_can_be_injected() {
    let fake = start().await;
    let d = computer(&fake).await;

    // The next two polls fail with unavailable, then it works again.
    fake.add_fault_json(json!({"target": "PollGrokBotUserComputerRequests", "times": 2, "action": "connect", "code": "unavailable", "message": "try later"})).unwrap();
    for _ in 0..2 {
        let err = d.poll(vec![], 64).await.unwrap_err();
        assert_eq!((err.code, err.message.as_str()), (Code::Unavailable, "try later"));
    }
    d.poll(vec![], 64).await.unwrap();
    assert!(fake.faults().is_empty());

    // A load balancer's answer: no Connect body, the code is inferred from the status.
    fake.add_fault_json(json!({"target": "rpc:computer", "times": 1, "action": "http", "status": 502, "body": "<html>Bad Gateway</html>"})).unwrap();
    assert_eq!(d.poll(vec![], 64).await.unwrap_err().code, Code::Unavailable);

    // 401 on every user RPC forces a token refresh; the computer channel is not affected.
    fake.add_fault_json(json!({"target": "rpc:user", "times": 1, "action": "connect", "code": "unauthenticated"})).unwrap();
    d.poll(vec![], 64).await.unwrap();
    assert_eq!(d.get_me().await.unwrap_err().code, Code::Unauthenticated);
    d.get_me().await.unwrap();
    // A GitHub error is "foreign": unauthenticated, but not about the user's token.
    fake.add_fault_json(json!({"target": "GetMe", "times": 1, "action": "connect", "code": "unauthenticated", "error_details": 47})).unwrap();
    assert!(d.get_me().await.unwrap_err().is_foreign_auth());

    // Retry-After on a failed credential issue; keep-alives being throttled.
    fake.add_fault_json(json!({"target": "IssueGrokBot", "times": 1, "action": "connect", "code": "unavailable", "headers": {"retry-after": "30"}})).unwrap();
    let req = pb::IssueGrokBotUserComputerCredentialRequest { machine_id: d.machine_id.clone(), credential: String::new() };
    let reply = d.call_raw(Profile::User, grok_bot_service::ISSUE_GROK_BOT_USER_COMPUTER_CREDENTIAL, &req).await.unwrap();
    assert_eq!((reply.status, reply.header("retry-after")), (503, Some("30")));
    fake.add_fault_json(json!({"target": "Submit", "skip": 1, "times": 1, "action": "connect", "code": "resource_exhausted"})).unwrap();
    d.submit(vec![]).await.unwrap();
    assert_eq!(d.submit(vec![]).await.unwrap_err().code, Code::ResourceExhausted);

    // A Watch that fails before it starts, the unary way (non-200 with a JSON error)...
    fake.add_fault_json(json!({"target": "WatchGrokBotUserComputerRequests", "times": 1, "action": "http", "status": 503, "body": "{\"code\":\"unavailable\",\"message\":\"overloaded\"}"})).unwrap();
    let err = d.watch("station").await.err().expect("stream refused");
    assert_eq!((err.code, err.message.as_str()), (Code::Unavailable, "overloaded"));
    // ...and the streaming way (200 with the error in the trailer).
    fake.add_fault_json(json!({"target": "WatchGrokBotUserComputerRequests", "times": 1, "action": "connect", "code": "internal"})).unwrap();
    let mut stream = d.watch("station").await.unwrap();
    assert!(matches!(stream.next(T).await, StreamItem::End(end) if end.error.as_ref().unwrap().code == Code::Internal));

    let notes: Vec<String> = fake.log_of("PollGrokBot").into_iter().map(|e| e.note).filter(|n| n.contains("fault")).collect();
    assert_eq!(notes.len(), 3, "faults are visible in the request log: {notes:?}");
}

#[tokio::test]
async fn slow_closed_and_truncated_responses() {
    let fake = start().await;
    let mut d = computer(&fake).await;

    // Slow: the answer comes after the delay.
    fake.add_fault_json(json!({"target": "PollGrokBot", "times": 1, "delay_ms": 300, "action": "pass"})).unwrap();
    let started = Instant::now();
    d.poll(vec![], 64).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300));

    // A client deadline shorter than the delay: deadline_exceeded at the deadline.
    fake.add_fault_json(json!({"target": "PollGrokBot", "times": 1, "delay_ms": 5000, "action": "pass"})).unwrap();
    d.extra_headers.push((connect::TIMEOUT_HEADER.to_owned(), "150".to_owned()));
    let started = Instant::now();
    assert_eq!(d.poll(vec![], 64).await.unwrap_err().code, Code::DeadlineExceeded);
    assert!(started.elapsed() < Duration::from_millis(2000));
    d.extra_headers.clear();

    // Closed without an answer.
    fake.add_fault_json(json!({"target": "PollGrokBot", "times": 1, "action": "close"})).unwrap();
    let err = d.poll(vec![], 64).await.unwrap_err();
    assert_eq!(err.code, Code::Unavailable, "the sim maps transport errors to unavailable: {err}");

    // Cut in the middle of a large body: Content-Length promised more.
    fake.enqueue("first", EnqueueSpec::upload("blob.bin", &vec![7u8; 200_000])).unwrap();
    fake.add_fault_json(json!({"target": "PollGrokBot", "times": 1, "action": "truncate", "after_bytes": 50000})).unwrap();
    let err = d.poll(vec![], 64).await.unwrap_err();
    assert!(err.message.contains("body"), "{err}");
    // The item was handed out but never acknowledged, so it comes again.
    let again = d.poll(vec![], 64).await.unwrap();
    assert_eq!(again.requests.len(), 1);
    assert!(fake.computer("first").unwrap()["redeliveries"].as_u64().unwrap() >= 1);

    // A stream cut mid-envelope.
    fake.add_fault_json(json!({"target": "WatchGrokBotUserComputerRequests", "times": 1, "action": "truncate", "after_bytes": 3})).unwrap();
    let mut stream = d.watch("station").await.unwrap();
    assert!(matches!(stream.next(T).await, StreamItem::Cut));
}

#[tokio::test]
async fn tiny_writes_exercise_stream_parsers() {
    let fake = start_with(json!({"heartbeat_interval_ms": 40})).await;
    let d = computer(&fake).await;
    // Three plaintext bytes per TLS record, split again into two-byte TCP writes, with pauses:
    // envelope headers and HTTP chunk headers arrive in pieces.
    fake.set_net_faults(NetFaultsConfig { write_chunk: 3, tcp_chunk: 2, chunk_delay_ms: 0 });
    let mut stream = d.watch("station").await.unwrap();
    assert!(matches!(stream.message(T).await.event, Some(Event::Connected(_))));
    fake.enqueue("first", EnqueueSpec::shell("echo hi")).unwrap();
    let mut saw_notify = false;
    let mut beats = 0;
    while !(saw_notify && beats >= 2) {
        match stream.message(T).await.event {
            Some(Event::Notify(_)) => saw_notify = true,
            Some(Event::Heartbeat(_)) => beats += 1,
            other => panic!("{other:?}"),
        }
    }
    let polled = d.poll(vec![], 64).await.unwrap();
    assert_eq!(polled.requests.len(), 1);
    fake.set_net_faults(NetFaultsConfig { write_chunk: 1, tcp_chunk: 0, chunk_delay_ms: 1 });
    let me = d.get_me().await.unwrap();
    assert_eq!(me.auth_id, d.auth_id);
    assert_eq!(fake.inner.net.get().write_chunk, 1);
    fake.clear_faults();
    assert_eq!(fake.inner.net.get(), NetFaultsConfig::default());
    assert_clean(&fake);
}

#[tokio::test]
async fn compression_switches() {
    let fake = start().await;
    let mut d = computer(&fake).await;
    let poll = pb::PollGrokBotUserComputerRequestsRequest { machine_id: d.machine_id.clone(), credential: d.credential.clone(), limit: 64, ..Default::default() };
    fake.enqueue("first", EnqueueSpec::shell("echo compress me")).unwrap();

    // Default: a client that advertises nothing gets identity.
    let reply = d.call_raw(Profile::Computer, grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, &poll).await.unwrap();
    assert_eq!(reply.header("content-encoding"), None);
    let mut stream = d.watch("station").await.unwrap();
    assert!(matches!(stream.message(T).await.event, Some(Event::Connected(_))));

    // A client that advertises gzip gets gzip, for unary bodies and per stream message.
    d.accept_gzip = true;
    let reply = d.call_raw(Profile::Computer, grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, &poll).await.unwrap();
    assert_eq!(reply.header("content-encoding"), Some("gzip"));
    assert_eq!(fakegrok::sim::decode_unary::<pb::PollGrokBotUserComputerRequestsResponse>(&reply).unwrap().requests.len(), 1);
    let (_, headers, _) = d
        .transport
        .open("POST", grok_bot_service::WATCH_GROK_BOT_USER_COMPUTER_REQUESTS, &d.headers(Profile::Computer, true), connect::message_envelope(&pb::WatchGrokBotUserComputerRequestsRequest {
            machine_id: d.machine_id.clone(),
            credential: d.credential.clone(),
            hello: Some(d.hello("station")),
            presence_token: d.presence_token.clone(),
        }))
        .await
        .unwrap();
    assert_eq!(headers.get("connect-content-encoding").unwrap(), "gzip");
    let mut stream = d.watch("station").await.unwrap();
    assert!(matches!(stream.message(T).await.event, Some(Event::Connected(_))), "compressed envelopes (flag 0x01) decode");

    // "Production compresses anyway": even a client that advertises nothing gets gzip.
    d.accept_gzip = false;
    fake.update_config(json!({"compression": "always"})).unwrap();
    let reply = d.call_raw(Profile::Computer, grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, &poll).await.unwrap();
    assert_eq!(reply.header("content-encoding"), Some("gzip"));
    assert_eq!(&reply.body[..2], [0x1f, 0x8b]);
    // And never.
    d.accept_gzip = true;
    fake.update_config(json!({"compression": "never"})).unwrap();
    let reply = d.call_raw(Profile::Computer, grok_bot_service::POLL_GROK_BOT_USER_COMPUTER_REQUESTS, &poll).await.unwrap();
    assert_eq!(reply.header("content-encoding"), None);
}

fn tls12_client(ca_der: &[u8], suite: rustls::CipherSuite) -> Arc<ClientConfig> {
    #[allow(deprecated)]
    let mut provider = rustls::crypto::ring::default_provider();
    provider.cipher_suites.retain(|s| s.suite() == suite);
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ca_der.to_vec())).unwrap();
    Arc::new(
        ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS12])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

#[tokio::test]
async fn tls_profile_mirrors_production() {
    let fake = start().await;
    let base = fake.urls().api;
    let get = |t: Transport| async move { t.send("POST", dashboard_service::GET_ME, &[], Vec::new()).await };

    // TLS 1.2 with ECDHE-RSA-AES128-GCM-SHA256 and no ALPN: what an MCU offers.
    let aes = Transport::new(&base, Some(fake.ca_der())).unwrap().with_tls_config(tls12_client(fake.ca_der(), rustls::CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256));
    assert_eq!(get(aes).await.unwrap().status, 415, "the handshake works (the empty request itself is refused)");

    // ChaCha20-only and ECDSA-only offers are refused, as on api2.cursor.sh.
    for suite in [rustls::CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256, rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256] {
        let t = Transport::new(&base, Some(fake.ca_der())).unwrap().with_tls_config(tls12_client(fake.ca_der(), suite));
        let err = get(t).await.unwrap_err();
        assert!(err.contains("TLS"), "{suite:?}: {err}");
    }
    let failures = fake.inner.wait_for(T, |st| (st.tls_failures.len() >= 2).then(|| st.tls_failures.clone())).await.expect("failures are recorded");
    assert!(failures.iter().all(|(_, why)| why.contains("NoCipherSuitesInCommon")), "{failures:?}");

    // A client that does not trust the test CA.
    let other = tempfile::tempdir().unwrap();
    let stranger = fakegrok::tls::load_or_create(other.path(), &["localhost".to_owned()]).unwrap();
    let t = Transport::new(&base, Some(&stranger.ca_der)).unwrap();
    assert!(get(t).await.unwrap_err().contains("TLS"));

    // HTTP/2 is selected only when the client offers it through ALPN.
    let h1 = Transport::new(&base, Some(fake.ca_der())).unwrap();
    get(h1).await.unwrap();
    let last = fake.log().pop().unwrap();
    assert_eq!((last.http_version.as_str(), last.tls), ("HTTP/1.1", true));
}

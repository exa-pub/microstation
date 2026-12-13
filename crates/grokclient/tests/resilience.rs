//! The computer channel under trouble: lost streams, network faults, credential problems,
//! shutdown.

mod common;

use std::time::Duration;

use common::{broker_config, eventually, fast_fake, with_background, Parts, Rig, T};
use fakegrok::computer::{EnqueueSpec, WatchEnd};
use fakegrok::state::NetFaultsConfig;
use grokclient::computer::{frames, BrokerEvent, BrokerStatus, MachineRecord};
use grokclient::http::ConnRole;
use grokclient::Error;
use serde_json::json;

async fn watches(rig: &Rig) -> u64 {
    rig.fake.computer("first").unwrap()["watches"]
        .as_u64()
        .unwrap()
}

/// Waits for the stream after `before` streams to be online.
async fn redialled(rig: &Rig, before: u64) {
    eventually("a new watch stream", T, || {
        let c = rig.fake.computer("first").ok()?;
        (c["watches"].as_u64()? > before && c["online"] == true).then_some(())
    })
    .await;
}

#[tokio::test]
async fn watch_stream_is_redialled_after_every_kind_of_end() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        for how in [
            WatchEnd::Unavailable,
            WatchEnd::Clean,
            WatchEnd::Abort,
            WatchEnd::Unavailable,
        ] {
            let before = watches(&rig).await;
            assert_eq!(rig.fake.drop_watch(None, how), 1);
            redialled(&rig, before).await;
            assert_eq!(
                rig.ask(EnqueueSpec::shell("echo back")).await.stdout,
                "back\n",
                "after {how:?}"
            );
        }
        // The clean end (stream lifetime) is redialled at once, the others after a backoff.
        let events = parts.events.0.borrow().clone();
        let reasons: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                BrokerEvent::Reconnecting { reason, .. } => Some(*reason),
                _ => None,
            })
            .collect();
        assert_eq!(reasons, ["stream failed", "stream failed", "stream failed"]);
        assert_eq!(parts.events.count(|e| *e == BrokerEvent::Connected), 5);

        // A request queued while the stream is down is picked up after the redial.
        let before = watches(&rig).await;
        rig.fake
            .update_config(json!({"hold_connected": true}))
            .unwrap();
        rig.fake.drop_watch(None, WatchEnd::Abort);
        let id = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("echo queued offline"))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        rig.fake
            .update_config(json!({"hold_connected": false}))
            .unwrap();
        redialled(&rig, before).await;
        assert_eq!(
            rig.fake.wait_request(&id, T).await.unwrap().stdout,
            "queued offline\n"
        );
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn server_side_stream_lifetime_and_silence() {
    // Streams that the server ends every 300 ms: redialled immediately, requests keep flowing.
    let rig = Rig::start(json!({"heartbeat_interval_ms": 100, "watch_lifetime_ms": 300})).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        for i in 0..5 {
            assert_eq!(
                rig.ask(EnqueueSpec::shell(&format!("echo {i}")))
                    .await
                    .stdout,
                format!("{i}\n")
            );
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        assert!(watches(&rig).await >= 3);
        assert_eq!(
            parts
                .events
                .count(|e| matches!(e, BrokerEvent::Reconnecting { .. })),
            0,
            "a clean end is not a failure"
        );

        // Now the server goes silent: no heartbeats, no end. The 15 s watchdog (1.2 s here)
        // tears the stream down, resets the unary connections and redials.
        rig.fake
            .update_config(json!({"heartbeat_interval_ms": 0, "watch_lifetime_ms": null}))
            .unwrap();
        let before = watches(&rig).await;
        let connects = rig
            .connector
            .roles
            .borrow()
            .iter()
            .filter(|r| **r == ConnRole::Unary)
            .count();
        eventually("the silent stream is replaced", T, || {
            let n = rig.fake.computer("first").ok()?["watches"].as_u64()?;
            (n >= before + 2).then_some(())
        })
        .await;
        assert!(
            parts.events.count(|e| matches!(
                e,
                BrokerEvent::Reconnecting {
                    reason: "stream went silent",
                    ..
                }
            )) >= 1
        );
        rig.fake
            .update_config(json!({"heartbeat_interval_ms": 100}))
            .unwrap();
        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo after silence"))
                .await
                .stdout,
            "after silence\n"
        );
        let after = rig
            .connector
            .roles
            .borrow()
            .iter()
            .filter(|r| **r == ConnRole::Unary)
            .count();
        assert!(
            after > connects,
            "the pooled connection was dropped with the silent stream"
        );
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn connected_event_held_back_runs_into_the_connect_watchdog() {
    let rig = Rig::start(json!({"heartbeat_interval_ms": 100, "hold_connected": true})).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let mut cfg = broker_config();
    cfg.timing.watch_connect = embassy_time::Duration::from_millis(400);
    let broker = rig.broker(&session, &parts, cfg);
    with_background(broker.run(), async {
        // No `connected` within the window: the stream is cancelled and dialled again.
        eventually("several dials", T, || {
            (rig.fake.computer("first").ok()?["watches"].as_u64()? >= 3).then_some(())
        })
        .await;
        assert_ne!(broker.status(), BrokerStatus::Online);
        rig.fake
            .update_config(json!({"hold_connected": false}))
            .unwrap();
        rig.online().await;
        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo finally")).await.stdout,
            "finally\n"
        );
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn tiny_tls_records_and_slow_responses() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    parts
        .station
        .put("f.txt", b"0123456789abcdefghijklmnopqrstuvwxyz\n");
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        // Seven bytes of plaintext per TLS record, split again at the TCP level: every parser
        // (HTTP head, chunk framing, envelopes, the streaming protobuf walker) sees crumbs.
        rig.fake.set_net_faults(NetFaultsConfig { write_chunk: 7, tcp_chunk: 3, chunk_delay_ms: 0 });
        assert_eq!(rig.ask(EnqueueSpec::shell("echo crumbs")).await.stdout, "crumbs\n");
        let r = rig.ask(json_spec(json!({"kind": "upload", "path": "crumbs.bin", "generate": {"size": 20_000, "seed": 3}}))).await;
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        assert_eq!(Some(&parts.station.get("crumbs.bin").unwrap().sha256), r.upload_sha256.as_ref());
        assert_eq!(rig.ask(EnqueueSpec::download("f.txt")).await.file.len(), 37);
        let before = watches(&rig).await;
        rig.fake.drop_watch(None, WatchEnd::Unavailable);
        redialled(&rig, before).await;
        rig.fake.set_net_faults(NetFaultsConfig::default());

        // Slow answers on the computer channel: nothing times out, nothing is duplicated.
        rig.fake.add_fault_json(json!({"target": "rpc:computer", "times": 6, "delay_ms": 400, "action": "pass"})).unwrap();
        assert_eq!(rig.ask(EnqueueSpec::shell("echo slow")).await.stdout, "slow\n");
        rig.fake.clear_faults();
        assert_eq!(rig.ask(EnqueueSpec::shell("echo fast")).await.stdout, "fast\n");
    })
    .await;
    assert_eq!(rig.fake.computer("first").unwrap()["redeliveries"], 0);
    rig.assert_clean();
}

fn json_spec(v: serde_json::Value) -> EnqueueSpec {
    serde_json::from_value(v).unwrap()
}

#[tokio::test]
async fn failing_polls_and_submits_are_retried() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        // Poll: Connect errors, a load balancer's 502, connections closed without an answer.
        rig.fake.add_fault_json(json!({"target": "PollGrokBot", "times": 2, "action": "connect", "code": "unavailable"})).unwrap();
        rig.fake.add_fault_json(json!({"target": "PollGrokBot", "times": 1, "action": "http", "status": 502, "body": "<html>bad gateway</html>", "content_type": "text/html"})).unwrap();
        rig.fake.add_fault_json(json!({"target": "PollGrokBot", "times": 2, "action": "close"})).unwrap();
        assert_eq!(rig.ask(EnqueueSpec::shell("echo polled")).await.stdout, "polled\n");
        assert!(rig.fake.faults().iter().all(|f| f.times == Some(0)), "all faults were used up: {:?}", rig.fake.faults());

        // Submit: the same batch is retried, nothing is lost or duplicated.
        rig.fake.add_fault_json(json!({"target": "SubmitGrokBot", "times": 2, "action": "connect", "code": "unavailable"})).unwrap();
        let r = rig.ask(EnqueueSpec::shell("echo one; echo two")).await;
        assert_eq!(r.stdout, "one\ntwo\n");
        // A whole failed round: output is dropped, the closing frames still arrive.
        rig.fake.add_fault_json(json!({"target": "SubmitGrokBot", "times": 5, "action": "connect", "code": "internal"})).unwrap();
        let r = rig.ask(EnqueueSpec::shell("echo lost; exit 4")).await;
        assert_eq!(r.outcome.as_deref(), Some("ok"), "the request is closed: {:?}", r.events);
        assert!(r.events.iter().any(|e| e["control"].get("streamClose").is_some()));
        rig.fake.clear_faults();

        // A download that loses a chunk is ended with the "copy again" error.
        rig.fake.add_fault_json(json!({"target": "SubmitGrokBot", "skip": 1, "times": 3, "action": "connect", "code": "unavailable"})).unwrap();
        let r = rig.ask(EnqueueSpec::download("gen:200000")).await;
        assert_eq!(r.error.as_deref(), Some(frames::PARTIAL_FILE));
        rig.fake.clear_faults();
        assert_eq!(rig.ask(EnqueueSpec::download("gen:50000")).await.file.len(), 50_000);

        // Partial acceptance is only logged; frames are not resent.
        rig.fake.update_config(json!({"submit_accept_limit": 1000})).unwrap();
        assert_eq!(rig.ask(EnqueueSpec::shell("echo fine")).await.stdout, "fine\n");

        // resource_exhausted pauses the keep-alives; the request behind a long one survives.
        rig.fake.update_config(json!({"submit_accept_limit": null})).unwrap();
        let long = rig.fake.enqueue("first", EnqueueSpec::shell("sleep 900")).unwrap();
        let waiting = rig.fake.enqueue("first", EnqueueSpec::shell("echo patient")).unwrap();
        rig.fake.wait_request_until(&long, T, |r| r.state != "queued").await.unwrap();
        rig.fake.add_fault_json(json!({"target": "SubmitGrokBot", "times": 1, "action": "connect", "code": "resource_exhausted"})).unwrap();
        assert_eq!(rig.fake.wait_request(&waiting, T).await.unwrap().stdout, "patient\n");
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn poll_response_cut_in_the_middle_of_an_upload() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        // The connection dies 30 kB into a 120 kB upload. The item was not acknowledged, so
        // the server hands it out again and the second attempt stores the file.
        rig.fake.add_fault_json(json!({"target": "PollGrokBot", "times": 1, "action": "truncate", "after_bytes": 30_000})).unwrap();
        let r = rig.ask(json_spec(json!({"kind": "upload", "path": "resumed.bin", "generate": {"size": 120_000, "seed": 5}}))).await;
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        let stored = parts.station.get("resumed.bin").unwrap();
        assert_eq!((stored.len, Some(&stored.sha256)), (120_000, r.upload_sha256.as_ref()));
        assert_eq!(parts.station.uploads.get(), (2, 1, 1), "one staged upload was abandoned, one committed");
        // The same for a small exec frame cut in its middle.
        rig.fake.add_fault_json(json!({"target": "PollGrokBot", "times": 1, "action": "truncate", "after_bytes": 20})).unwrap();
        assert_eq!(rig.ask(EnqueueSpec::shell("echo twice delivered")).await.stdout, "twice delivered\n");
        assert_eq!(parts.station.commands.borrow().len(), 1, "run once");
    })
    .await;
    // The emulator notes the redelivery (the client could not acknowledge what it never fully
    // received) and the repeated acknowledgement of the retried poll; nothing else.
    let rules = rig.rules();
    assert!(
        !rules.is_empty()
            && rules
                .iter()
                .all(|r| r == "poll/redelivered" || r == "poll/unknown-ack"),
        "{rules:?}"
    );
}

#[tokio::test]
async fn unacknowledged_items_are_not_run_twice() {
    // The server redelivers whatever was not acknowledged, with the same queue id; the client
    // acknowledges with the very next poll and ignores repeats.
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let mut cfg = broker_config();
    cfg.poll_limit = 8;
    let broker = rig.broker(&session, &parts, cfg);
    with_background(broker.run(), async {
        rig.online().await;
        let ids: Vec<String> = (0..12)
            .map(|i| {
                rig.fake
                    .enqueue("first", EnqueueSpec::shell(&format!("echo {i}")))
                    .unwrap()
            })
            .collect();
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(
                rig.fake.wait_request(id, T).await.unwrap().stdout,
                format!("{i}\n")
            );
        }
        // A cancel in the same poll response as its (not yet started) target.
        rig.fake
            .update_config(json!({"hold_connected": true}))
            .unwrap();
        rig.fake.drop_watch(None, WatchEnd::Abort);
        // Stop polling for a moment so both land in one response: the fault delays the poll.
        rig.fake
            .add_fault_json(
                json!({"target": "PollGrokBot", "times": 1, "delay_ms": 300, "action": "pass"}),
            )
            .unwrap();
        let blocker = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("sleep 300").with_id("blocker"))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let doomed = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("echo doomed").with_id("doomed"))
            .unwrap();
        rig.fake
            .enqueue("first", EnqueueSpec::cancel(&doomed))
            .unwrap();
        rig.fake
            .update_config(json!({"hold_connected": false}))
            .unwrap();
        let r = rig.fake.wait_request(&doomed, T).await.unwrap();
        assert_eq!(r.error.as_deref(), Some(frames::CANCELLED_BEFORE_START));
        rig.fake.wait_request(&blocker, T).await.unwrap();
    })
    .await;
    assert_eq!(
        parts.station.commands.borrow().len(),
        13,
        "twelve echoes and the blocker; nothing ran twice"
    );
    assert_eq!(rig.fake.computer("first").unwrap()["redeliveries"], 0);
    rig.assert_clean();
}

#[tokio::test]
async fn rejected_credential_is_replaced() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        let first = parts.machines.record.borrow().clone().unwrap().credential.unwrap().credential;
        // The server revokes the credential: the stream ends `unauthenticated`, a new
        // credential is issued and the computer is back after the channel retry delay.
        let before = watches(&rig).await;
        rig.fake.revoke_credentials("first").unwrap();
        redialled(&rig, before).await;
        let second = parts.machines.record.borrow().clone().unwrap().credential.unwrap().credential;
        assert_ne!(first, second);
        assert_eq!(rig.ask(EnqueueSpec::shell("echo reissued")).await.stdout, "reissued\n");
        assert!(parts.events.count(|e| matches!(e, BrokerEvent::Reconnecting { reason: "credential rejected", .. })) == 1);

        // Issue failures back off and honour Retry-After, then succeed.
        rig.fake
            .add_fault_json(json!({"target": "IssueGrokBotUserComputerCredential", "times": 2, "action": "connect", "code": "unavailable", "headers": {"retry-after": "0"}}))
            .unwrap();
        let before = watches(&rig).await;
        rig.fake.revoke_credentials("first").unwrap();
        redialled(&rig, before).await;
        assert_eq!(rig.ask(EnqueueSpec::shell("echo again")).await.stdout, "again\n");
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn credential_is_cached_across_restarts_and_renewed_before_it_expires() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    {
        let broker = rig.broker(&session, &parts, broker_config());
        with_background(broker.run(), async {
            rig.online().await;
        })
        .await;
    }
    let issued = rig.fake.log_of("IssueGrokBotUserComputerCredential").len();
    assert_eq!(issued, 1);
    assert_eq!(parts.machines.saves.get(), 1);
    assert_eq!(
        parts.machines.record.borrow().as_ref().unwrap().machine_id,
        rig.machine_id
    );
    // "Reboot": the cached credential is used, no Issue call; registration happens again.
    {
        let broker = rig.broker(&session, &parts, broker_config());
        with_background(broker.run(), async {
            eventually("second stream", T, || {
                (rig.fake.computer("first").ok()?["watches"].as_u64()? >= 2
                    && rig.fake.computer("first").ok()?["online"] == true)
                    .then_some(())
            })
            .await;
            assert_eq!(
                rig.ask(EnqueueSpec::shell("echo cached")).await.stdout,
                "cached\n"
            );
        })
        .await;
    }
    assert_eq!(
        rig.fake.log_of("IssueGrokBotUserComputerCredential").len(),
        1
    );
    assert_eq!(rig.fake.computer("first").unwrap()["register_count"], 2);
    // A cache for another account or backend is not used.
    {
        let mut record = parts.machines.record.borrow().clone().unwrap();
        record.credential.as_mut().unwrap().account_scope = "0".repeat(64);
        *parts.machines.record.borrow_mut() = Some(record);
        let broker = rig.broker(&session, &parts, broker_config());
        with_background(broker.run(), async {
            eventually("third stream", T, || {
                (rig.fake.computer("first").ok()?["watches"].as_u64()? >= 3
                    && rig.fake.computer("first").ok()?["online"] == true)
                    .then_some(())
            })
            .await;
        })
        .await;
    }
    assert_eq!(
        rig.fake.log_of("IssueGrokBotUserComputerCredential").len(),
        2
    );

    // Short-lived credentials are renewed at half their lifetime and the stream follows.
    let rig = Rig::start(json!({"heartbeat_interval_ms": 200, "credential_ttl_secs": 1.2})).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        eventually("renewals", T, || {
            (rig.fake.log_of("IssueGrokBotUserComputerCredential").len() >= 3).then_some(())
        })
        .await;
        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo renewed")).await.stdout,
            "renewed\n"
        );
        assert!(broker.credential_expires_at_ms().unwrap() > common::unix_ms());
    })
    .await;
    assert!(
        rig.fake
            .log_of("WatchGrokBot")
            .iter()
            .all(|e| e.code.is_empty() || e.code == "ok"),
        "no stream was ever refused"
    );
    rig.assert_clean();
}

#[tokio::test]
async fn removed_computer_and_lost_session_stop_the_broker() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    let run = broker.run();
    tokio::pin!(run);
    tokio::select! {
        _ = &mut run => panic!("ended early"),
        _ = rig.online() => {}
    }
    // The user removes the computer while it is running: stop, do not re-register.
    rig.fake.remove_computer("first").unwrap();
    let ended = tokio::time::timeout(T, &mut run)
        .await
        .expect("the broker stops");
    assert_eq!(ended, Err(Error::ComputerRemoved));
    assert_eq!(broker.status(), BrokerStatus::Stopped);
    assert_eq!(parts.events.0.borrow().last(), Some(&BrokerEvent::Stopped));
    assert_eq!(
        rig.fake.computer(&rig.machine_id).unwrap()["register_count"],
        1
    );

    // A revoked session ends the broker with the session error.
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    rig.fake.revoke_sessions();
    rig.fake.expire_access_tokens();
    let broker = rig.broker(&session, &parts, broker_config());
    let ended = tokio::time::timeout(T, broker.run())
        .await
        .expect("the broker stops");
    assert_eq!(ended, Err(Error::SessionRevoked));
    rig.assert_clean();
}

#[tokio::test]
async fn privacy_mode_without_storage_skips_registration() {
    let rig = Rig::start(
        json!({"heartbeat_interval_ms": 200, "privacy_mode": 1, "require_registration": false}),
    )
    .await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo unregistered").authorized(true, false))
                .await
                .stdout,
            "unregistered\n"
        );
    })
    .await;
    assert!(rig.fake.log_of("RegisterSandMachine").is_empty());
    assert_eq!(rig.fake.log_of("GetUserPrivacyMode").len(), 1);
    rig.assert_clean();
}

#[tokio::test]
async fn start_up_survives_an_unreachable_server() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    rig.fake.add_fault_json(json!({"target": "GetUserPrivacyMode", "times": 2, "action": "connect", "code": "unavailable"})).unwrap();
    rig.fake
        .add_fault_json(json!({"target": "RegisterSandMachine", "times": 1, "action": "close"}))
        .unwrap();
    rig.connector.offline.set(true);
    with_background(broker.run(), async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(broker.status(), BrokerStatus::Starting);
        rig.connector.offline.set(false);
        rig.online().await;
        assert_eq!(rig.ask(EnqueueSpec::shell("echo up")).await.stdout, "up\n");
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn orderly_shutdown() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    let run = broker.run();
    tokio::pin!(run);
    let script = async {
        rig.online().await;
        let running = rig
            .fake
            .enqueue(
                "first",
                EnqueueSpec::shell("echo working; sleep 20000").with_id("running"),
            )
            .unwrap();
        rig.fake
            .wait_request_until(&running, T, |r| r.stdout == "working\n")
            .await
            .unwrap();
        let waiting = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("echo never").with_id("waiting"))
            .unwrap();
        let staged = rig
            .fake
            .enqueue(
                "first",
                EnqueueSpec::upload("staged.txt", b"data").with_id("staged"),
            )
            .unwrap();
        eventually("both waiting", T, || {
            (broker.pending_requests() == 3).then_some(())
        })
        .await;
        broker.shutdown();
        (running, waiting, staged)
    };
    let (ids, ended) = tokio::join!(script, async {
        tokio::time::timeout(T, &mut run)
            .await
            .expect("run returns")
    });
    assert_eq!(ended, Ok(()));
    assert_eq!(broker.status(), BrokerStatus::Stopped);
    // Presence was withdrawn, the last acknowledgements delivered, and everything that waited
    // was told why it will not run.
    let computer = rig.fake.computer("first").unwrap();
    assert_eq!(computer["withdrawn"], 1);
    assert_eq!(computer["online"], false);
    assert_eq!(computer["unacked"], 0);
    for id in [&ids.0, &ids.1, &ids.2] {
        assert_eq!(
            rig.fake.request(id).unwrap().error.as_deref(),
            Some(frames::STOPPED),
            "{id}"
        );
    }
    assert_eq!(
        rig.fake.request(&ids.0).unwrap().stdout,
        "working\n",
        "what the interrupted command had said was delivered"
    );
    assert!(parts.station.get("staged.txt").is_none());
    assert_eq!(parts.station.uploads.get(), (1, 0, 1));
    assert!(!parts
        .station
        .commands
        .borrow()
        .iter()
        .any(|c| c.contains("never")));
    let last_poll = rig.fake.log_of("PollGrokBot").pop().unwrap();
    assert!(
        last_poll.request.contains("limit: 1"),
        "{}",
        last_poll.request
    );
    assert_eq!(parts.events.0.borrow().last(), Some(&BrokerEvent::Stopped));
    rig.assert_clean();

    // A stored record of the wrong shape is replaced by a fresh identity.
    let machines = common::station::MemMachines::default();
    *machines.record.borrow_mut() = Some(MachineRecord::default());
    let record = grokclient::computer::load_or_create_machine(&machines, &rig.rng)
        .await
        .unwrap();
    assert_eq!(record.machine_id.len(), 36);
    assert_eq!(
        grokclient::computer::load_or_create_machine(&machines, &rig.rng)
            .await
            .unwrap(),
        record
    );
}

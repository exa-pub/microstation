//! The computer channel: credential, Watch, Poll with acks, Submit, and the agent side.

mod common;

use std::time::Duration;

use common::*;
use fakegrok::computer::{generate_bytes, EnqueueSpec, RequestKind, WatchEnd};
use fakegrok::sim::{client_frame, control_frame, Profile, StreamItem};
use grokpb::aiserver::v1 as pb;
use grokpb::aiserver::v1::grok_bot_service;
use grokpb::aiserver::v1::grok_bot_user_computer_request_frame::Frame as ReqFrame;
use grokpb::aiserver::v1::grok_bot_user_computer_response_frame::Frame as RespFrame;
use grokpb::aiserver::v1::watch_grok_bot_user_computer_requests_event::Event;
use grokpb::connect::Code;
use grokpb::type_names;
use serde_json::json;
use sha2::{Digest, Sha256};

fn event(e: pb::WatchGrokBotUserComputerRequestsEvent) -> Event {
    e.event.expect("event set")
}

fn file_frame(request_id: &str, data: &[u8], seq: u32, last: bool) -> pb::GrokBotUserComputerResponseFrame {
    pb::GrokBotUserComputerResponseFrame {
        request_id: request_id.to_owned(),
        frame: Some(RespFrame::File(pb::GrokBotUserComputerFile { data: data.to_vec(), seq, last })),
    }
}

#[tokio::test]
async fn startup_watch_poll_submit_round_trip() {
    let fake = start().await;
    let d = computer(&fake).await;
    assert_eq!(d.credential.len(), 48);
    assert!(d.server_authoritative, "like the reference account");
    assert!(d.credential_expires_at_ms > d.now_ms() + 13 * 86_400_000, "14 days by default");

    let mut watch = d.watch("MicroStation").await.unwrap();
    assert!(matches!(event(watch.message(T).await), Event::Connected(c) if c.pending_request_count == 0));
    let machine = fake.wait_online("first", T).await.unwrap();
    assert_eq!(machine, d.machine_id);
    let info = fake.computer(&machine).unwrap();
    assert_eq!(info["label"], "MicroStation");
    assert_eq!(info["permission"], "always");
    assert_eq!(info["hello"]["terminals_folder"], "/sd/terminals");
    assert_eq!(info["hello"]["capabilities"]["messages_op_generation"], 4);

    // The agent asks for a shell command: Watch says "something is queued", Poll has it.
    let id = fake.enqueue(&machine, EnqueueSpec::shell("uname -a")).unwrap();
    assert!(matches!(event(watch.message(T).await), Event::Notify(_)));
    let polled = d.poll(vec![], 64).await.unwrap();
    assert_eq!(polled.requests.len(), 1);
    let item = &polled.requests[0];
    assert!(item.id.starts_with('q') && item.id.ends_with(&id), "queue id {:?} is not the request id", item.id);
    assert!(item.enqueued_at_ms > 0);
    let frame = item.frame.clone().unwrap();
    assert_eq!(frame.request_id, id);
    let Some(ReqFrame::Exec(exec)) = frame.frame else { panic!("exec frame") };
    assert!(exec.authorized_by_standing, "the machine's permission is always");
    let message: serde_json::Value = serde_json::from_str(&exec.server_message_json).unwrap();
    assert_eq!(message["shellStreamArgs"]["command"], "uname -a");
    assert_eq!(fake.request(&id).unwrap().state, "delivered");

    // The answer, as the desktop writes it.
    let frames = vec![
        client_frame(&id, json!({"id": 1, "localExecutionTimeMs": 2, "shellStream": {"start": {"sandboxPolicy": {"type": "TYPE_INSECURE_NONE"}}}})),
        client_frame(&id, json!({"id": 1, "localExecutionTimeMs": 9, "shellStream": {"stdout": {"data": "M5Stack Core2\n"}}})),
        client_frame(&id, json!({"id": 1, "localExecutionTimeMs": 12, "shellStream": {"exit": {"cwd": "/sd", "localExecutionTimeMs": 10}}})),
        control_frame(&id, json!({"streamClose": {"id": 1}}), None),
    ];
    assert_eq!(d.submit(frames).await.unwrap().accepted_count, 4);
    let done = fake.wait_request(&id, T).await.expect("request closes");
    assert_eq!((done.outcome.as_deref(), done.stdout.as_str(), done.exit_code), (Some("ok"), "M5Stack Core2\n", Some(0)));

    // The next poll acknowledges the queue id; nothing is delivered twice.
    let next = d.poll(vec![item.id.clone()], 64).await.unwrap();
    assert!(next.requests.is_empty());
    let info = fake.computer(&machine).unwrap();
    assert_eq!((info["acked"].as_u64(), info["redeliveries"].as_u64(), info["unacked"].as_u64()), (Some(1), Some(0), Some(0)));
    assert_clean(&fake);
}

#[tokio::test]
async fn poll_limit_and_redelivery_of_unacknowledged_items() {
    let fake = start().await;
    let d = computer(&fake).await;
    let ids: Vec<String> = (0..3).map(|i| fake.enqueue("first", EnqueueSpec::read(&format!("/sd/{i}.txt"))).unwrap()).collect();

    let first = d.poll(vec![], 2).await.unwrap();
    assert_eq!(first.requests.len(), 2, "limit is honoured");
    let first_ids: Vec<String> = first.requests.iter().map(|r| r.id.clone()).collect();

    // A poll that does not acknowledge them gets them again, with the same queue ids, before
    // anything new.
    let again = d.poll(vec![], 2).await.unwrap();
    assert_eq!(again.requests.iter().map(|r| r.id.clone()).collect::<Vec<_>>(), first_ids);
    assert!(rules(&fake).contains(&"poll/redelivered".to_owned()));
    fake.clear_violations();

    let rest = d.poll(first_ids.clone(), 0).await.unwrap();
    assert_eq!(rest.requests.len(), 1, "limit 0 means no limit");
    assert_eq!(rest.requests[0].frame.as_ref().unwrap().request_id, ids[2]);
    assert!(d.poll(vec![rest.requests[0].id.clone()], 64).await.unwrap().requests.is_empty());
    assert_clean(&fake);

    // Acknowledging a request id instead of the queue id is a classic mistake.
    d.poll(vec![ids[0].clone()], 1).await.unwrap();
    assert_eq!(rules(&fake), ["poll/unknown-ack"]);
}

#[tokio::test]
async fn redelivery_can_be_delayed() {
    let fake = start_with(json!({"redelivery_delay_ms": 400})).await;
    let d = computer(&fake).await;
    fake.enqueue("first", EnqueueSpec::ls("/sd")).unwrap();
    assert_eq!(d.poll(vec![], 64).await.unwrap().requests.len(), 1);
    assert!(d.poll(vec![], 64).await.unwrap().requests.is_empty(), "inside the visibility timeout");
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert_eq!(d.poll(vec![], 64).await.unwrap().requests.len(), 1, "delivered again after it");
}

#[tokio::test]
async fn heartbeats_carry_the_pending_count() {
    let fake = start_with(json!({"heartbeat_interval_ms": 80})).await;
    let d = computer(&fake).await;
    let mut watch = d.watch("station").await.unwrap();
    assert!(matches!(event(watch.message(T).await), Event::Connected(_)));
    assert!(matches!(event(watch.message(T).await), Event::Heartbeat(h) if h.pending_request_count == 0));
    fake.enqueue("first", EnqueueSpec::ls("/sd")).unwrap();
    assert!(matches!(event(watch.message(T).await), Event::Notify(_)));
    assert!(matches!(event(watch.message(T).await), Event::Heartbeat(h) if h.pending_request_count == 1));

    // Silence: heartbeats off. The client's 15 s watchdog would fire.
    fake.update_config(json!({"heartbeat_interval_ms": 0})).unwrap();
    let _ = watch.next(Duration::from_millis(150)).await; // one may have been on its way
    assert!(matches!(watch.next(QUIET).await, StreamItem::Timeout));
}

#[tokio::test]
async fn connected_can_be_held_back_and_streams_have_a_lifetime() {
    let fake = start_with(json!({"hold_connected": true, "watch_lifetime_ms": 700})).await;
    let d = computer(&fake).await;
    let mut watch = d.watch("station").await.unwrap();
    assert!(matches!(watch.next(QUIET).await, StreamItem::Timeout), "no connected event while held");
    assert_eq!(fake.computer("first").unwrap()["online"], false, "not online before connected");
    fake.update_config(json!({"hold_connected": false})).unwrap();
    assert!(matches!(event(watch.message(T).await), Event::Connected(_)));
    assert_eq!(fake.computer("first").unwrap()["online"], true);
    // The server ends the stream cleanly when its lifetime is over; the client redials at once.
    loop {
        match watch.next(T).await {
            StreamItem::Message(_) => {}
            StreamItem::End(end) => {
                assert!(end.error.is_none(), "{end:?}");
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert!(fake.wait_offline("first", T).await);
}

#[tokio::test]
async fn watch_streams_can_be_ended_every_way() {
    let fake = start().await;
    let mut d = computer(&fake).await;

    let mut watch = d.watch("station").await.unwrap();
    watch.message(T).await;
    assert_eq!(fake.drop_watch(None, WatchEnd::Unavailable), 1);
    assert!(matches!(watch.next(T).await, StreamItem::End(end) if end.error.as_ref().unwrap().code == Code::Unavailable));

    let mut watch = d.watch("station").await.unwrap();
    watch.message(T).await;
    fake.drop_watch(Some(&d.machine_id), WatchEnd::Abort);
    assert!(matches!(watch.next(T).await, StreamItem::Cut), "no end-of-stream envelope");

    // A rejected credential: the stream ends with unauthenticated, polls are refused, and a
    // new credential works again.
    let mut watch = d.watch("station").await.unwrap();
    watch.message(T).await;
    assert_eq!(fake.revoke_credentials("first").unwrap(), 1);
    assert!(matches!(watch.next(T).await, StreamItem::End(end) if end.error.as_ref().unwrap().code == Code::Unauthenticated));
    assert_eq!(d.poll(vec![], 64).await.unwrap_err().code, Code::Unauthenticated);
    assert_eq!(d.submit(vec![]).await.unwrap_err().code, Code::Unauthenticated);
    // A new stream with the dead credential fails with the error in the trailer (HTTP 200).
    let mut dead = d.watch("station").await.unwrap();
    assert!(matches!(dead.next(T).await, StreamItem::End(end) if end.error.as_ref().unwrap().code == Code::Unauthenticated));
    d.issue_credential().await.unwrap();
    let mut watch = d.watch("station").await.unwrap();
    assert!(matches!(event(watch.message(T).await), Event::Connected(_)));

    // Withdrawing presence ends the stream of that presence token.
    let req = pb::WithdrawGrokBotUserComputerPresenceRequest {
        machine_id: d.machine_id.clone(),
        credential: d.credential.clone(),
        presence_token: d.presence_token.clone(),
    };
    let resp: pb::WithdrawGrokBotUserComputerPresenceResponse =
        d.call(Profile::Computer, grok_bot_service::WITHDRAW_GROK_BOT_USER_COMPUTER_PRESENCE, &req).await.unwrap();
    assert!(resp.withdrawn);
    assert!(fake.wait_offline("first", T).await);
}

#[tokio::test]
async fn removed_and_unregistered_computers() {
    let fake = start().await;
    let mut d = logged_in(&fake).await;
    // Never registered: refused (without the removed detail).
    let err = d.issue_credential().await.unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);
    assert!(!err.has_detail(type_names::COMPUTER_REMOVED));

    d.register("station", "ask").await.unwrap();
    d.issue_credential().await.unwrap();
    let mut watch = d.watch("station").await.unwrap();
    watch.message(T).await;
    fake.remove_computer("first").unwrap();
    assert!(matches!(watch.next(T).await, StreamItem::End(end) if end.error.as_ref().unwrap().code == Code::Unauthenticated));
    let err = d.issue_credential().await.unwrap_err();
    assert_eq!(err.code, Code::FailedPrecondition);
    assert!(err.has_detail(type_names::COMPUTER_REMOVED), "the detail tells the client to stop for good");

    // With require_registration off, a machine that skipped registration still gets one.
    fake.update_config(json!({"require_registration": false})).unwrap();
    let mut other = logged_in(&fake).await;
    other.issue_credential().await.unwrap();
}

#[tokio::test]
async fn registration_keeps_the_permission_of_a_known_machine() {
    let fake = start().await;
    let d = logged_in(&fake).await;
    d.register("first label", "ask").await.unwrap();
    d.register("second label", "always").await.unwrap();
    let info = fake.computer("first").unwrap();
    assert_eq!((info["label"].as_str(), info["permission"].as_str(), info["register_count"].as_u64()), (Some("second label"), Some("ask"), Some(2)));

    let req = pb::UpdateSandMachineLocalToolPermissionRequest { machine_id: d.machine_id.clone(), local_tool_permission: "never".into() };
    let resp: pb::UpdateSandMachineLocalToolPermissionResponse = d
        .call(Profile::User, grokpb::aiserver::v1::dashboard_service::UPDATE_SAND_MACHINE_LOCAL_TOOL_PERMISSION, &req)
        .await
        .unwrap();
    assert_eq!(resp.machine.unwrap().local_tool_permission.as_deref(), Some("never"));

    // The authorisation flags follow the machine's setting unless the test overrides them.
    let mut d = d;
    d.issue_credential().await.unwrap();
    fake.enqueue("first", EnqueueSpec::download("a.txt")).unwrap();
    fake.enqueue("first", EnqueueSpec::download("b.txt").authorized(false, true)).unwrap();
    let polled = d.poll(vec![], 64).await.unwrap();
    let flags: Vec<(bool, bool, bool)> = polled
        .requests
        .iter()
        .map(|r| match r.frame.as_ref().unwrap().frame.as_ref().unwrap() {
            ReqFrame::Download(dl) => (dl.authorized_by_standing, dl.authorized_by_approval, dl.approval_id.is_some()),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(flags, [(false, false, false), (false, true, true)]);
}

#[tokio::test]
async fn credentials_expire() {
    let fake = start_with(json!({"credential_ttl_secs": 0.4})).await;
    let d = computer(&fake).await;
    let mut watch = d.watch("station").await.unwrap();
    watch.message(T).await;
    d.poll(vec![], 64).await.unwrap();
    // The stream of an expired credential ends with unauthenticated.
    loop {
        match watch.next(T).await {
            StreamItem::Message(_) => {}
            StreamItem::End(end) => {
                assert_eq!(end.error.unwrap().code, Code::Unauthenticated);
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(d.poll(vec![], 64).await.unwrap_err().code, Code::Unauthenticated);
}

#[tokio::test]
async fn large_upload_and_chunked_download() {
    let fake = start().await;
    let d = computer(&fake).await;
    let size = 3 * 1024 * 1024 + 17;
    let up = fake.enqueue("first", EnqueueSpec::new(RequestKind::Upload { path: "big.bin".into(), text: None, data_b64: None, generate: Some(fakegrok::computer::Generate { size, seed: 9 }) })).unwrap();

    // The whole file arrives inline in one Poll response, in tiny TLS records.
    fake.set_net_faults(fakegrok::state::NetFaultsConfig { write_chunk: 1300, tcp_chunk: 0, chunk_delay_ms: 0 });
    let polled = d.poll(vec![], 1).await.unwrap();
    fake.clear_faults();
    let Some(ReqFrame::Upload(upload)) = polled.requests[0].frame.clone().unwrap().frame else { panic!("upload frame") };
    assert_eq!(upload.path, "big.bin");
    assert_eq!(upload.data, generate_bytes(size, 9));
    let record = fake.request(&up).unwrap();
    assert_eq!(record.upload_bytes, Some(size as u64));
    let sha: String = Sha256::digest(&upload.data).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(record.upload_sha256.as_deref(), Some(sha.as_str()));
    // The answer to an upload: one empty last chunk.
    d.submit(vec![file_frame(&up, &[], 0, true)]).await.unwrap();
    assert_eq!(fake.wait_request(&up, T).await.unwrap().outcome.as_deref(), Some("ok"));

    // A download in small chunks, one per Submit, as an MCU would send it.
    let down = fake.enqueue("first", EnqueueSpec::download("big.bin")).unwrap();
    d.poll(polled.requests.iter().map(|r| r.id.clone()).collect(), 1).await.unwrap();
    let chunks: Vec<&[u8]> = upload.data.chunks(48 * 1024).collect();
    for (i, chunk) in chunks.iter().enumerate() {
        d.submit(vec![file_frame(&down, chunk, i as u32, i == chunks.len() - 1)]).await.unwrap();
    }
    let record = fake.wait_request(&down, T).await.unwrap();
    assert_eq!(record.file_chunks as usize, chunks.len());
    assert_eq!(record.file_sha256, Some(sha));
    assert_eq!(record.file, upload.data);
    assert_clean(&fake);

    // A failed transfer.
    let bad = fake.enqueue("first", EnqueueSpec::download("missing.bin")).unwrap();
    let frame = pb::GrokBotUserComputerResponseFrame {
        request_id: bad.clone(),
        frame: Some(RespFrame::FileError(pb::GrokBotUserComputerFileError { error: "No such file".into() })),
    };
    d.poll(vec![], 64).await.unwrap();
    d.submit(vec![frame]).await.unwrap();
    let record = fake.wait_request(&bad, T).await.unwrap();
    assert_eq!((record.outcome.as_deref(), record.error.as_deref()), (Some("error"), Some("No such file")));
}

#[tokio::test]
async fn cancel_keepalive_and_partial_acceptance() {
    let fake = start().await;
    let d = computer(&fake).await;
    let id = fake.enqueue("first", EnqueueSpec::shell("sleep 100").with_id("long-1")).unwrap();
    assert_eq!(id, "long-1");
    let polled = d.poll(vec![], 64).await.unwrap();

    // While it waits (queue or permission prompt) the computer sends keep-alives.
    let keepalive = pb::GrokBotUserComputerResponseFrame {
        request_id: id.clone(),
        frame: Some(RespFrame::MessagesAccepted(pb::GrokBotUserComputerMessagesAccepted {})),
    };
    d.submit(vec![keepalive.clone(), keepalive]).await.unwrap();
    let record = fake.request(&id).unwrap();
    assert_eq!((record.keepalives, record.state.as_str()), (2, "delivered"));

    // The cancel is a queue item of its own with the request id of what it cancels.
    fake.enqueue("first", EnqueueSpec::cancel(&id)).unwrap();
    let next = d.poll(polled.requests.iter().map(|r| r.id.clone()).collect(), 64).await.unwrap();
    assert_eq!(next.requests.len(), 1);
    let frame = next.requests[0].frame.clone().unwrap();
    assert_eq!(frame.request_id, id);
    assert!(matches!(frame.frame, Some(ReqFrame::Cancel(_))));
    assert_ne!(next.requests[0].id, polled.requests[0].id);
    assert!(fake.request(&id).unwrap().cancel_requested);

    // The closing frame of a request cancelled before it started.
    d.submit(vec![control_frame(&id, json!({"throw": {"error": "Cancelled before it started on the user's computer."}}), None)]).await.unwrap();
    let record = fake.wait_request(&id, T).await.unwrap();
    assert_eq!(record.error.as_deref(), Some("Cancelled before it started on the user's computer."));
    assert_clean(&fake);

    // Partial acceptance: accepted_count < frames.
    fake.update_config(json!({"submit_accept_limit": 1})).unwrap();
    let other = fake.enqueue("first", EnqueueSpec::shell("true")).unwrap();
    d.poll(vec![], 64).await.unwrap();
    let frames = vec![
        client_frame(&other, json!({"id": 2, "shellStream": {"stdout": {"data": "kept"}}})),
        client_frame(&other, json!({"id": 2, "shellStream": {"stdout": {"data": "dropped"}}})),
    ];
    assert_eq!(d.submit(frames).await.unwrap().accepted_count, 1);
    assert_eq!(fake.request(&other).unwrap().stdout, "kept");
}

#[tokio::test]
async fn every_request_kind_can_be_queued() {
    let fake = start().await;
    let d = computer(&fake).await;
    let specs = [
        r#"{"kind":"shell","command":"make","working_directory":"/sd/src","timeout_ms":5000,"timeout_behavior":"background","description":"Build","admin_command_denylist":["rm -rf"],"sandbox":"workspace_readwrite"}"#,
        r#"{"kind":"background_shell","command":"sleep 5","description":"Nap"}"#,
        r#"{"kind":"read","path":"/sd/a.txt","offset":2,"limit":3,"max_chars":100}"#,
        r#"{"kind":"ls","path":"/sd","ignore":["*.tmp"],"timeout_ms":1000}"#,
        r#"{"kind":"exec","server_message":{"id":9,"writeArgs":{"path":"x","content":"y"}}}"#,
        r#"{"kind":"upload","path":"t.txt","text":"hello"}"#,
        r#"{"kind":"download","path":"t.txt"}"#,
        r#"{"kind":"retire_approval","approval":"ap-1"}"#,
        r#"{"kind":"messages_op","op_json":"{\"op\":\"list\"}"}"#,
        r#"{"kind":"local_tool","tool_id":"display.show","input_json":"{\"text\":\"hi\"}"}"#,
        r#"{"kind":"discover_ai_tool","source":"codex"}"#,
        r#"{"kind":"put_file_to_url","path":"a","url":"https://example.invalid/put"}"#,
        r#"{"kind":"get_file_from_url","path":"a","url":"https://example.invalid/get","sha256":"00","size_bytes":4}"#,
        r#"{"kind":"desktop_mcp_op","op_json":"{\"kind\":\"load_and_list\"}"}"#,
        r#"{"kind":"empty"}"#,
    ];
    for spec in specs {
        fake.enqueue("first", serde_json::from_str(spec).unwrap()).unwrap_or_else(|e| panic!("{spec}: {e}"));
    }
    let polled = d.poll(vec![], 0).await.unwrap();
    assert_eq!(polled.requests.len(), specs.len());
    let kinds: Vec<&str> = polled
        .requests
        .iter()
        .map(|r| match &r.frame.as_ref().unwrap().frame {
            Some(ReqFrame::Exec(_)) => "exec",
            Some(ReqFrame::Upload(_)) => "upload",
            Some(ReqFrame::Download(_)) => "download",
            Some(ReqFrame::RetireApproval(_)) => "retire_approval",
            Some(ReqFrame::Cancel(_)) => "cancel",
            Some(ReqFrame::MessagesOp(_)) => "messages_op",
            Some(ReqFrame::LocalTool(_)) => "local_tool",
            Some(ReqFrame::DiscoverAiTool(_)) => "discover_ai_tool",
            Some(ReqFrame::PutFileToUrl(_)) => "put_file_to_url",
            Some(ReqFrame::GetFileFromUrl(_)) => "get_file_from_url",
            Some(ReqFrame::DesktopMcpOp(_)) => "desktop_mcp_op",
            None => "empty",
        })
        .collect();
    assert_eq!(
        kinds,
        ["exec", "exec", "exec", "exec", "exec", "upload", "download", "retire_approval", "messages_op", "local_tool", "discover_ai_tool", "put_file_to_url", "get_file_from_url", "desktop_mcp_op", "empty"]
    );
    let Some(ReqFrame::Exec(shell)) = &polled.requests[0].frame.as_ref().unwrap().frame else { unreachable!() };
    let message: serde_json::Value = serde_json::from_str(&shell.server_message_json).unwrap();
    assert_eq!(message["shellStreamArgs"]["timeoutBehavior"], "TIMEOUT_BEHAVIOR_BACKGROUND");
    assert_eq!(message["shellStreamArgs"]["requestedSandboxPolicy"]["type"], "TYPE_WORKSPACE_READWRITE");
    assert_eq!(message["shellStreamArgs"]["adminCommandDenylist"][0], "rm -rf");

    // The refusals a device is expected to send, each with the frame kind of its request.
    let text = "This computer's local-exec daemon does not understand that request frame; update the desktop app.";
    let by_kind = |kind: &str| fake.requests().into_iter().find(|r| r.kind == kind).unwrap().request_id;
    let refusals = vec![
        control_frame(&by_kind("exec/other"), json!({"throw": {"id": 5, "error": "No handler found for server message of type writeArgs"}}), Some("unset")),
        control_frame(&by_kind("exec/other"), json!({"streamClose": {"id": 5}}), None),
        pb::GrokBotUserComputerResponseFrame {
            request_id: by_kind("messages_op"),
            frame: Some(RespFrame::MessagesError(pb::GrokBotUserComputerMessagesError { error: text.into(), error_code: None })),
        },
        pb::GrokBotUserComputerResponseFrame {
            request_id: by_kind("local_tool"),
            frame: Some(RespFrame::LocalToolResult(pb::GrokBotUserComputerLocalToolResult {
                status: "failed".into(),
                error: "This computer has no \"display.show\" tool.".into(),
                ..Default::default()
            })),
        },
        pb::GrokBotUserComputerResponseFrame {
            request_id: by_kind("discover_ai_tool"),
            frame: Some(RespFrame::FileError(pb::GrokBotUserComputerFileError { error: text.into() })),
        },
        control_frame(&by_kind("put_file_to_url"), json!({"throw": {"error": text}}), None),
        control_frame(&by_kind("get_file_from_url"), json!({"throw": {"error": text}}), None),
        pb::GrokBotUserComputerResponseFrame {
            request_id: by_kind("desktop_mcp_op"),
            frame: Some(RespFrame::DesktopMcpResult(pb::GrokBotUserComputerDesktopMcpResult {
                result_json: r#"{"kind":"error","error":"Desktop MCP host is not available on this computer."}"#.into(),
            })),
        },
        control_frame(&by_kind("empty"), json!({"throw": {"error": text}}), None),
    ];
    d.submit(refusals).await.unwrap();
    for kind in ["exec/other", "messages_op", "local_tool", "discover_ai_tool", "put_file_to_url", "get_file_from_url", "desktop_mcp_op", "empty"] {
        let r = fake.requests().into_iter().find(|r| r.kind == kind).unwrap();
        assert_eq!((r.state.as_str(), r.outcome.as_deref()), ("done", Some("error")), "{kind}: {r:?}");
        assert!(r.error.is_some(), "{kind}");
    }
    assert_clean(&fake);
    // retire_approval gets no answer and has no record.
    assert!(!fake.requests().iter().any(|r| r.kind == "retire_approval"));
}

#[tokio::test]
async fn client_mistakes_in_submit_are_reported() {
    let fake = start().await;
    let d = computer(&fake).await;
    let id = fake.enqueue("first", EnqueueSpec::read("/sd/a.txt")).unwrap();
    // Answering before polling, with a number where proto3 JSON wants a string, for an unknown
    // request too.
    d.submit(vec![
        client_frame(&id, json!({"id": 1, "readResult": {"success": {"path": "/sd/a.txt", "content": "x", "totalLines": 1, "fileSize": 1}}})),
        client_frame("never-sent", json!({"id": 1, "readResult": {"fileNotFound": {"path": "/x"}}})),
        file_frame(&id, b"x", 0, true),
    ])
    .await
    .unwrap();
    let got = rules(&fake);
    for rule in ["submit/answer-before-delivery", "submit/json-int64", "submit/unknown-request", "submit/frame-kind-mismatch"] {
        assert!(got.contains(&rule.to_owned()), "missing {rule} in {got:?}");
    }
}

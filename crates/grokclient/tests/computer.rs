//! The computer channel against the in-process emulator: registration, Watch, Poll, Submit,
//! every request kind, permissions, cancellation.

mod common;

use common::station::{sha256_hex, ROOT};
use common::{broker_config, eventually, fast_fake, with_background, Parts, Rig, T};
use fakegrok::computer::EnqueueSpec;
use grokclient::computer::{frames, BrokerEvent, BrokerStatus, Decision, Permission};
use grokclient::http::ConnRole;
use serde_json::{json, Value};

fn spec(kind: Value) -> EnqueueSpec {
    serde_json::from_value(kind).expect("valid request spec")
}

#[tokio::test]
async fn registers_connects_and_serves_shell_read_and_ls() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    parts
        .station
        .put("notes/five.txt", b"line1\nline2\nline3\nline4\nline5\n");
    parts.station.put("a.md", b"# hi\n");
    parts.station.put("src/main.rs", b"fn main() {}\n");
    parts.station.put("secret.key", b"k");
    parts.station.put("blob.bin", b"\0\x01\x02");
    parts.station.mkdir("empty");
    let broker = rig.broker(&session, &parts, broker_config());
    assert_eq!(broker.status(), BrokerStatus::Starting);
    with_background(broker.run(), async {
        rig.online().await;
        eventually("status online", T, || (broker.status() == BrokerStatus::Online).then_some(())).await;

        // What the server learnt at start-up.
        let computer = rig.fake.computer("first").unwrap();
        assert_eq!(computer["label"], "MicroStation (no bash: run `help`)");
        assert_eq!(computer["permission"], "always");
        assert_eq!(computer["hello"]["local_root"], ROOT);
        assert_eq!(computer["hello"]["terminals_folder"], format!("{ROOT}/terminals"));
        assert_eq!(computer["hello"]["standing"], "", "server-authoritative credential");
        assert_eq!(computer["hello"]["variant"], "sand");
        assert_eq!(computer["hello"]["capabilities"]["messages_op_generation"], 4);
        assert_eq!(computer["hello"]["capabilities"]["ai_tool_setup"], true);

        // Shell: output, exit status, environment, persistent session.
        let r = rig.ask(EnqueueSpec::shell("echo hello; err warn; exit 3")).await;
        assert_eq!((r.stdout.as_str(), r.stderr.as_str(), r.exit_code), ("hello\n", "warn\n", Some(3)));
        assert_eq!(r.exec_id, Some(1));
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        let r = rig.ask(EnqueueSpec::shell("env; cd notes; pwd")).await;
        assert_eq!(r.stdout, format!("CURSOR_AGENT=1\nSAND_AGENT=1\n{ROOT}/notes\n"));
        assert_eq!(r.exit.as_ref().unwrap()["cwd"], format!("{ROOT}/notes"));
        assert_eq!(r.exec_id, Some(2), "exec ids count up");
        let r = rig.ask(EnqueueSpec::shell("pwd")).await;
        assert_eq!(r.stdout, format!("{ROOT}/notes\n"), "the session keeps its directory");
        let r = rig.ask(spec(json!({"kind": "shell", "command": "pwd", "working_directory": "/station/nope"}))).await;
        assert!(r.stderr.starts_with("working directory /station/nope does not exist on this machine; running in /station instead"));
        let r = rig.ask(EnqueueSpec::shell("frobnicate --now")).await;
        assert_eq!(r.exit_code, Some(127));
        assert!(r.stderr.contains("command not found"));
        // Invalid UTF-8 and split code points are repaired, never split.
        let r = rig.ask(EnqueueSpec::shell("split")).await;
        assert_eq!(r.stdout, "héllo €uro 😀\n");
        assert_eq!(r.stderr, "bad\u{FFFD}byte\n");

        // Read: whole file, ranges, and every failure case.
        let r = rig.ask(EnqueueSpec::read("/station/notes/five.txt")).await;
        let ok = &r.result.as_ref().unwrap()["readResult"]["success"];
        assert_eq!(ok["content"], "line1\nline2\nline3\nline4\nline5\n");
        assert_eq!((ok["path"].as_str(), &ok["totalLines"], &ok["fileSize"]), (Some("/station/notes/five.txt"), &json!(6), &json!("30")));
        assert!(ok.get("truncated").is_none() && ok.get("rangeApplied").is_none());
        let r = rig.ask(spec(json!({"kind": "read", "path": "/station/notes/five.txt", "offset": 2, "limit": 2}))).await;
        let ok = &r.result.as_ref().unwrap()["readResult"]["success"];
        assert_eq!((ok["content"].as_str(), &ok["rangeApplied"]), (Some("line2\nline3"), &json!(true)));
        let r = rig.ask(spec(json!({"kind": "read", "path": "/station/notes/five.txt", "max_chars": 13}))).await;
        let ok = &r.result.as_ref().unwrap()["readResult"]["success"];
        assert_eq!((ok["content"].as_str(), &ok["truncated"]), (Some("line1\nline2\n"), &json!(true)));
        let r = rig.ask(EnqueueSpec::read("/station/missing.txt")).await;
        assert_eq!(r.result.unwrap()["readResult"]["fileNotFound"]["path"], "/station/missing.txt");
        let r = rig.ask(EnqueueSpec::read("/station/notes")).await;
        assert_eq!(r.result.unwrap()["readResult"]["invalidFile"]["reason"], "Path is a directory, not a file");
        let r = rig.ask(EnqueueSpec::read("/station/blob.bin")).await;
        assert_eq!(r.result.unwrap()["readResult"]["invalidFile"]["reason"], "File content is binary data, not text");
        let r = rig.ask(EnqueueSpec::read("/station/secret.key")).await;
        assert_eq!(r.result.unwrap()["readResult"]["permissionDenied"]["path"], "/station/secret.key");
        let r = rig.ask(EnqueueSpec::read("/etc/passwd")).await;
        assert_eq!(r.error.as_deref(), Some("Path is outside the allowed local-exec root and was refused: /etc/passwd"));
        assert_eq!(r.cwd_state.as_deref(), Some("unset"));
        assert!(r.events.iter().any(|e| e["control"]["throw"]["stackTrace"].as_str().is_some_and(|s| s.starts_with("Error: Path is outside"))));

        // Ls: a tree, sorted, without the empty directory.
        let r = rig.ask(EnqueueSpec::ls("/station")).await;
        let root = &r.result.as_ref().unwrap()["lsResult"]["success"]["directoryTreeRoot"];
        assert_eq!(root["absPath"], ROOT);
        assert_eq!(root["childrenWereProcessed"], true);
        let files: Vec<&str> = root["childrenFiles"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect();
        assert_eq!(files, ["a.md", "blob.bin", "secret.key"]);
        let dirs: Vec<&str> = root["childrenDirs"].as_array().unwrap().iter().map(|d| d["absPath"].as_str().unwrap()).collect();
        assert_eq!(dirs, ["/station/notes", "/station/src"]);
        assert_eq!(root["childrenDirs"][1]["childrenFiles"][0]["name"], "main.rs");
        let r = rig.ask(spec(json!({"kind": "ls", "path": "/station", "ignore": ["*.bin", "src"]}))).await;
        let root = &r.result.as_ref().unwrap()["lsResult"]["success"]["directoryTreeRoot"];
        assert_eq!(root["childrenFiles"].as_array().unwrap().len(), 2);
        assert_eq!(root["childrenDirs"].as_array().unwrap().len(), 1);
        let r = rig.ask(EnqueueSpec::ls("/station/nope")).await;
        assert_eq!(r.result.unwrap()["lsResult"]["error"]["error"], "Path does not exist: /station/nope");
        let r = rig.ask(EnqueueSpec::ls("/station/a.md")).await;
        assert_eq!(r.result.unwrap()["lsResult"]["error"]["error"], "Path is not a directory: /station/a.md");
        let r = rig.ask(EnqueueSpec::ls("/")).await;
        assert_eq!(r.error.as_deref(), Some("Path is outside the allowed local-exec root and was refused: /"));

        // Background shell.
        let r = rig.ask(spec(json!({"kind": "background_shell", "command": "make all", "description": "Build"}))).await;
        let ok = &r.result.as_ref().unwrap()["backgroundShellSpawnResult"]["success"];
        assert_eq!((&ok["shellId"], ok["command"].as_str(), &ok["pid"]), (&json!(1000), Some("make all"), &json!(1000)));
        let r = rig.ask(EnqueueSpec::read("/station/terminals/1000.txt")).await;
        assert!(r.result.unwrap()["readResult"]["success"]["content"].as_str().unwrap().contains("command: \"make all\""));
        let r = rig.ask(spec(json!({"kind": "background_shell", "command": "fail now"}))).await;
        assert_eq!(r.result.unwrap()["backgroundShellSpawnResult"]["error"]["error"], "spawn failed: out of job slots");
    })
    .await;

    // Two connections did all of this: the Watch stream and one for every unary call.
    let roles = rig.connector.roles.borrow().clone();
    assert_eq!(roles.iter().filter(|r| **r == ConnRole::Watch).count(), 1);
    assert_eq!(
        roles.iter().filter(|r| **r == ConnRole::Unary).count(),
        1,
        "{roles:?}"
    );
    assert_eq!(roles.len(), 2, "{roles:?}");
    // The UI saw what happened.
    assert_eq!(parts.events.count(|e| *e == BrokerEvent::Connected), 1);
    let said = parts.events.descriptions();
    assert_eq!(said[0], "Run \"echo hello; err warn; exit 3\" in \"\"");
    assert!(said.contains(&"Read \"/station/notes/five.txt\"".to_string()));
    assert!(said.contains(&"List \"/station\"".to_string()));
    let started = parts
        .events
        .count(|e| matches!(e, BrokerEvent::RequestStarted { .. }));
    assert_eq!(
        started,
        parts
            .events
            .count(|e| matches!(e, BrokerEvent::RequestFinished { .. }))
    );
    let computer = rig.fake.computer("first").unwrap();
    assert_eq!(computer["redeliveries"], 0);
    assert_eq!(computer["register_count"], 1);
    rig.assert_clean();
}

#[tokio::test]
async fn heartbeats_keepalives_and_output_batching() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        // A command that runs for a while sends exec heartbeats; requests that wait behind it
        // are kept alive with messages_accepted frames.
        let long = rig
            .fake
            .enqueue(
                "first",
                EnqueueSpec::shell("echo start; sleep 1300; echo end").with_id("long"),
            )
            .unwrap();
        rig.fake
            .wait_request_until(&long, T, |r| r.stdout == "start\n")
            .await
            .expect("output arrives while the command runs");
        let waiting = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("echo later").with_id("waiting"))
            .unwrap();
        let done = rig.fake.wait_request(&long, T).await.unwrap();
        assert_eq!(done.stdout, "start\nend\n");
        assert!(
            done.heartbeats >= 3,
            "heartbeats every 300 ms for 1.3 s, got {}",
            done.heartbeats
        );
        assert_eq!(
            done.keepalives, 0,
            "a running request speaks through its heartbeats"
        );
        let later = rig.fake.wait_request(&waiting, T).await.unwrap();
        assert_eq!(later.stdout, "later\n");
        assert!(
            later.keepalives >= 1,
            "the waiting request was kept alive, got {}",
            later.keepalives
        );

        // A lot of output: pieces of at most 4 kB, in order, nothing lost.
        let r = rig.ask(EnqueueSpec::shell("burst 40 3000")).await;
        assert_eq!(r.stdout.len(), 120_000);
        let want: String = (0..40)
            .flat_map(|i| (0..3000).map(move |j| (b'a' + ((i + j) % 26) as u8) as char))
            .collect();
        assert_eq!(r.stdout, want);
        let biggest = r
            .events
            .iter()
            .filter_map(|e| e["client"]["shellStream"]["stdout"]["data"].as_str())
            .map(str::len)
            .max()
            .unwrap();
        assert!(biggest <= 4096, "piece of {biggest} bytes");
        // Frames were batched: far fewer Submits than frames.
        let submits = rig.fake.log_of("SubmitGrokBot").len();
        assert!(
            submits < r.frames as usize,
            "{submits} submits for {} frames",
            r.frames
        );
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn output_is_capped_per_stream() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let mut cfg = broker_config();
    cfg.max_output_bytes = 10_000;
    cfg.output_piece = 1000;
    cfg.outbox_bytes = 4000;
    let broker = rig.broker(&session, &parts, cfg);
    with_background(broker.run(), async {
        rig.online().await;
        let r = rig.ask(EnqueueSpec::shell("burst 30 700; err done")).await;
        assert_eq!(r.stdout.len(), 10_000, "the rest is dropped");
        assert_eq!(r.stderr, "done\n", "the other stream has its own budget");
        assert_eq!(r.exit_code, Some(0));
        eventually("the outbox drains", T, || {
            (broker.outbox_bytes() == 0).then_some(())
        })
        .await;
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn timeouts_and_backgrounding() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        let r = rig.ask(spec(json!({"kind": "shell", "command": "sleep 5000", "timeout_ms": 150}))).await;
        let exit = r.exit.unwrap();
        assert_eq!((&exit["code"], &exit["aborted"], &exit["abortReason"]), (&json!(4294967295u32), &json!(true), &json!("SHELL_ABORT_REASON_TIMEOUT")));
        let r = rig.ask(spec(json!({"kind": "shell", "command": "sleep 5000", "timeout_ms": 150, "timeout_behavior": "background"}))).await;
        let bg = &r.result.as_ref().unwrap()["backgrounded"];
        assert_eq!((&bg["shellId"], bg["command"].as_str(), bg["reason"].as_str()), (&json!(1000), Some("sleep 5000"), Some("SHELL_BACKGROUND_REASON_TIMEOUT")));
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        let r = rig.ask(spec(json!({"kind": "shell", "command": "sleep 5000", "hard_timeout_ms": 120}))).await;
        assert_eq!(r.exit.unwrap()["abortReason"], "SHELL_ABORT_REASON_TIMEOUT");
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn cancel_waiting_running_and_stubborn_requests() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        let nap = rig
            .fake
            .enqueue(
                "first",
                EnqueueSpec::shell("echo zzz; sleep 20000").with_id("nap"),
            )
            .unwrap();
        rig.fake
            .wait_request_until(&nap, T, |r| r.stdout == "zzz\n")
            .await
            .unwrap();
        // Waiting behind it: a shell, an upload and a download.
        let queued = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("echo never").with_id("queued"))
            .unwrap();
        let up = rig
            .fake
            .enqueue(
                "first",
                EnqueueSpec::upload("up.txt", b"data").with_id("up"),
            )
            .unwrap();
        let down = rig
            .fake
            .enqueue("first", EnqueueSpec::download("nothing").with_id("down"))
            .unwrap();
        eventually("three requests waiting", T, || {
            (broker.pending_requests() == 4).then_some(())
        })
        .await;
        for id in [&queued, &up, &down] {
            rig.fake.enqueue("first", EnqueueSpec::cancel(id)).unwrap();
        }
        let r = rig.fake.wait_request(&queued, T).await.unwrap();
        assert_eq!(r.error.as_deref(), Some(frames::CANCELLED_BEFORE_START));
        assert!(
            r.events
                .iter()
                .any(|e| e["control"]["throw"].get("id").is_none()),
            "a refusal before an exec id exists has id 0"
        );
        for id in [&up, &down] {
            assert_eq!(
                rig.fake.wait_request(id, T).await.unwrap().error.as_deref(),
                Some(frames::CANCELLED_BEFORE_START)
            );
        }
        assert!(
            parts.station.get("up.txt").is_none(),
            "the staged upload was discarded"
        );
        assert_eq!(parts.station.uploads.get(), (1, 0, 1));
        assert!(!parts
            .station
            .commands
            .borrow()
            .iter()
            .any(|c| c.contains("never")));

        // The running one is aborted and reports it.
        rig.fake
            .enqueue("first", EnqueueSpec::cancel(&nap))
            .unwrap();
        let r = rig.fake.wait_request(&nap, T).await.unwrap();
        let exit = r.exit.unwrap();
        assert_eq!(
            (&exit["code"], &exit["aborted"], &exit["abortReason"]),
            (
                &json!(4294967295u32),
                &json!(true),
                &json!("SHELL_ABORT_REASON_USER_ABORT")
            )
        );
        assert_eq!(parts.station.cancel_count.get(), 1);
        // Cancelling something finished or unknown does nothing.
        rig.fake
            .enqueue("first", EnqueueSpec::cancel(&nap))
            .unwrap();
        rig.fake
            .enqueue("first", EnqueueSpec::cancel("no-such-request"))
            .unwrap();

        // A command that ignores the cancellation is dropped after the grace period.
        parts.station.stubborn.set(true);
        let deaf = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("sleep 20000").with_id("deaf"))
            .unwrap();
        rig.fake
            .wait_request_until(&deaf, T, |r| r.state == "answering")
            .await
            .unwrap();
        rig.fake
            .enqueue("first", EnqueueSpec::cancel(&deaf))
            .unwrap();
        let r = rig.fake.wait_request(&deaf, T).await.unwrap();
        assert_eq!(r.exit.unwrap()["aborted"], true);
        // And the station serves again.
        parts.station.stubborn.set(false);
        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo alive")).await.stdout,
            "alive\n"
        );
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn busy_when_the_queue_is_full_and_duplicates_are_ignored() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let mut cfg = broker_config();
    cfg.max_waiting = 2;
    let broker = rig.broker(&session, &parts, cfg);
    with_background(broker.run(), async {
        rig.online().await;
        let nap = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("sleep 600").with_id("nap"))
            .unwrap();
        rig.fake
            .wait_request_until(&nap, T, |r| r.state != "queued")
            .await
            .unwrap();
        let a = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("echo a").with_id("a"))
            .unwrap();
        let b = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("echo b").with_id("b"))
            .unwrap();
        eventually("two waiting", T, || {
            (broker.pending_requests() == 3).then_some(())
        })
        .await;
        let c = rig
            .fake
            .enqueue("first", EnqueueSpec::shell("echo c").with_id("c"))
            .unwrap();
        let big = rig
            .fake
            .enqueue(
                "first",
                EnqueueSpec::upload("big.bin", &vec![7u8; 50_000]).with_id("big"),
            )
            .unwrap();
        assert_eq!(
            rig.fake.wait_request(&c, T).await.unwrap().error.as_deref(),
            Some(frames::BUSY)
        );
        assert_eq!(
            rig.fake
                .wait_request(&big, T)
                .await
                .unwrap()
                .error
                .as_deref(),
            Some(frames::BUSY)
        );
        assert_eq!(
            parts.station.uploads.get().0,
            0,
            "the upload was drained, not stored"
        );
        assert_eq!(rig.fake.wait_request(&a, T).await.unwrap().stdout, "a\n");
        assert_eq!(rig.fake.wait_request(&b, T).await.unwrap().stdout, "b\n");
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn server_authoritative_permission() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    parts.station.put("f.txt", b"x");
    // Even a local "never" is irrelevant: the server decides, frame by frame.
    let mut cfg = broker_config();
    cfg.permission = Permission::Never;
    let broker = rig.broker(&session, &parts, cfg);
    with_background(broker.run(), async {
        rig.online().await;
        assert_eq!(rig.fake.computer("first").unwrap()["permission"], "never");
        for request in [
            EnqueueSpec::shell("echo no"),
            EnqueueSpec::read("/station/f.txt"),
            EnqueueSpec::ls("/station"),
        ] {
            let r = rig.ask(request.authorized(false, false)).await;
            assert_eq!(r.error.as_deref(), Some(frames::NOT_APPROVED));
            assert!(r.cwd_state.is_none());
        }
        for request in [
            EnqueueSpec::upload("new.txt", b"data"),
            EnqueueSpec::download("f.txt"),
        ] {
            let r = rig.ask(request.authorized(false, false)).await;
            assert_eq!(r.error.as_deref(), Some(frames::NOT_APPROVED));
            assert!(r.events.iter().any(|e| e.get("file_error").is_some()));
        }
        assert!(
            parts.station.get("new.txt").is_none(),
            "the unapproved upload was staged and thrown away"
        );
        assert_eq!(parts.station.uploads.get(), (1, 0, 1));
        assert!(parts.station.commands.borrow().is_empty());
        assert!(
            parts.prompt.asked.borrow().is_empty(),
            "the user is asked in the app, not on the computer"
        );

        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo yes").authorized(false, true))
                .await
                .stdout,
            "yes\n"
        );
        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo standing").authorized(true, false))
                .await
                .stdout,
            "standing\n"
        );
        let r = rig
            .ask(EnqueueSpec::upload("new.txt", b"data").authorized(false, true))
            .await;
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        assert_eq!(
            parts.station.get("new.txt").unwrap().data.as_deref(),
            Some(&b"data"[..])
        );
        // An exec case without a handler still goes through the gate first.
        let r = rig
            .ask(
                spec(json!({"kind": "exec", "server_message": {"writeArgs": {"path": "x"}}}))
                    .authorized(false, false),
            )
            .await;
        assert_eq!(r.error.as_deref(), Some(frames::NOT_APPROVED));
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn local_permission_modes_and_the_prompt() {
    let rig =
        Rig::start(json!({"heartbeat_interval_ms": 200, "server_authoritative": false})).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    parts.station.put("f.txt", b"x");
    let mut cfg = broker_config();
    cfg.permission = Permission::Never;
    cfg.prompt_timeout = embassy_time::Duration::from_millis(250);
    let broker = rig.broker(&session, &parts, cfg);
    with_background(broker.run(), async {
        rig.online().await;
        let hello = |field: &str| rig.fake.computer("first").unwrap()["hello"][field].clone();
        assert_eq!(hello("standing"), "never");
        assert_eq!(hello("server_authoritative"), false);

        // never: everything is refused with the "turned off" text, whatever the server says.
        let r = rig
            .ask(EnqueueSpec::shell("echo no").authorized(true, true))
            .await;
        assert_eq!(r.error.as_deref(), Some(frames::TURNED_OFF));
        let r = rig.ask(EnqueueSpec::upload("u.txt", b"data")).await;
        assert_eq!(r.error.as_deref(), Some(frames::TURNED_OFF));
        assert_eq!(parts.station.uploads.get().0, 0, "nothing was even staged");
        let r = rig.ask(EnqueueSpec::download("f.txt")).await;
        assert_eq!(r.error.as_deref(), Some(frames::TURNED_OFF));

        // ask: the prompt decides. The new mode travels in a new hello.
        broker.set_permission(Permission::Ask);
        eventually("hello with standing ask", T, || {
            (hello("standing") == "ask").then_some(())
        })
        .await;
        rig.online().await;
        parts.prompt.answer.set(Decision::Deny);
        let r = rig.ask(EnqueueSpec::shell("echo denied")).await;
        assert_eq!(r.error.as_deref(), Some(frames::NOT_APPROVED));
        assert_eq!(
            parts.prompt.asked.borrow().last().unwrap(),
            "Run \"echo denied\" in \"\""
        );
        parts.prompt.answer.set(Decision::AllowOnce);
        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo once")).await.stdout,
            "once\n"
        );
        let r = rig.ask(EnqueueSpec::upload("u.txt", b"data")).await;
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        assert_eq!(
            parts.prompt.asked.borrow().last().unwrap(),
            "Write \"u.txt\" (4 B)"
        );
        assert_eq!(rig.ask(EnqueueSpec::download("f.txt")).await.file, b"x");
        assert_eq!(
            parts.prompt.asked.borrow().last().unwrap(),
            "Read \"f.txt\""
        );
        // An exec case nobody can describe is refused without asking.
        let asked = parts.prompt.asked.borrow().len();
        let r = rig
            .ask(spec(
                json!({"kind": "exec", "server_message": {"writeArgs": {"path": "x"}}}),
            ))
            .await;
        assert_eq!(r.error.as_deref(), Some(frames::NOT_APPROVED));
        assert_eq!(parts.prompt.asked.borrow().len(), asked);

        // No answer within the timeout counts as "deny"; the request is kept alive meanwhile.
        parts.prompt.delay_ms.set(3_600_000);
        let r = rig.ask(EnqueueSpec::shell("echo unanswered")).await;
        assert_eq!(r.error.as_deref(), Some(frames::NOT_APPROVED));
        // A cancel during the prompt closes the request as cancelled, not refused.
        let id = rig
            .fake
            .enqueue(
                "first",
                EnqueueSpec::shell("echo prompt").with_id("prompted"),
            )
            .unwrap();
        eventually("prompt shown", T, || {
            parts
                .prompt
                .asked
                .borrow()
                .last()
                .is_some_and(|d| d.contains("echo prompt"))
                .then_some(())
        })
        .await;
        rig.fake.enqueue("first", EnqueueSpec::cancel(&id)).unwrap();
        let r = rig.fake.wait_request(&id, T).await.unwrap();
        assert_eq!(r.error, None);
        assert!(r
            .events
            .iter()
            .any(|e| e["control"].get("streamClose").is_some()));
        let id = rig
            .fake
            .enqueue(
                "first",
                EnqueueSpec::download("f.txt").with_id("prompted-file"),
            )
            .unwrap();
        eventually("prompt shown", T, || {
            parts
                .prompt
                .asked
                .borrow()
                .last()
                .is_some_and(|d| d.contains("f.txt"))
                .then_some(())
        })
        .await;
        rig.fake.enqueue("first", EnqueueSpec::cancel(&id)).unwrap();
        assert_eq!(
            rig.fake
                .wait_request(&id, T)
                .await
                .unwrap()
                .error
                .as_deref(),
            Some(frames::CONTEXT_CANCELED)
        );

        // "Always" from the prompt: standing changes, the stream is replaced, nobody is asked again.
        parts.prompt.delay_ms.set(0);
        parts.prompt.answer.set(Decision::AllowAlways);
        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo first")).await.stdout,
            "first\n"
        );
        assert_eq!(broker.permission(), Permission::Always);
        eventually("hello with standing always", T, || {
            (hello("standing") == "always").then_some(())
        })
        .await;
        rig.online().await;
        let asked = parts.prompt.asked.borrow().len();
        assert_eq!(
            rig.ask(EnqueueSpec::shell("echo second")).await.stdout,
            "second\n"
        );
        assert_eq!(parts.prompt.asked.borrow().len(), asked);
        assert_eq!(
            parts
                .events
                .count(|e| *e == BrokerEvent::PermissionChanged(Permission::Always)),
            1
        );
        eventually("permission pushed", T, || {
            (rig.fake.computer("first").unwrap()["permission"] == "always").then_some(())
        })
        .await;
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn unsupported_requests_are_refused_in_the_right_form() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let broker = rig.broker(&session, &parts, broker_config());
    with_background(broker.run(), async {
        rig.online().await;
        // Exec cases without a handler: a throw without stack trace, then also a streamClose.
        let r = rig.ask(spec(json!({"kind": "exec", "server_message": {"writeArgs": {"path": "x", "fileText": "y"}}}))).await;
        assert_eq!(r.error.as_deref(), Some("No handler found for server message of type writeArgs"));
        assert_eq!(r.cwd_state.as_deref(), Some("unset"));
        let controls: Vec<&Value> = r.events.iter().filter_map(|e| e.get("control")).collect();
        assert_eq!(controls.len(), 2);
        assert!(controls[0]["throw"].get("stackTrace").is_none());
        assert_eq!(controls[0]["throw"]["id"], controls[1]["streamClose"]["id"]);
        let r = rig.ask(spec(json!({"kind": "exec", "server_message": {"grep_args": {}}}))).await;
        assert_eq!(r.error.as_deref(), Some("No handler found for server message of type grepArgs"));
        let r = rig.ask(spec(json!({"kind": "exec", "server_message": {"brandNewArgs": {}}}))).await;
        assert_eq!(r.error.as_deref(), Some("No handler found for server message of type undefined"));
        let r = rig.ask(spec(json!({"kind": "exec", "server_message": "this is not json"}))).await;
        assert!(r.error.as_deref().unwrap().starts_with("The exec request could not be parsed"));
        let r = rig.ask(spec(json!({"kind": "exec", "server_message": {"shellStreamArgs": {"command": "x".repeat(20_000)}}}))).await;
        assert!(r.error.as_deref().unwrap().starts_with("The request is larger than this device accepts"));

        // A sandbox that cannot be provided is never replaced by an unsandboxed run.
        let r = rig.ask(spec(json!({"kind": "shell", "command": "echo x", "sandbox": "workspace_readonly"}))).await;
        let unsupported = &r.result.as_ref().unwrap()["sandboxUnsupported"];
        assert_eq!((unsupported["reason"].as_str(), &unsupported["isReadonly"]), (Some("Sandbox binary path was not configured"), &json!(true)));
        let r = rig.ask(spec(json!({"kind": "shell", "command": "echo x", "admin_command_denylist": ["rm"]}))).await;
        assert!(r.result.as_ref().unwrap()["rejected"]["reason"].as_str().unwrap().contains("denylist"));
        assert!(parts.station.commands.borrow().is_empty());

        let r = rig.ask(spec(json!({"kind": "local_tool", "tool_id": "screenshot"}))).await;
        assert_eq!(r.error.as_deref(), Some("This computer has no \"screenshot\" tool."));
        let r = rig.ask(spec(json!({"kind": "messages_op", "op_json": "{\"kind\":\"check-permissions\"}"}))).await;
        assert_eq!(r.error.as_deref(), Some(frames::MESSAGES_OFF));
        let r = rig.ask(spec(json!({"kind": "messages_op", "op_json": "{\"kind\":\"send\",\"text\":\"hi\",\"to\":\"x\"}"}))).await;
        assert!(r.events.iter().any(|e| e["messages_consent_result"]["verdict"] == 2), "{:?}", r.events);
        let r = rig.ask(spec(json!({"kind": "messages_op", "op_json": "{\"kind\":\"teleport\"}"}))).await;
        assert_eq!(r.error.as_deref(), Some(frames::UNKNOWN_FRAME));
        let r = rig.ask(spec(json!({"kind": "desktop_mcp_op"}))).await;
        assert_eq!(r.error.as_deref(), Some(frames::NO_MCP_HOST));
        let r = rig.ask(spec(json!({"kind": "desktop_mcp_op", "op_json": "{\"kind\":\"nonsense\"}"}))).await;
        assert_eq!(r.error.as_deref(), Some(frames::UNKNOWN_FRAME));
        let r = rig.ask(spec(json!({"kind": "discover_ai_tool", "source": "codex"}))).await;
        assert!(r.error.is_some() && r.events.iter().any(|e| e.get("file_error").is_some()));
        let r = rig.ask(spec(json!({"kind": "discover_ai_tool", "source": "something_else"}))).await;
        assert_eq!(r.error.as_deref(), Some(frames::UNKNOWN_FRAME));
        for kind in [json!({"kind": "put_file_to_url", "path": "a", "url": "https://example.invalid/a"}), json!({"kind": "get_file_from_url", "path": "a", "url": "https://example.invalid/a"}), json!({"kind": "empty"})] {
            let r = rig.ask(spec(kind)).await;
            assert_eq!(r.error.as_deref(), Some(frames::UNKNOWN_FRAME));
            assert!(r.events.iter().any(|e| e["control"].get("throw").is_some()));
        }
        // retire_approval needs no answer and does not disturb anything.
        rig.fake.enqueue("first", spec(json!({"kind": "retire_approval", "approval": "ap-1"}))).unwrap();
        assert_eq!(rig.ask(EnqueueSpec::shell("echo still here")).await.stdout, "still here\n");
    })
    .await;
    rig.assert_clean();
}

#[tokio::test]
async fn uploads_and_downloads() {
    let rig = Rig::start(fast_fake()).await;
    let session = rig.signed_in().await;
    let parts = Parts::default();
    let mut cfg = broker_config();
    cfg.max_upload_bytes = 300_000;
    cfg.max_download_bytes = 400_000;
    cfg.download_chunk = 16_384;
    let broker = rig.broker(&session, &parts, cfg);
    with_background(broker.run(), async {
        rig.online().await;
        // Upload: a small text, an empty file, a nested path, binary data.
        let r = rig.ask(spec(json!({"kind": "upload", "path": "hello.txt", "text": "hello station\n"}))).await;
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        assert_eq!(r.events.last().unwrap()["file"], json!({"seq": 0, "last": true, "bytes": 0}));
        assert_eq!(parts.station.get("hello.txt").unwrap().data.as_deref(), Some(&b"hello station\n"[..]));
        let r = rig.ask(EnqueueSpec::upload("deep/er/empty.bin", b"")).await;
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        assert_eq!(parts.station.get("deep/er/empty.bin").unwrap().len, 0);
        let r = rig.ask(spec(json!({"kind": "upload", "path": "data/random.bin", "generate": {"size": 250_000, "seed": 9}}))).await;
        assert_eq!(r.outcome.as_deref(), Some("ok"));
        let stored = parts.station.get("data/random.bin").unwrap();
        assert_eq!((stored.len, Some(&stored.sha256)), (250_000, r.upload_sha256.as_ref()));
        assert!(parts.events.count(|e| matches!(e, BrokerEvent::UploadProgress { received: 250_000, total: 250_000, .. })) == 1);

        // Refused uploads: too large (drained, never stored), outside the root, disk full.
        let before = parts.station.uploads.get().0;
        let r = rig.ask(spec(json!({"kind": "upload", "path": "huge.bin", "generate": {"size": 300_001}}))).await;
        assert_eq!(r.error.as_deref(), Some("This device accepts files up to 292.9 KiB; this one is 292.9 KiB. Send a smaller file, or split it into parts."));
        assert_eq!(parts.station.uploads.get().0, before);
        let r = rig.ask(EnqueueSpec::upload("/etc/evil", b"x")).await;
        assert_eq!(r.error.as_deref(), Some("Path is outside the allowed local-exec root and was refused: /etc/evil"));
        parts.station.disk_limit.set(10_000);
        let r = rig.ask(spec(json!({"kind": "upload", "path": "full.bin", "generate": {"size": 100_000}}))).await;
        assert_eq!(r.error.as_deref(), Some("No space left on device"));
        assert!(parts.station.get("full.bin").is_none());
        parts.station.disk_limit.set(u64::MAX);

        // Download: small, exactly one chunk, many chunks with and without a known size.
        let r = rig.ask(EnqueueSpec::download("hello.txt")).await;
        assert_eq!((r.file.as_slice(), r.file_chunks), (&b"hello station\n"[..], 1));
        let r = rig.ask(EnqueueSpec::download("deep/er/empty.bin")).await;
        assert_eq!((r.file.len(), r.file_chunks, r.outcome.as_deref()), (0, 1, Some("ok")));
        let exact = vec![5u8; 16_384];
        parts.station.put("exact.bin", &exact);
        let r = rig.ask(EnqueueSpec::download("exact.bin")).await;
        assert_eq!((r.file.len(), r.file_chunks), (16_384, 1), "a known size needs no trailing empty chunk");
        for (path, size) in [("gen:100000", 100_000usize), ("gen:100000:unsized", 100_000), ("gen:32768:unsized", 32_768)] {
            let r = rig.ask(EnqueueSpec::download(path)).await;
            assert_eq!(r.file.len(), size, "{path}");
            assert_eq!(r.file_sha256.as_deref(), Some(sha256_hex(&fakegrok::computer::generate_bytes(size, 1)).as_str()), "{path}");
            assert_eq!(r.file_chunks as usize, size.div_ceil(16_384), "{path}: read-ahead finds the end without an empty chunk");
        }
        assert!(parts.events.count(|e| matches!(e, BrokerEvent::DownloadProgress { sent: 100_000, .. })) == 2);

        // Refused downloads.
        let r = rig.ask(EnqueueSpec::download("nothing-here")).await;
        assert_eq!(r.error.as_deref(), Some("No such file or directory: nothing-here"));
        let r = rig.ask(EnqueueSpec::download("../../etc/passwd")).await;
        assert_eq!(r.error.as_deref(), Some("Path is outside the allowed local-exec root and was refused: ../../etc/passwd"));
        let r = rig.ask(EnqueueSpec::download("gen:400001")).await;
        assert!(r.error.as_deref().unwrap().starts_with("File is 390.6 KiB, which exceeds this device's 390.6 KiB limit"), "{:?}", r.error);
        let r = rig.ask(EnqueueSpec::download("gen:500000:unsized")).await;
        assert!(r.error.as_deref().unwrap().starts_with("The file grew beyond"), "{:?}", r.error);
        let r = rig.ask(EnqueueSpec::download("fail:40000")).await;
        assert_eq!(r.error.as_deref(), Some("Input/output error"));

        // A download is cancelled between chunks.
        let id = rig.fake.enqueue("first", EnqueueSpec::download("gen:390000").with_id("slow-copy")).unwrap();
        rig.fake.wait_request_until(&id, T, |r| r.file_chunks >= 1).await.unwrap();
        rig.fake.enqueue("first", EnqueueSpec::cancel(&id)).unwrap();
        let r = rig.fake.wait_request(&id, T).await.unwrap();
        assert!(r.error.as_deref() == Some(frames::CONTEXT_CANCELED) || r.outcome.as_deref() == Some("ok"), "{:?}", r.error);
    })
    .await;
    rig.assert_clean();
}

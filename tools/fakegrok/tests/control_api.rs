//! The control API over HTTP, the `fakegrok ctl` command-line client, and the simulated
//! computer they drive.

mod common;

use std::process::{Command, Output};

use common::*;
use fakegrok::sim::{SimComputer, Transport};
use fakegrok::Fake;
use serde_json::{json, Value};

struct Control {
    transport: Transport,
}

impl Control {
    fn new(fake: &Fake) -> Self {
        Self { transport: Transport::new(&fake.urls().control, None).unwrap() }
    }

    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let headers = vec![("content-type".to_owned(), "application/json".to_owned())];
        let reply = self.transport.send(method, &format!("/control/{path}"), &headers, body.map(|b| b.to_string().into_bytes()).unwrap_or_default()).await.unwrap();
        (reply.status, reply.json())
    }

    async fn get(&self, path: &str) -> Value {
        let (status, v) = self.call("GET", path, None).await;
        assert_eq!(status, 200, "GET {path}: {v}");
        v
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, v) = self.call("POST", path, Some(body)).await;
        assert_eq!(status, 200, "POST {path}: {v}");
        v
    }
}

/// A simulated station that is logged in, registered and serving requests.
async fn serving(fake: &Fake) -> (std::sync::Arc<SimComputer>, tokio::task::JoinHandle<()>) {
    let device = computer(fake).await;
    let computer = std::sync::Arc::new(SimComputer::new(device, "MicroStation"));
    computer.files.lock().unwrap().insert("/sd/notes.txt".into(), b"line1\nline2\n".to_vec());
    let runner = computer.clone();
    let task = tokio::spawn(async move { runner.run().await });
    fake.wait_online("first", T).await.unwrap();
    (computer, task)
}

#[tokio::test]
async fn control_api_over_http() {
    let fake = start().await;
    let c = Control::new(&fake);

    let info = c.get("info").await;
    assert_eq!(info["urls"]["api"], fake.urls().api.as_str());
    assert_eq!(info["config"]["server_authoritative"], true);
    let (status, pem) = {
        let reply = c.transport.send("GET", "/control/ca.pem", &[], Vec::new()).await.unwrap();
        (reply.status, String::from_utf8_lossy(&reply.body).into_owned())
    };
    assert_eq!((status, pem.as_str()), (200, fake.ca_pem()));
    assert_eq!(c.transport.send("GET", "/control/ca.der", &[], Vec::new()).await.unwrap().body.as_ref(), fake.ca_der());

    // Configuration.
    assert_eq!(c.post("config", json!({"heartbeat_interval_ms": 250, "checksum": "strict"})).await["checksum"], "strict");
    assert_eq!(fake.config().heartbeat_interval_ms, 250);
    let (status, err) = c.call("POST", "config", Some(json!({"no_such_field": 1}))).await;
    assert_eq!(status, 400);
    assert!(err["error"].as_str().unwrap().contains("unknown config field"));

    // A login is approved by its short code.
    let mut d = device(&fake);
    let pending = d.start_login().await.unwrap();
    let logins = c.get("logins?wait_ms=2000").await;
    assert_eq!((logins[0]["short_code"].as_str(), logins[0]["state"].as_str()), (Some(pending.short_code.as_str()), Some("pending")));
    assert_eq!(c.call("POST", "logins/approve", Some(json!({"short_code": "NOPE-0000"}))).await.0, 404);
    assert_eq!(c.post("logins/approve", json!({"shortCode": pending.short_code})).await["approved"][0], pending.uuid.as_str());
    assert_eq!(d.poll_login(&pending).await.unwrap(), fakegrok::sim::PollResult::Done);
    assert_eq!(c.get("sessions").await.as_array().unwrap().len(), 1);
    assert!(c.get("sessions").await[0].get("refresh_token").is_none(), "tokens are not exposed");

    // A computer comes up and serves requests queued over HTTP.
    d.register("MicroStation", "always").await.unwrap();
    d.issue_credential().await.unwrap();
    let sim = std::sync::Arc::new(SimComputer::new(d, "MicroStation"));
    let runner = sim.clone();
    tokio::spawn(async move { runner.run().await });
    let machine = c.get("computers/first?wait_ms=5000").await;
    assert_eq!((machine["online"].as_bool(), machine["label"].as_str()), (Some(true), Some("MicroStation")));
    assert_eq!(c.get("computers").await.as_array().unwrap().len(), 1);

    let queued = c.post("computers/first/requests", json!({"kind": "shell", "command": "echo hello station"})).await;
    let id = queued["request_id"].as_str().unwrap();
    let result = c.get(&format!("requests/{id}?wait_ms=5000")).await;
    assert_eq!((result["state"].as_str(), result["stdout"].as_str(), result["exit_code"].as_i64()), (Some("done"), Some("hello station\n"), Some(0)));
    assert_eq!(result["events"].as_array().unwrap().len(), 4, "start, stdout, exit, streamClose");
    assert!(c.get(&format!("requests/{id}?events=0")).await.get("events").is_none());

    let up = c.post("computers/first/requests", json!({"kind": "upload", "path": "data.bin", "generate": {"size": 40000, "seed": 3}})).await;
    assert_eq!(c.get(&format!("requests/{}?wait_ms=5000", up["request_id"].as_str().unwrap())).await["outcome"], "ok");
    let down = c.post("computers/first/requests", json!({"kind": "download", "path": "data.bin"})).await;
    let down_id = down["request_id"].as_str().unwrap();
    let record = c.get(&format!("requests/{down_id}?wait_ms=5000")).await;
    assert_eq!((record["file_bytes"].as_u64(), record["file_chunks"].as_u64()), (Some(40000), Some(3)), "16 kB chunks");
    let file = c.transport.send("GET", &format!("/control/requests/{down_id}/file"), &[], Vec::new()).await.unwrap();
    assert_eq!(file.body.as_ref(), fakegrok::computer::generate_bytes(40000, 3).as_slice());
    assert_eq!(c.get("requests").await.as_array().unwrap().len(), 3);
    assert_eq!(c.call("GET", "requests/nope", None).await.0, 404);
    assert_eq!(c.call("POST", "computers/first/requests", Some(json!({"kind": "teleport"}))).await.0, 400);

    // Faults, violations, the log.
    let fault = c.post("faults", json!({"target": "GetMe", "times": 1, "action": "connect", "code": "unavailable"})).await;
    assert!(fault["id"].as_u64().unwrap() > 0);
    assert_eq!(c.get("faults").await["rules"].as_array().unwrap().len(), 1);
    c.post("faults/net", json!({"write_chunk": 9})).await;
    assert_eq!(c.get("faults").await["net"]["write_chunk"], 9);
    assert_eq!(c.call("DELETE", "faults", None).await.0, 200);
    assert_eq!(c.get("faults").await, json!({"rules": [], "net": {"write_chunk": 0, "tcp_chunk": 0, "chunk_delay_ms": 0}}));
    assert_eq!(c.get("violations").await, json!([]));
    let log = c.get("log?path=SubmitGrokBot&headers=0").await;
    assert!(log.as_array().unwrap().len() >= 5);
    assert!(log[0].get("headers").is_none() && log[0]["status"] == 200);
    assert!(c.get("log").await.as_array().unwrap().iter().all(|e| e["listener"] != "control"));

    // Chats, speech and voice scripting.
    assert_eq!(c.get("chats/agents").await.as_array().unwrap().len(), 3);
    c.post("chats/script", json!({"agent_id": "bot_main_0001", "text": "scripted"})).await;
    assert_eq!(c.get("chats/agents").await[0]["scripted_replies"], 1);
    c.post("chats/say", json!({"agent_id": "bot_main_0001", "text": "ping from the bot"})).await;
    fake.inner.wait_for(T, |st| (st.chats.agents[0].agent.agent_id == "bot_main_0001" && fake_rows(st) == 4).then_some(())).await.expect("the bot wrote");
    let transcript = c.get("chats/transcript?agent_id=bot_main_0001").await;
    assert_eq!(transcript["rows"][3]["body"]["message"]["content"], "ping from the bot");
    assert_eq!(c.post("stt/script", json!({"results": [{"text": "one"}, {"text": "two"}]})).await["scripted"], 2);
    assert_eq!(c.post("voice/script", json!({"turns": [{"reply_transcript": "hi"}]})).await["scripted"], 1);
    assert_eq!(c.post("voice/refuse", json!({"mint": ["not_configured"]})).await["mint"], 1);
    assert_eq!(c.get("audio").await, json!([]));
    assert_eq!(c.call("GET", "audio/last.wav", None).await.0, 404);
    assert_eq!(c.get("voice/calls").await, json!([]));
    assert_eq!(c.get("voice/records").await, json!([]));

    // Live state, presence and the roster seed.
    assert_eq!(c.post("chats/live", json!({"agent_id": "bot_main_0001", "is_running": true, "activity_kind": "tool"})).await["set"], true);
    assert_eq!(c.get("chats/agents").await[0]["is_running"], true);
    let (status, _) = c.call("POST", "chats/live", Some(json!({"agent_id": "nope"}))).await;
    assert_eq!(status, 404);
    assert_eq!(c.get("chats/presence").await, json!([]));
    assert_eq!(c.get("chats/resolutions").await, json!([]));
    let seeded = c
        .post("chats/seed", json!({"reset": true, "agents": [{"agent_id": "bot_seeded", "name": "Seeded", "title": "t", "unread_count": 2, "last_message_preview": "hello"}]}))
        .await;
    assert_eq!(seeded["seeded"], 1);
    let agents = c.get("chats/agents").await;
    assert_eq!((agents.as_array().unwrap().len(), agents[0]["agent_id"].as_str(), agents[0]["unread_count"].as_u64()), (1, Some("bot_seeded"), Some(2)));
    let (status, _) = c.call("POST", "chats/seed", Some(json!({"agents": [{"name": "no id"}]}))).await;
    assert_eq!(status, 400);

    // The desktop's feature gates: one RPC with the Connect JSON codec.
    let api = Transport::new(&fake.urls().api, Some(fake.ca_der())).unwrap();
    let headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    let reply = api.send("POST", fakegrok::statsig::BOOTSTRAP_STATSIG, &headers, b"{}".to_vec()).await.unwrap();
    assert_eq!(reply.status, 200);
    let config: Value = serde_json::from_str(reply.json()["config"].as_str().unwrap()).unwrap();
    assert_eq!(config["feature_gates"]["sand_voice_call"]["value"], true);

    // Session and computer administration.
    assert_eq!(c.post("watch/drop", json!({"how": "clean"})).await["streams"], 1);
    assert_eq!(c.post("computers/first/permission", json!({"mode": "ask"})).await["permission"], "ask");
    assert_eq!(c.post("sessions/expire-access", json!({})).await["sessions"], 1);
    assert_eq!(c.post("computers/first/remove", json!({})).await["removed"], true);
    assert_eq!(c.call("GET", "no/such/route", None).await.0, 404);
}

fn fake_rows(st: &fakegrok::state::State) -> usize {
    st.chats.chats.get(&("bot_main_0001".to_owned(), String::new())).map_or(0, |c| c.rows.len())
}

fn ctl(fake: &Fake, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fakegrok")).arg("ctl").arg("--control").arg(fake.urls().control).args(args).output().expect("fakegrok ctl runs")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn ctl_drives_a_scripted_session() {
    let fake = std::sync::Arc::new(start().await);
    let (sim, _task) = serving(&fake).await;
    let run = |args: Vec<&'static str>| {
        let fake = fake.clone();
        async move { tokio::task::spawn_blocking(move || ctl(&fake, &args)).await.unwrap() }
    };

    let online = run(vec!["wait-online", "--timeout-ms", "5000"]).await;
    assert_eq!(stdout(&online).trim(), sim.device.machine_id);

    // exec prints the command's output and exits with its exit code.
    let out = run(vec!["exec", "--", "echo", "hello", "from", "ctl"]).await;
    assert_eq!((stdout(&out).as_str(), out.status.code()), ("hello from ctl\n", Some(0)));
    let out = run(vec!["exec", "--", "exit", "7"]).await;
    assert_eq!(out.status.code(), Some(7));
    let out = run(vec!["exec", "--", "bash", "-c", "true"]).await;
    assert_eq!(out.status.code(), Some(127));
    assert!(String::from_utf8_lossy(&out.stderr).contains("command not found"));

    let out = run(vec!["read", "notes.txt"]).await;
    assert_eq!(stdout(&out), "line1\nline2\n");
    assert_eq!(run(vec!["read", "missing.txt"]).await.status.code(), Some(1));
    let out = run(vec!["ls", "/sd"]).await;
    assert_eq!(serde_json::from_str::<Value>(&stdout(&out)).unwrap()["success"]["directoryTreeRoot"]["childrenFiles"][0]["name"], "notes.txt");

    // Files go both ways.
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("in.bin");
    let back = dir.path().join("out.bin");
    let data = fakegrok::computer::generate_bytes(70_000, 5);
    std::fs::write(&local, &data).unwrap();
    let local_s: &'static str = Box::leak(local.display().to_string().into_boxed_str());
    let back_s: &'static str = Box::leak(back.display().to_string().into_boxed_str());
    assert!(run(vec!["upload", local_s, "up/in.bin"]).await.status.success());
    assert_eq!(sim.files.lock().unwrap().get("/sd/up/in.bin"), Some(&data));
    assert!(run(vec!["download", "up/in.bin", back_s]).await.status.success());
    assert_eq!(std::fs::read(&back).unwrap(), data);
    assert_eq!(run(vec!["download", "nope.bin", back_s]).await.status.code(), Some(1));

    // A long command is cancelled; its shell reports the abort.
    let queued = run(vec!["request", r#"{"kind":"shell","command":"sleep 30","request_id":"nap"}"#]).await;
    assert!(stdout(&queued).contains("\"nap\""));
    fake.wait_request_until("nap", T, |r| r.state == "answering").await.expect("the sleep started");
    assert!(run(vec!["cancel", "nap"]).await.status.success());
    let result = run(vec!["result", "nap", "--wait-ms", "5000"]).await;
    let record: Value = serde_json::from_str(&stdout(&result)).unwrap();
    assert_eq!((record["state"].as_str(), record["exit"]["aborted"].as_bool(), record["exit"]["code"].as_u64()), (Some("done"), Some(true), Some(4_294_967_295)));

    // The kinds a device refuses.
    let refused = run(vec!["request", r#"{"kind":"local_tool","tool_id":"display.show"}"#, "--wait-ms", "5000"]).await;
    assert!(stdout(&refused).contains("This computer has no \\\"display.show\\\" tool."));

    // A request the user did not approve is refused by the device itself.
    fake.set_permission("first", "ask").unwrap();
    let out = run(vec!["exec", "--", "echo", "nope"]).await;
    assert_eq!(out.status.code(), Some(125));
    assert!(String::from_utf8_lossy(&out.stderr).contains("was not approved"));
    let out = run(vec!["exec", "--approve", "--", "echo", "approved"]).await;
    assert_eq!((stdout(&out).as_str(), out.status.code()), ("approved\n", Some(0)));

    // Everything the simulated station sent was well formed.
    let violations = run(vec!["violations", "--fail"]).await;
    assert!(violations.status.success(), "{}", stdout(&violations));
    assert!(stdout(&run(vec!["log", "--path", "PollGrokBot", "--limit", "3"]).await).contains("PollGrokBotUserComputerRequests"));
    assert!(stdout(&run(vec!["config", "auto_approve=true"]).await).contains("\"auto_approve\": true"));
    assert!(stdout(&run(vec!["ca"]).await).starts_with("-----BEGIN CERTIFICATE-----"));
    assert!(stdout(&run(vec!["info"]).await).contains(&fake.urls().api));

    // The watch stream is dropped; the station reconnects by itself.
    assert!(run(vec!["drop-watch", "--how", "abort"]).await.status.success());
    assert!(fake.wait_offline("first", T).await);
    fake.wait_online("first", T).await.unwrap();
    let out = run(vec!["exec", "--approve", "--", "uname", "-a"]).await;
    assert!(stdout(&out).contains("M5Stack"));
}

#[tokio::test(flavor = "multi_thread")]
async fn ctl_approve_waits_for_the_login() {
    let fake = std::sync::Arc::new(start().await);
    let waiter = {
        let fake = fake.clone();
        tokio::task::spawn_blocking(move || ctl(&fake, &["approve", "all", "--wait-ms", "8000"]))
    };
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let mut d = device(&fake);
    let pending = d.start_login().await.unwrap();
    let out = waiter.await.unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout(&out).contains(&pending.uuid));
    assert_eq!(d.poll_login(&pending).await.unwrap(), fakegrok::sim::PollResult::Done);
    // Nothing pending and no patience: an error.
    assert_eq!(ctl(&fake, &["approve", "ZZZZ-9999", "--wait-ms", "200"]).status.code(), Some(2));
}

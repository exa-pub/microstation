//! `grokctl live …` end to end against the in-process emulator: the same commands the runbook
//! gives for production, with `--api` / `--ca` pointing at the emulator. Checks the bounds built
//! into the tool (one target chosen by rule, message limit, skill removed, stop rule) and that
//! neither the terminal nor the trace files carry ids, names, tokens or chat text.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use fakegrok::computer::EnqueueSpec;
use fakegrok::{Fake, Options};
use serde_json::json;

const T: Duration = Duration::from_secs(30);

struct Env {
    fake: Fake,
    home: tempfile::TempDir,
    ca: PathBuf,
}

impl Env {
    fn command(&self, args: &[&str]) -> Command {
        let urls = self.fake.urls();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_grokctl"));
        cmd.args(["--api", &urls.api, "--web", &urls.website, "--ca"])
            .arg(&self.ca)
            .args(args);
        cmd.env_clear()
            .env("HOME", self.home.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default());
        cmd
    }

    async fn run(&self, args: &[&str]) -> Output {
        let mut cmd = self.command(args);
        tokio::task::spawn_blocking(move || cmd.output().expect("grokctl runs"))
            .await
            .unwrap()
    }

    fn state(&self) -> PathBuf {
        self.home.path().join(".local/state/microstation-grokctl")
    }

    fn run_dir(&self) -> PathBuf {
        let mut runs: Vec<PathBuf> = std::fs::read_dir(self.state().join("runs"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        runs.sort();
        runs.pop().unwrap()
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Everything a run wrote: terminal output collected so far plus the trace files.
fn everything(said: &str, run_dir: &Path) -> String {
    let mut all = said.to_owned();
    for entry in std::fs::read_dir(run_dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "log" || e == "json") {
            all.push_str(&std::fs::read_to_string(&path).unwrap());
        }
    }
    all
}

const SECRET_NAME: &str = "Quietbotname";
const SECRET_REPLY: &str = "zebra-crossing-secret-reply";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_write_side_steps_are_bounded_and_redacted() {
    let mut opts = Options::for_tests();
    opts.config = opts
        .config
        .patched(&json!({
            "strict_headers": true, "checksum": "strict", "auto_approve": true,
            "reply_delay_ms": 300, "reply_chunk_delay_ms": 40, "heartbeat_interval_ms": 1000,
            // As production at a busy hour: a transcript watch answers nothing for seconds.
            "transcript_watch_delay_ms": 3000,
        }))
        .unwrap();
    let fake = Fake::start(opts).await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let ca = home.path().join("ca.pem");
    std::fs::write(&ca, fake.ca_pem()).unwrap();
    let env = Env { fake, home, ca };
    let out = env.run(&["login"]).await;
    assert!(out.status.success(), "{}", text(&out));

    // An account like the owner's: the main bot, one with automation rows, a quiet one (the
    // target by rule), a more recent one, a shared one.
    let own = |id: &str, name: &str, at: i64| json!({"agent_id": id, "name": name, "title": "t", "visibility": 1, "viewer_is_owner": true, "last_activity_at_ms": at, "voice_id": "ara"});
    let mut busy = own("bot_busy_0002", "Busy", 10);
    busy["rows"] = json!([
        {"body": {"kind": "message", "role": "user", "content": "hi"}},
        {"body": {"kind": "event", "event": {"type": "automation-changed", "action": "ran"}}},
    ]);
    let mut quiet = own("bot_quiet_0003", SECRET_NAME, 20);
    quiet["rows"] = json!([
        {"body": {"kind": "message", "role": "user", "content": "an old question"}},
        {"body": {"kind": "send-message", "message": {"type": "text", "content": "an old answer"}}},
    ]);
    let mut team = own("bot_team_0005", "Team", 1);
    team["visibility"] = json!(2);
    env.fake
        .seed_chats(
            serde_json::from_value(json!({
                "reset": true, "main_agent_id": "bot_main_0001",
                "agents": [own("bot_main_0001", "Main", 5), busy, quiet, own("bot_recent_0004", "Recent", 40), team],
            }))
            .unwrap(),
        )
        .unwrap();
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
    let mut said = String::new();
    let mut step = |out: &Output| {
        let t = text(out);
        said.push_str(&t);
        t
    };

    // Before a preflight nothing runs.
    let out = env.run(&["live", "tts"]).await;
    assert!(
        !out.status.success() && text(&out).contains("preflight"),
        "{}",
        text(&out)
    );

    // Step 0.
    let out = env
        .run(&[
            "live",
            "preflight",
            "--assets",
            &assets.display().to_string(),
        ])
        .await;
    let t = step(&out);
    assert!(out.status.success(), "{t}");
    assert!(t.contains("bot #1: excluded: the main bot"), "{t}");
    assert!(
        t.contains("bot #2: excluded: automation or spend rows"),
        "{t}"
    );
    assert!(t.contains("bot #5: excluded: not a private"), "{t}");
    assert!(
        t.contains("TARGET: bot #3") && t.contains("preflight: ok"),
        "{t}"
    );
    let run_dir = env.run_dir();
    assert!(run_dir.join("dictation-16k.wav").is_file() && run_dir.join("target.json").is_file());

    // Steps 1 + 5: the computer serves the test command and refuses anything else.
    let root = env.home.path().join("scratch");
    env.fake.script_reply(
        "bot_quiet_0003",
        serde_json::from_value(json!({"text": format!("microstation-test {SECRET_REPLY}")})).unwrap(),
    );
    let chat = {
        let mut cmd = env.command(&[
            "live",
            "chat",
            "--root",
            &root.display().to_string(),
            "--wait",
            "40",
        ]);
        cmd.stdin(Stdio::null());
        tokio::task::spawn_blocking(move || cmd.output().expect("grokctl runs"))
    };
    let machine = env.fake.wait_online("first", T).await.unwrap();
    let ask = |command: &'static str| {
        let (fake, machine) = (&env.fake, machine.clone());
        async move {
            let id = fake.enqueue(&machine, EnqueueSpec::shell(command)).unwrap();
            fake.wait_request(&id, T)
                .await
                .expect("the request is answered")
        }
    };
    let r = ask("echo microstation-test && uname -m").await;
    assert!(
        r.stdout.starts_with("microstation-test\n") && r.exit_code == Some(0),
        "{r:?}"
    );
    let r = ask("cat /etc/hostname; echo $HOME").await;
    assert_eq!(r.exit_code, Some(126), "{r:?}");
    assert!(
        r.stderr.contains("protocol test") && r.stdout.is_empty(),
        "{r:?}"
    );
    let out = chat.await.unwrap();
    let t = step(&out);
    assert!(out.status.success(), "{t}");
    for want in [
        "target: bot #3",
        "message 1 of at most 3 sent",
        "mark read: ok",
        "the reply carries the test marker: true",
        "computer requests: 2 started, 2 finished",
        "computer offline: clean shutdown",
        "chat: ok",
    ] {
        assert!(t.contains(want), "missing {want:?} in:\n{t}");
    }
    assert!(env.fake.wait_offline(&machine, T).await);
    let sent = env.fake.sent_messages();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0]["agent_id"], "bot_quiet_0003");

    // Step 2.
    env.fake
        .update_config(json!({"stt_default_text": "The quick brown fox jumps over the lazy dog."}))
        .unwrap();
    let out = env.run(&["live", "stt"]).await;
    let t = step(&out);
    assert!(out.status.success(), "{t}");
    assert!(
        t.contains("9 of 9 expected words") && t.contains("stt: ok"),
        "{t}"
    );

    // Step 3a, 3b, 3c.
    let out = env.run(&["live", "mint"]).await;
    let t = step(&out);
    assert!(
        out.status.success() && t.contains("upgrade: 101") && t.contains("mint: ok"),
        "{t}"
    );
    env.fake.script_voice(
        serde_json::from_value(json!({
            "user_transcript": "what is two plus two", "reply_transcript": SECRET_REPLY, "reply_ms": 1500,
        }))
        .unwrap(),
    );
    let out = env.run(&["live", "call"]).await;
    let t = step(&out);
    assert!(out.status.success(), "{t}");
    // The emulator enforces the record schema as production does, and stores the farewell as
    // production does: a user message of the call's channel.
    assert!(
        t.contains("line events): ok") && t.contains("call: ok"),
        "{t}"
    );
    assert!(
        t.contains("new rows in the chat after the call: [\"VoiceCall ("),
        "{t}"
    );
    assert_eq!(env.fake.voice_records().len(), 1);
    assert_eq!(env.fake.voice_records()[0]["record"]["ending"], "hung-up");
    let out = env.run(&["live", "call"]).await;
    assert!(
        !out.status.success() && text(&out).contains("has used its 1 calls"),
        "{}",
        text(&out)
    );
    let out = env.run(&["live", "tts"]).await;
    let t = step(&out);
    assert!(
        out.status.success() && t.contains("tts: ok") && t.contains("clip:"),
        "{t}"
    );
    assert_eq!(env.fake.tts_requests().len(), 1);

    // Step 4: the skill comes and goes.
    let skill = env.home.path().join("skill.md");
    std::fs::write(&skill, "# Station ({{board}})\n\nApplies to \"{{label}}\".\n<!-- commands:begin -->\nhelp\n<!-- commands:end -->\n").unwrap();
    let out = env
        .run(&[
            "live",
            "skills",
            "--skill-file",
            &skill.display().to_string(),
        ])
        .await;
    let t = step(&out);
    assert!(out.status.success(), "{t}");
    for want in [
        "ensure_skill, first time: Added",
        "byte-identical true",
        "again with the same version: Unchanged",
        "next version: Updated",
        "is left with 0 test skill(s)",
        "skills: ok",
    ] {
        assert!(t.contains(want), "missing {want:?} in:\n{t}");
    }

    // The message bound holds even when asked again and again.
    std::fs::write(
        run_dir.join("limits.json"),
        r#"{"messages":3,"calls":1,"syntheses":1}"#,
    )
    .unwrap();
    let root2 = env.home.path().join("scratch2");
    let out = env
        .run(&["live", "chat", "--root", &root2.display().to_string()])
        .await;
    assert!(
        !out.status.success() && text(&out).contains("has sent its 3 messages"),
        "{}",
        text(&out)
    );
    assert_eq!(env.fake.sent_messages().len(), 1);
    // A scratch root inside a source tree is refused before anything happens.
    let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/never-created");
    let out = env
        .run(&["live", "chat", "--root", &inside.display().to_string()])
        .await;
    assert!(
        !out.status.success() && text(&out).contains("inside a source tree"),
        "{}",
        text(&out)
    );
    assert!(!inside.exists());

    // Step 9.
    let out = env
        .run(&["live", "cleanup", "--root", &root.display().to_string()])
        .await;
    let t = step(&out);
    assert!(out.status.success(), "{t}");
    assert!(
        !t.contains("CHANGED") && t.contains("cleanup: ok"),
        "{t}"
    );
    assert!(
        t.contains("1 chat message(s)") || t.contains("3 chat message(s)"),
        "{t}"
    );
    assert!(!root.exists());

    // Nothing that identifies the account or quotes the chat got out.
    let all = everything(&said, &run_dir);
    if let Some(path) = std::env::var_os("GROKCTL_LIVE_SHOW") {
        // For a look at what a run prints and traces: GROKCTL_LIVE_SHOW=/tmp/x cargo test --test live
        std::fs::write(path, &all).unwrap();
    }
    for secret in [
        "bot_quiet_0003",
        "bot_main_0001",
        SECRET_NAME,
        SECRET_REPLY,
        "an old question",
        "Bearer ",
        "station@example",
    ] {
        assert!(
            !all.contains(secret),
            "{secret:?} leaked into the output or the traces"
        );
    }
    assert!(all.contains("POST /aiserver.v1.GrokBotService/SubmitGrokBotUserComputerResponses"));
    assert!(all.contains("realtime event"));

    // A follow-up run on the same bot (which the rule would no longer choose: it is the most
    // recently active now): preflight + one call whose first second arrives as a burst.
    let out = env
        .run(&[
            "live",
            "preflight",
            "--assets",
            &assets.display().to_string(),
            "--target-of",
            &run_dir.display().to_string(),
        ])
        .await;
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    assert!(
        t.contains("follow-up run: the target of") && t.contains("TARGET: bot #3"),
        "{t}"
    );
    let follow_up = env.run_dir();
    assert_ne!(follow_up, run_dir);
    env.fake.script_voice(
        serde_json::from_value(json!({
            "user_transcript": "what is two plus two", "reply_transcript": SECRET_REPLY, "reply_ms": 1200,
        }))
        .unwrap(),
    );
    let out = env.run(&["live", "call", "--burst-ms", "1000"]).await;
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    assert!(
        t.contains("burst: 1000 ms of the question sent in") && t.contains("call: ok"),
        "{t}"
    );
    assert!(t.contains("line events): ok"), "{t}");
    assert_eq!(env.fake.voice_records().len(), 2);
    // What the service received must not depend on how the question was sent: the 4.85 s of
    // the question arrive sample for sample the same, all in real time (the first call) or
    // with its beginning as a burst (no sample lost, repeated or reordered at the seam).
    let calls: Vec<_> = env
        .fake
        .recordings()
        .into_iter()
        .filter(|r| r.source == "voice_call")
        .collect();
    assert_eq!(calls.len(), 2);
    // (The emulator's bot answers at the question's pause and a half-duplex caller then stops
    // sending, so what both calls have in common is the first two seconds or so: enough to
    // cover the seam, which this test puts at 1.0 s.)
    let common = calls[0].pcm.len().min(calls[1].pcm.len());
    assert!(common >= 1500 * 24 * 2, "only {common} bytes in common");
    assert!(
        calls[0].pcm[..common] == calls[1].pcm[..common],
        "the burst changed the audio: first difference at byte {:?}",
        calls[0]
            .pcm
            .iter()
            .zip(&calls[1].pcm)
            .position(|(a, b)| a != b)
    );
    assert!(calls[1].pcm[..common].iter().any(|b| *b != 0));
    let all_follow_up = everything("", &follow_up);
    for secret in ["bot_quiet_0003", SECRET_NAME, SECRET_REPLY] {
        assert!(
            !all_follow_up.contains(secret),
            "{secret:?} leaked into the follow-up traces"
        );
    }

    // The stop rule: after a 429 the run is closed for good.
    env.fake
        .add_fault_json(json!({"target": "GetMe", "times": 1, "action": "http", "status": 429, "body": "slow down"}))
        .unwrap();
    let out = env
        .run(&[
            "live",
            "preflight",
            "--assets",
            &assets.display().to_string(),
        ])
        .await;
    assert!(!out.status.success(), "{}", text(&out));
    let stopped = env.run_dir();
    assert_ne!(stopped, follow_up);
    let out = env.run(&["live", "tts"]).await;
    let t = text(&out);
    assert!(
        !out.status.success() && (t.contains("stopped") || t.contains("not a prepared run")),
        "{t}"
    );
    assert_eq!(env.fake.tts_requests().len(), 1);

    let violations = env.fake.violations();
    assert!(violations.is_empty(), "{violations:?}");
}

//! The `grokctl` binary against the in-process emulator: sign-in, account, bots, chat, and a
//! session as a computer with real `sh -c` and files in a temporary directory.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use fakegrok::computer::EnqueueSpec;
use fakegrok::{Fake, Options};
use serde_json::json;

const T: Duration = Duration::from_secs(20);

struct Env {
    fake: Fake,
    home: tempfile::TempDir,
    ca: std::path::PathBuf,
}

impl Env {
    fn command(&self, args: &[&str]) -> Command {
        let urls = self.fake.urls();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_grokctl"));
        cmd.args(["--api", &urls.api, "--web", &urls.website, "--ca"])
            .arg(&self.ca)
            .args(args);
        // An isolated home: the default state directory is used, and nothing else may appear.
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
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_account_chats_and_a_session_as_a_computer() {
    let mut opts = Options::for_tests();
    opts.config = opts
        .config
        .patched(&json!({"strict_headers": true, "checksum": "strict", "reply_delay_ms": 30}))
        .unwrap();
    let fake = Fake::start(opts).await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let ca = home.path().join("ca.pem");
    std::fs::write(&ca, fake.ca_pem()).unwrap();
    let env = Env { fake, home, ca };

    // Not signed in yet.
    let out = env.run(&["whoami"]).await;
    assert!(!out.status.success());
    assert!(text(&out).contains("not signed in"), "{}", text(&out));

    // Login: the URL and the code are printed (with a QR code on request); the "user" approves.
    let approve = async {
        let login = env
            .fake
            .wait_pending_login(T)
            .await
            .expect("a login is pending");
        assert_eq!(login.device_name, "test rig");
        assert!(env.fake.approve_code(&login.short_code));
        login.short_code
    };
    let (out, code) = tokio::join!(
        env.run(&["login", "--qr", "--device-name", "test rig"]),
        approve
    );
    let said = text(&out);
    assert!(out.status.success(), "{said}");
    assert!(
        said.contains("/loginDeepControl?challenge=") && said.contains(&code),
        "{said}"
    );
    assert!(
        said.contains('\u{2588}') || said.contains('\u{2580}'),
        "a QR code was drawn"
    );
    assert!(
        said.contains("Signed in as station@example.invalid"),
        "{said}"
    );

    let out = env.run(&["whoami"]).await;
    assert!(
        text(&out).contains("station@example.invalid"),
        "{}",
        text(&out)
    );
    // State went to the CLI's own directory, with owner-only permissions; no ~/.grok.
    let state = env.home.path().join(".local/state/microstation-grokctl");
    assert!(state.join("session.bin").is_file() && state.join("machine.bin").is_file());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(state.join("session.bin"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!env.home.path().join(".grok").exists());
    let out = env
        .run(&[
            "--state",
            &env.home
                .path()
                .join(".grok/state")
                .display()
                .to_string(),
            "whoami",
        ])
        .await;
    assert!(
        !out.status.success() && text(&out).contains(".grok"),
        "{}",
        text(&out)
    );
    assert!(!env.home.path().join(".grok").exists());

    // Bots, chats, send, tail.
    let out = env.run(&["bots"]).await;
    let said = text(&out);
    assert!(
        said.contains("bot_main_0001  Grok") && said.contains("Research Helper"),
        "{said}"
    );
    let out = env.run(&["chats", "bot_main_0001"]).await;
    assert!(
        text(&out).contains("bot_main_0001/sess_dm_0001"),
        "{}",
        text(&out)
    );
    let tail = env.run(&["tail", "bot_main_0001", "--seconds", "2"]);
    let send = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        env.run(&["send", "bot_main_0001", "hello from the cli"])
            .await
    };
    let (tail, sent) = tokio::join!(tail, send);
    assert!(text(&sent).contains("sent ("), "{}", text(&sent));
    let said = text(&tail);
    assert!(said.contains("What can you do?"), "{said}");
    assert!(said.contains("you: hello from the cli"), "{said}");
    assert!(
        said.contains("bot: You said: hello from the cli") || said.contains("bot: "),
        "{said}"
    );

    // Connect: a computer backed by a directory and sh.
    let root = env.home.path().join("root");
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::write(root.join("docs/readme.txt"), "one\ntwo\nthree\n").unwrap();
    let child = env
        .command(&[
            "connect",
            "--root",
            &root.display().to_string(),
            "--permission",
            "always",
            "--label",
            "CLI test station",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let machine = env.fake.wait_online("first", T).await.unwrap();
    assert_eq!(
        env.fake.computer(&machine).unwrap()["label"],
        "CLI test station"
    );
    let ask = |spec: EnqueueSpec| {
        let fake = &env.fake;
        let machine = machine.clone();
        async move {
            let id = fake.enqueue(&machine, spec).unwrap();
            fake.wait_request(&id, T)
                .await
                .unwrap_or_else(|| panic!("no answer: {:?}", fake.request(&id)))
        }
    };
    let r = ask(EnqueueSpec::shell(
        "echo $SAND_AGENT; ls docs; cd docs; exit 3",
    ))
    .await;
    assert_eq!(
        (r.stdout.as_str(), r.exit_code),
        ("1\nreadme.txt\n", Some(3))
    );
    let r = ask(EnqueueSpec::shell("pwd; echo oops >&2")).await;
    assert!(
        r.stdout.trim_end().ends_with("/root/docs"),
        "the session keeps its directory: {}",
        r.stdout
    );
    assert_eq!(r.stderr, "oops\n");
    let r = ask(EnqueueSpec::read("readme.txt")).await;
    assert_eq!(
        r.result.unwrap()["readResult"]["success"]["content"],
        "one\ntwo\nthree\n"
    );
    let r = ask(EnqueueSpec::read("/etc/hostname")).await;
    assert!(r
        .error
        .unwrap()
        .starts_with("Path is outside the allowed local-exec root"));
    let r = ask(EnqueueSpec::ls(&root.display().to_string())).await;
    assert_eq!(
        r.result.unwrap()["lsResult"]["success"]["directoryTreeRoot"]["childrenDirs"][0]
            ["childrenFiles"][0]["name"],
        "readme.txt"
    );
    let data: Vec<u8> = (0..300_000u32).map(|i| (i % 253) as u8).collect();
    let r = ask(EnqueueSpec::upload("../up/data.bin", &data)).await;
    assert_eq!(r.outcome.as_deref(), Some("ok"), "{:?}", r.error);
    assert_eq!(std::fs::read(root.join("up/data.bin")).unwrap(), data);
    let r = ask(EnqueueSpec::download(
        &root.join("up/data.bin").display().to_string(),
    ))
    .await;
    assert_eq!(r.file, data);
    let nap = env
        .fake
        .enqueue(
            &machine,
            EnqueueSpec::shell("echo zzz; sleep 30").with_id("nap"),
        )
        .unwrap();
    env.fake
        .wait_request_until(&nap, T, |r| r.stdout == "zzz\n")
        .await
        .unwrap();
    env.fake
        .enqueue(&machine, EnqueueSpec::cancel(&nap))
        .unwrap();
    let r = env.fake.wait_request(&nap, T).await.unwrap();
    assert_eq!(r.exit.unwrap()["aborted"], true);
    let r = ask(serde_json::from_value(
        json!({"kind": "background_shell", "command": "echo from the background"}),
    )
    .unwrap())
    .await;
    let shell_id = r.result.unwrap()["backgroundShellSpawnResult"]["success"]["shellId"]
        .as_u64()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        std::fs::read_to_string(root.join(format!("terminals/{shell_id}.txt")))
            .unwrap()
            .ends_with("from the background\n")
    );

    // Ctrl-C: presence is withdrawn and the process exits cleanly.
    let pid = child.id().to_string();
    Command::new("kill").args(["-INT", &pid]).status().unwrap();
    let status = tokio::task::spawn_blocking(move || child.wait_with_output().unwrap())
        .await
        .unwrap();
    assert!(status.status.success(), "{}", text(&status));
    assert!(env.fake.wait_offline(&machine, T).await);
    assert_eq!(env.fake.computer(&machine).unwrap()["withdrawn"], 1);
    assert!(
        text(&status).contains("online") && text(&status).contains("Run \"pwd; echo oops >&2\""),
        "{}",
        text(&status)
    );

    // Nothing outside the CLI's own directory was created in the home, and no rule was broken.
    assert!(!env.home.path().join(".grok").exists());
    let v = env.fake.violations();
    assert!(v.is_empty(), "{v:#?}");
    let _ = Path::new("");
}

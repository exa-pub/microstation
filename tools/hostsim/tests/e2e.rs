//! The station, headless, through the `hostsim` binary and its script language: per board
//! preset one scripted run of the WiFi slice (virtual time, mock network), one of the cloud
//! side and one of the conversations (real time, TLS to a `fakegrok` process each), plus the
//! screenshot tools the emulator tests rely on.
//!
//! Ports: the control-socket test listens on 18190, every `fakegrok` and `buildsrv` on ports
//! the system picks. With `HOSTSIM_TEST_PORT_BASE=N` the tests use N .. N+18 (the control
//! socket and six fakes) and N+30, N+31 (the build servers) instead and nothing else.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::OnceLock;

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_hostsim"))
}

/// Where the tests keep their files: a directory of their own in cargo's (with a shared
/// `CARGO_TARGET_DIR` that one belongs to every package built there).
fn tmp_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("hostsim")
}

fn out_dir(name: &str) -> PathBuf {
    let d = tmp_dir().join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// `HOSTSIM_TEST_PORT_BASE`, if the tests are to keep to a range of ports.
fn port_base() -> Option<u16> {
    let base = std::env::var("HOSTSIM_TEST_PORT_BASE").ok()?;
    Some(
        base.parse()
            .expect("HOSTSIM_TEST_PORT_BASE is a port number"),
    )
}

fn run_script(board: &str, script: &str) -> PathBuf {
    let out = out_dir(board);
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join(script);
    let r = bin()
        .args(["run", "--board", board, "--script"])
        .arg(&script)
        .arg("--out")
        .arg(&out)
        .arg("--kv")
        .arg(out.join("kv"))
        .output()
        .unwrap();
    assert!(
        r.status.success(),
        "{} failed on {board}:\n{}",
        script.display(),
        String::from_utf8_lossy(&r.stderr)
    );
    out
}

#[test]
fn core2_v13_wifi_script() {
    let out = run_script("core2-v13", "core2-v13_wifi.txt");
    for shot in [
        "core2_1_list.png",
        "core2_2_sonic.png",
        "core2_5_connected.png",
        "core2_9_about.png",
    ] {
        assert!(out.join(shot).exists(), "{shot} was written");
    }
    // the settings store is a directory: the saved network is a file in it
    let wifi = std::fs::read(out.join("kv/wifi.bin")).unwrap();
    assert!(wifi.windows(5).any(|w| w == b"M5EMU"));

    // the screenshot tools, on the pictures the run left behind
    let qr = bin()
        .arg("qr")
        .arg(out.join("core2_2_sonic.png"))
        .output()
        .unwrap();
    let url = String::from_utf8(qr.stdout).unwrap();
    assert!(
        qr.status.success() && url.trim().ends_with("M5EMU"),
        "{url}"
    );
    assert!(url.starts_with("https://"));
    let found = bin()
        .arg("find-text")
        .arg(out.join("core2_1_list.png"))
        .arg("Кафе у дома")
        .output()
        .unwrap();
    let rect: Vec<i32> = String::from_utf8(found.stdout)
        .unwrap()
        .split_whitespace()
        .map(|v| v.parse().unwrap())
        .collect();
    assert!(
        found.status.success() && rect.len() == 4 && rect[1] > 60 && rect[1] < 120,
        "{rect:?}"
    );
    let missing = bin()
        .arg("find-text")
        .arg(out.join("core2_1_list.png"))
        .arg("Nonsense")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));
    let no_qr = bin()
        .arg("qr")
        .arg(out.join("core2_1_list.png"))
        .output()
        .unwrap();
    assert!(!no_qr.status.success());
}

/// Firmware self-update (`--fw`): About with the version and "Check now", the choice in
/// Settings, the question before the restart, the new firmware on trial and confirmed.
#[test]
fn core2_v13_update_script() {
    let out = out_dir("core2_update");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/core2-v13_update.txt");
    let r = bin()
        .args(["run", "--board", "core2-v13", "--fw", "1.4.0", "--script"])
        .arg(&script)
        .arg("--out")
        .arg(&out)
        .arg("--kv")
        .arg(out.join("kv"))
        .output()
        .unwrap();
    assert!(
        r.status.success(),
        "{} failed:\n{}",
        script.display(),
        String::from_utf8_lossy(&r.stderr)
    );
    for shot in [
        "core2_upd_3_about.png",
        "core2_upd_5_restart_question.png",
        "core2_upd_8_updated.png",
    ] {
        assert!(out.join(shot).exists(), "{shot} was written");
    }
    // the updater's record and the choice "Ask" are in the settings store
    assert!(out.join("kv/fwupd.bin").exists());
    assert_eq!(
        std::fs::read(out.join("kv/cfg.bin")).unwrap().get(7),
        Some(&1)
    );
}

#[test]
fn epaper_1in54_v2_wifi_script_with_keys_only() {
    let out = run_script("epaper-1in54-v2", "epaper-1in54-v2_wifi.txt");
    assert!(out.join("epaper_2_sonic.png").exists());
    let wifi = std::fs::read(out.join("kv/wifi.bin")).unwrap();
    assert!(wifi
        .windows("Кафе у дома".len())
        .any(|w| w == "Кафе у дома".as_bytes()));
}

#[test]
fn a_failing_script_reports_the_line_and_saves_the_screen() {
    let out = out_dir("failing");
    let script = out.join("bad.txt");
    std::fs::write(
        &script,
        "ap Net secret12 -50\nwait-text 5000 \"Net\"\nexpect-text \"No such text\"\n",
    )
    .unwrap();
    let r = bin()
        .args(["run", "--script"])
        .arg(&script)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(r.status.code(), Some(1));
    let err = String::from_utf8_lossy(&r.stderr);
    assert!(
        err.contains("line 3") && err.contains("No such text"),
        "{err}"
    );
    assert!(out.join("failure.png").exists());
}

#[test]
fn sound_commands_make_capture_and_measure() {
    let out = out_dir("sound");
    let script = out.join("sound.txt");
    // the password by sound, then the chime that confirms it: 90 ms at 880 Hz, a pause of
    // 30 ms, 160 ms at 1318.5 Hz, played at 16 kHz
    std::fs::write(
        &script,
        r#"ap Net secret-password -50
wait-text 6000 "Net"
tap-text "Net"
wait-text 3000 "Listening"
qr
speaker-mark
say secret-password
wait-log 3000 "password received"
wait-text 9000 "Connected"
speaker-wav chime.wav
expect-out "at 16000 Hz in 1 playback(s)"
wav-info chime.wav
expect-num $wav_rate == 16000
expect-num $wav_sound_ms >= 270
expect-num $wav_sound_ms <= 280
expect-num $wav_hz >= 1310
expect-num $wav_hz <= 1325
expect-num $wav_peak > 12000
# its second tone is found in it, 120 ms in; a voice is not
make-wav second.wav 24000 silence:50 tone:1318.5:160 silence:50
wav-find chime.wav second.wav
expect-num $corr >= 0.9
expect-num $at_ms >= 115
expect-num $at_ms <= 125
make-wav voice.wav 16000 voice:200:5
wav-find chime.wav voice.wav
expect-num $corr < 0.5
# nothing was played since
speaker-wav nothing.wav
"#,
    )
    .unwrap();
    let r = bin()
        .args(["run", "--log", "--script"])
        .arg(&script)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&r.stderr);
    assert_eq!(r.status.code(), Some(1), "{err}");
    assert!(
        err.contains("speaker-wav nothing.wav: the speaker played nothing"),
        "{err}"
    );
    // what a command measured is in the log
    assert!(err.contains("] = rate=16000 ms="), "{err}");
    assert!(
        err.contains("] = corr=0.9") || err.contains("] = corr=1.0"),
        "{err}"
    );
    assert!(out.join("chime.wav").exists() && !out.join("nothing.wav").exists());
}

#[test]
fn control_socket_drives_a_realtime_run() {
    use std::io::{BufRead, BufReader, Write};
    let port = port_base().unwrap_or(18190);
    let mut child = bin()
        .args(["run", "--control", &port.to_string(), "--ap", "Open Net"])
        .spawn()
        .unwrap();
    let conn = (0..50)
        .find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            std::net::TcpStream::connect(("127.0.0.1", port)).ok()
        })
        .expect("the control port opens");
    let mut rd = BufReader::new(conn.try_clone().unwrap());
    let mut ask = |cmd: &str| {
        writeln!(&conn, "{cmd}").unwrap();
        let mut line = String::new();
        rd.read_line(&mut line).unwrap();
        line.trim().to_string()
    };
    assert_eq!(ask("wait-text 8000 \"Open Net\""), "ok");
    assert!(ask("tap-text \"Open Net\"").starts_with("ok"));
    assert!(ask("wait-log 10000 \"ui: route Home\"").starts_with("ok"));
    assert!(ask("status").contains("link=Up"));
    assert!(ask("nonsense").starts_with("err unknown command"));
    assert_eq!(ask("quit"), "ok");
    assert!(child.wait().unwrap().success());
}

// ------------------------------------------------------------------------------------------
// Stage 2: sign-in, the skill and the remote computer against `tools/fakegrok`, over TLS

/// The `fakegrok` binary: `$FAKEGROK_BIN`, or `tools/fakegrok` built now (once per test run; a
/// no-op when it is up to date) into `$CARGO_TARGET_DIR` if there is one, else into its own
/// `target` directory.
fn fakegrok_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(bin) = std::env::var_os("FAKEGROK_BIN") {
            return bin.into();
        }
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../fakegrok")
            .canonicalize()
            .expect("tools/fakegrok is next to tools/hostsim");
        let target = match std::env::var_os("CARGO_TARGET_DIR") {
            // (cargo reads a relative one from where it runs: here, this package)
            Some(shared) => Path::new(env!("CARGO_MANIFEST_DIR")).join(shared),
            None => dir.join("target"),
        };
        let built = Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--bin", "fakegrok", "--target-dir"])
            .arg(&target)
            .current_dir(&dir)
            .status()
            .expect("cargo runs");
        let bin = target.join("debug/fakegrok");
        if !built.success() {
            // tools/fakegrok belongs to someone else and may be mid-edit: a binary from its
            // last good build still serves, but say so
            assert!(bin.exists(), "tools/fakegrok does not build");
            eprintln!(
                "warning: tools/fakegrok does not build now; using the existing {}",
                bin.display()
            );
        }
        bin
    })
}

/// A `fakegrok serve` process on free ports; killed when dropped.
/// One of the six port triples of the range `HOSTSIM_TEST_PORT_BASE` gives the tests: N+1 ..
/// N+18. There are more tests with a fakegrok than triples: a test waits here until one is
/// free (given back when dropped).
struct PortSlot(u16);

static PORT_SLOTS: (std::sync::Mutex<[bool; 6]>, std::sync::Condvar) =
    (std::sync::Mutex::new([false; 6]), std::sync::Condvar::new());

impl PortSlot {
    fn take() -> PortSlot {
        let (taken, freed) = &PORT_SLOTS;
        let mut taken = taken.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(i) = taken.iter().position(|t| !t) {
                taken[i] = true;
                return PortSlot(i as u16);
            }
            taken = freed.wait(taken).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for PortSlot {
    fn drop(&mut self) {
        let (taken, freed) = &PORT_SLOTS;
        taken.lock().unwrap_or_else(|e| e.into_inner())[self.0 as usize] = false;
        freed.notify_one();
    }
}

struct Fakegrok {
    /// (declared before the ports: the process is gone before they are given back)
    _child: KillOnDrop,
    /// `https://127.0.0.1:PORT`: the API and the login page.
    https: String,
    /// `127.0.0.1:PORT` of the plain-HTTP listener (the station's time bootstrap).
    plain: String,
    /// `http://127.0.0.1:PORT`: the control API.
    control: String,
    ca_pem: PathBuf,
    _ports: Option<PortSlot>,
}

/// A child process that ends with its owner.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Fakegrok {
    /// Start it with its PKI in `state` (kept between runs: creating the CA key takes a while)
    /// and its request log in `log`.
    fn start(state: &Path, log: &Path) -> Fakegrok {
        // three ports each: the system's choice, or three of the range the tests keep to
        let slot = port_base().map(|_| PortSlot::take());
        let ports: [String; 3] = match (port_base(), &slot) {
            (Some(base), Some(slot)) => {
                let first = base + 1 + 3 * slot.0;
                [0, 1, 2].map(|i| (first + i).to_string())
            }
            _ => [0; 3].map(|p| p.to_string()),
        };
        let mut child = Command::new(fakegrok_bin())
            .args(["serve", "--verbose"])
            .args(["--https-port", &ports[0]])
            .args(["--http-port", &ports[1]])
            .args(["--control-port", &ports[2]])
            .arg("--state-dir")
            .arg(state)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(log).unwrap())
            .spawn()
            .expect("fakegrok starts");
        // the banner names what the ports became: "<what>   <url>" per line
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let (mut https, mut plain, mut control, mut ca_pem) = (None, None, None, None);
        while control.is_none() || ca_pem.is_none() {
            let line = match lines.next() {
                Some(Ok(line)) => line,
                _ => {
                    let _ = child.kill();
                    panic!(
                        "fakegrok ended before its banner was complete:\n{}",
                        std::fs::read_to_string(log).unwrap_or_default()
                    );
                }
            };
            let value = |prefix: &str| {
                line.trim()
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.split_whitespace().next())
                    .map(str::to_string)
            };
            if let Some(url) = value("API base (for api2.cursor.sh) (plain HTTP)") {
                plain = Some(url.trim_start_matches("http://").to_string());
            } else if let Some(url) = value("API base (for api2.cursor.sh)") {
                https = Some(url);
            } else if let Some(url) = value("Control API") {
                control = Some(url);
            } else if let Some(path) = value("Test CA to pin") {
                ca_pem = Some(PathBuf::from(path));
            }
        }
        // keep reading: the pipe must neither fill up nor close under the server
        std::thread::spawn(move || lines.for_each(drop));
        Fakegrok {
            _child: KillOnDrop(child),
            https: https.expect("the banner has the HTTPS URL"),
            plain: plain.expect("the banner has the plain-HTTP URL"),
            control: control.unwrap(),
            ca_pem: ca_pem.unwrap(),
            _ports: slot,
        }
    }
}

/// The `buildsrv` binary: `$BUILDSRV_BIN`, or `tools/buildsrv` built now, as [`fakegrok_bin`]
/// does it.
fn buildsrv_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Some(bin) = std::env::var_os("BUILDSRV_BIN") {
            return bin.into();
        }
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../buildsrv")
            .canonicalize()
            .expect("tools/buildsrv is next to tools/hostsim");
        let target = match std::env::var_os("CARGO_TARGET_DIR") {
            Some(shared) => Path::new(env!("CARGO_MANIFEST_DIR")).join(shared),
            None => dir.join("target"),
        };
        let built = Command::new(env!("CARGO"))
            .args(["build", "--quiet", "--bin", "buildsrv", "--target-dir"])
            .arg(&target)
            .current_dir(&dir)
            .status()
            .expect("cargo runs");
        let bin = target.join("debug/buildsrv");
        if !built.success() {
            assert!(bin.exists(), "tools/buildsrv does not build");
            eprintln!(
                "warning: tools/buildsrv does not build now; using the existing {}",
                bin.display()
            );
        }
        bin
    })
}

/// A `buildsrv serve` process (it compiles with the host's `rustc` for wasm32); killed when
/// dropped.
struct Buildsrv {
    child: Child,
    /// `http://127.0.0.1:PORT`
    url: String,
}

impl Buildsrv {
    /// Start it with its cache in `cache` (kept between runs: the first start of a cache
    /// directory compiles the SDK, which takes a while) and its log in `log`. It listens on a
    /// port of the system's choice, or on the next one from `HOSTSIM_TEST_PORT_BASE` + 30.
    fn start(cache: &Path, log: &Path) -> Buildsrv {
        static NEXT: AtomicU16 = AtomicU16::new(30);
        let listen = match port_base() {
            Some(base) => format!("127.0.0.1:{}", base + NEXT.fetch_add(1, Ordering::Relaxed)),
            None => "127.0.0.1:0".to_string(),
        };
        let mut child = Command::new(buildsrv_bin())
            .args(["serve", "--listen", &listen, "--cache"])
            .arg(cache)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("buildsrv starts");
        // the line on stderr that names the address
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let mut said = String::new();
        let url = loop {
            match lines.next() {
                Some(Ok(line)) => {
                    if let Some(rest) = line.split("listening on ").nth(1) {
                        break rest.split_whitespace().next().unwrap().to_string();
                    }
                    said.push_str(&line);
                    said.push('\n');
                }
                _ => {
                    let _ = child.kill();
                    panic!("buildsrv ended before it listened:\n{said}");
                }
            }
        };
        // keep reading: the pipe must neither fill up nor close under the server
        let log = log.to_path_buf();
        std::thread::spawn(move || {
            use std::io::Write;
            let mut file = std::fs::File::create(log).ok();
            for line in lines.map_while(Result::ok) {
                if let Some(f) = file.as_mut() {
                    let _ = writeln!(f, "{line}");
                }
            }
        });
        Buildsrv { child, url }
    }
}

impl Drop for Buildsrv {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Run a script of the cloud side (`what`: "cloud", "chat", "apps") on a board against a fresh
/// fakegrok; returns the output directory.
fn run_fake_script(board: &str, what: &str, script: &str) -> PathBuf {
    run_fake_script_with(board, what, script, &[])
}

/// The same with more options for the simulator. `{https}` in an option stands for the
/// fakegrok's https base URL.
fn run_fake_script_with(board: &str, what: &str, script: &str, more: &[&str]) -> PathBuf {
    let out = out_dir(&format!("{board}_{what}"));
    let fake = Fakegrok::start(
        &tmp_dir().join(format!("fakegrok_pki_{board}_{what}")),
        &out.join("fakegrok.log"),
    );
    // the scripts say `host fakegrok ctl …`
    let mut path = vec![fakegrok_bin().parent().unwrap().to_path_buf()];
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join(script);
    let r = bin()
        .args(["run", "--log", "--board", board, "--script"])
        .arg(&script)
        .arg("--out")
        .arg(&out)
        .arg("--kv")
        .arg(out.join("kv"))
        .arg("--flash")
        .arg(out.join("flash.bin"))
        .args(["--api", &fake.https, "--web", &fake.https, "--ca"])
        .arg(&fake.ca_pem)
        .args(["--time", &fake.plain])
        .args(["--var", &format!("FAKEGROK_CONTROL={}", fake.control)])
        .args(more.iter().map(|a| a.replace("{https}", &fake.https)))
        .env("PATH", std::env::join_paths(path).unwrap())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&r.stderr);
    std::fs::write(out.join("hostsim.log"), log.as_bytes()).unwrap();
    assert!(
        r.status.success(),
        "{} failed on {board} (logs and pictures in {}); the end of the log:\n{}",
        script.display(),
        out.display(),
        log.lines()
            .filter(|l| !l.contains(" ui: frame "))
            .collect::<Vec<_>>()
            .iter()
            .rev()
            .take(40)
            .rev()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
    out
}

/// What a finished cloud run must have left behind, whatever the board.
fn check_cloud_run(out: &Path) {
    // the data partition was written to its file: littlefs superblocks carry this magic
    let flash = std::fs::read(out.join("flash.bin")).unwrap();
    assert_eq!(flash.len(), 4096 * 2048);
    assert!(flash.windows(8).any(|w| w == b"littlefs"));
    // signed out at the end: no session in the settings store, the machine identity stays
    assert!(out.join("kv/machine.bin").exists());
    // the round trip of the large file was byte-exact (the script compared the hashes)
    assert_eq!(
        std::fs::read(out.join("big.bin")).unwrap(),
        std::fs::read(out.join("big_back.bin")).unwrap()
    );
    // another run of the simulator finds the file system of the last one in the flash file
    // (no access point and nothing listening at the API address: it only boots)
    let script = out.join("again.txt");
    std::fs::write(
        &script,
        "wait 300\nexpect-log \"fs: flash mounted\"\nexpect-no-log \"formatting\"\n",
    )
    .unwrap();
    let again = bin()
        .args(["run", "--api", "https://127.0.0.1:9", "--script"])
        .arg(&script)
        .arg("--out")
        .arg(out)
        .arg("--flash")
        .arg(out.join("flash.bin"))
        .output()
        .unwrap();
    assert!(
        again.status.success(),
        "{}",
        String::from_utf8_lossy(&again.stderr)
    );
    // and one with a flash file of another size refuses to start
    let short = out.join("short.bin");
    std::fs::write(&short, [0xff; 4096]).unwrap();
    let refused = bin()
        .args(["run", "--script"])
        .arg(&script)
        .arg("--flash")
        .arg(&short)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("the data partition has 8388608"));
}

#[test]
fn a_server_certificate_of_an_unknown_ca_is_refused() {
    let out = out_dir("untrusted");
    let fake = Fakegrok::start(
        &tmp_dir().join("fakegrok_pki_untrusted"),
        &out.join("fakegrok.log"),
    );
    // the same start as the cloud scripts, but without `--ca`: the handshake must fail as a
    // certificate error, and the user is told that the server cannot be reached
    let script = out.join("untrusted.txt");
    std::fs::write(
        &script,
        "ap Lab - -50\n\
         wait-text 8000 \"Lab\"\n\
         tap-text \"Lab\"\n\
         wait-log 20000 \"hostsim: tls 127.0.0.1\"\n\
         wait-log 5000 \"certificate not trusted\"\n\
         wait-text 8000 \"Cannot reach the server\"\n\
         expect-no-log \"signin: code ready\"\n",
    )
    .unwrap();
    let r = bin()
        .args(["run", "--log", "--script"])
        .arg(&script)
        .arg("--out")
        .arg(&out)
        .args(["--api", &fake.https, "--time", &fake.plain])
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&r.stderr);
    assert!(r.status.success(), "{log}");
    assert!(log.contains("UnknownIssuer"), "{log}");
}

#[test]
fn core2_v13_cloud_script_over_tls() {
    let out = run_fake_script("core2-v13", "cloud", "core2-v13_cloud.txt");
    check_cloud_run(&out);
    for shot in [
        "core2_cloud_1_signin.png",
        "core2_cloud_2_skill.png",
        "core2_cloud_3_home.png",
        "core2_cloud_9_signed_out.png",
    ] {
        assert!(out.join(shot).exists(), "{shot} was written");
    }
}

#[test]
fn epaper_1in54_v2_cloud_script_over_tls_with_keys_only() {
    let out = run_fake_script("epaper-1in54-v2", "cloud", "epaper-1in54-v2_cloud.txt");
    check_cloud_run(&out);
    assert!(out.join("epaper_cloud_1_signin.png").exists());
}

// ------------------------------------------------------------------------------------------
// Stage 3: the bots list, a chat, dictation and a voice call against `tools/fakegrok`

/// What a finished chat run must have left behind, whatever the board: the pictures of the
/// key moments, and the sounds the script compared.
/// (The board's moments: the Core2 dictates in the chat, the e-paper board talks from Home.)
fn check_chat_run(out: &Path, shots: &str, moments: &[&str]) {
    for moment in moments {
        let shot = format!("{shots}_{moment}.png");
        assert!(out.join(&shot).exists(), "{shot} was written");
    }
    // 16-bit mono WAV files with something in them: what the microphone was given, what the
    // backend received of it, and what the speaker played
    for (wav, least) in [
        ("said.wav", 16_000 * 2),
        ("heard_stt.wav", 16_000 * 2),
        ("ask.wav", 16_000 * 2),
        ("heard_call.wav", 24_000 * 2),
        ("played.wav", 24_000 * 2),
    ] {
        let data = std::fs::read(out.join(wav)).unwrap_or_else(|e| panic!("{wav}: {e}"));
        assert!(
            data.starts_with(b"RIFF") && data.len() > 44 + least,
            "{wav}: {} bytes",
            data.len()
        );
    }
    assert!(!out.join("failure.png").exists());
}

#[test]
fn core2_v13_chat_script_over_tls() {
    let out = run_fake_script("core2-v13", "chat", "core2-v13_chat.txt");
    check_chat_run(
        &out,
        "core2_chat",
        &[
            "1_home",
            "2_bots",
            "3_chat",
            "4_live",
            "5_dictating",
            "6_result",
            "7_pending",
            "8_growing",
            "9_reply",
            "12_call_row",
            "13_home",
        ],
    );
    for shot in ["core2_chat_10_listening.png", "core2_chat_11_speaking.png"] {
        assert!(out.join(shot).exists(), "{shot} was written");
    }
}

#[test]
fn epaper_1in54_v2_chat_script_over_tls_with_keys_only() {
    let out = run_fake_script("epaper-1in54-v2", "chat", "epaper-1in54-v2_chat.txt");
    check_chat_run(
        &out,
        "epaper_chat",
        &[
            "1_home",
            "2_bots",
            "3_chat",
            "4_live",
            "5_heard",
            "6_answer",
            "7_home",
            "12_call_row",
            "13_home",
        ],
    );
    assert!(out.join("epaper_chat_10_call.png").exists());
}

#[test]
fn core2_v13_long_chat_scrolls_to_its_end() {
    let out = run_fake_script("core2-v13", "long_chat", "core2-v13_long_chat.txt");
    assert!(out.join("core2_long_3_end_again.png").exists());
}

#[test]
fn epaper_1in54_v2_long_chat_pages_to_its_end() {
    let out = run_fake_script("epaper-1in54-v2", "long_chat", "epaper-1in54-v2_long_chat.txt");
    assert!(out.join("epaper_long_4_newest_again.png").exists());
}

// ------------------------------------------------------------------------------------------
// Apps: the bot builds, runs and installs programs, against `tools/fakegrok` and a
// `tools/buildsrv` process

fn run_apps_script(board: &str, script: &str) -> PathBuf {
    let dir = tmp_dir().join(format!("buildsrv_{board}"));
    std::fs::create_dir_all(&dir).unwrap();
    let builds = Buildsrv::start(&dir.join("cache"), &dir.join("buildsrv.log"));
    // (the scripts use the simulator's own `find-text` on a picture the bot took)
    let hostsim = format!("HOSTSIM={}", env!("CARGO_BIN_EXE_hostsim"));
    run_fake_script_with(
        board,
        "apps",
        script,
        &[
            "--build-url",
            &builds.url,
            "--var",
            "FAKE_HTTPS={https}",
            "--var",
            &hostsim,
        ],
    )
}

#[test]
fn core2_v13_apps_script_over_tls() {
    let out = run_apps_script("core2-v13", "core2-v13_apps.txt");
    for moment in [
        "1_run",
        "2_pressed",
        "2_shot",
        "3_home",
        "3_dev",
        "4_after_restart",
        "5_hog_a",
        "6_menu",
        "7_home_again",
        "8_clock",
    ] {
        let shot = format!("core2_apps_{moment}.png");
        assert!(out.join(&shot).exists(), "{shot} was written");
    }
    assert!(!out.join("failure.png").exists());
}

#[test]
fn epaper_1in54_v2_apps_script_over_tls_with_keys_only() {
    let out = run_apps_script("epaper-1in54-v2", "epaper-1in54-v2_apps.txt");
    for moment in [
        "1_run",
        "2_pressed",
        "2_shot",
        "3_home",
        "3_dev",
        "4_after_restart",
        "5_hog_a",
        "6_menu",
        "7_home_again",
        "8_clock",
    ] {
        let shot = format!("epaper_apps_{moment}.png");
        assert!(out.join(&shot).exists(), "{shot} was written");
    }
    assert!(!out.join("failure.png").exists());
}

//! End-to-end test of the web path: the *built* page / WebAssembly encoder
//! runs under node (same glue code and call sequence as in the browser),
//! writes a WAV, and the native receiver must recover the password.
//!
//! Needs `web/wifi/dist/` (run `web/wifi/build.sh`) and node. Without them
//! the tests are skipped with a note, unless `SONIC_REQUIRE_WEB=1` is set
//! (`web/wifi/test/run.sh` builds the page and sets it).
use std::path::{Path, PathBuf};
use std::process::Command;

use sonic::sim::{resample, typical_room, SimRng};
use sonic::{crypto, DeviceKey, DeviceSession, Modem, DEFAULT_BASE_URL};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn node() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(n) = std::env::var("NODE") {
        candidates.push(n.into());
    }
    candidates.push("node".into());
    if let Ok(home) = std::env::var("HOME") {
        candidates.push(Path::new(&home).join(".local/bin/node"));
    }
    candidates.into_iter().find(|c| Command::new(c).arg("--version").output().map(|o| o.status.success()).unwrap_or(false))
}

/// Returns `(node, web/wifi dir)` or `None` if the test has to be skipped.
fn setup() -> Option<(PathBuf, PathBuf)> {
    let web = repo_root().join("web/wifi");
    let required = std::env::var("SONIC_REQUIRE_WEB").map(|v| v == "1").unwrap_or(false);
    let missing = if !web.join("dist/sonic.wasm").exists() || !web.join("dist/index.html").exists() {
        "web/wifi/dist is missing (run web/wifi/build.sh)"
    } else if node().is_none() {
        "node not found (set NODE=/path/to/node)"
    } else {
        return Some((node().unwrap(), web));
    };
    if required {
        panic!("{missing}");
    }
    eprintln!("SKIPPED: {missing}");
    None
}

fn run(node: &Path, script: &Path, args: &[&str]) -> String {
    let out = Command::new(node).arg(script).args(args).output().expect("node runs");
    assert!(
        out.status.success(),
        "{} failed: {}",
        script.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// 16-bit mono WAV as written by the wasm module → (samples in ±1, rate).
fn read_wav(path: &Path) -> (Vec<f32>, u32) {
    let b = std::fs::read(path).unwrap();
    assert_eq!(&b[..4], b"RIFF");
    assert_eq!(&b[8..16], b"WAVEfmt ");
    assert_eq!(u16::from_le_bytes([b[20], b[21]]), 1, "PCM");
    assert_eq!(u16::from_le_bytes([b[22], b[23]]), 1, "mono");
    let rate = u32::from_le_bytes([b[24], b[25], b[26], b[27]]);
    assert_eq!(u16::from_le_bytes([b[34], b[35]]), 16, "16 bit");
    assert_eq!(&b[36..40], b"data");
    let len = u32::from_le_bytes([b[40], b[41], b[42], b[43]]) as usize;
    assert_eq!(b.len(), 44 + len);
    let x = b[44..].as_chunks::<2>().0.iter().map(|s| i16::from_le_bytes(*s) as f32 / 32768.0).collect();
    (x, rate)
}

fn receive(session: &mut DeviceSession, pcm: &[i16]) -> Option<sonic::Password> {
    let mut got = None;
    for chunk in pcm.chunks(256) {
        if let Some(pw) = session.push(chunk) {
            got = Some(pw);
        }
    }
    got
}

fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sonic-web-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

#[test]
fn wasm_encoder_to_native_receiver() {
    let Some((node, web)) = setup() else { return };
    let cases: [(&str, &str, u32); 5] = [
        ("HomeNet", "correct horse", 48_000),
        ("Кафе «Уют» 5G", "пароль-от-вайфая", 44_100),
        ("", "12345678", 48_000),
        ("open net", "", 16_000),
        ("ExampleNet-2", "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", 48_000),
    ];
    // both sounds for this crate's station (the chime by default), the classic one for a link of
    // firmware before the chime
    for (i, (ssid, password, rate)) in cases.into_iter().enumerate() {
        for (modem, arg) in [(Modem::Chime, ""), (Modem::Classic, "classic")] {
            let device = DeviceSession::from_secret_bytes([0x40 + i as u8; 32], ssid.as_bytes()).unwrap();
            encode_and_receive(&node, &web, device, i, ssid, password, rate, modem, arg, false);
        }
        let device = DeviceSession::from_secret_bytes([0x60 + i as u8; 32], ssid.as_bytes()).unwrap();
        encode_and_receive(&node, &web, device, i, ssid, password, rate, Modem::Classic, "", true);
    }
}

#[test]
fn old_links_get_only_the_classic_sound() {
    let Some((node, web)) = setup() else { return };
    let device = DeviceSession::from_secret_bytes([0x71; 32], b"HomeNet").unwrap();
    let old = old_link(&device);
    let wav = tmp("old-chime.wav");
    let report = run(&node, &web.join("test/encode.cjs"), &[&old, "12345678", wav.to_str().unwrap(), "48000", "chime"]);
    assert!(report.contains("\"modems\":[\"classic\"]") && report.contains("\"error\":\"modem\""), "{report}");
    let new = device.url(DEFAULT_BASE_URL);
    let report = run(&node, &web.join("test/encode.cjs"), &[&new, "12345678", wav.to_str().unwrap()]);
    assert!(report.contains("\"modems\":[\"chime\",\"classic\"],\"modem\":\"chime\""), "{report}");
}

/// The link firmware before the chime shows: no protocol version.
fn old_link(device: &DeviceSession) -> String {
    device.url(DEFAULT_BASE_URL).replace("?v=2#", "#")
}

#[allow(clippy::too_many_arguments)]
fn encode_and_receive(
    node: &Path,
    web: &Path,
    mut device: DeviceSession,
    i: usize,
    ssid: &str,
    password: &str,
    rate: u32,
    modem: Modem,
    arg: &str,
    old: bool,
) {
    let url = if old { old_link(&device) } else { device.url(DEFAULT_BASE_URL) };
    let wav = tmp(&format!("enc{i}-{modem:?}-{old}.wav"));
    // a fixed ephemeral key per case: reception through the simulated room depends on the sound,
    // and a fresh key every run made this test pass or fail by chance
    let modem_arg = if arg.is_empty() { if old { "classic" } else { "chime" } } else { arg };
    let seed = format!("{:02x}", 0x20 + i as u8).repeat(32);
    let report = run(node, &web.join("test/encode.cjs"), &[&url, password, wav.to_str().unwrap(), &rate.to_string(), modem_arg, &seed]);
    assert!(report.contains(&format!("\"ssid\":{}", serde_free_json_string(ssid))), "{report}");
    let name = if modem == Modem::Chime { "chime" } else { "classic" };
    assert!(report.contains(&format!("\"modem\":\"{name}\"")), "{report}");

    let (x, wav_rate) = read_wav(&wav);
    assert_eq!(wav_rate, rate);
    let duration_ms = x.len() as u64 * 1000 / rate as u64;
    assert_eq!(duration_ms as u32, modem.frame_duration_ms(crypto::frame_len(password.len())));
    assert!(report.contains(&format!("\"durationMs\":{duration_ms}")), "{report}");

    // (a) ideal path: plain resampling to the device rate, as the firmware emulator would do
    let x16 = if rate == 16_000 { x.clone() } else { resample(&x, 16_000.0 / rate as f64) };
    let mut pcm = vec![0i16; 5000];
    pcm.extend(x16.iter().map(|v| (v * 20000.0) as i16));
    pcm.extend([0i16; 3000]);
    let got = receive(&mut device, &pcm).unwrap_or_else(|| panic!("case {i} {modem:?}: not received (clean)"));
    assert_eq!(got.as_bytes(), password.as_bytes(), "case {i}");

    // (b) through the simulated loudspeaker / room / microphone
    let mut ch = typical_room();
    ch.tx_rate = rate;
    let pcm = ch.apply(&x, &mut SimRng::new(77 + i as u64));
    let got = receive(&mut device, &pcm).unwrap_or_else(|| panic!("case {i}: not received (room)"));
    assert_eq!(got.as_bytes(), password.as_bytes(), "case {i}");
    assert_eq!(device.auth_failures(), 0);
    assert_eq!(device.receiver().last_frame_info().unwrap().modem, modem, "case {i}");
}

/// JSON string literal for the simple strings used here (no escapes needed
/// except the quotes themselves and non-ASCII, which JSON.stringify leaves as is).
fn serde_free_json_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

#[test]
fn built_page_script_in_fake_dom() {
    let Some((node, web)) = setup() else { return };
    let mut device = DeviceSession::from_secret_bytes([0x51; 32], "Домашняя сеть".as_bytes()).unwrap();
    let url = device.url(DEFAULT_BASE_URL);
    let wav = tmp("page.wav");
    let report = run(&node, &web.join("test/page.cjs"), &[&url, "p@ss w0rd/пароль", wav.to_str().unwrap()]);
    for needle in [
        "\"title\":\"MicroStation Wi-Fi setup\"",
        "\"fatal\":null",
        "\"ssid\":\"Домашняя сеть\"",
        // (a password of 22 bytes: a 72-byte frame)
        "\"hint\":\"The sound takes about 13 seconds.\"",
        "\"alt\":\"Room is noisy? Use the classic sound · 7 s\"",
        "\"state\":\"playing\"",
        "\"replayIdentical\":true",
        "\"changedDiffers\":true",
        "\"altState\":\"playing\"",
        "\"afterAlt\":{\"hint\":\"The sound takes about 7 seconds.\",\"alt\":\"Use the chime instead · 13 s\"}",
    ] {
        assert!(report.contains(needle), "missing {needle} in {report}");
    }
    // the Play button's sound is the chime, the quiet action's the classic one: both decode
    let ch = typical_room();
    for (file, modem) in [(wav.clone(), Modem::Chime), (tmp("page.alt.wav"), Modem::Classic)] {
        let (x, rate) = read_wav(&file);
        assert_eq!(rate, 48_000);
        let mut device = DeviceSession::from_secret_bytes([0x51; 32], "Домашняя сеть".as_bytes()).unwrap();
        let pcm = ch.apply(&x, &mut SimRng::new(5));
        let got = receive(&mut device, &pcm).expect("password from the page");
        assert_eq!(got.as_str(), Some("p@ss w0rd/пароль"));
        assert_eq!(device.receiver().last_frame_info().unwrap().modem, modem);
    }

    // a link of firmware before the chime: the classic sound only, no other action
    let old = old_link(&device);
    let report = run(&node, &web.join("test/page.cjs"), &[&old, "p@ss w0rd/пароль", wav.to_str().unwrap()]);
    for needle in ["\"hint\":\"The sound takes about 7 seconds.\"", "\"alt\":null", "\"state\":\"playing\""] {
        assert!(report.contains(needle), "missing {needle} in {report}");
    }
    assert!(!report.contains("altState"), "{report}");
    let (x, _) = read_wav(&wav);
    assert_eq!(x.len() as u64 * 1000 / 48_000, Modem::Classic.frame_duration_ms(72) as u64);
    let pcm = ch.apply(&x, &mut SimRng::new(6));
    let got = receive(&mut device, &pcm).expect("password from the page (old link)");
    assert_eq!(got.as_str(), Some("p@ss w0rd/пароль"));
    assert_eq!(device.receiver().last_frame_info().unwrap().modem, Modem::Classic);

    // no SSID in the link, and the error screens
    let bare = sonic::url::build_url(DEFAULT_BASE_URL, device.key().public_key(), b"");
    let report = run(&node, &web.join("test/page.cjs"), &[&bare, "12345678", wav.to_str().unwrap()]);
    assert!(report.contains("\"ssid\":null") && report.contains("\"state\":\"playing\""), "{report}");
    let report = run(&node, &web.join("test/page.cjs"), &[DEFAULT_BASE_URL, "x"]);
    assert!(report.contains("scanning the QR code"), "{report}");
    let report = run(&node, &web.join("test/page.cjs"), &[&format!("{DEFAULT_BASE_URL}#{}", "!".repeat(50)), "x"]);
    assert!(report.contains("link is damaged"), "{report}");
    let report = run(&node, &web.join("test/page.cjs"), &[&bare, &"x".repeat(65)]);
    assert!(report.contains("\"disabled\":true") && report.contains("at most 64 bytes"), "{report}");
}

#[test]
fn crypto_matches_independent_implementation() {
    // node's OpenSSL-backed X25519 / HKDF / ChaCha20-Poly1305 must produce
    // byte-identical frames: validates the construction in the design doc.
    let Some((node, web)) = setup() else { return };
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let mut rng = SimRng::new(99);
    for (ssid, password) in [("HomeNet", "hunter2"), ("", ""), ("сеть", "0123456789abcdef"), ("x", &"z".repeat(64))] {
        let mut secret = [0u8; 32];
        let mut eph = [0u8; 32];
        rng.bytes(&mut secret);
        rng.bytes(&mut eph);
        let device = DeviceKey::from_secret_bytes(secret);
        let frame = crypto::seal(device.public_key(), ssid.as_bytes(), password.as_bytes(), eph).unwrap();
        let reference = run(
            &node,
            &web.join("test/crypto-ref.cjs"),
            &[&hex(device.public_key()), &hex(&eph), &hex(ssid.as_bytes()), &hex(password.as_bytes())],
        );
        assert_eq!(reference.trim(), hex(&frame), "ssid {ssid:?}");
        assert_eq!(device.open(ssid.as_bytes(), &frame).unwrap().as_bytes(), password.as_bytes());
    }
}

//! Sign-in, the skill and the remote computer on the host: the station's tasks on the mock
//! platform, talking over real TCP to an in-process `fakegrok`.
//!
//! These tests run in real time (a long-poll has no end virtual time could wait for). The
//! fake refuses requests that break their header profile (`strict_headers`, strict checksum)
//! and every test ends with "no protocol violations".
//!
//! For a look at what happens: `CLOUD_SHOTS=<dir>` saves the glass at the interesting moments
//! as PNG files (one folder per test), `CLOUD_ECHO=1` prints the shell commands and their
//! output, `STATION_LOG=1` the station's log.

mod common;

use std::time::Duration;

use embassy_futures::join::join;
use fakegrok::computer::{generate_bytes, EnqueueSpec, WatchEnd};
use fakegrok::skills::SkillsMode;
use grokclient::computer::frames;
use serde_json::json;
use station::platform::Key;
use station::settings::{Permission, Settings};
use stationsim::{log_lines, Ctl, FrameBuf, Outcome, World};
use station::{skill_text, Exit};
use uikit::strings::EN as T;
use uimodel::{Model, PermissionMode, RemoteActivity, SignInFail, SignInModel, SkillState};

use common::*;

/// The fake's three fixture bots; all of them are the user's own, so all get the skill.
const BOTS: [&str; 3] = ["bot_main_0001", "bot_research_0002", "bot_box_0003"];

/// The "Bot access" setting in the store. (Inside a script; `run` must not be nested.)
async fn stored_permission(world: &World) -> Permission {
    Settings::load(&mut world.kv_dev()).await.permission
}

fn skill_models(c: &Ctl<'_>) -> Vec<SkillState> {
    c.models()
        .into_iter()
        .filter_map(|m| {
            if let Model::Skill(s) = m {
                Some(s)
            } else {
                None
            }
        })
        .collect()
}

fn remote_models(c: &Ctl<'_>) -> Vec<RemoteActivity> {
    c.models()
        .into_iter()
        .filter_map(|m| {
            if let Model::Remote(r) = m {
                Some(r)
            } else {
                None
            }
        })
        .collect()
}

fn permission_models(c: &Ctl<'_>) -> Vec<Option<uimodel::PermissionRequest>> {
    c.models()
        .into_iter()
        .filter_map(|m| {
            if let Model::Permission(p) = m {
                Some(p)
            } else {
                None
            }
        })
        .collect()
}

/// A PNG file's pixels as RGB565, the panel's own format. (The shell's PNG encoder widens a
/// channel by repeating its top bits, `FrameBuf::rgb` scales it; both keep the five or six
/// bits, so this comparison is exact whichever is used.)
fn decode_png(bytes: &[u8]) -> (usize, usize, Vec<u16>) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("station-cloud-{}-{n}.png", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    let out = stationsim::read_png(&path);
    let _ = std::fs::remove_file(&path);
    let (w, h, rgb) = out.unwrap_or_else(|| {
        panic!(
            "not a PNG: {} bytes starting {:02x?}",
            bytes.len(),
            &bytes[..bytes.len().min(16)]
        )
    });
    let px = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| ((p[0] as u16 >> 3) << 11) | ((p[1] as u16 >> 2) << 5) | (p[2] as u16 >> 3))
        .collect();
    (w, h, px)
}

// ------------------------------------------------------------------------------------------
// The first test: sign-in and the basics of the shell

#[test]
fn sign_in_then_the_bot_uses_the_shell() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        assert!(c
            .wait_log("cloud: online as a computer", 20_000)
            .await
            .is_some());
        let ls = lab.sh("ls -la /").await;
        assert_eq!(ls.exit_code, Some(0), "{ls:?}");
        for name in ["README.md", "API.md", "tmp", "dev", "proc", "home", "apps"] {
            assert!(ls.stdout.contains(name), "{name} in:\n{}", ls.stdout);
        }
        let readme = lab.sh("cat /README.md").await;
        assert!(readme.stdout.len() > 500 && readme.exit_code == Some(0));
        let help = lab.sh("help").await;
        assert!(help.stdout.contains("screenshot") && help.stdout.contains("curl"));
        // the chip and the board, from BoardCaps
        assert_eq!(lab.ok("uname -m -o").await, "esp32 core2-v13\n");
        // a heredoc write on the flash filesystem, read back through the Read request
        let wr = lab
            .sh("cat > /home/note.txt <<'EOF'\nline one\nline two\nEOF\nwc -l /home/note.txt")
            .await;
        assert_eq!(wr.exit_code, Some(0), "{wr:?}");
        assert!(wr.stdout.trim_start().starts_with('2'));
        let rd = lab.request(EnqueueSpec::read("/home/note.txt")).await;
        assert!(format!("{:?}", rd.result).contains("line one"), "{rd:?}");
        let missing = lab.sh("nosuchcommand").await;
        assert_eq!(missing.exit_code, Some(127));
        assert_eq!(
            c.world.device_unix().map(|t| t > 1_700_000_000),
            Some(true),
            "the clock came from the server"
        );
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 1–3: the skill and the account

/// What the fake stores as the station's skill on a bot.
fn assert_skill_on(lab: &Lab, bot: &str) -> String {
    let skills = lab.fake.skills(bot);
    assert_eq!(skills.len(), 1, "{bot}: {skills:?}");
    let s = &skills[0];
    let id = s
        .name
        .strip_prefix("microstation-")
        .unwrap_or_else(|| panic!("skill name {:?}", s.name));
    assert!(
        id.len() == 4
            && id
                .chars()
                .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()),
        "skill name {:?}",
        s.name
    );
    let marker = skill_text::version_marker();
    assert_eq!(
        s.content.matches(marker.as_str()).count(),
        1,
        "the version marker, once:\n{}",
        s.content
    );
    assert!(
        s.content.contains("help") && s.content.contains("/README.md"),
        "{}",
        s.content
    );
    assert!(!s.description.is_empty());
    assert_eq!(s.writes, 1);
    s.name.clone()
}

#[test]
fn skill_yes_adds_the_skill_to_the_bots() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    let out = lab.go(async |c| {
        lab.sign_in(c, true).await;
        let names: Vec<String> = BOTS.iter().map(|bot| assert_skill_on(&lab, bot)).collect();
        assert!(
            names.iter().all(|n| *n == names[0]),
            "one name on every bot: {names:?}"
        );
        let states = skill_models(c);
        assert!(states.contains(&SkillState::Installing), "{states:?}");
        assert_eq!(
            states.last(),
            Some(&SkillState::Installed {
                update_available: false
            }),
            "{states:?}"
        );
        assert!(
            lab.fake.sent_messages().is_empty(),
            "nothing was written into a chat"
        );
        // the machine the skill is named after is the one that registers
        let machine = lab.machine().await;
        let label = lab.fake.computer("first").unwrap()["label"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(!machine.is_empty() && !label.is_empty());
        // Settings shows it
        open_settings(c).await;
        assert!(c.scroll_to_text(T.skill_title).await);
        c.settle(2000).await;
        shot(c, "settings_skill_installed");
        assert!(c.sees(T.skill_on) && !c.sees(T.skill_off));
        reboot(c).await;
    });
    assert_eq!(out, Outcome::Exit(Exit::Reboot));
    // the station remembers: nothing is asked or written again
    let before = log_lines().len();
    lab.go(async |c| {
        assert!(c
            .wait_log("cloud: online as a computer", 20_000)
            .await
            .is_some());
        let log = log_lines()[before..].join("\n");
        assert!(
            !log.contains("ui: route Skill") && !log.contains("skill:"),
            "{log}"
        );
        open_settings(c).await;
        assert_eq!(
            skill_models(c).last(),
            Some(&SkillState::Installed {
                update_available: false
            })
        );
        for bot in BOTS {
            assert_skill_on(&lab, bot);
        }
    })
    .unwrap();
    assert_eq!(
        lab.fake.skill_calls().get("add"),
        Some(&3),
        "{:?}",
        lab.fake.skill_calls()
    );
    lab.no_violations();
}

#[test]
fn skill_is_added_and_removed_from_settings() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        // Settings → Bot skill → Yes
        open_settings(c).await;
        assert!(c.scroll_to_text(T.skill_title).await);
        assert!(c.tap_text(T.skill_title).await);
        assert!(c.wait_log("ui: route Skill", 3000).await.is_some());
        c.settle(2000).await;
        shot(c, "skill_from_settings");
        assert!(c.tap_text(T.yes).await);
        assert!(
            c.wait_until(10_000, || skill_models(c).last()
                == Some(&SkillState::Installed {
                    update_available: false
                }))
            .await,
            "{:?}",
            skill_models(c)
        );
        let name = assert_skill_on(&lab, BOTS[0]);
        c.settle(3000).await;
        shot(c, "skill_installed");
        // the station keeps working as a computer meanwhile
        assert_eq!(lab.ok("echo hi").await, "hi\n");

        // ... → Remove
        if !c.sees(T.skill_remove) {
            // the confirmation page has no buttons: back to Settings and in again
            c.key(Key::A, 80).await;
            assert!(
                c.wait_text(T.skill_on, 3000).await,
                "Settings shows the skill as installed"
            );
            assert!(c.tap_text(T.skill_title).await);
            assert!(c.wait_text(T.skill_remove, 3000).await);
        }
        c.settle(2000).await;
        shot(c, "skill_manage");
        assert!(c.tap_text(T.skill_remove).await);
        assert!(
            c.wait_until(10_000, || skill_models(c).last()
                == Some(&SkillState::NotInstalled))
                .await,
            "{:?}",
            skill_models(c)
        );
        assert!(skill_models(c).contains(&SkillState::Removing));
        for bot in BOTS {
            assert!(lab.fake.skills(bot).is_empty(), "{name} is gone from {bot}");
        }
        assert_eq!(lab.fake.skill_calls().get("remove"), Some(&3));
        assert!(lab.fake.sent_messages().is_empty());
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn skill_skip_stores_nothing_and_is_not_asked_again() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        assert!(c
            .wait_log("cloud: online as a computer", 20_000)
            .await
            .is_some());
        for bot in BOTS {
            assert!(lab.fake.skills(bot).is_empty());
        }
        assert!(
            lab.fake.skill_calls().is_empty(),
            "no skill RPC at all: {:?}",
            lab.fake.skill_calls()
        );
        assert_eq!(skill_models(c).last(), Some(&SkillState::NotInstalled));
        open_settings(c).await;
        assert!(c.scroll_to_text(T.skill_title).await);
        c.settle(2000).await;
        assert!(c.sees(T.skill_off));
        reboot(c).await;
    });
    assert_eq!(out, Outcome::Exit(Exit::Reboot));
    let before = log_lines().len();
    lab.go(async |c| {
        assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
        assert_eq!(lab.ok("echo back").await, "back\n");
        let log = log_lines()[before..].join("\n");
        assert!(
            !log.contains("ui: route Skill") && !log.contains("ui: route SignIn"),
            "{log}"
        );
    })
    .unwrap();
    assert!(lab.fake.skill_calls().is_empty());
    lab.no_violations();
}

#[test]
fn a_bot_that_refuses_the_skill_is_asked_in_its_chat() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.fake
        .set_skills_mode(BOTS[0], SkillsMode::RefusedPrivate);
    lab.go(async |c| {
        lab.sign_in(c, true).await;
        // the other bots took the skill through the RPC
        let name = assert_skill_on(&lab, BOTS[1]);
        assert_eq!(assert_skill_on(&lab, BOTS[2]), name);
        assert!(lab.fake.skills(BOTS[0]).is_empty());
        let sent = lab.fake.sent_messages();
        assert_eq!(
            sent.len(),
            1,
            "one message, in the refusing bot's chat: {sent:#?}"
        );
        assert_eq!(sent[0]["agent_id"], BOTS[0]);
        let text = sent[0]["text"].as_str().unwrap();
        assert!(text.starts_with("Learn a new skill: "), "{text}");
        assert!(text.contains(&format!("\"{name}\"")), "{text}");
        assert!(text.contains("-----BEGIN SKILL-----") && text.ends_with("-----END SKILL-----"));
        assert_eq!(
            text.matches(skill_text::version_marker().as_str()).count(),
            1
        );
        assert_eq!(
            skill_models(c).last(),
            Some(&SkillState::Installed {
                update_available: false
            })
        );
        // being a computer does not repeat it
        assert_eq!(lab.ok("echo hi").await, "hi\n");
        c.sleep(500).await;
        assert_eq!(lab.fake.sent_messages().len(), 1);
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn sign_out_removes_the_skill_and_the_tokens() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        let first_url = lab.login_url(c).await;
        assert_eq!(lab.fake.approve_all(), 1);
        assert!(c.wait_log("ui: route Skill", 20_000).await.is_some());
        c.settle(3000).await;
        assert!(c.tap_text(T.yes).await);
        assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
        let machine = lab.machine().await;
        assert_skill_on(&lab, BOTS[0]);
        assert!(c.world.kv.borrow().map.contains_key("session"));

        // Settings → Account → Sign out (confirmed)
        open_settings(c).await;
        c.settle(2000).await;
        shot(c, "settings");
        assert!(c.tap_text(T.set_account).await);
        assert!(
            c.wait_text("station@example.invalid", 3000).await,
            "the account page names the user"
        );
        c.settle(2000).await;
        shot(c, "account");
        assert!(c.tap_text(T.set_sign_out).await);
        c.settle(2000).await;
        shot(c, "sign_out_dialog");
        assert_eq!(
            c.actions()
                .iter()
                .filter(|a| **a == uimodel::Action::SignOut)
                .count(),
            0,
            "not before the confirmation"
        );
        tap_last(c, T.set_sign_out).await;
        assert!(c.wait_log("cloud: signed out", 20_000).await.is_some());
        for bot in BOTS {
            assert!(
                lab.fake.skills(bot).is_empty(),
                "the skill is gone from {bot}"
            );
        }
        assert!(
            !c.world.kv.borrow().map.contains_key("session"),
            "the tokens are gone from the store"
        );
        assert!(
            lab.on_fake(|h, f| h.block_on(f.wait_offline("first", Duration::from_secs(10))))
                .await,
            "the computer went offline"
        );

        // the sign-in screen again, with a new code; signing in works
        assert!(c.wait_log("ui: route SignIn", 10_000).await.is_some());
        let second_url = lab.login_url(c).await;
        assert_ne!(first_url, second_url);
        shot(c, "signin_again");
        assert_eq!(lab.fake.approve_all(), 1);
        assert!(c.wait_log("cloud: signed in", 20_000).await.is_some());
        // a new account for the station: the skill question is asked again
        assert!(c.wait_log("ui: route Skill", 10_000).await.is_some());
        c.settle(3000).await;
        assert!(c.tap_text(T.skill_later).await);
        assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
        assert_eq!(lab.machine().await, machine, "the same computer");
        assert_eq!(lab.ok("echo again").await, "again\n");
        assert!(c.world.kv.borrow().map.contains_key("session"));
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 4–7: files, the screen, input, cancellation

#[test]
fn a_big_file_survives_upload_download_and_a_reboot() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    let data = generate_bytes(2 * 1024 * 1024, 7);
    let mut machine = String::new();
    let mut sha = String::new();
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        machine = lab.machine().await;
        lab.ok("cat > /home/note.txt <<'EOF'\nline one\nline two\nEOF")
            .await;
        let up = lab
            .request(EnqueueSpec::upload("/home/big.bin", &data))
            .await;
        assert_eq!(up.outcome.as_deref(), Some("ok"), "{:?}", up.error);
        assert_eq!(up.upload_bytes, Some(data.len() as u64));
        sha = up.upload_sha256.clone().unwrap();
        let down = lab.request(EnqueueSpec::download("/home/big.bin")).await;
        assert_eq!(down.outcome.as_deref(), Some("ok"), "{:?}", down.error);
        assert_eq!(down.file_bytes, data.len() as u64);
        assert_eq!(down.file_sha256.as_deref(), Some(sha.as_str()));
        assert!(down.file == data);
        let ls = lab.ok("ls -l /home").await;
        assert!(
            ls.lines()
                .any(|l| l.contains("big.bin") && l.contains("2097152")),
            "{ls}"
        );
        let df = lab.ok("df /home").await;
        let used: u64 = df
            .lines()
            .nth(1)
            .and_then(|l| l.split_whitespace().nth(2))
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("df output:\n{df}"));
        assert!(
            used >= 2048,
            "df counts the file (1K blocks used: {used}):\n{df}"
        );
        reboot(c).await;
    });
    assert_eq!(out, Outcome::Exit(Exit::Reboot));
    let before = log_lines().len();
    lab.go(async |c| {
        assert!(c.wait_log("cloud: signed in", 20_000).await.is_some());
        assert!(c
            .wait_log("cloud: online as a computer", 20_000)
            .await
            .is_some());
        assert_eq!(
            lab.machine().await,
            machine,
            "the station registered as the same machine"
        );
        let log = log_lines()[before..].join("\n");
        assert!(
            !log.contains("ui: route SignIn") && !log.contains("signin:"),
            "no sign-in after a reboot:\n{log}"
        );
        let down = lab.request(EnqueueSpec::download("/home/big.bin")).await;
        assert_eq!(
            down.file_sha256.as_deref(),
            Some(sha.as_str()),
            "the file is intact after the reboot"
        );
        assert_eq!(lab.ok("cat /home/note.txt").await, "line one\nline two\n");
    })
    .unwrap();
    assert_eq!(
        lab.fake.logins().len(),
        1,
        "one login in the station's life"
    );
    lab.no_violations();
}

#[test]
fn screenshots_show_the_glass() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let help = lab.ok("help screenshot").await;
        assert!(help.contains("screenshot [file.png|file.bmp]"), "{help}");
        c.settle(5000).await;

        // the command; the toast makes this moment's picture different from any earlier one
        // and has stopped moving when the picture is taken
        let (shot_cmd, seen) =
            frames_during(c, lab.sh("notify marker; sleep 1; screenshot /tmp/s.png")).await;
        assert_eq!(shot_cmd.exit_code, Some(0), "{shot_cmd:?}");
        let file = lab.request(EnqueueSpec::download("/tmp/s.png")).await;
        let (w, h, px) = decode_png(&file.file);
        assert_eq!((w, h), (320, 240));
        let at = seen.iter().position(|f| f.px == px);
        assert!(
            at.is_some(),
            "the screenshot is, pixel for pixel, a picture the glass showed ({} candidates)",
            seen.len()
        );
        let picture = FrameBuf { w, h, px };
        let toast = |f: &FrameBuf| !stationsim::find_text(f, "marker").is_empty();
        assert!(
            toast(&picture) && !toast(&seen[0]),
            "it is the picture at the time of the command"
        );

        // the device node, through a download
        c.settle(5000).await;
        let (node, seen) =
            frames_during(c, lab.request(EnqueueSpec::download("/dev/screen.png"))).await;
        assert_eq!(node.outcome.as_deref(), Some("ok"), "{:?}", node.error);
        let (w, h, px) = decode_png(&node.file);
        assert_eq!((w, h), (320, 240));
        assert!(
            seen.iter().any(|f| f.px == px),
            "/dev/screen.png is a picture the glass showed ({} candidates)",
            seen.len()
        );
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn the_bot_taps_and_presses_keys() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let png =
            async |path: &str| decode_png(&lab.request(EnqueueSpec::download(path)).await.file).2;
        lab.ok("screenshot /tmp/home.png").await;

        // key C on the home screen: Settings
        lab.ok("key C").await;
        assert!(c.wait_log("ui: route Settings", 3000).await.is_some());
        assert!(c.wait_text(T.set_brightness, 3000).await);
        lab.ok("screenshot /tmp/settings.png").await;
        assert!(
            png("/tmp/home.png").await != png("/tmp/settings.png").await,
            "the bot sees the new screen"
        );

        // a tap on a row of the list: About
        assert!(c.scroll_to_text(T.set_about).await);
        c.settle(2000).await;
        let row = c.find_text(T.set_about)[0];
        lab.ok(&format!("tap {} {}", row.cx(), row.cy())).await;
        assert!(c.wait_text(T.about_ram, 3000).await, "the tap opened About");
        lab.ok("screenshot /tmp/about.png").await;
        assert!(png("/tmp/settings.png").await != png("/tmp/about.png").await);

        // key A: back, twice, to the home screen
        lab.ok("key A; key A").await;
        assert!(c.wait_log("ui: route Home", 3000).await.is_some());
        // a tap anywhere on the home screen opens the chats
        lab.ok("tap 160 120").await;
        assert!(c.wait_log("ui: route Bots", 3000).await.is_some());
        let bad = lab.sh("tap 1").await;
        assert_ne!(bad.exit_code, Some(0));
        assert!(bad.stderr.contains("usage: tap X Y"), "{bad:?}");
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn a_running_command_is_cancelled() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        let machine = lab.machine().await;
        let nap = lab
            .fake
            .enqueue(
                &machine,
                EnqueueSpec::shell("sleep 30; echo late > /home/late.txt"),
            )
            .unwrap();
        assert!(c.wait_log("cloud: request ", 10_000).await.is_some());
        c.sleep(300).await;
        let t0 = std::time::Instant::now();
        lab.fake
            .enqueue(&machine, EnqueueSpec::cancel(&nap))
            .unwrap();
        let r = lab.done(&nap).await;
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "cancelled quickly: {:?}",
            t0.elapsed()
        );
        let exit = r
            .exit
            .clone()
            .unwrap_or_else(|| panic!("an exit event: {r:?}"));
        assert_eq!(
            (&exit["aborted"], &exit["abortReason"]),
            (&json!(true), &json!("SHELL_ABORT_REASON_USER_ABORT")),
            "{exit}"
        );
        assert!(r.cancel_requested);
        // the shell is free again and the rest of the command line did not run
        assert_eq!(lab.ok("echo ok").await, "ok\n");
        assert!(!lab.ok("ls /home").await.contains("late.txt"));
        assert_eq!(remote_models(c).last(), Some(&RemoteActivity::Idle));
    })
    .unwrap();
    lab.no_violations();
}

/// Production's shell requests carry a soft time-out of 30 s whose behaviour is "move to the
/// background" and a hard one of 24 h (live, 2026-12). A command that outlives the soft
/// time-out goes on as a job: the bot is told so (not "aborted"), the shell is free for the
/// next request, the job's output is in `/tmp/terminals`, and the hard time-out still ends
/// what runs too long.
#[test]
fn a_command_that_outlives_its_soft_timeout_goes_on_in_the_background() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        let shell = |command: &str, soft: u32, hard: u32| -> EnqueueSpec {
            serde_json::from_value(json!({
                "kind": "shell", "command": command, "timeout_ms": soft,
                "timeout_behavior": "background", "hard_timeout_ms": hard,
            }))
            .expect("a shell request")
        };
        // ---- quick: answered as ever
        let quick = lab.request(shell("echo quick", 30_000, 86_400_000)).await;
        assert_eq!(
            (quick.exit_code, quick.stdout.as_str()),
            (Some(0), "quick\n")
        );

        // ---- slow: after the soft time-out the request is answered "backgrounded"
        let t0 = std::time::Instant::now();
        let slow = lab
            .request(shell(
                "echo begun; sleep 3; echo late > /home/late.txt; echo done",
                1000,
                86_400_000,
            ))
            .await;
        let took = t0.elapsed();
        assert!(
            took >= Duration::from_millis(900) && took < Duration::from_millis(2800),
            "answered at the soft time-out, not at the command's end: {took:?}"
        );
        assert_eq!(slow.exit, None, "not an exit: {slow:?}");
        let result = slow.result.clone().unwrap_or_else(|| panic!("{slow:?}"));
        let job = result["backgrounded"]["shellId"]
            .as_u64()
            .or_else(|| result["backgrounded"]["shellId"].as_str()?.parse().ok())
            .unwrap_or_else(|| panic!("a job id: {result}"));
        assert_eq!(
            result["backgrounded"]["reason"], "SHELL_BACKGROUND_REASON_TIMEOUT",
            "{result}"
        );
        assert_eq!(slow.stdout, "begun\n", "what it had printed by then");
        // the shell serves the next request while the job runs
        let jobs = lab.ok("jobs").await;
        assert!(jobs.contains("sleep 3"), "{jobs:?}");
        assert!(!lab.ok("ls /home").await.contains("late.txt"));
        // ... and the job finishes by itself: its effects and its output are there
        assert!(
            c.wait_until(8000, || true).await && {
                let mut seen = false;
                for _ in 0..40 {
                    if lab.ok("ls /home").await.contains("late.txt") {
                        seen = true;
                        break;
                    }
                    c.sleep(200).await;
                }
                seen
            },
            "the job ran to its end"
        );
        let log = lab.ok(&format!("cat /tmp/terminals/{job}.txt")).await;
        assert!(log.contains("done"), "the job's output: {log:?}");

        // ---- the hard time-out ends a job that was moved to the background
        let endless = lab
            .request(shell("sleep 60; echo never > /home/never.txt", 500, 2500))
            .await;
        assert!(
            endless
                .result
                .as_ref()
                .is_some_and(|r| r.get("backgrounded").is_some()),
            "{endless:?}"
        );
        let id = endless.result.as_ref().unwrap()["backgrounded"]["shellId"]
            .as_u64()
            .or_else(|| {
                endless.result.as_ref()?["backgrounded"]["shellId"]
                    .as_str()?
                    .parse()
                    .ok()
            })
            .expect("a job id");
        assert!(lab.ok("jobs").await.contains("sleep 60"));
        let t0 = std::time::Instant::now();
        // (`wait` returns when the job has ended: by the hard time-out, 2.5 s after its start)
        lab.sh(&format!("wait {id}")).await;
        assert!(
            t0.elapsed() < Duration::from_secs(6),
            "the hard time-out ended the job: waited {:?}",
            t0.elapsed()
        );
        let log = lab.ok(&format!("cat /tmp/terminals/{id}.txt")).await;
        assert!(log.contains("status: aborted"), "{log:?}");
        assert!(!lab.ok("ls /home").await.contains("never.txt"));
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 8: the permission dialog (a credential that leaves the decision to the station)

#[test]
fn local_ask_mode_prompts_on_the_screen() {
    let mut lab = Lab::with(
        stationsim::boards::CORE2_V13,
        json!({"server_authoritative": false}),
        Permission::Ask,
    );
    lab.cloud().prompt_timeout = embassy_time::Duration::from_secs(4);
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let hello = lab.fake.computer("first").unwrap()["hello"].clone();
        assert_eq!(
            (&hello["server_authoritative"], &hello["standing"]),
            (&json!(false), &json!("ask")),
            "{hello}"
        );
        let dialog = async |command: &str| {
            assert!(
                c.wait_text(T.perm_title, 10_000).await,
                "the dialog for {command:?}"
            );
            c.sleep(300).await;
            let asked = permission_models(c)
                .into_iter()
                .flatten()
                .next_back()
                .unwrap();
            assert_eq!(asked.kind, uimodel::PermissionKind::Exec);
            assert!(
                asked.detail.contains(command),
                "the dialog names the command: {asked:?}"
            );
            shot(c, "permission_dialog");
            // (a long command is cut at the edge of the dialog)
            let start: String = asked.detail.chars().take(20).collect();
            assert!(c.sees(&start), "the dialog shows {:?}", asked.detail);
            assert!(c.sees(T.perm_deny) && c.sees(T.perm_once) && c.sees(T.perm_always));
        };
        let gone = async || {
            assert!(
                c.wait_until(3000, || !c.sees(T.perm_title)).await,
                "the dialog is gone"
            );
        };

        // (a) allow once
        let (r, ()) = join(lab.sh("echo once"), async {
            dialog("echo once").await;
            shot(c, "permission");
            assert!(c.tap_text(T.perm_once).await);
        })
        .await;
        assert_eq!(
            (r.stdout.as_str(), r.exit_code),
            ("once\n", Some(0)),
            "{r:?}"
        );
        gone().await;

        // (b) deny: refused with the text for the agent, nothing ran
        let (r, ()) = join(lab.sh("echo no > /home/denied.txt"), async {
            dialog("echo no > /home/denied.txt").await;
            assert!(c.tap_text(T.perm_deny).await);
        })
        .await;
        assert_eq!(r.error.as_deref(), Some(frames::NOT_APPROVED), "{r:?}");
        assert_eq!(r.exit_code, None);
        gone().await;

        // (c) nobody answers: refused after the time-out, the dialog is withdrawn
        let t0 = std::time::Instant::now();
        let (r, ()) = join(
            lab.sh("echo late > /home/unanswered.txt"),
            dialog("echo late > /home/unanswered.txt"),
        )
        .await;
        assert_eq!(r.error.as_deref(), Some(frames::NOT_APPROVED), "{r:?}");
        let waited = t0.elapsed();
        assert!(
            waited >= Duration::from_millis(3900) && waited < Duration::from_secs(10),
            "refused after the prompt time-out: {waited:?}"
        );
        gone().await;
        assert_eq!(permission_models(c).last(), Some(&None), "withdrawn");
        assert_eq!(stored_permission(c.world).await, Permission::Ask);

        // (d) always: this request runs, later ones do not ask, the setting is stored
        let (r, ()) = join(lab.sh("echo always"), async {
            dialog("echo always").await;
            assert!(c.tap_text(T.perm_always).await);
        })
        .await;
        assert_eq!(r.stdout, "always\n", "{r:?}");
        gone().await;
        let asked = permission_models(c).len();
        let files = lab.ok("ls /home").await;
        assert!(
            !files.contains("denied.txt") && !files.contains("unanswered.txt"),
            "the refused commands did not run: {files}"
        );
        assert_eq!(permission_models(c).len(), asked, "no dialog any more");
        assert!(c.wait_log("station: settings saved", 5000).await.is_some());
        assert_eq!(
            stored_permission(c.world).await,
            Permission::Always,
            "the setting is saved"
        );
        open_settings(c).await;
        let settings = c
            .models()
            .into_iter()
            .filter_map(|m| {
                if let Model::Settings(s) = m {
                    Some(s)
                } else {
                    None
                }
            })
            .next_back()
            .unwrap();
        assert_eq!(settings.permission, PermissionMode::Always);
        reboot(c).await;
    });
    assert_eq!(out, Outcome::Exit(Exit::Reboot));
    lab.go(async |c| {
        assert!(c
            .wait_log("cloud: online as a computer", 20_000)
            .await
            .is_some());
        lab.machine().await;
        assert_eq!(lab.ok("echo still").await, "still\n");
        assert!(
            permission_models(c).is_empty(),
            "no dialog after the reboot"
        );
        assert_eq!(
            lab.fake.computer("first").unwrap()["hello"]["standing"],
            "always"
        );
        assert_eq!(stored_permission(c.world).await, Permission::Always);
    })
    .unwrap();
    lab.no_violations();
}

/// Settings → Bot access → one of the three answers.
async fn set_bot_access(c: &Ctl<'_>, answer: &str) {
    if !c.sees(T.set_account) && !c.sees(T.set_about) {
        open_settings(c).await;
    }
    assert!(c.scroll_to_text(T.set_permissions).await);
    assert!(c.tap_text(T.set_permissions).await);
    assert!(
        c.wait_until(3000, || c.find_text(T.set_perm_ask).len()
            + c.find_text(T.set_perm_never).len()
            >= 2)
            .await,
        "the three answers"
    );
    c.settle(2000).await;
    shot(c, "bot_access_dialog");
    tap_last(c, answer).await;
    c.settle(2000).await;
}

#[test]
fn bot_access_setting_decides_on_the_server() {
    // production: the server authorises requests with the mode the station pushes
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let server = || lab.fake.computer("first").unwrap()["permission"].clone();
        assert_eq!(server(), "always");
        assert_eq!(lab.ok("echo yes").await, "yes\n");

        set_bot_access(c, T.set_perm_never).await;
        assert_eq!(
            c.actions().last(),
            Some(&uimodel::Action::SetPermissionMode(PermissionMode::Never))
        );
        assert!(
            c.wait_until(5000, || server() == "never").await,
            "the server knows: {}",
            server()
        );
        let r = lab.sh("echo no > /home/no.txt").await;
        assert!(r.error.is_some() && r.exit_code.is_none(), "refused: {r:?}");
        assert!(
            permission_models(c).is_empty(),
            "no dialog with a server-authoritative credential"
        );

        set_bot_access(c, T.set_perm_ask).await;
        assert!(
            c.wait_until(5000, || server() == "ask").await,
            "{}",
            server()
        );
        let r = lab.sh("echo no > /home/no.txt").await;
        assert_eq!(
            r.error.as_deref(),
            Some(frames::NOT_APPROVED),
            "nobody approved it in the app: {r:?}"
        );
        // ... and with the user's approval in the app
        let r = lab
            .request(EnqueueSpec::shell("echo approved").authorized(false, true))
            .await;
        assert_eq!(r.stdout, "approved\n", "{r:?}");
        assert!(permission_models(c).is_empty());

        set_bot_access(c, T.set_perm_always).await;
        assert!(
            c.wait_until(5000, || server() == "always").await,
            "{}",
            server()
        );
        assert!(!lab.ok("ls /home").await.contains("no.txt"));
        assert!(c.wait_log("station: settings saved", 5000).await.is_some());
        set_bot_access(c, T.set_perm_never).await;
        assert!(c.wait_until(5000, || server() == "never").await);
        reboot(c).await;
    });
    assert_eq!(out, Outcome::Exit(Exit::Reboot));
    lab.go(async |c| {
        assert!(c
            .wait_log("cloud: online as a computer", 20_000)
            .await
            .is_some());
        assert_eq!(
            stored_permission(c.world).await,
            Permission::Never,
            "the setting survived the reboot"
        );
        assert_eq!(lab.fake.computer("first").unwrap()["permission"], "never");
        assert!(lab.sh("echo no").await.error.is_some());
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn deny_on_the_device_is_final_whatever_the_backend_approved() {
    // the local veto: with "Deny" nothing runs, reads or is stored, also when the backend
    // (which decides under the production credential) marks the request as authorised
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let server = || lab.fake.computer("first").unwrap()["permission"].clone();
        assert_eq!(lab.ok("echo kept > /home/kept.txt; echo ok").await, "ok\n");
        set_bot_access(c, T.set_perm_never).await;
        assert!(c.wait_until(5000, || server() == "never").await);

        for (standing, approval) in [(false, true), (true, false), (true, true)] {
            let r = lab
                .request(
                    EnqueueSpec::shell("echo no > /home/no.txt; rm /home/kept.txt")
                        .authorized(standing, approval),
                )
                .await;
            assert_eq!(
                r.error.as_deref(),
                Some(frames::TURNED_OFF),
                "standing {standing}, approval {approval}: {r:?}"
            );
            assert!(r.exit_code.is_none() && r.stdout.is_empty(), "{r:?}");
        }
        let r = lab
            .request(EnqueueSpec::read("/home/kept.txt").authorized(false, true))
            .await;
        assert_eq!(r.error.as_deref(), Some(frames::TURNED_OFF), "{r:?}");
        let r = lab
            .request(EnqueueSpec::upload("/home/up.bin", &[7u8; 3000]).authorized(false, true))
            .await;
        assert!(r.error.is_some(), "an upload is not stored: {r:?}");
        let r = lab
            .request(EnqueueSpec::download("/home/kept.txt").authorized(false, true))
            .await;
        assert!(r.error.is_some(), "nothing is sent: {r:?}");
        assert!(permission_models(c).is_empty(), "and nobody is asked");

        // allowed again: nothing of the above happened
        set_bot_access(c, T.set_perm_always).await;
        assert!(c.wait_until(5000, || server() == "always").await);
        assert_eq!(lab.ok("cat /home/kept.txt").await, "kept\n");
        let ls = lab.ok("ls /home").await;
        assert!(!ls.contains("no.txt") && !ls.contains("up.bin"), "{ls}");
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 9: resilience

#[test]
fn the_channel_and_the_tokens_recover() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        assert!(c
            .wait_log("cloud: online as a computer", 20_000)
            .await
            .is_some());
        assert_eq!(lab.ok("echo one").await, "one\n");

        // the Watch stream is cut: the station dials again and serves the next request
        assert_eq!(lab.fake.drop_watch(None, WatchEnd::Abort), 1);
        assert!(c
            .wait_log("cloud: reconnecting in ", 10_000)
            .await
            .is_some());
        assert!(c
            .wait_log("cloud: online as a computer", 10_000)
            .await
            .is_some());
        assert_eq!(lab.ok("echo two").await, "two\n");
        // ... and when the backend restarts
        assert_eq!(lab.fake.drop_watch(None, WatchEnd::Unavailable), 1);
        assert!(c
            .wait_log("cloud: online as a computer", 10_000)
            .await
            .is_some());
        assert_eq!(lab.ok("echo three").await, "three\n");

        // the access token stops working and the computer credential is rejected: issuing a
        // new credential needs the user's token, which is refreshed (and stored) first
        let session = c.world.kv.borrow().map["session"].clone();
        assert_eq!(lab.fake.expire_access_tokens(), 1);
        assert_eq!(lab.fake.revoke_credentials("first"), Ok(1));
        assert!(
            c.wait_until(15_000, || c.world.kv.borrow().map["session"] != session)
                .await,
            "the rotated session is stored"
        );
        assert!(c
            .wait_log("cloud: online as a computer", 15_000)
            .await
            .is_some());
        assert_eq!(lab.ok("echo four").await, "four\n");
        assert_eq!(lab.fake.sessions().len(), 1);
        assert!(!c.sees(T.signin_title), "nobody was asked to sign in again");
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn a_revoked_session_leads_back_to_sign_in() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        let first_url = lab.login_url(c).await;
        lab.fake.approve_all();
        assert!(c.wait_log("ui: route Skill", 20_000).await.is_some());
        c.settle(3000).await;
        assert!(c.tap_text(T.skill_later).await);
        assert!(c
            .wait_log("cloud: online as a computer", 20_000)
            .await
            .is_some());
        let machine = lab.machine().await;
        lab.ok("echo before > /home/kept.txt").await;

        // the user signs the device out on the website: the next refresh says so
        assert_eq!(lab.fake.revoke_sessions(), 1);
        lab.fake.expire_access_tokens();
        assert_eq!(lab.fake.revoke_credentials("first"), Ok(1));
        assert!(c.wait_log("cloud: session lost", 20_000).await.is_some());
        assert!(c.wait_log("ui: route SignIn", 10_000).await.is_some());
        assert!(
            !c.world.kv.borrow().map.contains_key("session"),
            "the dead tokens are not kept"
        );
        let second_url = lab.login_url(c).await;
        assert_ne!(first_url, second_url);
        shot(c, "signin_after_revocation");

        // signing in again: the same computer with its files, and no second skill question
        assert_eq!(lab.fake.approve_all(), 1);
        assert!(c.wait_log("cloud: signed in", 20_000).await.is_some());
        assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
        assert_eq!(lab.machine().await, machine);
        assert_eq!(lab.ok("cat /home/kept.txt").await, "before\n");
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn sign_in_waits_for_the_network() {
    let mut lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.cfg.tuning.time_wait = embassy_time::Duration::from_millis(300);
    lab.offline.set(true);
    lab.go(async |c| {
        assert!(c
            .wait_log("signin: the server does not answer", 20_000)
            .await
            .is_some());
        assert!(c.wait_text(T.signin_fail_network, 5000).await);
        c.settle(2000).await;
        shot(c, "signin_offline");
        let fails: Vec<_> = c
            .models()
            .into_iter()
            .filter_map(|m| {
                if let Model::SignIn(SignInModel::Failed(f)) = m {
                    Some(f)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(fails, [SignInFail::Network]);
        assert!(c.read_qr().is_none(), "no code without the server");
        assert!(lab.fake.logins().is_empty());

        // the network returns: the station tries again by itself
        lab.offline.set(false);
        lab.sign_in(c, false).await;
        assert!(!c.sees(T.signin_fail_network));
        assert_eq!(lab.ok("echo online").await, "online\n");
        assert_eq!(
            c.world.device_unix().map(|t| t > 1_700_000_000),
            Some(true),
            "the clock came with the first answer"
        );
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 10–11: what the user sees of the bot's work; the device commands

#[test]
fn remote_activity_is_shown_while_a_command_runs() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        assert!(remote_models(c).iter().all(|r| *r == RemoteActivity::Idle));
        let (r, shown) = join(lab.sh("sleep 2"), async {
            let shown = c.wait_text(T.remote_exec, 5000).await;
            c.settle(1000).await;
            shot(c, "remote_banner");
            shown
        })
        .await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert!(shown, "the banner was on the glass while the command ran");
        let seen = remote_models(c);
        let exec = seen
            .iter()
            .position(|r| matches!(r, RemoteActivity::Exec(d) if d == "sleep 2"));
        assert!(exec.is_some(), "{seen:?}");
        assert!(
            c.wait_until(3000, || remote_models(c).last()
                == Some(&RemoteActivity::Idle))
                .await
        );
        assert!(remote_models(c)[exec.unwrap()..].contains(&RemoteActivity::Idle));
        // the banner leaves by itself
        assert!(c.wait_until(5000, || !c.sees(T.remote_exec)).await);

        // a file read is named differently
        lab.request(EnqueueSpec::read("/README.md")).await;
        assert!(
            remote_models(c)
                .iter()
                .any(|r| matches!(r, RemoteActivity::Read(p) if p == "/README.md")),
            "{:?}",
            remote_models(c)
        );
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn device_nodes_and_device_commands() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let mem = lab.ok("cat /proc/meminfo").await;
        assert!(
            mem.contains("InternalFree: 102400 B")
                && mem.contains("PsramFree: ")
                && mem.contains("PsramTotal: "),
            "{mem}"
        );
        let wifi = lab.ok("cat /proc/wifi").await;
        assert!(
            wifi.contains("state: connected")
                && wifi.contains("ssid: Lab")
                && wifi.contains("ip: 192.168.4.2")
                && wifi.contains("rssi: -50 dBm"),
            "{wifi}"
        );
        let version = lab.ok("cat /proc/version").await;
        assert!(
            version.starts_with("MicroStation ") && version.contains("320x240"),
            "{version}"
        );
        let up = lab.ok("uptime").await;
        assert!(!up.trim().is_empty(), "{up:?}");
        let secs: u64 = lab
            .ok("cat /proc/uptime")
            .await
            .trim()
            .parse()
            .expect("seconds");
        assert!(secs < 600);
        let now: u64 = lab.ok("date +%s").await.trim().parse().expect("unix time");
        let host = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(now.abs_diff(host) < 5, "date says {now}, the host {host}");
        assert!(lab.ok("date").await.contains("20"));

        // the backlight
        lab.ok("backlight 40").await;
        assert_eq!(c.world.power.borrow().backlight, Some(40));
        assert_eq!(lab.ok("backlight").await.trim(), "40");
        lab.ok("echo 70 > /dev/backlight").await;
        assert_eq!(c.world.power.borrow().backlight, Some(70));
        assert_eq!(lab.ok("cat /dev/backlight").await.trim(), "70");

        // a notification
        let (r, seen) = join(lab.sh("notify hello"), c.wait_text("hello", 5000)).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        shot(c, "toast");
        assert!(seen, "the toast is on the glass");

        // WiFi
        let scan = lab.ok("wifi scan").await;
        assert!(
            scan.lines()
                .any(|l| l.contains("Lab") && l.contains("-50 dBm") && l.contains("open")),
            "{scan}"
        );
        assert!(lab.ok("wifi status").await.contains("Lab"));

        // HTTP from the shell goes through the station's connector
        let base = lab.fake.urls().api_plain;
        let code = lab
            .ok(&format!("curl -s -o /tmp/page -w '%{{http_code}}' {base}/"))
            .await;
        assert!(
            code.trim().len() == 3 && code.trim().chars().all(|ch| ch.is_ascii_digit()),
            "{code:?}"
        );
        let size: u64 = lab.ok("wc -c < /tmp/page").await.trim().parse().unwrap();
        assert!(size > 0, "the body was saved");
        let down = lab.sh("curl -s -m 2 http://127.0.0.1:1/").await;
        assert_ne!(
            down.exit_code,
            Some(0),
            "a closed port is an error: {down:?}"
        );

        // Settings shows the brightness the bot set, and the steppers go on from there
        open_settings(c).await;
        let settings = c
            .models()
            .into_iter()
            .filter_map(|m| {
                if let Model::Settings(s) = m {
                    Some(s)
                } else {
                    None
                }
            })
            .next_back()
            .unwrap();
        assert_eq!(settings.brightness, 70, "one brightness, whoever set it");
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 12: the keys-only e-paper board

#[test]
fn epaper_sign_in_and_skill_with_two_keys() {
    let lab = Lab::new(stationsim::boards::EPAPER_1IN54_V2);
    lab.go(async |c| {
        // the QR code is read off the 200x200 glass inside
        lab.sign_in(c, true).await;
        let g = c.glass();
        assert_eq!((g.w, g.h), (200, 200));
        assert!(
            g.px.iter().all(|&p| p == 0 || p == 0xFFFF),
            "black and white only"
        );
        assert_skill_on(&lab, BOTS[0]);
        assert_eq!(
            skill_models(c).last(),
            Some(&SkillState::Installed {
                update_available: false
            })
        );
        lab.machine().await;
        let ls = lab.request(EnqueueSpec::ls("/")).await;
        assert_eq!(ls.outcome.as_deref(), Some("ok"), "{:?}", ls.error);
        let listing = format!("{:?}", ls.result);
        // (empty directories are left out of a listing)
        assert!(
            listing.contains("README.md")
                && listing.contains("API.md")
                && listing.contains("/proc"),
            "{}",
            serde_json::to_string(&ls.result).unwrap()
        );
        // no touch screen: the bot is told so
        let tap = lab.sh("tap 10 10").await;
        assert_ne!(tap.exit_code, Some(0), "{tap:?}");
        let version = lab.ok("cat /proc/version").await;
        assert!(version.contains("200x200"), "{version}");
        assert_eq!(lab.ok("uname -m -o").await, "esp32s3 epaper-1in54-v2\n");
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// conversations (smoke: the detailed flows are in tests/chat.rs)

#[test]
fn the_bots_list_and_a_chat_open() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        // home → the bots
        c.key(uimodel::Key::A, 80).await;
        assert!(
            c.wait_until(10_000, || c.models().iter().any(
                |m| matches!(m, uimodel::Model::Bots(uimodel::Listing::Items(items)) if !items.is_empty())
            ))
            .await,
            "the bots list arrives: {:?}",
            c.actions()
        );
        c.settle(1000).await;
        let bots: Vec<String> = c
            .models()
            .iter()
            .rev()
            .find_map(|m| match m {
                uimodel::Model::Bots(uimodel::Listing::Items(items)) => {
                    Some(items.iter().map(|b| b.name.clone()).collect())
                }
                _ => None,
            })
            .unwrap();
        assert!(
            c.tap_text(&bots[0]).await,
            "the first bot {bots:?} is on the glass"
        );
        assert!(
            c.wait_until(10_000, || c
                .models()
                .iter()
                .any(|m| matches!(m, uimodel::Model::Chat(uimodel::ChatUpdate::Open { .. }))))
                .await,
            "its chat opens: {:?}",
            c.actions()
        );
    })
    .unwrap();
    lab.no_violations();
}

/// The radio's power saving (`wifi::POWER_SAVE_AFTER`): asleep when nothing has happened for
/// ten seconds, awake from the moment a bot's request arrives to ten seconds after its end.
#[test]
fn a_bots_request_wakes_the_radio_for_itself_and_ten_seconds() {
    let lab = Lab::new(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let radio = || c.world.wifi.borrow().power_save.last().copied();
        assert!(
            c.wait_until(25_000, || radio() == Some(true)).await,
            "signed in and quiet: the radio may sleep"
        );
        // a request arrives: awake at once, and while it runs
        let (r, (at_once, during)) = join(lab.sh("sleep 4; echo done"), async {
            assert!(c.wait_log("sleep 4; echo done", 10_000).await.is_some());
            c.sleep(100).await;
            let at_once = radio();
            c.sleep(2_000).await;
            (at_once, radio())
        })
        .await;
        assert_eq!(
            (r.stdout.as_str(), r.exit_code),
            ("done\n", Some(0)),
            "{r:?}"
        );
        assert_eq!(at_once, Some(false), "awake as the request begins");
        assert_eq!(during, Some(false), "awake while the request runs");
        // ... and the ten seconds after it
        c.sleep(7_000).await;
        assert_eq!(radio(), Some(false));
        assert!(c.wait_until(8_000, || radio() == Some(true)).await);
    });
    lab.no_violations();
}

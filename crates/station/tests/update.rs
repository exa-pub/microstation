//! Firmware self-update on the mock platform: a simulated flash chip with the Core2's real
//! partition table and the model of the second-stage bootloader (`stationsim::FwWorld`), an
//! update source on a local TCP port, and — where the bot is involved — an in-process
//! `fakegrok` behind the computer channel. Real time, shortened schedule.
//!
//! `CLOUD_SHOTS=<dir>` saves the pictures, `STATION_LOG=1` prints the station's log.

mod common;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use fakegrok::computer::EnqueueSpec;
use fwupdate::{BootReport, Slot, Version};
use serde_json::json;
use station::platform::{BoardCaps, Key};
use station::settings::{Permission, Settings};
use stationsim::{fw_image, fw_manifest, fw_package, run, Ctl, Outcome, TimeMode, TraceItem};
use station::{Exit, UiMsg};
use uikit::strings::EN as T;
use uimodel::{Model, UpdateQuestion, UpdateState};

use common::*;

const CORE2_V13: BoardCaps = stationsim::boards::CORE2_V13;

// ------------------------------------------------------------------------------------------
// The update source: a static web host on a local port

#[derive(Default)]
struct SiteState {
    files: HashMap<String, Vec<u8>>,
    /// (path, the `Range` start) of every request.
    requests: Vec<(String, u64)>,
    /// Every connection ends after this many body bytes.
    drop_after: Option<usize>,
}

#[derive(Clone)]
struct Site {
    port: u16,
    state: Arc<Mutex<SiteState>>,
}

impl Site {
    fn start() -> Site {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
        let port = listener.local_addr().unwrap().port();
        let state = Arc::new(Mutex::new(SiteState::default()));
        let shared = state.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { continue };
                let state = shared.clone();
                std::thread::spawn(move || {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        match conn.read(&mut byte) {
                            Ok(1) => head.push(byte[0]),
                            _ => return,
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let from: u64 = head
                        .lines()
                        .find_map(|l| l.strip_prefix("Range: bytes="))
                        .and_then(|r| r.trim_end_matches('-').parse().ok())
                        .unwrap_or(0);
                    let (file, drop_after) = {
                        let mut s = state.lock().unwrap();
                        s.requests.push((path.clone(), from));
                        (s.files.get(&path).cloned(), s.drop_after)
                    };
                    let Some(file) = file else {
                        let _ = conn.write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                        return;
                    };
                    let body = &file[(from as usize).min(file.len())..];
                    let mut answer = if from > 0 {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\n",
                            file.len() - 1,
                            file.len()
                        )
                    } else {
                        String::from("HTTP/1.1 200 OK\r\n")
                    };
                    answer.push_str(&format!(
                        "Content-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    ));
                    let _ = conn.write_all(answer.as_bytes());
                    let sent = &body[..drop_after.unwrap_or(body.len()).min(body.len())];
                    let _ = conn.write_all(sent);
                });
            }
        });
        Site { port, state }
    }

    fn manifest_url(&self, dir: &str) -> String {
        format!("http://127.0.0.1:{}{dir}manifest.json", self.port)
    }

    /// Publish packages (version, seed of the image) and the manifest that lists them.
    fn publish(&self, releases: &[(&str, u64)]) {
        self.publish_in(STABLE, releases);
    }

    /// The same for the candidates.
    fn publish_rc(&self, releases: &[(&str, u64)]) {
        self.publish_in(RC, releases);
    }

    fn publish_in(&self, dir: &str, releases: &[(&str, u64)]) {
        let mut s = self.state.lock().unwrap();
        for (version, seed) in releases {
            s.files.insert(
                format!("{dir}core2-v13-{version}.gbfw"),
                fw_package(&CORE2_V13, version, *seed),
            );
        }
        s.files.insert(
            format!("{dir}manifest.json"),
            fw_manifest(&CORE2_V13, releases).into_bytes(),
        );
    }

    fn requests(&self) -> Vec<(String, u64)> {
        self.state.lock().unwrap().requests.clone()
    }

    fn package_requests(&self) -> Vec<(String, u64)> {
        self.requests()
            .into_iter()
            .filter(|(p, _)| p.ends_with(".gbfw"))
            .collect()
    }
}

/// Where the site keeps the stable releases and the candidates.
const STABLE: &str = "/fw/core2-v13/";
const RC: &str = "/fw/core2-v13/rc/";

// ------------------------------------------------------------------------------------------
// The lab

const AUTOMATIC: u8 = 0;
const ASK: u8 = 1;
const OFF: u8 = 2;

/// A station that runs firmware 1.4.0 from `ota_0` and has `site` as its update source, with
/// the timing shortened: first check a second after boot, restart two seconds after the last
/// touch, a new firmware confirmed after two seconds.
fn lab(permission: Permission, mode: u8, cloud: bool) -> (Lab, Site) {
    lab_on("1.4.0", false, permission, mode, cloud)
}

/// The same with firmware `version` and "Release candidates" on or off.
fn lab_on(
    version: &str,
    candidates: bool,
    permission: Permission,
    mode: u8,
    cloud: bool,
) -> (Lab, Site) {
    let site = Site::start();
    let mut lab = Lab::with(CORE2_V13, json!({}), permission);
    lab.world.fw_install(version);
    let ms = embassy_time::Duration::from_millis;
    let u = &mut lab.cfg.update;
    u.url = leak(site.manifest_url(STABLE));
    u.candidates_url = leak(site.manifest_url(RC));
    u.schedule.first_min_s = 1;
    u.schedule.first_max_s = 1;
    u.schedule.retry_base_s = 2;
    u.health.settle_s = 2;
    u.health.deadline_s = 40;
    u.idle = station::IdleConfig {
        after_boot_s: 2,
        after_input_s: 2,
        after_app_input_s: 2,
        after_bot_s: 2,
        // (longer than a sign-in takes here)
        unsettled_s: 20,
    };
    u.tick = ms(200);
    u.read_timeout = ms(5000);
    u.confirm_timeout = ms(4000);
    u.restart_notice = ms(200);
    if !cloud {
        lab.cfg.cloud = None;
    }
    run(TimeMode::Virtual, async {
        let mut kv = lab.world.kv_dev();
        let mut s = Settings::load(&mut kv).await;
        s.update_mode = mode;
        s.update_candidates = candidates;
        s.save_cfg(&mut kv).await.unwrap();
    });
    (lab, site)
}

/// The script's end when the station is expected to restart by itself.
async fn until_restart(c: &Ctl<'_>) -> ! {
    c.sleep(30_000).await;
    panic!("the station should have restarted");
}

fn restarted<T: std::fmt::Debug>(out: Outcome<T>) {
    assert!(
        matches!(out, Outcome::Exit(Exit::Reboot)),
        "the station restarted: {out:?}"
    );
}

async fn home(c: &Ctl<'_>) {
    assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
}

/// Home → Settings → About.
async fn open_about(c: &Ctl<'_>) {
    open_settings(c).await;
    assert!(c.scroll_to_text(T.set_about).await, "the About row");
    assert!(c.tap_text(T.set_about).await);
    assert!(c.wait_text(T.upd_check, 3000).await, "the About page");
    c.settle(2000).await;
}

fn update_models(c: &Ctl<'_>) -> Vec<uimodel::UpdateModel> {
    c.models()
        .into_iter()
        .filter_map(|m| match m {
            Model::Update(Some(u)) => Some(u),
            _ => None,
        })
        .collect()
}

fn questions(c: &Ctl<'_>) -> Vec<Option<UpdateQuestion>> {
    c.models()
        .into_iter()
        .filter_map(|m| match m {
            Model::UpdateAsk(q) => Some(q),
            _ => None,
        })
        .collect()
}

fn toasts(c: &Ctl<'_>) -> Vec<String> {
    c.trace()
        .into_iter()
        .filter_map(|t| match t {
            TraceItem::Ui(UiMsg::Model(Model::Toast(_, text))) => Some(text),
            _ => None,
        })
        .collect()
}

fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

/// What the last power-on was: (slot, version, on trial).
fn running(lab: &Lab) -> (Slot, Version, bool) {
    let boot = lab.world.fw_running().expect("a boot");
    (
        boot.slot,
        boot.version,
        matches!(boot.report, BootReport::Trial { .. }),
    )
}

async fn status(lab: &Lab) -> String {
    let r = lab
        .request(EnqueueSpec::shell("fwupdate status").authorized(false, true))
        .await;
    assert_eq!(r.exit_code, Some(0), "{r:?}");
    r.stdout
}

// ------------------------------------------------------------------------------------------

#[test]
fn an_automatic_update_restarts_into_the_new_firmware_and_confirms_it() {
    let (lab, site) = lab(Permission::Always, AUTOMATIC, true);
    site.publish(&[("1.5.0", 5)]);
    // ---- boot 1.4.0: found, downloaded, verified, selected; then the restart when idle
    let out = lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA0, v("1.4.0"), false));
        lab.sign_in(c, false).await;
        lab.machine().await;
        // files and settings that must survive
        lab.ok("echo kept > /home/kept.txt").await;
        assert!(c
            .wait_log("fwupdate: 1.5.0 staged in ota_1", 30_000)
            .await
            .is_some());
        assert!(c
            .wait_log("fwupdate: 1.5.0 selected for the next boot", 20_000)
            .await
            .is_some());
        assert!(c
            .wait_log("update: restarting into 1.5.0", 5000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    assert_eq!(
        site.requests(),
        [
            ("/fw/core2-v13/manifest.json".to_string(), 0),
            ("/fw/core2-v13/core2-v13-1.5.0.gbfw".to_string(), 0)
        ]
    );
    assert_eq!(lab.world.power.borrow().reboots, 1);
    // ---- boot 1.5.0 from the other slot, on trial; healthy: confirmed
    lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA1, v("1.5.0"), true));
        lab.machine().await;
        let trial = status(&lab).await;
        if trial.contains("state: verifying") {
            assert!(trial.contains("(boot 1 of 3)"), "{trial}");
        }
        assert!(c
            .wait_log("fwupdate: firmware 1.5.0 confirmed", 30_000)
            .await
            .is_some());
        c.sleep(500).await;
        assert!(
            toasts(c).iter().any(|t| t == "Updated to 1.5.0"),
            "{:?}",
            toasts(c)
        );
        // the periodic check of this boot finds nothing newer
        assert!(
            c.wait_until(10_000, || site.requests().len() >= 3).await,
            "{:?}",
            site.requests()
        );
        c.sleep(500).await;
        let text = status(&lab).await;
        assert_eq!(
            text,
            "version: 1.5.0\nboard: core2-v13\nslot: ota_1\nmode: automatic\nchannel: stable\n\
             state: idle\n\
             last_check: up to date\n"
        );
        assert_eq!(lab.ok("cat /proc/fwupdate").await, text);
        let version = lab.ok("cat /proc/version").await;
        assert!(version.trim_end().ends_with(" slot ota_1"), "{version}");
        assert!(lab.ok("ls /proc").await.contains("fwupdate"));
        assert_eq!(lab.ok("cat /home/kept.txt").await, "kept\n");
        // About: the version, the board, the slot
        open_about(c).await;
        shot(c, "about_updated");
        assert!(
            c.sees(&format!("{} 1.5.0", T.about_version)),
            "the version on About"
        );
        assert!(c.sees("ota_1"));
        let last = update_models(c).pop().unwrap();
        assert_eq!(
            (last.version.as_str(), last.slot.as_str(), last.state),
            ("1.5.0", "ota_1", UpdateState::UpToDate)
        );
        // ... and no package was fetched again
        assert_eq!(site.package_requests().len(), 1, "{:?}", site.requests());
    })
    .unwrap();
    assert_eq!(lab.world.power.borrow().reboots, 1);
    lab.no_violations();
}

#[test]
fn ask_mode_asks_before_the_restart_and_later_means_later() {
    let (lab, site) = lab(Permission::Always, ASK, false);
    site.publish(&[("1.5.0", 5)]);
    let out = lab.go(async |c| {
        home(c).await;
        assert!(c
            .wait_log("fwupdate: 1.5.0 staged in ota_1", 30_000)
            .await
            .is_some());
        // ---- the question; "Later" leaves everything as it is
        assert!(
            c.wait_text(T.upd_restart_q, 5000).await,
            "the restart question"
        );
        c.settle(2000).await;
        shot(c, "restart_question");
        assert!(c.sees("1.5.0") && c.sees(T.upd_later));
        assert_eq!(
            questions(c).last().unwrap(),
            &Some(UpdateQuestion::Restart {
                version: "1.5.0".into()
            })
        );
        assert!(c.tap_text(T.upd_later).await);
        c.sleep(4000).await;
        assert!(!c.sees(T.upd_restart_q), "the question is gone");
        assert_eq!(
            lab.world.power.borrow().reboots,
            0,
            "no restart after Later"
        );
        assert_eq!(
            questions(c)
                .iter()
                .filter(|q| matches!(q, Some(UpdateQuestion::Restart { .. })))
                .count(),
            1,
            "asked once per boot"
        );
        // ---- About says so, and its line is the way to restart after all
        open_about(c).await;
        shot(c, "about_ready");
        assert!(c.sees(T.upd_ready), "Ready on About");
        assert_eq!(
            update_models(c).pop().unwrap().state,
            UpdateState::Ready {
                version: "1.5.0".into()
            }
        );
        assert!(c.tap_text(T.upd_ready).await);
        assert!(c
            .wait_log("update: restarting into 1.5.0", 10_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA1, v("1.5.0"), true));
        home(c).await;
        // (no backend in this lab: the new firmware has to get as far as the old one, WiFi)
        assert!(c
            .wait_log("fwupdate: firmware 1.5.0 confirmed", 30_000)
            .await
            .is_some());
        assert!(questions(c).iter().all(|q| q.is_none()), "no question");
    })
    .unwrap();
}

#[test]
fn ask_mode_restarts_at_once_when_the_owner_says_restart() {
    let (lab, site) = lab(Permission::Always, ASK, false);
    site.publish(&[("1.5.0", 5)]);
    let out = lab.go(async |c| {
        home(c).await;
        assert!(c.wait_text(T.upd_restart_q, 30_000).await);
        c.settle(2000).await;
        tap_last(c, T.upd_restart).await;
        assert!(c
            .wait_log("update: restarting into 1.5.0", 10_000)
            .await
            .is_some());
        assert!(c.wait_text("Restarting to update", 3000).await, "the toast");
        until_restart(c).await
    });
    restarted(out);
    assert_eq!(
        lab.world.fw_power_on().map(|b| (b.slot, b.version)),
        Some((Slot::OTA1, v("1.5.0")))
    );
}

#[test]
fn off_checks_nothing_until_check_now_which_offers_a_reinstall() {
    let (lab, site) = lab(Permission::Always, OFF, false);
    // the source has the running version only
    site.publish(&[("1.4.0", 1)]);
    let out = lab.go(async |c| {
        home(c).await;
        c.sleep(4000).await;
        assert!(site.requests().is_empty(), "{:?}", site.requests());
        // ---- About: version, Check now
        open_about(c).await;
        shot(c, "about");
        assert!(c.sees(&format!("{} 1.4.0", T.about_version)));
        assert!(c.sees("M5Stack Core2 v1.3") && c.sees("ota_0"));
        assert!(!c.sees(T.upd_reinstall));
        assert!(c.tap_text(T.upd_check).await);
        assert!(c.wait_text(T.upd_current, 10_000).await, "Up to date");
        assert_eq!(site.requests(), [("/fw/core2-v13/manifest.json".into(), 0)]);
        assert!(update_models(c)
            .iter()
            .any(|u| u.state == UpdateState::Checking));
        // ---- the running version is on offer: install it again
        let again = format!("{} 1.4.0", T.upd_reinstall);
        assert!(c.wait_text(&again, 3000).await, "the re-install row");
        shot(c, "about_reinstall");
        assert!(update_models(c).pop().unwrap().reinstall);
        assert!(c.tap_text(&again).await);
        assert!(c
            .wait_log("fwupdate: 1.4.0 staged in ota_1", 30_000)
            .await
            .is_some());
        assert!(update_models(c).iter().any(
            |u| matches!(&u.state, UpdateState::Downloading { version, .. } if version == "1.4.0")
        ));
        // (Off = nothing by itself: the restart is asked for)
        assert!(c.wait_text(T.upd_restart_q, 5000).await);
        c.settle(2000).await;
        tap_last(c, T.upd_restart).await;
        until_restart(c).await
    });
    restarted(out);
    lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA1, v("1.4.0"), true));
        home(c).await;
        assert!(c
            .wait_log("fwupdate: firmware 1.4.0 confirmed", 30_000)
            .await
            .is_some());
        // still Off: no check by itself
        let before = site.requests().len();
        c.sleep(3000).await;
        assert_eq!(site.requests().len(), before);
    })
    .unwrap();
}

#[test]
fn a_development_build_checks_only_when_asked() {
    // (a pull request's build; a local one is `1.4.0-dev`; with candidates on as well)
    let (lab, site) = lab_on("1.4.0-g1a2b3c4", true, Permission::Always, AUTOMATIC, false);
    site.publish(&[("1.5.0", 5)]);
    site.publish_rc(&[("1.5.0", 5)]);
    let out = lab.go(async |c| {
        assert!(c
            .wait_log("(a development build: no automatic check)", 5000)
            .await
            .is_some());
        home(c).await;
        c.sleep(4000).await;
        assert!(site.requests().is_empty(), "{:?}", site.requests());
        // "Check now" asks, finds 1.5.0 and installs it (Automatic: the restart when idle)
        open_about(c).await;
        assert!(c.tap_text(T.upd_check).await);
        assert!(c
            .wait_log("fwupdate: 1.5.0 staged in ota_1", 30_000)
            .await
            .is_some());
        home(c).await;
        assert!(c
            .wait_log("update: restarting into 1.5.0", 20_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    assert_eq!(
        site.requests(),
        [
            ("/fw/core2-v13/rc/manifest.json".to_string(), 0),
            ("/fw/core2-v13/rc/core2-v13-1.5.0.gbfw".to_string(), 0)
        ]
    );
    lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA1, v("1.5.0"), true));
        assert!(c
            .wait_log("fwupdate: firmware 1.5.0 confirmed", 30_000)
            .await
            .is_some());
    })
    .unwrap();
}

#[test]
fn a_candidate_follows_the_candidates_to_the_release() {
    let (lab, site) = lab_on("1.5.0-rc.1", true, Permission::Always, AUTOMATIC, false);
    site.publish(&[("1.4.0", 1)]);
    site.publish_rc(&[("1.5.0-rc.2", 2)]);
    // ---- rc.1 -> rc.2: a candidate checks by itself, on the candidates' manifest
    let out = lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA0, v("1.5.0-rc.1"), false));
        home(c).await;
        assert!(c
            .wait_log("update: restarting into 1.5.0-rc.2", 30_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    assert_eq!(
        site.requests(),
        [
            ("/fw/core2-v13/rc/manifest.json".to_string(), 0),
            ("/fw/core2-v13/rc/core2-v13-1.5.0-rc.2.gbfw".to_string(), 0)
        ]
    );
    // ---- rc.2 -> the release, which the candidates' manifest carries too
    site.publish_rc(&[("1.5.0", 3)]);
    let out = lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA1, v("1.5.0-rc.2"), true));
        assert!(c
            .wait_log("fwupdate: firmware 1.5.0-rc.2 confirmed", 30_000)
            .await
            .is_some());
        assert!(c
            .wait_log("update: restarting into 1.5.0", 30_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA0, v("1.5.0"), true));
        assert!(c
            .wait_log("fwupdate: firmware 1.5.0 confirmed", 30_000)
            .await
            .is_some());
        c.sleep(500).await;
        assert_eq!(update_models(c).pop().unwrap().version, "1.5.0");
    })
    .unwrap();
    assert!(
        site.requests().iter().all(|(p, _)| p.starts_with(RC)),
        "{:?}",
        site.requests()
    );
}

#[test]
fn switched_off_on_a_candidate_it_waits_for_the_release() {
    let (lab, site) = lab_on("1.5.0-rc.2", true, Permission::Always, AUTOMATIC, false);
    site.publish(&[("1.4.0", 1)]);
    site.publish_rc(&[("1.5.0-rc.2", 2)]);
    let stored = || {
        run(TimeMode::Virtual, async {
            Settings::load(&mut lab.world.kv_dev())
                .await
                .update_candidates
        })
    };
    lab.go(async |c| {
        home(c).await;
        // the first check finds the running candidate
        assert!(
            c.wait_until(10_000, || !site.requests().is_empty()).await,
            "the first check"
        );
        c.sleep(1000).await;
        assert_eq!(site.requests(), [(format!("{RC}manifest.json"), 0)]);
        // ---- About: switch "Release candidates" off
        open_about(c).await;
        assert!(update_models(c).pop().unwrap().candidates);
        assert!(c.scroll_to_text(T.upd_candidates).await, "the switch");
        shot(c, "about_candidates_on");
        assert!(c.tap_text(T.upd_candidates).await);
        assert!(
            c.wait_until(3000, || !update_models(c).pop().unwrap().candidates)
                .await,
            "the switch goes back to the UI"
        );
        c.sleep(3000).await;
        // ---- a newer candidate is out; "Check now" reads the stable manifest: 1.4.0 is older
        site.publish_rc(&[("1.5.0-rc.3", 3)]);
        let before = site.requests().len();
        assert!(c.scroll_to_text(T.upd_check).await);
        assert!(c.tap_text(T.upd_check).await);
        assert!(c.wait_text(T.upd_current, 10_000).await, "Up to date");
        c.settle(1000).await;
        assert_eq!(
            site.requests()[before..],
            [(format!("{STABLE}manifest.json"), 0)]
        );
        // (and nothing older is offered for a re-install)
        assert!(!update_models(c).pop().unwrap().reinstall);
    })
    .unwrap();
    assert!(!stored());
    // ---- the release comes out: the next boot's check takes it
    site.publish(&[("1.4.0", 1), ("1.5.0", 4)]);
    let out = lab.go(async |c| {
        home(c).await;
        assert!(c
            .wait_log("update: restarting into 1.5.0", 30_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    assert_eq!(
        site.package_requests(),
        [(format!("{STABLE}core2-v13-1.5.0.gbfw"), 0)]
    );
    lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA1, v("1.5.0"), true));
        assert!(c
            .wait_log("fwupdate: firmware 1.5.0 confirmed", 30_000)
            .await
            .is_some());
    })
    .unwrap();
}

#[test]
fn the_choice_in_settings_is_applied_and_kept() {
    let (lab, _site) = lab(Permission::Always, AUTOMATIC, false);
    let stored = || {
        run(TimeMode::Virtual, async {
            Settings::load(&mut lab.world.kv_dev()).await.update_mode
        })
    };
    lab.go(async |c| {
        home(c).await;
        assert_eq!(
            update_models(c).pop().unwrap().mode,
            uimodel::UpdateMode::Automatic
        );
        open_settings(c).await;
        assert!(c.scroll_to_text(T.set_updates).await, "the row");
        shot(c, "settings_updates");
        assert!(c.tap_text(T.set_updates).await);
        assert!(c.wait_text(T.set_upd_q, 3000).await, "the choice");
        c.settle(2000).await;
        shot(c, "settings_updates_choice");
        tap_last(c, T.set_perm_ask).await;
        assert!(
            c.wait_until(3000, || update_models(c).pop().unwrap().mode
                == uimodel::UpdateMode::Ask)
                .await,
            "the mode goes back to the UI"
        );
        c.sleep(1000).await;
    })
    .unwrap();
    assert_eq!(stored(), ASK);
    // after a restart it is still Ask
    lab.go(async |c| {
        home(c).await;
        assert_eq!(
            update_models(c).pop().unwrap().mode,
            uimodel::UpdateMode::Ask
        );
    })
    .unwrap();
}

#[test]
fn a_bot_install_is_confirmed_on_the_device() {
    let (lab, site) = lab(Permission::Ask, OFF, true);
    let package = fw_package(&CORE2_V13, "1.5.0", 5);
    let install = || EnqueueSpec::shell("fwupdate /tmp/new.gbfw").authorized(false, true);
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let up = lab
            .request(EnqueueSpec::upload("/tmp/new.gbfw", &package).authorized(false, true))
            .await;
        assert_eq!(up.outcome.as_deref(), Some("ok"), "{up:?}");

        // ---- Cancel on the device: declined, nothing touched
        let asked = async {
            assert!(c.wait_text(T.upd_install_q, 10_000).await, "the question");
            c.settle(2000).await;
            shot(c, "install_question");
            assert!(c.sees("1.5.0") && c.sees(T.upd_from_bot));
            assert!(c.sees(&format!("{} 1.4.0", T.upd_running)));
        };
        let (r, ()) = embassy_futures::join::join(lab.request(install()), async {
            asked.await;
            assert_eq!(
                questions(c).last().unwrap(),
                &Some(UpdateQuestion::Install {
                    version: "1.5.0".into(),
                    running: "1.4.0".into(),
                    older: false
                })
            );
            assert!(c.tap_text(T.cancel).await);
        })
        .await;
        assert_eq!(r.exit_code, Some(1), "{r:?}");
        assert!(r.stderr.contains("declined"), "{r:?}");
        assert!(status(&lab).await.contains("state: idle"));

        // ---- nobody answers: no, and the question leaves the screen
        let r = lab.request(install()).await;
        assert_eq!(r.exit_code, Some(1), "{r:?}");
        assert!(r.stderr.contains("declined"), "{r:?}");
        c.sleep(500).await;
        assert!(!c.sees(T.upd_install_q), "the question was withdrawn");
        assert_eq!(questions(c).last().unwrap(), &None);

        // ---- Install: staged; the bot has its answer before the station restarts
        let (r, ()) = embassy_futures::join::join(lab.request(install()), async {
            assert!(c.wait_text(T.upd_install_q, 10_000).await, "the question");
            c.settle(2000).await;
            tap_last(c, T.upd_install).await;
        })
        .await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert_eq!(
            r.stdout,
            "firmware 1.5.0 staged; the station restarts when idle (or run: fwupdate apply)\n"
        );
        assert_eq!(
            lab.world.power.borrow().reboots,
            0,
            "the answer came before the restart"
        );
        // (the owner's yes was also the consent to restart: no second question in any mode)
        assert!(c
            .wait_log("update: restarting into 1.5.0", 20_000)
            .await
            .is_some());
        assert!(!questions(c)
            .iter()
            .any(|q| matches!(q, Some(UpdateQuestion::Restart { .. }))));
        until_restart(c).await
    });
    restarted(out);
    assert!(
        site.requests().is_empty(),
        "the update source was not asked"
    );
    lab.go(async |c| {
        assert_eq!(running(&lab), (Slot::OTA1, v("1.5.0"), true));
        lab.machine().await;
        assert!(c
            .wait_log("fwupdate: firmware 1.5.0 confirmed", 30_000)
            .await
            .is_some());
        let r = lab
            .request(EnqueueSpec::shell("fwupdate status").authorized(false, true))
            .await;
        assert!(
            r.stdout.starts_with(
                "version: 1.5.0\nboard: core2-v13\nslot: ota_1\nmode: off\nchannel: stable\nstate: idle\n"
            ),
            "{r:?}"
        );
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn with_bot_access_always_nobody_is_asked() {
    let (lab, _site) = lab(Permission::Always, AUTOMATIC, true);
    // (an older version: the bot may install any version for this board)
    let package = fw_package(&CORE2_V13, "1.3.0", 3);
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        lab.request(EnqueueSpec::upload("/tmp/old.gbfw", &package))
            .await;
        let out = lab.ok("cd /tmp && fwupdate old.gbfw").await;
        assert!(out.starts_with("firmware 1.3.0 staged"), "{out}");
        assert!(questions(c).is_empty(), "no question: {:?}", questions(c));
        assert!(c
            .wait_log("update: restarting into 1.3.0", 20_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    assert_eq!(
        lab.world.fw_power_on().map(|b| (b.slot, b.version)),
        Some((Slot::OTA1, v("1.3.0")))
    );
}

#[test]
fn packages_that_do_not_belong_here_are_refused() {
    let (lab, _site) = lab(Permission::Ask, OFF, true);
    let good = fw_package(&CORE2_V13, "1.5.0", 5);
    let other_board = fw_package(&stationsim::boards::EPAPER_1IN54_V2, "1.5.0", 5);
    let truncated = good[..good.len() / 2].to_vec();
    let mut flipped = good.clone();
    let middle = flipped.len() / 2;
    flipped[middle] ^= 0x40;
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let sh = async |command: &str| {
            lab.request(EnqueueSpec::shell(command).authorized(false, true))
                .await
        };
        for (name, data) in [
            ("board.gbfw", &other_board),
            ("short.gbfw", &truncated),
            ("flipped.gbfw", &flipped),
        ] {
            let path = format!("/tmp/{name}");
            lab.request(EnqueueSpec::upload(&path, data).authorized(false, true))
                .await;
        }
        sh("echo this is not firmware > /tmp/text.gbfw").await;

        // ---- refused before the owner is bothered
        for (file, reason) in [
            ("board.gbfw", "package is for \"epaper-1in54-v2\", not this station"),
            ("short.gbfw", "package is incomplete"),
            ("text.gbfw", "too short for a firmware package"),
            ("nothing.gbfw", "nothing.gbfw: "),
        ] {
            let r = sh(&format!("fwupdate /tmp/{file}")).await;
            assert_eq!(r.exit_code, Some(1), "{file}: {r:?}");
            assert!(r.stderr.starts_with("fwupdate: "), "{file}: {r:?}");
            assert!(r.stderr.contains(reason), "{file}: {r:?}");
        }
        assert!(questions(c).is_empty(), "no question: {:?}", questions(c));

        // ---- a damaged image: asked (the header is right), written, found out by its hash
        let (r, ()) = embassy_futures::join::join(sh("fwupdate /tmp/flipped.gbfw"), async {
            assert!(c.wait_text(T.upd_install_q, 10_000).await, "the question");
            c.settle(2000).await;
            tap_last(c, T.upd_install).await;
        })
        .await;
        assert_eq!(r.exit_code, Some(1), "{r:?}");
        assert!(r.stderr.contains("SHA-256 does not match"), "{r:?}");

        // ---- nothing was staged, nothing switched
        let text = sh("fwupdate").await.stdout;
        assert!(
            text.starts_with(
                "version: 1.4.0\nboard: core2-v13\nslot: ota_0\nmode: off\nchannel: stable\nstate: idle\n"
            ),
            "{text}"
        );
        let r = sh("fwupdate apply").await;
        assert_eq!(r.exit_code, Some(1), "{r:?}");
        assert!(r.stderr.contains("no update is ready"), "{r:?}");
        assert_eq!(sh("fwupdate cancel").await.exit_code, Some(0));
        // ---- usage
        let r = sh("fwupdate --force").await;
        assert_eq!(r.exit_code, Some(2), "{r:?}");
        let r = sh("fwupdate a.gbfw b.gbfw").await;
        assert_eq!(r.exit_code, Some(2), "{r:?}");
        let r = sh("fwupdate --help").await;
        assert!(r.stdout.starts_with("usage: fwupdate"), "{r:?}");
        let r = sh("help fwupdate").await;
        assert!(r
            .stdout
            .starts_with("fwupdate [status|check|apply|cancel|FILE]"));
        let r = sh("help").await;
        assert!(r.stdout.contains("fwupdate"), "{r:?}");
        c.sleep(3000).await;
    })
    .unwrap();
    assert_eq!(lab.world.power.borrow().reboots, 0);
    assert_eq!(
        lab.world.fw_power_on().map(|b| (b.slot, b.version)),
        Some((Slot::OTA0, v("1.4.0")))
    );
}

#[test]
fn fwupdate_check_and_the_owners_console() {
    let (lab, site) = lab(Permission::Ask, OFF, true);
    site.publish(&[("1.4.0", 1)]);
    let package = fw_package(&CORE2_V13, "1.5.0", 5);
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let sh = async |command: &str| {
            lab.request(EnqueueSpec::shell(command).authorized(false, true))
                .await
        };
        // ---- the bot asks the update source
        let r = sh("fwupdate check").await;
        assert_eq!(
            (r.exit_code, r.stdout.as_str()),
            (Some(0), "up to date\n"),
            "{r:?}"
        );
        assert!(sh("fwupdate")
            .await
            .stdout
            .contains("last_check: up to date"));
        site.publish(&[("1.6.0", 6)]);
        let r = sh("fwupdate check").await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert!(r.stdout.starts_with("update 1.6.0 "), "{r:?}");
        assert!(c
            .wait_log("fwupdate: 1.6.0 staged in ota_1", 30_000)
            .await
            .is_some());
        let text = sh("fwupdate status").await.stdout;
        assert!(
            text.contains("state: ready to install 1.6.0 (restart needed)\n")
                && text.contains("last_check: update 1.6.0 available\n"),
            "{text}"
        );
        // (mode Off: the owner is asked; here he says "Later")
        assert!(c.wait_text(T.upd_restart_q, 5000).await);
        c.settle(2000).await;
        assert!(c.tap_text(T.upd_later).await);
        let r = sh("fwupdate cancel").await;
        assert_eq!(
            (r.exit_code, r.stdout.as_str()),
            (Some(0), "cancelled\n"),
            "{r:?}"
        );
        assert!(sh("fwupdate").await.stdout.contains("state: idle"));

        // ---- the console is the owner's: status in the log, a file without a question
        sh("true").await;
        lab.request(EnqueueSpec::upload("/tmp/new.gbfw", &package).authorized(false, true))
            .await;
        c.shared.console.send("fwupdate status".into()).await;
        assert!(c.wait_log("console: version: 1.4.0", 5000).await.is_some());
        assert!(c
            .wait_log("console: fwupdate: exit 0", 5000)
            .await
            .is_some());
        let before = questions(c).len();
        c.shared.console.send("fwupdate /tmp/new.gbfw".into()).await;
        assert!(c
            .wait_log("console: firmware 1.5.0 staged", 20_000)
            .await
            .is_some());
        assert_eq!(questions(c).len(), before, "the owner is not asked");
        assert!(c
            .wait_log("update: restarting into 1.5.0", 20_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    assert_eq!(
        lab.world.fw_power_on().map(|b| (b.slot, b.version)),
        Some((Slot::OTA1, v("1.5.0")))
    );
}

#[test]
fn an_update_that_does_not_start_is_undone_and_the_owner_is_told() {
    let (mut lab, site) = lab(Permission::Always, AUTOMATIC, true);
    // (the periodic check comes round every few seconds in this test)
    lab.cfg.update.schedule.interval_s = 3;
    lab.cfg.update.schedule.jitter_pct = 0;
    site.publish(&[("1.5.0", 5)]);
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        assert!(c
            .wait_log("update: restarting into 1.5.0", 40_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    // ---- 1.5.0 crashes right after its boot check, three times
    for attempt in 1..=3u8 {
        let boot = lab.world.fw_power_on().unwrap();
        assert_eq!((boot.slot, boot.version), (Slot::OTA1, v("1.5.0")));
        assert!(
            matches!(boot.report, BootReport::Trial { attempt: a, of: 3, .. } if a == attempt),
            "{boot:?}"
        );
    }
    // ---- the fourth boot gives it up; the old firmware is back and says so
    lab.go(async |c| {
        let boots = lab.world.fw.borrow().as_ref().unwrap().boots.clone();
        let n = boots.len();
        assert!(
            matches!(boots[n - 2].report, BootReport::RollBackNow { .. }),
            "{boots:?}"
        );
        assert_eq!(running(&lab), (Slot::OTA0, v("1.4.0"), false));
        lab.machine().await;
        let notice = "Update 1.5.0 did not start properly. Still on 1.4.0.";
        assert!(
            c.wait_until(10_000, || questions(c)
                .contains(&Some(UpdateQuestion::Notice(notice.into()))))
                .await,
            "{:?}",
            questions(c)
        );
        assert!(c.wait_text("did not start properly", 5000).await);
        c.settle(2000).await;
        shot(c, "rollback_notice");
        tap_last(c, T.ok).await;
        c.sleep(500).await;
        assert!(!c.sees("did not start properly"));
        let text = status(&lab).await;
        assert!(
            text.starts_with("version: 1.4.0\nboard: core2-v13\nslot: ota_0\n")
                && text.contains("state: idle\n")
                && text.ends_with("last_failed: 1.5.0 did not start properly\n"),
            "{text}"
        );
        open_about(c).await;
        shot(c, "about_failed");
        assert!(matches!(
            update_models(c).pop().unwrap().state,
            UpdateState::Failed(_) | UpdateState::UpToDate
        ));
        // ---- the image that failed is not fetched again, check after check
        let manifests = || {
            site.requests()
                .iter()
                .filter(|(p, _)| p.ends_with("manifest.json"))
                .count()
        };
        let before = manifests();
        assert!(
            c.wait_until(20_000, || manifests() >= before + 2).await,
            "the periodic check goes on"
        );
        assert_eq!(site.package_requests().len(), 1, "{:?}", site.requests());
        assert_eq!(lab.world.power.borrow().reboots, 1);
    })
    .unwrap();
}

#[test]
fn a_download_that_breaks_off_is_resumed() {
    let (lab, site) = lab(Permission::Always, AUTOMATIC, false);
    site.publish(&[("1.5.0", 5)]);
    let size = fw_package(&CORE2_V13, "1.5.0", 5).len();
    assert!(size > 140_000, "more than two checkpoints: {size}");
    site.state.lock().unwrap().drop_after = Some(100_000);
    let out = lab.go(async |c| {
        home(c).await;
        assert!(c
            .wait_log("fwupdate: resuming 1.5.0 at 65536", 30_000)
            .await
            .is_some());
        assert!(c
            .wait_log("update: restarting into 1.5.0", 30_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
    let packages = site.package_requests();
    assert_eq!(packages.len(), 2, "{packages:?}");
    assert_eq!((packages[0].1, packages[1].1), (0, 128 + 65536));
    // the image in the slot is the published one, bit for bit
    let image = fw_image(&CORE2_V13, "1.5.0", 5);
    let world = lab.world.fw.borrow();
    let fw = world.as_ref().unwrap();
    assert_eq!(
        fw.flash
            .peek(fw.layout.slot(Slot::OTA1).offset, image.len()),
        &image[..]
    );
}

// ------------------------------------------------------------------------------------------
// Not idle: a call

fn one_bot() -> serde_json::Value {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    json!({
        "reset": true, "main_agent_id": "bot_grok_main",
        "agents": [
            {"agent_id": "bot_grok_main", "name": "Grok", "title": "Your main bot", "role": "main",
             "voice_id": "ara", "avatar_shape": "blob", "avatar_color": "violet",
             "last_message_preview": "Hello", "last_activity_at_ms": now - 60_000,
             "rows": [{"body": {"kind": "send-message", "timestampMs": now - 60_000,
                                "message": {"type": "text", "content": "Hello"}}}]},
        ],
    })
}

#[test]
fn no_restart_while_a_call_is_on() {
    let (lab, site) = lab(Permission::Always, ASK, true);
    lab.fake
        .seed_chats(serde_json::from_value(one_bot()).expect("seed spec"))
        .expect("seeded");
    site.publish(&[("1.5.0", 5)]);
    let out = lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        // ---- staged; the owner says "Later" ...
        assert!(c.wait_text(T.upd_restart_q, 30_000).await);
        c.settle(2000).await;
        assert!(c.tap_text(T.upd_later).await);
        c.settle(2000).await;
        // ---- ... and calls his bot
        c.key(Key::A, 80).await;
        assert!(c.wait_log("ui: route Bots", 5000).await.is_some());
        assert!(c.wait_text("Grok", 10_000).await, "the bot in the list");
        c.settle(3000).await;
        assert!(c.tap_text("Grok").await);
        assert!(c.wait_log("ui: route Chat", 10_000).await.is_some());
        assert!(c.wait_text(T.chat_call, 10_000).await);
        c.settle(3000).await;
        assert!(c.tap_text(T.chat_call).await);
        assert!(c.wait_log("chat: call began", 10_000).await.is_some());
        // ---- the bot asks for the restart during the call: accepted, not done
        let out = lab.ok("fwupdate apply").await;
        assert_eq!(out, "restarting into 1.5.0 when idle\n");
        c.sleep(6000).await;
        assert_eq!(
            lab.world.power.borrow().reboots,
            0,
            "no restart during the call"
        );
        assert!(status(&lab).await.contains("state: ready to install 1.5.0"));
        // ---- hang up: now it happens
        c.settle(2000).await;
        assert!(c.tap_text(T.call_hangup).await, "the hang-up button");
        assert!(c.wait_log("chat: call ended", 10_000).await.is_some());
        assert!(c
            .wait_log("update: restarting into 1.5.0", 15_000)
            .await
            .is_some());
        until_restart(c).await
    });
    restarted(out);
}

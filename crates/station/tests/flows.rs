//! The WiFi slice end to end on the host: the three station tasks on the mock platform, driven
//! like a person would (taps on what the screen shows, a password played into the microphone),
//! asserting on actions, platform calls, the settings store and the rendered frames.
//!
//! Snapshots live in `tests/snapshots/`; `UPDATE_SNAPSHOTS=1 cargo test` rewrites
//! them (do that after a deliberate change of the UI's look).

use std::path::PathBuf;

use embassy_time::Duration;
use station::platform::{AudioError, Key, LinkError, LinkStatus, ScanEntry, WifiAuth};
use station::settings::Settings;
use stationsim::{run, run_station, Ap, Ctl, Outcome, TimeMode, TraceItem, WifiCall, World};
use station::{Config, Exit, Phase, UiMsg};
use uimodel::{Action, Model, Route, SonicModel, SonicPhase, TouchPhase, WifiFail, WifiModel};

const SSID: &str = "M5EMU";
const PASSWORD: &str = "m5emu-wifi";
const CAFE: &str = "Кафе у дома";
const CAFE_PASSWORD: &str = "пароль123";

fn core2() -> World {
    let w = World::new(stationsim::boards::CORE2_V13);
    w.add_ap(Ap::new(SSID, PASSWORD, -40));
    w.add_ap(Ap::new(CAFE, CAFE_PASSWORD, -60));
    w.add_ap(Ap::open("Guest", -70));
    w
}

fn cfg() -> Config {
    stationsim::config()
}

fn go(world: &World, script: impl AsyncFnOnce(&Ctl<'_>)) {
    run_station(world, &cfg(), TimeMode::Virtual, script).unwrap()
}

/// Compare the glass with a stored picture (or store it).
fn snap(c: &Ctl<'_>, name: &str) {
    let board = if c.world.caps.screen.width == 320 {
        "core2"
    } else {
        "epaper"
    };
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("tests/snapshots/{board}/{name}.png"));
    let glass = c.glass();
    let update = std::env::var_os("UPDATE_SNAPSHOTS").is_some();
    match stationsim::read_png(&path) {
        Some((w, h, rgb)) if !update => {
            if (w, h) != (glass.w, glass.h) || rgb != glass.rgb() {
                let got = path.with_extension("actual.png");
                glass.save_png(&got).unwrap();
                panic!(
                    "snapshot {name} differs: see {} (UPDATE_SNAPSHOTS=1 accepts it)",
                    got.display()
                );
            }
        }
        _ => glass.save_png(&path).unwrap(),
    }
}

/// Save networks as if they had been set up earlier.
fn remember(world: &World, nets: &[(&str, &str)]) {
    run(TimeMode::Virtual, async {
        let mut kv = world.kv_dev();
        let mut s = Settings::load(&mut kv).await;
        for (ssid, pw) in nets.iter().rev() {
            s.remember(ssid, pw.as_bytes());
        }
        s.save_networks(&mut kv).await.unwrap();
    });
}

fn saved(world: &World) -> Vec<String> {
    run(TimeMode::Virtual, async {
        Settings::load(&mut world.kv_dev())
            .await
            .networks
            .iter()
            .map(|n| n.ssid.clone())
            .collect()
    })
}

fn link(world: &World) -> Option<String> {
    match world.wifi.borrow().status() {
        LinkStatus::Up(i) => Some(i.ssid.clone()),
        _ => None,
    }
}

fn phases(c: &Ctl<'_>) -> Vec<Phase> {
    c.trace()
        .into_iter()
        .filter_map(|t| {
            if let TraceItem::Phase(p) = t {
                Some(p)
            } else {
                None
            }
        })
        .collect()
}

fn routes(c: &Ctl<'_>) -> Vec<Route> {
    c.trace()
        .into_iter()
        .filter_map(|t| {
            if let TraceItem::Ui(UiMsg::Go(r)) = t {
                Some(r)
            } else {
                None
            }
        })
        .collect()
}

fn wifi_models(c: &Ctl<'_>) -> Vec<WifiModel> {
    c.models()
        .into_iter()
        .filter_map(|m| {
            if let Model::Wifi(w) = m {
                Some(w)
            } else {
                None
            }
        })
        .collect()
}

/// From the list: open `ssid` and wait for the QR; returns its URL.
async fn open_sonic(c: &Ctl<'_>, ssid: &str) -> String {
    assert!(c.wait_text(ssid, 8000).await, "{ssid} is in the list");
    assert!(c.tap_text(ssid).await);
    assert!(c.wait_text("Listening…", 3000).await);
    c.read_qr().expect("a QR code is on the screen")
}

/// Play the password sound and wait until it has been heard.
async fn say(c: &Ctl<'_>, url: &str, password: &str) {
    let ms = c.play_password(url, password, 300);
    c.sleep(ms as u64).await;
}

async fn set_up(c: &Ctl<'_>, ssid: &str, password: &str) {
    let url = open_sonic(c, ssid).await;
    say(c, &url, password).await;
    assert!(
        c.wait_log("ui: route Home", 15_000).await.is_some(),
        "online after the password"
    );
}

// ---------------------------------------------------------------------------------------------

#[test]
fn first_boot_setup_by_sound() {
    let world = core2();
    go(&world, async |c| {
        // boot: nothing saved -> the WiFi screen, a scan, the list strongest first
        assert!(c.wait_text(SSID, 8000).await);
        assert_eq!(phases(c), [Phase::WifiSetup]);
        assert_eq!(routes(c), [Route::Wifi]);
        assert_eq!(c.actions(), [Action::WifiScan]);
        assert_eq!(
            c.world.power.borrow().backlight,
            Some(80),
            "stored brightness applied at boot"
        );
        let rows: Vec<i32> = [SSID, CAFE, "Guest"]
            .iter()
            .map(|s| c.find_text(s)[0].y)
            .collect();
        assert!(
            rows[0] < rows[1] && rows[1] < rows[2],
            "sorted by signal: {rows:?}"
        );
        assert!(c.sees("Open"), "the open network says so");
        c.settle(2000).await;
        snap(c, "list");

        // a secured network: the sonic page with the session's QR code, microphone on at 16 kHz
        assert!(c.tap_text(SSID).await);
        assert!(c.wait_text("Listening…", 3000).await);
        assert_eq!(
            c.actions().last(),
            Some(&Action::WifiPasswordBySound { ssid: SSID.into() })
        );
        let url = c.read_qr().expect("QR on screen");
        assert!(
            // the protocol version tells the page that this station decodes the chime
            url.starts_with(&format!("{}?v=2#", sonic::DEFAULT_BASE_URL)) && url.ends_with(SSID),
            "{url}"
        );
        assert!(c.models().iter().any(
            |m| matches!(m, Model::Sonic(SonicModel::Invite { url: u, qr: Some(_) }) if *u == url)
        ));
        {
            let mic = c.world.mic.borrow();
            assert!(mic.active && mic.rate == 16_000 && mic.opens == 1);
        }
        c.sleep(700).await;
        snap(c, "sonic_listening");

        // the phone plays the password
        let ms = c.play_password(&url, PASSWORD, 300) as u64;
        c.sleep(ms / 2).await;
        assert!(c.sees("Receiving"), "progress is shown while receiving");
        snap(c, "sonic_receiving");
        assert!(c.wait_log("sonic: password received", ms).await.is_some());
        assert!(
            !c.world.mic.borrow().active,
            "the microphone is released with the password"
        );
        c.sleep(300).await;
        snap(c, "sonic_done");
        {
            // the confirmation chime: after the microphone, at the stored volume, a third of a second
            let spk = c.world.speaker.borrow();
            assert_eq!(spk.played.len(), 1);
            let (rate, volume, pcm) = &spk.played[0];
            assert_eq!((*rate, *volume), (16_000, 60));
            assert!((4000..5000).contains(&pcm.len()), "{} samples", pcm.len());
            assert!(pcm.iter().any(|s| s.abs() > 8000) && pcm[0] == 0 && *pcm.last().unwrap() == 0);
            assert!(!spk.overlapped_mic, "half-duplex: never both at once");
        }

        // connected: saved, clock fetched, "connected" shown, then the next stage takes over
        assert!(c.wait_text("Connected", 4000).await);
        snap(c, "connected");
        assert_eq!(
            c.world.wifi.borrow().connects(),
            [(SSID.to_string(), PASSWORD.to_string())]
        );
        assert!(c.wait_log("ui: route Home", 8000).await.is_some());
        assert_eq!(phases(c), [Phase::WifiSetup, Phase::Online]);
        assert_eq!(routes(c), [Route::Wifi, Route::Home]);
        assert_eq!(link(c.world).as_deref(), Some(SSID));
        assert!(
            c.world.device_unix().is_some_and(|t| t >= 1_796_817_600),
            "wall clock set from HTTP Date"
        );
        let req = c.world.net.borrow().requests.clone();
        assert_eq!(req.len(), 1);
        assert!(req[0]
            .2
            .starts_with("HEAD /generate_204 HTTP/1.1\r\nHost: connectivitycheck.gstatic.com\r\n"));
        c.sleep(500).await;
        assert!(c.sees("12:00"), "the home clock shows the fetched time");
        snap(c, "home");
        // the phases the UI was told about, in order
        let sonic: Vec<SonicPhase> = c
            .models()
            .into_iter()
            .filter_map(|m| {
                if let Model::Sonic(SonicModel::Phase(p)) = m {
                    Some(p)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(sonic.first(), Some(&SonicPhase::Hearing));
        assert_eq!(sonic.last(), Some(&SonicPhase::Done));
        assert!(sonic
            .iter()
            .any(|p| matches!(p, SonicPhase::Receiving(n) if *n >= 50)));
    });
    assert_eq!(saved(&world), [SSID]);
    assert_eq!(world.mic.borrow().opens, 1);
}

#[test]
fn wrong_password_is_reported_and_retry_uses_a_new_session() {
    let world = core2();
    go(&world, async |c| {
        let url1 = open_sonic(c, SSID).await;
        say(c, &url1, "not-the-password").await;
        assert!(c.wait_text("Wrong password", 8000).await);
        snap(c, "wrong_password");
        assert_eq!(
            wifi_models(c).last(),
            Some(&WifiModel::Failed {
                ssid: SSID.into(),
                reason: WifiFail::WrongPassword
            })
        );
        assert_eq!(link(c.world), None);
        assert!(
            !c.world.kv.borrow().map.contains_key("wifi"),
            "a rejected password is not saved"
        );
        assert!(!c.world.mic.borrow().active);

        assert!(c.tap_text("Retry").await);
        assert!(c.wait_text("Listening…", 3000).await);
        let url2 = c.read_qr().unwrap();
        assert_ne!(url1, url2, "a new session has a new key");
        say(c, &url2, PASSWORD).await;
        assert!(c.wait_log("ui: route Home", 15_000).await.is_some());
        assert_eq!(
            c.world.wifi.borrow().connects(),
            [
                (SSID.to_string(), "not-the-password".to_string()),
                (SSID.to_string(), PASSWORD.to_string())
            ]
        );
    });
    assert_eq!(saved(&world), [SSID]);
}

#[test]
fn a_frame_for_the_first_session_does_not_open_the_second() {
    // the sound recorded during one session must be worthless in the next
    let world = core2();
    go(&world, async |c| {
        let url1 = open_sonic(c, SSID).await;
        c.key(Key::A, 80).await; // back: cancel
        assert!(c.wait_log("session 1 stopped", 2000).await.is_some());
        let url2 = open_sonic(c, SSID).await;
        assert_ne!(url1, url2);
        say(c, &url1, PASSWORD).await;
        assert!(c
            .wait_log("frame not accepted (undecodable 0, not authentic 1)", 2000)
            .await
            .is_some());
        assert_eq!(link(c.world), None);
        assert!(c.world.wifi.borrow().connects().is_empty());
    });
}

#[test]
fn open_network_connects_without_a_password() {
    let world = core2();
    go(&world, async |c| {
        assert!(c.wait_text("Guest", 8000).await);
        assert!(c.tap_text("Guest").await);
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        assert_eq!(
            c.actions().last(),
            Some(&Action::WifiConnect {
                ssid: "Guest".into()
            })
        );
        assert_eq!(
            c.world.wifi.borrow().connects(),
            [("Guest".to_string(), String::new())]
        );
        assert_eq!(
            c.world.mic.borrow().opens,
            0,
            "no microphone for an open network"
        );
    });
    assert_eq!(saved(&world), ["Guest"]);
}

#[test]
fn cyrillic_ssid_and_password() {
    let world = core2();
    go(&world, async |c| {
        let url = open_sonic(c, CAFE).await;
        assert!(c.sees(CAFE), "the title shows the Cyrillic name");
        snap(c, "sonic_cyrillic");
        assert!(
            url.contains("%D0%9A"),
            "the SSID is percent-encoded in the URL: {url}"
        );
        say(c, &url, CAFE_PASSWORD).await;
        assert!(c.wait_log("ui: route Home", 15_000).await.is_some());
        assert_eq!(
            c.world.wifi.borrow().connects(),
            [(CAFE.to_string(), CAFE_PASSWORD.to_string())]
        );
    });
    assert_eq!(saved(&world), [CAFE]);
}

/// As [`go`], with the backlight's dimming switched on (off in the simulation kit by default).
fn go_dimming(world: &World, script: impl AsyncFnOnce(&Ctl<'_>)) {
    let mut cfg = cfg();
    cfg.tuning.dim = true;
    run_station(world, &cfg, TimeMode::Virtual, script).unwrap()
}

fn backlight(c: &Ctl<'_>) -> Option<u8> {
    c.world.power.borrow().backlight
}

#[test]
fn an_idle_home_screen_dims_then_goes_dark_and_the_first_press_only_wakes_it() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    go_dimming(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        let user = backlight(c).expect("the brightness of the settings was applied");
        assert!(user > station::dim::DIM_PERCENT, "{user}");
        // half a minute without anybody: dimmed; five minutes: dark (the plain clock)
        c.sleep(25_000).await;
        assert_eq!(backlight(c), Some(user));
        c.sleep(8_000).await;
        assert_eq!(backlight(c), Some(station::dim::DIM_PERCENT));
        c.sleep(280_000).await;
        assert_eq!(backlight(c), Some(0));
        assert!(c.wait_log("ui: backlight Off", 1).await.is_some());
        // a key: the light comes back at once, and nothing else happens
        c.key(Key::C, 80).await;
        c.sleep(200).await;
        assert_eq!(backlight(c), Some(user));
        assert_eq!(
            routes(c),
            [Route::Home],
            "the press that woke the screen was not a command"
        );
        assert!(c.actions().is_empty());
        // the next one is a command again
        c.key(Key::C, 80).await;
        assert!(c.wait_log("ui: route Settings", 3000).await.is_some());
        // in Settings: dimmed after half a minute, never dark
        c.sleep(40_000).await;
        assert_eq!(backlight(c), Some(station::dim::DIM_PERCENT));
        c.sleep(600_000).await;
        assert_eq!(backlight(c), Some(station::dim::DIM_PERCENT));
        // a touch wakes it without pressing what is under the finger
        let before = c.actions();
        assert!(c.tap_text("Brightness").await);
        c.sleep(200).await;
        assert_eq!(backlight(c), Some(user));
        assert_eq!(
            c.actions(),
            before,
            "the touch that woke the screen set nothing"
        );
        // ... and input counts again from then on
        c.key(Key::A, 80).await;
        c.sleep(500).await;
        assert_eq!(routes(c).last(), Some(&Route::Home));
    });
}

#[test]
fn the_radio_sleeps_after_ten_quiet_seconds_and_wakes_at_a_touch() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    go(&world, async |c| {
        let radio = || c.world.wifi.borrow().power_save.clone();
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        // coming online was the last thing that happened: awake for ten seconds after it
        c.sleep(8_000).await;
        assert!(radio().is_empty());
        c.sleep(4_000).await;
        assert_eq!(radio(), [true]);
        // a touch: awake at once (whatever it asks for finds the radio awake) ...
        // (on the status bar: nothing to press there)
        c.touch(TouchPhase::Down, 160, 8).await;
        c.sleep(100).await;
        assert_eq!(radio(), [true, false]);
        // ... for as long as the finger is busy, and ten seconds after it
        for _ in 0..15 {
            c.sleep(1_000).await;
            c.touch(TouchPhase::Move, 161, 8).await;
        }
        c.touch(TouchPhase::Up, 161, 8).await;
        c.sleep(8_000).await;
        assert_eq!(radio(), [true, false]);
        c.sleep(4_000).await;
        assert_eq!(radio(), [true, false, true]);
        // a key
        c.key(Key::B, 80).await;
        c.sleep(100).await;
        assert_eq!(radio(), [true, false, true, false]);
        c.sleep(12_000).await;
        assert_eq!(radio(), [true, false, true, false, true]);
        // the access point goes away: awake at once, while the station looks for it and for
        // ten seconds after it is back
        c.world.set_ap_visible(SSID, false);
        c.sleep(3_000).await;
        assert_eq!(radio(), [true, false, true, false, true, false]);
        c.world.set_ap_visible(SSID, true);
        assert!(c.wait_until(60_000, || link(c.world).is_some()).await);
        c.sleep(8_000).await;
        assert_eq!(radio().len(), 6);
        c.sleep(4_000).await;
        assert_eq!(radio().len(), 7);
    });
}

#[test]
fn the_setup_screens_are_never_dimmed() {
    let world = core2();
    go_dimming(&world, async |c| {
        assert!(c.wait_text(SSID, 12_000).await);
        let user = backlight(c).expect("the brightness of the settings was applied");
        c.sleep(900_000).await;
        assert_eq!(backlight(c), Some(user));
        assert!(
            c.world
                .power
                .borrow()
                .backlight_history
                .iter()
                .all(|b| *b == user),
            "{:?}",
            c.world.power.borrow().backlight_history
        );
    });
}

#[test]
fn reboot_with_a_saved_network_goes_straight_online() {
    let world = core2();
    go(&world, async |c| set_up(c, SSID, PASSWORD).await);
    let scans = world.wifi.borrow().scans();
    go(&world, async |c| {
        c.sleep(300).await;
        snap(c, "boot_splash");
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        assert_eq!(phases(c), [Phase::Online], "no setup phase");
        assert_eq!(routes(c), [Route::Home]);
        assert!(c.actions().is_empty(), "no user action was needed");
        assert_eq!(
            c.world.wifi.borrow().scans(),
            scans + 1,
            "one scan to see what is in range"
        );
        assert_eq!(
            c.world.wifi.borrow().connects().last(),
            Some(&(SSID.to_string(), PASSWORD.to_string()))
        );
        assert_eq!(
            c.world.mic.borrow().opens,
            1,
            "the microphone stayed off this time"
        );
        assert!(c
            .models()
            .contains(&Model::Boot(format!("Wi\u{2011}Fi: {SSID}"))));
        assert_eq!(
            c.world.kv.borrow().writes,
            1,
            "nothing is rewritten when nothing changed"
        );
    });
}

#[test]
fn two_saved_networks_strongest_first_then_fallback() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD), (CAFE, CAFE_PASSWORD)]);
    // both in range: the stronger one wins, whatever the order they were used in
    remember(&world, &[(CAFE, CAFE_PASSWORD), (SSID, PASSWORD)]);
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        assert_eq!(link(c.world).as_deref(), Some(SSID));
    });
    // the stronger one changed its password: after the rejection the other one is used
    world.wifi.borrow_mut().aps[0].password = Some("changed".into());
    world.wifi.borrow_mut().calls.clear();
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
        assert_eq!(link(c.world).as_deref(), Some(CAFE));
        let tried: Vec<String> = c
            .world
            .wifi
            .borrow()
            .connects()
            .into_iter()
            .map(|c| c.0)
            .collect();
        assert_eq!(tried, [SSID, CAFE]);
        assert_eq!(phases(c), [Phase::Online], "no setup screen in between");
    });
    assert_eq!(
        saved(&world),
        [CAFE, SSID],
        "the one in use is now the most recent"
    );
}

#[test]
fn saved_network_with_a_changed_password_is_tried_three_times_before_the_password_is_asked_for() {
    let world = core2();
    remember(&world, &[(SSID, "old-password")]);
    go(&world, async |c| {
        assert!(
            c.wait_text("The saved password was not accepted", 30_000)
                .await
        );
        assert_eq!(phases(c), [Phase::WifiSetup]);
        assert_eq!(
            c.world.wifi.borrow().connects().len(),
            station::wifi::KEY_REJECTS as usize,
            "one refusal proves nothing: the stored password is tried again first"
        );
        assert!(wifi_models(c).contains(&WifiModel::Rejected { ssid: SSID.into() }));
        // the stored password can be tried once more, or a new one entered
        assert!(c.sees("Try again") && c.sees("Enter password"));
        assert!(c.tap_text("Enter password").await);
        let url = {
            assert!(c.wait_text("Listening…", 3000).await);
            c.read_qr().unwrap()
        };
        say(c, &url, PASSWORD).await;
        assert!(c.wait_log("ui: route Home", 15_000).await.is_some());
    });
    run(TimeMode::Virtual, async {
        let s = Settings::load(&mut world.kv_dev()).await;
        assert_eq!(
            s.networks[0].password,
            PASSWORD.as_bytes(),
            "the new password replaced the old one"
        );
    });
}

#[test]
fn one_refusal_of_a_stored_password_is_retried_without_a_word() {
    // what the first real board did after every reset: the access point still held the old
    // association and refused the first attempt
    let world = core2();
    remember(&world, &[(SSID, "for-a-moment")]);
    go(&world, async |c| {
        assert!(c
            .wait_log("wifi: could not connect", 10_000)
            .await
            .is_some());
        c.world.wifi.borrow_mut().aps[0].password = Some("for-a-moment".into());
        assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
        assert_eq!(c.world.wifi.borrow().connects().len(), 2);
        assert_eq!(phases(c), [Phase::Online], "no setup screen in between");
        assert!(wifi_models(c).is_empty(), "nothing about WiFi was shown");
    });
}

#[test]
fn saved_network_out_of_range_then_appearing_is_joined_without_the_user() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    world.set_ap_visible(SSID, false);
    go(&world, async |c| {
        // two scans without the saved network, then the setup list
        assert!(c.wait_text(CAFE, 12_000).await);
        assert_eq!(phases(c), [Phase::WifiSetup]);
        assert!(c.world.wifi.borrow().connects().is_empty());
        assert!(!c.sees(SSID));
        // the router comes back (a power cut ends): the next periodic scan finds it
        c.sleep(20_000).await;
        c.world.set_ap_visible(SSID, true);
        assert!(c.wait_log("ui: route Home", 40_000).await.is_some());
        assert_eq!(link(c.world).as_deref(), Some(SSID));
        assert_eq!(
            c.actions(),
            [Action::WifiScan],
            "only the scan the screen asked for when it opened"
        );
    });
}

#[test]
fn flaky_access_point_at_boot_is_retried_with_backoff_and_never_given_up() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    world.wifi.borrow_mut().aps[0].dhcp = false; // associates, never hands out an address
    go(&world, async |c| {
        // three attempts behind the splash, then the screen says what goes on
        assert!(c.wait_text("Reconnecting…", 120_000).await);
        assert!(c.sees("No IP address received"));
        assert_eq!(c.world.wifi.borrow().connects().len(), 3);
        assert!(wifi_models(c).contains(&WifiModel::Retrying {
            ssid: SSID.into(),
            reason: WifiFail::NoAddress
        }));
        // the password is stored: it is not asked for, the user can only hurry things up
        assert!(c.sees("Retry now") && c.sees("Other network"));
        assert!(!c.sees("Enter password"));
        assert!(c.tap_text("Retry now").await);
        assert!(c.wait_text("Reconnecting…", 60_000).await);
        let tried = c.world.wifi.borrow().connects().len();
        assert!(tried >= 4, "Retry now started an attempt ({tried})");
        // the access point recovers: the station is online without anybody touching it
        c.world.wifi.borrow_mut().aps[0].dhcp = true;
        assert!(c.wait_log("ui: route Home", 300_000).await.is_some());
        assert_eq!(link(c.world).as_deref(), Some(SSID));
    });
}

#[test]
fn access_point_vanishing_while_online_is_rejoined() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        let before = c.world.wifi.borrow().connects().len();
        c.world.set_ap_visible(SSID, false);
        assert!(c.wait_log("link to \"M5EMU\" lost", 1000).await.is_some());
        c.sleep(300).await;
        snap(c, "home_offline");
        // gone for two minutes: one immediate attempt, then the station only looks (scans)
        // until the network is in range again -- it does not hammer the air
        let scans = c.world.wifi.borrow().scans();
        c.sleep(120_000).await;
        let attempts = c.world.wifi.borrow().connects().len() - before;
        assert_eq!(
            attempts, 1,
            "{attempts} attempts while the network is out of range"
        );
        let looked = c.world.wifi.borrow().scans() - scans;
        assert!((5..=9).contains(&looked), "{looked} scans in two minutes");
        assert_eq!(phases(c), [Phase::Online], "the station stays where it was");
        assert_eq!(routes(c), [Route::Home]);
        assert!(c.actions().is_empty());
        // back again
        c.world.set_ap_visible(SSID, true);
        assert!(c.wait_until(150_000, || link(c.world).is_some()).await);
        c.sleep(6000).await;
        snap(c, "home_online_again");
        assert_eq!(
            routes(c),
            [Route::Home],
            "no navigation on a background reconnect"
        );
    });
}

#[test]
fn noise_and_garbage_keep_the_receiver_listening() {
    let world = core2();
    go(&world, async |c| {
        let url = open_sonic(c, SSID).await;
        // loud white noise
        let mut x = 1u32;
        let noise: Vec<i16> = (0..5 * 16_000)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((x >> 16) as i16) / 4
            })
            .collect();
        c.world.mic_play(&noise);
        c.sleep(5200).await;
        assert!(c.sees("Listening…"));
        assert!(c.world.mic.borrow().active);
        // a frame cut off half way: detected, not decodable
        let full =
            stationsim::password_sound(&url, PASSWORD.as_bytes(), [3; 32], 200, 0.5).unwrap();
        c.world.mic_play(&full[..full.len() / 2]);
        assert!(c
            .wait_log(
                "frame not accepted (undecodable 1, not authentic 0)",
                12_000
            )
            .await
            .is_some());
        assert!(c.wait_text("Receive", 1000).await, "the failure is shown");
        snap(c, "sonic_receive_error");
        assert!(c
            .models()
            .contains(&Model::Sonic(SonicModel::Phase(SonicPhase::Failed))));
        // ... and goes away by itself
        assert!(c.wait_text("Listening…", 5000).await);
        assert!(c.world.wifi.borrow().connects().is_empty());
        assert_eq!(c.world.mic.borrow().opens, 1, "one uninterrupted capture");
        // the same session still accepts the real thing
        assert_eq!(c.read_qr().unwrap(), url);
        say(c, &url, PASSWORD).await;
        assert!(c.wait_log("ui: route Home", 15_000).await.is_some());
    });
}

#[test]
fn setup_by_the_classic_sound() {
    // the page's fallback button: the station listens for both sounds at once
    let world = core2();
    go(&world, async |c| {
        let url = open_sonic(c, SSID).await;
        let ms = c.play_password_with(sonic::Modem::Classic, &url, PASSWORD, 300) as u64;
        c.sleep(ms / 2).await;
        assert!(c.sees("Receiving"), "the classic frame's progress is shown");
        assert!(c.wait_log("sonic: password received", ms).await.is_some());
        assert!(c.wait_log("ui: route Home", 15_000).await.is_some());
        assert_eq!(
            c.world.wifi.borrow().connects(),
            [(SSID.to_string(), PASSWORD.to_string())]
        );
    });
}

#[test]
fn cancel_while_listening_releases_the_microphone() {
    let world = core2();
    go(&world, async |c| {
        let _url = open_sonic(c, SSID).await;
        assert!(c.world.mic.borrow().active);
        c.tap(14, 14).await; // the back arrow of the title bar
        assert!(c.wait_log("session 1 stopped", 2000).await.is_some());
        assert_eq!(c.actions().last(), Some(&Action::WifiCancel));
        assert!(!c.world.mic.borrow().active);
        assert!(c.wait_text(CAFE, 3000).await, "back on the list");
        // sound arriving now goes nowhere
        c.world.mic_play(&[1000; 16_000]);
        c.sleep(3000).await;
        assert!(c.world.wifi.borrow().connects().is_empty());
        assert_eq!(c.world.mic.borrow().opens, 1);
    });
}

#[test]
fn cancel_while_connecting_aborts_the_attempt() {
    let world = core2();
    world.wifi.borrow_mut().connect_time = Duration::from_secs(8);
    go(&world, async |c| {
        assert!(c.wait_text("Guest", 8000).await);
        assert!(c.tap_text("Guest").await);
        assert!(c.wait_text("Connecting…", 2000).await);
        snap(c, "connecting");
        c.key(Key::A, 80).await;
        c.sleep(500).await;
        assert_eq!(c.actions().last(), Some(&Action::WifiCancel));
        assert_eq!(
            c.world.wifi.borrow().calls.last(),
            Some(&WifiCall::Disconnect)
        );
        c.sleep(20_000).await;
        assert_eq!(
            link(c.world),
            None,
            "the aborted attempt does not come back"
        );
        assert_eq!(phases(c), [Phase::WifiSetup]);
    });
    assert!(saved(&world).is_empty());
}

#[test]
fn a_sonic_session_ends_by_itself() {
    let world = core2();
    let mut cfg = cfg();
    cfg.tuning.sonic_session_limit = Duration::from_secs(45);
    run_station(&world, &cfg, TimeMode::Virtual, async |c| {
        open_sonic(c, SSID).await;
        c.sleep(40_000).await;
        assert!(c.world.mic.borrow().active);
        assert!(c
            .wait_log("sonic: session timed out", 10_000)
            .await
            .is_some());
        assert!(c.wait_text("Password entry timed out", 2000).await);
        assert!(!c.world.mic.borrow().active);
        assert!(c.wait_text(CAFE, 3000).await, "back on the list");
    })
    .unwrap();
}

#[test]
fn microphone_failure_is_reported() {
    let world = core2();
    world.mic.borrow_mut().fail_open = Some(AudioError::Busy);
    go(&world, async |c| {
        assert!(c.wait_text(SSID, 8000).await);
        assert!(c.tap_text(SSID).await);
        assert!(c.wait_text("Microphone unavailable", 3000).await);
        assert!(c.wait_text(CAFE, 3000).await, "the list is back");
        assert!(!c.world.mic.borrow().active);
    });
}

#[test]
fn forget_a_network() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD), (CAFE, CAFE_PASSWORD)]);
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        // Settings -> Wi-Fi -> the connected network -> Forget
        c.key(Key::C, 80).await;
        assert!(c.wait_text("Brightness", 2000).await);
        assert!(c.tap_text("Wi\u{2011}Fi").await);
        assert!(c.wait_text(CAFE, 8000).await);
        c.settle(4000).await;
        assert!(c.sees("Saved"), "the other saved network is marked");
        snap(c, "list_with_saved");
        assert!(c.tap_text(SSID).await);
        assert!(c.wait_text("Forget", 2000).await);
        snap(c, "saved_dialog");
        assert!(c.tap_text("Forget").await);
        c.sleep(500).await;
        assert_eq!(
            c.actions().last(),
            Some(&Action::WifiForget { ssid: SSID.into() })
        );
        assert_eq!(
            link(c.world),
            None,
            "forgetting the network in use leaves it"
        );
    });
    assert_eq!(saved(&world), [CAFE]);
}

#[test]
fn settings_are_applied_saved_once_and_survive_a_reboot() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    let out = run_station(&world, &cfg(), TimeMode::Virtual, async |c| {
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        let writes = c.world.kv.borrow().writes;
        c.key(Key::C, 80).await;
        assert!(c.wait_text("Brightness", 2000).await);
        assert_eq!(c.actions().last(), Some(&Action::LoadSettings));
        let settings = c
            .models()
            .into_iter()
            .find_map(|m| {
                if let Model::Settings(s) = m {
                    Some(s)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!((settings.volume, settings.brightness), (60, 80));
        assert_eq!(settings.wifi_ssid.as_deref(), Some(SSID));
        assert_eq!(settings.ip.as_deref(), Some("192.168.4.2"));
        assert_eq!((settings.free_ram_kb, settings.free_psram_kb), (100, 3800));
        snap(c, "settings");
        // three quick steps of the brightness stepper, one of the volume
        let y = c.find_text("Brightness")[0].cy() as i16;
        for _ in 0..3 {
            c.tap(192, y).await; // "-"
        }
        let y = c.find_text("Volume")[0].cy() as i16;
        c.tap(293, y).await; // "+"
        assert_eq!(
            c.world.power.borrow().backlight_history,
            [80, 70, 60, 50],
            "applied at once"
        );
        assert_eq!(
            c.world.kv.borrow().writes,
            writes,
            "not written while the user is still tapping"
        );
        assert!(c.wait_log("station: settings saved", 4000).await.is_some());
        assert_eq!(
            c.world.kv.borrow().writes,
            writes + 1,
            "one write for the burst"
        );
        // About
        assert!(c.scroll_to_text("About").await);
        assert!(c.tap_text("About").await);
        assert!(c.wait_text("Free RAM", 2000).await);
        assert!(c.sees("192.168.4.2") && c.sees("100 KB") && c.sees("3800 KB"));
        snap(c, "about");
        // Reboot (confirmed)
        c.key(Key::A, 80).await;
        assert!(c.scroll_to_text("Reboot").await);
        assert!(c.tap_text("Reboot").await);
        c.settle(2000).await;
        snap(c, "reboot_dialog");
        let buttons = c.find_text("Reboot");
        let b = buttons.last().unwrap();
        c.tap(b.cx() as i16, b.cy() as i16).await;
        c.sleep(60_000).await;
        unreachable!("the station should have rebooted");
    });
    assert_eq!(out, Outcome::Exit(Exit::Reboot));
    assert_eq!(world.power.borrow().reboots, 1);
    go(&world, async |c| {
        assert!(c
            .wait_log("settings loaded: volume 70 brightness 50", 1000)
            .await
            .is_some());
        assert_eq!(c.world.power.borrow().backlight, Some(50));
    });
}

#[test]
fn the_time_zone_is_applied_at_once_and_survives_a_reboot() {
    fn clock(c: &Ctl<'_>) -> Option<(u8, u8)> {
        c.models().into_iter().rev().find_map(|m| match m {
            Model::Status(s) => s.time,
            _ => None,
        })
    }
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        assert!(c.wait_until(5000, || clock(c).is_some()).await);
        let (h0, m0) = clock(c).unwrap();
        c.key(Key::C, 80).await;
        assert!(c.wait_text("Brightness", 2000).await);
        // the model that comes with the settings: UTC until the user says otherwise
        assert!(c.models().contains(&Model::UtcOffset(0)));
        assert!(c.scroll_to_text("Time zone").await);
        assert!(c.tap_text("Time zone").await);
        assert!(c.wait_text("1 hour", 2000).await, "the editor");
        snap(c, "settings_time_zone");
        // three hours and a half east: "+" of the hour stepper, then of the quarter stepper
        let y = c.find_text("1 hour")[0].cy() as i16;
        for _ in 0..3 {
            c.tap(293, y).await;
        }
        let y = c.find_text("15 min")[0].cy() as i16;
        for _ in 0..2 {
            c.tap(293, y).await;
        }
        assert_eq!(c.actions().last(), Some(&Action::SetUtcOffset(210)));
        assert!(c.wait_text("UTC+3:30", 2000).await);
        // the clock follows at once
        assert!(
            c.wait_until(2000, || {
                let (h, m) = clock(c).unwrap();
                let was = h0 as u32 * 60 + m0 as u32;
                let is = h as u32 * 60 + m as u32;
                (is + 1440 - was) % 1440 >= 210 && (is + 1440 - was) % 1440 <= 212
            })
            .await,
            "{:?} -> {:?}",
            (h0, m0),
            clock(c)
        );
        assert!(c.wait_log("station: settings saved", 4000).await.is_some());
    });
    // the next boot starts with it
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        c.key(Key::C, 80).await;
        assert!(c.wait_text("Brightness", 2000).await);
        assert!(c.models().contains(&Model::UtcOffset(210)));
        assert!(c.scroll_to_text("Time zone").await);
        assert!(c.sees("UTC+3:30"));
    });
}

#[test]
fn no_clock_source_is_believed_before_the_build_date() {
    // the firmware was built "tomorrow" (as seen from the test world's clock): its time
    // server says it is earlier than that, so the answer is not used
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    let mut config = cfg();
    config.build_unix = 4_000_000_000;
    run_station(&world, &config, TimeMode::Virtual, async |c| {
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        c.sleep(3000).await;
        let shown = c.models().into_iter().rev().find_map(|m| match m {
            Model::Status(s) => Some(s.time),
            _ => None,
        });
        assert_eq!(shown, Some(None), "no time on the status bar");
        assert!(c.world.clock.get().is_none(), "the RTC is not set from it");
    });
    // built in the past: both are fine
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    let mut config = cfg();
    config.build_unix = 1_000_000_000;
    run_station(&world, &config, TimeMode::Virtual, async |c| {
        assert!(c.wait_log("time: set", 10_000).await.is_some());
    });
}

#[test]
fn words_with_the_ui_s_own_hyphen_are_found_on_both_screens() {
    // "Wi‑Fi" is written with a non-breaking hyphen by the UI; a test may type "Wi-Fi"
    for world in [core2(), epaper()] {
        remember(&world, &[(SSID, PASSWORD)]);
        go(&world, async |c| {
            assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
            if c.world.caps.input.touch {
                c.key(Key::C, 80).await;
            } else {
                // two buttons: up from "Call Grok" wraps to Settings, PWR twice opens it
                c.single(Key::A).await;
                c.double(Key::B).await;
            }
            assert!(c.wait_log("ui: route Settings", 5000).await.is_some());
            c.settle(3000).await;
            assert!(c.sees("Wi-Fi"), "{}", c.world.caps.name);
        });
    }
}

#[test]
fn a_platform_that_never_answers_is_given_up_on() {
    let world = core2();
    world.wifi.borrow_mut().connect_silent = true;
    go(&world, async |c| {
        assert!(c.wait_text("Guest", 8000).await);
        assert!(c.tap_text("Guest").await);
        assert!(c.wait_text("The network does not respond", 45_000).await);
        assert_eq!(
            c.world.wifi.borrow().calls.last(),
            Some(&WifiCall::Disconnect)
        );
    });
}

#[test]
fn a_failed_scan_shows_an_empty_list_and_the_next_one_recovers() {
    let world = core2();
    world.wifi.borrow_mut().scans_fail = 1;
    go(&world, async |c| {
        assert!(c.wait_text("No networks found", 5000).await);
        snap(c, "no_networks");
        // the periodic rescan (no link) brings the list
        assert!(c.wait_text(SSID, 20_000).await);
    });
}

#[test]
fn hidden_duplicate_and_enterprise_networks() {
    let world = World::new(stationsim::boards::CORE2_V13);
    world.add_ap(Ap::new("Mesh", "password", -80));
    world.add_ap(Ap::new("Mesh", "password", -45)); // a second node of the same network
    world.add_ap(Ap::new("", "hidden-one", -30));
    let mut corp = Ap::new("Corp", "x", -35);
    corp.auth = WifiAuth::Enterprise;
    world.add_ap(corp);
    go(&world, async |c| {
        assert!(c.wait_text("Mesh", 8000).await);
        let nets = wifi_models(c)
            .into_iter()
            .find_map(|m| {
                if let WifiModel::Networks(n) = m {
                    Some(n)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(
            nets.len(),
            1,
            "one row per SSID; hidden and 802.1X networks are left out"
        );
        assert_eq!(
            (nets[0].ssid.as_str(), nets[0].bars),
            ("Mesh", 4),
            "the strongest node counts"
        );
    });
    let e = |ssid: &str, rssi| ScanEntry {
        ssid: ssid.into(),
        rssi,
        auth: WifiAuth::Psk,
        channel: 1,
        bssid: [0; 6],
    };
    let tidy = station::wifi::tidy_scan(vec![e("b", -70), e("a", -70), e("b", -50), e("", -10)]);
    assert_eq!(
        tidy.iter()
            .map(|t| (t.ssid.as_str(), t.rssi))
            .collect::<Vec<_>>(),
        [("b", -50), ("a", -70)]
    );
    assert_eq!(
        [-50, -60, -70, -80, -95].map(station::wifi::bars),
        [4, 3, 2, 1, 0]
    );
}

#[test]
fn no_time_server_does_not_hold_up_the_handover() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    world.net.borrow_mut().online = false;
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 12_000).await.is_some());
        assert_eq!(c.world.device_unix(), None);
        c.sleep(500).await;
        assert!(!c.sees("12:00"));
        // the job keeps trying for a while; when the server is back the clock appears
        c.world.net.borrow_mut().online = true;
        assert!(
            c.wait_until(40_000, || c.world.device_unix().is_some())
                .await
        );
    });
}

#[test]
fn idle_is_idle() {
    let world = core2();
    remember(&world, &[(SSID, PASSWORD)]);
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        c.sleep(5000).await;
        let (flushes, scans, writes) = (
            c.world.display.borrow().flushes,
            c.world.wifi.borrow().scans(),
            c.world.kv.borrow().writes,
        );
        c.sleep(600_000).await; // ten minutes
        let d = c.world.display.borrow();
        assert!(
            d.flushes - flushes <= 12,
            "{} flushes in ten idle minutes (the clock changes ten times)",
            d.flushes - flushes
        );
        assert_eq!(
            c.world.wifi.borrow().scans(),
            scans,
            "no scanning while online and not asked"
        );
        assert_eq!(c.world.kv.borrow().writes, writes);
        assert_eq!(c.world.mic.borrow().opens, 0);
        assert!(c.sees("12:10"), "the clock advanced");
        assert_eq!(
            c.world.net.borrow().requests.len(),
            1,
            "one time request per connection"
        );
    });
}

// ---------------------------------------------------------------------------------------------
// The e-paper board: 200x200, black and white, slow, two keys, no touch.

fn epaper() -> World {
    let w = World::new(stationsim::boards::EPAPER_1IN54_V2);
    w.add_ap(Ap::new(SSID, PASSWORD, -40));
    w.add_ap(Ap::new(CAFE, CAFE_PASSWORD, -60));
    w
}

fn assert_mono(c: &Ctl<'_>) {
    assert!(
        c.glass().px.iter().all(|&p| p == 0 || p == 0xFFFF),
        "only black and white reach a mono panel"
    );
}

#[test]
fn epaper_setup_with_two_keys() {
    let world = epaper();
    go(&world, async |c| {
        // the first run begins with the buttons card; PWR twice goes on
        assert!(c.wait_text("twice to go on", 10_000).await);
        c.settle(3000).await;
        assert_mono(c);
        snap(c, "buttons");
        c.double(Key::B).await;
        assert!(c.wait_text(SSID, 10_000).await);
        c.settle(3000).await;
        assert_mono(c);
        snap(c, "list");
        assert_eq!(
            c.world.power.borrow().backlight,
            None,
            "no backlight on this board"
        );
        // PWR moves the focus to the second network, PWR twice chooses it
        c.single(Key::B).await;
        c.double(Key::B).await;
        assert!(c.wait_text("Listening…", 5000).await);
        assert_eq!(
            c.actions().last(),
            Some(&Action::WifiPasswordBySound { ssid: CAFE.into() })
        );
        c.settle(3000).await;
        assert_mono(c);
        snap(c, "sonic_listening");
        let url = c.read_qr().expect("the QR code is readable at 200x200");
        // while listening the slow panel is left alone: the level meter moves in coarse steps only
        let flushes = c.world.display.borrow().flushes;
        c.sleep(10_000).await;
        assert!(
            c.world.display.borrow().flushes - flushes <= 2,
            "no animation on a slow panel"
        );
        say(c, &url, CAFE_PASSWORD).await;
        assert!(c.wait_text("Connected", 8000).await);
        assert_mono(c);
        snap(c, "connected");
        assert!(c.wait_log("ui: route Home", 10_000).await.is_some());
        c.settle(3000).await;
        assert_mono(c);
        snap(c, "home");
        assert_eq!(link(c.world).as_deref(), Some(CAFE));
    });
    assert_eq!(saved(&world), [CAFE]);
}

#[test]
fn epaper_cancel_with_a_long_press_and_wrong_password_retry() {
    let world = epaper();
    go(&world, async |c| {
        assert!(c.wait_text("twice to go on", 10_000).await);
        c.double(Key::B).await;
        assert!(c.wait_text(SSID, 10_000).await);
        c.double(Key::B).await; // the first row is focused
        assert!(c.wait_text("Listening…", 5000).await);
        c.double(Key::A).await; // back
        assert!(c.wait_log("session 1 stopped", 3000).await.is_some());
        assert!(!c.world.mic.borrow().active);
        assert!(c.wait_text(CAFE, 5000).await);
        c.double(Key::B).await;
        assert!(c.wait_text("Listening…", 5000).await);
        c.settle(3000).await;
        let url = c.read_qr().unwrap();
        say(c, &url, "wrong").await;
        assert!(c.wait_text("Wrong password", 12_000).await);
        c.settle(3000).await;
        snap(c, "wrong_password");
        // "Other network" has the focus, "Retry" (a new password) is next
        c.single(Key::B).await;
        c.double(Key::B).await;
        assert!(c.wait_text("Listening…", 5000).await);
        c.settle(3000).await;
        let url = c.read_qr().unwrap();
        say(c, &url, PASSWORD).await;
        assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
        assert_eq!(link(c.world).as_deref(), Some(SSID));
    });
}

#[test]
fn epaper_idle_does_not_refresh() {
    let world = epaper();
    remember(&world, &[(SSID, PASSWORD)]);
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 15_000).await.is_some());
        c.sleep(10_000).await;
        let flushes = c.world.display.borrow().flushes;
        c.sleep(55_000).await;
        // one minute passes: at most the clock changed
        assert!(c.world.display.borrow().flushes - flushes <= 2);
    });
}

#[test]
fn link_error_texts() {
    // the reasons a platform reports map onto distinct, human-readable failures
    for (e, text) in [
        (LinkError::AuthFailed, "authentication failed"),
        (LinkError::NotFound, "network not found"),
        (LinkError::NoAddress, "no address"),
    ] {
        assert_eq!(e.to_string(), text);
    }
}

#[test]
fn epaper_long_press_that_starts_during_a_refresh_is_still_a_long_press() {
    // key edges carry the time they happened: a panel refresh of 300 ms between the two
    // edges being produced and being handled must not turn a hold (Home) into a single press
    let world = World::new(stationsim::boards::EPAPER_1IN54_V2);
    world.add_ap(Ap::open("Guest", -50));
    remember(&world, &[("Guest", "")]);
    go(&world, async |c| {
        assert!(c.wait_log("ui: route Home", 15_000).await.is_some());
        c.settle(3000).await;
        // to Settings: up from "Call Grok" wraps to it, PWR twice opens it
        c.single(Key::A).await;
        c.double(Key::B).await;
        assert!(c.wait_log("ui: route Settings", 3000).await.is_some());
        c.settle(3000).await;
        // a short press (starts a refresh after its window) followed by a hold that begins
        // while the glass is busy
        c.key(Key::B, 80).await;
        c.sleep(350).await;
        c.key(Key::A, 700).await;
        assert!(
            c.wait_log("ui: route Home", 3000).await.is_some(),
            "the hold means Home"
        );
    });
}

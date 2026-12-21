//! Apps through the whole station: the bot's shell (`build`, `run`, `stop`, `home`), the app
//! service, the picture on the glass, input, and the UI's app route. Station + in-process
//! fakegrok over real TCP, as in `cloud.rs`.

mod common;

use std::time::Duration;

use common::*;
use embassy_futures::join::join;
use fakegrok::computer::{EnqueueSpec, RequestRecord};
use station::platform::{BoardCaps, Key, TouchPhase};
use stationsim::{AudioEvent, Ctl, FrameBuf, Outcome, TraceItem};
use uikit::strings::EN as T;
use uimodel::{Action, Model, Rect};

fn lab_with_apps(caps: BoardCaps) -> Lab {
    let mut lab = Lab::new(caps);
    lab.cloud().apps = true;
    lab
}

#[test]
fn a_prebuilt_app_runs_on_the_screen_and_is_stopped() {
    let clock = buildsrv::testutil::example("clock.rs").expect("the SDK example builds");
    let lab = lab_with_apps(stationsim::boards::CORE2_V13);
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        let r = lab
            .request(EnqueueSpec::upload("/apps/clock.wasm", &clock))
            .await;
        assert!(r.error.is_none(), "upload: {r:?}");
        let before = c.glass();
        // in the background: the shell request returns, the app keeps the screen
        let out = lab.ok("run /apps/clock.wasm & sleep 2; apps").await;
        assert!(out.contains("clock"), "/proc/apps lists it: {out}");
        assert!(
            c.wait_until(5000, || c
                .models()
                .iter()
                .any(|m| matches!(m, Model::App(Some(app)) if app.name == "clock")))
                .await,
            "the UI is told about the foreground app: {:?}",
            c.models().iter().rev().take(6).collect::<Vec<_>>()
        );
        assert!(c.wait_log("ui: route App", 5000).await.is_some());
        c.settle(1500).await;
        assert!(c.glass() != before, "the app's picture is on the glass");
        // the bot looks at it, then stops it
        let shot = lab
            .ok("screenshot /tmp/app.png && ls -l /tmp/app.png")
            .await;
        assert!(shot.contains("app.png"), "{shot}");
        lab.ok("stop clock").await;
        assert!(
            c.wait_until(5000, || matches!(
                c.models().iter().rev().find(|m| matches!(m, Model::App(_))),
                Some(Model::App(None))
            ))
            .await,
            "the app left the screen"
        );
        let apps = lab.ok("apps").await;
        assert!(!apps.contains("running"), "{apps}");
        // this station has no build server (the product): `build` says at once where apps
        // are made, and leaves no file
        let r = lab
            .sh("echo 'fn main() {}' > /home/x.rs; build /home/x.rs; echo status $?; ls /home")
            .await;
        let sentence = format!(
            "build: apps are compiled on your own computer, not on the station: \
             get the SDK from {}\n",
            appsvc::SDK_URL
        );
        assert_eq!(
            (r.stdout.as_str(), r.stderr.as_str()),
            ("status 1\nx.rs\n", sentence.as_str()),
            "{r:?}"
        );
    })
    .unwrap();
    lab.no_violations();
}

/// A build server for this test process (compiles with the host's rustc for wasm32).
fn build_server() -> &'static str {
    static URL: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    URL.get_or_init(|| {
        let cache = std::env::temp_dir().join("station-tests-buildsrv");
        let cfg = buildsrv::testutil::config(cache);
        let builder = std::sync::Arc::new(buildsrv::Builder::new(cfg).expect("build server"));
        let addr = buildsrv::server::spawn(builder, "127.0.0.1:0").expect("listen");
        format!("http://{addr}")
    })
}

fn example_source(name: &str) -> String {
    std::fs::read_to_string(buildsrv::testutil::examples_dir().join(name)).unwrap()
}

/// A program that never yields: no `frame()`, no sleep, no end.
const SPIN: &str = r#"//! Spins without ever asking for a frame.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "spin");

fn main() {
    let mut x: u32 = 1;
    loop {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        core::hint::black_box(x);
    }
}
"#;

/// A program that takes the whole screen, computes as much as it is allowed to, ignores every
/// touch and key, and never ends.
const HOG: &str = r#"//! Fills the screen forever and listens to nobody.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "hog", fullscreen = true);

fn main() {
    let mut x: u32 = 1;
    loop {
        for _ in 0..20000 {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            core::hint::black_box(x);
        }
        gfx::clear(rgb((x >> 8) as u8, (x >> 16) as u8, (x >> 24) as u8));
        gfx::frame();
    }
}
"#;

#[test]
fn the_bot_builds_runs_and_installs_an_app() {
    let mut lab = lab_with_apps(stationsim::boards::CORE2_V13);
    lab.cloud().build_url = Some(leak(build_server().to_string()));
    lab.go(async |c| {
        lab.sign_in(c, false).await;
        lab.machine().await;
        // the bot writes a program and builds it on the station
        let src = example_source("clock.rs");
        let r = lab
            .request(EnqueueSpec::upload("/home/clock.rs", src.as_bytes()))
            .await;
        assert!(r.error.is_none(), "{r:?}");
        let out = lab
            .sh("cd /home && build clock.rs -o /apps/clock.wasm")
            .await;
        assert_eq!(out.exit_code, Some(0), "build: {out:?}");
        assert!(lab.ok("ls -l /apps").await.contains("clock.wasm"));
        // a mistake comes back as compiler text
        let r = lab
            .request(EnqueueSpec::upload(
                "/home/bad.rs",
                b"fn main() { let x: u32 = \"no\"; }",
            ))
            .await;
        assert!(r.error.is_none(), "{r:?}");
        let bad = lab.sh("build /home/bad.rs -o /apps/bad.wasm").await;
        assert_ne!(bad.exit_code, Some(0), "{bad:?}");
        assert!(
            (bad.stdout.clone() + &bad.stderr).contains("error"),
            "diagnostics reach the bot: {bad:?}"
        );
        // run it for a moment in the foreground, with its picture on the glass
        let before = c.glass();
        let run = lab
            .sh("timeout 3 run /apps/clock.wasm; echo status $?")
            .await;
        assert!(run.stdout.contains("status"), "{run:?}");
        assert!(c.wait_log("ui: route App", 2000).await.is_some());
        // make it the home screen
        lab.ok("home set /apps/clock.wasm").await;
        assert_eq!(lab.ok("home show").await.trim(), "/apps/clock.wasm");
        assert!(
            c.wait_until(8000, || c.models().iter().any(
                |m| matches!(m, Model::Home(h) if h.app.as_ref().is_some_and(|a| a.name == "clock"))
            ))
            .await,
            "the home screen is the app"
        );
        c.settle(2000).await;
        let home = c.glass();
        assert!(home != before, "the home app draws");
        // the bot's screenshot is what the glass shows
        let shot = lab
            .ok("screenshot /tmp/home.png; ls -l /tmp/home.png")
            .await;
        assert!(shot.contains("home.png"), "{shot}");

        // a program that only spins is ended by the watchdog, and the bot is told why
        for (name, text) in [("spin", SPIN), ("hog", HOG)] {
            let r = lab
                .request(EnqueueSpec::upload(
                    &format!("/home/{name}.rs"),
                    text.as_bytes(),
                ))
                .await;
            assert!(r.error.is_none(), "{r:?}");
            let out = lab
                .sh(&format!("build /home/{name}.rs -o /apps/{name}.wasm"))
                .await;
            assert_eq!(out.exit_code, Some(0), "build {name}: {out:?}");
        }
        let spin = lab.sh("run /apps/spin.wasm").await;
        assert_eq!(spin.exit_code, Some(124), "{spin:?}");
        assert!(spin.stdout.contains("watchdog"), "{spin:?}");

        // a program that hogs the screen and the processor within the rules: the station
        // stays responsive, and the bot can stop it
        lab.ok("run /apps/hog.wasm & sleep 1; echo started").await;
        assert!(c.wait_log("ui: route App", 3000).await.is_some());
        assert_eq!(lab.ok("echo still here").await, "still here\n");
        let apps = lab.ok("apps").await;
        assert!(
            apps.lines()
                .any(|l| l.starts_with("hog") && l.contains("fg")),
            "{apps}"
        );
        lab.ok("stop hog").await;
        let apps = lab.ok("apps").await;
        assert!(!apps.lines().any(|l| l.starts_with("hog ")), "{apps}");

        // ... and so can the user, although the app ignores every key and touch: holding
        // key C opens the system's app menu
        lab.ok("run /apps/hog.wasm & sleep 1; echo started").await;
        c.settle(500).await;
        c.tap(160, 120).await;
        c.key(Key::A, 80).await;
        assert!(lab.ok("apps").await.lines().any(|l| l.starts_with("hog ")));
        c.key(Key::C, 900).await;
        assert!(c.wait_text(T.app_stop, 3000).await, "the app menu");
        assert!(c.tap_text(T.app_stop).await);
        assert!(
            c.wait_until(5000, || c.actions().iter().any(
                |a| matches!(a, uimodel::Action::AppStop { name } if name == "hog")
            ))
            .await
        );
        assert!(c.wait_log("apps: hog ended", 5000).await.is_some());
        let apps = lab.ok("apps").await;
        assert!(!apps.lines().any(|l| l.starts_with("hog ")), "{apps}");
        // and back to the built-in clock
        lab.ok("home set clock").await;
        assert_eq!(
            lab.ok("home show").await.trim(),
            "default (built-in home screen)"
        );
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// The rest of the file: the app feature piece by piece. Helpers first.

/// A station with apps and the test process's build server.
fn builder_lab(caps: BoardCaps) -> Lab {
    let mut lab = lab_with_apps(caps);
    lab.cloud().build_url = Some(leak(build_server().to_string()));
    lab
}

/// From boot to "the bot can use the shell".
async fn boot(lab: &Lab, c: &Ctl<'_>) {
    lab.sign_in(c, false).await;
    lab.machine().await;
}

/// The bot writes `/home/FILE` and builds it into `/apps/STEM.wasm`.
async fn install(lab: &Lab, file: &str, text: &str) {
    let r = lab
        .request(EnqueueSpec::upload(
            &format!("/home/{file}"),
            text.as_bytes(),
        ))
        .await;
    assert!(r.error.is_none(), "upload {file}: {r:?}");
    let stem = file.rsplit_once('.').unwrap().0;
    let out = lab
        .sh(&format!("build /home/{file} -o /apps/{stem}.wasm"))
        .await;
    assert_eq!(out.exit_code, Some(0), "build {file}: {out:?}");
}

/// A position in the trace of the station's channels.
fn mark(c: &Ctl<'_>) -> usize {
    c.shared.trace.len()
}

fn models_since(c: &Ctl<'_>, from: usize) -> Vec<Model> {
    c.shared
        .trace
        .since(from)
        .into_iter()
        .filter_map(|t| match t {
            TraceItem::Ui(station::UiMsg::Model(m)) => Some(m),
            _ => None,
        })
        .collect()
}

fn actions_since(c: &Ctl<'_>, from: usize) -> Vec<Action> {
    c.shared
        .trace
        .since(from)
        .into_iter()
        .filter_map(|t| match t {
            TraceItem::Action(a) => Some(a),
            _ => None,
        })
        .collect()
}

/// The foreground app the UI was last told about (`None`: none, or never told).
fn foreground(c: &Ctl<'_>) -> Option<uimodel::AppModel> {
    c.models()
        .into_iter()
        .rev()
        .find_map(|m| match m {
            Model::App(a) => Some(a),
            _ => None,
        })
        .flatten()
}

/// The home app the UI was last told about.
fn home_app(c: &Ctl<'_>) -> Option<uimodel::HomeApp> {
    c.models()
        .into_iter()
        .rev()
        .find_map(|m| match m {
            Model::Home(h) => Some(h.app),
            _ => None,
        })
        .flatten()
}

async fn wait_foreground(c: &Ctl<'_>, name: &str) {
    assert!(
        c.wait_until(10_000, || foreground(c).is_some_and(|a| a.name == name))
            .await,
        "the UI is told about the foreground app {name}: {:?}",
        foreground(c)
    );
}

async fn wait_no_foreground(c: &Ctl<'_>) {
    assert!(
        c.wait_until(10_000, || foreground(c).is_none()).await,
        "the foreground app is gone: {:?}",
        foreground(c)
    );
}

/// One app's line of `/proc/apps`.
#[derive(Debug, Clone)]
struct AppLine {
    slot: String,
    state: String,
    screen: String,
    code_kb: u64,
    memory_kb: u64,
    picture_kb: u64,
    fuel: u64,
    frames: u64,
    up_s: u64,
    path: String,
}

impl AppLine {
    fn total_kb(&self) -> u64 {
        self.code_kb + self.memory_kb + self.picture_kb
    }
}

fn app_line(apps: &str, name: &str) -> Option<AppLine> {
    let line = apps
        .lines()
        .find(|l| l.starts_with(&format!("{name} ")) && l.contains(" mem "))?;
    let t: Vec<&str> = line.split_whitespace().collect();
    let after = |word: &str| t.iter().position(|w| *w == word).map(|i| t[i + 1]);
    let before = |word: &str| t.iter().rposition(|w| *w == word).map(|i| t[i - 1]);
    let kb = |v: &str| v.trim_end_matches('K').parse::<u64>().unwrap();
    Some(AppLine {
        slot: t[1].into(),
        state: t[2].into(),
        screen: t[3].into(),
        code_kb: kb(after("mem")?),
        memory_kb: kb(before("memory")?),
        picture_kb: kb(before("screen")?),
        fuel: after("fuel")?.parse().unwrap(),
        frames: after("frames")?.parse().unwrap(),
        up_s: after("up")?.trim_end_matches('s').parse().unwrap(),
        path: t.last()?.to_string(),
    })
}

/// The area the UI gives a foreground app on this board (its own answer, from a `Ui` that is
/// told the same things as the station's).
fn app_area(caps: &BoardCaps, fullscreen: bool) -> Rect {
    let app = Model::App(Some(uimodel::AppModel {
        name: "x".into(),
        fullscreen,
    }));
    if caps.id == stationsim::boards::EPAPER_1IN54_V2.id {
        // (the board's frontend: two buttons)
        let mut p = ui_epaper::Paper::new();
        p.handle_at(0, uimodel::Event::Model(app));
        p.handle_at(0, uimodel::Event::Go(uimodel::Route::App));
        return p.app_surface().expect("an app surface").rect;
    }
    let mut u = ui_touch_rect::Ui::new(caps.screen_desc(), uimodel::Lang::En);
    u.handle(uimodel::Event::Model(Model::App(Some(uimodel::AppModel {
        name: "x".into(),
        fullscreen,
    }))));
    u.handle(uimodel::Event::Go(uimodel::Route::App));
    u.app_surface().expect("an app surface").rect
}

fn crop(g: &FrameBuf, r: Rect) -> Vec<u16> {
    let mut out = Vec::with_capacity((r.w * r.h) as usize);
    for y in r.y..r.y + r.h {
        let a = y as usize * g.w + r.x as usize;
        out.extend_from_slice(&g.px[a..a + r.w as usize]);
    }
    out
}

fn decode_png(bytes: &[u8]) -> FrameBuf {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("station-apps-{}-{n}.png", std::process::id()));
    std::fs::write(&path, bytes).unwrap();
    let out = stationsim::read_png(&path);
    let _ = std::fs::remove_file(&path);
    let (w, h, rgb) = out.unwrap_or_else(|| panic!("not a PNG: {} bytes", bytes.len()));
    let px = rgb
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| ((p[0] as u16 >> 3) << 11) | ((p[1] as u16 >> 2) << 5) | (p[2] as u16 >> 3))
        .collect();
    FrameBuf { w, h, px }
}

/// The home screen is back as it was when `home` was taken: pixel for pixel, or, when the
/// minute has changed meanwhile, but for the lines of the time (`home` is then brought up to
/// date).
async fn expect_home(c: &Ctl<'_>, home: &mut FrameBuf, after: &str) {
    if c.wait_until(8000, || c.glass() == *home).await {
        return;
    }
    c.settle(3000).await;
    let now = c.glass();
    let rows = (0..now.h)
        .filter(|y| now.px[y * now.w..(y + 1) * now.w] != home.px[y * now.w..(y + 1) * now.w])
        .count();
    if rows * 3 > now.h {
        shot(c, "not_home");
        panic!("after {after} the home screen is not back as it was: {rows} rows differ");
    }
    *home = now;
}

/// (year, month, day, weekday 0 = Sunday, hour, minute, second) of a Unix time, UTC.
fn civil(unix: u64) -> (i64, u32, u32, u32, u32, u32, u32) {
    let days = (unix / 86_400) as i64;
    let secs = (unix % 86_400) as u32;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    let weekday = (days + 4).rem_euclid(7) as u32;
    (y, m, d, weekday, secs / 3600, secs / 60 % 60, secs % 60)
}

const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

// ------------------------------------------------------------------------------------------
// 1: every SDK example, built on the station, on both boards

/// (file, the name in its manifest, fullscreen)
const EXAMPLES: [(&str, &str, bool); 7] = [
    ("clock.rs", "clock", true),
    ("clock.c", "clock-c", true),
    ("paint.rs", "paint", false),
    ("plasma.rs", "plasma", true),
    ("sound.rs", "sound", false),
    ("stars.c", "stars", true),
    ("weather.rs", "weather", false),
];

fn every_example_builds_runs_draws_and_stops(caps: BoardCaps) {
    let lab = builder_lab(caps);
    let clang = buildsrv::testutil::find_clang().is_some();
    if !clang {
        eprintln!("no clang for wasm32 on this machine: the C examples are skipped");
    }
    let slow = caps.screen.refresh == station::platform::RefreshClass::Slow;
    lab.go(async |c| {
        boot(&lab, c).await;
        c.settle(3000).await;
        let mut home = c.glass();
        shot(c, "home");
        for (file, name, fullscreen) in EXAMPLES {
            if file.ends_with(".c") && !clang {
                continue;
            }
            install(&lab, file, &example_source(file)).await;
            let stem = file.rsplit_once('.').unwrap().0;
            let from = mark(c);
            lab.ok(&format!("run /apps/{stem}.wasm & echo started"))
                .await;
            wait_foreground(c, name).await;
            assert_eq!(foreground(c).unwrap().fullscreen, fullscreen, "{file}");
            // it draws: the glass changes inside the area the UI gave it
            let area = app_area(&caps, fullscreen);
            assert!(
                c.wait_until(10_000, || crop(&c.glass(), area) != crop(&home, area))
                    .await,
                "{file} draws on the glass"
            );
            if slow {
                c.settle(3000).await;
            }
            shot(c, &format!("example_{stem}"));
            if file == "clock.rs" {
                // the date under the dial is the station's
                let (y, m, d, wd, ..) = civil(c.world.device_unix().expect("the clock is set"));
                let date = format!(
                    "{} {} {} {}",
                    WEEKDAYS[wd as usize],
                    d,
                    MONTHS[m as usize - 1],
                    y
                );
                assert!(
                    c.wait_text(&date, 5000).await,
                    "the clock app shows the station's date {date:?}"
                );
            }
            if file == "clock.c" {
                // the digits are the station's time (looked at twice: a second may pass)
                let shows_now = || {
                    let (.., hh, mm, ss) = civil(c.world.device_unix().unwrap());
                    let text = if slow {
                        format!("{hh:02}:{mm:02}")
                    } else {
                        format!("{hh:02}:{mm:02}:{ss:02}")
                    };
                    c.sees(&text)
                };
                assert!(
                    c.wait_until(5000, shows_now).await,
                    "the C clock shows the station's time"
                );
            }
            // the bot's view of it
            let apps = lab.ok("apps").await;
            let line = app_line(&apps, name).unwrap_or_else(|| panic!("{name} in:\n{apps}"));
            eprintln!(
                "[{}] {file}: {} KB code + {} KB memory + {} KB picture = {} KB, {} frames, {} fuel",
                caps.name,
                line.code_kb,
                line.memory_kb,
                line.picture_kb,
                line.total_kb(),
                line.frames,
                line.fuel
            );
            assert_eq!(
                (line.slot.as_str(), line.state.as_str(), line.screen.as_str()),
                ("fg", "running", "visible"),
                "{apps}"
            );
            assert_eq!(line.path, format!("/apps/{stem}.wasm"));
            // (the picture's bookkeeping adds a kilobyte)
            let picture = (area.w * area.h * 2) as u64 / 1024;
            assert!(
                (picture..=picture + 2).contains(&line.picture_kb),
                "the picture is the app area at 16 bits, {picture} KB: {apps}"
            );
            assert!((8..=80).contains(&line.code_kb), "{apps}");
            assert!((16..=64).contains(&line.memory_kb), "{apps}");
            assert!(line.frames >= 1 && line.fuel > 1000, "{apps}");
            assert!(line.up_s < 60, "{apps}");
            if file == "plasma.rs" {
                // frames per second, between two looks
                let t0 = std::time::Instant::now();
                c.sleep(3000).await;
                let later = lab.ok("apps").await;
                let dt = t0.elapsed().as_secs_f64();
                let l2 = app_line(&later, name).unwrap();
                eprintln!(
                    "[{}] plasma.rs: {:.1} frames/s ({} frames in {:.2} s between two `apps`)",
                    caps.name,
                    (l2.frames - line.frames) as f64 / dt,
                    l2.frames - line.frames,
                    dt
                );
                assert!(l2.frames > line.frames, "plasma keeps drawing: {later}");
            }
            // stop it: the UI is told, the home screen returns
            lab.ok(&format!("stop {name}")).await;
            wait_no_foreground(c).await;
            let apps = lab.ok("apps").await;
            assert!(app_line(&apps, name).is_none(), "{apps}");
            assert!(apps.starts_with("apps: 0 loaded"), "{apps}");
            expect_home(c, &mut home, file).await;
            assert!(
                models_since(c, from)
                    .iter()
                    .any(|m| matches!(m, Model::App(None))),
                "the UI was told that {name} is gone"
            );
        }
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn every_sdk_example_builds_runs_draws_and_stops() {
    every_example_builds_runs_draws_and_stops(stationsim::boards::CORE2_V13);
}

#[test]
fn every_sdk_example_builds_runs_draws_and_stops_on_paper() {
    every_example_builds_runs_draws_and_stops(stationsim::boards::EPAPER_1IN54_V2);
}

// ------------------------------------------------------------------------------------------
// 2: the picture

/// Known shapes in known places (`NAME`, `FULL`: the manifest).
const PIC: &str = r#"//! Known shapes in known places.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "NAME"FULL);

fn main() {
    let (w, h) = gfx::size();
    gfx::clear(rgb(0, 0, 96));
    gfx::fill_rect(0, 0, 12, 12, RED);
    gfx::fill_rect(w - 12, 0, 12, 12, GREEN);
    gfx::fill_rect(0, h - 12, 12, 12, BLUE);
    gfx::fill_rect(w - 12, h - 12, 12, 12, YELLOW);
    gfx::fill_rect(40, 30, 100, 50, MAGENTA);
    gfx::fill_rect(60, 40, 20, 20, rgb(8, 16, 24));
    let mut x = 0;
    while x < w {
        gfx::pixel(x, h / 2, WHITE);
        x += 2;
    }
    gfx::line(0, h - 30, w - 1, h - 30, CYAN);
    gfx::line(w / 2, 100, w / 2, h - 40, ORANGE);
    gfx::text(160, 40, "Pixel 42", Font::Medium, WHITE);
    gfx::frame();
    loop {
        input::wait(-1);
    }
}
"#;

fn pic_source(name: &str, fullscreen: bool) -> String {
    PIC.replace("NAME", name).replace(
        "FULL",
        if fullscreen {
            ", fullscreen = true"
        } else {
            ""
        },
    )
}

const fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 >> 3) << 11) | ((g as u16 >> 2) << 5) | (b as u16 >> 3)
}

/// Where `PIC` writes its text, in its own coordinates (generously).
const PIC_TEXT: Rect = Rect {
    x: 158,
    y: 36,
    w: 110,
    h: 30,
};

/// What `PIC` draws into a `w` x `h` picture, without its text.
fn pic_expected(w: i32, h: i32) -> Vec<u16> {
    let mut px = vec![rgb565(0, 0, 96); (w * h) as usize];
    let mut fill = |x: i32, y: i32, rw: i32, rh: i32, c: u16| {
        for yy in y..y + rh {
            for xx in x..x + rw {
                px[(yy * w + xx) as usize] = c;
            }
        }
    };
    fill(0, 0, 12, 12, rgb565(255, 0, 0));
    fill(w - 12, 0, 12, 12, rgb565(0, 255, 0));
    fill(0, h - 12, 12, 12, rgb565(0, 0, 255));
    fill(w - 12, h - 12, 12, 12, rgb565(255, 255, 0));
    fill(40, 30, 100, 50, rgb565(255, 0, 255));
    fill(60, 40, 20, 20, rgb565(8, 16, 24));
    for x in (0..w).step_by(2) {
        fill(x, h / 2, 1, 1, 0xffff);
    }
    fill(0, h - 30, w, 1, rgb565(0, 255, 255));
    fill(w / 2, 100, 1, h - 40 - 100 + 1, rgb565(255, 160, 0));
    px
}

/// How `g` differs from `PIC`'s picture in `area` (the text aside): `None` = not at all.
fn pic_diff(g: &FrameBuf, area: Rect) -> Option<String> {
    let want = pic_expected(area.w, area.h);
    let got = crop(g, area);
    let mut bad = 0;
    let mut first = None;
    for y in 0..area.h {
        for x in 0..area.w {
            if PIC_TEXT.contains(x, y) {
                continue;
            }
            let i = (y * area.w + x) as usize;
            if want[i] != got[i] {
                bad += 1;
                first.get_or_insert((x, y, want[i], got[i]));
            }
        }
    }
    first.map(|(x, y, w, g)| {
        format!("{bad} pixels differ, the first at {x},{y}: {g:#06x} instead of {w:#06x}")
    })
}

async fn wait_pic(c: &Ctl<'_>, area: Rect, when: &str) {
    if !c
        .wait_until(8000, || pic_diff(&c.glass(), area).is_none())
        .await
    {
        shot(c, "pic_wrong");
        panic!(
            "{when}: the app's picture is not on the glass: {}",
            pic_diff(&c.glass(), area).unwrap()
        );
    }
    // its text, where the app put it
    let text = c.find_text("Pixel 42");
    assert!(
        text.iter().any(|r| (r.x - (area.x + 160)).abs() <= 3
            && r.y >= area.y + 38
            && r.bottom() <= area.y + 64),
        "{when}: the app's text at 160,40 of its area: {text:?}"
    );
}

#[test]
fn the_picture_on_the_glass_is_the_apps_pixel_for_pixel() {
    let caps = stationsim::boards::CORE2_V13;
    let lab = builder_lab(caps);
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "pic.rs", &pic_source("pic", false)).await;
        install(&lab, "picf.rs", &pic_source("picf", true)).await;
        for (name, fullscreen) in [("pic", false), ("picf", true)] {
            lab.ok(&format!("run /apps/{name}.wasm & echo started"))
                .await;
            wait_foreground(c, name).await;
            let area = app_area(&caps, fullscreen);
            assert_eq!(
                area,
                if fullscreen {
                    Rect::new(0, 0, 320, 240)
                } else {
                    Rect::new(0, 28, 320, 212)
                }
            );
            wait_pic(c, area, "at the start").await;
            shot(c, name);
            if !fullscreen {
                // the bar above it is the system's and names the app
                let title = c.find_text(name);
                assert!(
                    title.iter().any(|r| r.bottom() <= area.y),
                    "the bar names the app: {title:?}"
                );
            }

            // the bot looks at it. While it does, the bar says so (windowed): that must not
            // touch the app's area.
            c.settle(4000).await;
            let (r, seen) = frames_during(c, lab.sh("sleep 0.4; screenshot /tmp/p.png")).await;
            assert_eq!(r.exit_code, Some(0), "{r:?}");
            let file = lab.request(EnqueueSpec::download("/tmp/p.png")).await;
            let png = decode_png(&file.file);
            assert!(
                seen.contains(&png),
                "the screenshot is a picture the glass showed ({} candidates)",
                seen.len()
            );
            assert_eq!(pic_diff(&png, area), None, "the app in the screenshot");
            if !fullscreen {
                assert!(
                    !stationsim::find_text(&png, T.remote_exec).is_empty(),
                    "the screenshot shows the bar saying what the bot does"
                );
                assert!(
                    seen.len() >= 2,
                    "the bar changed while the bot worked ({} pictures)",
                    seen.len()
                );
            }
            for (i, f) in seen.iter().enumerate() {
                assert_eq!(
                    pic_diff(f, area),
                    None,
                    "picture {i} of {} while the bar changed",
                    seen.len()
                );
            }
            // ... and through the device node
            c.settle(4000).await;
            let (node, seen) =
                frames_during(c, lab.request(EnqueueSpec::download("/dev/screen.png"))).await;
            assert_eq!(node.outcome.as_deref(), Some("ok"), "{:?}", node.error);
            let png = decode_png(&node.file);
            assert!(
                seen.contains(&png),
                "/dev/screen.png is a picture the glass showed ({} candidates)",
                seen.len()
            );
            assert_eq!(pic_diff(&png, area), None, "the app in /dev/screen.png");

            // a toast covers the app (which sleeps in `input::wait`): afterwards the system
            // has put the whole picture back
            lab.ok("notify marker").await;
            assert!(c.wait_text("marker", 3000).await, "the toast");
            shot(c, &format!("{name}_toast"));
            assert!(
                pic_diff(&c.glass(), area).is_some(),
                "the toast is drawn over the app's area"
            );
            assert!(
                c.wait_until(10_000, || !c.sees("marker")).await,
                "the toast goes away"
            );
            wait_pic(c, area, "after the toast").await;

            lab.ok(&format!("stop {name}")).await;
            wait_no_foreground(c).await;
        }
    })
    .unwrap();
    lab.no_violations();
}

/// A request on a station that asks about everything: the user taps "Allow once".
async fn allowed(lab: &Lab, c: &Ctl<'_>, spec: EnqueueSpec) -> RequestRecord {
    let (r, ()) = join(lab.request(spec), async {
        assert!(c.wait_text(T.perm_title, 10_000).await, "the dialog");
        c.settle(2000).await;
        assert!(c.tap_text(T.perm_once).await);
    })
    .await;
    assert!(
        c.wait_until(5000, || !c.sees(T.perm_title)).await,
        "the dialog is gone"
    );
    r
}

#[test]
fn the_picture_returns_after_a_permission_dialog() {
    let caps = stationsim::boards::CORE2_V13;
    let mut lab = Lab::with(
        caps,
        serde_json::json!({"server_authoritative": false}),
        station::settings::Permission::Ask,
    );
    lab.cloud().apps = true;
    lab.cloud().build_url = Some(leak(build_server().to_string()));
    lab.go(async |c| {
        boot(&lab, c).await;
        let source = pic_source("pic", false);
        let r = allowed(
            &lab,
            c,
            EnqueueSpec::upload("/home/pic.rs", source.as_bytes()),
        )
        .await;
        assert!(r.error.is_none(), "{r:?}");
        let r = allowed(
            &lab,
            c,
            EnqueueSpec::shell("build /home/pic.rs -o /apps/pic.wasm && run /apps/pic.wasm &"),
        )
        .await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        wait_foreground(c, "pic").await;
        let area = app_area(&caps, false);
        wait_pic(c, area, "at the start").await;
        c.settle(4000).await;
        assert!(!c.sees(T.perm_title));

        // the bot asks for something the user must allow: the card covers the app
        let (r, ()) = join(lab.sh("echo allowed"), async {
            assert!(c.wait_text(T.perm_title, 10_000).await, "the dialog");
            c.settle(2000).await;
            shot(c, "pic_permission");
            assert!(
                pic_diff(&c.glass(), area).is_some(),
                "the dialog is drawn over the app's area"
            );
            assert!(c.tap_text(T.perm_once).await);
        })
        .await;
        assert_eq!(r.stdout, "allowed\n", "{r:?}");
        assert!(
            c.wait_until(5000, || !c.sees(T.perm_title)).await,
            "the dialog is gone"
        );
        wait_pic(c, area, "after the permission dialog").await;
        // the same again for the command that stops it
        let r = allowed(&lab, c, EnqueueSpec::shell("apps; stop pic")).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert!(app_line(&r.stdout, "pic").is_some(), "{r:?}");
        wait_no_foreground(c).await;
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 3: input

/// Reports every input event in its log and ends after as many as its argument says.
const ECHO: &str = r#"//! Says what it is told.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "NAME"FULL);

fn main() {
    let mut buf = [0u8; 16];
    let mut left: i32 = sys::arg(&mut buf).parse().unwrap_or(1);
    let (w, h) = gfx::size();
    log!("size {} {}", w, h);
    gfx::clear(BLUE);
    gfx::frame();
    let mut pressed = 0u64;
    while left > 0 {
        match input::wait(-1) {
            Some(Event::TouchDown { x, y }) => log!("down {} {}", x, y),
            Some(Event::TouchMove { x, y }) => log!("move {} {}", x, y),
            Some(Event::TouchUp { x, y }) => log!("up {} {}", x, y),
            Some(Event::KeyDown(k)) => {
                pressed = time::now_ms();
                log!("keydown {:?}", k)
            }
            Some(Event::KeyUp(k)) => {
                let held = time::now_ms() - pressed;
                log!("keyup {:?} {}", k, if held >= 200 { "held" } else { "click" })
            }
            None => continue,
        }
        left -= 1;
    }
}
"#;

fn echo_source(name: &str, fullscreen: bool) -> String {
    ECHO.replace("NAME", name).replace(
        "FULL",
        if fullscreen {
            ", fullscreen = true"
        } else {
            ""
        },
    )
}

/// Queue `command` (which runs the echo app `name`) without waiting for its end, and wait until
/// the app's picture (all blue) is on the glass: the request's id.
async fn start_echo(lab: &Lab, c: &Ctl<'_>, name: &str, command: &str, area: Rect) -> String {
    let machine = lab.machine().await;
    let id = lab
        .fake
        .enqueue(&machine, EnqueueSpec::shell(command))
        .unwrap();
    wait_foreground(c, name).await;
    let blue = rgb565(0, 0, 255);
    assert!(
        c.wait_until(8000, || crop(&c.glass(), area).iter().all(|&p| p == blue))
            .await,
        "{name} fills its area"
    );
    // (the surface was reported before the picture came)
    c.sleep(100).await;
    id
}

/// The lines an app wrote, as `run` passed them on.
fn log_of(r: &RequestRecord) -> Vec<&str> {
    r.stdout.lines().collect()
}

#[test]
fn touches_and_keys_reach_the_app_in_its_own_coordinates() {
    let caps = stationsim::boards::CORE2_V13;
    let lab = builder_lab(caps);
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "echo.rs", &echo_source("echo", false)).await;
        install(&lab, "echof.rs", &echo_source("echof", true)).await;

        // ---- windowed: the app's origin is below the bar
        let area = app_area(&caps, false);
        let run = start_echo(&lab, c, "echo", "run /apps/echo.wasm 11", area).await;
        let from = mark(c);
        c.tap(100, (area.y + 50) as i16).await;
        // a drag that leaves the area upwards is followed, clamped to the area
        c.touch(TouchPhase::Down, 200, (area.y + 100) as i16).await;
        c.sleep(40).await;
        c.touch(TouchPhase::Move, 200, 5).await;
        c.sleep(40).await;
        c.touch(TouchPhase::Up, 200, 5).await;
        c.sleep(100).await;
        // a touch that begins in the bar is not the app's, wherever it goes
        c.touch(TouchPhase::Down, 160, 10).await;
        c.sleep(40).await;
        c.touch(TouchPhase::Move, 160, (area.y + 60) as i16).await;
        c.sleep(40).await;
        c.touch(TouchPhase::Up, 160, (area.y + 60) as i16).await;
        c.sleep(100).await;
        // keys A and B as edges, a short C as a click
        c.key(Key::A, 400).await;
        c.key(Key::B, 400).await;
        c.key(Key::C, 300).await;
        let r = lab.done(&run).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert_eq!(
            log_of(&r),
            [
                "size 320 212",
                "down 100 50",
                "up 100 50",
                "down 200 100",
                "move 200 0",
                "up 200 0",
                "keydown A",
                "keyup A held",
                "keydown B",
                "keyup B held",
                "keydown C",
                "keyup C click",
            ],
            "what the windowed app was told"
        );
        let keys: Vec<Action> = actions_since(c, from)
            .into_iter()
            .filter(|a| matches!(a, Action::AppKey { .. }))
            .collect();
        use uimodel::KeyPhase::{Click, Down, Up};
        assert_eq!(
            keys,
            [
                (uimodel::Key::A, Down),
                (uimodel::Key::A, Up),
                (uimodel::Key::B, Down),
                (uimodel::Key::B, Up),
                (uimodel::Key::C, Click)
            ]
            .map(|(key, phase)| Action::AppKey { key, phase })
        );
        wait_no_foreground(c).await;

        // ---- fullscreen: screen coordinates are the app's
        let area = app_area(&caps, true);
        let run = start_echo(&lab, c, "echof", "run /apps/echof.wasm 6", area).await;
        c.tap(100, 50).await;
        c.tap(319, 239).await;
        // the top strip is the system's (the way to the app menu): never forwarded
        c.tap(160, 5).await;
        c.key(Key::B, 400).await;
        let r = lab.done(&run).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert_eq!(
            log_of(&r),
            [
                "size 320 240",
                "down 100 50",
                "up 100 50",
                "down 319 239",
                "up 319 239",
                "keydown B",
                "keyup B held",
            ],
            "what the fullscreen app was told"
        );
        wait_no_foreground(c).await;

        // ---- the bot's own hands (the shell's `tap`, `swipe` and `key`) reach the app the
        // same way
        let area = app_area(&caps, false);
        let run = start_echo(
            &lab,
            c,
            "echo",
            "run /apps/echo.wasm 99 & echo started",
            area,
        )
        .await;
        assert_eq!(lab.done(&run).await.stdout, "started\n");
        let tail = |apps: &str| -> Vec<String> {
            apps.lines()
                .skip_while(|l| !l.starts_with("--- log of echo"))
                .skip(1)
                .map(str::to_string)
                .collect()
        };
        let apps = lab.ok("tap 100 80; key B; apps").await;
        assert_eq!(
            tail(&apps),
            [
                "size 320 212",
                "down 100 52",
                "up 100 52",
                "keydown B",
                "keyup B click"
            ],
            "{apps}"
        );
        // (the log's tail in /proc/apps is eight lines)
        let apps = lab.ok("swipe 20 100 60 100 100; apps").await;
        let log = tail(&apps);
        assert_eq!(
            (
                log.first().map(String::as_str),
                log.last().map(String::as_str)
            ),
            (Some("down 20 72"), Some("up 60 72")),
            "{apps}"
        );
        assert!(
            log[1..log.len() - 1]
                .iter()
                .all(|l| l.starts_with("move ") && l.ends_with(" 72")),
            "{apps}"
        );
        lab.ok("stop echo").await;
        wait_no_foreground(c).await;

        // ---- an app that is not on the screen hears nothing: hidden by the user (the back
        // arrow of the bar), taps and keys are the home screen's
        let run = start_echo(
            &lab,
            c,
            "echo",
            "run /apps/echo.wasm 2 & echo started",
            area,
        )
        .await;
        assert_eq!(lab.done(&run).await.stdout, "started\n");
        c.tap(14, 14).await;
        assert!(
            c.wait_until(3000, || c.actions().contains(&Action::AppHide))
                .await,
            "the back arrow hides the app"
        );
        assert!(c.wait_log("ui: route Home", 3000).await.is_some());
        c.tap(100, 100).await;
        assert!(c.wait_log("ui: route Bots", 3000).await.is_some());
        c.key(Key::A, 80).await;
        assert!(c.wait_log("ui: route Home", 3000).await.is_some());
        let apps = lab.ok("apps").await;
        let line = app_line(&apps, "echo").unwrap_or_else(|| panic!("{apps}"));
        assert_eq!(
            (line.state.as_str(), line.screen.as_str()),
            ("running", "hidden"),
            "{apps}"
        );
        assert!(
            apps.ends_with("--- log of echo (last lines) ---\nsize 320 212\n"),
            "the hidden app was told nothing: {apps}"
        );
        lab.ok("stop echo").await;
        assert!(app_line(&lab.ok("apps").await, "echo").is_none());
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 4: the user is in control (and 3 on the board with two keys)

fn hog_source(name: &str, fullscreen: bool) -> String {
    HOG.replace("name = \"hog\"", &format!("name = \"{name}\""))
        .replace(
            ", fullscreen = true",
            if fullscreen {
                ", fullscreen = true"
            } else {
                ""
            },
        )
}

/// `/proc/apps` says this about the app's state and screen (looked at until it does).
async fn expect_app(lab: &Lab, name: &str, state: &str, screen: &str) -> AppLine {
    let mut apps = String::new();
    for _ in 0..40 {
        apps = lab.ok("apps").await;
        if let Some(line) = app_line(&apps, name) {
            if line.state == state && line.screen == screen {
                return line;
            }
        }
        embassy_time::Timer::after(embassy_time::Duration::from_millis(100)).await;
    }
    panic!("{name} is not {state} and {screen}:\n{apps}");
}

async fn expect_no_app(lab: &Lab, name: &str) {
    let mut apps = String::new();
    for _ in 0..40 {
        apps = lab.ok("apps").await;
        if app_line(&apps, name).is_none() {
            return;
        }
        embassy_time::Timer::after(embassy_time::Duration::from_millis(100)).await;
    }
    panic!("{name} is still there:\n{apps}");
}

/// The app paints: its area changes from one look to the next.
async fn paints(c: &Ctl<'_>, area: Rect) -> bool {
    let before = crop(&c.glass(), area);
    c.wait_until(5000, || crop(&c.glass(), area) != before)
        .await
}

#[test]
fn the_user_hides_reopens_and_stops_an_app_that_ignores_everything() {
    let caps = stationsim::boards::CORE2_V13;
    let lab = builder_lab(caps);
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "hog.rs", &hog_source("hog", true)).await;
        install(&lab, "hogw.rs", &hog_source("hogw", false)).await;
        let full = app_area(&caps, true);

        // ---- a fullscreen app that listens to nobody
        lab.ok("run /apps/hog.wasm & echo started").await;
        wait_foreground(c, "hog").await;
        assert!(paints(c, full).await, "the app paints the whole screen");
        let from = mark(c);
        c.tap(160, 120).await;
        c.key(Key::A, 80).await;
        c.key(Key::B, 80).await;
        c.key(Key::C, 80).await;
        assert!(
            actions_since(c, from)
                .iter()
                .all(|a| matches!(a, Action::AppTouch { .. } | Action::AppKey { .. })),
            "taps and short key presses are the app's: {:?}",
            actions_since(c, from)
        );
        expect_app(&lab, "hog", "running", "visible").await;
        assert!(paints(c, full).await);

        // hold key C: the system's app menu, on top of the app
        c.key(Key::C, 900).await;
        assert!(c.wait_text(T.app_stop, 3000).await, "the app menu");
        shot(c, "app_menu");
        assert!(c.sees(T.app_hide) && c.sees(T.app_menu_text) && c.sees("hog"));
        // the app does not draw over it
        c.settle(3000).await;
        let menu = c.glass();
        c.sleep(600).await;
        assert!(c.glass() == menu, "the menu stays as it is");
        expect_app(&lab, "hog", "running", "hidden").await;

        // "Hide": the home screen, the app keeps running
        let from = mark(c);
        assert!(c.tap_text(T.app_hide).await);
        assert!(
            c.wait_until(3000, || actions_since(c, from).contains(&Action::AppHide))
                .await
        );
        assert!(c.wait_log("apps: hidden by the user", 3000).await.is_some());
        assert!(c.wait_text(T.home_chats, 5000).await, "the home screen");
        c.settle(3000).await;
        let home = c.glass();
        let fuel = expect_app(&lab, "hog", "running", "hidden").await.fuel;
        c.sleep(700).await;
        let later = expect_app(&lab, "hog", "running", "hidden").await.fuel;
        assert!(
            later > fuel,
            "the hidden app still runs: {fuel} then {later}"
        );
        assert!(
            crop(&c.glass(), Rect::new(0, 60, 320, 120)) == crop(&home, Rect::new(0, 60, 320, 120)),
            "and draws nothing on the home screen"
        );
        assert_eq!(foreground(c).map(|a| a.name), Some("hog".into()));

        // Settings → "App": the hidden app, "Open" brings it back
        open_settings(c).await;
        assert!(c.scroll_to_text(T.set_app).await, "the App row");
        c.settle(2000).await;
        assert!(c.sees("hog"), "the row names the app");
        assert!(c.tap_text("hog").await);
        assert!(
            c.wait_text(T.app_open, 3000).await,
            "the sheet of the hidden app"
        );
        shot(c, "settings_app");
        assert!(c.sees(T.app_menu_hidden) && c.sees(T.app_stop));
        assert!(c.tap_text(T.app_open).await);
        assert!(c.wait_log("ui: route App", 3000).await.is_some());
        expect_app(&lab, "hog", "running", "visible").await;
        assert!(paints(c, full).await, "the app is back on the glass");

        // a swipe down from the top edge: the menu again; "Stop app"
        let from = mark(c);
        c.swipe((160, 4), (160, 90), 200).await;
        assert!(
            c.wait_text(T.app_stop, 3000).await,
            "the app menu, by swipe"
        );
        assert!(c.tap_text(T.app_stop).await);
        assert!(
            c.wait_until(3000, || actions_since(c, from)
                .contains(&Action::AppStop { name: "hog".into() }))
                .await
        );
        // the screen below was Settings; it has no App row any more
        assert!(
            c.wait_log("ui: route Settings", 5000).await.is_some(),
            "back in Settings"
        );
        assert!(c.wait_log("apps: hog ended", 5000).await.is_some());
        expect_no_app(&lab, "hog").await;
        wait_no_foreground(c).await;
        assert!(c.wait_text(T.set_about, 5000).await);
        c.settle(2000).await;
        assert!(!c.sees("hog"));
        c.key(Key::A, 80).await;
        assert!(c.wait_log("ui: route Home", 3000).await.is_some());

        // ---- a windowed one: the "..." button of its bar
        let area = app_area(&caps, false);
        lab.ok("run /apps/hogw.wasm & echo started").await;
        wait_foreground(c, "hogw").await;
        assert!(paints(c, area).await);
        c.tap(300, 14).await;
        assert!(
            c.wait_text(T.app_stop, 3000).await,
            "the app menu, by its button"
        );
        assert!(c.tap_text(T.app_hide).await);
        assert!(c.wait_text(T.home_chats, 5000).await, "the home screen");
        expect_app(&lab, "hogw", "running", "hidden").await;
        // stopped from Settings (still scrolled to the row) without ever opening it again
        c.key(Key::C, 80).await;
        assert!(c.wait_log("ui: route Settings", 3000).await.is_some());
        assert!(c.scroll_to_text(T.set_app).await);
        c.settle(2000).await;
        assert!(c.tap_text("hogw").await);
        assert!(c.wait_text(T.app_stop, 3000).await);
        let from = mark(c);
        assert!(c.tap_text(T.app_stop).await);
        assert!(
            c.wait_until(3000, || actions_since(c, from).contains(&Action::AppStop {
                name: "hogw".into()
            }))
            .await
        );
        expect_no_app(&lab, "hogw").await;
        wait_no_foreground(c).await;
        c.settle(2000).await;
        assert!(
            c.sees(T.set_about) && !c.sees("hogw"),
            "Settings, without the row"
        );
        let apps = lab.ok("apps").await;
        assert!(apps.contains("ended: hogw: stopped"), "{apps}");
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn two_keys_click_into_the_app_hide_it_and_stop_it_on_paper() {
    let caps = stationsim::boards::EPAPER_1IN54_V2;
    let lab = builder_lab(caps);
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "echo.rs", &echo_source("echo", false)).await;
        install(&lab, "hog.rs", &hog_source("hog", true)).await;

        // ---- short presses are the app's, as clicks
        let area = app_area(&caps, false);
        assert_eq!(area, Rect::new(0, 20, 200, 160));
        let run = start_echo(&lab, c, "echo", "run /apps/echo.wasm 4", area).await;
        let from = mark(c);
        c.key(Key::A, 80).await;
        c.key(Key::B, 80).await;
        let r = lab.done(&run).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert_eq!(
            log_of(&r),
            [
                "size 200 160",
                "keydown A",
                "keyup A click",
                "keydown B",
                "keyup B click"
            ]
        );
        use uimodel::KeyPhase::Click;
        assert_eq!(
            actions_since(c, from),
            [uimodel::Key::A, uimodel::Key::B].map(|key| Action::AppKey { key, phase: Click })
        );
        wait_no_foreground(c).await;
        assert!(c.wait_text(T.home_chats, 8000).await, "the home screen");

        // ---- an app that ignores them
        let full = app_area(&caps, true);
        lab.ok("run /apps/hog.wasm & echo started").await;
        wait_foreground(c, "hog").await;
        assert!(paints(c, full).await, "the app paints the whole screen");
        c.key(Key::A, 80).await;
        c.key(Key::B, 80).await;
        expect_app(&lab, "hog", "running", "visible").await;

        // holding BOOT hides it (Home)
        let from = mark(c);
        c.key(Key::A, 900).await;
        assert!(
            c.wait_until(3000, || actions_since(c, from).contains(&Action::AppHide))
                .await,
            "holding BOOT hides the app: {:?}",
            actions_since(c, from)
        );
        assert!(c.wait_text(T.home_chats, 8000).await, "the home screen");
        expect_app(&lab, "hog", "running", "hidden").await;

        // Settings → "App" → "Open"
        c.settle(3000).await;
        paper_settings(c).await;
        paper_choose(c, "App").await;
        assert!(
            c.wait_text(T.app_open, 5000).await,
            "the sheet of the hidden app"
        );
        shot(c, "paper_settings_app");
        paper_choose(c, T.app_open).await;
        assert!(c.wait_log("ui: route App", 5000).await.is_some());
        expect_app(&lab, "hog", "running", "visible").await;
        assert!(paints(c, full).await, "the app is back on the glass");

        // Settings → "App" → "Stop app" (the way out of an app is the hold, as everywhere)
        let from = mark(c);
        c.key(Key::A, 900).await;
        c.settle(3000).await;
        paper_settings(c).await;
        paper_choose(c, "App").await;
        assert!(c.wait_text(T.app_stop, 8000).await, "the app's sheet");
        shot(c, "paper_app_menu");
        paper_choose(c, T.app_stop).await;
        assert!(
            c.wait_until(5000, || actions_since(c, from)
                .contains(&Action::AppStop { name: "hog".into() }))
                .await,
            "{:?}",
            actions_since(c, from)
        );
        expect_no_app(&lab, "hog").await;
        wait_no_foreground(c).await;
        let apps = lab.ok("apps").await;
        assert!(apps.contains("ended: hog: stopped"), "{apps}");
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 5: the home app

/// A home screen that counts: green, two white corners, a number that grows ten times a
/// second while it runs.
const TICK: &str = r#"//! A counting home screen.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "tick");

fn main() {
    let (w, h) = gfx::size();
    let mut n = 0u32;
    loop {
        gfx::clear(rgb(0, 128, 0));
        gfx::fill_rect(0, 0, 16, 16, WHITE);
        gfx::fill_rect(w - 16, h - 16, 16, 16, WHITE);
        gfx::text_centered(w / 2, h / 2, &sfmt!(16, "n{}", n), Font::Large, WHITE);
        gfx::frame();
        n += 1;
        if n % 10 == 0 {
            log!("tick {}", n);
        }
        time::sleep_ms(100);
    }
}
"#;

/// Draws once and panics.
const CRASH: &str = r#"//! Falls over.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "crash");

fn main() {
    gfx::clear(RED);
    gfx::frame();
    time::sleep_ms(300);
    panic!("boom {}", 6 * 7);
}
"#;

/// The area the UI gives a home app on this board.
fn home_area(caps: &BoardCaps, fullscreen: bool) -> Rect {
    let mut u = ui_touch_rect::Ui::new(caps.screen_desc(), uimodel::Lang::En);
    u.handle(uimodel::Event::Go(uimodel::Route::Home));
    u.handle(uimodel::Event::Model(Model::Home(uimodel::HomeModel {
        app: Some(uimodel::HomeApp {
            name: "x".into(),
            fullscreen,
        }),
        ..Default::default()
    })));
    u.app_surface().expect("a home app surface").rect
}

/// `TICK`'s picture fills `area` of the glass.
fn shows_tick(g: &FrameBuf, area: Rect) -> bool {
    let at = |x: i32, y: i32| g.px[(y * g.w as i32 + x) as usize];
    let green = rgb565(0, 128, 0);
    at(area.x + 8, area.y + 8) == 0xffff
        && at(area.right() - 8, area.bottom() - 8) == 0xffff
        && at(area.x + 40, area.y + 8) == green
        && at(area.x + 8, area.bottom() - 8) == green
        && at(area.right() - 1, area.y) == green
}

async fn wait_home_app(c: &Ctl<'_>, name: Option<&str>) {
    assert!(
        c.wait_until(15_000, || home_app(c).map(|a| a.name).as_deref() == name)
            .await,
        "the home screen is {name:?}: {:?}",
        home_app(c)
    );
}

fn toasts_since(c: &Ctl<'_>, from: usize) -> Vec<String> {
    models_since(c, from)
        .into_iter()
        .filter_map(|m| match m {
            Model::Toast(uimodel::ToastKind::Error, text) => Some(text),
            _ => None,
        })
        .collect()
}

fn stored_home(c: &Ctl<'_>) -> Option<String> {
    c.world
        .kv
        .borrow()
        .map
        .get("app.home")
        .map(|v| String::from_utf8_lossy(v).into_owned())
}

#[test]
fn the_home_app_draws_the_home_screen_pauses_survives_a_reboot_and_gives_way() {
    let caps = stationsim::boards::CORE2_V13;
    let lab = builder_lab(caps);
    let area = home_area(&caps, false);
    assert_eq!(area, Rect::new(0, 28, 320, 212));
    let rebooted = lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "tick.rs", TICK).await;
        assert_eq!(
            lab.ok("home show").await.trim(),
            "default (built-in home screen)"
        );
        assert_eq!(stored_home(c), None);

        // ---- `home set`: the app draws the home screen
        lab.ok("home set /apps/tick.wasm").await;
        assert_eq!(lab.ok("home show").await.trim(), "/apps/tick.wasm");
        wait_home_app(c, Some("tick")).await;
        assert!(
            c.wait_until(8000, || shows_tick(&c.glass(), area)).await,
            "the home app's picture is in the home area"
        );
        shot(c, "home_tick");
        assert_eq!(stored_home(c).as_deref(), Some("/apps/tick.wasm"));
        assert_eq!(foreground(c), None, "it is not a foreground app");
        let line = expect_app(&lab, "tick", "running", "visible").await;
        assert_eq!(line.slot, "home");
        // the bar above it is the system's
        assert!(!crop(&c.glass(), Rect::new(0, 0, 320, 28)).contains(&rgb565(0, 128, 0)));

        // ---- leaving the home screen pauses it; coming back resumes the same instance
        c.key(Key::C, 80).await;
        assert!(c.wait_log("ui: route Settings", 3000).await.is_some());
        let paused = expect_app(&lab, "tick", "paused", "hidden").await;
        c.sleep(800).await;
        let still = expect_app(&lab, "tick", "paused", "hidden").await;
        assert_eq!(
            (still.frames, still.fuel),
            (paused.frames, paused.fuel),
            "a hidden home app does not run"
        );
        assert!(!shows_tick(&c.glass(), area));
        c.key(Key::A, 80).await;
        assert!(c.wait_log("ui: route Home", 3000).await.is_some());
        assert!(
            c.wait_until(5000, || shows_tick(&c.glass(), area)).await,
            "back on the home screen the app's picture is restored"
        );
        let back = expect_app(&lab, "tick", "running", "visible").await;
        c.sleep(500).await;
        let later = expect_app(&lab, "tick", "running", "visible").await;
        assert!(
            later.frames > back.frames && back.frames >= paused.frames && back.up_s >= paused.up_s,
            "it goes on where it was: {paused:?} {back:?} {later:?}"
        );
        let apps = lab.ok("apps").await;
        assert!(
            !apps.contains("ended:") && !apps.contains("last error:"),
            "{apps}"
        );
        reboot(c).await;
    });
    assert_eq!(rebooted, Outcome::Exit(station::Exit::Reboot));

    lab.go(async |c| {
        // ---- after the reboot the home screen is the app again, without anybody asking
        assert!(c.wait_log("ui: route Home", 20_000).await.is_some());
        wait_home_app(c, Some("tick")).await;
        assert!(
            c.wait_until(8000, || shows_tick(&c.glass(), area)).await,
            "the home app is back after the reboot"
        );
        lab.machine().await;
        assert_eq!(lab.ok("home show").await.trim(), "/apps/tick.wasm");
        install(&lab, "pic.rs", &pic_source("pic", false)).await;
        install(&lab, "picf.rs", &pic_source("picf", true)).await;
        install(&lab, "crash.rs", CRASH).await;

        // ---- a foreground app on top of it, and back
        lab.ok("run /apps/pic.wasm & echo started").await;
        wait_foreground(c, "pic").await;
        wait_pic(
            c,
            app_area(&caps, false),
            "the foreground app over the home app",
        )
        .await;
        expect_app(&lab, "pic", "running", "visible").await;
        let under = expect_app(&lab, "tick", "paused", "hidden").await;
        assert_eq!(home_app(c).map(|a| a.name).as_deref(), Some("tick"));
        lab.ok("stop pic").await;
        wait_no_foreground(c).await;
        assert!(
            c.wait_until(8000, || shows_tick(&c.glass(), area)).await,
            "the home app has the screen again"
        );
        let again = expect_app(&lab, "tick", "running", "visible").await;
        assert!(again.frames >= under.frames && again.up_s >= under.up_s);

        // ---- the same with the foreground app only hidden by the user
        lab.ok("run /apps/pic.wasm & echo started").await;
        wait_foreground(c, "pic").await;
        wait_pic(c, app_area(&caps, false), "the foreground app, again").await;
        c.tap(14, 14).await;
        assert!(c.wait_log("ui: route Home", 3000).await.is_some());
        // the home app cannot have the screen while the other one lives: the built-in home
        // screen stands in (not an empty area), and works
        assert!(
            c.wait_text(T.home_chats, 5000).await,
            "the built-in home screen while the foreground app is hidden"
        );
        shot(c, "home_with_hidden_app");
        wait_home_app(c, None).await;
        expect_app(&lab, "pic", "running", "hidden").await;
        expect_app(&lab, "tick", "paused", "hidden").await;
        assert_eq!(lab.ok("home show").await.trim(), "/apps/tick.wasm");
        lab.ok("stop pic").await;
        wait_no_foreground(c).await;
        assert!(
            c.wait_until(8000, || shows_tick(&c.glass(), area)).await,
            "the home app has the screen again"
        );

        // ---- a fullscreen home app: the whole glass, pixel for pixel
        lab.ok("home set /apps/picf.wasm").await;
        wait_home_app(c, Some("picf")).await;
        let full = home_area(&caps, true);
        assert_eq!(full, Rect::new(0, 0, 320, 240));
        wait_pic(c, full, "the fullscreen home app").await;
        expect_no_app(&lab, "tick").await;
        // the keys are still the system's: C opens Settings, A comes back, the picture returns
        c.key(Key::C, 80).await;
        assert!(c.wait_log("ui: route Settings", 3000).await.is_some());
        c.key(Key::A, 80).await;
        assert!(c.wait_log("ui: route Home", 3000).await.is_some());
        wait_pic(c, full, "the fullscreen home app after Settings").await;

        // ---- `home set clock`: the built-in clock
        lab.ok("home set clock").await;
        assert_eq!(
            lab.ok("home show").await.trim(),
            "default (built-in home screen)"
        );
        wait_home_app(c, None).await;
        assert!(
            c.wait_text(T.home_chats, 5000).await,
            "the built-in home screen"
        );
        expect_no_app(&lab, "picf").await;
        assert!(
            stored_home(c).is_none_or(|v| v.is_empty()),
            "{:?}",
            stored_home(c)
        );

        // ---- Settings → "Home screen" → back to the clock
        lab.ok("home set /apps/tick.wasm").await;
        wait_home_app(c, Some("tick")).await;
        assert!(c.wait_until(8000, || shows_tick(&c.glass(), area)).await);
        c.key(Key::C, 80).await;
        assert!(c.wait_log("ui: route Settings", 3000).await.is_some());
        assert!(c.scroll_to_text(T.set_home).await, "the Home screen row");
        c.settle(2000).await;
        assert!(c.sees("tick"), "the row names the home app");
        assert!(c.tap_text(T.set_home).await);
        assert!(
            c.wait_text(T.set_home_use_clock, 3000).await,
            "the question"
        );
        shot(c, "settings_home");
        let from = mark(c);
        assert!(c.tap_text(T.set_home_use_clock).await);
        assert!(
            c.wait_until(3000, || actions_since(c, from)
                .contains(&Action::HomeUseClock))
                .await
        );
        wait_home_app(c, None).await;
        assert!(
            c.wait_until(5000, || stored_home(c).is_none_or(|v| v.is_empty()))
                .await,
            "the setting is cleared: {:?}",
            stored_home(c)
        );
        assert_eq!(
            lab.ok("home show").await.trim(),
            "default (built-in home screen)"
        );
        expect_no_app(&lab, "tick").await;
        c.settle(2000).await;
        assert!(c.sees(T.set_home_clock), "the row says Clock now");
        c.key(Key::A, 80).await;
        assert!(c.wait_log("ui: route Home", 3000).await.is_some());
        assert!(
            c.wait_text(T.home_chats, 5000).await,
            "the built-in home screen"
        );

        // ---- a home app that falls over: three attempts, then the clock stays
        let from = mark(c);
        lab.ok("home set /apps/crash.wasm").await;
        assert!(
            c.wait_text("crash: aborted: panic", 8000).await,
            "the failure is on the screen as a toast"
        );
        shot(c, "home_crash_toast");
        assert!(
            c.wait_until(40_000, || toasts_since(c, from).len() >= 3)
                .await,
            "three failures are shown: {:?}",
            toasts_since(c, from)
        );
        assert!(
            c.wait_log("(disabled: true)", 5000).await.is_some(),
            "the third failure disables it"
        );
        let toasts = toasts_since(c, from);
        assert_eq!(
            toasts, ["crash: aborted: panic at app.rs:12: boom 42"; 3],
            "one toast per failure, with the app and the reason"
        );
        wait_home_app(c, None).await;
        let apps = lab.ok("apps").await;
        assert!(
            apps.contains("home: /apps/crash.wasm (disabled after 3 failures"),
            "{apps}"
        );
        assert!(app_line(&apps, "crash").is_none(), "{apps}");
        assert!(
            c.wait_until(15_000, || c.sees(T.home_chats)
                && toasts_since(c, from).len() == 3)
                .await,
            "the built-in clock shows and nothing more is tried"
        );
        c.sleep(4000).await;
        assert_eq!(toasts_since(c, from).len(), 3, "it stays off");
        // the station is fine, and a good app can take over
        lab.ok("home set /apps/tick.wasm").await;
        wait_home_app(c, Some("tick")).await;
        assert!(c.wait_until(8000, || shows_tick(&c.glass(), area)).await);
        lab.ok("home set default").await;
        wait_home_app(c, None).await;
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 6: limits and containment

/// Asks for more memory than it was built with, then allocates until nothing is left.
const OOM: &str = r#"//! Eats memory.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "oom");

fn main() {
    gfx::clear(BLACK);
    gfx::frame();
    // 64 KiB more than the module was linked with (pages are one byte here)
    let grown = core::arch::wasm32::memory_grow(0, 65536);
    log!("grow {}", grown as i32);
    let mut hoard: Vec<Vec<u8>> = Vec::new();
    let mut kib = 0;
    loop {
        hoard.push(vec![0xAAu8; 2048]);
        kib += 2;
        log!("{} KiB", kib);
        gfx::frame();
    }
}
"#;

/// Writes far outside its memory.
const TRAP: &str = r#"//! Pokes where there is nothing.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "trap");

fn main() {
    gfx::clear(BLACK);
    gfx::frame();
    log!("before");
    let p = core::hint::black_box(0x7fff_fff0usize) as *mut u32;
    unsafe { p.write_volatile(7) };
    log!("not reached");
}
"#;

#[test]
fn crashing_and_greedy_apps_are_contained_and_reported() {
    let caps = stationsim::boards::CORE2_V13;
    let lab = builder_lab(caps);
    lab.go(async |c| {
        boot(&lab, c).await;
        for (file, text) in [("oom.rs", OOM), ("crash.rs", CRASH), ("trap.rs", TRAP)] {
            install(&lab, file, text).await;
        }
        install(&lab, "hog.rs", &hog_source("hog", true)).await;
        install(&lab, "pic.rs", &pic_source("pic", false)).await;

        // ---- out of memory: the module's memory cannot grow, and when it is used up the app
        // ends with the allocator's words; the bot gets status and reason, the user a toast
        let from = mark(c);
        let r = lab.sh("run /apps/oom.wasm").await;
        assert_eq!(r.exit_code, Some(134), "{r:?}");
        let lines = log_of(&r);
        assert_eq!(lines[0], "grow -1", "memory.grow is refused: {r:?}");
        let last = *lines.last().unwrap();
        assert!(
            last.starts_with("[oom: aborted: ")
                && last.ends_with("memory allocation of 2048 bytes failed]"),
            "{r:?}"
        );
        let reached: u32 = lines[lines.len() - 2]
            .strip_suffix(" KiB")
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("{r:?}"));
        assert!(
            (8..32).contains(&reached),
            "it got less than the 32 KiB it was built with: {reached}"
        );
        assert_eq!(
            toasts_since(c, from),
            [last.trim_matches(['[', ']'])],
            "one toast with the reason"
        );
        assert!(lab
            .ok("apps")
            .await
            .starts_with("apps: 0 loaded, memory 0 KB"));

        // ---- a panic
        let from = mark(c);
        let r = lab.sh("run /apps/crash.wasm").await;
        assert_eq!(
            (r.exit_code, r.stdout.as_str()),
            (Some(134), "[crash: aborted: panic at app.rs:12: boom 42]\n"),
            "{r:?}"
        );
        assert_eq!(
            toasts_since(c, from),
            ["crash: aborted: panic at app.rs:12: boom 42"]
        );
        assert!(
            c.wait_text("crash: aborted: panic at", 3000).await,
            "the toast is on the screen"
        );
        shot(c, "panic_toast");

        // ---- a trap
        let from = mark(c);
        let r = lab.sh("run /apps/trap.wasm").await;
        assert_eq!(r.exit_code, Some(139), "{r:?}");
        let lines = log_of(&r);
        assert_eq!(lines.len(), 2, "{r:?}");
        assert_eq!(lines[0], "before");
        assert!(
            lines[1].starts_with("[trap: trap: memory access out of bounds"),
            "{r:?}"
        );
        assert_eq!(toasts_since(c, from), [lines[1].trim_matches(['[', ']'])]);
        let apps = lab.ok("apps").await;
        assert!(apps.starts_with("apps: 0 loaded"), "{apps}");
        assert_eq!(
            apps.lines()
                .filter(|l| l.starts_with("last error: "))
                .count(),
            3,
            "the three failures are on record: {apps}"
        );
        assert!(
            c.wait_until(8000, || !c.sees("trap: trap")).await,
            "the toast passes"
        );
        assert!(c.wait_text(T.home_chats, 5000).await, "the home screen");

        // ---- the station answers while an app computes all it may
        lab.ok("run /apps/hog.wasm & echo started").await;
        wait_foreground(c, "hog").await;
        assert!(paints(c, app_area(&caps, true)).await);
        let mut times = Vec::new();
        for i in 0..7 {
            let t0 = std::time::Instant::now();
            assert_eq!(lab.ok(&format!("echo {i}")).await, format!("{i}\n"));
            times.push(t0.elapsed().as_millis());
        }
        eprintln!("shell round trips beside a CPU-bound app: {times:?} ms");
        times.sort();
        assert!(
            times[4] < 1000,
            "a shell request is served within a second: {times:?} ms"
        );
        let hog = expect_app(&lab, "hog", "running", "visible").await;
        assert!(hog.fuel > 1_000_000, "it does compute: {hog:?}");

        // ---- a second `run` replaces the first
        lab.ok("run /apps/pic.wasm & echo started").await;
        wait_foreground(c, "pic").await;
        wait_pic(c, app_area(&caps, false), "the second app").await;
        let apps = lab.ok("apps").await;
        assert!(apps.starts_with("apps: 1 loaded"), "{apps}");
        assert!(app_line(&apps, "pic").is_some() && app_line(&apps, "hog").is_none());
        assert!(
            apps.contains("ended: hog: stopped: another app was started"),
            "{apps}"
        );
        let jobs = lab.ok("jobs").await;
        assert!(
            jobs.lines()
                .any(|l| l.contains("Exit 137") && l.contains("run /apps/hog.wasm")),
            "the first run's job ended with 137: {jobs}"
        );
        assert!(
            jobs.lines()
                .any(|l| l.contains("Running") && l.contains("run /apps/pic.wasm")),
            "{jobs}"
        );

        // ---- a `run` in the foreground is ended by the bot's cancel
        let machine = lab.machine().await;
        let run = lab
            .fake
            .enqueue(
                &machine,
                EnqueueSpec::shell("run /apps/hog.wasm; echo after $?"),
            )
            .unwrap();
        wait_foreground(c, "hog").await;
        assert!(paints(c, app_area(&caps, true)).await);
        let t0 = std::time::Instant::now();
        lab.fake
            .enqueue(&machine, EnqueueSpec::cancel(&run))
            .unwrap();
        let r = lab.done(&run).await;
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "cancelled quickly: {:?}",
            t0.elapsed()
        );
        let exit = r.exit.clone().unwrap_or_else(|| panic!("{r:?}"));
        assert_eq!(
            (&exit["aborted"], &exit["abortReason"]),
            (
                &serde_json::json!(true),
                &serde_json::json!("SHELL_ABORT_REASON_USER_ABORT")
            ),
            "{exit}"
        );
        assert_eq!(r.stdout, "", "the rest of the line did not run");
        wait_no_foreground(c).await;
        let apps = lab.ok("apps").await;
        assert!(apps.starts_with("apps: 0 loaded"), "{apps}");
        assert!(
            apps.contains("ended: hog: stopped: the command that ran it was cancelled"),
            "{apps}"
        );
        assert!(c.wait_text(T.home_chats, 5000).await, "the home screen");

        // ---- ... and by the command time-out (30 s unless the request says otherwise)
        let t0 = std::time::Instant::now();
        let run = lab
            .fake
            .enqueue(
                &machine,
                EnqueueSpec::shell("run /apps/hog.wasm; echo after $?"),
            )
            .unwrap();
        wait_foreground(c, "hog").await;
        let r = lab
            .on_fake(move |h, f| h.block_on(f.wait_request(&run, Duration::from_secs(50))))
            .await
            .expect("the request ends");
        let took = t0.elapsed();
        assert!(
            took > Duration::from_secs(29) && took < Duration::from_secs(40),
            "ended by the time-out: {took:?}"
        );
        let exit = r.exit.clone().unwrap_or_else(|| panic!("{r:?}"));
        assert_eq!(
            (&exit["aborted"], &exit["abortReason"]),
            (
                &serde_json::json!(true),
                &serde_json::json!("SHELL_ABORT_REASON_TIMEOUT")
            ),
            "{exit}"
        );
        assert_eq!(r.stdout, "", "the rest of the line did not run");
        wait_no_foreground(c).await;
        let apps = lab.ok("apps").await;
        assert!(apps.starts_with("apps: 0 loaded"), "{apps}");
        let hog = apps
            .lines()
            .find(|l| l.starts_with("ended: hog: stopped: the command that ran it was cancelled"))
            .unwrap_or_else(|| panic!("{apps}"));
        eprintln!("the hog's 30 seconds: {hog}");
        // the shell's own `timeout` does the same in two seconds
        let r = lab.sh("timeout 2 run /apps/hog.wasm; echo status $?").await;
        assert_eq!(r.stdout, "status 124\n", "{r:?}");
        wait_no_foreground(c).await;
        assert!(lab.ok("apps").await.starts_with("apps: 0 loaded"));
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 7: sound

/// Two seconds of a 1 kHz tone, a short pause, again; says how each attempt went.
const BEEPER: &str = r#"//! Beeps for ever.
//@ mem=64k
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "beeper");

fn main() {
    gfx::clear(BLACK);
    gfx::text(8, 8, "beep", Font::Medium, WHITE);
    gfx::frame();
    // half a second of 1 kHz at 16 kHz: 22.5 degrees a sample
    let mut pcm: Vec<i16> = Vec::with_capacity(8000);
    for i in 0..8000 {
        pcm.push((math::isin(i * 45 / 2) * 12) as i16);
    }
    let mut n = 0;
    loop {
        n += 1;
        for _ in 0..4 {
            match audio::play_pcm(&pcm, 16000, 60) {
                Ok(()) => log!("beep {} queued", n),
                Err(e) => log!("beep {} refused: {}", n, e),
            }
        }
        audio::wait_timeout(4000);
        time::sleep_ms(300);
    }
}
"#;

/// The strongest frequency of a tone: positive-going zero crossings per second.
fn tone_hz(rate: u32, pcm: &[i16]) -> f64 {
    let crossings = pcm.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
    crossings as f64 * rate as f64 / pcm.len() as f64
}

/// Samples without the silence at both ends.
fn sounding(pcm: &[i16]) -> &[i16] {
    let loud = |s: &i16| s.unsigned_abs() > 200;
    match (pcm.iter().position(loud), pcm.iter().rposition(loud)) {
        (Some(a), Some(b)) => &pcm[a..=b],
        _ => &[],
    }
}

/// Wait for a playback that began after the first `from` and has ended: (rate, samples).
async fn next_playback(c: &Ctl<'_>, from: usize) -> (u32, Vec<i16>) {
    assert!(
        c.wait_until(8000, || {
            let s = c.world.speaker.borrow();
            s.played.len() > from && !s.active
        })
        .await,
        "the speaker plays something"
    );
    // (a playback that follows at once belongs to it: wait for the pause)
    c.sleep(150).await;
    assert!(
        c.wait_until(8000, || !c.world.speaker.borrow().active)
            .await,
        "the playback ends"
    );
    let s = c.world.speaker.borrow();
    let rate = s.played[from].0;
    assert!(s.played[from..].iter().all(|p| p.0 == rate));
    let pcm = s.played[from..].iter().flat_map(|p| p.2.clone()).collect();
    (rate, pcm)
}

fn playbacks(c: &Ctl<'_>) -> usize {
    c.world.speaker.borrow().played.len()
}

#[test]
fn an_apps_sound_reaches_the_speaker_and_takes_turns_with_the_shell_and_dictation() {
    let caps = stationsim::boards::CORE2_V13;
    let mut lab = builder_lab(caps);
    lab.cloud().tune_chat = Some(|cfg| {
        cfg.dictation.min_duration = embassy_time::Duration::from_millis(1500);
    });
    // a bot to dictate to
    lab.fake
        .seed_chats(
            serde_json::from_value(serde_json::json!({
                "reset": true, "main_agent_id": "bot_main",
                "agents": [{"agent_id": "bot_main", "name": "Grok", "title": "Your main bot",
                            "role": "main", "last_message_preview": "Hello"}],
            }))
            .expect("seed spec"),
        )
        .expect("seeded");
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "sound.rs", &example_source("sound.rs")).await;
        install(&lab, "beeper.rs", BEEPER).await;
        let area = app_area(&caps, false);

        // ---- sound.rs: its start-up chirp, a note by touch, a note by key
        let from = playbacks(c);
        lab.ok("run /apps/sound.wasm & echo started").await;
        wait_foreground(c, "sound").await;
        let (rate, chirp) = next_playback(c, from).await;
        assert!(caps.audio.speaker_rates.contains(&rate), "{rate}");
        let ms = sounding(&chirp).len() as u64 * 1000 / rate as u64;
        assert!((80..=110).contains(&ms), "the chirp is 0.1 s long: {ms} ms");
        assert!(c.wait_text("piano", 5000).await, "the keyboard is drawn");
        // the sixth key of eight is A, 440 Hz for a quarter of a second
        let from = playbacks(c);
        c.touch(TouchPhase::Down, 5 * 40 + 20, (area.y + 100) as i16)
            .await;
        c.sleep(120).await;
        c.touch(TouchPhase::Up, 5 * 40 + 20, (area.y + 100) as i16)
            .await;
        let (rate, note) = next_playback(c, from).await;
        let (hz, ms) = (
            tone_hz(rate, sounding(&note)),
            sounding(&note).len() as u64 * 1000 / rate as u64,
        );
        eprintln!("sound.rs: touch on A: {hz:.1} Hz for {ms} ms at {rate} Hz");
        assert!((431.0..=449.0).contains(&hz), "A is 440 Hz: {hz}");
        assert!((230..=260).contains(&ms), "a quarter of a second: {ms}");
        // key B plays E, 330 Hz
        let from = playbacks(c);
        c.key(Key::B, 120).await;
        let (rate, note) = next_playback(c, from).await;
        let hz = tone_hz(rate, sounding(&note));
        eprintln!("sound.rs: key B: {hz:.1} Hz");
        assert!((323.0..=337.0).contains(&hz), "E is 330 Hz: {hz}");
        lab.ok("stop sound").await;
        wait_no_foreground(c).await;

        // ---- an app that plays most of the time
        lab.ok("run /apps/beeper.wasm & echo started").await;
        wait_foreground(c, "beeper").await;
        assert!(
            c.wait_until(8000, || c.world.speaker.borrow().active).await,
            "the app plays"
        );
        // the bot's own sound has to wait: the shell is told that the speaker is busy
        let busy = lab.sh("tone 440 100").await;
        assert_ne!(busy.exit_code, Some(0), "{busy:?}");
        assert!(busy.stderr.contains("busy"), "the shell says why: {busy:?}");
        assert!(c.world.speaker.borrow().active, "the app's sound went on");

        // the bot records (it gets its turn in the app's pause): the app's next beeps are
        // dropped without ever reaching the driver, and come back afterwards
        let machine = lab.machine().await;
        let rec = lab
            .fake
            .enqueue(
                &machine,
                EnqueueSpec::shell(
                    "until rec /tmp/r.wav 3 2>/dev/null; do sleep 0.05; done; wc -c < /tmp/r.wav",
                ),
            )
            .unwrap();
        assert!(
            c.wait_until(15_000, || recording(c)).await,
            "the shell records"
        );
        assert!(c.world.mic.borrow().active);
        assert!(!c.world.speaker.borrow().active);
        let during = playbacks(c);
        assert!(
            c.wait_until(6000, || !recording(c)).await,
            "the recording ends"
        );
        assert_eq!(
            playbacks(c),
            during,
            "nothing was played while the shell had the microphone"
        );
        let r = lab.done(&rec).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        let bytes: u32 = r
            .stdout
            .lines()
            .last()
            .and_then(|l| l.trim().parse().ok())
            .unwrap_or_else(|| panic!("{r:?}"));
        assert!(bytes > 16_000 * 2 * 2, "most of three seconds: {r:?}");
        let (rate, beep) = next_playback(c, during).await;
        let hz = tone_hz(rate, sounding(&beep));
        assert!(
            (980.0..=1020.0).contains(&hz),
            "the app's 1 kHz is back: {hz}"
        );

        // ---- dictation comes before an app's sound: the app is hidden, the user opens a
        // chat and dictates while it beeps
        c.tap(14, 14).await;
        assert!(c.wait_log("ui: route Home", 3000).await.is_some());
        assert!(c.wait_text(T.home_chats, 5000).await);
        c.key(Key::A, 80).await;
        assert!(c.wait_log("ui: route Bots", 5000).await.is_some());
        assert!(c.wait_text("Grok", 8000).await, "the bots list");
        assert!(c.tap_text("Grok").await);
        assert!(c.wait_log("ui: route Chat", 5000).await.is_some());
        assert!(c.wait_text(T.chat_dictate, 8000).await, "the chat");
        c.settle(2000).await;
        expect_app(&lab, "beeper", "running", "hidden").await;
        assert!(
            c.wait_until(8000, || c.world.speaker.borrow().active).await,
            "the hidden app still beeps"
        );
        lab.fake.script_stt(fakegrok::speech::SttScript {
            text: "never shown".into(),
            ..Default::default()
        });
        let log_from = c.world.audio_log.borrow().len();
        let opens = c.world.mic.borrow().opens;
        assert!(c.tap_text(T.chat_dictate).await);
        assert!(
            c.wait_until(10_000, || {
                let mic = c.world.mic.borrow();
                mic.opens > opens && mic.active && recording(c)
            })
            .await,
            "the microphone opens for the dictation although the app was playing"
        );
        assert!(
            !c.world.speaker.borrow().active,
            "the app's sound was taken away"
        );
        assert!(c.wait_text(T.dict_speak, 5000).await, "the dictation sheet");
        let during = playbacks(c);
        c.sleep(2500).await;
        assert!(
            c.world.mic.borrow().active && recording(c),
            "the dictation goes on"
        );
        assert_eq!(
            playbacks(c),
            during,
            "the app plays nothing while the user dictates"
        );
        let apps = lab.ok("apps").await;
        assert!(
            apps.contains(" refused: BUSY"),
            "the app is told that the speaker is busy: {apps}"
        );
        // the user cancels: the app's sound returns
        assert!(c.tap_text(T.cancel).await);
        assert!(
            c.wait_until(8000, || !recording(c)).await,
            "the microphone is released"
        );
        let (rate, beep) = next_playback(c, during).await;
        let hz = tone_hz(rate, sounding(&beep));
        assert!(
            (980.0..=1020.0).contains(&hz),
            "the app's 1 kHz is back after the dictation: {hz}"
        );
        // the drivers never saw two users at once, and never had to refuse anybody
        let log = c.world.audio_log.borrow()[log_from..].to_vec();
        assert!(
            !log.iter()
                .any(|e| matches!(e, AudioEvent::SpeakerRefused | AudioEvent::MicRefused)),
            "{log:?}"
        );
        assert!(!c.world.speaker.borrow().overlapped_mic);
        lab.ok("stop beeper").await;
        expect_no_app(&lab, "beeper").await;
        assert!(
            c.wait_until(5000, || !c.world.speaker.borrow().active)
                .await,
            "a stopped app is silent"
        );
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 8: the network from an app (the station's HTTP client for apps)

/// One request as the test server received it.
#[derive(Debug, Clone)]
struct Seen {
    line: String,
    /// Header lines, names in lower case.
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// The body of `/big`: `n` bytes that follow a rule.
fn big_body(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 7 % 251) as u8).collect()
}

fn byte_sum(data: &[u8]) -> u32 {
    data.iter()
        .fold(0u32, |a, &b| a.wrapping_mul(31).wrapping_add(b as u32))
}

const WEATHER_JSON: &str = r#"{"latitude":52.52,"current":{"temperature_2m":21.5,"wind_speed_10m":12.3,"weather_code":2}}"#;

/// A plain HTTP/1.1 server on a port of the system's choice, one thread per connection, that
/// answers each path in its own way and remembers what it was asked.
fn http_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<Seen>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let log = log.clone();
            std::thread::spawn(move || {
                let mut rd = BufReader::new(conn.try_clone().unwrap());
                let mut conn = conn;
                let mut line = String::new();
                if rd.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let mut headers = Vec::new();
                loop {
                    let mut h = String::new();
                    if rd.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.trim().split_once(':') {
                        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
                    }
                }
                let mut req = Seen {
                    line: line.trim().to_string(),
                    headers,
                    body: Vec::new(),
                };
                if let Some(n) = req.header("content-length").and_then(|v| v.parse().ok()) {
                    req.body = vec![0; n];
                    let _ = rd.read_exact(&mut req.body);
                } else if req.header("transfer-encoding") == Some("chunked") {
                    loop {
                        let mut size = String::new();
                        if rd.read_line(&mut size).unwrap_or(0) == 0 {
                            break;
                        }
                        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                        let mut chunk = vec![0; n + 2];
                        let _ = rd.read_exact(&mut chunk);
                        if n == 0 {
                            break;
                        }
                        req.body.extend_from_slice(&chunk[..n]);
                    }
                }
                log.lock().unwrap().push(req.clone());
                let path = req.line.split(' ').nth(1).unwrap_or("").to_string();
                let path = path.split('?').next().unwrap();
                let chunked = |parts: &[&[u8]]| {
                    let mut out =
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Kind: chunked\r\n\r\n"
                            .to_vec();
                    for p in parts {
                        out.extend_from_slice(format!("{:x};ext=1\r\n", p.len()).as_bytes());
                        out.extend_from_slice(p);
                        out.extend_from_slice(b"\r\n");
                    }
                    out.extend_from_slice(b"0\r\n\r\n");
                    out
                };
                let with_length = |status: &str, body: &[u8]| {
                    let mut out = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nX-Kind: length\r\n\r\n",
                        body.len()
                    )
                    .into_bytes();
                    out.extend_from_slice(body);
                    out
                };
                let answer: Vec<u8> = match path {
                    "/len" => with_length("200 OK", b"hello by length"),
                    "/chunked" => chunked(&[b"hello ", b"in ", b"three chunks"]),
                    "/echo" => {
                        let text = format!(
                            "{} | host={} | agent={} | app={} | type={} | length={} | body={}",
                            req.line,
                            req.header("host").unwrap_or("-"),
                            req.header("user-agent").unwrap_or("-"),
                            req.header("x-app").unwrap_or("-"),
                            req.header("content-type").unwrap_or("-"),
                            req.header("content-length").unwrap_or("-"),
                            String::from_utf8_lossy(&req.body)
                        );
                        let mut out = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Seen: {} headers\r\n\r\n",
                            text.len(),
                            req.headers.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(text.as_bytes());
                        out
                    }
                    "/missing" => with_length("404 Not Found", b"nothing here"),
                    // promises a thousand bytes, sends ten, hangs up
                    "/early" => {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n0123456789".to_vec()
                    }
                    // a chunk that ends with the connection
                    "/early-chunk" => {
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n64\r\nabc".to_vec()
                    }
                    "/big" => with_length("200 OK", &big_body(200_000)),
                    "/big-chunked" => {
                        let body = big_body(150_000);
                        let parts: Vec<&[u8]> = body.chunks(7001).collect();
                        chunked(&parts)
                    }
                    "/huge" => with_length("200 OK", &big_body(300_000)),
                    // no length at all: the body ends with the connection
                    "/close" => b"HTTP/1.1 200 OK\r\n\r\nuntil the end".to_vec(),
                    "/interim" => {
                        let mut out = b"HTTP/1.1 100 Continue\r\n\r\n".to_vec();
                        out.extend_from_slice(&with_length("200 OK", b"after the interim"));
                        out
                    }
                    "/nothing" => Vec::new(),
                    "/v1/forecast" => with_length("200 OK", WEATHER_JSON.as_bytes()),
                    _ => with_length("400 Bad Request", b"?"),
                };
                // in pieces, as a network delivers
                for piece in answer.chunks(1460) {
                    if conn.write_all(piece).is_err() {
                        return;
                    }
                }
                let _ = conn.flush();
                let _ = conn.shutdown(std::net::Shutdown::Both);
            });
        }
    });
    (base, seen)
}

/// Fetches what its argument (the server's base URL) offers and logs how each request went.
const NET: &str = r#"//! Talks to a web server.
//@ mem=64k
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "net");

static mut BUF: [u8; 4096] = [0; 4096];

fn sum(acc: u32, data: &[u8]) -> u32 {
    data.iter().fold(acc, |a, &b| a.wrapping_mul(31).wrapping_add(b as u32))
}

/// Status, one header, and the body read to its end: length and checksum.
fn fetch(base: &str, path: &str, header: &str) {
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(BUF) };
    let url = sfmt!(120, "{}{}", base, path);
    let mut r = match http::request(http::Method::Get, &url, "", &[]) {
        Ok(r) => r,
        Err(e) => {
            log!("{}: request failed: {}", path, e);
            return;
        }
    };
    let mut h = [0u8; 32];
    let kind = r.header(header, &mut h).unwrap_or("-");
    let (mut n, mut s) = (0usize, 0u32);
    loop {
        match r.read(buf) {
            Ok(0) => break,
            Ok(k) => {
                n += k;
                s = sum(s, &buf[..k]);
            }
            Err(e) => {
                log!("{}: {} {} then {} after {} bytes", path, r.status(), kind, e, n);
                return;
            }
        }
    }
    log!("{}: {} {} {} bytes sum {}", path, r.status(), kind, n, s);
}

fn main() {
    let mut a = [0u8; 64];
    let base = sys::arg(&mut a);
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(BUF) };
    gfx::clear(BLACK);
    gfx::frame();
    match http::get(&sfmt!(120, "{}/len", base), buf) {
        Ok(text) => log!("get /len: {}", text),
        Err(e) => log!("get /len: {}", e),
    }
    match http::get(&sfmt!(120, "{}/chunked", base), buf) {
        Ok(text) => log!("get /chunked: {}", text),
        Err(e) => log!("get /chunked: {}", e),
    }
    match http::request(
        http::Method::Post,
        &sfmt!(120, "{}/echo?q=1", base),
        "X-App: net\nContent-Type: text/plain",
        b"ping pong",
    ) {
        Ok(mut r) => {
            let mut h = [0u8; 32];
            let n = r.read_all(buf).unwrap_or(0);
            log!("post: {} [{}]", r.status(), r.header("x-seen", &mut h).unwrap_or("-"));
            log!("{}", core::str::from_utf8(&buf[..n]).unwrap_or("?"));
        }
        Err(e) => log!("post: {}", e),
    }
    match http::get(&sfmt!(120, "{}/missing", base), buf) {
        Ok(text) => log!("get /missing: {}", text),
        Err(e) => log!("get /missing: {}", e),
    }
    fetch(base, "/missing", "x-kind");
    fetch(base, "/early", "x-kind");
    fetch(base, "/early-chunk", "x-kind");
    fetch(base, "/big", "X-Kind");
    fetch(base, "/big-chunked", "x-kind");
    fetch(base, "/close", "x-kind");
}
"#;

/// Asks forty times in a row: more than an app may in a burst.
const FLOOD: &str = r#"//! Too many requests.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "flood");

fn main() {
    let mut a = [0u8; 64];
    let base = sys::arg(&mut a);
    let url = sfmt!(120, "{}/len", base);
    let mut buf = [0u8; 64];
    gfx::clear(BLACK);
    gfx::frame();
    let (mut ok, mut refused, mut first) = (0, 0, -1);
    for i in 0..40 {
        match http::get(&url, &mut buf) {
            Ok(_) => ok += 1,
            Err(Error::LIMIT) => {
                refused += 1;
                if first < 0 {
                    first = i;
                }
            }
            Err(e) => log!("flood: {}", e),
        }
    }
    log!("flood: {} ok, {} refused, the first at {}", ok, refused, first);
}
"#;

/// The second batch (an app may make ten requests in a burst): bodies beyond the limit,
/// hosts that are not there, schemes the test network does not carry.
const NET2: &str = r#"//! More of the same.
//@ mem=64k
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "net2");

static mut BUF: [u8; 2048] = [0; 2048];
static mut LOAD: [u8; 20 * 1024] = [b'x'; 20 * 1024];

fn main() {
    let mut a = [0u8; 64];
    let base = sys::arg(&mut a);
    let buf = unsafe { &mut *core::ptr::addr_of_mut!(BUF) };
    gfx::clear(BLACK);
    gfx::frame();
    // a body of 16 KiB goes up, one of 20 KiB is more than an app may send
    let load = unsafe { &*core::ptr::addr_of!(LOAD) };
    for size in [16 * 1024, 20 * 1024] {
        match http::request(http::Method::Put, &sfmt!(120, "{}/echo", base), "", &load[..size]) {
            Ok(r) => log!("put {}: {}", size, r.status()),
            Err(e) => log!("put {}: {}", size, e),
        }
    }
    // an interim response before the real one
    match http::get(&sfmt!(120, "{}/interim", base), buf) {
        Ok(text) => log!("/interim: {}", text),
        Err(e) => log!("/interim: {}", e),
    }
    // a server that hangs up without a word
    match http::get(&sfmt!(120, "{}/nothing", base), buf) {
        Ok(text) => log!("/nothing: {}", text),
        Err(e) => log!("/nothing: {}", e),
    }
    // more than an app may download in one request
    match http::request(http::Method::Get, &sfmt!(120, "{}/huge", base), "", &[]) {
        Ok(mut r) => {
            let mut n = 0usize;
            let end = loop {
                match r.read(buf) {
                    Ok(0) => break sfmt!(16, "end"),
                    Ok(k) => n += k,
                    Err(e) => break sfmt!(16, "{}", e),
                }
            };
            log!("/huge: {} {} after {} bytes", r.status(), end.as_str(), n);
        }
        Err(e) => log!("/huge: {}", e),
    }
    // nobody listens there
    match http::get("http://127.0.0.1:9/x", buf) {
        Ok(text) => log!("closed port: {}", text),
        Err(e) => log!("closed port: {}", e),
    }
    match http::get("ftp://127.0.0.1/x", buf) {
        Ok(text) => log!("ftp: {}", text),
        Err(e) => log!("ftp: {}", e),
    }
    match http::request(http::Method::Head, &sfmt!(120, "{}/len", base), "", &[]) {
        Ok(mut r) => {
            let mut h = [0u8; 32];
            let n = r.read_all(buf).unwrap_or(99);
            log!("head: {} {} {} bytes", r.status(), r.header("content-length", &mut h).unwrap_or("-"), n);
        }
        Err(e) => log!("head: {}", e),
    }
}
"#;

#[test]
fn an_app_talks_http_through_the_stations_client() {
    let caps = stationsim::boards::CORE2_V13;
    let lab = builder_lab(caps);
    let (base, seen) = http_server();
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "net.rs", NET).await;
        install(&lab, "net2.rs", NET2).await;
        let r = lab.sh(&format!("run /apps/net.wasm {base}")).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        let host = base.trim_start_matches("http://");
        let big = big_body(200_000);
        let big_chunked = big_body(150_000);
        let want = [
            // bodies with a length and in chunks (with chunk extensions)
            "get /len: hello by length".to_string(),
            "get /chunked: hello in three chunks".to_string(),
            // a POST: the status, a response header, and what the server saw
            // (Host, Connection, Accept-Encoding, User-Agent, the app's two, Content-Length)
            "post: 200 [7 headers]".to_string(),
            format!(
                "POST /echo?q=1 HTTP/1.1 | host={host} | agent=station | app=net | \
                 type=text/plain | length=9 | body=ping pong"
            ),
            // a 404: an error for the simple call, status and body for the full one
            "get /missing: IO".to_string(),
            format!(
                "/missing: 404 length 12 bytes sum {}",
                byte_sum(b"nothing here")
            ),
            // a server that hangs up early is an error, not a short body
            "/early: 200 - then IO after 10 bytes".to_string(),
            "/early-chunk: 200 - then IO after 3 bytes".to_string(),
            // large bodies arrive whole
            format!("/big: 200 length 200000 bytes sum {}", byte_sum(&big)),
            format!(
                "/big-chunked: 200 chunked 150000 bytes sum {}",
                byte_sum(&big_chunked)
            ),
            // a body that ends with the connection
            format!("/close: 200 - 13 bytes sum {}", byte_sum(b"until the end")),
        ];
        let got = log_of(&r);
        for (i, line) in want.iter().enumerate() {
            assert_eq!(
                got.get(i).copied(),
                Some(line.as_str()),
                "line {i} of {got:#?}"
            );
        }
        assert_eq!(got.len(), want.len(), "{got:#?}");

        // what the server received
        let reqs = seen.lock().unwrap().clone();
        assert_eq!(reqs.len(), 10, "{reqs:#?}");
        for q in &reqs {
            assert_eq!(q.header("host"), Some(host), "{q:?}");
            assert_eq!(q.header("connection"), Some("close"), "{q:?}");
            assert_eq!(q.header("accept-encoding"), Some("identity"), "{q:?}");
            assert!(q.line.ends_with(" HTTP/1.1"), "{q:?}");
        }
        assert_eq!(reqs[0].line, "GET /len HTTP/1.1");
        assert!(
            reqs[0].header("content-length").is_none()
                && reqs[0].header("transfer-encoding").is_none(),
            "a GET has no body: {:?}",
            reqs[0]
        );
        let post = &reqs[2];
        assert_eq!(post.body, b"ping pong");
        assert_eq!(post.header("x-app"), Some("net"));
        seen.lock().unwrap().clear();

        let r = lab.sh(&format!("run /apps/net2.wasm {base}")).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        assert_eq!(
            log_of(&r),
            [
                "put 16384: 200",
                "put 20480: TOO_BIG",
                "/interim: after the interim",
                "/nothing: IO",
                "/huge: 200 LIMIT after 262144 bytes",
                "closed port: NETWORK",
                "ftp: INVAL",
                "head: 200 15 0 bytes",
            ]
        );
        let reqs = seen.lock().unwrap().clone();
        assert_eq!(reqs[0].line, "PUT /echo HTTP/1.1");
        assert_eq!(
            (reqs[0].body.len(), reqs[0].header("content-length")),
            (16 * 1024, Some("16384")),
            "the 16 KiB arrived whole"
        );
        assert!(reqs[0].body.iter().all(|&b| b == b'x'));
        assert_eq!(
            reqs[1].line, "GET /interim HTTP/1.1",
            "the 20 KiB were never sent"
        );
        let head = reqs.last().unwrap();
        assert_eq!(head.line, "HEAD /len HTTP/1.1");
        assert!(head.header("content-length").is_none(), "{head:?}");

        // ---- more requests in a row than an app may make: ten in a burst (and one more for
        // every second that passes), the rest is refused without reaching the network, and
        // the app is told once
        seen.lock().unwrap().clear();
        install(&lab, "flood.rs", FLOOD).await;
        let r = lab.sh(&format!("run /apps/flood.wasm {base}")).await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        let lines = log_of(&r);
        assert_eq!(lines.len(), 2, "{lines:#?}");
        assert!(
            lines[0].starts_with("[http: too many requests") && lines[0].contains("LIMIT"),
            "{lines:#?}"
        );
        let numbers: Vec<usize> = lines[1]
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|n| n.parse().ok())
            .collect();
        let [ok, refused, first] = numbers[..] else {
            panic!("{lines:#?}")
        };
        assert!(
            ok >= 10 && first >= 10 && refused >= 1 && ok + refused == 40,
            "{lines:#?}"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            ok,
            "the refused requests were never sent"
        );
        seen.lock().unwrap().clear();

        // ---- weather.rs against a local forecast: the temperature is on the glass
        let weather = example_source("weather.rs");
        assert!(weather.contains("https://api.open-meteo.com/v1/forecast"));
        install(
            &lab,
            "weather.rs",
            &weather.replace("https://api.open-meteo.com", &base),
        )
        .await;
        lab.ok("run /apps/weather.wasm & echo started").await;
        wait_foreground(c, "weather").await;
        assert!(
            c.wait_text("partly cloudy, wind 12.3 km/h", 10_000).await,
            "the forecast is shown"
        );
        shot(c, "weather");
        assert!(c.sees("Berlin") && c.sees("21.5"), "place and temperature");
        // (the station's time; the minute may have turned since the app looked)
        let now = c.world.device_unix().unwrap();
        let updated = |unix: u64| {
            let (.., hh, mm, _) = civil(unix);
            c.sees(&format!("updated {hh:02}:{mm:02}"))
        };
        assert!(updated(now) || updated(now - 60), "with the station's time");
        let reqs = seen.lock().unwrap().clone();
        let forecast = reqs
            .iter()
            .find(|q| q.line.starts_with("GET /v1/forecast?"))
            .unwrap_or_else(|| panic!("{reqs:#?}"));
        assert!(
            forecast
                .line
                .contains("latitude=52.52&longitude=13.41&current=temperature_2m"),
            "{forecast:?}"
        );
        lab.ok("stop weather").await;
        wait_no_foreground(c).await;
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 9: files and settings of an app

/// Uses its own directory, the shared `/tmp`, its settings; tries what it may not do.
const FILER: &str = r#"//! Keeps files.
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "filer");

fn say(what: &str, r: Result<(), Error>) {
    match r {
        Ok(()) => log!("{}: ok", what),
        Err(e) => log!("{}: {}", what, e),
    }
}

fn show(what: &str, path: &str) {
    let mut buf = [0u8; 96];
    match fs::read_str(path, &mut buf) {
        Ok(text) => log!("{}: {:?}", what, text),
        Err(e) => log!("{}: {}", what, e),
    }
}

fn main() {
    gfx::clear(BLACK);
    gfx::frame();
    let runs = kv::get_i32("runs").unwrap_or(0) + 1;
    kv::set_i32("runs", runs);
    kv::set("owner", b"the filer app");
    let mut b = [0u8; 32];
    log!("run {} of {}", runs, kv::get_str("owner", &mut b).unwrap_or("?"));
    // its own directory
    show("notes before", "notes.txt");
    say("write notes", fs::write("notes.txt", b"kept by the app"));
    say("mkdir", fs::mkdir("data"));
    say("create", fs::write("data/log.txt", b"line 1\n"));
    match fs::File::append("data/log.txt") {
        Ok(mut f) => say("append", f.write_all(b"line 2\n")),
        Err(e) => log!("append: {}", e),
    }
    show("log", "data/log.txt");
    log!("stat: {:?}", fs::stat("data/log.txt").map(|s| (s.size, s.is_dir)).ok());
    say("rename", fs::rename("data/log.txt", "data/old.txt"));
    let mut names = [0u8; 96];
    log!("list: {:?}", fs::list("", &mut names).unwrap_or("?"));
    log!("list data: {:?}", fs::list("data", &mut names).unwrap_or("?"));
    // the shared RAM disk, both ways
    show("from the bot", "/tmp/for-app.txt");
    say("to the bot", fs::write("/tmp/from-app.txt", b"hello bot"));
    // the rest of the tree: to read only, or not at all
    show("home", "/home/shared.txt");
    say("write home", fs::write("/home/intruder.txt", b"no"));
    say("write another app", fs::write("/apps/other/x.txt", b"no"));
    say("write etc", fs::write("/etc/x", b"no"));
    show("screen", "/dev/screen.png");
    show("proc", "/proc/apps");
}
"#;

#[test]
fn an_app_keeps_files_and_settings_the_bot_can_see() {
    let caps = stationsim::boards::CORE2_V13;
    let lab = builder_lab(caps);
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "filer.rs", FILER).await;
        lab.ok("echo for the app > /tmp/for-app.txt; echo shared > /home/shared.txt")
            .await;
        let common = [
            "write notes: ok",
            "mkdir: ok",
            "create: ok",
            "append: ok",
            "log: \"line 1\\nline 2\\n\"",
            "stat: Some((14, false))",
            "rename: ok",
        ];
        let rest = [
            "list data: \"old.txt\"",
            // the shared RAM disk, in both directions
            "from the bot: \"for the app\\n\"",
            "to the bot: ok",
            // the rest of the tree can be read, not written
            "home: \"shared\\n\"",
            "write home: DENIED",
            "write another app: DENIED",
            // other absolute paths are names inside its own directory: no way to /etc, /dev, /proc
            "write etc: ok",
            "screen: NOT_FOUND",
            "proc: NOT_FOUND",
        ];
        let r = lab.sh("run /apps/filer.wasm").await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        let mut want = vec!["run 1 of the filer app", "notes before: NOT_FOUND"];
        want.extend(common);
        want.push("list: \"data/\\nkv/\\nnotes.txt\"");
        want.extend(rest);
        assert_eq!(log_of(&r), want, "the first run");

        // the bot sees what the app left: its directory, its settings, the file in /tmp
        assert_eq!(lab.ok("cat /apps/filer/notes.txt").await, "kept by the app");
        assert_eq!(
            lab.ok("cat /apps/filer/data/old.txt").await,
            "line 1\nline 2\n"
        );
        assert_eq!(lab.ok("cat /tmp/from-app.txt").await, "hello bot");
        assert_eq!(
            lab.ok("ls /apps/filer /apps/filer/kv /apps/filer/data")
                .await,
            "/apps/filer:\ndata\netc\nkv\nnotes.txt\n\n/apps/filer/data:\nold.txt\n\n\
             /apps/filer/kv:\nowner\nruns\n"
        );
        assert_eq!(lab.ok("cat /apps/filer/kv/owner").await, "the filer app");
        assert_eq!(lab.ok("cat /apps/filer/etc/x").await, "no");
        let ls = lab.ok("ls /home /apps /etc").await;
        assert!(
            !ls.contains("intruder") && !ls.contains("other") && !ls.contains("\nx\n"),
            "nothing was written outside: {ls}"
        );

        // the next run finds its files and its settings (and the bot's change to one of them)
        lab.ok("echo -n edited by the bot > /apps/filer/notes.txt")
            .await;
        let r = lab.sh("run /apps/filer.wasm").await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        let mut want = vec![
            "run 2 of the filer app",
            "notes before: \"edited by the bot\"",
        ];
        want.extend(common);
        want.push("list: \"data/\\netc/\\nkv/\\nnotes.txt\"");
        want.extend(rest);
        assert_eq!(log_of(&r), want, "the second run");
        let _ = c;
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// 10: what can go wrong with `build`

#[test]
fn build_failures_come_with_a_reason_and_a_status() {
    let caps = stationsim::boards::CORE2_V13;
    let mut lab = lab_with_apps(caps);
    // nobody listens on the discard port
    lab.cloud().build_url = Some("http://127.0.0.1:9");
    lab.go(async |c| {
        boot(&lab, c).await;
        let src = example_source("clock.rs");
        let r = lab
            .request(EnqueueSpec::upload("/home/clock.rs", src.as_bytes()))
            .await;
        assert!(r.error.is_none(), "{r:?}");
        // ---- the build server cannot be reached
        let r = lab
            .sh("build /home/clock.rs -o /apps/clock.wasm; echo status $?; ls /apps")
            .await;
        assert_eq!(
            (r.stdout.as_str(), r.stderr.as_str()),
            (
                "status 1\n",
                "build: cannot use the build server at http://127.0.0.1:9: network error\n"
            ),
            "a clear message, a status, no output file: {r:?}"
        );
        let r = lab.sh("build /home/clock.rs").await;
        assert_eq!(r.exit_code, Some(1), "{r:?}");

        // ---- the setting `build.url` comes before the built-in address
        c.world
            .kv
            .borrow_mut()
            .map
            .insert("build.url".into(), build_server().as_bytes().to_vec());
        let r = lab
            .sh("build /home/clock.rs -o /apps/clock.wasm; echo status $?")
            .await;
        assert!(
            r.stdout.starts_with("/apps/clock.wasm (") && r.stdout.ends_with("status 0\n"),
            "{r:?}"
        );
        assert!(
            r.stderr.starts_with("ok: clock, ") && r.stderr.contains("fullscreen"),
            "the summary of the module: {r:?}"
        );
        let built = lab.ok("ls -l /apps").await;

        // ---- a source file larger than the build takes
        let mut big = src.clone();
        while big.len() <= 256 * 1024 {
            big.push_str("// padding padding padding padding padding padding padding padding\n");
        }
        let r = lab
            .request(EnqueueSpec::upload("/home/big.rs", big.as_bytes()))
            .await;
        assert!(r.error.is_none(), "{r:?}");
        let r = lab
            .sh("build /home/big.rs -o /apps/big.wasm; echo status $?")
            .await;
        assert_eq!(
            (r.stdout.as_str(), r.stderr.as_str()),
            (
                "status 1\n",
                "build: source file larger than 262144 bytes\n"
            ),
            "{r:?}"
        );

        // ---- what is wrong with the command or the source
        let r = lab.sh("build /home/nope.rs").await;
        assert_eq!(
            (r.exit_code, r.stderr.as_str()),
            (
                Some(1),
                "build: /home/nope.rs: No such file or directory\n"
            )
        );
        let r = lab.sh("echo text > /tmp/notes.txt; build /tmp/notes.txt").await;
        assert_eq!(
            (r.exit_code, r.stderr.as_str()),
            (
                Some(1),
                "build: /tmp/notes.txt: unknown source type (expected .rs or .c)\n"
            )
        );
        let r = lab.sh("build").await;
        assert_eq!(r.exit_code, Some(2), "{r:?}");
        assert!(r.stderr.starts_with("build: usage: build SRC.rs|SRC.c [-o OUT.wasm]"));
        // more memory than a device gives an app: the server's refusal, word for word
        let r = lab
            .sh(
                "printf '//@ mem=2m\\n#![no_std]\\n#![no_main]\\nuse m5app::prelude::*;\\n\
                 fn main() {}\\nm5app::app!(main, name = \"m\");\\n' > /home/m.rs; build /home/m.rs",
            )
            .await;
        assert_eq!(r.exit_code, Some(1), "{r:?}");
        assert!(
            r.stderr
                .contains("mem=2097152 is out of range (4096..=1048576 bytes)"),
            "{r:?}"
        );
        // a source that does not compile leaves the module of the last good build alone
        let r = lab
            .sh(
                "printf 'fn main() { let x: u32 = \"no\"; }' > /home/clock.rs; \
                 build /home/clock.rs -o /apps/clock.wasm; echo status $?",
            )
            .await;
        assert_eq!(r.stdout, "status 1\n", "{r:?}");
        assert!(
            r.stderr.contains("error[E0308]: mismatched types")
                && r.stderr.contains("--> app.rs:1:26")
                && r.stderr.contains("expected `u32`, found `&str`"),
            "the compiler's words with the place in the file: {r:?}"
        );
        assert_eq!(lab.ok("ls -l /apps").await, built, "nothing changed in /apps");
        if buildsrv::testutil::find_clang().is_some() {
            let r = lab
                .sh(
                    "printf '#include \"m5app.h\"\\nM5_APP(\"c\");\\n\
                     void app_main(void) { int x = nope; }\\n' > /home/bad.c; build /home/bad.c",
                )
                .await;
            assert_eq!(r.exit_code, Some(1), "{r:?}");
            assert!(
                r.stderr
                    .contains("app.c:3:31: error: use of undeclared identifier 'nope'"),
                "{r:?}"
            );
        } else {
            eprintln!("no clang for wasm32 on this machine: the C diagnostics are not checked");
        }
        assert!(
            !lab.ok("ls /home /apps").await.contains(".build~"),
            "no temporary files are left"
        );
    })
    .unwrap();
    lab.no_violations();
}

// ------------------------------------------------------------------------------------------
// What the system tells an app and does for it: board, clock, battery, backlight, vibration,
// the microphone

const SYSAPP: &str = r#"//! Asks the system about itself.
//@ mem=64k
#![no_std]
#![no_main]
use m5app::prelude::*;

m5app::app!(main, name = "sysapp");

fn main() {
    gfx::clear(BLACK);
    gfx::frame();
    let c = sys::caps();
    let mut b = [0u8; 48];
    log!("board {}", sys::board(&mut b));
    log!(
        "caps keys={} mask={} touch={} speaker={} mic={} duplex={} mono={} slow={}",
        c.keys, c.keys_mask, c.touch, c.speaker, c.mic, c.full_duplex, c.mono, c.slow
    );
    log!(
        "caps sd={} battery={} vibration={} rtc={} imu={}",
        c.sd_card, c.battery, c.vibration, c.rtc, c.imu
    );
    log!("unix {}", time::unix_time());
    match time::local() {
        Some(t) => log!(
            "local {}-{:02}-{:02} {:02}:{:02} day {} offset {}",
            t.year, t.month, t.day, t.hour, t.minute, t.weekday, t.utc_offset_min
        ),
        None => log!("local: not set"),
    }
    log!("battery {:?}", sys::battery());
    log!("random {}", sys::random() != sys::random());
    // the backlight: dimmed, then lower than the system lets an app go
    sys::backlight(30);
    time::sleep_ms(500);
    sys::backlight(3);
    time::sleep_ms(500);
    sys::vibrate(300);
    time::sleep_ms(600);
    // half a second of the microphone
    let mut pcm: Vec<i16> = vec![0; 8000];
    match audio::record(&mut pcm, 16000, 500) {
        Ok(n) => {
            let crossings = pcm[..n].windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
            log!("heard {} samples, {} crossings", n, crossings);
        }
        Err(e) => log!("record: {}", e),
    }
    input::wait(1500);
}
"#;

fn the_system_as_an_app_sees_it(caps: BoardCaps) {
    let lab = builder_lab(caps);
    // local time is UTC + 2:30 on this station
    stationsim::run(stationsim::TimeMode::Virtual, async {
        let mut kv = lab.world.kv_dev();
        let mut s = station::settings::Settings::load(&mut kv).await;
        s.utc_offset_min = 150;
        s.save_cfg(&mut kv).await.unwrap();
    });
    // 1 kHz in the air for the whole run: "Hey Grok" is listened for (the default) and hears
    // it until the app takes the microphone (the mock's sound is used up by whoever reads it)
    let tone: Vec<i16> = (0..16_000 * 30)
        .map(|i| (8000.0 * (std::f32::consts::TAU * 1000.0 * i as f32 / 16_000.0).sin()) as i16)
        .collect();
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "sysapp.rs", SYSAPP).await;
        c.world.mic.borrow_mut().noise = 0;
        c.world.mic.borrow_mut().queue.clear();
        c.world.mic_play(&tone);
        let light = c.world.power.borrow().backlight;
        let history = c.world.power.borrow().backlight_history.len();
        let audio_from = c.world.audio_log.borrow().len();
        let unix = c.world.device_unix().unwrap();
        let (r, buzzed) = join(lab.sh("run /apps/sysapp.wasm"), async {
            if !caps.vibration {
                return false;
            }
            let on = c
                .wait_until(10_000, || c.world.power.borrow().vibration)
                .await;
            let t0 = std::time::Instant::now();
            let off = c
                .wait_until(3000, || !c.world.power.borrow().vibration)
                .await;
            on && off && t0.elapsed() >= Duration::from_millis(200)
        })
        .await;
        assert_eq!(r.exit_code, Some(0), "{r:?}");
        let lines = log_of(&r);
        let field = |prefix: &str| -> &str {
            lines
                .iter()
                .find_map(|l| l.strip_prefix(prefix))
                .unwrap_or_else(|| panic!("no {prefix:?} in {lines:#?}"))
        };
        // ---- the board, as the station knows it
        let touch = caps.input.touch;
        assert_eq!(
            field("board "),
            if touch {
                "core2-v13"
            } else {
                "epaper-1in54-v2"
            },
            "{lines:#?}"
        );
        let mono = caps.screen.color == station::platform::ColorClass::Mono;
        let slow = caps.screen.refresh == station::platform::RefreshClass::Slow;
        assert_eq!(
            field("caps keys="),
            format!(
                "true mask={} touch={touch} speaker={} mic={} duplex={} mono={mono} slow={slow}",
                if touch { 7 } else { 3 },
                caps.audio.speaker,
                caps.audio.mic,
                caps.audio.full_duplex
            )
        );
        assert_eq!(
            field("caps sd="),
            format!(
                "{} battery={} vibration={} rtc={} imu={}",
                caps.sd, caps.battery, caps.vibration, caps.rtc, caps.imu
            )
        );
        // ---- the clock and the time zone
        let app_unix: u64 = field("unix ").parse().unwrap();
        assert!(
            (unix..=unix + 10).contains(&app_unix),
            "the station's time: {app_unix} against {unix}"
        );
        let (y, m, d, wd, hh, mm, _) = civil(app_unix + 150 * 60);
        assert_eq!(
            field("local "),
            format!("{y}-{m:02}-{d:02} {hh:02}:{mm:02} day {wd} offset 150"),
            "local time is UTC + 2:30"
        );
        assert_eq!(field("battery "), "Some((80, true))");
        assert_eq!(field("random "), "true");
        // ---- backlight: the app's wish within limits, and the setting again afterwards
        let lights = c.world.power.borrow().backlight_history[history..].to_vec();
        if caps.screen.backlight {
            assert_eq!(
                lights,
                [30, 10, light.unwrap()],
                "dimmed, not below 10 %, given back at the end"
            );
            assert_eq!(c.world.power.borrow().backlight, light);
        } else {
            assert!(lights.is_empty(), "no backlight to set: {lights:?}");
        }
        assert_eq!(buzzed, caps.vibration, "the motor ran for the time asked");
        assert!(!c.world.power.borrow().vibration);
        // ---- the microphone: half a second of the 1 kHz that is in the air
        let heard = field("heard ");
        let (samples, crossings) = heard.split_once(" samples, ").unwrap();
        let crossings: u32 = crossings.trim_end_matches(" crossings").parse().unwrap();
        assert_eq!(samples, "8000", "{heard}");
        // (a board with echo control hands out its recordings 8 ms late: the canceller's
        // residual suppressor works on the block before)
        let late_ms = if caps.duplex_calls() { 8 } else { 0 };
        assert!(
            (495 - 2 * late_ms..=501).contains(&crossings),
            "1 kHz for half a second: {heard}"
        );
        // the wake word's listener gave way to the app's one capture and listens again
        assert!(
            c.wait_until(3000, || c.world.mic.borrow().active).await,
            "listening for \"Hey Grok\" again"
        );
        c.world.mic.borrow_mut().queue.clear();
        let log = c.world.audio_log.borrow()[audio_from..].to_vec();
        assert_eq!(
            log,
            [
                AudioEvent::MicClose,
                AudioEvent::MicOpen(16_000),
                AudioEvent::MicClose,
                AudioEvent::MicOpen(16_000)
            ],
            "the listener's capture closed, one capture of the app, the listener's again"
        );
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn the_system_as_an_app_sees_it_board_clock_light_and_microphone() {
    the_system_as_an_app_sees_it(stationsim::boards::CORE2_V13);
}

#[test]
fn the_system_as_an_app_sees_it_on_paper() {
    the_system_as_an_app_sees_it(stationsim::boards::EPAPER_1IN54_V2);
}

// ------------------------------------------------------------------------------------------
// Many changes in a short time, and a change of the account

#[test]
fn quick_starts_stops_and_replacements_end_in_the_right_picture() {
    let caps = stationsim::boards::CORE2_V13;
    let lab = builder_lab(caps);
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "pic.rs", &pic_source("pic", false)).await;
        install(&lab, "picf.rs", &pic_source("picf", true)).await;
        install(&lab, "hog.rs", &hog_source("hog", true)).await;
        c.settle(5000).await;
        let mut home = c.glass();

        // ---- started and stopped as fast as the shell goes
        let out = lab
            .ok(
                "for i in 1 2 3 4 5 6; do run /apps/pic.wasm & sleep 0.1; stop pic; done 2>&1; \
                 sleep 0.5; stop pic 2>/dev/null; apps",
            )
            .await;
        assert!(out.contains("apps: 0 loaded"), "{out}");
        wait_no_foreground(c).await;
        expect_home(c, &mut home, "six quick runs").await;

        // ---- one over the other, windowed and fullscreen: the last one has the screen
        lab.ok(
            "run /apps/pic.wasm & run /apps/hog.wasm & run /apps/picf.wasm & sleep 0.3; \
                run /apps/hog.wasm & sleep 0.2; run /apps/pic.wasm & echo started",
        )
        .await;
        wait_foreground(c, "pic").await;
        wait_pic(c, app_area(&caps, false), "after a chain of replacements").await;
        let apps = lab.ok("apps").await;
        assert!(apps.starts_with("apps: 1 loaded"), "{apps}");
        expect_app(&lab, "pic", "running", "visible").await;
        // the bar is the windowed app's, although fullscreen ones came between
        let title = c.find_text("pic");
        assert!(title.iter().any(|r| r.bottom() <= 28), "{title:?}");

        // ---- replaced under a toast, stopped under the next one
        lab.ok("notify one; run /apps/picf.wasm & sleep 0.3; notify two; echo started")
            .await;
        wait_foreground(c, "picf").await;
        assert!(
            c.wait_until(10_000, || !c.sees("two")).await,
            "the toasts pass"
        );
        wait_pic(c, app_area(&caps, true), "after the toasts").await;
        lab.ok("notify three; stop picf; run /apps/pic.wasm & sleep 0.2; stop pic; echo done")
            .await;
        wait_no_foreground(c).await;
        assert!(
            c.wait_until(10_000, || !c.sees("three")).await,
            "the toast passes"
        );
        expect_home(c, &mut home, "the last stop").await;
        assert!(lab.ok("apps").await.starts_with("apps: 0 loaded"));
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn the_home_app_returns_after_a_sign_out_and_the_next_sign_in() {
    let caps = stationsim::boards::CORE2_V13;
    let lab = builder_lab(caps);
    let area = home_area(&caps, false);
    lab.go(async |c| {
        boot(&lab, c).await;
        install(&lab, "tick.rs", TICK).await;
        install(&lab, "pic.rs", &pic_source("pic", false)).await;
        lab.ok("home set /apps/tick.wasm").await;
        wait_home_app(c, Some("tick")).await;
        assert!(c.wait_until(8000, || shows_tick(&c.glass(), area)).await);

        // ---- the user signs out (Settings → Account) while the home screen is an app
        c.key(Key::C, 80).await;
        assert!(c.wait_log("ui: route Settings", 3000).await.is_some());
        assert!(c.scroll_to_text(T.set_account).await);
        c.settle(2000).await;
        assert!(c.tap_text(T.set_account).await);
        assert!(c.wait_text(T.set_sign_out, 5000).await);
        c.settle(2000).await;
        assert!(c.tap_text(T.set_sign_out).await);
        assert!(c.wait_text(T.set_sign_out_q, 5000).await);
        c.settle(2000).await;
        tap_last(c, T.set_sign_out).await;
        assert!(c.wait_log("cloud: signed out", 10_000).await.is_some());
        // the sign-in screen: nothing of the app on it
        c.settle(5000).await;
        assert!(!crop(&c.glass(), Rect::new(0, 0, 320, 240)).contains(&rgb565(0, 128, 0)));

        // ---- signed in again: the home screen is the app, as it was set
        lab.sign_in(c, false).await;
        lab.machine().await;
        wait_home_app(c, Some("tick")).await;
        assert!(
            c.wait_until(8000, || shows_tick(&c.glass(), area)).await,
            "the home app is back after the sign-in"
        );
        assert_eq!(lab.ok("home show").await.trim(), "/apps/tick.wasm");
        expect_app(&lab, "tick", "running", "visible").await;
        // and the bot can put an app in front of it again
        lab.ok("run /apps/pic.wasm & echo started").await;
        wait_foreground(c, "pic").await;
        wait_pic(
            c,
            app_area(&caps, false),
            "a foreground app after the sign-in",
        )
        .await;
        lab.ok("stop pic; home set default").await;
        wait_no_foreground(c).await;
        wait_home_app(c, None).await;
    })
    .unwrap();
    lab.no_violations();
}

#[test]
fn apps_see_the_board_descriptor() {
    use uimodel::Frontend;
    // (what an app on the Core2 sees is what it saw before the descriptor was derived)
    let core2 = stationsim::boards::CORE2_V13;
    let areas = ui_touch_rect::Ui::app_areas(&core2.screen_desc());
    assert_eq!(station::app_board(&core2, areas), appsvc::Board::CORE2_V13);
    let paper = stationsim::boards::EPAPER_1IN54_V2;
    let areas = <ui_epaper::Paper>::app_areas(&paper.screen_desc());
    assert_eq!(station::app_board(&paper, areas), appsvc::Board::EPAPER_1IN54_V2);
    // a board that is neither: its own numbers, not a preset's
    let mut caps = stationsim::boards::EPAPER_1IN54_V2;
    caps.id = "other";
    caps.input.touch = true;
    caps.audio.speaker = false;
    let other = station::app_board(&caps, ui_touch_rect::Ui::app_areas(&caps.screen_desc()));
    assert_eq!(other.name, "other");
    assert!(other.caps.touch && !other.caps.speaker && other.caps.speaker_max_hz == 0);
    assert_eq!(other.caps.keys, 3);
}

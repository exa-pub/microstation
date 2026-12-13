//! Every example app runs in the TestHost and must produce the expected picture, on the Core2
//! screen (320x240 colour), on the e-paper board (200x200 black/white, slow, keys only) and,
//! for a subset, on a portrait colour screen (240x320).
//!
//! Snapshots live in `tests/snapshots/`; `UPDATE_SNAPSHOTS=1 cargo test --features test-host
//! --test examples` rewrites them (then review the PNGs).
#![allow(clippy::field_reassign_with_default)]

mod common;

use apprt::testhost::{AudioEvent, TestHost};
use apprt::{Caps, ExitReason, Key};

const WEATHER_JSON: &[u8] = br#"{"latitude":52.52,"longitude":13.41,"current":{"time":"2026-12-09T12:30","temperature_2m":-3.5,"wind_speed_10m":12.3,"weather_code":71}}"#;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Screen {
    Core2,
    Epaper,
    Portrait,
}

impl Screen {
    fn host(self) -> TestHost {
        match self {
            Screen::Core2 => TestHost::new(),
            Screen::Epaper => TestHost::epaper(),
            Screen::Portrait => {
                let mut caps = Caps::CORE2_V13;
                caps.keys = 0;
                TestHost::with_screen(240, 320, caps, "test-portrait")
            }
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Screen::Core2 => "320x240",
            Screen::Epaper => "200x200-mono",
            Screen::Portrait => "240x320",
        }
    }
}

/// Runs an example for `frames` frames and compares the final picture.
fn check(name: &str, screen: Screen, frames: u64, prepare: impl FnOnce(&mut TestHost)) -> TestHost {
    let mut host = screen.host();
    let Some(wasm) = common::example(name) else {
        return host;
    };
    prepare(&mut host);
    let mut app = common::load(&wasm);
    let reason = host.run_frames(&mut app, frames);
    assert_eq!(
        reason,
        ExitReason::Killed,
        "{name} on {screen:?}: {}",
        host.log_text()
    );
    let snapshot = format!("{}-{}", name.replace('.', "-"), screen.tag());
    common::assert_snapshot(&snapshot, &host.fb);
    assert_eq!(app.stats().open_handles, 0);
    host
}

#[test]
fn clock_rs() {
    for screen in [Screen::Core2, Screen::Epaper, Screen::Portrait] {
        let host = check("clock.rs", screen, 5, |_| {});
        // One frame per second on LCDs; about one per minute on e-paper.
        if screen == Screen::Epaper {
            assert!(host.now_ms >= 120_000, "{}", host.now_ms);
        } else {
            assert!((4000..6000).contains(&host.now_ms), "{}", host.now_ms);
        }
    }
}

#[test]
fn clock_rs_without_wall_clock() {
    // Falls back to the uptime and says so.
    let mut host = TestHost::new();
    host.unix_base = None;
    let mut app = common::load(&common::example("clock.rs").unwrap());
    assert_eq!(host.run_frames(&mut app, 2), ExitReason::Killed);
    common::assert_snapshot("clock-rs-noclock-320x240", &host.fb);
}

#[test]
fn clock_c() {
    for screen in [Screen::Core2, Screen::Epaper, Screen::Portrait] {
        check("clock.c", screen, 3, |_| {});
    }
}

#[test]
fn plasma_rs() {
    for screen in [Screen::Core2, Screen::Epaper] {
        let host = check("plasma.rs", screen, 6, |_| {});
        // The whole screen is covered.
        if screen == Screen::Core2 {
            assert_eq!(host.fb.count_not(0), 320 * 240);
        }
    }
}

#[test]
fn stars_c() {
    for screen in [Screen::Core2, Screen::Epaper] {
        let host = check("stars.c", screen, 40, |h| h.tap(500, 50, 50));
        let lit = host.fb.count_not(0);
        assert!((20..2000).contains(&lit), "{lit} lit pixels");
    }
}

#[test]
fn paint_rs() {
    let script = |h: &mut TestHost| {
        let w = h.fb.width as i16;
        let cell = w / 7;
        h.drag(100, (30, 80), (w - 40, 200), 12); // white stroke
        h.tap(600, cell + cell / 2, 10); // pick red
        h.drag(800, (w - 40, 80), (30, 200), 12);
        h.tap(1400, 4 * cell + cell / 2, 10); // pick yellow
        h.drag(1600, (w / 2, 60), (w / 2, 220), 6);
    };
    for screen in [Screen::Core2, Screen::Portrait] {
        let host = check("paint.rs", screen, 70, script);
        assert!(host.fb.pixels.contains(&0xf800), "red stroke missing");
        assert!(host.fb.pixels.contains(&0xffe0), "yellow stroke missing");
    }
    // "CLR" wipes the canvas; key A does the same.
    let mut host = TestHost::new();
    let mut app = common::load(&common::example("paint.rs").unwrap());
    host.drag(100, (30, 80), (200, 200), 5);
    host.tap(400, 300, 10);
    host.run_frames(&mut app, 20);
    let bar = 240 / 8;
    let canvas = &host.fb.pixels[(bar as usize + 2) * 320..];
    assert!(canvas.iter().all(|&p| p == 0), "canvas not cleared");
}

#[test]
fn paint_rs_without_touch_explains_and_exits() {
    let mut host = TestHost::epaper();
    let mut app = common::load(&common::example("paint.rs").unwrap());
    host.key(500, Key::A);
    assert_eq!(host.run(&mut app), ExitReason::Exited(0));
    common::assert_snapshot("paint-rs-200x200-mono", &host.fb);
}

#[test]
fn weather_rs() {
    let route =
        |h: &mut TestHost| h.route("https://api.open-meteo.com/v1/forecast", 200, WEATHER_JSON);
    for screen in [Screen::Core2, Screen::Epaper, Screen::Portrait] {
        let host = check("weather.rs", screen, 2, route);
        assert_eq!(host.http_log.len(), 1);
        assert!(host.http_log[0].starts_with(
            "GET https://api.open-meteo.com/v1/forecast?latitude=52.52&longitude=13.41&current="
        ));
        assert_eq!(host.open_response_count(), 0);
    }
}

#[test]
fn weather_rs_takes_location_from_arg_and_survives_errors() {
    let mut host = TestHost::new();
    let mut app = common::load(&common::example("weather.rs").unwrap());
    app.set_arg("55.75,37.62,Москва");
    // No route: the request fails, the app shows the error and retries after 30 s.
    host.run_frames(&mut app, 4);
    assert_eq!(host.http_log.len(), 2);
    assert!(host.http_log[0].contains("latitude=55.75&longitude=37.62"));
    assert!(host.log_text().contains("request failed: NETWORK"));
    assert!((30_000..31_000).contains(&host.now_ms), "{}", host.now_ms);
    common::assert_snapshot("weather-rs-error-320x240", &host.fb);
}

#[test]
fn sound_rs() {
    let script = |h: &mut TestHost| {
        let w = h.fb.width as i16;
        h.tap(200, w / 16, 100); // first key: C
        h.tap(600, w * 11 / 16, 100); // sixth key: A
        h.events.push_back((
            900,
            apprt::Event::TouchDown {
                x: w * 5 / 16,
                y: 150,
            },
        ));
    };
    for screen in [Screen::Core2, Screen::Portrait] {
        let host = check("sound.rs", screen, 50, script);
        let tones: Vec<u32> = host
            .audio
            .iter()
            .filter_map(|e| match e {
                AudioEvent::Tone { freq_hz, .. } => Some(*freq_hz),
                _ => None,
            })
            .collect();
        assert_eq!(tones, [262, 440, 330]);
        assert!(matches!(
            host.audio[0],
            AudioEvent::Pcm {
                samples: 1600,
                rate_hz: 16000,
                ..
            }
        ));
    }
    // Keys work on a board without touch.
    let mut host = TestHost::epaper();
    let mut app = common::load(&common::example("sound.rs").unwrap());
    host.key(100, Key::B);
    host.run_frames(&mut app, 10);
    assert!(host.audio.contains(&AudioEvent::Tone {
        freq_hz: 330,
        ms: 250,
        volume: 60
    }));
    common::assert_snapshot("sound-rs-200x200-mono", &host.fb);
}

#[test]
fn every_example_is_covered_here() {
    let tested = [
        "clock.c",
        "clock.rs",
        "paint.rs",
        "plasma.rs",
        "sound.rs",
        "stars.c",
        "weather.rs",
    ];
    assert_eq!(buildsrv::testutil::example_names(), tested);
}

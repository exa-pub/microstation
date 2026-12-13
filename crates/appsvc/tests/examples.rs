//! Every SDK example runs through the manager and the real host on both board presets and
//! must produce the expected picture: the Core2 (320x240 colour, 20 fps pacing) and the
//! e-paper board (200x200 black/white, slow panel, keys only).
//!
//! Snapshots live in `tests/snapshots/`; `UPDATE_SNAPSHOTS=1 cargo test --test examples`
//! rewrites them (then look at the PNGs).

mod common;

use appsvc::testkit::{sleep_ms, time};
use appsvc::{AppEvent, AppService, Board, Slot};
use common::Rig;

const WEATHER_JSON: &[u8] = br#"{"latitude":52.52,"longitude":13.41,"current":{"time":"2026-12-09T12:30","temperature_2m":-3.5,"wind_speed_10m":12.3,"weather_code":71}}"#;

fn boards() -> [(Board, &'static str); 2] {
    [
        (Board::CORE2_V13, "320x240"),
        (Board::EPAPER_1IN54_V2, "200x200-mono"),
    ]
}

/// Installs an example as `/apps/<file>.wasm`, runs it in the foreground for `ms` of virtual
/// time while `script` plays, and compares the glass with the snapshot.
fn check(
    file: &str,
    board: Board,
    tag: &str,
    ms: u64,
    arg: &str,
    script: impl AsyncFnOnce(&Rig),
) -> Option<(Rig, String)> {
    let wasm = common::example(file)?;
    let rig = Rig::new(board);
    let path = format!("/apps/{}.wasm", file.replace('.', "-"));
    // (When `run` returns the service's task is gone and with it the apps: look before.)
    let (screen, proc) = rig.run(async {
        rig.world.write_file(&path, &wasm).await;
        rig.station.report();
        rig.svc.launch(&path, arg);
        let start = time::now_ms();
        script(&rig).await;
        let spent = time::now_ms() - start;
        sleep_ms(ms.saturating_sub(spent)).await;
        (rig.svc.screen(), rig.proc())
    });
    let snapshot = format!("{}-{tag}", file.replace('.', "-"));
    common::assert_snapshot(&snapshot, &rig.world.picture());
    // Nothing was drawn outside the surface the station granted, the app is still alive,
    // and nobody complained.
    assert_eq!(rig.world.screen.borrow().outside, 0, "{file} on {tag}");
    assert!(screen.is_some(), "{file} on {tag}: {proc}");
    assert!(
        rig.station.messages().is_empty(),
        "{:?}",
        rig.station.messages()
    );
    if board.caps.mono {
        let fb = rig.world.picture();
        assert!(fb.pixels.iter().all(|p| matches!(p, 0 | 0xffff)));
    }
    Some((rig, proc))
}

#[test]
fn clock_rs() {
    for (board, tag) in boards() {
        let Some((rig, _)) = check("clock.rs", board, tag, 4500, "", async |_| {}) else {
            return;
        };
        let presents = rig.world.screen.borrow().presents.len();
        if board.caps.slow_refresh {
            // One picture; the next one is due at the full minute.
            assert_eq!(presents, 1, "{:?}", rig.world.screen.borrow().presents);
        } else {
            // One per second (the second hand), not one per frame.
            assert!((4..=6).contains(&presents), "{presents}");
        }
        // Fullscreen: the first present covers the whole screen.
        assert_eq!(rig.world.screen.borrow().presents[0], rig.rect(true));
    }
}

#[test]
fn clock_c() {
    for (board, tag) in boards() {
        check("clock.c", board, tag, 2500, "", async |_| {});
    }
}

#[test]
fn plasma_rs() {
    for (board, tag) in boards() {
        let Some((rig, proc)) = check("plasma.rs", board, tag, 1250, "", async |_| {}) else {
            return;
        };
        let s = rig.world.screen.borrow();
        if board.caps.slow_refresh {
            // One update per second: at 0 s and at 1 s.
            assert_eq!(s.presents.len(), 2, "{:?}", s.presents);
        } else {
            // 20 frames per second, no more: 25 in 1.25 s.
            assert!(
                (25..=27).contains(&s.presents.len()),
                "{}",
                s.presents.len()
            );
            assert!(proc.contains("frames 26 "), "{proc}");
            // The CPU share model: 320k fuel per frame at 20 fps is about 45 % of a core.
            assert!(proc.contains("cpu 44."), "{proc}");
            assert_eq!(s.fb.count_not(0), 320 * 240);
        }
    }
}

#[test]
fn stars_c() {
    for (board, tag) in boards() {
        let Some((rig, _)) = check("stars.c", board, tag, 2000, "", async |rig: &Rig| {
            sleep_ms(500).await;
            rig.tap(rig.rect(true), 50, 50).await;
            rig.key(uimodel::Key::A).await;
        }) else {
            return;
        };
        let lit = rig.world.picture().count_not(0);
        assert!((5..3000).contains(&lit), "{lit} lit pixels");
    }
}

#[test]
fn paint_rs() {
    // Colour touch screen: strokes in three colours.
    let (rig, _) = check(
        "paint.rs",
        Board::CORE2_V13,
        "320x240",
        3000,
        "",
        async |rig: &Rig| {
            let r = rig.rect(false);
            let w = r.w;
            let cell = w / 7;
            sleep_ms(100).await;
            rig.drag(r, (30, 80), (w - 40, 190), 12).await;
            rig.tap(r, cell + cell / 2, 10).await; // red
            rig.drag(r, (w - 40, 80), (30, 190), 12).await;
            rig.tap(r, 4 * cell + cell / 2, 10).await; // yellow
            rig.drag(r, (w / 2, 60), (w / 2, 200), 6).await;
        },
    )
    .unwrap();
    let fb = rig.world.picture();
    assert!(fb.pixels.contains(&0xf800), "red stroke missing");
    assert!(fb.pixels.contains(&0xffe0), "yellow stroke missing");
    // Windowed: the status bar area above the app was never touched.
    let body = rig.rect(false);
    assert!(body.y > 0);
    assert!(fb.pixels[..(body.y * 320) as usize].iter().all(|&p| p == 0));
    // No touch on the e-paper board: the app says so.
    check(
        "paint.rs",
        Board::EPAPER_1IN54_V2,
        "200x200-mono",
        3000,
        "",
        async |_| {},
    );
}

#[test]
fn weather_rs() {
    for (board, tag) in boards() {
        let wasm = common::example("weather.rs").unwrap();
        let rig = Rig::new(board);
        rig.world
            .route("https://api.open-meteo.com/", 200, WEATHER_JSON);
        rig.run(async {
            rig.world.write_file("/apps/weather.wasm", &wasm).await;
            rig.station.report();
            rig.svc.launch("/apps/weather.wasm", "55.75,37.62,Москва");
            sleep_ms(8000).await;
        });
        common::assert_snapshot(&format!("weather-rs-{tag}"), &rig.world.picture());
        let log = rig.world.http.borrow().log.clone();
        assert_eq!(log.len(), 1, "{log:?}");
        assert!(log[0].starts_with(
            "GET https://api.open-meteo.com/v1/forecast?latitude=55.75&longitude=37.62"
        ));
        assert_eq!(rig.world.http.borrow().open, 0, "response left open");
        assert_eq!(rig.world.screen.borrow().outside, 0);
    }
    // No network: the widget shows the error and tries again later.
    let wasm = common::example("weather.rs").unwrap();
    let rig = Rig::new(Board::CORE2_V13);
    let proc = rig.run(async {
        rig.world.write_file("/apps/weather.wasm", &wasm).await;
        rig.station.report();
        rig.svc.launch("/apps/weather.wasm", "");
        sleep_ms(40_000).await;
        rig.proc()
    });
    common::assert_snapshot("weather-rs-error-320x240", &rig.world.picture());
    assert_eq!(rig.world.http.borrow().log.len(), 2);
    assert!(proc.contains("weather: request failed: NETWORK"), "{proc}");
}

#[test]
fn sound_rs() {
    for (board, tag) in boards() {
        let Some((rig, _)) = check("sound.rs", board, tag, 3000, "", async |rig: &Rig| {
            let r = rig.rect(false);
            sleep_ms(500).await;
            if board.caps.touch {
                // The fourth key of the piano.
                let x = r.w * 7 / 16;
                rig.svc.touch(
                    uimodel::TouchPhase::Down,
                    (r.x + x) as i16,
                    (r.y + 100) as i16,
                );
            } else {
                rig.svc.key(uimodel::Key::B, true);
            }
            sleep_ms(1000).await;
        }) else {
            return;
        };
        let audio = rig.world.audio.borrow();
        // The start-up chirp (0.1 s of 16 kHz PCM) and one 250 ms note, in two leases, both
        // given back.
        assert_eq!(audio.streams.len(), 2, "{:?}", audio.streams);
        assert_eq!(audio.streams[0].0, 16_000);
        assert!(
            (1590..=1600).contains(&audio.streams[0].1),
            "{:?}",
            audio.streams
        );
        assert_eq!(audio.streams[1], (16_000, 4000));
        assert!(!audio.speaker_open);
        // The note is a sine of the right pitch: count zero crossings in its 250 ms.
        let note = &audio.played[audio.played.len() - 4000..];
        let crossings = note.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
        let want = if board.caps.touch { 349 } else { 330 } / 4;
        assert!(
            (want - 2..=want + 2).contains(&crossings),
            "{crossings} vs {want}"
        );
    }
}

#[test]
fn clock_as_the_home_app() {
    for (board, tag) in boards() {
        let wasm = common::example("clock.rs").unwrap();
        let rig = Rig::new(board);
        let (screen, proc) = rig.run(async {
            rig.world.write_file("/apps/clock.wasm", &wasm).await;
            rig.station.report();
            rig.svc.home_set("/apps/clock.wasm").await.unwrap();
            sleep_ms(2500).await;
            (rig.svc.screen().unwrap(), rig.proc())
        });
        // It is on the glass, as the home app.
        assert_eq!((screen.name.as_str(), screen.slot), ("clock", Slot::Home));
        assert!(screen.fullscreen);
        assert!(rig.world.picture().count_not(0) > 1000, "{tag}");
        assert!(matches!(
            rig.station.events.borrow().first(),
            Some(AppEvent::Screen(Some(app))) if app.name == "clock"
        ));
        assert!(proc.contains("clock home running visible"), "{proc}");
    }
}

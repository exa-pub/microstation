//! Memory: what a running app costs by allocation class, admission control against the
//! budgets, and stability over many load cycles and a million frames. A counting allocator
//! (per thread, so tests can run in parallel) stands in for the device's size-routing one:
//! blocks below 256 bytes are "internal", everything else "external" (PSRAM).
//!
//! `cargo test --test memory -- --nocapture` prints the table of the status document.

mod common;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use appsvc::testkit::{sleep_ms, Capture};
use appsvc::{AppService, Board, Budget, Config};
use common::Rig;

/// The size from which the device's allocator uses external RAM (docs/architecture.md).
const EXTERNAL_FROM: usize = 256;

std::thread_local! {
    static SMALL: Cell<isize> = const { Cell::new(0) };
    static LARGE: Cell<isize> = const { Cell::new(0) };
    static PEAK: Cell<isize> = const { Cell::new(0) };
}

struct Counting;

fn count(size: usize, sign: isize) {
    let class = if size < EXTERNAL_FROM { &SMALL } else { &LARGE };
    let _ = class.try_with(|c| c.set(c.get() + sign * size as isize));
    let total = SMALL.try_with(Cell::get).unwrap_or(0) + LARGE.try_with(Cell::get).unwrap_or(0);
    let _ = PEAK.try_with(|p| p.set(p.get().max(total)));
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(layout.size(), 1);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        count(layout.size(), -1);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(layout.size(), -1);
        count(new_size, 1);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

fn small() -> isize {
    SMALL.with(Cell::get)
}

fn large() -> isize {
    LARGE.with(Cell::get)
}

fn heap_used() -> usize {
    (small() + large()).max(0) as usize
}

fn config() -> Config {
    Config {
        heap_used: Some(heap_used),
        ..Config::default()
    }
}

/// `(heap, linear, screen)` in KB as `/proc/apps` reports them for `name`.
fn reported(rig: &Rig, name: &str) -> (usize, usize, usize) {
    let proc = rig.proc();
    let line = proc
        .lines()
        .find(|l| l.starts_with(&format!("{name} ")))
        .unwrap_or_else(|| panic!("{name} not in {proc}"));
    assert!(!line.contains("(est.)"), "{line}");
    let num = |after: &str| -> usize {
        let at = line.find(after).unwrap() + after.len();
        line[at..]
            .split('K')
            .next()
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    (num("mem "), num("code + "), num("memory + "))
}

#[test]
fn ram_per_running_example() {
    println!("| App | Board | wasm | internal class (<256 B) | external class | of which: engine + code / linear memory / screen buffer | load peak above that |");
    println!("|---|---|---|---|---|---|---|");
    for (board, tag) in [
        (Board::CORE2_V13, "Core2 320x240"),
        (Board::EPAPER_1IN54_V2, "e-paper 200x200"),
    ] {
        for file in [
            "clock.rs",
            "clock.c",
            "plasma.rs",
            "stars.c",
            "paint.rs",
            "sound.rs",
            "weather.rs",
        ] {
            let Some(wasm) = common::example(file) else {
                continue;
            };
            let rig = Rig::with(board, config());
            rig.world.route(
                "https://api.open-meteo.com/",
                200,
                br#"{"current":{"temperature_2m":-3.5,"wind_speed_10m":12.3,"weather_code":71}}"#,
            );
            let name = file.split('.').next().unwrap();
            let path = format!("/apps/{}.wasm", file.replace('.', "-"));
            let (int, ext, peak, rep) = rig.run(async {
                rig.world.write_file(&path, &wasm).await;
                rig.station.report();
                sleep_ms(100).await;
                let (s0, l0) = (small(), large());
                PEAK.with(|p| p.set(s0 + l0));
                rig.svc.launch(&path, "");
                sleep_ms(3000).await;
                let (int, ext) = (small() - s0, large() - l0);
                let peak = PEAK.with(Cell::get) - (s0 + l0) - (int + ext);
                let shown = rig.svc.screen().unwrap().name;
                assert!(shown.starts_with(name), "{shown}");
                (int, ext, peak, reported(&rig, &shown))
            });
            println!(
                "| `{file}` | {tag} | {:.1} KB | {:.1} KB | {:.1} KB | {} / {} / {} KB | {:.1} KB |",
                wasm.len() as f64 / 1024.0,
                int as f64 / 1024.0,
                ext as f64 / 1024.0,
                rep.0,
                rep.1,
                rep.2,
                peak as f64 / 1024.0,
            );
            // The small-block share is what lands in internal RAM: a few KB per app.
            assert!((1000..8 * 1024).contains(&int), "{file}: {int} B internal");
            assert!(
                (40 * 1024..400 * 1024).contains(&ext),
                "{file}: {ext} B external"
            );
            // What `/proc/apps` says is what the allocator saw, within the service's own
            // bookkeeping (log ring, queues: under 8 KB).
            let told = (rep.0 + rep.1 + rep.2) as isize * 1024;
            let seen = int + ext;
            assert!(
                (seen - told).abs() < 12 * 1024,
                "{file}: told {told}, seen {seen}"
            );
            // The model the admission control uses for the internal share is on the safe side.
            let model = 2048 + rep.0 as isize * 1024 / 16;
            assert!(model + 1024 >= int, "{file}: model {model} < {int}");
        }
    }
}

#[test]
fn load_and_stop_cycles_do_not_leak() {
    let rig = Rig::with(Board::CORE2_V13, config());
    let cycle = async |arg: &str| {
        let mut out = Capture::default();
        let args = [arg.to_string()];
        let run = rig.svc.app_run("/apps/probe.wasm", &args, &mut out);
        let stop = async {
            sleep_ms(400).await;
            let _ = rig.svc.app_stop("probe").await;
        };
        embassy_futures::join::join(run, stop).await.0.unwrap()
    };
    let settle = || {
        // The test's own books are not the service's memory.
        let mut events = rig.station.events.borrow_mut();
        events.clear();
        events.shrink_to_fit();
        let mut screen = rig.world.screen.borrow_mut();
        screen.presents.clear();
        screen.presents.shrink_to_fit();
        let mut audio = rig.world.audio.borrow_mut();
        audio.streams.clear();
        audio.streams.shrink_to_fit();
        audio.played.clear();
        audio.played.shrink_to_fit();
        audio.mic_streams.clear();
        audio.mic_streams.shrink_to_fit();
    };
    rig.run(async {
        let wasm = common::probe();
        rig.world.write_file("/apps/probe.wasm", &wasm).await;
        drop(wasm);
        rig.station.report();
        let modes = [
            "ticker",
            "hold-speaker",
            "block-fs",
            "input",
            "block-record",
            "hello",
            "panic",
        ];
        for mode in modes {
            cycle(mode).await;
        }
        sleep_ms(100).await;
        settle();
        let (s0, l0) = (small(), large());
        for round in 0..30 {
            for mode in modes {
                let code = cycle(mode).await;
                assert!(matches!(code, 0 | 134 | 137), "{mode}: {code}");
            }
            if round == 0 {
                // Files the apps keep (block-fs) reach their final size in the first round.
            }
        }
        sleep_ms(100).await;
        settle();
        let (ds, dl) = (small() - s0, large() - l0);
        // 210 runs later: not a byte more (the history and the event queue are bounded).
        assert!(ds.abs() < 512, "small blocks grew by {ds} bytes");
        assert!(dl.abs() < 4096, "large blocks grew by {dl} bytes");
        assert!(rig.proc().contains("apps: 0 loaded"));
    });
}

#[test]
fn a_million_frames() {
    let rig = Rig::with(Board::CORE2_V13, config());
    let started = std::time::Instant::now();
    rig.run(async {
        let wasm = common::probe();
        rig.world.write_file("/apps/probe.wasm", &wasm).await;
        drop(wasm);
        rig.station.report();
        let mut out = Capture::default();
        // Warm up, then measure around the long run.
        rig.svc
            .app_run("/apps/probe.wasm", &["frames:100".to_string()], &mut out)
            .await
            .unwrap();
        sleep_ms(100).await;
        rig.station.events.borrow_mut().clear();
        rig.world.screen.borrow_mut().presents = Vec::new();
        let (s0, l0) = (small(), large());
        let t0 = appsvc::testkit::time::now_ms();

        let mut out = Capture::default();
        let args = ["frames:1000000".to_string()];
        let run = rig.svc.app_run("/apps/probe.wasm", &args, &mut out);
        // Sample the heap while it runs: flat from the first sample to the last.
        let watch = async {
            let mut samples = Vec::with_capacity(64);
            for _ in 0..50 {
                sleep_ms(990_000).await;
                rig.world.screen.borrow_mut().presents.clear();
                samples.push((small(), large()));
            }
            samples
        };
        let (code, samples) = embassy_futures::join::join(run, watch).await;
        assert_eq!(code, Ok(0));
        assert_eq!(out.text(), "frames done 1000000\n");
        // 20 frames per second of virtual time: 50 000 s.
        let took = appsvc::testkit::time::now_ms() - t0;
        assert!((49_999_000..=50_100_000).contains(&took), "{took} ms");
        assert_eq!(samples.len(), 50);
        // `presents` is the test's own book (cleared before each sample, so at the same
        // capacity every time): the app's memory does not move at all.
        assert!(samples.iter().all(|s| *s == samples[0]), "{samples:?}");
        sleep_ms(100).await;
        rig.station.events.borrow_mut().clear();
        rig.world.screen.borrow_mut().presents = Vec::new();
        let (ds, dl) = (small() - s0, large() - l0);
        // (The service's bounded event queue and history may have reached their full size.)
        assert!(
            ds.abs() < 512 && dl.abs() <= 2048,
            "leaked {ds} + {dl} bytes"
        );
        let proc = rig.proc();
        assert!(proc.contains("1000000 frames"), "{proc}");
    });
    println!(
        "a million frames (draw, copy, present, pace): {:.1} s on this host = {:.2} us per frame",
        started.elapsed().as_secs_f64(),
        started.elapsed().as_secs_f64()
    );
}

#[test]
fn frame_times_on_the_host() {
    println!("| App | Board | frames | host time per frame (load included) | fuel per frame | pixels copied per frame | panel updates |");
    println!("|---|---|---|---|---|---|---|");
    for (board, tag) in [(Board::CORE2_V13, "Core2"), (Board::EPAPER_1IN54_V2, "e-paper")] {
        for (file, secs) in [
            ("clock.rs", 60),
            ("clock.c", 60),
            ("plasma.rs", 10),
            ("stars.c", 30),
            ("weather.rs", 1200),
            ("sound.rs", 60),
            ("paint.rs", 30),
        ] {
            let Some(wasm) = common::example(file) else {
                continue;
            };
            let rig = Rig::with(board, config());
            rig.world.route(
                "https://api.open-meteo.com/",
                200,
                br#"{"current":{"temperature_2m":-3.5,"wind_speed_10m":12.3,"weather_code":71}}"#,
            );
            let path = format!("/apps/{}.wasm", file.replace('.', "-"));
            let started = std::time::Instant::now();
            let (frames, fuel) = rig.run(async {
                rig.world.write_file(&path, &wasm).await;
                rig.station.report();
                rig.svc.launch(&path, "");
                sleep_ms(secs * 1000).await;
                let proc = rig.proc();
                let line = proc.lines().nth(1).unwrap_or("").to_string();
                let num = |after: &str| -> u64 {
                    line.find(after).map_or(0, |at| {
                        line[at + after.len()..]
                            .split(' ')
                            .next()
                            .unwrap()
                            .parse()
                            .unwrap()
                    })
                };
                (num("frames "), num("fuel "))
            });
            if frames == 0 {
                // The app ended by itself (paint without a touch screen).
                continue;
            }
            let host = started.elapsed();
            let s = rig.world.screen.borrow();
            let frames = frames.max(1);
            println!(
                "| `{file}` | {tag} | {frames} in {secs} s | {:.1} us | {} | {} | {} |",
                host.as_secs_f64() * 1e6 / frames as f64,
                fuel / frames,
                s.written / frames,
                s.presents.len(),
            );
        }
    }
}

#[test]
fn two_apps_fit_until_the_budget_says_no() {
    // Budget for the home app and one small foreground app, not more.
    let mut cfg = config();
    cfg.budget = Budget {
        external_bytes: 800 * 1024,
        ..Budget::default()
    };
    let rig = Rig::with(Board::CORE2_V13, cfg);
    rig.run(async {
        rig.world
            .write_file(
                "/apps/home.wasm",
                &common::probe_as("ticker", "home", false),
            )
            .await;
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.station.report();
        rig.svc.home_set("/apps/home.wasm").await.unwrap();
        sleep_ms(1000).await;
        rig.svc.launch("/apps/probe.wasm", "ticker");
        sleep_ms(1000).await;
        // Both loaded: about 345 KB each (96 KiB of memory, a 134 KB screen buffer, code).
        let proc = rig.proc();
        assert!(proc.contains("apps: 2 loaded"), "{proc}");
        assert!(proc.contains("home home paused hidden"), "{proc}");
        let (h, l, s) = reported(&rig, "probe");
        assert!((90..=200).contains(&h) && l == 96 && s == 134, "{proc}");
        // A third one replaces the foreground app; the budget is the same as before.
        rig.svc.launch("/apps/probe.wasm", "once");
        sleep_ms(1000).await;
        let proc = rig.proc();
        assert!(proc.contains("apps: 2 loaded"), "{proc}");
        assert!(
            proc.contains("ended: probe: stopped: another app was started"),
            "{proc}"
        );
    });
}

#[test]
fn the_home_app_makes_room_for_the_foreground_app_and_returns() {
    let mut cfg = config();
    cfg.budget = Budget {
        external_bytes: 400 * 1024,
        ..Budget::default()
    };
    let rig = Rig::with(Board::CORE2_V13, cfg);
    rig.run(async {
        rig.world
            .write_file(
                "/apps/home.wasm",
                &common::probe_as("ticker", "home", false),
            )
            .await;
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.station.report();
        rig.svc.home_set("/apps/home.wasm").await.unwrap();
        sleep_ms(1000).await;
        assert!(rig.proc().contains("home home running visible"));

        // Only one of them fits: the foreground app wins, the home app is unloaded.
        let mut out = Capture::default();
        let args = ["frames:40".to_string()];
        let run = rig.svc.app_run("/apps/probe.wasm", &args, &mut out);
        let look = async {
            sleep_ms(1000).await;
            let proc = rig.proc();
            assert!(proc.contains("apps: 1 loaded"), "{proc}");
            assert!(proc.contains("probe fg running visible"), "{proc}");
            assert!(
                proc.contains("ended: home: unloaded to make room for the foreground app"),
                "{proc}"
            );
            assert!(
                proc.contains(
                    "home: /apps/home.wasm (not loaded: starts when the home screen shows)"
                ),
                "{proc}"
            );
        };
        let (code, ()) = embassy_futures::join::join(run, look).await;
        assert_eq!(code, Ok(0));
        // When the foreground app is gone the home app loads again.
        sleep_ms(1000).await;
        let proc = rig.proc();
        assert!(proc.contains("home home running visible"), "{proc}");
    });
    // Nobody was told about a crash: making room is not an error.
    assert!(rig
        .station
        .events
        .borrow()
        .iter()
        .all(|e| !matches!(e, appsvc::AppEvent::HomeFallback { .. })));
}

#[test]
fn admission_refuses_with_a_message_that_says_what_to_change() {
    // Too large for the budget even alone.
    let mut cfg = config();
    cfg.budget = Budget {
        external_bytes: 200 * 1024,
        ..Budget::default()
    };
    let rig = Rig::with(Board::CORE2_V13, cfg);
    rig.run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.station.report();
        let mut out = Capture::default();
        let err = rig
            .svc
            .app_run("/apps/probe.wasm", &["hello".to_string()], &mut out)
            .await
            .unwrap_err()
            .0;
        assert!(
            err.starts_with("not enough memory for `probe`: it needs about "),
            "{err}"
        );
        assert!(
            err.contains("96 KB app memory, 134 KB screen buffer"),
            "{err}"
        );
        assert!(
            err.contains("apps may use 200 KB / 24 KB together"),
            "{err}"
        );
        assert!(
            err.ends_with("Use a smaller `//@ mem=` or stop the other app."),
            "{err}"
        );
        let err = rig.svc.home_set("/apps/probe.wasm").await.unwrap_err().0;
        assert!(err.starts_with("`probe` needs about "), "{err}");
        assert!(
            err.ends_with(" KB of external RAM, more than the 200 KB apps may use"),
            "{err}"
        );
        assert!(rig.proc().contains("apps: 0 loaded"));
    });

    // The budget would allow it, the heap right now does not (free memory below the reserve).
    let rig = Rig::with(Board::CORE2_V13, config());
    rig.world.sys.mem_free.set(Some(appsvc::platform::MemFree {
        internal: 12 * 1024,
        external: 3 << 20,
    }));
    rig.run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.station.report();
        let mut out = Capture::default();
        let err = rig
            .svc
            .app_run("/apps/probe.wasm", &["hello".to_string()], &mut out)
            .await
            .unwrap_err()
            .0;
        assert!(
            err.contains("free now: 3072 KB external, 12 KB internal (reserves 256 KB / 16 KB)"),
            "{err}"
        );
        // With enough free memory it starts.
        rig.world.sys.mem_free.set(Some(appsvc::platform::MemFree {
            internal: 60 * 1024,
            external: 3 << 20,
        }));
        let code = rig
            .svc
            .app_run("/apps/probe.wasm", &["hello".to_string()], &mut out)
            .await;
        assert_eq!(code, Ok(0));
    });

    // A module that asks for more memory than the device allows is refused by the limits.
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        let src = std::fs::read_to_string(common::tests_dir().join("guests/probe.rs")).unwrap();
        let big = common::build(&src.replace("//@ mem=96k stack=8k", "//@ mem=1024k stack=8k"));
        rig.world.write_file("/apps/big.wasm", &big).await;
        rig.station.report();
        let mut out = Capture::default();
        // 1 MiB of memory + code + screen is within the default budget (1536 KB): it runs.
        let code = rig
            .svc
            .app_run("/apps/big.wasm", &["hello".to_string()], &mut out)
            .await;
        assert_eq!(code, Ok(0));
        // Next to a home app of the same size it does not fit: the home app gives way.
        let big_home = common::build(
            &src.replace("//@ mem=96k stack=8k", "//@ mem=1024k stack=8k")
                .replace("const MODE: &str = \"\";", "const MODE: &str = \"ticker\";"),
        );
        rig.world.write_file("/apps/home.wasm", &big_home).await;
        rig.svc.home_set("/apps/home.wasm").await.unwrap();
        sleep_ms(500).await;
        assert!(
            rig.proc().contains("probe home running visible"),
            "{}",
            rig.proc()
        );
        let code = rig
            .svc
            .app_run("/apps/big.wasm", &["hello".to_string()], &mut out)
            .await;
        assert_eq!(code, Ok(0));
        assert!(rig
            .proc()
            .contains("unloaded to make room for the foreground app"));
    });
}

//! Misbehaving apps are contained and reported: whatever an app does, the service keeps
//! running, says why the app ended, takes back what it held, and the home screen falls back
//! to the built-in clock.

mod common;

use appsvc::testkit::{sleep_ms, time, Capture};
use appsvc::{AppEvent, AppService, Board, Config, Slot};
use common::Rig;

/// Runs the probe guest (or one of the runtime's guests) in the foreground to its end.
fn run(rig: &Rig, wasm: &[u8], arg: &str) -> (i32, String) {
    rig.run(async {
        rig.world.write_file("/apps/probe.wasm", wasm).await;
        rig.station.report();
        let mut out = Capture::default();
        let code = rig
            .svc
            .app_run("/apps/probe.wasm", &[arg.to_string()], &mut out)
            .await
            .unwrap();
        // The service is alive and well afterwards: something else runs.
        rig.world
            .write_file("/apps/after.wasm", &common::probe())
            .await;
        let mut after = Capture::default();
        let ok = rig
            .svc
            .app_run("/apps/after.wasm", &["hello:after".to_string()], &mut after)
            .await;
        assert_eq!((ok, after.text().as_str()), (Ok(0), "hello after\n"));
        (code, out.text())
    })
}

fn leaks(rig: &Rig) -> (usize, bool, bool, usize) {
    let audio = rig.world.audio.borrow();
    (
        rig.world.http.borrow().open,
        audio.speaker_open,
        audio.mic_open,
        rig.world.root.open_handles(),
    )
}

#[test]
fn infinite_loop() {
    let rig = Rig::new(Board::CORE2_V13);
    let t0 = time::now_ms();
    let (code, out) = run(&rig, &common::probe(), "spin");
    assert_eq!(code, 124);
    assert_eq!(
        out,
        "[probe: killed by the watchdog: the app computed for too long without calling frame(), sleep_ms() or wait_event()]\n"
    );
    // 20 M fuel in bursts of 400k with 10 ms rests: the UI got the CPU 50 times meanwhile.
    let took = rig.run(async { time::now_ms() }) - t0;
    assert!((450..=600).contains(&took), "{took} ms");
    let proc = rig.proc();
    assert!(
        proc.contains("last error: probe: killed by the watchdog"),
        "{proc}"
    );
    assert!(rig.station.events.borrow().iter().any(|e| matches!(
        e,
        AppEvent::Exited { name, ok: false, slot: Slot::Foreground, message }
            if name == "probe" && message.starts_with("probe: killed by the watchdog")
    )));
}

#[test]
fn memory_bomb_recursion_wild_pointers_and_panics() {
    let misc = common::guest_from_apprt("misc.rs");
    let cases = [
        ("membomb", 134, "[misc: aborted: "),
        ("recurse", 139, "[misc: trap: memory access out of bounds"),
        ("wild", 139, "[misc: trap: memory access out of bounds"),
        (
            "badptr",
            139,
            "[misc: fault: bad buffer passed to `log`: ptr 0xff0000 + len 16 is outside the app's memory (32768 bytes)]",
        ),
        ("panic", 134, "[misc: aborted: panic at app.rs:"),
        ("exit7", 7, "[misc: exited with code 7]"),
    ];
    for (arg, want_code, want_line) in cases {
        let rig = Rig::new(Board::CORE2_V13);
        let (code, out) = run(&rig, &misc, arg);
        assert_eq!(code, want_code, "{arg}: {out}");
        let last = out.lines().last().unwrap_or("");
        assert!(last.starts_with(want_line), "{arg}: {out}");
        assert_eq!(leaks(&rig), (0, false, false, 0), "{arg}");
        assert!(rig.proc().contains("last error: misc: "), "{arg}");
    }
}

#[test]
fn file_quota_abuse() {
    let mut cfg = Config::default();
    cfg.policy.app_dir_quota = 100 * 1024;
    let rig = Rig::with(Board::CORE2_V13, cfg);
    let (code, out) = run(&rig, &common::probe(), "fill");
    assert_eq!(code, 0, "{out}");
    let mut lines = out.lines();
    // The settings store takes 64 keys and no more.
    assert_eq!(lines.next(), Some("fill: 64 keys"));
    let line = lines.next().unwrap();
    let bytes: usize = line.split(' ').nth(1).unwrap().parse().unwrap();
    assert!((80_000..=100 * 1024).contains(&bytes), "{line}");
    assert!(line.ends_with("then NO_SPACE"), "{line}");
    // What is on the "flash" is within the quota (next to the two modules the test put
    // there), and nothing is left open.
    let used = rig.world.root.used_bytes();
    let modules = 2 * common::probe().len();
    assert!(
        used <= modules + 110 * 1024,
        "{used} with {modules} of modules"
    );
    assert_eq!(rig.world.root.open_handles(), 0);
    // A second run rewrites its file (truncating gives the space back) but the directory
    // does not grow.
    let (_, out) = run(&rig, &common::probe(), "fill");
    assert!(out.contains("then NO_SPACE"), "{out}");
    let again = rig.world.root.used_bytes();
    assert!(again <= modules + 110 * 1024, "{again}");

    // `/tmp`: a per-run allowance.
    let rig = Rig::new(Board::CORE2_V13);
    let (code, out) = run(&rig, &common::probe(), "tmpfill");
    assert_eq!(
        (code, out.as_str()),
        (0, "tmpfill: 262144 bytes, then LIMIT\n")
    );

    // The runtime's own cap per run (1 MiB) holds when the directory quota is larger.
    let mut cfg = Config::default();
    cfg.policy.app_dir_quota = 3 << 20;
    cfg.policy.kv_max_keys = 5;
    let rig = Rig::with(Board::CORE2_V13, cfg);
    let (code, out) = run(&rig, &common::probe(), "fill");
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "fill: 5 keys\nfill: 1048576 bytes in 5 files, then LIMIT\n"
    );
}

#[test]
fn the_tree_as_an_app_sees_it() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file("/home/notes.txt", b"from the bot")
            .await;
        rig.world.write_file("/apps/other/secret.txt", b"x").await;
    });
    let (code, out) = run(&rig, &common::probe(), "paths");
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "write own: ok\n\
         write /tmp: ok\n\
         write /home: DENIED\n\
         write other app: DENIED\n\
         write own by full path: ok\n\
         remove /home file: DENIED\n\
         mkdir /sd: DENIED\n\
         rename own to tmp: INVAL\n\
         rename in own: ok\n\
         read /home: from the bot\n\
         read dev: NOT_FOUND\n\
         list own: notes/\n\
         list /apps: other/ probe.wasm probe/\n\
         runs 1\n"
    );
    rig.run(async {
        assert_eq!(
            rig.world
                .read_file("/apps/probe/notes/c.txt")
                .await
                .unwrap(),
            b"own"
        );
        assert_eq!(
            rig.world
                .read_file("/apps/probe/notes/b.txt")
                .await
                .unwrap(),
            b"own"
        );
        assert_eq!(rig.world.read_file("/tmp/probe.txt").await.unwrap(), b"tmp");
        assert!(rig.world.read_file("/home/x.txt").await.is_none());
        assert_eq!(
            rig.world.read_file("/apps/probe/kv/runs").await.unwrap(),
            b"1"
        );
        assert!(rig
            .world
            .read_file("/apps/probe/kv/%d0%ba%d0%bb%d1%8e%d1%87%20%2f%20key")
            .await
            .is_some());
    });
    // Settings survive the run.
    let (_, out) = run(&rig, &common::probe(), "paths");
    assert!(out.ends_with("runs 2\n"), "{out}");
}

#[test]
fn http_flood() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.world.route("https://flood.test/", 200, b"ok");
    let (code, out) = run(&rig, &common::probe(), "flood");
    assert_eq!(code, 0);
    assert_eq!(
        out,
        "[http: too many requests (a burst of a few, then about one per second): this one and the next fail with LIMIT until the app slows down]\n\
         flood: 10 ok, 290 limited, 0 failed\n"
    );
    assert_eq!(rig.world.http.borrow().log.len(), 10);
    assert_eq!(rig.world.http.borrow().open, 0);
}

#[test]
fn an_app_cannot_hold_the_speaker() {
    for board in [Board::CORE2_V13, Board::EPAPER_1IN54_V2] {
        let rig = Rig::new(board);
        let out = Capture::default();
        rig.run(async {
            rig.world
                .write_file("/apps/probe.wasm", &common::probe())
                .await;
            rig.station.report();
            let mut sink = out.clone();
            let args = ["hold-speaker".to_string()];
            let app = rig.svc.app_run("/apps/probe.wasm", &args, &mut sink);
            let script = async {
                sleep_ms(3000).await;
                assert!(rig.world.audio.borrow().speaker_open);
                // The system needs audio (a call begins): the lease is gone within a chunk.
                rig.svc.set_audio_enabled(false);
                sleep_ms(20).await;
                assert!(!rig.world.audio.borrow().speaker_open);
                let streams = rig.world.audio.borrow().streams.len();
                sleep_ms(5000).await;
                // The app keeps asking; nothing is opened while audio is revoked.
                assert_eq!(rig.world.audio.borrow().streams.len(), streams);
                assert!(!rig.world.audio.borrow().speaker_open);
                rig.svc.set_audio_enabled(true);
                sleep_ms(1000).await;
                assert!(rig.world.audio.borrow().speaker_open);
                // Stopping the app releases it as well.
                rig.svc.app_stop("probe").await.unwrap();
                assert!(!rig.world.audio.borrow().speaker_open);
            };
            let (code, ()) = embassy_futures::join::join(app, script).await;
            assert_eq!(code, Ok(137));
        });
        let text = out.text();
        assert!(text.starts_with("still playing\n"), "{text}");
        assert!(text.contains("queue empty\n"), "{text}");
    }
}

#[test]
fn an_app_cannot_hold_the_microphone() {
    for board in [Board::CORE2_V13, Board::EPAPER_1IN54_V2] {
        let rig = Rig::new(board);
        let out = Capture::default();
        rig.run(async {
            rig.world
                .write_file("/apps/probe.wasm", &common::probe())
                .await;
            rig.station.report();
            let mut sink = out.clone();
            let args = ["hold-mic".to_string()];
            let app = rig.svc.app_run("/apps/probe.wasm", &args, &mut sink);
            let script = async {
                sleep_ms(500).await;
                assert!(rig.world.audio.borrow().mic_open);
                rig.svc.set_audio_enabled(false);
                sleep_ms(20).await;
                assert!(!rig.world.audio.borrow().mic_open);
                sleep_ms(3000).await;
                assert!(!rig.world.audio.borrow().mic_open);
                assert_eq!(rig.world.audio.borrow().mic_streams.len(), 1);
                rig.svc.set_audio_enabled(true);
                sleep_ms(1000).await;
                assert!(rig.world.audio.borrow().mic_open);
                rig.svc.app_stop("probe").await.unwrap();
                assert!(!rig.world.audio.borrow().mic_open);
            };
            let (code, ()) = embassy_futures::join::join(app, script).await;
            assert_eq!(code, Ok(137));
        });
        let text = out.text();
        // What had been recorded when the microphone was taken away (about half a second
        // of the 1.25 s the buffer holds), then refusals.
        let first = text.lines().next().unwrap();
        let n: usize = first.strip_prefix("recorded ").unwrap().parse().unwrap();
        assert!((7000..=9000).contains(&n), "{text}");
        assert_eq!(text.lines().nth(1), Some("record: BUSY"), "{text}");
    }
}

#[test]
fn backlight_and_vibration_stay_within_limits() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.station.report();
        rig.svc.launch("/apps/probe.wasm", "power");
        sleep_ms(1000).await;
        // "Backlight off" became the minimum; two of five seconds of vibration were allowed.
        assert_eq!(*rig.world.sys.backlight.borrow(), [Some(10)]);
        assert_eq!(*rig.world.sys.vibrations.borrow(), [1000, 1000]);
        // The user's brightness comes back when the app loses the screen.
        rig.station.leave_home();
        sleep_ms(100).await;
        assert_eq!(*rig.world.sys.backlight.borrow(), [Some(10), None]);
        rig.svc.app_stop("probe").await.unwrap();
        assert_eq!(rig.world.sys.backlight.borrow().len(), 2);
    });
}

#[test]
fn a_crashing_home_app_falls_back_to_the_clock_and_is_disabled() {
    for (mode, reason) in [
        ("panic", "aborted: panic at app.rs:"),
        ("spin", "killed by the watchdog"),
        (
            "hello",
            "it returned from main (a home app must keep running",
        ),
    ] {
        let rig = Rig::new(Board::CORE2_V13);
        rig.run(async {
            rig.world
                .write_file("/apps/bad.wasm", &common::probe_as(mode, "bad", false))
                .await;
            rig.station.report();
            rig.svc.home_set("/apps/bad.wasm").await.unwrap();
            // Three attempts, three seconds apart; between them and afterwards the UI is
            // told to show its own clock.
            sleep_ms(1000).await;
            assert_eq!(rig.svc.screen(), None, "{mode}");
            sleep_ms(60_000).await;
            assert_eq!(rig.svc.screen(), None);
            let proc = rig.proc();
            assert!(proc.contains("apps: 0 loaded"), "{proc}");
            assert!(
                proc.contains("home: /apps/bad.wasm (disabled after 3 failures; `home set` it again or rebuild it)"),
                "{proc}"
            );
            if mode != "hello" {
                assert!(proc.contains(&format!("last error: bad: {reason}")), "{proc}");
            }
        });
        let fallbacks: Vec<(String, bool)> = rig
            .station
            .events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                AppEvent::HomeFallback {
                    name,
                    reason,
                    disabled,
                } => {
                    assert_eq!(name, "bad");
                    Some((reason.clone(), *disabled))
                }
                _ => None,
            })
            .collect();
        assert_eq!(fallbacks.len(), 3, "{mode}: {fallbacks:?}");
        assert!(
            fallbacks.iter().all(|(r, _)| r.starts_with(reason)),
            "{fallbacks:?}"
        );
        assert_eq!(
            fallbacks.iter().map(|f| f.1).collect::<Vec<_>>(),
            [false, false, true]
        );
        // Offered three times, withdrawn three times.
        let screens: Vec<bool> = rig
            .station
            .events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                AppEvent::Screen(s) => Some(s.is_some()),
                _ => None,
            })
            .collect();
        assert_eq!(screens, [true, false, true, false, true, false], "{mode}");

        // "Until changed": `home set` again (below), or a new build of the file (the
        // end-to-end test does that).
        rig.run(async {
            rig.world
                .write_file(
                    "/apps/good.wasm",
                    &common::probe_as("ticker", "good", false),
                )
                .await;
            rig.svc.home_set("/apps/good.wasm").await.unwrap();
            sleep_ms(2000).await;
            assert!(
                rig.proc().contains("good home running visible"),
                "{}",
                rig.proc()
            );
        });
    }
}

#[test]
fn home_set_again_gives_a_disabled_app_another_chance() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file("/apps/bad.wasm", &common::probe_as("panic", "bad", false))
            .await;
        rig.station.report();
        rig.svc.home_set("/apps/bad.wasm").await.unwrap();
        sleep_ms(30_000).await;
        assert!(rig.proc().contains("disabled after 3 failures"));
        let before = rig.station.events.borrow().len();
        rig.svc.home_set("/apps/bad.wasm").await.unwrap();
        sleep_ms(1000).await;
        assert!(
            rig.proc().contains("(1 failures, restarting)"),
            "{}",
            rig.proc()
        );
        assert!(rig.station.events.borrow().len() > before);
        // A file that vanished is a failure like any other.
        rig.world.vfs.remove("/apps/bad.wasm").await.unwrap();
        sleep_ms(30_000).await;
        let proc = rig.proc();
        assert!(
            proc.contains("last error: bad: cannot start: No such file or directory"),
            "{proc}"
        );
        assert!(proc.contains("disabled after 3 failures"), "{proc}");
    });
}

#[test]
fn kill_during_every_kind_of_blocking_call() {
    let modes = [
        "block-sleep",
        "block-event",
        "block-frame",
        "block-http",
        "block-http-read",
        "block-play",
        "block-audio-wait",
        "block-record",
        "block-record-file",
        "block-fs",
        "block-kv",
    ];
    for board in [Board::CORE2_V13, Board::EPAPER_1IN54_V2] {
        for mode in modes {
            let rig = Rig::new(board);
            rig.world.route("https://slow.test/", 200, &[b'x'; 500]);
            rig.run(async {
                rig.world
                    .write_file("/apps/probe.wasm", &common::probe())
                    .await;
                rig.station.report();
                {
                    let mut http = rig.world.http.borrow_mut();
                    http.hang_request = mode == "block-http";
                    http.hang_read = mode == "block-http-read";
                }
                rig.svc.launch("/apps/probe.wasm", mode);
                sleep_ms(300).await;
                if mode == "block-frame" {
                    // The panel stops answering: the app hangs inside `present`.
                    rig.world.screen.borrow_mut().hang = true;
                    sleep_ms(2000).await;
                }
                sleep_ms(700).await;
                let proc = rig.proc();
                assert!(proc.contains("probe fg running"), "{mode}: {proc}");
                // Stopped at once, wherever it was.
                let t0 = time::now_ms();
                rig.svc.app_stop("probe").await.unwrap();
                assert!(
                    time::now_ms() - t0 <= 20,
                    "{mode}: {} ms",
                    time::now_ms() - t0
                );
                sleep_ms(50).await;
                assert_eq!(
                    leaks(&rig),
                    (0, false, false, 0),
                    "{mode} on {}",
                    board.name
                );
                assert!(rig.proc().contains("apps: 0 loaded"));
                assert!(
                    rig.proc().contains("ended: probe: stopped"),
                    "{}",
                    rig.proc()
                );

                // The next app has the screen, the speaker and the files to itself.
                rig.world.screen.borrow_mut().hang = false;
                rig.world.http.borrow_mut().hang_read = false;
                let presents = rig.world.screen.borrow().presents.len();
                rig.svc.launch("/apps/probe.wasm", "ticker");
                sleep_ms(3000).await;
                assert!(
                    rig.world.screen.borrow().presents.len() > presents,
                    "{mode}"
                );
                rig.svc.app_stop("probe").await.unwrap();
            });
            assert_eq!(rig.world.screen.borrow().outside, 0);
        }
    }
}

#[test]
fn dropping_the_service_task_releases_everything() {
    // The station may drop `run()` (shutdown before a reboot): apps go away with it.
    let rig = Rig::new(Board::CORE2_V13);
    rig.world.route("https://slow.test/", 200, &[b'x'; 500]);
    rig.run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.world
            .write_file(
                "/apps/home.wasm",
                &common::probe_as("hold-speaker", "home", false),
            )
            .await;
        rig.station.report();
        rig.svc.home_set("/apps/home.wasm").await.unwrap();
        sleep_ms(2000).await;
        assert!(rig.world.audio.borrow().speaker_open);
        rig.world.http.borrow_mut().hang_read = true;
        rig.svc.launch("/apps/probe.wasm", "block-http-read");
        sleep_ms(2000).await;
        assert_eq!(rig.world.http.borrow().open, 1);
    });
    // `rig.run` returned: the service future was dropped with two apps in flight.
    assert_eq!(leaks(&rig), (0, false, false, 0));
    assert!(rig.proc().contains("apps: 0 loaded"), "{}", rig.proc());
    // Polled again (the station restarts the task), it starts from a clean state: the home
    // app comes back, the foreground app does not.
    rig.run(async {
        rig.station.report();
        sleep_ms(2000).await;
        let proc = rig.proc();
        assert!(proc.contains("apps: 1 loaded"), "{proc}");
        assert!(proc.contains("home home running visible"), "{proc}");
        let mut out = Capture::default();
        let code = rig
            .svc
            .app_run("/apps/probe.wasm", &["hello:again".to_string()], &mut out)
            .await;
        assert_eq!((code, out.text().as_str()), (Ok(0), "hello again\n"));
    });
}

#[test]
fn a_run_that_outlives_the_service_task_is_told() {
    let rig = Rig::new(Board::CORE2_V13);
    let svc = rig.svc.clone();
    let mut sink = Capture::default();
    // `app_run` is awaited by the shell's task, which lives on when the service's task is
    // dropped: it must not wait forever.
    let result = appsvc::testkit::time::run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        let args = ["ticker".to_string()];
        let run = svc.app_run("/apps/probe.wasm", &args, &mut sink);
        let service = async {
            let task = svc.run();
            let _ = embassy_futures::select::select(task, sleep_ms(1000)).await;
            // Keep the executor alive without the service.
            sleep_ms(1000).await;
        };
        embassy_futures::join::join(run, service).await.0
    });
    assert_eq!(result.unwrap_err().0, "the app service stopped");
    assert!(rig.proc().contains("apps: 0 loaded"), "{}", rig.proc());
}

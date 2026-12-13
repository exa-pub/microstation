//! The app manager against the UI's surface: who is on screen, who is paused, what is
//! repainted when; `run` / `stop` / `home` semantics; persistence; input routing.

mod common;

use std::rc::Rc;

use appsvc::testkit::{sleep_ms, time, Capture, Station};
use appsvc::{AppEvent, AppService, Board, Config, Rect, ScreenApp, Slot, SurfaceState, KEY_HOME};
use common::{count_in, Rig};

const GREY: u16 = 0x8410;
const BLUE: u16 = 0x001f;

fn frames(rig: &Rig, name: &str) -> u64 {
    let proc = rig.proc();
    let line = proc
        .lines()
        .find(|l| l.starts_with(&format!("{name} ")))
        .unwrap_or_else(|| panic!("{name} not in:\n{proc}"));
    let at = line.find("frames ").expect("frames") + 7;
    line[at..].split(' ').next().unwrap().parse().unwrap()
}

#[test]
fn home_app_is_offered_then_loaded_paused_when_hidden_and_repainted_in_full() {
    for board in [Board::CORE2_V13, Board::EPAPER_1IN54_V2] {
        let rig = Rig::new(board);
        // (a home app's place: the e-paper frontend has a strip of its own for it)
        let rect = board.home_rect(false);
        rig.run(async {
            rig.world
                .write_file(
                    "/apps/tick.wasm",
                    &common::probe_as("ticker", "tick", false),
                )
                .await;
            // Not on the home route: the app is offered to the UI but not loaded.
            rig.station.leave_home();
            rig.svc.home_set("/apps/tick.wasm").await.unwrap();
            sleep_ms(3000).await;
            assert_eq!(
                rig.svc.screen(),
                Some(ScreenApp {
                    name: "tick".into(),
                    fullscreen: false,
                    slot: Slot::Home
                })
            );
            assert!(rig.proc().contains("apps: 0 loaded"), "{}", rig.proc());
            assert!(rig
                .proc()
                .contains("not loaded: starts when the home screen shows"));
            assert_eq!(rig.world.screen.borrow().written, 0);

            // The home screen shows: it starts and draws.
            rig.station.show_home();
            sleep_ms(3000).await;
            let before = frames(&rig, "tick");
            assert!(before >= 2, "{before}");
            assert!(
                count_in(
                    &rig.world.picture(),
                    rect,
                    if board.caps.mono { 0 } else { BLUE }
                ) > 1000
            );

            // A chat opens: the surface goes, the UI paints, the app stands still.
            rig.station.leave_home();
            sleep_ms(1).await;
            rig.world.paint(board.app_rect(true), GREY);
            let at_hide = frames(&rig, "tick");
            let written = rig.world.screen.borrow().written;
            sleep_ms(20_000).await;
            assert!(frames(&rig, "tick") <= at_hide + 1, "ran while hidden");
            assert_eq!(
                rig.world.screen.borrow().written,
                written,
                "drew while hidden"
            );
            assert!(
                rig.proc().contains("tick home paused hidden"),
                "{}",
                rig.proc()
            );

            // Back home: the whole rectangle is repainted, nothing of the grey is left in
            // it, and the app goes on.
            rig.station.show_home();
            sleep_ms(3000).await;
            let fb = rig.world.picture();
            assert_eq!(count_in(&fb, rect, GREY), 0);
            assert!(frames(&rig, "tick") > at_hide + 1);
            // Outside the app's rectangle the UI's paint is untouched.
            assert_eq!(fb.pixel(0, 0), GREY);
        });
        assert_eq!(rig.world.screen.borrow().outside, 0);
    }
}

#[test]
fn a_sleeping_app_is_repainted_by_the_service_when_the_generation_changes() {
    for board in [Board::CORE2_V13, Board::EPAPER_1IN54_V2] {
        let rig = Rig::new(board);
        // (a home app's place: the e-paper frontend's strip, whatever the manifest says)
        let rect = board.home_rect(true);
        rig.run(async {
            rig.world
                .write_file("/apps/once.wasm", &common::probe_as("once", "once", true))
                .await;
            rig.station.report();
            rig.svc.home_set("/apps/once.wasm").await.unwrap();
            sleep_ms(5000).await;
            let shown = rig.world.picture();
            assert_eq!(frames(&rig, "once"), 1);
            let presents = rig.world.screen.borrow().presents.len();

            // A toast covers the home screen and goes away: the UI has painted in the
            // rectangle and says so with a new generation.
            rig.svc.surface(None);
            rig.world.paint(Rect::new(20, 20, 100, 40), GREY);
            assert_ne!(rig.world.picture().pixels, shown.pixels);
            sleep_ms(3000).await;
            rig.station.repaint();
            sleep_ms(2000).await;
            assert_eq!(rig.world.picture().pixels, shown.pixels, "not restored");
            // The app did nothing for it.
            assert_eq!(frames(&rig, "once"), 1);
            let s = rig.world.screen.borrow();
            assert_eq!(s.presents.len(), presents + 1);
            assert_eq!(*s.presents.last().unwrap(), rect);
        });
    }
}

#[test]
fn surface_rectangle_changes_mid_run() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file(
                "/apps/tick.wasm",
                &common::probe_as("ticker", "tick", false),
            )
            .await;
        rig.station.report();
        rig.svc.launch("/apps/tick.wasm", "");
        sleep_ms(1000).await;
        let body = rig.rect(false);
        assert_eq!(rig.world.screen.borrow().presents[0], body);
        // The station moves and shrinks the surface (another layout): the app keeps its
        // size, the picture is clipped to what it is given, nothing lands outside.
        let small = Rect::new(40, 60, 200, 100);
        rig.world.paint(Rect::new(0, 0, 320, 240), GREY);
        rig.world.screen.borrow_mut().allowed = Some(small);
        rig.svc.surface(Some(SurfaceState {
            rect: small,
            generation: 77,
        }));
        sleep_ms(1000).await;
        let fb = rig.world.picture();
        assert_eq!(count_in(&fb, small, GREY), 0);
        assert_eq!(
            count_in(&fb, Rect::new(0, 0, 320, 240), GREY),
            320 * 240 - 200 * 100
        );
        // The frame of the app's picture starts at the new origin.
        assert_eq!(fb.pixel(40, 60), 0xffff);
        // Input is translated with the new origin and clamped to the visible part.
        rig.svc.touch(uimodel::TouchPhase::Down, 50, 70);
        rig.svc.touch(uimodel::TouchPhase::Move, 300, 230);
        rig.svc.touch(uimodel::TouchPhase::Up, 300, 230);
        // A larger rectangle than the app: the rest is left alone.
        let large = Rect::new(0, 0, 320, 240);
        rig.world.screen.borrow_mut().allowed = Some(large);
        rig.svc.surface(Some(SurfaceState {
            rect: large,
            generation: 78,
        }));
        sleep_ms(1000).await;
        let fb = rig.world.picture();
        assert_eq!(fb.pixel(0, 0), 0xffff);
        assert_eq!(fb.pixel(10, 230), GREY);
    });
    assert_eq!(rig.world.screen.borrow().outside, 0);
}

#[test]
fn foreground_app_takes_the_screen_and_the_home_app_returns() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file("/apps/tick.wasm", &common::probe_as("ticker", "tick", true))
            .await;
        rig.world
            .write_file("/apps/once.wasm", &common::probe_as("once", "once", false))
            .await;
        rig.station.report();
        rig.svc.home_set("/apps/tick.wasm").await.unwrap();
        sleep_ms(2000).await;
        let home_frames = frames(&rig, "tick");
        assert!(home_frames > 10);

        rig.svc.launch("/apps/once.wasm", "");
        sleep_ms(2000).await;
        // Both are loaded; the home app is paused behind the foreground app.
        let proc = rig.proc();
        assert!(proc.contains("apps: 2 loaded"), "{proc}");
        assert!(proc.contains("once fg running visible"), "{proc}");
        assert!(proc.contains("tick home paused hidden"), "{proc}");
        assert!(frames(&rig, "tick") <= home_frames + 2);
        let paused_at = frames(&rig, "tick");
        // The windowed foreground app is what is on the glass (yellow frame of `once`).
        let body = rig.rect(false);
        assert_eq!(
            rig.world.picture().pixel(body.x as u32, body.y as u32),
            0xffe0
        );

        rig.svc.app_stop("once").await.unwrap();
        sleep_ms(2000).await;
        let proc = rig.proc();
        assert!(proc.contains("apps: 1 loaded"), "{proc}");
        assert!(proc.contains("tick home running visible"), "{proc}");
        assert!(frames(&rig, "tick") > paused_at + 10, "{proc}");
        // Fullscreen home app again: white frame in the corner.
        assert_eq!(rig.world.picture().pixel(0, 0), 0xffff);
    });
    let screens: Vec<Option<(String, Slot)>> = rig
        .station
        .events
        .borrow()
        .iter()
        .filter_map(|e| match e {
            AppEvent::Screen(s) => Some(s.as_ref().map(|a| (a.name.clone(), a.slot))),
            _ => None,
        })
        .collect();
    assert_eq!(
        screens,
        [
            Some(("tick".to_string(), Slot::Home)),
            Some(("once".to_string(), Slot::Foreground)),
            Some(("tick".to_string(), Slot::Home)),
        ]
    );
    assert_eq!(rig.station.messages(), ["once: stopped"]);
    assert_eq!(rig.world.screen.borrow().outside, 0);
}

#[test]
fn a_hidden_foreground_app_keeps_running_slowly() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        // The station does not show foreground apps on its own in this test.
        rig.station.follow_foreground.set(false);
        rig.station.leave_home();
        rig.svc.launch("/apps/probe.wasm", "ticker");
        sleep_ms(10_000).await;
        // 2 frames per second without a surface, and nothing drawn anywhere.
        let n = frames(&rig, "probe");
        assert!((18..=21).contains(&n), "{n}");
        assert_eq!(rig.world.screen.borrow().written, 0);
        assert!(
            rig.proc().contains("probe fg running hidden"),
            "{}",
            rig.proc()
        );
        // It shows up when the station gives it the screen, at full speed.
        rig.station.show_home();
        sleep_ms(1000).await;
        let m = frames(&rig, "probe");
        assert!((n + 18..=n + 22).contains(&m), "{n} -> {m}");
        assert!(rig.world.screen.borrow().written > 0);
    });
}

#[test]
fn cpu_share_of_a_busy_app_visible_hidden_and_while_the_system_is_busy() {
    let rig = Rig::new(Board::CORE2_V13);
    let fuel = |rig: &Rig| -> u64 {
        let proc = rig.proc();
        let line = proc
            .lines()
            .find(|l| l.starts_with("probe "))
            .unwrap()
            .to_string();
        let at = line.find("fuel ").unwrap() + 5;
        line[at..].split(' ').next().unwrap().parse().unwrap()
    };
    rig.run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.station.report();
        rig.svc.launch("/apps/probe.wasm", "busy");
        sleep_ms(1000).await;
        // Visible: the runtime's throttle only (400k fuel, then 10 ms of rest).
        let f0 = fuel(&rig);
        sleep_ms(10_000).await;
        let visible = (fuel(&rig) - f0) / 10;
        assert!(
            (39_000_000..=43_000_000).contains(&visible),
            "{visible} fuel/s"
        );
        assert!(rig.proc().contains("cpu 100.0%"), "{}", rig.proc());

        // Hidden: 100k fuel, then 40 ms.
        rig.station.leave_home();
        sleep_ms(1000).await;
        let f0 = fuel(&rig);
        sleep_ms(10_000).await;
        let hidden = (fuel(&rig) - f0) / 10;
        assert!((2_000_000..=3_600_000).contains(&hidden), "{hidden} fuel/s");

        // Visible again, but the station is busy (a call): the same reduced share.
        rig.station.show_home();
        rig.svc.set_system_busy(true);
        sleep_ms(1000).await;
        let f0 = fuel(&rig);
        sleep_ms(10_000).await;
        let busy = (fuel(&rig) - f0) / 10;
        assert!((2_000_000..=3_600_000).contains(&busy), "{busy} fuel/s");
        rig.svc.set_system_busy(false);
        sleep_ms(2000).await;
        let f0 = fuel(&rig);
        sleep_ms(5000).await;
        assert!((fuel(&rig) - f0) / 5 > 30_000_000);
    });
}

#[test]
fn home_app_is_unloaded_after_a_long_time_hidden_and_comes_back() {
    let mut cfg = Config::default();
    cfg.policy.home_unload_after_ms = Some(60_000);
    let rig = Rig::with(Board::CORE2_V13, cfg);
    rig.run(async {
        rig.world
            .write_file(
                "/apps/tick.wasm",
                &common::probe_as("ticker", "tick", false),
            )
            .await;
        rig.station.report();
        rig.svc.home_set("/apps/tick.wasm").await.unwrap();
        sleep_ms(2000).await;
        rig.station.leave_home();
        sleep_ms(59_000).await;
        assert!(rig.proc().contains("apps: 1 loaded"));
        sleep_ms(2000).await;
        assert!(rig.proc().contains("apps: 0 loaded"), "{}", rig.proc());
        assert!(rig.proc().contains("ended: tick: unloaded while hidden"));
        // Still the home app as far as the UI is concerned.
        assert_eq!(rig.svc.screen().unwrap().name, "tick");
        rig.station.show_home();
        sleep_ms(1000).await;
        assert!(
            rig.proc().contains("tick home running visible"),
            "{}",
            rig.proc()
        );
        // A fresh start: the counter began again.
        assert!(frames(&rig, "tick") <= 21);
        // `trim` does the same at once.
        rig.station.leave_home();
        sleep_ms(10).await;
        rig.svc.trim();
        sleep_ms(10).await;
        assert!(rig.proc().contains("apps: 0 loaded"), "{}", rig.proc());
    });
    assert!(rig
        .station
        .messages()
        .iter()
        .all(|m| m == "tick: unloaded while hidden"));
}

#[test]
fn run_forwards_the_log_and_returns_the_exit_status() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.station.report();
        let mut out = Capture::default();
        let args = ["hello:big".to_string(), "world".to_string()];
        let code = rig.svc.app_run("/apps/probe.wasm", &args, &mut out).await;
        assert_eq!(code, Ok(0));
        assert_eq!(out.text(), "hello big world\n");

        let mut out = Capture::default();
        let code = rig
            .svc
            .app_run("/apps/probe.wasm", &["exit3".to_string()], &mut out)
            .await;
        assert_eq!(code, Ok(3));
        assert_eq!(out.text(), "leaving with 3\n[probe: exited with code 3]\n");

        // Things that cannot start say why.
        let mut out = Capture::default();
        let err = rig.svc.app_run("/apps/none.wasm", &[], &mut out).await;
        assert_eq!(err.unwrap_err().0, "No such file or directory");
        rig.world
            .write_file("/apps/junk.wasm", b"not wasm at all")
            .await;
        let err = rig.svc.app_run("/apps/junk.wasm", &[], &mut out).await;
        assert_eq!(err.unwrap_err().0, "not a wasm binary");
        let err = rig.svc.app_run("/apps", &[], &mut out).await;
        assert_eq!(err.unwrap_err().0, "not a regular file");
        assert_eq!(out.text(), "");
    });
}

#[test]
fn dropping_run_stops_the_app_and_stop_ends_a_run() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.station.report();
        // Cancelled by the shell (timeout, kill of the job): the future is dropped.
        let mut out = Capture::default();
        let args = ["ticker".to_string()];
        let r = embassy_futures::select::select(
            rig.svc.app_run("/apps/probe.wasm", &args, &mut out),
            sleep_ms(1250),
        )
        .await;
        assert!(matches!(r, embassy_futures::select::Either::Second(())));
        assert_eq!(out.text(), "tick 10\ntick 20\n");
        sleep_ms(10).await;
        assert!(rig.proc().contains("apps: 0 loaded"), "{}", rig.proc());
        assert!(rig.proc().contains("the command that ran it was cancelled"));

        // `stop` from elsewhere ends a blocking run with 137.
        let mut out = Capture::default();
        let (code, stopped) = embassy_futures::join::join(
            rig.svc.app_run("/apps/probe.wasm", &args, &mut out),
            async {
                sleep_ms(700).await;
                // By name, by file name and by path all work; try the path.
                rig.svc.app_stop("/apps/probe.wasm").await
            },
        )
        .await;
        assert_eq!(code, Ok(137));
        assert_eq!(stopped, Ok(()));
        assert_eq!(out.text(), "tick 10\n[probe: stopped]\n");
        assert_eq!(
            rig.svc.app_stop("probe").await.unwrap_err().0,
            "no app is running (`probe` not found)"
        );

        // A second `run` replaces the first.
        let mut out1 = Capture::default();
        let mut out2 = Capture::default();
        let hello = ["hello:second".to_string()];
        let (first, second) = embassy_futures::join::join(
            rig.svc.app_run("/apps/probe.wasm", &args, &mut out1),
            async {
                sleep_ms(700).await;
                rig.svc.app_run("/apps/probe.wasm", &hello, &mut out2).await
            },
        )
        .await;
        assert_eq!((first, second), (Ok(137), Ok(0)));
        assert!(out1
            .text()
            .ends_with("[probe: stopped: another app was started]\n"));
        assert_eq!(out2.text(), "hello second\n");
    });
}

#[test]
fn an_app_can_launch_another_and_run_follows() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file("/apps/first.wasm", &common::guest_from_apprt("misc.rs"))
            .await;
        rig.world.write_file("/apps/clock.wasm", &common::probe()).await;
        rig.station.report();
        // misc "launch" → sys::launch("clock", "tz=3"): /apps/clock.wasm with that argument,
        // which our probe does not know: it says so and exits with 2.
        let mut out = Capture::default();
        let code = rig
            .svc
            .app_run("/apps/first.wasm", &["launch".to_string()], &mut out)
            .await;
        assert_eq!(code, Ok(2));
        assert_eq!(
            out.text(),
            "[misc: exited to launch `clock` `tz=3`]\nprobe: unknown mode `tz=3`\n[probe: exited with code 2]\n"
        );
    });
}

#[test]
fn the_home_choice_survives_a_reboot() {
    let rig = Rig::new(Board::CORE2_V13);
    rig.run(async {
        rig.world
            .write_file(
                "/apps/tick.wasm",
                &common::probe_as("ticker", "tick", false),
            )
            .await;
        rig.station.report();
        assert_eq!(rig.svc.home_get().await.unwrap(), "");
        // Relative forms are resolved; bad files are refused and change nothing.
        rig.world.write_file("/apps/junk.wasm", b"junk").await;
        assert_eq!(
            rig.svc.home_set("/apps/junk.wasm").await.unwrap_err().0,
            "not a wasm binary"
        );
        assert_eq!(rig.svc.home_get().await.unwrap(), "");
        rig.svc.home_set("/apps/../apps/tick.wasm").await.unwrap();
        assert_eq!(rig.svc.home_get().await.unwrap(), "/apps/tick.wasm");
        sleep_ms(1000).await;
    });
    assert_eq!(
        rig.world
            .settings
            .borrow()
            .get(KEY_HOME)
            .map(|v| v.as_slice()),
        Some(&b"/apps/tick.wasm"[..])
    );

    // Power cycle: a new service over the same flash and settings.
    let svc = rig.world.service(Config::default());
    let station = Station::new(&rig.world, svc.clone());
    appsvc::testkit::run_with(&svc, station.run(), async {
        station.report();
        sleep_ms(1000).await;
        assert_eq!(svc.home_get().await.unwrap(), "/apps/tick.wasm");
        let mut proc = String::new();
        svc.proc_apps(&mut proc);
        assert!(proc.contains("tick home running visible"), "{proc}");

        // Back to the built-in clock: every spelling the shell and the UI use.
        for word in ["", "default", "clock"] {
            svc.home_set("/apps/tick.wasm").await.unwrap();
            sleep_ms(500).await;
            svc.home_set(word).await.unwrap();
            sleep_ms(100).await;
            assert_eq!(svc.home_get().await.unwrap(), "");
            assert_eq!(svc.screen(), None);
            let mut proc = String::new();
            svc.proc_apps(&mut proc);
            assert!(proc.contains("home: default (built-in clock)"), "{proc}");
            assert!(proc.contains("apps: 0 loaded"), "{proc}");
        }
    });
    assert!(rig.world.settings.borrow().get(KEY_HOME).is_none());
    assert!(matches!(
        station.events.borrow().last(),
        Some(AppEvent::Screen(None))
    ));
}

#[test]
fn input_reaches_only_the_visible_app_in_its_own_coordinates() {
    for board in [Board::CORE2_V13, Board::EPAPER_1IN54_V2] {
        let rig = Rig::new(board);
        let out = Capture::default();
        rig.run(async {
            rig.world
                .write_file("/apps/probe.wasm", &common::probe())
                .await;
            rig.station.report();
            let mut sink = out.clone();
            let args = ["input".to_string()];
            let run = rig.svc.app_run("/apps/probe.wasm", &args, &mut sink);
            let script = async {
                sleep_ms(500).await;
                let r = rig.rect(false);
                let svc: Rc<dyn AppService> = rig.svc.clone();
                // Inside the app.
                svc.touch(
                    uimodel::TouchPhase::Down,
                    (r.x + 10) as i16,
                    (r.y + 20) as i16,
                );
                svc.touch(
                    uimodel::TouchPhase::Move,
                    (r.x + 11) as i16,
                    (r.y + 25) as i16,
                );
                // Dragged out over the status bar: clamped to the edge.
                svc.touch(uimodel::TouchPhase::Move, (r.x + 11) as i16, 2);
                svc.touch(uimodel::TouchPhase::Up, (r.x + 11) as i16, 2);
                // A touch that begins outside is not the app's.
                svc.touch(uimodel::TouchPhase::Down, 5, 5);
                svc.touch(uimodel::TouchPhase::Up, 5, 5);
                svc.key(uimodel::Key::A, true);
                svc.key(uimodel::Key::A, false);
                // Key C does not exist on the two-key board.
                svc.key(uimodel::Key::C, true);
                svc.key(uimodel::Key::C, false);
                sleep_ms(100).await;
                // Held when the app loses the screen: it gets the releases.
                svc.touch(
                    uimodel::TouchPhase::Down,
                    (r.x + 30) as i16,
                    (r.y + 30) as i16,
                );
                svc.key(uimodel::Key::B, true);
                sleep_ms(100).await;
                rig.station.leave_home();
                sleep_ms(100).await;
                // Hidden: nothing arrives.
                svc.touch(
                    uimodel::TouchPhase::Down,
                    (r.x + 40) as i16,
                    (r.y + 40) as i16,
                );
                svc.key(uimodel::Key::A, true);
                sleep_ms(100).await;
                rig.svc.app_stop("probe").await.unwrap();
            };
            embassy_futures::join::join(run, script).await.0.unwrap();
        });
        let touch = "down 10 20\nmove 11 25\nmove 11 0\nup 11 0\n";
        let held = "down 30 30\nkeydown 1\nup 30 30\nkeyup 1\n";
        let want = if board.caps.touch {
            format!("{touch}keydown 0\nkeyup 0\nkeydown 2\nkeyup 2\n{held}[probe: stopped]\n")
        } else {
            // No touch panel on this board: the station never sends touches, but if it
            // does they are delivered like anywhere else.
            format!("{touch}keydown 0\nkeyup 0\n{held}[probe: stopped]\n")
        };
        assert_eq!(out.text(), want, "{}", board.name);
    }
}

#[test]
fn unchanged_frames_cost_no_panel_update() {
    for board in [Board::CORE2_V13, Board::EPAPER_1IN54_V2] {
        let rig = Rig::new(board);
        rig.run(async {
            rig.world
                .write_file("/apps/same.wasm", &common::probe_as("static", "same", true))
                .await;
            rig.station.report();
            rig.svc.launch("/apps/same.wasm", "");
            sleep_ms(10_000).await;
            let n = frames(&rig, "same");
            if board.caps.slow_refresh {
                // One frame per second at most on the slow panel.
                assert!((9..=11).contains(&n), "{n}");
            } else {
                assert!((195..=201).contains(&n), "{n}");
            }
        });
        // The app redrew the same picture every frame; the glass saw it once.
        let s = rig.world.screen.borrow();
        assert_eq!(s.presents.len(), 1, "{:?}", s.presents);
        assert_eq!(
            s.written,
            (board.screen.width as u64) * board.screen.height as u64
        );
    }
}

#[test]
fn time_as_the_app_sees_it() {
    // `frame()` paces at 50 ms on the LCD; on the slow panel at one second plus the panel.
    let rig = Rig::new(Board::EPAPER_1IN54_V2);
    rig.run(async {
        rig.world
            .write_file("/apps/probe.wasm", &common::probe())
            .await;
        rig.station.report();
        let t0 = time::now_ms();
        let mut out = Capture::default();
        let code = rig
            .svc
            .app_run("/apps/probe.wasm", &["frames:5".to_string()], &mut out)
            .await;
        assert_eq!(code, Ok(0));
        let took = time::now_ms() - t0;
        // Five changed frames: four waits of a second, each update 300 ms on the glass.
        assert!((4000..=5600).contains(&took), "{took} ms");
        assert_eq!(rig.world.screen.borrow().presents.len(), 5);
    });
}

#[test]
fn sound_files_and_resampling() {
    for board in [Board::CORE2_V13, Board::EPAPER_1IN54_V2] {
        let rig = Rig::new(board);
        let out = rig.run(async {
            rig.world
                .write_file("/apps/probe.wasm", &common::probe())
                .await;
            rig.station.report();
            let mut out = Capture::default();
            let code = rig
                .svc
                .app_run("/apps/probe.wasm", &["wav".to_string()], &mut out)
                .await;
            assert_eq!(code, Ok(0));
            // A WAV file with a correct header: 0.5 s of 8 kHz mono, 16 bit.
            let wav = rig.world.read_file("/apps/probe/rec/a.wav").await.unwrap();
            assert_eq!(wav.len(), 44 + 8000);
            assert_eq!(&wav[..4], b"RIFF");
            assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 8000);
            assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 8000);
            // The microphone's square wave made it through the 16 k → 8 k resampler.
            let samples: Vec<i16> = wav[44..]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b))
                .collect();
            assert!(samples.iter().filter(|s| s.abs() >= 7000).count() > 3500);
            out.text()
        });
        assert_eq!(
            out,
            "recorded 500 ms\nfile 8044 bytes\nplaying\nplayed\nnot a wav: Err(INVAL)\nmissing: Err(NOT_FOUND)\npcm: Ok(())\n"
        );
        let audio = rig.world.audio.borrow();
        assert!(!audio.speaker_open && !audio.mic_open);
        assert_eq!(audio.mic_streams, [16_000]);
        let pcm = *audio.streams.last().unwrap();
        if board.caps.full_duplex {
            // The tone went on while the microphone was open, and the file (8 kHz played
            // at 16 kHz: 8000 samples out for 4000 in) followed in the same lease.
            assert_eq!(audio.streams.len(), 2, "{:?}", audio.streams);
            let first = audio.streams[0];
            assert_eq!(first.0, 16_000);
            assert!((39_990..=40_000).contains(&first.1), "{first:?}");
        } else {
            // Half-duplex: the tone ended when the recording began, 200 ms in; the file
            // got a lease of its own afterwards.
            assert_eq!(audio.streams.len(), 3, "{:?}", audio.streams);
            let (tone, file) = (audio.streams[0], audio.streams[1]);
            assert_eq!(tone.0, 16_000);
            assert!((3200..=3500).contains(&tone.1), "{tone:?}");
            assert_eq!(file.0, 16_000);
            assert!((7990..=8000).contains(&file.1), "{file:?}");
        }
        // The 22.05 kHz buffer plays on the next device rate up (24 kHz), resampled.
        assert_eq!(pcm.0, 24_000);
        assert!((11_990..=12_000).contains(&pcm.1), "{pcm:?}");
    }
}

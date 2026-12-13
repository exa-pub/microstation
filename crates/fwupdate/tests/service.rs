//! The update service ticking on the simulated station: the three Settings modes, idle
//! waiting, offline behaviour, back-off, trial health and the events the UI hangs on.

mod common;

use common::*;
use fwupdate::sim::{self, block_on};
use fwupdate::{
    BootReport, Event, HealthConfig, LastCheck, Level, Mode, NoPacing, Now, Origin, PageBuf, Phase,
    RejectReason, Relation, Restart, ScheduleConfig, Service, Slot, UpdateError, Updater, Version,
    boot_check,
};

/// What the world looks like to the station while it ticks.
#[derive(Clone, Copy)]
struct Env {
    mode: Mode,
    idle: bool,
    /// The level the station reaches once it is up (None: the UI never comes).
    level: Option<Level>,
}

impl Default for Env {
    fn default() -> Self {
        Env {
            mode: Mode::Automatic,
            idle: true,
            level: Some(Level::Backend),
        }
    }
}

/// One power-on with the service ticking every 5 s for up to `seconds` of uptime. `script`
/// may change the environment or poke the service before each tick. Returns the events and
/// whether the station asked for a restart.
fn session(
    st: &mut Station,
    site: &mut Site,
    env: Env,
    seconds: u32,
    mut script: impl FnMut(u32, &mut Service, &mut Env, &Event),
) -> (Vec<(u32, Event)>, Option<Restart>) {
    let boot = sim::bootloader(&mut st.flash, &LAYOUT, CHIP).expect("BRICKED");
    let (version, behaviour) = st.version_in(boot.slot).expect("known image");
    let report = boot_check(&mut st.flash, &LAYOUT, boot.slot).unwrap();
    st.boots.push(BootLog {
        slot: boot.slot,
        version,
        report: Some(report),
    });
    if matches!(report, BootReport::RollBackNow { .. }) {
        return (vec![], Some(Restart::RollBack));
    }
    let cfg = st.config(version);
    let device = st.device_id.clone();
    let mut env = env;
    if behaviour == Behaviour::NoNetwork {
        env.level = Some(Level::Ui);
    }
    block_on(async {
        let mut buf = PageBuf::new();
        let mut up = Updater::open(
            &mut st.flash,
            st.store.clone(),
            LAYOUT,
            cfg,
            boot.slot,
            report,
        )
        .await;
        let mut svc = Service::new(
            ScheduleConfig::default(),
            HealthConfig::default(),
            0xBEEF,
            0,
        );
        let mut events = Vec::new();
        let mut last = Event::Nothing;
        let mut t = 0;
        while t <= seconds {
            script(t, &mut svc, &mut env, &last);
            let now = Now {
                uptime_s: t,
                mode: env.mode,
                idle: env.idle,
                // the screen is up after 5 s
                level: env.level.filter(|_| t >= 5),
            };
            last = svc
                .tick(
                    &mut up,
                    &now,
                    site,
                    MANIFEST_URL,
                    &device,
                    &mut buf,
                    &mut NoPacing,
                )
                .await;
            if last != Event::Nothing {
                events.push((t, last));
            }
            if let Event::Restart(r) = last {
                return (events, Some(r));
            }
            t += 5;
        }
        (events, None)
    })
}

fn kinds(events: &[(u32, Event)]) -> Vec<Event> {
    events.iter().map(|e| e.1).collect()
}

fn world(new_behaviour: Behaviour) -> (Station, Site) {
    let mut st = Station::new(v(1, 0, 0));
    let new = st.add_image(v(1, 1, 0), new_behaviour);
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &new)]);
    (st, site)
}

#[test]
fn automatic_checks_downloads_restarts_and_confirms() {
    let (mut st, mut site) = world(Behaviour::Good);
    let (events, restart) = session(&mut st, &mut site, Env::default(), 3600, |_, _, _, _| {});
    assert_eq!(restart, Some(Restart::Update(v(1, 1, 0))));
    assert_eq!(
        kinds(&events),
        [
            Event::Staged(v(1, 1, 0)),
            Event::Restart(Restart::Update(v(1, 1, 0)))
        ]
    );
    // the first check comes 2..10 minutes after boot, not at once
    assert!((120..=605).contains(&events[0].0), "{events:?}");
    // the new firmware: confirmed 30 s after boot, then quiet until the next periodic check
    let (events, restart) = session(&mut st, &mut site, Env::default(), 3600, |_, _, _, _| {});
    assert_eq!(restart, None);
    assert_eq!(events[0], (30, Event::Confirmed(v(1, 1, 0))));
    assert_eq!(kinds(&events[1..]), [Event::Checked(LastCheck::UpToDate)]);
    st.assert_settled_on(v(1, 1, 0));
}

#[test]
fn ask_mode_downloads_and_waits_for_the_owner() {
    let (mut st, mut site) = world(Behaviour::Good);
    let env = Env {
        mode: Mode::Ask,
        ..Env::default()
    };
    let (events, restart) = session(&mut st, &mut site, env, 3600, |_, _, _, _| {});
    assert_eq!(restart, None, "no restart without the owner");
    assert_eq!(
        kinds(&events),
        [Event::Staged(v(1, 1, 0)), Event::AskRestart(v(1, 1, 0))],
        "asked exactly once"
    );
    assert_eq!(
        st.otadata().selected(),
        Some(Slot::OTA0),
        "nothing switched yet"
    );
    // after a reboot the question comes again (the staged image is still there) ...
    let mut answered = false;
    let (events, restart) = session(&mut st, &mut site, env, 3600, |_, svc, _, last| {
        // ... and this time the owner says yes
        if matches!(last, Event::AskRestart(_)) && !answered {
            answered = true;
            svc.approve_restart();
        }
    });
    assert_eq!(
        kinds(&events),
        [
            Event::AskRestart(v(1, 1, 0)),
            Event::Restart(Restart::Update(v(1, 1, 0)))
        ]
    );
    assert_eq!(restart, Some(Restart::Update(v(1, 1, 0))));
    let (events, _) = session(&mut st, &mut site, env, 100, |_, _, _, _| {});
    assert_eq!(kinds(&events), [Event::Confirmed(v(1, 1, 0))]);
}

#[test]
fn off_mode_only_acts_when_asked() {
    let (mut st, mut site) = world(Behaviour::Good);
    let env = Env {
        mode: Mode::Off,
        ..Env::default()
    };
    let (events, restart) = session(&mut st, &mut site, env, 100_000, |_, _, _, _| {});
    assert_eq!((events.len(), restart), (0, None));
    assert!(
        site.requests.is_empty(),
        "no contact with the update source"
    );
    // "Check now"
    let (events, restart) = session(&mut st, &mut site, env, 600, |t, svc, _, last| {
        if t == 60 {
            svc.check_now();
        }
        if matches!(last, Event::AskRestart(_)) {
            svc.approve_restart();
        }
    });
    assert_eq!(
        kinds(&events),
        [
            Event::Staged(v(1, 1, 0)),
            Event::AskRestart(v(1, 1, 0)),
            Event::Restart(Restart::Update(v(1, 1, 0)))
        ]
    );
    assert_eq!(events[0].0, 60, "at once, not at the scheduled time");
    assert_eq!(restart, Some(Restart::Update(v(1, 1, 0))));
}

#[test]
fn check_now_reports_up_to_date_and_can_reinstall() {
    let mut st = Station::new(v(1, 1, 0));
    let same = st.image(v(1, 1, 0)).to_vec();
    let mut site = Site::new();
    site.publish(&[(v(1, 1, 0), &same)]);
    let mut seen_offer = None;
    let (events, restart) = session(
        &mut st,
        &mut site,
        Env::default(),
        300,
        |t, svc, _, last| {
            if t == 20 {
                svc.check_now();
            }
            if let Event::Checked(LastCheck::UpToDate) = last {
                // the About page: "Up to date (1.1.0)" with a "Re-install" button
                let offer = svc.offer().copied().unwrap();
                seen_offer = Some((offer.release.version, offer.relation));
                svc.install_offer();
            }
        },
    );
    assert_eq!(seen_offer, Some((v(1, 1, 0), Relation::Same)));
    assert_eq!(
        kinds(&events),
        [
            Event::Checked(LastCheck::UpToDate),
            Event::Staged(v(1, 1, 0)),
            Event::Restart(Restart::Update(v(1, 1, 0)))
        ]
    );
    assert_eq!(restart, Some(Restart::Update(v(1, 1, 0))));
    let (events, _) = session(&mut st, &mut site, Env::default(), 100, |_, _, _, _| {});
    assert_eq!(kinds(&events), [Event::Confirmed(v(1, 1, 0))]);
    assert_eq!(
        st.running().slot,
        Slot::OTA1,
        "the same version, now in the other slot"
    );
}

#[test]
fn the_restart_waits_until_the_station_is_idle() {
    let (mut st, mut site) = world(Behaviour::Good);
    let env = Env {
        idle: false, // a call is going on
        ..Env::default()
    };
    let (events, restart) = session(&mut st, &mut site, env, 3000, |t, _, env, _| {
        env.idle = t >= 2000; // the call ends after half an hour
    });
    assert_eq!(restart, Some(Restart::Update(v(1, 1, 0))));
    assert_eq!(events.last().unwrap().0, 2000, "{events:?}");
    assert_eq!(st.otadata().selected(), Some(Slot::OTA1));
}

#[test]
fn offline_stations_do_not_check_and_do_not_count_failures() {
    let (mut st, mut site) = world(Behaviour::Good);
    let env = Env {
        level: Some(Level::Ui), // no WiFi
        ..Env::default()
    };
    let (events, _) = session(&mut st, &mut site, env, 50_000, |_, _, _, _| {});
    assert!(events.is_empty() && site.requests.is_empty());
    // asked by hand while offline: an answer, not silence
    let (events, _) = session(&mut st, &mut site, env, 100, |t, svc, _, _| {
        if t == 10 {
            svc.check_now();
        }
    });
    assert_eq!(events, [(10, Event::Failed(UpdateError::Transfer))]);
    // the network comes back: the check that was due happens at once
    let (events, restart) = session(&mut st, &mut site, env, 5000, |t, _, env, _| {
        if t == 4000 {
            env.level = Some(Level::Wifi);
        }
    });
    assert_eq!(events[0], (4000, Event::Staged(v(1, 1, 0))));
    assert!(restart.is_some());
}

#[test]
fn a_failing_update_source_is_asked_less_and_less() {
    let (mut st, mut site) = world(Behaviour::Good);
    site.down = true;
    let (events, _) = session(&mut st, &mut site, Env::default(), 86_400, |_, _, _, _| {});
    assert!(
        events
            .iter()
            .all(|e| e.1 == Event::Failed(UpdateError::Transfer))
    );
    let times: Vec<u32> = events.iter().map(|e| e.0).collect();
    // 5 min, 10, 20, ... capped at 6 h (+ up to a quarter of jitter)
    assert!((8..=14).contains(&times.len()), "{times:?}");
    let gaps: Vec<u32> = times.windows(2).map(|w| w[1] - w[0]).collect();
    assert!((300..=380).contains(&gaps[0]), "{gaps:?}");
    assert!(gaps.windows(2).take(5).all(|g| g[1] > g[0]), "{gaps:?}");
    assert!(*gaps.last().unwrap() <= 6 * 3600 + 5400 + 5);
    assert_eq!(site.requests.len(), times.len());
}

#[test]
fn an_interrupted_download_is_resumed_by_a_later_tick() {
    let (mut st, mut site) = world(Behaviour::Good);
    site.break_after = Some(12_000);
    let (events, restart) = session(&mut st, &mut site, Env::default(), 7200, |_, _, _, _| {});
    assert_eq!(restart, Some(Restart::Update(v(1, 1, 0))));
    let failures = events
        .iter()
        .filter(|e| e.1 == Event::Failed(UpdateError::Transfer))
        .count();
    assert!(failures >= 2, "{events:?}");
    assert!(site.requests.iter().any(|r| r.1 > 0), "range requests");
}

#[test]
fn a_firmware_without_network_rejects_itself_at_the_deadline() {
    let (mut st, mut site) = world(Behaviour::NoNetwork);
    let (_, restart) = session(&mut st, &mut site, Env::default(), 3600, |_, _, _, _| {});
    assert_eq!(restart, Some(Restart::Update(v(1, 1, 0))));
    // the new firmware: UI up, no WiFi; and the user is busy when the deadline passes
    let env = Env {
        idle: false,
        ..Env::default()
    };
    let (events, restart) = session(&mut st, &mut site, env, 3600, |t, _, env, _| {
        env.idle = t >= 900;
    });
    assert_eq!(events, [(900, Event::Restart(Restart::RollBack))]);
    assert_eq!(restart, Some(Restart::RollBack));
    // rejected at 600 s already: a power cut before the idle restart would also go back
    // back on the old firmware: the owner is told, once
    let (events, _) = session(&mut st, &mut site, Env::default(), 60, |_, _, _, _| {});
    assert_eq!(st.running().version, v(1, 0, 0));
    match events[0] {
        (0, Event::RolledBack(failed)) => {
            assert_eq!(
                (failed.version, failed.reason),
                (v(1, 1, 0), RejectReason::Unhealthy)
            );
        }
        other => panic!("{other:?}"),
    }
    let (events, _) = session(&mut st, &mut site, Env::default(), 60, |_, _, _, _| {});
    assert!(events.is_empty(), "not told again: {events:?}");
}

#[test]
fn a_firmware_whose_ui_never_comes_up_is_rejected_too() {
    let (mut st, mut site) = world(Behaviour::Good);
    session(&mut st, &mut site, Env::default(), 3600, |_, _, _, _| {});
    let env = Env {
        level: None,
        ..Env::default()
    };
    let (events, restart) = session(&mut st, &mut site, env, 3600, |_, _, _, _| {});
    assert_eq!(events, [(600, Event::Restart(Restart::RollBack))]);
    assert_eq!(restart, Some(Restart::RollBack));
}

#[test]
fn a_file_installed_from_the_shell_is_applied_by_the_service() {
    let mut st = Station::new(v(1, 2, 0));
    let old = st.add_image(v(1, 0, 5), Behaviour::Good);
    let pkg = sim::package(BOARD, v(1, 0, 5), Version::NONE, &old);
    let mut site = Site::new();
    site.down = true;
    // `fwupdate FILE` in Ask mode: staged; the service asks; `fwupdate apply` = yes
    let boot = sim::bootloader(&mut st.flash, &LAYOUT, CHIP).unwrap();
    let report = boot_check(&mut st.flash, &LAYOUT, boot.slot).unwrap();
    let cfg = st.config(v(1, 2, 0));
    let store = st.store.clone();
    let mut up = block_on(Updater::open(
        &mut st.flash,
        store,
        LAYOUT,
        cfg,
        boot.slot,
        report,
    ));
    install_file(&mut up, &pkg, Origin::Bot).unwrap();
    assert_eq!(up.state().phase, Phase::Staged);
    drop(up);
    let env = Env {
        mode: Mode::Ask,
        ..Env::default()
    };
    let (events, restart) = session(&mut st, &mut site, env, 300, |t, svc, _, _| {
        if t == 100 {
            svc.approve_restart();
        }
    });
    assert_eq!(
        events,
        [
            (0, Event::AskRestart(v(1, 0, 5))),
            (100, Event::Restart(Restart::Update(v(1, 0, 5))))
        ]
    );
    assert!(restart.is_some());
    // offline at install time (level Ui was recorded)? No: the station was online; the old
    // firmware is confirmed once it is back at that level
    let (events, _) = session(&mut st, &mut site, env, 100, |_, _, _, _| {});
    assert_eq!(kinds(&events), [Event::Confirmed(v(1, 0, 5))]);
    assert_eq!(st.running().version, v(1, 0, 5));
}

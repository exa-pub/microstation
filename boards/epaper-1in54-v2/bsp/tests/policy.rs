//! The refresh policy under a simulated clock.

use epaper_1in54_v2_bsp::policy::{
    Decision, IdleAction, PolicyConfig, RefreshKind, RefreshPolicy, IDLE_QUIET_MS,
};

const CFG: PolicyConfig = PolicyConfig {
    min_partial_gap_ms: 250,
    full_after_partials: 4,
    full_after_ms: 60_000,
    idle_full_after_ms: 0,
    idle_full_min_partials: 2,
    analog_off_after_ms: 2_000,
    sleep_after_idle_ms: 0,
};

#[test]
fn never_while_busy() {
    let mut p = RefreshPolicy::new(CFG);
    assert_eq!(p.decide(0, true, false), Decision::Busy);
    assert_eq!(p.decide(0, true, true), Decision::Busy);
    p.note_refresh(RefreshKind::Full, 2_000, false);
    assert_eq!(p.decide(10_000, true, false), Decision::Busy);
}

#[test]
fn the_first_refresh_is_full() {
    let p = RefreshPolicy::new(CFG);
    assert!(!p.base_valid());
    assert_eq!(p.decide(0, false, false), Decision::Full);
    assert_eq!(p.decide(1_000_000, false, false), Decision::Full);
}

#[test]
fn partial_updates_respect_the_gap() {
    let mut p = RefreshPolicy::new(CFG);
    p.note_refresh(RefreshKind::Full, 2_000, false);
    // right after the full refresh: wait out the gap
    assert_eq!(
        p.decide(2_000, false, false),
        Decision::Partial { wait_ms: 250 }
    );
    assert_eq!(
        p.decide(2_100, false, false),
        Decision::Partial { wait_ms: 150 }
    );
    assert_eq!(
        p.decide(2_250, false, false),
        Decision::Partial { wait_ms: 0 }
    );
    assert_eq!(
        p.decide(9_000, false, false),
        Decision::Partial { wait_ms: 0 }
    );
    p.note_refresh(RefreshKind::Partial, 9_580, false);
    assert_eq!(
        p.decide(9_600, false, false),
        Decision::Partial { wait_ms: 230 }
    );
    // a clock that went backwards does not underflow
    assert_eq!(
        p.decide(0, false, false),
        Decision::Partial { wait_ms: 9_830 }
    );
}

#[test]
fn full_after_n_partials() {
    let mut p = RefreshPolicy::new(CFG);
    let mut t = 0u64;
    let mut kinds = Vec::new();
    for _ in 0..11 {
        t += 1_000;
        let kind = match p.decide(t, false, false) {
            Decision::Full => RefreshKind::Full,
            Decision::Partial { .. } => RefreshKind::Partial,
            Decision::Busy => unreachable!(),
        };
        p.note_refresh(kind, t + 500, false);
        kinds.push(kind);
    }
    use RefreshKind::{Full as F, Partial as P};
    assert_eq!(kinds, [F, P, P, P, P, F, P, P, P, P, F]);
    assert_eq!(p.totals(), (8, 3));
    assert_eq!(p.partials_since_full(), 0);
}

#[test]
fn full_after_t_minutes_only_if_there_is_something_to_clean() {
    let mut p = RefreshPolicy::new(CFG);
    p.note_refresh(RefreshKind::Full, 1_000, false);
    // nothing happened for a long time: a partial update is fine
    assert_eq!(
        p.decide(500_000, false, false),
        Decision::Partial { wait_ms: 0 }
    );
    p.note_refresh(RefreshKind::Partial, 500_600, false);
    // now there is a partial update on top of an old full refresh
    assert_eq!(p.decide(501_000, false, false), Decision::Full);
    p.note_refresh(RefreshKind::Full, 503_000, false);
    assert_eq!(
        p.decide(503_300, false, false),
        Decision::Partial { wait_ms: 0 }
    );
    p.note_refresh(RefreshKind::Partial, 504_000, false);
    assert_eq!(
        p.decide(562_999, false, false),
        Decision::Partial { wait_ms: 0 }
    );
    assert_eq!(p.decide(563_000, false, false), Decision::Full);
}

#[test]
fn force_and_loss() {
    let mut p = RefreshPolicy::new(CFG);
    p.note_refresh(RefreshKind::Full, 1_000, false);
    assert_eq!(p.decide(5_000, false, true), Decision::Full);
    assert_eq!(
        p.decide(5_000, false, false),
        Decision::Partial { wait_ms: 0 }
    );
    p.note_lost(false);
    assert_eq!(p.decide(5_000, false, false), Decision::Full);
    p.note_refresh(RefreshKind::Full, 7_000, false);
    p.note_lost(true);
    assert!(p.asleep());
    assert_eq!(p.decide(8_000, false, false), Decision::Full);
    p.note_refresh(RefreshKind::Full, 10_000, false);
    assert!(!p.asleep());
}

#[test]
fn rules_can_be_switched_off() {
    let mut p = RefreshPolicy::new(PolicyConfig {
        min_partial_gap_ms: 0,
        full_after_partials: 0,
        full_after_ms: 0,
        ..CFG
    });
    p.note_refresh(RefreshKind::Full, 0, false);
    for i in 0..1_000u64 {
        assert_eq!(
            p.decide(i * 1_000_000, false, false),
            Decision::Partial { wait_ms: 0 }
        );
        p.note_refresh(RefreshKind::Partial, i * 1_000_000 + 1, false);
    }
    assert_eq!(p.idle_action(u64::MAX / 2), IdleAction::None);
    assert_eq!(p.next_idle_deadline(), None);
}

#[test]
fn idle_housekeeping_order_and_deadlines() {
    let cfg = PolicyConfig {
        idle_full_after_ms: 10_000,
        idle_full_min_partials: 2,
        sleep_after_idle_ms: 300_000,
        ..CFG
    };
    let mut p = RefreshPolicy::new(cfg);
    assert_eq!(p.idle_action(1_000_000), IdleAction::None);
    assert_eq!(p.next_idle_deadline(), None);

    p.note_refresh(RefreshKind::Full, 1_000, false);
    p.note_refresh(RefreshKind::Partial, 2_000, true);
    p.note_refresh(RefreshKind::Partial, 3_000, true); // booster left on
                                                       // 1. the booster, 2 s after the last refresh
    assert_eq!(p.next_idle_deadline(), Some(5_000));
    assert_eq!(p.idle_action(4_999), IdleAction::None);
    assert_eq!(p.idle_action(5_000), IdleAction::PowerOffAnalog);
    p.note_analog_off();
    // 2. the clean-up refresh, 10 s after the last refresh (two partials have accumulated)
    assert_eq!(p.next_idle_deadline(), Some(13_000));
    assert_eq!(p.idle_action(12_999), IdleAction::None);
    assert_eq!(p.idle_action(13_000), IdleAction::FullRefresh);
    p.note_refresh(RefreshKind::Full, 15_000, false);
    // 3. sleep, 300 s after that
    assert_eq!(p.next_idle_deadline(), Some(315_000));
    assert_eq!(p.idle_action(314_999), IdleAction::None);
    assert_eq!(p.idle_action(315_000), IdleAction::Sleep);
    p.note_lost(true);
    assert_eq!(p.idle_action(900_000), IdleAction::None);
    assert_eq!(p.next_idle_deadline(), None);
}

#[test]
fn the_timed_full_refresh_runs_as_housekeeping_after_a_quiet_moment() {
    let mut p = RefreshPolicy::new(CFG); // full_after_ms = 60 s, no quick clean-up
    p.note_refresh(RefreshKind::Full, 0, false);
    p.note_refresh(RefreshKind::Partial, 59_500, false);
    // due at 60 s, but the last refresh was half a second ago: wait for the quiet period
    assert_eq!(p.idle_action(60_000), IdleAction::None);
    assert_eq!(p.next_idle_deadline(), Some(59_500 + IDLE_QUIET_MS));
    assert_eq!(
        p.idle_action(59_500 + IDLE_QUIET_MS),
        IdleAction::FullRefresh
    );
    // a single partial long before the deadline: housekeeping waits for the deadline
    let mut p = RefreshPolicy::new(CFG);
    p.note_refresh(RefreshKind::Full, 0, false);
    p.note_refresh(RefreshKind::Partial, 5_000, false);
    assert_eq!(p.next_idle_deadline(), Some(60_000));
    assert_eq!(p.idle_action(59_999), IdleAction::None);
    assert_eq!(p.idle_action(60_000), IdleAction::FullRefresh);
}

#[test]
fn deadline_is_never_later_than_the_action() {
    // walk a clock forward in small steps: the first time idle_action reports something is
    // exactly the announced deadline
    let cfg = PolicyConfig {
        idle_full_after_ms: 7_000,
        idle_full_min_partials: 1,
        sleep_after_idle_ms: 20_000,
        ..CFG
    };
    for analog in [false, true] {
        let mut p = RefreshPolicy::new(cfg);
        p.note_refresh(RefreshKind::Full, 100, false);
        p.note_refresh(RefreshKind::Partial, 900, analog);
        let deadline = p.next_idle_deadline().unwrap();
        let first = (900..100_000u64)
            .find(|t| p.idle_action(*t) != IdleAction::None)
            .unwrap();
        assert_eq!(first, deadline);
    }
}

//! The gesture recogniser against timing tables, on a fake clock:
//! every event is fed with the time of its edge, ticks with the time they run.

use uimodel::Key;
use epaper_1in54_v2_ui::gesture::{Bind, Gesture, Recogniser, BOOT, PWR};
use epaper_1in54_v2_ui::{DOUBLE_MS, LONG_MS};

use Gesture::*;

/// A script of edges and ticks: `(time, Some((key, down)))` or `(time, None)` for a tick.
type Step = (u32, Option<(Key, bool)>);

/// Feed `steps` with one binding for both keys; every gesture with the time it came out.
fn run(bind: Bind, steps: &[Step]) -> Vec<(u32, Gesture)> {
    let mut r = Recogniser::new();
    let mut out = Vec::new();
    for &(t, edge) in steps {
        // (the ticks the recogniser asked for, up to this step)
        while let Some(at) = r.next_deadline().filter(|&at| at <= t) {
            out.extend(r.tick(at).into_iter().map(|g| (at, g)));
        }
        let got = match edge {
            Some((key, down)) => r.edge(t, key, down, bind),
            None => r.tick(t),
        };
        out.extend(got.into_iter().map(|g| (t, g)));
    }
    out
}

fn down(t: u32, k: Key) -> Step {
    (t, Some((k, true)))
}
fn up(t: u32, k: Key) -> Step {
    (t, Some((k, false)))
}
fn tick(t: u32) -> Step {
    (t, None)
}

#[test]
fn the_constants_are_the_measured_ones() {
    assert_eq!(DOUBLE_MS, 300);
    assert_eq!(LONG_MS, 600);
}

#[test]
fn single_with_a_double_binding_fires_when_the_window_has_expired() {
    // a 100 ms tap: 300 ms after the release
    let got = run(
        Bind::DOUBLE,
        &[down(0, PWR), up(100, PWR), tick(399), tick(1000)],
    );
    assert_eq!(got, [(400, Single(PWR))]);
}

#[test]
fn single_without_a_double_binding_fires_at_the_release() {
    let got = run(Bind::PLAIN, &[down(0, BOOT), up(140, BOOT), tick(2000)]);
    assert_eq!(got, [(140, Single(BOOT))]);
    // two fast taps are two singles there
    let got = run(
        Bind::PLAIN,
        &[down(0, BOOT), up(100, BOOT), down(200, BOOT), up(300, BOOT)],
    );
    assert_eq!(got, [(100, Single(BOOT)), (300, Single(BOOT))]);
}

#[test]
fn double_fires_at_the_second_key_down() {
    // the slowest double measured on the board: 179 ms taps, a 261 ms gap
    let got = run(
        Bind::DOUBLE,
        &[
            down(0, PWR),
            up(179, PWR),
            down(440, PWR),
            up(619, PWR),
            tick(5000),
        ],
    );
    assert_eq!(got, [(440, Double(PWR))]);
}

#[test]
fn the_window_is_300_ms_from_the_first_release() {
    let got = run(Bind::DOUBLE, &[down(0, PWR), up(100, PWR), down(399, PWR)]);
    assert_eq!(got, [(399, Double(PWR))]);
    let got = run(
        Bind::DOUBLE,
        &[
            down(0, PWR),
            up(100, PWR),
            down(400, PWR),
            up(500, PWR),
            tick(2000),
        ],
    );
    assert_eq!(got, [(400, Single(PWR)), (800, Single(PWR))]);
}

#[test]
fn a_third_press_is_swallowed() {
    let got = run(
        Bind::DOUBLE,
        &[
            down(0, BOOT),
            up(100, BOOT),
            down(200, BOOT),
            up(300, BOOT),
            down(400, BOOT),
            up(500, BOOT),
            tick(2000),
        ],
    );
    assert_eq!(got, [(200, Double(BOOT))]);
    // ... and the press after the window is an ordinary one again
    let got = run(
        Bind::DOUBLE,
        &[
            down(0, BOOT),
            up(100, BOOT),
            down(200, BOOT),
            up(300, BOOT),
            down(700, BOOT),
            up(800, BOOT),
            tick(2000),
        ],
    );
    assert_eq!(got, [(200, Double(BOOT)), (1100, Single(BOOT))]);
}

#[test]
fn a_hold_after_a_double_press_is_not_a_long_press() {
    let got = run(
        Bind::DOUBLE,
        &[
            down(0, BOOT),
            up(100, BOOT),
            down(200, BOOT),
            up(2000, BOOT),
        ],
    );
    assert_eq!(got, [(200, Double(BOOT))]);
}

#[test]
fn boot_long_fires_while_held_and_swallows_the_release() {
    let got = run(
        Bind::DOUBLE,
        &[
            down(0, BOOT),
            tick(599),
            tick(600),
            up(2500, BOOT),
            tick(4000),
        ],
    );
    assert_eq!(got, [(600, Long(BOOT)), (2500, LongUp(BOOT))]);
}

#[test]
fn pwr_held_600_ms_is_nothing() {
    for bind in [Bind::PLAIN, Bind::DOUBLE] {
        let got = run(bind, &[down(0, PWR), tick(700), up(1500, PWR), tick(4000)]);
        assert_eq!(got, [], "{bind:?}");
    }
    // 599 ms is still a single press
    let got = run(Bind::PLAIN, &[down(0, PWR), up(599, PWR)]);
    assert_eq!(got, [(599, Single(PWR))]);
}

#[test]
fn the_other_key_commits_a_pending_single_first() {
    let got = run(
        Bind::DOUBLE,
        &[
            down(0, BOOT),
            up(100, BOOT),
            down(200, PWR),
            up(300, PWR),
            tick(2000),
        ],
    );
    assert_eq!(got, [(200, Single(BOOT)), (600, Single(PWR))]);
}

#[test]
fn eager_keys_act_at_the_key_down() {
    let got = run(Bind::EAGER, &[down(0, PWR), up(100, PWR), tick(1000)]);
    assert_eq!(got, [(0, Press(PWR))]);
    // two fast presses are two presses
    let got = run(
        Bind::EAGER,
        &[down(0, PWR), up(100, PWR), down(150, PWR), up(250, PWR)],
    );
    assert_eq!(got, [(0, Press(PWR)), (150, Press(PWR))]);
    // with a double binding the second key-down is the double, not a press
    let got = run(
        Bind::EAGER_DOUBLE,
        &[
            down(0, BOOT),
            up(100, BOOT),
            down(250, BOOT),
            up(350, BOOT),
            tick(2000),
        ],
    );
    assert_eq!(got, [(0, Press(BOOT)), (250, Double(BOOT))]);
    // and a hold after an eager key-down is still a long press
    let got = run(
        Bind::EAGER_DOUBLE,
        &[down(0, BOOT), tick(700), up(900, BOOT)],
    );
    assert_eq!(
        got,
        [(0, Press(BOOT)), (600, Long(BOOT)), (900, LongUp(BOOT))]
    );
}

#[test]
fn a_click_during_a_refresh_is_read_from_its_stamps() {
    // The panel was busy for 700 ms: a double press made meanwhile arrives at once, stamped.
    let mut r = Recogniser::new();
    let b = Bind::DOUBLE;
    let mut got = r.edge(10, PWR, true, b);
    got.extend(r.edge(110, PWR, false, b));
    got.extend(r.edge(250, PWR, true, b));
    got.extend(r.edge(350, PWR, false, b));
    assert_eq!(got, [Double(PWR)]);
    // A tap whose release arrives late is still a tap (not a long press).
    let mut r = Recogniser::new();
    let mut got = r.edge(0, BOOT, true, Bind::PLAIN);
    got.extend(r.edge(400, BOOT, false, Bind::PLAIN));
    assert_eq!(got, [Single(BOOT)]);
}

#[test]
fn a_hold_across_a_refresh_is_a_long_press() {
    // Key-down seen, then nothing for 900 ms: the long press is due by the stamps, before the
    // release that arrives with it.
    let mut r = Recogniser::new();
    let mut got = r.edge(0, BOOT, true, Bind::DOUBLE);
    got.extend(r.edge(900, BOOT, false, Bind::DOUBLE));
    assert_eq!(got, [Long(BOOT), LongUp(BOOT)]);
}

#[test]
fn a_key_held_at_boot_is_ignored_until_released() {
    let got = run(
        Bind::DOUBLE,
        &[up(50, PWR), down(800, PWR), up(900, PWR), tick(2000)],
    );
    assert_eq!(got, [(1200, Single(PWR))]);
}

#[test]
fn a_swallowed_press_is_over() {
    // the press that cancelled the "Hey Grok" card does not go on to become a hold
    let mut r = Recogniser::new();
    assert_eq!(r.edge(0, BOOT, true, Bind::EAGER), [Press(BOOT)]);
    r.swallow(BOOT);
    assert_eq!(r.tick(1000), []);
    assert_eq!(r.edge(1200, BOOT, false, Bind::EAGER), []);
    assert_eq!(r.next_deadline(), None);
}

#[test]
fn deadlines_are_asked_for() {
    let mut r = Recogniser::new();
    r.edge(1000, PWR, true, Bind::DOUBLE);
    assert_eq!(r.next_deadline(), None);
    r.edge(1100, PWR, false, Bind::DOUBLE);
    assert_eq!(r.next_deadline(), Some(1400));
    r.edge(1200, BOOT, true, Bind::DOUBLE);
    // (the PWR single was committed by the other key)
    assert_eq!(r.next_deadline(), Some(1800));
    // a wrapping clock
    let mut r = Recogniser::new();
    let t0 = u32::MAX - 100;
    r.edge(t0, BOOT, true, Bind::DOUBLE);
    assert_eq!(r.tick(t0.wrapping_add(599)), []);
    assert_eq!(r.tick(t0.wrapping_add(600)), [Long(BOOT)]);
}

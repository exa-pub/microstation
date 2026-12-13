//! The button state machine under a simulated clock.

use epaper_1in54_v2_bsp::buttons::{Button, ButtonConfig, Buttons, Event, Key, Timed};

/// Drives the state machine the way the firmware task does: on every level change and at every
/// deadline it announces.
struct Rig {
    b: Buttons,
    now: u64,
    boot: bool,
    pwr: bool,
    out: Vec<Timed>,
}

impl Rig {
    fn new(cfg: ButtonConfig, boot: bool, pwr: bool) -> Self {
        let mut r = Rig {
            b: Buttons::new(cfg),
            now: 0,
            boot,
            pwr,
            out: Vec::new(),
        };
        r.poll();
        r
    }

    fn poll(&mut self) {
        let ev = self.b.update(self.now, self.boot, self.pwr);
        self.out.extend(ev);
    }

    /// Let time pass until `t`, calling `update` at every announced deadline on the way.
    fn run_until(&mut self, t: u64) {
        while let Some(d) = self.b.next_deadline() {
            if d > t {
                break;
            }
            assert!(d >= self.now, "deadline in the past");
            self.now = d;
            self.poll();
            if self.b.next_deadline() == Some(d) {
                panic!("deadline {d} did not advance");
            }
        }
        self.now = t;
    }

    fn set(&mut self, t: u64, boot: bool, pwr: bool) {
        self.run_until(t);
        self.boot = boot;
        self.pwr = pwr;
        self.poll();
    }

    fn events(&mut self) -> Vec<(Event, u64)> {
        self.out.drain(..).map(|t| (t.event, t.at_ms)).collect()
    }
}

const CFG: ButtonConfig = ButtonConfig::DEFAULT;

#[test]
fn mapping_is_boot_a_pwr_b() {
    let b = Buttons::new(CFG);
    assert_eq!(b.key_of(Button::Boot), Key::A);
    assert_eq!(b.key_of(Button::Pwr), Key::B);
    let b = Buttons::new(ButtonConfig {
        swap_keys: true,
        ..CFG
    });
    assert_eq!(b.key_of(Button::Boot), Key::B);
    assert_eq!(b.key_of(Button::Pwr), Key::A);
}

#[test]
fn short_press_gives_edges_with_the_time_of_the_level_change() {
    let mut r = Rig::new(CFG, false, false);
    r.set(1_000, true, false);
    r.set(1_150, false, false);
    r.run_until(2_000);
    assert_eq!(
        r.events(),
        vec![
            (Event::Down(Key::A), 1_000),
            (Event::Up(Key::A), 1_150),
            (Event::Short(Key::A), 1_150),
        ]
    );
    assert_eq!(r.b.next_deadline(), None);
}

#[test]
fn long_press_fires_once_while_held_and_suppresses_short() {
    let mut r = Rig::new(CFG, false, false);
    r.set(1_000, true, false);
    r.run_until(1_599);
    assert_eq!(r.events(), vec![(Event::Down(Key::A), 1_000)]);
    r.run_until(1_600);
    r.poll();
    assert_eq!(r.events(), vec![(Event::Long(Key::A), 1_600)]);
    r.set(5_000, false, false);
    r.run_until(6_000);
    assert_eq!(r.events(), vec![(Event::Up(Key::A), 5_000)]);
}

#[test]
fn bounce_is_ignored() {
    let mut r = Rig::new(CFG, false, false);
    // contact chatter for 12 ms, then down
    for (t, level) in [
        (100, true),
        (103, false),
        (105, true),
        (108, false),
        (112, true),
    ] {
        r.set(t, level, false);
    }
    r.run_until(400);
    // a glitch shorter than the debounce time while held
    r.set(400, false, false);
    r.set(410, true, false);
    // chatter on release
    for (t, level) in [(500, false), (504, true), (509, false)] {
        r.set(t, level, false);
    }
    r.run_until(1_000);
    assert_eq!(
        r.events(),
        vec![
            (Event::Down(Key::A), 112),
            (Event::Up(Key::A), 509),
            (Event::Short(Key::A), 509),
        ]
    );
}

#[test]
fn a_pulse_shorter_than_the_debounce_time_is_nothing() {
    let mut r = Rig::new(CFG, false, false);
    r.set(100, false, true);
    r.set(115, false, false);
    r.run_until(1_000);
    assert_eq!(r.events(), vec![]);
}

#[test]
fn both_buttons_are_independent() {
    let mut r = Rig::new(CFG, false, false);
    r.set(100, true, false);
    r.set(200, true, true);
    r.set(300, false, true);
    r.set(1_000, false, false);
    r.run_until(2_000);
    assert_eq!(
        r.events(),
        vec![
            (Event::Down(Key::A), 100),
            (Event::Down(Key::B), 200),
            (Event::Up(Key::A), 300),
            (Event::Short(Key::A), 300),
            (Event::Long(Key::B), 800),
            (Event::Up(Key::B), 1_000),
        ]
    );
}

#[test]
fn holding_pwr_requests_power_off_after_the_menu_long_press() {
    let mut r = Rig::new(CFG, false, false);
    r.set(10_000, false, true);
    r.run_until(20_000);
    assert_eq!(
        r.events(),
        vec![
            (Event::Down(Key::B), 10_000),
            (Event::Long(Key::B), 10_600),
            (Event::PowerOff, 13_000),
        ]
    );
    // still held: nothing more, no deadline pending
    assert_eq!(r.b.next_deadline(), None);
    r.set(21_000, false, false);
    r.run_until(22_000);
    assert_eq!(r.events(), vec![(Event::Up(Key::B), 21_000)]);
    // the next press starts from scratch
    r.set(30_000, false, true);
    r.set(30_100, false, false);
    r.run_until(31_000);
    assert_eq!(
        r.events(),
        vec![
            (Event::Down(Key::B), 30_000),
            (Event::Up(Key::B), 30_100),
            (Event::Short(Key::B), 30_100),
        ]
    );
}

#[test]
fn boot_never_requests_power_off() {
    let mut r = Rig::new(CFG, false, false);
    r.set(0, true, false);
    r.run_until(60_000);
    assert_eq!(
        r.events(),
        vec![(Event::Down(Key::A), 0), (Event::Long(Key::A), 600)]
    );
}

#[test]
fn power_off_hold_can_be_disabled() {
    let mut r = Rig::new(
        ButtonConfig {
            power_off_ms: 0,
            ..CFG
        },
        false,
        false,
    );
    r.set(0, false, true);
    r.run_until(60_000);
    assert_eq!(
        r.events(),
        vec![(Event::Down(Key::B), 0), (Event::Long(Key::B), 600)]
    );
}

#[test]
fn pwr_held_since_power_on_is_ignored_until_released() {
    // the user switches the device on by holding PWR and keeps holding
    let mut r = Rig::new(CFG, false, true);
    assert!(r.b.pwr_held_since_start());
    assert!(r.b.is_down(Button::Pwr));
    r.run_until(10_000);
    assert_eq!(
        r.events(),
        vec![],
        "no menu, no power-off from the power-on hold"
    );
    assert_eq!(r.b.next_deadline(), None);
    r.set(10_000, false, false);
    r.run_until(10_100);
    assert_eq!(r.events(), vec![]);
    assert!(!r.b.pwr_held_since_start());
    // from now on it is a normal key
    r.set(11_000, false, true);
    r.set(11_200, false, false);
    r.run_until(12_000);
    assert_eq!(
        r.events(),
        vec![
            (Event::Down(Key::B), 11_000),
            (Event::Up(Key::B), 11_200),
            (Event::Short(Key::B), 11_200),
        ]
    );
}

#[test]
fn late_polling_still_reports_the_right_times() {
    // The task was kept from running (it cannot be, with interrupts, but suppose): the events
    // carry the times things happened as far as the samples can tell, in order.
    let mut b = Buttons::new(CFG);
    b.update(0, false, false);
    assert!(b.update(1_000, true, false).is_empty()); // level seen, debounce pending
                                                      // next call only 2 s later, still down
    let ev: Vec<_> = b.update(3_000, true, false).into_iter().collect();
    assert_eq!(
        ev.iter().map(|t| (t.event, t.at_ms)).collect::<Vec<_>>(),
        vec![(Event::Down(Key::A), 1_000)]
    );
    // the long press is reported on the following call, with its own time
    let ev: Vec<_> = b.update(3_001, true, false).iter().collect();
    assert_eq!((ev[0].event, ev[0].at_ms), (Event::Long(Key::A), 1_600));
    assert_eq!(ev.len(), 1);
}

#[test]
fn events_container() {
    let mut b = Buttons::new(CFG);
    let e = b.update(0, false, false);
    assert!(e.is_empty());
    assert_eq!(e.len(), 0);
    b.update(100, true, true);
    let e = b.update(120, true, true);
    assert_eq!(e.len(), 2);
    assert_eq!(e.iter().count(), 2);
    let v: Vec<Timed> = e.into_iter().collect();
    assert_eq!(v[0].event, Event::Down(Key::A));
    assert_eq!(v[1].event, Event::Down(Key::B));
}

//! The lp5562 driver against m5emu's LP5562 model, as on the AtomS3R: W the backlight, R, G, B
//! the RGB LED.
//!
//! Modelled: enable, the channel map, each channel's duty (linear), reset. Not modelled: the
//! engines, the currents' effect, the 500 µs start-up.
use chips::led::lp5562::{Channel as Ch, Lp5562 as Model, ADDRESS};
use emutests::{shared, Bus, NoDelay, Shared};
use lp5562::{Channel, Lp5562};
use testkit::block_on;

fn driver() -> (Shared<Model>, Lp5562<Bus>) {
    let m = shared(Model::new());
    let drv = Lp5562::new(Bus::default().with(ADDRESS, &m), ADDRESS);
    (m, drv)
}

#[test]
fn backlight_on_w() {
    let (m, mut l) = driver();
    block_on(l.set_pwm(Channel::W, 255)).unwrap();
    assert_eq!(
        m.lock().unwrap().duty(Ch::W),
        0.0,
        "the chip is off before init"
    );
    block_on(l.init(&mut NoDelay)).unwrap();
    assert_eq!(m.lock().unwrap().duty(Ch::W), 1.0);
    block_on(l.set_pwm(Channel::W, 51)).unwrap();
    assert!((m.lock().unwrap().duty(Ch::W) - 0.2).abs() < 1e-9);
}

#[test]
fn rgb_channels_are_their_own() {
    let (m, mut l) = driver();
    block_on(l.init(&mut NoDelay)).unwrap();
    block_on(l.set_pwm(Channel::R, 255)).unwrap();
    block_on(l.set_pwm(Channel::B, 0)).unwrap();
    block_on(l.set_pwm(Channel::G, 0)).unwrap();
    let m = m.lock().unwrap();
    assert_eq!(
        (m.duty(Ch::R), m.duty(Ch::G), m.duty(Ch::B), m.duty(Ch::W)),
        (1.0, 0.0, 0.0, 0.0)
    );
}

#[test]
fn reset_needs_init_again() {
    let (m, mut l) = driver();
    block_on(l.init(&mut NoDelay)).unwrap();
    block_on(l.set_pwm(Channel::W, 255)).unwrap();
    block_on(l.reset()).unwrap();
    assert_eq!(m.lock().unwrap().duty(Ch::W), 0.0);
    block_on(l.set_current(Channel::W, 50)).unwrap();
    assert_eq!(m.lock().unwrap().regs[0x0F], 50);
}

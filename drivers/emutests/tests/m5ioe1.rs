//! The m5ioe1 driver against m5emu's M5IOE1 model: the StopWatch's and the Chain Captain's
//! lines, the StackChan's LED string.
//!
//! Modelled: mode, output, drive, pulls, inputs, PWM duty, the LED RAM and its latch. Not
//! modelled: the I2C idle sleep, PWM frequency, the firmware's need for time between transfers.
use chips::io_expander::m5ioe1::{M5ioe1 as Model, ADDRESS};
use chips::io_expander::IoExpander;
use chips::led::LedArray;
use emutests::{shared, Bus, NoDelay, Shared};
use m5ioe1::{rgb565, M5ioe1, Pulls};
use testkit::block_on;

/// The StopWatch's outputs (xiaozhi): IO3 codec power, IO4 touch reset, IO5 AMOLED reset, IO8
/// AMOLED power, IO9 motor, IO10 amplifier (pin n is IO(n + 1)).
const CODEC: u8 = 2;
const TOUCH_RESET: u8 = 3;
const AMOLED_RESET: u8 = 4;
const AMOLED_POWER: u8 = 7;
const MOTOR: u8 = 8;
const AMP: u8 = 9;

fn expander(m: Model, addr: u8) -> (Shared<Model>, M5ioe1<Bus, NoDelay>) {
    let m = shared(m);
    let drv = M5ioe1::new(Bus::default().with(addr, &m), addr, NoDelay);
    (m, drv)
}

#[test]
fn stopwatch_power_up() {
    let (m, mut x) = expander(Model::new(), ADDRESS);
    assert_ne!(block_on(x.begin()).unwrap(), 0);
    let outputs = [CODEC, TOUCH_RESET, AMOLED_RESET, AMOLED_POWER, MOTOR, AMP]
        .iter()
        .fold(0u16, |a, p| a | 1 << p);
    block_on(x.init(outputs, 0, Pulls::default())).unwrap();
    for p in [AMOLED_POWER, CODEC, AMOLED_RESET, TOUCH_RESET] {
        assert_eq!(m.lock().unwrap().output(p), Some(false));
        block_on(x.set_pin(p, true)).unwrap();
    }
    let m = m.lock().unwrap();
    for p in [AMOLED_POWER, CODEC, AMOLED_RESET, TOUCH_RESET] {
        assert_eq!(m.output(p), Some(true), "IO{}", p + 1);
    }
    assert_eq!((m.output(MOTOR), m.output(AMP)), (Some(false), Some(false)));
    assert_eq!(m.output(0), None);
}

/// Push-pull: a high output stays high where the board would pull an open drain one low.
#[test]
fn outputs_are_push_pull() {
    let (m, mut x) = expander(Model::new(), ADDRESS);
    m.lock().unwrap().set_input(AMP, false);
    block_on(x.init(1 << AMP, 1 << AMP, Pulls::default())).unwrap();
    assert!(block_on(x.pin(AMP)).unwrap());
}

#[test]
fn inputs_with_pulls() {
    let (m, mut x) = expander(Model::new(), ADDRESS);
    block_on(x.init(
        0,
        0,
        Pulls {
            up: 1 << 5,
            down: 0,
        },
    ))
    .unwrap();
    assert!(block_on(x.pin(5)).unwrap(), "pulled up");
    m.lock().unwrap().set_input(5, false);
    assert!(!block_on(x.pin(5)).unwrap());
    m.lock().unwrap().set_input(12, true);
    assert_eq!(block_on(x.pins()).unwrap(), 1 << 12);
}

/// The Chain Captain's backlight on channel 3 (IO11), at half.
#[test]
fn pwm_duty() {
    let (m, mut x) = expander(Model::new(), ADDRESS);
    block_on(x.set_pwm(3, Some(2048))).unwrap();
    let duty = m.lock().unwrap().pwm(2).unwrap();
    assert!((duty - 0.5).abs() < 0.001, "{duty}");
    block_on(x.set_pwm(3, None)).unwrap();
    assert_eq!(m.lock().unwrap().pwm(2), None);
}

/// The StackChan's ring of 12 on its base (0x6F).
#[test]
fn stackchan_ring() {
    let (m, mut x) = expander(Model::with_leds(12), 0x6F);
    let mut ring = [rgb565(0, 0, 0); 12];
    ring[0] = rgb565(255, 0, 0);
    ring[11] = rgb565(0, 0, 255);
    block_on(x.set_leds(&ring)).unwrap();
    let c = m.lock().unwrap().colors();
    assert_eq!((c[0], c[1], c[11]), ([255, 0, 0], [0, 0, 0], [0, 0, 255]));
}

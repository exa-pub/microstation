use m5ioe1::{rgb565, M5ioe1, ModifyError, Pulls};
use testkit::{block_on, BusFault, CountDelay, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x4F;

fn chip(bus: &RegI2c) -> (M5ioe1<RegI2c, CountDelay>, CountDelay) {
    let d = CountDelay::default();
    (M5ioe1::new(bus.clone(), ADDR, d.clone()), d)
}

#[test]
fn begin_reads_the_uid_and_stops_the_idle_sleep() {
    let bus = RegI2c::with_device(ADDR);
    bus.set(ADDR, 0x00, 0x5D);
    bus.set(ADDR, 0x01, 0x1E);
    bus.set(ADDR, 0x23, 0x47);
    let (mut x, d) = chip(&bus);
    assert_eq!(block_on(x.begin()).unwrap(), 0x1E5D);
    assert_eq!(bus.get(ADDR, 0x23), 0x00);
    assert_eq!(*d.0.borrow(), 2 * 500_000, "500 µs after each transfer");
}

/// The StopWatch (xiaozhi): IO3 codec power, IO4 touch reset, IO5 AMOLED reset, IO8 AMOLED
/// power, IO9 motor, IO10 amplifier, all outputs, held off.
#[test]
fn init_writes_pairs_latches_first_and_mode_last() {
    let bus = RegI2c::with_device(ADDR);
    let (mut x, _) = chip(&bus);
    let outputs = 0b11_1001_1100;
    block_on(x.init(
        outputs,
        0,
        Pulls {
            up: 0x0001 | 0x0004,
            down: 0,
        },
    ))
    .unwrap();
    let t: Vec<Vec<u8>> = bus
        .0
        .borrow()
        .transactions
        .iter()
        .map(|t| t.1.clone())
        .collect();
    assert_eq!(
        t,
        vec![
            vec![0x05, 0x00, 0x00],
            vec![0x13, 0x00, 0x00],
            vec![0x09, 0x01, 0x00], // IO3 is an output: no pull
            vec![0x0B, 0x00, 0x00],
            vec![0x03, 0x9C, 0x03],
        ]
    );
}

#[test]
fn set_pin_changes_one_byte_of_the_pair() {
    let bus = RegI2c::with_device(ADDR);
    let (mut x, _) = chip(&bus);
    block_on(x.set_pin(7, true)).unwrap(); // IO8
    block_on(x.set_pin(9, true)).unwrap(); // IO10
    block_on(x.set_pin(13, true)).unwrap(); // IO14
    block_on(x.set_pin(13, false)).unwrap();
    assert_eq!((bus.get(ADDR, 0x05), bus.get(ADDR, 0x06)), (0x80, 0x02));
    bus.set(ADDR, 0x07, 0x81);
    bus.set(ADDR, 0x08, 0xE2); // bits above IO14 are not pins
    assert_eq!(block_on(x.pins()).unwrap(), 0x2281);
    assert!(block_on(x.pin(9)).unwrap());
    assert!(!block_on(x.pin(8)).unwrap());
}

/// The Chain Captain's backlight on PWM channel 3, its RGB LED on 4, 2, 1.
#[test]
fn pwm_channels() {
    let bus = RegI2c::with_device(ADDR);
    let (mut x, _) = chip(&bus);
    block_on(x.set_pwm_hz(1000)).unwrap();
    block_on(x.set_pwm(3, Some(2048))).unwrap();
    block_on(x.set_pwm(1, Some(5000))).unwrap();
    block_on(x.set_pwm(4, None)).unwrap();
    assert_eq!((bus.get(ADDR, 0x25), bus.get(ADDR, 0x26)), (0xE8, 0x03));
    assert_eq!((bus.get(ADDR, 0x1F), bus.get(ADDR, 0x20)), (0x00, 0x88));
    assert_eq!(
        (bus.get(ADDR, 0x1B), bus.get(ADDR, 0x1C)),
        (0xFF, 0x8F),
        "clamped"
    );
    assert_eq!((bus.get(ADDR, 0x21), bus.get(ADDR, 0x22)), (0x00, 0x00));
}

#[test]
fn leds_go_to_the_ram_then_latch() {
    assert_eq!(rgb565(255, 0, 0), 0xF800);
    assert_eq!(rgb565(0, 255, 0), 0x07E0);
    assert_eq!(rgb565(0, 0, 255), 0x001F);
    let bus = ScriptI2c::default();
    let mut x = M5ioe1::new(bus.clone(), ADDR, CountDelay::default());
    block_on(x.set_leds(&[0xF800, 0x07E0])).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x30, 0x00, 0xF8, 0xE0, 0x07]),
            I2cOp::Write(ADDR, vec![0x24, 0x42]),
        ]
    );
    let bus = ScriptI2c::default();
    let mut x = M5ioe1::new(bus.clone(), ADDR, CountDelay::default());
    block_on(x.set_leds(&[0x1234; 40])).unwrap();
    assert_eq!(bus.ops()[1], I2cOp::Write(ADDR, vec![0x24, 0x40 | 32]));
}

#[test]
fn faults() {
    let bus = RegI2c::default();
    let (mut x, _) = chip(&bus);
    assert_eq!(block_on(x.begin()), Err(BusFault));
    assert_eq!(
        block_on(x.set_pin(0, true)),
        Err(ModifyError::Read(BusFault))
    );
    assert!(bus.0.borrow().writes.is_empty());
}

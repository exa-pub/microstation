use ch32v003_io::{Ch32v003Io, Regs};
use testkit::{block_on, BusFault, I2cOp, ScriptI2c};

const ADDR: u8 = 0x24;

fn writes(bus: &ScriptI2c) -> Vec<Vec<u8>> {
    bus.ops()
        .into_iter()
        .filter_map(|o| match o {
            I2cOp::Write(_, b) if b.len() == 2 => Some(b),
            _ => None,
        })
        .collect()
}

#[test]
fn init_writes_direction_then_output() {
    let bus = ScriptI2c::default();
    let mut x = Ch32v003Io::new(bus.clone(), ADDR);
    // the Waveshare ESP32-S3-CAM: P0, P1 (resets), P3 (camera PWDN), P4 (amplifier), P6 (LED)
    block_on(x.init(0x5b, 0x00)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x02, 0x5b]),
            I2cOp::Write(ADDR, vec![0x03, 0x00]),
        ]
    );
    assert_eq!(
        x.regs(),
        Regs {
            direction: 0x5b,
            output: 0x00
        }
    );
}

#[test]
fn set_pin_writes_the_whole_output_from_the_copy_without_reading() {
    let bus = ScriptI2c::default();
    let mut x = Ch32v003Io::new(bus.clone(), ADDR);
    block_on(x.init(0x5b, 0x00)).unwrap();
    block_on(x.set_pin(0, true)).unwrap();
    block_on(x.set_pin(1, true)).unwrap();
    block_on(x.set_pin(4, true)).unwrap();
    block_on(x.set_pin(1, false)).unwrap();
    assert_eq!(
        writes(&bus)[2..],
        [
            vec![0x03, 0x01],
            vec![0x03, 0x03],
            vec![0x03, 0x13],
            vec![0x03, 0x11]
        ]
    );
    assert!(bus.ops().iter().all(|o| !matches!(o, I2cOp::Read(..))));
}

#[test]
fn the_copy_carries_over_to_a_new_driver() {
    let bus = ScriptI2c::default();
    let mut x = Ch32v003Io::new(bus.clone(), ADDR);
    block_on(x.init(0xff, 0x40)).unwrap();
    let regs = x.regs();
    let mut y = Ch32v003Io::with_regs(bus.clone(), ADDR, regs);
    block_on(y.set_pin(0, true)).unwrap();
    assert_eq!(writes(&bus).last().unwrap(), &vec![0x03, 0x41]);
}

#[test]
fn a_failed_write_leaves_the_copy() {
    let bus = ScriptI2c::default();
    let mut x = Ch32v003Io::new(bus.clone(), ADDR);
    block_on(x.init(0x03, 0x01)).unwrap();
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(block_on(x.set_pin(1, true)), Err(BusFault));
    assert_eq!(x.regs().output, 0x01);
    block_on(x.set_pin(0, false)).unwrap();
    assert_eq!(writes(&bus).last().unwrap(), &vec![0x03, 0x00]);
}

#[test]
fn pins_pwm_and_adc() {
    let bus = ScriptI2c::default();
    let mut x = Ch32v003Io::new(bus.clone(), ADDR);
    bus.answer(&[0b1011_1111]);
    assert!(!block_on(x.pin(6)).unwrap());
    bus.answer(&[0xa5]);
    assert_eq!(block_on(x.pins()).unwrap(), 0xa5);
    block_on(x.set_pwm(200)).unwrap();
    bus.answer(&[0xa5, 0x02]);
    assert_eq!(block_on(x.adc()).unwrap(), 0x2a5);
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x04]),
            I2cOp::Read(ADDR, 1),
            I2cOp::Write(ADDR, vec![0x04]),
            I2cOp::Read(ADDR, 1),
            I2cOp::Write(ADDR, vec![0x05, 200]),
            I2cOp::Write(ADDR, vec![0x06]),
            I2cOp::Read(ADDR, 2),
        ]
    );
}

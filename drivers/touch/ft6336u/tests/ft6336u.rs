use ft6336u::{Ft6336u, Touches};
use testkit::{block_on, BusFault, I2cOp, ScriptI2c};

const ADDR: u8 = 0x38;

#[test]
fn read_is_one_burst_from_register_2() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x01, 0x81, 0x2C, 0x00, 0xEF]);
    let mut t = Ft6336u::new(bus.clone(), ADDR);
    let r = block_on(t.read()).unwrap();
    assert_eq!(
        r,
        Touches {
            count: 1,
            x: 300,
            y: 239
        }
    );
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(ADDR, vec![0x02]), I2cOp::Read(ADDR, 5)]
    );
}

#[test]
fn flag_and_id_bits_are_masked_off() {
    let bus = ScriptI2c::default();
    // upper nibbles set everywhere: gesture/count high bits, event flag, touch id
    bus.answer(&[0xF2, 0xFA, 0xBC, 0xF1, 0x23]);
    let mut t = Ft6336u::new(bus.clone(), ADDR);
    assert_eq!(
        block_on(t.read()).unwrap(),
        Touches {
            count: 2,
            x: 0xABC,
            y: 0x123
        }
    );
}

#[test]
fn lift_off_reports_zero_touches() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x00, 0x40, 0x10, 0x00, 0x20]);
    let mut t = Ft6336u::new(bus.clone(), ADDR);
    assert_eq!(block_on(t.read()).unwrap().count, 0);
}

#[test]
fn bus_error_is_returned() {
    let bus = ScriptI2c::default();
    bus.0.borrow_mut().fail_at = Some(0);
    let mut t = Ft6336u::new(bus.clone(), ADDR);
    assert_eq!(block_on(t.read()), Err(BusFault));
    let _ = t.release();
}

use tca9555::{ModifyError, Tca9555};
use testkit::{block_on, BusFault, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x20;

#[test]
fn init_writes_the_pairs_output_then_polarity_then_config() {
    let bus = ScriptI2c::default();
    let mut x = Tca9555::new(bus.clone(), ADDR);
    // the ATK-DNESP32S3 (xiaozhi): configuration 0x03 / 0xF0, P0.2 (amplifier, low = on) high
    block_on(x.init(!0xF003, 0x0004)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x02, 0x04, 0x00]),
            I2cOp::Write(ADDR, vec![0x04, 0x00, 0x00]),
            I2cOp::Write(ADDR, vec![0x06, 0x03, 0xF0]),
        ]
    );
}

#[test]
fn set_pin_changes_one_latch_of_its_port() {
    let bus = RegI2c::with_device(ADDR);
    bus.set(ADDR, 0x02, 0x01);
    bus.set(ADDR, 0x03, 0x80);
    let mut x = Tca9555::new(bus.clone(), ADDR);
    block_on(x.set_pin(2, true)).unwrap();
    block_on(x.set_pin(9, true)).unwrap();
    block_on(x.set_pin(15, false)).unwrap();
    assert_eq!(bus.writes_to(ADDR), vec![(0x02, 0x05), (0x03, 0x82), (0x03, 0x02)]);
}

#[test]
fn pins_read_both_inputs_in_one_transfer() {
    let bus = ScriptI2c::default();
    let mut x = Tca9555::new(bus.clone(), 0x21);
    bus.answer(&[0x01, 0x80]);
    assert_eq!(block_on(x.pins()).unwrap(), 0x8001);
    bus.answer(&[0x10]);
    assert!(block_on(x.pin(12)).unwrap());
    bus.answer(&[0x10]);
    assert!(!block_on(x.pin(3)).unwrap());
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(0x21, vec![0x00]),
            I2cOp::Read(0x21, 2),
            I2cOp::Write(0x21, vec![0x01]),
            I2cOp::Read(0x21, 1),
            I2cOp::Write(0x21, vec![0x00]),
            I2cOp::Read(0x21, 1),
        ]
    );
}

#[test]
fn modify_retries_a_read_once_and_writes_nothing_when_both_fail() {
    let bus = ScriptI2c::default();
    bus.0.borrow_mut().fail_at = Some(0);
    bus.answer(&[0xf0]);
    let mut x = Tca9555::new(bus.clone(), ADDR);
    block_on(x.set_pin(8, true)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x03]),
            I2cOp::Read(ADDR, 1),
            I2cOp::Write(ADDR, vec![0x03, 0xf1]),
        ]
    );

    let bus = RegI2c::default(); // nothing answers
    let mut x = Tca9555::new(bus.clone(), ADDR);
    assert_eq!(block_on(x.set_pin(0, true)), Err(ModifyError::Read(BusFault)));
    assert!(bus.0.borrow().writes.is_empty());
    assert_eq!(block_on(x.init(0x0001, 0)), Err(BusFault));
}

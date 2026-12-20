use tca9554::{ModifyError, Tca9554, Variant};
use testkit::{block_on, BusFault, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x20;

#[test]
fn init_writes_output_then_polarity_then_config() {
    for variant in [Variant::Tca9554, Variant::Pca9557] {
        let bus = ScriptI2c::default();
        let mut x = Tca9554::new(bus.clone(), ADDR, variant);
        // the Waveshare ESP32-S3-Touch-LCD-3.5: EXIO0, EXIO1 (panel reset) and EXIO7 (amplifier)
        // outputs, held low
        block_on(x.init(0x83, 0x00)).unwrap();
        assert_eq!(
            bus.ops(),
            vec![
                I2cOp::Write(ADDR, vec![0x01, 0x00]),
                I2cOp::Write(ADDR, vec![0x02, 0x00]),
                I2cOp::Write(ADDR, vec![0x03, 0x7c]),
            ],
            "{variant:?}"
        );
    }
}

#[test]
fn set_pin_changes_one_output_latch() {
    let bus = RegI2c::with_device(ADDR);
    let mut x = Tca9554::new(bus.clone(), ADDR, Variant::Tca9554);
    bus.set(ADDR, 0x01, 0x01);
    block_on(x.set_pin(1, true)).unwrap();
    block_on(x.set_pin(7, true)).unwrap();
    assert_eq!(bus.get(ADDR, 0x01), 0x83);
    block_on(x.set_pin(0, false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x01), 0x82);
    assert_eq!(
        bus.writes_to(ADDR),
        vec![(0x01, 0x03), (0x01, 0x83), (0x01, 0x82)]
    );
}

#[test]
fn pins_read_the_input_register() {
    let bus = ScriptI2c::default();
    let mut x = Tca9554::new(bus.clone(), 0x19, Variant::Pca9557);
    bus.answer(&[0b0010_0100]);
    assert_eq!(block_on(x.pins()).unwrap(), 0x24);
    bus.answer(&[0b0010_0100]);
    assert!(block_on(x.pin(5)).unwrap());
    bus.answer(&[0b0010_0100]);
    assert!(!block_on(x.pin(4)).unwrap());
    assert_eq!(
        bus.ops()[..2],
        [I2cOp::Write(0x19, vec![0x00]), I2cOp::Read(0x19, 1)]
    );
}

#[test]
fn modify_retries_a_read_once_and_writes_nothing_when_both_fail() {
    let bus = ScriptI2c::default();
    bus.0.borrow_mut().fail_at = Some(0);
    bus.answer(&[0xf0]);
    let mut x = Tca9554::new(bus.clone(), ADDR, Variant::Tca9554);
    block_on(x.set_pin(0, true)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x01]),
            I2cOp::Read(ADDR, 1),
            I2cOp::Write(ADDR, vec![0x01, 0xf1]),
        ]
    );

    let bus = RegI2c::default(); // nothing answers
    let mut x = Tca9554::new(bus.clone(), ADDR, Variant::Tca9554);
    assert_eq!(
        block_on(x.set_pin(0, true)),
        Err(ModifyError::Read(BusFault))
    );
    assert!(bus.0.borrow().writes.is_empty());
}

#[test]
fn a_failed_write_is_reported() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x00]);
    bus.0.borrow_mut().fail_at = Some(1);
    let mut x = Tca9554::new(bus.clone(), ADDR, Variant::Tca9554);
    assert_eq!(
        block_on(x.set_pin(3, true)),
        Err(ModifyError::Write(BusFault))
    );
    bus.0.borrow_mut().fail_at = Some(1);
    assert_eq!(block_on(x.init(0x01, 0x00)), Err(BusFault));
}

use aw9523b::{dim_reg, Aw9523b, ModifyError, CHIP_ID};
use testkit::{block_on, BusFault, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x58;

/// The CoreS3 (m5emu's wiring): P0.0 touch reset, P0.1 bus 5 V, P0.2 amplifier reset, P1.1 LCD
/// reset, P1.7 boost; P1.2 (the touch interrupt) and P1.3 inputs.
const CORES3_OUTPUTS: u16 = 0b1111_0011_1111_1111;

#[test]
fn init_writes_latches_then_gcr_mode_and_direction() {
    let bus = RegI2c::with_device(ADDR);
    block_on(Aw9523b::new(bus.clone(), ADDR).init(CORES3_OUTPUTS, 0x0000)).unwrap();
    assert_eq!(
        bus.writes_to(ADDR),
        vec![
            (0x02, 0x00),
            (0x03, 0x00),
            (0x11, 0x10),
            (0x12, 0xFF),
            (0x13, 0xFF),
            (0x04, 0x00),
            (0x05, 0x0C),
        ]
    );
    // one register per transfer
    assert!(bus.0.borrow().transactions.iter().all(|t| t.1.len() == 2));
}

#[test]
fn set_pin_changes_one_latch_of_its_port() {
    let bus = RegI2c::with_device(ADDR);
    let mut x = Aw9523b::new(bus.clone(), ADDR);
    block_on(x.set_pin(9, true)).unwrap(); // P1.1: the LCD out of reset
    block_on(x.set_pin(2, true)).unwrap(); // P0.2: the amplifier
    block_on(x.set_pin(15, true)).unwrap();
    block_on(x.set_pin(9, false)).unwrap();
    assert_eq!((bus.get(ADDR, 0x02), bus.get(ADDR, 0x03)), (0x04, 0x80));
}

#[test]
fn pins_read_both_ports() {
    let bus = ScriptI2c::default();
    let mut x = Aw9523b::new(bus.clone(), ADDR);
    bus.answer(&[0x81]);
    bus.answer(&[0x04]);
    assert_eq!(block_on(x.pins()).unwrap(), 0x0481);
    bus.answer(&[0x04]);
    assert!(block_on(x.pin(10)).unwrap());
    assert_eq!(
        bus.ops()[4..],
        [I2cOp::Write(ADDR, vec![0x01]), I2cOp::Read(ADDR, 1)]
    );
    bus.answer(&[CHIP_ID]);
    assert_eq!(block_on(x.chip_id()).unwrap(), 0x23);
}

#[test]
fn led_registers_follow_the_datasheet_map() {
    assert_eq!(dim_reg(0), 0x24);
    assert_eq!(dim_reg(7), 0x2B);
    assert_eq!(dim_reg(8), 0x20);
    assert_eq!(dim_reg(11), 0x23);
    assert_eq!(dim_reg(12), 0x2C);
    assert_eq!(dim_reg(15), 0x2F);
    let bus = RegI2c::with_device(ADDR);
    bus.set(ADDR, 0x13, 0xFF);
    let mut x = Aw9523b::new(bus.clone(), ADDR);
    block_on(x.set_led(13, Some(40))).unwrap();
    assert_eq!(bus.get(ADDR, 0x2D), 40);
    assert_eq!(bus.get(ADDR, 0x13), 0xDF, "P1.5 in LED mode");
    block_on(x.set_led_step(13, 200)).unwrap();
    assert_eq!(bus.get(ADDR, 0x2D), 200);
    block_on(x.set_led(13, None)).unwrap();
    assert_eq!(bus.get(ADDR, 0x13), 0xFF);
    // the current before the mode
    let w = bus.writes_to(ADDR);
    assert_eq!(w[..2], [(0x2D, 40), (0x13, 0xDF)]);
}

#[test]
fn faults() {
    let bus = RegI2c::default();
    let mut x = Aw9523b::new(bus.clone(), ADDR);
    assert_eq!(block_on(x.init(0, 0)), Err(BusFault));
    assert_eq!(
        block_on(x.set_pin(0, true)),
        Err(ModifyError::Read(BusFault))
    );
    assert!(bus.0.borrow().writes.is_empty());

    let bus = ScriptI2c::default();
    bus.0.borrow_mut().fail_at = Some(0);
    bus.answer(&[0x10]);
    let mut x = Aw9523b::new(bus.clone(), ADDR);
    block_on(x.set_pin(8, true)).unwrap(); // the read is tried again
    assert_eq!(
        bus.ops().last(),
        Some(&I2cOp::Write(ADDR, vec![0x03, 0x11]))
    );
}

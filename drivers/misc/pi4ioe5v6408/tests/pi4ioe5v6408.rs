use pi4ioe5v6408::{ModifyError, Pi4ioe5v6408, Pulls, MANUFACTURER};
use testkit::{block_on, BusFault, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x43;

#[test]
fn init_writes_state_pulls_release_then_direction() {
    let bus = RegI2c::with_device(ADDR);
    let mut x = Pi4ioe5v6408::new(bus.clone(), ADDR);
    // the Echo Base: p0 (the amplifier) an output, held low; p3 an input pulled up
    block_on(x.init(
        0x01,
        0x00,
        Pulls {
            up: 0x08,
            down: 0x01,
        },
    ))
    .unwrap();
    assert_eq!(
        bus.writes_to(ADDR),
        vec![
            (0x05, 0x00),
            (0x0D, 0x08),
            (0x0B, 0x08), // no pull on an output
            (0x07, 0xFE),
            (0x03, 0x01),
        ]
    );
}

#[test]
fn set_pin_and_inputs() {
    let bus = RegI2c::with_device(ADDR);
    let mut x = Pi4ioe5v6408::new(bus.clone(), ADDR);
    block_on(x.set_pin(0, true)).unwrap();
    block_on(x.set_pin(6, true)).unwrap();
    block_on(x.set_pin(0, false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x05), 0x40);
    bus.set(ADDR, 0x0F, 0x88);
    assert_eq!(block_on(x.pins()).unwrap(), 0x88);
    assert!(block_on(x.pin(3)).unwrap());
    assert!(!block_on(x.pin(2)).unwrap());
    bus.set(ADDR, 0x13, 0x08);
    assert_eq!(block_on(x.take_interrupts()).unwrap(), 0x08);
}

#[test]
fn device_id_reads_register_1() {
    let bus = ScriptI2c::default();
    bus.answer(&[0xA2]);
    let mut x = Pi4ioe5v6408::new(bus.clone(), ADDR);
    assert_eq!(block_on(x.device_id()).unwrap() >> 5, MANUFACTURER);
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(ADDR, vec![0x01]), I2cOp::Read(ADDR, 1)]
    );
}

#[test]
fn faults() {
    let bus = RegI2c::default();
    let mut x = Pi4ioe5v6408::new(bus.clone(), ADDR);
    assert_eq!(block_on(x.init(1, 0, Pulls::default())), Err(BusFault));
    assert_eq!(
        block_on(x.set_pin(0, true)),
        Err(ModifyError::Read(BusFault))
    );
    assert!(bus.0.borrow().writes.is_empty());
}

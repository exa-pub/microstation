use st77922::{Point, St77922, ADDR};
use testkit::{block_on, I2cOp, ScriptI2c};

#[test]
fn probe_then_info_then_records() {
    let bus = ScriptI2c::default();
    let mut t = St77922::new(bus.clone(), ADDR);
    bus.answer(&[2]);
    assert_eq!(block_on(t.probe()), Ok(2));
    bus.answer(&[0x00]);
    assert!(!block_on(t.read()).unwrap().pressed());
    bus.answer(&[0x08]);
    bus.answer(&[0x81, 0x2C, 0x01, 0xD6, 0, 0, 0, 0x00, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        block_on(t.read()).unwrap().points(),
        [Point {
            id: 0,
            x: 300,
            y: 470
        }]
    );
    let w = |b: &[u8]| I2cOp::Write(ADDR, b.to_vec());
    assert_eq!(
        bus.ops(),
        [
            w(&[0x00, 0x09]),
            I2cOp::Read(ADDR, 1),
            w(&[0x00, 0x10]),
            I2cOp::Read(ADDR, 1),
            w(&[0x00, 0x10]),
            I2cOp::Read(ADDR, 1),
            w(&[0x00, 0x14]),
            I2cOp::Read(ADDR, 14),
        ]
    );
}

#[test]
fn an_odd_count_keeps_one_record() {
    let bus = ScriptI2c::default();
    let mut t = St77922::new(bus.clone(), ADDR);
    bus.answer(&[0xFF]);
    block_on(t.probe()).unwrap();
    bus.answer(&[0x08]);
    bus.answer(&[0x80, 1, 0, 2, 0, 0, 0]);
    assert_eq!(
        block_on(t.read()).unwrap().points(),
        [Point { id: 0, x: 1, y: 2 }]
    );
}

use axs15231b::{decode, Axs15231b, Point, ADDR, READ};
use testkit::{block_on, I2cOp, ScriptI2c};

#[test]
fn the_read_command_then_the_report() {
    let bus = ScriptI2c::default();
    bus.answer(&[0, 1, 0x80, 171, 0x02, 0x7F, 0, 0]);
    let mut t = Axs15231b::new(bus.clone(), ADDR);
    assert_eq!(
        block_on(t.read()).unwrap().points(),
        [Point {
            id: 0,
            x: 171,
            y: 639
        }]
    );
    assert_eq!(
        bus.ops(),
        [I2cOp::Write(ADDR, READ.to_vec()), I2cOp::Read(ADDR, 8)]
    );
    assert_eq!(&READ[..8], [0xB5, 0xAB, 0xA5, 0x5A, 0, 0, 0, 8]);
}

#[test]
fn counts_outside_one_to_four_are_released() {
    for n in [0u8, 5, 0xFF] {
        assert!(!decode(&[0, n, 0, 1, 0, 1, 0, 0]).pressed(), "{n}");
    }
    assert!(decode(&[0, 4, 0, 1, 0, 1, 0, 0]).pressed());
}

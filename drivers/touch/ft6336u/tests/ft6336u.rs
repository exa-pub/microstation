use ft6336u::{FirstPoint, Ft6336u, Point};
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
        FirstPoint {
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
        FirstPoint {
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

#[test]
fn chip_id_is_read_from_0xa3() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x14]);
    assert_eq!(
        block_on(Ft6336u::new(bus.clone(), ADDR).chip_id()),
        Ok(0x14)
    );
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(ADDR, vec![0xA3]), I2cOp::Read(ADDR, 1)]
    );
}

#[test]
fn touches_read_count_and_records_in_one_burst() {
    let bus = ScriptI2c::default();
    // two fingers: id 0 contact at (300, 239), id 1 down at (5, 6)
    bus.answer(&[
        0x02, 0x81, 0x2C, 0x00, 0xEF, 0x40, 0x10, 0x00, 0x05, 0x10, 0x06, 0x40, 0x10,
    ]);
    let mut t = Ft6336u::new(bus.clone(), ADDR);
    let r = block_on(t.touches::<2>()).unwrap();
    assert_eq!(
        r.points(),
        &[
            Point {
                id: 0,
                x: 300,
                y: 239
            },
            Point { id: 1, x: 5, y: 6 }
        ]
    );
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(ADDR, vec![0x02]), I2cOp::Read(ADDR, 13)]
    );
}

#[test]
fn five_records_at_most_and_lifted_ones_are_left_out() {
    let bus = ScriptI2c::default();
    let mut b = vec![0x03];
    for (i, ev) in [(0u8, 2u8), (1, 1), (2, 0)] {
        b.extend_from_slice(&[ev << 6, 10 + i, i << 4, 20 + i, 0, 0]);
    }
    b.resize(31, 0xFF);
    bus.answer(&b);
    let r = block_on(Ft6336u::new(bus.clone(), ADDR).touches::<8>()).unwrap();
    assert_eq!(
        r.points(),
        &[
            Point {
                id: 0,
                x: 10,
                y: 20
            },
            Point {
                id: 2,
                x: 12,
                y: 22
            }
        ]
    );
    assert_eq!(bus.ops()[1], I2cOp::Read(ADDR, 31));
}

#[test]
fn a_count_above_five_reads_as_released() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x0F, 0, 0, 0, 0, 0, 0]);
    assert!(!block_on(Ft6336u::new(bus, ADDR).touches::<1>())
        .unwrap()
        .pressed());
}

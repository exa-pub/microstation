use bm8563::{Bm8563, DateTime};
use testkit::{block_on, BusFault, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x51;

fn dt(year: u16, month: u8, day: u8, weekday: u8, hour: u8, minute: u8, second: u8) -> DateTime {
    DateTime {
        year,
        month,
        day,
        weekday,
        hour,
        minute,
        second,
    }
}

#[test]
fn write_is_one_bcd_frame_from_register_2() {
    let bus = ScriptI2c::default();
    let mut r = Bm8563::new(bus.clone(), ADDR);
    block_on(r.write(&dt(2026, 12, 20, 0, 23, 59, 58))).unwrap();
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(
            ADDR,
            vec![0x02, 0x58, 0x59, 0x23, 0x20, 0x00, 0x12, 0x26]
        )]
    );
}

#[test]
fn weekday_is_written_as_given() {
    let bus = ScriptI2c::default();
    let mut r = Bm8563::new(bus.clone(), ADDR);
    block_on(r.write(&dt(2000, 1, 1, 6, 0, 0, 0))).unwrap();
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(
            ADDR,
            vec![0x02, 0x00, 0x00, 0x00, 0x01, 0x06, 0x01, 0x00]
        )]
    );
}

#[test]
fn year_is_clamped_to_the_chips_century() {
    let bus = ScriptI2c::default();
    let mut r = Bm8563::new(bus.clone(), ADDR);
    block_on(r.write(&dt(1999, 1, 1, 0, 0, 0, 0))).unwrap();
    block_on(r.write(&dt(2150, 1, 1, 0, 0, 0, 0))).unwrap();
    let years: Vec<u8> = bus
        .ops()
        .iter()
        .map(|o| match o {
            I2cOp::Write(_, b) => b[7],
            _ => unreachable!(),
        })
        .collect();
    assert_eq!(years, vec![0x00, 0x99]);
}

#[test]
fn read_is_one_burst_and_decodes_bcd() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x07, 0x45, 0x13, 0x09, 0x03, 0x11, 0x24]);
    let mut r = Bm8563::new(bus.clone(), ADDR);
    assert_eq!(
        block_on(r.read()).unwrap(),
        Some(dt(2024, 11, 9, 3, 13, 45, 7))
    );
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(ADDR, vec![0x02]), I2cOp::Read(ADDR, 7)]
    );
}

#[test]
fn read_masks_the_unused_and_flag_bits() {
    let bus = ScriptI2c::default();
    // minutes bit 7, hours/day bits 7..6, weekday bits 7..3, month bit 7 (century) and 6..5
    bus.answer(&[0x30, 0xD9, 0xE3, 0xF1, 0xFE, 0xE9, 0x99]);
    let mut r = Bm8563::new(bus.clone(), ADDR);
    assert_eq!(
        block_on(r.read()).unwrap(),
        Some(dt(2099, 9, 31, 6, 23, 59, 30))
    );
}

#[test]
fn vl_set_means_no_time() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x80 | 0x12, 0x34, 0x12, 0x01, 0x01, 0x01, 0x26]);
    let mut r = Bm8563::new(bus.clone(), ADDR);
    assert_eq!(block_on(r.read()).unwrap(), None);
}

#[test]
fn garbage_is_not_validated() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x7f, 0x7f, 0x3f, 0x00, 0x00, 0x00, 0xff]);
    let mut r = Bm8563::new(bus.clone(), ADDR);
    let t = block_on(r.read()).unwrap().unwrap();
    assert_eq!(
        (t.second, t.minute, t.hour, t.day, t.month, t.year),
        (85, 85, 45, 0, 0, 2165)
    );
}

#[test]
fn every_valid_time_round_trips_through_the_registers() {
    let bus = RegI2c::with_device(ADDR);
    let mut r = Bm8563::new(bus.clone(), ADDR);
    for (i, year) in (2000..=2099).enumerate() {
        let i = i as u8;
        let t = dt(
            year,
            1 + i % 12,
            1 + i % 31,
            i % 7,
            i % 24,
            i % 60,
            (i % 60) * 3 % 60,
        );
        block_on(r.write(&t)).unwrap();
        assert_eq!(block_on(r.read()).unwrap(), Some(t));
    }
    for v in 0..60 {
        let t = dt(2042, 12, 31, 5, v % 24, v, 59 - v);
        block_on(r.write(&t)).unwrap();
        assert_eq!(block_on(r.read()).unwrap(), Some(t));
    }
}

#[test]
fn bus_errors_are_returned() {
    let bus = ScriptI2c::default();
    let mut r = Bm8563::new(bus.clone(), ADDR);
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(block_on(r.read()), Err(BusFault));
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(
        block_on(r.write(&dt(2026, 1, 1, 4, 0, 0, 0))),
        Err(BusFault)
    );
    let _ = r.release();
}

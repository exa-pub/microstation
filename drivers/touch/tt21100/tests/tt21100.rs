use testkit::{block_on, BusFault, I2cOp, ScriptI2c};
use tt21100::{Error, Point, Tt21100, ADDR};

fn record(id: u8, tip: bool, x: u16, y: u16) -> [u8; 10] {
    let [xl, xh] = x.to_le_bytes();
    let [yl, yh] = y.to_le_bytes();
    [
        0x00,
        id | if tip { 0x80 } else { 0 },
        xl,
        xh,
        yl,
        yh,
        0x40,
        0x08,
        0,
        0,
    ]
}

fn report(recs: &[[u8; 10]]) -> Vec<u8> {
    let len = 7 + 10 * recs.len();
    let mut r = vec![len as u8, 0, 0x01, 0x10, 0x00, recs.len() as u8, 0x40];
    for x in recs {
        r.extend_from_slice(x);
    }
    r
}

#[test]
fn nothing_waiting_is_one_two_byte_read() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x02, 0x00]);
    let mut t = Tt21100::new(bus.clone(), ADDR);
    assert_eq!(block_on(t.read::<2>()), Ok(None));
    assert_eq!(bus.ops(), vec![I2cOp::Read(ADDR, 2)]);
}

#[test]
fn a_touch_report_is_read_whole_after_its_length() {
    let bus = ScriptI2c::default();
    let r = report(&[record(0, true, 200, 120), record(1, true, 30, 40)]);
    bus.answer(&r[..2]);
    bus.answer(&r);
    let mut t = Tt21100::new(bus.clone(), ADDR);
    let got = block_on(t.read::<2>()).unwrap().unwrap();
    assert_eq!(
        got.points(),
        &[
            Point {
                id: 0,
                x: 200,
                y: 120
            },
            Point {
                id: 1,
                x: 30,
                y: 40
            }
        ]
    );
    assert_eq!(bus.ops(), vec![I2cOp::Read(ADDR, 2), I2cOp::Read(ADDR, 27)]);
}

#[test]
fn records_without_tip_or_of_another_type_are_not_fingers() {
    let bus = ScriptI2c::default();
    let mut stylus = record(2, true, 5, 5);
    stylus[0] = 0x01;
    let r = report(&[record(0, false, 10, 10), stylus]);
    bus.answer(&r[..2]);
    bus.answer(&r);
    let got = block_on(Tt21100::new(bus, ADDR).read::<2>())
        .unwrap()
        .unwrap();
    assert!(!got.pressed());
}

#[test]
fn a_lift_is_a_report_without_records() {
    let bus = ScriptI2c::default();
    let r = report(&[]);
    bus.answer(&r[..2]);
    bus.answer(&r);
    let got = block_on(Tt21100::new(bus, ADDR).read::<2>())
        .unwrap()
        .unwrap();
    assert!(!got.pressed());
}

#[test]
fn a_button_report_gives_the_keys() {
    let bus = ScriptI2c::default();
    let r = [14, 0, 0x03, 0, 0, 0b0001, 0x90, 0x01, 0, 0, 0, 0, 0, 0];
    bus.answer(&r[..2]);
    bus.answer(&r);
    let got = block_on(Tt21100::new(bus, ADDR).read::<2>())
        .unwrap()
        .unwrap();
    assert_eq!((got.keys, got.pressed()), (1, false));
}

#[test]
fn a_length_no_report_has_is_an_error() {
    for l in [[0xFF, 0xFF], [9, 0], [0x75, 0]] {
        let bus = ScriptI2c::default();
        bus.answer(&l);
        assert_eq!(
            block_on(Tt21100::new(bus, ADDR).read::<2>()),
            Err(Error::BadLength(u16::from_le_bytes(l)))
        );
    }
}

#[test]
fn power_save_writes_register_0x0500() {
    let bus = ScriptI2c::default();
    let mut t = Tt21100::new(bus.clone(), ADDR);
    block_on(t.power_save(true)).unwrap();
    block_on(t.power_save(false)).unwrap();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(ADDR, vec![0x05, 0x00, 0x01, 0x08]),
            I2cOp::Write(ADDR, vec![0x05, 0x00, 0x00, 0x08])
        ]
    );
}

#[test]
fn probe_drains_and_a_silent_bus_is_an_error() {
    let bus = ScriptI2c::default();
    let r = report(&[record(0, true, 1, 1)]);
    bus.answer(&r[..2]);
    bus.answer(&r);
    assert_eq!(block_on(Tt21100::new(bus.clone(), ADDR).probe()), Ok(()));
    bus.0.borrow_mut().fail_at = Some(0);
    assert_eq!(
        block_on(Tt21100::new(bus, ADDR).probe()),
        Err(Error::I2c(BusFault))
    );
}

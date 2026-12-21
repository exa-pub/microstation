//! Bus traffic and report decoding against scripted answers.
use cst92xx::{decode, reset, Cst92xx, Error, Info, Point, Variant, ADDR};
use testkit::{block_on, CountDelay, I2cOp, ScriptI2c};

fn w(b: &[u8]) -> I2cOp {
    I2cOp::Write(ADDR, b.to_vec())
}

#[test]
fn probe_reads_resolution_and_chip_type_in_debug_info_mode() {
    let bus = ScriptI2c::default();
    bus.answer(&[0xD2, 0x01, 0xD2, 0x01]); // 466 x 466
    bus.answer(&[0x54, 0x68, 0x17, 0x92]); // project 0x6854, CST9217
    let mut t = Cst92xx::new(bus.clone(), ADDR);
    let delay = CountDelay::default();
    let info = block_on(t.probe(&mut delay.clone())).unwrap();
    assert_eq!(
        info,
        Info {
            variant: Variant::Cst9217,
            project: 0x6854,
            resolution: (466, 466)
        }
    );
    assert_eq!(
        bus.ops(),
        [
            w(&[0xD1, 0x01]),
            w(&[0xD1, 0xF8]),
            I2cOp::Read(ADDR, 4),
            w(&[0xD2, 0x04]),
            I2cOp::Read(ADDR, 4),
        ]
    );
    assert_eq!(delay.total_ms(), 10);
}

#[test]
fn the_legacy_protocol_goes_to_normal_mode_and_takes_no_acknowledgement() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x10, 0x01, 0xE0, 0x01]);
    bus.answer(&[0x2F, 0x54, 0x20, 0x92]);
    let mut t = Cst92xx::new(bus.clone(), ADDR);
    assert_eq!(
        block_on(t.probe(&mut CountDelay::default()))
            .unwrap()
            .variant,
        Variant::Cst9220
    );
    assert_eq!(bus.ops().last(), Some(&w(&[0xD1, 0x09])));
    bus.answer(&[0; 15]);
    block_on(t.read()).unwrap();
    assert_eq!(bus.ops().last(), Some(&I2cOp::Read(ADDR, 15)));
}

#[test]
fn the_cst328_is_of_the_family() {
    let bus = ScriptI2c::default();
    bus.answer(&[0xF0, 0x00, 0x40, 0x01]);
    bus.answer(&[0x54, 0x68, 0x48, 0x00]);
    let mut t = Cst92xx::new(bus, 0x1A);
    assert_eq!(
        block_on(t.probe(&mut CountDelay::default())).unwrap().variant,
        Variant::Cst328
    );
}

#[test]
fn another_chip_type_is_refused() {
    let bus = ScriptI2c::default();
    bus.answer(&[0; 4]);
    bus.answer(&[0x54, 0x68, 0xA8, 0x00]);
    let mut t = Cst92xx::new(bus, ADDR);
    assert_eq!(
        block_on(t.probe(&mut CountDelay::default())),
        Err(Error::WrongChip(0x00A8))
    );
}

#[test]
fn a_report_is_read_then_acknowledged() {
    let bus = ScriptI2c::default();
    // two fingers: track 0 at (300, 77), track 1 at (16, 465)
    let mut r = [0u8; 15];
    r[..7].copy_from_slice(&[0x06, 0x12, 0x04, 0xCD, 6, 2, 0xAB]);
    r[7..12].copy_from_slice(&[0x16, 0x01, 0x1D, 0x01, 6]);
    bus.answer(&r);
    let mut t = Cst92xx::new(bus.clone(), ADDR);
    let got = block_on(t.read()).unwrap().unwrap();
    assert_eq!(
        got.points(),
        [
            Point {
                id: 0,
                x: 300,
                y: 77
            },
            Point {
                id: 1,
                x: 16,
                y: 465
            }
        ]
    );
    assert_eq!(
        bus.ops(),
        [
            w(&[0xD0, 0x00]),
            I2cOp::Read(ADDR, 15),
            w(&[0xD0, 0x00, 0xAB])
        ]
    );
}

#[test]
fn lifts_echoes_and_bad_reports() {
    let mut r = [0u8; 15];
    assert!(!decode(&r).unwrap().pressed(), "empty: released");
    // a lift: count and position kept, status cleared
    r[..7].copy_from_slice(&[0x00, 0x12, 0x04, 0xCD, 6, 1, 0xAB]);
    assert!(!decode(&r).unwrap().pressed());
    // the acknowledgement echoed, a missing marker, too many records: no new snapshot
    r[0] = 0xAB;
    assert_eq!(decode(&r), None);
    r[0] = 0x06;
    r[6] = 0x00;
    assert_eq!(decode(&r), None);
    r[6] = 0xAB;
    r[5] = 3;
    assert_eq!(decode(&r), None);
}

#[test]
fn reset_pulses_low() {
    let rec = testkit::SpiRec::default();
    let delay = CountDelay::default();
    block_on(reset(&mut rec.cs(), &mut delay.clone())).unwrap();
    assert_eq!(
        rec.log(),
        [testkit::SpiEv::Cs(false), testkit::SpiEv::Cs(true)]
    );
    assert_eq!(delay.total_ms(), 110);
}

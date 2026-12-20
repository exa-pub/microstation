//! The SHTC3 on mock buses.

use shtc3::{self, crc8, Shtc3};
use testkit::{block_on, CountDelay, I2cOp, ScriptI2c};

const SHT: u8 = 0x70;

// ---- SHTC3 -------------------------------------------------------------------------------------

fn with_crc(word: u16) -> [u8; 3] {
    let b = word.to_be_bytes();
    [b[0], b[1], crc8(&b)]
}

#[test]
fn sht_measurement_sequence() {
    let bus = ScriptI2c::default();
    let (t, h) = (with_crc(0x6666), with_crc(0x8000)); // 25.0 °C raw, 50 %
    bus.answer(&[t[0], t[1], t[2], h[0], h[1], h[2]]);
    let mut sht = Shtc3::new(bus.clone(), SHT, shtc3::BOARD_OFFSET_CENTI_C);
    let mut delay = CountDelay::default();
    let m = block_on(sht.measure(&mut delay)).unwrap();
    assert_eq!(m.temperature_centi_c, 2_499 - 400);
    assert_eq!(m.humidity_centi_percent, 5_000);
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(SHT, vec![0x35, 0x17]), // wake up
            I2cOp::Write(SHT, vec![0x78, 0x66]), // measure, T first, no clock stretching
            I2cOp::Read(SHT, 6),
            I2cOp::Write(SHT, vec![0xB0, 0x98]), // sleep
        ]
    );
    assert_eq!(delay.total_ms(), 16);
}

#[test]
fn sht_goes_back_to_sleep_after_a_failure() {
    // checksum error
    let bus = ScriptI2c::default();
    bus.answer(&[0x66, 0x66, 0x00, 0x80, 0x00, 0xA2]);
    let mut sht = Shtc3::new(bus.clone(), SHT, 0);
    assert_eq!(
        block_on(sht.measure(&mut CountDelay::default())),
        Err(shtc3::Error::Crc)
    );
    assert_eq!(bus.ops().last(), Some(&I2cOp::Write(SHT, vec![0xB0, 0x98])));
    // bus error on the read
    let bus = ScriptI2c::default();
    bus.0.borrow_mut().fail_at = Some(2);
    let mut sht = Shtc3::new(bus.clone(), SHT, 0);
    assert_eq!(
        block_on(sht.measure(&mut CountDelay::default())),
        Err(shtc3::Error::I2c(testkit::BusFault))
    );
    assert_eq!(bus.ops().last(), Some(&I2cOp::Write(SHT, vec![0xB0, 0x98])));
}

#[test]
fn sht_probe_checks_the_id() {
    let bus = ScriptI2c::default();
    bus.answer(&with_crc(0x0887)); // an SHTC3: xxxx 1xxx xx00 0111
    let mut sht = Shtc3::new(bus.clone(), SHT, 0);
    assert_eq!(block_on(sht.probe(&mut CountDelay::default())), Ok(0x0887));
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(SHT, vec![0x35, 0x17]),
            I2cOp::Write(SHT, vec![0xEF, 0xC8]),
            I2cOp::Read(SHT, 3),
            I2cOp::Write(SHT, vec![0xB0, 0x98]),
        ]
    );
    let bus = ScriptI2c::default();
    bus.answer(&with_crc(0x1234));
    let mut sht = Shtc3::new(bus, SHT, 0);
    assert_eq!(
        block_on(sht.probe(&mut CountDelay::default())),
        Err(shtc3::Error::WrongChip(0x1234))
    );
}

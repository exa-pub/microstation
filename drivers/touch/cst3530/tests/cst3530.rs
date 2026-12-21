//! Bus traffic and report decoding against scripted answers.
use cst3530::{decode, Cst3530, Point, ADDR, REPORT_LEN};
use testkit::{block_on, I2cOp, ScriptI2c};

fn report(recs: &[[u8; 5]], keys: u8) -> [u8; REPORT_LEN] {
    let mut b = [0u8; REPORT_LEN];
    b[2] = 0xFF;
    b[3] = keys << 4 | recs.len() as u8;
    for (i, r) in recs.iter().enumerate() {
        b[4 + 5 * i..9 + 5 * i].copy_from_slice(r);
    }
    let sum = b[4..4 + 5 * recs.len()]
        .iter()
        .fold(0x55u16, |a, &x| a.wrapping_add(x as u16));
    b[..2].copy_from_slice(&sum.to_le_bytes());
    b
}

#[test]
fn a_read_selects_the_report_then_clears_it() {
    let bus = ScriptI2c::default();
    // one finger at (300, 400): X low 0x2C, Y low 0x90, Y high 1 << 4 | X high 1, pressed, ID 0
    bus.answer(&report(&[[0x2C, 0x90, 0x30, 0x11, 0x20]], 0));
    let mut t = Cst3530::new(bus.clone(), ADDR);
    let got = block_on(t.read()).unwrap().unwrap();
    assert_eq!(got.points(), [Point { id: 0, x: 300, y: 400 }]);
    assert_eq!(
        bus.ops(),
        [
            I2cOp::Write(ADDR, vec![0xD0, 0x07, 0x00, 0x00]),
            I2cOp::Read(ADDR, REPORT_LEN),
            I2cOp::Write(ADDR, vec![0xD0, 0x00, 0x02, 0xAB]),
        ]
    );
}

#[test]
fn start_sends_the_wake_words() {
    let bus = ScriptI2c::default();
    block_on(Cst3530::new(bus.clone(), ADDR).start()).unwrap();
    let words: Vec<_> = bus.ops().into_iter().collect();
    assert_eq!(words.len(), 5);
    assert_eq!(words[0], I2cOp::Write(ADDR, vec![0xD0, 0x00, 0x04, 0x00]));
    assert_eq!(words[4], I2cOp::Write(ADDR, vec![0xD0, 0x00, 0x01, 0x00]));
}

#[test]
fn reports_decode_lifts_bad_checksums_and_empty_reads() {
    // a lifted finger: event 0
    let lift = report(&[[0x2C, 0x90, 0x30, 0x11, 0x00]], 0);
    assert!(decode(&lift).unwrap().points().is_empty());
    // two fingers, the second's ID kept
    let two = report(&[[1, 2, 0x30, 0, 0x20], [3, 4, 0x30, 0, 0x23]], 0);
    assert_eq!(decode(&two).unwrap().points()[1], Point { id: 3, x: 3, y: 4 });
    // a broken checksum, a report without its marker, a read after the clear: nothing new
    let mut bad = two;
    bad[0] ^= 1;
    assert!(decode(&bad).is_none());
    assert!(decode(&[0; REPORT_LEN]).is_none());
    // a finger and a key: the key's record counts in the checksum, not as a point
    let key = report(&[[5, 6, 0x30, 0, 0x20], [0, 0, 0, 0, 0x10]], 1);
    let mut key = key;
    key[3] = 1 << 4 | 1;
    assert_eq!(decode(&key).unwrap().points().len(), 1);
}

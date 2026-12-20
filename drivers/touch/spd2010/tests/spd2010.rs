//! The start-up walk and packet reads against scripted answers.
use spd2010::{decode, Error, Point, Spd2010, ADDR};
use testkit::{block_on, CountDelay, I2cOp, ScriptI2c};

fn w(b: &[u8]) -> I2cOp {
    I2cOp::Write(ADDR, b.to_vec())
}
fn r(n: usize) -> I2cOp {
    I2cOp::Read(ADDR, n)
}

#[test]
fn reads_walk_it_from_boot_to_points() {
    let bus = ScriptI2c::default();
    let mut t = Spd2010::new(bus.clone(), ADDR);
    let d = CountDelay::default();
    // boot code: clear INT, start the CPU
    bus.answer(&[0x00, 0x40 | 0x10, 0, 0]);
    assert_eq!(block_on(t.read(&mut d.clone())), Ok(None));
    // CPU: point mode, touch start, clear INT
    bus.answer(&[0x00, 0x20 | 0x10, 0, 0]);
    assert_eq!(block_on(t.read(&mut d.clone())), Ok(None));
    // running, nothing waiting: clear INT
    bus.answer(&[0x00, 0x08, 0, 0]);
    assert_eq!(block_on(t.read(&mut d.clone())), Ok(None));
    assert_eq!(
        bus.ops(),
        [
            w(&[0x20, 0x00]),
            r(4),
            w(&[0x02, 0x00, 0x01, 0x00]),
            w(&[0x04, 0x00, 0x01, 0x00]),
            w(&[0x20, 0x00]),
            r(4),
            w(&[0x50, 0x00, 0x00, 0x00]),
            w(&[0x46, 0x00, 0x00, 0x00]),
            w(&[0x02, 0x00, 0x01, 0x00]),
            w(&[0x20, 0x00]),
            r(4),
            w(&[0x02, 0x00, 0x01, 0x00]),
        ]
    );
    // 200 µs after every transaction
    assert_eq!(*d.0.borrow(), 12 * 200_000);
}

#[test]
fn a_point_packet_is_read_then_finished() {
    let bus = ScriptI2c::default();
    let mut t = Spd2010::new(bus.clone(), ADDR);
    // two points: (0x19B, 0x0C8) weight 0x20, (10, 400) lifted (weight 0)
    bus.answer(&[0x01, 0x08 | 0x10, 16, 0]);
    bus.answer(&[
        0, 0, 0, 0, 0, 0x9B, 0xC8, 0x10, 0x20, 0, 1, 10, 0x90, 0x01, 0x00, 0,
    ]);
    bus.answer(&[0, 0, 0, 0, 0, 0x82, 0, 0]);
    let got = block_on(t.read(&mut CountDelay::default()))
        .unwrap()
        .unwrap();
    assert_eq!(
        got.points(),
        [Point {
            id: 0,
            x: 0x19B,
            y: 0x0C8
        }]
    );
    assert_eq!(
        bus.ops()[2..],
        [
            w(&[0x00, 0x03]),
            r(16),
            w(&[0xFC, 0x02]),
            r(8),
            w(&[0x02, 0x00, 0x01, 0x00]),
        ]
    );
}

#[test]
fn a_packet_in_parts_and_bad_lengths() {
    let bus = ScriptI2c::default();
    let mut t = Spd2010::new(bus.clone(), ADDR);
    bus.answer(&[0x01, 0x08, 10, 0]);
    bus.answer(&[0, 0, 0, 0, 3, 1, 2, 0, 9, 0]);
    bus.answer(&[0, 0, 10, 0, 0, 0x00, 0, 0]); // more: 10 bytes
    bus.answer(&[0; 10]);
    bus.answer(&[0, 0, 0, 0, 0, 0x82, 0, 0]);
    let got = block_on(t.read(&mut CountDelay::default()))
        .unwrap()
        .unwrap();
    assert_eq!(got.points(), [Point { id: 3, x: 1, y: 2 }]);
    assert_eq!(bus.ops().last(), Some(&w(&[0x02, 0x00, 0x01, 0x00])));

    bus.answer(&[0x01, 0x08, 200, 0]);
    assert_eq!(
        block_on(t.read(&mut CountDelay::default())),
        Err(Error::Packet(200))
    );
    assert_eq!(decode::<()>(&[0; 9]), Err(Error::Packet(9)));
}

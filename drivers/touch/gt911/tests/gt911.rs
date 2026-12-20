use gt911::{
    reset_select_address, seal_config, Error, Gt911, Info, Point, Variant, ADDR, ADDR_BACKUP,
};
use std::cell::RefCell;
use std::rc::Rc;
use testkit::{block_on, CountDelay, I2cOp, ScriptI2c};

const A: u8 = ADDR;

fn w(reg: u16, data: &[u8]) -> I2cOp {
    let mut b = reg.to_be_bytes().to_vec();
    b.extend_from_slice(data);
    I2cOp::Write(A, b)
}

/// The written bytes of a transaction, merged (the driver writes the register address and the
/// data as two adjacent write operations, which are one phase on the bus).
fn writes(ops: &[I2cOp]) -> Vec<I2cOp> {
    let mut out: Vec<I2cOp> = Vec::new();
    for op in ops {
        match (out.last_mut(), op) {
            (Some(I2cOp::Write(_, prev)), I2cOp::Write(_, b)) if prev.len() == 2 => {
                prev.extend_from_slice(b)
            }
            _ => out.push(op.clone()),
        }
    }
    out
}

#[test]
fn probe_reads_product_id_and_output_range() {
    let bus = ScriptI2c::default();
    bus.answer(b"911\0");
    bus.answer(&[0x41, 0x40, 0x01, 0xF0, 0x00]);
    let mut t = Gt911::new(bus.clone(), A, Variant::Gt911);
    assert_eq!(
        block_on(t.probe()),
        Ok(Info {
            product_id: *b"911\0",
            config_version: 0x41,
            x_max: 320,
            y_max: 240
        })
    );
    assert_eq!(
        bus.ops(),
        vec![
            w(0x8140, &[]),
            I2cOp::Read(A, 4),
            w(0x8047, &[]),
            I2cOp::Read(A, 5)
        ]
    );
}

#[test]
fn a_gt1151_has_its_configuration_at_0x8050() {
    let bus = ScriptI2c::default();
    bus.answer(b"1151");
    bus.answer(&[0x41, 0x00, 0x04, 0x58, 0x02]);
    let i = block_on(Gt911::new(bus.clone(), A, Variant::Gt1151).probe()).unwrap();
    assert_eq!((i.x_max, i.y_max), (1024, 600));
    assert_eq!(bus.ops()[2], w(0x8050, &[]));
}

#[test]
fn a_product_id_that_is_not_digits_is_refused() {
    let bus = ScriptI2c::default();
    bus.answer(&[0xFF; 4]);
    assert_eq!(
        block_on(Gt911::new(bus, A, Variant::Gt911).probe()),
        Err(Error::WrongChip([0xFF; 4]))
    );
}

#[test]
fn no_ready_bit_is_nothing_new_and_nothing_is_written() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x05]);
    let mut t = Gt911::new(bus.clone(), A, Variant::Gt911);
    assert_eq!(block_on(t.read::<5>()), Ok(None));
    assert_eq!(bus.ops().len(), 2);
}

#[test]
fn two_points_are_read_then_the_report_is_acknowledged() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x82]);
    bus.answer(&[
        0, 0x90, 0x01, 0xF0, 0, 0x20, 0, 0, 1, 10, 0, 0xD6, 0x01, 0x20, 0, 0,
    ]);
    let mut t = Gt911::new(bus.clone(), A, Variant::Gt911);
    let r = block_on(t.read::<5>()).unwrap().unwrap();
    assert_eq!(
        r.points(),
        &[
            Point {
                id: 0,
                x: 400,
                y: 240
            },
            Point {
                id: 1,
                x: 10,
                y: 470
            }
        ]
    );
    assert_eq!(
        writes(&bus.ops()),
        vec![
            w(0x814E, &[]),
            I2cOp::Read(A, 1),
            w(0x814F, &[]),
            I2cOp::Read(A, 16),
            w(0x814E, &[0])
        ]
    );
}

#[test]
fn fewer_slots_than_points_keeps_the_first() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x82]);
    bus.answer(&[0, 1, 0, 2, 0, 0, 0, 0, 1, 3, 0, 4, 0, 0, 0, 0]);
    let r = block_on(Gt911::new(bus, A, Variant::Gt911).read::<1>())
        .unwrap()
        .unwrap();
    assert_eq!(r.points(), &[Point { id: 0, x: 1, y: 2 }]);
}

#[test]
fn a_lift_is_a_ready_report_without_points() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x80]);
    let mut t = Gt911::new(bus.clone(), A, Variant::Gt911);
    let r = block_on(t.read::<5>()).unwrap().unwrap();
    assert!(!r.pressed());
    assert_eq!(
        writes(&bus.ops()),
        vec![w(0x814E, &[]), I2cOp::Read(A, 1), w(0x814E, &[0])]
    );
}

#[test]
fn an_impossible_count_is_no_points() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x8F]);
    let r = block_on(Gt911::new(bus, A, Variant::Gt911).read::<5>())
        .unwrap()
        .unwrap();
    assert!(!r.pressed());
}

#[test]
fn a_key_report_reads_the_keys_at_0x8093() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x90]);
    bus.answer(&[0, 1, 0, 0]);
    let mut t = Gt911::new(bus.clone(), A, Variant::Gt911);
    let r = block_on(t.read::<5>()).unwrap().unwrap();
    assert_eq!((r.keys, r.pressed()), (0b10, false));
    assert_eq!(writes(&bus.ops())[2], w(0x8093, &[]));
}

#[test]
fn a_gt1151_report_is_checked_by_its_footer() {
    let bus = ScriptI2c::default();
    let pts = [3u8, 0xE8, 0x03, 0x4E, 0x02, 0x20, 0, 0];
    let sum = pts.iter().fold(0x81u8, |a, &b| a.wrapping_add(b));
    bus.answer(&[0x81]);
    let mut body = pts.to_vec();
    body.extend_from_slice(&[0, sum.wrapping_neg()]);
    bus.answer(&body);
    let mut t = Gt911::new(bus.clone(), A, Variant::Gt1151);
    let r = block_on(t.read::<10>()).unwrap().unwrap();
    assert_eq!(
        r.points(),
        &[Point {
            id: 3,
            x: 1000,
            y: 590
        }]
    );

    bus.answer(&[0x81]);
    body[9] ^= 1;
    bus.answer(&body);
    assert_eq!(block_on(t.read::<10>()), Err(Error::Checksum));
}

#[test]
fn the_gt911_checksum_makes_the_first_184_bytes_sum_to_zero() {
    let mut cfg: Vec<u8> = (0..186u32).map(|i| (i * 7) as u8).collect();
    assert!(seal_config(Variant::Gt911, &mut cfg));
    assert_eq!(cfg[..185].iter().fold(0u8, |a, &b| a.wrapping_add(b)), 0);
    assert_eq!(cfg[185], 1, "config fresh");
    assert!(!seal_config(Variant::Gt911, &mut cfg[..185]));
}

#[test]
fn the_gt1151_checksum_passes_linuxs_check() {
    let mut cfg: Vec<u8> = (0..240u32).map(|i| (i * 13 + 5) as u8).collect();
    assert!(seal_config(Variant::Gt1151, &mut cfg));
    // goodix_check_cfg_16: words over the first 237 bytes (the last word takes byte 237)
    let s = (0..237).step_by(2).fold(0u16, |a, i| {
        a.wrapping_add(u16::from_be_bytes([cfg[i], cfg[i + 1]]))
    });
    assert_eq!(s.wrapping_neg(), u16::from_be_bytes([cfg[237], cfg[238]]));
    assert_eq!(cfg[239], 1);
}

#[test]
fn write_config_is_one_transaction_from_the_base() {
    let bus = ScriptI2c::default();
    let mut cfg = [0u8; 186];
    cfg[0] = 0x42;
    block_on(Gt911::new(bus.clone(), A, Variant::Gt911).write_config(&mut cfg)).unwrap();
    let ops = writes(&bus.ops());
    assert_eq!(ops.len(), 1);
    let I2cOp::Write(_, b) = &ops[0] else {
        panic!()
    };
    assert_eq!(
        (&b[..3], b.len(), b[186], b[187]),
        (&[0x80, 0x47, 0x42][..], 188, 0xBE, 1)
    );
}

#[derive(Clone)]
struct Pin(&'static str, Rc<RefCell<Vec<(&'static str, bool)>>>);
impl embedded_hal::digital::ErrorType for Pin {
    type Error = core::convert::Infallible;
}
impl embedded_hal::digital::OutputPin for Pin {
    fn set_low(&mut self) -> Result<(), Self::Error> {
        self.1.borrow_mut().push((self.0, false));
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Self::Error> {
        self.1.borrow_mut().push((self.0, true));
        Ok(())
    }
}

#[test]
fn int_is_the_address_strap_when_reset_ends() {
    for (addr, level) in [(ADDR, false), (ADDR_BACKUP, true)] {
        let log = Rc::new(RefCell::new(Vec::new()));
        let (mut rst, mut int) = (Pin("rst", log.clone()), Pin("int", log.clone()));
        let delay = CountDelay::default();
        block_on(reset_select_address(
            &mut rst,
            &mut int,
            addr,
            &mut delay.clone(),
        ))
        .unwrap();
        let l = log.borrow().clone();
        let release = l.iter().position(|&e| e == ("rst", true)).unwrap();
        let int_at_release = l[..release].iter().rev().find(|e| e.0 == "int").unwrap().1;
        assert_eq!(int_at_release, level, "0x{addr:02x}");
        assert_eq!(l.last(), Some(&("int", false)), "INT low for the sync");
        assert_eq!(delay.total_ms(), 67);
    }
}

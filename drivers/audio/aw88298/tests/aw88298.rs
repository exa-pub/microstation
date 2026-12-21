use aw88298::{rate_code, volume_code, Aw88298, Bck, Error, CHIP_ID};
use testkit::{block_on, BusFault, I2cOp, ScriptI2c};

const ADDR: u8 = 0x36;

fn writes(bus: &ScriptI2c) -> Vec<(u8, u16)> {
    bus.ops()
        .into_iter()
        .filter_map(|op| match op {
            I2cOp::Write(_, b) if b.len() == 3 => Some((b[0], u16::from_be_bytes([b[1], b[2]]))),
            _ => None,
        })
        .collect()
}

#[test]
fn init_resets_configures_then_powers_up() {
    for (rate, sr) in [(16_000, 3), (24_000, 5), (48_000, 8)] {
        let bus = ScriptI2c::default();
        block_on(Aw88298::new(bus.clone(), ADDR).init(rate)).unwrap();
        assert_eq!(
            writes(&bus),
            vec![
                (0x00, 0x55AA),
                (0x61, 0x0673),
                (0x06, 0x14C0 | sr),
                (0x0C, 0x0064),
                (0x05, 0x0008),
                (0x04, 0x4040),
            ],
            "{rate}"
        );
        assert!(bus
            .ops()
            .iter()
            .all(|op| matches!(op, I2cOp::Write(ADDR, _))));
    }
}

#[test]
fn a_tdm_frame_takes_64_bit_clocks() {
    let bus = ScriptI2c::default();
    block_on(Aw88298::new(bus.clone(), ADDR).init_with(24_000, Bck::Fs64)).unwrap();
    assert!(writes(&bus).contains(&(0x06, 0x14C0 | 0x20 | 5)));
}

#[test]
fn rate_codes_follow_the_datasheet() {
    let rates = [
        8_000, 11_025, 12_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 96_000, 192_000,
    ];
    for (code, hz) in rates.into_iter().enumerate() {
        assert_eq!(rate_code(hz), Some(code as u16));
    }
    assert_eq!(rate_code(64_000), None);
    let bus = ScriptI2c::default();
    assert_eq!(
        block_on(Aw88298::new(bus.clone(), ADDR).init(20_000)),
        Err(Error::Rate(20_000))
    );
    assert!(bus.ops().is_empty(), "nothing written for an unknown rate");
}

#[test]
fn set_rate_changes_only_the_rate_bits() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x14, 0xC5]);
    block_on(Aw88298::new(bus.clone(), ADDR).set_rate(16_000)).unwrap();
    assert_eq!(writes(&bus), vec![(0x06, 0x14C3)]);
}

#[test]
fn volume_in_six_and_half_db_steps() {
    assert_eq!(volume_code(0), 0x00);
    assert_eq!(volume_code(1), 0x01); // −0.5 dB
    assert_eq!(volume_code(11), 0x0B); // −5.5 dB
    assert_eq!(volume_code(12), 0x10); // −6 dB
    assert_eq!(volume_code(25), 0x21); // −12.5 dB
    assert_eq!(volume_code(191), 0xFB); // −95.5 dB
    assert_eq!(volume_code(192), 0xFC); // −96 dB: 15 × 6 + 12 × 0.5
    assert_eq!(volume_code(255), volume_code(192));
    let bus = ScriptI2c::default();
    block_on(Aw88298::new(bus.clone(), ADDR).set_volume_half_db(12)).unwrap();
    assert_eq!(writes(&bus), vec![(0x0C, 0x1064)]);
}

#[test]
fn mute_and_power_keep_the_other_bits() {
    let bus = ScriptI2c::default();
    let mut a = Aw88298::new(bus.clone(), ADDR);
    bus.answer(&[0x00, 0x08]);
    block_on(a.set_mute(true)).unwrap();
    bus.answer(&[0x00, 0x18]);
    block_on(a.set_mute(false)).unwrap();
    bus.answer(&[0x40, 0x40]);
    block_on(a.power_down()).unwrap();
    bus.answer(&[0x40, 0x03]);
    block_on(a.set_powered(true)).unwrap();
    assert_eq!(
        writes(&bus),
        vec![
            (0x05, 0x0018),
            (0x05, 0x0008),
            (0x04, 0x4003),
            (0x04, 0x4040)
        ]
    );
}

#[test]
fn chip_id_and_faults() {
    let bus = ScriptI2c::default();
    bus.answer(&[0x18, 0x52]);
    let mut a = Aw88298::new(bus.clone(), ADDR);
    assert_eq!(block_on(a.chip_id()).unwrap(), CHIP_ID);
    bus.0.borrow_mut().fail_at = Some(2);
    assert_eq!(block_on(a.init(24_000)), Err(Error::Bus(BusFault)));
}

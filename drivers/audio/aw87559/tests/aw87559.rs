use aw87559::{gain_code, Aw87559, ModifyError, CHIP_ID};
use testkit::{block_on, BusFault, RegI2c};

const ADDR: u8 = 0x5B;

fn chip() -> (RegI2c, Aw87559<RegI2c>) {
    let bus = RegI2c::with_device(ADDR);
    bus.set(ADDR, 0x00, 0x5A);
    bus.set(ADDR, 0x01, 0x38);
    bus.set(ADDR, 0x06, 0x10);
    let a = Aw87559::new(bus.clone(), ADDR);
    (bus, a)
}

/// The Echo Pyramid's 16.5 dB (xiaozhi), then the chip on.
#[test]
fn init_sets_the_gain_then_switches_on() {
    let (bus, mut a) = chip();
    assert_eq!(block_on(a.chip_id()).unwrap(), CHIP_ID);
    block_on(a.init(33)).unwrap();
    assert_eq!(bus.writes_to(ADDR), vec![(0x06, 0x0B), (0x01, 0x78)]);
}

#[test]
fn gain_steps_and_the_speaker_range() {
    assert_eq!(gain_code(33), 11);
    assert_eq!(gain_code(48), 16); // 24 dB
    assert_eq!(gain_code(34), 11, "rounded down");
    assert_eq!(gain_code(0), 0x08, "12 dB at least in speaker mode");
    assert_eq!(gain_code(255), 0x12, "27 dB at most");
    let (bus, mut a) = chip();
    bus.set(ADDR, 0x06, 0xE0); // reserved bits kept
    block_on(a.set_gain_half_db(54)).unwrap();
    assert_eq!(bus.get(ADDR, 0x06), 0xF2);
}

#[test]
fn off_clears_the_chip_and_amplifier_enables() {
    let (bus, mut a) = chip();
    bus.set(ADDR, 0x01, 0x7C); // on, in receiver mode
    block_on(a.set_enabled(true)).unwrap();
    assert_eq!(bus.get(ADDR, 0x01), 0x78, "speaker mode");
    block_on(a.set_enabled(false)).unwrap();
    assert_eq!(bus.get(ADDR, 0x01), 0x30);
}

#[test]
fn an_absent_chip_writes_nothing() {
    let bus = RegI2c::default();
    let mut a = Aw87559::new(bus.clone(), ADDR);
    assert_eq!(block_on(a.init(33)), Err(ModifyError::Read(BusFault)));
    assert!(bus.0.borrow().writes.is_empty());
}

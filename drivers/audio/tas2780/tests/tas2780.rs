use tas2780::{Channel, Config, Error, Tas2780, ESPHOME};
use testkit::{block_on, CountDelay, RegI2c};

const A: u8 = 0x3F;

fn chip() -> RegI2c {
    let bus = RegI2c::with_device(A);
    bus.set(A, 0x05, 0x41);
    bus.set(A, 0x02, 0x1A);
    bus.set(A, 0x03, 0x28);
    bus.set(A, 0x04, 0x21);
    bus.set(A, 0x0A, 0x0A);
    bus.set(A, 0x5C, 0x19);
    bus
}

#[test]
fn init_follows_esphome_and_ends_in_software_shutdown() {
    let bus = chip();
    let mut a = Tas2780::new(bus.clone(), A);
    block_on(a.init(ESPHOME, &mut CountDelay::default())).unwrap();
    assert_eq!(
        bus.writes_to(A),
        vec![
            (0x00, 0x00),
            (0x01, 0x01),
            (0x0E, 0x44),
            (0x0F, 0x40),
            (0x00, 0x01),
            (0x19, 0x00),
            (0x17, 0xC8),
            (0x21, 0x00),
            (0x35, 0x74),
            (0x00, 0xFD),
            (0x0D, 0x0D),
            (0x3E, 0x4A),
            (0x0D, 0x00),
            (0x00, 0x00),
            (0x03, 0xE8), // power mode 2: CDS 3
            (0x04, 0xA1), // VBAT1S
            (0x71, 0x03),
            (0x3B, 0xFF),
            (0x3C, 0xFF),
            (0x3D, 0xFF),
            (0x40, 0xFF),
            (0x41, 0xFF),
            (0x5C, 0x18),
            (0x03, 0xD0), // amp level 8
            (0x0A, 0x3E), // (L+R)/2, 32-bit word and slot
            (0x1A, 0x00),
            (0x02, 0x1A), // software shutdown
        ]
    );
}

#[test]
fn power_modes_pick_the_supply_bits() {
    for mode in 0u8..4 {
        let bus = chip();
        let mut a = Tas2780::new(bus.clone(), A);
        let c = Config {
            power_mode: mode,
            amp_level: 0x14,
            channel: Channel::Left,
            dvc: 40,
        };
        block_on(a.init(c, &mut CountDelay::default())).unwrap();
        let cds = (0x72u8 >> (2 * mode)) & 3;
        assert_eq!(bus.get(A, 0x03) >> 6, cds, "mode {mode}");
        assert_eq!(
            bus.get(A, 0x04) & 0x80 != 0,
            mode == 2,
            "VBAT1S only in mode 2"
        );
        assert_eq!(bus.get(A, 0x0A) & 0x30, 0x10, "left");
        assert_eq!(bus.get(A, 0x1A), 40);
    }
}

#[test]
fn not_a_tas2780() {
    let bus = RegI2c::with_device(A);
    let mut a = Tas2780::new(bus.clone(), A);
    assert_eq!(
        block_on(a.init(ESPHOME, &mut CountDelay::default())),
        Err(Error::NotFound(0))
    );
}

#[test]
fn activate_mute_deactivate() {
    let bus = chip();
    let mut a = Tas2780::new(bus.clone(), A);
    block_on(a.activate()).unwrap();
    assert_eq!((bus.get(A, 0x5C), bus.get(A, 0x02)), (0x1D, 0x18));
    block_on(a.set_mute(true)).unwrap();
    assert_eq!(bus.get(A, 0x02), 0x19);
    block_on(a.set_attenuation(250)).unwrap();
    assert_eq!(bus.get(A, 0x1A), 200);
    block_on(a.deactivate()).unwrap();
    assert_eq!(bus.get(A, 0x02), 0x1A);
}

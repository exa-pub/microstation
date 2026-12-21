//! ES8156: the writes on the bus compared with the reference drivers' flows.
//!
//! References: ESPHome `es8156.cpp` (e7756d91) `ES8156_INIT`, which is Espressif
//! `esp_codec_dev` `es8156_open` (esp-adf dc76461e) with two writes of its `es8156_start`;
//! `es8156_stop`; `es8156_set_mute`. The vendors write plain values: compared write by write.

use es8156::{reg, Config, Es8156, ADDR};
use testkit::{block_on, RegI2c};

const INIT: &[(u8, u8)] = &[
    (0x02, 0x04), (0x20, 0x2A), (0x21, 0x3C), (0x22, 0x00), (0x24, 0x07), (0x23, 0x00), (0x0A, 0x01),
    (0x0B, 0x01), (0x11, 0x00), (0x19, 0x20), (0x0D, 0x14), (0x09, 0x00), (0x18, 0x00), (0x08, 0x3F),
    (0x00, 0x02), (0x00, 0x03), (0x25, 0x20),
];
const STOP: &[(u8, u8)] = &[
    (0x14, 0x00), (0x19, 0x02), (0x21, 0x1F), (0x22, 0x02), (0x25, 0x21), (0x25, 0xA1), (0x18, 0x01),
    (0x09, 0x02), (0x09, 0x01), (0x08, 0x00),
];

#[test]
fn init_is_the_reference_set_up_then_the_volume() {
    let bus = RegI2c::with_device(ADDR);
    let mut d = Es8156::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(d.init()).unwrap();
    let mut want = INIT.to_vec();
    want.push((reg::VOLUME, 179));
    assert_eq!(bus.writes_to(ADDR), want);
}

#[test]
fn power_down_is_the_stop_and_init_starts_again() {
    let bus = RegI2c::with_device(ADDR);
    let mut d = Es8156::new(bus.clone(), ADDR, Config { volume_half_db: -32 });
    block_on(d.power_down()).unwrap();
    assert_eq!(bus.writes_to(ADDR), STOP);
    block_on(d.init()).unwrap();
    assert_eq!(bus.get(ADDR, reg::VOLUME), 0xBF - 32);
    assert_eq!(bus.get(ADDR, 0x09), 0x00);
    assert_eq!(bus.get(ADDR, 0x19), 0x20);
}

#[test]
fn mute_sets_and_clears_bits_1_and_2() {
    let bus = RegI2c::with_device(ADDR);
    let mut d = Es8156::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(d.set_mute(true)).unwrap();
    assert_eq!(bus.get(ADDR, reg::MUTE), 0x06);
    block_on(d.set_mute(false)).unwrap();
    assert_eq!(bus.get(ADDR, reg::MUTE), 0x00);
    block_on(d.set_volume_half_db(0)).unwrap();
    assert_eq!(bus.get(ADDR, reg::VOLUME), 0xBF);
}

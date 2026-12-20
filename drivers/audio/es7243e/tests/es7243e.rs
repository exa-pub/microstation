//! ES7243E: the writes on the bus compared with the vendor's flow.
//!
//! Reference: Espressif `esp_codec_dev` `es7243e.c` (esp-adf dc76461e, Apache-2.0) as xiaozhi's
//! boards call it: `es7243e_open` (which ends in `es7243e_adc_enable(true)`), then
//! `es7243e_set_gain`. The vendor writes plain values, so the sequence is compared write by write.

use es7243e::{reg, Config, Es7243e};
use testkit::{block_on, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x14; // the SenseCAP Watcher's strap

const OPEN: &[(u8, u8)] = &[
    (0x01, 0x3A), (0x00, 0x80), (0xF9, 0x00), (0x04, 0x02), (0x04, 0x01), (0xF9, 0x01), (0x00, 0x1E),
    (0x01, 0x00), (0x02, 0x00), (0x03, 0x20), (0x04, 0x01), (0x0D, 0x00), (0x05, 0x00), (0x06, 0x03),
    (0x07, 0x00), (0x08, 0xFF), (0x09, 0xCA), (0x0A, 0x85), (0x0B, 0x00), (0x0E, 0xBF), (0x0F, 0x80),
    (0x14, 0x0C), (0x15, 0x0C), (0x17, 0x02), (0x18, 0x26), (0x19, 0x77), (0x1A, 0xF4), (0x1B, 0x66),
    (0x1C, 0x44), (0x1E, 0x00), (0x1F, 0x0C), (0x20, 0x1A), (0x21, 0x1A), (0x00, 0x80), (0x01, 0x3A),
    (0x16, 0x3F), (0x16, 0x00),
];
const ENABLE: &[(u8, u8)] = &[
    (0xF9, 0x00), (0x04, 0x01), (0x17, 0x01), (0x20, 0x10), (0x21, 0x10), (0x00, 0x80), (0x01, 0x3A),
    (0x16, 0x3F), (0x16, 0x00),
];
const DISABLE: &[(u8, u8)] = &[
    (0x04, 0x02), (0x04, 0x01), (0xF7, 0x30), (0xF9, 0x01), (0x16, 0xFF), (0x17, 0x00), (0x01, 0x38),
    (0x20, 0x00), (0x21, 0x00), (0x00, 0x00), (0x00, 0x1E), (0x01, 0x30), (0x01, 0x00),
];

#[test]
fn init_is_open_and_enable_with_the_gains_in_place() {
    let bus = RegI2c::with_device(ADDR);
    let mut a = Es7243e::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(a.init()).unwrap();
    // the vendor's open, its enable (PGAs at 0 dB), then es7243e_set_gain(30): 0x1A
    let mut want: Vec<(u8, u8)> = OPEN.iter().chain(ENABLE).copied().collect();
    let enable_pgas = OPEN.len() + 3;
    want[enable_pgas] = (0x20, 0x1A);
    want[enable_pgas + 1] = (0x21, 0x1A);
    assert_eq!(bus.writes_to(ADDR), want);
}

#[test]
fn each_input_has_its_gain() {
    let bus = RegI2c::with_device(ADDR);
    let mut a = Es7243e::new(bus.clone(), ADDR, Config { pga1_db: 37, pga2_db: 0 });
    block_on(a.init()).unwrap();
    assert_eq!([bus.get(ADDR, reg::PGA1), bus.get(ADDR, reg::PGA2)], [0x1E, 0x10]);
    block_on(a.set_pga_db(24, 34)).unwrap();
    assert_eq!([bus.get(ADDR, reg::PGA1), bus.get(ADDR, reg::PGA2)], [0x18, 0x1C]);
}

#[test]
fn power_down_is_the_vendor_s_disable_and_start_its_enable() {
    let bus = RegI2c::with_device(ADDR);
    let mut a = Es7243e::new(bus.clone(), ADDR, Config { pga1_db: 0, pga2_db: 0 });
    block_on(a.power_down()).unwrap();
    assert_eq!(bus.writes_to(ADDR), DISABLE);
    bus.clear_log();
    block_on(a.start()).unwrap();
    assert_eq!(bus.writes_to(ADDR), ENABLE);
}

#[test]
fn mute_and_chip_id() {
    let bus = ScriptI2c::default();
    let mut a = Es7243e::new(bus.clone(), 0x11, Config::DEFAULT);
    block_on(a.set_mute(true)).unwrap();
    block_on(a.set_mute(false)).unwrap();
    bus.answer(&[0x7A]);
    bus.answer(&[0x43]);
    assert_eq!(block_on(a.chip_id()).unwrap(), [0x7A, 0x43]);
    assert_eq!(
        bus.ops()[..2],
        [I2cOp::Write(0x11, vec![0x0B, 0xC0]), I2cOp::Write(0x11, vec![0x0B, 0x00])]
    );
}

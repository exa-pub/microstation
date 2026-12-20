//! ES8389: the end state compared with the vendor's flow, and the writes of the setters.
//!
//! Reference: Espressif `esp_codec_dev` `es8389.c` (esp-adf dc76461e, Apache-2.0) as xiaozhi's
//! `Es8389AudioCodec` calls it: `es8389_open` (slave, `use_mclk`, `no_dac_ref` as given),
//! `es8389_set_fs` 16 bit, `es8389_enable` (bias on, ADC unmuted), `es8389_set_mic_gain(30)`,
//! `es8389_set_vol(-5 dB)` without hardware gain. `vendor_flow` re-states it on a register
//! array, including its read-modify-write steps.

use es8389::{reg, Config, Es8389, Input};
use testkit::{block_on, CountDelay, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x10;

/// Reset values (datasheet §8) of the registers the vendor reads back.
const DEFAULTS: &[(u8, u8)] = &[(0x00, 0xFE), (0x01, 0xE0), (0x0C, 0x01), (0x69, 0xA0), (0xFD, 0x83), (0xFE, 0x89)];

fn power_on() -> RegI2c {
    let bus = RegI2c::with_device(ADDR);
    for &(r, v) in DEFAULTS {
        bus.set(ADDR, r, v);
    }
    bus
}

fn vendor_flow(r: &mut [u8; 256], dac_ref: bool) {
    let seq = |r: &mut [u8; 256], s: &[(u8, u8)]| s.iter().for_each(|&(a, v)| r[a as usize] = v);
    let upd = |r: &mut [u8; 256], a: u8, mask: u8, v: u8| r[a as usize] = (r[a as usize] & !mask) | (v & mask);
    for &(a, v) in DEFAULTS {
        r[a as usize] = v;
    }
    // es8389_open L516-627
    seq(r, &[(0xF3, 0x00), (0x00, 0x7E), (0xF3, 0x38), (0x24, 0x64), (0x25, 0x04), (0x45, 0x03), (0x60, 0x2A),
             (0x61, 0xC9), (0x62, 0x4F), (0x63, 0x06), (0x6B, 0x00), (0x6D, 0x16), (0x6E, 0xAA), (0x6F, 0x66),
             (0x70, 0x99), (0x23, 0x00), (0x72, 0x10), (0x73, 0x10), (0x10, 0xC4), (0x01, 0x08), (0xF1, 0x00),
             (0x12, 0x01), (0x13, 0x01), (0x14, 0x01), (0x15, 0x01), (0x16, 0x35), (0x17, 0x09), (0x18, 0x91),
             (0x19, 0x28), (0x1A, 0x01), (0x1B, 0x01), (0x1C, 0x11), (0x2A, 0x00), (0x20, 0x60), (0x40, 0x60),
             (0xF0, 0x01), (0x02, 0x00), (0x04, 0x00), (0x05, 0x10), (0x06, 0x00), (0x07, 0xC0), (0x08, 0x00),
             (0x09, 0xC0), (0x0A, 0x80), (0x0B, 4), (0x0C, 1), (0x0D, 0), (0x0F, 0x10), (0x21, 0x1F),
             (0x22, 0x7F), (0x2F, 0xC0), (0x30, 0xF4), (0x31, 0x00), (0x44, 0x00), (0x41, 0x7F), (0x42, 0x7F),
             (0x43, 0x10), (0x49, 0x0F), (0x4C, 0xC0), (0x00, 0x00), (0x03, 0xC1), (0x00, 0x01), (0x4D, 0x00),
             (0x26, 191), (0x27, 191), (0x28, 191), (0x46, 191), (0x47, 191), (0x48, 95 << 1)]);
    upd(r, 0x01, 0x01, 0); // slave
    upd(r, 0x02, 0xC0, 0); // MCLK pin
    upd(r, 0x02, 0x02, 0);
    if dac_ref {
        upd(r, 0x23, 0x80, 0x80);
        r[0xF0] = 0x12 + (1 << 3);
    } else {
        r[0xF0] = 0x12;
    }
    upd(r, 0x02, 0x01, 0);
    // es8389_set_fs with use_mclk: bits (16 = 3 << 5) and format (I2S)
    upd(r, 0x20, 0xE0, 3 << 5);
    upd(r, 0x40, 0xE0, 3 << 5);
    upd(r, 0x0C, 0xE0, 0x00);
    upd(r, 0x20, 0x1C, 0);
    upd(r, 0x40, 0x1C, 0);
    // es8389_enable(true): es8389_set_bias_on, es8389_set_mute(false)
    r[0x4D] = 0x00;
    upd(r, 0x69, 0x20, 0x20);
    seq(r, &[(0x61, 0xD9), (0x64, 0x8F), (0x10, 0xE4), (0x00, 0x01), (0x03, 0xC3), (0x24, 0x6A), (0x25, 0x0A)]);
    r[0x20] &= 0xFC;
    // es8389_set_mic_gain(30): ES8389_MIC_GAIN_30_5DB (12), input select 1
    seq(r, &[(0x72, 0x10 | 12), (0x73, 0x10 | 12)]);
    // es8389_set_vol(-5): (−5 + 95.5) / 127.5 × 255 = 181
    seq(r, &[(0x46, 181), (0x47, 181)]);
}

#[test]
fn init_ends_where_the_vendor_does() {
    for dac_ref in [true, false] {
        let bus = power_on();
        let cfg = Config { dac_reference_on_right: dac_ref, ..Config::DEFAULT };
        block_on(Es8389::new(bus.clone(), ADDR, cfg).init()).unwrap();
        let mut want = [0u8; 256];
        vendor_flow(&mut want, dac_ref);
        let got = bus.image(ADDR);
        for a in 0..256usize {
            assert_eq!(got[a], want[a], "register {a:#04x}, reference {dac_ref}");
        }
    }
}

#[test]
fn inputs_and_gain_of_each_pga() {
    let bus = power_on();
    let cfg = Config { left_input: Input::SingleA, right_input: Input::SingleB, mic_pga_db: 0, ..Config::DEFAULT };
    let mut c = Es8389::new(bus.clone(), ADDR, cfg);
    block_on(c.init()).unwrap();
    assert_eq!([bus.get(ADDR, reg::MIC1_GAIN), bus.get(ADDR, reg::MIC2_GAIN)], [0x50, 0x60]);
    block_on(c.set_mic_pga_db(18)).unwrap();
    assert_eq!([bus.get(ADDR, reg::MIC1_GAIN), bus.get(ADDR, reg::MIC2_GAIN)], [0x58, 0x68], "18.5 dB");
}

#[test]
fn setters_write_their_registers() {
    let bus = ScriptI2c::default();
    let mut c = Es8389::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(c.set_dac_volume_half_db(-40)).unwrap();
    block_on(c.set_dac_mute(true)).unwrap();
    block_on(c.set_mic_mute(true)).unwrap();
    block_on(c.set_mic_mute(false)).unwrap();
    assert_eq!(
        bus.ops(),
        [(0x46, 0xBF - 40), (0x47, 0xBF - 40), (0x40, 0x63), (0x20, 0x63), (0x20, 0x60)]
            .map(|(r, v)| I2cOp::Write(ADDR, vec![r, v]))
    );
}

#[test]
fn power_down_waits_for_the_bias_and_start_brings_it_back() {
    let bus = power_on();
    let mut c = Es8389::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(c.init()).unwrap();
    let delay = CountDelay::default();
    block_on(c.power_down(&mut delay.clone())).unwrap();
    assert_eq!(delay.total_ms(), 70);
    assert_eq!(
        [0x61, 0x64, 0x03, 0x00, 0x40].map(|r| bus.get(ADDR, r)),
        [0x59, 0x00, 0x00, 0x7E, 0x60]
    );
    block_on(c.start()).unwrap();
    assert_eq!([0x61, 0x64, 0x03, 0x00].map(|r| bus.get(ADDR, r)), [0xD9, 0x8F, 0xC3, 0x01]);
}

#[test]
fn chip_id() {
    let bus = power_on();
    assert_eq!(block_on(Es8389::new(bus, ADDR, Config::DEFAULT).chip_id()).unwrap(), [0x83, 0x89]);
}

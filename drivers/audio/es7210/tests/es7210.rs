//! ES7210: the end state of the registers compared with the vendor's flow, the clock table, and
//! the sequences of mute, gain and power-down.
//!
//! Reference: Espressif `esp_codec_dev`, `device/es7210/es7210.c` (Apache-2.0). `vendor_flow`
//! re-states what `es7210_open` (slave), `es7210_set_fs` (16 bits, I2S) and `es7210_enable` do to
//! the registers, read-modify-write steps included, so the two end states can be compared
//! register by register.

use es7210::{clock_regs, reg, Config, Error, Es7210, ADDR, MIC1, MIC2, MIC3, MIC4};
use testkit::{block_on, RegI2c};

/// Registers whose reset value is not zero (m5emu's model of the reset state).
fn power_on_image() -> RegI2c {
    let bus = RegI2c::with_device(ADDR);
    bus.set(ADDR, 0x00, 0x32);
    bus.set(ADDR, 0x06, 0x07);
    bus.set(ADDR, 0x4B, 0xFF);
    bus.set(ADDR, 0x4C, 0xFF);
    bus
}

/// The vendor's calls for `mics` (its `mic_selected`) at its default gain of 30 dB, on a plain
/// register array.
fn vendor_flow(r: &mut [u8], mics: u8) {
    let w = |r: &mut [u8], reg: u8, v: u8| r[reg as usize] = v;
    let upd = |r: &mut [u8], reg: u8, bits: u8, data: u8| {
        r[reg as usize] = (r[reg as usize] & !bits) | (bits & data)
    };
    let mic_select = |r: &mut [u8]| {
        for i in 0..4 {
            upd(r, 0x43 + i, 0x10, 0x00);
        }
        w(r, 0x4B, 0xFF);
        w(r, 0x4C, 0xFF);
        for (n, bit) in [MIC1, MIC2, MIC3, MIC4].into_iter().enumerate() {
            if mics & bit == 0 {
                continue;
            }
            let (clk, pwr) = if n < 2 { (0x0B, 0x4B) } else { (0x15, 0x4C) };
            upd(r, 0x01, clk, 0x00);
            w(r, pwr, 0x00);
            upd(r, 0x43 + n as u8, 0x10, 0x10);
            upd(r, 0x43 + n as u8, 0x0F, 10); // the gain the open sets: GAIN_30DB
        }
        let tdm = mics.count_ones() >= 3;
        w(r, 0x12, if tdm { 0x02 } else { 0x00 });
    };
    // --- es7210_open ---
    w(r, 0x00, 0xFF);
    w(r, 0x00, 0x41);
    w(r, 0x01, 0x3F);
    w(r, 0x09, 0x30);
    w(r, 0x0A, 0x30);
    w(r, 0x23, 0x2A);
    w(r, 0x22, 0x0A);
    w(r, 0x20, 0x0A);
    w(r, 0x21, 0x2A);
    upd(r, 0x08, 0x01, 0x00);
    w(r, 0x40, 0x43);
    w(r, 0x41, 0x70);
    w(r, 0x42, 0x70);
    w(r, 0x07, 0x20);
    w(r, 0x02, 0xC1);
    mic_select(r);
    // (_es7210_set_channel_gain(0xF, 30.0): the enabled ones again at 30 dB)
    let off_reg = r[0x01];
    // --- es7210_set_fs: 16 bits (TDM with 4 channels: not halved), I2S; slave: no clock change ---
    upd(r, 0x11, 0xE0, 0x60);
    upd(r, 0x11, 0x03, 0x00);
    // --- es7210_enable → es7210_start(off_reg) ---
    w(r, 0x01, off_reg);
    w(r, 0x06, 0x00);
    w(r, 0x40, 0x43);
    for i in 0..4 {
        w(r, 0x47 + i, 0x08);
    }
    mic_select(r);
    w(r, 0x40, 0x43);
    w(r, 0x00, 0x71);
    w(r, 0x00, 0x41);
}

fn driver_image(cfg: Config) -> Vec<u8> {
    let bus = power_on_image();
    let mut adc = Es7210::new(bus.clone(), ADDR, cfg);
    block_on(adc.init()).unwrap();
    bus.image(ADDR)
}

fn vendor_image(mics: u8) -> Vec<u8> {
    let mut r = power_on_image().image(ADDR);
    vendor_flow(&mut r, mics);
    r
}

#[test]
fn init_matches_the_vendor_with_four_inputs_in_tdm() {
    // the ESP32-S3-BOX layout: two microphones and the reference, MIC4 converting unused
    let cfg = Config {
        inputs: MIC1 | MIC2 | MIC3 | MIC4,
        tdm: true,
        ..Config::DEFAULT
    };
    assert_eq!(driver_image(cfg), vendor_image(0x0F));
}

#[test]
fn init_matches_the_vendor_with_two_microphones() {
    assert_eq!(driver_image(Config::DEFAULT), vendor_image(MIC1 | MIC2));
}

#[test]
fn init_matches_the_vendor_with_three_inputs() {
    // MIC1, MIC2 and the reference on MIC3: the vendor switches to TDM from three inputs on
    let cfg = Config {
        inputs: MIC1 | MIC2 | MIC3,
        tdm: true,
        ..Config::DEFAULT
    };
    assert_eq!(driver_image(cfg), vendor_image(MIC1 | MIC2 | MIC3));
}

#[test]
fn gains_per_input() {
    let cfg = Config {
        inputs: MIC1 | MIC3,
        gain_db: [37, 30, 0, 30],
        tdm: true,
        ..Config::DEFAULT
    };
    let img = driver_image(cfg);
    assert_eq!(&img[0x43..0x47], &[0x1E, 0x00, 0x10, 0x00]);
    // MIC1 alone in the first pair, MIC3 alone in the second: both pairs on
    assert_eq!((img[0x4B], img[0x4C], img[0x01]), (0x00, 0x00, 0x20));

    let bus = RegI2c::with_device(ADDR);
    let mut adc = Es7210::new(bus.clone(), ADDR, cfg);
    block_on(adc.init()).unwrap();
    bus.clear_log();
    block_on(adc.set_gain_db(3, 12)).unwrap();
    assert_eq!(bus.writes_to(ADDR), [(0x45, 0x14)]);
    assert_eq!(adc.config().gain_db[2], 12);
    // an input that is off keeps its PGA off
    block_on(adc.set_gain_db(2, 30)).unwrap();
    assert_eq!(bus.get(ADDR, 0x44), 0x0A);
    assert_eq!(block_on(adc.set_gain_db(5, 30)), Err(Error::Config));
}

#[test]
fn only_the_first_pair_powers_up_for_two_microphones() {
    let img = driver_image(Config::DEFAULT);
    assert_eq!(
        (img[0x4B], img[0x4C], img[0x01], img[0x12]),
        (0x00, 0xFF, 0x34, 0x00)
    );
    assert_eq!(img[0x11], 0x60);
}

/// The vendor's clock rows (`coeff_div`: mclk, lrck, adc_div, dll, doubler, osr) whose MCLK is
/// a multiple of 256 × fs, single speed (up to 48 kHz): what [`clock_regs`] gives for that ratio.
#[test]
fn clock_registers_are_the_vendors_rows() {
    let rows: [(u32, u32, u8, u8, u8, u8); 13] = [
        (12_288_000, 8_000, 0x03, 1, 0, 0x20),
        (16_384_000, 8_000, 0x04, 1, 0, 0x20),
        (4_096_000, 8_000, 0x01, 1, 0, 0x20),
        (12_288_000, 12_000, 0x02, 1, 0, 0x20),
        (4_096_000, 16_000, 0x01, 1, 1, 0x20),
        (16_384_000, 16_000, 0x02, 1, 0, 0x20),
        (12_288_000, 16_000, 0x03, 1, 1, 0x20),
        (11_289_600, 22_050, 0x01, 1, 0, 0x20),
        (12_288_000, 24_000, 0x01, 1, 0, 0x20),
        (8_192_000, 32_000, 0x01, 1, 1, 0x20),
        (16_384_000, 32_000, 0x01, 1, 0, 0x20),
        (11_289_600, 44_100, 0x01, 1, 1, 0x20),
        (12_288_000, 48_000, 0x01, 1, 1, 0x20),
    ];
    for (mclk, fs, div, dll, dbl, osr) in rows {
        let ratio = (mclk / fs) as u16;
        let want = (div | dbl << 6 | dll << 7, osr);
        assert_eq!(clock_regs(ratio), Some(want), "{mclk} Hz / {fs} Hz");
    }
    // the call's rate at esp-hal's MCLK: 24 kHz × 256 (not in the vendor's table, the same
    // dividers as 16 kHz × 256)
    assert_eq!(clock_regs(256), Some((0xC1, 0x20)));
}

#[test]
fn a_bad_config_sends_nothing() {
    for cfg in [
        Config {
            inputs: 0,
            ..Config::DEFAULT
        },
        Config {
            mclk_ratio: 384,
            ..Config::DEFAULT
        },
    ] {
        let bus = RegI2c::with_device(ADDR);
        let mut adc = Es7210::new(bus.clone(), ADDR, cfg);
        assert_eq!(block_on(adc.init()), Err(Error::Config));
        assert!(bus.writes_to(ADDR).is_empty());
    }
}

#[test]
fn mute_and_power_down() {
    let bus = power_on_image();
    let mut adc = Es7210::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(adc.init()).unwrap();
    bus.set(ADDR, reg::ADC34_MUTE, 0xF0);
    bus.clear_log();
    block_on(adc.set_mute(true)).unwrap();
    assert_eq!(bus.writes_to(ADDR), [(0x14, 0xF3), (0x15, 0x03)]);
    block_on(adc.set_mute(false)).unwrap();
    assert_eq!((bus.get(ADDR, 0x14), bus.get(ADDR, 0x15)), (0xF0, 0x00));
    bus.clear_log();
    block_on(adc.power_down()).unwrap();
    assert_eq!(
        bus.writes_to(ADDR),
        [
            (0x47, 0xFF),
            (0x48, 0xFF),
            (0x49, 0xFF),
            (0x4A, 0xFF),
            (0x4B, 0xFF),
            (0x4C, 0xFF),
            (0x40, 0xC0),
            (0x01, 0x7F),
            (0x06, 0x07)
        ]
    );
}

#[test]
fn an_absent_adc_is_an_i2c_error() {
    let bus = RegI2c::with_device(0x41);
    let mut adc = Es7210::new(bus, ADDR, Config::DEFAULT);
    assert!(matches!(block_on(adc.probe()), Err(Error::I2c(_))));
    assert!(matches!(block_on(adc.init()), Err(Error::I2c(_))));
}

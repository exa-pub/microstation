//! ES8388: the register writes on the bus, and the end state compared with the vendor's flow.
//!
//! Reference: Espressif `esp_codec_dev` `es8388.c` (esp-adf dc76461e, Apache-2.0), as xiaozhi's
//! `Es8388AudioCodec` calls it: `es8388_open` (slave, both directions), `es8388_set_fs` 16 bit,
//! `es8388_enable` → `es8388_start`, `es8388_set_mic_gain(24)`, `es8388_set_vol(0 dB)` and the
//! four output volumes at 30 (0 dB). `vendor_flow` re-states it on a register array, including
//! its read-modify-write steps.

use es8388::{reg, Config, Es8388, Input, Output};
use testkit::{block_on, I2cOp, RegI2c, ScriptI2c};

const ADDR: u8 = 0x10;

/// Reset values (datasheet rev 5.0 §6) of the registers the vendor reads back.
const DEFAULTS: &[(u8, u8)] = &[
    (0, 0x06), (1, 0x5C), (2, 0xC3), (3, 0xFC), (4, 0xC0), (8, 0x80), (12, 0x00), (23, 0x00),
    (25, 0x22), (43, 0x00),
];

fn power_on() -> RegI2c {
    let bus = RegI2c::with_device(ADDR);
    for &(r, v) in DEFAULTS {
        bus.set(ADDR, r, v);
    }
    bus
}

fn vendor_flow(r: &mut [u8; 256]) {
    let seq = |r: &mut [u8; 256], s: &[(u8, u8)]| s.iter().for_each(|&(a, v)| r[a as usize] = v);
    for &(a, v) in DEFAULTS {
        r[a as usize] = v;
    }
    // es8388_open, L223-286 (master_mode = false)
    seq(r, &[(25, 0x04), (1, 0x50), (2, 0x00), (0x35, 0xA0), (0x37, 0xD0), (0x39, 0xD0), (8, 0x00),
             (4, 0xC0), (0, 0x12), (23, 0x18), (24, 0x02), (38, 0x00), (39, 0x90), (42, 0x90), (43, 0x80),
             (45, 0x00), (27, 0), (26, 0), (46, 0x1E), (47, 0x1E), (48, 0), (49, 0), (4, 0x3C), (3, 0xFF),
             (9, 0xBB), (10, 0x00), (11, 0x02), (12, 0x0C), (13, 0x02), (16, 0), (17, 0), (3, 0x09)]);
    // es8388_set_fs: config_fmt (I2S = 0) and bits (16 = 3)
    r[12] &= 0xFC;
    r[23] &= 0xF9;
    r[12] = (r[12] & 0xE3) | 3 << 2;
    r[23] = (r[23] & 0xC7) | 3 << 3;
    // es8388_start, both directions
    let prev = r[43];
    r[43] = 0x80;
    if r[43] != prev {
        seq(r, &[(2, 0xF0), (2, 0x00)]);
    }
    seq(r, &[(3, 0x00), (4, 0x3C)]);
    r[25] &= 0xFB;
    // es8388_set_mic_gain(24): (24 / 3) in both nibbles
    r[9] = 0x88;
    // es8388_set_vol(0 dB) and xiaozhi's EnableOutput: the four output volumes at 30
    seq(r, &[(27, 0), (26, 0), (46, 30), (47, 30), (48, 30), (49, 30)]);
}

#[test]
fn init_ends_where_the_vendor_does() {
    let bus = power_on();
    let cfg = Config { output: Output::Both, dac_volume_half_db: 0, ..Config::DEFAULT };
    let mut c = Es8388::new(bus.clone(), ADDR, cfg);
    block_on(c.init()).unwrap();
    let mut want = [0u8; 256];
    vendor_flow(&mut want);
    let got = bus.image(ADDR);
    for a in 0..=0x39usize {
        assert_eq!(got[a], want[a], "register {a:#04x}");
    }
}

#[test]
fn the_board_picks_output_pair_inputs_and_gains() {
    let bus = power_on();
    let cfg = Config {
        left_input: Input::In2,
        right_input: Input::Differential,
        left_pga_db: 13,
        right_pga_db: 0,
        output: Output::Out2,
        dac_volume_half_db: -12,
    };
    block_on(Es8388::new(bus.clone(), ADDR, cfg).init()).unwrap();
    assert_eq!(bus.get(ADDR, reg::DACPOWER), 0x0C, "DACs up, LOUT2/ROUT2 only");
    assert_eq!(bus.get(ADDR, reg::ADCCONTROL1), 0x40, "13 dB → +12 dB left, 0 dB right");
    assert_eq!(bus.get(ADDR, reg::ADCCONTROL2), 0x70, "LINPUT2, differential right");
    assert_eq!(
        [reg::LOUT1VOL, reg::ROUT1VOL, reg::LOUT2VOL, reg::ROUT2VOL].map(|r| bus.get(ADDR, r)),
        [0, 0, 0x1E, 0x1E]
    );
    assert_eq!([bus.get(ADDR, 0x1A), bus.get(ADDR, 0x1B)], [12, 12]);
}

#[test]
fn yunliao_reference_is_the_right_adc_at_0_db() {
    let bus = power_on();
    block_on(Es8388::new(bus.clone(), ADDR, Config::YUNLIAO_REFERENCE).init()).unwrap();
    assert_eq!(bus.get(ADDR, reg::ADCCONTROL1), 0x80);
    assert_eq!(bus.get(ADDR, reg::ADCCONTROL4) >> 6, 0, "DATSEL: left slot left ADC, right slot right ADC");
}

#[test]
fn rate_does_not_enter_the_registers() {
    // MCLK = 256 fs: single speed, ratio 256 at 16 and at 24 kHz alike
    let bus = power_on();
    block_on(Es8388::new(bus.clone(), ADDR, Config::DEFAULT).init()).unwrap();
    assert_eq!([bus.get(ADDR, reg::ADCCONTROL5), bus.get(ADDR, reg::DACCONTROL2)], [0x02, 0x02]);
}

#[test]
fn setters_write_their_registers() {
    let bus = ScriptI2c::default();
    let mut c = Es8388::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(c.set_dac_volume_half_db(-20)).unwrap();
    block_on(c.set_dac_mute(true)).unwrap();
    block_on(c.set_mic_mute(true)).unwrap();
    block_on(c.set_pga_db(30, 6)).unwrap();
    block_on(c.set_inputs(Input::In1, Input::In2)).unwrap();
    assert_eq!(
        bus.ops(),
        [(0x1B, 20), (0x1A, 20), (0x19, 0x04), (0x0F, 0x24), (0x09, 0x82), (0x0A, 0x10)]
            .map(|(r, v)| I2cOp::Write(ADDR, vec![r, v]))
    );
    assert_eq!((c.config().left_pga_db, c.config().right_pga_db), (24, 6));
}

#[test]
fn power_down_and_start_again() {
    let bus = power_on();
    let mut c = Es8388::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(c.init()).unwrap();
    block_on(c.power_down()).unwrap();
    assert_eq!(bus.get(ADDR, reg::DACPOWER), 0xC0);
    assert_eq!(bus.get(ADDR, reg::ADCPOWER), 0xFF);
    assert_eq!(bus.get(ADDR, reg::DACCONTROL21), 0x9C);
    bus.clear_log();
    block_on(c.start()).unwrap();
    assert_eq!(
        bus.writes_to(ADDR),
        vec![(0x2B, 0x80), (0x02, 0xF0), (0x02, 0x00), (0x03, 0x00), (0x04, 0x30), (0x19, 0x00)]
    );
}

#[test]
fn a_bus_error_is_reported() {
    let bus = RegI2c::default(); // nothing answers
    assert!(block_on(Es8388::new(bus, ADDR, Config::DEFAULT).init()).is_err());
}

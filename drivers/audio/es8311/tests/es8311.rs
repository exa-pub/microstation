//! ES8311: the register writes on the bus, and the end state compared with the vendor's flow.
//!
//! Reference: `02_Example/Arduino/08_Audio_Test/src/esp_codec_dev/device/es8311/es8311.c` in the
//! vendor repository (Espressif `esp_codec_dev`, Apache-2.0). `vendor_flow` below re-states what
//! that file does to the registers for this board's configuration (`board_cfg.txt`: ES8311,
//! `use_mclk: 1`; `codec_init.c`: slave, both directions; `port_codec.cpp`: 16 kHz, 16 bit,
//! input gain 45 dB), including its read-modify-write steps, so that the two end states can be
//! compared register by register.

use es8311::{reg, Config, Error, Es8311, SampleRate};
use testkit::{block_on, CountDelay, RegI2c};

const ADDR: u8 = 0x18;

/// Power-on register values that the vendor's read-modify-write steps depend on (ES8311
/// datasheet register table): 0x06 = 0x03, 0x07 = 0x00, 0x09 = 0x00, 0x0A = 0x00.
fn power_on_image() -> RegI2c {
    let bus = RegI2c::with_device(ADDR);
    bus.set(ADDR, 0x00, 0x1F);
    bus.set(ADDR, 0x03, 0x10);
    bus.set(ADDR, 0x04, 0x10);
    bus.set(ADDR, 0x06, 0x03);
    bus.set(ADDR, 0x08, 0xFF);
    bus.set(ADDR, 0xFD, 0x83);
    bus.set(ADDR, 0xFE, 0x11);
    bus.set(ADDR, 0xFF, 0x01);
    bus
}

/// The vendor's calls, on a plain register array.
fn vendor_flow(r: &mut [u8], rate_hz: u32, in_gain_db: f32) {
    let w = |r: &mut [u8], reg: u8, v: u8| r[reg as usize] = v;
    // --- es8311_open, es8311.c:495-553 (master_mode = false, use_mclk = true, no inversion,
    //     no_dac_ref = false) ---
    w(r, 0x44, 0x08);
    w(r, 0x44, 0x08);
    w(r, 0x01, 0x30);
    w(r, 0x02, 0x00);
    w(r, 0x03, 0x10);
    w(r, 0x16, 0x24);
    w(r, 0x04, 0x10);
    w(r, 0x05, 0x00);
    w(r, 0x0B, 0x00);
    w(r, 0x0C, 0x00);
    w(r, 0x10, 0x1F);
    w(r, 0x11, 0x7F);
    w(r, 0x00, 0x80);
    let v = r[0x00] & 0xBF; // slave
    w(r, 0x00, v);
    w(r, 0x01, 0x3F & 0x7F & !0x40); // MCLK pin, not inverted
    let v = r[0x06] & !0x20; // BCLK not inverted
    w(r, 0x06, v);
    w(r, 0x13, 0x10);
    w(r, 0x1B, 0x0A);
    w(r, 0x1C, 0x6A);
    w(r, 0x44, 0x58);
    // --- es8311_start (esp_codec_dev_open → enable), es8311.c:261-328, work mode BOTH ---
    w(r, 0x00, 0x80);
    w(r, 0x01, 0x3F);
    let dac = r[0x09] & 0xBF;
    let adc = r[0x0A] & 0xBF;
    w(r, 0x09, dac);
    w(r, 0x0A, adc);
    w(r, 0x17, 0xBF);
    w(r, 0x0E, 0x02);
    w(r, 0x12, 0x00);
    w(r, 0x14, 0x1A);
    let v = r[0x14] & !0x40; // analog microphone
    w(r, 0x14, v);
    w(r, 0x0D, 0x01);
    w(r, 0x15, 0x40);
    w(r, 0x37, 0x08);
    w(r, 0x45, 0x00);
    // --- es8311_set_fs, es8311.c:576-586: 16 bit, I2S, sample rate ---
    let (dac, adc) = (r[0x09] | 0x0C, r[0x0A] | 0x0C);
    w(r, 0x09, dac);
    w(r, 0x0A, adc);
    let (dac, adc) = (r[0x09] & 0xFC, r[0x0A] & 0xFC);
    w(r, 0x09, dac);
    w(r, 0x0A, adc);
    // coefficient row {256·fs, fs}: pre_div 1, pre_multi 1, adc_div 1, dac_div 1, fs_mode 0,
    // lrck 0x00ff, bclk_div 4, adc_osr 0x10, dac_osr 0x20 (≤ 16 kHz) or 0x10 (es8311.c:41-142)
    let dac_osr = match rate_hz {
        8_000 | 16_000 => 0x20,
        24_000 | 32_000 | 48_000 => 0x10,
        _ => panic!("no coefficient row"),
    };
    let v = r[0x02] & 0x07;
    w(r, 0x02, v);
    w(r, 0x05, 0x00);
    let v = (r[0x03] & 0x80) | 0x10;
    w(r, 0x03, v);
    let v = (r[0x04] & 0x80) | dac_osr;
    w(r, 0x04, v);
    let v = r[0x07] & 0xC0;
    w(r, 0x07, v);
    w(r, 0x08, 0xFF);
    let v = (r[0x06] & 0xE0) | (4 - 1);
    w(r, 0x06, v);
    // --- es8311_set_mic_gain, es8311.c:362-390 ---
    let step = ((in_gain_db / 6.0) as u8).min(7);
    w(r, 0x16, step);
}

#[test]
fn end_state_equals_the_vendor_flow() {
    for (rate, hz) in [
        (SampleRate::Hz16000, 16_000),
        (SampleRate::Hz24000, 24_000),
        (SampleRate::Hz8000, 8_000),
        (SampleRate::Hz48000, 48_000),
    ] {
        let bus = power_on_image();
        let mut want = bus.image(ADDR);
        vendor_flow(&mut want, hz, 45.0);

        let mut codec = Es8311::new(bus.clone(), ADDR, Config::VENDOR);
        let mut delay = CountDelay::default();
        block_on(codec.init(rate, &mut delay)).unwrap();
        let got = bus.image(ADDR);
        for reg in 0..=0xFFusize {
            if reg == 0x32 {
                // DAC volume: the vendor's value comes out of esp_codec_dev's volume curve
                // (not part of es8311.c); ours is checked on its own below
                continue;
            }
            assert_eq!(got[reg], want[reg], "{hz} Hz: register 0x{reg:02X}");
        }
        assert_eq!(got[0x32], 0xBA);
        assert!(codec.is_started());
        assert_eq!(codec.sample_rate(), rate);
    }
}

#[test]
fn init_sequence_for_16_khz() {
    let bus = power_on_image();
    let mut codec = Es8311::new(bus.clone(), ADDR, Config::DEFAULT);
    let mut delay = CountDelay::default();
    block_on(codec.init(SampleRate::Hz16000, &mut delay)).unwrap();
    assert_eq!(delay.total_ms(), 20);
    #[rustfmt::skip]
    let want: Vec<(u8, u8)> = vec![
        // reset
        (0x00, 0x1F), (0x00, 0x00),
        // static set-up
        (0x44, 0x08), (0x44, 0x08),
        (0x01, 0x30), (0x02, 0x00), (0x03, 0x10), (0x16, 0x24), (0x04, 0x10), (0x05, 0x00),
        (0x0B, 0x00), (0x0C, 0x00), (0x10, 0x1F), (0x11, 0x7F), (0x00, 0x80), (0x01, 0x3F),
        (0x06, 0x03), (0x13, 0x10), (0x1B, 0x0A), (0x1C, 0x6A), (0x44, 0x08),
        // format and clocks: 16 bit I2S, MCLK = 256 fs, 16 kHz
        (0x09, 0x0C), (0x0A, 0x0C), (0x02, 0x00), (0x05, 0x00), (0x03, 0x10), (0x04, 0x20),
        (0x07, 0x00), (0x08, 0xFF), (0x06, 0x03),
        // power up
        (0x00, 0x80), (0x01, 0x3F), (0x09, 0x0C), (0x0A, 0x0C), (0x17, 0xBF), (0x0E, 0x02),
        (0x12, 0x00), (0x14, 0x1A), (0x0D, 0x01), (0x15, 0x40), (0x37, 0x08), (0x45, 0x00),
        // microphone gain 24 dB, DAC volume -5 dB
        (0x16, 0x04), (0x32, 0xB5),
    ];
    assert_eq!(bus.writes_to(ADDR), want);
    // every write is its own two-byte transaction to address 0x18
    for (addr, written, read) in &bus.0.borrow().transactions {
        assert_eq!((*addr, written.len(), *read), (ADDR, 2, 0));
    }
}

#[test]
fn the_24_khz_setting_differs_only_in_the_dac_oversampling() {
    let image = |rate| {
        let bus = power_on_image();
        let mut codec = Es8311::new(bus.clone(), ADDR, Config::DEFAULT);
        block_on(codec.init(rate, &mut CountDelay::default())).unwrap();
        bus.image(ADDR)
    };
    let (a, b) = (image(SampleRate::Hz16000), image(SampleRate::Hz24000));
    let diff: Vec<usize> = (0..256).filter(|i| a[*i] != b[*i]).collect();
    assert_eq!(diff, vec![0x04]);
    assert_eq!((a[0x04], b[0x04]), (0x20, 0x10));
}

#[test]
fn without_mclk_the_master_clock_is_bclk_times_8() {
    let image = |mclk_from_bclk| {
        let bus = power_on_image();
        let cfg = Config { mclk_from_bclk, ..Config::DEFAULT };
        let mut codec = Es8311::new(bus.clone(), ADDR, cfg);
        block_on(codec.init(SampleRate::Hz24000, &mut CountDelay::default())).unwrap();
        bus.image(ADDR)
    };
    let (a, b) = (image(false), image(true));
    let diff: Vec<usize> = (0..256).filter(|i| a[*i] != b[*i]).collect();
    assert_eq!(diff, vec![0x01, 0x02]);
    // MCLK_SEL (bit 7), pre-multiplier 8 (bits 4..3 = 3): es8311.c without `use_mclk`
    assert_eq!((b[0x01], b[0x02]), (0xBF, 0x18));
}

#[test]
fn changing_the_rate_rewrites_format_and_clock_registers_only() {
    let bus = power_on_image();
    let mut codec = Es8311::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(codec.init(SampleRate::Hz16000, &mut CountDelay::default())).unwrap();
    bus.clear_log();
    block_on(codec.set_sample_rate(SampleRate::Hz24000)).unwrap();
    assert_eq!(
        bus.writes_to(ADDR),
        vec![
            (0x09, 0x0C),
            (0x0A, 0x0C),
            (0x02, 0x00),
            (0x05, 0x00),
            (0x03, 0x10),
            (0x04, 0x10),
            (0x07, 0x00),
            (0x08, 0xFF),
            (0x06, 0x03),
        ]
    );
    assert_eq!(codec.sample_rate(), SampleRate::Hz24000);
}

#[test]
fn gains_volume_and_mute() {
    let bus = power_on_image();
    let mut codec = Es8311::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(codec.init(SampleRate::Hz16000, &mut CountDelay::default())).unwrap();
    bus.clear_log();
    block_on(async {
        codec.set_mic_pga_db(18).await.unwrap();
        codec.set_adc_gain_db(12).await.unwrap();
        codec.set_dac_volume_half_db(0).await.unwrap();
        codec.set_dac_mute(true).await.unwrap();
        codec.set_dac_mute(false).await.unwrap();
        codec.set_mic_mute(true).await.unwrap();
        codec.set_mic_mute(false).await.unwrap();
        codec.set_volume_percent(100, 0).await.unwrap();
        codec.set_volume_percent(50, 0).await.unwrap();
        codec.set_volume_percent(0, 0).await.unwrap();
        codec.set_volume_percent(1, 0).await.unwrap();
    });
    assert_eq!(
        bus.writes_to(ADDR),
        vec![
            (reg::SYS_14, 0x16), // MIC1 selected, 18 dB
            (reg::ADC_16, 0x02), // 12 dB
            (reg::DAC_32, 0xBF), // 0 dB
            (reg::DAC_31, 0x60), // mute
            (reg::DAC_31, 0x00),
            (reg::SDP_OUT, 0x4C), // microphone muted at the serial port
            (reg::SDP_OUT, 0x0C),
            (reg::DAC_32, 0xBF), // 100 % = 0 dB
            (reg::DAC_32, 0x96), // 50 % = -20.5 dB
            (reg::DAC_31, 0x60), // 0 % = mute
            (reg::DAC_32, 0x6F), // 1 % = -40 dB ...
            (reg::DAC_31, 0x00), // ... and unmute
        ]
    );
    assert_eq!(codec.config().mic_pga_db, 18);
    assert_eq!(codec.config().adc_gain_db, 12);
}

#[test]
fn power_down_is_the_vendor_suspend_sequence() {
    let bus = power_on_image();
    let mut codec = Es8311::new(bus.clone(), ADDR, Config::DEFAULT);
    block_on(codec.init(SampleRate::Hz16000, &mut CountDelay::default())).unwrap();
    bus.clear_log();
    block_on(codec.power_down()).unwrap();
    // es8311_suspend, es8311.c:241-259
    #[rustfmt::skip]
    let want: Vec<(u8, u8)> = vec![
        (0x32, 0x00), (0x17, 0x00), (0x0E, 0xFF), (0x12, 0x02), (0x14, 0x00), (0x0D, 0xFA),
        (0x15, 0x00), (0x02, 0x10), (0x00, 0x00), (0x00, 0x1F), (0x01, 0x30), (0x01, 0x00),
        (0x45, 0x00), (0x0D, 0xFC), (0x02, 0x00),
    ];
    assert_eq!(bus.writes_to(ADDR), want);
    assert!(!codec.is_started());
}

#[test]
fn probe_checks_the_chip_id() {
    let bus = power_on_image();
    let mut codec = Es8311::new(bus.clone(), ADDR, Config::DEFAULT);
    assert_eq!(block_on(codec.probe()), Ok(0x01));
    bus.set(ADDR, 0xFD, 0x88);
    assert_eq!(
        block_on(codec.probe()),
        Err(Error::WrongChip {
            id1: 0x88,
            id2: 0x11
        })
    );
}

#[test]
fn an_unpowered_codec_does_not_acknowledge() {
    // audio supply off (GPIO42 high): nothing at 0x18
    let bus = RegI2c::with_device(0x51);
    let mut codec = Es8311::new(bus, ADDR, Config::DEFAULT);
    assert_eq!(block_on(codec.probe()), Err(Error::I2c(testkit::BusFault)));
    assert_eq!(
        block_on(codec.init(SampleRate::Hz16000, &mut CountDelay::default())),
        Err(Error::I2c(testkit::BusFault))
    );
    assert!(!codec.is_started());
}

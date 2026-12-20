//! The es8389 driver against m5emu's ES8389 model: both directions sample for sample at 16 and
//! 24 kHz, gains, mutes, power-down, chip ID.
//!
//! Not modelled: the internal echo reference (register 0xF0 bit 3 with 0x23 bit 7; the model
//! takes 0x23 bit 7 as TDM and keeps the right ADC in the right slot). The reference is checked
//! here as register state only; the microphone slot sample for sample.
use chips::audio::es8389::{Es8389 as Model, CHIP_ID};
use chips::audio::{Air, AudioChip, AudioOut, ChipIn, ChipOut, AudioIn, Src};
use emutests::{shared, Bus, Shared};
use es8389::{Config, Es8389, Input};
use testkit::{block_on, CountDelay};

const ADDR: u8 = 0x10;

fn codec(cfg: Config) -> (Shared<Model>, Es8389<Bus>) {
    let m = shared(Model::new());
    let mut drv = Es8389::new(Bus::default().with(ADDR, &m), ADDR, cfg);
    block_on(drv.init()).unwrap();
    (m, drv)
}

fn tone(rate: u32, hz: f32, amp: f32, n: usize) -> Vec<i16> {
    (0..n)
        .map(|i| (amp * (std::f32::consts::TAU * hz * i as f32 / rate as f32).sin()) as i16)
        .collect()
}

/// A sample through a gain in decibels, as the model's paths compute it.
fn gain(s: i16, db: f32) -> i16 {
    (s as f32 * 10f32.powf(db / 20.0)).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

fn duplex(m: &Shared<Model>, rate: u32, spk: &[i16], room: &[i16]) -> (Vec<i16>, Vec<i16>) {
    let mut out: Vec<i16> = spk.iter().flat_map(|&s| [s, s]).collect();
    ChipOut::new(m.clone()).play(rate, 2, &mut out);
    let mut air = Air::default();
    air.feed(rate, room);
    let cap = ChipIn::new(m.clone()).capture(&mut air, rate, 2, room.len()).expect("capture drives its line");
    (out, cap)
}

#[test]
fn init_brings_both_paths_up_with_the_reference_selected() {
    let (m, mut c) = codec(Config::DEFAULT);
    assert_eq!(block_on(c.chip_id()).unwrap(), CHIP_ID);
    let m = m.lock().unwrap();
    assert_eq!(m.reg(0xF1) & 0x1F, 13, "state machine on");
    let (p, cap) = (m.playback(), m.capture());
    assert!(p.live() && cap.live(), "playback {p:?} capture {cap:?}");
    assert_eq!((p.port.bits, p.port.master), (16, false));
    assert_eq!(p.route, [Src::Left, Src::Right]);
    assert_eq!(p.gain_db, [-5.0, -5.0]);
    assert_eq!(cap.gain_db[0], 30.5, "PGA code 12");
    assert_eq!((m.reg(0x23) & 0x80, m.reg(0xF0) & 0x08), (0x80, 0x08), "DAC into the right slot");
}

#[test]
fn full_duplex_sample_for_sample_at_16_and_24_khz() {
    for rate in [16_000, 24_000] {
        let cfg = Config { mic_pga_db: 12, dac_volume_half_db: -12, dac_reference_on_right: false, ..Config::DEFAULT };
        let (m, _) = codec(cfg);
        {
            let m = m.lock().unwrap();
            assert_eq!((m.reg(0x23) & 0x80, m.reg(0xF0)), (0, 0x12), "no reference");
        }
        let spk = tone(rate, 1000.0, 12_000.0, 480);
        let room = tone(rate, 300.0, 1_000.0, 480);
        let (out, cap) = duplex(&m, rate, &spk, &room);
        for i in 0..spk.len() {
            assert_eq!(out[2 * i], gain(spk[i], -6.0), "{rate} Hz, speaker frame {i}");
            assert_eq!(out[2 * i + 1], out[2 * i]);
        }
        for i in 0..room.len() {
            assert_eq!(cap[2 * i], gain(room[i], 12.5), "{rate} Hz, left slot {i}");
            assert_eq!(cap[2 * i + 1], gain(room[i], 12.5), "{rate} Hz, right slot {i}");
        }
    }
}

#[test]
fn microphone_slot_with_the_reference_on() {
    let (m, _) = codec(Config { mic_pga_db: 0, ..Config::DEFAULT });
    let room = tone(24_000, 300.0, 1_000.0, 240);
    let (_, cap) = duplex(&m, 24_000, &[], &room);
    for i in 0..room.len() {
        assert_eq!(cap[2 * i], room[i], "left slot {i}");
    }
}

#[test]
fn pga_volume_and_mutes() {
    let (m, mut c) = codec(Config { left_input: Input::SingleA, ..Config::DEFAULT });
    block_on(c.set_mic_pga_db(36)).unwrap();
    block_on(c.set_dac_volume_half_db(-40)).unwrap();
    {
        let m = m.lock().unwrap();
        assert_eq!(m.capture().gain_db, [36.5, 36.5]);
        assert_eq!(m.playback().gain_db, [-20.0, -20.0]);
        assert_eq!(m.reg(0x72) >> 4, 5, "single-ended MIC1P");
    }
    block_on(c.set_dac_mute(true)).unwrap();
    assert!(m.lock().unwrap().playback().muted && m.lock().unwrap().capture().live());
    block_on(c.set_dac_mute(false)).unwrap();
    block_on(c.set_mic_mute(true)).unwrap();
    assert!(m.lock().unwrap().capture().muted && m.lock().unwrap().playback().live());
}

#[test]
fn power_down_stops_both_paths_and_start_restores_them() {
    let (m, mut c) = codec(Config::DEFAULT);
    let delay = CountDelay::default();
    block_on(c.power_down(&mut delay.clone())).unwrap();
    {
        let m = m.lock().unwrap();
        assert!(!m.playback().on && !m.capture().on);
    }
    block_on(c.start()).unwrap();
    let m = m.lock().unwrap();
    assert!(m.playback().live() && m.capture().live());
}

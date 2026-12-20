//! The es8388 driver against m5emu's ES8388 model: both directions sample for sample, the output
//! pair the board uses, and the Yunliao S3's board-loopback reference on the right ADC (the
//! model's `set_reference_inputs`, bit 1 = the right input, as `with_audio_reference(.., 2)`).
//!
//! Not modelled: the input selector (register 0x0A), so which pad carries the reference is not
//! checked here; the ALC; master-mode clocks.
use chips::audio::es8388::{Es8388 as Model, Output as ModelOutput};
use chips::audio::{Air, AudioChip, AudioIn, AudioOut, ChipIn, ChipOut, Src};
use emutests::{shared, Bus, Shared};
use es8388::{Config, Es8388, Output};
use testkit::block_on;

const ADDR: u8 = 0x10;

fn codec(model_out: ModelOutput, cfg: Config) -> (Shared<Model>, Es8388<Bus>) {
    let m = shared(Model::new(model_out));
    let mut drv = Es8388::new(Bus::default().with(ADDR, &m), ADDR, cfg);
    block_on(drv.init()).unwrap();
    (m, drv)
}

fn tone(rate: u32, hz: f32, amp: f32, n: usize) -> Vec<i16> {
    (0..n)
        .map(|i| (amp * (std::f32::consts::TAU * hz * i as f32 / rate as f32).sin()) as i16)
        .collect()
}

/// A sample through a gain in decibels, as the model's paths compute it (f32, rounded, saturated).
fn gain(s: i16, db: f32) -> i16 {
    (s as f32 * 10f32.powf(db / 20.0)).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

/// Mono samples into both slots, as a mono speaker on one output needs them.
fn stereo(mono: &[i16]) -> Vec<i16> {
    mono.iter().flat_map(|&s| [s, s]).collect()
}

/// Plays `spk` (stereo) and captures as many frames; the right input is wired to the DAC's
/// output when `reference`. Returns the speaker's frames, the DAC tap and the captured frames.
fn duplex(m: &Shared<Model>, rate: u32, spk: &[i16], room: &[i16], reference: bool) -> (Vec<i16>, Vec<i16>, Vec<i16>) {
    let mut out = spk.to_vec();
    let mut tap = Vec::new();
    ChipOut::new(m.clone()).play_tapped(rate, 2, &mut out, &mut tap);
    let mut input = ChipIn::new(m.clone());
    if reference {
        input.set_reference_inputs(0b10);
    }
    let mut air = Air::default();
    air.feed(rate, room);
    let cap = input.capture_with_reference(&mut air, rate, 2, room.len(), &tap).expect("capture drives its line");
    (out, tap, cap)
}

#[test]
fn init_brings_both_paths_up_as_configured() {
    let (m, _) = codec(ModelOutput::Out1, Config::DEFAULT);
    let m = m.lock().unwrap();
    let (p, c) = (m.playback(), m.capture());
    assert!(p.live() && c.live(), "playback {p:?} capture {c:?}");
    assert_eq!((p.port.bits, p.port.master, c.port.bits), (16, false, 16));
    assert_eq!(p.route, [Src::Left, Src::Right]);
    assert_eq!(p.gain_db, [-5.0, -5.0], "DAC −5 dB, LOUT1/ROUT1 0 dB");
    assert_eq!(c.route, [Src::Left, Src::Right]);
    assert_eq!(c.gain_db, [24.0, 24.0]);
}

/// At 16 and at 24 kHz: what the speaker gets is the SoC's samples at the DAC volume, what the
/// SoC gets is the room at the PGA gain, sample for sample.
#[test]
fn full_duplex_sample_for_sample_at_16_and_24_khz() {
    for rate in [16_000, 24_000] {
        let cfg = Config { dac_volume_half_db: -12, left_pga_db: 12, right_pga_db: 6, ..Config::DEFAULT };
        let (m, _) = codec(ModelOutput::Out1, cfg);
        let spk = stereo(&tone(rate, 1000.0, 12_000.0, 480));
        let room = tone(rate, 300.0, 1_000.0, 480);
        let (out, _, cap) = duplex(&m, rate, &spk, &room, false);
        for (i, (&o, &s)) in out.iter().zip(&spk).enumerate() {
            assert_eq!(o, gain(s, -6.0), "{rate} Hz, speaker sample {i}");
        }
        for (i, &r) in room.iter().enumerate() {
            assert_eq!(cap[2 * i], gain(r, 12.0), "{rate} Hz, left slot {i}");
            assert_eq!(cap[2 * i + 1], gain(r, 6.0), "{rate} Hz, right slot {i}");
        }
    }
}

/// Yunliao S3: microphone left at +24 dB, the speaker's signal on the right input at 0 dB.
#[test]
fn yunliao_reference_is_the_dac_output_in_the_right_slot() {
    let (m, _) = codec(ModelOutput::Out1, Config::YUNLIAO_REFERENCE);
    let rate = 24_000;
    let spk = stereo(&tone(rate, 1000.0, 8_000.0, 960));
    let room = tone(rate, 300.0, 500.0, 960);
    let (_, tap, cap) = duplex(&m, rate, &spk, &room, true);
    assert!(tap.iter().any(|&s| s != 0));
    for i in 0..room.len() {
        assert_eq!(cap[2 * i], gain(room[i], 24.0), "microphone, frame {i}");
        assert_eq!(cap[2 * i + 1], tap[i], "reference, frame {i}");
    }
}

/// The Muse Radio's speaker hangs on LOUT2/ROUT2: driving output 1 leaves it at −45 dB.
#[test]
fn the_output_pair_must_be_the_board_s() {
    let (m, _) = codec(ModelOutput::Out2, Config { output: Output::Out2, dac_volume_half_db: 0, ..Config::DEFAULT });
    assert_eq!(m.lock().unwrap().playback().gain_db, [0.0, 0.0]);
    let (m, _) = codec(ModelOutput::Out2, Config { dac_volume_half_db: 0, ..Config::DEFAULT });
    assert_eq!(m.lock().unwrap().playback().route, [Src::Zero, Src::Zero], "output 2 not enabled");
    let (m, _) = codec(ModelOutput::Out1, Config { output: Output::Both, ..Config::DEFAULT });
    assert!(m.lock().unwrap().playback().live());
}

#[test]
fn mutes_silence_one_direction_each() {
    let (m, mut c) = codec(ModelOutput::Out1, Config::DEFAULT);
    let rate = 16_000;
    let spk = stereo(&tone(rate, 1000.0, 8_000.0, 160));
    let room = tone(rate, 300.0, 500.0, 160);
    block_on(c.set_dac_mute(true)).unwrap();
    let (out, _, cap) = duplex(&m, rate, &spk, &room, false);
    assert!(out.iter().all(|&s| s == 0));
    assert!(cap.iter().any(|&s| s != 0));
    block_on(c.set_dac_mute(false)).unwrap();
    block_on(c.set_mic_mute(true)).unwrap();
    let (out, _, cap) = duplex(&m, rate, &spk, &room, false);
    assert!(out.iter().any(|&s| s != 0));
    assert!(cap.iter().all(|&s| s == 0));
}

#[test]
fn power_down_stops_both_paths_and_start_restores_them() {
    let (m, mut c) = codec(ModelOutput::Out1, Config::DEFAULT);
    block_on(c.power_down()).unwrap();
    {
        let m = m.lock().unwrap();
        assert!(!m.playback().on && !m.capture().on);
    }
    block_on(c.start()).unwrap();
    let m = m.lock().unwrap();
    assert!(m.playback().live() && m.capture().live());
}

#[test]
fn set_pga_and_volume_reach_the_paths() {
    let (m, mut c) = codec(ModelOutput::Out1, Config::DEFAULT);
    block_on(c.set_pga_db(9, 0)).unwrap();
    block_on(c.set_dac_volume_half_db(-40)).unwrap();
    let m = m.lock().unwrap();
    assert_eq!(m.capture().gain_db, [9.0, 0.0]);
    assert_eq!(m.playback().gain_db, [-20.0, -20.0]);
}

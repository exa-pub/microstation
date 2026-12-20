//! The ES7210 driver against m5emu's ES7210 model, next to the ES8311 driver and model as the
//! speaker's DAC: the box layout (two microphones and the DAC's output wired into MIC3) and its
//! variants. The model passes a reference input the speaker's samples, frame-aligned, through
//! that input's gain (unity at 30 dB).
use chips::audio::es7210::Es7210 as AdcModel;
use chips::audio::es8311::Es8311 as CodecModel;
use chips::audio::{db, scaled, Air, AudioIn, AudioOut, ChipOut};
use emutests::{shared, Bus, NoDelay, Shared};
use es7210::{slot, slots, Config, Error, Es7210, ADDR, MIC1, MIC2, MIC3, MIC4};
use testkit::block_on;

const RATE: u32 = 24_000;
const CODEC: u8 = 0x18;

fn tone(hz: f32, amp: f32, n: usize) -> Vec<i16> {
    (0..n)
        .map(|i| (amp * (std::f32::consts::TAU * hz * i as f32 / RATE as f32).sin()) as i16)
        .collect()
}

fn peak(s: &[i16]) -> i32 {
    s.iter().map(|&x| i32::from(x).abs()).max().unwrap_or(0)
}

fn column(frames: &[i16], slots: u8, slot: u8) -> Vec<i16> {
    frames
        .iter()
        .skip(usize::from(slot))
        .step_by(usize::from(slots))
        .copied()
        .collect()
}

/// The ES8311 as the speaker's DAC (its ADC port silent, as the vendor's DAC-only mode) and the
/// ES7210 on one bus, both brought up by their drivers.
fn board(cfg: Config, reference_inputs: u8) -> (Shared<CodecModel>, Shared<AdcModel>) {
    let (codec, adc) = (shared(CodecModel::new()), shared(AdcModel::new()));
    adc.lock().unwrap().set_reference_inputs(reference_inputs);
    let bus = || Bus::default().with(CODEC, &codec).with(ADDR, &adc);
    let mut dac = es8311::Es8311::new(bus(), CODEC, es8311::Config::DEFAULT);
    block_on(dac.init(es8311::SampleRate::Hz24000, &mut NoDelay)).unwrap();
    block_on(dac.set_mic_mute(true)).unwrap();
    block_on(Es7210::new(bus(), ADDR, cfg).init()).unwrap();
    (codec, adc)
}

/// The speaker plays `spk` while the room has `room`; the ADC is read in pieces of 64 frames as
/// a DMA ring would hand them out. Returns what the DAC put out and the captured frames.
fn play_and_capture(
    codec: &Shared<CodecModel>,
    adc: &Shared<AdcModel>,
    slots: u8,
    mut spk: Vec<i16>,
    room: &[i16],
) -> (Vec<i16>, Vec<i16>) {
    let mut dac = Vec::new();
    ChipOut::new(codec.clone()).play_tapped(RATE, 1, &mut spk, &mut dac);
    let mut air = Air::default();
    air.feed(RATE, room);
    let mut frames = Vec::new();
    for at in (0..dac.len()).step_by(64) {
        let n = 64.min(dac.len() - at);
        let got = adc
            .lock()
            .unwrap()
            .capture_with_reference(&mut air, RATE, slots, n, &dac[at..at + n])
            .expect("the ADC drives its line");
        frames.extend(got);
    }
    (dac, frames)
}

const BOX: Config = Config {
    inputs: MIC1 | MIC2 | MIC3,
    gain_db: [30, 30, 30, 0],
    tdm: true,
    mclk_ratio: 256,
};

#[test]
fn the_driver_reaches_the_model() {
    let adc = shared(AdcModel::new());
    let mut drv = Es7210::new(Bus::default().with(ADDR, &adc), ADDR, BOX);
    block_on(drv.probe()).unwrap();
    block_on(drv.init()).unwrap();
    let m = adc.lock().unwrap();
    assert_eq!(m.tdm_slot_bits(), Some(16), "TDM, 16-bit slots");
    let gains: Vec<Option<f64>> = (0..4).map(|n| m.adc_gain(n)).collect();
    assert_eq!(
        gains,
        [Some(1.0), Some(1.0), Some(1.0), None],
        "MIC1..MIC3 at 30 dB, MIC4 off"
    );
}

#[test]
fn an_absent_adc_is_a_nack() {
    let adc = shared(AdcModel::new());
    let mut drv = Es7210::new(Bus::default().with(0x41, &adc), ADDR, BOX);
    assert!(matches!(block_on(drv.probe()), Err(Error::I2c(_))));
}

/// The box layout: the reference slot is what the DAC played, sample for sample in the same
/// frame as the microphones; the microphones hear the room.
#[test]
fn the_reference_slot_carries_the_speaker_frame_aligned() {
    let (codec, adc) = board(BOX, MIC3);
    let n = 2400;
    let room = tone(300.0, 1000.0, n);
    let (dac, frames) = play_and_capture(&codec, &adc, slots(true), tone(1000.0, 8000.0, n), &room);
    assert_eq!(frames.len(), n * 4);
    // the DAC at -5 dB (the driver's default volume)
    assert!(
        (peak(&dac) - (8000.0 * 10f32.powf(-5.0 / 20.0)) as i32).abs() < 50,
        "{}",
        peak(&dac)
    );
    let ref_slot = slot(3, true).unwrap();
    assert_eq!(ref_slot, 1);
    assert_eq!(
        column(&frames, 4, ref_slot),
        dac,
        "the reference is the DAC's output, frame for frame"
    );
    for mic in [1, 2] {
        assert_eq!(
            column(&frames, 4, slot(mic, true).unwrap()),
            room,
            "MIC{mic} hears the room"
        );
    }
    assert!(
        column(&frames, 4, slot(4, true).unwrap())
            .iter()
            .all(|&s| s == 0),
        "MIC4 is off"
    );
}

/// A reference input at a lower gain (a line-level signal into a microphone input): the same
/// samples, scaled by that input's gain.
#[test]
fn the_reference_takes_its_own_gain() {
    let cfg = Config {
        gain_db: [30, 30, 0, 0],
        ..BOX
    };
    let (codec, adc) = board(cfg, MIC3);
    let (dac, frames) = play_and_capture(&codec, &adc, 4, tone(1000.0, 8000.0, 1200), &[]);
    let want: Vec<i16> = dac.iter().map(|&s| scaled(s, db(-30.0))).collect();
    assert_eq!(column(&frames, 4, 1), want);
    assert!(peak(&want) > 100);
}

/// A board that wires the speaker into MIC4: the reference is the last slot.
#[test]
fn a_reference_on_mic4() {
    let cfg = Config {
        inputs: MIC1 | MIC2 | MIC4,
        gain_db: [30; 4],
        ..BOX
    };
    let (codec, adc) = board(cfg, MIC4);
    let room = tone(300.0, 1000.0, 1200);
    let (dac, frames) = play_and_capture(&codec, &adc, 4, tone(1000.0, 8000.0, 1200), &room);
    assert_eq!(slot(4, true), Some(3));
    assert_eq!(column(&frames, 4, 3), dac);
    assert!(
        column(&frames, 4, slot(3, true).unwrap())
            .iter()
            .all(|&s| s == 0),
        "MIC3 is off"
    );
    assert_eq!(column(&frames, 4, 0), room);
}

/// Two microphones in standard I2S: MIC1 left, MIC2 right, no TDM.
#[test]
fn two_microphones_in_standard_i2s() {
    let cfg = Config {
        gain_db: [33, 30, 30, 30],
        ..Config::DEFAULT
    };
    let (codec, adc) = board(cfg, 0);
    assert_eq!(adc.lock().unwrap().tdm_slot_bits(), None);
    let room = tone(300.0, 1000.0, 1200);
    let (_, frames) = play_and_capture(
        &codec,
        &adc,
        slots(false),
        tone(1000.0, 8000.0, 1200),
        &room,
    );
    let louder: Vec<i16> = room.iter().map(|&s| scaled(s, db(3.0))).collect();
    assert_eq!(column(&frames, 2, 0), louder, "MIC1 at 33 dB");
    assert_eq!(column(&frames, 2, 1), room, "MIC2 at 30 dB");
}

#[test]
fn mute_and_power_down_silence_every_slot() {
    let (codec, adc) = board(BOX, MIC3);
    let bus = Bus::default().with(ADDR, &adc);
    let mut drv = Es7210::new(bus, ADDR, BOX);
    block_on(drv.set_mute(true)).unwrap();
    let room = tone(300.0, 1000.0, 640);
    let (_, frames) = play_and_capture(&codec, &adc, 4, tone(1000.0, 8000.0, 640), &room);
    assert!(frames.iter().all(|&s| s == 0), "muted");
    block_on(drv.set_mute(false)).unwrap();
    let (_, frames) = play_and_capture(&codec, &adc, 4, tone(1000.0, 8000.0, 640), &room);
    assert!(peak(&frames) > 1000, "unmuted");
    block_on(drv.power_down()).unwrap();
    let (_, frames) = play_and_capture(&codec, &adc, 4, tone(1000.0, 8000.0, 640), &room);
    assert!(frames.iter().all(|&s| s == 0), "powered down");
    assert!((0..4).all(|n| adc.lock().unwrap().adc_gain(n).is_none()));
}

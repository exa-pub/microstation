//! The es7243e driver against m5emu's ES7243E model: capture sample for sample at 16 and 24 kHz
//! on the boards' addresses, a gain per input, mute, power-down, chip ID.
//!
//! No board in the support list wires a reference into the second input, and the model's boards
//! wire none; the right slot is checked as a second microphone.
use chips::audio::es7243e::{Es7243e as Model, CHIP_ID};
use chips::audio::{Air, AudioChip, AudioIn, ChipIn, Framing};
use emutests::{shared, Bus, Shared};
use es7243e::{Config, Es7243e};
use testkit::block_on;

fn adc(addr: u8, cfg: Config) -> (Shared<Model>, Es7243e<Bus>) {
    let m = shared(Model::new());
    let mut drv = Es7243e::new(Bus::default().with(addr, &m), addr, cfg);
    block_on(drv.init()).unwrap();
    (m, drv)
}

fn tone(rate: u32, hz: f32, amp: f32, n: usize) -> Vec<i16> {
    (0..n)
        .map(|i| (amp * (std::f32::consts::TAU * hz * i as f32 / rate as f32).sin()) as i16)
        .collect()
}

fn gain(s: i16, db: f32) -> i16 {
    (s as f32 * 10f32.powf(db / 20.0)).round().clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

fn capture(m: &Shared<Model>, rate: u32, room: &[i16]) -> Option<Vec<i16>> {
    let mut air = Air::default();
    air.feed(rate, room);
    ChipIn::new(m.clone()).capture(&mut air, rate, 2, room.len())
}

#[test]
fn init_starts_capture_as_the_vendor_does() {
    // the SenseCAP Watcher's address (0x14) and the UNIHIKER K10's (0x11)
    for addr in [0x14, 0x11] {
        let (m, mut a) = adc(addr, Config::DEFAULT);
        assert_eq!(block_on(a.chip_id()).unwrap(), CHIP_ID);
        let c = m.lock().unwrap().capture();
        assert!(c.live(), "{c:?}");
        assert_eq!((c.port.framing, c.port.bits, c.port.master), (Framing::I2s, 24, false));
        assert_eq!(c.gain_db, [30.0, 30.0]);
    }
}

#[test]
fn capture_sample_for_sample_at_16_and_24_khz() {
    for rate in [16_000, 24_000] {
        let (m, _) = adc(0x10, Config { pga1_db: 12, pga2_db: 0 });
        let room = tone(rate, 300.0, 2_000.0, 480);
        let cap = capture(&m, rate, &room).expect("capture drives its line");
        for i in 0..room.len() {
            assert_eq!(cap[2 * i], gain(room[i], 12.0), "{rate} Hz, AIN1 frame {i}");
            assert_eq!(cap[2 * i + 1], room[i], "{rate} Hz, AIN2 frame {i}");
        }
    }
}

#[test]
fn gains_mute_and_power_down() {
    let (m, mut a) = adc(0x10, Config::DEFAULT);
    block_on(a.set_pga_db(37, 34)).unwrap();
    assert_eq!(m.lock().unwrap().capture().gain_db, [37.5, 34.5]);
    block_on(a.set_mute(true)).unwrap();
    let room = tone(16_000, 300.0, 100.0, 64);
    assert!(capture(&m, 16_000, &room).unwrap().iter().all(|&s| s == 0));
    block_on(a.set_mute(false)).unwrap();
    block_on(a.power_down()).unwrap();
    assert!(capture(&m, 16_000, &room).is_none(), "a stopped ADC does not drive its line");
    block_on(a.start()).unwrap();
    let c = m.lock().unwrap().capture();
    assert!(c.live());
    assert_eq!(c.gain_db, [37.5, 34.5], "start keeps the gains");
}

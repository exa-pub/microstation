//! The aw88298 driver against m5emu's AW88298 model: what reaches the speaker of what the SoC
//! plays, as on the CoreS3.
//!
//! Modelled: the ID, reset by 55AAh, power-down, I2S enable, mute, the volume. The model takes
//! the volume as 0.5 dB a step throughout; the datasheet's upper nibble is 6 dB a step, so the
//! two agree below 6 dB only and the tests stay there. Not modelled: the rate, slot and format
//! (the samples pass whatever I2SCTRL says), the boost.
use aw88298::{Aw88298, CHIP_ID};
use chips::audio::aw88298::Aw88298 as Model;
use chips::audio::AudioOut;
use emutests::{shared, Bus, Shared};
use testkit::block_on;

const ADDR: u8 = 0x36;

fn amp() -> (Shared<Model>, Aw88298<Bus>) {
    let m = shared(Model::new());
    let drv = Aw88298::new(Bus::default().with(ADDR, &m), ADDR);
    (m, drv)
}

fn play(m: &Shared<Model>, rate: u32) -> [i16; 2] {
    let mut s = [1000i16, -1000];
    m.lock().unwrap().play(rate, 1, &mut s);
    s
}

#[test]
fn identifies_itself() {
    let (_, mut a) = amp();
    assert_eq!(block_on(a.chip_id()).unwrap(), CHIP_ID);
}

#[test]
fn silent_until_init_then_full_scale_at_both_call_rates() {
    for rate in [16_000, 24_000] {
        let (m, mut a) = amp();
        assert_eq!(play(&m, rate), [0, 0], "powered down at reset");
        block_on(a.init(rate)).unwrap();
        assert_eq!(play(&m, rate), [1000, -1000], "{rate}");
        let sr = if rate == 16_000 { 3 } else { 5 };
        assert_eq!(m.lock().unwrap().regs[0x06], 0x14C0 | sr);
    }
}

#[test]
fn rate_changes_keep_the_sound() {
    let (m, mut a) = amp();
    block_on(a.init(16_000)).unwrap();
    block_on(a.set_rate(24_000)).unwrap();
    assert_eq!(m.lock().unwrap().regs[0x06], 0x14C5);
    assert_eq!(play(&m, 24_000), [1000, -1000]);
}

#[test]
fn volume_mute_and_power() {
    let (m, mut a) = amp();
    block_on(a.init(24_000)).unwrap();
    block_on(a.set_volume_half_db(6)).unwrap(); // −3 dB
    assert_eq!(play(&m, 24_000), [708, -708]);
    block_on(a.set_mute(true)).unwrap();
    assert_eq!(play(&m, 24_000), [0, 0]);
    block_on(a.set_mute(false)).unwrap();
    assert_eq!(play(&m, 24_000), [708, -708]);
    block_on(a.power_down()).unwrap();
    assert_eq!(play(&m, 24_000), [0, 0]);
    block_on(a.set_powered(true)).unwrap();
    assert_eq!(play(&m, 24_000), [708, -708]);
}

/// Losing the supply resets the chip: `init` again brings the sound back.
#[test]
fn init_after_a_power_cycle() {
    let (m, mut a) = amp();
    block_on(a.init(24_000)).unwrap();
    m.lock().unwrap().set_powered(false);
    m.lock().unwrap().set_powered(true);
    assert_eq!(play(&m, 24_000), [0, 0]);
    block_on(a.init(24_000)).unwrap();
    assert_eq!(play(&m, 24_000), [1000, -1000]);
}

//! The aw87559 driver against m5emu's AW87559 model, as on the Echo Pyramid.
//!
//! Modelled: the ID, the speaker path on while EN_SW and EN_PA are set, the gain. The model's
//! power-on values (SYSCTRL 00h, PAGR 00h) are guesses: the datasheet has 38h and 10h; the
//! driver writes what it needs either way.
use aw87559::{Aw87559, CHIP_ID};
use chips::audio::aw87559::{Aw87559 as Model, ADDRESS};
use chips::audio::AudioChip;
use emutests::{shared, Bus, Shared};
use testkit::block_on;

fn amp() -> (Shared<Model>, Aw87559<Bus>) {
    let m = shared(Model::new());
    let drv = Aw87559::new(Bus::default().with(ADDRESS, &m), ADDRESS);
    (m, drv)
}

#[test]
fn echo_pyramid_plays_at_16_5_db() {
    let (m, mut a) = amp();
    assert_eq!(block_on(a.chip_id()).unwrap(), CHIP_ID);
    assert!(!m.lock().unwrap().playback().on);
    block_on(a.init(33)).unwrap();
    let p = m.lock().unwrap().playback();
    assert!(p.live());
    assert_eq!(p.gain_db[0], 16.5);
}

#[test]
fn gain_and_off() {
    let (m, mut a) = amp();
    block_on(a.init(33)).unwrap();
    block_on(a.set_gain_half_db(48)).unwrap();
    assert_eq!(m.lock().unwrap().gain_db(), 24.0);
    block_on(a.set_enabled(false)).unwrap();
    assert!(!m.lock().unwrap().enabled());
    block_on(a.set_enabled(true)).unwrap();
    assert!(m.lock().unwrap().enabled());
}

#[test]
fn absent_chip_is_an_error() {
    let m = shared(Model::new());
    let mut a = Aw87559::new(Bus::default().with(0x58, &m), ADDRESS);
    assert!(block_on(a.init(33)).is_err());
}

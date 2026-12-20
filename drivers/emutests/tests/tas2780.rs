//! The tas2780 driver against m5emu's TAS2780 model: the Satellite1's speaker amplifier.
//!
//! Modelled: pages and books, the reset, the presence value, mode control, the amplifier
//! level, the input slot and word length, the volume, SDZ. Not modelled: sensing, the limiter,
//! the power modes' effect.
use chips::audio::tas2780::Tas2780 as Model;
use chips::audio::{AudioChip, Framing, Port, Src};
use emutests::{shared, Bus};
use tas2780::{Channel, Config, Tas2780, ESPHOME};
use testkit::{block_on, CountDelay};

#[test]
fn silent_after_init_plays_after_activate() {
    let m = shared(Model::new(7));
    let a = m.lock().unwrap().address();
    assert_eq!(a, 0x3F);
    let mut d = Tas2780::new(Bus::default().with(a, &m), a);
    let full = Config {
        amp_level: 20,
        channel: Channel::Left,
        ..ESPHOME
    };
    block_on(d.init(full, &mut CountDelay::default())).unwrap();
    assert!(!m.lock().unwrap().playback().on, "software shutdown");
    block_on(d.activate()).unwrap();
    let p = m.lock().unwrap().playback();
    assert!(p.live());
    assert_eq!(
        p.port,
        Port {
            framing: Framing::I2s,
            bits: 32,
            master: false
        }
    );
    assert_eq!(p.route, [Src::Left, Src::Zero]);
    assert_eq!(p.gain_db, [0.0, 0.0]);
    block_on(d.set_attenuation(40)).unwrap();
    assert_eq!(m.lock().unwrap().playback().gain_db, [-20.0, -20.0]);
    block_on(d.set_mute(true)).unwrap();
    assert!(m.lock().unwrap().playback().muted);
    block_on(d.deactivate()).unwrap();
    assert!(!m.lock().unwrap().playback().on);
}

#[test]
fn esphome_defaults_mix_both_channels_at_level_8() {
    let m = shared(Model::new(7));
    let mut d = Tas2780::new(Bus::default().with(0x3F, &m), 0x3F);
    block_on(d.init(ESPHOME, &mut CountDelay::default())).unwrap();
    block_on(d.activate()).unwrap();
    let p = m.lock().unwrap().playback();
    assert_eq!(p.route[0], Src::Mix);
    assert_eq!(p.gain_db, [-6.0, -6.0], "level 8 is 6 dB below 20");
}

#[test]
fn held_in_shutdown_it_is_not_found() {
    let m = shared(Model::new(7));
    m.lock().unwrap().set_reset(true);
    let mut d = Tas2780::new(Bus::default().with(0x3F, &m), 0x3F);
    assert!(block_on(d.init(ESPHOME, &mut CountDelay::default())).is_err());
}

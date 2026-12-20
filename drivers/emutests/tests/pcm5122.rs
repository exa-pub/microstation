//! The pcm5122 driver against m5emu's PCM5122 model: the Satellite1's line out.
//!
//! Modelled: pages, the register reset, power states, soft mute, XSMT, format, data path,
//! volumes, the analog gain. Not modelled: the PLL and clock detection.
use chips::audio::pcm5122::Pcm5122 as Model;
use chips::audio::{AudioChip, Framing, Port, Src};
use emutests::{shared, Bus};
use pcm5122::{Bits, Pcm5122, DVOL_0DB};
use testkit::{block_on, CountDelay};

const A: u8 = 0x4D;

#[test]
fn plays_once_unmuted_and_xsmt_high() {
    let m = shared(Model::new());
    m.lock().unwrap().set_xsmt(false);
    let mut d = Pcm5122::new(Bus::default().with(A, &m), A);
    block_on(d.init(Bits::B32, DVOL_0DB, &mut CountDelay::default())).unwrap();
    m.lock().unwrap().set_xsmt(true);
    assert!(m.lock().unwrap().playback().muted, "soft-muted by init");
    block_on(d.set_mute(false)).unwrap();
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
    assert_eq!(p.route, [Src::Left, Src::Right]);
    assert_eq!(p.gain_db, [0.0, 0.0]);
    assert_eq!(block_on(d.power_state()).unwrap(), 5);
    block_on(d.set_volume(DVOL_0DB + 12)).unwrap();
    assert_eq!(m.lock().unwrap().playback().gain_db, [-6.0, -6.0]);
    block_on(d.set_standby(true)).unwrap();
    assert_eq!(block_on(d.power_state()).unwrap(), 8);
    assert!(!m.lock().unwrap().playback().on);
}

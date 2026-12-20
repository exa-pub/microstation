//! The tlv320aic3x driver against m5emu's TLV320AIC3204 and TLV320AIC3104 models: what the
//! playback path does after the driver.
//!
//! Modelled: pages, reset, clock divider power, the interface format, DAC power, routing,
//! volumes and mutes, output drivers. Not modelled: the PLL, processing blocks, timing.
use chips::audio::tlv320aic3104::{Output as Out3104, Tlv320aic3104};
use chips::audio::tlv320aic3204::{Output, Tlv320aic3204};
use chips::audio::{AudioChip, Framing, Port, Src};
use emutests::{shared, Bus};
use esp_periph::i2c::I2cDevice;
use testkit::block_on;
use tlv320aic3x::{Aic3104, Aic3204, ADDR};

#[test]
fn aic3204_plays_after_init_and_the_dac_power_up() {
    for (out, db) in [(Output::LineOut, 0.0), (Output::Headphone, -2.0)] {
        let m = shared(Tlv320aic3204::new(out));
        let mut c = Aic3204::new(Bus::default().with(ADDR, &m));
        block_on(c.init()).unwrap();
        assert!(
            !m.lock().unwrap().playback().on,
            "the DACs wait for the soft stepping"
        );
        block_on(c.power_dacs(0)).unwrap();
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
        assert_eq!(p.gain_db, [db, db], "{out:?}");
        block_on(c.set_volume(-12)).unwrap();
        assert_eq!(m.lock().unwrap().playback().gain_db, [db - 6.0, db - 6.0]);
        block_on(c.set_mute(true)).unwrap();
        assert!(m.lock().unwrap().playback().muted);
    }
}

/// The XVF3800 sets the AIC3104 up (here: the DACs and line outputs powered, routed at 0 dB,
/// levels 3 dB); the host's volume and level change what plays.
#[test]
fn aic3104_volume_and_level_on_a_codec_the_xvf3800_set_up() {
    let m = shared(Tlv320aic3104::new(Out3104::LineOut));
    {
        let mut x = m.lock().unwrap();
        for (r, v) in [
            (0u8, 0u8),
            (7, 0x0A),
            (37, 0xC0),
            (82, 0x80),
            (92, 0x80),
            (86, 0x39),
            (93, 0x39),
            (43, 0),
            (44, 0),
        ] {
            x.start(false);
            x.write(r);
            x.write(v);
            x.stop();
        }
        assert_eq!(x.playback().gain_db, [3.0, 3.0]);
    }
    let mut c = Aic3104::new(Bus::default().with(ADDR, &m));
    block_on(c.set_dac(12, false)).unwrap();
    block_on(c.set_output_level(6)).unwrap();
    let p = m.lock().unwrap().playback();
    assert!(p.live());
    assert_eq!(p.gain_db, [0.0, 0.0], "-6 dB DAC, 6 dB level");
    block_on(c.set_dac(0, true)).unwrap();
    assert!(m.lock().unwrap().playback().muted);
    assert_eq!(
        m.lock().unwrap().reg(0, 86) & 0x0F,
        0x09,
        "power and unmute kept"
    );
}

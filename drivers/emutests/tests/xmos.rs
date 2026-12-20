//! The xmos driver against m5emu's XU316 model (FFVA on I2C, the Satellite1 firmware on SPI)
//! and its XVF3800 stub.
//!
//! Modelled: the device-control framing, the DFU version, values kept and read back, the
//! speaker and microphone mutes, reset, the Satellite1's status report and GPIO port. Not
//! modelled: the pipeline stages' effect on the audio, beamforming, the XVF3800's parameters
//! beyond storing them.
use std::convert::Infallible;

use chips::audio::AudioChip;
use chips::dsp::xu316::{self, Xu316};
use chips::dsp::xvf3800::Xvf3800;
use chips::SpiDevice as _;
use embedded_hal::spi::{ErrorType, Operation};
use emutests::{shared, Bus, Shared};
use testkit::block_on;
use xmos::{ffva, sat1, xvf, Error, Report, Stage, XmosI2c, XmosSpi, XU316_ADDR, XVF3800_ADDR};

fn xu316(version: [u8; 3]) -> (Shared<Xu316>, XmosI2c<Bus>) {
    let m = shared(Xu316::new(version));
    (
        m.clone(),
        XmosI2c::new(Bus::default().with(XU316_ADDR, &m), XU316_ADDR),
    )
}

#[test]
fn voice_pe_version_and_stages() {
    let (_, mut x) = xu316([1, 3, 1]);
    assert_eq!(block_on(x.version()).unwrap(), [1, 3, 1]);
    block_on(x.set_stages(Stage::Agc, Stage::Ns)).unwrap();
    let mut v = [0u8];
    block_on(x.read(ffva::CHANNEL_0_STAGE, &mut v)).unwrap();
    assert_eq!(v, [Stage::Agc as u8]);
    block_on(x.read(ffva::CHANNEL_1_STAGE, &mut v)).unwrap();
    assert_eq!(v, [Stage::Ns as u8]);
    // AEC off on the comms slot: the raw microphones
    block_on(x.set_stages(Stage::None, Stage::Ns)).unwrap();
    block_on(x.read(ffva::CHANNEL_0_STAGE, &mut v)).unwrap();
    assert_eq!(v, [0]);
}

#[test]
fn respeaker_lite_mutes() {
    let (m, mut x) = xu316([1, 1, 0]);
    assert!(m.lock().unwrap().playback().live());
    block_on(x.set_speaker_mute(true)).unwrap();
    assert!(!m.lock().unwrap().playback().live());
    block_on(x.set_speaker_mute(false)).unwrap();
    assert!(m.lock().unwrap().playback().live());
    assert!(!block_on(x.mic_muted()).unwrap());
    m.lock().unwrap().set_mic_muted(true);
    assert!(block_on(x.mic_muted()).unwrap());
    assert!(!m.lock().unwrap().capture().live());
}

#[test]
fn held_in_reset_it_does_not_answer() {
    let (m, mut x) = xu316([1, 3, 1]);
    m.lock().unwrap().set_reset(true);
    assert!(matches!(block_on(x.version()), Err(Error::Bus(_))));
    m.lock().unwrap().set_reset(false);
    assert_eq!(block_on(x.version()).unwrap(), [1, 3, 1]);
}

#[test]
fn xvf3800_version_and_parameters() {
    let m = shared(Xvf3800::new());
    let mut x = XmosI2c::new(Bus::default().with(XVF3800_ADDR, &m), XVF3800_ADDR);
    let mut v = [0u8; 3];
    block_on(x.read(xvf::VERSION, &mut v)).unwrap();
    assert_eq!(v, [2, 0, 6]);
    block_on(x.set_aec(false)).unwrap();
    let mut b = [0u8];
    block_on(x.read(xvf::SHF_BYPASS, &mut b)).unwrap();
    assert_eq!(b, [1]);
    block_on(x.set_fixed_beam(Some(0.75))).unwrap();
    assert_eq!(
        block_on(x.read_f32s::<2>(xvf::AEC_FIXEDBEAMSAZIMUTH_VALUES)).unwrap(),
        [0.75, 0.75]
    );
    block_on(x.write_f32s(xvf::AUDIO_MGR_MIC_GAIN, [4.0])).unwrap();
    assert_eq!(
        block_on(x.read_f32s::<1>(xvf::AUDIO_MGR_MIC_GAIN)).unwrap(),
        [4.0]
    );
}

/// The model's SPI port behind `embedded-hal-async`'s SpiDevice: one transaction a frame.
struct Spi(Shared<Xu316>);
impl ErrorType for Spi {
    type Error = Infallible;
}
impl embedded_hal_async::spi::SpiDevice for Spi {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Infallible> {
        for op in ops {
            let Operation::TransferInPlace(b) = op else {
                unimplemented!()
            };
            let rx = self.0.lock().unwrap().transfer(b, b.len(), true);
            b.copy_from_slice(&rx);
        }
        Ok(())
    }
}

#[test]
fn satellite1_over_spi() {
    let m = shared(Xu316::with_spi_control([1, 1, 0, 0, 0]));
    let mut x = XmosSpi::new(Spi(m.clone()));
    let s = block_on(x.status()).unwrap();
    assert_eq!(s[0], sat1::READY);
    assert_eq!(
        s[1] & (sat1::IN_A_UP | sat1::IN_A_DOWN),
        sat1::IN_A_UP | sat1::IN_A_DOWN,
        "keys released"
    );
    let mut v = [0u8];
    block_on(x.read(sat1::CONTROL_VERSION, &mut v)).unwrap();
    assert_eq!(v, [sat1::PROTOCOL_VERSION]);
    assert_eq!(block_on(x.version()).unwrap(), [1, 1, 0, 0, 0]);
    assert!(matches!(
        block_on(x.set_pin(3, true)).unwrap(),
        Report::Status(_)
    ));
    assert_eq!(m.lock().unwrap().port_out_a(), 1 << 3);
    m.lock().unwrap().set_port_key(xu316::PORT_A_UP, true);
    assert_eq!(
        block_on(x.status()).unwrap()[1] & sat1::IN_A_UP,
        0,
        "Up pressed"
    );
    m.lock().unwrap().set_reset(true);
    assert!(matches!(block_on(x.status()), Err(Error::Frame(0))));
}

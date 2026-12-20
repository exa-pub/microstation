use std::cell::RefCell;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::rc::Rc;

use embedded_hal::spi::{ErrorType, Operation};
use testkit::{block_on, CountDelay, I2cOp, ScriptI2c};
use xmos::{
    dfu, ffva, hard_reset, sat1, xvf, Error, Param, Report, Stage, XmosI2c, XmosSpi, FFVA_RESET,
    XU316_ADDR, XVF3800_ADDR,
};

const A: u8 = XU316_ADDR;

#[test]
fn version_is_a_request_then_status_and_three_bytes() {
    let bus = ScriptI2c::default();
    let mut x = XmosI2c::new(bus.clone(), A);
    bus.answer(&[0, 1, 3, 1]);
    assert_eq!(block_on(x.version()).unwrap(), [1, 3, 1]);
    assert_eq!(
        bus.ops(),
        vec![I2cOp::Write(A, vec![240, 88 | 0x80, 4]), I2cOp::Read(A, 4)]
    );
    let _ = dfu::GETVERSION;
}

#[test]
fn a_status_other_than_done_is_an_error() {
    let bus = ScriptI2c::default();
    let mut x = XmosI2c::new(bus.clone(), A);
    bus.answer(&[1, 0, 0, 0]);
    assert_eq!(block_on(x.version()), Err(Error::Status(1)));
}

#[test]
fn ffva_stages_mutes_as_esphome_and_formatbce_send_them() {
    let bus = ScriptI2c::default();
    let mut x = XmosI2c::new(bus.clone(), A);
    block_on(x.set_stages(Stage::Agc, Stage::Ns)).unwrap();
    block_on(x.set_speaker_mute(true)).unwrap();
    block_on(x.set_speaker_mute(false)).unwrap();
    bus.answer(&[0, 1]);
    assert!(block_on(x.mic_muted()).unwrap());
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(A, vec![241, 0x30, 1, 4]),
            I2cOp::Write(A, vec![241, 0x40, 1, 3]),
            I2cOp::Write(A, vec![241, 0x10, 1, 0]),
            I2cOp::Write(A, vec![241, 0x10, 1, 1]),
            I2cOp::Write(A, vec![241, 0x81, 2]),
            I2cOp::Read(A, 2),
        ]
    );
    let _ = ffva::VNR;
}

#[test]
fn xvf3800_aec_beam_and_floats_little_endian() {
    let bus = ScriptI2c::default();
    let mut x = XmosI2c::new(bus.clone(), XVF3800_ADDR);
    let a = XVF3800_ADDR;
    block_on(x.set_aec(false)).unwrap();
    block_on(x.set_fixed_beam(Some(1.5))).unwrap();
    block_on(x.set_fixed_beam(None)).unwrap();
    block_on(x.write_f32s(xvf::AUDIO_MGR_MIC_GAIN, [2.0])).unwrap();
    let mut ans = vec![0u8];
    for f in [0.5f32, 1.0, -1.0, 3.0] {
        ans.extend(f.to_le_bytes());
    }
    bus.answer(&ans);
    assert_eq!(
        block_on(x.read_f32s::<4>(xvf::AEC_AZIMUTH_VALUES)).unwrap(),
        [0.5, 1.0, -1.0, 3.0]
    );
    let f = 1.5f32.to_le_bytes();
    assert_eq!(
        bus.ops(),
        vec![
            I2cOp::Write(a, vec![33, 70, 1, 1]),
            I2cOp::Write(
                a,
                vec![33, 81, 8, f[0], f[1], f[2], f[3], f[0], f[1], f[2], f[3]]
            ),
            I2cOp::Write(a, vec![33, 37, 4, 1, 0, 0, 0]),
            I2cOp::Write(a, vec![33, 37, 4, 0, 0, 0, 0]),
            I2cOp::Write(a, [vec![35, 0, 4], 2.0f32.to_le_bytes().to_vec()].concat()),
            I2cOp::Write(a, vec![33, 75 | 0x80, 17]),
            I2cOp::Read(a, 17),
        ]
    );
}

/// A full-duplex SPI device that records every frame and answers from a queue (zeros after).
/// The frames sent, and the answers still queued.
type Frames = (Vec<Vec<u8>>, VecDeque<Vec<u8>>);
#[derive(Clone, Default)]
struct Spi(Rc<RefCell<Frames>>);
impl ErrorType for Spi {
    type Error = Infallible;
}
impl embedded_hal_async::spi::SpiDevice for Spi {
    async fn transaction(&mut self, ops: &mut [Operation<'_, u8>]) -> Result<(), Infallible> {
        let mut s = self.0.borrow_mut();
        for op in ops {
            let Operation::TransferInPlace(b) = op else {
                panic!("full duplex only")
            };
            s.0.push(b.to_vec());
            let mut a = s.1.pop_front().unwrap_or_default();
            a.resize(b.len(), 0);
            b.copy_from_slice(&a);
        }
        Ok(())
    }
}

#[test]
fn satellite1_frames_carry_the_status_report_and_reads_take_a_second_frame() {
    let spi = Spi::default();
    let mut x = XmosSpi::new(spi.clone());
    spi.0.borrow_mut().1.push_back(vec![1, 0, 1, 0x05, 0, 0]);
    assert_eq!(
        block_on(x.status()).unwrap(),
        [1, 0x05, 0, 0, 0, 0, 0, 0, 0, 0]
    );
    // GET_VERSION: the request (len 6, five zero bytes, padded to 12), then 8 bytes back
    spi.0.borrow_mut().1.push_back(vec![1, 0, 1]);
    spi.0
        .borrow_mut()
        .1
        .push_back(vec![23, 0, 1, 1, 0, 0, 0, 0]);
    assert_eq!(block_on(x.version()).unwrap(), [1, 1, 0, 0, 0]);
    assert_eq!(
        block_on(x.set_pin(3, true)).unwrap(),
        Report::Other([0, 0, 0])
    );
    let f = spi.0.borrow().0.clone();
    assert_eq!(f[0], vec![0; 12]);
    assert_eq!(f[1], [vec![240, 88 | 0x80, 6], vec![0; 9]].concat());
    assert_eq!(f[2], vec![0; 8]);
    assert_eq!(f[3], [vec![221, 2, 2, 3, 1], vec![0; 7]].concat());
    // busy, and a read whose answer is not there
    spi.0.borrow_mut().1.push_back(vec![sat1::IGNORED]);
    assert_eq!(block_on(x.status()), Err(Error::Frame(7)));
    let mut v = [0u8];
    assert_eq!(
        block_on(x.read(sat1::CONTROL_VERSION, &mut v)),
        Err(Error::Frame(0))
    );
    let _ = Param(0, 0);
}

#[derive(Default)]
struct Pin(Vec<bool>);
impl embedded_hal::digital::ErrorType for Pin {
    type Error = Infallible;
}
impl embedded_hal::digital::OutputPin for Pin {
    fn set_low(&mut self) -> Result<(), Infallible> {
        self.0.push(false);
        Ok(())
    }
    fn set_high(&mut self) -> Result<(), Infallible> {
        self.0.push(true);
        Ok(())
    }
}

#[test]
fn reset_pulses_high_then_waits_for_the_boot() {
    let mut p = Pin::default();
    let d = CountDelay::default();
    block_on(hard_reset(&mut p, &mut d.clone(), FFVA_RESET)).unwrap();
    assert_eq!(p.0, vec![true, false]);
    assert_eq!(d.total_ms(), 3001);
}

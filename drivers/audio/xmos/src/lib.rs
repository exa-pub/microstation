//! XMOS voice processors (xcore.ai) in front of the microphones: the XU316 with XMOS's FFVA
//! firmware (Home Assistant Voice PE, ReSpeaker Lite) or FutureProofHomes' Satellite1 firmware,
//! and the XVF3800. The DSP runs its own firmware from its own flash; the host resets it,
//! reads its version and sets a few parameters over XMOS's device-control protocol:
//!
//! * I2C ([`XmosI2c`]): a write of `resid, cmd, len, payload` sets a value; a write of
//!   `resid, cmd | 80h, n + 1` asks for `n` bytes, and the next read returns a status byte
//!   ([`status`]) then the value (ESPHome `voice_kit.cpp`; formatBCE `respeaker_xvf3800.cpp`).
//! * SPI ([`XmosSpi`], Satellite1): every full-duplex frame carries `resid, cmd, len, payload`
//!   out and shifts the device's status report in; a read is answered in the next frame as
//!   `23, 0, value…` (Satellite1-ESPHome `satellite1.cpp` `transfer`).
//!
//! The audio itself is I2S with the XMOS as the clock master on the XU316 boards; its echo
//! reference is internal (README). Multi-byte values are little-endian.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;
use embedded_hal_async::spi::SpiDevice;

/// The I2C addresses the boards use.
pub const XU316_ADDR: u8 = 0x42;
pub const XVF3800_ADDR: u8 = 0x2C;

/// The read bit of a command id.
pub const READ: u8 = 0x80;

/// The longest value moved in one command (DFU blocks are 128 bytes).
pub const MAX_VALUE: usize = 128;

/// Status bytes in front of a read value.
pub mod status {
    pub const DONE: u8 = 0;
    /// The servicer has no answer yet: ask again.
    pub const WAIT: u8 = 1;
    pub const INVALID: u8 = 3;
    /// XVF3800: the servicer was busy, ask again.
    pub const RETRY: u8 = 0x40;
}

/// A resource and command pair: one parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Param(pub u8, pub u8);

/// The DFU controller (every firmware): `GETVERSION` answers major, minor, patch.
pub mod dfu {
    use super::Param;
    pub const RESID: u8 = 240;
    pub const GETSTATUS: Param = Param(RESID, 3);
    pub const GETVERSION: Param = Param(RESID, 88);
    pub const REBOOT: Param = Param(RESID, 89);
}

/// FFVA's configuration servicer (Voice PE, ReSpeaker Lite): ESPHome `voice_kit.h` (from the
/// XMOS firmware's `configuration_servicer.h`) and formatBCE's speaker mute.
pub mod ffva {
    use super::Param;
    pub const RESID: u8 = 241;
    /// Voice-to-noise ratio, one byte (read).
    pub const VNR: Param = Param(RESID, 0x00);
    /// The microphones are muted (by the board's key the XMOS reads), one byte (read).
    pub const MIC_MUTE: Param = Param(RESID, 0x01);
    /// 0 mutes the playback path, 1 unmutes (ReSpeaker Lite firmware).
    pub const SPEAKER_MUTE: Param = Param(RESID, 0x10);
    /// The pipeline stage each I2S output slot taps, one byte ([`Stage`](super::Stage)).
    pub const CHANNEL_0_STAGE: Param = Param(RESID, 0x30);
    pub const CHANNEL_1_STAGE: Param = Param(RESID, 0x40);
}

/// FFVA's pipeline, in order: what an output slot carries. `None` is the raw microphone, `Aec`
/// echo-cancelled, `Ic` the interference canceller's beam (two microphones), `Ns` noise
/// suppressed, `Agc` gain-controlled. ESPHome's defaults: slot 0 `Agc`, slot 1 `Ns`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Stage {
    None = 0,
    Aec = 1,
    Ic = 2,
    Ns = 3,
    Agc = 4,
}

/// XVF3800 parameters (Seeed `xvf_host.py`, formatBCE), with their types.
pub mod xvf {
    use super::Param;
    /// Three bytes: major, minor, patch.
    pub const VERSION: Param = Param(48, 0);
    /// Any byte reboots with the defaults.
    pub const REBOOT: Param = Param(48, 7);
    /// u8: 1 bypasses the echo canceller.
    pub const SHF_BYPASS: Param = Param(33, 70);
    /// i32: 1 puts the ASR beams on output category 7, 0 the AEC residuals.
    pub const AEC_ASROUTONOFF: Param = Param(33, 35);
    /// f32: linear gain on the ASR output.
    pub const AEC_ASROUTGAIN: Param = Param(33, 36);
    /// i32: 1 fixes the two beams at `AEC_FIXEDBEAMSAZIMUTH_VALUES`.
    pub const AEC_FIXEDBEAMSONOFF: Param = Param(33, 37);
    /// 2 × f32, radians.
    pub const AEC_FIXEDBEAMSAZIMUTH_VALUES: Param = Param(33, 81);
    /// 4 × f32, radians: beam 1, beam 2, free-running, auto-selected (read).
    pub const AEC_AZIMUTH_VALUES: Param = Param(33, 75);
    /// f32: microphone and reference gain in front of the echo canceller.
    pub const AUDIO_MGR_MIC_GAIN: Param = Param(35, 0);
    pub const AUDIO_MGR_REF_GAIN: Param = Param(35, 1);
    /// 2 × u8, category and source of the left and right I2S output slot (6 processed, 7
    /// ASR beam or AEC residual, 8 comms).
    pub const AUDIO_MGR_OP_L: Param = Param(35, 15);
    pub const AUDIO_MGR_OP_R: Param = Param(35, 19);
    /// i32: samples of delay on the reference before the echo canceller.
    pub const AUDIO_MGR_SYS_DELAY: Param = Param(35, 26);
    /// f32: the comms path's AGC ceiling, dB.
    pub const PP_AGCMAXGAIN: Param = Param(17, 11);
}

/// Satellite1 (SPI): the control resource and its status report, the GPIO ports.
pub mod sat1 {
    use super::Param;
    /// Resource 0, command 0 (read): the control protocol version, [`PROTOCOL_VERSION`].
    pub const CONTROL_VERSION: Param = Param(0, 0);
    pub const PROTOCOL_VERSION: u8 = 0x11;
    /// A status report starts with this resource id and a 0.
    pub const STATUS_ID: u8 = 1;
    /// A read's answer starts with this byte and a 0.
    pub const PAYLOAD_AVAILABLE: u8 = 23;
    /// The device ignored the command (busy): the frame starts with this byte.
    pub const IGNORED: u8 = 7;
    /// Status report bytes: device status (1 = ready), GPIO in A, in B, out A; ten in all.
    pub const STATUS_LEN: usize = 10;
    pub const READY: u8 = 1;
    /// Five version bytes: major, minor, patch, pre-release kind and number (read).
    pub const DFU_VERSION: Param = Param(super::dfu::RESID, 88);
    /// Port out A: `SET_PIN` with `pin, level`.
    pub const SET_PIN: Param = Param(221, 2);
    /// Port in A bits: Up (0) and Down (2) keys, high when released; mute switch (3).
    pub const IN_A_UP: u8 = 1 << 0;
    pub const IN_A_DOWN: u8 = 1 << 2;
    pub const IN_A_MUTED: u8 = 1 << 3;
}

/// Reset and boot times: the line is held high for `pulse_ms`, then the firmware needs
/// `boot_ms` before it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResetTiming {
    pub pulse_ms: u32,
    pub boot_ms: u32,
}
/// ESPHome `voice_kit`: 1 ms, then 3 s before the version read.
pub const FFVA_RESET: ResetTiming = ResetTiming {
    pulse_ms: 1,
    boot_ms: 3000,
};
/// Satellite1-ESPHome `xmos_hardware_reset`: 100 ms, then 4 s of boot settling.
pub const SAT1_RESET: ResetTiming = ResetTiming {
    pulse_ms: 100,
    boot_ms: 4000,
};

/// Pulse the reset line (active high on every board) and wait for the firmware to boot.
pub async fn hard_reset<P: OutputPin>(
    reset: &mut P,
    delay: &mut impl DelayNs,
    t: ResetTiming,
) -> Result<(), P::Error> {
    reset.set_high()?;
    delay.delay_ms(t.pulse_ms).await;
    reset.set_low()?;
    delay.delay_ms(t.boot_ms).await;
    Ok(())
}

/// A failed command: the bus, or a status byte other than DONE (WAIT and RETRY mean ask
/// again; the caller decides when).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Bus(E),
    Status(u8),
    /// SPI: the frame was not the answer expected (no `23, 0` in front, or the device busy).
    Frame(u8),
}

impl<E> From<E> for Error<E> {
    fn from(e: E) -> Self {
        Error::Bus(e)
    }
}

/// The DSP on I2C.
pub struct XmosI2c<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> XmosI2c<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// Set a value: one write of `resid, cmd, len, value`.
    pub async fn write(&mut self, p: Param, value: &[u8]) -> Result<(), I::Error> {
        assert!(value.len() <= MAX_VALUE);
        let mut b = [0u8; 3 + MAX_VALUE];
        b[..3].copy_from_slice(&[p.0, p.1, value.len() as u8]);
        b[3..3 + value.len()].copy_from_slice(value);
        self.i2c.write(self.addr, &b[..3 + value.len()]).await
    }

    /// Read `out.len()` bytes: the request, then (a stop between) the status and the value.
    pub async fn read(&mut self, p: Param, out: &mut [u8]) -> Result<(), Error<I::Error>> {
        assert!(out.len() < MAX_VALUE);
        let n = out.len() + 1;
        self.i2c
            .write(self.addr, &[p.0, p.1 | READ, n as u8])
            .await?;
        let mut b = [0u8; 1 + MAX_VALUE];
        self.i2c.read(self.addr, &mut b[..n]).await?;
        if b[0] != status::DONE {
            return Err(Error::Status(b[0]));
        }
        out.copy_from_slice(&b[1..n]);
        Ok(())
    }

    /// The firmware version from the DFU controller: major, minor, patch.
    pub async fn version(&mut self) -> Result<[u8; 3], Error<I::Error>> {
        let mut v = [0u8; 3];
        self.read(dfu::GETVERSION, &mut v).await?;
        Ok(v)
    }

    /// FFVA: what each output slot carries.
    pub async fn set_stages(&mut self, ch0: Stage, ch1: Stage) -> Result<(), I::Error> {
        self.write(ffva::CHANNEL_0_STAGE, &[ch0 as u8]).await?;
        self.write(ffva::CHANNEL_1_STAGE, &[ch1 as u8]).await
    }

    /// FFVA (ReSpeaker Lite): mute or unmute the playback path through the XMOS.
    pub async fn set_speaker_mute(&mut self, muted: bool) -> Result<(), I::Error> {
        self.write(ffva::SPEAKER_MUTE, &[!muted as u8]).await
    }

    /// FFVA: the microphones are muted by the board's mute key or switch.
    pub async fn mic_muted(&mut self) -> Result<bool, Error<I::Error>> {
        let mut v = [0u8];
        self.read(ffva::MIC_MUTE, &mut v).await?;
        Ok(v[0] != 0)
    }

    pub async fn write_i32(&mut self, p: Param, v: i32) -> Result<(), I::Error> {
        self.write(p, &v.to_le_bytes()).await
    }

    pub async fn write_f32s<const N: usize>(
        &mut self,
        p: Param,
        v: [f32; N],
    ) -> Result<(), I::Error> {
        let mut b = [0u8; MAX_VALUE];
        for (i, f) in v.iter().enumerate() {
            b[4 * i..4 * i + 4].copy_from_slice(&f.to_le_bytes());
        }
        self.write(p, &b[..4 * N]).await
    }

    pub async fn read_f32s<const N: usize>(
        &mut self,
        p: Param,
    ) -> Result<[f32; N], Error<I::Error>> {
        let mut b = [0u8; MAX_VALUE];
        self.read(p, &mut b[..4 * N]).await?;
        let mut v = [0f32; N];
        for (i, f) in v.iter_mut().enumerate() {
            *f = f32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
        }
        Ok(v)
    }

    /// XVF3800: the echo canceller on (bypass off) or bypassed.
    pub async fn set_aec(&mut self, on: bool) -> Result<(), I::Error> {
        self.write(xvf::SHF_BYPASS, &[!on as u8]).await
    }

    /// XVF3800: steer both fixed beams to `azimuth` radians, or let the beamformer choose.
    pub async fn set_fixed_beam(&mut self, azimuth: Option<f32>) -> Result<(), I::Error> {
        if let Some(a) = azimuth {
            self.write_f32s(xvf::AEC_FIXEDBEAMSAZIMUTH_VALUES, [a, a])
                .await?;
        }
        self.write_i32(xvf::AEC_FIXEDBEAMSONOFF, azimuth.is_some() as i32)
            .await
    }
}

/// The DSP on SPI (Satellite1). Frames are full duplex, chip select around each.
pub struct XmosSpi<S> {
    spi: S,
}

/// What the device sent back in a command's frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    /// The status report: device status, GPIO in A, in B, out A, …
    Status([u8; sat1::STATUS_LEN]),
    /// Anything else (the device was answering something else, or nothing).
    Other([u8; 3]),
}

impl<S: SpiDevice> XmosSpi<S> {
    pub const fn new(spi: S) -> Self {
        Self { spi }
    }

    pub fn release(self) -> S {
        self.spi
    }

    /// One command frame: `resid, cmd, len, value`, padded so that the status report fits
    /// beside it. `len` is the value's length, one more for a read (`p.1 & READ`).
    pub async fn command(&mut self, p: Param, value: &[u8]) -> Result<Report, Error<S::Error>> {
        assert!(value.len() <= MAX_VALUE);
        let mut b = [0u8; 3 + MAX_VALUE];
        b[..3].copy_from_slice(&[p.0, p.1, value.len() as u8 + (p.1 & READ != 0) as u8]);
        b[3..3 + value.len()].copy_from_slice(value);
        let n = (3 + value.len()).max(2 + sat1::STATUS_LEN);
        self.spi.transfer_in_place(&mut b[..n]).await?;
        Ok(match b {
            [sat1::IGNORED, ..] => return Err(Error::Frame(sat1::IGNORED)),
            [sat1::STATUS_ID, 0, ..] => {
                let mut s = [0u8; sat1::STATUS_LEN];
                s.copy_from_slice(&b[2..2 + sat1::STATUS_LEN]);
                Report::Status(s)
            }
            _ => Report::Other([b[0], b[1], b[2]]),
        })
    }

    /// The status report alone (a frame with resource and command 0).
    pub async fn status(&mut self) -> Result<[u8; sat1::STATUS_LEN], Error<S::Error>> {
        match self.command(Param(0, 0), &[]).await? {
            Report::Status(s) => Ok(s),
            Report::Other(b) => Err(Error::Frame(b[0])),
        }
    }

    /// Read `out.len()` bytes: the request frame, then a frame of `out.len() + 3` that brings
    /// `23, 0, value`.
    pub async fn read(&mut self, p: Param, out: &mut [u8]) -> Result<(), Error<S::Error>> {
        assert!(out.len() <= MAX_VALUE - 3);
        let mut req = [0u8; MAX_VALUE];
        self.command(Param(p.0, p.1 | READ), &req[..out.len()])
            .await?;
        let n = out.len() + 3;
        req[..n].fill(0);
        self.spi.transfer_in_place(&mut req[..n]).await?;
        if req[0] != sat1::PAYLOAD_AVAILABLE {
            return Err(Error::Frame(req[0]));
        }
        if req[1] != status::DONE {
            return Err(Error::Status(req[1]));
        }
        out.copy_from_slice(&req[2..2 + out.len()]);
        Ok(())
    }

    /// The five version bytes.
    pub async fn version(&mut self) -> Result<[u8; 5], Error<S::Error>> {
        let mut v = [0u8; 5];
        self.read(sat1::DFU_VERSION, &mut v).await?;
        Ok(v)
    }

    /// A pin of port out A.
    pub async fn set_pin(&mut self, pin: u8, high: bool) -> Result<Report, Error<S::Error>> {
        self.command(sat1::SET_PIN, &[pin, high as u8]).await
    }
}

//! Texas Instruments PCM5122 stereo DAC with I2C control (the Satellite1's line out at 0x4D;
//! 0x4C–0x4F by ADR2, ADR1), paged registers, register 0 the page. The set-up is ESPHome
//! `pcm5122.cpp` (e7756d9) `setup`: reset the modules, ignore clock halts with the divider
//! autoset on, I2S at the word length, each DAC on its own channel, the analog gain, the PLL
//! from BCK (the XMOS drives no MCLK to it), muted at the volume. The board holds XSMT low
//! through it and raises it after.
//!
//! Single-register transfers: bit 7 of the register byte would turn on auto-increment.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

/// Register addresses (page 0 unless noted).
pub mod reg {
    pub const PAGE: u8 = 0x00;
    /// Bit 4 RSTM resets the modules, bit 0 RSTR the registers.
    pub const RESET: u8 = 0x01;
    /// Bit 4 RQST standby, bit 0 RQPD power-down.
    pub const POWER: u8 = 0x02;
    /// Bits 4, 0: soft mute left, right.
    pub const MUTE: u8 = 0x03;
    /// Bits 6..4: the PLL reference (001 = BCK).
    pub const PLL_REF: u8 = 0x0D;
    /// Bit 3 ignore clock halt, bit 1 disable the divider autoset.
    pub const ERROR_DETECT: u8 = 0x25;
    /// Bits 5..4 the format (00 I2S), 1..0 the word length (16, 20, 24, 32).
    pub const AUDIO_FORMAT: u8 = 0x28;
    /// Each DAC's data: bits 5..4 left, 1..0 right (1 = own channel).
    pub const DAC_PATH: u8 = 0x2A;
    /// 0 = +24 dB, 30h = 0 dB, 0.5 dB a step down to FEh = −103 dB, FFh mute.
    pub const DVOL_LEFT: u8 = 0x3D;
    pub const DVOL_RIGHT: u8 = 0x3E;
    /// Power state (read): bits 3..0, 5 = run, 8 = standby, 0 = power-down.
    pub const POWER_STATE: u8 = 0x76;
    /// Page 1: bits 4, 0 give −6 dB of analog gain on left, right.
    pub const ANALOG_GAIN: u8 = 0x02;
}

/// 0 dB on the digital volume.
pub const DVOL_0DB: u8 = 0x30;

/// The word length on the I2S input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Bits {
    B16 = 0,
    B24 = 2,
    B32 = 3,
}

/// The chip on its I2C bus.
pub struct Pcm5122<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Pcm5122<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// Write a register of the page selected now.
    pub async fn write(&mut self, reg: u8, v: u8) -> Result<(), I::Error> {
        self.i2c.write(self.addr, &[reg, v]).await
    }

    pub async fn read(&mut self, reg: u8) -> Result<u8, I::Error> {
        let mut b = [0u8];
        self.i2c.write_read(self.addr, &[reg], &mut b).await?;
        Ok(b[0])
    }

    /// Change bits of a register: `(old & !clear) | set`.
    pub async fn modify(&mut self, reg: u8, clear: u8, set: u8) -> Result<(), I::Error> {
        let old = self.read(reg).await?;
        self.write(reg, (old & !clear) | set).await
    }

    /// The set-up for I2S at `bits`, 0 dB analog gain, soft-muted at `dvol`; page 0 stays
    /// selected.
    pub async fn init(
        &mut self,
        bits: Bits,
        dvol: u8,
        delay: &mut impl DelayNs,
    ) -> Result<(), I::Error> {
        self.write(reg::PAGE, 0).await?;
        self.write(reg::RESET, 0x10).await?;
        delay.delay_ms(20).await;
        self.write(reg::RESET, 0x00).await?;
        self.modify(reg::ERROR_DETECT, 0x02, 0x08).await?;
        self.write(reg::AUDIO_FORMAT, bits as u8).await?;
        self.write(reg::DAC_PATH, 0x11).await?;
        self.write(reg::PAGE, 1).await?;
        self.write(reg::ANALOG_GAIN, 0x00).await?;
        self.write(reg::PAGE, 0).await?;
        self.modify(reg::PLL_REF, 0x70, 0x10).await?;
        self.set_mute(true).await?;
        self.set_volume(dvol).await
    }

    /// Both channels' digital volume ([`DVOL_0DB`] = 0 dB, 0.5 dB a step down).
    pub async fn set_volume(&mut self, dvol: u8) -> Result<(), I::Error> {
        self.write(reg::DVOL_LEFT, dvol).await?;
        self.write(reg::DVOL_RIGHT, dvol).await
    }

    pub async fn set_mute(&mut self, muted: bool) -> Result<(), I::Error> {
        self.write(reg::MUTE, if muted { 0x11 } else { 0 }).await
    }

    /// Standby (the outputs stop, the set-up stays) or run.
    pub async fn set_standby(&mut self, standby: bool) -> Result<(), I::Error> {
        self.write(reg::POWER, if standby { 0x10 } else { 0 }).await
    }

    /// The power state: 5 run, 8 standby, 0 power-down.
    pub async fn power_state(&mut self) -> Result<u8, I::Error> {
        Ok(self.read(reg::POWER_STATE).await? & 0x0F)
    }
}

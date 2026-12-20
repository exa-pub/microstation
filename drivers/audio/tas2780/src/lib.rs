//! Texas Instruments TAS2780 mono class-D smart amplifier (the Satellite1's speaker at 0x3F;
//! 0x38–0x3F by the ADDR resistor), paged registers, register 0 the page. The set-up is
//! ESPHome `tas2780.cpp` (e7756d9) `init_`: software reset, the presence check (DC_BLK1 reads
//! 41h, there is no ID register), the sense slots, PWM modulation and TI's initialisation
//! values on pages 1 and FDh, the power mode, the PVDD UVLO, every interrupt masked, then the
//! amplifier level, the input slot (32-bit I2S) and the volume; it ends in software shutdown
//! until [`Tas2780::activate`].
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

/// Page 0 registers.
pub mod reg {
    pub const PAGE: u8 = 0x00;
    pub const SW_RESET: u8 = 0x01;
    /// Bits 2..0: 0 active, 1 active and muted, 2 software shutdown.
    pub const MODE_CTRL: u8 = 0x02;
    /// Bits 7..6 the class-D supply mode, 5..1 the amplifier level.
    pub const CHNL_0: u8 = 0x03;
    /// Bit 7: VBAT1S mode.
    pub const DC_BLK0: u8 = 0x04;
    /// Reads 41h after a reset.
    pub const DC_BLK1: u8 = 0x05;
    /// Bits 5..4 the input slot (1 left, 2 right, 3 (L+R)/2), 3..2 word length, 1..0 slot length.
    pub const TDM_CFG2: u8 = 0x0A;
    pub const TDM_CFG5: u8 = 0x0E;
    pub const TDM_CFG6: u8 = 0x0F;
    /// 0 dB at 0, 0.5 dB a step down to C8h (−100 dB).
    pub const DVC: u8 = 0x1A;
    pub const INT_CLK_CFG: u8 = 0x5C;
    pub const PVDD_UVLO: u8 = 0x71;
}

/// What [`reg::DC_BLK1`] reads on a TAS2780 after its reset.
pub const DC_BLK1_RESET: u8 = 0x41;

/// The input channel the amplifier plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    Left = 1,
    Right = 2,
    /// (L + R) / 2, ESPHome's default.
    Mono = 3,
}

/// What [`Tas2780::init`] sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// 0–3: the supply mode (ESPHome default 2: class-D on PVDD, VBAT1S).
    pub power_mode: u8,
    /// 0–20: the amplifier's full-scale level, 11 dBV + 0.5 dB a step (ESPHome default 8).
    pub amp_level: u8,
    pub channel: Channel,
    /// [`reg::DVC`]: 0.5 dB steps of attenuation.
    pub dvc: u8,
}

/// ESPHome's defaults at full volume (the Satellite1 sets no other).
pub const ESPHOME: Config = Config {
    power_mode: 2,
    amp_level: 8,
    channel: Channel::Mono,
    dvc: 0,
};

/// A failed set-up: the bus, or no TAS2780 behind the address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Bus(E),
    NotFound(u8),
}

impl<E> From<E> for Error<E> {
    fn from(e: E) -> Self {
        Error::Bus(e)
    }
}

/// The chip on its I2C bus.
pub struct Tas2780<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Tas2780<I> {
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

    /// Change bits of a register: `(old & !mask) | (value & mask)`.
    pub async fn update(&mut self, reg: u8, mask: u8, value: u8) -> Result<(), I::Error> {
        let old = self.read(reg).await?;
        self.write(reg, (old & !mask) | (value & mask)).await
    }

    /// The set-up; page 0 stays selected, the amplifier in software shutdown.
    pub async fn init(
        &mut self,
        c: Config,
        delay: &mut impl DelayNs,
    ) -> Result<(), Error<I::Error>> {
        self.write(reg::PAGE, 0).await?;
        self.write(reg::SW_RESET, 0x01).await?;
        delay.delay_ms(1).await;
        let id = self.read(reg::DC_BLK1).await?;
        if id != DC_BLK1_RESET {
            return Err(Error::NotFound(id));
        }
        self.write(reg::TDM_CFG5, 0x44).await?; // voltage sense out, slot 4
        self.write(reg::TDM_CFG6, 0x40).await?; // current sense out, slot 0
        self.write(reg::PAGE, 1).await?;
        for (r, v) in [(0x19, 0x00), (0x17, 0xC8), (0x21, 0x00), (0x35, 0x74)] {
            self.write(r, v).await?; // PWM modulation, INIT_0..2
        }
        self.write(reg::PAGE, 0xFD).await?;
        self.write(0x0D, 0x0D).await?; // unlock page FDh
        self.write(0x3E, 0x4A).await?; // INIT_3: optimal Dmin
        self.write(0x0D, 0x00).await?;
        self.write(reg::PAGE, 0).await?;
        let p = c.power_mode & 3;
        let cds = (0x72 >> (2 * p)) & 3;
        let vbat1s = (0x04 >> p) & 1 != 0;
        self.update(reg::CHNL_0, 0xC0, cds << 6).await?;
        self.update(reg::DC_BLK0, 0x80, if vbat1s { 0xFF } else { 0 })
            .await?;
        self.write(reg::PVDD_UVLO, 0x03).await?; // 2.76 V
        for r in [0x3B, 0x3C, 0x3D, 0x40, 0x41] {
            self.write(r, 0xFF).await?; // interrupt masks
        }
        self.update(reg::INT_CLK_CFG, 0x03, 0).await?;
        self.update(reg::CHNL_0, 0x3E, c.amp_level.min(20) << 1)
            .await?;
        self.update(reg::TDM_CFG2, 0x3F, (c.channel as u8) << 4 | 3 << 2 | 2)
            .await?;
        self.write(reg::DVC, c.dvc).await?;
        self.update(reg::MODE_CTRL, 0x07, 2).await?;
        Ok(())
    }

    /// Clear the latched interrupts, then play.
    pub async fn activate(&mut self) -> Result<(), I::Error> {
        self.update(reg::INT_CLK_CFG, 0x04, 0x04).await?;
        self.update(reg::MODE_CTRL, 0x07, 0).await
    }

    /// Software shutdown (the set-up stays).
    pub async fn deactivate(&mut self) -> Result<(), I::Error> {
        self.update(reg::MODE_CTRL, 0x07, 2).await
    }

    /// Active and muted, or active.
    pub async fn set_mute(&mut self, muted: bool) -> Result<(), I::Error> {
        self.update(reg::MODE_CTRL, 0x07, muted as u8).await
    }

    /// The digital volume, `half_db` × 0.5 dB of attenuation (up to 200).
    pub async fn set_attenuation(&mut self, half_db: u8) -> Result<(), I::Error> {
        self.write(reg::DVC, half_db.min(200)).await
    }
}

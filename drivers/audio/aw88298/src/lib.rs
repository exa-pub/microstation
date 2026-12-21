//! Awinic AW88298: a mono class-D amplifier with a boost converter and an I2S input, set up on
//! I2C. Registers are 16 bits, sent most significant byte first. From the datasheet (V1.6),
//! with the sequences of esp_codec_dev's driver and M5Unified's CoreS3 code:
//!
//! * 0x00 ID reads 1852h; writing 55AAh resets every register.
//! * 0x04 SYSCTRL: bit 6 I2SEN, bit 1 AMPPD, bit 0 PWDN (power-on: both power-downs set; the
//!   amplifier is to stay down until the set-up is done).
//! * 0x05 SYSCTRL2: bit 4 HMUTE, bits 3..0 the boost's peak current (8: 3.5 A).
//! * 0x06 I2SCTRL: bit 12 I2SRXEN, bits 11..10 CHSEL (01 left), 9..8 I2SMD (00 Philips), 7..6
//!   I2SFS (data width, used in right-justified mode only), 5..4 I2SBCK (the bit clocks a
//!   frame, [`Bck`]), 3..0 I2SSR ([`rate_code`]).
//! * 0x0C HAGCCFG4: the volume in bits 15..8, bits 7..4 in −6 dB steps and bits 3..0 in −0.5 dB
//!   steps ([`volume_code`]); bits 7..0 the AGC hold time (64h).
//! * 0x61 BSTCTRL2: bits 14..12 the boost mode; 0673h is transparent (boost off), as both
//!   reference drivers set it.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    pub const ID: u8 = 0x00;
    pub const SYSCTRL: u8 = 0x04;
    pub const SYSCTRL2: u8 = 0x05;
    pub const I2SCTRL: u8 = 0x06;
    pub const HAGCCFG4: u8 = 0x0C;
    pub const BSTCTRL2: u8 = 0x61;
}

/// What register 0x00 reads.
pub const CHIP_ID: u16 = 0x1852;
/// Register 0x00: writing it resets the chip.
pub const SOFT_RESET: u16 = 0x55AA;

/// SYSCTRL: I2S on, amplifier and system powered.
pub const SYSCTRL_ON: u16 = 0x4040;
/// SYSCTRL2: unmuted, no RMS or peak AGC, no DC cancelling, boost peak current 3.5 A.
pub const SYSCTRL2_DEFAULT: u16 = 0x0008;
/// I2SCTRL without the rate: receiver on, left slot, Philips I2S, 32 fs.
pub const I2SCTRL_BASE: u16 = 0x14C0;
/// HAGCCFG4's low byte: the AGC hold time.
pub const HOLD_TIME: u16 = 0x0064;
/// BSTCTRL2: boost transparent (off).
pub const BOOST_OFF: u16 = 0x0673;

const PWDN_AMPPD: u16 = 0x0003;
const I2SEN: u16 = 1 << 6;
const HMUTE: u16 = 1 << 4;

/// I2SSR for a sample rate, `None` for a rate the chip has no code for.
pub const fn rate_code(hz: u32) -> Option<u16> {
    Some(match hz {
        8_000 => 0,
        11_025 => 1,
        12_000 => 2,
        16_000 => 3,
        22_050 => 4,
        24_000 => 5,
        32_000 => 6,
        44_100 => 7,
        48_000 => 8,
        96_000 => 9,
        192_000 => 10,
        _ => return None,
    })
}

/// The volume byte for an attenuation of `half_db` × 0.5 dB (0 = 0 dB), up to 96 dB.
pub const fn volume_code(half_db: u8) -> u8 {
    let h = if half_db > 192 { 192 } else { half_db };
    let six = if h / 12 > 15 { 15 } else { h / 12 };
    (six << 4) | (h - 12 * six)
}

/// I2SBCK: bit clocks a frame (00 = 32 fs, 16-bit slots; 10 = 64 fs, 32 bits a side, as a
/// four-slot TDM frame of 16-bit slots runs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bck {
    Fs32 = 0,
    Fs48 = 1,
    Fs64 = 2,
}

/// A rate the chip has no code for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Bus(E),
    Rate(u32),
}

impl<E> From<E> for Error<E> {
    fn from(e: E) -> Self {
        Error::Bus(e)
    }
}

/// The chip on its I2C bus.
pub struct Aw88298<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Aw88298<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    pub async fn write(&mut self, reg: u8, v: u16) -> Result<(), I::Error> {
        let [hi, lo] = v.to_be_bytes();
        self.i2c.write(self.addr, &[reg, hi, lo]).await
    }

    pub async fn read(&mut self, reg: u8) -> Result<u16, I::Error> {
        let mut b = [0u8; 2];
        self.i2c.write_read(self.addr, &[reg], &mut b).await?;
        Ok(u16::from_be_bytes(b))
    }

    /// Change bits of a register: `(old & !clear) | set`.
    pub async fn modify(&mut self, reg: u8, clear: u16, set: u16) -> Result<(), I::Error> {
        let old = self.read(reg).await?;
        self.write(reg, (old & !clear) | set).await
    }

    /// Register 0x00: [`CHIP_ID`].
    pub async fn chip_id(&mut self) -> Result<u16, I::Error> {
        self.read(reg::ID).await
    }

    /// Reset the registers, set the chip up for `rate_hz` at 0 dB, unmuted, then power it up
    /// (a 32 fs bit clock).
    pub async fn init(&mut self, rate_hz: u32) -> Result<(), Error<I::Error>> {
        self.init_with(rate_hz, Bck::Fs32).await
    }

    /// [`Self::init`] with another bit clock a frame.
    pub async fn init_with(&mut self, rate_hz: u32, bck: Bck) -> Result<(), Error<I::Error>> {
        let sr = rate_code(rate_hz).ok_or(Error::Rate(rate_hz))?;
        self.write(reg::ID, SOFT_RESET).await?;
        self.write(reg::BSTCTRL2, BOOST_OFF).await?;
        self.write(reg::I2SCTRL, I2SCTRL_BASE | (bck as u16) << 4 | sr)
            .await?;
        self.write(reg::HAGCCFG4, HOLD_TIME).await?;
        self.write(reg::SYSCTRL2, SYSCTRL2_DEFAULT).await?;
        self.write(reg::SYSCTRL, SYSCTRL_ON).await?;
        Ok(())
    }

    /// Another sample rate; the rest of the set-up stays.
    pub async fn set_rate(&mut self, rate_hz: u32) -> Result<(), Error<I::Error>> {
        let sr = rate_code(rate_hz).ok_or(Error::Rate(rate_hz))?;
        self.modify(reg::I2SCTRL, 0x000F, sr).await?;
        Ok(())
    }

    /// Attenuate by `half_db` × 0.5 dB (0 = full volume, 192 = −96 dB).
    pub async fn set_volume_half_db(&mut self, half_db: u8) -> Result<(), I::Error> {
        self.write(
            reg::HAGCCFG4,
            (volume_code(half_db) as u16) << 8 | HOLD_TIME,
        )
        .await
    }

    pub async fn set_mute(&mut self, mute: bool) -> Result<(), I::Error> {
        self.modify(reg::SYSCTRL2, HMUTE, if mute { HMUTE } else { 0 })
            .await
    }

    /// Power the amplifier down (I2S off) or up again, as esp_codec_dev's stop and start.
    pub async fn set_powered(&mut self, on: bool) -> Result<(), I::Error> {
        if on {
            self.modify(reg::SYSCTRL, PWDN_AMPPD, I2SEN).await
        } else {
            self.modify(reg::SYSCTRL, I2SEN, PWDN_AMPPD).await
        }
    }

    pub async fn power_down(&mut self) -> Result<(), I::Error> {
        self.set_powered(false).await
    }
}

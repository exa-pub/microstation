//! Texas Instruments TLV320AIC3x codecs behind an XMOS voice processor, on I2C at 0x18 with
//! paged registers (register 0 of every page selects the page):
//!
//! * [`Aic3204`] (Home Assistant Voice PE, ReSpeaker Lite): the host sets it up as a DAC on
//!   the XMOS's I2S link, ESPHome `aic3204.cpp`'s sequence: I2S, 32-bit, NDAC = MDAC = 2,
//!   DOSR 128 from MCLK (24.576 MHz at 48 kHz), the internal LDO, both DACs into the
//!   headphone and line drivers. The DACs are powered [`AIC3204_SETTLE_MS`] later, after the
//!   drivers' soft stepping.
//! * [`Aic3104`] (ReSpeaker XVF3800): the XVF3800 firmware sets the codec up itself (about
//!   5 s after it boots, and again after its own reboots; formatBCE `aic3104.cpp`); the host
//!   only changes the DAC volume and mute and the output levels, page 0.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Both parts answer at 0011000.
pub const ADDR: u8 = 0x18;
/// The page select register, on every page.
pub const PAGE: u8 = 0x00;

/// AIC3204 registers (page, register), from the Application Reference Guide SLAA557.
pub mod aic3204 {
    pub const SW_RESET: u8 = 0x01;
    pub const NDAC: u8 = 0x0B;
    pub const MDAC: u8 = 0x0C;
    pub const DOSR_LSB: u8 = 0x0E;
    pub const CODEC_IF: u8 = 0x1B;
    pub const DAC_CH_SET1: u8 = 0x3F;
    /// Bits 3, 2: left, right DAC mute.
    pub const DAC_CH_SET2: u8 = 0x40;
    /// Signed, 0.5 dB a step, −63.5 dB (−127) to +24 dB (48).
    pub const DACL_VOL: u8 = 0x41;
    pub const DACR_VOL: u8 = 0x42;
}

/// AIC3204 set-up: (register, value) pairs, a register 0 write changing the page. ESPHome
/// `aic3204.cpp` (e7756d9) `AIC3204_INIT`, as m5emu's model test replays it.
pub const AIC3204_INIT: &[(u8, u8)] = &[
    (0x00, 0x00), // page 0
    (0x01, 0x01), // software reset
    (0x0B, 0x82), // NDAC = 2, powered
    (0x0C, 0x82), // MDAC = 2, powered
    (0x0E, 0x80), // DOSR = 128
    (0x1B, 0x30), // I2S, 32 bits, BCLK and WCLK inputs
    (0x38, 0x02), // SCLK/MFP3: audio data in
    (0x1F, 0x01), // audio interface 4
    (0x20, 0x01), // audio interface 5
    (0x3C, 0x01), // DAC processing block PRB_P1
    (0x00, 0x01), // page 1
    (0x02, 0x09), // AVDD LDO on
    (0x01, 0x08), // crude AVDD off
    (0x02, 0x01), // analog blocks on
    (0x0A, 0x40), // common mode 0.75 V
    (0x03, 0x00), // left DAC PTM_P3/4, class AB
    (0x04, 0x00), // right DAC PTM_P3/4
    (0x7B, 0x01), // reference charging 40 ms
    (0x14, 0x25), // headphone soft stepping
    (0x0C, 0x08), // left DAC to HPL
    (0x0D, 0x08), // right DAC to HPR
    (0x0E, 0x08), // left DAC to LOL
    (0x0F, 0x08), // right DAC to LOR
    (0x10, 0x3E), // HPL −2 dB, unmuted
    (0x11, 0x3E), // HPR −2 dB
    (0x12, 0x00), // LOL 0 dB
    (0x13, 0x00), // LOR 0 dB
    (0x09, 0x3C), // HPL, HPR, LOL, LOR powered
];

/// The wait between [`Aic3204::init`] and [`Aic3204::power_dacs`] (ESPHome's 2.5 s).
pub const AIC3204_SETTLE_MS: u32 = 2500;

/// The AIC3204 on its I2C bus.
pub struct Aic3204<I> {
    i2c: I,
}

impl<I: I2c> Aic3204<I> {
    pub const fn new(i2c: I) -> Self {
        Self { i2c }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// Write a register of the page selected now.
    pub async fn write(&mut self, reg: u8, v: u8) -> Result<(), I::Error> {
        self.i2c.write(ADDR, &[reg, v]).await
    }

    pub async fn read(&mut self, reg: u8) -> Result<u8, I::Error> {
        let mut b = [0u8];
        self.i2c.write_read(ADDR, &[reg], &mut b).await?;
        Ok(b[0])
    }

    /// The set-up, leaving page 1 selected and the DACs off.
    pub async fn init(&mut self) -> Result<(), I::Error> {
        for &(r, v) in AIC3204_INIT {
            self.write(r, v).await?;
        }
        Ok(())
    }

    /// Power both DACs (left data to the left DAC, right to the right, soft-stepped volume)
    /// at `half_db` (see [`Self::set_volume`]), unmuted.
    pub async fn power_dacs(&mut self, half_db: i8) -> Result<(), I::Error> {
        self.write(PAGE, 0).await?;
        self.write(aic3204::DAC_CH_SET1, 0xD4).await?;
        self.set_volume(half_db).await?;
        self.set_mute(false).await
    }

    /// The DAC volume in 0.5 dB steps, −127 (−63.5 dB) to 48 (+24 dB), both channels.
    pub async fn set_volume(&mut self, half_db: i8) -> Result<(), I::Error> {
        let v = half_db.clamp(-127, 48) as u8;
        self.write(PAGE, 0).await?;
        self.write(aic3204::DACL_VOL, v).await?;
        self.write(aic3204::DACR_VOL, v).await
    }

    pub async fn set_mute(&mut self, muted: bool) -> Result<(), I::Error> {
        self.write(PAGE, 0).await?;
        self.write(aic3204::DAC_CH_SET2, if muted { 0x0C } else { 0 })
            .await
    }
}

/// AIC3104 registers (page 0), datasheet SLAS510.
pub mod aic3104 {
    /// Bit 7 mute, bits 6..0 attenuation in 0.5 dB steps.
    pub const LEFT_DAC_VOL: u8 = 43;
    pub const RIGHT_DAC_VOL: u8 = 44;
    /// Output level registers: bits 7..4 the level, 0–9 dB; bits 3..0 mute, power and status.
    pub const HPLOUT_LEVEL: u8 = 51;
    pub const HPROUT_LEVEL: u8 = 65;
    pub const LEFT_LOP_LEVEL: u8 = 86;
    pub const RIGHT_LOP_LEVEL: u8 = 93;
}

/// The AIC3104 that the XVF3800 set up, on the shared I2C bus.
pub struct Aic3104<I> {
    i2c: I,
}

impl<I: I2c> Aic3104<I> {
    pub const fn new(i2c: I) -> Self {
        Self { i2c }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    pub async fn write(&mut self, reg: u8, v: u8) -> Result<(), I::Error> {
        self.i2c.write(ADDR, &[reg, v]).await
    }

    pub async fn read(&mut self, reg: u8) -> Result<u8, I::Error> {
        let mut b = [0u8];
        self.i2c.write_read(ADDR, &[reg], &mut b).await?;
        Ok(b[0])
    }

    /// Both DACs at `half_db` × 0.5 dB of attenuation (0..=127), or muted.
    pub async fn set_dac(&mut self, half_db: u8, muted: bool) -> Result<(), I::Error> {
        let v = if muted { 0x80 } else { 0 } | half_db.min(0x7F);
        self.write(crate::PAGE, 0).await?;
        self.write(aic3104::LEFT_DAC_VOL, v).await?;
        self.write(aic3104::RIGHT_DAC_VOL, v).await
    }

    /// The four output drivers' level, 0–9 dB, keeping their mute and power bits (the XVF3800
    /// firmware leaves them at 3 dB). Writes only what differs.
    pub async fn set_output_level(&mut self, db: u8) -> Result<(), I::Error> {
        use aic3104::*;
        self.write(crate::PAGE, 0).await?;
        for r in [HPLOUT_LEVEL, HPROUT_LEVEL, LEFT_LOP_LEVEL, RIGHT_LOP_LEVEL] {
            let old = self.read(r).await?;
            let new = (old & 0x0F) | db.min(9) << 4;
            if new != old {
                self.write(r, new).await?;
            }
        }
        Ok(())
    }
}

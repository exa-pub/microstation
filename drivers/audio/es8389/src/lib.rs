//! ES8389 stereo audio codec: two microphone PGAs and ADCs, two DACs with line outputs, an
//! I2S/TDM port, a chip state machine, I2C at 0x10–0x13 (AD1, AD0). Chip ID 0x83 0x89.
//!
//! ## How it is used
//!
//! * The SoC is the I2S **master** and drives MCLK = 256 × fs from the MCLK pin. With the MCLK
//!   pin as the clock source the codec needs no rate-dependent registers (the vendor skips its
//!   coefficient table when `use_mclk` is set), so 16 and 24 kHz differ only in MCLK.
//! * Format: I2S (Philips), 16-bit words. The DACs take the left and the right slot (a speaker
//!   on one output needs the samples in both); the left slot carries the left ADC.
//! * **Echo reference** (codec-internal, as the ES8311's register 0x44): with
//!   [`Config::dac_reference_on_right`] the right capture slot carries the right DAC's output
//!   instead of the right ADC, sample-aligned with the microphone in the left slot (register
//!   0x23 bit 7 with 0xF0 bit 3; esp_codec_dev's "internal reference signal (ADCL + DACR)",
//!   xiaozhi's `Es8389AudioCodec` with `input_reference`).
//! * The amplifier after the outputs is the caller's.
//!
//! ## Provenance
//!
//! Register values and their order follow Espressif's `esp_codec_dev` (`es8389.c` at esp-adf
//! dc76461e: `es8389_open` L503–638, `es8389_set_fs` L667–681, `es8389_set_bias_on` L249–262,
//! `es8389_set_bias_standby` L235–247) for a slave codec with `use_mclk`, no inversion. Plain
//! writes instead of read-modify-write, except for register 0x69 whose other bits are not
//! documented. `tests/es8389.rs` replays the vendor's calls into a register image and compares
//! the end state.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

/// Register addresses (ES8389 datasheet §8; names as in `es8389_reg.h` and Linux `es8389.h`).
pub mod reg {
    /// Reset and state machine: bit 7 register reset, bit 0 CSM on.
    pub const RESET: u8 = 0x00;
    /// Master mode (bit 0).
    pub const MASTER_MODE: u8 = 0x01;
    /// Clock source (bits 7..6: 0 = MCLK pin), MCLK and SCLK inversion.
    pub const MASTER_CLK: u8 = 0x02;
    /// Clock enables: bit 7 ADC, bit 6 DAC.
    pub const CLK_OFF1: u8 = 0x03;
    /// CSM jump.
    pub const CSM_JUMP: u8 = 0x10;
    /// ADC serial port: word length 7..5 (3 = 16 bit), LRP 4, format 3..2, mutes 1..0.
    pub const ADC_FORMAT_MUTE: u8 = 0x20;
    /// ADC mode: bit 7 the second slot from the DAC (with 0xF0 bit 3), bits 5..4 cross-routing.
    pub const ADC_MODE: u8 = 0x23;
    /// ADC oversampling gain: 0.5 dB per step, 0xBF = 0 dB.
    pub const ADC_OSR_VOL: u8 = 0x26;
    /// Left ADC volume: 0.5 dB per step, 0xBF = 0 dB.
    pub const ADCL_VOL: u8 = 0x27;
    /// Right ADC volume.
    pub const ADCR_VOL: u8 = 0x28;
    /// DAC serial port: same layout as [`ADC_FORMAT_MUTE`].
    pub const DAC_FORMAT_MUTE: u8 = 0x40;
    /// DAC mixing and cross-routing.
    pub const DAC_MIX: u8 = 0x44;
    /// Left DAC volume: 0.5 dB per step, 0x00 = −95.5 dB, 0xBF = 0 dB, 0xFF = +32 dB.
    pub const DACL_VOL: u8 = 0x46;
    /// Right DAC volume.
    pub const DACR_VOL: u8 = 0x47;
    /// DAC reset.
    pub const DAC_RESET: u8 = 0x4D;
    /// Analog control: bit 7 analog on.
    pub const ANA_CTL1: u8 = 0x61;
    /// ADC modulators: bit 7 on, bits 5..4 their resets.
    pub const ANA_CTL64: u8 = 0x64;
    /// Analog bias; bit 5 set while running.
    pub const ANA_CTL69: u8 = 0x69;
    /// Left PGA: input select bits 6..4, gain code bits 3..0.
    pub const MIC1_GAIN: u8 = 0x72;
    /// Right PGA.
    pub const MIC2_GAIN: u8 = 0x73;
    /// Chip misc: bit 3 the DAC reference into the ADC port.
    pub const CHIP_MISC: u8 = 0xF0;
    /// CSM state (bits 4..0, 13 = on) and its jump target.
    pub const CSM_STATE1: u8 = 0xF1;
    /// Isolation control.
    pub const ISO_CTL: u8 = 0xF3;
    /// Chip ID 1 (0x83).
    pub const CHIP_ID1: u8 = 0xFD;
    /// Chip ID 2 (0x89).
    pub const CHIP_ID2: u8 = 0xFE;
}

/// Volume register value for 0 dB.
pub const VOLUME_0DB: u8 = 0xBF;

/// What a PGA amplifies (register 0x72/0x73 bits 6..4). The same code selects different pads
/// on the two channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// Left: MIC1P − MIC1N. Right: MIC2N − MIC2P. The vendor's default.
    Differential,
    /// Single-ended. Left: MIC1P. Right: MIC2N.
    SingleA,
    /// Single-ended. Left: MIC2P. Right: MIC1N.
    SingleB,
}

impl Input {
    const fn code(self) -> u8 {
        match self {
            Input::Differential => 1,
            Input::SingleA => 5,
            Input::SingleB => 6,
        }
    }
}

/// PGA gain codes and their gains in half decibels (0, 3.5, 6.5, 9.5, then 12.5..36.5 dB).
#[rustfmt::skip]
const PGA_STEPS: [(u8, u8); 12] = [
    (0, 0), (1, 7), (2, 13), (3, 19), (6, 25), (7, 31), (8, 37), (9, 43), (10, 49), (11, 55),
    (12, 61), (13, 67),
];

/// PGA gain code nearest to `db` (up to code 14, +36.5 dB).
pub const fn pga_code(db: u8) -> u8 {
    let h = db as u16 * 2;
    if h >= 70 {
        return 14;
    }
    let mut best = 0;
    let mut best_d = u16::MAX;
    let mut i = 0;
    while i < PGA_STEPS.len() {
        let g = PGA_STEPS[i].1 as u16;
        let d = g.abs_diff(h);
        if d < best_d {
            best_d = d;
            best = PGA_STEPS[i].0;
        }
        i += 1;
    }
    best
}

/// Register value of a DAC volume in half decibels relative to 0 dB (−191..=64).
pub const fn volume_reg(half_db: i16) -> u8 {
    let v = VOLUME_0DB as i16 + half_db;
    if v < 0 {
        0
    } else if v > 0xFF {
        0xFF
    } else {
        v as u8
    }
}

/// Codec configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// What the left PGA amplifies (the microphone).
    pub left_input: Input,
    /// What the right PGA amplifies.
    pub right_input: Input,
    /// PGA gain of both channels in dB, 0..=36: the nearest step is taken.
    pub mic_pga_db: u8,
    /// DAC volume in half decibels relative to 0 dB (`-10` = −5 dB).
    pub dac_volume_half_db: i16,
    /// The right capture slot carries the right DAC's output (the echo reference).
    pub dac_reference_on_right: bool,
}

impl Config {
    /// Differential microphones at +30.5 dB, DAC at −5 dB, the reference in the right slot.
    pub const DEFAULT: Config = Config {
        left_input: Input::Differential,
        right_input: Input::Differential,
        mic_pga_db: 30,
        dac_volume_half_db: -10,
        dac_reference_on_right: true,
    };
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The codec on its I2C bus.
pub struct Es8389<I2C> {
    i2c: I2C,
    addr: u8,
    cfg: Config,
}

impl<I2C: I2c> Es8389<I2C> {
    /// Take the bus. Nothing is sent.
    pub fn new(i2c: I2C, addr: u8, cfg: Config) -> Self {
        Self { i2c, addr, cfg }
    }

    /// Give the bus back.
    pub fn release(self) -> I2C {
        self.i2c
    }

    /// The configuration in use.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Write one register.
    pub async fn write(&mut self, reg: u8, value: u8) -> Result<(), I2C::Error> {
        self.i2c.write(self.addr, &[reg, value]).await
    }

    /// Read one register.
    pub async fn read(&mut self, reg: u8) -> Result<u8, I2C::Error> {
        let mut v = [0u8];
        self.i2c.write_read(self.addr, &[reg], &mut v).await?;
        Ok(v[0])
    }

    async fn write_all(&mut self, writes: &[(u8, u8)]) -> Result<(), I2C::Error> {
        for &(r, v) in writes {
            self.write(r, v).await?;
        }
        Ok(())
    }

    /// The chip ID registers (0xFD, 0xFE): 0x83 0x89 on an ES8389.
    pub async fn chip_id(&mut self) -> Result<[u8; 2], I2C::Error> {
        Ok([
            self.read(reg::CHIP_ID1).await?,
            self.read(reg::CHIP_ID2).await?,
        ])
    }

    fn pga(&self, input: Input) -> u8 {
        input.code() << 4 | pga_code(self.cfg.mic_pga_db)
    }

    /// Bring the codec up: slave, 16-bit I2S, MCLK = 256 × fs from the MCLK pin, both
    /// directions running, the reference as configured. MCLK should already be running.
    pub async fn init(&mut self) -> Result<(), I2C::Error> {
        let reference = self.cfg.dac_reference_on_right;
        // --- es8389_open (L503-638) ---
        self.write_all(&[
            (reg::ISO_CTL, 0x00),
            (reg::RESET, 0x7E),
            (reg::ISO_CTL, 0x38),
            (0x24, 0x64),
            (0x25, 0x04),
            (0x45, 0x03),
            (0x60, 0x2A),
            (reg::ANA_CTL1, 0xC9),
            (0x62, 0x4F),
            (0x63, 0x06),
            (0x6B, 0x00),
            (0x6D, 0x16),
            (0x6E, 0xAA),
            (0x6F, 0x66),
            (0x70, 0x99),
            // the right slot from the DAC (bit 7) is set below, after the clocks
            (reg::ADC_MODE, 0x00),
            (reg::MIC1_GAIN, self.cfg.left_input.code() << 4),
            (reg::MIC2_GAIN, self.cfg.right_input.code() << 4),
            (reg::CSM_JUMP, 0xC4),
            // slave
            (reg::MASTER_MODE, 0x08),
            (reg::CSM_STATE1, 0x00),
            (0x12, 0x01),
            (0x13, 0x01),
            (0x14, 0x01),
            (0x15, 0x01),
            (0x16, 0x35),
            (0x17, 0x09),
            (0x18, 0x91),
            (0x19, 0x28),
            (0x1A, 0x01),
            (0x1B, 0x01),
            (0x1C, 0x11),
            (0x2A, 0x00),
            // 16-bit I2S both ways, unmuted
            (reg::ADC_FORMAT_MUTE, 0x60),
            (reg::DAC_FORMAT_MUTE, 0x60),
            (reg::CHIP_MISC, 0x01),
            // MCLK from the MCLK pin, not inverted; SCLK not inverted
            (reg::MASTER_CLK, 0x00),
            // clock dividers for MCLK/LRCK = 256 (0x0C/0x0D)
            (0x04, 0x00),
            (0x05, 0x10),
            (0x06, 0x00),
            (0x07, 0xC0),
            (0x08, 0x00),
            (0x09, 0xC0),
            (0x0A, 0x80),
            (0x0B, 0x04),
            (0x0C, 0x01),
            (0x0D, 0x00),
            (0x0F, 0x10),
            (0x21, 0x1F),
            (0x22, 0x7F),
            (0x2F, 0xC0),
            (0x30, 0xF4),
            (0x31, 0x00),
            (reg::DAC_MIX, 0x00),
            (0x41, 0x7F),
            (0x42, 0x7F),
            (0x43, 0x10),
            (0x49, 0x0F),
            (0x4C, 0xC0),
            (reg::RESET, 0x00),
            (reg::CLK_OFF1, 0xC1),
            (reg::RESET, 0x01),
            (reg::DAC_RESET, 0x00),
            (reg::ADC_OSR_VOL, VOLUME_0DB),
            (reg::ADCL_VOL, VOLUME_0DB),
            (reg::ADCR_VOL, VOLUME_0DB),
            (reg::DACL_VOL, VOLUME_0DB),
            (reg::DACR_VOL, VOLUME_0DB),
            (0x48, 95 << 1),
            (reg::ADC_MODE, if reference { 0x80 } else { 0x00 }),
            (reg::CHIP_MISC, if reference { 0x1A } else { 0x12 }),
        ])
        .await?;
        self.start().await?;
        // --- gains (es8389_set_mic_gain L420-426, es8389_set_vol L400-418) ---
        let (l, r) = (
            self.pga(self.cfg.left_input),
            self.pga(self.cfg.right_input),
        );
        let v = volume_reg(self.cfg.dac_volume_half_db);
        self.write_all(&[
            (reg::MIC1_GAIN, l),
            (reg::MIC2_GAIN, r),
            (reg::DACL_VOL, v),
            (reg::DACR_VOL, v),
        ])
        .await
    }

    /// Analog bias and the converters on, ADC unmuted (`es8389_set_bias_on`, then
    /// `es8389_set_mute(false)`). Part of [`Self::init`]; on its own it undoes
    /// [`Self::power_down`].
    pub async fn start(&mut self) -> Result<(), I2C::Error> {
        self.write(reg::DAC_RESET, 0x00).await?;
        let bias = self.read(reg::ANA_CTL69).await?;
        self.write(reg::ANA_CTL69, bias | 0x20).await?;
        self.write_all(&[
            (reg::ANA_CTL1, 0xD9),
            (reg::ANA_CTL64, 0x8F),
            (reg::CSM_JUMP, 0xE4),
            (reg::RESET, 0x01),
            (reg::CLK_OFF1, 0xC3),
            (0x24, 0x6A),
            (0x25, 0x0A),
            (reg::ADC_FORMAT_MUTE, 0x60),
        ])
        .await
    }

    /// PGA gain of both channels in dB (nearest step, 0..=36.5).
    pub async fn set_mic_pga_db(&mut self, db: u8) -> Result<(), I2C::Error> {
        self.cfg.mic_pga_db = db;
        let (l, r) = (
            self.pga(self.cfg.left_input),
            self.pga(self.cfg.right_input),
        );
        self.write(reg::MIC1_GAIN, l).await?;
        self.write(reg::MIC2_GAIN, r).await
    }

    /// DAC volume in half decibels relative to 0 dB (clamped to −95.5..+32 dB), both channels.
    pub async fn set_dac_volume_half_db(&mut self, half_db: i16) -> Result<(), I2C::Error> {
        self.cfg.dac_volume_half_db = half_db;
        let v = volume_reg(half_db);
        self.write(reg::DACL_VOL, v).await?;
        self.write(reg::DACR_VOL, v).await
    }

    /// Mute or unmute both DACs (register 0x40 bits 1..0).
    pub async fn set_dac_mute(&mut self, mute: bool) -> Result<(), I2C::Error> {
        self.write(reg::DAC_FORMAT_MUTE, if mute { 0x63 } else { 0x60 })
            .await
    }

    /// Mute or unmute both capture slots (register 0x20 bits 1..0, `es8389_set_mute`): the
    /// frames keep coming, filled with zeros.
    pub async fn set_mic_mute(&mut self, mute: bool) -> Result<(), I2C::Error> {
        self.write(reg::ADC_FORMAT_MUTE, if mute { 0x63 } else { 0x60 })
            .await
    }

    /// Power the codec down (`es8389_set_bias_standby`, L235–247): DAC muted while the bias
    /// ramps down (70 ms), analog and converters off, state machine off. Disable the amplifier
    /// **before** this. [`Self::start`] brings it back.
    pub async fn power_down<D: DelayNs>(&mut self, delay: &mut D) -> Result<(), I2C::Error> {
        self.write(reg::DAC_FORMAT_MUTE, 0x63).await?;
        self.write(reg::CSM_JUMP, 0xD4).await?;
        delay.delay_ms(70).await;
        self.write_all(&[
            (reg::ANA_CTL1, 0x59),
            (reg::ANA_CTL64, 0x00),
            (reg::CLK_OFF1, 0x00),
            (reg::RESET, 0x7E),
            (reg::DAC_FORMAT_MUTE, 0x60),
        ])
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pga_codes_are_the_nearest_step() {
        assert_eq!(pga_code(0), 0);
        assert_eq!(pga_code(3), 1, "3.5 dB");
        assert_eq!(pga_code(9), 3, "9.5 dB");
        assert_eq!(pga_code(11), 3, "9.5 is nearer than 12.5");
        assert_eq!(pga_code(12), 6, "12.5 dB: codes 4 and 5 are not allowed");
        assert_eq!(pga_code(30), 12, "30.5 dB, as the vendor's table");
        assert_eq!(pga_code(36), 14);
        assert_eq!(pga_code(99), 14);
    }

    #[test]
    fn volumes() {
        assert_eq!(volume_reg(0), 0xBF);
        assert_eq!(volume_reg(-40), 0xBF - 40);
        assert_eq!(volume_reg(-1000), 0);
        assert_eq!(volume_reg(1000), 0xFF);
    }
}

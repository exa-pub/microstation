//! ES8388 stereo audio codec: two ADCs behind microphone PGAs and an input selector, two DACs
//! into output mixers and two output pairs (LOUT1/ROUT1, LOUT2/ROUT2), I2C at 0x10 (CE low) or
//! 0x11. No chip-ID register.
//!
//! ## How it is used
//!
//! * The SoC is the I2S **master** and drives MCLK = 256 × fs. Single-speed mode with ratio 256
//!   covers 8–48 kHz with the same register values, so 16 and 24 kHz differ only in MCLK.
//! * Format: I2S (Philips), 16-bit words, both directions. The DACs take the left and the right
//!   slot; a mono speaker on one output needs the samples in both slots.
//! * Capture: the left slot is the left ADC, the right slot the right ADC. Each ADC has its own
//!   input (`LINPUT1`/`LINPUT2`, `RINPUT1`/`RINPUT2`, or the differential pair) and PGA.
//! * **Echo reference** (board loopback): a board that wires the speaker signal into one input
//!   of the right ADC (the Yunliao S3, per xiaozhi's `AUDIO_INPUT_REFERENCE`) gets it in the right
//!   slot, sample-aligned with the microphone in the left one: select that input and give the
//!   right PGA 0 dB ([`Config::YUNLIAO_REFERENCE`]). The codec has no internal DAC-to-ADC
//!   loopback.
//! * Outputs: the board says which pair the amplifier or the jack hangs on ([`Output`]); the
//!   pairs not used stay powered down. Their analog volume is 0 dB; the DAC volume is the control.
//!
//! ## Provenance
//!
//! Register values and their order follow Espressif's `esp_codec_dev` (`es8388.c` at esp-adf
//! dc76461e: `es8388_open` L223–286, `es8388_set_fs` L360–373, `es8388_start` L84–116,
//! `es8388_stop` L118–139) as xiaozhi's `Es8388AudioCodec` drives it (slave, both directions,
//! 16 bit). The differences: plain writes instead of read-modify-write, the output pairs and
//! inputs from [`Config`] instead of "all four outputs, input 1", and a power-down that also
//! powers the DACs down. `tests/es8388.rs` replays the vendor's calls into a register image and
//! compares the end state.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use embedded_hal_async::i2c::I2c;

/// Register addresses (ES8388 datasheet rev 5.0 §6; names as in `es8388_reg.h`).
pub mod reg {
    /// Control 1: VMID divider, play and record mode.
    pub const CONTROL1: u8 = 0x00;
    /// Control 2: analog reference and low-power bits.
    pub const CONTROL2: u8 = 0x01;
    /// Chip power: state machine, DLL and Vref resets per direction.
    pub const CHIPPOWER: u8 = 0x02;
    /// ADC power: input, ADC, microphone bias power-downs.
    pub const ADCPOWER: u8 = 0x03;
    /// DAC power: bit 7/6 DAC L/R down, bits 5..2 LOUT1, ROUT1, LOUT2, ROUT2 enabled.
    pub const DACPOWER: u8 = 0x04;
    /// Master mode (bit 7) and its BCLK divider.
    pub const MASTERMODE: u8 = 0x08;
    /// Microphone PGAs: left in bits 7..4, right in 3..0, 3 dB per step up to +24 dB.
    pub const ADCCONTROL1: u8 = 0x09;
    /// Input select: LINSEL bits 7..6, RINSEL bits 5..4 (input 1, input 2, -, differential).
    pub const ADCCONTROL2: u8 = 0x0A;
    /// Differential and mono-mix selects.
    pub const ADCCONTROL3: u8 = 0x0B;
    /// ADC serial port: DATSEL 7..6, LRP 5, word length 4..2 (3 = 16 bit), format 1..0.
    pub const ADCCONTROL4: u8 = 0x0C;
    /// ADC speed mode and MCLK/fs ratio (2 = 256).
    pub const ADCCONTROL5: u8 = 0x0D;
    /// ADC soft ramp, both volumes from the left (bit 3), ADC mute (bit 2).
    pub const ADCCONTROL7: u8 = 0x0F;
    /// Left ADC volume: 0.5 dB attenuation per step, 0 = 0 dB.
    pub const ADCCONTROL8: u8 = 0x10;
    /// Right ADC volume.
    pub const ADCCONTROL9: u8 = 0x11;
    /// DAC serial port: LR swap 7, LRP 6, word length 5..3 (3 = 16 bit), format 2..1.
    pub const DACCONTROL1: u8 = 0x17;
    /// DAC speed mode and MCLK/fs ratio (2 = 256).
    pub const DACCONTROL2: u8 = 0x18;
    /// DAC soft ramp, both volumes from the left (bit 3), DAC mute (bit 2).
    pub const DACCONTROL3: u8 = 0x19;
    /// Left DAC volume: 0.5 dB attenuation per step, 0 = 0 dB, 0xC0 = −96 dB.
    pub const DACCONTROL4: u8 = 0x1A;
    /// Right DAC volume.
    pub const DACCONTROL5: u8 = 0x1B;
    /// Mixer input select (line inputs to the mixers).
    pub const DACCONTROL16: u8 = 0x26;
    /// Left mixer: left DAC (bit 7), line bypass (bit 6) and its volume.
    pub const DACCONTROL17: u8 = 0x27;
    /// Right mixer: right DAC (bit 7), line bypass (bit 6) and its volume.
    pub const DACCONTROL20: u8 = 0x2A;
    /// ADC and DAC share LRCK (bit 7), MCLK and DLL power-downs.
    pub const DACCONTROL21: u8 = 0x2B;
    /// Output reference (VROI).
    pub const DACCONTROL23: u8 = 0x2D;
    /// LOUT1 volume: 1.5 dB per step, 0 = −45 dB, 0x1E = 0 dB.
    pub const LOUT1VOL: u8 = 0x2E;
    /// ROUT1 volume.
    pub const ROUT1VOL: u8 = 0x2F;
    /// LOUT2 volume.
    pub const LOUT2VOL: u8 = 0x30;
    /// ROUT2 volume.
    pub const ROUT2VOL: u8 = 0x31;
}

/// Output volume register value for 0 dB.
pub const OUT_VOL_0DB: u8 = 0x1E;

/// What an ADC converts (LINSEL / RINSEL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Input {
    /// LINPUT1 (left ADC) or RINPUT1 (right ADC).
    In1,
    /// LINPUT2 or RINPUT2.
    In2,
    /// LINPUT1 − RINPUT1.
    Differential,
}

impl Input {
    const fn code(self) -> u8 {
        match self {
            Input::In1 => 0,
            Input::In2 => 1,
            Input::Differential => 3,
        }
    }
}

/// The output pairs that are driven.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// LOUT1/ROUT1 (most boards: the amplifier).
    Out1,
    /// LOUT2/ROUT2 (the Muse Radio's speaker).
    Out2,
    /// Both pairs (a speaker on one, a jack on the other).
    Both,
}

impl Output {
    const fn dacpower(self) -> u8 {
        match self {
            Output::Out1 => 0x30,
            Output::Out2 => 0x0C,
            Output::Both => 0x3C,
        }
    }
}

/// Codec configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// What the left ADC converts (the microphone).
    pub left_input: Input,
    /// What the right ADC converts (a second microphone or the echo reference).
    pub right_input: Input,
    /// Left PGA gain in dB: 0..=24 in 3 dB steps (rounded down).
    pub left_pga_db: u8,
    /// Right PGA gain in dB.
    pub right_pga_db: u8,
    /// The output pairs the board uses.
    pub output: Output,
    /// DAC volume in half decibels, 0 or below (`-10` = −5 dB); −192 is −96 dB.
    pub dac_volume_half_db: i16,
}

impl Config {
    /// A microphone on input 1 of both ADCs at +24 dB, the amplifier on output 1.
    pub const DEFAULT: Config = Config {
        left_input: Input::In1,
        right_input: Input::In1,
        left_pga_db: 24,
        right_pga_db: 24,
        output: Output::Out1,
        dac_volume_half_db: -10,
    };

    /// xiaozhi's Yunliao S3: the microphone on the left at +24 dB, the speaker signal on the
    /// right input at 0 dB (`Es8388AudioCodec::EnableInput` writes 0x09 = `(11 << 4) + 0`; code
    /// 11 is past the datasheet's table, which ends at code 8 = +24 dB).
    pub const YUNLIAO_REFERENCE: Config = Config {
        right_pga_db: 0,
        ..Config::DEFAULT
    };
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Register value of a PGA gain in dB (3 dB steps, at most +24 dB: code 8).
pub const fn pga_code(db: u8) -> u8 {
    if db >= 24 {
        8
    } else {
        db / 3
    }
}

/// Register value of a DAC or ADC volume in half decibels (0 dB or below, −96 dB at most).
pub const fn attenuation_reg(half_db: i16) -> u8 {
    if half_db >= 0 {
        0
    } else if half_db <= -192 {
        0xC0
    } else {
        (-half_db) as u8
    }
}

/// The codec on its I2C bus.
pub struct Es8388<I2C> {
    i2c: I2C,
    addr: u8,
    cfg: Config,
}

impl<I2C: I2c> Es8388<I2C> {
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

    fn pga(&self) -> u8 {
        pga_code(self.cfg.left_pga_db) << 4 | pga_code(self.cfg.right_pga_db)
    }

    fn inputs(&self) -> u8 {
        self.cfg.left_input.code() << 6 | self.cfg.right_input.code() << 4
    }

    /// Bring the codec up: slave, 16-bit I2S, MCLK = 256 × fs, both directions running and
    /// unmuted. MCLK should already be running; the amplifier is the caller's (enable it after
    /// this returns).
    pub async fn init(&mut self) -> Result<(), I2C::Error> {
        let vol = attenuation_reg(self.cfg.dac_volume_half_db);
        let (o1, o2) = match self.cfg.output {
            Output::Out1 => (OUT_VOL_0DB, 0),
            Output::Out2 => (0, OUT_VOL_0DB),
            Output::Both => (OUT_VOL_0DB, OUT_VOL_0DB),
        };
        // --- es8388_open (L223-286) ---
        self.write_all(&[
            // DAC muted while setting up
            (reg::DACCONTROL3, 0x04),
            (reg::CONTROL2, 0x50),
            (reg::CHIPPOWER, 0x00),
            // the internal DLL off ("to improve 8K sample rate"); registers past the datasheet's map
            (0x35, 0xA0),
            (0x37, 0xD0),
            (0x39, 0xD0),
            // slave
            (reg::MASTERMODE, 0x00),
            (reg::DACPOWER, 0xC0),
            // play and record
            (reg::CONTROL1, 0x12),
            (reg::DACCONTROL1, 0x18),
            (reg::DACCONTROL2, 0x02),
            (reg::DACCONTROL16, 0x00),
            // the DACs into the mixers at 0 dB, no line bypass
            (reg::DACCONTROL17, 0x90),
            (reg::DACCONTROL20, 0x90),
            // ADC and DAC on one LRCK
            (reg::DACCONTROL21, 0x80),
            (reg::DACCONTROL23, 0x00),
            (reg::DACCONTROL5, vol),
            (reg::DACCONTROL4, vol),
            (reg::LOUT1VOL, o1),
            (reg::ROUT1VOL, o1),
            (reg::LOUT2VOL, o2),
            (reg::ROUT2VOL, o2),
            (reg::ADCPOWER, 0xFF),
            (reg::ADCCONTROL1, self.pga()),
            (reg::ADCCONTROL2, self.inputs()),
            (reg::ADCCONTROL3, 0x02),
            // 16-bit I2S, left slot the left ADC, right slot the right one
            (reg::ADCCONTROL4, 0x0C),
            (reg::ADCCONTROL5, 0x02),
            (reg::ADCCONTROL8, 0x00),
            (reg::ADCCONTROL9, 0x00),
            (reg::ADCPOWER, 0x09),
        ])
        .await?;
        self.start().await
    }

    /// Power both directions up and unmute (`es8388_start`, L84–116, both directions). Part of
    /// [`Self::init`]; on its own it undoes [`Self::power_down`]. It restarts the state machine.
    pub async fn start(&mut self) -> Result<(), I2C::Error> {
        let out = self.cfg.output.dacpower();
        self.write_all(&[
            (reg::DACCONTROL21, 0x80),
            (reg::CHIPPOWER, 0xF0),
            (reg::CHIPPOWER, 0x00),
            // inputs, ADCs and the microphone bias up
            (reg::ADCPOWER, 0x00),
            // DACs up, the board's output pairs enabled
            (reg::DACPOWER, out),
            (reg::DACCONTROL3, 0x00),
        ])
        .await
    }

    /// PGA gains in dB (0..=24, 3 dB steps) of the left and the right ADC.
    pub async fn set_pga_db(&mut self, left: u8, right: u8) -> Result<(), I2C::Error> {
        self.cfg.left_pga_db = pga_code(left) * 3;
        self.cfg.right_pga_db = pga_code(right) * 3;
        self.write(reg::ADCCONTROL1, self.pga()).await
    }

    /// What each ADC converts.
    pub async fn set_inputs(&mut self, left: Input, right: Input) -> Result<(), I2C::Error> {
        self.cfg.left_input = left;
        self.cfg.right_input = right;
        self.write(reg::ADCCONTROL2, self.inputs()).await
    }

    /// DAC volume in half decibels (0 dB or below, clamped at −96 dB), both channels.
    pub async fn set_dac_volume_half_db(&mut self, half_db: i16) -> Result<(), I2C::Error> {
        self.cfg.dac_volume_half_db = half_db;
        let v = attenuation_reg(half_db);
        self.write(reg::DACCONTROL5, v).await?;
        self.write(reg::DACCONTROL4, v).await
    }

    /// Mute or unmute the DACs (register 0x19 bit 2, with the soft ramp).
    pub async fn set_dac_mute(&mut self, mute: bool) -> Result<(), I2C::Error> {
        self.write(reg::DACCONTROL3, if mute { 0x04 } else { 0x00 })
            .await
    }

    /// Mute or unmute the ADCs (register 0x0F bit 2): the frames keep coming, filled with zeros.
    pub async fn set_mic_mute(&mut self, mute: bool) -> Result<(), I2C::Error> {
        // 0x20 is the register's reset value (ADC soft ramp)
        self.write(reg::ADCCONTROL7, if mute { 0x24 } else { 0x20 })
            .await
    }

    /// Power the codec down (`es8388_stop`, L118–139, both directions): DACs and outputs off and
    /// muted, inputs and ADCs off, MCLK and DLLs off. Disable the amplifier **before** this.
    /// [`Self::start`] brings it back.
    pub async fn power_down(&mut self) -> Result<(), I2C::Error> {
        self.write_all(&[
            (reg::DACPOWER, 0xC0),
            (reg::DACCONTROL3, 0x04),
            (reg::ADCPOWER, 0xFF),
            (reg::DACCONTROL21, 0x9C),
        ])
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_of_gains_and_volumes() {
        assert_eq!(pga_code(0), 0);
        assert_eq!(pga_code(23), 7);
        assert_eq!(pga_code(24), 8);
        assert_eq!(pga_code(99), 8);
        assert_eq!(attenuation_reg(0), 0);
        assert_eq!(attenuation_reg(5), 0);
        assert_eq!(attenuation_reg(-12), 12);
        assert_eq!(attenuation_reg(-192), 0xC0);
        assert_eq!(attenuation_reg(-500), 0xC0);
        assert_eq!(
            Output::Both.dacpower(),
            0x3C,
            "esp_codec_dev's DAC_OUTPUT_ALL"
        );
    }
}

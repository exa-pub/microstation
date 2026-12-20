//! ES7243E stereo audio ADC: two microphone PGAs and ADCs into an I2S port, I2C at 0x10 by
//! default (straps: the UNIHIKER K10 has it at 0x11, the SenseCAP Watcher at 0x14). Chip ID
//! 0x7A 0x43.
//!
//! ## How it is used
//!
//! * The SoC is the I2S **master** and drives MCLK = 256 × fs; the ADC is a slave and its
//!   register values do not depend on the rate, so 16 and 24 kHz differ only in MCLK.
//! * The ADC sends 24-bit I2S words (the vendor's 0x0B = 0x00); a 16-bit receiver keeps their
//!   upper 16 bits. Left slot AIN1, right slot AIN2.
//! * A second input wired to the speaker (a board-loopback echo reference) would arrive in the
//!   right slot; no board in the support list is known to do that (the ESP32-S3-BOX-Lite's
//!   xiaozhi code says the board has no hardware loopback and takes the reference from the
//!   playback buffer).
//!
//! ## Provenance
//!
//! No datasheet. Register values and their order follow Espressif's `esp_codec_dev`
//! (`es7243e.c` at esp-adf dc76461e: `es7243e_open` L74–131, `es7243e_adc_enable` L42–71,
//! `es7243e_set_gain` L153–167, `es7243e_set_mute` L169–186). `tests/es7243e.rs` replays them.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use embedded_hal_async::i2c::I2c;

/// The registers this driver names (from ESPHome's `es7243e_const.h`; the others are the
/// vendor's values without names).
pub mod reg {
    /// Reset and state machine: 0x80 = on, slave.
    pub const RESET: u8 = 0x00;
    /// Clock enables (0x3A = ADC clocks on from MCLK).
    pub const CLOCKS: u8 = 0x01;
    /// Serial port: mutes bits 7..6, LRP 5, word length 4..2, format 1..0.
    pub const SDP: u8 = 0x0B;
    /// ADC volume: 0.5 dB per step, 0xBF = 0 dB.
    pub const ADC_VOL: u8 = 0x0E;
    /// Power-down and resets of the analog blocks (0 = all up).
    pub const POWER: u8 = 0x16;
    /// VMID select.
    pub const VMID: u8 = 0x17;
    /// AIN1 PGA: bit 4 on, gain code bits 3..0.
    pub const PGA1: u8 = 0x20;
    /// AIN2 PGA.
    pub const PGA2: u8 = 0x21;
    /// Chip ID 1 (0x7A).
    pub const CHIP_ID1: u8 = 0xFD;
    /// Chip ID 2 (0x43).
    pub const CHIP_ID2: u8 = 0xFE;
}

/// PGA gain code of a gain in dB: 3 dB steps up to 33 dB (code 11), then 34.5, 36 and 37.5 dB
/// (codes 12–14), rounded down.
pub const fn pga_code(db: u8) -> u8 {
    if db <= 33 {
        db / 3
    } else if db < 36 {
        12
    } else if db < 37 {
        13
    } else {
        14
    }
}

/// ADC configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// PGA gain of AIN1 (left slot) in dB, 0..=37.
    pub pga1_db: u8,
    /// PGA gain of AIN2 (right slot) in dB.
    pub pga2_db: u8,
}

impl Config {
    /// +30 dB on both inputs, the vendor's open value.
    pub const DEFAULT: Config = Config {
        pga1_db: 30,
        pga2_db: 30,
    };
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The ADC on its I2C bus.
pub struct Es7243e<I2C> {
    i2c: I2C,
    addr: u8,
    cfg: Config,
}

impl<I2C: I2c> Es7243e<I2C> {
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

    /// The chip ID registers (0xFD, 0xFE): 0x7A 0x43 on an ES7243E.
    pub async fn chip_id(&mut self) -> Result<[u8; 2], I2C::Error> {
        Ok([
            self.read(reg::CHIP_ID1).await?,
            self.read(reg::CHIP_ID2).await?,
        ])
    }

    fn pgas(&self) -> (u8, u8) {
        (
            0x10 | pga_code(self.cfg.pga1_db),
            0x10 | pga_code(self.cfg.pga2_db),
        )
    }

    /// Set the ADC up (slave, I2S, 0 dB volume) and start it with the configured gains. MCLK
    /// should already be running.
    pub async fn init(&mut self) -> Result<(), I2C::Error> {
        let (p1, p2) = self.pgas();
        // --- es7243e_open (L74-131) ---
        self.write_all(&[
            (reg::CLOCKS, 0x3A),
            (reg::RESET, 0x80),
            (0xF9, 0x00),
            (0x04, 0x02),
            (0x04, 0x01),
            (0xF9, 0x01),
            (reg::RESET, 0x1E),
            (reg::CLOCKS, 0x00),
            (0x02, 0x00),
            (0x03, 0x20),
            (0x04, 0x01),
            (0x0D, 0x00),
            (0x05, 0x00),
            // SCLK = MCLK / 4, LRCK = MCLK / 256: used in master mode only
            (0x06, 0x03),
            (0x07, 0x00),
            (0x08, 0xFF),
            (0x09, 0xCA),
            (0x0A, 0x85),
            (reg::SDP, 0x00),
            (reg::ADC_VOL, 0xBF),
            (0x0F, 0x80),
            (0x14, 0x0C),
            (0x15, 0x0C),
            (reg::VMID, 0x02),
            (0x18, 0x26),
            (0x19, 0x77),
            (0x1A, 0xF4),
            (0x1B, 0x66),
            (0x1C, 0x44),
            (0x1E, 0x00),
            (0x1F, 0x0C),
            (reg::PGA1, p1),
            (reg::PGA2, p2),
            (reg::RESET, 0x80),
            (reg::CLOCKS, 0x3A),
            (reg::POWER, 0x3F),
            (reg::POWER, 0x00),
        ])
        .await?;
        self.start().await
    }

    /// Start the ADC (`es7243e_adc_enable(true)`). Part of [`Self::init`]; on its own it undoes
    /// [`Self::power_down`].
    pub async fn start(&mut self) -> Result<(), I2C::Error> {
        let (p1, p2) = self.pgas();
        self.write_all(&[
            (0xF9, 0x00),
            (0x04, 0x01),
            (reg::VMID, 0x01),
            (reg::PGA1, p1),
            (reg::PGA2, p2),
            (reg::RESET, 0x80),
            (reg::CLOCKS, 0x3A),
            (reg::POWER, 0x3F),
            (reg::POWER, 0x00),
        ])
        .await
    }

    /// PGA gains in dB of AIN1 and AIN2 (0..=37, see [`pga_code`]).
    pub async fn set_pga_db(&mut self, pga1: u8, pga2: u8) -> Result<(), I2C::Error> {
        self.cfg = Config {
            pga1_db: pga1,
            pga2_db: pga2,
        };
        let (p1, p2) = self.pgas();
        self.write(reg::PGA1, p1).await?;
        self.write(reg::PGA2, p2).await
    }

    /// Mute or unmute both slots: the frames keep coming, filled with zeros.
    pub async fn set_mute(&mut self, mute: bool) -> Result<(), I2C::Error> {
        self.write(reg::SDP, if mute { 0xC0 } else { 0x00 }).await
    }

    /// Stop the ADC (`es7243e_adc_enable(false)`): analog blocks, VMID, PGAs and clocks off.
    pub async fn power_down(&mut self) -> Result<(), I2C::Error> {
        self.write_all(&[
            (0x04, 0x02),
            (0x04, 0x01),
            (0xF7, 0x30),
            (0xF9, 0x01),
            (reg::POWER, 0xFF),
            (reg::VMID, 0x00),
            (reg::CLOCKS, 0x38),
            (reg::PGA1, 0x00),
            (reg::PGA2, 0x00),
            (reg::RESET, 0x00),
            (reg::RESET, 0x1E),
            (reg::CLOCKS, 0x30),
            (reg::CLOCKS, 0x00),
        ])
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pga_codes() {
        for (db, code) in [
            (0, 0),
            (2, 0),
            (3, 1),
            (24, 8),
            (30, 10),
            (33, 11),
            (34, 12),
            (35, 12),
            (36, 13),
            (37, 14),
            (99, 14),
        ] {
            assert_eq!(pga_code(db), code, "{db} dB");
        }
    }
}

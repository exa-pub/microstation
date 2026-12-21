//! ES8156 stereo audio DAC: an I2S input into two DACs and a line output, I2C at 0x08 (0x09
//! with CE high).
//!
//! ## How it is used
//!
//! * The SoC is the I2S **master** and drives MCLK; the DAC is a slave. Its register values do
//!   not depend on the rate.
//! * The port is set for 24-bit I2S words (the vendor's 0x11 = 0x00): from 16-bit slots it
//!   takes the 16 bits there as the word's upper ones.
//! * Volume: register 0x14 in 0.5 dB steps, 0xBF = 0 dB (−95.5 dB at 0x00, +32 dB at 0xFF).
//!
//! ## Provenance
//!
//! No datasheet with a register map (only the product brief). Register values and their order
//! follow Espressif's `esp_codec_dev` (`es8156.c` at esp-adf dc76461e: `es8156_open`
//! L137–175, `es8156_stop` L54–68, `es8156_set_mute` L85–102, the volume L27–40) and ESPHome's
//! `es8156.cpp` (e7756d91, `ES8156_INIT` L12–55, which also undoes the stop: 0x19 and 0x09).
//! `tests/es8156.rs` replays them.
#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

use embedded_hal_async::i2c::I2c;

/// The I2C address with CE low.
pub const ADDR: u8 = 0x08;

/// The registers this driver names (esp_codec_dev's `es8156_reg.h`).
pub mod reg {
    /// Reset and state machine (bit 0 CSM_ON).
    pub const RESET: u8 = 0x00;
    /// Clock enables (0x3F = all on).
    pub const CLOCKS: u8 = 0x08;
    /// Serial port: word length and format (0x00 = 24-bit I2S).
    pub const SDP: u8 = 0x11;
    /// Mute: bits 1 and 2.
    pub const MUTE: u8 = 0x13;
    /// DAC volume: 0.5 dB per step, 0xBF = 0 dB.
    pub const VOLUME: u8 = 0x14;
    /// Channel routing (bits 5..4: L to L and R to R at 0).
    pub const MISC3: u8 = 0x18;
    /// The analog part's power (0x20 = up).
    pub const ANALOG_POWER: u8 = 0x25;
    /// Chip ID 1.
    pub const CHIP_ID1: u8 = 0xFD;
    /// Chip ID 2.
    pub const CHIP_ID2: u8 = 0xFE;
}

/// The volume register's code for a level in half decibels (0 = 0 dB), clamped to its range.
pub const fn volume_code(half_db: i16) -> u8 {
    let c = 0xBF + half_db;
    if c < 0 {
        0
    } else if c > 0xFF {
        0xFF
    } else {
        c as u8
    }
}

/// DAC configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// DAC volume in half decibels (0 = 0 dB, −12 = −6 dB).
    pub volume_half_db: i16,
}

impl Config {
    /// −6 dB, the vendor's open value (179).
    pub const DEFAULT: Config = Config {
        volume_half_db: -12,
    };
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// The DAC on an I2C bus.
pub struct Es8156<I2C> {
    i2c: I2C,
    addr: u8,
    cfg: Config,
}

impl<I2C: I2c> Es8156<I2C> {
    /// Take the bus. Nothing is sent.
    pub fn new(i2c: I2C, addr: u8, cfg: Config) -> Self {
        Self { i2c, addr, cfg }
    }

    /// Give the bus back.
    pub fn release(self) -> I2C {
        self.i2c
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

    /// The chip ID registers (0xFD, 0xFE).
    pub async fn chip_id(&mut self) -> Result<[u8; 2], I2C::Error> {
        Ok([
            self.read(reg::CHIP_ID1).await?,
            self.read(reg::CHIP_ID2).await?,
        ])
    }

    /// Set the DAC up (slave, 24-bit I2S, both channels straight through) and start it at the
    /// configured volume, also after [`Self::power_down`]. MCLK should already be running.
    pub async fn init(&mut self) -> Result<(), I2C::Error> {
        // ESPHome's ES8156_INIT: esp_codec_dev's es8156_open with 0x19 and 0x09 of its start
        self.write_all(&[
            (0x02, 0x04),
            (0x20, 0x2A),
            (0x21, 0x3C),
            (0x22, 0x00),
            (0x24, 0x07),
            (0x23, 0x00),
            (0x0A, 0x01),
            (0x0B, 0x01),
            (reg::SDP, 0x00),
            (0x19, 0x20),
            (0x0D, 0x14),
            (0x09, 0x00),
            (reg::MISC3, 0x00),
            (reg::CLOCKS, 0x3F),
            (reg::RESET, 0x02),
            (reg::RESET, 0x03),
            (reg::ANALOG_POWER, 0x20),
            (reg::VOLUME, volume_code(self.cfg.volume_half_db)),
        ])
        .await
    }

    /// The DAC's volume in half decibels (0 = 0 dB).
    pub async fn set_volume_half_db(&mut self, half_db: i16) -> Result<(), I2C::Error> {
        self.cfg.volume_half_db = half_db;
        self.write(reg::VOLUME, volume_code(half_db)).await
    }

    /// Mute or unmute both channels (`es8156_set_mute`: bits 1 and 2 of 0x13).
    pub async fn set_mute(&mut self, mute: bool) -> Result<(), I2C::Error> {
        let v = self.read(reg::MUTE).await?;
        self.write(reg::MUTE, if mute { v | 0x06 } else { v & !0x06 })
            .await
    }

    /// Stop the DAC (`es8156_stop`): volume to the bottom, the analog part and the clocks off.
    pub async fn power_down(&mut self) -> Result<(), I2C::Error> {
        self.write_all(&[
            (reg::VOLUME, 0x00),
            (0x19, 0x02),
            (0x21, 0x1F),
            (0x22, 0x02),
            (reg::ANALOG_POWER, 0x21),
            (reg::ANALOG_POWER, 0xA1),
            (reg::MISC3, 0x01),
            (0x09, 0x02),
            (0x09, 0x01),
            (reg::CLOCKS, 0x00),
        ])
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_codes() {
        assert_eq!(volume_code(0), 0xBF);
        assert_eq!(volume_code(-12), 179);
        assert_eq!(volume_code(-1000), 0);
        assert_eq!(volume_code(200), 0xFF);
    }
}

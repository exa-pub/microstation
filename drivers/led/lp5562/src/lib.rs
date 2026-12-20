//! TI LP5562: a four-channel LED driver (R, G, B, W) on I2C, each channel a constant-current
//! sink with an 8-bit PWM, driven directly over I2C or by one of three program engines.
//!
//! Register facts (TI's datasheet, the Linux driver `leds-lp5562.c`, xiaozhi's AtomS3R
//! boards):
//!
//! * 0x00 ENABLE: bit 6 CHIP_EN, bit 7 logarithmic PWM, bits 5..0 the engines' execution. The
//!   chip needs 500 µs after CHIP_EN before it takes the next command.
//! * 0x08 CONFIG: bit 6 PWM_HF (558 Hz instead of 256 Hz), bits 1..0 the clock (01 internal).
//! * 0x70 LED_MAP: two bits a channel (B 1..0, G 3..2, R 5..4, W 7..6); 00 = the I2C PWM
//!   register.
//! * PWM: B 0x02, G 0x03, R 0x04, W 0x0E; current (0.1 mA a step, 17.5 mA at reset): B 0x05,
//!   G 0x06, R 0x07, W 0x0F.
//! * 0x0D RESET: writing FFh resets every register.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    pub const ENABLE: u8 = 0x00;
    pub const CONFIG: u8 = 0x08;
    pub const RESET: u8 = 0x0D;
    pub const LED_MAP: u8 = 0x70;
}

/// ENABLE: the chip on, linear PWM, engines on hold.
pub const CHIP_EN: u8 = 0x40;
/// CONFIG: PWM at 558 Hz, the internal clock.
pub const CONFIG_HF_INTERNAL: u8 = 0x41;

/// One output channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    R,
    G,
    B,
    W,
}

impl Channel {
    /// Its PWM register.
    pub const fn pwm(self) -> u8 {
        match self {
            Channel::B => 0x02,
            Channel::G => 0x03,
            Channel::R => 0x04,
            Channel::W => 0x0E,
        }
    }

    /// Its current register.
    pub const fn current(self) -> u8 {
        match self {
            Channel::B => 0x05,
            Channel::G => 0x06,
            Channel::R => 0x07,
            Channel::W => 0x0F,
        }
    }
}

/// The chip on its I2C bus.
pub struct Lp5562<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Lp5562<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    pub async fn write(&mut self, reg: u8, v: u8) -> Result<(), I::Error> {
        self.i2c.write(self.addr, &[reg, v]).await
    }

    pub async fn read(&mut self, reg: u8) -> Result<u8, I::Error> {
        let mut b = [0u8];
        self.i2c.write_read(self.addr, &[reg], &mut b).await?;
        Ok(b[0])
    }

    /// Enable the chip, wait its 500 µs, then the internal clock with 558 Hz PWM and every
    /// channel under I2C control. Duties stay as they are (0 after power-on or [`Self::reset`]).
    pub async fn init<D: DelayNs>(&mut self, delay: &mut D) -> Result<(), I::Error> {
        self.write(reg::ENABLE, CHIP_EN).await?;
        delay.delay_us(500).await;
        self.write(reg::CONFIG, CONFIG_HF_INTERNAL).await?;
        self.write(reg::LED_MAP, 0x00).await
    }

    /// A channel's PWM duty, 0 (off) ..= 255 (full).
    pub async fn set_pwm(&mut self, ch: Channel, duty: u8) -> Result<(), I::Error> {
        self.write(ch.pwm(), duty).await
    }

    /// A channel's current, 0.1 mA a step (0..=25.5 mA).
    pub async fn set_current(&mut self, ch: Channel, tenth_ma: u8) -> Result<(), I::Error> {
        self.write(ch.current(), tenth_ma).await
    }

    /// Every register back to its reset value; [`Self::init`] again before use.
    pub async fn reset(&mut self) -> Result<(), I::Error> {
        self.write(reg::RESET, 0xFF).await
    }
}

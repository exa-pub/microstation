//! Waveshare's IO-expander firmware on a WCH CH32V003 (or CH32V006): eight pins, a PWM output
//! (the boards' backlight) and an ADC, as Waveshare's `custom_io_expander_ch32v003` drives it.
//!
//! Its registers, one byte each, written as `register, value` and read as a write of the
//! register then a read: 02h direction (1 = output), 03h output levels, 04h pin levels, 05h PWM
//! duty 0..=255, 06h ADC (two bytes, low first, 0..=1023), 07h an interrupt byte.
//!
//! Waveshare's driver never reads the direction or the output register back, so whether the
//! firmware answers them is unknown: this driver keeps what it last wrote ([`Regs`]) and
//! changes pins from that copy. A board runtime that makes the driver anew for each bus lock
//! carries the copy over with [`Ch32v003Io::with_regs`] and [`Ch32v003Io::regs`].
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    /// Direction: 1 = output.
    pub const DIRECTION: u8 = 0x02;
    /// Output levels.
    pub const OUTPUT: u8 = 0x03;
    /// Pin levels.
    pub const INPUT: u8 = 0x04;
    /// PWM duty, 0..=255.
    pub const PWM: u8 = 0x05;
    /// ADC, two bytes, low first.
    pub const ADC: u8 = 0x06;
    /// Interrupt byte.
    pub const INT: u8 = 0x07;
}

/// The direction and output registers as this driver last wrote them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Regs {
    pub direction: u8,
    pub output: u8,
}

/// The expander on its I2C bus.
pub struct Ch32v003Io<I> {
    i2c: I,
    addr: u8,
    regs: Regs,
}

impl<I: I2c> Ch32v003Io<I> {
    /// A driver that has written nothing yet: call [`Self::init`] first.
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self::with_regs(
            i2c,
            addr,
            Regs {
                direction: 0,
                output: 0,
            },
        )
    }

    /// A driver that goes on from what an earlier one wrote.
    pub const fn with_regs(i2c: I, addr: u8, regs: Regs) -> Self {
        Self { i2c, addr, regs }
    }

    pub const fn regs(&self) -> Regs {
        self.regs
    }

    pub fn release(self) -> I {
        self.i2c
    }

    pub async fn write(&mut self, reg: u8, v: u8) -> Result<(), I::Error> {
        self.i2c.write(self.addr, &[reg, v]).await?;
        match reg {
            reg::DIRECTION => self.regs.direction = v,
            reg::OUTPUT => self.regs.output = v,
            _ => {}
        }
        Ok(())
    }

    pub async fn read(&mut self, reg: u8, buf: &mut [u8]) -> Result<(), I::Error> {
        self.i2c.write_read(self.addr, &[reg], buf).await
    }

    /// Make the pins in `outputs` outputs at `levels` (bit n = pin n), the rest inputs. The
    /// direction goes first, as in Waveshare's driver (that the firmware latches an output
    /// level for a pin that is still an input is not known).
    pub async fn init(&mut self, outputs: u8, levels: u8) -> Result<(), I::Error> {
        self.write(reg::DIRECTION, outputs).await?;
        self.write(reg::OUTPUT, levels).await
    }

    /// Drive an output pin (0..=7); the other outputs keep their level.
    pub async fn set_pin(&mut self, pin: u8, high: bool) -> Result<(), I::Error> {
        debug_assert!(pin < 8);
        let bit = 1 << pin;
        let v = (self.regs.output & !bit) | if high { bit } else { 0 };
        self.write(reg::OUTPUT, v).await
    }

    /// The level of every pin, bit n = pin n.
    pub async fn pins(&mut self) -> Result<u8, I::Error> {
        let mut b = [0u8];
        self.read(reg::INPUT, &mut b).await?;
        Ok(b[0])
    }

    /// The level of one pin (0..=7).
    pub async fn pin(&mut self, pin: u8) -> Result<bool, I::Error> {
        debug_assert!(pin < 8);
        Ok(self.pins().await? & (1 << pin) != 0)
    }

    /// The PWM output's duty, 0..=255.
    pub async fn set_pwm(&mut self, duty: u8) -> Result<(), I::Error> {
        self.write(reg::PWM, duty).await
    }

    /// The ADC, 0..=1023.
    pub async fn adc(&mut self) -> Result<u16, I::Error> {
        let mut b = [0u8; 2];
        self.read(reg::ADC, &mut b).await?;
        Ok(u16::from_le_bytes(b))
    }
}

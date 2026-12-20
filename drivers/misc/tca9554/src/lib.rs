//! TCA9554 (and the PCA9554, TCA9554A) and PCA9557: 8-bit IO expanders on I2C with one
//! register map: 0 input, 1 output, 2 polarity inversion, 3 configuration (1 = input).
//!
//! Where the parts differ (TI and NXP datasheets):
//!
//! | | TCA9554 | PCA9557 |
//! | --- | --- | --- |
//! | output at power-on | FFh | 00h |
//! | polarity at power-on | 00h | F0h: IO4..7 read inverted |
//! | IO0 | push-pull | open drain: high needs a pull-up |
//! | INT output | yes | no (a RESET input) |
//!
//! [`Tca9554::init`] writes all three registers, outputs first, so both parts come out the same.
//! Pins change by read-modify-write of the output register, which reads back the latch (not the
//! pins), so no copy is kept here and the driver can be made anew for each bus lock.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    /// The pins' levels (inverted where the polarity bit is set).
    pub const INPUT: u8 = 0x00;
    /// The output latches.
    pub const OUTPUT: u8 = 0x01;
    /// Polarity inversion of the input register.
    pub const POLARITY: u8 = 0x02;
    /// Direction: 1 = input.
    pub const CONFIG: u8 = 0x03;
}

/// Which part: the registers' power-on values and IO0 differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    /// TCA9554, TCA9554A, PCA9554.
    Tca9554,
    Pca9557,
}

/// A failed [`Tca9554::modify`]: the read (nothing was written) or the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyError<E> {
    Read(E),
    Write(E),
}

/// The chip on its I2C bus.
pub struct Tca9554<I> {
    i2c: I,
    addr: u8,
    variant: Variant,
}

impl<I: I2c> Tca9554<I> {
    pub const fn new(i2c: I, addr: u8, variant: Variant) -> Self {
        Self { i2c, addr, variant }
    }

    pub const fn variant(&self) -> Variant {
        self.variant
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

    /// Change bits of a register: `(old & !clear) | set`. The read is tried twice; when both
    /// fail nothing is written.
    pub async fn modify(
        &mut self,
        reg: u8,
        clear: u8,
        set: u8,
    ) -> Result<(), ModifyError<I::Error>> {
        let old = match self.read(reg).await {
            Ok(v) => v,
            Err(_) => self.read(reg).await.map_err(ModifyError::Read)?,
        };
        self.write(reg, (old & !clear) | set)
            .await
            .map_err(ModifyError::Write)
    }

    /// Make the pins in `outputs` outputs at `levels` (bit n = pin n), the rest inputs read
    /// as they are: the output latches first, so a pin never drives a level it was not given.
    pub async fn init(&mut self, outputs: u8, levels: u8) -> Result<(), I::Error> {
        self.write(reg::OUTPUT, levels).await?;
        self.write(reg::POLARITY, 0x00).await?;
        self.write(reg::CONFIG, !outputs).await
    }

    /// Drive an output pin (0..=7).
    pub async fn set_pin(&mut self, pin: u8, high: bool) -> Result<(), ModifyError<I::Error>> {
        debug_assert!(pin < 8);
        let bit = 1 << pin;
        self.modify(reg::OUTPUT, bit, if high { bit } else { 0 })
            .await
    }

    /// The level of every pin (inputs and outputs), bit n = pin n.
    pub async fn pins(&mut self) -> Result<u8, I::Error> {
        self.read(reg::INPUT).await
    }

    /// The level of one pin (0..=7).
    pub async fn pin(&mut self, pin: u8) -> Result<bool, I::Error> {
        debug_assert!(pin < 8);
        Ok(self.pins().await? & (1 << pin) != 0)
    }
}

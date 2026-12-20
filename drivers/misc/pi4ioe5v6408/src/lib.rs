//! Diodes PI4IOE5V6408: an 8-bit IO expander on I2C with its own register map (the Diodes
//! datasheet DS40583 rev 3-5; esp-bsp's and M5Unified's drivers use it the same way):
//!
//! * 0x01 device ID and control: bits 7..5 the manufacturer (101b), bit 1 the reset interrupt
//!   (cleared by reading), bit 0 software reset (write 1).
//! * 0x03 direction (1 = output, the opposite of the PCA953x), 0x05 output state, 0x07 output
//!   high impedance (1 = released), 0x09 input default state, 0x0B pull enable, 0x0D pull
//!   select (1 = up), 0x0F input status, 0x11 interrupt mask (1 = masked), 0x13 interrupt status:
//!   an input differs from its default state (0x09); reading clears it and releases INT.
//! * A pin drives while it is an output and not high impedance; at power-on every pin is an
//!   input, released, with its pull-down on.
//!
//! [`Pi4ioe5v6408::init`] writes the output state first, then the pulls, the high-impedance
//! register and the direction. Pins change by read-modify-write of the output state register,
//! which reads back the latch, so no copy is kept here.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    /// Device ID and control.
    pub const ID_CTRL: u8 = 0x01;
    /// Direction: 1 = output.
    pub const DIRECTION: u8 = 0x03;
    pub const OUTPUT: u8 = 0x05;
    /// Output high impedance: 1 = released.
    pub const HIGH_Z: u8 = 0x07;
    pub const INPUT_DEFAULT: u8 = 0x09;
    pub const PULL_ENABLE: u8 = 0x0B;
    /// Pull select: 1 = up.
    pub const PULL_UP: u8 = 0x0D;
    pub const INPUT: u8 = 0x0F;
    /// Interrupt mask: 1 = masked.
    pub const INT_MASK: u8 = 0x11;
    pub const INT_STATUS: u8 = 0x13;
}

/// The manufacturer bits (7..5) of register 0x01.
pub const MANUFACTURER: u8 = 0b101;

/// A failed [`Pi4ioe5v6408::modify`]: the read (nothing was written) or the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyError<E> {
    Read(E),
    Write(E),
}

/// The pins' pull resistors: bit n = pin n.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pulls {
    pub up: u8,
    pub down: u8,
}

/// The chip on its I2C bus.
pub struct Pi4ioe5v6408<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Pi4ioe5v6408<I> {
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

    /// Register 0x01; its bits 7..5 are [`MANUFACTURER`]. Reading it clears the reset flag.
    pub async fn device_id(&mut self) -> Result<u8, I::Error> {
        self.read(reg::ID_CTRL).await
    }

    /// Make the pins in `outputs` outputs at `levels` (bit n = pin n), the rest released inputs
    /// with `pulls` (pins in neither mask float). The output state first, so a pin never drives
    /// a level it was not given.
    pub async fn init(&mut self, outputs: u8, levels: u8, pulls: Pulls) -> Result<(), I::Error> {
        self.write(reg::OUTPUT, levels).await?;
        self.write(reg::PULL_UP, pulls.up).await?;
        self.write(reg::PULL_ENABLE, (pulls.up | pulls.down) & !outputs)
            .await?;
        self.write(reg::HIGH_Z, !outputs).await?;
        self.write(reg::DIRECTION, outputs).await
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

    /// The inputs that went to the level opposite their default state (0x09, power-on low) since
    /// the last call; reading clears them and releases INT.
    pub async fn take_interrupts(&mut self) -> Result<u8, I::Error> {
        self.read(reg::INT_STATUS).await
    }
}

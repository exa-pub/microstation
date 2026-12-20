//! TCA9555 (and the TCA9535, XL9555, XL9535): 16-bit IO expanders on I2C with one register
//! map of four register pairs, port 0 then port 1: 0/1 input, 2/3 output, 4/5 polarity
//! inversion, 6/7 configuration (1 = input). Pin n is P0.n for n < 8 and P1.(n − 8) above.
//!
//! The parts power up alike (outputs FFh, no inversion, every pin an input); the XL9535 has
//! no pull-ups on its inputs. A transfer that starts at one register of a pair continues with
//! the other (the datasheets' register pairs), so [`Tca9555::init`] writes each pair at once
//! and [`Tca9555::pins`] reads both inputs in one transfer. A pin changes by read-modify-write
//! of its port's output register, which reads back the latch (not the pins), so no copy is kept
//! here and the driver can be made anew for each bus lock.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses (port 0; port 1 is the next one).
pub mod reg {
    /// The pins' levels (inverted where the polarity bit is set).
    pub const INPUT0: u8 = 0x00;
    /// The output latches.
    pub const OUTPUT0: u8 = 0x02;
    /// Polarity inversion of the input registers.
    pub const POLARITY0: u8 = 0x04;
    /// Direction: 1 = input.
    pub const CONFIG0: u8 = 0x06;
}

/// A failed [`Tca9555::modify`]: the read (nothing was written) or the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyError<E> {
    Read(E),
    Write(E),
}

/// The chip on its I2C bus.
pub struct Tca9555<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Tca9555<I> {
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

    /// Write a register pair: `v` bits 7..0 to port 0's register, 15..8 to port 1's.
    async fn write_pair(&mut self, reg0: u8, v: u16) -> Result<(), I::Error> {
        let [lo, hi] = v.to_le_bytes();
        self.i2c.write(self.addr, &[reg0, lo, hi]).await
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
    pub async fn init(&mut self, outputs: u16, levels: u16) -> Result<(), I::Error> {
        self.write_pair(reg::OUTPUT0, levels).await?;
        self.write_pair(reg::POLARITY0, 0).await?;
        self.write_pair(reg::CONFIG0, !outputs).await
    }

    /// Drive an output pin (0..=15).
    pub async fn set_pin(&mut self, pin: u8, high: bool) -> Result<(), ModifyError<I::Error>> {
        debug_assert!(pin < 16);
        let bit = 1 << (pin & 7);
        self.modify(reg::OUTPUT0 + pin / 8, bit, if high { bit } else { 0 })
            .await
    }

    /// The level of every pin (inputs and outputs), bit n = pin n.
    pub async fn pins(&mut self) -> Result<u16, I::Error> {
        let mut b = [0u8; 2];
        self.i2c
            .write_read(self.addr, &[reg::INPUT0], &mut b)
            .await?;
        Ok(u16::from_le_bytes(b))
    }

    /// The level of one pin (0..=15): one byte, its port's input register.
    pub async fn pin(&mut self, pin: u8) -> Result<bool, I::Error> {
        debug_assert!(pin < 16);
        Ok(self.read(reg::INPUT0 + pin / 8).await? & (1 << (pin & 7)) != 0)
    }
}

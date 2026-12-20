//! Awinic AW9523B: 16 pins in two ports (P0, P1) on I2C, each a GPIO or a constant-current LED
//! sink. Pin n is P0.n for n < 8 and P1.(n − 8) above.
//!
//! Register facts (the Linux driver `pinctrl-aw9523.c`, esp-bsp's `esp_io_expander_aw9523`,
//! M5Unified's CoreS3 code, Adafruit's AW9523 library for the dimming map):
//!
//! * 0x00/0x01 input, 0x02/0x03 output, 0x04/0x05 direction (1 = input), 0x06/0x07 interrupt
//!   enable (0 = enabled); 0x10 reads the ID 23h; 0x11 GCR: bit 4 = P0 push-pull (else open
//!   drain), bits 1..0 the LED current range; 0x12/0x13 mode (1 = GPIO, 0 = LED); 0x7F soft
//!   reset (write 00h).
//! * The LED current registers 0x20..0x2F are not in pin order: 0x20..0x23 are P1.0..P1.3,
//!   0x24..0x2B P0.0..P0.7, 0x2C..0x2F P1.4..P1.7 ([`dim_reg`]).
//! * INT goes low when an enabled input changes; reading its port's input register releases it.
//!
//! One register per transfer (no reliance on auto-increment). Pins change by read-modify-write
//! of the output register, which reads back the latch, so no copy is kept here.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses (port 0; port 1 is the next one).
pub mod reg {
    pub const INPUT0: u8 = 0x00;
    pub const OUTPUT0: u8 = 0x02;
    /// Direction: 1 = input.
    pub const CONFIG0: u8 = 0x04;
    /// Interrupt enable: 0 = enabled.
    pub const INT0: u8 = 0x06;
    pub const ID: u8 = 0x10;
    /// Global control: bit 4 P0 push-pull, bits 1..0 LED current range.
    pub const GCR: u8 = 0x11;
    /// Mode: 1 = GPIO, 0 = LED.
    pub const MODE0: u8 = 0x12;
    pub const SOFT_RESET: u8 = 0x7F;
}

/// What register 0x10 reads.
pub const CHIP_ID: u8 = 0x23;
/// GCR: port 0 push-pull, the full LED current range (Imax).
pub const GCR_P0_PUSH_PULL: u8 = 0x10;

/// The LED current register of pin `pin` (0..=15).
pub const fn dim_reg(pin: u8) -> u8 {
    match pin {
        0..=7 => 0x24 + pin,
        8..=11 => 0x20 + pin - 8,
        _ => 0x2C + pin - 12,
    }
}

/// A failed [`Aw9523b::modify`]: the read (nothing was written) or the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyError<E> {
    Read(E),
    Write(E),
}

/// The chip on its I2C bus.
pub struct Aw9523b<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Aw9523b<I> {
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

    async fn write_pair(&mut self, reg0: u8, v: u16) -> Result<(), I::Error> {
        let [lo, hi] = v.to_le_bytes();
        self.write(reg0, lo).await?;
        self.write(reg0 + 1, hi).await
    }

    /// Register 0x10: [`CHIP_ID`].
    pub async fn chip_id(&mut self) -> Result<u8, I::Error> {
        self.read(reg::ID).await
    }

    /// Make the pins in `outputs` outputs at `levels` (bit n = pin n), the rest inputs; every
    /// pin a GPIO, port 0 push-pull. The output latches first, so a pin never drives a level it
    /// was not given.
    pub async fn init(&mut self, outputs: u16, levels: u16) -> Result<(), I::Error> {
        self.write_pair(reg::OUTPUT0, levels).await?;
        self.write(reg::GCR, GCR_P0_PUSH_PULL).await?;
        self.write_pair(reg::MODE0, 0xFFFF).await?;
        self.write_pair(reg::CONFIG0, !outputs).await
    }

    /// Drive an output pin (0..=15).
    pub async fn set_pin(&mut self, pin: u8, high: bool) -> Result<(), ModifyError<I::Error>> {
        debug_assert!(pin < 16);
        let bit = 1 << (pin & 7);
        self.modify(reg::OUTPUT0 + pin / 8, bit, if high { bit } else { 0 })
            .await
    }

    /// The level of every pin, bit n = pin n (both input registers: releases INT).
    pub async fn pins(&mut self) -> Result<u16, I::Error> {
        let lo = self.read(reg::INPUT0).await?;
        let hi = self.read(reg::INPUT0 + 1).await?;
        Ok(u16::from_le_bytes([lo, hi]))
    }

    /// The level of one pin (0..=15): its port's input register.
    pub async fn pin(&mut self, pin: u8) -> Result<bool, I::Error> {
        debug_assert!(pin < 16);
        Ok(self.read(reg::INPUT0 + pin / 8).await? & (1 << (pin & 7)) != 0)
    }

    /// Make a pin (0..=15) an LED sink at `step` of 255 of the current range, or a GPIO again
    /// with `None`. The current is set before the mode, so the LED starts at it.
    pub async fn set_led(
        &mut self,
        pin: u8,
        step: Option<u8>,
    ) -> Result<(), ModifyError<I::Error>> {
        debug_assert!(pin < 16);
        let bit = 1 << (pin & 7);
        let mode = reg::MODE0 + pin / 8;
        match step {
            Some(s) => {
                self.write(dim_reg(pin), s)
                    .await
                    .map_err(ModifyError::Write)?;
                self.modify(mode, bit, 0).await
            }
            None => self.modify(mode, 0, bit).await,
        }
    }

    /// Change the current of a pin already in LED mode.
    pub async fn set_led_step(&mut self, pin: u8, step: u8) -> Result<(), I::Error> {
        debug_assert!(pin < 16);
        self.write(dim_reg(pin), step).await
    }
}

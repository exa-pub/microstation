//! M5Stack M5IOE1: a 14-pin IO expander that is firmware on a Puya PY32, on I2C. From M5Stack's
//! drivers (M5Unified's `M5IOE1_Class`, esp-bsp's `esp_io_expander_m5ioe1`, the `M5IOE1`
//! library's header) and xiaozhi's StackChan board for the LED string:
//!
//! * Pin registers are 16-bit little-endian pairs: the low byte IO1..IO8 (bit 0 = IO1), the high
//!   byte's bits 0..5 IO9..IO14. Pin n here is IO(n + 1).
//! * 0x00 UID (2 bytes), 0x02 firmware revision, 0x03 mode (1 = output), 0x05 output, 0x07
//!   input, 0x09 pull-up, 0x0B pull-down, 0x0D interrupt enable, 0x0F interrupt edge (1 =
//!   rising), 0x11 interrupt status, 0x13 drive (1 = open drain).
//! * 0x1B + 2 × channel: PWM duty, 12 bits, bit 15 enables, bit 14 inverts; 0x25 the PWM
//!   frequency in Hz (16 bits).
//! * 0x23 I2C configuration: 00h = no idle sleep, 100 kHz.
//! * 0x24 LED configuration: the count in bits 5..0; written with bit 6 set it latches the
//!   colours in the LED RAM (0x30.., RGB565 little-endian, one LED every 2 bytes) onto the
//!   string.
//! * The firmware needs time between transfers: esp-bsp waits 500 µs after each one.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

/// Register addresses (the low byte of a pair).
pub mod reg {
    pub const UID: u8 = 0x00;
    pub const REVISION: u8 = 0x02;
    /// Direction: 1 = output.
    pub const MODE: u8 = 0x03;
    pub const OUTPUT: u8 = 0x05;
    pub const INPUT: u8 = 0x07;
    pub const PULL_UP: u8 = 0x09;
    pub const PULL_DOWN: u8 = 0x0B;
    /// Drive: 1 = open drain.
    pub const DRIVE: u8 = 0x13;
    pub const PWM_DUTY: u8 = 0x1B;
    pub const I2C_CFG: u8 = 0x23;
    pub const LED_CFG: u8 = 0x24;
    pub const PWM_FREQ: u8 = 0x25;
    pub const LED_RAM: u8 = 0x30;
}

/// Pins: IO1..IO14.
pub const PINS: u8 = 14;
/// The longest LED string.
pub const MAX_LEDS: usize = 32;
/// The wait after each transfer, µs.
pub const SETTLE_US: u32 = 500;

const PWM_ENABLE: u16 = 0x8000;
const LED_LATCH: u8 = 0x40;

/// An RGB colour as the LED RAM holds it (RGB565).
pub const fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 >> 3) << 11) | ((g as u16 >> 2) << 5) | (b as u16 >> 3)
}

/// A failed [`M5ioe1::modify`]: the read (nothing was written) or the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyError<E> {
    Read(E),
    Write(E),
}

/// The inputs' pull resistors: bit n = pin n.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Pulls {
    pub up: u16,
    pub down: u16,
}

/// The chip on its I2C bus, with the delay it needs between transfers.
pub struct M5ioe1<I, D> {
    i2c: I,
    addr: u8,
    delay: D,
}

impl<I: I2c, D: DelayNs> M5ioe1<I, D> {
    pub const fn new(i2c: I, addr: u8, delay: D) -> Self {
        Self { i2c, addr, delay }
    }

    pub fn release(self) -> (I, D) {
        (self.i2c, self.delay)
    }

    /// Write `bytes` from register `reg` on (the firmware advances the address).
    pub async fn write_regs(&mut self, reg: u8, bytes: &[u8]) -> Result<(), I::Error> {
        let mut buf = [0u8; 1 + 2 * MAX_LEDS];
        buf[0] = reg;
        buf[1..=bytes.len()].copy_from_slice(bytes);
        let r = self.i2c.write(self.addr, &buf[..=bytes.len()]).await;
        self.delay.delay_us(SETTLE_US).await;
        r
    }

    pub async fn write(&mut self, reg: u8, v: u8) -> Result<(), I::Error> {
        self.write_regs(reg, &[v]).await
    }

    pub async fn write16(&mut self, reg: u8, v: u16) -> Result<(), I::Error> {
        self.write_regs(reg, &v.to_le_bytes()).await
    }

    pub async fn read(&mut self, reg: u8, buf: &mut [u8]) -> Result<(), I::Error> {
        let r = self.i2c.write_read(self.addr, &[reg], buf).await;
        self.delay.delay_us(SETTLE_US).await;
        r
    }

    pub async fn read16(&mut self, reg: u8) -> Result<u16, I::Error> {
        let mut b = [0u8; 2];
        self.read(reg, &mut b).await?;
        Ok(u16::from_le_bytes(b))
    }

    /// Change bits of one register byte: `(old & !clear) | set`. The read is tried twice; when
    /// both fail nothing is written.
    pub async fn modify(
        &mut self,
        reg: u8,
        clear: u8,
        set: u8,
    ) -> Result<(), ModifyError<I::Error>> {
        let mut b = [0u8];
        if self.read(reg, &mut b).await.is_err() {
            self.read(reg, &mut b).await.map_err(ModifyError::Read)?;
        }
        self.write(reg, (b[0] & !clear) | set)
            .await
            .map_err(ModifyError::Write)
    }

    /// Read the UID (any answer means the chip is there, as M5Unified takes it), then switch
    /// the I2C idle sleep off at 100 kHz. Returns the UID.
    pub async fn begin(&mut self) -> Result<u16, I::Error> {
        let uid = self.read16(reg::UID).await?;
        self.write(reg::I2C_CFG, 0x00).await?;
        Ok(uid)
    }

    /// Make the pins in `outputs` push-pull outputs at `levels` (bit n = pin n), the rest
    /// inputs with `pulls`. The output latches first, so a pin never drives a level it was
    /// not given.
    pub async fn init(&mut self, outputs: u16, levels: u16, pulls: Pulls) -> Result<(), I::Error> {
        self.write16(reg::OUTPUT, levels).await?;
        self.write16(reg::DRIVE, 0).await?;
        self.write16(reg::PULL_UP, pulls.up & !outputs).await?;
        self.write16(reg::PULL_DOWN, pulls.down & !outputs).await?;
        self.write16(reg::MODE, outputs).await
    }

    /// Drive an output pin (0..=13).
    pub async fn set_pin(&mut self, pin: u8, high: bool) -> Result<(), ModifyError<I::Error>> {
        debug_assert!(pin < PINS);
        let bit = 1 << (pin & 7);
        self.modify(reg::OUTPUT + pin / 8, bit, if high { bit } else { 0 })
            .await
    }

    /// The level of every pin, bit n = pin n.
    pub async fn pins(&mut self) -> Result<u16, I::Error> {
        Ok(self.read16(reg::INPUT).await? & ((1 << PINS) - 1))
    }

    /// The level of one pin (0..=13).
    pub async fn pin(&mut self, pin: u8) -> Result<bool, I::Error> {
        debug_assert!(pin < PINS);
        Ok(self.pins().await? & (1 << pin) != 0)
    }

    /// PWM channel `ch` (1..=4) at `duty` of 4095, or off with `None`.
    pub async fn set_pwm(&mut self, ch: u8, duty: Option<u16>) -> Result<(), I::Error> {
        debug_assert!((1..=4).contains(&ch));
        let v = duty.map_or(0, |d| d.min(0x0FFF) | PWM_ENABLE);
        self.write16(reg::PWM_DUTY + 2 * (ch - 1), v).await
    }

    /// The PWM frequency of all channels, Hz.
    pub async fn set_pwm_hz(&mut self, hz: u16) -> Result<(), I::Error> {
        self.write16(reg::PWM_FREQ, hz).await
    }

    /// Show `colors` (RGB565, [`rgb565`]) on the LED string: the LED RAM, then the count with
    /// the latch bit. At most [`MAX_LEDS`]; more are left out.
    pub async fn set_leds(&mut self, colors: &[u16]) -> Result<(), I::Error> {
        let n = colors.len().min(MAX_LEDS);
        let mut bytes = [0u8; 2 * MAX_LEDS];
        for (i, c) in colors[..n].iter().enumerate() {
            bytes[2 * i..2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        self.write_regs(reg::LED_RAM, &bytes[..2 * n]).await?;
        self.write(reg::LED_CFG, LED_LATCH | n as u8).await
    }
}

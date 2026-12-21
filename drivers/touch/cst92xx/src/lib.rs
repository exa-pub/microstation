//! Hynitron CST9217 and CST9220: two-finger touch controllers on I2C 0x5A with 16-bit register
//! addresses, which differ in the chip type. The CST328 (chip type 0x0048, five fingers, I2C
//! 0x1A) has the same registers and report; one with more than two fingers is skipped.
//!
//! From the reference drivers (esp-iot-solution `esp_lcd_touch_cst9220.c`, SensorLib
//! `TouchDrvCST92xx.cpp`):
//! - a write of an address alone is a command: 0xD101 debug-info mode, 0xD105 sleep, 0xD109
//!   normal mode;
//! - in debug-info mode: 0xD1F8 the resolution (X, Y little-endian), 0xD204 the project ID and
//!   the chip type (little-endian);
//! - the report at 0xD000: point 0 in bytes 0-4 (ID << 4 | status, X >> 4, Y >> 4, the low
//!   nibbles of X and Y, pressure), the record count in byte 5, 0xAB in byte 6, point 1 in
//!   bytes 7-11. Status 6 (or 7) is a finger down; a lift keeps the coordinates and clears it.
//!
//! **Quirks.**
//! - Both drivers leave the chip in debug-info mode after the probe, and current firmware
//!   reports there. Project 0x542F (the legacy protocol) goes back to normal mode instead.
//! - Except on the legacy protocol, the host acknowledges every report (0xAB to 0xD000), or
//!   the chip holds it until its own timeout. A report of 0xAB in byte 0 is that
//!   acknowledgement echoed, not a new snapshot.
//! - After sleep only a reset brings the chip back (LovyanGFX).
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;
pub use touchpoints::{Point, Touches};

pub const ADDR: u8 = 0x5A;
/// Two fingers.
pub const MAX_POINTS: usize = 2;
/// RST held low, then the time until the chip answers (esp-iot-solution).
pub const RESET_LOW_MS: u32 = 10;
pub const RESET_READY_MS: u32 = 100;
/// After a mode command.
pub const MODE_MS: u32 = 10;

/// Register addresses and commands.
pub mod reg {
    pub const REPORT: u16 = 0xD000;
    pub const DEBUG_INFO_MODE: u16 = 0xD101;
    pub const SLEEP: u16 = 0xD105;
    pub const NORMAL_MODE: u16 = 0xD109;
    pub const RESOLUTION: u16 = 0xD1F8;
    pub const PROJECT_ID: u16 = 0xD204;
}

/// The byte that acknowledges a report and marks a valid one.
pub const ACK: u8 = 0xAB;
/// The project ID of firmware that takes no acknowledgement.
pub const PROJECT_LEGACY: u16 = 0x542F;
/// Bytes read per report: header and point 0, then point 1 (esp-iot-solution reads 15).
const REPORT_LEN: usize = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Cst9217,
    Cst9220,
    Cst328,
}

/// What [`Cst92xx::probe`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    pub variant: Variant,
    pub project: u16,
    /// The range the chip reports in, its own axes.
    pub resolution: (u16, u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    I2c(E),
    /// Not a chip type of the family.
    WrongChip(u16),
}

/// Pulse RST (low = reset) and wait until the chip answers.
pub async fn reset<P: OutputPin>(rst: &mut P, delay: &mut impl DelayNs) -> Result<(), P::Error> {
    rst.set_low()?;
    delay.delay_ms(RESET_LOW_MS).await;
    rst.set_high()?;
    delay.delay_ms(RESET_READY_MS).await;
    Ok(())
}

/// The controller on its I2C bus.
pub struct Cst92xx<I> {
    i2c: I,
    addr: u8,
    /// Acknowledge each report (all but the legacy protocol).
    ack: bool,
}

impl<I: I2c> Cst92xx<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self {
            i2c,
            addr,
            ack: true,
        }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// A command: the 16-bit address alone.
    pub async fn command(&mut self, cmd: u16) -> Result<(), Error<I::Error>> {
        self.i2c
            .write(self.addr, &cmd.to_be_bytes())
            .await
            .map_err(Error::I2c)
    }

    /// Read from a 16-bit address.
    pub async fn read_regs(&mut self, reg: u16, buf: &mut [u8]) -> Result<(), Error<I::Error>> {
        self.i2c
            .write_read(self.addr, &reg.to_be_bytes(), buf)
            .await
            .map_err(Error::I2c)
    }

    /// Debug-info mode, then the resolution and the chip type; the chip is left in the mode
    /// its protocol reports in. Call it after [`reset`].
    pub async fn probe(&mut self, delay: &mut impl DelayNs) -> Result<Info, Error<I::Error>> {
        self.command(reg::DEBUG_INFO_MODE).await?;
        delay.delay_ms(MODE_MS).await;
        let mut b = [0u8; 4];
        self.read_regs(reg::RESOLUTION, &mut b).await?;
        let resolution = (le16(&b[..2]), le16(&b[2..]));
        self.read_regs(reg::PROJECT_ID, &mut b).await?;
        let (project, chip) = (le16(&b[..2]), le16(&b[2..]));
        let variant = match chip {
            0x9217 => Variant::Cst9217,
            0x9220 => Variant::Cst9220,
            0x0048 => Variant::Cst328,
            c => return Err(Error::WrongChip(c)),
        };
        self.ack = project != PROJECT_LEGACY;
        if !self.ack {
            self.command(reg::NORMAL_MODE).await?;
            delay.delay_ms(MODE_MS).await;
        }
        Ok(Info {
            variant,
            project,
            resolution,
        })
    }

    /// Sleep; only a reset wakes it.
    pub async fn sleep(&mut self) -> Result<(), Error<I::Error>> {
        self.command(reg::SLEEP).await
    }

    /// Read the report and acknowledge it. `None`: no new snapshot (an echoed acknowledgement
    /// or a malformed report): keep the last one.
    pub async fn read(&mut self) -> Result<Option<Touches<MAX_POINTS>>, Error<I::Error>> {
        let mut b = [0u8; REPORT_LEN];
        self.read_regs(reg::REPORT, &mut b).await?;
        if self.ack {
            let [h, l] = reg::REPORT.to_be_bytes();
            self.i2c
                .write(self.addr, &[h, l, ACK])
                .await
                .map_err(Error::I2c)?;
        }
        Ok(decode(&b))
    }
}

/// A report from 0xD000; see [`Cst92xx::read`].
pub fn decode(b: &[u8; REPORT_LEN]) -> Option<Touches<MAX_POINTS>> {
    let mut touches = Touches::RELEASED;
    if b[..7].iter().all(|&x| x == 0) {
        return Some(touches);
    }
    let n = (b[5] & 0x7F) as usize;
    if b[0] == ACK || b[6] != ACK || n > MAX_POINTS {
        return None;
    }
    for i in 0..n {
        let p = &b[if i == 0 { 0 } else { 5 * i + 2 }..];
        if p[0] & 0x0E == 0x06 {
            touches.push(Point {
                id: p[0] >> 4,
                x: (p[1] as u16) << 4 | (p[3] >> 4) as u16,
                y: (p[2] as u16) << 4 | (p[3] & 0x0F) as u16,
            });
        }
    }
    Some(touches)
}

fn le16(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}

//! The touch side of the Solomon SPD2010 display controller, on I2C 0x53: a state machine the
//! host walks from the boot code to point mode, a status word, and packets of up to ten
//! points.
//!
//! From the reference driver (esp-iot-solution `esp_lcd_touch_spd2010.c` L239-500). Every
//! access writes a two-byte address on its own, then reads in a second transaction, with
//! 200 µs after each:
//! - 0x2000, 4 bytes: status. Byte 0: bit 0 a point packet, bit 1 a gesture packet, bit 3
//!   aux; byte 1: bit 6 in the boot code, bit 5 in the CPU, bit 3 running; bytes 2-3 the
//!   packet length, little-endian;
//! - 0x0003: the packet, 4 header bytes then 6 per point: ID, X low, Y low, X high << 4 |
//!   Y high, weight. A first ID up to 0x0A marks points, 0xF6 a gesture;
//! - 0xFC02, 8 bytes: byte 5 0x82 = the packet is done, 0x00 = more, its length in bytes 2-3;
//! - four-byte commands: 0200 0100 clears TINT, 0400 0100 starts the CPU, 5000 0000 point
//!   mode, 4600 0000 starts touch.
//!
//! **Quirks.** After reset the chip is in its boot code with INT low; two reads walk it to
//! point mode ([`Spd2010::read`] does one step per call). A lifted finger comes once with
//! weight 0; it is left out here. The reference driver reports it as a point.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;
pub use touchpoints::{Point, Touches};

pub const ADDR: u8 = 0x53;
pub const MAX_POINTS: usize = 10;
/// RST held low, then the time until the chip answers (esp-iot-solution).
pub const RESET_LOW_MS: u32 = 2;
pub const RESET_READY_MS: u32 = 22;
/// The pause after every transaction.
pub const GAP_US: u32 = 200;
/// The longest packet: header and ten points.
const PACKET: usize = 4 + 6 * MAX_POINTS;
/// Continuation parts read before giving up on a packet.
const MAX_PARTS: usize = 4;

/// Register addresses and commands.
pub mod reg {
    pub const STATUS: [u8; 2] = [0x20, 0x00];
    pub const PACKET: [u8; 2] = [0x00, 0x03];
    pub const PACKET_STATUS: [u8; 2] = [0xFC, 0x02];
    pub const CLEAR_INT: [u8; 4] = [0x02, 0x00, 0x01, 0x00];
    pub const CPU_START: [u8; 4] = [0x04, 0x00, 0x01, 0x00];
    pub const POINT_MODE: [u8; 4] = [0x50, 0x00, 0x00, 0x00];
    pub const TOUCH_START: [u8; 4] = [0x46, 0x00, 0x00, 0x00];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    I2c(E),
    /// A packet length outside 5..=64 or not header plus whole points.
    Packet(u16),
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
pub struct Spd2010<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Spd2010<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self { i2c, addr }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// Write `bytes` (an address, or a command), then the pause.
    pub async fn write(
        &mut self,
        bytes: &[u8],
        d: &mut impl DelayNs,
    ) -> Result<(), Error<I::Error>> {
        self.i2c.write(self.addr, bytes).await.map_err(Error::I2c)?;
        d.delay_us(GAP_US).await;
        Ok(())
    }

    /// Read from `reg`: the address, then the data in a transaction of its own.
    pub async fn read_regs(
        &mut self,
        reg: [u8; 2],
        buf: &mut [u8],
        d: &mut impl DelayNs,
    ) -> Result<(), Error<I::Error>> {
        self.write(&reg, d).await?;
        self.i2c.read(self.addr, buf).await.map_err(Error::I2c)?;
        d.delay_us(GAP_US).await;
        Ok(())
    }

    /// One step, when INT is low (or polled): the next start-up command, or the waiting
    /// packet. `Some` for a point packet (the fingers down), `None` otherwise.
    pub async fn read(
        &mut self,
        d: &mut impl DelayNs,
    ) -> Result<Option<Touches<MAX_POINTS>>, Error<I::Error>> {
        let mut s = [0u8; 4];
        self.read_regs(reg::STATUS, &mut s, d).await?;
        let (points, gesture, aux) = (s[0] & 0x01 != 0, s[0] & 0x02 != 0, s[0] & 0x08 != 0);
        let (boot, cpu, running) = (s[1] & 0x40 != 0, s[1] & 0x20 != 0, s[1] & 0x08 != 0);
        let len = u16::from_le_bytes([s[2], s[3]]);
        if boot {
            self.write(&reg::CLEAR_INT, d).await?;
            self.write(&reg::CPU_START, d).await?;
        } else if cpu {
            self.write(&reg::POINT_MODE, d).await?;
            self.write(&reg::TOUCH_START, d).await?;
            self.write(&reg::CLEAR_INT, d).await?;
        } else if running && len == 0 {
            self.write(&reg::CLEAR_INT, d).await?;
        } else if points || gesture {
            let mut p = [0u8; PACKET];
            let n = packet_len(len)?;
            self.read_regs(reg::PACKET, &mut p[..n], d).await?;
            let touches = (points && p[4] <= 0x0A).then(|| decode(&p[..n]));
            self.finish_packet(d).await?;
            return touches.transpose();
        } else if running && aux {
            self.write(&reg::CLEAR_INT, d).await?;
        }
        Ok(None)
    }

    /// Read the packet status until the packet is done, the rest in between; clear INT.
    async fn finish_packet(&mut self, d: &mut impl DelayNs) -> Result<(), Error<I::Error>> {
        for _ in 0..MAX_PARTS {
            let mut h = [0u8; 8];
            self.read_regs(reg::PACKET_STATUS, &mut h, d).await?;
            match h[5] {
                0x82 => return self.write(&reg::CLEAR_INT, d).await,
                0x00 => {
                    let mut rest = [0u8; PACKET];
                    let n = packet_len(u16::from_le_bytes([h[2], h[3]]))?;
                    self.read_regs(reg::PACKET, &mut rest[..n], d).await?;
                }
                _ => return Ok(()),
            }
        }
        Ok(())
    }
}

fn packet_len<E>(len: u16) -> Result<usize, Error<E>> {
    if (5..=PACKET as u16).contains(&len) {
        Ok(len as usize)
    } else {
        Err(Error::Packet(len))
    }
}

/// A point packet: the points with a weight (a lifted finger has none).
pub fn decode<E>(p: &[u8]) -> Result<Touches<MAX_POINTS>, Error<E>> {
    if !(p.len() - 4).is_multiple_of(6) {
        return Err(Error::Packet(p.len() as u16));
    }
    let mut touches = Touches::RELEASED;
    for r in p[4..].as_chunks::<6>().0 {
        if r[4] != 0 {
            touches.push(Point {
                id: r[0],
                x: ((r[3] as u16 & 0xF0) << 4) | r[1] as u16,
                y: ((r[3] as u16 & 0x0F) << 8) | r[2] as u16,
            });
        }
    }
    Ok(touches)
}

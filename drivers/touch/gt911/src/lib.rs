//! Goodix GT911 and GT1151 touch controllers: I2C at 0x5D or 0x14, 16-bit big-endian register
//! addresses.
//!
//! From the reference drivers (esp-bsp `esp_lcd_touch_gt911` / `_gt1151`, linux `goodix.c`,
//! SensorLib `TouchDrvGT911`):
//! - the report at 0x814E: bit 7 buffer ready, bit 4 have key, bits 3:0 the number of points;
//!   8-byte points from 0x814F (track id, X, Y, size, little-endian). The host writes 0 to
//!   0x814E once it has read them, or no new report comes. The GT1151 ends the report with two
//!   bytes that make the sum of status, points and footer zero.
//! - touch keys: a report with "have key" carries no points; the keys' values are at 0x8093.
//! - product ID at 0x8140 (ASCII, "911" or "1151").
//! - the configuration: GT911 186 bytes from 0x8047, an 8-bit two's-complement checksum over the
//!   first 184 and "config fresh" last; GT1151 240 bytes from 0x8050, a 16-bit big-endian
//!   checksum at offset 237 as linux checks it, "config fresh" last. Offsets 1..4 hold the X
//!   and Y output maximum, 5 the number of points, 6 the INT trigger.
//!
//! **Address strap.** The chip latches its address from INT when reset ends: low gives 0x5D,
//! high 0x14 ([`reset_select_address`]). INT is an output during reset and an input after.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal::digital::OutputPin;
use embedded_hal::i2c::Operation;
use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;
pub use touchpoints::{Point, Touches};

/// The address with INT low at the end of reset.
pub const ADDR: u8 = 0x5D;
/// The address with INT high at the end of reset.
pub const ADDR_BACKUP: u8 = 0x14;
/// The most points a report holds (GT1151; the GT911 has 5).
pub const MAX_POINTS: usize = 10;

/// Register addresses.
pub mod reg {
    pub const COMMAND: u16 = 0x8040;
    pub const KEYS: u16 = 0x8093;
    pub const PRODUCT_ID: u16 = 0x8140;
    pub const STATUS: u16 = 0x814E;
    pub const POINTS: u16 = 0x814F;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Gt911,
    Gt1151,
}

impl Variant {
    /// Where the configuration starts and how long it is, "config fresh" included.
    pub const fn config(self) -> (u16, usize) {
        match self {
            Self::Gt911 => (0x8047, 186),
            Self::Gt1151 => (0x8050, 240),
        }
    }
    pub const fn max_points(self) -> usize {
        match self {
            Self::Gt911 => 5,
            Self::Gt1151 => 10,
        }
    }
}

/// What [`Gt911::probe`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Info {
    /// ASCII, zero-padded: "911\0", "1151".
    pub product_id: [u8; 4],
    pub config_version: u8,
    /// The configured output range: points come in `0..x_max` × `0..y_max`.
    pub x_max: u16,
    pub y_max: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    I2c(E),
    /// The product ID is not ASCII digits (nothing at this address, or still in reset).
    WrongChip([u8; 4]),
    /// A GT1151 report whose bytes do not sum to zero.
    Checksum,
    /// A configuration buffer of the wrong length for the variant.
    ConfigLength,
}

/// Reset the chip and strap its address through INT (linux `goodix_reset`, esp-bsp): both low,
/// INT to the address level, release reset, then INT low for 50 ms. Make INT an input
/// afterwards.
pub async fn reset_select_address<R: OutputPin, N: OutputPin<Error = R::Error>>(
    rst: &mut R,
    int: &mut N,
    addr: u8,
    delay: &mut impl DelayNs,
) -> Result<(), R::Error> {
    int.set_low()?;
    rst.set_low()?;
    delay.delay_ms(10).await;
    if addr == ADDR_BACKUP {
        int.set_high()?;
    }
    delay.delay_ms(1).await;
    rst.set_high()?;
    delay.delay_ms(6).await;
    int.set_low()?;
    delay.delay_ms(50).await;
    Ok(())
}

/// Make `cfg` (the whole block, "config fresh" included) acceptable to the chip: its checksum,
/// and "config fresh" set. False when the length is not the variant's, or (GT1151) no checksum
/// satisfies linux's check, whose sum includes the checksum's own high byte.
pub fn seal_config(variant: Variant, cfg: &mut [u8]) -> bool {
    let (_, len) = variant.config();
    if cfg.len() != len {
        return false;
    }
    cfg[len - 1] = 1;
    match variant {
        Variant::Gt911 => {
            let sum = cfg[..len - 2].iter().fold(0u8, |a, &b| a.wrapping_add(b));
            cfg[len - 2] = sum.wrapping_neg();
            true
        }
        Variant::Gt1151 => {
            for h in 0..=255u8 {
                cfg[len - 3] = h;
                let c = checksum16(cfg);
                if (c >> 8) as u8 == h {
                    cfg[len - 2] = c as u8;
                    return true;
                }
            }
            false
        }
    }
}

/// linux `goodix_check_cfg_16`: big-endian words over the first `len - 3` bytes, rounded up to
/// a whole word, negated.
fn checksum16(cfg: &[u8]) -> u16 {
    let raw = cfg.len() - 3;
    (0..raw)
        .step_by(2)
        .fold(0u16, |a, i| {
            a.wrapping_add(u16::from_be_bytes([cfg[i], cfg[i + 1]]))
        })
        .wrapping_neg()
}

/// The controller on its I2C bus.
pub struct Gt911<I> {
    i2c: I,
    addr: u8,
    variant: Variant,
}

impl<I: I2c> Gt911<I> {
    pub const fn new(i2c: I, addr: u8, variant: Variant) -> Self {
        Self { i2c, addr, variant }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    /// Write `data` to consecutive registers from `reg`, in one transaction.
    pub async fn write(&mut self, reg: u16, data: &[u8]) -> Result<(), Error<I::Error>> {
        self.i2c
            .transaction(
                self.addr,
                &mut [Operation::Write(&reg.to_be_bytes()), Operation::Write(data)],
            )
            .await
            .map_err(Error::I2c)
    }

    /// Read consecutive registers from `reg`.
    pub async fn read_regs(&mut self, reg: u16, buf: &mut [u8]) -> Result<(), Error<I::Error>> {
        self.i2c
            .write_read(self.addr, &reg.to_be_bytes(), buf)
            .await
            .map_err(Error::I2c)
    }

    /// The product ID and the configured output range.
    pub async fn probe(&mut self) -> Result<Info, Error<I::Error>> {
        let mut id = [0u8; 4];
        self.read_regs(reg::PRODUCT_ID, &mut id).await?;
        let digits = id.iter().take_while(|&&b| b != 0).count();
        if digits < 3 || !id[..digits].iter().all(u8::is_ascii_digit) {
            return Err(Error::WrongChip(id));
        }
        let mut c = [0u8; 5];
        self.read_regs(self.variant.config().0, &mut c).await?;
        Ok(Info {
            product_id: id,
            config_version: c[0],
            x_max: u16::from_le_bytes([c[1], c[2]]),
            y_max: u16::from_le_bytes([c[3], c[4]]),
        })
    }

    /// The whole configuration block into `cfg` (186 bytes on the GT911, 240 on the GT1151).
    pub async fn read_config(&mut self, cfg: &mut [u8]) -> Result<(), Error<I::Error>> {
        let (base, len) = self.variant.config();
        if cfg.len() != len {
            return Err(Error::ConfigLength);
        }
        self.read_regs(base, cfg).await
    }

    /// Seal `cfg` ([`seal_config`]) and write it: the chip takes it when "config fresh" arrives.
    /// A module's factory configuration is usually right; this is for one that is not.
    pub async fn write_config(&mut self, cfg: &mut [u8]) -> Result<(), Error<I::Error>> {
        if !seal_config(self.variant, cfg) {
            return Err(Error::ConfigLength);
        }
        self.write(self.variant.config().0, cfg).await
    }

    /// The next report, up to `N` points in the chip's coordinates; `None` while the chip has
    /// nothing new. A report is acknowledged (0x814E = 0) once read.
    pub async fn read<const N: usize>(&mut self) -> Result<Option<Touches<N>>, Error<I::Error>> {
        let mut status = [0u8; 1];
        self.read_regs(reg::STATUS, &mut status).await?;
        let s = status[0];
        if s & 0x80 == 0 {
            return Ok(None);
        }
        let mut t = Touches::RELEASED;
        if s & 0x10 != 0 {
            let mut k = [0u8; 4];
            self.read_regs(reg::KEYS, &mut k).await?;
            self.write(reg::STATUS, &[0]).await?;
            t.keys = k
                .iter()
                .enumerate()
                .fold(0, |a, (i, &v)| a | ((v != 0) as u8) << i);
            return Ok(Some(t));
        }
        let mut n = (s & 0x0F) as usize;
        if n > self.variant.max_points() {
            n = 0;
        }
        let mut buf = [0u8; 1 + 8 * MAX_POINTS + 2];
        let len = match self.variant {
            Variant::Gt911 => 8 * n,
            Variant::Gt1151 => 8 * n + 2,
        };
        if len > 0 {
            self.read_regs(reg::POINTS, &mut buf[1..1 + len]).await?;
        }
        self.write(reg::STATUS, &[0]).await?;
        if self.variant == Variant::Gt1151 {
            buf[0] = s;
            if buf[..1 + len].iter().fold(0u8, |a, &b| a.wrapping_add(b)) != 0 {
                return Err(Error::Checksum);
            }
        }
        for p in buf[1..1 + 8 * n].chunks_exact(8) {
            t.push(Point {
                id: p[0] & 0x0F,
                x: u16::from_le_bytes([p[1], p[2]]),
                y: u16::from_le_bytes([p[3], p[4]]),
            });
        }
        Ok(Some(t))
    }
}

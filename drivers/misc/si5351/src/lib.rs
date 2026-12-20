//! Skyworks (Silicon Labs) Si5351: a clock generator on I2C (0x60). A crystal (25 or 27 MHz)
//! drives two PLLs (VCO 600..900 MHz), each output divides a VCO by a multisynth (8..2048)
//! and an R divider. From Skyworks' AN619 (register map) and xiaozhi's Echo Pyramid board:
//!
//! * 3: output enables, a set bit disables the output. 16..23: CLKn control: bit 7 power
//!   down, 6 integer multisynth, 5 source PLLB (else PLLA), 3..2 source (11 = multisynth),
//!   1..0 drive (11 = 8 mA).
//! * 26..33 PLLA's feedback multisynth, 42 + 8n.. multisynth n: eight bytes of (P1, P2, P3),
//!   for a + b/c: P1 = 128a + ⌊128b/c⌋ − 512, P2 = 128b − c⌊128b/c⌋, P3 = c ([`params`]).
//! * 177: PLL reset (bit 5 PLLA). 183: the crystal's load in bits 7..6 (01 6 pF, 10 8 pF,
//!   11 10 pF); bits 5..0 must be written 010010b.
//!
//! [`Si5351::set_mclk`]: MCLK = 256 fs from an even integer multisynth, with the VCO at
//! 884.736 MHz for rates of the 8 kHz family (as xiaozhi) and 858.0096 MHz for the 11.025 kHz
//! family (xiaozhi's 903.168 MHz is above the VCO's range).
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::delay::DelayNs;
use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    /// Output enables: 1 = disabled.
    pub const OUTPUT_DISABLE: u8 = 3;
    /// CLK0's control; CLKn is the n-th after it.
    pub const CLK0_CTRL: u8 = 16;
    pub const PLLA: u8 = 26;
    /// Multisynth 0's parameters; multisynth n is 8n further.
    pub const MS0: u8 = 42;
    pub const PLL_RESET: u8 = 177;
    pub const XTAL_LOAD: u8 = 183;
}

/// The VCO for the 8 kHz family: 256 × 24 kHz × 144.
pub const VCO_8K: u32 = 884_736_000;
/// The VCO for the 11.025 kHz family: 256 × 44.1 kHz × 76.
pub const VCO_11K: u32 = 858_009_600;

/// CLKn control: on, integer multisynth from PLLA, 8 mA.
const CLK_ON_PLLA: u8 = 0x4F;
const CLK_OFF: u8 = 0x80;
const PLLA_RESET: u8 = 0x20;

/// The crystal's load capacitance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Load {
    Pf6 = 1,
    Pf8 = 2,
    Pf10 = 3,
}

/// A rate this driver has no plan for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error<E> {
    Bus(E),
    Rate(u32),
}

impl<E> From<E> for Error<E> {
    fn from(e: E) -> Self {
        Error::Bus(e)
    }
}

/// The eight parameter bytes of a multisynth dividing by `a + b/c` (c ≤ 1 048 575).
pub const fn params(a: u32, b: u32, c: u32) -> [u8; 8] {
    let f = 128 * b / c;
    let p1 = 128 * a + f - 512;
    let p2 = 128 * b - c * f;
    let p3 = c;
    [
        (p3 >> 8) as u8,
        p3 as u8,
        (p1 >> 16) as u8 & 0x03,
        (p1 >> 8) as u8,
        p1 as u8,
        ((p3 >> 12) as u8 & 0xF0) | ((p2 >> 16) as u8 & 0x0F),
        (p2 >> 8) as u8,
        p2 as u8,
    ]
}

const fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// `vco / xtal` as `(a, b, c)`, exact where the reduced fraction fits in 20 bits, else to a
/// millionth.
pub const fn ratio(vco: u32, xtal: u32) -> (u32, u32, u32) {
    let a = vco / xtal;
    let rest = vco % xtal;
    let g = gcd(rest, xtal);
    let (b, c) = if rest == 0 {
        (0, 1)
    } else if xtal / g <= 0xF_FFFF {
        (rest / g, xtal / g)
    } else {
        ((rest as u64 * 1_000_000 / xtal as u64) as u32, 1_000_000)
    };
    (a, b, c)
}

/// The VCO and the even integer divider for MCLK = 256 × `rate_hz`.
pub const fn mclk_plan(rate_hz: u32) -> Option<(u32, u32)> {
    let vco = if rate_hz.is_multiple_of(8_000) {
        VCO_8K
    } else if rate_hz.is_multiple_of(11_025) {
        VCO_11K
    } else {
        return None;
    };
    let mclk = 256 * rate_hz;
    let div = vco / mclk;
    if !vco.is_multiple_of(mclk) || !div.is_multiple_of(2) || div < 8 || div > 2048 {
        return None;
    }
    Some((vco, div))
}

/// The chip on its I2C bus, with its crystal's frequency.
pub struct Si5351<I> {
    i2c: I,
    addr: u8,
    xtal_hz: u32,
}

impl<I: I2c> Si5351<I> {
    pub const fn new(i2c: I, addr: u8, xtal_hz: u32) -> Self {
        Self { i2c, addr, xtal_hz }
    }

    pub fn release(self) -> I {
        self.i2c
    }

    pub async fn write(&mut self, reg: u8, v: u8) -> Result<(), I::Error> {
        self.i2c.write(self.addr, &[reg, v]).await
    }

    /// Eight bytes from `reg` on, in one transfer.
    async fn write8(&mut self, reg: u8, v: [u8; 8]) -> Result<(), I::Error> {
        let mut b = [reg, 0, 0, 0, 0, 0, 0, 0, 0];
        b[1..].copy_from_slice(&v);
        self.i2c.write(self.addr, &b).await
    }

    pub async fn read(&mut self, reg: u8) -> Result<u8, I::Error> {
        let mut b = [0u8];
        self.i2c.write_read(self.addr, &[reg], &mut b).await?;
        Ok(b[0])
    }

    /// Every output off and powered down (CLK0..2), the crystal's load set.
    pub async fn init(&mut self, load: Load) -> Result<(), I::Error> {
        self.write(reg::OUTPUT_DISABLE, 0xFF).await?;
        for n in 0..3 {
            self.write(reg::CLK0_CTRL + n, CLK_OFF).await?;
        }
        self.write(reg::XTAL_LOAD, (load as u8) << 6 | 0b01_0010)
            .await
    }

    /// MCLK = 256 × `rate_hz` on output `clk` (0..=2) from PLLA, the only output enabled.
    /// Waits 10 ms after the PLL's reset (xiaozhi's timing) before enabling it. Returns the
    /// MCLK frequency.
    pub async fn set_mclk<D: DelayNs>(
        &mut self,
        clk: u8,
        rate_hz: u32,
        delay: &mut D,
    ) -> Result<u32, Error<I::Error>> {
        debug_assert!(clk < 3);
        let (vco, div) = mclk_plan(rate_hz).ok_or(Error::Rate(rate_hz))?;
        let (a, b, c) = ratio(vco, self.xtal_hz);
        self.write(reg::OUTPUT_DISABLE, 0xFF).await?;
        self.write8(reg::PLLA, params(a, b, c)).await?;
        self.write8(reg::MS0 + 8 * clk, params(div, 0, 1)).await?;
        self.write(reg::CLK0_CTRL + clk, CLK_ON_PLLA).await?;
        self.write(reg::PLL_RESET, PLLA_RESET).await?;
        delay.delay_ms(10).await;
        self.write(reg::OUTPUT_DISABLE, !(1 << clk)).await?;
        Ok(vco / div)
    }
}

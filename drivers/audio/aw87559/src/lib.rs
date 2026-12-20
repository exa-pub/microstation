//! Awinic AW87559: a mono class-K speaker amplifier with a boost converter; its input is analog
//! (after a codec's DAC), its settings on I2C. From the datasheet (V1.4) and xiaozhi's Echo
//! Pyramid board, the only driver there is:
//!
//! * 0x00 ID reads 5Ah.
//! * 0x01 SYSCTRL: bit 6 EN_SW (the chip), bit 4 EN_BOOST, bit 3 EN_PA, bit 2 RCV_MODE
//!   (receiver), bit 5 reserved (set); power-on 38h, the chip off.
//! * 0x06 PAGR: the gain in bits 4..0, 1.5 dB a step; 08h..12h (12..27 dB) in speaker mode,
//!   power-on 10h (24 dB).
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    pub const ID: u8 = 0x00;
    pub const SYSCTRL: u8 = 0x01;
    pub const PAGR: u8 = 0x06;
}

/// What register 0x00 reads.
pub const CHIP_ID: u8 = 0x5A;

const EN_SW: u8 = 1 << 6;
const EN_BOOST: u8 = 1 << 4;
const EN_PA: u8 = 1 << 3;
const ON: u8 = EN_SW | EN_BOOST | EN_PA;

/// The PAGR code for a gain of `half_db` × 0.5 dB, rounded down to a 1.5 dB step and kept in
/// the speaker-mode range 12..=27 dB.
pub const fn gain_code(half_db: u8) -> u8 {
    let c = half_db / 3;
    if c < 0x08 {
        0x08
    } else if c > 0x12 {
        0x12
    } else {
        c
    }
}

/// A failed [`Aw87559::modify`]: the read (nothing was written) or the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyError<E> {
    Read(E),
    Write(E),
}

/// The chip on its I2C bus.
pub struct Aw87559<I> {
    i2c: I,
    addr: u8,
}

impl<I: I2c> Aw87559<I> {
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

    /// Register 0x00: [`CHIP_ID`].
    pub async fn chip_id(&mut self) -> Result<u8, I::Error> {
        self.read(reg::ID).await
    }

    /// Set the gain ([`gain_code`]), then switch the chip, its boost and its amplifier on.
    pub async fn init(&mut self, half_db: u8) -> Result<(), ModifyError<I::Error>> {
        self.set_gain_half_db(half_db).await?;
        self.set_enabled(true).await
    }

    pub async fn set_gain_half_db(&mut self, half_db: u8) -> Result<(), ModifyError<I::Error>> {
        self.modify(reg::PAGR, 0x1F, gain_code(half_db)).await
    }

    /// The chip, its boost and its amplifier on (speaker mode), or the chip off.
    pub async fn set_enabled(&mut self, on: bool) -> Result<(), ModifyError<I::Error>> {
        if on {
            self.modify(reg::SYSCTRL, ON | (1 << 2), ON).await
        } else {
            self.modify(reg::SYSCTRL, EN_SW | EN_PA, 0).await
        }
    }
}

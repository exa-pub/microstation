//! AXP2101: a power-management IC on I2C (five DC-DC converters, eleven LDOs, a charger, ADCs,
//! a fuel gauge and the power key). Waveshare's TG28 is driven the same way (xiaozhi and
//! Waveshare's demos use their AXP2101 code for it; its own register map is not published).
//!
//! Register facts used here (datasheet v1.4, XPowersLib, M5Unified):
//!
//! * 0x80 switches DCDC1..5 (bits 0..4); 0x90 ALDO1..4, BLDO1..2, CPUSLDO, DLDO1 (bits 0..7);
//!   0x91 bit 0 DLDO2. A board may run its own processor from a DC-DC (DCDC1 on the M5Stack
//!   Core2 v1.1 and the Waveshare boards): [`Axp2101::with_keep_on`] names the bits of 0x80 that
//!   every change keeps set, so that a misread register can never switch the processor off.
//! * Voltages: 0x82..0x86 (DCDC1..5), 0x92..0x9A (ALDO1..DLDO2), in the low bits; DCDC2..4 keep
//!   their bit 7 (DVM) when the voltage changes. Steps per rail in [`Rail::code`].
//! * 0x00 bit 5 VBUS good, bit 3 battery present; 0x01 bits 6..5 current direction (01 = charging).
//! * 0x18 bit 1 charger on, bit 3 fuel gauge on; 0x30 bit 0 the battery-voltage ADC on.
//! * 0x34/0x35: battery voltage, 14 bits in mV (high 6 bits first); 0xA4: the gauge's percent.
//! * 0x49 bit 3 power key short press, bit 2 long press (enabled in 0x41); write 1 to clear.
//! * 0x10 bit 0 switches everything off.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    /// Status 1: VBUS good (bit 5), battery present (bit 3).
    pub const STATUS_1: u8 = 0x00;
    /// Status 2: current direction (bits 6..5), charge phase (bits 2..0).
    pub const STATUS_2: u8 = 0x01;
    /// Chip ID ([`super::CHIP_ID`]).
    pub const CHIP_ID: u8 = 0x03;
    /// Common configuration; bit 0 powers off.
    pub const COMMON: u8 = 0x10;
    /// Charger (bit 1), button-cell charger (bit 2), fuel gauge (bit 3) enables.
    pub const CHARGE_GAUGE: u8 = 0x18;
    /// Power key timing: IRQ (bits 5..4), off (bits 3..2), on (bits 1..0).
    pub const PEK: u8 = 0x27;
    /// ADC enables: battery voltage (bit 0), TS, VBUS, VSYS, die temperature.
    pub const ADC_EN: u8 = 0x30;
    /// Battery voltage, high 6 bits (low 8 bits in the next register).
    pub const BAT_V: u8 = 0x34;
    /// Interrupt enable 2 (power key: bits 3, 2).
    pub const IRQ_EN_2: u8 = 0x41;
    /// Interrupt status 2 (power key: bits 3, 2); write 1 to clear.
    pub const IRQ_STATUS_2: u8 = 0x49;
    /// Constant charge current.
    pub const CHARGE_I: u8 = 0x62;
    /// Charge target voltage.
    pub const CHARGE_V: u8 = 0x64;
    /// Battery detection enable (bit 0).
    pub const BAT_DETECT: u8 = 0x68;
    /// DCDC1..5 enables (bits 0..4).
    pub const DCDC_EN: u8 = 0x80;
    /// ALDO1..4, BLDO1..2, CPUSLDO, DLDO1 enables (bits 0..7).
    pub const LDO_EN_0: u8 = 0x90;
    /// DLDO2 enable (bit 0).
    pub const LDO_EN_1: u8 = 0x91;
    /// The fuel gauge's state of charge, percent.
    pub const BAT_PERCENT: u8 = 0xA4;
}

/// What register 0x03 reads on an AXP2101.
pub const CHIP_ID: u8 = 0x4A;

/// A failed [`Axp2101::modify`]: the read (nothing was written) or the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyError<E> {
    Read(E),
    Write(E),
}

/// An output: a DC-DC converter or an LDO.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rail {
    Dcdc1,
    Dcdc2,
    Dcdc3,
    Dcdc4,
    Dcdc5,
    Aldo1,
    Aldo2,
    Aldo3,
    Aldo4,
    Bldo1,
    Bldo2,
    Cpusldo,
    Dldo1,
    Dldo2,
}

/// Voltage ranges of a rail: (first mV, last mV, step mV), codes counting on across them.
type Ranges = &'static [(u16, u16, u16)];

impl Rail {
    /// Its enable: (register, bit).
    pub const fn enable(self) -> (u8, u8) {
        let i = self as u8;
        match self {
            Rail::Dcdc1 | Rail::Dcdc2 | Rail::Dcdc3 | Rail::Dcdc4 | Rail::Dcdc5 => {
                (reg::DCDC_EN, 1 << i)
            }
            Rail::Dldo2 => (reg::LDO_EN_1, 0x01),
            _ => (reg::LDO_EN_0, 1 << (i - Rail::Aldo1 as u8)),
        }
    }

    /// Its voltage: (register, the bits of the code).
    pub const fn voltage(self) -> (u8, u8) {
        let i = self as u8;
        match self {
            Rail::Dcdc1 | Rail::Dcdc5 => (0x82 + i, 0x1f),
            Rail::Dcdc2 | Rail::Dcdc3 | Rail::Dcdc4 => (0x82 + i, 0x7f),
            _ => (0x92 + i - Rail::Aldo1 as u8, 0x1f),
        }
    }

    const fn ranges(self) -> Ranges {
        match self {
            Rail::Dcdc1 => &[(1500, 3400, 100)],
            Rail::Dcdc2 => &[(500, 1200, 10), (1220, 1540, 20)],
            Rail::Dcdc3 => &[(500, 1200, 10), (1220, 1540, 20), (1600, 3400, 100)],
            Rail::Dcdc4 => &[(500, 1200, 10), (1220, 1840, 20)],
            Rail::Dcdc5 => &[(1400, 3700, 100)],
            Rail::Aldo1 | Rail::Aldo2 | Rail::Aldo3 | Rail::Aldo4 | Rail::Bldo1 | Rail::Bldo2 => {
                &[(500, 3500, 100)]
            }
            Rail::Dldo1 => &[(500, 3400, 100)],
            Rail::Cpusldo | Rail::Dldo2 => &[(500, 1400, 50)],
        }
    }

    /// The voltage code for `mv`: rounded down to a step, clamped to the rail's range.
    pub const fn code(self, mv: u16) -> u8 {
        let ranges = self.ranges();
        let mut code = 0u16;
        let mut i = 0;
        while i < ranges.len() {
            let (lo, hi, step) = ranges[i];
            if mv < lo {
                // below the range (or in a gap): the last code below it
                return code.saturating_sub(if i == 0 { 0 } else { 1 }) as u8;
            }
            if mv <= hi {
                return (code + (mv - lo) / step) as u8;
            }
            code += (hi - lo) / step + 1;
            i += 1;
        }
        (code - 1) as u8
    }
}

/// Which power sources are present, and whether the battery is charging.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerStatus {
    pub vbus: bool,
    pub battery: bool,
    pub charging: bool,
}

/// Power-key presses since the last [`Axp2101::take_key_presses`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyPresses {
    pub short: bool,
    pub long: bool,
}

const KEY_SHORT: u8 = 0x08;
const KEY_LONG: u8 = 0x04;

/// The chip on its I2C bus.
pub struct Axp2101<I> {
    i2c: I,
    addr: u8,
    keep_on: u8,
}

impl<I: I2c> Axp2101<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self {
            i2c,
            addr,
            keep_on: 0,
        }
    }

    /// Bits of register 0x80 (DCDC enables) that [`Self::modify`] always sets.
    pub const fn with_keep_on(mut self, mask: u8) -> Self {
        self.keep_on = mask;
        self
    }

    pub fn release(self) -> I {
        self.i2c
    }

    pub async fn write(&mut self, reg: u8, v: u8) -> Result<(), I::Error> {
        self.i2c.write(self.addr, &[reg, v]).await
    }

    pub async fn read(&mut self, reg: u8, buf: &mut [u8]) -> Result<(), I::Error> {
        self.i2c.write_read(self.addr, &[reg], buf).await
    }

    /// Change bits of a register: `(old & !clear) | set`, plus the keep-on bits in 0x80.
    /// The read is tried twice; when both fail nothing is written, as a value taken for the
    /// register would set every other bit too.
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
        let mut v = (b[0] & !clear) | set;
        if reg == reg::DCDC_EN {
            v |= self.keep_on;
        }
        self.write(reg, v).await.map_err(ModifyError::Write)
    }

    /// Register 0x03: [`CHIP_ID`] on an AXP2101.
    pub async fn chip_id(&mut self) -> Result<u8, I::Error> {
        let mut b = [0u8];
        self.read(reg::CHIP_ID, &mut b).await?;
        Ok(b[0])
    }

    pub async fn set_rail(&mut self, rail: Rail, on: bool) -> Result<(), ModifyError<I::Error>> {
        let (reg, bit) = rail.enable();
        self.modify(reg, bit, if on { bit } else { 0 }).await
    }

    /// Set a rail's voltage ([`Rail::code`]); the other bits of its register are kept.
    pub async fn set_rail_mv(&mut self, rail: Rail, mv: u16) -> Result<(), ModifyError<I::Error>> {
        let (reg, mask) = rail.voltage();
        self.modify(reg, mask, rail.code(mv)).await
    }

    /// One read of 0x00 and 0x01.
    pub async fn power_status(&mut self) -> Result<PowerStatus, I::Error> {
        let mut b = [0u8; 2];
        self.read(reg::STATUS_1, &mut b).await?;
        Ok(PowerStatus {
            vbus: b[0] & 0x20 != 0,
            battery: b[0] & 0x08 != 0,
            charging: (b[1] >> 5) & 0x03 == 0x01,
        })
    }

    /// The battery voltage in millivolts (one read of 0x34 and 0x35; the ADC on in 0x30).
    pub async fn battery_mv(&mut self) -> Result<u16, I::Error> {
        let mut b = [0u8; 2];
        self.read(reg::BAT_V, &mut b).await?;
        Ok((((b[0] & 0x3f) as u16) << 8) | b[1] as u16)
    }

    /// The fuel gauge's state of charge, 0..=100 (the gauge on in 0x18).
    pub async fn battery_percent(&mut self) -> Result<u8, I::Error> {
        let mut b = [0u8];
        self.read(reg::BAT_PERCENT, &mut b).await?;
        Ok(b[0].min(100))
    }

    /// The power key's presses since the last call; the flags read are cleared.
    pub async fn take_key_presses(&mut self) -> Result<KeyPresses, I::Error> {
        let mut b = [0u8];
        self.read(reg::IRQ_STATUS_2, &mut b).await?;
        let flags = b[0] & (KEY_SHORT | KEY_LONG);
        if flags != 0 {
            self.write(reg::IRQ_STATUS_2, flags).await?;
        }
        Ok(KeyPresses {
            short: flags & KEY_SHORT != 0,
            long: flags & KEY_LONG != 0,
        })
    }

    /// Switch the charger on or off (0x18 bit 1).
    pub async fn set_charging(&mut self, on: bool) -> Result<(), ModifyError<I::Error>> {
        self.modify(reg::CHARGE_GAUGE, 0x02, if on { 0x02 } else { 0 })
            .await
    }

    /// Switch every output off; the power key or VBUS brings the board back.
    pub async fn power_off(&mut self) -> Result<(), ModifyError<I::Error>> {
        self.modify(reg::COMMON, 0, 0x01).await
    }
}

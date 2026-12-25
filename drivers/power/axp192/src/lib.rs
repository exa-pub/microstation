//! AXP192: a power-management IC on I2C (four regulators, the EXTEN switch, five GPIOs, a
//! charger and ADCs).
//!
//! Register facts used here:
//!
//! * 0x12 switches the outputs ([`Output`]). A board may run its own processor from one of
//!   them (on the M5Stack Core2, DCDC1): [`Axp192::with_keep_on`] names the bits that every
//!   change of 0x12 keeps set, so that a misread register can never switch the processor off.
//! * DCDC voltages are `(mV - 700) / 25` in 0x26 (DCDC1), 0x23 (DCDC2), 0x27 (DCDC3).
//! * 0x94 holds the output level of GPIO0..2 (bits 0..2), 0x96 that of GPIO3..4 (bits 0..1);
//!   0x9A is the PWM1 duty (GPIO1).
//! * 0x00 bit 7 ACIN present, bit 5 VBUS present; 0x01 bit 5 a battery is connected.
//! * 0x78/0x79: battery voltage, 12 bits (8 high, then 4 low), 1.1 mV per step.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    /// Input power status (ACIN, VBUS).
    pub const POWER_STATUS: u8 = 0x00;
    /// Charge status (battery present).
    pub const CHARGE_STATUS: u8 = 0x01;
    /// Chip ID ([`super::CHIP_ID`]).
    pub const CHIP_ID: u8 = 0x03;
    /// Output switches (DCDC1..3, LDO2, LDO3, EXTEN).
    pub const OUTPUT_CTRL: u8 = 0x12;
    /// DCDC2 voltage.
    pub const DCDC2_V: u8 = 0x23;
    /// DCDC1 voltage.
    pub const DCDC1_V: u8 = 0x26;
    /// DCDC3 voltage.
    pub const DCDC3_V: u8 = 0x27;
    /// LDO2 (high nibble) and LDO3 (low nibble) voltages.
    pub const LDO23_V: u8 = 0x28;
    /// VBUS-IPSOUT path.
    pub const VBUS_IPSOUT: u8 = 0x30;
    /// VOFF shutdown voltage.
    pub const VOFF: u8 = 0x31;
    /// Charge control 1.
    pub const CHARGE_1: u8 = 0x33;
    /// Backup battery charge.
    pub const BACKUP_CHARGE: u8 = 0x35;
    /// Power key timing.
    pub const PEK: u8 = 0x36;
    /// Battery voltage, high 8 bits (low 4 bits in the next register).
    pub const BAT_V: u8 = 0x78;
    /// ADC enable 1.
    pub const ADC_EN_1: u8 = 0x82;
    /// GPIO0 function.
    pub const GPIO0_CTRL: u8 = 0x90;
    /// GPIO0 LDO-mode voltage.
    pub const GPIO0_LDO_V: u8 = 0x91;
    /// GPIO1 function.
    pub const GPIO1_CTRL: u8 = 0x92;
    /// GPIO2 function.
    pub const GPIO2_CTRL: u8 = 0x93;
    /// GPIO0..2 signal levels.
    pub const GPIO012_LEVEL: u8 = 0x94;
    /// GPIO3/4 function.
    pub const GPIO34_CTRL: u8 = 0x95;
    /// GPIO3/4 signal levels.
    pub const GPIO34_LEVEL: u8 = 0x96;
    /// PWM1 duty cycle.
    pub const PWM1_DUTY: u8 = 0x9A;
}

/// What register 0x03 reads on an AXP192 (not in its datasheet: M5Unified tells it by this from
/// the AXP2101, which answers at the same address).
pub const CHIP_ID: u8 = 0x03;

/// A failed [`Axp192::modify`]: the read (nothing was written) or the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyError<E> {
    Read(E),
    Write(E),
}

/// A DC-DC converter, for its voltage register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dcdc {
    Dcdc1,
    Dcdc2,
    Dcdc3,
}

impl Dcdc {
    pub const fn reg(self) -> u8 {
        match self {
            Dcdc::Dcdc1 => reg::DCDC1_V,
            Dcdc::Dcdc2 => reg::DCDC2_V,
            Dcdc::Dcdc3 => reg::DCDC3_V,
        }
    }
}

/// The voltage code of a DC-DC converter: 700 mV plus 25 mV per step (`mv` from 700).
pub const fn dcdc_code(mv: u16) -> u8 {
    (mv.saturating_sub(700) / 25) as u8
}

/// The output switches, as their bits in register 0x12.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Output {
    Dcdc1 = 0x01,
    Dcdc3 = 0x02,
    Ldo2 = 0x04,
    Ldo3 = 0x08,
    Dcdc2 = 0x10,
    Exten = 0x40,
}

/// Which power sources are present.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerStatus {
    pub acin: bool,
    pub vbus: bool,
    pub battery: bool,
}

/// The chip on its I2C bus.
pub struct Axp192<I> {
    i2c: I,
    addr: u8,
    keep_on: u8,
}

impl<I: I2c> Axp192<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self {
            i2c,
            addr,
            keep_on: 0,
        }
    }

    /// Bits of register 0x12 that [`Self::modify`] always sets.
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

    /// Change bits of a register: `(old & !clear) | set`, plus the keep-on bits in 0x12.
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
        if reg == reg::OUTPUT_CTRL {
            v |= self.keep_on;
        }
        self.write(reg, v).await.map_err(ModifyError::Write)
    }

    pub async fn set_dcdc_mv(&mut self, dcdc: Dcdc, mv: u16) -> Result<(), I::Error> {
        self.write(dcdc.reg(), dcdc_code(mv)).await
    }

    pub async fn set_output(&mut self, out: Output, on: bool) -> Result<(), ModifyError<I::Error>> {
        let bit = out as u8;
        self.modify(reg::OUTPUT_CTRL, bit, if on { bit } else { 0 })
            .await
    }

    /// The output level of GPIO0..4 (as configured for output in 0x90, 0x92, 0x93, 0x95):
    /// GPIO0..2 are bits 0..2 of 0x94, GPIO3 and GPIO4 bits 0 and 1 of 0x96.
    pub async fn set_gpio_level(
        &mut self,
        gpio: u8,
        high: bool,
    ) -> Result<(), ModifyError<I::Error>> {
        debug_assert!(gpio <= 4);
        let (reg, bit) = if gpio <= 2 {
            (reg::GPIO012_LEVEL, 1 << gpio)
        } else {
            (reg::GPIO34_LEVEL, 1 << (gpio - 3))
        };
        self.modify(reg, bit, if high { bit } else { 0 }).await
    }

    pub async fn set_pwm1_duty(&mut self, duty: u8) -> Result<(), I::Error> {
        self.write(reg::PWM1_DUTY, duty).await
    }

    /// One read of 0x00 and 0x01.
    pub async fn power_status(&mut self) -> Result<PowerStatus, I::Error> {
        let mut b = [0u8; 2];
        self.read(reg::POWER_STATUS, &mut b).await?;
        Ok(PowerStatus {
            acin: b[0] & 0x80 != 0,
            vbus: b[0] & 0x20 != 0,
            battery: b[1] & 0x20 != 0,
        })
    }

    /// The battery voltage in millivolts (one read of 0x78 and 0x79).
    pub async fn battery_mv(&mut self) -> Result<u16, I::Error> {
        let mut b = [0u8; 2];
        self.read(reg::BAT_V, &mut b).await?;
        Ok(((((b[0] as u32) << 4) | (b[1] as u32 & 0x0f)) * 11 / 10) as u16)
    }
}

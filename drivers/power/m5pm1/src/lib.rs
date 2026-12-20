//! M5Stack M5PM1: a power-management MCU on I2C (0x6E). From the M5PM1 datasheet (register map)
//! and M5Unified's `M5PM1_Class` (how M5Stack's own code drives it):
//!
//! * 0x00..0x03: device type 50h, model 20h, hardware and firmware revisions.
//! * 0x04 PWR_SRC: bit 0 5VIN, bit 1 5VINOUT, bit 2 battery.
//! * 0x06 PWR_CFG: bit 0 charger, bit 1 3.3 V DC-DC, bit 2 3.3 V LDO, bit 3 5 V boost output,
//!   bit 4 the LED_EN pin (power-on 17h).
//! * 0x09 I2C_CFG: bit 4 400 kHz, bits 3..0 the idle sleep in seconds (0 = never). Asleep, the
//!   chip takes the first transfer to wake and fails it.
//! * 0x0A WDT_CNT: the watchdog in seconds (0 = off). 0x0C SYS_CMD: Ah in bits 7..4, then
//!   01 power off, 10 restart, 11 download mode.
//! * 0x10 GPIO_MODE (1 = output), 0x11 GPIO_OUT, 0x12 GPIO_IN, 0x13 GPIO_DRV (1 = open drain,
//!   power-on 1Fh), 0x16/0x17 GPIO_FUNC (two bits a pin: 00 GPIO); GPIO4..0 in bits 4..0.
//! * 0x22 VBAT, 0x24 VIN, 0x26 5VOUT: 16-bit little-endian millivolts.
//! * 0x42 IRQ status 3: bit 0 single click, bit 1 wake-up, bit 2 double click of the power key;
//!   M5Unified clears flags by writing 0 to them and 1 to the rest.
#![no_std]
#![forbid(unsafe_code)]

use embedded_hal_async::i2c::I2c;

/// Register addresses.
pub mod reg {
    pub const DEVICE_ID: u8 = 0x00;
    pub const PWR_SRC: u8 = 0x04;
    pub const PWR_CFG: u8 = 0x06;
    pub const I2C_CFG: u8 = 0x09;
    pub const WDT_CNT: u8 = 0x0A;
    pub const SYS_CMD: u8 = 0x0C;
    /// 1 = output.
    pub const GPIO_MODE: u8 = 0x10;
    pub const GPIO_OUT: u8 = 0x11;
    pub const GPIO_IN: u8 = 0x12;
    /// 1 = open drain.
    pub const GPIO_DRV: u8 = 0x13;
    pub const GPIO_FUNC0: u8 = 0x16;
    pub const GPIO_FUNC1: u8 = 0x17;
    pub const VBAT: u8 = 0x22;
    pub const VIN: u8 = 0x24;
    pub const VOUT_5V: u8 = 0x26;
    pub const IRQ_STATUS3: u8 = 0x42;
}

/// Register 0x00: the device type.
pub const DEVICE_TYPE: u8 = 0x50;
/// SYS_CMD: power off.
pub const CMD_POWER_OFF: u8 = 0xA1;

const GPIO_MASK: u8 = 0x1F;
const CLICK: u8 = 0x01;
const DOUBLE_CLICK: u8 = 0x04;

/// A switch in PWR_CFG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Charge,
    Dcdc,
    Ldo,
    Boost,
    Led,
}

impl Switch {
    /// Its bit in PWR_CFG.
    pub const fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// A failed [`M5pm1::modify`]: the read (nothing was written) or the write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModifyError<E> {
    Read(E),
    Write(E),
}

/// Which sources have power.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerSource {
    pub vin: bool,
    pub vinout: bool,
    pub battery: bool,
}

/// Power-key clicks since the last [`M5pm1::take_key_presses`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KeyPresses {
    pub single: bool,
    pub double: bool,
}

/// The chip on its I2C bus.
pub struct M5pm1<I> {
    i2c: I,
    addr: u8,
    keep_on: u8,
}

impl<I: I2c> M5pm1<I> {
    pub const fn new(i2c: I, addr: u8) -> Self {
        Self {
            i2c,
            addr,
            keep_on: 0,
        }
    }

    /// Bits of PWR_CFG ([`Switch::bit`]) that [`Self::modify`] always sets.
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

    /// Change bits of a register: `(old & !clear) | set`, plus the keep-on bits in PWR_CFG.
    /// The read is tried twice; when both fail nothing is written.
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
        if reg == reg::PWR_CFG {
            v |= self.keep_on;
        }
        self.write(reg, v).await.map_err(ModifyError::Write)
    }

    /// Read the four ID bytes (type, model, hardware and firmware revision), then switch the
    /// I2C idle sleep (at 100 kHz) and the watchdog off. A chip a previous firmware left with
    /// idle sleep fails the transfer that wakes it, so the ID read is tried twice.
    pub async fn begin(&mut self) -> Result<[u8; 4], I::Error> {
        let mut id = [0u8; 4];
        if self.read(reg::DEVICE_ID, &mut id).await.is_err() {
            self.read(reg::DEVICE_ID, &mut id).await?;
        }
        self.write(reg::I2C_CFG, 0x00).await?;
        self.write(reg::WDT_CNT, 0x00).await?;
        Ok(id)
    }

    pub async fn set_switch(&mut self, s: Switch, on: bool) -> Result<(), ModifyError<I::Error>> {
        let bit = s.bit();
        self.modify(reg::PWR_CFG, bit, if on { bit } else { 0 })
            .await
    }

    /// Make the GPIOs in `outputs` push-pull outputs at `levels` (bit n = GPIO n, 0..=4), as
    /// plain GPIOs; the other pins keep their settings. The output latches first.
    pub async fn init_pins(
        &mut self,
        outputs: u8,
        levels: u8,
    ) -> Result<(), ModifyError<I::Error>> {
        let outputs = outputs & GPIO_MASK;
        self.modify(reg::GPIO_OUT, outputs, levels & outputs)
            .await?;
        self.modify(reg::GPIO_DRV, outputs, 0).await?;
        // two function bits a pin: GPIO0..3 in FUNC0, GPIO4 in FUNC1
        let mut func0 = 0u8;
        for n in 0..4 {
            if outputs & (1 << n) != 0 {
                func0 |= 0b11 << (2 * n);
            }
        }
        if func0 != 0 {
            self.modify(reg::GPIO_FUNC0, func0, 0).await?;
        }
        if outputs & 0x10 != 0 {
            self.modify(reg::GPIO_FUNC1, 0b11, 0).await?;
        }
        self.modify(reg::GPIO_MODE, 0, outputs).await
    }

    /// Drive an output GPIO (0..=4).
    pub async fn set_pin(&mut self, pin: u8, high: bool) -> Result<(), ModifyError<I::Error>> {
        debug_assert!(pin < 5);
        let bit = 1 << pin;
        self.modify(reg::GPIO_OUT, bit, if high { bit } else { 0 })
            .await
    }

    /// The level of every GPIO, bit n = GPIO n.
    pub async fn pins(&mut self) -> Result<u8, I::Error> {
        let mut b = [0u8];
        self.read(reg::GPIO_IN, &mut b).await?;
        Ok(b[0] & GPIO_MASK)
    }

    /// The level of one GPIO (0..=4).
    pub async fn pin(&mut self, pin: u8) -> Result<bool, I::Error> {
        debug_assert!(pin < 5);
        Ok(self.pins().await? & (1 << pin) != 0)
    }

    async fn mv(&mut self, reg: u8) -> Result<u16, I::Error> {
        let mut b = [0u8; 2];
        self.read(reg, &mut b).await?;
        Ok(u16::from_le_bytes(b))
    }

    pub async fn battery_mv(&mut self) -> Result<u16, I::Error> {
        self.mv(reg::VBAT).await
    }

    /// The 5 V input (USB).
    pub async fn vin_mv(&mut self) -> Result<u16, I::Error> {
        self.mv(reg::VIN).await
    }

    pub async fn power_source(&mut self) -> Result<PowerSource, I::Error> {
        let mut b = [0u8];
        self.read(reg::PWR_SRC, &mut b).await?;
        Ok(PowerSource {
            vin: b[0] & 0x01 != 0,
            vinout: b[0] & 0x02 != 0,
            battery: b[0] & 0x04 != 0,
        })
    }

    /// The power key's clicks since the last call; the flags taken are cleared, the wake-up
    /// flag is left.
    pub async fn take_key_presses(&mut self) -> Result<KeyPresses, I::Error> {
        let mut b = [0u8];
        self.read(reg::IRQ_STATUS3, &mut b).await?;
        let flags = b[0] & (CLICK | DOUBLE_CLICK);
        if flags != 0 {
            self.write(reg::IRQ_STATUS3, !flags & 0x07).await?;
        }
        Ok(KeyPresses {
            single: flags & CLICK != 0,
            double: flags & DOUBLE_CLICK != 0,
        })
    }

    /// Switch the board off; the power key or 5 V brings it back.
    pub async fn power_off(&mut self) -> Result<(), I::Error> {
        self.write(reg::SYS_CMD, CMD_POWER_OFF).await
    }
}

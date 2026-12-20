//! An AXP192 as the board's power: its power-up sequence, the lines on it (the speaker's
//! enable, the LED), the backlight and vibration rails, the battery.
use axp192::{Axp192, ModifyError, Output, dcdc_code, reg};
use embassy_time::{Duration, Timer};
use esp_hal::{Async, i2c::master::I2c};
use station::platform::{Battery, Power};

use super::{I2cBus, Locked, desc};

pub type PowerDev = Axp;

#[derive(Clone, Copy)]
pub struct Axp {
    pub(super) bus: &'static I2cBus,
}

impl Axp {
    /// The chip on the locked bus (one bus lock per call: the registers are shared between
    /// tasks of both cores).
    fn chip<'a>(bus: &'a mut I2c<'static, Async>) -> Axp192<Locked<'a>> {
        Axp192::new(Locked(bus), desc::ADDR_PMIC).with_keep_on(desc::PMIC_KEEP_ON)
    }
    async fn write(&self, reg: u8, v: u8) {
        if let Err(e) = Self::chip(&mut *self.bus.lock().await).write(reg, v).await {
            log::warn!("axp192: write {reg:#04x}: {e:?}");
        }
    }
    /// Change bits of a register: the bus is held from the read to the write, and a failed
    /// read changes nothing (a zero taken for the output control would switch off the SoC's
    /// own supply; the driver keeps `PMIC_KEEP_ON` on whatever was read).
    async fn modify(&self, reg: u8, clear: u8, set: u8) {
        Self::logged(
            reg,
            Self::chip(&mut *self.bus.lock().await)
                .modify(reg, clear, set)
                .await,
        );
    }
    fn logged(reg: u8, r: Result<(), ModifyError<esp_hal::i2c::master::Error>>) {
        match r {
            Ok(()) => {}
            Err(ModifyError::Read(e)) => {
                log::warn!("axp192: {reg:#04x} not changed, its read failed: {e:?}")
            }
            Err(ModifyError::Write(e)) => log::warn!("axp192: write {reg:#04x}: {e:?}"),
        }
    }

    /// The board's power-up sequence (`desc::POWER_UP`, the descriptor's `power.up`).
    pub(super) async fn power_up(&self) {
        for op in desc::POWER_UP {
            match *op {
                desc::PowerOp::Write(reg, v) => self.write(reg, v).await,
                desc::PowerOp::Modify(reg, clear, set) => self.modify(reg, clear, set).await,
                desc::PowerOp::Gpio(n, high) => self.gpio(n, high).await,
                desc::PowerOp::Pwm1(duty) => self.pwm1(duty).await,
                desc::PowerOp::DelayMs(ms) => Timer::after(Duration::from_millis(ms as u64)).await,
            }
        }
    }

    // (everything below goes through `write` and `modify`: one future each in the image)
    async fn gpio(&self, n: u8, high: bool) {
        let (reg, bit) = if n <= 2 {
            (reg::GPIO012_LEVEL, 1 << n)
        } else {
            (reg::GPIO34_LEVEL, 1 << (n - 3))
        };
        self.modify(reg, bit, if high { bit } else { 0 }).await;
    }

    async fn pwm1(&self, duty: u8) {
        self.write(reg::PWM1_DUTY, duty).await;
    }

    async fn output(&self, rail: Output, on: bool) {
        let bit = rail as u8;
        self.modify(reg::OUTPUT_CTRL, bit, if on { bit } else { 0 })
            .await;
    }

    /// The speaker's amplifier enable.
    pub(super) async fn speaker(&self, on: bool) {
        self.gpio(
            desc::SPEAKER_ENABLE_GPIO,
            on == desc::SPEAKER_ENABLE_ACTIVE_HIGH,
        )
        .await;
    }
}

impl Power for Axp {
    /// Backlight, 0..=100: the rail's voltage across its range.
    async fn set_backlight(&mut self, percent: u8) {
        let (lo, hi) = desc::BACKLIGHT_MV;
        let mv = lo + ((hi - lo) as u32 * percent.min(100) as u32 / 100) as u16;
        self.write(desc::BACKLIGHT_DCDC.reg(), dcdc_code(mv)).await;
        self.output(desc::BACKLIGHT_RAIL, percent > 0).await;
    }

    async fn set_vibration(&mut self, on: bool) {
        self.output(desc::VIBRATION_RAIL, on).await;
    }

    async fn battery(&mut self) -> Option<Battery> {
        let (st, mv) = {
            let mut bus = self.bus.lock().await;
            let mut chip = Self::chip(&mut *bus);
            (
                chip.power_status().await.ok()?,
                chip.battery_mv().await.ok()? as u32,
            )
        };
        if !st.battery {
            return None;
        }
        // a single LiPo cell under light load: 3.3 V empty, 4.15 V full
        let percent = ((mv.saturating_sub(3300)) * 100 / (4150 - 3300)).min(100) as u8;
        Some(Battery {
            percent,
            charging: st.acin || st.vbus,
            millivolts: mv as u16,
        })
    }

    async fn reboot(&mut self) {
        log::info!("power: software reset");
        Timer::after(Duration::from_millis(50)).await;
        esp_hal::system::software_reset()
    }
}

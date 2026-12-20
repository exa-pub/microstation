//! AXP192: power rails, LCD and touch reset, backlight, vibration, LED, battery, the speaker's
//! enable.
use axp192::{Axp192, Dcdc, ModifyError, Output};
use embassy_time::{Duration, Timer};
use esp_hal::{Async, i2c::master::I2c};
use station::platform::{Battery, Power};

use super::{AXP192, I2cBus};

/// Bits of the output control register a change never clears: DCDC1 feeds the ESP32.
const KEEP_ON: u8 = Output::Dcdc1 as u8;

#[derive(Clone, Copy)]
pub struct Axp {
    pub(super) bus: &'static I2cBus,
}

impl Axp {
    /// The chip on the locked bus (one bus lock per call: the registers are shared between
    /// tasks of both cores).
    fn chip<'a>(bus: &'a mut I2c<'static, Async>) -> Axp192<&'a mut I2c<'static, Async>> {
        Axp192::new(bus, AXP192).with_keep_on(KEEP_ON)
    }
    async fn write(&self, reg: u8, v: u8) {
        if let Err(e) = Self::chip(&mut *self.bus.lock().await).write(reg, v).await {
            log::warn!("axp192: write {reg:#04x}: {e:?}");
        }
    }
    /// Change bits of a register: the bus is held from the read to the write, and a failed
    /// read changes nothing (a zero taken for register 0x12 would switch off DCDC1, the
    /// ESP32's own supply; the driver keeps that bit on whatever was read).
    async fn modify(&self, reg: u8, clear: u8, set: u8) {
        Self::logged(reg, Self::chip(&mut *self.bus.lock().await).modify(reg, clear, set).await);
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

    /// The M5Unified / M5Core2 power-up sequence. Leaves the LCD + touch out of reset, the
    /// backlight at a dim level (the station sets the stored brightness), the motor off.
    pub(super) async fn init(&self) {
        // VBUS-IPSOUT path: no current limit
        self.modify(0x30, 0xff, 0x80).await;
        // GPIO1 = PWM1 (green LED, active low), GPIO2 = open-drain output (SPK_EN)
        self.write(0x92, 0x02).await;
        self.write(0x93, 0x00).await;
        // GPIO4 = open-drain output (LCD + touch reset), keep GPIO3's function bits
        self.modify(0x95, 0x8c, 0x84).await;
        // RTC backup battery charging 3.0 V / 200 uA
        self.write(0x35, 0xa2).await;
        // DCDC1 = 3.35 V (ESP32), DCDC3 = 2.8 V (backlight), LDO2 = 3.3 V (LCD + SD), LDO3 = 2.0 V (motor)
        self.write(0x26, ((3350 - 700) / 25) as u8).await;
        self.write(0x27, ((2800 - 700) / 25) as u8).await;
        self.write(0x28, 0xf0 | 0x02).await;
        // The 5 V boost feeds the bus connector. M5Stack's sequence (M5Core2 `SetBusPowerMode(0)`,
        // M5Unified `setExtOutput(true)`): the AXP192's own GPIO0 becomes a 3.3 V LDO output
        // first — it holds N_VBUSEN high, so that the boost's output is not taken for an
        // external supply (on battery: power wasted, "charging" shown) — then EXTEN goes on.
        self.modify(0x91, 0xf0, 0xf0).await;
        self.modify(0x90, 0x07, 0x02).await;
        // outputs: DCDC1 | DCDC3 | LDO2 on, LDO3 (motor) off, EXTEN (5 V boost) on
        self.modify(0x12, 0x4f, 0x47).await;
        // charge 4.2 V / 100 mA, ADCs on, power key: 1 s on / 4 s off, VOFF 3.0 V
        self.write(0x33, 0xc0).await;
        self.write(0x82, 0xff).await;
        self.write(0x36, 0x0c).await;
        self.modify(0x31, 0x07, 0x04).await;
        self.speaker(false).await;
        self.led(false).await;
        // reset pulse for the LCD and the touch controller
        self.modify(0x96, 0x02, 0x00).await;
        Timer::after(Duration::from_millis(20)).await;
        self.modify(0x96, 0x02, 0x02).await;
        Timer::after(Duration::from_millis(120)).await;
    }

    /// NS4168 amplifier enable (AXP192 GPIO2).
    pub(super) async fn speaker(&self, on: bool) {
        Self::logged(0x94, Self::chip(&mut *self.bus.lock().await).set_gpio_level(2, on).await);
    }
    /// The green LED on PWM1 (low = lit).
    async fn led(&self, on: bool) {
        let duty = if on { 0 } else { 0xff };
        if let Err(e) = Self::chip(&mut *self.bus.lock().await).set_pwm1_duty(duty).await {
            log::warn!("axp192: write 0x9a: {e:?}");
        }
    }
}

impl Power for Axp {
    /// Backlight, 0..=100 (DCDC3 2.5 V..3.3 V).
    async fn set_backlight(&mut self, percent: u8) {
        let mv = 2500 + 8 * percent.min(100) as u16;
        if let Err(e) = Self::chip(&mut *self.bus.lock().await).set_dcdc_mv(Dcdc::Dcdc3, mv).await {
            log::warn!("axp192: write 0x27: {e:?}");
        }
        Self::logged(0x12, Self::chip(&mut *self.bus.lock().await).set_output(Output::Dcdc3, percent > 0).await);
    }

    async fn set_vibration(&mut self, on: bool) {
        Self::logged(0x12, Self::chip(&mut *self.bus.lock().await).set_output(Output::Ldo3, on).await);
    }

    async fn battery(&mut self) -> Option<Battery> {
        let (st, mv) = {
            let mut bus = self.bus.lock().await;
            let mut chip = Self::chip(&mut *bus);
            (chip.power_status().await.ok()?, chip.battery_mv().await.ok()? as u32)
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

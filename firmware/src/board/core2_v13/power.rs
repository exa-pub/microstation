//! AXP192: power rails, LCD and touch reset, backlight, vibration, LED, battery, the speaker's
//! enable.
use embassy_time::{Duration, Timer};
use station::platform::{Battery, Power};

use super::{AXP192, I2cBus};

#[derive(Clone, Copy)]
pub struct Axp {
    pub(super) bus: &'static I2cBus,
}

impl Axp {
    async fn write(&self, reg: u8, v: u8) {
        if let Err(e) = self.bus.lock().await.write_async(AXP192, &[reg, v]).await {
            log::warn!("axp192: write {reg:#04x}: {e:?}");
        }
    }
    /// Change bits of a register. The bus is held from the read to the write (the register is
    /// shared between tasks of both cores), and a failed read changes nothing: a zero taken
    /// for the register's value would, in register 0x12, switch off DCDC1 -- the ESP32's own
    /// supply -- with the next brightness change.
    async fn modify(&self, reg: u8, clear: u8, set: u8) {
        let mut bus = self.bus.lock().await;
        let mut b = [0u8];
        let mut read = bus.write_read_async(AXP192, &[reg], &mut b).await;
        if read.is_err() {
            read = bus.write_read_async(AXP192, &[reg], &mut b).await;
        }
        if let Err(e) = read {
            log::warn!("axp192: {reg:#04x} not changed, its read failed: {e:?}");
            return;
        }
        let mut v = (b[0] & !clear) | set;
        if reg == 0x12 {
            v |= 0x01; // DCDC1 stays on whatever was read
        }
        if let Err(e) = bus.write_async(AXP192, &[reg, v]).await {
            log::warn!("axp192: write {reg:#04x}: {e:?}");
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
        self.modify(0x94, 0x04, if on { 0x04 } else { 0 }).await;
    }
    async fn led(&self, on: bool) {
        self.write(0x9a, if on { 0 } else { 0xff }).await;
    }
}

impl Power for Axp {
    /// Backlight, 0..=100 (DCDC3 2.5 V..3.3 V).
    async fn set_backlight(&mut self, percent: u8) {
        let mv = 2500 + 8 * percent.min(100) as u32;
        self.write(0x27, ((mv - 700) / 25) as u8).await;
        self.modify(0x12, 0x02, if percent > 0 { 0x02 } else { 0 })
            .await;
    }

    async fn set_vibration(&mut self, on: bool) {
        self.modify(0x12, 0x08, if on { 0x08 } else { 0 }).await;
    }

    async fn battery(&mut self) -> Option<Battery> {
        let mut st = [0u8; 2];
        let mut v = [0u8; 2];
        {
            let mut bus = self.bus.lock().await;
            bus.write_read_async(AXP192, &[0x00], &mut st).await.ok()?;
            bus.write_read_async(AXP192, &[0x78], &mut v).await.ok()?;
        }
        // reg 0x01 bit 5: a battery is connected
        if st[1] & 0x20 == 0 {
            return None;
        }
        let mv = (((v[0] as u32) << 4) | (v[1] as u32 & 0x0f)) * 11 / 10;
        // a single LiPo cell under light load: 3.3 V empty, 4.15 V full
        let percent = ((mv.saturating_sub(3300)) * 100 / (4150 - 3300)).min(100) as u8;
        Some(Battery {
            percent,
            // reg 0x00: bit 7 ACIN present, bit 5 VBUS present
            charging: st[0] & 0xa0 != 0,
            millivolts: mv as u16,
        })
    }

    async fn reboot(&mut self) {
        log::info!("power: software reset");
        Timer::after(Duration::from_millis(50)).await;
        esp_hal::system::software_reset()
    }
}

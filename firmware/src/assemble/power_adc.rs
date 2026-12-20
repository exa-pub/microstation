//! Power without a power chip: the battery's voltage from an ADC pin behind a divider, the
//! LED for `nudge`, reboot. There is no backlight and no vibration motor.
use embassy_time::{Duration, Timer};
use esp_hal::{
    Blocking,
    analog::adc::{Adc, AdcCalCurve, AdcConfig, AdcPin, Attenuation},
};
use lipo_gauge::Gauge;
use station::platform::{Battery, Power};

use super::{desc, input};

pub type PowerDev = BoardPower;

pub struct BoardPower {
    adc: Adc<'static, desc::AdcPeriph, Blocking>,
    bat: AdcPin<desc::BatteryAdcPin, desc::AdcPeriph, AdcCalCurve<desc::AdcPeriph>>,
    gauge: Gauge,
}

impl BoardPower {
    /// The ADC at 11 dB, calibrated to millivolts at the pin.
    pub(super) fn new(adc: desc::AdcPeriph, pin: desc::BatteryAdcPin) -> Self {
        let mut cfg = AdcConfig::new();
        let bat =
            cfg.enable_pin_with_cal::<_, AdcCalCurve<desc::AdcPeriph>>(pin, Attenuation::_11dB);
        Self {
            adc: Adc::new(adc, cfg),
            bat,
            gauge: Gauge::new(),
        }
    }
}

impl Power for BoardPower {
    async fn set_backlight(&mut self, _percent: u8) {}
    async fn set_vibration(&mut self, _on: bool) {}

    /// The LED blinks (the keys task owns it).
    async fn nudge(&mut self) {
        input::blink(input::NUDGE_MS);
    }

    /// The voltage at the cell from the ADC (no gauge, no charger status). Without a battery
    /// the pin reads the charger's output (about 4.2 V): "full". `charging` is "above
    /// 4.25 V", i.e. only while the charger pushes current.
    async fn battery(&mut self) -> Option<Battery> {
        let mut sum = 0u32;
        for _ in 0..8 {
            sum += nb::block!(self.adc.read_oneshot(&mut self.bat)).ok()? as u32;
        }
        let r = self.gauge.update(sum / 8 * desc::BATTERY_DIVIDER)?;
        Some(Battery {
            percent: r.percent,
            charging: r.charging,
            millivolts: r.millivolts,
        })
    }

    async fn reboot(&mut self) {
        log::info!("power: software reset");
        Timer::after(Duration::from_millis(50)).await;
        esp_hal::system::software_reset()
    }
}

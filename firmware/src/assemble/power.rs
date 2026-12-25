//! The board's power as the station sees it: the backlight (a PMIC rail's voltage, a pin's
//! PWM, an expander's PWM, a line, or an AMOLED's own brightness), the vibration motor's line, the battery (a PMIC's
//! readings), reboot. The power-up sequence is `lines::power_up`.
use embassy_time::{Duration, Timer};
use station::platform::{Battery, Power};

use super::lines::Switch;
#[allow(unused_imports)]
use super::{
    I2cBus, Locked,
    desc::{self, board},
    table::{Backlight, PmicChip},
};
#[cfg(board_backlight = "pmic-mv")]
use super::table::MvRail;

pub type PowerDev = BoardPower;

/// The backlight's PWM: 25 kHz, out of hearing.
#[cfg(all(board_backlight = "pwm", not(board_soc = "esp32p4")))]
pub type BacklightPwm = esp_hal::ledc::channel::Channel<'static, esp_hal::ledc::LowSpeed>;
#[cfg(all(board_backlight = "pwm", board_soc = "esp32p4"))]
pub type BacklightPwm = super::ledc_p4::Ledc;

pub struct BoardPower {
    #[allow(dead_code)]
    pub(super) bus: &'static I2cBus,
    pub(super) vibration: desc::VibrationLine,
    #[cfg(all(board_backlight = "pwm", not(shared)))]
    pub(super) backlight: BacklightPwm,
    /// (a board of the image whose backlight is a SoC pin)
    #[cfg(all(board_backlight = "pwm", shared))]
    pub(super) backlight: Option<BacklightPwm>,
    #[cfg(all(board_backlight = "panel", not(shared)))]
    pub(super) panel: super::display::Brightness,
    /// (a board of the image whose panel is an AMOLED)
    #[cfg(all(board_backlight = "panel", shared))]
    pub(super) panel: Option<super::display::Brightness>,
    /// (a board of the image whose battery is on an ADC pin)
    #[cfg(all(board_battery = "adc", shared))]
    pub(super) adc: Option<AdcBattery>,
}

/// A battery without a PMIC, by its voltage on an ADC pad behind a divider (`power_adc`, whose
/// board has nothing else in its power).
#[cfg(all(board_battery = "adc", shared))]
pub(super) struct AdcBattery {
    read_mv: super::shared::AdcRead,
    gauge: lipo_gauge::Gauge,
}

#[cfg(all(board_battery = "adc", shared))]
impl AdcBattery {
    pub(super) fn new() -> Option<Self> {
        Some(Self {
            read_mv: super::shared::adc_pad(board().wires.battery)?,
            gauge: lipo_gauge::Gauge::new(),
        })
    }

    fn read(&mut self) -> Option<Battery> {
        let mut sum = 0u32;
        for _ in 0..8 {
            sum += (self.read_mv)()? as u32;
        }
        let r = self.gauge.update(sum / 8 * board().wires.battery_divider as u32)?;
        Some(Battery {
            percent: r.percent,
            charging: r.charging,
            millivolts: r.millivolts,
        })
    }
}

/// The backlight's pin as a PWM channel of the LEDC, dark.
#[cfg(all(board_backlight = "pwm", board_soc = "esp32p4"))]
pub(super) use super::ledc_p4::backlight as backlight_pwm;
#[cfg(all(board_backlight = "pwm", not(board_soc = "esp32p4")))]
pub(super) fn backlight_pwm(
    ledc: esp_hal::peripherals::LEDC<'static>,
    pin: impl esp_hal::gpio::OutputPin + 'static,
    high: bool,
) -> BacklightPwm {
    use esp_hal::ledc::{
        LSGlobalClkSource, Ledc, LowSpeed,
        channel::{self, ChannelIFace},
        timer::{self, TimerIFace},
    };
    let mut ledc = Ledc::new(ledc);
    ledc.set_global_slow_clock(LSGlobalClkSource::APBClk);
    let timer = crate::mk_static!(
        timer::Timer<'static, LowSpeed>,
        ledc.timer::<LowSpeed>(timer::Number::Timer0)
    );
    let _ = timer.configure(timer::config::Config {
        duty: timer::config::Duty::Duty10Bit,
        clock_source: timer::LSClockSource::APBClk,
        frequency: esp_hal::time::Rate::from_khz(25),
    });
    let mut ch = ledc.channel(channel::Number::Channel0, pin);
    let _ = ch.configure(channel::config::Config {
        timer,
        duty_pct: if high { 0 } else { 100 },
        drive_mode: esp_hal::gpio::DriveMode::PushPull,
    });
    ch
}

impl Power for BoardPower {
    /// Backlight, 0..=100.
    async fn set_backlight(&mut self, percent: u8) {
        let percent = percent.min(100);
        match board().backlight {
            #[cfg(board_backlight = "none")]
            Backlight::None => {
                let _ = percent;
            }
            // a rail's voltage across its range, and the rail on while it is not 0
            #[cfg(board_backlight = "pmic-mv")]
            Backlight::PmicMv(rail, lo, hi, mut line) => {
                let mv = lo + ((hi - lo) as u32 * percent as u32 / 100) as u16;
                match rail {
                    #[cfg(board_pmic = "axp192")]
                    MvRail::Dcdc(d) => {
                        super::lines::pmic_write(d.reg(), axp192::dcdc_code(mv)).await;
                    }
                    #[cfg(board_pmic = "axp2101")]
                    MvRail::Rail(r) => {
                        let (reg, mask) = r.voltage();
                        super::lines::pmic_modify(reg, mask, r.code(mv)).await;
                    }
                }
                line.set(percent > 0).await;
            }
            #[cfg(board_backlight = "pwm")]
            Backlight::Pwm { high } => {
                #[cfg(not(board_soc = "esp32p4"))]
                use esp_hal::ledc::channel::ChannelIFace;
                let duty = if high { percent } else { 100 - percent };
                #[cfg(not(shared))]
                let _ = self.backlight.set_duty(duty);
                #[cfg(shared)]
                #[allow(unused_mut)] // (the P4's driver)
                if let Some(b) = &mut self.backlight {
                    let _ = b.set_duty(duty);
                }
            }
            #[cfg(board_backlight = "expander-pwm")]
            Backlight::Part(line) => {
                // (the duty out of 255; an M5IOE1's out of 4095)
                let duty = (percent as u16 * 255 / 100) as u8;
                let duty = if line.high { duty } else { 255 - duty };
                #[allow(unused_variables)]
                let mut i2c = super::lines::bus_locked(line.bus).await;
                #[allow(unreachable_patterns)]
                let _ = match line.at {
                    #[cfg(board_lines_on = "ch32v003")]
                    super::lines::At::Ch32v003Pwm(addr) => {
                        ch32v003_io::Ch32v003Io::new(Locked(&mut *i2c), addr)
                            .set_pwm(duty)
                            .await
                            .is_ok()
                    }
                    #[cfg(board_lines_on = "m5ioe1")]
                    super::lines::At::M5ioe1Pwm(addr, ch) => {
                        m5ioe1::M5ioe1::new(Locked(&mut *i2c), addr, embassy_time::Delay)
                            .set_pwm(ch, Some(duty as u16 * 0x0FFF / 255))
                            .await
                            .is_ok()
                    }
                    #[cfg(board_lines_on = "lp5562")]
                    super::lines::At::Lp5562(addr, ch) => {
                        lp5562::Lp5562::new(Locked(&mut *i2c), addr)
                            .set_pwm(ch, duty)
                            .await
                            .is_ok()
                    }
                    #[cfg(board_lines_on = "waveshare_dsi_mcu")]
                    super::lines::At::WsDsiMcuPwm(addr) => {
                        let reg = super::lines::WS_DSI_MCU_PWM;
                        super::lines::ws_dsi_mcu_write(&mut Locked(&mut *i2c), addr, reg, duty)
                            .await
                    }
                    _ => false,
                };
            }
            #[cfg(board_backlight = "line")]
            Backlight::Line(mut line) => line.set(percent > 0).await,
            #[cfg(all(board_backlight = "panel", not(shared)))]
            Backlight::Panel => self.panel.set(percent).await,
            #[cfg(all(board_backlight = "panel", shared))]
            Backlight::Panel => {
                if let Some(panel) = &self.panel {
                    panel.set(percent).await;
                }
            }
        }
    }

    async fn set_vibration(&mut self, on: bool) {
        self.vibration.set(on).await;
    }

    /// (a board without a power chip: the LED blinks, as in `power_adc`)
    #[cfg(all(board_battery = "adc", shared))]
    async fn nudge(&mut self) {
        if self.adc.is_some() {
            super::keys::blink(super::keys::NUDGE_MS);
        }
    }

    #[cfg(not(any(board_battery = "pmic", all(board_battery = "adc", shared))))]
    async fn battery(&mut self) -> Option<Battery> {
        None
    }

    #[cfg(any(board_battery = "pmic", all(board_battery = "adc", shared)))]
    async fn battery(&mut self) -> Option<Battery> {
        #[cfg(all(board_battery = "adc", shared))]
        if let Some(adc) = &mut self.adc {
            return adc.read();
        }
        // (the image's boards without one)
        #[cfg(shared)]
        if !board().caps.battery {
            return None;
        }
        match board().pmic.chip {
            #[cfg(board_pmic = "none")]
            PmicChip::None => None,
            #[cfg(board_pmic = "axp192")]
            PmicChip::Axp192 => {
                let (st, mv) = {
                    let mut bus = self.bus.lock().await;
                    let mut chip = axp192::Axp192::new(Locked(&mut bus), board().pmic.addr);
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
            #[cfg(board_pmic = "axp2101")]
            PmicChip::Axp2101 => {
                // (the gauge's state of charge, on in the power-up)
                let (st, mv, percent) = {
                    let mut bus = self.bus.lock().await;
                    let mut chip = axp2101::Axp2101::new(Locked(&mut bus), board().pmic.addr);
                    (
                        chip.power_status().await.ok()?,
                        chip.battery_mv().await.ok()?,
                        chip.battery_percent().await.ok()?,
                    )
                };
                if !st.battery {
                    return None;
                }
                Some(Battery {
                    percent,
                    charging: st.charging || st.vbus,
                    millivolts: mv,
                })
            }
            #[cfg(board_pmic = "m5pm1")]
            PmicChip::M5pm1 => {
                // (its battery voltage: a cell is there while it reads one; charging while 5 V is in)
                let (src, mv) = {
                    let mut bus = self.bus.lock().await;
                    let mut chip = m5pm1::M5pm1::new(Locked(&mut bus), board().pmic.addr);
                    (chip.power_source().await.ok()?, chip.battery_mv().await.ok()? as u32)
                };
                if mv < 2500 {
                    return None;
                }
                // a single LiPo cell under light load: 3.3 V empty, 4.15 V full
                let percent = ((mv.saturating_sub(3300)) * 100 / (4150 - 3300)).min(100) as u8;
                Some(Battery {
                    percent,
                    charging: src.vin || src.vinout,
                    millivolts: mv as u16,
                })
            }
        }
    }

    async fn reboot(&mut self) {
        log::info!("power: software reset");
        Timer::after(Duration::from_millis(50)).await;
        esp_hal::system::software_reset()
    }
}

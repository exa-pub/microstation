//! The board's power as the station sees it: the backlight (a PMIC rail's voltage, a pin's
//! PWM, an expander's PWM, a line, or an AMOLED's own brightness), the vibration motor's line, the battery (a PMIC's
//! readings), reboot. The power-up sequence is `lines::power_up`.
use embassy_time::{Duration, Timer};
use station::platform::{Battery, Power};

use super::lines::Switch;
#[allow(unused_imports)]
use super::{I2cBus, Locked, desc};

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
    #[cfg(board_backlight = "pwm")]
    pub(super) backlight: BacklightPwm,
    #[cfg(board_backlight = "panel")]
    pub(super) panel: super::display::Brightness,
}

/// The backlight's pin as a PWM channel of the LEDC, dark.
#[cfg(all(board_backlight = "pwm", board_soc = "esp32p4"))]
pub(super) use super::ledc_p4::backlight as backlight_pwm;
#[cfg(all(board_backlight = "pwm", not(board_soc = "esp32p4")))]
pub(super) fn backlight_pwm(
    ledc: esp_hal::peripherals::LEDC<'static>,
    pin: impl esp_hal::gpio::OutputPin + 'static,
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
        duty_pct: if desc::SCREEN_BACKLIGHT_HIGH { 0 } else { 100 },
        drive_mode: esp_hal::gpio::DriveMode::PushPull,
    });
    ch
}

impl Power for BoardPower {
    /// Backlight, 0..=100.
    async fn set_backlight(&mut self, percent: u8) {
        let percent = percent.min(100);
        // a rail's voltage across its range, and the rail on while it is not 0
        #[cfg(board_backlight = "pmic-mv")]
        {
            let (lo, hi) = desc::BACKLIGHT_MV;
            let mv = lo + ((hi - lo) as u32 * percent as u32 / 100) as u16;
            #[cfg(board_pmic = "axp192")]
            super::lines::pmic_write(desc::BACKLIGHT_DCDC.reg(), axp192::dcdc_code(mv)).await;
            #[cfg(board_pmic = "axp2101")]
            {
                let (reg, mask) = desc::BACKLIGHT_RAIL.voltage();
                super::lines::pmic_modify(reg, mask, desc::BACKLIGHT_RAIL.code(mv)).await;
            }
            {
                let mut l = desc::SCREEN_BACKLIGHT;
                l.set(percent > 0).await;
            }
        }
        #[cfg(board_backlight = "pwm")]
        {
            #[cfg(not(board_soc = "esp32p4"))]
            use esp_hal::ledc::channel::ChannelIFace;
            let duty = if desc::SCREEN_BACKLIGHT_HIGH {
                percent
            } else {
                100 - percent
            };
            let _ = self.backlight.set_duty(duty);
        }
        #[cfg(board_backlight = "expander-pwm")]
        {
            // (the duty out of 255; an M5IOE1's out of 4095)
            let duty = (percent as u16 * 255 / 100) as u8;
            let duty = if desc::SCREEN_BACKLIGHT.high {
                duty
            } else {
                255 - duty
            };
            #[allow(unused_variables)]
            let mut i2c = super::lines::bus_locked(desc::SCREEN_BACKLIGHT.bus).await;
            #[allow(unreachable_patterns)]
            let _ = match desc::SCREEN_BACKLIGHT.at {
                #[cfg(board_lines_on = "ch32v003")]
                super::lines::At::Ch32v003Pwm(addr) => {
                    ch32v003_io::Ch32v003Io::new(Locked(&mut *i2c), addr)
                        .set_pwm(duty)
                        .await
                        .is_ok()
                }
                #[cfg(board_lines_on = "m5ioe1")]
                super::lines::At::M5ioe1Pwm(addr, ch) => m5ioe1::M5ioe1::new(
                    Locked(&mut *i2c),
                    addr,
                    embassy_time::Delay,
                )
                .set_pwm(ch, Some(duty as u16 * 0x0FFF / 255))
                .await
                .is_ok(),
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
                    super::lines::ws_dsi_mcu_write(&mut Locked(&mut *i2c), addr, reg, duty).await
                }
                _ => false,
            };
        }
        #[cfg(board_backlight = "line")]
        {
            let mut l = desc::SCREEN_BACKLIGHT;
            l.set(percent > 0).await;
        }
        #[cfg(board_backlight = "panel")]
        self.panel.set(percent).await;
        #[cfg(not(any(
            board_backlight = "pmic-mv",
            board_backlight = "pwm",
            board_backlight = "expander-pwm",
            board_backlight = "line",
            board_backlight = "panel"
        )))]
        let _ = percent;
    }

    async fn set_vibration(&mut self, on: bool) {
        self.vibration.set(on).await;
    }

    #[cfg(all(board_battery = "pmic", board_pmic = "axp192"))]
    async fn battery(&mut self) -> Option<Battery> {
        let (st, mv) = {
            let mut bus = self.bus.lock().await;
            let mut chip = axp192::Axp192::new(Locked(&mut bus), desc::PMIC_ADDR);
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

    /// The gauge's state of charge (on in the power-up).
    #[cfg(all(board_battery = "pmic", board_pmic = "axp2101"))]
    async fn battery(&mut self) -> Option<Battery> {
        let (st, mv, percent) = {
            let mut bus = self.bus.lock().await;
            let mut chip = axp2101::Axp2101::new(Locked(&mut bus), desc::PMIC_ADDR);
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

    /// The M5PM1's battery voltage (a cell is there while it reads one); charging while 5 V
    /// is in.
    #[cfg(all(board_battery = "pmic", board_pmic = "m5pm1"))]
    async fn battery(&mut self) -> Option<Battery> {
        let (src, mv) = {
            let mut bus = self.bus.lock().await;
            let mut chip = m5pm1::M5pm1::new(Locked(&mut bus), desc::PMIC_ADDR);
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

    #[cfg(not(board_battery = "pmic"))]
    async fn battery(&mut self) -> Option<Battery> {
        None
    }

    async fn reboot(&mut self) {
        log::info!("power: software reset");
        Timer::after(Duration::from_millis(50)).await;
        esp_hal::system::software_reset()
    }
}

//! The board runtime: the board built from its descriptor (`boards/<id>/board.toml`).
//!
//! `build.rs` turns the descriptors of the image's boards into [`desc`] (a [`table::Desc`] each: caps,
//! addresses, pins, peripherals, the power-up sequence) and into cfg flags, all their values at
//! once, that bring in the modules any of them uses:
//!
//! | Function | Modules (by cfg) |
//! | --- | --- |
//! | SoC: heaps, PSRAM, the running slot | `soc_esp32`, `soc_esp32s3` (`board_soc`) |
//! | lines, power-up | `lines` (`board_lines_on`: PMIC, expander and LED driver lines; `board_pmic`; `board_i2c_aux`) |
//! | power | `power` (`board_backlight`: `panel` is the QSPI display's; `board_battery`) |
//! | screen | `display_dcs` (SPI, i80), `display_qspi`, `display_rgb`, `display_dsi`, `display_epd` (SSD16xx, SSD2683), `display_ssd1306`, `display_st7305` (`board_display`) |
//! | input | `input_touch` (`board_touch`), `input_keys` (`board_keys`, `board_knob`), `input_both` (`board_input`) |
//! | audio | `audio_pdm_i2s`, `audio_codec` (`board_audio`; the engine's parts: `board_codec`, `board_mic`, `board_mic_port`, `board_amp`, `board_mclk`) |
//! | clock | `rtc` (`board_rtc`) |
//! | UI | `ui-touch-rect`, `ui-epaper`, `ui-compact`, `ui-round`, `ui-oled` (`ui_profile`: `[station] ui`, or the screen's and the input's class) |
//!
//! Each module of a function offers the same names, so [`init`] reads the same for every
//! board. What differs among the image's boards is picked at run time by the board's `Desc`
//! (`desc::board()`), which [`shared`] chooses at boot (docs/decisions/shared-images.md).
//!
//! The rest of the firmware sees:
//!
//! * `caps()` — what the portable core learns about the hardware;
//! * `early_init()` — the first statement on every core (before any interrupt can fire);
//! * `init() -> Board` — bring-up on the PRO core. `Board` holds the board's implementations
//!   of the `station::platform` device traits and the chip peripherals the generic platform
//!   code needs (`WIFI`, `FLASH`, second core, …);
//! * `crash_screen(title, text)` — best-effort picture from the panic handler;
//! * `Frontend` — the UI profile (`uimodel::Frontend`).
use core::sync::atomic::AtomicU32;

use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, mutex::Mutex};
use esp_hal::{
    Async,
    clock::CpuClock,
    i2c::master::I2c,
    peripherals::{CPU_CTRL, FLASH},
    time::Rate,
    timer::timg::TimerGroup,
};
use station::platform::DuplexLock;

use crate::mk_static;

pub mod table;
#[allow(dead_code)] // (an image uses what its boards need)
pub mod shared;

#[allow(dead_code, unused_imports, unused_macros)]
pub mod desc {
    include!(concat!(env!("OUT_DIR"), "/boards.rs"));
    pub use super::shared::*;
}
use desc::board;

/// What the station learns about the board.
#[inline(always)]
pub fn caps() -> &'static station::platform::BoardCaps {
    &board().caps
}

/// The screen's size.
#[inline(always)]
pub fn w() -> usize {
    board().caps.screen.width as usize
}
#[inline(always)]
pub fn h() -> usize {
    board().caps.screen.height as usize
}

/// The log and the console are on UART0 (the other chips' always).
#[cfg(board_soc = "esp32s3")]
pub fn uart_console() -> bool {
    board().wires.uart_rx != table::NO_PIN
}

#[cfg(board_soc = "esp32")]
#[path = "soc_esp32.rs"]
mod soc;
#[cfg(board_soc = "esp32s3")]
#[path = "soc_esp32s3.rs"]
mod soc;
#[cfg(board_soc = "esp32p4")]
#[path = "soc_esp32p4.rs"]
mod soc;
pub use soc::{ConsoleRx, early_init, image_page};
#[cfg(board_coprocessor = "esp32c6")]
pub use soc::Coprocessor;

const CHIP: &str = desc::BOARDS[0].caps.chip;
/// The chip id in the header of this board's application images: its descriptor's chip.
pub const CHIP_ID: u16 = match fwupdate::image::chip_of_soc(CHIP) {
    Some(id) => id,
    None => panic!("no application image id for this chip"),
};

pub mod lines;

mod power;
#[cfg(all(board_backlight = "pwm", board_soc = "esp32p4"))]
mod ledc_p4;

// (the panels of the image's boards behind one, `display_any`)
#[cfg(any(board_display = "dcs-spi", board_display = "dcs-i80"))]
#[path = "display_dcs.rs"]
mod dcs;
#[cfg(board_display = "rgb")]
#[path = "display_rgb.rs"]
mod rgb;
#[path = "display_any.rs"]
mod display;
#[cfg(board_display = "dsi")]
#[path = "display_dsi.rs"]
mod dsi;
#[cfg(board_display = "dcs-qspi")]
#[path = "display_qspi.rs"]
mod qspi;
#[cfg(any(
    board_display = "ssd16xx",
    board_display = "ssd2683",
    board_display = "st7305"
))]
mod panel_bus;
#[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
#[path = "display_epd.rs"]
mod epd;
#[cfg(board_display = "st7305")]
#[path = "display_st7305.rs"]
mod rlcd;
#[cfg(board_display = "ssd1306")]
#[path = "display_ssd1306.rs"]
mod oled;
#[cfg(feature = "bringup")]
#[allow(unused_imports)] // (the `LCD` line of the radio's netstat)
pub use display::{LCD_FB_BYTES, LCD_XFERS};
#[cfg(all(feature = "bringup", board_display = "rgb"))]
pub use display::LCD_BOUNCE_CYCLES;
pub use display::{LCD_LOST, crash_screen};

#[cfg(any(board_input = "touch", board_input = "both"))]
#[path = "input_touch.rs"]
mod touch;
#[cfg(any(board_input = "keys", board_input = "both"))]
#[path = "input_keys.rs"]
mod keys;
#[cfg(board_input = "touch")]
use touch as input;
#[cfg(board_input = "keys")]
use keys as input;
#[cfg(board_input = "both")]
#[path = "input_both.rs"]
mod input;

#[cfg(board_audio = "pdm-i2s")]
#[path = "audio_pdm_i2s.rs"]
pub mod audio;
#[cfg(board_audio = "codec")]
#[path = "audio_codec.rs"]
pub mod audio;
#[cfg(not(any(board_audio = "pdm-i2s", board_audio = "codec")))]
#[path = "audio_none.rs"]
pub mod audio;
#[cfg(feature = "bringup")]
pub use audio::micdbg;
pub use audio::{AppCore, Mic, Speaker, spawn_app_core};

mod rtc;
pub use rtc::Rtc;

/// The screens: the UI profile of the board's screen and input class.
#[cfg(all(ui_profile = "touch-rect", not(ui_profile = "round")))]
pub type Frontend = ui_touch_rect::Ui;
#[cfg(ui_profile = "epaper")]
pub type Frontend = ui_epaper::Paper;
#[cfg(ui_profile = "compact")]
pub type Frontend = ui_compact::Compact;
#[cfg(all(ui_profile = "round", not(ui_profile = "touch-rect")))]
pub type Frontend = ui_round::Round;
#[cfg(all(ui_profile = "touch-rect", ui_profile = "round"))]
mod ui_any;
#[cfg(all(ui_profile = "touch-rect", ui_profile = "round"))]
pub use ui_any::Frontend;
#[cfg(ui_profile = "oled")]
pub type Frontend = ui_oled::Oled;

/// The names `main` knows the board's devices by.
pub type Panel = display::Panel;
pub type InputDev = input::InputDev;
pub type PowerDev = power::PowerDev;

/// Flush statistics for the status report: count, total and longest time in microseconds,
/// the last full-screen flush.
pub static FLUSH_COUNT: AtomicU32 = AtomicU32::new(0);
pub static FLUSH_US_TOTAL: AtomicU32 = AtomicU32::new(0);
pub static FLUSH_US_MAX: AtomicU32 = AtomicU32::new(0);
pub static FLUSH_US_FULL: AtomicU32 = AtomicU32::new(0);

/// The I2C bus, shared by the tasks of both cores.
pub type I2cBus = Mutex<CriticalSectionRawMutex, I2c<'static, Async>>;

/// The locked bus as `embedded-hal-async` I2C for a driver, through esp-hal's own `write_async`
/// and `write_read_async`: their transaction code is in the image once, whatever the driver.
#[allow(dead_code)] // (for drivers that borrow the locked bus)
pub struct Locked<'a>(pub &'a mut I2c<'static, Async>);

impl embedded_hal_async::i2c::ErrorType for Locked<'_> {
    type Error = esp_hal::i2c::master::Error;
}

impl embedded_hal_async::i2c::I2c for Locked<'_> {
    async fn write(&mut self, address: u8, bytes: &[u8]) -> Result<(), Self::Error> {
        self.0.write_async(address, bytes).await
    }
    async fn write_read(
        &mut self,
        address: u8,
        bytes: &[u8],
        buffer: &mut [u8],
    ) -> Result<(), Self::Error> {
        self.0.write_read_async(address, bytes, buffer).await
    }
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [embedded_hal_async::i2c::Operation<'_>],
    ) -> Result<(), Self::Error> {
        embedded_hal_async::i2c::I2c::transaction(&mut *self.0, address, operations).await
    }
}

/// One device's handle on the shared bus (locks it for one transaction).
#[allow(dead_code)] // (for drivers that own their bus)
#[derive(Clone, Copy)]
pub struct I2cDev(pub &'static I2cBus);

impl embedded_hal_async::i2c::ErrorType for I2cDev {
    type Error = esp_hal::i2c::master::Error;
}

impl embedded_hal_async::i2c::I2c for I2cDev {
    async fn transaction(
        &mut self,
        address: u8,
        operations: &mut [embedded_hal_async::i2c::Operation<'_>],
    ) -> Result<(), Self::Error> {
        let mut bus = self.0.lock().await;
        embedded_hal_async::i2c::I2c::transaction(&mut *bus, address, operations).await
    }
}

/// Drive a power line to "on" or "off" by its active level.
#[allow(dead_code)] // (for boards with power lines on the SoC)
pub(crate) fn set_line(line: &mut esp_hal::gpio::Output<'static>, active_high: bool, on: bool) {
    line.set_level((on == active_high).into());
}

/// What `init` hands to `main`.
pub struct Board {
    pub display: Panel,
    pub input: InputDev,
    pub mic: Mic,
    pub speaker: Speaker,
    /// The board's own tasks on the APP core (the codec's audio engine).
    pub app_core: AppCore,
    pub power: PowerDev,
    pub rtc: Rtc,
    /// The radio (its driver: esp-radio).
    #[cfg(not(board_coprocessor = "esp32c6"))]
    pub wifi: esp_hal::peripherals::WIFI<'static>,
    /// The WiFi co-processor (its driver: `esphost`).
    #[cfg(board_coprocessor = "esp32c6")]
    pub wifi: Coprocessor,
    pub flash: FLASH<'static>,
    pub cpu_ctrl: CPU_CTRL<'static>,
    pub sw_int1: esp_hal::peripherals::FROM_CPU_INTR1<'static>,
    /// The receive side of the console's port: the debug console.
    pub console: ConsoleRx,
    /// Bytes of PSRAM mapped.
    pub psram_bytes: usize,
    /// The RTC watchdog (see `main`: fed while both cores run their tasks).
    pub wdt: esp_hal::rtc_cntl::Rtc<'static>,
    /// The I2C bus, for the bring-up console.
    #[cfg(feature = "bringup")]
    pub i2c: &'static I2cBus,
}

/// An I2C bus from the board's description (`khz` 0, a board without one: the peripheral without
/// pins, nothing on it).
fn i2c_bus(w: &table::I2cWires) -> I2c<'static, Async> {
    let khz = if w.khz == 0 { 100 } else { w.khz as u32 };
    let i2c = I2c::new(
        desc::i2c(w.port),
        // A deadline for every transfer: esp-hal's future completes on an interrupt only, and
        // without one a stuck bus or a lost interrupt parks the bus mutex (touch, backlight,
        // battery, codec) for ever. On a time-out the driver sends nine clocks and a STOP
        // and resets the peripheral.
        esp_hal::i2c::master::Config::default()
            .with_frequency(Rate::from_khz(khz))
            .with_software_timeout(esp_hal::i2c::master::SoftwareTimeout::Transaction(
                esp_hal::time::Duration::from_millis(50),
            )),
    )
    .unwrap();
    match (desc::opt_pin(w.sda), desc::opt_pin(w.scl)) {
        (Some(sda), Some(scl)) => i2c.with_sda(sda).with_scl(scl).into_async(),
        _ => i2c.into_async(),
    }
}

/// Bring the board up on the PRO core: its power lines, heaps, PSRAM, the RTOS time base,
/// the PMIC's power-up, buses, screen, input, audio.
pub async fn init() -> Board {
    #[allow(unused_mut)] // (an RGB panel's set-up borrows pins the stream takes next)
    let mut p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // ---- the SoC's power lines first, at their power-up levels (a battery latch: on
    // battery the board runs only while its key is held until here)
    #[allow(unused_variables, unused_mut)]
    let mut lines = desc::power_lines!(p);
    soc::before_heaps();
    let psram_bytes = soc::heaps(p.PSRAM);
    #[cfg(board_soc = "esp32p4")]
    soc::entropy(p.RNG, p.ADC1);

    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);

    // ---- I2C (a board without one: the peripheral without pins, nothing on it)
    let i2c = i2c_bus(&board().wires.i2c);
    let bus: &'static I2cBus = mk_static!(I2cBus, Mutex::new(i2c));
    lines::set_bus(0, bus);
    // ---- a second I2C bus, for parts with lines (an LED driver)
    #[cfg(board_i2c_aux = "lines")]
    if board().wires.i2caux.khz != 0 {
        let aux = Mutex::new(i2c_bus(&board().wires.i2caux));
        lines::set_bus(1, mk_static!(I2cBus, aux));
    }

    // ---- the power-up sequence: PMIC rails, lines, resets (a GT911's INT picks its address
    // while its reset ends)
    #[cfg(any(board_input = "touch", board_input = "both"))]
    let touch_int = touch::strapped();
    #[cfg(all(board_pmic = "axp192", board_pmic = "axp2101"))]
    let known = desc::know_power_chip(bus).await;
    #[cfg(not(all(board_pmic = "axp192", board_pmic = "axp2101")))]
    let known = true;
    if known {
        lines::power_up(&mut lines).await;
    }

    // ---- screen
    let display = display::init(
        bus,
        #[cfg(board_soc = "esp32")]
        p.DMA_SPI3,
        #[cfg(board_soc = "esp32s3")]
        p.DMA_CH2,
        #[cfg(board_soc = "esp32s3")]
        p.DMA_CH3,
        #[cfg(board_display = "dsi")]
        (p.MIPI_DSI, p.VDMA_CH0),
        #[cfg(any(board_display = "ssd16xx", board_display = "ssd2683"))]
        desc::role_line!(lines, screen_supply),
    )
    .await;

    // ---- input: the touch chip on the board's I2C bus or on its own
    #[cfg(any(board_input = "touch", board_input = "both"))]
    let touch = touch::find(bus, touch_int);
    #[cfg(any(board_input = "keys", board_input = "both"))]
    let keys = keys::Keys::new(
        desc::role_line!(lines, led),
        desc::role_line!(lines, latch),
    );
    // (an image of touch boards: every one has it)
    #[cfg(board_input = "touch")]
    let input = touch.unwrap();
    #[cfg(board_input = "keys")]
    let input = keys;
    // (some of the image's boards may have none)
    #[cfg(board_input = "both")]
    let keys = (board().keys.count > 0).then_some(keys);
    #[cfg(board_input = "both")]
    let input = input::Both { touch, keys };

    // ---- audio
    let lock: &'static DuplexLock = mk_static!(DuplexLock, DuplexLock::new(caps().audio.full_duplex));
    #[cfg(board_audio = "pdm-i2s")]
    let pins = {
        let w = &board().wires;
        audio::Pins {
            clk: desc::pin(w.mic.ws),
            din: desc::pin(w.mic.din),
            bclk: desc::pin(w.audio.bclk),
            dout: desc::pin(w.audio.dout),
        }
    };
    #[cfg(board_audio = "pdm-i2s")]
    let (mic, speaker, app_core) = audio::init(
        audio::Parts {
            mic_i2s: p.I2S0,
            mic_dma: p.DMA_I2S0,
            spk_i2s: p.I2S1,
            spk_dma: p.DMA_I2S1,
            pins,
        },
        // (one for each direction: the microphone switches it off)
        [desc::role_line!(lines, amp), desc::role_line!(lines, amp)],
        lock,
    );
    #[cfg(board_audio = "codec")]
    let (mic, speaker, app_core) = {
        let w = &board().wires;
        audio::init(
            audio::Parts {
                i2s: desc::i2s(w.audio.port),
                dma: p.DMA_CH0,
                mclk: desc::opt_pin(w.audio.mclk),
                bclk: desc::pin(w.audio.bclk),
                ws: desc::pin(w.audio.ws),
                dout: desc::pin(w.audio.dout),
                din: desc::opt_pin(w.audio.din),
                #[cfg(board_mic_port = "own")]
                mic: desc::opt_pin(w.mic.din).map(|din| audio::MicPort {
                    i2s: desc::i2s(w.mic.port),
                    dma: p.DMA_CH1,
                    mclk: desc::opt_pin(w.mic.mclk),
                    bclk: desc::opt_pin(w.mic.bclk),
                    ws: desc::pin(w.mic.ws),
                    din,
                }),
                supply: desc::role_line!(lines, audio_supply),
                amp: desc::role_line!(lines, amp),
            },
            I2cDev(bus),
            lock,
        )
    };

    #[cfg(not(any(board_audio = "pdm-i2s", board_audio = "codec")))]
    let (mic, speaker, app_core) = {
        let _ = lock;
        (audio::Mic, audio::Speaker, audio::AppCore)
    };

    // ---- battery without a PMIC: an ADC behind a divider
    let power = power::BoardPower {
        bus,
        vibration: desc::role_line!(lines, vibration),
        #[cfg(board_backlight = "pwm")]
        backlight: match board().backlight {
            table::Backlight::Pwm { high } => {
                Some(power::backlight_pwm(p.LEDC, desc::pin(board().wires.light), high))
            }
            _ => None,
        },
        #[cfg(board_backlight = "panel")]
        panel: display.brightness(),
        #[cfg(board_battery = "adc")]
        adc: power::AdcBattery::new(),
    };

    #[cfg(board_coprocessor = "esp32c6")]
    let wifi = {
        let w = &board().wires.wifi;
        let data = w.data.map(desc::pin);
        soc::coprocessor(
            p.SDHOST,
            desc::pin(w.clk),
            desc::pin(w.cmd),
            data,
            desc::pin(w.enable),
        )
    };

    #[cfg(not(board_soc = "esp32s3"))]
    let console = esp_hal::uart::UartRx::new(p.UART0, esp_hal::uart::Config::default())
        .unwrap()
        .with_rx(desc::pin(board().wires.uart_rx))
        .into_async();
    #[cfg(board_soc = "esp32s3")]
    let console = match uart_console() {
        #[cfg(board_console = "uart")]
        true => {
            let rx = esp_hal::uart::UartRx::new(p.UART0, esp_hal::uart::Config::default())
                .unwrap()
                .with_rx(desc::pin(board().wires.uart_rx));
            ConsoleRx::Uart(rx.into_async())
        }
        _ => {
            let usb = esp_hal::usb::usb_serial_jtag::UsbSerialJtag::new(p.USB_DEVICE);
            ConsoleRx::Usb(usb.into_async().split().0)
        }
    };

    Board {
        display,
        input,
        mic,
        speaker,
        app_core,
        power,
        rtc: Rtc { bus },
        #[cfg(not(board_coprocessor = "esp32c6"))]
        wifi: p.WIFI,
        #[cfg(board_coprocessor = "esp32c6")]
        wifi,
        flash: p.FLASH,
        cpu_ctrl: p.CPU_CTRL,
        sw_int1: p.FROM_CPU_INTR1,
        console,
        psram_bytes,
        wdt: esp_hal::rtc_cntl::Rtc::new(p.RTC_TIMER),
        #[cfg(feature = "bringup")]
        i2c: bus,
    }
}

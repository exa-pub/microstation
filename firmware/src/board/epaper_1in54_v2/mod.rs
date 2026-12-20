//! Waveshare ESP32-S3-ePaper-1.54 (V2: ESP32-S3-PICO-1-N8R8, 8 MB flash, 8 MB octal PSRAM).
//!
//! | Function | Chip | Wiring (GPIO) |
//! | --- | --- | --- |
//! | e-paper 200x200 b/w | SSD1681 | SPI2: SCK 12, MOSI 13, CS 11, D/C 10, RST 9, BUSY 8; panel supply 6 (low = on) |
//! | buttons | — | BOOT = 0, PWR = 18, both low when pressed |
//! | I2C | — | SDA 47, SCL 48: ES8311 0x18, PCF85063A 0x51, SHTC3 0x70 (unused) |
//! | audio | ES8311 + NS4150B | I2S0: MCLK 14, BCLK 15, WS 38, to codec 45, from codec 16; audio supply 42 (low = on), amplifier 46 (high = on) |
//! | battery | ETA6098 charger | latch 17 (high = keep the battery connected), VBAT/2 on 4 (ADC1 channel 3) |
//! | microSD (unused) | — | SDMMC 1-bit: CLK 39, CMD 41, D0 40 |
//! | LED | — | 3 (low = lit; the green half of a two-colour LED, red = the charger) |
//!
//! What each part does for the station:
//!
//! * [`panel`]: the [`Display`](station::platform::Display): `ssd1681::Panel` behind the
//!   RGB565 framebuffer; `prefer_full` makes the next flush a full refresh. Crash screen.
//! * [`keys`]: the buttons (BOOT = `Key::A`, PWR = `Key::B`), key edges stamped with the time
//!   of the edge; the LED (a blink per key-down and for `Power::nudge`); the battery latch
//!   (a long PWR on battery switches the board off).
//! * [`audio`]: the ES8311 on one I2S in both directions at a fixed 24 kHz; the microphone
//!   (16 kHz, with the DAC reference of the same frame) and the speaker (16 or 24 kHz) are
//!   resampled at the edge. Full duplex (`DuplexLock::new(true)`).
//! * here: bring-up of the chip (heaps, PSRAM), `Power` (LED, battery ADC, reboot), the
//!   PCF85063A as the RTC, the USB-Serial-JTAG console.
use core::sync::atomic::AtomicU32;

use halbus::SpiWithCs;
use lipo_gauge::Gauge;
use pcf85063a::Pcf85063;
use ssd1681::panel::{Panel as EpdPanel, PanelConfig};
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, mutex::Mutex};
use embassy_time::{Delay, Duration, Timer};
use esp_hal::{
    Async, Blocking,
    analog::adc::{Adc, AdcCalCurve, AdcConfig, AdcPin, Attenuation},
    clock::CpuClock,
    gpio::{Input, InputConfig, Level, Output, OutputConfig, Pull},
    i2c::master::I2c,
    peripherals::{ADC1, CPU_CTRL, FLASH, GPIO4, WIFI},
    psram::{Psram, PsramConfig, PsramMode, SpiRamFreq},
    spi::{
        Mode,
        master::{Config as SpiConfig, Spi},
    },
    time::Rate,
    timer::timg::TimerGroup,
    usb::usb_serial_jtag::{UsbSerialJtag, UsbSerialJtagRx},
};
use station::platform::{Battery, BoardCaps, DuplexLock, Power};

use crate::{mem, mk_static, fb::FrameBuf};

pub mod audio;
pub mod keys;
pub mod panel;

pub use audio::{Mic, Speaker};
pub use keys::Buttons;
pub use panel::{Epd, crash_screen};

pub const CAPS: BoardCaps = BoardCaps::EPAPER_1IN54_V2;

/// The screens of this board (`uimodel::Frontend`): `ui/epaper`, made for
/// two buttons and a slow panel. BOOT is taken as the upper button (`Paper::upper`, its
/// default); which one is upper on the glass is not confirmed yet (B1).
pub type Frontend = ui_epaper::Paper;

pub const W: usize = 200;
pub const H: usize = 200;

/// The chip id in the header of an application image for this board.
pub const CHIP_ID: u16 = fwupdate::image::CHIP_ESP32S3;
/// Entry 0 of the flash MMU table (`DR_REG_MMU_TABLE`; one table for instruction and data
/// space on the S3): the flash page the first mapped page of the running image comes from.
pub const MMU_TABLE: usize = 0x600C_5000;

/// Flush statistics for the heartbeat line (`main`): count, total and longest time in
/// microseconds, the last full refresh.
pub static FLUSH_COUNT: AtomicU32 = AtomicU32::new(0);
pub static FLUSH_US_TOTAL: AtomicU32 = AtomicU32::new(0);
pub static FLUSH_US_MAX: AtomicU32 = AtomicU32::new(0);
pub static FLUSH_US_FULL: AtomicU32 = AtomicU32::new(0);
/// (the Core2's count of SPI transfers whose completion was lost; none here)
pub static LCD_LOST: AtomicU32 = AtomicU32::new(0);

/// Internal heap in `.bss`, in addition to the bootloader's reclaimed RAM.
const HEAP_STATIC: usize = 112 * 1024;
/// The bootloader's RAM that is free once the application runs (`dram2_seg` of esp-hal's
/// linker script, 72 kB; a little stays for `.dram2_uninit` statics).
const HEAP_RECLAIMED: usize = 64 * 1024;
/// I2C addresses of the codec and the RTC.
pub(crate) const ADDR_ES8311: u8 = 0x18;
const ADDR_PCF85063A: u8 = 0x51;
/// The battery's voltage divider on GPIO4: VBAT / 2.
const BATTERY_DIVIDER: u32 = 2;
/// Panel SPI clock (the controller's write limit is 20 MHz).
const EPD_SPI_HZ: u32 = 10_000_000;

/// Nothing to do on this chip before the runtime starts.
#[inline(always)]
pub fn early_init() {}

/// The names `main` knows the board's devices by.
pub type Panel = Epd;
pub type InputDev = Buttons;
pub type PowerDev = BoardPower;
/// The debug console's receiver.
pub type ConsoleRx = UsbSerialJtagRx<'static, Async>;

/// The I2C bus shared by codec and RTC (used from both cores).
pub type I2cBus = Mutex<CriticalSectionRawMutex, I2c<'static, Async>>;

/// One device's handle on the shared bus (locks it for one transaction).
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

/// What `init` hands to `main`.
pub struct Board {
    pub display: Panel,
    pub input: InputDev,
    pub mic: Mic,
    pub speaker: Speaker,
    /// What the board runs on the APP core besides the station's tasks (the audio engine).
    pub app_core: AppCore,
    pub power: PowerDev,
    pub rtc: Rtc,
    pub wifi: WIFI<'static>,
    pub flash: FLASH<'static>,
    pub cpu_ctrl: CPU_CTRL<'static>,
    pub sw_int1: esp_hal::peripherals::FROM_CPU_INTR1<'static>,
    /// The receive side of the USB-Serial-JTAG port: the debug console.
    pub console: ConsoleRx,
    /// Bytes of PSRAM mapped.
    pub psram_bytes: usize,
    /// The RTC watchdog (see `main`: fed while both cores run their tasks).
    pub wdt: esp_hal::rtc_cntl::Rtc<'static>,
    /// The I2C bus, for the bring-up console.
    #[cfg(feature = "bringup")]
    pub i2c: &'static I2cBus,
}

/// Bring the board up on the PRO core: the battery latch first, heaps, PSRAM, the RTOS time
/// base, rails, panel, buses, audio.
pub async fn init() -> Board {
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    // ---- the battery latch first: on battery the board runs only while PWR is held until here
    let hold = Output::new(p.GPIO17, Level::High, OutputConfig::default());
    let pull_up = InputConfig::default().with_pull(Pull::Up);
    let boot = Input::new(p.GPIO0, pull_up);
    let pwr = Input::new(p.GPIO18, pull_up);
    // LED (low = lit): off
    let led = Output::new(p.GPIO3, Level::High, OutputConfig::default());
    // load switches with their off levels; GPIO46 is a strap with a pull-down: low is its state
    let out = OutputConfig::default();
    let epd_n = Output::new(p.GPIO6, Level::High, out);
    let audio_n = Output::new(p.GPIO42, Level::High, out);
    let pa = Output::new(p.GPIO46, Level::Low, out);

    // A reset drops the USB-Serial-JTAG port; give the host up to 2 s to see it again (its
    // start-of-frame packets) and 0.4 s to open it, so that the boot lines are not lost.
    // (USB_SERIAL_JTAG INT_RAW, bit 1 = SOF received; not on a charger without a host)
    let d = esp_hal::delay::Delay::new();
    let mut sof = false;
    for _ in 0..200 {
        if unsafe { (0x6003_8008 as *const u32).read_volatile() } & 2 != 0 {
            sof = true;
            break;
        }
        d.delay_millis(10);
    }
    if sof {
        d.delay_millis(400);
    }

    // ---- heaps: reclaimed bootloader RAM + a static block (internal), then the PSRAM
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: HEAP_RECLAIMED);
    esp_alloc::heap_allocator!(size: HEAP_STATIC);
    let psram = Psram::new(
        p.PSRAM,
        PsramConfig {
            mode: PsramMode::OctalSpi,
            ram_frequency: SpiRamFreq::Freq80m,
            ..Default::default()
        },
    );
    let (psram_start, psram_bytes) = psram.raw_parts();
    esp_alloc::psram_allocator!(&psram);
    mem::set_external_range(psram_start as usize, psram_bytes);
    mem::reset_watermarks();
    #[cfg(feature = "bringup")]
    mem::tag::init();

    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);

    // ---- panel on SPI2 (no DMA: a refresh moves at most 2 x 5000 bytes)
    let spi = Spi::new(
        p.SPI2,
        SpiConfig::default()
            .with_frequency(Rate::from_hz(EPD_SPI_HZ))
            .with_mode(Mode::_0),
    )
    .unwrap()
    .with_sck(p.GPIO12)
    .with_mosi(p.GPIO13)
    .into_async();
    let cs = Output::new(p.GPIO11, Level::High, out);
    let dc = Output::new(p.GPIO10, Level::Low, out);
    let rst = Output::new(p.GPIO9, Level::Low, out);
    let busy = Input::new(p.GPIO8, pull_up);
    let mut epd_n = epd_n;
    epd_n.set_low();
    Timer::after(Duration::from_millis(10)).await;
    let display = Epd::new(
        EpdPanel::new(
            SpiWithCs::new(spi, cs),
            dc,
            rst,
            busy,
            Delay,
            PanelConfig::default(),
        ),
        FrameBuf::new(W, H),
        epd_n,
    );

    // ---- I2C0: codec and RTC
    let i2c = I2c::new(
        p.I2C0,
        // a deadline for every transfer (as on the Core2: a lost interrupt must not park the
        // bus mutex for ever)
        esp_hal::i2c::master::Config::default()
            .with_frequency(Rate::from_khz(400))
            .with_software_timeout(esp_hal::i2c::master::SoftwareTimeout::Transaction(
                esp_hal::time::Duration::from_millis(50),
            )),
    )
    .unwrap()
    .with_sda(p.GPIO47)
    .with_scl(p.GPIO48)
    .into_async();
    let bus: &'static I2cBus = mk_static!(I2cBus, Mutex::new(i2c));

    // ---- audio: both directions on I2S0, one engine (APP core), one lock for both
    let lock: &'static DuplexLock = mk_static!(DuplexLock, DuplexLock::new(true));
    let app_core = audio::init(
        audio::Parts {
            i2s: p.I2S0,
            dma: p.DMA_CH0,
            mclk: p.GPIO14,
            bclk: p.GPIO15,
            ws: p.GPIO38,
            dout: p.GPIO45,
            din: p.GPIO16,
            audio_n,
            pa,
        },
        I2cDev(bus),
    );
    let (mic, speaker) = (Mic::new(lock), Speaker::new(lock));

    // ---- battery: ADC1 channel 3 (VBAT / 2), 11 dB, calibrated to millivolts at the pin
    let mut adc_cfg = AdcConfig::new();
    let bat =
        adc_cfg.enable_pin_with_cal::<_, AdcCalCurve<ADC1<'static>>>(p.GPIO4, Attenuation::_11dB);
    let adc = Adc::new(p.ADC1, adc_cfg);

    let (console, _) = UsbSerialJtag::new(p.USB_DEVICE).into_async().split();

    Board {
        display,
        input: Buttons::new(boot, pwr, led, hold),
        mic,
        speaker,
        app_core,
        power: BoardPower {
            adc,
            bat,
            gauge: Gauge::new(),
        },
        rtc: Rtc { bus },
        wifi: p.WIFI,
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

/// The board's own tasks on the APP core.
pub struct AppCore {
    engine: audio::Engine,
}

impl AppCore {
    pub(crate) fn new(engine: audio::Engine) -> Self {
        Self { engine }
    }
}

/// Start the board's tasks on the APP core's executor (`main`, next to the station's).
pub fn spawn_app_core(spawner: embassy_executor::Spawner, parts: AppCore) {
    spawner.spawn(audio::engine_task(parts.engine).unwrap());
}

// =============================================================================================
// Power

/// LED, battery, reboot. There is no backlight and no vibration motor.
pub struct BoardPower {
    adc: Adc<'static, ADC1<'static>, Blocking>,
    bat: AdcPin<GPIO4<'static>, ADC1<'static>, AdcCalCurve<ADC1<'static>>>,
    gauge: Gauge,
}

impl Power for BoardPower {
    async fn set_backlight(&mut self, _percent: u8) {}
    async fn set_vibration(&mut self, _on: bool) {}

    /// The LED blinks (the keys task owns it).
    async fn nudge(&mut self) {
        keys::blink(keys::NUDGE_MS);
    }

    /// The voltage at the cell from the ADC (no gauge, no charger status). Without a battery
    /// the pin reads the charger's output (about 4.2 V): "full". `charging` is "above
    /// 4.25 V", i.e. only while the charger pushes current.
    async fn battery(&mut self) -> Option<Battery> {
        let mut sum = 0u32;
        for _ in 0..8 {
            sum += nb::block!(self.adc.read_oneshot(&mut self.bat)).ok()? as u32;
        }
        let r = self
            .gauge
            .update(sum / 8 * BATTERY_DIVIDER)?;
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

// =============================================================================================
// PCF85063A

/// The RTC (supplied from 3V3 or the battery) as a source and sink of Unix time.
#[derive(Clone, Copy)]
pub struct Rtc {
    bus: &'static I2cBus,
}

impl Rtc {
    /// Unix time, if the clock has been set and its oscillator has not stopped since.
    pub async fn read(&self) -> Option<u64> {
        Pcf85063::new(I2cDev(self.bus), ADDR_PCF85063A)
            .read_unix()
            .await
            .ok()
            .flatten()
    }

    pub async fn write(&self, unix: u64) {
        let mut rtc = Pcf85063::new(I2cDev(self.bus), ADDR_PCF85063A);
        if let Err(e) = rtc.set_unix(unix).await {
            log::warn!("rtc: write: {e}");
        }
    }
}

// =============================================================================================
// bring-up: what the shared console reads of a board

/// (the Core2's panel transfer counters; the e-paper panel has none)
#[cfg(feature = "bringup")]
pub static LCD_XFERS: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "bringup")]
pub static LCD_FB_BYTES: AtomicU32 = AtomicU32::new(0);

/// The microphone driver's numbers for the console (`rec`, `mic`, `hear`): the overruns are the
/// audio engine's DMA restarts; there is no raw view in front of a DC blocker on this board.
#[cfg(feature = "bringup")]
pub mod micdbg {
    use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

    pub use super::audio::RESTARTS as OVERRUNS;
    pub static GAP_MAX_MS: AtomicU32 = AtomicU32::new(0);

    pub struct Raw {
        pub n: u32,
        pub reads: u32,
        pub read_max: u32,
        pub min: i32,
        pub max: i32,
        pub sum: i64,
        pub head: [u8; 32],
    }

    pub fn reset() {
        GAP_MAX_MS.store(0, Relaxed);
    }

    pub fn get() -> Raw {
        Raw {
            n: 0,
            reads: 0,
            read_max: 0,
            min: 0,
            max: 0,
            sum: 0,
            head: [0; 32],
        }
    }
}

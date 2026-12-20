//! M5Stack Core2 v1.3 (ESP32-D0WDQ6-V3, 16 MB flash, 8 MB PSRAM of which 4 MB are mapped).
//!
//! | Function | Chip | Wiring |
//! | --- | --- | --- |
//! | Power, backlight, LCD/touch reset, speaker enable, vibration, LED, battery | AXP192 | I2C0 0x34 (SDA 21, SCL 22) |
//! | LCD 320x240 | ILI9342C | SPI3: SCK 18, MOSI 23, MISO 38, CS 5, DC 15 (reset: AXP192 GPIO4) |
//! | Touch (+ the A/B/C zone below the screen) | FT6336U | I2C0 0x38, INT 39 (active low, level) |
//! | Microphone | SPM1423 (PDM) | I2S0: CLK 0, DATA 34 |
//! | Speaker | NS4168 | I2S1: BCLK 12, LRCK 0, DOUT 2 (enable: AXP192 GPIO2) |
//! | RTC | BM8563 | I2C0 0x51 |
//! | IMU (unused) | BMI270 | I2C0 0x68 |
//! | microSD (unused yet) | — | SPI3 with CS 4 |
//!
//! GPIO0 is the speaker's LRCK and the microphone's clock: audio is half-duplex. Both I2S
//! drivers are built once; switching re-routes GPIO0 in the GPIO matrix.
//!
//! One file per chip: [`power`], [`rtc`], [`lcd`] (and the crash screen), [`touch`], [`audio`];
//! here: bring-up of the chip (heaps, PSRAM, buses) and the board's constants.
use embassy_sync::{blocking_mutex::raw::CriticalSectionRawMutex, mutex::Mutex};
use esp_hal::{
    Async,
    clock::CpuClock,
    gpio::{Input, InputConfig, Level, Output, OutputConfig},
    i2c::master::I2c,
    i2s::master::{Channels, DataFormat, I2s, PdmConfig, PdmRxConfig, PdmSlotMode, TdmConfig},
    peripherals::{CPU_CTRL, FLASH, Peripherals, WIFI},
    psram::{Psram, PsramConfig, PsramVaddrMode},
    spi::master::Spi,
    time::Rate,
    timer::timg::TimerGroup,
};
use station::platform::{AudioCaps, BoardCaps, DuplexLock};

use crate::{fb::FrameBuf, mem, mk_static};

mod audio;
mod lcd;
mod power;
mod rtc;
mod touch;

use audio::{gpio0_route, speaker_base_div};
#[cfg(feature = "bringup")]
pub use audio::micdbg;
pub use audio::{Mic, Speaker};
#[cfg(feature = "bringup")]
pub use lcd::{LCD_FB_BYTES, LCD_XFERS};
pub use lcd::{
    FLUSH_COUNT, FLUSH_US_FULL, FLUSH_US_MAX, FLUSH_US_TOTAL, LCD_LOST, Lcd, crash_screen,
};
pub use power::Axp;
pub use rtc::Rtc;
pub use touch::Touch;

pub const CAPS: BoardCaps = BoardCaps {
    audio: AudioCaps {
        // what the drivers below are configured for
        mic_rates: &[AUDIO_RATE],
        speaker_rates: SPEAKER_RATES,
        ..BoardCaps::CORE2_V13.audio
    },
    ..BoardCaps::CORE2_V13
};

/// The screens of this board (`uimodel::Frontend`): `ui/touch-rect`.
pub type Frontend = ui_touch_rect::Ui;

pub const W: usize = 320;
pub const H: usize = 240;

/// The chip id in the header of an application image for this board.
pub const CHIP_ID: u16 = fwupdate::image::CHIP_ESP32;
/// Entry 0 of the flash MMU table (`DPORT_PRO_FLASH_MMU_TABLE`): the flash page the first
/// mapped page of the running image comes from, i.e. which slot it was started from.
pub const MMU_TABLE: usize = 0x3FF1_0000;
/// Rows below the screen on the touch panel: the three "buttons".
const TOUCH_H: u16 = 280;

const AXP192: u8 = 0x34;
const FT6336U: u8 = 0x38;
const BM8563: u8 = 0x51;

pub const AUDIO_RATE: u32 = 16_000;
/// What the speaker's I2S clock can be set to when a playback opens. A call is 24 kHz on the
/// wire and is played as it arrives (docs/decisions/call-audio-rates.md).
const SPEAKER_RATES: &[u32] = &[AUDIO_RATE, 24_000];
/// bytes per DMA descriptor of the microphone ring: 10 ms of 16-bit mono
const MIC_CHUNK: usize = 320;
/// Descriptors of the microphone ring: 320 ms. Measured on the board: with the UI on the same
/// core, showing the sound receiver's screen keeps the audio task waiting for 150 ms (100 ms for
/// the QR code, 47 ms for the frame), and a ring of 160 ms overran every time.
const MIC_RING: usize = 32;
/// Bytes dropped when a capture starts: 10 ms. The PDM filter starts with a burst of eight
/// samples up to a quarter of full scale (measured: -8771, -319, 3270, -7721, 650, ...).
const MIC_SETTLE: usize = MIC_CHUNK;
/// bytes per DMA descriptor of the speaker ring: 32 ms of 16-bit stereo frames
const SPK_CHUNK: usize = 2048;
/// SPI DMA bounce buffer (internal RAM; DMA cannot read PSRAM on the ESP32): two descriptors
const LCD_BOUNCE: usize = 2 * 4092;
/// The part of the PSRAM window each CPU's cache serves in the `LowHigh` address mode.
const PSRAM_HALF: usize = 2 * 1024 * 1024;
/// Internal heap in `.bss` in addition to the reclaimed bootloader RAM. 40 kB: the speaker's
/// queue of 24 blocks (`station::Shared::pcm_out`) took 4 kB of static memory, and the main
/// stack — what is left of the RAM — keeps its size. (A bring-up build's console and its
/// buffers take another 13 kB of static memory, which also comes out of this heap: with it
/// taken from the main stack, the bring-up build of 2026-12-09 overflowed that stack 3 s into
/// a call's set-up.)
/// 39 kB since rc4: after a call the emulator's check found 8144 B of the main stack unused,
/// 48 B less than the 8 kB it asks for (rc3: 8.6 kB; a call's deepest moment had become
/// 0.5 kB deeper). The kilobyte comes from here: the heap's low-water mark on a board is
/// 28 kB and more.
const HEAP_STATIC: usize = if cfg!(feature = "bringup") {
    26 * 1024
} else {
    39 * 1024
};

pub type I2cBus = Mutex<CriticalSectionRawMutex, I2c<'static, Async>>;

/// First statement on each core. esp-hal's interrupt entry saves the FPU registers and nothing
/// ever enables the coprocessor; silicon evidently has it enabled after reset (an m5emu without
/// its CPENABLE fix has not). Writing 1 is what the chip has anyway.
#[inline(always)]
pub fn early_init() {
    unsafe { core::arch::asm!("wsr.cpenable {0}", "rsync", in(reg) 1u32) };
}

/// The names `main` knows the board's devices by.
pub type Panel = Lcd;
pub type InputDev = Touch;
pub type PowerDev = Axp;
/// The debug console's receiver.
pub type ConsoleRx = esp_hal::uart::UartRx<'static, Async>;

/// What the board runs on the APP core besides the station's tasks: nothing.
pub struct AppCore;

/// Start the board's tasks on the APP core's executor (none on this board).
pub fn spawn_app_core(_spawner: embassy_executor::Spawner, _parts: AppCore) {}

/// What `init` hands to `main`.
pub struct Board {
    pub display: Panel,
    pub input: InputDev,
    pub mic: Mic,
    pub speaker: Speaker,
    /// The board's own tasks on the APP core (none).
    pub app_core: AppCore,
    pub power: PowerDev,
    pub rtc: Rtc,
    pub wifi: WIFI<'static>,
    pub flash: FLASH<'static>,
    pub cpu_ctrl: CPU_CTRL<'static>,
    pub sw_int1: esp_hal::peripherals::FROM_CPU_INTR1<'static>,
    /// The receive side of the log UART (UART0, GPIO3): the debug console.
    pub console: ConsoleRx,
    /// Bytes of PSRAM mapped.
    pub psram_bytes: usize,
    /// The RTC watchdog (see `main`: fed while both cores run their tasks).
    pub wdt: esp_hal::rtc_cntl::Rtc<'static>,
    /// The I2C bus, for the bring-up console.
    #[cfg(feature = "bringup")]
    pub i2c: &'static I2cBus,
}

/// Bring the board up on the PRO core: clocks, heaps, the RTOS time base, power rails, panel.
pub async fn init() -> Board {
    let p: Peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));

    // ---- heaps: reclaimed bootloader RAM + a static block (internal), PSRAM as the third region
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 98768);
    esp_alloc::heap_allocator!(size: HEAP_STATIC);
    let psram = Psram::new(
        p.PSRAM,
        PsramConfig {
            psram_vaddr_mode: PsramVaddrMode::LowHigh,
            ..Default::default()
        },
    );
    let (psram_start, psram_bytes) = psram.raw_parts();
    // A test image can pretend that less PSRAM is mapped (STATION_PSRAM_LIMIT, bytes).
    let psram_bytes = match option_env!("STATION_PSRAM_LIMIT").and_then(|v| v.parse::<usize>().ok())
    {
        Some(limit) => psram_bytes.min(limit),
        None => psram_bytes,
    };
    // The window's lower 2 MiB go through the PRO CPU's cache, the upper 2 MiB through the APP
    // CPU's (`LowHigh`). The lower half is the PSRAM heap from now on; the upper half becomes the
    // APP core's heap once that core runs (`mem::open_app_half`): its cache is off until then.
    let low = psram_bytes.min(PSRAM_HALF);
    // SAFETY: the region is the mapped PSRAM's lower half, given to the heap once
    unsafe {
        esp_alloc::HEAP.add_region(esp_alloc::HeapRegion::new(
            psram_start,
            low,
            esp_alloc::MemoryCapability::External.into(),
        ));
    }
    mem::set_app_half(psram_start as usize + low, psram_bytes - low);
    mem::set_external_range(psram_start as usize, psram_bytes);
    mem::reset_watermarks();
    #[cfg(feature = "bringup")]
    mem::tag::init();

    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);

    // ---- I2C0 + AXP192: rails, resets, backlight
    let i2c = I2c::new(
        p.I2C0,
        // A deadline for every transfer: esp-hal's future completes on an interrupt only, and
        // without one a stuck bus or a lost interrupt parks the bus mutex (touch, backlight,
        // battery, speaker enable) for ever. On a time-out the driver sends nine clocks and a
        // STOP and resets the peripheral.
        esp_hal::i2c::master::Config::default()
            .with_frequency(Rate::from_khz(400))
            .with_software_timeout(esp_hal::i2c::master::SoftwareTimeout::Transaction(
                esp_hal::time::Duration::from_millis(50),
            )),
    )
    .unwrap()
    .with_sda(p.GPIO21)
    .with_scl(p.GPIO22)
    .into_async();
    let bus: &'static I2cBus = mk_static!(I2cBus, Mutex::new(i2c));
    let power = Axp { bus };
    power.init().await;

    // ---- LCD on SPI3 with DMA. The DMA buffers are statics in internal RAM.
    let (dma_rx, dma_tx) = (
        esp_hal::dma_rx_buffer!(4).unwrap(),
        esp_hal::dma_tx_buffer!(LCD_BOUNCE).unwrap(),
    );
    let spi = Spi::new(
        p.SPI3,
        esp_hal::spi::master::Config::default().with_frequency(Rate::from_mhz(40)),
    )
    .unwrap()
    .with_sck(p.GPIO18)
    .with_mosi(p.GPIO23)
    .with_miso(p.GPIO38)
    .with_dma(p.DMA_SPI3)
    .with_buffers(dma_rx, dma_tx)
    .into_async();
    let cs = Output::new(p.GPIO5, Level::High, OutputConfig::default());
    let dc = Output::new(p.GPIO15, Level::High, OutputConfig::default());
    let mut display = Lcd {
        drv: ili9342c::Ili9342c::new(lcd::LcdSpi(spi), cs, dc),
        fb: FrameBuf::new(W, H),
    };
    display.init().await;

    let touch = Touch {
        bus,
        int: Input::new(p.GPIO39, InputConfig::default()),
    };

    // ---- audio: both drivers get GPIO0; only one of them is routed to it at any time
    let lock: &'static DuplexLock = mk_static!(DuplexLock, DuplexLock::new(false));
    let gpio0_again = unsafe { p.GPIO0.clone_unchecked() };
    // Microphone: PDM RX on I2S0 (the only controller with the PDM->PCM filter). Clock 64 x fs.
    let rx = I2s::new_pdm(
        p.I2S0,
        p.DMA_I2S0,
        PdmConfig::rx_only(PdmRxConfig::new_pcm_default(
            Rate::from_hz(AUDIO_RATE),
            PdmSlotMode::Mono,
        )),
    )
    .unwrap()
    .into_async()
    .i2s_rx
    .with_clk(p.GPIO0)
    .with_din(p.GPIO34)
    .build();
    let route_mic = gpio0_route();
    // Speaker: I2S1 TX, stereo frames with the sample in both slots (no half-word order to get
    // wrong in the 16-bit dual FIFO layout; the NS4168 picks a slot by its CTRL pin).
    let tx = I2s::new(
        p.I2S1,
        p.DMA_I2S1,
        TdmConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(AUDIO_RATE))
            .with_data_format(DataFormat::Data16Channel16)
            .with_channels(Channels::STEREO),
    )
    .unwrap()
    .into_async()
    .i2s_tx
    .with_bclk(p.GPIO12)
    .with_ws(gpio0_again)
    .with_dout(p.GPIO2)
    .build();
    let route_spk = gpio0_route();
    let mic = Mic {
        rx: Some(rx),
        buf: Some(esp_hal::dma_rx_stream_buffer!(
            MIC_RING * MIC_CHUNK,
            MIC_CHUNK
        )),
        power,
        lock,
        route: route_mic,
    };
    let speaker = Speaker {
        tx: Some(tx),
        buf: Some(esp_hal::dma_tx_stream_buffer!(4 * SPK_CHUNK, SPK_CHUNK)),
        power,
        lock,
        route: route_spk,
        volume: 60,
        rate: AUDIO_RATE,
        base_div: speaker_base_div(),
    };

    // esp-println writes the log to UART0's transmitter directly; this only adds the receiver
    let console = esp_hal::uart::UartRx::new(p.UART0, esp_hal::uart::Config::default())
        .unwrap()
        .with_rx(p.GPIO3)
        .into_async();

    Board {
        console,
        display,
        input: touch,
        mic,
        speaker,
        app_core: AppCore,
        power,
        rtc: Rtc { bus },
        wifi: p.WIFI,
        flash: p.FLASH,
        cpu_ctrl: p.CPU_CTRL,
        sw_int1: p.FROM_CPU_INTR1,
        psram_bytes,
        wdt: esp_hal::rtc_cntl::Rtc::new(p.RTC_TIMER),
        #[cfg(feature = "bringup")]
        i2c: bus,
    }
}

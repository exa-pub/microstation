//! The bring-up image of a chip without the station's radio (`station-bare`; today the
//! ESP32-P4, whose WiFi is an ESP32-C6 behind ESP-Hosted, not written yet).
//!
//! What it proves on a new chip: the SoC comes up (clocks, both heaps, the PSRAM), the RTOS
//! runs both cores, the flash holds the settings store, and the station's core runs its tasks
//! without screen, audio and network: the PRO core's app task (WiFi flow, settings) and the
//! APP core's UI task, whose routes go to the log. Never shipped.
//!
//! It reuses the station binary's generic modules (`src/mem.rs`, `src/platform/*`) by path:
//! nothing in them knows which binary includes them.
#![no_std]
#![no_main]

extern crate alloc;
// the panic handler: esp-backtrace's (message and backtrace on the console, then a reset)
use esp_backtrace as _;

mod assemble;
// (the station binary's helpers this image has no use for stay unused)
#[allow(dead_code)]
#[path = "../mem.rs"]
mod mem;
mod offline;
#[path = "../stack.rs"]
mod stack;

mod platform;

use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Timer};
use station::{AppParts, Config, Shared, platform::Platform};

use crate::platform::{
    clock::EspClock,
    flash::{DataFlash, SafeFlash},
    input::{ChannelInject, ChannelInput},
    kv::FlashKv,
    sys::{EspRng, EspSys},
};

esp_bootloader_esp_idf::esp_app_desc!(
    platform::update::FW_VERSION_TEXT,
    env!("CARGO_PKG_NAME"),
    esp_bootloader_esp_idf::BUILD_TIME,
    esp_bootloader_esp_idf::BUILD_DATE,
    esp_bootloader_esp_idf::ESP_IDF_COMPATIBLE_VERSION,
    esp_bootloader_esp_idf::MMU_PAGE_SIZE,
    0,
    u16::MAX,
    esp_bootloader_esp_idf::SECURE_VERSION
);

#[macro_export]
macro_rules! mk_static {
    ($t:ty, $val:expr) => {{
        static CELL: static_cell::StaticCell<$t> = static_cell::StaticCell::new();
        CELL.uninit().write($val)
    }};
}

/// Milliseconds since start in front of every log line.
#[unsafe(no_mangle)]
pub extern "Rust" fn _esp_println_timestamp() -> u64 {
    esp_hal::time::Instant::now()
        .duration_since_epoch()
        .as_millis()
}

static SHARED: Shared = Shared::new();
static CAPS: station::platform::BoardCaps = assemble::CAPS;
const CORE1_STACK: usize = 28 * 1024;

/// The platform as one bundle of types for `station`: the board's own where there are any,
/// `offline` where the image has none (no radio, no screen, no power controller).
struct Bare;

impl Platform for Bare {
    type Wifi = offline::NoWifi;
    type Kv = FlashKv;
    type Clock = EspClock;
    type Rng = EspRng;
    type Power = offline::NoPower;
    type Net = offline::NoNet;
    type Sys = EspSys;
    type Flash = DataFlash;
    type Screen = offline::NoScreen;
    type Inject = ChannelInject;
    type UpdateFlash = SafeFlash;
    type PageBuf = alloc::boxed::Box<fwupdate::PageBuf>;
    type Frontend = offline::LogUi;
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_println::logger::init_logger_from_env();
    let (stack_lo, stack_hi) = stack::main_stack();
    unsafe { stack::paint(stack_lo, 64) };
    let b = assemble::init();
    log::info!(
        "boot: {} ({}) up at t={} ms; bring-up image; internal heap {} B, PSRAM {} B, main stack {} B",
        CAPS.name,
        CAPS.chip,
        Instant::now().as_millis(),
        mem::internal_free(),
        b.psram_bytes,
        stack_hi - stack_lo
    );
    mem::report("boot");
    let cause = esp_hal::rtc_cntl::reset_reason(esp_hal::system::Cpu::ProCpu);
    platform::sys::note_reset(cause);
    log::info!("boot: reset cause {cause:?}{}", platform::sys::last_reset_note());

    // ---- APP core: the UI task (routes to the log) and the flash's hold task
    static mut APP_STACK: esp_hal::system::Stack<CORE1_STACK> = esp_hal::system::Stack::new();
    // SAFETY: taken once, here
    let app_stack = unsafe { &mut *core::ptr::addr_of_mut!(APP_STACK) };
    esp_rtos::start_second_core(b.cpu_ctrl, b.sw_int1, app_stack, move || {
        log::info!("boot: APP core up");
        let executor = mk_static!(
            esp_rtos::embassy::Executor,
            esp_rtos::embassy::Executor::new()
        );
        executor.run(|spawner| {
            spawner.spawn(ui_task().unwrap());
            spawner.spawn(platform::flash::hold_task().unwrap());
        })
    });
    mem::report("2 cores");

    // ---- the station's core, offline
    let kv = FlashKv::new(b.flash).expect("no usable `kv` partition");
    let parts = AppParts::<Bare> {
        wifi: offline::NoWifi,
        kv,
        clock: EspClock { rtc: assemble::Rtc },
        rng: EspRng(esp_hal::rng::Rng::new()),
        power: offline::NoPower,
        net: offline::NoNet,
        sys: EspSys,
        flash: DataFlash::new().expect("no `storage` partition"),
        screen: offline::NoScreen,
        inject: ChannelInject,
        update: None,
    };
    spawner.spawn(app_task(parts).unwrap());
    mem::report("tasks");

    // ---- housekeeping: a heartbeat with both heaps and the main stack's high-water mark
    let mut n = 0u32;
    loop {
        Timer::after(Duration::from_secs(if n < 6 { 5 } else { 30 })).await;
        n += 1;
        mem::report("idle");
        if n % 4 == 1 {
            log::info!(
                "stack: main {} of {} B used",
                stack::used(stack_lo, stack_hi, 64),
                stack_hi - stack_lo
            );
        }
    }
}

#[embassy_executor::task]
async fn app_task(parts: AppParts<Bare>) {
    // no cloud and no updates: both need the network
    let cfg: &'static Config = mk_static!(
        Config,
        Config {
            build_unix: env!("STATION_BUILD_UNIX").parse().unwrap_or(0),
            cloud: None,
            ..Config::default()
        }
    );
    let station = alloc::boxed::Box::pin(station::app_task(&SHARED, &CAPS, cfg, parts));
    log::info!("boot: station future {} B", core::mem::size_of_val(&*station));
    let exit = station.await;
    log::warn!("station ended: {exit:?}");
    esp_hal::system::software_reset()
}

#[embassy_executor::task]
async fn ui_task() {
    log::info!("ui: task on {:?}", esp_hal::system::Cpu::current());
    station::ui_task::<offline::LogUi, _, _>(&SHARED, &CAPS, offline::NoDisplay, ChannelInput)
        .await
}

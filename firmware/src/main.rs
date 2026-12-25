//! MicroStation firmware: esp-hal + esp-rtos + esp-radio + embassy, no ESP-IDF.
//!
//! This file is glue: bring the board up, build the platform backend, start the tasks of
//! `crates/station` on the two cores.
//!
//! * PRO core (0), the `esp_rtos::main` executor: WiFi driver task, network stack, the station's
//!   app task (boot, WiFi, settings; later the cloud client, which needs the sockets).
//! * APP core (1), its own executor: the UI task (framebuffer, panel flush), the input task and
//!   the audio task (microphone -> acoustic receiver).
//!
//! The split is the platform spike's lesson: `WifiController::new`, every poll of a TLS
//! handshake and flash writes block the executor they run on, and a UI on that executor misses
//! taps and frames. The tasks talk through `station::Shared` (critical-section channels).
#![no_std]
#![no_main]
#![cfg_attr(target_arch = "xtensa", feature(asm_experimental_arch))]

extern crate alloc;
// MbedTLS's ChaCha20-Poly1305 functions (only C calls them)
use chachapoly as _;
// (RISC-V links no newlib: the C library functions MbedTLS takes that nothing else provides)
#[cfg(target_arch = "riscv32")]
use tinyrlibc as _;

// (`bench` and `probe`: the bench tooling and its instruments, only in a `bringup` image)
#[cfg(feature = "bringup")]
mod bench;
mod assemble;
mod chip;
mod config;
mod console;
mod fb;
#[cfg(feature = "console-join")]
mod join;
mod mem;
mod net;
#[cfg(shared)]
mod noboard;
mod panic;
mod platform;
#[cfg(feature = "bringup")]
mod probe;
#[cfg(feature = "prof")]
mod prof;
mod report;
mod stack;
// (the bring-up console's measurements of TLS on a RISC-V chip: `crypto`, `tls`)
#[cfg(all(feature = "console-probe", target_arch = "riscv32"))]
mod tlsprobe;
mod watchdog;

use embassy_executor::Spawner;
use embassy_time::{Duration, Instant, Timer};
#[cfg(feature = "wifi-radio")]
use esp_radio::wifi::{ControllerConfig, WifiController};
use mbedtls_rs::Tls;
use station::{
    AppParts, Config, Shared,
    platform::{InputEvent, Platform},
};

use crate::{
    fb::screen::CrossCoreScreen,
    net::{tls::EspNet, wifi::EspWifi},
    platform::{
        clock::EspClock,
        flash::DataFlash,
        input::{ChannelInject, ChannelInput, EVENTS},
        kv::FlashKv,
        sys::{EspRng, EspSys},
    },
};

// The application descriptor carries the firmware's version: `fwpack` reads a package's
// version from it, and the station refuses a package whose header says otherwise.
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

// (28 kB since rc2: with the sound receiver running the emulator shows 19.9 kB in use, a real
// board about as much; the 4 kB come out of the internal heap's static block, board file)
pub(crate) const CORE1_STACK: usize = 28 * 1024;

/// Received frames that may be alive at a time, and frames the stack may have with the radio
/// at a time.
///
/// A received frame stays where the radio put it until it has been read: in a descriptor of
/// the station's own receive ring (esp-radio `wifi::ownrx`, internal RAM, 1.6 kB each), or in a
/// copy in the internal heap when it spans the ring's end or a gap, or the MAC runs short of
/// descriptors. It waits in the radio's queue, parked in our TCP (a reader that has not taken
/// it yet: `netrun/src/tcp.rs`, at most `park_hard` per connection), or with the reader; our
/// TCP copies to PSRAM what a slow reader leaves beyond that and every segment ahead of a gap.
/// This is the most frames alive at a time; the radio is held before (esp-radio `rxpace`, when
/// fewer than `HOLD_MARGIN` places are left) and a frame that still finds no room is dropped.
/// The TCP window is not tied to it (`tcp::CONFIG`); see docs/decisions/receive-window.md for the
/// numbers. 22: one reader's 16 plus room for the
/// rest; at most 35 kB of internal RAM (measured low-water mark of the internal heap in the
/// call imitation: 17.6–22 kB, against 38.8 kB with smoltcp's TCP and the PSRAM pool).
///
/// Six frames to send instead of three: an upload is told to wait a third as often, and the
/// peer's acknowledgements no longer overflow the receive queue.
#[cfg(feature = "wifi-radio")]
pub(crate) const RADIO_RX_QUEUE: usize = 22;
/// `rxpace`: the radio is held while fewer places than this are left in the queue of frames
/// that wait for the stack.
#[cfg(feature = "wifi-radio")]
const RADIO_HOLD_MARGIN: usize = 8;
#[cfg(feature = "wifi-radio")]
const RADIO_TX_QUEUE: usize = 6;
/// The radio's receive descriptors (1600 B of internal RAM each). With the WiFi library's
/// receive path (feature `blob-rx`) its default of 10: frames are copied out of them at once
/// into the library's buffers, `RADIO_RX_QUEUE` of which may be alive. With the station's own
/// path (esp-radio `wifi::ownrx`) a frame stays in its descriptor until it is given back, as
/// long as the MAC keeps `ownrx::COPY_BELOW` (4) free; beyond that a frame is copied into the
/// heap as the library copies every one. 16: measured on board 3 against 10, 12 and 24
/// (`docs/decisions/wifi-rx-ring.md`): reads as fast as 24 and as hw-reader, copies about a
/// fifth of the frames in a download, and costs 9.6 kB of idle heap more than the library's
/// ring of 10 — 24 cost 22 kB more and left the call imitation's low-water mark lower
/// (bring-up: `STATION_RX_RING` at build time).
#[cfg(all(feature = "wifi-radio", not(feature = "blob-rx")))]
pub(crate) const RADIO_RX_RING: u8 = match option_env!("STATION_RX_RING") {
    Some(v) => match u8::from_str_radix(v, 10) {
        Ok(v) => v,
        Err(_) => panic!("STATION_RX_RING"),
    },
    None => 16,
};
/// The bring-up build makes the queue (and its pool in PSRAM) longer and limits it to
/// `RADIO_RX_QUEUE` at run time, so that other lengths can be tried (`netq N`).
#[cfg(all(feature = "wifi-radio", feature = "bringup"))]
pub(crate) const RADIO_RX_QUEUE_MADE: usize = 192;
#[cfg(all(feature = "wifi-radio", not(feature = "bringup")))]
const RADIO_RX_QUEUE_MADE: usize = RADIO_RX_QUEUE;

/// The platform as one bundle of types for `station`.
struct Fw;

impl Platform for Fw {
    type Wifi = EspWifi;
    type Kv = FlashKv;
    type Clock = EspClock;
    type Rng = EspRng;
    type Power = assemble::PowerDev;
    type Net = EspNet;
    type Sys = EspSys;
    type Flash = DataFlash;
    type Screen = CrossCoreScreen;
    type Inject = ChannelInject;
    type UpdateFlash = platform::flash::SafeFlash;
    type PageBuf = platform::update::PageBox;
    type Frontend = assemble::Frontend;
}

/// Moves drivers into the second core's entry closure: created on core 0, used only on core 1.
struct ToCore1<T>(T);
unsafe impl<T> Send for ToCore1<T> {}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    assemble::early_init();
    // a firmware on trial counts this boot before anything else can go wrong
    let boot = platform::update::boot_check();
    // (a shared image: which board this is; without one nothing is driven)
    #[cfg(shared)]
    noboard::choose(&boot);
    #[cfg(not(feature = "bringup"))]
    esp_println::logger::init_logger_from_env();
    #[cfg(feature = "bringup")]
    bench::warns::init_logger();
    let (stack_lo, stack_hi) = stack::main_stack();
    unsafe { stack::paint(stack_lo, 64) };

    let b = assemble::init().await;
    // messages for the UI task (other core) are handed over as copies in internal RAM (the
    // texts of chat rows are moved instead: `Shared::set_ui_handover`)
    SHARED.set_ui_handover(mem::internal_copy::<station::UiMsg>);
    // (the echo canceller of a full-duplex board works on its filter several times per block)
    callaudio::echo::set_storage(mem::internal_f32s);
    log::info!(
        "boot: {} up at t={} ms; internal heap {} B, PSRAM {} B, main stack {} B",
        assemble::caps().name,
        Instant::now().as_millis(),
        mem::internal_free(),
        b.psram_bytes,
        stack_hi - stack_lo
    );
    mem::report("boot");
    let cause = esp_hal::rtc_cntl::reset_reason(esp_hal::system::Cpu::ProCpu);
    platform::sys::note_reset(cause);
    log::info!(
        "boot: reset cause {cause:?}{}",
        platform::sys::last_reset_note()
    );
    // (4 MiB on the Core2: the most the ESP32 maps of its 8 MB chip; the lower half goes
    // through the PRO CPU's cache, the upper half through the APP CPU's)
    log::info!(
        "boot: PSRAM mapped: {} KiB ({} B)",
        b.psram_bytes / 1024,
        b.psram_bytes
    );
    match &boot {
        Some(boot) => boot.log(),
        None => log::warn!("boot: no A/B flash layout: this station cannot update itself"),
    }
    // (emulator tests: an image that does not survive its trial)
    if platform::update::CRASH_ON_TRIAL
        && matches!(&boot, Some(b) if matches!(b.report, fwupdate::BootReport::Trial { .. }))
    {
        panic!("test build: crash on trial");
    }

    // ---- wall clock from the RTC, if it holds one
    if let Some(unix) = b.rtc.read().await {
        platform::clock::set_unix(unix);
        log::info!("boot: RTC time {unix}");
    }

    // ---- APP core: UI, input, audio
    // (a plain static: built through `mk_static!` the 24 kB value would travel through this
    // task's future, which is static memory taken from the main stack's share of the RAM)
    static mut APP_STACK: esp_hal::system::Stack<CORE1_STACK> = esp_hal::system::Stack::new();
    // SAFETY: taken once, here
    let app_stack = unsafe { &mut *core::ptr::addr_of_mut!(APP_STACK) };
    let core1_lo = app_stack.bottom() as usize;
    // esp-hal keeps the entry closure at the low end of this stack: paint above it
    for w in (core1_lo + 1024..core1_lo + CORE1_STACK - 256).step_by(4) {
        unsafe { (w as *mut u32).write_volatile(0xA5A5_5A5A) };
    }
    #[cfg(feature = "bringup")]
    bench::init(bench::Ctx {
        i2c: b.i2c,
        rtc: b.rtc,
        stacks: (stack_lo, stack_hi, core1_lo, core1_lo + CORE1_STACK),
    });
    let parts = ToCore1((b.display, b.input, b.mic, b.speaker, b.app_core));
    #[cfg(feature = "prof")]
    let prof1 = {
        let (t0, t1) = prof::timers();
        prof::start(0, t0);
        ToCore1(t1)
    };
    // (the profiler's two timers are the same two, and do the same job while it is built in)
    #[cfg(all(feature = "chip-esp32", not(feature = "prof")))]
    let kick1 = {
        let (t0, t1) = chip::kick::timers();
        chip::kick::start(0, t0);
        ToCore1(t1)
    };
    esp_rtos::start_second_core(b.cpu_ctrl, b.sw_int1, app_stack, move || {
        assemble::early_init();
        #[cfg(feature = "prof")]
        {
            let prof1 = prof1;
            prof::start(1, prof1.0);
        }
        #[cfg(all(feature = "chip-esp32", not(feature = "prof")))]
        {
            let kick1 = kick1;
            chip::kick::start(1, kick1.0);
        }
        // the upper half of PSRAM (this core's cache) becomes the APP core's heap, and the
        // framebuffer moves there
        let app_half = mem::open_app_half();
        let parts = parts;
        let (mut display, input, mic, speaker, app_core) = parts.0;
        display.renew_frame();
        log::info!(
            "boot: APP core: {} KiB of PSRAM in its half",
            app_half / 1024
        );
        let executor = mk_static!(
            esp_rtos::embassy::Executor,
            esp_rtos::embassy::Executor::new()
        );
        executor.run(|spawner| {
            spawner.spawn(ui_task(display).unwrap());
            spawner.spawn(input_task(input).unwrap());
            spawner.spawn(audio_task(mic, speaker).unwrap());
            spawner.spawn(screen_task().unwrap());
            spawner.spawn(watchdog::alive_task().unwrap());
            // a call's TLS records, opened in the radio's frames as they arrive (netrun::reader)
            spawner.spawn(tls_reader_task().unwrap());
            spawner.spawn(platform::flash::hold_task().unwrap());
            // (the board's own: the Waveshare board's audio engine)
            assemble::spawn_app_core(spawner, app_core);
            #[cfg(feature = "bringup")]
            {
                spawner.spawn(bench::core1_task().unwrap());
                spawner.spawn(bench::lag1_task().unwrap());
            }
        })
    });
    mem::report("2 cores");

    // ---- radio and network stack
    let rng = esp_hal::rng::Rng::new();
    #[cfg(feature = "wifi-radio")]
    {
        let t0 = Instant::now();
        // The radio's queues, and with them the TCP receive window (`RADIO_RX_QUEUE`).
        let radio = ControllerConfig::default()
            .with_rx_queue_size(RADIO_RX_QUEUE_MADE)
            .with_tx_queue_size(RADIO_TX_QUEUE);
        // (the WiFi library's own check of `static_rx_buf_num` allows at most 25: the ring's size
        // is handed to our receive path directly)
        #[cfg(not(feature = "blob-rx"))]
        esp_radio::wifi::ownrx::RING_WANT.store(
            u32::from(RADIO_RX_RING),
            core::sync::atomic::Ordering::Relaxed,
        );
        #[cfg(feature = "bringup")]
        esp_radio::wifi::RX_QUEUE_LIMIT
            .store(RADIO_RX_QUEUE, core::sync::atomic::Ordering::Relaxed);
        esp_radio::wifi::rxpace::HOLD_MARGIN
            .store(RADIO_HOLD_MARGIN, core::sync::atomic::Ordering::Relaxed);
        let mut controller = WifiController::new(b.wifi, radio).unwrap();
        // the default is 5 dBm; handshakes time out at that level on real access points
        controller.set_max_tx_power(80).unwrap();
        log::info!("boot: radio up in {} ms", t0.elapsed().as_millis());
        // (every received frame: `netrun::ip`; TCP segments go on to our TCP, `netrun::tcp`)
        spawner.spawn(watchdog::watchdog_task(b.wdt).unwrap());
        spawner.spawn(net_task(esp_radio::wifi::Interface::station()).unwrap());
        spawner.spawn(tcp_task().unwrap());
        spawner.spawn(wifi_task(controller).unwrap());
    }
    // (the ESP32-C6: its link, then its WiFi brought up; the network once its MAC is known)
    #[cfg(feature = "wifi-hosted")]
    {
        spawner.spawn(watchdog::watchdog_task(b.wdt).unwrap());
        spawner.spawn(link_task(b.wifi).unwrap());
        spawner.spawn(wifi_task(spawner).unwrap());
        spawner.spawn(tcp_task().unwrap());
    }
    mem::report("radio");

    // ---- TLS: one MbedTLS instance; `Trng` is true random with the radio on (on the P4: the
    // SAR ADC, `TrngSource`, from `assemble`)
    let trng = mk_static!(esp_hal::rng::Trng, esp_hal::rng::Trng::try_new().unwrap());
    net::tlsclock::install();
    let tls = mk_static!(Tls<'static>, Tls::new(trng).unwrap());
    #[cfg(all(feature = "console-probe", target_arch = "riscv32"))]
    tlsprobe::set_tls(tls);
    let net = EspNet::new(tls.reference());
    spawner.spawn(console_task(b.console, net.clone()).unwrap());

    // ---- the station
    let kv = FlashKv::new(b.flash).expect("no usable `kv` partition");
    let parts = AppParts {
        wifi: EspWifi,
        kv,
        clock: EspClock { rtc: b.rtc },
        rng: EspRng(rng),
        power: b.power,
        net,
        sys: EspSys,
        flash: DataFlash::new().expect("no `storage` partition"),
        screen: CrossCoreScreen::new(assemble::w(), assemble::h()),
        inject: ChannelInject,
        update: boot.map(platform::update::Boot::parts),
    };
    spawner.spawn(app_task(parts).unwrap());
    spawner.spawn(side_task().unwrap());
    #[cfg(feature = "bringup")]
    {
        spawner.spawn(bench::lag0_task().unwrap());
        #[cfg(feature = "wifi-radio")]
        spawner.spawn(bench::netstat::task().unwrap());
    }
    mem::report("tasks");

    // ---- housekeeping: a heartbeat with both heaps and the stack high-water marks
    let mut n = 0u32;
    loop {
        Timer::after(Duration::from_secs(if n < 6 { 5 } else { 30 })).await;
        n += 1;
        mem::report("idle");
        if n % 4 == 1 {
            report::heartbeat(stack_lo, stack_hi, core1_lo);
        }
    }
}

// =============================================================================================
// PRO core tasks

/// The station's network: every received frame, ARP, DHCP (`netrun::ip`).
#[embassy_executor::task]
async fn net_task(iface: netrun::radio::Interface) {
    netrun::run(iface).await
}

/// Our TCP's timers (`net::tcp`).
#[embassy_executor::task]
async fn tcp_task() {
    net::tcp::timers().await
}

#[cfg(feature = "wifi-radio")]
#[embassy_executor::task]
async fn wifi_task(controller: WifiController<'static>) {
    net::wifi::run(controller).await
}

/// The ESP32-C6's SDIO link: its frames both ways, its RPC (`esphost`).
#[cfg(feature = "wifi-hosted")]
#[embassy_executor::task]
async fn link_task(c: assemble::Coprocessor) {
    esphost::run(c.slot, c.enable).await
}

/// The C6's WiFi brought up as a station, the network started on its MAC address, then the
/// WiFi driver (`net::wifi`). A C6 that does not come up leaves the station without WiFi.
#[cfg(feature = "wifi-hosted")]
#[embassy_executor::task]
async fn wifi_task(spawner: Spawner) {
    let Some(radio) = net::wifi::hosted::Hosted::start().await else {
        net::wifi::run(net::wifi::hosted::Absent).await
    };
    spawner.spawn(net_task(esphost::Interface).unwrap());
    net::wifi::run(radio).await
}

#[embassy_executor::task]
async fn console_task(rx: assemble::ConsoleRx, net: EspNet) {
    // a bench image's commands come first
    // (on the heap: their future in this task's would take 9 KiB from the main stack, and a
    // call needs what is left)
    #[cfg(feature = "bringup")]
    let more = async |line: &str, net: &net::tls::EspNet| {
        alloc::boxed::Box::pin(bench::exec(line, net)).await
    };
    #[cfg(not(feature = "bringup"))]
    let more = async |line: &str, _: &net::tls::EspNet| {
        let _ = line;
        #[cfg(feature = "console-join")]
        if join::exec(line) {
            return true;
        }
        #[cfg(all(feature = "console-probe", target_arch = "riscv32"))]
        if tlsprobe::exec(line).await {
            return true;
        }
        false
    };
    console::run(rx, net, more).await
}

/// Polls the conversations, a call among them, apart from the rest of the station
/// (`station::side`): same executor, same stack.
#[embassy_executor::task]
async fn side_task() {
    SHARED.side.serve().await
}

type Parts = AppParts<Fw>;

#[embassy_executor::task]
async fn app_task(parts: Parts) {
    let cfg: &'static Config = mk_static!(Config, config::config());
    // The whole PRO-core side of the station is one future (WiFi, settings, the cloud client,
    // the shell). It is large and long-lived: it goes on the heap, not into the task arena.
    let station = alloc::boxed::Box::pin(station::app_task(&SHARED, assemble::caps(), cfg, parts));
    log::info!(
        "boot: station future {} B at {:p}",
        core::mem::size_of_val(&*station),
        &*station
    );
    let exit = station.await;
    // `Power::reboot` does not return on hardware
    log::warn!("station ended: {exit:?}");
    esp_hal::system::software_reset()
}

// =============================================================================================
// APP core tasks

#[embassy_executor::task]
async fn ui_task(display: assemble::Panel) {
    log::info!("ui: task on {:?}", esp_hal::system::Cpu::current());
    station::ui_task::<assemble::Frontend, _, _>(&SHARED, assemble::caps(), display, ChannelInput).await
}

#[embassy_executor::task]
async fn input_task(input: assemble::InputDev) {
    input
        .run(async |ev: InputEvent, at: Instant| EVENTS.send((ev, at)).await)
        .await
}

#[embassy_executor::task]
async fn screen_task() {
    fb::screen::serve().await
}

/// APP core: the TLS reader of an offloaded connection (a call): records opened in the frames
/// as they arrive, the plaintext handed to the call's receive side (`netrun::reader`).
#[embassy_executor::task]
async fn tls_reader_task() {
    netrun::reader::run().await
}

#[embassy_executor::task]
async fn audio_task(mic: assemble::Mic, speaker: assemble::Speaker) {
    let url = env!("STATION_SONIC_URL");
    let url = if url.is_empty() {
        Config::default().sonic_base_url
    } else {
        url
    };
    station::audio_task(&SHARED, assemble::caps(), mic, Some(speaker), url).await
}

//! The bring-up image's board: the descriptor's constants (`build.rs`), the SoC, its heaps
//! and the RTOS. No buses or drivers yet: the image runs without screen, audio and network.
use esp_hal::{
    clock::CpuClock,
    peripherals::{CPU_CTRL, FLASH, FROM_CPU_INTR1},
    psram::{Psram, PsramConfig},
    timer::timg::TimerGroup,
};

use crate::mem;

#[allow(dead_code, unused_imports, unused_macros)]
pub mod desc {
    include!(concat!(env!("OUT_DIR"), "/board.rs"));
}
pub use desc::CAPS;

/// The descriptor's power lines (`desc` names their types), as the station binary has them.
#[allow(dead_code, unused_imports)]
#[path = "../assemble/lines.rs"]
mod lines;

/// The names `lines` takes from the board runtime; the bring-up board has no I2C device yet.
#[allow(dead_code)]
type I2cBus = embassy_sync::mutex::Mutex<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    esp_hal::i2c::master::I2c<'static, esp_hal::Async>,
>;
#[allow(dead_code)]
struct Locked<'a>(&'a mut esp_hal::i2c::master::I2c<'static, esp_hal::Async>);

/// Internal heap in `.bss`, in addition to the bootloader's reclaimed RAM.
const HEAP_STATIC: usize = 128 * 1024;
/// The bootloader's RAM that is free once the application runs (`dram2_seg` of esp-hal's
/// linker script for the P4, 68 kB).
const HEAP_RECLAIMED: usize = 64 * 1024;

/// No RTC on the board's description yet: the clock starts unknown and is not kept.
pub struct Rtc;

impl Rtc {
    pub async fn write(&self, _unix: u64) {}
}

/// What `init` hands to `main`.
pub struct Board {
    pub flash: FLASH<'static>,
    pub cpu_ctrl: CPU_CTRL<'static>,
    pub sw_int1: FROM_CPU_INTR1<'static>,
    /// Bytes of PSRAM mapped.
    pub psram_bytes: usize,
}

/// The SoC at full speed, both heaps (internal, then the PSRAM), the RTOS on this core.
pub fn init() -> Board {
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: HEAP_RECLAIMED);
    esp_alloc::heap_allocator!(size: HEAP_STATIC);
    // (the P4's PSRAM in hex mode, its size read from the chip)
    let psram = Psram::new(p.PSRAM, PsramConfig::default());
    let (psram_start, psram_bytes) = psram.raw_parts();
    esp_alloc::psram_allocator!(&psram);
    mem::set_external_range(psram_start as usize, psram_bytes);
    mem::reset_watermarks();

    let timg0 = TimerGroup::new(p.TIMG0);
    esp_rtos::start(timg0.timer0, p.FROM_CPU_INTR0);
    Board {
        flash: p.FLASH,
        cpu_ctrl: p.CPU_CTRL,
        sw_int1: p.FROM_CPU_INTR1,
        psram_bytes,
    }
}

//! The ESP32-P4 (silicon v3): heaps, hex PSRAM, the console on UART0, the slot it runs from,
//! the random numbers' entropy, and the WiFi co-processor's SDIO slot.
use esp_hal::{
    Async,
    gpio::{Level, Output, OutputConfig},
    peripherals::{ADC1, PSRAM, RNG, SDHOST},
    psram::{Psram, PsramConfig},
    rng::TrngSource,
    sdmmc::{SdHostController, Slot, SlotConfig},
};

use crate::{mem, mk_static};

/// The flash offset of the page the bootloader mapped this image's first segment from (the
/// application descriptor's): which slot it was started from. The P4's flash MMU is read
/// through MSPI0's item registers (`SPI_MEM_C_MMU_ITEM_INDEX` / `_CONTENT`); an entry holds
/// the flash page in its low bits, bit 12 = valid.
pub fn image_page() -> u32 {
    const INDEX: *mut u32 = 0x5008_C380 as *mut u32;
    const CONTENT: *const u32 = 0x5008_C37C as *const u32;
    const FLASH_WINDOW: usize = 0x4000_0000;
    let entry = (&raw const crate::ESP_APP_DESC as usize - FLASH_WINDOW) >> 16;
    // SAFETY: the bootloader set the MMU up; nothing else uses its item registers
    unsafe {
        INDEX.write_volatile(entry as u32);
        (CONTENT.read_volatile() & 0x7ff) << 16
    }
}

/// The debug console's receiver.
pub type ConsoleRx = esp_hal::uart::UartRx<'static, Async>;

/// Internal heap in `.bss`, in addition to the bootloader's reclaimed RAM. A shared image takes
/// the audio rings' 24 KiB out of it, where an image of one board has them in statics.
const HEAP_STATIC: usize = if cfg!(shared) { 128 + 24 } else { 128 } * 1024;
/// The bootloader's RAM that is free once the application runs (`dram2_seg` of esp-hal's
/// linker script for the P4, 68 kB).
const HEAP_RECLAIMED: usize = 64 * 1024;

/// Nothing to do on this chip before the runtime starts.
#[inline(always)]
pub fn early_init() {}

/// (nothing to wait for: the log is on a UART)
pub(super) fn before_heaps() {}

/// Heaps: a static block, then reclaimed bootloader RAM (internal, filled in this order:
/// esp-hal takes no DMA buffer in the reclaimed RAM), then the PSRAM (hex mode, its size
/// read from the chip). Returns the bytes of PSRAM mapped.
pub(super) fn heaps(psram: PSRAM<'static>) -> usize {
    esp_alloc::heap_allocator!(size: HEAP_STATIC);
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: HEAP_RECLAIMED);
    let psram = Psram::new(psram, PsramConfig::default());
    let (psram_start, psram_bytes) = psram.raw_parts();
    esp_alloc::psram_allocator!(&psram);
    mem::set_external_range(psram_start as usize, psram_bytes);
    mem::reset_watermarks();
    #[cfg(feature = "bringup")]
    mem::tag::init();
    psram_bytes
}

/// No radio of its own: the RNG is a true random source only with the SAR ADC's noise mixed
/// in (MbedTLS's keys, the sign-in's). Kept on for good; no board uses ADC1 otherwise.
pub(super) fn entropy(rng: RNG<'static>, adc: ADC1<'static>) {
    mk_static!(TrngSource<'static>, TrngSource::new(rng, adc));
}

/// The WiFi co-processor: its SDIO slot (4 bits, pins from the descriptor's bus `wifi`) and
/// its enable line, held low (in reset) until the link task starts it.
pub struct Coprocessor {
    pub slot: Slot<'static, 1, Async>,
    pub enable: Output<'static>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn coprocessor(
    sdhost: SDHOST<'static>,
    clk: impl esp_hal::gpio::interconnect::PeripheralOutput<'static>,
    cmd: impl esp_hal::gpio::interconnect::PeripheralOutput<'static>
    + esp_hal::gpio::interconnect::PeripheralInput<'static>,
    data: [esp_hal::gpio::AnyPin<'static>; 4],
    enable: impl esp_hal::gpio::OutputPin + 'static,
) -> Coprocessor {
    let enable = Output::new(enable, Level::Low, OutputConfig::default());
    let host = mk_static!(
        SdHostController<'static>,
        SdHostController::new(sdhost, esp_hal::sdmmc::Config::default()).unwrap()
    );
    let [d0, d1, d2, d3] = data;
    let slot = host
        .slot::<1>(SlotConfig::default())
        .unwrap()
        .with_clk(clk)
        .with_cmd(cmd)
        .with_data0(d0)
        .with_data1(d1)
        .with_data2(d2)
        .with_data3(d3)
        .into_async();
    Coprocessor { slot, enable }
}

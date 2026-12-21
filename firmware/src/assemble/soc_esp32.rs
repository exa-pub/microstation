//! The ESP32: heaps, PSRAM in two halves (one per CPU's cache), the slot it runs from.
use esp_hal::{
    peripherals::PSRAM,
    psram::{Psram, PsramConfig, PsramVaddrMode},
};

use crate::mem;

/// Entry 0 of the flash MMU table (`DPORT_PRO_FLASH_MMU_TABLE`): the flash page the first
/// mapped page of the running image comes from, i.e. which slot it was started from.
const MMU_TABLE: usize = 0x3FF1_0000;

/// The flash offset of the page the bootloader mapped first: where the running image starts,
/// i.e. which slot it was started from.
#[inline(always)]
pub fn image_page() -> u32 {
    // SAFETY: a read of a memory-mapped register that the bootloader has set up
    unsafe { ((MMU_TABLE as *const u32).read_volatile() & 0xff) << 16 }
}

/// The debug console's receiver.
pub type ConsoleRx = esp_hal::uart::UartRx<'static, esp_hal::Async>;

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

/// First statement on each core. esp-hal's interrupt entry saves the FPU registers and nothing
/// ever enables the coprocessor; silicon evidently has it enabled after reset (an m5emu without
/// its CPENABLE fix has not). Writing 1 is what the chip has anyway.
#[inline(always)]
pub fn early_init() {
    unsafe { core::arch::asm!("wsr.cpenable {0}", "rsync", in(reg) 1u32) };
}

/// (nothing to wait for: the log is on a UART)
pub(super) fn before_heaps() {}

/// Heaps: reclaimed bootloader RAM + a static block (internal), PSRAM as the third region.
/// Returns the bytes of PSRAM mapped.
pub(super) fn heaps(psram: PSRAM<'static>) -> usize {
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: 98768);
    esp_alloc::heap_allocator!(size: HEAP_STATIC);
    let psram = Psram::new(
        psram,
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
    psram_bytes
}

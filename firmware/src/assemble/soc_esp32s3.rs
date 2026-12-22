//! The ESP32-S3: heaps, octal PSRAM in one mapping, the console (USB-Serial-JTAG or UART0), the
//! slot it runs from.
use esp_hal::{
    peripherals::PSRAM,
    psram::{Psram, PsramConfig, PsramMode, SpiRamFreq},
};

use crate::mem;

/// Entry 0 of the flash MMU table (`DR_REG_MMU_TABLE`; one table for instruction and data
/// space on the S3): the flash page the first mapped page of the running image comes from.
const MMU_TABLE: usize = 0x600C_5000;

/// The flash offset of the page the bootloader mapped first: where the running image starts,
/// i.e. which slot it was started from.
#[inline(always)]
pub fn image_page() -> u32 {
    // SAFETY: a read of a memory-mapped register that the bootloader has set up
    unsafe { ((MMU_TABLE as *const u32).read_volatile() & 0xff) << 16 }
}

/// The debug console's receiver.
#[cfg(board_console = "usb-serial-jtag")]
pub type ConsoleRx = esp_hal::usb::usb_serial_jtag::UsbSerialJtagRx<'static, esp_hal::Async>;
#[cfg(board_console = "uart")]
pub type ConsoleRx = esp_hal::uart::UartRx<'static, esp_hal::Async>;

/// Internal heap in `.bss`, in addition to the bootloader's reclaimed RAM. An LCD's DMA
/// buffer (8 KiB, `display_dcs`, `display_qspi`; an RGB stream's bounce buffers,
/// `display_rgb`) comes out of the heap's share, not the main stack's.
#[cfg(not(any(
    board_display = "dcs-spi",
    board_display = "dcs-qspi",
    board_display = "dcs-i80",
    board_display = "rgb",
    board_codec = "dsp"
)))]
const HEAP_STATIC: usize = 112 * 1024;
/// (a voice DSP's 32-bit stereo rings take 24 KiB more: `audio_codec`)
#[cfg(board_codec = "dsp")]
const HEAP_STATIC: usize = 88 * 1024;
#[cfg(any(
    board_display = "dcs-spi",
    board_display = "dcs-qspi",
    board_display = "dcs-i80"
))]
const HEAP_STATIC: usize = 104 * 1024;
#[cfg(board_display = "rgb")]
const HEAP_STATIC: usize = (112 * 1024 - super::display::STATIC_BYTES) & !1023;
/// What a bring-up image leaves of it to the main stack, where the microphone on the speaker's
/// port makes the audio rings' slots 32 bits: with the bench's own statics a call would not fit.
const HEAP_BENCH: usize = if cfg!(all(feature = "bringup", board_mic_port = "speaker")) {
    8 * 1024
} else {
    0
};
/// The bootloader's RAM that is free once the application runs (`dram2_seg` of esp-hal's
/// linker script, 72 kB; a little stays for `.dram2_uninit` statics).
const HEAP_RECLAIMED: usize = 64 * 1024;

/// Nothing to do on this chip before the runtime starts.
#[inline(always)]
pub fn early_init() {}

/// A reset drops the USB-Serial-JTAG port; give the host up to 2 s to see it again (its
/// start-of-frame packets) and 0.4 s to open it, so that the boot lines are not lost.
/// (USB_SERIAL_JTAG INT_RAW, bit 1 = SOF received; not on a charger without a host)
#[cfg(board_console = "usb-serial-jtag")]
pub(super) fn before_heaps() {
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
}

/// (nothing to wait for: the log is on a UART)
#[cfg(board_console = "uart")]
pub(super) fn before_heaps() {}

/// Heaps: reclaimed bootloader RAM + a static block (internal), then the PSRAM. Returns the
/// bytes of PSRAM mapped.
pub(super) fn heaps(psram: PSRAM<'static>) -> usize {
    esp_alloc::heap_allocator!(#[esp_hal::ram(reclaimed)] size: HEAP_RECLAIMED);
    esp_alloc::heap_allocator!(size: HEAP_STATIC - HEAP_BENCH);
    let psram = Psram::new(
        psram,
        PsramConfig {
            mode: if super::desc::PSRAM_OCTAL {
                PsramMode::OctalSpi
            } else {
                PsramMode::QuadSpi
            },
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
    psram_bytes
}

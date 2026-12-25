//! Panic handler: log (message, backtrace, heaps), show a readable crash screen, wait, reboot.
use core::{
    fmt::Write,
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
};

/// How long the crash screen stays before the reboot.
const HOLD_MS: u32 = 8000;

/// The RTC watchdog's registers: WDTCONFIG0 (bit 31: on), WDTCONFIG1 (stage 0's time-out in
/// cycles of the slow clock), WDTFEED (bit 31), WDTWPROTECT (takes the key). Another chip's
/// addresses fault, and a fault in the panic handler is a silent reset loop.
#[cfg(feature = "chip-esp32")]
const RWDT: [usize; 4] = [0x3FF4_808C, 0x3FF4_8090, 0x3FF4_80A0, 0x3FF4_80A4];
#[cfg(feature = "chip-esp32s3")]
const RWDT: [usize; 4] = [0x6000_8098, 0x6000_809C, 0x6000_80AC, 0x6000_80B0];
#[cfg(feature = "chip-esp32p4")]
const RWDT: [usize; 4] = [0x5011_6000, 0x5011_6004, 0x5011_6014, 0x5011_6018];

static PANICKING: AtomicBool = AtomicBool::new(false);

/// A fixed-size text sink that silently truncates (no allocation in the panic path).
struct Text<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> Text<N> {
    fn as_str(&self) -> &str {
        // cut at a character boundary
        let mut n = self.len;
        while n > 0 && core::str::from_utf8(&self.buf[..n]).is_err() {
            n -= 1;
        }
        core::str::from_utf8(&self.buf[..n]).unwrap_or("")
    }
}

impl<const N: usize> Write for Text<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(N - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // no more interrupts on this core; the other core stops at its next critical section
    let _ = unsafe { critical_section::acquire() };
    if PANICKING.swap(true, SeqCst) {
        // a panic inside the panic handler: no second attempt at being helpful
        esp_hal::system::software_reset()
    }
    // The crash screen stays for as long as the watchdog waits. The watchdog is not switched
    // off for it (a hang in here — the panel's SPI, the UART — would then be a dead station
    // until the power key): its time-out is doubled and it is fed once, so that the screen
    // has its time and a hang still ends in a reset.
    // SAFETY: registers of the chip this image is for
    unsafe {
        let [config0, hold, feed, protect] = RWDT.map(|at| at as *mut u32);
        protect.write_volatile(0x50D8_3AA1);
        if config0.read_volatile() & (1 << 31) != 0 {
            hold.write_volatile(hold.read_volatile().saturating_mul(2));
            feed.write_volatile(1 << 31);
        }
        protect.write_volatile(0);
    }
    esp_println::println!();
    esp_println::println!("====================== PANIC ======================");
    // The image is built without panic locations (`-Zlocation-detail=none`, .cargo/config.toml:
    // they cost 117 KB of flash): the report is the message and the backtrace. The addresses
    // become functions and source lines with
    //   xtensa-esp32-elf-addr2line -pfiaCe station-fw ADDRESS...
    // on the ELF of this build (riscv32-esp-elf-addr2line and station-bare on the P4). A location is shown when a build does carry one.
    let location = info.location().filter(|l| l.line() != 0);
    match location {
        Some(l) => esp_println::println!("{} at {}:{}", info.message(), l.file(), l.line()),
        None => esp_println::println!("{}", info.message()),
    }
    esp_println::println!();
    esp_println::println!("Backtrace:");
    let mut msg = Text::<400> {
        buf: [0; 400],
        len: 0,
    };
    let _ = write!(msg, "{}", info.message());
    if let Some(l) = location {
        let _ = write!(msg, "\n{}:{}", l.file(), l.line());
    }
    let _ = writeln!(msg);
    for frame in esp_backtrace::Backtrace::capture().frames() {
        esp_println::println!("0x{:x}", frame.program_counter());
        let _ = write!(msg, "{:x} ", frame.program_counter());
    }
    esp_println::println!();
    esp_println::println!(
        "heap: internal free {} B, psram free {} B; core {:?}",
        crate::mem::internal_free(),
        crate::mem::external_free(),
        esp_hal::system::Cpu::current()
    );
    #[cfg(target_arch = "xtensa")]
    esp_println::println!(
        "decode the backtrace: xtensa-esp32-elf-addr2line -pfiaCe station-fw ADDRESS..."
    );
    #[cfg(target_arch = "riscv32")]
    esp_println::println!(
        "decode the backtrace: riscv32-esp-elf-addr2line -pfiaCe station-bare ADDRESS..."
    );
    crate::assemble::crash_screen("Station crashed", msg.as_str());
    esp_println::println!("rebooting in {} ms", HOLD_MS);
    esp_hal::delay::Delay::new().delay_millis(HOLD_MS);
    esp_hal::system::software_reset()
}

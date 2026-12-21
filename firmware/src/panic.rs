//! Panic handler: log (message, backtrace, heaps), show a readable crash screen, wait, reboot.
use core::{
    fmt::Write,
    panic::PanicInfo,
    sync::atomic::{AtomicBool, Ordering::SeqCst},
};

/// What turns the backtrace into source lines.
#[cfg(target_arch = "xtensa")]
const ADDR2LINE: &str = "xtensa-esp32-elf-addr2line -pfiaCe station-fw";
#[cfg(target_arch = "riscv32")]
const ADDR2LINE: &str = "riscv32-esp-elf-addr2line -pfiaCe station-bare";

/// How long the crash screen stays before the reboot.
const HOLD_MS: u32 = 8000;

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
    // (RTC_CNTL: write-protect key; WDTCONFIG0.en; WDTCONFIG1 = stage 0 time-out in cycles of
    // the slow clock; WDTFEED). ESP32 addresses: on the S3 they fault, and the fault inside
    // this handler ended in a silent reset loop.
    #[cfg(feature = "chip-esp32")]
    unsafe {
        (0x3FF4_80A4 as *mut u32).write_volatile(0x50D8_3AA1);
        if (0x3FF4_808C as *const u32).read_volatile() & (1 << 31) != 0 {
            let hold = 0x3FF4_8090 as *mut u32;
            hold.write_volatile(hold.read_volatile().saturating_mul(2));
            (0x3FF4_80A0 as *mut u32).write_volatile(1 << 31);
        }
        (0x3FF4_80A4 as *mut u32).write_volatile(0);
    }
    // (the same registers in the P4's LP_WDT)
    #[cfg(feature = "chip-esp32p4")]
    unsafe {
        (0x5011_6018 as *mut u32).write_volatile(0x50D8_3AA1);
        if (0x5011_6000 as *const u32).read_volatile() & (1 << 31) != 0 {
            let hold = 0x5011_6004 as *mut u32;
            hold.write_volatile(hold.read_volatile().saturating_mul(2));
            (0x5011_6014 as *mut u32).write_volatile(1 << 31);
        }
        (0x5011_6018 as *mut u32).write_volatile(0);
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
    esp_println::println!("decode the backtrace: {ADDR2LINE} ADDRESS...");
    crate::assemble::crash_screen("Station crashed", msg.as_str());
    esp_println::println!("rebooting in {} ms", HOLD_MS);
    esp_hal::delay::Delay::new().delay_millis(HOLD_MS);
    esp_hal::system::software_reset()
}

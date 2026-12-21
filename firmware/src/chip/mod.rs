//! Chip facts: code that is about the chip, not the board (`chip-esp32` / `chip-esp32s3`,
//! implied by the board feature). Elsewhere: the linker script (`build.rs`: `iram.x` on the
//! ESP32), the panic handler's watchdog registers (`panic.rs`), the HAL crates' chip and the
//! console's output (`Cargo.toml`), the radio's receive path (`blob-rx` on the S3).
//!
//! What stays in `mem.rs`: the two PSRAM heaps of the ESP32 (one per CPU cache). They are
//! opened by the board (`mem::set_app_half`); a board that does not (the S3: one mapping)
//! has one PSRAM heap, with no code of its own.

/// The core's cycle counter (bring-up measurements).
#[cfg(feature = "bringup")]
#[inline(always)]
pub fn cycles() -> u32 {
    let c: u32;
    // SAFETY: reads the core's cycle counter
    #[cfg(target_arch = "xtensa")]
    unsafe {
        core::arch::asm!("rsr.ccount {0}", out(reg) c, options(nomem, nostack))
    };
    #[cfg(target_arch = "riscv32")]
    unsafe {
        core::arch::asm!("csrr {0}, mcycle", out(reg) c, options(nomem, nostack))
    };
    c
}

/// The ESP32 rev3 cache live-lock erratum: a periodic interrupt on each core.
#[cfg(feature = "chip-esp32")]
pub mod kick;

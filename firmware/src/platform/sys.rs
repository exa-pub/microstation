//! Heap numbers, version, random numbers.
use station::platform::{MemInfo, Rng, SysInfo};

/// The firmware's version (`STATION_FW_VERSION`; the package version unless a build says
/// otherwise): About, `uname`, `/proc/version`, the application descriptor, the update check.
pub const VERSION: &str = super::update::FW_VERSION_TEXT;

pub struct EspSys;

/// Why the chip last started, when that is worth telling: 1 = watchdog, 2 = brown-out.
static LAST_RESET: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Remember the reset cause read at boot.
pub fn note_reset(cause: Option<esp_hal::rtc_cntl::SocResetReason>) {
    use core::fmt::Write;
    let mut name = heapless::String::<32>::new();
    let _ = write!(name, "{cause:?}");
    let code = if name.contains("wdt") || name.contains("Wdt") {
        1
    } else if name.contains("rown") {
        2
    } else {
        0
    };
    LAST_RESET.store(code, core::sync::atomic::Ordering::Relaxed);
}

/// " (...)" for the boot log.
pub fn last_reset_note() -> &'static str {
    match LAST_RESET.load(core::sync::atomic::Ordering::Relaxed) {
        1 => " -- THE WATCHDOG RESTARTED THE STATION: a core had stopped",
        2 => " -- restarted by a brown-out",
        _ => "",
    }
}

impl SysInfo for EspSys {
    fn mem(&self) -> MemInfo {
        crate::mem::info()
    }
    fn version(&self) -> &str {
        VERSION
    }
    fn last_reset(&self) -> &str {
        match LAST_RESET.load(core::sync::atomic::Ordering::Relaxed) {
            1 => "watchdog",
            2 => "brown-out",
            _ => "",
        }
    }
}

/// The hardware RNG. It is a true random source while the radio is on, which it is whenever
/// the station asks for key material (WiFi setup, later sign-in). `TrngSource` is deliberately
/// not used: on the ESP32 it takes over I2S0 (the SAR ADC is read through it) and silently
/// breaks the PDM microphone.
pub struct EspRng(pub esp_hal::rng::Rng);

impl Rng for EspRng {
    fn fill(&mut self, buf: &mut [u8]) {
        self.0.read(buf);
    }
}

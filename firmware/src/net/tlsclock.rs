//! The wall clock as MbedTLS sees it: certificate `notBefore` / `notAfter` are checked.
//!
//! The firmware builds MbedTLS from its sources with `hook-wall-clock` (Cargo.toml), which
//! defines `MBEDTLS_HAVE_TIME_DATE` and asks the hooks installed here for the time. While the
//! station does not know the time — an RTC that was never set and no answer yet from the
//! plain-HTTP time source — the clock answers "unknown" and every certificate is refused
//! (fail closed): the station learns the time before its first TLS connection
//! (`station::CloudConfig::needs_clock`). A time before this image was built is "unknown" too.
use embassy_time::Instant;
use mbedtls_rs::sys::{
    hook::{
        timer::{MbedtlsTimer, hook_timer},
        wall_clock::{MbedtlsWallClock, hook_wall_clock},
    },
    mbedtls_ms_time_t, tm,
};

/// When this image was built (Unix seconds; build.rs).
pub fn build_unix() -> u64 {
    env!("STATION_BUILD_UNIX").parse().unwrap_or(0)
}

struct StationClock;

impl MbedtlsWallClock for StationClock {
    fn instant(&self) -> Option<tm> {
        crate::platform::clock::now_unix()
            .filter(|t| *t >= build_unix())
            .map(|t| civil(t as i64))
    }
}

struct Uptime;

impl MbedtlsTimer for Uptime {
    fn now(&self) -> mbedtls_ms_time_t {
        Instant::now().as_millis() as mbedtls_ms_time_t
    }
}

/// Install the hooks. Call once, before `Tls::new`.
pub fn install() {
    // SAFETY: called before any MbedTLS function; the implementations are statics.
    unsafe {
        hook_timer(Some(&Uptime));
        hook_wall_clock(Some(&StationClock));
    }
}

/// Seconds since the epoch -> broken-down UTC time (days-to-civil after Howard Hinnant).
fn civil(t: i64) -> tm {
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + if month <= 2 { 1 } else { 0 };
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    const BEFORE: [i64; 12] = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
    let yday = BEFORE[(month - 1) as usize] + day - 1 + if leap && month > 2 { 1 } else { 0 };
    // SAFETY: `tm` is plain integers (plus padding on some targets); zero is a valid value.
    let mut out: tm = unsafe { core::mem::zeroed() };
    out.tm_sec = (secs % 60) as _;
    out.tm_min = (secs / 60 % 60) as _;
    out.tm_hour = (secs / 3600) as _;
    out.tm_mday = day as _;
    out.tm_mon = (month - 1) as _;
    out.tm_year = (year - 1900) as _;
    out.tm_wday = (days + 4).rem_euclid(7) as _;
    out.tm_yday = yday as _;
    out
}

/// MbedTLS's certificate verification flags that matter here, as text for the log.
pub fn verify_text(flags: u32) -> &'static str {
    match flags {
        0 => "none",
        0xffff_ffff => "no result",
        f if f & 0x0001 != 0 => "the certificate has expired (or the station's clock is ahead)",
        f if f & 0x0200 != 0 => {
            "the certificate is not valid yet (or the station's clock is behind)"
        }
        f if f & 0x0004 != 0 => "the certificate is for another host name",
        f if f & 0x0008 != 0 => "the certificate is not signed by a trusted root",
        _ => "other",
    }
}

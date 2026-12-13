//! Policy knobs. Every default is a starting point chosen from host measurements and
//! estimates; the ones marked *calibrate* need numbers from the device.

use alloc::string::String;

/// Compile-time default of the build server URL: `M5_BUILD_URL` at build time, else empty,
/// which means "no build server" (the setting [`crate::KEY_BUILD_URL`] overrides it at run
/// time). The product has none: the bot compiles on its own computer with the SDK from
/// [`SDK_URL`], and `build` fails at once with a sentence that says so.
pub const DEFAULT_BUILD_URL: &str = match option_env!("M5_BUILD_URL") {
    Some(url) => url,
    None => "",
};

/// Where the app SDK is published (guest crate, C header, build recipe): what the station's
/// skill text, its `/README.md` and the `build` message send the bot to (the same address is in
/// `crates/shell/rom/README.md`).
pub const SDK_URL: &str = "https://github.com/exa-pub/microstation";

/// Scheduling, pacing and housekeeping policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    // ---- frame pacing
    /// Shortest interval between two `frame()` returns on a fast panel, in ms. Default 50
    /// (20 fps): a full-surface copy plus the SPI flush of a 320x240 panel takes 40-50 ms on
    /// the ESP32, and the UI task needs the gaps.
    pub frame_ms: u32,
    /// Shortest interval between two panel updates on a slow panel (e-paper), in ms; the panel
    /// itself adds the time its refresh takes. Default 1000.
    pub slow_frame_ms: u32,
    /// What `frame()` takes for a foreground app that has no surface (hidden), in ms: the app
    /// keeps running, slowly. Default 500. The home app is paused instead.
    pub hidden_frame_ms: u32,
    /// Skip the copy and the panel update for rows whose pixels did not change since the last
    /// present (row hashes over the app's backing store). Makes naive `loop { draw(); frame() }`
    /// apps cheap on LCDs and harmless on e-paper. Default true.
    pub skip_unchanged: bool,

    // ---- CPU
    /// Extra throttle of an app that is not the visible owner of the surface (hidden
    /// foreground app) or while the station reports itself busy
    /// ([`crate::AppService::set_system_busy`]): after this much fuel the app rests for
    /// [`Policy::background_rest_ms`]. Default 100_000 fuel / 40 ms, about 15 % of one core.
    /// The visible app is governed by `Limits::burst_fuel` / `rest_ms` (400_000 / 10 ms, about
    /// 70 %) and yields to the executor every `Limits::slice_fuel` (20_000, 1-2 ms).
    pub background_burst_fuel: u64,
    /// See [`Policy::background_burst_fuel`].
    pub background_rest_ms: u32,
    /// Fuel the interpreter burns per millisecond, for the CPU-share figure when the time base
    /// cannot resolve a slice (and for nothing else). *Calibrate*: 10_000-20_000 estimated for
    /// one ESP32 core; default 15_000.
    pub fuel_per_ms: u32,

    // ---- home app
    /// Unload the paused home app after it has been hidden this long, in ms (`None`: keep it
    /// loaded). Default 5 minutes: a paused app costs no CPU but 2-6 KB of internal RAM and
    /// its PSRAM share.
    pub home_unload_after_ms: Option<u32>,
    /// Consecutive failures after which the home app is disabled until it is set again or its
    /// file changes. Default 3.
    pub home_max_crashes: u8,
    /// Delay before a failed home app is started again, in ms. Default 3000.
    pub home_restart_delay_ms: u32,
    /// A home app that ran this long before failing starts counting failures from zero again,
    /// in ms. Default 60_000.
    pub home_healthy_ms: u32,

    // ---- resources
    /// Bytes of log kept per app (ring buffer). Default 4096.
    pub log_bytes: usize,
    /// Input events queued per app; more are dropped (moves first). Default 32.
    pub input_queue: usize,
    /// PCM samples that may wait in the playback queue (`play_pcm` blocks beyond).
    /// Default 24_000 (1.5 s at 16 kHz, 48 KB).
    pub audio_queue_samples: usize,
    /// HTTP requests an app may make in a burst, and how many per minute are refilled.
    /// Defaults 10 and 60; beyond that `http_request` fails with `LIMIT`.
    pub http_burst: u32,
    /// See [`Policy::http_burst`].
    pub http_per_minute: u32,
    /// Lowest backlight an app may set, in percent. Default 10.
    pub min_backlight: u8,
    /// Vibration an app may cause within ten seconds, in ms. Default 2000.
    pub vibrate_ms_per_10s: u32,
    /// Bytes an app's directory `/apps/<name>/` may hold. Default 1 MiB.
    pub app_dir_quota: u64,
    /// Bytes an app may write below `/tmp` per run. Default 256 KiB.
    pub tmp_write_bytes: u64,
    /// Settings (`kv`) keys per app. Default 64.
    pub kv_max_keys: usize,

    // ---- build client
    /// Overall time for one build request, in ms. Default 90_000 (the server queues for up to
    /// 20 s and compiles for up to 30 s).
    pub build_timeout_ms: u32,
    /// Largest source file sent. Default 256 KiB (the server's limit).
    pub build_max_source: usize,
    /// Most diagnostic text printed. Default 8 KiB (the server sends at most 6000 bytes).
    pub build_max_diagnostics: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            frame_ms: 50,
            slow_frame_ms: 1000,
            hidden_frame_ms: 500,
            skip_unchanged: true,
            background_burst_fuel: 100_000,
            background_rest_ms: 40,
            fuel_per_ms: 15_000,
            home_unload_after_ms: Some(300_000),
            home_max_crashes: 3,
            home_restart_delay_ms: 3000,
            home_healthy_ms: 60_000,
            log_bytes: 4096,
            input_queue: 32,
            audio_queue_samples: 24_000,
            http_burst: 10,
            http_per_minute: 60,
            min_backlight: 10,
            vibrate_ms_per_10s: 2000,
            app_dir_quota: 1024 * 1024,
            tmp_write_bytes: 256 * 1024,
            kv_max_keys: 64,
            build_timeout_ms: 90_000,
            build_max_source: 256 * 1024,
            build_max_diagnostics: 8 * 1024,
        }
    }
}

/// Memory budget of all loaded apps together. "External" is what a size-routing allocator
/// sends to PSRAM (blocks of 256 bytes and more: translated code, linear memory, the backing
/// store of the screen); "internal" is the rest (small bookkeeping blocks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    /// External bytes all apps may hold. Default 1536 KiB.
    pub external_bytes: usize,
    /// Internal bytes all apps may hold. Default 24 KiB.
    pub internal_bytes: usize,
    /// External RAM that must stay free after a load (checked against `System::mem_free`).
    /// Default 256 KiB.
    pub external_reserve: usize,
    /// Internal RAM that must stay free after a load. Default 16 KiB.
    pub internal_reserve: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Budget {
            external_bytes: 1536 * 1024,
            internal_bytes: 24 * 1024,
            external_reserve: 256 * 1024,
            internal_reserve: 16 * 1024,
        }
    }
}

/// Everything configurable about the service.
#[derive(Debug, Clone)]
pub struct Config {
    /// Per-app runtime limits (see `apprt::Limits`).
    pub limits: apprt::Limits,
    /// Scheduling and housekeeping policy.
    pub policy: Policy,
    /// Memory budget.
    pub budget: Budget,
    /// Build server URL used when the setting [`crate::KEY_BUILD_URL`] is absent. Empty (the
    /// default without `M5_BUILD_URL`): there is no build server.
    pub build_url: String,
    /// Returns the bytes currently allocated from the heap(s); makes the memory figures of
    /// `/proc/apps` exact instead of estimated (`apprt::LoadOptions::heap_used`).
    pub heap_used: Option<fn() -> usize>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            limits: apprt::Limits::default(),
            policy: Policy::default(),
            budget: Budget::default(),
            build_url: String::from(DEFAULT_BUILD_URL),
            heap_used: None,
        }
    }
}

//! The [`Host`] trait: everything an app can reach is provided by the embedder through it.
//!
//! The runtime does all guest-facing work before calling the host: pointer checks, UTF-8
//! validation, handle translation, limits and accounting. A `Host` implementation therefore deals
//! only in safe Rust types and never sees guest memory addresses.
//!
//! * Plain `fn`s are called from inside an execution slice; they must return quickly.
//! * `async fn`s back the guest's blocking calls: the app is parked while the future is pending,
//!   and the future is **dropped** if the app is killed meanwhile, so they must be cancel-safe.
//! * Optional subsystems have default implementations that report [`Errno::Unsupported`].
//! * No `Send` bounds anywhere: the runner lives on one cooperative executor.

use crate::abi::{Errno, Event, Font, LogLevel, Method, OpenFlags, SeekFrom, Stat};

/// A drawing primitive in surface coordinates. The host clips; any value may arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Pixel {
        x: i32,
        y: i32,
    },
    Line {
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        /// Stroke width, 1..=16.
        width: u8,
    },
    Rect {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        filled: bool,
    },
    RoundRect {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: i32,
        filled: bool,
    },
    Circle {
        cx: i32,
        cy: i32,
        r: i32,
        filled: bool,
    },
    Triangle {
        x0: i32,
        y0: i32,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
    },
}

/// A block of RGB565 pixels handed to [`Host::blit`].
#[derive(Clone, Copy, Debug)]
pub struct Blit<'a> {
    pub x: i32,
    pub y: i32,
    /// Source width in pixels (1..=1024).
    pub w: u32,
    /// Source height in pixels (1..=1024).
    pub h: u32,
    /// `w * h` little-endian RGB565 pixels, row by row (length already verified).
    pub pixels: &'a [u8],
    /// Pixels of this colour are skipped.
    pub key: Option<u16>,
    /// Integer magnification, 1..=8.
    pub scale: u8,
}

/// Wall-clock time as far as the host knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WallClock {
    /// Seconds since 1970-01-01T00:00:00Z.
    pub unix_secs: i64,
    /// Local offset from UTC in seconds, if a timezone is configured.
    pub utc_offset_secs: Option<i32>,
}

/// Battery state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Battery {
    pub percent: u8,
    pub charging: bool,
}

/// What the board offers. Apps query this (`caps()`, `info()`) to adapt; nothing in the runtime
/// assumes a particular board.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Caps {
    /// Bitmask of the hardware keys that exist (`1 = A`, `2 = B`, `4 = C`); 0 on touch-only boards.
    pub keys: u8,
    pub speaker: bool,
    pub mic: bool,
    /// Speaker and microphone can run at the same time.
    pub full_duplex: bool,
    /// Highest playback sample rate the board accepts without resampling, 0 if no speaker.
    pub speaker_max_hz: u32,
    /// Highest recording sample rate, 0 if no microphone.
    pub mic_max_hz: u32,
    pub sd_card: bool,
    pub battery: bool,
    pub vibration: bool,
    pub rtc: bool,
    pub imu: bool,
    /// External RAM in KiB, 0 if none.
    pub psram_kib: u32,
    /// Radius of rounded screen corners in pixels, 0 for a rectangular panel.
    pub corner_radius: u16,
    /// The screen reports touches. Without it apps only get key events.
    pub touch: bool,
    /// Black/white display: the host thresholds colours (by luminance).
    pub mono: bool,
    /// Slow display (e-paper): `present` blocks until the panel can take the next update.
    pub slow_refresh: bool,
    /// Typical interval between presents in ms (33 for a 30 Hz LCD, 300..2000 for e-paper).
    pub frame_ms: u16,
}

impl Caps {
    /// The `caps()` bitmask of the guest ABI.
    pub fn bits(&self) -> i32 {
        (self.keys != 0) as i32
            | (self.speaker as i32) << 1
            | (self.mic as i32) << 2
            | (self.full_duplex as i32) << 3
            | (self.sd_card as i32) << 4
            | (self.battery as i32) << 5
            | (self.vibration as i32) << 6
            | (self.rtc as i32) << 7
            | (self.imu as i32) << 8
            | (self.touch as i32) << 9
            | (self.mono as i32) << 10
            | (self.slow_refresh as i32) << 11
    }

    /// Capabilities of the M5Stack Core2 (the first target). The station derives what it
    /// reports from its board descriptor (`station::platform::BoardCaps`); these presets are
    /// what that gives on the two boards, for tests and tools.
    pub const CORE2_V13: Caps = Caps {
        keys: 7,
        speaker: true,
        mic: true,
        full_duplex: false,
        speaker_max_hz: 24_000,
        mic_max_hz: 16_000,
        sd_card: true,
        battery: true,
        vibration: true,
        rtc: true,
        imu: true,
        // (the 4 MiB the ESP32 maps of its 8 MB chip)
        psram_kib: 4096,
        corner_radius: 0,
        touch: true,
        mono: false,
        slow_refresh: false,
        frame_ms: 33,
    };

    /// Capabilities of the Waveshare ESP32-S3-ePaper-1.54 (200x200 black/white e-paper, two
    /// buttons, no touch, full-duplex audio); to be confirmed on hardware.
    pub const EPAPER_1IN54_V2: Caps = Caps {
        keys: 3,
        speaker: true,
        mic: true,
        full_duplex: true,
        speaker_max_hz: 24_000,
        mic_max_hz: 16_000,
        sd_card: true,
        battery: true,
        vibration: false,
        rtc: true,
        imu: false,
        psram_kib: 8192,
        corner_radius: 0,
        touch: false,
        mono: true,
        slow_refresh: true,
        frame_ms: 500,
    };
}

/// An outgoing HTTP request. All sizes are already checked against the app's limits.
#[derive(Clone, Copy, Debug)]
pub struct HttpRequest<'a> {
    pub method: Method,
    pub url: &'a str,
    /// `Name: value` lines separated by `\n`; may be empty.
    pub headers: &'a str,
    pub body: &'a [u8],
    pub timeout_ms: u32,
}

/// Head of an HTTP response; the body is streamed with [`Host::http_read`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    /// Host-side identifier of the open response (opaque to the runtime).
    pub id: u32,
    pub status: u16,
}

/// The environment of a running app. See the module documentation for the calling rules.
///
/// Colours are raw RGB565 (`u16`). Paths are app-relative, already normalised (no leading `/`,
/// no `.`/`..`/empty components) and at most `Limits::max_path` bytes; the host maps them below
/// the app's root. File and response ids are chosen by the host; the runtime maps them to guest
/// handles, enforces the handle limits and closes whatever is still open when the app ends.
#[allow(unused_variables)]
#[allow(async_fn_in_trait)]
pub trait Host {
    // ------------------------------------------------------------------ display

    /// Size of the app's surface in pixels (`(320, 240)` on the Core2; other boards differ and
    /// may be portrait). Must not change while an app runs.
    fn screen_size(&mut self) -> (u16, u16);
    /// Fill the surface with one colour.
    fn clear(&mut self, color: u16);
    /// Draw one primitive.
    fn draw(&mut self, shape: Shape, color: u16);
    /// Draw text with its top-left corner at `(x, y)` on a transparent background and return the
    /// advance width in pixels. Must cover ASCII and Cyrillic in every [`Font`], should cover
    /// Latin-1 (accents, `°`, `±`); draw `?` for anything else.
    fn text(&mut self, x: i32, y: i32, text: &str, font: Font, color: u16) -> i32;
    /// Width of `text` in pixels without drawing.
    fn text_width(&mut self, text: &str, font: Font) -> i32;
    /// Line height of a font in pixels.
    fn font_height(&mut self, font: Font) -> i32;
    /// Copy pixels to the surface.
    fn blit(&mut self, blit: Blit<'_>);
    /// Present what was drawn (flush dirty areas) and wait for the next frame tick. Returns the
    /// milliseconds since the previous `present` (0 for the first). This is the app's main
    /// pacing point: LCD hosts tick at about 30 Hz; a slow panel (e-paper) simply completes
    /// when it can take the next update, so a naive draw loop still works at 1-3 updates/s.
    /// Monochrome hosts threshold colours themselves.
    async fn present(&mut self) -> u32
    where
        Self: Sized;

    // ------------------------------------------------------------------ input

    /// Next queued input event, if any. Events are only delivered to the foreground app.
    fn poll_event(&mut self) -> Option<Event>;
    /// Wait for an input event; `None` timeout means forever. Returns `None` on timeout.
    async fn wait_event(&mut self, timeout_ms: Option<u32>) -> Option<Event>
    where
        Self: Sized;
    /// Current touch position while the screen is touched.
    fn touch(&mut self) -> Option<(i16, i16)>;
    /// Bitmask of the keys held now (`1 = A`, `2 = B`, `4 = C`).
    fn keys(&mut self) -> u8;

    // ------------------------------------------------------------------ time, system

    /// Monotonic milliseconds.
    fn now_ms(&mut self) -> u64;
    /// Wall clock, `None` until it is set (NTP).
    fn wall_clock(&mut self) -> Option<WallClock>;
    /// Sleep. Also used by the runner to throttle CPU-bound apps.
    async fn sleep_ms(&mut self, ms: u32)
    where
        Self: Sized;
    /// 32 random bits.
    fn random(&mut self) -> u32;
    /// One log line from the app (already cut to `Limits::max_log_line`, valid UTF-8).
    fn log(&mut self, level: LogLevel, msg: &str);
    /// Accounting hook: called by the runner after every interpreter entry (an execution slice
    /// or the part of one that ran up to a blocking call) with the fuel it consumed, host-call
    /// charges included. The sum over a run equals `AppStats::fuel`. Lets the embedder keep
    /// live CPU statistics and apply its own scheduling policy while `App::run` borrows the
    /// app. Must return quickly; the default does nothing.
    fn fuel_used(&mut self, fuel: u64) {}

    /// What the board offers.
    fn caps(&mut self) -> Caps;
    /// Short board identifier, e.g. `core2-v13`.
    fn board_name(&mut self) -> &str;
    /// Battery state, if known.
    fn battery(&mut self) -> Option<Battery> {
        None
    }
    /// Set the backlight, 0..=100 percent.
    fn set_backlight(&mut self, percent: u8) -> Result<(), Errno> {
        Err(Errno::Unsupported)
    }
    /// Run the vibration motor for `ms` (already capped at 2000).
    fn vibrate(&mut self, ms: u32) -> Result<(), Errno> {
        Err(Errno::Unsupported)
    }

    // ------------------------------------------------------------------ audio

    /// Queue a tone; must not block. `volume` is 0..=100.
    fn tone(&mut self, freq_hz: u32, ms: u32, volume: u8) -> Result<(), Errno> {
        Err(Errno::Unsupported)
    }
    /// Queue PCM for playback: 16-bit little-endian mono, `pcm.len()` is even. Completes when the
    /// samples are queued (copied), not when they have been played.
    async fn play_pcm(&mut self, pcm: &[u8], rate_hz: u32, volume: u8) -> Result<(), Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Start playing a WAV file from the app's files. Completes when playback has started.
    async fn play_file(&mut self, path: &str, volume: u8) -> Result<(), Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Wait until the playback queue is empty. Returns `false` on timeout.
    async fn audio_wait(&mut self, timeout_ms: Option<u32>) -> bool
    where
        Self: Sized,
    {
        true
    }
    /// Stop playback and drop queued audio. Also called when the app ends.
    fn audio_stop(&mut self) {}
    /// Record the microphone into `out` (16-bit LE mono at `rate_hz`) until it is full or `max_ms`
    /// passed (already capped by the app's limits). Returns the bytes written.
    async fn record(&mut self, out: &mut [u8], rate_hz: u32, max_ms: u32) -> Result<usize, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Record up to `max_ms` into a WAV file. Returns the milliseconds recorded.
    async fn record_file(&mut self, path: &str, rate_hz: u32, max_ms: u32) -> Result<u32, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }

    // ------------------------------------------------------------------ files

    /// Open a file and return a host file id.
    async fn fs_open(&mut self, path: &str, flags: OpenFlags) -> Result<u32, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Read into `buf`; `Ok(0)` is end of file.
    async fn fs_read(&mut self, file: u32, buf: &mut [u8]) -> Result<usize, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Write `data` (already clipped to the app's remaining write quota). Returns bytes written.
    async fn fs_write(&mut self, file: u32, data: &[u8]) -> Result<usize, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Seek; returns the new position.
    async fn fs_seek(&mut self, file: u32, pos: SeekFrom) -> Result<u64, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Close a file id. Must not fail; called for every id still open when the app ends.
    async fn fs_close(&mut self, file: u32)
    where
        Self: Sized,
    {
    }
    /// Delete a file or an empty directory.
    async fn fs_remove(&mut self, path: &str) -> Result<(), Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Create a directory and its parents.
    async fn fs_mkdir(&mut self, path: &str) -> Result<(), Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Rename a file.
    async fn fs_rename(&mut self, from: &str, to: &str) -> Result<(), Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// File metadata.
    async fn fs_stat(&mut self, path: &str) -> Result<Stat, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// List a directory: write names separated by `\n` (directories with a trailing `/`) into
    /// `out`, as much as fits, and return the full length of the listing.
    async fn fs_list(&mut self, path: &str, out: &mut [u8]) -> Result<usize, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }

    // ------------------------------------------------------------------ settings

    /// Read a per-app setting into `out` (as much as fits); returns the full value length.
    async fn kv_get(&mut self, key: &str, out: &mut [u8]) -> Result<usize, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Store a per-app setting.
    async fn kv_set(&mut self, key: &str, value: &[u8]) -> Result<(), Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Delete a per-app setting.
    async fn kv_remove(&mut self, key: &str) -> Result<(), Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }

    // ------------------------------------------------------------------ http

    /// Perform a request up to and including the response head.
    async fn http_request(&mut self, req: HttpRequest<'_>) -> Result<HttpResponse, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Copy a response header value into `out` (as much as fits); returns its full length.
    fn http_header(&mut self, id: u32, name: &str, out: &mut [u8]) -> Result<usize, Errno> {
        Err(Errno::Unsupported)
    }
    /// Read the next part of the body (`buf` is already clipped to the app's remaining response
    /// budget); `Ok(0)` is the end.
    async fn http_read(&mut self, id: u32, buf: &mut [u8]) -> Result<usize, Errno>
    where
        Self: Sized,
    {
        Err(Errno::Unsupported)
    }
    /// Close a response id. Must not fail; called for every id still open when the app ends.
    async fn http_close(&mut self, id: u32)
    where
        Self: Sized,
    {
    }
}

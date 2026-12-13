//! What the station core needs from a board: consumer-defined traits, plain `async fn`, no
//! `Send` bounds. The firmware (`firmware/src/platform`), the host simulator (`tools/hostsim`)
//! and the simulator (`crates/stationsim`) implement them.
//!
//! | Trait | Used by (now) | Used by (later) |
//! | --- | --- | --- |
//! | [`Display`] | UI task | wasm apps (`apprt::Host` drawing), `/dev/screen.*` |
//! | [`Input`] | UI task | apps (through the UI's app surface) |
//! | [`Wifi`] | app task (setup, reconnect) | shell `wifi` command |
//! | [`AudioIn`] / [`AudioOut`] | sonic receiver | dictation, calls (`grokvoice`/`audiokit`), `/dev/mic.wav`, `/dev/speaker`, apps |
//! | [`KvStore`] | settings, saved networks | `grokclient` `TokenStore` / `MachineStore`, app `kv_*` |
//! | [`Clock`] | status bar, time sync | `grokclient` (token expiry, DPoP `iat`), `vfs` timestamps |
//! | [`Rng`] | sonic session key | `grokclient` (PKCE, DPoP keys), TLS |
//! | [`Power`] | backlight, battery, reboot | shell `backlight` / `vibrate` / `reboot` |
//! | [`Net`] | HTTP `Date` time bootstrap | `grokclient::Connector`, `grokvoice` (TLS + ALPN), app `http` |
//! | [`SysInfo`] | Settings → About | `/proc/meminfo`, `/proc/version`, `uname` |
//! | [`BoardCaps`] | UI descriptor, policies | apps (`m5_v1` capability queries), shell |
#![allow(async_fn_in_trait)]

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use core::fmt;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;

pub use uimodel::{Key, Rect, TouchPhase};

// ------------------------------------------------------------------------------------------
// Board capabilities

/// Colour capability of the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorClass {
    /// RGB565 colour.
    Rgb565,
    /// 1 bit per pixel; the logical framebuffer stays RGB565 with only black and white in it.
    Mono,
}

/// Refresh capability of the panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshClass {
    /// LCD / OLED: tens of frames per second.
    Fast,
    /// E-paper: a partial update takes tenths of a second, a full one seconds.
    Slow,
}

/// Hardware keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyClass {
    /// None: everything is reached by touch.
    None,
    /// Three keys A/B/C in a row below the screen (M5Stack Core2).
    Abc,
    /// Two keys: BOOT reported as A, PWR as B (the Waveshare e-paper board; their gestures are
    /// its frontend's).
    Two,
}

/// Screen description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenCaps {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
    /// Corner radius of the visible glass (0 = square, half the short side = round).
    pub corner_radius: u16,
    /// Colour class.
    pub color: ColorClass,
    /// Refresh class.
    pub refresh: RefreshClass,
    /// The backlight (or front light) is dimmable.
    pub backlight: bool,
}

/// Input description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputCaps {
    /// A touch panel in screen coordinates.
    pub touch: bool,
    /// Hardware keys.
    pub keys: KeyClass,
}

/// Audio description.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioCaps {
    /// A microphone exists.
    pub mic: bool,
    /// A speaker exists.
    pub speaker: bool,
    /// Microphone and speaker can run at the same time. When false, [`AudioIn::open`] and
    /// [`AudioOut::open`] fail with [`AudioError::Busy`] while the other direction is leased.
    pub full_duplex: bool,
    /// Sample rates the microphone delivers natively (Hz).
    pub mic_rates: &'static [u32],
    /// Sample rates the speaker accepts natively (Hz).
    pub speaker_rates: &'static [u32],
    /// The microphone stream can hand out what the speaker plays, sample-aligned with what
    /// the microphone hears ([`MicStream::read_with_ref`]): the reference for the echo
    /// control of full-duplex calls. A codec's DAC loopback, or a board's own copy of what it
    /// wrote, delayed to match.
    pub echo_ref: bool,
}

/// What the board is, handed to the core at start-up. Portable code takes every hardware fact
/// from here: nothing hard-codes a screen size, the keys, the audio duplex mode or the presence
/// of a peripheral. The same descriptor is what apps and the shell will report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoardCaps {
    /// Board name, e.g. `"M5Stack Core2 v1.3"`.
    pub name: &'static str,
    /// The board's id, its model and hardware revision, e.g. `"core2-v13"`: what apps see
    /// (`sys::board()`), what update packages carry, the name of its build and release files
    /// (docs/architecture.md, "Boards").
    pub id: &'static str,
    /// Chip name, e.g. `"ESP32"`.
    pub chip: &'static str,
    pub screen: ScreenCaps,
    pub input: InputCaps,
    pub audio: AudioCaps,
    /// External RAM in bytes (0 = none).
    pub psram_bytes: u32,
    /// Flash size in bytes.
    pub flash_bytes: u32,
    /// A storage card slot exists.
    pub sd: bool,
    /// A battery / PMIC with a gauge exists.
    pub battery: bool,
    /// A vibration motor exists.
    pub vibration: bool,
    /// A battery-backed real-time clock exists.
    pub rtc: bool,
    /// An inertial sensor exists.
    pub imu: bool,
}

impl BoardCaps {
    /// M5Stack Core2 v1.3: ESP32, 320x240 colour touch LCD, keys A/B/C (touch zones below the
    /// screen), PDM microphone and I2S speaker sharing GPIO0 (half-duplex), AXP192, BM8563.
    pub const CORE2_V13: BoardCaps = BoardCaps {
        name: "M5Stack Core2 v1.3",
        id: "core2-v13",
        chip: "ESP32",
        screen: ScreenCaps {
            width: 320,
            height: 240,
            corner_radius: 0,
            color: ColorClass::Rgb565,
            refresh: RefreshClass::Fast,
            backlight: true,
        },
        input: InputCaps {
            touch: true,
            keys: KeyClass::Abc,
        },
        audio: AudioCaps {
            mic: true,
            speaker: true,
            full_duplex: false,
            mic_rates: &[16_000],
            speaker_rates: &[16_000, 24_000],
            echo_ref: false,
        },
        psram_bytes: 4 * 1024 * 1024,
        flash_bytes: 16 * 1024 * 1024,
        sd: true,
        battery: true,
        vibration: true,
        rtc: true,
        imu: true,
    };

    /// Waveshare ESP32-S3-ePaper-1.54: ESP32-S3, 200x200 black/white e-paper, BOOT + PWR
    /// buttons, no touch, ES8311 codec (full-duplex), PCF85063 RTC, SD slot.
    pub const EPAPER_1IN54_V2: BoardCaps = BoardCaps {
        name: "Waveshare ESP32-S3-ePaper-1.54 V2",
        id: "epaper-1in54-v2",
        chip: "ESP32-S3",
        screen: ScreenCaps {
            width: 200,
            height: 200,
            corner_radius: 0,
            color: ColorClass::Mono,
            refresh: RefreshClass::Slow,
            backlight: false,
        },
        input: InputCaps {
            touch: false,
            keys: KeyClass::Two,
        },
        audio: AudioCaps {
            mic: true,
            speaker: true,
            full_duplex: true,
            // (the codec runs at one fixed rate; the board resamples at the stream's edge:
            // the microphone and its reference to 16 kHz)
            mic_rates: &[16_000],
            speaker_rates: &[16_000, 24_000],
            echo_ref: true,
        },
        psram_bytes: 8 * 1024 * 1024,
        flash_bytes: 8 * 1024 * 1024,
        sd: true,
        battery: true,
        vibration: false,
        rtc: true,
        imu: false,
    };

    /// Calls run full duplex: the microphone stays open while the bot speaks. Only where the
    /// board can run both directions and hand out the speaker's signal with the microphone's
    /// ([`AudioCaps::echo_ref`]): the audio task's echo control needs it (`callaudio::echo`), and a
    /// call without echo control would hear the bot and let it interrupt itself. Elsewhere
    /// calls run in turns.
    pub fn duplex_calls(&self) -> bool {
        let audio = &self.audio;
        audio.mic && audio.speaker && audio.full_duplex && audio.echo_ref
    }

    /// The descriptor the UI is built from.
    pub fn screen_desc(&self) -> uimodel::ScreenDesc {
        uimodel::ScreenDesc {
            width: self.screen.width,
            height: self.screen.height,
            corner_radius: self.screen.corner_radius,
            color: match self.screen.color {
                ColorClass::Rgb565 => uimodel::ColorClass::Rgb565,
                ColorClass::Mono => uimodel::ColorClass::Mono,
            },
            refresh: match self.screen.refresh {
                RefreshClass::Fast => uimodel::RefreshClass::Fast,
                RefreshClass::Slow => uimodel::RefreshClass::Slow,
            },
            touch: self.input.touch,
            keys: match self.input.keys {
                KeyClass::None => uimodel::Keys::None,
                KeyClass::Abc => uimodel::Keys::Abc,
                KeyClass::Two => uimodel::Keys::Two,
            },
            // (the call screen shows turns and the interrupt on boards whose calls take turns)
            full_duplex: self.duplex_calls(),
        }
    }
}

// ------------------------------------------------------------------------------------------
// Display and input

/// The panel behind a logical RGB565 framebuffer.
///
/// The framebuffer is the single source of truth: the UI (and later apps) draw into
/// [`Display::frame`], then name the rectangles that changed. A fast colour panel pushes exactly
/// those pixels. A mono / slow panel converts them to its own format and decides how to refresh
/// (partial update of the bounding box, a full refresh every so often, rate limiting); `flush`
/// returns when the picture is on the glass, so the UI naturally coalesces changes that happen
/// meanwhile.
pub trait Display {
    /// The framebuffer type.
    type Frame: DrawTarget<Color = Rgb565, Error = core::convert::Infallible>;

    /// The framebuffer to draw into. Its size is `BoardCaps::screen`.
    fn frame(&mut self) -> &mut Self::Frame;

    /// Bring the given rectangles (disjoint, inside the screen) to the glass.
    async fn flush(&mut self, dirty: &[Rect]);

    /// The picture is about to change completely (a new screen): a good moment for a slow
    /// panel's full refresh. Said before the `flush` of that picture. Fast panels ignore it.
    fn prefer_full(&mut self) {}
}

/// One input event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvent {
    /// Touch sample in screen coordinates.
    Touch { phase: TouchPhase, x: i16, y: i16 },
    /// Key edge.
    Key {
        key: Key,
        /// Pressed (true) or released.
        down: bool,
    },
}

/// Touch panel and keys as one stream of events.
pub trait Input {
    /// The next event and when it happened. Cancel-safe: dropping the future loses no event.
    ///
    /// The time is taken where the event is produced, not where it is consumed: the UI task
    /// may be busy with a panel refresh for hundreds of milliseconds (e-paper), and a long
    /// press is measured between the two edges of a key.
    async fn next(&mut self) -> (InputEvent, embassy_time::Instant);
}

// ------------------------------------------------------------------------------------------
// WiFi

/// Security of a scanned network, as far as the station cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WifiAuth {
    /// No password.
    Open,
    /// WEP (legacy; treated as "needs a password").
    Wep,
    /// WPA / WPA2 / WPA3 personal (pre-shared key or SAE).
    Psk,
    /// 802.1X: cannot be joined with a password alone.
    Enterprise,
}

/// One access point seen by a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanEntry {
    /// SSID bytes as UTF-8 (lossy). Empty for a hidden network.
    pub ssid: String,
    /// Signal strength in dBm.
    pub rssi: i8,
    /// Security.
    pub auth: WifiAuth,
    /// Primary channel.
    pub channel: u8,
    pub bssid: [u8; 6],
}

/// What to join.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub ssid: String,
    /// Password bytes; empty for an open network.
    pub password: Vec<u8>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // never print the password
        write!(
            f,
            "Credentials {{ ssid: {:?}, password: <{} bytes> }}",
            self.ssid,
            self.password.len()
        )
    }
}

/// Why a connection attempt failed or a connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    /// The access point rejected the key, or the 4-way handshake did not complete.
    AuthFailed,
    /// No access point with this SSID answered.
    NotFound,
    /// Association timed out or was refused for another reason.
    Timeout,
    /// Associated, but no address was obtained (DHCP).
    NoAddress,
    /// The access point went away (beacons lost) or sent us away.
    Lost,
    /// Disconnected on our own request.
    Requested,
    /// Anything else; the payload is the platform's raw reason code.
    Other(u16),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LinkError::AuthFailed => f.write_str("authentication failed"),
            LinkError::NotFound => f.write_str("network not found"),
            LinkError::Timeout => f.write_str("timed out"),
            LinkError::NoAddress => f.write_str("no address"),
            LinkError::Lost => f.write_str("connection lost"),
            LinkError::Requested => f.write_str("disconnected"),
            LinkError::Other(c) => write!(f, "error {c}"),
        }
    }
}

/// A command could not be accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WifiError {
    /// Another operation is in progress.
    Busy,
    /// SSID or password are not acceptable (too long, …).
    InvalidCredentials,
    /// The radio failed.
    Driver(i32),
}

impl fmt::Display for WifiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WifiError::Busy => f.write_str("busy"),
            WifiError::InvalidCredentials => f.write_str("invalid credentials"),
            WifiError::Driver(c) => write!(f, "driver error {c}"),
        }
    }
}

/// An established link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkInfo {
    pub ssid: String,
    /// Our IPv4 address.
    pub ip: [u8; 4],
    /// Signal strength in dBm at connection time.
    pub rssi: i8,
    pub channel: u8,
}

/// Link state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkStatus {
    /// Not connected.
    Down,
    /// A connection attempt is in progress.
    Connecting,
    /// Connected with an address.
    Up(LinkInfo),
}

/// Asynchronous results and notifications.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WifiEvent {
    /// A scan finished.
    ScanDone(Result<Vec<ScanEntry>, WifiError>),
    /// The connection attempt succeeded: associated and an address obtained.
    Connected(LinkInfo),
    /// The connection attempt failed.
    ConnectFailed(LinkError),
    /// An established link went down.
    Disconnected(LinkError),
}

/// The WiFi station.
///
/// Command / event shaped: `scan` and `connect` return as soon as the request is accepted, the
/// outcome arrives through [`Wifi::next_event`]. This keeps the app's event loop free to react
/// to the user while the radio works, and maps directly onto a driver task on another core.
///
/// Rules: at most one scan and one connection attempt at a time; `connect` while connected
/// drops the old link first (without a `Disconnected` event); `disconnect` aborts an attempt in
/// progress (no `ConnectFailed` event follows) and ends an established link (no `Disconnected`
/// event follows either: the caller asked for it).
pub trait Wifi {
    /// Start a scan; answered by [`WifiEvent::ScanDone`].
    async fn scan(&mut self) -> Result<(), WifiError>;
    /// Start joining; answered by [`WifiEvent::Connected`] or [`WifiEvent::ConnectFailed`].
    async fn connect(&mut self, creds: &Credentials) -> Result<(), WifiError>;
    /// Leave the network / abort the attempt.
    async fn disconnect(&mut self);
    /// Current link state (with fresh signal strength when up).
    fn status(&self) -> LinkStatus;
    /// The next event. Cancel-safe.
    async fn next_event(&mut self) -> WifiEvent;

    /// The radio may sleep between the access point's beacons (`true`) or must stay awake
    /// (`false`): the station says when nobody is waiting for the network. Saves power,
    /// costs latency for what arrives. Platforms without such a mode ignore it.
    fn set_power_save(&mut self, _on: bool) {}
}

// ------------------------------------------------------------------------------------------
// Audio

/// Audio failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioError {
    /// The other direction holds the lease on a half-duplex board (or this direction is
    /// already open).
    Busy,
    /// The device cannot run at the requested rate.
    UnsupportedRate,
    /// The board has no such device.
    Absent,
    /// The driver failed (overrun, DMA error).
    Driver,
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AudioError::Busy => "audio device busy",
            AudioError::UnsupportedRate => "unsupported sample rate",
            AudioError::Absent => "no such audio device",
            AudioError::Driver => "audio driver error",
        })
    }
}

/// A running capture. Dropping it stops the microphone and releases the lease.
pub trait MicStream {
    /// Fill `buf` with up to `buf.len()` mono samples; returns how many (at least one). Waits
    /// for samples; an implementation delivers in chunks of 10–40 ms.
    async fn read(&mut self, buf: &mut [i16]) -> Result<usize, AudioError>;

    /// Like [`MicStream::read`], and into `spk` what the speaker played at the same moments:
    /// `spk[i]` is what was sounding when `mic[i]` was heard (silence while nothing plays).
    /// Both take the same count. Boards with [`AudioCaps::echo_ref`]; the others `Absent`.
    async fn read_with_ref(
        &mut self,
        mic: &mut [i16],
        spk: &mut [i16],
    ) -> Result<usize, AudioError> {
        let _ = (mic, spk);
        Err(AudioError::Absent)
    }
}

/// A running playback. Dropping it stops the speaker and releases the lease.
pub trait SpeakerStream {
    /// Queue mono samples; waits while the device buffer is full.
    async fn write(&mut self, pcm: &[i16]) -> Result<(), AudioError>;
    /// Wait until everything queued has been played.
    async fn drain(&mut self) -> Result<(), AudioError>;
}

/// The microphone. The stream it hands out is the lease: it borrows the device, so a second
/// capture cannot be opened, and on half-duplex boards the speaker cannot be opened while it
/// lives (see [`DuplexLock`]).
pub trait AudioIn {
    /// The capture stream.
    type Stream<'a>: MicStream
    where
        Self: 'a;
    /// Start capturing PCM i16 mono at `rate_hz`.
    async fn open(&mut self, rate_hz: u32) -> Result<Self::Stream<'_>, AudioError>;
    /// [`Self::open`] for a loud source close to the microphone: the sound modem's, a phone
    /// held to the board at full volume. A board whose microphone would clip on it trades
    /// gain for headroom (the modem's receiver does not care about the level); by default the
    /// same as [`Self::open`].
    async fn open_loud(&mut self, rate_hz: u32) -> Result<Self::Stream<'_>, AudioError> {
        self.open(rate_hz).await
    }
}

/// The speaker; the mirror image of [`AudioIn`].
pub trait AudioOut {
    /// The playback stream.
    type Stream<'a>: SpeakerStream
    where
        Self: 'a;
    /// Start playing PCM i16 mono at `rate_hz`.
    async fn open(&mut self, rate_hz: u32) -> Result<Self::Stream<'_>, AudioError>;
    /// Output volume 0..=100 for streams opened from now on.
    fn set_volume(&mut self, percent: u8);
}

/// Direction of an audio lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDir {
    /// Microphone.
    In,
    /// Speaker.
    Out,
}

/// The arbitration between microphone and speaker that half-duplex backends share (both of
/// their device objects hold a reference). Full-duplex backends create it with
/// `DuplexLock::new(true)` and never get refused. Single-executor use only (it is `!Sync`).
#[derive(Debug)]
pub struct DuplexLock {
    full_duplex: bool,
    held: Cell<Option<AudioDir>>,
    both: Cell<bool>,
}

impl DuplexLock {
    /// A lock for a board that is (or is not) full-duplex.
    pub const fn new(full_duplex: bool) -> Self {
        Self {
            full_duplex,
            held: Cell::new(None),
            both: Cell::new(false),
        }
    }

    /// Take the lease for one direction; `Err(Busy)` while the other one is active on a
    /// half-duplex board. The lease ends when the returned guard is dropped.
    pub fn acquire(&self, dir: AudioDir) -> Result<DuplexLease<'_>, AudioError> {
        match self.held.get() {
            None => self.held.set(Some(dir)),
            Some(d) if d == dir => return Err(AudioError::Busy),
            Some(_) if self.full_duplex && !self.both.get() => self.both.set(true),
            Some(_) => return Err(AudioError::Busy),
        }
        Ok(DuplexLease { lock: self, dir })
    }

    /// Which direction is active (one of them when both are).
    pub fn active(&self) -> Option<AudioDir> {
        self.held.get()
    }
}

/// Proof that one audio direction may run. Dropping it releases the direction.
#[derive(Debug)]
pub struct DuplexLease<'a> {
    lock: &'a DuplexLock,
    dir: AudioDir,
}

impl DuplexLease<'_> {
    /// The direction this lease is for.
    pub fn dir(&self) -> AudioDir {
        self.dir
    }
}

impl Drop for DuplexLease<'_> {
    fn drop(&mut self) {
        if self.lock.both.get() {
            self.lock.both.set(false);
            let other = match self.dir {
                AudioDir::In => AudioDir::Out,
                AudioDir::Out => AudioDir::In,
            };
            self.lock.held.set(Some(other));
        } else {
            self.lock.held.set(None);
        }
    }
}

// ------------------------------------------------------------------------------------------
// Persistent settings

/// Store failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvError {
    /// The buffer is too small for the stored value.
    BufferTooSmall,
    /// Key or value too large for the store.
    TooLarge,
    /// No room left.
    Full,
    /// The medium failed or the store is corrupt.
    Storage,
}

impl fmt::Display for KvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            KvError::BufferTooSmall => "buffer too small",
            KvError::TooLarge => "value too large",
            KvError::Full => "store full",
            KvError::Storage => "storage error",
        })
    }
}

/// Largest value a store must accept.
pub const KV_MAX_VALUE: usize = 3072;
/// Longest key a store must accept (ASCII).
pub const KV_MAX_KEY: usize = 24;

/// A small persistent key → bytes map: settings, saved networks, later tokens and the machine
/// identity. Every `set` / `remove` is atomic and durable when it returns: after a power loss
/// the key has either the old or the new value.
pub trait KvStore {
    /// Read `key` into `buf`; `Ok(None)` if absent, otherwise the value length.
    async fn get(&mut self, key: &str, buf: &mut [u8]) -> Result<Option<usize>, KvError>;
    /// Store `value` under `key`.
    async fn set(&mut self, key: &str, value: &[u8]) -> Result<(), KvError>;
    /// Delete `key` (absent is fine).
    async fn remove(&mut self, key: &str) -> Result<(), KvError>;
}

// ------------------------------------------------------------------------------------------
// Time, randomness, power, system

/// Wall clock. Monotonic time is `embassy_time::Instant` everywhere; this trait adds the
/// calendar, which may be unknown until an RTC or the network supplies it.
pub trait Clock {
    /// Unix time in seconds (UTC), if known.
    fn now_unix(&self) -> Option<u64>;
    /// Set the wall clock (and the battery-backed RTC, if there is one).
    async fn set_unix(&mut self, unix_s: u64);
    /// Milliseconds since start (monotonic).
    fn uptime_ms(&self) -> u64 {
        embassy_time::Instant::now().as_millis()
    }
}

/// Cryptographically secure random bytes (hardware RNG with the radio on).
pub trait Rng {
    /// Fill `buf`.
    fn fill(&mut self, buf: &mut [u8]);
}

/// Battery state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Battery {
    /// Charge 0..=100.
    pub percent: u8,
    /// External power is connected.
    pub charging: bool,
    /// Voltage in millivolts.
    pub millivolts: u16,
}

/// How long [`Power::nudge`] runs the vibration motor.
pub const NUDGE_MS: u64 = 70;

/// Backlight, vibration, battery, reboot.
pub trait Power {
    /// Backlight 0..=100 (ignored on boards without one).
    async fn set_backlight(&mut self, percent: u8);
    /// Vibration motor on / off (ignored on boards without one).
    async fn set_vibration(&mut self, on: bool);
    /// A short physical acknowledgement (the wake word was heard): a buzz of the vibration
    /// motor by default; a board without one blinks a LED or does nothing.
    async fn nudge(&mut self) {
        self.set_vibration(true).await;
        embassy_time::Timer::after(embassy_time::Duration::from_millis(NUDGE_MS)).await;
        self.set_vibration(false).await;
    }
    /// Battery state, `None` without a gauge or battery.
    async fn battery(&mut self) -> Option<Battery>;
    /// Restart the device. On hardware this does not return; mocks return and the app task
    /// then ends with [`crate::Exit::Reboot`].
    async fn reboot(&mut self);
}

/// Heap numbers for the About page and `/proc/meminfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemInfo {
    /// Free internal RAM, bytes.
    pub internal_free: u32,
    /// Lowest free internal RAM seen since start, bytes.
    pub internal_min_free: u32,
    /// Free external RAM, bytes.
    pub psram_free: u32,
    /// Lowest free external RAM seen since start, bytes.
    pub psram_min_free: u32,
    /// External RAM the firmware found and gave to the heap, bytes (0 = not known). On the
    /// ESP32 this can be less than the chip has: the address mode decides how much is mapped.
    pub psram_total: u32,
}

/// Facts about the running system.
pub trait SysInfo {
    /// Heap state.
    fn mem(&self) -> MemInfo;
    /// Firmware version string.
    fn version(&self) -> &str;
    /// Why the station last restarted, when it did not do so on purpose ("watchdog",
    /// "brown-out"); empty otherwise. Shown next to the version on the About page.
    fn last_reset(&self) -> &str {
        ""
    }
}

// ------------------------------------------------------------------------------------------
// Network connections

/// Connection failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetError {
    /// No link.
    Offline,
    /// The name did not resolve.
    Dns,
    /// TCP connect refused, reset or unreachable.
    Connect,
    /// TLS handshake failed for a reason other than the certificate.
    Tls,
    /// The server certificate did not verify (chain, name or date).
    Certificate,
    /// No answer in time.
    Timeout,
    /// The peer closed or reset an established connection.
    Closed,
    /// No socket or memory left.
    Resources,
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NetError::Offline => "offline",
            NetError::Dns => "name resolution failed",
            NetError::Connect => "connection failed",
            NetError::Tls => "TLS failure",
            NetError::Certificate => "certificate not trusted",
            NetError::Timeout => "timed out",
            NetError::Closed => "connection closed",
            NetError::Resources => "out of sockets or memory",
        })
    }
}

impl embedded_io_async::Error for NetError {
    fn kind(&self) -> embedded_io_async::ErrorKind {
        use embedded_io_async::ErrorKind as K;
        match self {
            NetError::Offline => K::NotConnected,
            NetError::Timeout => K::TimedOut,
            NetError::Closed => K::ConnectionReset,
            NetError::Resources => K::OutOfMemory,
            _ => K::Other,
        }
    }
}

impl core::error::Error for NetError {}

/// How to secure a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security<'a> {
    /// Plain TCP.
    Plain,
    /// TLS 1.2+ with certificate and host-name verification against the platform's roots.
    Tls {
        /// ALPN protocols to offer, most preferred first (may be empty), e.g. `["http/1.1"]`.
        alpn: &'a [&'a str],
    },
}

/// Where to connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint<'a> {
    /// Host name (also the TLS server name) or a literal IPv4 address.
    pub host: &'a str,
    pub port: u16,
    /// Security.
    pub security: Security<'a>,
}

/// An open byte stream.
///
/// [`grokvoice::RxOffload`]: a connection may run a call's receive side where its data arrives
/// (the firmware: in the radio's frames on the second core); the default is "cannot".
pub trait Connection:
    embedded_io_async::Read<Error = NetError>
    + embedded_io_async::Write<Error = NetError>
    + grokvoice::RxOffload
{
    /// Close in an orderly way (TLS close_notify, TCP FIN). Dropping without closing aborts.
    async fn close(&mut self);
}

/// Outgoing connections: the shape `grokclient::Connector` and `grokvoice` (TLS with ALPN)
/// adapt to. TLS record buffers and socket buffers belong to the implementation (PSRAM on the
/// ESP32); the number of simultaneous connections is limited (≤ 2 long-lived + 1 transient).
pub trait Net {
    /// The stream type. It owns what it needs: dropping it closes the connection.
    type Conn: Connection;
    /// Resolve, connect and (for TLS) handshake.
    async fn connect(&self, to: &Endpoint<'_>) -> Result<Self::Conn, NetError>;
}

// ------------------------------------------------------------------------------------------
// The data partition, the screen as others see it, synthetic input

pub use vfs::nor::{BlockDevice, BlockError};

/// Read access to the picture for whoever is not the UI task (screenshots through
/// `/dev/screen.*`). Used from the task that runs the shell, which on the firmware sits on the
/// other core than the framebuffer: an implementation there copies the frame over on `freeze`
/// (through internal RAM) and serves `read` from its own copy.
pub trait Screen {
    /// Make the picture stable until the matching [`Screen::thaw`]. Calls nest.
    fn freeze(&self);
    /// End of a [`Screen::freeze`].
    fn thaw(&self);
    /// Copy `out.len()` RGB565 pixels of row `y` starting at column `x`.
    fn read(&self, x: u16, y: u16, out: &mut [u16]);
}

/// Synthetic input: events go into the same stream the touch panel and keys feed.
pub trait Injector {
    /// Deliver one event.
    async fn inject(&self, event: InputEvent);
}

/// Everything a board provides to the PRO-core side of the station, as one bundle of types.
pub trait Platform: 'static {
    /// WiFi station.
    type Wifi: Wifi;
    /// Settings store.
    type Kv: KvStore;
    /// Wall clock.
    type Clock: Clock;
    /// Random numbers.
    type Rng: Rng;
    /// Backlight, battery, reboot.
    type Power: Power;
    /// Outgoing connections.
    type Net: Net;
    /// Heap numbers and version.
    type Sys: SysInfo;
    /// The data partition for the flash filesystem (4 KiB erase blocks).
    type Flash: BlockDevice + 'static;
    /// The picture, for screenshots.
    type Screen: Screen;
    /// Synthetic input.
    type Inject: Injector;
    /// The whole flash chip (absolute offsets) for the firmware updater: single-sector
    /// erases, word-aligned programs that may clear further bits of a programmed word.
    type UpdateFlash: embedded_storage::nor_flash::MultiwriteNorFlash + 'static;
    /// The updater's 4 KiB working buffer, somewhere the flash driver can program from
    /// (internal RAM on the ESP32: never PSRAM, never a stack).
    type PageBuf: core::ops::DerefMut<Target = fwupdate::PageBuf> + 'static;
    /// The board's screens (the UI task runs them): asked here where apps go and for the QR
    /// codes encoded ahead on this core.
    type Frontend: uimodel::Frontend;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_duplex_lock_refuses_the_other_direction() {
        let l = DuplexLock::new(false);
        let mic = l.acquire(AudioDir::In).unwrap();
        assert_eq!(l.acquire(AudioDir::Out).unwrap_err(), AudioError::Busy);
        assert_eq!(l.acquire(AudioDir::In).unwrap_err(), AudioError::Busy);
        drop(mic);
        let spk = l.acquire(AudioDir::Out).unwrap();
        assert_eq!(l.acquire(AudioDir::In).unwrap_err(), AudioError::Busy);
        drop(spk);
        assert!(l.active().is_none());
    }

    #[test]
    fn full_duplex_lock_allows_both_but_not_twice() {
        let l = DuplexLock::new(true);
        let mic = l.acquire(AudioDir::In).unwrap();
        let spk = l.acquire(AudioDir::Out).unwrap();
        assert_eq!(l.acquire(AudioDir::In).unwrap_err(), AudioError::Busy);
        drop(mic);
        assert_eq!(l.active(), Some(AudioDir::Out));
        let mic = l.acquire(AudioDir::In).unwrap();
        drop(spk);
        drop(mic);
        assert!(l.active().is_none());
    }

    #[test]
    fn presets_map_to_the_ui_presets() {
        assert_eq!(BoardCaps::CORE2_V13.screen_desc(), uimodel::ScreenDesc::CORE2_V13);
        assert_eq!(
            BoardCaps::EPAPER_1IN54_V2.screen_desc(),
            uimodel::ScreenDesc::EPAPER_1IN54_V2
        );
        // full duplex needs the reference for the echo control: without it, turns
        let mut caps = BoardCaps::EPAPER_1IN54_V2;
        assert!(caps.duplex_calls());
        caps.audio.echo_ref = false;
        assert!(!caps.duplex_calls() && !caps.screen_desc().full_duplex);
        assert!(!BoardCaps::CORE2_V13.duplex_calls());
    }

    #[test]
    fn credentials_debug_hides_the_password() {
        let c = Credentials {
            ssid: "net".into(),
            password: b"hunter2-secret".to_vec(),
        };
        let s = alloc::format!("{c:?}");
        assert!(!s.contains("hunter2"));
    }
}

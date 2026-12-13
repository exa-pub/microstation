//! What the app service needs from the station: consumer-defined traits, plain `async fn`, no
//! `Send` bounds. `crates/station` adapts its own platform layer to these; the test kit
//! ([`crate::testkit`]) implements them in memory.
//!
//! | Trait | Station side |
//! | --- | --- |
//! | [`Surface`] | the framebuffer (`Display::frame`) + `Display::flush` |
//! | [`AudioOut`] / [`AudioIn`] | the speaker / microphone streams (the stream is the lease) |
//! | [`HttpClient`] | an HTTP/1.1 client over `Net` (plain and TLS) |
//! | [`System`] | clock, time zone, RNG, battery, backlight, vibration, heap numbers |
//! | [`Settings`] | the persistent key-value store |
#![allow(async_fn_in_trait)]

use alloc::rc::Rc;
use core::fmt;

use embedded_graphics::draw_target::DrawTarget;
use embedded_graphics::pixelcolor::Rgb565;

pub use uimodel::{AppAreas, Rect};

// ------------------------------------------------------------------------------------------
// Board

/// What the board is, as far as apps are concerned. The station builds it from its own
/// capability descriptor; nothing in this crate assumes a screen size, keys, touch, the audio
/// duplex mode or the presence of a peripheral.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Board {
    /// Short identifier reported to apps (`sys::board()`), e.g. `core2-v13`.
    pub name: &'static str,
    /// Capabilities reported to apps (`sys::caps()`); `frame_ms` is replaced by the pacing
    /// policy of this crate.
    pub caps: apprt::Caps,
    /// The screen as the UI sees it (a `fullscreen` app has all of it).
    pub screen: uimodel::ScreenDesc,
    /// Sample rates the speaker accepts natively (other rates are resampled here).
    pub speaker_rates: &'static [u32],
    /// Sample rates the microphone delivers natively.
    pub mic_rates: &'static [u32],
    /// Where the board's frontend puts apps that are not fullscreen
    /// (`uimodel::Frontend::app_areas`).
    pub areas: AppAreas,
}

impl Board {
    /// M5Stack Core2: 320x240 colour touch LCD, keys A/B/C, half-duplex audio. (The station
    /// builds its `Board` from its own board descriptor; this is what that gives on the Core2.)
    pub const CORE2_V13: Board = Board {
        name: "core2-v13",
        caps: apprt::Caps::CORE2_V13,
        screen: uimodel::ScreenDesc::CORE2_V13,
        speaker_rates: &[16_000, 24_000],
        mic_rates: &[16_000],
        // (its frontend: the body below the status bar, for the home app too)
        areas: AppAreas {
            window: Rect::new(0, 28, 320, 212),
            home: None,
        },
    };

    /// Waveshare ESP32-S3-ePaper-1.54: 200x200 black/white e-paper, two keys, no touch.
    pub const EPAPER_1IN54_V2: Board = Board {
        name: "epaper-1in54-v2",
        caps: apprt::Caps::EPAPER_1IN54_V2,
        screen: uimodel::ScreenDesc::EPAPER_1IN54_V2,
        speaker_rates: &[16_000, 24_000],
        mic_rates: &[16_000],
        // (its frontend: status bar, the app, the hint bar; the home app is the strip above
        // Home's rows)
        areas: AppAreas {
            window: Rect::new(0, 20, 200, 160),
            home: Some(Rect::new(0, 20, 200, 40)),
        },
    };

    /// The rectangle (screen coordinates) an app of the given kind draws in: the whole screen
    /// for `fullscreen` apps, the frontend's window otherwise ([`Board::areas`]). This is also
    /// what the frontend's `app_surface()` reports.
    pub fn app_rect(&self, fullscreen: bool) -> Rect {
        if fullscreen {
            self.screen.bounds()
        } else {
            self.areas.window
        }
    }

    /// The home app's rectangle: [`Board::app_rect`], unless the frontend has a place of its
    /// own for it (then that, whatever the app's manifest asks for: Home's rows stay below
    /// it).
    pub fn home_rect(&self, fullscreen: bool) -> Rect {
        match self.areas.home {
            Some(r) => r,
            None => self.app_rect(fullscreen),
        }
    }
}

// ------------------------------------------------------------------------------------------
// Display

/// The station's framebuffer in **screen coordinates**, plus the way to bring a region to the
/// glass. The service only writes inside the rectangle the station granted with
/// [`crate::AppService::surface`], and only from its own `run()` task.
///
/// Apps draw into a private picture (their backing store); the service copies changed regions
/// with `fill_contiguous` and then calls [`Surface::present`]. Colours are RGB565 on every
/// board: a mono panel thresholds them in the board layer.
pub trait Surface: DrawTarget<Color = Rgb565> {
    /// Bring `dirty` (inside the granted rectangle) to the glass.
    ///
    /// Fast panels return as soon as the pixels are on their way. Slow panels (e-paper) return
    /// when the panel can take the next update, which is what paces apps there. Must be
    /// cancel-safe: when the future is dropped the service presents the region again later.
    async fn present(&mut self, dirty: Rect);
}

// ------------------------------------------------------------------------------------------
// Audio

/// Audio failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioError {
    /// The device is in use (the system holds it, or the other direction on a half-duplex
    /// board).
    Busy,
    /// No such device, or it cannot run at this rate.
    Unsupported,
    /// The driver failed.
    Failed,
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AudioError::Busy => "audio device busy",
            AudioError::Unsupported => "audio not supported",
            AudioError::Failed => "audio driver error",
        })
    }
}

/// A running playback. Dropping it stops the speaker and releases the lease.
pub trait SpeakerStream {
    /// Queue mono samples; waits while the device buffer is full. Cancel-safe.
    async fn write(&mut self, pcm: &[i16]) -> Result<(), AudioError>;
    /// Wait until everything queued has been played.
    async fn drain(&mut self) -> Result<(), AudioError>;
}

/// The speaker. The stream is the lease: the service opens one only while an app has sound
/// queued, never keeps it across an idle queue, and drops it at once when the station revokes
/// audio ([`crate::AppService::set_audio_enabled`]).
pub trait AudioOut {
    /// The playback stream.
    type Stream<'a>: SpeakerStream
    where
        Self: 'a;
    /// Start playing PCM i16 mono at `rate_hz` (one of [`Board::speaker_rates`]).
    async fn open(&mut self, rate_hz: u32) -> Result<Self::Stream<'_>, AudioError>;
}

/// A running capture. Dropping it stops the microphone and releases the lease.
pub trait MicStream {
    /// Fill `buf` with up to `buf.len()` mono samples; returns how many (at least one).
    async fn read(&mut self, buf: &mut [i16]) -> Result<usize, AudioError>;
}

/// The microphone; a stream exists only inside one `record` call of an app.
pub trait AudioIn {
    /// The capture stream.
    type Stream<'a>: MicStream
    where
        Self: 'a;
    /// Start capturing PCM i16 mono at `rate_hz` (one of [`Board::mic_rates`]).
    async fn open(&mut self, rate_hz: u32) -> Result<Self::Stream<'_>, AudioError>;
}

// ------------------------------------------------------------------------------------------
// HTTP

/// HTTP transport failure (HTTP error statuses are not errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpError {
    /// The URL is not acceptable (scheme, syntax) or the request is refused by policy.
    BadUrl,
    /// No link, DNS failure, connection refused or reset, TLS failure.
    Network,
    /// No answer in time.
    Timeout,
    /// The peer did not speak HTTP, or the message is larger than the client accepts.
    Protocol,
    /// No socket or memory left.
    Busy,
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HttpError::BadUrl => "bad URL",
            HttpError::Network => "network error",
            HttpError::Timeout => "timed out",
            HttpError::Protocol => "protocol error",
            HttpError::Busy => "no free connection",
        })
    }
}

/// Head of an outgoing request.
#[derive(Debug, Clone, Copy)]
pub struct HttpRequest<'a> {
    /// `GET`, `POST`, ...
    pub method: &'a str,
    /// `http://` or `https://` URL.
    pub url: &'a str,
    /// Extra header lines `Name: value` separated by `\n`; may be empty.
    pub headers: &'a str,
    /// Length of the body the source will deliver; `None` = unknown: send it chunked.
    /// `Some(0)` = no body.
    pub body_len: Option<u64>,
}

/// The request body, pulled by the client while it sends.
pub trait BodySource {
    /// Next piece of the body; `Ok(0)` = end.
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, HttpError>;
}

/// A body that is already in memory.
pub struct SliceBody<'a>(pub &'a [u8]);

impl BodySource for SliceBody<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, HttpError> {
        let n = self.0.len().min(buf.len());
        buf[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        Ok(n)
    }
}

/// An open response: head received, body streamed on demand. Dropping it closes (or returns)
/// the connection.
pub trait HttpResponse {
    /// Status code.
    fn status(&self) -> u16;
    /// Value of a response header (case-insensitive name), if present.
    fn header(&self, name: &str) -> Option<&str>;
    /// Next piece of the body; `Ok(0)` = end. Cancel-safe.
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, HttpError>;
}

/// The station's HTTP client (http and https, certificate verification, redirects are the
/// client's policy). The service bounds everything it passes through: request and response
/// sizes, the number of open responses and all timeouts (it wraps every call in
/// `embassy_time::with_timeout`, so an implementation needs no timers of its own).
pub trait HttpClient {
    /// The open response.
    type Response<'a>: HttpResponse
    where
        Self: 'a;
    /// Send the request and read the response head. Cancel-safe (dropping aborts).
    async fn request<'a, B: BodySource>(
        &'a self,
        req: &HttpRequest<'_>,
        body: &mut B,
    ) -> Result<Self::Response<'a>, HttpError>;
}

// ------------------------------------------------------------------------------------------
// System

/// Free heap, for admission control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemFree {
    /// Free internal RAM in bytes.
    pub internal: usize,
    /// Free external RAM (PSRAM) in bytes.
    pub external: usize,
}

/// Small synchronous services. Everything here must return quickly: these methods are called
/// from inside an execution slice. Slow hardware (PMIC over I2C) is served from cached values
/// and queued commands on the station side.
pub trait System {
    /// Unix time in seconds (UTC), `None` until the clock is set.
    fn unix_time(&self) -> Option<i64>;
    /// Local offset from UTC in seconds, if a time zone is configured.
    fn utc_offset_secs(&self) -> Option<i32>;
    /// 32 random bits.
    fn random(&self) -> u32;
    /// Battery state `(percent, charging)`, if the board has a gauge.
    fn battery(&self) -> Option<(u8, bool)> {
        None
    }
    /// Set the backlight to `Some(percent)` on behalf of an app, or give it back to the user's
    /// setting with `None`. Returns false if the board has no dimmable light.
    fn set_backlight(&self, _percent: Option<u8>) -> bool {
        false
    }
    /// Run the vibration motor for `ms`. Returns false without a motor.
    fn vibrate(&self, _ms: u32) -> bool {
        false
    }
    /// Free heap right now; `None` if unknown (then only the configured budgets apply).
    fn mem_free(&self) -> Option<MemFree> {
        None
    }
}

/// The persistent key-value store (keys are short ASCII, values small). Used for the home-app
/// choice ([`crate::KEY_HOME`]) and the build server URL ([`crate::KEY_BUILD_URL`]).
pub trait Settings {
    /// Read `key` into `buf`; `None` if absent or unreadable, otherwise the value length.
    async fn get(&mut self, key: &str, buf: &mut [u8]) -> Option<usize>;
    /// Store `value` under `key` (an empty value removes the key). Returns false on failure.
    async fn set(&mut self, key: &str, value: &[u8]) -> bool;
}

// ------------------------------------------------------------------------------------------
// The bundle

/// The set of platform types the service is generic over.
pub trait Platform {
    /// Framebuffer + flush.
    type Surface: Surface;
    /// Speaker.
    type AudioOut: AudioOut;
    /// Microphone.
    type AudioIn: AudioIn;
    /// HTTP client.
    type Http: HttpClient;
    /// Clock, RNG, power.
    type System: System;
    /// Persistent settings.
    type Settings: Settings;
}

/// The platform objects handed to [`crate::Service::new`].
pub struct Parts<P: Platform> {
    /// Framebuffer + flush.
    pub surface: P::Surface,
    /// Speaker.
    pub audio_out: P::AudioOut,
    /// Microphone.
    pub audio_in: P::AudioIn,
    /// HTTP client.
    pub http: P::Http,
    /// Clock, RNG, power.
    pub system: P::System,
    /// Persistent settings.
    pub settings: P::Settings,
    /// The station's file tree (the same one the shell uses).
    pub vfs: Rc<vfs::Vfs>,
}

//! An in-memory [`Host`] for tests and tools (feature `test-host`, needs `std`).
//!
//! * Display: an RGB565 [`Framebuffer`] drawn with the [`crate::eg`] helpers; PNG snapshots.
//! * Time is virtual: it advances only in `sleep_ms`, `present` and timed waits, so runs are
//!   deterministic and as fast as the interpreter.
//! * Input is a script of `(time, event)` pairs; files, settings, HTTP and audio are mocks whose
//!   state the test can inspect.
//! * Every `async` method first yields `async_yields` times, so the runner's pending path and
//!   kill-while-blocked are exercised.

use crate::abi::{Errno, Event, Font, Key, LogLevel, OpenFlags, SeekFrom, Stat};
use crate::host::{Battery, Blit, Caps, Host, HttpRequest, HttpResponse, Shape, WallClock};
use crate::{eg, App, Control, ExitReason};
use embedded_graphics::pixelcolor::raw::RawU16;
use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::prelude::*;
use embedded_graphics::primitives::Rectangle;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::string::{String, ToString};
use std::vec::Vec;
use std::{format, vec};

/// RGB565 framebuffer with clipping; optionally thresholds to black/white like a mono panel.
#[derive(Clone, PartialEq, Eq)]
pub struct Framebuffer {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u16>,
    pub mono: bool,
}

impl Framebuffer {
    pub fn new(width: u32, height: u32) -> Self {
        Framebuffer {
            width,
            height,
            pixels: vec![0; (width * height) as usize],
            mono: false,
        }
    }

    fn map(&self, c: Rgb565) -> u16 {
        let raw = RawU16::from(c).into_inner();
        if !self.mono {
            return raw;
        }
        // Luminance threshold, as an e-paper driver would do.
        let (r, g, b) = (
            c.r() as u32 * 255 / 31,
            c.g() as u32 * 255 / 63,
            c.b() as u32 * 255 / 31,
        );
        if (r * 299 + g * 587 + b * 114) / 1000 >= 128 {
            0xffff
        } else {
            0
        }
    }

    /// Encodes the framebuffer as an 8-bit RGB PNG.
    pub fn to_png(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut enc = png::Encoder::new(&mut out, self.width, self.height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::High);
        let mut w = enc.write_header().expect("png header");
        let mut data = Vec::with_capacity(self.pixels.len() * 3);
        for &p in &self.pixels {
            let (r, g, b) = ((p >> 11) & 31, (p >> 5) & 63, p & 31);
            data.push(((r << 3) | (r >> 2)) as u8);
            data.push(((g << 2) | (g >> 4)) as u8);
            data.push(((b << 3) | (b >> 2)) as u8);
        }
        w.write_image_data(&data).expect("png data");
        w.finish().expect("png end");
        out
    }

    /// Decodes a PNG written by [`Framebuffer::to_png`].
    pub fn from_png(bytes: &[u8]) -> Result<Framebuffer, String> {
        let dec = png::Decoder::new(std::io::Cursor::new(bytes));
        let mut reader = dec.read_info().map_err(|e| e.to_string())?;
        let size = reader.output_buffer_size().ok_or("png too large")?;
        let mut buf = vec![0; size];
        let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
        if info.color_type != png::ColorType::Rgb || info.bit_depth != png::BitDepth::Eight {
            return Err("unexpected png format".into());
        }
        let pixels = buf[..info.buffer_size()]
            .as_chunks::<3>()
            .0
            .iter()
            .map(|c| ((c[0] as u16 >> 3) << 11) | ((c[1] as u16 >> 2) << 5) | (c[2] as u16 >> 3))
            .collect();
        Ok(Framebuffer {
            width: info.width,
            height: info.height,
            pixels,
            mono: false,
        })
    }

    /// Compares with the snapshot at `path` (a PNG of [`Framebuffer::to_png`]);
    /// `UPDATE_SNAPSHOTS=1` writes it instead. A difference writes the picture next to it as
    /// `*.actual.png` and panics.
    pub fn assert_snapshot(&self, path: &std::path::Path) {
        if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
            std::fs::write(path, self.to_png()).expect("write snapshot");
            return;
        }
        let bytes = std::fs::read(path).unwrap_or_else(|_| {
            panic!(
                "snapshot {} missing; run with UPDATE_SNAPSHOTS=1",
                path.display()
            )
        });
        let want = Framebuffer::from_png(&bytes).expect("decode snapshot");
        if want.width != self.width || want.height != self.height || want.pixels != self.pixels {
            let actual = path.with_extension("actual.png");
            std::fs::write(&actual, self.to_png()).expect("write actual");
            let diff = want
                .pixels
                .iter()
                .zip(&self.pixels)
                .filter(|(a, b)| a != b)
                .count();
            panic!(
                "screen differs from snapshot {} in {diff} pixels; actual picture written to {}",
                path.display(),
                actual.display()
            );
        }
    }

    /// Number of pixels that are not `color`.
    pub fn count_not(&self, color: u16) -> usize {
        self.pixels.iter().filter(|&&p| p != color).count()
    }

    /// FNV-1a hash of the pixel data, for cheap equality checks in tests.
    pub fn hash(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64;
        for &p in &self.pixels {
            for b in p.to_le_bytes() {
                h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
            }
        }
        h
    }

    pub fn pixel(&self, x: u32, y: u32) -> u16 {
        self.pixels[(y * self.width + x) as usize]
    }
}

impl OriginDimensions for Framebuffer {
    fn size(&self) -> Size {
        Size::new(self.width, self.height)
    }
}

impl DrawTarget for Framebuffer {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && (p.x as u32) < self.width && (p.y as u32) < self.height {
                let v = self.map(c);
                self.pixels[(p.y as u32 * self.width + p.x as u32) as usize] = v;
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Self::Color) -> Result<(), Self::Error> {
        let a = area.intersection(&self.bounding_box());
        let v = self.map(color);
        for y in a.rows() {
            let start = (y as u32 * self.width) as usize + a.top_left.x as usize;
            self.pixels[start..start + a.size.width as usize].fill(v);
        }
        Ok(())
    }
}

/// What the app asked the audio system to do, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioEvent {
    Tone {
        freq_hz: u32,
        ms: u32,
        volume: u8,
    },
    Pcm {
        samples: usize,
        rate_hz: u32,
        volume: u8,
        checksum: u32,
    },
    File {
        path: String,
        volume: u8,
    },
    Record {
        rate_hz: u32,
        ms: u32,
    },
    RecordFile {
        path: String,
        rate_hz: u32,
        ms: u32,
    },
    Stop,
}

/// A canned HTTP response, selected by URL prefix.
#[derive(Clone, Debug)]
pub struct Route {
    pub url_prefix: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

struct OpenFile {
    path: String,
    pos: usize,
    flags: OpenFlags,
}

struct OpenResponse {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    pos: usize,
}

/// The mock host. Fields are public so that tests can prepare and inspect state.
pub struct TestHost {
    pub fb: Framebuffer,
    pub caps: Caps,
    pub board: String,
    /// Virtual monotonic clock.
    pub now_ms: u64,
    /// Unix time at `now_ms == 0`; `None` simulates a clock that is not set.
    pub unix_base: Option<i64>,
    pub utc_offset_secs: Option<i32>,
    /// Virtual time one `present` takes.
    pub frame_ms: u32,
    pub frames: u64,
    last_present_ms: Option<u64>,
    /// Kill the app (through [`TestHost::control`]) once this many frames were presented.
    pub stop_after_frames: Option<u64>,
    /// The control used by [`TestHost::run`].
    pub control: Rc<Control>,
    /// Scripted input: delivered when the virtual clock reaches the time.
    pub events: VecDeque<(u64, Event)>,
    touch_state: Option<(i16, i16)>,
    keys_state: u8,
    pub logs: Vec<(LogLevel, String)>,
    pub files: BTreeMap<String, Vec<u8>>,
    pub dirs: Vec<String>,
    open_files: BTreeMap<u32, OpenFile>,
    pub kv: BTreeMap<String, Vec<u8>>,
    pub routes: Vec<Route>,
    /// `METHOD url` of every request made, with header and body sizes.
    pub http_log: Vec<String>,
    open_responses: BTreeMap<u32, OpenResponse>,
    next_id: u32,
    pub audio: Vec<AudioEvent>,
    /// Virtual time until which queued audio plays.
    pub audio_busy_until: u64,
    pub battery: Option<Battery>,
    pub backlight: u8,
    pub vibrations: Vec<u32>,
    rng: u64,
    /// How often each async method yields before doing its work.
    pub async_yields: u32,
    /// Count of `fs_close` + `http_close` calls, for leak tests.
    pub closes: u32,
    /// Largest chunk `http_read` returns (simulates a slow stream).
    pub http_chunk: usize,
    /// Name of a `Host` async method (e.g. `"fs_read"`) whose next call never completes, for
    /// testing a kill while the app is parked in that call.
    pub hang_on: Option<String>,
    /// Kill the app when it waits for input forever and no scripted event is left (default
    /// `true`, so that event-driven apps end deterministically).
    pub kill_when_idle: bool,
}

impl TestHost {
    /// A Core2-like host: 320x240 colour, clock set to 2026-12-09 12:34:56 UTC+3 (a Wednesday).
    pub fn new() -> Self {
        Self::with_screen(320, 240, Caps::CORE2_V13, "core2-v13")
    }

    /// The 200x200 black/white e-paper board.
    pub fn epaper() -> Self {
        let mut h = Self::with_screen(200, 200, Caps::EPAPER_1IN54_V2, "epaper-1in54-v2");
        h.frame_ms = Caps::EPAPER_1IN54_V2.frame_ms as u32;
        h
    }

    pub fn with_screen(width: u32, height: u32, caps: Caps, board: &str) -> Self {
        let mut fb = Framebuffer::new(width, height);
        fb.mono = caps.mono;
        TestHost {
            fb,
            caps,
            board: board.to_string(),
            now_ms: 0,
            unix_base: Some(1_796_819_696 - 3 * 3600),
            utc_offset_secs: Some(3 * 3600),
            frame_ms: 33,
            frames: 0,
            last_present_ms: None,
            stop_after_frames: None,
            control: Rc::new(Control::new()),
            events: VecDeque::new(),
            touch_state: None,
            keys_state: 0,
            logs: Vec::new(),
            files: BTreeMap::new(),
            dirs: Vec::new(),
            open_files: BTreeMap::new(),
            kv: BTreeMap::new(),
            routes: Vec::new(),
            http_log: Vec::new(),
            open_responses: BTreeMap::new(),
            next_id: 100,
            audio: Vec::new(),
            audio_busy_until: 0,
            battery: Some(Battery {
                percent: 87,
                charging: false,
            }),
            backlight: 80,
            vibrations: Vec::new(),
            rng: 0x9e37_79b9_7f4a_7c15,
            async_yields: 1,
            closes: 0,
            http_chunk: usize::MAX,
            hang_on: None,
            kill_when_idle: true,
        }
    }

    /// Adds a canned response for URLs starting with `url_prefix`.
    pub fn route(&mut self, url_prefix: &str, status: u16, body: &[u8]) {
        self.routes.push(Route {
            url_prefix: url_prefix.to_string(),
            status,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.to_vec(),
        });
    }

    /// Schedules a tap (down, then up 60 ms later).
    pub fn tap(&mut self, at_ms: u64, x: i16, y: i16) {
        self.events.push_back((at_ms, Event::TouchDown { x, y }));
        self.events.push_back((at_ms + 60, Event::TouchUp { x, y }));
    }

    /// Schedules a drag along a straight line with `steps` move events.
    pub fn drag(&mut self, at_ms: u64, from: (i16, i16), to: (i16, i16), steps: u32) {
        self.events.push_back((
            at_ms,
            Event::TouchDown {
                x: from.0,
                y: from.1,
            },
        ));
        for i in 1..=steps {
            let x = from.0 as i32 + (to.0 as i32 - from.0 as i32) * i as i32 / steps as i32;
            let y = from.1 as i32 + (to.1 as i32 - from.1 as i32) * i as i32 / steps as i32;
            let ev = Event::TouchMove {
                x: x as i16,
                y: y as i16,
            };
            self.events.push_back((at_ms + 20 * i as u64, ev));
        }
        let end = at_ms + 20 * (steps as u64 + 1);
        self.events
            .push_back((end, Event::TouchUp { x: to.0, y: to.1 }));
    }

    /// Schedules a key press and release.
    pub fn key(&mut self, at_ms: u64, key: Key) {
        self.events.push_back((at_ms, Event::KeyDown(key)));
        self.events.push_back((at_ms + 80, Event::KeyUp(key)));
    }

    /// All log lines joined with `\n`.
    pub fn log_text(&self) -> String {
        self.logs
            .iter()
            .map(|(_, l)| l.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn open_file_count(&self) -> usize {
        self.open_files.len()
    }

    pub fn open_response_count(&self) -> usize {
        self.open_responses.len()
    }

    /// Runs `app` to its end on the current thread (busy-polling executor).
    pub fn run(&mut self, app: &mut App<'_>) -> ExitReason {
        let control = self.control.clone();
        embassy_futures::block_on(app.run(self, &control))
    }

    /// Runs `app` until it presented `frames` more frames (then kills it) or ended by itself.
    pub fn run_frames(&mut self, app: &mut App<'_>, frames: u64) -> ExitReason {
        self.stop_after_frames = Some(self.frames + frames);
        self.run(app)
    }

    /// Entry of every async host method: yield a few times, then hang if asked to.
    async fn pause(&mut self, method: &str) {
        for _ in 0..self.async_yields {
            embassy_futures::yield_now().await;
        }
        if self.hang_on.as_deref() == Some(method) {
            // One-shot: the cleanup after a kill must be able to close handles.
            self.hang_on = None;
            core::future::pending::<()>().await;
        }
    }

    fn take_due_event(&mut self) -> Option<Event> {
        match self.events.front() {
            Some(&(t, _)) if t <= self.now_ms => {}
            _ => return None,
        }
        let (_, ev) = self.events.pop_front()?;
        match ev {
            Event::TouchDown { x, y } | Event::TouchMove { x, y } => {
                self.touch_state = Some((x, y))
            }
            Event::TouchUp { .. } => self.touch_state = None,
            Event::KeyDown(k) => self.keys_state |= 1 << k as u8,
            Event::KeyUp(k) => self.keys_state &= !(1 << k as u8),
        }
        Some(ev)
    }

    fn new_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn is_dir(&self, path: &str) -> bool {
        path.is_empty()
            || self.dirs.iter().any(|d| d == path)
            || self
                .files
                .keys()
                .any(|f| f.starts_with(&format!("{path}/")))
    }
}

impl Default for TestHost {
    fn default() -> Self {
        Self::new()
    }
}

fn copy_out(src: &[u8], out: &mut [u8]) -> usize {
    let n = src.len().min(out.len());
    out[..n].copy_from_slice(&src[..n]);
    src.len()
}

impl Host for TestHost {
    fn screen_size(&mut self) -> (u16, u16) {
        (self.fb.width as u16, self.fb.height as u16)
    }
    fn clear(&mut self, color: u16) {
        let _ = self.fb.clear(eg::rgb565(color));
    }
    fn draw(&mut self, shape: Shape, color: u16) {
        eg::draw_shape(&mut self.fb, shape, color);
    }
    fn text(&mut self, x: i32, y: i32, text: &str, font: Font, color: u16) -> i32 {
        eg::text(&mut self.fb, x, y, text, font, color)
    }
    fn text_width(&mut self, text: &str, font: Font) -> i32 {
        eg::text_width(text, font)
    }
    fn font_height(&mut self, font: Font) -> i32 {
        eg::font_height(font)
    }
    fn blit(&mut self, blit: Blit<'_>) {
        eg::blit(&mut self.fb, blit);
    }
    async fn present(&mut self) -> u32 {
        self.pause("present").await;
        let step = self.frame_ms.max(1) as u64;
        self.now_ms = (self.now_ms / step + 1) * step;
        let dt = self.last_present_ms.map_or(0, |t| self.now_ms - t);
        self.last_present_ms = Some(self.now_ms);
        self.frames += 1;
        if self.stop_after_frames.is_some_and(|n| self.frames >= n) {
            self.control.kill();
        }
        dt as u32
    }

    fn poll_event(&mut self) -> Option<Event> {
        self.take_due_event()
    }
    async fn wait_event(&mut self, timeout_ms: Option<u32>) -> Option<Event> {
        self.pause("wait_event").await;
        let deadline = timeout_ms.map(|t| self.now_ms + t as u64);
        match (self.events.front().map(|e| e.0), deadline) {
            (Some(t), d) if d.is_none_or(|d| t <= d) => {
                self.now_ms = self.now_ms.max(t);
                self.take_due_event()
            }
            (_, Some(d)) => {
                self.now_ms = d;
                None
            }
            // Nothing scripted and no timeout: nothing will ever happen. Stop the run (or, for
            // kill tests, wait until someone else kills the app).
            (_, None) => {
                if self.kill_when_idle {
                    self.control.kill();
                }
                core::future::pending().await
            }
        }
    }
    fn touch(&mut self) -> Option<(i16, i16)> {
        if self.caps.touch {
            self.touch_state
        } else {
            None
        }
    }
    fn keys(&mut self) -> u8 {
        self.keys_state & self.caps.keys
    }

    fn now_ms(&mut self) -> u64 {
        self.now_ms
    }
    fn wall_clock(&mut self) -> Option<WallClock> {
        self.unix_base.map(|base| WallClock {
            unix_secs: base + (self.now_ms / 1000) as i64,
            utc_offset_secs: self.utc_offset_secs,
        })
    }
    async fn sleep_ms(&mut self, ms: u32) {
        self.pause("sleep_ms").await;
        self.now_ms += ms as u64;
    }
    fn random(&mut self) -> u32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        (self.rng >> 16) as u32
    }
    fn log(&mut self, level: LogLevel, msg: &str) {
        self.logs.push((level, msg.to_string()));
    }
    fn caps(&mut self) -> Caps {
        self.caps
    }
    fn board_name(&mut self) -> &str {
        &self.board
    }
    fn battery(&mut self) -> Option<Battery> {
        self.battery
    }
    fn set_backlight(&mut self, percent: u8) -> Result<(), Errno> {
        self.backlight = percent;
        Ok(())
    }
    fn vibrate(&mut self, ms: u32) -> Result<(), Errno> {
        if !self.caps.vibration {
            return Err(Errno::Unsupported);
        }
        self.vibrations.push(ms);
        Ok(())
    }

    fn tone(&mut self, freq_hz: u32, ms: u32, volume: u8) -> Result<(), Errno> {
        self.audio.push(AudioEvent::Tone {
            freq_hz,
            ms,
            volume,
        });
        self.audio_busy_until = self.audio_busy_until.max(self.now_ms) + ms as u64;
        Ok(())
    }
    async fn play_pcm(&mut self, pcm: &[u8], rate_hz: u32, volume: u8) -> Result<(), Errno> {
        self.pause("play_pcm").await;
        let samples = pcm.len() / 2;
        let checksum = pcm
            .iter()
            .fold(0u32, |a, &b| a.wrapping_mul(31).wrapping_add(b as u32));
        self.audio.push(AudioEvent::Pcm {
            samples,
            rate_hz,
            volume,
            checksum,
        });
        self.audio_busy_until =
            self.audio_busy_until.max(self.now_ms) + samples as u64 * 1000 / rate_hz as u64;
        Ok(())
    }
    async fn play_file(&mut self, path: &str, volume: u8) -> Result<(), Errno> {
        self.pause("play_file").await;
        if !self.files.contains_key(path) {
            return Err(Errno::NotFound);
        }
        self.audio.push(AudioEvent::File {
            path: path.to_string(),
            volume,
        });
        Ok(())
    }
    async fn audio_wait(&mut self, timeout_ms: Option<u32>) -> bool {
        self.pause("audio_wait").await;
        let deadline = timeout_ms.map_or(u64::MAX, |t| self.now_ms + t as u64);
        if self.audio_busy_until <= deadline {
            self.now_ms = self.now_ms.max(self.audio_busy_until);
            true
        } else {
            self.now_ms = deadline;
            false
        }
    }
    fn audio_stop(&mut self) {
        self.audio.push(AudioEvent::Stop);
        self.audio_busy_until = 0;
    }
    async fn record(&mut self, out: &mut [u8], rate_hz: u32, max_ms: u32) -> Result<usize, Errno> {
        self.pause("record").await;
        if !self.caps.mic {
            return Err(Errno::Unsupported);
        }
        let samples = (out.len() / 2).min((max_ms as u64 * rate_hz as u64 / 1000) as usize);
        for i in 0..samples {
            // A 440 Hz square-ish wave so that tests can recognise the data.
            let v: i16 = if (i as u64 * 880 / rate_hz as u64).is_multiple_of(2) {
                8000
            } else {
                -8000
            };
            out[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
        }
        let ms = (samples as u64 * 1000 / rate_hz as u64) as u32;
        self.now_ms += ms as u64;
        self.audio.push(AudioEvent::Record { rate_hz, ms });
        Ok(samples * 2)
    }
    async fn record_file(&mut self, path: &str, rate_hz: u32, max_ms: u32) -> Result<u32, Errno> {
        self.pause("record_file").await;
        if !self.caps.mic {
            return Err(Errno::Unsupported);
        }
        let bytes = (max_ms as u64 * rate_hz as u64 / 1000 * 2) as usize + 44;
        self.files.insert(path.to_string(), vec![0; bytes]);
        self.now_ms += max_ms as u64;
        self.audio.push(AudioEvent::RecordFile {
            path: path.to_string(),
            rate_hz,
            ms: max_ms,
        });
        Ok(max_ms)
    }

    async fn fs_open(&mut self, path: &str, flags: OpenFlags) -> Result<u32, Errno> {
        self.pause("fs_open").await;
        if self.is_dir(path) {
            return Err(Errno::Inval);
        }
        match self.files.get_mut(path) {
            Some(data) => {
                if flags.truncate && flags.write {
                    data.clear();
                }
            }
            None if flags.create => {
                self.files.insert(path.to_string(), Vec::new());
            }
            None => return Err(Errno::NotFound),
        }
        let id = self.new_id();
        self.open_files.insert(
            id,
            OpenFile {
                path: path.to_string(),
                pos: 0,
                flags,
            },
        );
        Ok(id)
    }
    async fn fs_read(&mut self, file: u32, buf: &mut [u8]) -> Result<usize, Errno> {
        self.pause("fs_read").await;
        let f = self.open_files.get_mut(&file).ok_or(Errno::BadHandle)?;
        if !f.flags.read {
            return Err(Errno::Denied);
        }
        let data = self.files.get(&f.path).ok_or(Errno::Io)?;
        let rest = &data[f.pos.min(data.len())..];
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        f.pos += n;
        Ok(n)
    }
    async fn fs_write(&mut self, file: u32, data: &[u8]) -> Result<usize, Errno> {
        self.pause("fs_write").await;
        let f = self.open_files.get_mut(&file).ok_or(Errno::BadHandle)?;
        if !f.flags.write {
            return Err(Errno::Denied);
        }
        let content = self.files.get_mut(&f.path).ok_or(Errno::Io)?;
        if f.flags.append {
            f.pos = content.len();
        }
        if content.len() < f.pos + data.len() {
            content.resize(f.pos + data.len(), 0);
        }
        content[f.pos..f.pos + data.len()].copy_from_slice(data);
        f.pos += data.len();
        Ok(data.len())
    }
    async fn fs_seek(&mut self, file: u32, pos: SeekFrom) -> Result<u64, Errno> {
        self.pause("fs_seek").await;
        let f = self.open_files.get_mut(&file).ok_or(Errno::BadHandle)?;
        let len = self.files.get(&f.path).map_or(0, |d| d.len()) as i64;
        let new = match pos {
            SeekFrom::Start(p) => p as i64,
            SeekFrom::Current(d) => f.pos as i64 + d,
            SeekFrom::End(d) => len + d,
        };
        if new < 0 {
            return Err(Errno::Inval);
        }
        f.pos = new as usize;
        Ok(new as u64)
    }
    async fn fs_close(&mut self, file: u32) {
        self.pause("fs_close").await;
        self.open_files.remove(&file);
        self.closes += 1;
    }
    async fn fs_remove(&mut self, path: &str) -> Result<(), Errno> {
        self.pause("fs_remove").await;
        if self.files.remove(path).is_some() {
            return Ok(());
        }
        match self.dirs.iter().position(|d| d == path) {
            Some(i) => {
                self.dirs.remove(i);
                Ok(())
            }
            None => Err(Errno::NotFound),
        }
    }
    async fn fs_mkdir(&mut self, path: &str) -> Result<(), Errno> {
        self.pause("fs_mkdir").await;
        if self.files.contains_key(path) {
            return Err(Errno::Exists);
        }
        if !self.dirs.iter().any(|d| d == path) {
            self.dirs.push(path.to_string());
        }
        Ok(())
    }
    async fn fs_rename(&mut self, from: &str, to: &str) -> Result<(), Errno> {
        self.pause("fs_rename").await;
        let data = self.files.remove(from).ok_or(Errno::NotFound)?;
        self.files.insert(to.to_string(), data);
        Ok(())
    }
    async fn fs_stat(&mut self, path: &str) -> Result<Stat, Errno> {
        self.pause("fs_stat").await;
        if let Some(d) = self.files.get(path) {
            return Ok(Stat {
                size: d.len() as u32,
                is_dir: false,
            });
        }
        if self.is_dir(path) {
            return Ok(Stat {
                size: 0,
                is_dir: true,
            });
        }
        Err(Errno::NotFound)
    }
    async fn fs_list(&mut self, path: &str, out: &mut [u8]) -> Result<usize, Errno> {
        self.pause("fs_list").await;
        if !self.is_dir(path) {
            return Err(Errno::NotFound);
        }
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        let mut names: Vec<String> = Vec::new();
        let all = self
            .files
            .keys()
            .cloned()
            .chain(self.dirs.iter().map(|d| format!("{d}/")));
        for full in all {
            let Some(rest) = full.strip_prefix(&prefix) else {
                continue;
            };
            let name = match rest.split_once('/') {
                Some((dir, _)) => format!("{dir}/"),
                None => rest.to_string(),
            };
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
        }
        names.sort();
        let mut text = names.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        Ok(copy_out(text.as_bytes(), out))
    }

    async fn kv_get(&mut self, key: &str, out: &mut [u8]) -> Result<usize, Errno> {
        self.pause("kv_get").await;
        let v = self.kv.get(key).ok_or(Errno::NotFound)?;
        Ok(copy_out(v, out))
    }
    async fn kv_set(&mut self, key: &str, value: &[u8]) -> Result<(), Errno> {
        self.pause("kv_set").await;
        self.kv.insert(key.to_string(), value.to_vec());
        Ok(())
    }
    async fn kv_remove(&mut self, key: &str) -> Result<(), Errno> {
        self.pause("kv_remove").await;
        self.kv.remove(key).map(|_| ()).ok_or(Errno::NotFound)
    }

    async fn http_request(&mut self, req: HttpRequest<'_>) -> Result<HttpResponse, Errno> {
        self.pause("http_request").await;
        self.http_log.push(format!(
            "{} {} headers={} body={} timeout={}",
            req.method.as_str(),
            req.url,
            req.headers.len(),
            req.body.len(),
            req.timeout_ms
        ));
        let route = self
            .routes
            .iter()
            .find(|r| req.url.starts_with(&r.url_prefix))
            .cloned()
            .ok_or(Errno::Network)?;
        self.now_ms += 120;
        let id = self.new_id();
        self.open_responses.insert(
            id,
            OpenResponse {
                headers: route.headers,
                body: route.body,
                pos: 0,
            },
        );
        Ok(HttpResponse {
            id,
            status: route.status,
        })
    }
    fn http_header(&mut self, id: u32, name: &str, out: &mut [u8]) -> Result<usize, Errno> {
        let r = self.open_responses.get(&id).ok_or(Errno::BadHandle)?;
        let (_, v) = r
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .ok_or(Errno::NotFound)?;
        Ok(copy_out(v.as_bytes(), out))
    }
    async fn http_read(&mut self, id: u32, buf: &mut [u8]) -> Result<usize, Errno> {
        self.pause("http_read").await;
        let chunk = self.http_chunk;
        let r = self.open_responses.get_mut(&id).ok_or(Errno::BadHandle)?;
        let rest = &r.body[r.pos..];
        let n = rest.len().min(buf.len()).min(chunk);
        buf[..n].copy_from_slice(&rest[..n]);
        r.pos += n;
        Ok(n)
    }
    async fn http_close(&mut self, id: u32) {
        self.pause("http_close").await;
        self.open_responses.remove(&id);
        self.closes += 1;
    }
}

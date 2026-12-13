//! An in-memory station: framebuffer with PNG snapshots, speaker and microphone that keep
//! books, canned HTTP (plus a real-socket passthrough for an in-process build server), a
//! settings map, a RAM file tree with `/dev` and `/proc`, all on virtual time.

use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::format;
use std::io::{Read, Write};
use std::rc::Rc;
use std::string::{String, ToString};
use std::vec::Vec;

use apprt::testhost::Framebuffer;
use embassy_time::{Duration, Instant, Timer};
use embedded_graphics::draw_target::DrawTarget;
use embedded_graphics::geometry::{OriginDimensions, Size};
use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::primitives::Rectangle;
use embedded_graphics::Pixel;
use vfs::setup::{standard_tree, TreeConfig};
use vfs::{DevConfig, DeviceNodes, MemFs, Vfs};

use crate::platform::{
    AudioError, AudioIn, AudioOut, Board, BodySource, HttpClient, HttpError, HttpRequest,
    HttpResponse, MemFree, MicStream, Parts, Platform, Rect, Settings, SpeakerStream, Surface,
    System,
};
use crate::{AppService, Config, Service};

/// The platform of the test kit.
pub struct TestPlatform;

impl Platform for TestPlatform {
    type Surface = Screen;
    type AudioOut = Speaker;
    type AudioIn = Mic;
    type Http = FakeHttp;
    type System = Sys;
    type Settings = Store;
}

// ------------------------------------------------------------------------------------------
// screen

/// The glass and its books.
pub struct ScreenState {
    /// The framebuffer (thresholds to black/white on mono boards, like the board layer).
    pub fb: Framebuffer,
    /// Every rectangle that was presented, in order.
    pub presents: Vec<Rect>,
    /// Virtual time one panel update takes (0 on LCDs, some hundred ms on e-paper).
    pub present_ms: u32,
    /// Where the service may draw right now (what the test told it); pixels written outside
    /// are counted in [`ScreenState::outside`].
    pub allowed: Option<Rect>,
    /// Pixels written outside the allowed rectangle. Must stay 0.
    pub outside: u64,
    /// Pixels written in total.
    pub written: u64,
    /// The next present never completes (a panel that hangs), until cleared.
    pub hang: bool,
}

/// [`Surface`] of the test kit.
pub struct Screen(pub Rc<RefCell<ScreenState>>);

impl OriginDimensions for Screen {
    fn size(&self) -> Size {
        let s = self.0.borrow();
        Size::new(s.fb.width, s.fb.height)
    }
}

impl DrawTarget for Screen {
    type Color = Rgb565;
    type Error = core::convert::Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        let mut s = self.0.borrow_mut();
        let allowed = s.allowed;
        let (mut written, mut outside) = (0, 0);
        let checked = pixels.into_iter().inspect(|Pixel(p, _)| {
            written += 1;
            if !allowed.is_some_and(|a| a.contains(p.x, p.y)) {
                outside += 1;
            }
        });
        let r = s.fb.draw_iter(checked);
        s.written += written;
        s.outside += outside;
        r
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Self::Color) -> Result<(), Self::Error> {
        self.fill_contiguous(area, core::iter::repeat(color))
    }
}

impl Surface for Screen {
    async fn present(&mut self, dirty: Rect) {
        let (ms, hang) = {
            let mut s = self.0.borrow_mut();
            s.presents.push(dirty);
            (s.present_ms, s.hang)
        };
        if hang {
            core::future::pending::<()>().await;
        }
        if ms > 0 {
            Timer::after(Duration::from_millis(ms as u64)).await;
        }
    }
}

// ------------------------------------------------------------------------------------------
// audio

/// Speaker and microphone books.
#[derive(Default)]
pub struct AudioState {
    /// Microphone and speaker may be open together.
    pub full_duplex: bool,
    /// A speaker stream exists.
    pub speaker_open: bool,
    /// A microphone stream exists.
    pub mic_open: bool,
    /// The system holds the devices: every open fails with `Busy`.
    pub system_holds: bool,
    /// Speaker streams opened so far: device rate and samples written.
    pub streams: Vec<(u32, usize)>,
    /// Microphone streams opened so far (device rates).
    pub mic_streams: Vec<u32>,
    /// The samples of the most recent speaker streams (the last 200 000).
    pub played: Vec<i16>,
}

/// [`AudioOut`] of the test kit.
pub struct Speaker(pub Rc<RefCell<AudioState>>);
/// Its stream: plays in virtual real time.
pub struct SpeakerHandle(Rc<RefCell<AudioState>>, u32);

impl AudioOut for Speaker {
    type Stream<'a> = SpeakerHandle;
    async fn open(&mut self, rate_hz: u32) -> Result<SpeakerHandle, AudioError> {
        let mut s = self.0.borrow_mut();
        if s.system_holds || s.speaker_open || (!s.full_duplex && s.mic_open) {
            return Err(AudioError::Busy);
        }
        s.speaker_open = true;
        s.streams.push((rate_hz, 0));
        Ok(SpeakerHandle(self.0.clone(), rate_hz))
    }
}

impl SpeakerStream for SpeakerHandle {
    async fn write(&mut self, pcm: &[i16]) -> Result<(), AudioError> {
        {
            let mut s = self.0.borrow_mut();
            if let Some(last) = s.streams.last_mut() {
                last.1 += pcm.len();
            }
            s.played.extend_from_slice(pcm);
            let extra = s.played.len().saturating_sub(200_000);
            s.played.drain(..extra);
        }
        Timer::after(Duration::from_micros(
            pcm.len() as u64 * 1_000_000 / self.1 as u64,
        ))
        .await;
        Ok(())
    }
    async fn drain(&mut self) -> Result<(), AudioError> {
        Ok(())
    }
}

impl Drop for SpeakerHandle {
    fn drop(&mut self) {
        self.0.borrow_mut().speaker_open = false;
    }
}

/// [`AudioIn`] of the test kit: a 440 Hz square wave in virtual real time.
pub struct Mic(pub Rc<RefCell<AudioState>>);
/// Its stream.
pub struct MicHandle(Rc<RefCell<AudioState>>, u32, u64);

impl AudioIn for Mic {
    type Stream<'a> = MicHandle;
    async fn open(&mut self, rate_hz: u32) -> Result<MicHandle, AudioError> {
        let mut s = self.0.borrow_mut();
        if s.system_holds || s.mic_open || (!s.full_duplex && s.speaker_open) {
            return Err(AudioError::Busy);
        }
        s.mic_open = true;
        s.mic_streams.push(rate_hz);
        Ok(MicHandle(self.0.clone(), rate_hz, 0))
    }
}

impl MicStream for MicHandle {
    async fn read(&mut self, buf: &mut [i16]) -> Result<usize, AudioError> {
        let n = buf.len().min((self.1 / 100) as usize).max(1);
        Timer::after(Duration::from_micros(n as u64 * 1_000_000 / self.1 as u64)).await;
        for o in buf.iter_mut().take(n) {
            let half = (self.2 * 880 / self.1 as u64) % 2;
            *o = if half == 0 { 8000 } else { -8000 };
            self.2 += 1;
        }
        Ok(n)
    }
}

impl Drop for MicHandle {
    fn drop(&mut self) {
        self.0.borrow_mut().mic_open = false;
    }
}

// ------------------------------------------------------------------------------------------
// http

/// A canned response, selected by URL prefix.
#[derive(Clone, Debug)]
pub struct Route {
    /// URLs that start with this get the answer.
    pub prefix: String,
    /// Status code.
    pub status: u16,
    /// Response headers.
    pub headers: Vec<(String, String)>,
    /// Response body.
    pub body: Vec<u8>,
}

/// The fake network and its books.
#[derive(Default)]
pub struct HttpState {
    /// Canned answers.
    pub routes: Vec<Route>,
    /// URLs with this prefix go to a real server over a blocking socket (the in-process
    /// build server).
    pub passthrough: Option<String>,
    /// `METHOD url body=N` of every request, in order.
    pub log: Vec<String>,
    /// Virtual time until the head of a response arrives.
    pub delay_ms: u32,
    /// The next request never gets an answer.
    pub hang_request: bool,
    /// Body reads never complete.
    pub hang_read: bool,
    /// Largest piece a body read returns (0 = everything asked for).
    pub chunk: usize,
    /// Responses currently open.
    pub open: usize,
}

/// [`HttpClient`] of the test kit.
pub struct FakeHttp(pub Rc<RefCell<HttpState>>);

/// Its response.
pub struct FakeResponse {
    state: Rc<RefCell<HttpState>>,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    pos: usize,
}

impl Drop for FakeResponse {
    fn drop(&mut self) {
        self.state.borrow_mut().open -= 1;
    }
}

impl HttpResponse for FakeResponse {
    fn status(&self) -> u16 {
        self.status
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, HttpError> {
        let (hang, chunk) = {
            let s = self.state.borrow();
            (s.hang_read, s.chunk)
        };
        if hang {
            core::future::pending::<()>().await;
        }
        embassy_futures::yield_now().await;
        let rest = &self.body[self.pos..];
        let mut n = rest.len().min(buf.len());
        if chunk > 0 {
            n = n.min(chunk);
        }
        buf[..n].copy_from_slice(&rest[..n]);
        self.pos += n;
        Ok(n)
    }
}

/// Status, headers and body of an answer.
type Answer = (u16, Vec<(String, String)>, Vec<u8>);

/// Plain HTTP/1.1 over a blocking socket: enough for the build server.
fn real_request(method: &str, url: &str, headers: &str, body: &[u8]) -> Result<Answer, HttpError> {
    let rest = url.strip_prefix("http://").ok_or(HttpError::BadUrl)?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let mut stream = std::net::TcpStream::connect(host).map_err(|_| HttpError::Network)?;
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for line in headers.lines().filter(|l| !l.trim().is_empty()) {
        head.push_str(line.trim());
        head.push_str("\r\n");
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body))
        .map_err(|_| HttpError::Network)?;
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|_| HttpError::Network)?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or(HttpError::Protocol)?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or(HttpError::Protocol)?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_string(), v.trim().to_string()))
        .collect();
    Ok((status, headers, raw[split + 4..].to_vec()))
}

impl HttpClient for FakeHttp {
    type Response<'a> = FakeResponse;

    async fn request<B: BodySource>(
        &self,
        req: &HttpRequest<'_>,
        body: &mut B,
    ) -> Result<FakeResponse, HttpError> {
        let mut sent = Vec::new();
        let mut buf = [0u8; 512];
        loop {
            let n = body.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            sent.extend_from_slice(&buf[..n]);
        }
        if let Some(len) = req.body_len {
            assert_eq!(len as usize, sent.len(), "declared body length");
        }
        let (delay, hang, passthrough) = {
            let mut s = self.0.borrow_mut();
            s.log
                .push(format!("{} {} body={}", req.method, req.url, sent.len()));
            (
                s.delay_ms,
                core::mem::take(&mut s.hang_request),
                s.passthrough.clone(),
            )
        };
        if hang {
            core::future::pending::<()>().await;
        }
        if delay > 0 {
            Timer::after(Duration::from_millis(delay as u64)).await;
        } else {
            embassy_futures::yield_now().await;
        }
        let (status, headers, body) = match passthrough {
            Some(p) if req.url.starts_with(&p) => {
                real_request(req.method, req.url, req.headers, &sent)?
            }
            _ => {
                let s = self.0.borrow();
                let route = s
                    .routes
                    .iter()
                    .find(|r| req.url.starts_with(&r.prefix))
                    .ok_or(HttpError::Network)?;
                (route.status, route.headers.clone(), route.body.clone())
            }
        };
        self.0.borrow_mut().open += 1;
        Ok(FakeResponse {
            state: self.0.clone(),
            status,
            headers,
            body,
            pos: 0,
        })
    }
}

// ------------------------------------------------------------------------------------------
// system, settings

/// Clock, RNG and power books.
pub struct SysState {
    /// Unix time at virtual time zero; `None` = clock not set.
    pub unix_base: Cell<Option<i64>>,
    /// Time zone offset.
    pub utc_offset: Cell<Option<i32>>,
    rng: Cell<u64>,
    /// Every backlight request (`None` = "back to the user's setting").
    pub backlight: RefCell<Vec<Option<u8>>>,
    /// Every vibration request in ms.
    pub vibrations: RefCell<Vec<u32>>,
    /// What `mem_free` reports.
    pub mem_free: Cell<Option<MemFree>>,
}

/// [`System`] of the test kit.
pub struct Sys(pub Rc<SysState>);

impl System for Sys {
    fn unix_time(&self) -> Option<i64> {
        self.0
            .unix_base
            .get()
            .map(|b| b + Instant::now().as_secs() as i64)
    }
    fn utc_offset_secs(&self) -> Option<i32> {
        self.0.utc_offset.get()
    }
    fn random(&self) -> u32 {
        let mut x = self.0.rng.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0.rng.set(x);
        (x >> 16) as u32
    }
    fn battery(&self) -> Option<(u8, bool)> {
        Some((87, false))
    }
    fn set_backlight(&self, percent: Option<u8>) -> bool {
        self.0.backlight.borrow_mut().push(percent);
        true
    }
    fn vibrate(&self, ms: u32) -> bool {
        self.0.vibrations.borrow_mut().push(ms);
        true
    }
    fn mem_free(&self) -> Option<MemFree> {
        self.0.mem_free.get()
    }
}

/// [`Settings`] of the test kit.
pub struct Store(pub Rc<RefCell<BTreeMap<String, Vec<u8>>>>);

impl Settings for Store {
    async fn get(&mut self, key: &str, buf: &mut [u8]) -> Option<usize> {
        embassy_futures::yield_now().await;
        let map = self.0.borrow();
        let v = map.get(key)?;
        let n = v.len().min(buf.len());
        buf[..n].copy_from_slice(&v[..n]);
        Some(v.len())
    }
    async fn set(&mut self, key: &str, value: &[u8]) -> bool {
        embassy_futures::yield_now().await;
        if value.is_empty() {
            self.0.borrow_mut().remove(key);
        } else {
            self.0.borrow_mut().insert(key.to_string(), value.to_vec());
        }
        true
    }
}

// ------------------------------------------------------------------------------------------
// device nodes

/// `/dev/screen.*` from the framebuffer and `/proc/apps` from the service.
pub struct Nodes {
    screen: Rc<RefCell<ScreenState>>,
    apps: RefCell<Option<Rc<dyn AppService>>>,
}

#[vfs::async_trait(?Send)]
impl DeviceNodes for Nodes {
    fn screen_size(&self) -> (u16, u16) {
        let s = self.screen.borrow();
        (s.fb.width as u16, s.fb.height as u16)
    }
    fn screen_read(&self, x: u16, y: u16, out: &mut [u16]) {
        let s = self.screen.borrow();
        let at = y as usize * s.fb.width as usize + x as usize;
        out.copy_from_slice(&s.fb.pixels[at..at + out.len()]);
    }
    fn proc_read(&self, name: &str, out: &mut String) -> bool {
        match (name, &*self.apps.borrow()) {
            ("apps", Some(svc)) => {
                svc.proc_apps(out);
                true
            }
            _ => false,
        }
    }
}

struct VirtualClock(Rc<SysState>);

impl vfs::Clock for VirtualClock {
    fn unix_time(&self) -> u64 {
        self.0
            .unix_base
            .get()
            .map_or(0, |b| (b + Instant::now().as_secs() as i64) as u64)
    }
}

// ------------------------------------------------------------------------------------------
// the world

/// Everything outside the service, shared with the test.
pub struct World {
    /// The board the world was built for.
    pub board: Board,
    /// The glass.
    pub screen: Rc<RefCell<ScreenState>>,
    /// Speaker and microphone.
    pub audio: Rc<RefCell<AudioState>>,
    /// The network.
    pub http: Rc<RefCell<HttpState>>,
    /// Clock and power.
    pub sys: Rc<SysState>,
    /// Persistent settings.
    pub settings: Rc<RefCell<BTreeMap<String, Vec<u8>>>>,
    /// The file tree: RAM root, `/tmp`, `/dev`, `/proc`.
    pub vfs: Rc<Vfs>,
    /// The root file system (for `open_handles()`, `used_bytes()`).
    pub root: Rc<MemFs>,
    nodes: Rc<Nodes>,
}

impl World {
    /// A world for `board`: clock set to 2026-12-09 12:34:56 UTC+3, 4 MB of files.
    pub fn new(board: Board) -> World {
        let mut fb = Framebuffer::new(board.screen.width as u32, board.screen.height as u32);
        fb.mono = board.caps.mono;
        let screen = Rc::new(RefCell::new(ScreenState {
            fb,
            presents: Vec::new(),
            present_ms: if board.caps.slow_refresh { 300 } else { 0 },
            allowed: None,
            outside: 0,
            written: 0,
            hang: false,
        }));
        let sys = Rc::new(SysState {
            unix_base: Cell::new(Some(1_796_819_696 - 3 * 3600)),
            utc_offset: Cell::new(Some(3 * 3600)),
            rng: Cell::new(0x9e37_79b9_7f4a_7c15),
            backlight: RefCell::new(Vec::new()),
            vibrations: RefCell::new(Vec::new()),
            mem_free: Cell::new(None),
        });
        let nodes = Rc::new(Nodes {
            screen: screen.clone(),
            apps: RefCell::new(None),
        });
        let clock: Rc<dyn vfs::Clock> = Rc::new(VirtualClock(sys.clone()));
        let root = Rc::new(MemFs::with_clock(4 << 20, clock.clone()));
        let vfs = embassy_futures::block_on(standard_tree(TreeConfig {
            root: root.clone(),
            rom: &[],
            tmp_bytes: 1 << 20,
            nodes: Some(nodes.clone()),
            dev: DevConfig::DEFAULT,
            clock,
        }))
        .expect("file tree");
        World {
            board,
            screen,
            audio: Rc::new(RefCell::new(AudioState {
                full_duplex: board.caps.full_duplex,
                ..AudioState::default()
            })),
            http: Rc::new(RefCell::new(HttpState::default())),
            sys,
            settings: Rc::new(RefCell::new(BTreeMap::new())),
            vfs,
            root,
            nodes,
        }
    }

    /// The platform objects for a service (may be called again for a "reboot": the world
    /// keeps its files, settings and picture).
    pub fn parts(&self) -> Parts<TestPlatform> {
        Parts {
            surface: Screen(self.screen.clone()),
            audio_out: Speaker(self.audio.clone()),
            audio_in: Mic(self.audio.clone()),
            http: FakeHttp(self.http.clone()),
            system: Sys(self.sys.clone()),
            settings: Store(self.settings.clone()),
            vfs: self.vfs.clone(),
        }
    }

    /// A service over this world; `/proc/apps` shows it from now on.
    pub fn service(&self, cfg: Config) -> Rc<Service<TestPlatform>> {
        let svc = Rc::new(Service::new(self.parts(), self.board, cfg));
        *self.nodes.apps.borrow_mut() = Some(svc.clone());
        svc
    }

    /// Writes a file, creating its parent directories.
    pub async fn write_file(&self, path: &str, data: &[u8]) {
        let parent = vfs::path::parent(path);
        self.vfs.mkdir_all(parent).await.expect("mkdir");
        let f = self
            .vfs
            .open(path, vfs::OpenFlags::CREATE_TRUNC)
            .await
            .expect("create");
        f.write_all(data).await.expect("write");
        f.close().await.expect("close");
    }

    /// Reads a whole file; `None` if it does not exist.
    pub async fn read_file(&self, path: &str) -> Option<Vec<u8>> {
        let f = self.vfs.open(path, vfs::OpenFlags::READ).await.ok()?;
        let mut out = Vec::new();
        let mut buf = [0u8; 1024];
        loop {
            let n = f.read(&mut buf).await.ok()?;
            if n == 0 {
                return Some(out);
            }
            out.extend_from_slice(&buf[..n]);
        }
    }

    /// Adds a canned HTTP answer.
    pub fn route(&self, prefix: &str, status: u16, body: &[u8]) {
        self.http.borrow_mut().routes.push(Route {
            prefix: prefix.to_string(),
            status,
            headers: std::vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.to_vec(),
        });
    }

    /// A copy of the picture on the glass.
    pub fn picture(&self) -> Framebuffer {
        self.screen.borrow().fb.clone()
    }

    /// Fills the framebuffer with one colour, as the UI does when it paints over an area.
    pub fn paint(&self, rect: Rect, color: u16) {
        let mut s = self.screen.borrow_mut();
        let (w, h) = (s.fb.width as i32, s.fb.height as i32);
        for y in rect.y.max(0)..rect.bottom().min(h) {
            for x in rect.x.max(0)..rect.right().min(w) {
                s.fb.pixels[(y * w + x) as usize] = color;
            }
        }
    }
}

/// What the station does around the service, reduced to the essentials: it follows
/// [`crate::AppEvent::Screen`] like the UI would (making room for the announced app while the
/// home route shows) and keeps every event for the test.
pub struct Station {
    svc: Rc<dyn AppService>,
    world_screen: Rc<RefCell<ScreenState>>,
    board: Board,
    /// The UI is on the home route (the only place the app surface exists).
    pub on_home: Cell<bool>,
    /// The repaint generation reported with the surface.
    pub generation: Cell<u32>,
    /// Every event the service sent, in order.
    pub events: RefCell<Vec<crate::AppEvent>>,
    /// Navigate to the home route when a foreground app is announced (what the station does
    /// for `run` from the shell).
    pub follow_foreground: Cell<bool>,
}

impl Station {
    /// A station on the home route.
    pub fn new(world: &World, svc: Rc<dyn AppService>) -> Station {
        Station {
            svc,
            world_screen: world.screen.clone(),
            board: world.board,
            on_home: Cell::new(true),
            generation: Cell::new(1),
            events: RefCell::new(Vec::new()),
            follow_foreground: Cell::new(true),
        }
    }

    /// The surface the UI would report now.
    fn surface(&self) -> Option<crate::SurfaceState> {
        if !self.on_home.get() {
            return None;
        }
        let app = self.svc.screen()?;
        let rect = match app.slot {
            crate::Slot::Home => self.board.home_rect(app.fullscreen),
            _ => self.board.app_rect(app.fullscreen),
        };
        Some(crate::SurfaceState {
            rect,
            generation: self.generation.get(),
        })
    }

    /// Reports the current surface to the service (and tells the glass where drawing is
    /// allowed).
    pub fn report(&self) {
        let s = self.surface();
        self.world_screen.borrow_mut().allowed = s.map(|s| s.rect);
        self.svc.surface(s);
    }

    /// Leaves the home route (a chat opens): the surface goes away, then the UI paints.
    pub fn leave_home(&self) {
        self.on_home.set(false);
        self.report();
    }

    /// Returns to the home route: the UI has painted the area, so the generation is new.
    pub fn show_home(&self) {
        self.on_home.set(true);
        self.generation.set(self.generation.get() + 1);
        self.report();
    }

    /// Something covered the app area and went away (a toast): new generation.
    pub fn repaint(&self) {
        self.generation.set(self.generation.get() + 1);
        self.report();
    }

    /// Handles events forever; run it next to the service.
    pub async fn run(&self) -> core::convert::Infallible {
        loop {
            let ev = self.svc.next_event().await;
            if let crate::AppEvent::Screen(app) = &ev {
                if self.follow_foreground.get()
                    && app
                        .as_ref()
                        .is_some_and(|a| a.slot == crate::Slot::Foreground)
                    && !self.on_home.get()
                {
                    self.on_home.set(true);
                }
                // The UI repaints the home area for the new owner.
                self.generation.set(self.generation.get() + 1);
                self.report();
            }
            self.events.borrow_mut().push(ev);
        }
    }

    /// The one-line messages of every `Exited` and `HomeFallback` event so far.
    pub fn messages(&self) -> Vec<String> {
        self.events
            .borrow()
            .iter()
            .filter_map(|e| match e {
                crate::AppEvent::Exited { message, .. } => Some(message.clone()),
                crate::AppEvent::HomeFallback { name, reason, .. } => {
                    Some(format!("home {name}: {reason}"))
                }
                crate::AppEvent::LaunchFailed { path, message } => {
                    Some(format!("launch {path}: {message}"))
                }
                crate::AppEvent::Screen(_) => None,
            })
            .collect()
    }
}

/// Lets virtual time pass.
pub async fn sleep_ms(ms: u64) {
    Timer::after(Duration::from_millis(ms)).await;
}

/// Runs `script` next to the service's task (and whatever else `side` is: a station, a shell
/// session's background runner) in virtual time, and returns the script's result.
pub fn run_with<T>(
    svc: &Rc<Service<TestPlatform>>,
    side: impl core::future::Future,
    script: impl core::future::Future<Output = T>,
) -> T {
    use embassy_futures::select::{select3, Either3};
    let svc: Rc<dyn AppService> = svc.clone();
    super::time::run(async {
        match select3(svc.run(), side, script).await {
            Either3::Third(t) => t,
            _ => unreachable!("the service and the side task never end"),
        }
    })
}

/// A sink that keeps what a command wrote (for `AppService::app_run` and `build`).
#[derive(Default, Clone)]
pub struct Capture(pub Rc<RefCell<Vec<u8>>>);

impl Capture {
    /// What was written so far, as text.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.borrow()).to_string()
    }
}

#[shell::async_trait(?Send)]
impl shell::ByteSink for Capture {
    async fn write_all(&mut self, data: &[u8]) -> shell::IoResult<()> {
        self.0.borrow_mut().extend_from_slice(data);
        Ok(())
    }
}

#[allow(dead_code)]
fn _object_safe(_: Box<dyn AppService>) {}

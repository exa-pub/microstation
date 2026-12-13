//! `crates/appsvc` on the station: the platform it asks for, and the traffic between the app
//! service, the UI task and the shell.
//!
//! The app service lives on the network core, next to the shell: it shares the file tree
//! (`Rc<vfs::Vfs>`), the sockets and the settings store with it, none of which can cross
//! cores. The one thing that must cross is the picture:
//!
//! ```text
//!  app (wasm) ─► appsvc backing store ─► Canvas (staging, this core) ─► strips ─► UI task:
//!                                         DrawTarget, synchronous       crate::strip    framebuffer + flush
//! ```
//!
//! and in the other direction the UI's `app_surface()` (rectangle, repaint generation, owner)
//! and the touches and keys it forwards.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
use core::convert::Infallible;
use core::fmt::Write as _;

use appsvc::platform as ap;
use appsvc::{AppEvent, ScreenApp, Slot, SurfaceState};
use embassy_futures::join::join4;
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::{with_timeout, Duration, Timer};
use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{Dimensions, OriginDimensions, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::{PointsIter, RawData};
use embedded_graphics_core::primitives::Rectangle;
use embedded_graphics_core::Pixel;
use embedded_io_async::{Read, Write};
use uimodel::{Action, Frontend, Model, Rect, Route};

use crate::hub::{AudioOwner, Hub};
use crate::platform::{Endpoint, KvStore, Net, Platform, Power, Rng, Security, SysInfo};
use crate::ui_port::UiPort;
use crate::strip::{StripPort, STRIP_PX};
use crate::{AudioCmd, PcmBlock};

/// The app service as the station holds it.
pub(crate) type Apps = Rc<dyn appsvc::AppService>;

// ------------------------------------------------------------------------------- the picture

/// What the app service draws into: a staging picture on this core. `present` sends the
/// changed rows across in strips and has them flushed.
pub(crate) struct Canvas {
    port: StripPort<'static>,
    /// The surface generation last passed to the app service: strips are tagged with it, and
    /// the UI task drops those of an older one.
    generation: Rc<Cell<u32>>,
    w: i32,
    h: i32,
    /// `w * h` pixels, allocated with the first drawing (PSRAM on the device) and given back
    /// by [`Glue`] when no app is on the screen. Borrowed only inside synchronous calls.
    px: Rc<RefCell<Vec<u16>>>,
}

impl Canvas {
    pub fn new(
        port: StripPort<'static>,
        generation: Rc<Cell<u32>>,
        px: Rc<RefCell<Vec<u16>>>,
        w: u16,
        h: u16,
    ) -> Self {
        Self {
            port,
            generation,
            w: w as i32,
            h: h as i32,
            px,
        }
    }

    fn pixels(&self) -> core::cell::RefMut<'_, Vec<u16>> {
        let mut px = self.px.borrow_mut();
        if px.is_empty() {
            *px = alloc::vec![0u16; (self.w * self.h) as usize];
        }
        px
    }
}

impl OriginDimensions for Canvas {
    fn size(&self) -> Size {
        Size::new(self.w as u32, self.h as u32)
    }
}

impl DrawTarget for Canvas {
    type Color = Rgb565;
    type Error = Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Infallible>
    where
        I: IntoIterator<Item = Pixel<Rgb565>>,
    {
        let (w, h) = (self.w, self.h);
        let mut px = self.pixels();
        for Pixel(p, c) in pixels {
            if p.x >= 0 && p.y >= 0 && p.x < w && p.y < h {
                px[(p.y * w + p.x) as usize] = RawU16::from(c).into_inner();
            }
        }
        Ok(())
    }

    fn fill_contiguous<I>(&mut self, area: &Rectangle, colors: I) -> Result<(), Infallible>
    where
        I: IntoIterator<Item = Rgb565>,
    {
        let (w, h) = (self.w, self.h);
        let inside = area.intersection(&self.bounding_box());
        if inside == *area {
            // the usual case: whole rows of the app's picture
            let (x0, y0) = (area.top_left.x, area.top_left.y);
            let (aw, ah) = (area.size.width as i32, area.size.height as i32);
            let mut px = self.pixels();
            let mut colors = colors.into_iter();
            for y in y0..y0 + ah {
                let row = &mut px[(y * w + x0) as usize..(y * w + x0 + aw) as usize];
                for (dst, c) in row.iter_mut().zip(&mut colors) {
                    *dst = RawU16::from(c).into_inner();
                }
            }
            return Ok(());
        }
        let mut px = self.pixels();
        for (p, c) in area.points().zip(colors) {
            if p.x >= 0 && p.y >= 0 && p.x < w && p.y < h {
                px[(p.y * w + p.x) as usize] = RawU16::from(c).into_inner();
            }
        }
        Ok(())
    }
}

impl ap::Surface for Canvas {
    async fn present(&mut self, dirty: Rect) {
        // clip to the screen
        let x0 = dirty.x.max(0);
        let y0 = dirty.y.max(0);
        let x1 = (dirty.x + dirty.w).min(self.w);
        let y1 = (dirty.y + dirty.h).min(self.h);
        if x0 >= x1 || y0 >= y1 || self.px.borrow().is_empty() {
            return;
        }
        let generation = self.generation.get();
        let w = x1 - x0;
        let rows = (STRIP_PX as i32 / w).max(1);
        let mut y = y0;
        while y < y1 {
            let n = rows.min(y1 - y);
            let (stride, px) = (self.w, &self.px);
            let rect = Rect { x: x0, y, w, h: n };
            self.port
                .blit(rect, generation, |dst| {
                    // (borrowed for the copy only; gone = the app left the screen meanwhile)
                    let px = px.borrow();
                    for (i, row) in dst.chunks_exact_mut(w as usize).enumerate() {
                        let at = ((y + i as i32) * stride + x0) as usize;
                        match px.get(at..at + w as usize) {
                            Some(src) => row.copy_from_slice(src),
                            None => row.fill(0),
                        }
                    }
                })
                .await;
            y += n;
        }
        let all = Rect {
            x: x0,
            y: y0,
            w,
            h: y1 - y0,
        };
        self.port.present(all, generation).await;
    }
}

// --------------------------------------------------------------------------------- audio

const EMPTY: PcmBlock = PcmBlock {
    len: 0,
    data: [0; PcmBlock::CAP],
};

pub(crate) struct AppSpeaker<P: Platform>(pub Rc<Hub<P>>);
pub(crate) struct AppSpeakerStream<'a, P: Platform>(&'a Hub<P>);

impl<P: Platform> ap::AudioOut for AppSpeaker<P> {
    type Stream<'a>
        = AppSpeakerStream<'a, P>
    where
        Self: 'a;

    async fn open(&mut self, rate: u32) -> Result<AppSpeakerStream<'_, P>, ap::AudioError> {
        let hub = &*self.0;
        if !hub.caps.audio.speaker || !hub.caps.audio.speaker_rates.contains(&rate) {
            return Err(ap::AudioError::Unsupported);
        }
        if !hub.audio_claim(AudioOwner::App).await {
            return Err(ap::AudioError::Busy);
        }
        while hub.shared.pcm_out.try_receive().is_ok() {}
        hub.shared.audio_done.reset();
        hub.shared
            .audio_cmd
            .send(AudioCmd::PlayStart { rate })
            .await;
        Ok(AppSpeakerStream(hub))
    }
}

impl<P: Platform> ap::SpeakerStream for AppSpeakerStream<'_, P> {
    async fn write(&mut self, pcm: &[i16]) -> Result<(), ap::AudioError> {
        let shared = self.0.shared;
        for chunk in pcm.chunks(PcmBlock::CAP) {
            if shared.audio_done.try_take() == Some(false) {
                return Err(ap::AudioError::Failed);
            }
            let mut block = EMPTY;
            block.len = chunk.len() as u8;
            block.data[..chunk.len()].copy_from_slice(chunk);
            shared.pcm_out.send(block).await;
        }
        Ok(())
    }

    async fn drain(&mut self) -> Result<(), ap::AudioError> {
        let shared = self.0.shared;
        shared.audio_done.reset();
        shared.audio_cmd.send(AudioCmd::PlayDrain).await;
        match with_timeout(Duration::from_secs(10), shared.audio_done.wait()).await {
            Ok(true) => Ok(()),
            _ => Err(ap::AudioError::Failed),
        }
    }
}

impl<P: Platform> Drop for AppSpeakerStream<'_, P> {
    fn drop(&mut self) {
        while self.0.shared.pcm_out.try_receive().is_ok() {}
        let _ = self.0.shared.audio_cmd.try_send(AudioCmd::Stop);
        self.0.audio_release(AudioOwner::App);
    }
}

pub(crate) struct AppMic<P: Platform>(pub Rc<Hub<P>>);
pub(crate) struct AppMicStream<'a, P: Platform> {
    hub: &'a Hub<P>,
    block: PcmBlock,
    pos: usize,
}

impl<P: Platform> ap::AudioIn for AppMic<P> {
    type Stream<'a>
        = AppMicStream<'a, P>
    where
        Self: 'a;

    async fn open(&mut self, rate: u32) -> Result<AppMicStream<'_, P>, ap::AudioError> {
        let hub = &*self.0;
        if !hub.caps.audio.mic || !hub.caps.audio.mic_rates.contains(&rate) {
            return Err(ap::AudioError::Unsupported);
        }
        if !hub.audio_claim(AudioOwner::App).await {
            return Err(ap::AudioError::Busy);
        }
        while hub.shared.pcm_in.try_receive().is_ok() {}
        hub.shared.audio_cmd.send(AudioCmd::RecStart { rate }).await;
        Ok(AppMicStream {
            hub,
            block: EMPTY,
            pos: 0,
        })
    }
}

impl<P: Platform> ap::MicStream for AppMicStream<'_, P> {
    async fn read(&mut self, buf: &mut [i16]) -> Result<usize, ap::AudioError> {
        if self.pos >= self.block.len as usize {
            let block = self.hub.shared.pcm_in.receive().await;
            if block.len == 0 {
                return Err(ap::AudioError::Failed);
            }
            self.block = block;
            self.pos = 0;
        }
        let n = buf.len().min(self.block.len as usize - self.pos);
        buf[..n].copy_from_slice(&self.block.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl<P: Platform> Drop for AppMicStream<'_, P> {
    fn drop(&mut self) {
        let _ = self.hub.shared.audio_cmd.try_send(AudioCmd::Stop);
        self.hub.audio_release(AudioOwner::App);
    }
}

// ----------------------------------------------------------------------------------- HTTP

/// A small HTTP/1.1 client for apps and the build client: one request per connection,
/// `Content-Length` or chunked in both directions, no redirects (the caller's policy).
pub(crate) struct AppHttp<P: Platform>(pub Rc<Hub<P>>);

enum Body {
    /// So many bytes are left.
    Length(u64),
    /// Chunked: bytes left in the current chunk; `true` once the last chunk was seen.
    Chunked(u64, bool),
    /// Until the server closes.
    Close,
}

pub(crate) struct AppResponse<P: Platform> {
    conn: <P::Net as Net>::Conn,
    status: u16,
    /// The header lines, as received.
    head: String,
    body: Body,
    /// Bytes read past the head (and, when chunked, past what was handed out).
    buf: Vec<u8>,
    pos: usize,
}

fn net_err(e: crate::platform::NetError) -> ap::HttpError {
    match e {
        crate::platform::NetError::Timeout => ap::HttpError::Timeout,
        _ => ap::HttpError::Network,
    }
}

impl<P: Platform> AppResponse<P> {
    /// More bytes from the socket into `buf`; false at the end of the stream.
    async fn fill(&mut self) -> Result<bool, ap::HttpError> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let old = self.buf.len();
        self.buf.resize(old + 1024, 0);
        let n = self
            .conn
            .read(&mut self.buf[old..])
            .await
            .map_err(net_err)?;
        self.buf.truncate(old + n);
        Ok(n > 0)
    }

    /// One line (without its CRLF) from the buffered stream.
    async fn line(&mut self) -> Result<String, ap::HttpError> {
        loop {
            if let Some(i) = self.buf[self.pos..].iter().position(|&b| b == b'\n') {
                let line = &self.buf[self.pos..self.pos + i];
                let line = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(line));
                let line = String::from(line.trim());
                self.pos += i + 1;
                return Ok(line);
            }
            if self.buf.len() - self.pos > 8192 || !self.fill().await? {
                return Err(ap::HttpError::Protocol);
            }
        }
    }

    async fn raw(&mut self, out: &mut [u8], limit: u64) -> Result<usize, ap::HttpError> {
        let want = (out.len() as u64).min(limit) as usize;
        if want == 0 {
            return Ok(0);
        }
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
            // nothing buffered: straight into the caller's buffer
            return self.conn.read(&mut out[..want]).await.map_err(net_err);
        }
        let n = want.min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl<P: Platform> ap::HttpResponse for AppResponse<P> {
    fn status(&self) -> u16 {
        self.status
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }

    async fn read(&mut self, out: &mut [u8]) -> Result<usize, ap::HttpError> {
        match self.body {
            Body::Length(left) => {
                let n = self.raw(out, left).await?;
                if n == 0 && left > 0 {
                    return Err(ap::HttpError::Protocol);
                }
                self.body = Body::Length(left - n as u64);
                Ok(n)
            }
            Body::Close => self.raw(out, u64::MAX).await,
            Body::Chunked(_, true) => Ok(0),
            Body::Chunked(0, false) => {
                let mut size = self.line().await?;
                if size.is_empty() {
                    // the CRLF that ends the previous chunk
                    size = self.line().await?;
                }
                let size = size.split(';').next().unwrap_or("").trim();
                let n = u64::from_str_radix(size, 16).map_err(|_| ap::HttpError::Protocol)?;
                self.body = Body::Chunked(n, n == 0);
                if n == 0 {
                    return Ok(0);
                }
                Box::pin(ap::HttpResponse::read(self, out)).await
            }
            Body::Chunked(left, false) => {
                let n = self.raw(out, left).await?;
                if n == 0 {
                    return Err(ap::HttpError::Protocol);
                }
                self.body = Body::Chunked(left - n as u64, false);
                Ok(n)
            }
        }
    }
}

impl<P: Platform> ap::HttpClient for AppHttp<P> {
    type Response<'a>
        = AppResponse<P>
    where
        Self: 'a;

    async fn request<B: ap::BodySource>(
        &self,
        req: &ap::HttpRequest<'_>,
        body: &mut B,
    ) -> Result<AppResponse<P>, ap::HttpError> {
        let (tls, host, port, path) =
            crate::url::split_url(req.url).map_err(|_| ap::HttpError::BadUrl)?;
        let security = if tls {
            Security::Tls { alpn: &[] }
        } else {
            Security::Plain
        };
        let mut conn = self
            .0
            .net
            .connect(&Endpoint {
                host,
                port,
                security,
            })
            .await
            .map_err(net_err)?;
        let mut head = alloc::format!("{} {} HTTP/1.1\r\nHost: {}", req.method, path, host);
        if port != if tls { 443 } else { 80 } {
            let _ = write!(head, ":{port}");
        }
        head.push_str(
            "\r\nConnection: close\r\nAccept-Encoding: identity\r\nUser-Agent: station\r\n",
        );
        for line in req.headers.lines().filter(|l| !l.trim().is_empty()) {
            head.push_str(line.trim());
            head.push_str("\r\n");
        }
        // (a GET or HEAD without content carries no body headers: RFC 9110, 8.6)
        let has_body =
            !(matches!(req.method, "GET" | "HEAD") && matches!(req.body_len, None | Some(0)));
        match req.body_len {
            Some(n) if has_body => {
                let _ = write!(head, "Content-Length: {n}\r\n");
            }
            None if has_body => head.push_str("Transfer-Encoding: chunked\r\n"),
            _ => {}
        }
        head.push_str("\r\n");
        conn.write_all(head.as_bytes()).await.map_err(net_err)?;
        if has_body {
            let mut buf = [0u8; 1024];
            loop {
                let n = body.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                if req.body_len.is_none() {
                    let size = alloc::format!("{n:x}\r\n");
                    conn.write_all(size.as_bytes()).await.map_err(net_err)?;
                }
                conn.write_all(&buf[..n]).await.map_err(net_err)?;
                if req.body_len.is_none() {
                    conn.write_all(b"\r\n").await.map_err(net_err)?;
                }
            }
            if req.body_len.is_none() {
                conn.write_all(b"0\r\n\r\n").await.map_err(net_err)?;
            }
        }
        conn.flush().await.map_err(net_err)?;
        let mut resp = AppResponse {
            conn,
            status: 0,
            head: String::new(),
            body: Body::Close,
            buf: Vec::new(),
            pos: 0,
        };
        // status line (skipping interim 1xx responses), then the header lines
        loop {
            let status = resp.line().await?;
            let code = status
                .split_whitespace()
                .nth(1)
                .and_then(|c| c.parse::<u16>().ok())
                .ok_or(ap::HttpError::Protocol)?;
            resp.head.clear();
            loop {
                let line = resp.line().await?;
                if line.is_empty() {
                    break;
                }
                if resp.head.len() + line.len() > 8192 {
                    return Err(ap::HttpError::Protocol);
                }
                resp.head.push_str(&line);
                resp.head.push('\n');
            }
            if !(100..200).contains(&code) {
                resp.status = code;
                break;
            }
        }
        let chunked = ap::HttpResponse::header(&resp, "transfer-encoding")
            .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
        let length = ap::HttpResponse::header(&resp, "content-length").and_then(|v| v.parse().ok());
        resp.body = if req.method == "HEAD" || matches!(resp.status, 204 | 304) {
            Body::Length(0)
        } else if chunked {
            Body::Chunked(0, false)
        } else {
            length.map_or(Body::Close, Body::Length)
        };
        Ok(resp)
    }
}

// --------------------------------------------------------------------------- system, settings

/// What an app may ask of the system inside an execution slice: cached values, and requests
/// that the glue carries out afterwards.
pub(crate) struct AppSystem<P: Platform> {
    pub hub: Rc<Hub<P>>,
    pub requests: Rc<Requests>,
}

/// Work the synchronous callbacks leave for [`run`].
pub(crate) struct Requests {
    queue: Channel<NoopRawMutex, Request, 8>,
}

enum Request {
    /// An app's backlight override (`None`: back to the setting).
    Backlight(Option<u8>),
    Vibrate(u32),
    /// From the UI's app menu.
    Stop(String),
    /// Settings → Home screen → back to the clock.
    HomeClock,
}

impl Requests {
    pub fn new() -> Self {
        Self {
            queue: Channel::new(),
        }
    }
}

impl<P: Platform> ap::System for AppSystem<P> {
    fn unix_time(&self) -> Option<i64> {
        self.hub.now_unix().map(|t| t as i64)
    }

    fn utc_offset_secs(&self) -> Option<i32> {
        Some(self.hub.view.borrow().utc_offset_min as i32 * 60)
    }

    fn random(&self) -> u32 {
        let mut b = [0u8; 4];
        self.hub.rng.borrow_mut().fill(&mut b);
        u32::from_le_bytes(b)
    }

    fn battery(&self) -> Option<(u8, bool)> {
        self.hub
            .view
            .borrow()
            .battery
            .map(|b| (b.percent, b.charging))
    }

    fn set_backlight(&self, percent: Option<u8>) -> bool {
        self.hub.caps.screen.backlight
            && self
                .requests
                .queue
                .try_send(Request::Backlight(percent))
                .is_ok()
    }

    fn vibrate(&self, ms: u32) -> bool {
        self.hub.caps.vibration && self.requests.queue.try_send(Request::Vibrate(ms)).is_ok()
    }

    fn mem_free(&self) -> Option<ap::MemFree> {
        let m = self.hub.sys.mem();
        Some(ap::MemFree {
            internal: m.internal_free as usize,
            external: m.psram_free as usize,
        })
    }
}

/// The app service's settings (`app.home`, `build.url`) in the station's store.
pub(crate) struct AppSettings<P: Platform>(pub Rc<Hub<P>>);

impl<P: Platform> ap::Settings for AppSettings<P> {
    async fn get(&mut self, key: &str, buf: &mut [u8]) -> Option<usize> {
        self.0.kv.lock().await.get(key, buf).await.ok().flatten()
    }

    async fn set(&mut self, key: &str, value: &[u8]) -> bool {
        self.0.kv.lock().await.set(key, value).await.is_ok()
    }
}

pub(crate) struct AppPlatform<P: Platform>(core::marker::PhantomData<P>);

impl<P: Platform> appsvc::Platform for AppPlatform<P> {
    type Surface = Canvas;
    type AudioOut = AppSpeaker<P>;
    type AudioIn = AppMic<P>;
    type Http = AppHttp<P>;
    type System = AppSystem<P>;
    type Settings = AppSettings<P>;
}

/// What the app runtime is told about the board: everything from the board's own
/// descriptor, and where its frontend puts apps.
pub(crate) fn board(caps: &crate::platform::BoardCaps, areas: uimodel::AppAreas) -> appsvc::Board {
    use crate::platform::{ColorClass, KeyClass, RefreshClass};
    let audio = &caps.audio;
    let max = |rates: &[u32]| rates.iter().copied().max().unwrap_or(0);
    let slow = caps.screen.refresh == RefreshClass::Slow;
    appsvc::Board {
        name: caps.id,
        caps: appsvc::Caps {
            keys: match caps.input.keys {
                KeyClass::None => 0,
                KeyClass::Two => 3,
                KeyClass::Abc => 7,
            },
            speaker: audio.speaker,
            mic: audio.mic,
            full_duplex: audio.full_duplex,
            speaker_max_hz: if audio.speaker {
                max(audio.speaker_rates)
            } else {
                0
            },
            mic_max_hz: if audio.mic { max(audio.mic_rates) } else { 0 },
            sd_card: caps.sd,
            battery: caps.battery,
            vibration: caps.vibration,
            rtc: caps.rtc,
            imu: caps.imu,
            psram_kib: caps.psram_bytes / 1024,
            corner_radius: caps.screen.corner_radius,
            touch: caps.input.touch,
            mono: caps.screen.color == ColorClass::Mono,
            slow_refresh: slow,
            // (replaced by the app service's pacing policy)
            frame_ms: if slow { 500 } else { 33 },
        },
        screen: caps.screen_desc(),
        speaker_rates: audio.speaker_rates,
        mic_rates: audio.mic_rates,
        areas,
    }
}

// --------------------------------------------------------------------------- the service

/// Everything [`run`] needs besides the service itself.
pub(crate) struct Glue<P: Platform> {
    hub: Rc<Hub<P>>,
    apps: Apps,
    requests: Rc<Requests>,
    generation: Rc<Cell<u32>>,
    /// The staging picture of [`Canvas`]: emptied when no app is on the screen.
    canvas_px: Rc<RefCell<Vec<u16>>>,
    /// The UI's last report of the app area.
    surface: Cell<Option<uimodel::AppSurface>>,
    /// What the app service was last told.
    told: Cell<Option<SurfaceState>>,
    /// The app the screen belongs to, by the service's last `Screen` event.
    screen: RefCell<Option<ScreenApp>>,
}

/// Build the app service on the station's platform. `build_url`: the build server when the
/// setting `build.url` is absent; `None` (the product): there is none, the bot compiles on its
/// own computer with the SDK from `appsvc::SDK_URL` and `build` only says so.
pub(crate) fn start<P: Platform>(
    hub: &Rc<Hub<P>>,
    vfs: Rc<vfs::Vfs>,
    build_url: Option<&str>,
) -> Glue<P> {
    let requests = Rc::new(Requests::new());
    let generation = Rc::new(Cell::new(0));
    let canvas_px = Rc::new(RefCell::new(Vec::new()));
    let screen = &hub.caps.screen;
    let parts = appsvc::Parts::<AppPlatform<P>> {
        surface: Canvas::new(
            StripPort::new(&hub.shared.strips),
            generation.clone(),
            canvas_px.clone(),
            screen.width,
            screen.height,
        ),
        audio_out: AppSpeaker(hub.clone()),
        audio_in: AppMic(hub.clone()),
        http: AppHttp(hub.clone()),
        system: AppSystem {
            hub: hub.clone(),
            requests: requests.clone(),
        },
        settings: AppSettings(hub.clone()),
        vfs,
    };
    let mut cfg = appsvc::Config::default();
    // Measured on the ESP32 (emulated, cache misses counted; the interpreter built at
    // opt-level "s"): about 1 900 fuel per millisecond of app time, an eighth of the app
    // service's estimate. Its CPU accounting and its budgets for a busy app follow the real
    // figure: bursts of 30 ms with 10 ms rests, 1 s of background work per 8 s, and the
    // watchdog ends an app that never yields after ~3 s.
    cfg.policy.fuel_per_ms = 1_900;
    cfg.limits.burst_fuel = 57_000;
    cfg.limits.slice_fuel = 4_750;
    // (a loop that only spins burns about 2 500 fuel per millisecond: three seconds of it)
    cfg.limits.watchdog_fuel = 7_500_000;
    cfg.policy.background_burst_fuel = 19_000;
    if let Some(url) = build_url {
        cfg.build_url = String::from(url);
    }
    let apps: Apps = Rc::new(appsvc::Service::new(
        parts,
        board(hub.caps, P::Frontend::app_areas(&hub.caps.screen_desc())),
        cfg,
    ));
    Glue {
        hub: hub.clone(),
        apps,
        requests,
        generation,
        canvas_px,
        surface: Cell::new(None),
        told: Cell::new(None),
        screen: RefCell::new(None),
    }
}

impl<P: Platform> Glue<P> {
    pub fn apps(&self) -> Apps {
        self.apps.clone()
    }

    /// A UI action that is about apps. `Some` = not one of them.
    pub fn action(&self, action: Action) -> Option<Action> {
        match action {
            Action::AppTouch { phase, x, y } => self.apps.touch(phase, x, y),
            Action::AppKey { key, phase } => match phase {
                uimodel::KeyPhase::Down => self.apps.key(key, true),
                uimodel::KeyPhase::Up => self.apps.key(key, false),
                uimodel::KeyPhase::Click => {
                    self.apps.key(key, true);
                    self.apps.key(key, false);
                }
            },
            // the app keeps running where the user cannot see it (the bot may be using it)
            Action::AppHide => log::info!("apps: hidden by the user"),
            Action::AppStop { name } => {
                log::info!("apps: stop {name:?} (asked on the device)");
                let _ = self.requests.queue.try_send(Request::Stop(name));
            }
            Action::HomeUseClock => {
                let _ = self.requests.queue.try_send(Request::HomeClock);
            }
            other => return Some(other),
        }
        None
    }

    /// Tell the app service where the app on screen may draw: the UI's area if it is for the
    /// app the service put on screen, nothing otherwise.
    fn tell_surface(&self) {
        let wanted = match (self.surface.get(), self.screen.borrow().as_ref()) {
            (Some(s), Some(app))
                if (s.owner == uimodel::AppOwner::Foreground) == (app.slot == Slot::Foreground) =>
            {
                Some(SurfaceState {
                    rect: s.rect,
                    generation: s.generation,
                })
            }
            _ => None,
        };
        if wanted != self.told.get() {
            if let Some(s) = wanted {
                self.generation.set(s.generation);
            }
            self.told.set(wanted);
            self.apps.surface(wanted);
        }
    }

    /// The home screen shows while a foreground app still runs (the user hid it): the UI has
    /// made room for the home app, but the app service keeps the surface for the foreground
    /// app, so the area would stay empty. The built-in clock stands in until the foreground
    /// app is gone (the `Screen` event that follows names the home app again).
    async fn park_home_app(&self) {
        let empty = matches!(
            (self.surface.get(), self.screen.borrow().as_ref()),
            (Some(s), Some(app))
                if s.owner == uimodel::AppOwner::Home && app.slot == Slot::Foreground
        );
        if !empty {
            return;
        }
        let model = {
            let mut view = self.hub.view.borrow_mut();
            view.home.app = None;
            view.home.clone()
        };
        log::info!("apps: the built-in home screen stands in while an app runs hidden");
        UiPort::new(self.hub.shared).model(Model::Home(model)).await;
    }

    async fn on_event(&self, event: AppEvent) {
        let ui = UiPort::new(self.hub.shared);
        match event {
            AppEvent::Screen(app) => {
                log::info!("apps: screen {app:?}");
                // the area is void until the UI has made room for the new owner
                *self.screen.borrow_mut() = app.clone();
                self.told.set(None);
                self.apps.surface(None);
                if app.is_none() {
                    // nothing to show: the staging picture's memory (a screenful) goes back
                    *self.canvas_px.borrow_mut() = Vec::new();
                }
                let foreground = app.as_ref().filter(|a| a.slot == Slot::Foreground);
                let home = app.as_ref().filter(|a| a.slot == Slot::Home);
                // (the updater does not restart the station under an app in use)
                self.hub.upd.set_fg_app(foreground.is_some());
                ui.model(Model::App(foreground.map(|a| uimodel::AppModel {
                    name: a.name.clone(),
                    fullscreen: a.fullscreen,
                })))
                .await;
                let model = {
                    let mut view = self.hub.view.borrow_mut();
                    // a foreground app does not change what the home screen is
                    if foreground.is_none() {
                        view.home.app = home.map(|a| uimodel::HomeApp {
                            name: a.name.clone(),
                            fullscreen: a.fullscreen,
                        });
                    }
                    view.home.clone()
                };
                ui.model(Model::Home(model)).await;
                if foreground.is_some() {
                    ui.go(Route::App).await;
                }
                self.tell_surface();
            }
            AppEvent::Exited {
                name,
                slot,
                ok,
                message,
            } => {
                log::info!("apps: {name} ended (ok: {ok}): {message}");
                // (a home app's failure is told once, by the `HomeFallback` that follows)
                if !ok && slot != Slot::Home {
                    ui.toast(uimodel::ToastKind::Error, &message).await;
                }
            }
            AppEvent::LaunchFailed { path, message } => {
                log::warn!("apps: {path}: {message}");
                ui.toast(uimodel::ToastKind::Error, &message).await;
            }
            AppEvent::HomeFallback {
                name,
                reason,
                disabled,
            } => {
                log::warn!("apps: home app {name}: {reason} (disabled: {disabled})");
                ui.toast(
                    uimodel::ToastKind::Error,
                    &alloc::format!("{name}: {reason}"),
                )
                .await;
            }
        }
    }

    async fn on_request(&self, request: Request) {
        let hub = &self.hub;
        match request {
            Request::Backlight(percent) => {
                let percent = percent.unwrap_or(hub.view.borrow().brightness);
                hub.power.lock().await.set_backlight(percent).await;
            }
            Request::Vibrate(ms) => {
                hub.power.lock().await.set_vibration(true).await;
                Timer::after(Duration::from_millis(ms.min(2000) as u64)).await;
                hub.power.lock().await.set_vibration(false).await;
            }
            Request::Stop(name) => {
                if let Err(e) = self.apps.app_stop(&name).await {
                    log::warn!("apps: stop {name}: {}", e.0);
                }
            }
            Request::HomeClock => {
                if let Err(e) = self.apps.home_set("").await {
                    log::warn!("apps: home: {}", e.0);
                }
            }
        }
    }

    /// The service's task and the traffic around it. Never returns.
    pub async fn run(&self) -> ! {
        let events = async {
            loop {
                let event = self.apps.next_event().await;
                self.on_event(event).await;
            }
        };
        let surfaces = async {
            loop {
                let s = self.hub.shared.app_surface.wait().await;
                self.surface.set(s);
                self.tell_surface();
                self.park_home_app().await;
            }
        };
        let requests = async {
            loop {
                let r = self.requests.queue.receive().await;
                self.on_request(r).await;
            }
        };
        let service = async { match self.apps.run().await {} };
        let voice = async {
            loop {
                let busy = self.hub.voice_changed.wait().await;
                self.set_voice_busy(busy);
            }
        };
        let requests = embassy_futures::join::join(requests, voice);
        let ((), (), (), ((), ())) = join4(service, events, surfaces, requests).await;
        loop {
            core::future::pending::<()>().await
        }
    }
}

impl<P: Platform> Glue<P> {
    /// Dictation or a call has the audio devices (or gave them back): apps lose their sound
    /// at once and run at the background share meanwhile.
    fn set_voice_busy(&self, busy: bool) {
        self.apps.set_audio_enabled(!busy);
        self.apps.set_system_busy(busy);
    }
}

// ------------------------------------------------------------------ the shell's view of apps

/// The app service as the shell sees it. The shell is built before the service, which needs
/// the file tree: [`ShellApps::bind`] adds it afterwards. Unbound (apps disabled, or not yet
/// started) every command answers "not supported" and `/proc/apps` is empty.
#[derive(Default)]
pub(crate) struct ShellApps(RefCell<Option<Apps>>);

impl ShellApps {
    pub fn bind(&self, apps: Apps) {
        *self.0.borrow_mut() = Some(apps);
    }

    /// The bound service, or the shell's "not supported".
    pub fn get(&self) -> shell::EnvResult<Apps> {
        self.0.borrow().clone().ok_or_else(shell::EnvError::unsupported)
    }

    /// The text of `/proc/apps` (empty while no service is bound).
    pub fn proc_apps(&self, out: &mut String) {
        if let Some(a) = self.0.borrow().as_ref() {
            a.proc_apps(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::platform::BoardCaps;

    #[test]
    fn apps_see_the_board_descriptor() {
        use uimodel::Frontend;
        // (what an app on the Core2 sees is what it saw before the descriptor was derived)
        let core2 = BoardCaps::CORE2_V13;
        let areas = core2_v13_ui::Ui::app_areas(&core2.screen_desc());
        assert_eq!(super::board(&core2, areas), appsvc::Board::CORE2_V13);
        let paper = BoardCaps::EPAPER_1IN54_V2;
        let areas = epaper_1in54_v2_ui::Paper::app_areas(&paper.screen_desc());
        assert_eq!(super::board(&paper, areas), appsvc::Board::EPAPER_1IN54_V2);
        // a board that is neither: its own numbers, not a preset's
        let mut caps = BoardCaps::EPAPER_1IN54_V2;
        caps.id = "other";
        caps.input.touch = true;
        caps.audio.speaker = false;
        let other = super::board(&caps, core2_v13_ui::Ui::app_areas(&caps.screen_desc()));
        assert_eq!(other.name, "other");
        assert!(other.caps.touch && !other.caps.speaker && other.caps.speaker_max_hz == 0);
        assert_eq!(other.caps.keys, 3);
    }
}

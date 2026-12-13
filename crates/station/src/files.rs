//! The station's side of `vfs` and `shell`: the flash filesystem on the data partition, the device
//! and `/proc` nodes, and the shell's environment (time, notifications, WiFi, HTTP, the app
//! service seam), all on top of the hub.

use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write as _;

use embassy_time::{with_timeout, Duration, Instant, Timer};
use embedded_io_async::Write;
use shell::{ByteSink, ByteSource, EnvError, EnvResult, HttpRequest, HttpSink, ShellEnv, SourceLang};
use vfs::{async_trait, Clock, DeviceNodes, FileSystem, FlashConfig, FlashFs, MemFs};

use crate::hub::Hub;
use crate::platform::{
    BlockDevice, Connection, Endpoint, Injector, InputEvent, Key, LinkStatus, Net, Platform, Power,
    Rng, Screen, Security, SysInfo, TouchPhase, WifiAuth,
};
use crate::apps::ShellApps;
use crate::ui_port::UiPort;

/// The filesystem's clock: the station's wall clock, 0 while unknown.
pub(crate) struct FsClock<P: Platform>(pub Rc<Hub<P>>);

impl<P: Platform> Clock for FsClock<P> {
    fn unix_time(&self) -> u64 {
        self.0.now_unix().unwrap_or(0)
    }
}

/// Mount the flash filesystem, formatting the partition on first boot (or when it does not
/// mount). If even that fails the station still gets a root, in RAM, and says so in the log.
pub(crate) fn mount_flash<D: BlockDevice + 'static>(
    dev: D,
    clock: Rc<dyn Clock>,
) -> Rc<dyn FileSystem> {
    let t0 = Instant::now();
    let cfg = FlashConfig::default();
    let blocks = dev.block_count();
    match FlashFs::mount(dev, cfg, clock.clone()) {
        Ok(fs) => {
            log::info!(
                "fs: flash mounted ({} blocks) in {} ms",
                blocks,
                t0.elapsed().as_millis()
            );
            Rc::new(fs)
        }
        Err((e, mut dev)) => {
            log::warn!("fs: flash does not mount ({e}): formatting");
            let made = FlashFs::format(&mut dev, &cfg);
            match made.and_then(|()| FlashFs::mount(dev, cfg, clock.clone()).map_err(|(e, _)| e)) {
                Ok(fs) => {
                    log::info!(
                        "fs: flash formatted ({} blocks) in {} ms",
                        blocks,
                        t0.elapsed().as_millis()
                    );
                    Rc::new(fs)
                }
                Err(e) => {
                    log::error!(
                        "fs: flash unusable ({e}); the root is in RAM and will not persist"
                    );
                    Rc::new(MemFs::with_clock(256 * 1024, clock))
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------------------
// /dev and /proc

pub(crate) struct Nodes<P: Platform> {
    pub hub: Rc<Hub<P>>,
    pub apps: Rc<ShellApps>,
    /// Recorded samples of a block that did not fit into the reader's buffer.
    pub carry: core::cell::RefCell<(crate::PcmBlock, usize)>,
}

impl<P: Platform> Nodes<P> {
    pub fn new(hub: Rc<Hub<P>>, apps: Rc<ShellApps>) -> Self {
        let empty = crate::PcmBlock {
            len: 0,
            data: [0; crate::PcmBlock::CAP],
        };
        Self {
            hub,
            apps,
            carry: core::cell::RefCell::new((empty, 0)),
        }
    }

    /// Take the audio devices for the shell (refused while a call or a dictation has them).
    fn audio_claim(&self) -> bool {
        self.hub.audio_try_claim(crate::hub::AudioOwner::Shell)
    }

    fn audio_release(&self) {
        self.hub.audio_release(crate::hub::AudioOwner::Shell)
    }
}

#[async_trait(?Send)]
impl<P: Platform> DeviceNodes for Nodes<P> {
    fn screen_size(&self) -> (u16, u16) {
        (self.hub.caps.screen.width, self.hub.caps.screen.height)
    }

    fn screen_read(&self, x: u16, y: u16, out: &mut [u16]) {
        self.hub.screen.read(x, y, out)
    }

    fn screen_freeze(&self) {
        self.hub.screen.freeze()
    }

    fn screen_thaw(&self) {
        self.hub.screen.thaw()
    }

    fn mic_start(&self) -> vfs::Result<u32> {
        let shared = self.hub.shared;
        if !self.hub.caps.audio.mic {
            return Err(vfs::Error::Unsupported);
        }
        if !self.audio_claim() {
            return Err(vfs::Error::Busy);
        }
        while shared.pcm_in.try_receive().is_ok() {}
        self.carry.borrow_mut().1 = usize::MAX;
        if shared
            .audio_cmd
            .try_send(crate::AudioCmd::RecStart {
                rate: crate::SONIC_RATE,
            })
            .is_err()
        {
            self.audio_release();
            return Err(vfs::Error::Busy);
        }
        Ok(crate::SONIC_RATE)
    }

    async fn mic_read(&self, out: &mut [i16]) -> vfs::Result<usize> {
        let (mut block, mut pos) = *self.carry.borrow();
        if pos >= block.len as usize {
            block = self.hub.shared.pcm_in.receive().await;
            pos = 0;
            if block.len == 0 {
                return Ok(0); // the capture ended early
            }
        }
        let n = out.len().min(block.len as usize - pos);
        out[..n].copy_from_slice(&block.data[pos..pos + n]);
        *self.carry.borrow_mut() = (block, pos + n);
        Ok(n)
    }

    fn mic_stop(&self) {
        let _ = self.hub.shared.audio_cmd.try_send(crate::AudioCmd::Stop);
        self.audio_release();
    }

    fn speaker_start(&self, rate: u32) -> vfs::Result<()> {
        let caps = &self.hub.caps.audio;
        if !caps.speaker || !caps.speaker_rates.contains(&rate) {
            return Err(vfs::Error::Unsupported);
        }
        if !self.audio_claim() {
            return Err(vfs::Error::Busy);
        }
        self.hub.shared.audio_done.reset();
        let sent = self
            .hub
            .shared
            .audio_cmd
            .try_send(crate::AudioCmd::PlayStart { rate });
        if sent.is_err() {
            self.audio_release();
            return Err(vfs::Error::Busy);
        }
        Ok(())
    }

    async fn speaker_write(&self, samples: &[i16]) -> vfs::Result<()> {
        for chunk in samples.chunks(crate::PcmBlock::CAP) {
            let mut block = crate::PcmBlock {
                len: chunk.len() as u8,
                data: [0; crate::PcmBlock::CAP],
            };
            block.data[..chunk.len()].copy_from_slice(chunk);
            self.hub.shared.pcm_out.send(block).await;
        }
        Ok(())
    }

    async fn speaker_finish(&self) -> vfs::Result<()> {
        self.hub
            .shared
            .audio_cmd
            .send(crate::AudioCmd::PlayEnd)
            .await;
        let done = with_timeout(Duration::from_secs(30), self.hub.shared.audio_done.wait()).await;
        self.audio_release();
        match done {
            Ok(true) => Ok(()),
            _ => Err(vfs::Error::Io),
        }
    }

    fn speaker_abort(&self) {
        let _ = self.hub.shared.audio_cmd.try_send(crate::AudioCmd::Stop);
        self.audio_release();
    }

    async fn input(&self, event: vfs::InputEvent) -> vfs::Result<()> {
        let inj = &self.hub.inject;
        let (w, h) = self.screen_size();
        let clamp = |x: u16, y: u16| (x.min(w - 1) as i16, y.min(h - 1) as i16);
        match event {
            vfs::InputEvent::Tap { x, y, ms } => {
                if !self.hub.caps.input.touch {
                    return Err(vfs::Error::Unsupported);
                }
                let (x, y) = clamp(x, y);
                inj.inject(InputEvent::Touch {
                    phase: TouchPhase::Down,
                    x,
                    y,
                })
                .await;
                Timer::after(Duration::from_millis(ms.max(20) as u64)).await;
                inj.inject(InputEvent::Touch {
                    phase: TouchPhase::Up,
                    x,
                    y,
                })
                .await;
            }
            vfs::InputEvent::Swipe { x1, y1, x2, y2, ms } => {
                if !self.hub.caps.input.touch {
                    return Err(vfs::Error::Unsupported);
                }
                let (ax, ay) = clamp(x1, y1);
                let (bx, by) = clamp(x2, y2);
                let steps = (ms / 16).clamp(2, 60) as i32;
                inj.inject(InputEvent::Touch {
                    phase: TouchPhase::Down,
                    x: ax,
                    y: ay,
                })
                .await;
                for i in 1..=steps {
                    Timer::after(Duration::from_millis((ms as u64 / steps as u64).max(1))).await;
                    let x = ax as i32 + (bx as i32 - ax as i32) * i / steps;
                    let y = ay as i32 + (by as i32 - ay as i32) * i / steps;
                    inj.inject(InputEvent::Touch {
                        phase: TouchPhase::Move,
                        x: x as i16,
                        y: y as i16,
                    })
                    .await;
                }
                inj.inject(InputEvent::Touch {
                    phase: TouchPhase::Up,
                    x: bx,
                    y: by,
                })
                .await;
            }
            vfs::InputEvent::Key { key, ms } => {
                let key = match key {
                    vfs::Key::A => Key::A,
                    vfs::Key::B => Key::B,
                    vfs::Key::C => Key::C,
                };
                inj.inject(InputEvent::Key { key, down: true }).await;
                Timer::after(Duration::from_millis(ms.max(20) as u64)).await;
                inj.inject(InputEvent::Key { key, down: false }).await;
            }
        }
        // let the UI react and repaint before the caller looks at the screen
        Timer::after(Duration::from_millis(120)).await;
        Ok(())
    }

    fn backlight(&self) -> vfs::Result<u8> {
        if !self.hub.caps.screen.backlight {
            return Err(vfs::Error::Unsupported);
        }
        Ok(self.hub.view.borrow().brightness)
    }

    async fn set_backlight(&self, percent: u8) -> vfs::Result<()> {
        if !self.hub.caps.screen.backlight {
            return Err(vfs::Error::Unsupported);
        }
        self.hub.view.borrow_mut().brightness = percent;
        self.hub.power.lock().await.set_backlight(percent).await;
        // the app task takes it over as the brightness setting (Settings shows it, it is saved)
        self.hub.poke.signal(());
        Ok(())
    }

    fn fill_random(&self, buf: &mut [u8]) -> vfs::Result<()> {
        self.hub.rng.borrow_mut().fill(buf);
        Ok(())
    }

    fn proc_nodes(&self) -> &[&'static str] {
        // the standard set + what this firmware adds
        &[
            "meminfo", "uptime", "wifi", "version", "battery", "apps", "wake", "fwupdate",
        ]
    }

    fn proc_read(&self, name: &str, out: &mut String) -> bool {
        let hub = &self.hub;
        let v = hub.view.borrow();
        match name {
            "meminfo" => {
                let m = hub.sys.mem();
                let _ = write!(
                    out,
                    "InternalFree: {} B\nInternalMinFree: {} B\nPsramFree: {} B\nPsramMinFree: {} B\nPsramTotal: {} B\n",
                    m.internal_free,
                    m.internal_min_free,
                    m.psram_free,
                    m.psram_min_free,
                    // what the firmware found, if it says; else what the board is built with
                    if m.psram_total > 0 {
                        m.psram_total
                    } else {
                        hub.caps.psram_bytes
                    }
                );
            }
            "uptime" => {
                let _ = writeln!(out, "{}", Instant::now().as_secs());
            }
            "wifi" => match &v.link {
                LinkStatus::Up(i) => {
                    let _ = writeln!(
                        out,
                        "state: connected\nssid: {}\nip: {}.{}.{}.{}\nrssi: {} dBm\nchannel: {}",
                        i.ssid, i.ip[0], i.ip[1], i.ip[2], i.ip[3], i.rssi, i.channel
                    );
                }
                LinkStatus::Connecting => out.push_str("state: connecting\n"),
                LinkStatus::Down => out.push_str("state: disconnected\n"),
            },
            "wake" => {
                let w = hub.wake_stats.borrow();
                let mode = hub
                    .shared
                    .wake_mode
                    .load(core::sync::atomic::Ordering::Acquire);
                let _ = write!(
                    out,
                    "enabled: {}\nlistening_mode: {}\nheard: {}\nignored: {}\nclips_sent: {}\nconfirmed: {}\nrejected: {}\nunanswered: {}\nnot_sent_rate_limit: {}\ncancelled: {}\ncalls: {}\nmessages: {}\nnothing_said: {}\nlast_buffered_ms: {}\naction: {}\n",
                    v.wake.enabled,
                    match mode {
                        0 => "off",
                        1 => "relaxed",
                        2 => "default",
                        _ => "strict",
                    },
                    w.heard,
                    w.ignored,
                    w.sent,
                    w.confirmed,
                    w.rejected,
                    w.unanswered,
                    w.unsent,
                    w.cancelled,
                    w.calls,
                    w.messages,
                    w.empty,
                    w.last_buffered_ms,
                    if v.wake.message { "message" } else { "call" }
                );
            }
            "version" => {
                let c = hub.caps;
                let _ = write!(
                    out,
                    "MicroStation {} {} ({}) screen {}x{} {:?}",
                    hub.sys.version(),
                    c.name,
                    c.chip,
                    c.screen.width,
                    c.screen.height,
                    c.screen.color
                );
                if let Some(slot) = hub.upd.slot_label() {
                    let _ = write!(out, " slot {slot}");
                }
                out.push('\n');
            }
            "battery" => match v.battery {
                Some(b) => {
                    let _ = writeln!(
                        out,
                        "percent: {}\nmillivolts: {}\nexternal_power: {}",
                        b.percent, b.millivolts, b.charging
                    );
                }
                None => out.push_str("no battery\n"),
            },
            "apps" => self.apps.proc_apps(out),
            "fwupdate" => hub.upd.status_text(out),
            _ => return false,
        }
        true
    }
}

// ------------------------------------------------------------------------------------------
// The shell's environment

pub(crate) struct Env<P: Platform> {
    pub hub: Rc<Hub<P>>,
    pub apps: Rc<ShellApps>,
}

fn io_err(e: impl core::fmt::Display) -> EnvError {
    EnvError(e.to_string())
}

#[async_trait(?Send)]
impl<P: Platform> ShellEnv for Env<P> {
    fn unix_time(&self) -> u64 {
        self.hub.now_unix().unwrap_or(0)
    }

    fn version(&self) -> String {
        String::from(self.hub.sys.version())
    }

    fn machine(&self) -> String {
        // "ESP32-S3" -> "esp32s3"
        self.hub.caps.chip.to_ascii_lowercase().replace('-', "")
    }

    fn board(&self) -> String {
        String::from(self.hub.caps.id)
    }

    async fn tone(&self, hz: u32, ms: u32) -> EnvResult<()> {
        let shared = self.hub.shared;
        if !self.hub.caps.audio.speaker {
            return Err(EnvError::unsupported());
        }
        if !self.hub.audio_try_claim(crate::hub::AudioOwner::Shell) {
            return Err(EnvError::new("audio is busy"));
        }
        shared.audio_done.reset();
        shared
            .audio_cmd
            .send(crate::AudioCmd::Tone { hz, ms })
            .await;
        let done = with_timeout(Duration::from_secs(15), shared.audio_done.wait()).await;
        self.hub.audio_release(crate::hub::AudioOwner::Shell);
        match done {
            Ok(true) => Ok(()),
            _ => Err(EnvError::new("the speaker failed")),
        }
    }

    async fn say(&self, text: &str) -> EnvResult<()> {
        crate::hub::speech::say(&self.hub, text).await
    }

    async fn vibrate(&self, ms: u32) -> EnvResult<()> {
        if !self.hub.caps.vibration {
            return Err(EnvError::unsupported());
        }
        self.hub.power.lock().await.set_vibration(true).await;
        Timer::after(Duration::from_millis(ms.min(2000) as u64)).await;
        self.hub.power.lock().await.set_vibration(false).await;
        Ok(())
    }

    async fn notify(&self, text: &str) -> EnvResult<()> {
        UiPort::new(self.hub.shared)
            .toast(uimodel::ToastKind::Info, text)
            .await;
        Ok(())
    }

    async fn wifi_scan(&self, out: &mut dyn ByteSink) -> EnvResult<()> {
        self.hub.scan_done.reset();
        self.hub.view.borrow_mut().scan_wanted = true;
        self.hub.poke.signal(());
        if with_timeout(Duration::from_secs(12), self.hub.scan_done.wait())
            .await
            .is_err()
        {
            return Err(EnvError::new("scan timed out"));
        }
        let mut text = String::new();
        for n in self.hub.view.borrow().nets.iter() {
            let auth = match n.auth {
                WifiAuth::Open => "open",
                WifiAuth::Wep => "wep",
                WifiAuth::Psk => "psk",
                WifiAuth::Enterprise => "enterprise",
            };
            let _ = writeln!(
                text,
                "{:>4} dBm  ch {:>2}  {:<10}  {}",
                n.rssi, n.channel, auth, n.ssid
            );
        }
        out.write_all(text.as_bytes())
            .await
            .map_err(|_| EnvError::new("output closed"))
    }

    async fn http(
        &self,
        req: &HttpRequest<'_>,
        body: &mut dyn ByteSource,
        sink: &mut dyn HttpSink,
    ) -> EnvResult<()> {
        let limit = Duration::from_secs(req.timeout_secs.clamp(1, 120) as u64);
        match with_timeout(limit, http(&self.hub.net, req, body, sink)).await {
            Ok(r) => r,
            Err(_) => Err(EnvError::new("timed out")),
        }
    }

    async fn build(
        &self,
        name: &str,
        lang: SourceLang,
        src: &mut dyn ByteSource,
        wasm: &mut dyn ByteSink,
        log: &mut dyn ByteSink,
    ) -> EnvResult<bool> {
        self.apps.get()?.build(name, lang, src, wasm, log).await
    }

    async fn app_run(
        &self,
        path: &str,
        args: &[String],
        stdout: &mut dyn ByteSink,
    ) -> EnvResult<i32> {
        self.apps.get()?.app_run(path, args, stdout).await
    }

    async fn app_stop(&self, name: &str) -> EnvResult<()> {
        self.apps.get()?.app_stop(name).await
    }

    async fn home_set(&self, path: &str) -> EnvResult<()> {
        self.apps.get()?.home_set(path).await
    }

    async fn home_get(&self) -> EnvResult<String> {
        self.apps.get()?.home_get().await
    }

    async fn reboot(&self) -> EnvResult<()> {
        // the app task saves what is pending and restarts
        self.hub
            .shared
            .actions
            .try_send(uimodel::Action::Reboot)
            .map_err(|_| EnvError::new("busy"))
    }
}

// ------------------------------------------------------------------------------------------
// A small HTTP/1.1 client for the shell's `http` command

struct Reader<C> {
    conn: C,
    buf: Vec<u8>,
    pos: usize,
}

impl<C: Connection> Reader<C> {
    async fn fill(&mut self) -> EnvResult<bool> {
        if self.pos > 0 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut chunk = [0u8; 1024];
        let n = self.conn.read(&mut chunk).await.map_err(io_err)?;
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(n > 0)
    }

    /// The next line without its CRLF.
    async fn line(&mut self, max: usize) -> EnvResult<String> {
        loop {
            if let Some(i) = self.buf[self.pos..].windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[self.pos..self.pos + i]).into_owned();
                self.pos += i + 2;
                return Ok(line);
            }
            if self.buf.len() - self.pos > max || !self.fill().await? {
                return Err(EnvError::new("malformed response"));
            }
        }
    }

    /// Pass `n` body bytes (or everything until the peer closes) to the sink.
    async fn body(&mut self, mut n: Option<u64>, sink: &mut dyn HttpSink) -> EnvResult<()> {
        loop {
            let have = self.buf.len() - self.pos;
            let take = n.map_or(have, |n| have.min(n as usize));
            if take > 0 {
                sink.body(&self.buf[self.pos..self.pos + take])
                    .await
                    .map_err(|_| EnvError::new("output closed"))?;
                self.pos += take;
                n = n.map(|n| n - take as u64);
            }
            if n == Some(0) {
                return Ok(());
            }
            if !self.fill().await? {
                return match n {
                    None => Ok(()),
                    Some(_) => Err(EnvError::new("connection closed early")),
                };
            }
        }
    }
}

async fn http<N: Net>(
    net: &N,
    req: &HttpRequest<'_>,
    body: &mut dyn ByteSource,
    sink: &mut dyn HttpSink,
) -> EnvResult<()> {
    let mut url = String::from(req.url);
    for hop in 0..4 {
        let (tls, host, port, path) = crate::url::split_url(&url)?;
        let security = if tls {
            Security::Tls { alpn: &[] }
        } else {
            Security::Plain
        };
        let mut conn = net
            .connect(&Endpoint {
                host,
                port,
                security,
            })
            .await
            .map_err(io_err)?;
        let default_port = if tls { 443 } else { 80 };
        let mut head = format!("{} {} HTTP/1.1\r\nHost: {}", req.method, path, host);
        if port != default_port {
            let _ = write!(head, ":{port}");
        }
        head.push_str(
            "\r\nConnection: close\r\nAccept-Encoding: identity\r\nUser-Agent: station\r\n",
        );
        for (k, v) in req.headers {
            let _ = write!(head, "{k}: {v}\r\n");
        }
        let send_body = hop == 0;
        if let (Some(n), true) = (req.body_len, send_body) {
            let _ = write!(head, "Content-Length: {n}\r\n");
        }
        head.push_str("\r\n");
        conn.write_all(head.as_bytes()).await.map_err(io_err)?;
        if send_body && req.body_len.is_some() {
            let mut chunk = [0u8; 1024];
            loop {
                let n = body
                    .read(&mut chunk)
                    .await
                    .map_err(|_| EnvError::new("cannot read the request body"))?;
                if n == 0 {
                    break;
                }
                conn.write_all(&chunk[..n]).await.map_err(io_err)?;
            }
        }
        conn.flush().await.map_err(io_err)?;

        let mut rd = Reader {
            conn,
            buf: Vec::new(),
            pos: 0,
        };
        let status_line = rd.line(1024).await?;
        let status: u16 = status_line
            .split_ascii_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| EnvError::new("malformed status line"))?;
        let mut headers: Vec<(String, String)> = Vec::new();
        loop {
            let line = rd.line(8192).await?;
            if line.is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if headers.len() < 48 {
                    headers.push((String::from(k.trim()), String::from(v.trim())));
                }
            }
        }
        let header = |name: &str| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        };
        if req.follow_redirects && matches!(status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = header("location") {
                url = if loc.starts_with("http://") || loc.starts_with("https://") {
                    String::from(loc)
                } else {
                    format!(
                        "{}://{}:{}{}",
                        if tls { "https" } else { "http" },
                        host,
                        port,
                        loc
                    )
                };
                rd.conn.close().await;
                continue;
            }
        }
        sink.head(status, &headers)
            .await
            .map_err(|_| EnvError::new("output closed"))?;
        let no_body =
            req.method.eq_ignore_ascii_case("HEAD") || matches!(status, 100..=199 | 204 | 304);
        if !no_body {
            if header("transfer-encoding")
                .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
            {
                loop {
                    let line = rd.line(64).await?;
                    let n = u64::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16)
                        .map_err(|_| EnvError::new("malformed chunk"))?;
                    if n == 0 {
                        break;
                    }
                    rd.body(Some(n), sink).await?;
                    rd.line(8).await?;
                }
            } else {
                let n = header("content-length").and_then(|v| v.parse::<u64>().ok());
                rd.body(n, sink).await?;
            }
        }
        rd.conn.close().await;
        return Ok(());
    }
    Err(EnvError::new("too many redirects"))
}

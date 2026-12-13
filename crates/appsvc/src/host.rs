//! The `apprt::Host` of one running app, over the station's resources.
//!
//! Rules kept here: no method panics, synchronous methods only touch RAM (the app's picture,
//! its input queue, its log), every asynchronous method is cancel-safe (a kill drops it at any
//! await point; whatever it held is released by `Drop`), and no `RefCell` borrow is held
//! across an await.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use apprt::{
    Battery, Blit, Caps, Errno, Event, Font, Host, HttpRequest as AppRequest,
    HttpResponse as AppResponse, LogLevel, OpenFlags as AppFlags, SeekFrom as AppSeek, Shape, Stat,
    WallClock,
};
use embassy_futures::select::{select, select3, Either, Either3};
use embassy_time::{with_timeout, Duration, Instant, Timer};
use vfs::{File, FileType, OpenFlags, SeekFrom};

use crate::audio::{pick_rate, wav_head, Lerp, Segment, CHUNK};
use crate::fsmap::{self, Area};
use crate::manager::Service;
use crate::platform::{
    AudioError, AudioIn, HttpClient, HttpError, HttpRequest, HttpResponse, MicStream, Platform,
    SliceBody, System,
};
use crate::shared::{AppShared, Slot};
use crate::text;

/// Open files and responses per app; the runtime allows fewer (4 + 2).
const MAX_OPEN: usize = 8;
/// Entries and bytes of one directory listing.
const LIST_MAX_ENTRIES: usize = 256;
const LIST_MAX_BYTES: usize = 8192;
/// Entries visited when measuring an app's directory.
const USAGE_MAX_NODES: usize = 512;

struct OpenFile {
    id: u32,
    file: File,
    area: Area,
    readable: bool,
    writable: bool,
}

struct OpenResponse<R> {
    id: u32,
    resp: R,
    timeout_ms: u32,
}

/// Where a recording goes.
enum RecSink<'b> {
    Mem(&'b mut [u8]),
    File(&'b File),
}

pub(crate) struct AppHost<'a, P: Platform> {
    svc: &'a Service<P>,
    app: Rc<AppShared>,
    files: Vec<OpenFile>,
    responses: Vec<OpenResponse<<P::Http as HttpClient>::Response<'a>>>,
    next_id: u32,
    /// The tick the next frame is paced from.
    last_present: Option<Instant>,
    /// When `present` last returned (for the frame time the app is told).
    last_return: Option<Instant>,
    /// Bytes the app may still add to its directory; `None` = not measured yet.
    own_left: Option<u64>,
    own_measured: Instant,
    tmp_left: u64,
    http_tokens: u32,
    http_refilled: Instant,
    http_warned: bool,
    vibrate_window: Instant,
    vibrate_used: u32,
}

impl<P: Platform> Drop for AppHost<'_, P> {
    fn drop(&mut self) {
        // Also when the runner is dropped in mid-flight (the service's task went away).
        self.finish();
    }
}

fn audio_errno(e: AudioError) -> Errno {
    match e {
        AudioError::Busy => Errno::Busy,
        AudioError::Unsupported => Errno::Unsupported,
        AudioError::Failed => Errno::Io,
    }
}

fn http_errno(e: HttpError) -> Errno {
    match e {
        HttpError::BadUrl => Errno::Inval,
        HttpError::Network => Errno::Network,
        HttpError::Timeout => Errno::Timeout,
        HttpError::Protocol => Errno::Io,
        HttpError::Busy => Errno::Busy,
    }
}

fn copy_out(src: &[u8], out: &mut [u8]) -> usize {
    let n = src.len().min(out.len());
    out[..n].copy_from_slice(&src[..n]);
    src.len()
}

fn wav_header(rate_hz: u32, data_bytes: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_bytes).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&1u16.to_le_bytes());
    h[24..28].copy_from_slice(&rate_hz.to_le_bytes());
    h[28..32].copy_from_slice(&(rate_hz * 2).to_le_bytes());
    h[32..34].copy_from_slice(&2u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    h
}

impl<'a, P: Platform> AppHost<'a, P> {
    pub(crate) fn new(svc: &'a Service<P>, app: Rc<AppShared>) -> Self {
        let now = Instant::now();
        AppHost {
            svc,
            app,
            files: Vec::new(),
            responses: Vec::new(),
            next_id: 1,
            last_present: None,
            last_return: None,
            own_left: None,
            own_measured: now,
            tmp_left: svc.cfg.policy.tmp_write_bytes,
            http_tokens: svc.cfg.policy.http_burst,
            http_refilled: now,
            http_warned: false,
            vibrate_window: now,
            vibrate_used: 0,
        }
    }

    /// What is left to do when the app is gone (the runtime has closed files and responses
    /// and stopped the sound already; this covers a runner that was dropped as well).
    pub(crate) fn finish(&mut self) {
        self.files.clear();
        self.responses.clear();
        self.svc.audio.stop_for(self.app.id);
        if self.app.backlight_changed.replace(false) {
            self.svc.sys.set_backlight(None);
        }
    }

    fn new_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn mono(&self) -> bool {
        self.svc.board.caps.mono
    }

    fn file(&self, id: u32) -> Result<&OpenFile, Errno> {
        self.files
            .iter()
            .find(|f| f.id == id)
            .ok_or(Errno::BadHandle)
    }

    /// May this app reach beyond its picture (sound, backlight, vibration) right now? The
    /// foreground app may: somebody started it. The home app only while it is seen.
    fn may_disturb(&self) -> bool {
        self.app.slot == Slot::Foreground || self.app.on_screen.get()
    }

    /// May this app make sound or listen right now?
    fn audio_gate(&self) -> Result<(), Errno> {
        if !self.svc.audio_enabled() || !self.may_disturb() {
            return Err(Errno::Busy);
        }
        Ok(())
    }

    /// Bytes the app may still add to its own directory.
    async fn own_left(&mut self) -> u64 {
        let stale = self.own_left == Some(0)
            && Instant::now().saturating_duration_since(self.own_measured) > Duration::from_secs(2);
        if self.own_left.is_none() || stale {
            let dir = fsmap::app_dir(&self.app.name);
            let used = fsmap::dir_usage(&self.svc.vfs, &dir, USAGE_MAX_NODES).await;
            self.own_left = Some(self.svc.cfg.policy.app_dir_quota.saturating_sub(used));
            self.own_measured = Instant::now();
        }
        self.own_left.unwrap_or(0)
    }

    async fn quota_left(&mut self, area: Area) -> u64 {
        match area {
            Area::Own => self.own_left().await,
            Area::Tmp => self.tmp_left,
            Area::Shared => 0,
        }
    }

    fn charge(&mut self, area: Area, bytes: u64) {
        match area {
            Area::Own => {
                if let Some(left) = &mut self.own_left {
                    *left = left.saturating_sub(bytes);
                }
            }
            Area::Tmp => self.tmp_left = self.tmp_left.saturating_sub(bytes),
            Area::Shared => {}
        }
    }

    /// Resolves a path the app wants to change.
    fn writable(&self, path: &str) -> Result<(String, Area), Errno> {
        let (abs, area) = fsmap::resolve(&self.app.name, path);
        if area == Area::Shared {
            return Err(Errno::Denied);
        }
        Ok((abs, area))
    }

    /// Records from the microphone into `sink` at `rate_hz`, at most `max_samples`.
    /// Returns the samples recorded.
    async fn capture(
        &mut self,
        rate_hz: u32,
        max_samples: usize,
        max_ms: u32,
        mut sink: RecSink<'_>,
    ) -> Result<usize, Errno> {
        let svc = self.svc;
        let caps = svc.board.caps;
        if !caps.mic {
            return Err(Errno::Unsupported);
        }
        self.audio_gate()?;
        if !(4000..=48_000).contains(&rate_hz) {
            return Err(Errno::Inval);
        }
        let dev_rate = pick_rate(svc.board.mic_rates, rate_hz).ok_or(Errno::Unsupported)?;
        if !caps.full_duplex {
            // Our own playback must let go of the half-duplex device first.
            svc.audio.stop();
            loop {
                let seen = svc.audio.watch.gen();
                if svc.audio.released() {
                    break;
                }
                svc.audio.watch.changed(seen).await;
            }
        }
        let epoch = svc.audio.epoch();
        let Ok(mut dev) = svc.audio_in.try_lock() else {
            return Err(Errno::Busy);
        };
        self.app.rested.set(true);
        let mut stream = dev.open(dev_rate).await.map_err(audio_errno)?;
        let mut lerp = Lerp::new(dev_rate, rate_hz);
        let per = lerp.max_per_input();
        let mut inbuf = [0i16; 64];
        let mut outbuf = [0i16; CHUNK];
        let mut done = 0usize;
        let deadline = Instant::now() + Duration::from_millis(max_ms as u64 + 1000);
        let mut revoked = false;
        while done < max_samples {
            let want = inbuf.len().min((CHUNK / per).max(1));
            let n = match select3(
                stream.read(&mut inbuf[..want]),
                svc.audio_aborted(epoch),
                Timer::at(deadline),
            )
            .await
            {
                Either3::First(Ok(n)) => n.min(want),
                Either3::First(Err(e)) => {
                    if done == 0 {
                        return Err(audio_errno(e));
                    }
                    break;
                }
                Either3::Second(()) => {
                    revoked = true;
                    break;
                }
                Either3::Third(()) => break,
            };
            if n == 0 {
                break;
            }
            let mut k = 0;
            for &s in &inbuf[..n] {
                lerp.push(s, &mut outbuf, &mut k);
            }
            let k = k.min(max_samples - done);
            match &mut sink {
                RecSink::Mem(out) => {
                    for (i, v) in outbuf[..k].iter().enumerate() {
                        let at = 2 * (done + i);
                        if let Some(dst) = out.get_mut(at..at + 2) {
                            dst.copy_from_slice(&v.to_le_bytes());
                        }
                    }
                }
                RecSink::File(file) => {
                    let mut bytes = [0u8; 2 * CHUNK];
                    for (i, v) in outbuf[..k].iter().enumerate() {
                        bytes[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
                    }
                    if file.write_all(&bytes[..2 * k]).await.is_err() {
                        break;
                    }
                }
            }
            done += k;
        }
        if done == 0 && revoked {
            return Err(Errno::Busy);
        }
        Ok(done)
    }
}

impl<'a, P: Platform> Host for AppHost<'a, P> {
    // ------------------------------------------------------------------ display

    fn screen_size(&mut self) -> (u16, u16) {
        self.app.size
    }

    fn clear(&mut self, color: u16) {
        self.app.canvas.borrow_mut().fill(color);
    }

    fn draw(&mut self, shape: Shape, color: u16) {
        apprt::eg::draw_shape(&mut *self.app.canvas.borrow_mut(), shape, color);
    }

    fn text(&mut self, x: i32, y: i32, s: &str, font: Font, color: u16) -> i32 {
        let mono = self.mono();
        text::draw(
            &mut self.app.canvas.borrow_mut(),
            x,
            y,
            s,
            font,
            color,
            mono,
        )
    }

    fn text_width(&mut self, s: &str, font: Font) -> i32 {
        text::text_width(s, font)
    }

    fn font_height(&mut self, font: Font) -> i32 {
        text::font_height(font)
    }

    fn blit(&mut self, blit: Blit<'_>) {
        apprt::eg::blit(&mut *self.app.canvas.borrow_mut(), blit);
    }

    async fn present(&mut self) -> u32 {
        let svc = self.svc;
        let policy = &svc.cfg.policy;
        let slow = svc.board.caps.slow_refresh;
        let interval = Duration::from_millis(if slow {
            policy.slow_frame_ms
        } else {
            policy.frame_ms
        } as u64);
        let called = Instant::now();
        self.app.presented.set(true);
        // The tick of this frame: one interval after the previous one.
        let tick = self.last_present.map(|t| t + interval);
        let pace = async |app: &AppShared| {
            if let Some(t) = tick.filter(|t| *t > Instant::now()) {
                Timer::at(t).await;
                app.rested.set(true);
            }
        };
        // A slow panel gets at most one update per interval: wait for the tick, then
        // update. (A fast panel is updated at once and the wait comes after, so that what
        // is shown is as fresh as possible.)
        if slow {
            pace(&self.app).await;
        }
        let mark = Instant::now();
        loop {
            let seen = svc.watch.gen();
            if svc.visible_surface(&self.app).is_some() {
                svc.flush(&self.app).await;
                break;
            }
            if self.app.slot == Slot::Home {
                // Nobody sees the home app: wait for the surface (the supervisor pauses the
                // runner as well; this covers the frame that was in flight).
                svc.watch.changed(seen).await;
                continue;
            }
            // A hidden foreground app keeps running, slowly: its frame takes
            // `hidden_frame_ms`, or ends as soon as the surface is there.
            self.app.rested.set(true);
            let hidden = Duration::from_millis(policy.hidden_frame_ms as u64).max(interval);
            let until = self.last_present.unwrap_or(called) + hidden;
            if Instant::now() >= until {
                break;
            }
            select(svc.watch.changed(seen), Timer::at(until)).await;
        }
        if !slow {
            pace(&self.app).await;
        }
        let now = Instant::now();
        if slow && now > called {
            // The panel made us wait.
            self.app.rested.set(true);
        }
        let dt = self
            .last_return
            .map_or(0, |t| now.saturating_duration_since(t).as_millis());
        self.last_return = Some(now);
        // The next tick counts from the update on a slow panel, from the return otherwise.
        self.last_present = Some(if slow { mark } else { now });
        self.app.frames.set(self.app.frames.get() + 1);
        dt.min(u32::MAX as u64) as u32
    }

    // ------------------------------------------------------------------ input

    fn poll_event(&mut self) -> Option<Event> {
        self.app.input.borrow_mut().queue.pop_front()
    }

    async fn wait_event(&mut self, timeout_ms: Option<u32>) -> Option<Event> {
        let deadline = timeout_ms.map(|t| Instant::now() + Duration::from_millis(t as u64));
        loop {
            let seen = self.app.input_watch.gen();
            if let Some(ev) = self.poll_event() {
                return Some(ev);
            }
            self.app.rested.set(true);
            match deadline {
                Some(d) => {
                    if Instant::now() >= d {
                        return None;
                    }
                    if let Either::Second(()) =
                        select(self.app.input_watch.changed(seen), Timer::at(d)).await
                    {
                        return self.poll_event();
                    }
                }
                None => {
                    self.app.input_watch.changed(seen).await;
                }
            }
        }
    }

    fn touch(&mut self) -> Option<(i16, i16)> {
        if self.svc.board.caps.touch {
            self.app.input.borrow().touch
        } else {
            None
        }
    }

    fn keys(&mut self) -> u8 {
        self.app.input.borrow().keys & self.svc.board.caps.keys
    }

    // ------------------------------------------------------------------ time, system

    fn now_ms(&mut self) -> u64 {
        Instant::now().as_millis()
    }

    fn wall_clock(&mut self) -> Option<WallClock> {
        self.svc.sys.unix_time().map(|unix_secs| WallClock {
            unix_secs,
            utc_offset_secs: self.svc.sys.utc_offset_secs(),
        })
    }

    async fn sleep_ms(&mut self, ms: u32) {
        if ms > 0 {
            self.app.rested.set(true);
        }
        Timer::after(Duration::from_millis(ms as u64)).await;
    }

    fn random(&mut self) -> u32 {
        self.svc.sys.random()
    }

    fn log(&mut self, level: LogLevel, msg: &str) {
        self.app.log_line(level, msg);
    }

    fn fuel_used(&mut self, fuel: u64) {
        self.app.fuel.set(self.app.fuel.get() + fuel);
    }

    fn caps(&mut self) -> Caps {
        let mut caps = self.svc.board.caps;
        let policy = &self.svc.cfg.policy;
        let ms = if caps.slow_refresh {
            policy.slow_frame_ms
        } else {
            policy.frame_ms
        };
        caps.frame_ms = ms.min(u16::MAX as u32) as u16;
        caps
    }

    fn board_name(&mut self) -> &str {
        self.svc.board.name
    }

    fn battery(&mut self) -> Option<Battery> {
        self.svc
            .sys
            .battery()
            .map(|(percent, charging)| Battery { percent, charging })
    }

    fn set_backlight(&mut self, percent: u8) -> Result<(), Errno> {
        if !self.may_disturb() {
            return Err(Errno::Busy);
        }
        let p = percent.clamp(self.svc.cfg.policy.min_backlight.min(100), 100);
        if self.svc.sys.set_backlight(Some(p)) {
            self.app.backlight_changed.set(true);
            Ok(())
        } else {
            Err(Errno::Unsupported)
        }
    }

    fn vibrate(&mut self, ms: u32) -> Result<(), Errno> {
        if !self.svc.board.caps.vibration {
            return Err(Errno::Unsupported);
        }
        if !self.may_disturb() {
            return Err(Errno::Busy);
        }
        let now = Instant::now();
        if now.saturating_duration_since(self.vibrate_window) >= Duration::from_secs(10) {
            self.vibrate_window = now;
            self.vibrate_used = 0;
        }
        let budget = self.svc.cfg.policy.vibrate_ms_per_10s;
        if self.vibrate_used.saturating_add(ms) > budget {
            return Err(Errno::Limit);
        }
        if self.svc.sys.vibrate(ms) {
            self.vibrate_used += ms;
            Ok(())
        } else {
            Err(Errno::Unsupported)
        }
    }

    // ------------------------------------------------------------------ audio

    fn tone(&mut self, freq_hz: u32, ms: u32, volume: u8) -> Result<(), Errno> {
        if !self.svc.board.caps.speaker {
            return Err(Errno::Unsupported);
        }
        self.audio_gate()?;
        if ms == 0 {
            return Ok(());
        }
        if !(20..=20_000).contains(&freq_hz) {
            return Err(Errno::Inval);
        }
        let seg = Segment::Tone {
            freq_hz,
            ms,
            volume,
        };
        if self.svc.audio.push(self.app.id, seg) {
            Ok(())
        } else {
            Err(Errno::Busy)
        }
    }

    async fn play_pcm(&mut self, pcm: &[u8], rate_hz: u32, volume: u8) -> Result<(), Errno> {
        let svc = self.svc;
        if !svc.board.caps.speaker {
            return Err(Errno::Unsupported);
        }
        self.audio_gate()?;
        if !(4000..=48_000).contains(&rate_hz) {
            return Err(Errno::Inval);
        }
        let cap = svc.cfg.policy.audio_queue_samples.max(CHUNK);
        let mut epoch = None;
        for chunk in pcm.chunks(2 * 2048) {
            let n = chunk.len() / 2;
            if n == 0 {
                break;
            }
            loop {
                let seen = svc.audio.watch.gen();
                if epoch.is_some_and(|e| e != svc.audio.epoch()) || !svc.audio_enabled() {
                    // Stopped or revoked while we were queueing.
                    return Err(Errno::Busy);
                }
                let room = svc.audio.room(self.app.id, cap);
                if room >= n || room == cap {
                    break;
                }
                self.app.rested.set(true);
                svc.audio.watch.changed(seen).await;
            }
            let mut data = Vec::new();
            if data.try_reserve_exact(n).is_err() {
                return Err(Errno::NoSpace);
            }
            data.extend(
                chunk
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b)),
            );
            svc.audio.push(
                self.app.id,
                Segment::Pcm {
                    rate_hz,
                    volume,
                    data,
                },
            );
            // Taking the queue over from another app bumps the epoch: sample it after.
            epoch.get_or_insert(svc.audio.epoch());
        }
        Ok(())
    }

    async fn play_file(&mut self, path: &str, volume: u8) -> Result<(), Errno> {
        let svc = self.svc;
        if !svc.board.caps.speaker {
            return Err(Errno::Unsupported);
        }
        self.audio_gate()?;
        let (abs, _) = fsmap::resolve(&self.app.name, path);
        let meta = svc.vfs.stat(&abs).await.map_err(fsmap::errno)?;
        match meta.kind {
            FileType::File => {}
            FileType::Dir => return Err(Errno::Inval),
            FileType::Device => return Err(Errno::Denied),
        }
        {
            let file = svc
                .vfs
                .open(&abs, OpenFlags::READ)
                .await
                .map_err(fsmap::errno)?;
            let mut head = [0u8; 256];
            let n = file.read_full(&mut head).await.map_err(fsmap::errno)?;
            if wav_head(&head[..n], meta.size).is_none() {
                return Err(Errno::Inval);
            }
        }
        if svc
            .audio
            .push(self.app.id, Segment::File { path: abs, volume })
        {
            Ok(())
        } else {
            Err(Errno::Busy)
        }
    }

    async fn audio_wait(&mut self, timeout_ms: Option<u32>) -> bool {
        let svc = self.svc;
        let deadline = timeout_ms.map(|t| Instant::now() + Duration::from_millis(t as u64));
        loop {
            let seen = svc.audio.watch.gen();
            if svc.audio.idle_for(self.app.id) {
                return true;
            }
            self.app.rested.set(true);
            match deadline {
                Some(d) => {
                    if Instant::now() >= d {
                        return false;
                    }
                    let _ = select(svc.audio.watch.changed(seen), Timer::at(d)).await;
                }
                None => {
                    svc.audio.watch.changed(seen).await;
                }
            }
        }
    }

    fn audio_stop(&mut self) {
        self.svc.audio.stop_for(self.app.id);
    }

    async fn record(&mut self, out: &mut [u8], rate_hz: u32, max_ms: u32) -> Result<usize, Errno> {
        let max = (out.len() / 2).min((max_ms as u64 * rate_hz as u64 / 1000) as usize);
        let n = self
            .capture(rate_hz, max, max_ms, RecSink::Mem(out))
            .await?;
        Ok(n * 2)
    }

    async fn record_file(&mut self, path: &str, rate_hz: u32, max_ms: u32) -> Result<u32, Errno> {
        let (abs, area) = self.writable(path)?;
        if !self.svc.board.caps.mic {
            return Err(Errno::Unsupported);
        }
        if !(4000..=48_000).contains(&rate_hz) {
            return Err(Errno::Inval);
        }
        let left = self.quota_left(area).await;
        if left < 44 + 2 {
            return Err(Errno::NoSpace);
        }
        let by_quota = ((left - 44) / 2).min(usize::MAX as u64) as usize;
        let max = by_quota.min((max_ms as u64 * rate_hz as u64 / 1000) as usize);
        let svc = self.svc;
        if area == Area::Own {
            let _ = svc.vfs.mkdir_all(vfs::path::parent(&abs)).await;
        }
        let file = svc
            .vfs
            .open(&abs, OpenFlags::CREATE_TRUNC)
            .await
            .map_err(fsmap::errno)?;
        file.write_all(&wav_header(rate_hz, 0))
            .await
            .map_err(fsmap::errno)?;
        let result = self
            .capture(rate_hz, max, max_ms, RecSink::File(&file))
            .await;
        let samples = *result.as_ref().unwrap_or(&0);
        let bytes = (samples * 2).min(u32::MAX as usize) as u32;
        self.charge(area, 44 + bytes as u64);
        let patched = async {
            file.seek(SeekFrom::Start(0)).await?;
            file.write_all(&wav_header(rate_hz, bytes)).await
        }
        .await;
        let closed = file.close().await;
        match result {
            Err(e) => {
                let _ = svc.vfs.remove(&abs).await;
                self.own_left = None;
                Err(e)
            }
            Ok(_) if patched.is_err() || closed.is_err() => Err(Errno::Io),
            Ok(n) => Ok((n as u64 * 1000 / rate_hz as u64) as u32),
        }
    }

    // ------------------------------------------------------------------ files

    async fn fs_open(&mut self, path: &str, flags: AppFlags) -> Result<u32, Errno> {
        let svc = self.svc;
        let (abs, area) = fsmap::resolve(&self.app.name, path);
        let changes = flags.write || flags.create || flags.truncate || flags.append;
        if changes && area == Area::Shared {
            return Err(Errno::Denied);
        }
        if self.files.len() >= MAX_OPEN {
            return Err(Errno::Limit);
        }
        let existing = match svc.vfs.stat(&abs).await {
            Ok(meta) => match meta.kind {
                FileType::File => true,
                FileType::Dir => return Err(Errno::Inval),
                FileType::Device => return Err(Errno::Denied),
            },
            Err(vfs::Error::NotFound) => false,
            Err(e) => return Err(fsmap::errno(e)),
        };
        if !existing {
            if !flags.create {
                return Err(Errno::NotFound);
            }
            if self.quota_left(area).await == 0 {
                return Err(Errno::NoSpace);
            }
            if area == Area::Own {
                // The app's directory and the parents of a new file appear on demand.
                svc.vfs
                    .mkdir_all(vfs::path::parent(&abs))
                    .await
                    .map_err(fsmap::errno)?;
            }
        }
        let mut f = OpenFlags(0);
        if flags.read {
            f = f | OpenFlags::READ;
        }
        if flags.write {
            f = f | OpenFlags::WRITE;
        }
        if flags.create {
            f = f | OpenFlags::CREATE;
        }
        if flags.truncate {
            f = f | OpenFlags::TRUNCATE;
        }
        if flags.append {
            f = f | OpenFlags::APPEND | OpenFlags::WRITE;
        }
        let file = svc.vfs.open(&abs, f).await.map_err(fsmap::errno)?;
        if flags.truncate && area == Area::Own {
            // Space came back: measure again when it matters.
            self.own_left = None;
        }
        let id = self.new_id();
        self.files.push(OpenFile {
            id,
            file,
            area,
            readable: flags.read,
            writable: flags.write || flags.append,
        });
        Ok(id)
    }

    async fn fs_read(&mut self, file: u32, buf: &mut [u8]) -> Result<usize, Errno> {
        let f = self.file(file)?;
        if !f.readable {
            return Err(Errno::Denied);
        }
        f.file.read(buf).await.map_err(fsmap::errno)
    }

    async fn fs_write(&mut self, file: u32, data: &[u8]) -> Result<usize, Errno> {
        let f = self.file(file)?;
        if !f.writable {
            return Err(Errno::Denied);
        }
        let area = f.area;
        let left = self.quota_left(area).await;
        let allowed = (data.len() as u64).min(left) as usize;
        if allowed == 0 && !data.is_empty() {
            return Err(if area == Area::Own {
                Errno::NoSpace
            } else {
                Errno::Limit
            });
        }
        let f = self.file(file)?;
        let n = f.file.write(&data[..allowed]).await.map_err(fsmap::errno)?;
        self.charge(area, n as u64);
        Ok(n)
    }

    async fn fs_seek(&mut self, file: u32, pos: AppSeek) -> Result<u64, Errno> {
        let f = self.file(file)?;
        let pos = match pos {
            AppSeek::Start(p) => SeekFrom::Start(p),
            AppSeek::Current(d) => SeekFrom::Current(d),
            AppSeek::End(d) => SeekFrom::End(d),
        };
        f.file.seek(pos).await.map_err(fsmap::errno)
    }

    async fn fs_close(&mut self, file: u32) {
        if let Some(i) = self.files.iter().position(|f| f.id == file) {
            let f = self.files.swap_remove(i);
            let _ = f.file.close().await;
        }
    }

    async fn fs_remove(&mut self, path: &str) -> Result<(), Errno> {
        let (abs, area) = self.writable(path)?;
        if path.is_empty() || abs == "/tmp" {
            return Err(Errno::Denied);
        }
        if let Ok(meta) = self.svc.vfs.stat(&abs).await {
            if meta.kind == FileType::Device {
                return Err(Errno::Denied);
            }
        }
        self.svc.vfs.remove(&abs).await.map_err(fsmap::errno)?;
        if area == Area::Own {
            self.own_left = None;
        }
        Ok(())
    }

    async fn fs_mkdir(&mut self, path: &str) -> Result<(), Errno> {
        let (abs, area) = self.writable(path)?;
        if self.quota_left(area).await == 0 {
            return Err(Errno::NoSpace);
        }
        self.svc.vfs.mkdir_all(&abs).await.map_err(fsmap::errno)?;
        self.charge(area, 64);
        Ok(())
    }

    async fn fs_rename(&mut self, from: &str, to: &str) -> Result<(), Errno> {
        let (a, area_a) = self.writable(from)?;
        let (b, area_b) = self.writable(to)?;
        if from.is_empty() || to.is_empty() || a == "/tmp" || b == "/tmp" {
            return Err(Errno::Denied);
        }
        if area_a != area_b {
            // Different file systems (flash and RAM): the app copies instead.
            return Err(Errno::Inval);
        }
        self.svc.vfs.rename(&a, &b).await.map_err(fsmap::errno)
    }

    async fn fs_stat(&mut self, path: &str) -> Result<Stat, Errno> {
        let (abs, _) = fsmap::resolve(&self.app.name, path);
        match self.svc.vfs.stat(&abs).await {
            Ok(meta) => match meta.kind {
                FileType::File => Ok(Stat {
                    size: meta.size.min(u32::MAX as u64) as u32,
                    is_dir: false,
                }),
                FileType::Dir => Ok(Stat {
                    size: 0,
                    is_dir: true,
                }),
                FileType::Device => Err(Errno::Denied),
            },
            // The app's own directory exists as soon as it is asked for.
            Err(vfs::Error::NotFound) if path.is_empty() => Ok(Stat {
                size: 0,
                is_dir: true,
            }),
            Err(e) => Err(fsmap::errno(e)),
        }
    }

    async fn fs_list(&mut self, path: &str, out: &mut [u8]) -> Result<usize, Errno> {
        let (abs, _) = fsmap::resolve(&self.app.name, path);
        let mut dir = match self.svc.vfs.read_dir(&abs).await {
            Ok(d) => d,
            Err(vfs::Error::NotFound) if path.is_empty() => return Ok(0),
            Err(e) => return Err(fsmap::errno(e)),
        };
        let mut names: Vec<String> = Vec::new();
        let mut bytes = 0;
        while let Ok(Some(entry)) = dir.next().await {
            if entry.meta.kind == FileType::Device {
                continue;
            }
            let mut name = entry.name;
            if entry.meta.is_dir() {
                name.push('/');
            }
            bytes += name.len() + 1;
            if names.len() >= LIST_MAX_ENTRIES || bytes > LIST_MAX_BYTES {
                break;
            }
            names.push(name);
        }
        names.sort_unstable();
        let mut full = 0;
        for name in &names {
            for part in [name.as_bytes(), b"\n"] {
                let room = out.len().saturating_sub(full);
                let n = part.len().min(room);
                if n > 0 {
                    out[full..full + n].copy_from_slice(&part[..n]);
                }
                full += part.len();
            }
        }
        Ok(full)
    }

    // ------------------------------------------------------------------ settings

    async fn kv_get(&mut self, key: &str, out: &mut [u8]) -> Result<usize, Errno> {
        if key.is_empty() {
            return Err(Errno::Inval);
        }
        let path = fsmap::kv_file(&self.app.name, key);
        let file = self
            .svc
            .vfs
            .open(&path, OpenFlags::READ)
            .await
            .map_err(fsmap::errno)?;
        let size = file.stat().await.map_err(fsmap::errno)?.size as usize;
        let n = size.min(out.len());
        file.read_full(&mut out[..n]).await.map_err(fsmap::errno)?;
        Ok(size)
    }

    async fn kv_set(&mut self, key: &str, value: &[u8]) -> Result<(), Errno> {
        if key.is_empty() {
            return Err(Errno::Inval);
        }
        let svc = self.svc;
        let path = fsmap::kv_file(&self.app.name, key);
        let dir = vfs::path::parent(&path);
        if !svc.vfs.exists(&path).await {
            let mut count = 0;
            if let Ok(mut d) = svc.vfs.read_dir(dir).await {
                while let Ok(Some(_)) = d.next().await {
                    count += 1;
                }
            }
            if count >= svc.cfg.policy.kv_max_keys {
                return Err(Errno::NoSpace);
            }
        }
        if self.own_left().await < value.len() as u64 + 64 {
            return Err(Errno::NoSpace);
        }
        svc.vfs.mkdir_all(dir).await.map_err(fsmap::errno)?;
        // CREATE|TRUNCATE + write + close replaces the value atomically on the flash file
        // system (`vfs::flashfs`).
        let file = svc
            .vfs
            .open(&path, OpenFlags::CREATE_TRUNC)
            .await
            .map_err(fsmap::errno)?;
        let written = file.write_all(value).await;
        let closed = file.close().await;
        written.and(closed).map_err(fsmap::errno)?;
        self.charge(Area::Own, value.len() as u64 + 64);
        Ok(())
    }

    async fn kv_remove(&mut self, key: &str) -> Result<(), Errno> {
        if key.is_empty() {
            return Err(Errno::Inval);
        }
        let path = fsmap::kv_file(&self.app.name, key);
        self.svc.vfs.remove(&path).await.map_err(fsmap::errno)?;
        self.own_left = None;
        Ok(())
    }

    // ------------------------------------------------------------------ http

    async fn http_request(&mut self, req: AppRequest<'_>) -> Result<AppResponse, Errno> {
        let svc: &'a Service<P> = self.svc;
        let policy = &svc.cfg.policy;
        let scheme_ok = ["http://", "https://"].iter().any(|s| {
            req.url
                .get(..s.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(s))
        });
        if !scheme_ok {
            return Err(Errno::Inval);
        }
        // Token bucket: `http_burst` at once, `http_per_minute` sustained.
        let now = Instant::now();
        let per_token_ms = (60_000 / policy.http_per_minute.max(1) as u64).max(1);
        let gained = now
            .saturating_duration_since(self.http_refilled)
            .as_millis()
            / per_token_ms;
        if gained > 0 {
            let tokens = self.http_tokens as u64 + gained;
            if tokens >= policy.http_burst as u64 {
                self.http_tokens = policy.http_burst;
                self.http_refilled = now;
            } else {
                self.http_tokens = tokens as u32;
                self.http_refilled += Duration::from_millis(gained * per_token_ms);
            }
        }
        if self.http_tokens == 0 {
            if !self.http_warned {
                self.http_warned = true;
                self.app.note(
                    "http: too many requests (a burst of a few, then about one per second): \
                     this one and the next fail with LIMIT until the app slows down",
                );
            }
            return Err(Errno::Limit);
        }
        self.http_tokens -= 1;
        if self.responses.len() >= MAX_OPEN {
            return Err(Errno::Limit);
        }
        let head = HttpRequest {
            method: req.method.as_str(),
            url: req.url,
            headers: req.headers,
            body_len: Some(req.body.len() as u64),
        };
        let mut body = SliceBody(req.body);
        let timeout = Duration::from_millis(req.timeout_ms.max(1) as u64);
        self.app.rested.set(true);
        let resp = match with_timeout(timeout, svc.http.request(&head, &mut body)).await {
            Err(_) => return Err(Errno::Timeout),
            Ok(Err(e)) => return Err(http_errno(e)),
            Ok(Ok(resp)) => resp,
        };
        let id = self.new_id();
        let status = resp.status();
        self.responses.push(OpenResponse {
            id,
            resp,
            timeout_ms: req.timeout_ms.max(1),
        });
        Ok(AppResponse { id, status })
    }

    fn http_header(&mut self, id: u32, name: &str, out: &mut [u8]) -> Result<usize, Errno> {
        let r = self
            .responses
            .iter()
            .find(|r| r.id == id)
            .ok_or(Errno::BadHandle)?;
        let value = r.resp.header(name).ok_or(Errno::NotFound)?;
        Ok(copy_out(value.as_bytes(), out))
    }

    async fn http_read(&mut self, id: u32, buf: &mut [u8]) -> Result<usize, Errno> {
        let r = self
            .responses
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or(Errno::BadHandle)?;
        let timeout = Duration::from_millis(r.timeout_ms as u64);
        match with_timeout(timeout, r.resp.read(buf)).await {
            Err(_) => Err(Errno::Timeout),
            Ok(Err(e)) => Err(http_errno(e)),
            Ok(Ok(n)) => Ok(n.min(buf.len())),
        }
    }

    async fn http_close(&mut self, id: u32) {
        if let Some(i) = self.responses.iter().position(|r| r.id == id) {
            self.responses.swap_remove(i);
        }
    }
}

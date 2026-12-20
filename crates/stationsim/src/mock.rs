//! The mock platform: every trait of [`station::platform`] backed by plain data in a [`World`]
//! that the test script (or the host simulator's control channel) inspects and changes.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;

use embassy_futures::select::select;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};

use crate::fb::FrameBuf;
use station::AppParts;
use station::platform::*;
use station::Cs;

// ------------------------------------------------------------------------------------------
// WiFi

/// A simulated access point.
#[derive(Debug, Clone)]
pub struct Ap {
    /// SSID (empty = hidden network).
    pub ssid: String,
    /// Password; `None` = open network.
    pub password: Option<String>,
    /// Signal strength.
    pub rssi: i8,
    /// Channel.
    pub channel: u8,
    /// Reported security (derived from `password` by [`Ap::new`] / [`Ap::open`]).
    pub auth: WifiAuth,
    /// In range.
    pub visible: bool,
    /// Hands out addresses.
    pub dhcp: bool,
}

impl Ap {
    /// A WPA2 network.
    pub fn new(ssid: &str, password: &str, rssi: i8) -> Self {
        Self {
            ssid: ssid.into(),
            password: Some(password.into()),
            rssi,
            channel: 6,
            auth: WifiAuth::Psk,
            visible: true,
            dhcp: true,
        }
    }

    /// An open network.
    pub fn open(ssid: &str, rssi: i8) -> Self {
        Self {
            password: None,
            auth: WifiAuth::Open,
            ..Self::new(ssid, "", rssi)
        }
    }
}

/// A call the station made on the WiFi trait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WifiCall {
    /// `scan()`.
    Scan,
    /// `connect()`.
    Connect {
        /// SSID.
        ssid: String,
        /// Password as given.
        password: Vec<u8>,
    },
    /// `disconnect()`.
    Disconnect,
}

/// The radio environment.
pub struct WifiWorld {
    /// Every `set_power_save` of the station, in order (`true`: the radio may sleep).
    pub power_save: Vec<bool>,
    /// Access points.
    pub aps: Vec<Ap>,
    /// How long a scan takes.
    pub scan_time: Duration,
    /// How long a successful association + DHCP takes.
    pub connect_time: Duration,
    /// How long until a wrong password is reported.
    pub auth_fail_time: Duration,
    /// How long until "no such network" is reported.
    pub not_found_time: Duration,
    /// How long until a missing DHCP answer is reported.
    pub dhcp_fail_time: Duration,
    /// The next scans fail with a driver error.
    pub scans_fail: u32,
    /// Connection attempts get no answer at all.
    pub connect_silent: bool,
    /// Everything the station asked for, in order.
    pub calls: Vec<WifiCall>,
    status: LinkStatus,
    pending: Vec<(Instant, WifiEvent)>,
}

impl WifiWorld {
    fn new() -> Self {
        Self {
            power_save: Vec::new(),
            aps: Vec::new(),
            scan_time: Duration::from_millis(2400),
            connect_time: Duration::from_millis(1200),
            auth_fail_time: Duration::from_millis(4000),
            not_found_time: Duration::from_millis(3000),
            dhcp_fail_time: Duration::from_secs(15),
            scans_fail: 0,
            connect_silent: false,
            calls: Vec::new(),
            status: LinkStatus::Down,
            pending: Vec::new(),
        }
    }

    /// The link as the station's driver sees it.
    pub fn status(&self) -> &LinkStatus {
        &self.status
    }

    /// The `connect` calls so far, as (ssid, password) pairs.
    pub fn connects(&self) -> Vec<(String, String)> {
        self.calls
            .iter()
            .filter_map(|c| match c {
                WifiCall::Connect { ssid, password } => {
                    Some((ssid.clone(), String::from_utf8_lossy(password).into_owned()))
                }
                _ => None,
            })
            .collect()
    }

    /// Number of scans requested so far.
    pub fn scans(&self) -> usize {
        self.calls.iter().filter(|c| **c == WifiCall::Scan).count()
    }
}

/// The mock WiFi station.
pub struct SimWifi {
    w: Rc<RefCell<WifiWorld>>,
    wake: Rc<Signal<Cs, ()>>,
}

impl Wifi for SimWifi {
    async fn scan(&mut self) -> Result<(), WifiError> {
        let mut w = self.w.borrow_mut();
        w.calls.push(WifiCall::Scan);
        let at = Instant::now() + w.scan_time;
        let result = if w.scans_fail > 0 {
            w.scans_fail -= 1;
            Err(WifiError::Driver(-1))
        } else {
            Ok(w.aps
                .iter()
                .filter(|a| a.visible)
                .enumerate()
                .map(|(i, a)| ScanEntry {
                    ssid: a.ssid.clone(),
                    rssi: a.rssi,
                    auth: a.auth,
                    channel: a.channel,
                    bssid: [2, 0, 0, 0, 0, i as u8],
                })
                .collect())
        };
        w.pending.push((at, WifiEvent::ScanDone(result)));
        self.wake.signal(());
        Ok(())
    }

    async fn connect(&mut self, creds: &Credentials) -> Result<(), WifiError> {
        let mut w = self.w.borrow_mut();
        w.calls.push(WifiCall::Connect {
            ssid: creds.ssid.clone(),
            password: creds.password.clone(),
        });
        if creds.ssid.is_empty() || creds.ssid.len() > 32 || creds.password.len() > 64 {
            return Err(WifiError::InvalidCredentials);
        }
        // a new attempt replaces the link and any attempt in progress
        w.pending
            .retain(|(_, e)| matches!(e, WifiEvent::ScanDone(_)));
        w.status = LinkStatus::Connecting;
        let now = Instant::now();
        if !w.connect_silent {
            let ev = match w.aps.iter().find(|a| a.visible && a.ssid == creds.ssid) {
                None => (
                    now + w.not_found_time,
                    WifiEvent::ConnectFailed(LinkError::NotFound),
                ),
                Some(ap) if ap.password.as_deref().unwrap_or("").as_bytes() != creds.password => (
                    now + w.auth_fail_time,
                    WifiEvent::ConnectFailed(LinkError::AuthFailed),
                ),
                Some(ap) if !ap.dhcp => (
                    now + w.dhcp_fail_time,
                    WifiEvent::ConnectFailed(LinkError::NoAddress),
                ),
                Some(ap) => (
                    now + w.connect_time,
                    WifiEvent::Connected(LinkInfo {
                        ssid: ap.ssid.clone(),
                        ip: [192, 168, 4, 2],
                        rssi: ap.rssi,
                        channel: ap.channel,
                    }),
                ),
            };
            w.pending.push(ev);
        }
        self.wake.signal(());
        Ok(())
    }

    async fn disconnect(&mut self) {
        let mut w = self.w.borrow_mut();
        w.calls.push(WifiCall::Disconnect);
        w.pending
            .retain(|(_, e)| matches!(e, WifiEvent::ScanDone(_)));
        w.status = LinkStatus::Down;
    }

    fn status(&self) -> LinkStatus {
        self.w.borrow().status.clone()
    }

    fn set_power_save(&mut self, on: bool) {
        self.w.borrow_mut().power_save.push(on);
    }

    async fn next_event(&mut self) -> WifiEvent {
        loop {
            let next = {
                let mut w = self.w.borrow_mut();
                let now = Instant::now();
                let first = (0..w.pending.len()).min_by_key(|&i| w.pending[i].0);
                match first {
                    Some(i) if w.pending[i].0 <= now => {
                        let (_, ev) = w.pending.remove(i);
                        match &ev {
                            WifiEvent::Connected(info) => w.status = LinkStatus::Up(info.clone()),
                            WifiEvent::ConnectFailed(_) | WifiEvent::Disconnected(_) => {
                                w.status = LinkStatus::Down
                            }
                            WifiEvent::ScanDone(_) => {}
                        }
                        return ev;
                    }
                    Some(i) => Some(w.pending[i].0),
                    None => None,
                }
            };
            match next {
                Some(at) => {
                    select(Timer::at(at), self.wake.wait()).await;
                }
                None => self.wake.wait().await,
            }
        }
    }
}

// ------------------------------------------------------------------------------------------
// Microphone

/// What the microphone hears.
pub struct MicWorld {
    /// Samples waiting to be "heard", at [`MicWorld::queue_rate`]. A capture at that rate
    /// gets them one by one; a capture at another rate hears the same sound, resampled.
    pub queue: VecDeque<i16>,
    /// Sample rate of what is in `queue` (16 kHz unless [`World::mic_play_at`] was given
    /// another one).
    pub queue_rate: u32,
    /// Peak amplitude of the background noise delivered when the queue is empty.
    pub noise: i16,
    /// How many times the microphone was opened.
    pub opens: u32,
    /// A capture is running.
    pub active: bool,
    /// Rate of the running (or last) capture.
    pub rate: u32,
    /// Fail the next `open` with this error.
    pub fail_open: Option<AudioError>,
    /// Samples delivered so far.
    pub delivered: u64,
    /// `delivered` when the running (or last) capture was opened.
    pub delivered_at_open: u64,
    /// Everything delivered since this was set to `Some` (for comparisons sample by sample).
    pub heard: Option<Vec<i16>>,
    /// The speaker's sound comes back through the room (full-duplex presets); `None`: the
    /// microphone never hears the speaker (half-duplex boards: they never run together).
    pub echo: Option<EchoPath>,
    /// The capture can hand out the speaker's signal with it (`MicStream::read_with_ref`).
    pub echo_ref: bool,
    /// What the speaker sounds, at `air_rate`; `air[0]` sounds at `air_at`.
    air: VecDeque<i16>,
    air_rate: u32,
    air_at: Instant,
}

/// How the speaker's sound reaches the microphone: later, quieter and duller.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EchoPath {
    /// Level at the microphone relative to what the speaker was given, dB.
    pub gain_db: f32,
    /// Acoustic delay, milliseconds.
    pub delay_ms: u32,
}

impl Default for EchoPath {
    /// A small speaker a few centimetres from the microphone.
    fn default() -> Self {
        Self {
            gain_db: -6.0,
            delay_ms: 5,
        }
    }
}

impl MicWorld {
    /// Index into `air` of the moment `at` (negative: before it begins).
    fn air_index(&self, at: Instant) -> i64 {
        let us = at.as_micros() as i64 - self.air_at.as_micros() as i64;
        (us * self.air_rate as i64).div_euclid(1_000_000)
    }

    /// The speaker sounds `pcm` (at `rate`) from `start` on.
    fn sound(&mut self, pcm: &[i16], rate: u32, start: Instant) {
        if self.echo.is_none() || pcm.is_empty() {
            return;
        }
        let to = if self.active { self.rate } else { 16_000 };
        if self.air.is_empty() || self.air_rate != to {
            self.air.clear();
            self.air_rate = to;
            self.air_at = start;
        }
        // (a gap in the playback is silence in the air)
        let gap = self.air_index(start) - self.air.len() as i64;
        self.air.extend(std::iter::repeat_n(0, gap.max(0) as usize));
        self.air.extend(at_rate(pcm, rate, to));
    }

    /// The speaker stopped at `at`: nothing it was given for later sounds.
    fn silence_from(&mut self, at: Instant) {
        let keep = self.air_index(at).clamp(0, self.air.len() as i64) as usize;
        self.air.truncate(keep);
    }
}

/// Something the audio drivers were asked to do. [`World::audio_log`] has both devices in one
/// list, in order: "the microphone and the speaker were never open together" can be read off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioEvent {
    /// A capture was opened at this sample rate.
    MicOpen(u32),
    /// The capture was closed.
    MicClose,
    /// The microphone was asked for while the lock refused it (the speaker was busy on a
    /// half-duplex board, or a capture was already running).
    MicRefused,
    /// A playback was opened at this sample rate.
    SpeakerOpen(u32),
    /// The playback was closed.
    SpeakerClose,
    /// The speaker was asked for while the lock refused it.
    SpeakerRefused,
}

/// The mock microphone.
pub struct SimMic {
    w: Rc<RefCell<MicWorld>>,
    lock: Rc<DuplexLock>,
    log: Rc<RefCell<Vec<AudioEvent>>>,
}

/// A running mock capture.
pub struct SimMicStream<'a> {
    w: &'a RefCell<MicWorld>,
    log: &'a RefCell<Vec<AudioEvent>>,
    _lease: DuplexLease<'a>,
    rate: u32,
    next: Instant,
    seed: u32,
    /// Resampling (capture rate ≠ queue rate): the two queue samples around the read
    /// position, and the position between them in units of 1 / capture rate.
    around: (i16, i16),
    between: u32,
    /// The echo path: the speaker's signal of the last `delay` samples, and the low-pass's
    /// state.
    delayed: VecDeque<i16>,
    dull: f32,
}

/// The sound of `pcm` at another sample rate (linear interpolation: a mock, not a codec).
fn at_rate(pcm: &[i16], from: u32, to: u32) -> Vec<i16> {
    if from == to || pcm.is_empty() {
        return pcm.to_vec();
    }
    let n = (pcm.len() as u64 * to as u64 / from as u64) as usize;
    (0..n)
        .map(|k| {
            let pos = k as u64 * from as u64;
            let (i, frac) = ((pos / to as u64) as usize, (pos % to as u64) as i64);
            let a = pcm[i.min(pcm.len() - 1)] as i64;
            let b = pcm[(i + 1).min(pcm.len() - 1)] as i64;
            (a + (b - a) * frac / to as i64) as i16
        })
        .collect()
}

impl AudioIn for SimMic {
    type Stream<'a> = SimMicStream<'a>;

    async fn open(&mut self, rate_hz: u32) -> Result<SimMicStream<'_>, AudioError> {
        if let Some(e) = self.w.borrow_mut().fail_open.take() {
            return Err(e);
        }
        let lease = self.lock.acquire(AudioDir::In).inspect_err(|_| {
            self.log.borrow_mut().push(AudioEvent::MicRefused);
        })?;
        let mut w = self.w.borrow_mut();
        w.opens += 1;
        w.active = true;
        w.rate = rate_hz;
        w.delivered_at_open = w.delivered;
        self.log.borrow_mut().push(AudioEvent::MicOpen(rate_hz));
        Ok(SimMicStream {
            w: &self.w,
            log: &self.log,
            _lease: lease,
            rate: rate_hz,
            next: Instant::now(),
            seed: 0x1234_5678,
            around: (0, 0),
            between: 0,
            delayed: VecDeque::new(),
            dull: 0.0,
        })
    }
}

impl MicStream for SimMicStream<'_> {
    async fn read(&mut self, buf: &mut [i16]) -> Result<usize, AudioError> {
        self.capture(buf, None).await
    }

    async fn read_with_ref(
        &mut self,
        mic: &mut [i16],
        spk: &mut [i16],
    ) -> Result<usize, AudioError> {
        if !self.w.borrow().echo_ref {
            return Err(AudioError::Absent);
        }
        let n = mic.len().min(spk.len());
        self.capture(&mut mic[..n], Some(&mut spk[..n])).await
    }
}

impl SimMicStream<'_> {
    /// Up to 20 ms of what the microphone hears; `reference`: also what the speaker sounded
    /// at each of those samples.
    async fn capture(
        &mut self,
        buf: &mut [i16],
        mut reference: Option<&mut [i16]>,
    ) -> Result<usize, AudioError> {
        let n = buf.len().min(self.rate as usize / 50).max(1);
        let now = Instant::now();
        if self.next + Duration::from_millis(500) < now {
            self.next = now; // the reader fell behind: an overrun on hardware
        }
        self.next += Duration::from_micros(n as u64 * 1_000_000 / self.rate as u64);
        Timer::at(self.next).await;
        let mut w = self.w.borrow_mut();
        let seed = &mut self.seed;
        let mut heard = |w: &mut MicWorld| match w.queue.pop_front() {
            Some(v) => v,
            None if w.noise > 0 => {
                *seed ^= *seed << 13;
                *seed ^= *seed >> 17;
                *seed ^= *seed << 5;
                (*seed % (2 * w.noise as u32 + 1)) as i16 - w.noise
            }
            None => 0,
        };
        let queue_rate = w.queue_rate;
        for s in buf[..n].iter_mut() {
            if queue_rate == self.rate || queue_rate == 0 {
                *s = heard(&mut w);
                continue;
            }
            // one capture sample is `queue_rate / rate` queue samples further on
            self.between += queue_rate;
            while self.between >= self.rate {
                self.between -= self.rate;
                self.around = (self.around.1, heard(&mut w));
            }
            let (a, b) = (self.around.0 as i64, self.around.1 as i64);
            *s = (a + (b - a) * self.between as i64 / self.rate as i64) as i16;
        }
        // the speaker's sound in the room: these samples were heard from `next - n` on
        if let Some(echo) = w.echo {
            if w.air_rate != self.rate {
                w.air.clear();
            }
            let begin = self.next - Duration::from_micros(n as u64 * 1_000_000 / self.rate as u64);
            let first = w.air_index(begin);
            let delay = (echo.delay_ms * self.rate / 1000) as usize;
            let gain = 10f32.powf(echo.gain_db / 20.0);
            for (i, s) in buf[..n].iter_mut().enumerate() {
                let k = first + i as i64;
                let now = if k >= 0 {
                    w.air.get(k as usize).copied().unwrap_or(0)
                } else {
                    0
                };
                if let Some(r) = reference.as_deref_mut() {
                    r[i] = now;
                }
                self.delayed.push_back(now);
                let late = if self.delayed.len() > delay {
                    self.delayed.pop_front().unwrap_or(0)
                } else {
                    0
                };
                self.dull += (late as f32 - self.dull) * 0.6;
                *s = (*s as f32 + self.dull * gain).clamp(-32768.0, 32767.0) as i16;
            }
            // (what has sounded is gone)
            let gone = (first + n as i64).clamp(0, w.air.len() as i64) as usize;
            w.air.drain(..gone);
            let rate = w.air_rate as u64;
            w.air_at += Duration::from_micros(gone as u64 * 1_000_000 / rate.max(1));
        } else if let Some(r) = reference {
            r[..n].fill(0);
        }
        w.delivered += n as u64;
        if let Some(heard) = w.heard.as_mut() {
            heard.extend_from_slice(&buf[..n]);
        }
        Ok(n)
    }
}

impl Drop for SimMicStream<'_> {
    fn drop(&mut self) {
        self.w.borrow_mut().active = false;
        self.log.borrow_mut().push(AudioEvent::MicClose);
    }
}

// ------------------------------------------------------------------------------------------
// Speaker

/// What the speaker played.
#[derive(Default)]
pub struct SpeakerWorld {
    /// Every stream so far: (sample rate, volume 0..=100, samples).
    pub played: Vec<(u32, u8, Vec<i16>)>,
    /// A playback is running.
    pub active: bool,
    /// Volume set last.
    pub volume: u8,
    /// Was the microphone running when a playback was opened (must never be true on a
    /// half-duplex board; the lock refuses, this records an implementation that forgot it).
    pub overlapped_mic: bool,
}

/// The mock speaker.
pub struct SimSpeaker {
    w: Rc<RefCell<SpeakerWorld>>,
    mic: Rc<RefCell<MicWorld>>,
    lock: Rc<DuplexLock>,
    full_duplex: bool,
    log: Rc<RefCell<Vec<AudioEvent>>>,
}

/// A running mock playback.
pub struct SimSpeakerStream<'a> {
    w: &'a RefCell<SpeakerWorld>,
    mic: &'a RefCell<MicWorld>,
    log: &'a RefCell<Vec<AudioEvent>>,
    _lease: DuplexLease<'a>,
    rate: u32,
    end: Instant,
}

impl AudioOut for SimSpeaker {
    type Stream<'a> = SimSpeakerStream<'a>;

    async fn open(&mut self, rate_hz: u32) -> Result<SimSpeakerStream<'_>, AudioError> {
        let lease = self.lock.acquire(AudioDir::Out).inspect_err(|_| {
            self.log.borrow_mut().push(AudioEvent::SpeakerRefused);
        })?;
        let mut w = self.w.borrow_mut();
        if self.mic.borrow().active && !self.full_duplex {
            w.overlapped_mic = true;
        }
        w.active = true;
        let volume = w.volume;
        w.played.push((rate_hz, volume, Vec::new()));
        self.log.borrow_mut().push(AudioEvent::SpeakerOpen(rate_hz));
        Ok(SimSpeakerStream {
            w: &self.w,
            mic: &self.mic,
            log: &self.log,
            _lease: lease,
            rate: rate_hz,
            end: Instant::now(),
        })
    }

    fn set_volume(&mut self, percent: u8) {
        self.w.borrow_mut().volume = percent;
    }
}

impl SpeakerStream for SimSpeakerStream<'_> {
    async fn write(&mut self, pcm: &[i16]) -> Result<(), AudioError> {
        self.w
            .borrow_mut()
            .played
            .last_mut()
            .unwrap()
            .2
            .extend_from_slice(pcm);
        let now = Instant::now();
        self.mic
            .borrow_mut()
            .sound(pcm, self.rate, self.end.max(now));
        self.end = self.end.max(now)
            + Duration::from_micros(pcm.len() as u64 * 1_000_000 / self.rate as u64);
        // a device buffer of 100 ms: writing blocks when it is full
        if self.end > now + Duration::from_millis(100) {
            Timer::at(self.end - Duration::from_millis(100)).await;
        }
        Ok(())
    }

    async fn drain(&mut self) -> Result<(), AudioError> {
        Timer::at(self.end).await;
        Ok(())
    }
}

impl Drop for SimSpeakerStream<'_> {
    fn drop(&mut self) {
        self.mic.borrow_mut().silence_from(Instant::now());
        self.w.borrow_mut().active = false;
        self.log.borrow_mut().push(AudioEvent::SpeakerClose);
    }
}

// ------------------------------------------------------------------------------------------
// KV store

/// The mock settings store: a map, optionally mirrored to a directory (one file per key).
pub struct KvWorld {
    /// The stored values.
    pub map: BTreeMap<String, Vec<u8>>,
    /// Number of `set` / `remove` calls.
    pub writes: u32,
    /// Fail writes with [`KvError::Storage`].
    pub fail_writes: bool,
    dir: Option<PathBuf>,
}

/// The mock KV store.
pub struct SimKv(Rc<RefCell<KvWorld>>);

fn kv_file(dir: &std::path::Path, key: &str) -> PathBuf {
    let safe: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    dir.join(format!("{safe}.bin"))
}

impl KvStore for SimKv {
    async fn get(&mut self, key: &str, buf: &mut [u8]) -> Result<Option<usize>, KvError> {
        let w = self.0.borrow();
        match w.map.get(key) {
            None => Ok(None),
            Some(v) if v.len() > buf.len() => Err(KvError::BufferTooSmall),
            Some(v) => {
                buf[..v.len()].copy_from_slice(v);
                Ok(Some(v.len()))
            }
        }
    }

    async fn set(&mut self, key: &str, value: &[u8]) -> Result<(), KvError> {
        let mut w = self.0.borrow_mut();
        w.writes += 1;
        if w.fail_writes {
            return Err(KvError::Storage);
        }
        if key.len() > KV_MAX_KEY || value.len() > KV_MAX_VALUE {
            return Err(KvError::TooLarge);
        }
        if let Some(dir) = &w.dir {
            // atomic on the host too: write aside, then rename
            let path = kv_file(dir, key);
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, value).map_err(|_| KvError::Storage)?;
            std::fs::rename(&tmp, &path).map_err(|_| KvError::Storage)?;
        }
        w.map.insert(key.into(), value.to_vec());
        Ok(())
    }

    async fn remove(&mut self, key: &str) -> Result<(), KvError> {
        let mut w = self.0.borrow_mut();
        w.writes += 1;
        if w.fail_writes {
            return Err(KvError::Storage);
        }
        if let Some(dir) = &w.dir {
            let _ = std::fs::remove_file(kv_file(dir, key));
        }
        w.map.remove(key);
        Ok(())
    }
}

// ------------------------------------------------------------------------------------------
// Clock, RNG, power, system

/// The mock wall clock.
pub struct SimClock(Rc<Cell<Option<(u64, Instant)>>>);

impl Clock for SimClock {
    fn now_unix(&self) -> Option<u64> {
        self.0.get().map(|(unix, at)| unix + at.elapsed().as_secs())
    }
    async fn set_unix(&mut self, unix_s: u64) {
        self.0.set(Some((unix_s, Instant::now())));
    }
}

/// A deterministic RNG (xorshift64*). Tests only: not a source of secrets.
pub struct SimRng(pub u64);

impl Rng for SimRng {
    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            *b = (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
        }
    }
}

/// What the power controller was told and what it reports.
#[derive(Debug, Clone, Default)]
pub struct PowerWorld {
    /// Last backlight value set.
    pub backlight: Option<u8>,
    /// Every backlight value set, in order.
    pub backlight_history: Vec<u8>,
    /// Vibration motor state.
    pub vibration: bool,
    /// How many times the motor was switched on.
    pub buzzes: u32,
    /// Battery state reported.
    pub battery: Option<Battery>,
    /// Number of reboots requested.
    pub reboots: u32,
}

/// The mock power controller.
pub struct SimPower(Rc<RefCell<PowerWorld>>);

impl Power for SimPower {
    async fn set_backlight(&mut self, percent: u8) {
        let mut w = self.0.borrow_mut();
        w.backlight = Some(percent);
        w.backlight_history.push(percent);
    }
    async fn set_vibration(&mut self, on: bool) {
        let mut w = self.0.borrow_mut();
        if on && !w.vibration {
            w.buzzes += 1;
        }
        w.vibration = on;
    }
    async fn battery(&mut self) -> Option<Battery> {
        self.0.borrow().battery
    }
    async fn reboot(&mut self) {
        self.0.borrow_mut().reboots += 1;
    }
}

/// The mock system information.
pub struct SimSys(Rc<Cell<MemInfo>>);

impl SysInfo for SimSys {
    fn mem(&self) -> MemInfo {
        self.0.get()
    }
    fn version(&self) -> &str {
        "0.1.0-sim"
    }
}

// ------------------------------------------------------------------------------------------
// Network

/// The mock internet: one HTTP server that knows the time.
pub struct NetWorld {
    /// Connections succeed.
    pub online: bool,
    /// Unix time "out there" at simulated time zero; `None` = responses carry no `Date`.
    pub unix_at_zero: Option<u64>,
    /// Time a connection takes.
    pub latency: Duration,
    /// Every request head received, with the endpoint it went to.
    pub requests: Vec<(String, u16, String)>,
    /// Files this internet serves to a `GET` (with `Range`), by `host:port/path`: an update
    /// source in virtual time. Everything else is answered with 204 and the date.
    pub files: BTreeMap<String, Vec<u8>>,
}

/// The mock connector.
pub struct SimNet(Rc<RefCell<NetWorld>>);

/// A mock connection.
pub struct SimConn {
    w: Rc<RefCell<NetWorld>>,
    host: String,
    port: u16,
    request: Vec<u8>,
    response: Option<Vec<u8>>,
    pos: usize,
}

impl embedded_io_async::ErrorType for SimConn {
    type Error = NetError;
}

impl embedded_io_async::Write for SimConn {
    async fn write(&mut self, buf: &[u8]) -> Result<usize, NetError> {
        self.request.extend_from_slice(buf);
        Ok(buf.len())
    }
    async fn flush(&mut self) -> Result<(), NetError> {
        Ok(())
    }
}

impl embedded_io_async::Read for SimConn {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        if self.response.is_none() {
            let mut w = self.w.borrow_mut();
            let head = String::from_utf8_lossy(&self.request).into_owned();
            let file = head
                .strip_prefix("GET ")
                .and_then(|rest| rest.split_ascii_whitespace().next())
                .and_then(|path| w.files.get(&format!("{}:{}{path}", self.host, self.port)))
                .cloned();
            w.requests
                .push((self.host.clone(), self.port, head.clone()));
            let mut body = Vec::new();
            let mut r = match file {
                Some(data) => {
                    // "Range: bytes=N-"
                    let from = head
                        .lines()
                        .find_map(|l| l.strip_prefix("Range: bytes="))
                        .and_then(|r| r.trim_end_matches('-').parse::<usize>().ok())
                        .unwrap_or(0)
                        .min(data.len());
                    body.extend_from_slice(&data[from..]);
                    let mut r = if from > 0 {
                        format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {from}-{}/{}\r\n",
                            data.len().saturating_sub(1),
                            data.len()
                        )
                    } else {
                        String::from("HTTP/1.1 200 OK\r\n")
                    };
                    r.push_str(&format!("Content-Length: {}\r\n", body.len()));
                    r
                }
                None => String::from("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n"),
            };
            if let Some(base) = w.unix_at_zero {
                let unix = base + Instant::now().as_secs();
                r.push_str(&format!("Date: {}\r\n", http_date(unix)));
            }
            r.push_str("Connection: close\r\n\r\n");
            let mut r = r.into_bytes();
            r.extend_from_slice(&body);
            self.response = Some(r);
        }
        let resp = self.response.as_ref().unwrap();
        // deliver in small pieces to exercise the reader (a file in segments)
        let piece = if resp.len() > 4096 { 1460 } else { 40 };
        let n = buf.len().min(resp.len() - self.pos).min(piece);
        buf[..n].copy_from_slice(&resp[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl grokvoice::RxOffload for SimConn {}

impl Connection for SimConn {
    async fn close(&mut self) {}
}

impl Net for SimNet {
    type Conn = SimConn;

    async fn connect(&self, to: &Endpoint<'_>) -> Result<SimConn, NetError> {
        let (online, latency) = {
            let w = self.0.borrow();
            (w.online, w.latency)
        };
        Timer::after(latency).await;
        if !online {
            return Err(NetError::Connect);
        }
        Ok(SimConn {
            w: self.0.clone(),
            host: to.host.into(),
            port: to.port,
            request: Vec::new(),
            response: None,
            pos: 0,
        })
    }
}

/// Format Unix seconds as an IMF-fixdate.
pub fn http_date(unix: u64) -> String {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let c = station::time::civil_from_unix(unix, 0);
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        DAYS[c.weekday as usize],
        c.day,
        MONTHS[c.month as usize - 1],
        c.year,
        c.hour,
        c.minute,
        c.second
    )
}

// ------------------------------------------------------------------------------------------
// Display and input

/// What is on the simulated glass.
pub struct DisplayWorld {
    /// The picture as flushed (not the framebuffer: a missing flush shows here).
    pub glass: FrameBuf,
    /// Number of `flush` calls with at least one rectangle.
    pub flushes: u32,
    /// Total pixels flushed.
    pub flushed_px: u64,
    /// The rectangles of the last flush.
    pub last: Vec<Rect>,
    /// How long one flush takes (an e-paper partial refresh: 300 ms).
    pub flush_time: Duration,
}

/// The mock display.
pub struct SimDisplay {
    frame: FrameBuf,
    w: Rc<RefCell<DisplayWorld>>,
}

impl Display for SimDisplay {
    type Frame = FrameBuf;

    fn frame(&mut self) -> &mut FrameBuf {
        &mut self.frame
    }

    async fn flush(&mut self, dirty: &[Rect]) {
        if dirty.is_empty() {
            return;
        }
        let wait = self.w.borrow().flush_time;
        if wait > Duration::from_ticks(0) {
            Timer::after(wait).await;
        }
        let mut w = self.w.borrow_mut();
        w.flushes += 1;
        w.last = dirty.to_vec();
        for r in dirty {
            w.flushed_px += r.area() as u64;
            w.glass.copy_rect(&self.frame, *r);
        }
    }
}

/// The mock input device: events come from [`World::input`].
pub struct SimInput(Rc<Channel<Cs, (InputEvent, Instant), 64>>);

impl Input for SimInput {
    async fn next(&mut self) -> (InputEvent, Instant) {
        self.0.receive().await
    }
}

// ------------------------------------------------------------------------------------------
// Data partition, screen access, synthetic input

/// The mock data partition: NOR flash in RAM that survives a restart of the station.
pub struct SimFlash(Rc<RefCell<vfs::RamNor>>);

impl BlockDevice for SimFlash {
    fn block_size(&self) -> u32 {
        self.0.borrow().block_size()
    }
    fn block_count(&self) -> u32 {
        self.0.borrow().block_count()
    }
    fn read(&mut self, block: u32, offset: u32, buf: &mut [u8]) -> Result<(), BlockError> {
        self.0.borrow_mut().read(block, offset, buf)
    }
    fn write(&mut self, block: u32, offset: u32, data: &[u8]) -> Result<(), BlockError> {
        self.0.borrow_mut().write(block, offset, data)
    }
    fn erase(&mut self, block: u32) -> Result<(), BlockError> {
        self.0.borrow_mut().erase(block)
    }
}

/// The glass as the shell sees it; `freeze` takes a copy.
pub struct SimScreen {
    w: Rc<RefCell<DisplayWorld>>,
    frozen: RefCell<(u32, Option<FrameBuf>)>,
}

impl Screen for SimScreen {
    fn freeze(&self) {
        let mut f = self.frozen.borrow_mut();
        if f.0 == 0 {
            f.1 = Some(self.w.borrow().glass.clone());
        }
        f.0 += 1;
    }
    fn thaw(&self) {
        let mut f = self.frozen.borrow_mut();
        f.0 = f.0.saturating_sub(1);
        if f.0 == 0 {
            f.1 = None;
        }
    }
    fn read(&self, x: u16, y: u16, out: &mut [u16]) {
        let f = self.frozen.borrow();
        let w = self.w.borrow();
        let fb = f.1.as_ref().unwrap_or(&w.glass);
        let at = y as usize * fb.w + x as usize;
        out.copy_from_slice(&fb.px[at..at + out.len()]);
    }
}

/// Synthetic input into the same queue the script's taps use.
pub struct SimInject(Rc<Channel<Cs, (InputEvent, Instant), 64>>);

impl Injector for SimInject {
    async fn inject(&self, event: InputEvent) {
        self.0.send((event, Instant::now())).await
    }
}

/// The mock platform as a type bundle; `N` is the connector (mock or real sockets).
pub struct SimPlatform<N>(core::marker::PhantomData<N>);

impl<N: Net + 'static> Platform for SimPlatform<N> {
    type Wifi = SimWifi;
    type Kv = SimKv;
    type Clock = SimClock;
    type Rng = SimRng;
    type Power = SimPower;
    type Net = N;
    type Sys = SimSys;
    type Flash = SimFlash;
    type Screen = SimScreen;
    type Inject = SimInject;
    type UpdateFlash = crate::SimUpdateFlash;
    type PageBuf = Box<fwupdate::PageBuf>;
    type Frontend = crate::SimFrontend;
}

// ------------------------------------------------------------------------------------------
// The world

/// Everything outside the station, shared between the mock platform and the script.
#[derive(Clone)]
pub struct World {
    /// The board being simulated.
    pub caps: BoardCaps,
    /// Radio environment.
    pub wifi: Rc<RefCell<WifiWorld>>,
    wifi_wake: Rc<Signal<Cs, ()>>,
    /// Microphone.
    pub mic: Rc<RefCell<MicWorld>>,
    /// Speaker.
    pub speaker: Rc<RefCell<SpeakerWorld>>,
    /// Every open, close and refusal of the two audio devices, in order.
    pub audio_log: Rc<RefCell<Vec<AudioEvent>>>,
    /// Settings store.
    pub kv: Rc<RefCell<KvWorld>>,
    /// Power controller.
    pub power: Rc<RefCell<PowerWorld>>,
    /// Wall clock of the device: (unix, set at).
    pub clock: Rc<Cell<Option<(u64, Instant)>>>,
    /// The internet.
    pub net: Rc<RefCell<NetWorld>>,
    /// The glass.
    pub display: Rc<RefCell<DisplayWorld>>,
    /// Input events to deliver.
    pub input: Rc<Channel<Cs, (InputEvent, Instant), 64>>,
    /// Heap numbers reported.
    pub mem: Rc<Cell<MemInfo>>,
    /// The data partition (8 MiB of 4 KiB blocks).
    pub flash: Rc<RefCell<vfs::RamNor>>,
    /// The firmware's flash chip, for the self-update (`None` until [`World::fw_install`]:
    /// the station then cannot update itself).
    pub fw: Rc<RefCell<Option<crate::FwWorld>>>,
    audio_lock: Rc<DuplexLock>,
}

impl World {
    /// A fresh world for a board: no access points, empty store, clock unset, internet up and
    /// knowing the time (2026-12-09 12:00:00 UTC at simulated time zero).
    pub fn new(caps: BoardCaps) -> Self {
        let (w, h) = (caps.screen.width as usize, caps.screen.height as usize);
        Self {
            caps,
            wifi: Rc::new(RefCell::new(WifiWorld::new())),
            wifi_wake: Rc::new(Signal::new()),
            mic: Rc::new(RefCell::new(MicWorld {
                queue: VecDeque::new(),
                queue_rate: 16_000,
                noise: 40,
                opens: 0,
                active: false,
                rate: 0,
                fail_open: None,
                delivered: 0,
                delivered_at_open: 0,
                heard: None,
                echo: caps.audio.full_duplex.then(EchoPath::default),
                echo_ref: caps.audio.echo_ref,
                air: VecDeque::new(),
                air_rate: 16_000,
                air_at: Instant::from_ticks(0),
            })),
            speaker: Rc::new(RefCell::new(SpeakerWorld::default())),
            audio_log: Rc::new(RefCell::new(Vec::new())),
            kv: Rc::new(RefCell::new(KvWorld {
                map: BTreeMap::new(),
                writes: 0,
                fail_writes: false,
                dir: None,
            })),
            power: Rc::new(RefCell::new(PowerWorld {
                battery: caps.battery.then_some(Battery {
                    percent: 80,
                    charging: true,
                    millivolts: 4056,
                }),
                ..Default::default()
            })),
            clock: Rc::new(Cell::new(None)),
            net: Rc::new(RefCell::new(NetWorld {
                online: true,
                unix_at_zero: Some(1_796_817_600),
                latency: Duration::from_millis(30),
                requests: Vec::new(),
                files: BTreeMap::new(),
            })),
            display: Rc::new(RefCell::new(DisplayWorld {
                glass: FrameBuf::new(w, h),
                flushes: 0,
                flushed_px: 0,
                last: Vec::new(),
                flush_time: match caps.screen.refresh {
                    RefreshClass::Fast => Duration::from_ticks(0),
                    RefreshClass::Slow => Duration::from_millis(300),
                },
            })),
            input: Rc::new(Channel::new()),
            mem: Rc::new(Cell::new(MemInfo {
                internal_free: 100 * 1024,
                internal_min_free: 90 * 1024,
                psram_free: 3800 * 1024,
                psram_min_free: 3700 * 1024,
                psram_total: 0,
            })),
            flash: Rc::new(RefCell::new(vfs::RamNor::new(4096, 2048))),
            fw: Rc::new(RefCell::new(None)),
            audio_lock: Rc::new(DuplexLock::new(caps.audio.full_duplex)),
        }
    }

    /// Mirror the settings store to a directory, loading what is there.
    pub fn kv_dir(&self, dir: PathBuf) -> std::io::Result<()> {
        std::fs::create_dir_all(&dir)?;
        let mut w = self.kv.borrow_mut();
        for e in std::fs::read_dir(&dir)? {
            let p = e?.path();
            if p.extension().and_then(|x| x.to_str()) == Some("bin") {
                if let Some(key) = p.file_stem().and_then(|x| x.to_str()) {
                    w.map.insert(key.into(), std::fs::read(&p)?);
                }
            }
        }
        w.dir = Some(dir);
        Ok(())
    }

    /// A display onto this world's glass (a fresh framebuffer, as after a reset).
    pub fn display(&self) -> SimDisplay {
        let (w, h) = (
            self.caps.screen.width as usize,
            self.caps.screen.height as usize,
        );
        SimDisplay {
            frame: FrameBuf::new(w, h),
            w: self.display.clone(),
        }
    }

    /// The input device.
    pub fn input_dev(&self) -> SimInput {
        SimInput(self.input.clone())
    }

    /// The microphone.
    pub fn mic_dev(&self) -> SimMic {
        SimMic {
            w: self.mic.clone(),
            lock: self.audio_lock.clone(),
            log: self.audio_log.clone(),
        }
    }

    /// The speaker (`None` on a board without one).
    pub fn speaker_dev(&self) -> Option<SimSpeaker> {
        self.caps.audio.speaker.then(|| SimSpeaker {
            w: self.speaker.clone(),
            mic: self.mic.clone(),
            lock: self.audio_lock.clone(),
            full_duplex: self.caps.audio.full_duplex,
            log: self.audio_log.clone(),
        })
    }

    /// The WiFi station.
    pub fn wifi_dev(&self) -> SimWifi {
        SimWifi {
            w: self.wifi.clone(),
            wake: self.wifi_wake.clone(),
        }
    }

    /// The settings store.
    pub fn kv_dev(&self) -> SimKv {
        SimKv(self.kv.clone())
    }

    /// The wall clock.
    pub fn clock_dev(&self) -> SimClock {
        SimClock(self.clock.clone())
    }

    /// The power controller.
    pub fn power_dev(&self) -> SimPower {
        SimPower(self.power.clone())
    }

    /// The system information.
    pub fn sys_dev(&self) -> SimSys {
        SimSys(self.mem.clone())
    }

    /// The mock connector.
    pub fn net_dev(&self) -> SimNet {
        SimNet(self.net.clone())
    }

    /// All parts with the mock connector and a seeded RNG.
    pub fn parts(&self) -> AppParts<SimPlatform<SimNet>> {
        self.parts_with(self.net_dev(), SimRng(0x9E37_79B9_7F4A_7C15))
    }

    /// All parts with a given connector and RNG.
    pub fn parts_with<N: Net + 'static>(&self, net: N, rng: SimRng) -> AppParts<SimPlatform<N>> {
        AppParts {
            wifi: self.wifi_dev(),
            kv: self.kv_dev(),
            clock: self.clock_dev(),
            rng,
            power: self.power_dev(),
            net,
            sys: self.sys_dev(),
            flash: SimFlash(self.flash.clone()),
            screen: SimScreen {
                w: self.display.clone(),
                frozen: RefCell::new((0, None)),
            },
            inject: SimInject(self.input.clone()),
            update: self.fw_parts(),
        }
    }

    /// Add an access point.
    pub fn add_ap(&self, ap: Ap) {
        self.wifi.borrow_mut().aps.push(ap);
    }

    /// Put an access point in or out of range. Going out of range drops a link to it.
    pub fn set_ap_visible(&self, ssid: &str, visible: bool) {
        let mut w = self.wifi.borrow_mut();
        for ap in w.aps.iter_mut().filter(|a| a.ssid == ssid) {
            ap.visible = visible;
        }
        let linked = matches!(&w.status, LinkStatus::Up(i) if i.ssid == ssid);
        if !visible && linked {
            w.pending
                .push((Instant::now(), WifiEvent::Disconnected(LinkError::Lost)));
            self.wifi_wake.signal(());
        }
    }

    /// Queue a sound for the microphone: samples at the queue's rate
    /// ([`MicWorld::queue_rate`], 16 kHz unless changed). Whatever rate the capture runs at,
    /// the sound is heard at its own speed.
    pub fn mic_play(&self, pcm: &[i16]) {
        self.mic.borrow_mut().queue.extend(pcm.iter().copied());
    }

    /// Queue a sound that was sampled at `rate`. An empty queue takes that rate; otherwise
    /// the sound is converted to the rate of what already waits.
    pub fn mic_play_at(&self, pcm: &[i16], rate: u32) {
        let mut mic = self.mic.borrow_mut();
        if mic.queue.is_empty() {
            mic.queue_rate = rate;
        }
        let pcm = at_rate(pcm, rate, mic.queue_rate);
        mic.queue.extend(pcm);
    }

    /// Unix time of the device's wall clock, if set.
    pub fn device_unix(&self) -> Option<u64> {
        self.clock
            .get()
            .map(|(unix, at)| unix + at.elapsed().as_secs())
    }

    /// A copy of the glass.
    pub fn glass(&self) -> FrameBuf {
        self.display.borrow().glass.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{run, TimeMode};

    /// Positive-going zero crossings: the frequency of a tone, per second of `pcm`.
    fn crossings(pcm: &[i16]) -> usize {
        pcm.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count()
    }

    #[test]
    fn on_a_full_duplex_board_the_microphone_hears_the_speaker_and_gets_its_signal() {
        let world = World::new(crate::boards::EPAPER_1IN54_V2);
        world.mic.borrow_mut().noise = 0;
        // a 1 kHz tone at 24 kHz, 0.5 s
        let tone: Vec<i16> = (0..12_000)
            .map(|i| {
                (8000.0 * (core::f32::consts::TAU * 1000.0 * i as f32 / 24_000.0).sin()) as i16
            })
            .collect();
        let (mic, reference) = run(TimeMode::Virtual, async {
            let (mut mic, mut speaker) = (world.mic_dev(), world.speaker_dev().unwrap());
            let mut input = mic.open(16_000).await.unwrap();
            let mut output = speaker.open(24_000).await.unwrap();
            let play = async {
                for chunk in tone.chunks(480) {
                    output.write(chunk).await.unwrap();
                }
                output.drain().await.unwrap();
            };
            let listen = async {
                let (mut mic, mut reference) = (Vec::new(), Vec::new());
                let (mut a, mut b) = ([0i16; 160], [0i16; 160]);
                while mic.len() < 16_000 {
                    let n = input.read_with_ref(&mut a, &mut b).await.unwrap();
                    mic.extend_from_slice(&a[..n]);
                    reference.extend_from_slice(&b[..n]);
                }
                (mic, reference)
            };
            embassy_futures::join::join(play, listen).await.1
        });
        // the reference is the tone, at the microphone's rate, from the start
        assert!((499..=500).contains(&crossings(&reference[..8000])));
        assert!(
            reference[8100..].iter().all(|&s| s == 0),
            "silence after the tone"
        );
        // the microphone hears it 5 ms (80 samples) later, about 6 dB quieter
        let level = |x: &[i16]| audiokit::level::rms(x) as f32;
        let ratio = level(&mic[1000..7000]) / level(&reference[1000..7000]);
        assert!(
            (0.4..0.6).contains(&ratio),
            "echo at {ratio} of the reference"
        );
        let lag = (60..100)
            .max_by_key(|&d| {
                (2000..6000)
                    .map(|i| mic[i + d] as i64 * reference[i] as i64)
                    .sum::<i64>()
            })
            .unwrap();
        assert!((78..=82).contains(&lag), "echo {lag} samples late");
        // a half-duplex board's microphone never hears its speaker, and has no reference
        let world = World::new(crate::boards::CORE2_V13);
        assert!(world.mic.borrow().echo.is_none());
        run(TimeMode::Virtual, async {
            let mut mic = world.mic_dev();
            let mut input = mic.open(16_000).await.unwrap();
            let (mut a, mut b) = ([0i16; 160], [0i16; 160]);
            assert_eq!(
                input.read_with_ref(&mut a, &mut b).await,
                Err(AudioError::Absent)
            );
        });
    }

    #[test]
    fn the_microphone_hears_a_sound_at_its_own_speed_at_any_capture_rate() {
        let tone: Vec<i16> = (0..16_000)
            .map(|i| {
                (8000.0 * (core::f32::consts::TAU * 1000.0 * i as f32 / 16_000.0).sin()) as i16
            })
            .collect();
        for rate in [16_000u32, 24_000, 8_000] {
            let world = World::new(crate::boards::EPAPER_1IN54_V2);
            world.mic.borrow_mut().noise = 0;
            world.mic_play(&tone);
            let heard = run(TimeMode::Virtual, async {
                let mut mic = world.mic_dev();
                let mut stream = mic.open(rate).await.unwrap();
                let mut heard = Vec::new();
                let mut buf = [0i16; 160];
                while heard.len() < rate as usize * 3 / 2 {
                    let n = stream.read(&mut buf).await.unwrap();
                    heard.extend_from_slice(&buf[..n]);
                }
                heard
            });
            // one second of 1 kHz, then silence — at every rate
            let second = rate as usize;
            assert!(
                (995..=1001).contains(&crossings(&heard[..second])),
                "{} Hz at {rate}",
                crossings(&heard[..second])
            );
            assert!(heard[second + 16..].iter().all(|&s| s == 0), "at {rate}");
            if rate == 16_000 {
                assert_eq!(heard[..second], tone[..], "untouched at the queue's rate");
            }
        }
        // a sound sampled at another rate
        let world = World::new(crate::boards::CORE2_V13);
        let fast: Vec<i16> = at_rate(&tone, 16_000, 24_000);
        world.mic_play_at(&fast, 24_000);
        assert_eq!(world.mic.borrow().queue_rate, 24_000);
        world.mic_play_at(&tone, 16_000);
        assert_eq!(
            world.mic.borrow().queue.len(),
            48_000,
            "two seconds at 24 kHz"
        );
    }
}

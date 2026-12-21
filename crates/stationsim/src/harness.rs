//! Runs the station's three tasks against a [`World`] next to a script.

use std::cell::Cell;

use embassy_futures::select::{select4, Either4};
use embassy_time::{Duration, Instant, Timer};

use crate::{FrameBuf, TimeMode, TraceItem, World};
use station::platform::{InputEvent, Key, Net, TouchPhase};
use station::{app_task, AppParts, Exit};
use station::{audio_task, ui_task, Config, Shared};

use crate::{SimFrontend, SimPlatform};

/// How a run ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome<T> {
    /// The script returned.
    Script(T),
    /// The station asked for a reboot.
    Exit(Exit),
}

impl<T> Outcome<T> {
    /// The script's result; panics if the station rebooted instead.
    pub fn unwrap(self) -> T {
        match self {
            Outcome::Script(t) => t,
            Outcome::Exit(e) => panic!("the station ended with {e:?} before the script finished"),
        }
    }
}

/// The script's handle on a running station.
pub struct Ctl<'a> {
    /// The station's channels (and its trace).
    pub shared: &'a Shared,
    /// The outside world.
    pub world: &'a World,
    log_pos: Cell<usize>,
}

impl Ctl<'_> {
    /// Let simulated time pass.
    pub async fn sleep(&self, ms: u64) {
        Timer::after(Duration::from_millis(ms)).await;
    }

    /// Deliver one touch sample.
    pub async fn touch(&self, phase: TouchPhase, x: i16, y: i16) {
        self.world
            .input
            .send((InputEvent::Touch { phase, x, y }, Instant::now()))
            .await;
    }

    /// Tap: down, 80 ms, up, then 60 ms for the UI to react.
    pub async fn tap(&self, x: i16, y: i16) {
        self.touch(TouchPhase::Down, x, y).await;
        self.sleep(80).await;
        self.touch(TouchPhase::Up, x, y).await;
        self.sleep(60).await;
    }

    /// Drag from one point to another in `ms` milliseconds, then lift.
    pub async fn swipe(&self, from: (i16, i16), to: (i16, i16), ms: u64) {
        let steps = (ms / 16).max(2) as i32;
        self.touch(TouchPhase::Down, from.0, from.1).await;
        for i in 1..=steps {
            self.sleep(16).await;
            let x = from.0 as i32 + (to.0 as i32 - from.0 as i32) * i / steps;
            let y = from.1 as i32 + (to.1 as i32 - from.1 as i32) * i / steps;
            self.touch(TouchPhase::Move, x as i16, y as i16).await;
        }
        // rest before lifting: no fling
        self.sleep(120).await;
        self.touch(TouchPhase::Up, to.0, to.1).await;
        self.settle(3000).await;
    }

    /// Wait until the picture has not changed for 300 ms (or `timeout_ms` passed).
    pub async fn settle(&self, timeout_ms: u64) {
        let end = Instant::now() + Duration::from_millis(timeout_ms);
        let mut seen = self.world.display.borrow().flushes;
        let mut since = Instant::now();
        while Instant::now() < end {
            self.sleep(20).await;
            let n = self.world.display.borrow().flushes;
            if n != seen {
                seen = n;
                since = Instant::now();
            } else if since.elapsed() >= Duration::from_millis(300) {
                return;
            }
        }
    }

    /// Scroll the screen's list (drag upwards) until `text` is on the glass with room around
    /// it; false if it never shows up.
    pub async fn scroll_to_text(&self, text: &str) -> bool {
        let (w, h) = (
            self.world.caps.screen.width as i16,
            self.world.caps.screen.height as i16,
        );
        for _ in 0..12 {
            if let Some(r) = self.find_text(text).first() {
                if r.bottom() < h as i32 - 12 {
                    return true;
                }
            }
            self.swipe((w / 2, h * 3 / 4), (w / 2, h / 3), 300).await;
        }
        false
    }

    /// Press and release a key (`hold_ms` ≥ 600 is a long press for the UI).
    pub async fn key(&self, key: Key, hold_ms: u64) {
        self.world
            .input
            .send((InputEvent::Key { key, down: true }, Instant::now()))
            .await;
        self.sleep(hold_ms).await;
        self.world
            .input
            .send((InputEvent::Key { key, down: false }, Instant::now()))
            .await;
        self.sleep(60).await;
    }

    /// A single press as the two-button frontend reads it (the e-paper board's): a tap, and
    /// the double-press window after it.
    pub async fn single(&self, key: Key) {
        self.key(key, 80).await;
        self.sleep(400).await;
    }

    /// A double press for the two-button frontend: two taps 60 ms apart, and the window.
    pub async fn double(&self, key: Key) {
        self.key(key, 80).await;
        self.key(key, 80).await;
        self.sleep(400).await;
    }

    /// Poll `cond` every 20 ms of simulated time until it holds or `timeout_ms` passed.
    pub async fn wait_until(&self, timeout_ms: u64, mut cond: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if cond() {
                return true;
            }
            if Instant::now() >= end {
                return false;
            }
            self.sleep(20).await;
        }
    }

    /// Wait for a log line containing `needle` that was printed after the line the previous
    /// `wait_log` matched. Returns the line.
    pub async fn wait_log(&self, needle: &str, timeout_ms: u64) -> Option<String> {
        let end = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let lines = crate::log_lines();
            let from = self.log_pos.get().min(lines.len());
            if let Some(i) = lines[from..].iter().position(|l| l.contains(needle)) {
                self.log_pos.set(from + i + 1);
                return Some(lines[from + i].clone());
            }
            if Instant::now() >= end {
                return None;
            }
            self.sleep(20).await;
        }
    }

    /// Everything that crossed the channels so far.
    /// The user "spoke" `text` to the bot with the UI handle `bot` (see
    /// [`station::Hook::SendVoice`]); the bot's reply is then spoken.
    pub fn send_voice(&self, bot: u32, text: &str) {
        let hook = station::Hook::SendVoice {
            bot,
            text: text.into(),
        };
        if self.shared.hooks.try_send(hook).is_err() {
            panic!("send_voice: the station has not taken the last ones");
        }
    }

    pub fn trace(&self) -> Vec<TraceItem> {
        self.shared.trace.items()
    }

    /// The actions the app task received so far.
    pub fn actions(&self) -> Vec<uimodel::Action> {
        self.trace()
            .into_iter()
            .filter_map(|t| match t {
                TraceItem::Action(a) => Some(a),
                _ => None,
            })
            .collect()
    }

    /// The view-model updates sent to the UI so far.
    pub fn models(&self) -> Vec<uimodel::Model> {
        self.trace()
            .into_iter()
            .filter_map(|t| match t {
                TraceItem::Ui(station::UiMsg::Model(m)) => Some(m),
                _ => None,
            })
            .collect()
    }

    /// A copy of the glass.
    pub fn glass(&self) -> FrameBuf {
        self.world.glass()
    }

    /// Where `text` is on the glass (see [`crate::find_text`]).
    pub fn find_text(&self, text: &str) -> Vec<uimodel::Rect> {
        crate::find_text(&self.glass(), text)
    }

    /// True if `text` is on the glass.
    pub fn sees(&self, text: &str) -> bool {
        !self.find_text(text).is_empty()
    }

    /// Wait until `text` is on the glass.
    pub async fn wait_text(&self, text: &str, timeout_ms: u64) -> bool {
        // searching a picture is the expensive part: look again only after a flush
        let mut seen = None;
        self.wait_until(timeout_ms, || {
            let n = self.world.display.borrow().flushes;
            if seen == Some(n) {
                return false;
            }
            seen = Some(n);
            self.sees(text)
        })
        .await
    }

    /// Tap the middle of the first place `text` appears; false if it is not on the glass.
    pub async fn tap_text(&self, text: &str) -> bool {
        match self.find_text(text).first() {
            Some(r) => {
                self.tap(r.cx() as i16, r.cy() as i16).await;
                true
            }
            None => false,
        }
    }

    /// Decode the QR code that is on the glass.
    pub fn read_qr(&self) -> Option<String> {
        decode_qr(&self.glass())
    }

    /// Play the sound a phone would make for `password` after scanning `url`, preceded by
    /// `lead_ms` of what the room sounds like. Returns the duration in milliseconds; the sound
    /// is "in the air" from now on, so wait at least that long.
    pub fn play_password(&self, url: &str, password: &str, lead_ms: u32) -> u32 {
        let modem = sonic::url::parse(url).map_or(sonic::Modem::Chime, |i| i.modems()[0]);
        self.play_password_with(modem, url, password, lead_ms)
    }

    /// Like [`Self::play_password`], in the sound of `modem` (the page's "classic sound" button).
    pub fn play_password_with(
        &self,
        modem: sonic::Modem,
        url: &str,
        password: &str,
        lead_ms: u32,
    ) -> u32 {
        let pcm = password_sound_with(modem, url, password.as_bytes(), [7; 32], lead_ms, 0.5)
            .expect("the URL on the screen is a sonic invite");
        self.world.mic_play(&pcm);
        (pcm.len() as u64 * 1000 / 16_000) as u32
    }
}

/// Decode the first QR code found in a picture.
pub fn decode_qr(fb: &FrameBuf) -> Option<String> {
    let luma = fb.luma();
    let (w, h) = (fb.w, fb.h);
    // 2x nearest-neighbour upscale: small modules (3–4 px) decode more reliably
    let mut img =
        rqrr::PreparedImage::prepare_from_greyscale(w * 2, h * 2, |x, y| luma[(y / 2) * w + x / 2]);
    img.detect_grids()
        .into_iter()
        .find_map(|g| g.decode().ok().map(|(_, content)| content))
}

/// The 16 kHz PCM a phone would play for `password` given the session `url`: `lead_ms` of
/// silence, the modulated frame at `gain` (1.0 = the modulator's ±0.9 full scale), 300 ms of
/// silence. The sound is the one the page plays by default for the link.
pub fn password_sound(
    url: &str,
    password: &[u8],
    eph_secret: [u8; 32],
    lead_ms: u32,
    gain: f32,
) -> Option<Vec<i16>> {
    let modem = sonic::url::parse(url).ok()?.modems()[0];
    password_sound_with(modem, url, password, eph_secret, lead_ms, gain)
}

/// [`password_sound`] in the sound of `modem`.
pub fn password_sound_with(
    modem: sonic::Modem,
    url: &str,
    password: &[u8],
    eph_secret: [u8; 32],
    lead_ms: u32,
    gain: f32,
) -> Option<Vec<i16>> {
    let frame = sonic::encode_for_url(url, password, eph_secret).ok()?;
    let tone = modem.modulate_i16(&frame, 16_000).ok()?;
    let mut pcm = vec![0i16; lead_ms as usize * 16];
    pcm.extend(tone.iter().map(|&s| (s as f32 * gain) as i16));
    pcm.extend(std::iter::repeat_n(0, 300 * 16));
    Some(pcm)
}

/// Run the station on a mock world until the script returns or the station reboots.
pub fn run_station<T>(
    world: &World,
    cfg: &Config,
    mode: TimeMode,
    script: impl AsyncFnOnce(&Ctl<'_>) -> T,
) -> Outcome<T> {
    run_station_with(world, cfg, mode, world.parts(), script)
}

/// The same with caller-supplied platform parts (a real network connector, …).
pub fn run_station_with<T, N: Net + 'static>(
    world: &World,
    cfg: &Config,
    mode: TimeMode,
    parts: AppParts<SimPlatform<N>>,
    script: impl AsyncFnOnce(&Ctl<'_>) -> T,
) -> Outcome<T> {
    crate::init_logger(false);
    // the station's tasks want `'static` state, as on the device; a run leaks a few kilobytes
    let shared: &'static Shared = Box::leak(Box::new(Shared::new()));
    let caps: &'static station::platform::BoardCaps = Box::leak(Box::new(world.caps));
    let cfg: &'static Config = Box::leak(Box::new(cfg.clone()));
    crate::run(mode, async {
        let ctl = Ctl {
            shared,
            world,
            log_pos: Cell::new(crate::log_lines().len()),
        };
        let ui = ui_task::<SimFrontend, _, _>(shared, caps, world.display(), world.input_dev());
        let audio = audio_task(
            shared,
            caps,
            world.mic_dev(),
            world.speaker_dev(),
            cfg.sonic_base_url,
        );
        let app = app_task(shared, caps, cfg, parts);
        match select4(ui, audio, app, script(&ctl)).await {
            Either4::First(never) | Either4::Second(never) => never,
            Either4::Third(exit) => Outcome::Exit(exit),
            Either4::Fourth(t) => Outcome::Script(t),
        }
    })
}

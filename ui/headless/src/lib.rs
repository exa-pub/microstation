#![no_std]
#![doc = include_str!("../README.md")]

extern crate alloc;

pub mod light;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::convert::Infallible;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{Point, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::primitives::Rectangle;
use uifocus::gesture::{Bind, Gesture, Recogniser};
use uifocus::{TALK_MAX_MS, TALK_MIN_HOLD_MS};
use uimodel::{
    Action, AppAreas, AppSurface, CallEnd, CallPhase, CloudState, Dirty, Event, Frontend, Key,
    Keys, Model, PermissionReply, Qr, Rect, Route, ScreenDesc, SignInModel, SkillState, SonicModel,
    SonicPhase, TalkModel, UpdateQuestion, UpdateState, WakeAction, WifiModel,
};

pub use light::Light;

/// How long an error shows (three flashes).
pub const ERROR_MS: u32 = 1_500;
/// The time between two pictures of a moving light.
pub const FRAME_MS: u32 = 40;

/// The push-to-talk exchange, as far as the light shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Talk {
    Recording,
    Waiting,
    Answering,
}

/// The Wi‑Fi setup's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wifi {
    /// Scanning, the list: the user has to choose.
    Choose,
    /// Joining, joined, or retrying by itself.
    Joining,
    /// It failed: the user has to act.
    Failed,
}

/// The headless frontend.
#[derive(Debug, Clone)]
pub struct Headless {
    /// LEDs of the light (0: none).
    leds: usize,
    /// A plain LED: on or off.
    mono: bool,
    keys: Keys,
    /// Calls run full duplex (the user talks over the bot; a press hangs up).
    duplex: bool,
    route: Route,
    cloud: CloudState,
    wifi: Option<Wifi>,
    sonic: Option<SonicPhase>,
    /// Signing in: preparing or showing a code (the user has to act).
    code: bool,
    /// The skill offer asks (not installed, or it failed).
    skill_ask: bool,
    talk: Option<Talk>,
    call: Option<CallPhase>,
    /// The wake overlay, and when its countdown ends.
    wake: Option<(WakeAction, Option<u32>)>,
    update: Option<u8>,
    mic: u8,
    spk: u8,
    /// An error shows from `.0` to `.1`.
    error: Option<(u32, u32)>,
    rec: Recogniser,
    /// Push-to-talk: the key-down of the hold that records, and when it is sent by itself.
    talk_down: Option<u32>,
    talk_limit: Option<u32>,
    /// Actions not yet handed out (one per event; the rest at the next tick).
    out: VecDeque<Action>,
    now: u32,
    /// The picture as it is now, and as it was last drawn.
    frame: Vec<u16>,
    shown: Option<Vec<u16>>,
}

impl Headless {
    /// The frontend of `desc`'s light.
    pub fn new(desc: &ScreenDesc) -> Self {
        let leds = if desc.height == 0 {
            0
        } else {
            desc.width as usize
        };
        let mut h = Self {
            leds,
            mono: desc.color == uimodel::ColorClass::Mono,
            keys: desc.keys,
            duplex: desc.full_duplex,
            route: Route::Boot,
            cloud: CloudState::Unknown,
            wifi: None,
            sonic: None,
            code: false,
            skill_ask: false,
            talk: None,
            call: None,
            wake: None,
            update: None,
            mic: 0,
            spk: 0,
            error: None,
            rec: Recogniser::new(),
            talk_down: None,
            talk_limit: None,
            out: VecDeque::new(),
            now: 0,
            frame: Vec::new(),
            shown: None,
        };
        h.repaint();
        h
    }

    /// What the light shows now.
    pub fn light(&self) -> Light {
        if self.error.is_some() {
            return Light::Error;
        }
        if self.wake.is_some() {
            return Light::Listening;
        }
        match self.talk {
            Some(Talk::Recording) => return Light::Listening,
            Some(Talk::Waiting) => return Light::Thinking,
            Some(Talk::Answering) => return Light::Speaking,
            None => {}
        }
        match self.call {
            Some(CallPhase::Listening) => return Light::Listening,
            Some(CallPhase::Speaking) => return Light::Speaking,
            Some(CallPhase::Connecting | CallPhase::Thinking) => return Light::Thinking,
            Some(CallPhase::Ended(_)) | None => {}
        }
        if let Some(p) = self.update {
            return Light::Updating(p);
        }
        match self.route {
            Route::Boot => Light::Boot,
            Route::Wifi => match (self.sonic, self.wifi) {
                (Some(SonicPhase::Hearing), _) => Light::Hearing(None),
                (Some(SonicPhase::Receiving(p)), _) => Light::Hearing(Some(p)),
                (Some(SonicPhase::Done), _) | (_, Some(Wifi::Joining)) => Light::Connecting,
                _ => Light::Setup,
            },
            Route::SignIn if self.code => Light::Setup,
            Route::SignIn | Route::Skill => Light::Connecting,
            _ => match self.cloud {
                CloudState::Offline => Light::Offline,
                CloudState::Connecting => Light::Connecting,
                CloudState::Online | CloudState::Unknown => Light::Off,
            },
        }
    }

    /// The LEDs' colours as RGB565, as the last render drew them.
    pub fn frame(&self) -> &[u16] {
        &self.frame
    }

    /// The picture of now.
    fn repaint(&mut self) {
        let light = self.light();
        let level = if light == Light::Speaking {
            self.spk
        } else {
            self.mic
        };
        // (an error flashes from its start)
        let t = match self.error {
            Some((from, _)) => self.now.wrapping_sub(from),
            None => self.now,
        };
        self.frame = if self.mono {
            let on = light::lit(light, t);
            alloc::vec![if on { 0xFFFF } else { 0 }; self.leds]
        } else {
            light::colors(light, self.leds, t, level)
                .into_iter()
                .map(|(r, g, b)| ((r as u16 >> 3) << 11) | ((g as u16 >> 2) << 5) | (b as u16 >> 3))
                .collect()
        };
    }

    fn emit(&mut self, a: Action) {
        self.out.push_back(a);
    }

    fn error(&mut self) {
        self.error = Some((self.now, self.now.wrapping_add(ERROR_MS)));
    }

    fn online(&self) -> bool {
        self.cloud == CloudState::Online
    }

    /// Where the user can start something: Home (or an app over it).
    fn idle(&self) -> bool {
        matches!(
            self.route,
            Route::Home | Route::App | Route::Bots | Route::Sessions | Route::Chat
        ) && self.call.is_none()
            && self.talk.is_none()
            && self.wake.is_none()
    }

    // ------------------------------------------------------------------------- the backend

    fn model(&mut self, m: Model) {
        match m {
            Model::Status(s) => self.cloud = s.cloud,
            Model::AudioLevel { mic, speaker } => {
                self.mic = mic;
                self.spk = speaker;
            }
            Model::Wifi(w) => {
                let was = self.wifi;
                self.wifi = Some(match w {
                    WifiModel::Scanning | WifiModel::Networks(_) => Wifi::Choose,
                    WifiModel::Connecting { .. }
                    | WifiModel::Connected { .. }
                    | WifiModel::Retrying { .. } => Wifi::Joining,
                    WifiModel::Failed { .. } | WifiModel::Rejected { .. } => Wifi::Failed,
                });
                if self.wifi == Some(Wifi::Failed) && was != Some(Wifi::Failed) {
                    self.error();
                }
            }
            Model::Sonic(SonicModel::Invite { .. }) => self.sonic = Some(SonicPhase::Waiting),
            Model::Sonic(SonicModel::Phase(p)) => {
                if p == SonicPhase::Failed {
                    self.error();
                }
                self.sonic = Some(p);
            }
            Model::SignIn(s) => {
                self.code = matches!(s, SignInModel::Code { .. } | SignInModel::Failed(_));
                if matches!(s, SignInModel::Failed(_)) {
                    self.error();
                }
            }
            Model::Skill(s) => {
                self.skill_ask = matches!(s, SkillState::NotInstalled | SkillState::Failed(_));
                self.skip_skill();
            }
            Model::Talk(t) => {
                self.talk = match t {
                    None | Some(TalkModel::Answered { .. }) => None,
                    Some(TalkModel::Failed(_)) => {
                        self.error();
                        None
                    }
                    Some(TalkModel::Recording) => Some(Talk::Recording),
                    Some(TalkModel::Recognising | TalkModel::Thinking { .. }) => {
                        Some(Talk::Waiting)
                    }
                    Some(TalkModel::Answering { .. }) => Some(Talk::Answering),
                };
                if self.talk != Some(Talk::Recording) {
                    self.talk_down = None;
                    self.talk_limit = None;
                }
            }
            Model::Call(c) => {
                self.call = match c.phase {
                    CallPhase::Ended(why) => {
                        if !matches!(why, CallEnd::Normal | CallEnd::ByBot) {
                            self.error();
                        }
                        self.mic = 0;
                        self.spk = 0;
                        None
                    }
                    p => Some(p),
                };
            }
            Model::WakeCall(w) => {
                self.wake = w.map(|w| {
                    let go =
                        (w.seconds > 0).then(|| self.now.wrapping_add(u32::from(w.seconds) * 1000));
                    (w.kind, go)
                });
            }
            Model::WakeProceed => {
                if let Some((kind, _)) = self.wake.take() {
                    if kind == WakeAction::Call && self.call.is_none() {
                        self.call = Some(CallPhase::Connecting);
                    }
                }
            }
            Model::Update(u) => {
                self.update = u.and_then(|u| match u.state {
                    UpdateState::Downloading { percent, .. } => Some(percent),
                    _ => None,
                });
            }
            // the questions that need a screen: their safe answer
            Model::Permission(Some(p)) => self.emit(Action::PermissionReply {
                id: p.id,
                reply: PermissionReply::Deny,
            }),
            Model::UpdateAsk(Some(q)) => self.emit(match q {
                UpdateQuestion::Restart { .. } => Action::UpdateRestart(false),
                UpdateQuestion::Install { .. } => Action::InstallAnswer(false),
                UpdateQuestion::Notice(_) => Action::UpdateNoticeSeen,
            }),
            Model::Toast(uimodel::ToastKind::Error, _) => self.error(),
            _ => {}
        }
    }

    fn go(&mut self, r: Route) {
        if r == Route::App {
            // (an app has no surface here: it runs on behind the light)
            return;
        }
        self.route = r;
        if r != Route::Wifi {
            self.sonic = None;
        }
        if r == Route::Wifi && self.wifi.is_none() {
            self.wifi = Some(Wifi::Choose);
        }
        self.skip_skill();
    }

    /// The skill offer during setup: not now (no screen to ask on; it can be added later).
    fn skip_skill(&mut self) {
        if self.route == Route::Skill && self.skill_ask {
            self.skill_ask = false;
            self.emit(Action::SkillSkip);
        }
    }

    // ----------------------------------------------------------------------------- the key

    /// The talk key: BOOT, or the board's first key (a knob's push).
    fn talk_key(&self) -> Key {
        uifocus::input::home_key(self.keys)
    }

    fn key(&mut self, t: u32, key: Key, down: bool) {
        let bind = if key == self.talk_key() {
            Bind {
                double: false,
                eager: false,
                long: true,
            }
        } else {
            Bind::PLAIN
        };
        for g in self.rec.edge(t, key, down, bind) {
            self.gesture(g, t);
        }
    }

    fn gesture(&mut self, g: Gesture, t: u32) {
        let talk = self.talk_key();
        match g {
            Gesture::Single(k) | Gesture::Press(k) if k == talk => self.press(),
            Gesture::Long(k) if k == talk => self.hold(t),
            Gesture::LongUp(k) if k == talk => self.release(t),
            _ => {}
        }
    }

    /// A press: cancel, hang up, interrupt, stop, or call the main bot.
    fn press(&mut self) {
        if self.wake.take().is_some() {
            return self.emit(Action::WakeCallCancel);
        }
        if let Some(phase) = self.call {
            let turns = !self.duplex;
            return match phase {
                CallPhase::Speaking | CallPhase::Thinking if turns => {
                    self.emit(Action::CallInterrupt)
                }
                _ => {
                    self.call = None;
                    self.emit(Action::CallHangUp)
                }
            };
        }
        if self.talk.is_some() {
            self.talk = None;
            return self.emit(Action::TalkCancel);
        }
        if self.idle() && self.online() {
            self.call = Some(CallPhase::Connecting);
            return self.emit(Action::CallBot { bot: None });
        }
        // (nothing it can do now: offline, or in setup)
        self.error();
    }

    /// Held: push-to-talk.
    fn hold(&mut self, t: u32) {
        if self.call.is_some() || self.talk.is_some() || self.wake.is_some() {
            return;
        }
        if !self.idle() || !self.online() {
            return self.error();
        }
        let down = self
            .rec
            .pressed_at(self.talk_key())
            .unwrap_or(t.wrapping_sub(uifocus::gesture::LONG_MS));
        self.talk = Some(Talk::Recording);
        self.talk_down = Some(down);
        self.talk_limit = Some(down.wrapping_add(uifocus::gesture::LONG_MS + TALK_MAX_MS));
        self.mic = 0;
        self.emit(Action::TalkStart);
    }

    /// Released after a hold: send, or drop a recording too short to be speech.
    fn release(&mut self, t: u32) {
        let Some(down) = self.talk_down.take() else {
            return;
        };
        self.talk_limit = None;
        if self.talk != Some(Talk::Recording) {
            return;
        }
        if t.wrapping_sub(down) < TALK_MIN_HOLD_MS {
            self.talk = None;
            self.emit(Action::TalkCancel);
        } else {
            self.talk = Some(Talk::Waiting);
            self.emit(Action::TalkEnd);
        }
    }

    // ---------------------------------------------------------------------------- time

    fn timers(&mut self) {
        let now = self.now;
        let due = |at: Option<u32>| at.is_some_and(|at| uifocus::gesture::reached(now, at));
        for g in self.rec.tick(now) {
            self.gesture(g, now);
        }
        if due(self.error.map(|e| e.1)) {
            self.error = None;
        }
        if due(self.talk_limit) {
            self.talk_limit = None;
            self.talk_down = None;
            self.talk = Some(Talk::Waiting);
            self.emit(Action::TalkEnd);
        }
        if let Some((kind, go)) = self.wake {
            if due(go) {
                self.wake = None;
                if kind == WakeAction::Call {
                    self.call = Some(CallPhase::Connecting);
                }
                self.emit(Action::WakeCallGo);
            }
        }
    }

    /// After every event: the timers, the picture, one action out.
    fn settle(&mut self) -> Option<Action> {
        self.timers();
        self.repaint();
        self.out.pop_front()
    }
}

impl Frontend for Headless {
    fn new(screen: &ScreenDesc) -> Self {
        Headless::new(screen)
    }

    fn handle_at(&mut self, now_ms: u32, ev: Event) -> Option<Action> {
        self.now = now_ms;
        match ev {
            Event::Tick(_) | Event::Touch { .. } => {}
            Event::Key { key, down } => self.key(now_ms, key, down),
            Event::Go(r) => self.go(r),
            Event::Model(m) => self.model(m),
        }
        self.settle()
    }

    fn tick(&mut self, now_ms: u32) -> Option<Action> {
        self.now = now_ms;
        self.settle()
    }

    fn needs_render(&self) -> bool {
        self.shown.as_ref() != Some(&self.frame)
    }

    fn render<D: DrawTarget<Color = Rgb565, Error = Infallible>>(&mut self, fb: &mut D) -> Dirty {
        let n = self.frame.len() as i32;
        let all = Rect::new(0, 0, n, 1);
        let mut dirty = Dirty::new(all);
        if n == 0 || !self.needs_render() {
            self.shown = Some(self.frame.clone());
            return dirty;
        }
        let area = Rectangle::new(Point::new(0, 0), Size::new(n as u32, 1));
        let colors = self.frame.iter().map(|&c| Rgb565::from(RawU16::new(c)));
        let Ok(()) = fb.fill_contiguous(&area, colors);
        self.shown = Some(self.frame.clone());
        dirty.add(all);
        dirty
    }

    fn tick_interval_ms(&self) -> Option<u32> {
        let light = self.light();
        let moving = self.leds > 0 && light.moves(self.mono);
        let waiting = !self.out.is_empty()
            || self.error.is_some()
            || self.talk_limit.is_some()
            || self.wake.is_some_and(|(_, go)| go.is_some())
            || self.rec.next_deadline().is_some();
        (moving || waiting).then_some(FRAME_MS)
    }

    fn route(&self) -> Route {
        self.route
    }

    fn app_surface(&self) -> Option<AppSurface> {
        None
    }

    fn app_areas(_screen: &ScreenDesc) -> AppAreas {
        AppAreas {
            window: Rect::new(0, 0, 0, 0),
            home: None,
        }
    }

    fn sonic_qr(_url: &str, _screen: &ScreenDesc) -> Option<Qr> {
        None
    }

    fn signin_qr(_url: &str, _screen: &ScreenDesc) -> Option<Qr> {
        None
    }
}

//! The top-level UI state machine: navigation, overlays, input routing,
//! dirty tracking and rendering.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::pixelcolor::Rgb565;

use uikit::avatar::{self, Portrait};
use uikit::canvas::{Canvas, Surface, Target, TextRun};
use uikit::color::{Color, Theme, DARK};
use uikit::font::{BOLD, LABEL, MONO, SMALL};
use uikit::geom::{Dirty, Rect};
use uikit::icons::{icon, Icon};
use uikit::strings::strings;
use uikit::text::{draw_para, label, measure, measure_para, Align, Colors, Fonts, Para};
use uikit::util::{truncate, Buf};
use uimodel::{
    Action, AppOwner, AppSurface, ChatUpdate, Event, Key, KeyPhase, Keys, Lang, Model,
    PermissionKind, PermissionReply, PermissionRequest, RemoteActivity, Route, ScreenDesc, Status,
    ToastKind, TouchPhase, UpdateQuestion, UpdateState, WakeAction,
};

use crate::layout::{title_lines, Lay, M};
use crate::screens::app::{AppScreen, Z_APP_MENU};
use crate::screens::boot::Boot;
use crate::screens::call::Call;
use crate::screens::chat::Chat;
use crate::screens::home::Home;
use crate::screens::lists::{Bots, Sessions};
use crate::screens::settings::Settings;
use crate::screens::signin::SignIn;
use crate::screens::skill::Skill;
use crate::screens::wifi::Wifi;
use crate::screens::{Dialog, Screen, Z_DIALOG};
use crate::widgets::{
    bar_back_rect, bar_gear_rect, button_in, button_row, key_hints, label_font, progress,
    status_bar, toast, toast_rect, Chrome, Env, Inp, Nav, Out, Tone, Zone, Zones, Z_BACK, Z_GEAR,
};

const Z_PERM: u16 = 0xF0;

/// A key held this long (ms) counts as a long press (C over an app: the app
/// menu).
const LONG_PRESS_MS: u32 = 600;
/// How long the call screen says "Go ahead" after the wake word's call
/// came up.
const GO_MS: u32 = 1000;
/// How long a toast stays.
const TOAST_MS: u32 = 3500;
/// How long the remote-activity banner stays without news of the activity
/// (the status-bar icon stays for as long as the activity lasts).
const BANNER_MS: u32 = 10_000;
/// How long it lingers after the activity ended.
const BANNER_LINGER_MS: u32 = 1500;

struct Toast {
    icon: Icon,
    kind: ToastKind,
    text: String,
    until: u32,
}

/// What the bot is doing on the station, shown inside the status bar.
struct Banner {
    icon: Icon,
    text: String,
    until: u32,
}

/// The overlay after the wake word: "Calling <bot>…" or "Listening…",
/// with a countdown or (`seconds == 0`) until the station says.
struct Wake {
    bot: u32,
    who: Portrait,
    kind: WakeAction,
    seconds: u8,
    /// When it runs out; set by the first tick after the model arrived
    /// (the UI clock may be stale when nothing was animating).
    until: Option<u32>,
}

/// Who gets a key press.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyUse {
    /// The UI (shortcuts, long presses).
    System,
    /// The app, edge by edge.
    Direct,
    /// The app gets short presses as clicks; the long press is the system's.
    Click,
}

/// The sink behind [`Ui::text_runs`]: keeps the text, drops the pixels.
struct Recorder {
    runs: Vec<TextRun>,
}

impl Surface for Recorder {
    fn fill(&mut self, r: Rect, _c: Color) {
        // Whatever a later fill covers completely was painted over.
        self.runs.retain(|t| t.rect.intersect(&r) != t.rect);
    }

    fn run(&mut self, _x: i32, _y: i32, _px: &[Color]) {}

    fn wants_text(&self) -> bool {
        true
    }

    fn text(&mut self, run: TextRun) {
        self.runs.push(run);
    }
}

#[derive(Default)]
struct Screens {
    boot: Boot,
    wifi: Wifi,
    signin: SignIn,
    skill: Skill,
    home: Home,
    bots: Bots,
    sessions: Sessions,
    chat: Chat,
    call: Call,
    settings: Settings,
    app: AppScreen,
}

impl Screens {
    fn get(&self, r: Route) -> &dyn Screen {
        match r {
            Route::Boot => &self.boot,
            Route::Wifi => &self.wifi,
            Route::SignIn => &self.signin,
            Route::Skill => &self.skill,
            Route::Home => &self.home,
            Route::Bots => &self.bots,
            Route::Sessions => &self.sessions,
            Route::Chat => &self.chat,
            Route::Call => &self.call,
            Route::Settings => &self.settings,
            Route::App => &self.app,
        }
    }

    fn get_mut(&mut self, r: Route) -> &mut dyn Screen {
        match r {
            Route::Boot => &mut self.boot,
            Route::Wifi => &mut self.wifi,
            Route::SignIn => &mut self.signin,
            Route::Skill => &mut self.skill,
            Route::Home => &mut self.home,
            Route::Bots => &mut self.bots,
            Route::Sessions => &mut self.sessions,
            Route::Chat => &mut self.chat,
            Route::Call => &mut self.call,
            Route::Settings => &mut self.settings,
            Route::App => &mut self.app,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct KeyState {
    /// When the key went down, while a long press is being watched for.
    down_at: Option<u32>,
    long_fired: bool,
    /// The press was forwarded to the app, which still awaits the release.
    fwd: bool,
}

/// Who owns the touch that is currently down.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Owner {
    None,
    Zone,
    Screen,
}

/// The whole user interface as one pure state machine.
///
/// ```text
/// let mut ui = Ui::new(ScreenDesc::CORE2_V13, Lang::En);
/// loop {
///     if let Some(action) = ui.handle(event) { /* station executes it */ }
///     if ui.needs_render() {
///         let dirty = ui.render(&mut framebuffer)?;   // flush dirty.rects()
///     }
///     // sleep until the next input, model change or ui.tick_interval_ms()
/// }
/// ```
pub struct Ui {
    desc: ScreenDesc,
    lay: Lay,
    th: &'static Theme,
    lang: Lang,
    now: u32,
    prev: u32,
    ticked: bool,
    status: Status,
    stack: Vec<Route>,
    s: Screens,
    toast: Option<Toast>,
    remote: bool,
    banner: Option<Banner>,
    /// The wake-word detector is armed (status-bar ear).
    listening: bool,
    wake: Option<Wake>,
    /// A call that the wake word started: its bot (handle and name), which
    /// need not be the bot of the open chat.
    call_bot: Option<(u32, String)>,
    perm: Option<PermissionRequest>,
    /// The updater's question, with the dialog that asks it (shown unless
    /// a permission prompt is up).
    ask: Option<(UpdateQuestion, Dialog)>,
    /// Progress of a firmware download (status-bar note, colour boards).
    updating: Option<u8>,
    dirty: Dirty,
    zones: Zones,
    pressed: Option<u16>,
    owner: Owner,
    keys: [KeyState; 3],
    app_gen: u32,
}

impl Ui {
    /// Create the UI for a board with a colour touch screen (the e-paper
    /// board has its own screens). It starts on the boot screen with the
    /// whole screen dirty.
    pub fn new(desc: ScreenDesc, lang: Lang) -> Self {
        debug_assert!(desc.touch, "ui_touch_rect::Ui needs a touch panel");
        Self {
            desc,
            lay: Lay::new(&desc),
            th: &DARK,
            lang,
            now: 0,
            prev: 0,
            ticked: false,
            status: Status::default(),
            stack: vec![Route::Boot],
            s: Screens::default(),
            toast: None,
            remote: false,
            banner: None,
            listening: false,
            wake: None,
            call_bot: None,
            perm: None,
            ask: None,
            updating: None,
            dirty: Dirty::full(desc.bounds()),
            zones: Zones::default(),
            pressed: None,
            owner: Owner::None,
            keys: [KeyState::default(); 3],
            app_gen: 0,
        }
    }

    /// The board descriptor this UI was built for.
    pub fn desc(&self) -> &ScreenDesc {
        &self.desc
    }

    /// The active theme.
    pub fn theme(&self) -> &'static Theme {
        self.th
    }

    /// The screen currently shown.
    pub fn route(&self) -> Route {
        self.stack.last().copied().unwrap_or(Route::Boot)
    }

    /// Current language.
    pub fn lang(&self) -> Lang {
        self.lang
    }

    /// True if [`Ui::render`] has something to paint.
    pub fn needs_render(&self) -> bool {
        !self.dirty.is_empty()
    }

    /// Mark the whole screen dirty (e.g. after the panel was re-initialised).
    pub fn invalidate_all(&mut self) {
        self.dirty.add_all();
    }

    /// How often [`Event::Tick`] is wanted right now, or `None` if the UI is
    /// static and only needs ticks along with other events.
    pub fn tick_interval_ms(&self) -> Option<u32> {
        let env = self.env();
        let mut best: Option<u32> = if self.modal() {
            None
        } else {
            self.s.get(self.route()).tick_ms(&env)
        };
        let mut want = |ms: u32| best = Some(best.map_or(ms, |b| b.min(ms)));
        if self.toast.is_some() || self.banner.is_some() {
            want(250);
        }
        if self.counting() {
            // The shrinking bar.
            want(100);
        }
        // A key whose long press is being watched for.
        if self
            .keys
            .iter()
            .any(|k| k.down_at.is_some() && !k.long_fired)
        {
            want(50);
        }
        best
    }

    /// The rectangle an app owns right now and whose it is: the home app
    /// while [`Route::Home`] shows, the foreground app while [`Route::App`]
    /// shows. `None` while there is no such app, another screen shows, or
    /// a toast, a permission prompt, an update question, the wake overlay
    /// or the app menu covers the surface.
    pub fn app_surface(&self) -> Option<AppSurface> {
        if self.modal() || self.toast.is_some() || self.wake.is_some() {
            return None;
        }
        let (rect, owner) = self.app_rect(&self.env())?;
        Some(AppSurface {
            rect,
            generation: self.app_gen,
            owner,
        })
    }

    /// The app rectangle of the route on top, ignoring overlays.
    fn app_rect(&self, env: &Env) -> Option<(Rect, AppOwner)> {
        match self.route() {
            Route::Home => Some((self.s.home.app_rect(env)?, AppOwner::Home)),
            Route::App => Some((self.s.app.app_rect(env)?, AppOwner::Foreground)),
            _ => None,
        }
    }

    /// True while the home screen is what the user sees: [`Route::Home`]
    /// is on top and no permission prompt or update question covers it —
    /// whether or not a home app is set. (A toast does not count: it
    /// passes.) This is the
    /// moment to start or resume the home app; [`Ui::app_surface`] then
    /// says where it may draw once [`Model::Home`] names it.
    pub fn home_visible(&self) -> bool {
        self.route() == Route::Home && !self.modal()
    }

    /// A prompt covers the screen: the permission card or an update
    /// question.
    fn modal(&self) -> bool {
        self.perm.is_some() || self.ask.is_some()
    }

    /// Every line of text on the screen right now, in paint order, with
    /// where it is, so tests and tools can find "the row that says About"
    /// without matching glyph pixels. Text that a later fill covered
    /// completely is left out; text inside the app surface is the app's and
    /// not known here. Does a full paint pass
    /// without a target: cheap on a host, not meant for every frame.
    pub fn text_runs(&mut self) -> Vec<TextRun> {
        self.collect_zones();
        let env = self.env();
        let mut rec = Recorder { runs: Vec::new() };
        let mut c = Canvas::new(&mut rec, self.lay.full, self.th);
        self.paint(&mut c, &env);
        rec.runs
    }

    /// The interactive targets of the current screen as (id, rectangle). For
    /// tests and tooling (e.g. checking touch target sizes
    /// or driving the UI from a script); ids are stable within a screen
    /// state only. Targets scrolled out of view have an empty rectangle.
    pub fn targets(&mut self) -> Vec<(u16, Rect)> {
        self.collect_zones();
        self.zones.v.iter().map(|z| (z.id, z.r)).collect()
    }

    /// Id of the status-bar back target in [`Ui::targets`].
    pub const TARGET_BACK: u16 = Z_BACK;

    fn env(&self) -> Env {
        Env {
            now: self.now,
            prev: self.prev,
            lay: self.lay,
            t: strings(self.lang),
            th: self.th,
            duplex: self.desc.full_duplex,
            pressed: self.pressed,
        }
    }

    fn back_available(&self, ch: &Chrome<'_>) -> bool {
        ch.back || self.stack.len() > 1
    }

    /// The chrome of the current screen with the back key resolved.
    fn chrome<'a>(&'a self, env: &Env) -> (Chrome<'a>, bool) {
        let mut ch = self.s.get(self.route()).chrome(env);
        let back = self.back_available(&ch);
        // The back key gets its label only on screens that show key hints.
        let hints = ch.has_hints();
        for k in ch.keys.iter_mut() {
            if k.1 == Z_BACK {
                *k = match (back, hints) {
                    (true, true) => (env.t.back, Z_BACK),
                    (true, false) => ("", Z_BACK),
                    (false, _) => ("", 0),
                };
            }
        }
        (ch, back)
    }

    /// Collect the zones that are live right now into `self.zones`.
    fn collect_zones(&mut self) {
        let env = self.env();
        let mut z = core::mem::take(&mut self.zones);
        z.v.clear();
        if self.perm.is_some() {
            let (_, r) = self.perm_rects();
            for (i, r) in r.iter().enumerate() {
                z.add(Z_PERM + i as u16, *r);
            }
        } else if let Some((_, dlg)) = &self.ask {
            dlg.zones(self.lay.body(), &env, &mut z);
        } else {
            let (ch, back) = self.chrome(&env);
            if ch.bar && back {
                z.v.push(Zone {
                    id: Z_BACK,
                    r: bar_back_rect(&self.lay),
                    raw: false,
                });
            }
            self.s.get(self.route()).zones(&env, &mut z);
            if ch.bar && ch.gear {
                z.add(Z_GEAR, bar_gear_rect(&self.lay));
            } else if let (true, Some((_, id))) = (ch.bar, ch.tool) {
                z.add(id, bar_gear_rect(&self.lay));
            }
        }
        self.zones = z;
    }

    fn zone_dirty(&mut self, id: u16) {
        if let Some(z) = self.zones.get(id) {
            self.dirty.add(z.r.inset(-4));
        }
        if id == Z_BACK
            || id == Z_GEAR
            || self
                .zones
                .get(id)
                .is_some_and(|z| z.r.y < self.lay.bar().bottom())
        {
            self.dirty.add(self.lay.bar());
        }
        // A key hint may be highlighted together with its target.
        self.dirty.add(self.lay.hints());
    }

    // -- navigation ---------------------------------------------------------

    fn entered(&mut self) {
        self.pressed = None;
        self.owner = Owner::None;
        // A press that began on the previous screen ends with it.
        self.keys = [KeyState::default(); 3];
        self.dirty.add_all();
    }

    /// True if the status bar is on screen (the screen's own or the
    /// permission prompt's).
    fn bar_shown(&self) -> bool {
        self.modal() || self.s.get(self.route()).chrome(&self.env()).bar
    }

    /// Take the app route off the stack, wherever it is.
    fn close_app_route(&mut self) {
        if !self.stack.contains(&Route::App) {
            return;
        }
        let top = self.route() == Route::App;
        self.stack.retain(|r| *r != Route::App);
        if self.stack.is_empty() {
            self.stack.push(Route::Home);
        }
        if top {
            self.entered();
        }
    }

    /// There is no foreground app any more.
    fn forget_app(&mut self) {
        let env = self.env();
        let mut scratch = Dirty::new(self.desc.bounds());
        self.s.app.update(None, &env, &mut scratch);
        let d = if self.route() == Route::Settings && !self.modal() {
            &mut self.dirty
        } else {
            &mut scratch
        };
        self.s.settings.set_app(None, &env, d);
        self.close_app_route();
    }

    fn push(&mut self, route: Route, action: Option<Action>) -> Option<Action> {
        let mut action = action;
        match route {
            Route::Wifi => action = action.or(self.s.wifi.enter()),
            Route::Bots => {
                self.s.bots.cat.start_loading();
                action = action.or(Some(Action::LoadBots));
            }
            Route::Settings => {
                self.s.settings.enter();
                action = action.or(Some(Action::LoadSettings));
            }
            Route::Chat => match action {
                // From the bots list: the bot's main chat.
                Some(Action::OpenBot { bot }) => {
                    let name = String::from(self.s.bots.name_of(bot));
                    self.s.sessions.open(bot, &name);
                    self.s.chat.begin(bot, 0, name);
                }
                // From the threads list (which sits on top of the chat).
                Some(Action::OpenChat { bot, session }) => {
                    let title = self.s.sessions.title_of(session);
                    self.s.chat.begin(bot, session, title);
                    if self.route() == Route::Sessions {
                        self.stack.pop();
                    }
                }
                _ => {}
            },
            Route::Sessions => {
                // Opened from the chat header before any list arrived.
                if !self.s.sessions.loaded() {
                    action = action.or(Some(Action::LoadSessions {
                        bot: self.s.sessions.bot,
                    }));
                }
            }
            Route::Call => {
                let title = String::from(self.s.chat.chrome(&self.env()).title);
                self.call_bot = None;
                self.s.call.begin(title);
            }
            Route::App => self.s.app.enter(),
            _ => {}
        }
        if self.route() != route {
            self.stack.push(route);
        }
        if route == Route::Skill {
            self.s.skill.onboarding = self.stack.len() == 1;
        }
        self.sync_portraits();
        self.entered();
        action
    }

    /// Hand the sessions, chat and call screens the portrait of their bot;
    /// repaint the visible one if it changed.
    fn sync_portraits(&mut self) {
        let cur = self.route();
        let who = self
            .s
            .bots
            .portrait(self.s.sessions.bot, &self.s.sessions.title);
        if who != self.s.sessions.who {
            self.s.sessions.who = who;
            if cur == Route::Sessions {
                self.dirty.add_all();
            }
        }
        let title = String::from(self.s.chat.chrome(&self.env()).title);
        let who = self.s.bots.portrait(self.s.chat.bot, &title);
        if who != self.s.chat.who {
            self.s.chat.who = who.clone();
            if cur == Route::Chat {
                self.dirty.add_all();
            }
        }
        // More than one session: the chat header offers the threads list.
        let threads = self.s.sessions.bot == self.s.chat.bot && self.s.sessions.cat.items.len() > 1;
        if threads != self.s.chat.threads {
            self.s.chat.threads = threads;
            if cur == Route::Chat {
                self.dirty.add(self.lay.bar());
            }
        }
        // A call is with the bot of the open chat, unless the wake word
        // started it.
        let who = match &self.call_bot {
            Some((bot, name)) => self.s.bots.portrait(*bot, name),
            None => who,
        };
        if who != self.s.call.who {
            self.s.call.who = who;
            if cur == Route::Call {
                self.dirty.add_all();
            }
        }
    }

    fn pop(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
            self.entered();
        }
    }

    fn apply(&mut self, out: Out) -> Option<Action> {
        let mut action = out.action;
        match out.nav {
            Nav::None => {}
            // Leaving the app always lands somewhere, also when the app
            // was the only screen.
            Nav::Back if self.route() == Route::App => self.close_app_route(),
            Nav::Back => self.pop(),
            Nav::Push(r) => action = self.push(r, action),
        }
        if matches!(action, Some(Action::AppStop { .. })) {
            self.forget_app();
        }
        action
    }

    fn back(&mut self) -> Option<Action> {
        // An update question is answered with its buttons only.
        if self.ask.is_some() {
            return None;
        }
        let env = self.env();
        let out = self
            .s
            .get_mut(self.route())
            .input(&Inp::Back, &env, &mut self.dirty);
        self.apply(out)
    }

    fn activate(&mut self, id: u16) -> Option<Action> {
        match id {
            Z_BACK => self.back(),
            Z_GEAR => self.push(Route::Settings, None),
            id if (Z_PERM..Z_PERM + 3).contains(&id) => {
                let req = self.perm.take()?;
                self.entered();
                let reply = [
                    PermissionReply::Deny,
                    PermissionReply::Once,
                    PermissionReply::Always,
                ][(id - Z_PERM) as usize];
                Some(Action::PermissionReply { id: req.id, reply })
            }
            // Only the dialog's buttons are live while it shows.
            id if self.perm.is_none() && self.ask.is_some() => {
                let (q, _) = self.ask.take()?;
                self.entered();
                let yes = id != Z_DIALOG;
                Some(match q {
                    UpdateQuestion::Restart { .. } => Action::UpdateRestart(yes),
                    UpdateQuestion::Install { .. } => Action::InstallAnswer(yes),
                    UpdateQuestion::Notice(_) => Action::UpdateNoticeSeen,
                })
            }
            _ => {
                let env = self.env();
                let out = self
                    .s
                    .get_mut(self.route())
                    .activate(id, &env, &mut self.dirty);
                self.apply(out)
            }
        }
    }

    fn screen_input(&mut self, inp: Inp) -> (Option<Action>, bool) {
        if self.modal() && !matches!(inp, Inp::Tick) {
            return (None, false);
        }
        let env = self.env();
        let out = self
            .s
            .get_mut(self.route())
            .input(&inp, &env, &mut self.dirty);
        let handled = out.handled;
        (self.apply(out), handled)
    }

    // -- events -------------------------------------------------------------

    /// Feed one event; returns what the station should do, if anything.
    pub fn handle(&mut self, ev: Event) -> Option<Action> {
        match ev {
            Event::Tick(t) => self.on_tick(t),
            // The wake-call countdown is modal: the first touch or key
            // press cancels it and does nothing else.
            Event::Touch { phase, .. } if self.wake_shown() => {
                (phase == TouchPhase::Down).then(|| self.end_wake(false))
            }
            Event::Key { down, .. } if self.wake_shown() => {
                (down && self.desc.keys != Keys::None).then(|| self.end_wake(false))
            }
            Event::Touch { phase, x, y } => self.on_touch(phase, x as i32, y as i32),
            Event::Key { key, down } => self.on_key(key, down),
            // The app goes on top of whatever shows, so that leaving it
            // returns there; without an app there is nothing to show.
            Event::Go(Route::App) => {
                if self.s.app.model.is_some() && self.route() != Route::App {
                    self.stack.retain(|r| *r != Route::App);
                    self.push(Route::App, None)
                } else {
                    None
                }
            }
            Event::Go(route) => {
                self.stack.clear();
                self.stack.push(route);
                self.push(route, None)
            }
            Event::Model(m) => self.on_model(m),
        }
    }

    /// Convenience: advance the clock to `now_ms`, then handle `ev`. Returns
    /// the first action produced.
    pub fn handle_at(&mut self, now_ms: u32, ev: Event) -> Option<Action> {
        let a = if now_ms != self.now || !self.ticked {
            self.handle(Event::Tick(now_ms))
        } else {
            None
        };
        let b = self.handle(ev);
        a.or(b)
    }

    fn on_tick(&mut self, t: u32) -> Option<Action> {
        let before = (self.prev, self.now, self.ticked);
        self.prev = if self.ticked { self.now } else { t };
        self.now = t;
        self.ticked = true;
        if let Some(toast) = &self.toast {
            if t.wrapping_sub(toast.until) < u32::MAX / 2 {
                self.dirty.add(toast_rect(&self.lay, &toast.text));
                self.toast = None;
                self.expose_app();
            }
        }
        if self.counting() {
            let bar = self.wake_rects().1;
            if let Some(w) = self.wake.as_mut() {
                match w.until {
                    None => w.until = Some(t.wrapping_add(w.seconds as u32 * 1000)),
                    Some(until) if t.wrapping_sub(until) < u32::MAX / 2 => {
                        // The screen gets this stretch of time with the
                        // next tick (one action per event).
                        (self.prev, self.now, self.ticked) = before;
                        return Some(self.end_wake(true));
                    }
                    Some(_) => {}
                }
                // The bar shrinks with time.
                self.dirty.add(bar);
            }
        }
        if let Some(b) = &self.banner {
            if t.wrapping_sub(b.until) < u32::MAX / 2 {
                self.banner = None;
                if self.bar_shown() {
                    self.dirty.add(self.lay.bar());
                }
            }
        }
        // Long presses: the system's hold on a key whose short presses
        // belong to an app (`KeyUse::Click`: C opens the app menu). Only
        // keys that are watched have `down_at` set.
        for i in 0..3 {
            let k = self.keys[i];
            if let Some(t0) = k.down_at {
                if !k.long_fired && t.wrapping_sub(t0) >= LONG_PRESS_MS {
                    self.keys[i].long_fired = true;
                    let a = self.app_menu();
                    if a.is_some() {
                        // One action per event: the screen gets this
                        // stretch of time with the next tick instead (an
                        // animation step must not be lost).
                        (self.prev, self.now, self.ticked) = before;
                        return a;
                    }
                }
            }
        }
        self.screen_input(Inp::Tick).0
    }

    /// The app menu over the foreground app (C held).
    fn app_menu(&mut self) -> Option<Action> {
        if self.modal() || self.route() != Route::App {
            return None;
        }
        self.activate(Z_APP_MENU)
    }

    fn on_touch(&mut self, phase: TouchPhase, x: i32, y: i32) -> Option<Action> {
        match phase {
            TouchPhase::Down => {
                // A second Down without an Up (lost event): cancel the first.
                match core::mem::replace(&mut self.owner, Owner::None) {
                    Owner::Zone => {
                        if let Some(id) = self.pressed.take() {
                            self.collect_zones();
                            self.zone_dirty(id);
                        }
                    }
                    Owner::Screen => {
                        // Cancelling may itself matter to the station
                        // (push-to-talk); then that is this event's action.
                        if let Some(a) = self
                            .screen_input(Inp::Touch {
                                phase: TouchPhase::Cancel,
                                x,
                                y,
                            })
                            .0
                        {
                            return Some(a);
                        }
                    }
                    Owner::None => {}
                }
                self.collect_zones();
                let hit = self
                    .zones
                    .v
                    .iter()
                    .find(|z| !z.raw && z.r.contains(x, y))
                    .copied();
                if let Some(z) = hit {
                    self.owner = Owner::Zone;
                    self.pressed = Some(z.id);
                    self.zone_dirty(z.id);
                    None
                } else {
                    self.owner = Owner::Screen;
                    self.screen_input(Inp::Touch { phase, x, y }).0
                }
            }
            TouchPhase::Move => match self.owner {
                Owner::Zone => {
                    if let Some(id) = self.pressed {
                        self.collect_zones();
                        let inside = self
                            .zones
                            .get(id)
                            .is_some_and(|z| z.r.inset(-12).contains(x, y));
                        if !inside {
                            self.pressed = None;
                            self.zone_dirty(id);
                        }
                    }
                    None
                }
                Owner::Screen => self.screen_input(Inp::Touch { phase, x, y }).0,
                Owner::None => None,
            },
            TouchPhase::Up | TouchPhase::Cancel => {
                let owner = core::mem::replace(&mut self.owner, Owner::None);
                match owner {
                    Owner::Zone => {
                        let id = self.pressed.take()?;
                        self.collect_zones();
                        self.zone_dirty(id);
                        if phase == TouchPhase::Up {
                            self.activate(id)
                        } else {
                            None
                        }
                    }
                    Owner::Screen => self.screen_input(Inp::Touch { phase, x, y }).0,
                    Owner::None => None,
                }
            }
        }
    }

    fn on_key(&mut self, key: Key, down: bool) -> Option<Action> {
        if self.desc.keys == Keys::None {
            return None;
        }
        let idx = match key {
            Key::A => 0,
            Key::B => 1,
            Key::C => 2,
        };
        // Keys that belong to the app on screen.
        match self.key_use(key) {
            KeyUse::Direct => {
                let was = core::mem::take(&mut self.keys[idx]);
                if down {
                    self.keys[idx].fwd = true;
                } else if !was.fwd {
                    return None;
                }
                let phase = if down { KeyPhase::Down } else { KeyPhase::Up };
                return Some(Action::AppKey { key, phase });
            }
            KeyUse::Click => {
                if down {
                    self.keys[idx] = KeyState {
                        down_at: Some(self.now),
                        long_fired: false,
                        fwd: false,
                    };
                    return None;
                }
                let k = core::mem::take(&mut self.keys[idx]);
                if k.down_at.is_none() || k.long_fired {
                    return None;
                }
                let phase = KeyPhase::Click;
                return Some(Action::AppKey { key, phase });
            }
            KeyUse::System => {}
        }
        // The system took over (app menu) while the app held this key: the
        // release is still the app's.
        if !down && core::mem::take(&mut self.keys[idx].fwd) {
            let phase = KeyPhase::Up;
            return Some(Action::AppKey { key, phase });
        }
        // Screens see key edges first (push-to-talk, app shortcuts).
        let (action, handled) = self.screen_input(Inp::Key { key, down });
        if handled {
            return action;
        }
        if !down {
            return None;
        }
        // Keys A/B/C: direct shortcuts.
        if self.perm.is_some() {
            return self.activate(Z_PERM + idx as u16);
        }
        let env = self.env();
        let id = match &self.ask {
            Some((_, dlg)) => dlg.keys()[idx].1,
            None => self.chrome(&env).0.keys[idx].1,
        };
        if id != 0 {
            self.activate(id)
        } else {
            None
        }
    }

    // -- wake call ----------------------------------------------------------

    /// The wake overlay is on screen (a prompt wins).
    fn wake_shown(&self) -> bool {
        self.wake.is_some() && !self.modal()
    }

    /// The overlay is on screen and counts down by itself.
    fn counting(&self) -> bool {
        self.wake_shown() && self.wake.as_ref().is_some_and(|w| w.seconds > 0)
    }

    /// The overlay card (with its margin) and the progress bar in it.
    /// Without a countdown a second line of text takes the bar's place.
    fn wake_rects(&self) -> (Rect, Rect) {
        let s = self.lay.safe;
        let counting = self.wake.as_ref().is_some_and(|w| w.seconds > 0);
        let (w, h) = ((s.w - 2 * M).min(264), 92);
        let card = Rect::new(s.cx() - w / 2, s.cy() - h / 2, w, h);
        let bar = if !counting {
            Rect::EMPTY
        } else {
            Rect::new(card.x + 14, card.bottom() - 18, card.w - 28, 6)
        };
        (card, bar)
    }

    /// Show the countdown, or withdraw it (`None`).
    fn set_wake(&mut self, w: Option<Wake>) -> Option<Action> {
        if w.is_none() && self.wake.is_none() {
            return None;
        }
        // It cannot be shown under a prompt, and must not run out unseen:
        // the station is told at once.
        if w.is_some() && self.modal() {
            self.wake = None;
            return Some(Action::WakeCallCancel);
        }
        let mut action = None;
        if w.is_some() && self.wake.is_none() {
            // A touch in progress ends here.
            match core::mem::replace(&mut self.owner, Owner::None) {
                Owner::Zone => {
                    if let Some(id) = self.pressed.take() {
                        self.collect_zones();
                        self.zone_dirty(id);
                    }
                }
                Owner::Screen => {
                    let inp = Inp::Touch {
                        phase: TouchPhase::Cancel,
                        x: 0,
                        y: 0,
                    };
                    action = self.screen_input(inp).0;
                }
                Owner::None => {}
            }
            self.keys = [KeyState::default(); 3];
            // Without a countdown the station is already at work: the
            // screen this leads to starts afresh now, so that what arrives
            // while the card shows is there when it opens.
            match &w {
                Some(w) if w.seconds > 0 => {}
                Some(w) if w.kind == WakeAction::Message => {
                    if !self.stack.contains(&Route::Chat) {
                        self.s.sessions.open(w.bot, &w.who.name);
                        self.s.chat.begin(w.bot, 0, w.who.name.clone());
                    }
                }
                Some(w) if !self.stack.contains(&Route::Call) => {
                    self.s.call.begin(w.who.name.clone());
                }
                _ => {}
            }
        }
        // (the old card and the new one may differ in size)
        self.wake_changed();
        self.wake = w;
        self.wake_changed();
        action
    }

    /// The card appeared, changed or went: repaint it, and the app under
    /// it repaints afterwards.
    fn wake_changed(&mut self) {
        self.dirty.add(self.wake_rects().0.inset(-4));
        self.expose_app();
    }

    /// The overlay is over: cancelled, or its countdown ran out — then
    /// what it announced comes up.
    fn end_wake(&mut self, go: bool) -> Action {
        let w = self.wake.take();
        self.wake_changed();
        match w {
            Some(w) if go => {
                self.wake_open(w);
                Action::WakeCallGo
            }
            _ => Action::WakeCallCancel,
        }
    }

    /// What the overlay announced comes up on top of what was showing:
    /// the call screen for the bot, or its chat.
    fn wake_open(&mut self, w: Wake) {
        let name = w.who.name;
        let route = match w.kind {
            WakeAction::Call if self.route() == Route::Call => return,
            WakeAction::Call => {
                // After a countdown the station only dials now.
                if w.seconds > 0 {
                    self.s.call.begin(name.clone());
                }
                self.call_bot = Some((w.bot, name));
                Route::Call
            }
            WakeAction::Message => {
                if self.s.chat.bot != w.bot {
                    self.s.sessions.open(w.bot, &name);
                    self.s.chat.begin(w.bot, 0, name);
                }
                Route::Chat
            }
        };
        if self.route() != route {
            self.stack.retain(|r| *r != route);
            self.stack.push(route);
        }
        self.sync_portraits();
        self.entered();
    }

    /// The dialog that asks an update question. The cautious answer comes
    /// first.
    fn ask_dialog(&self, q: &UpdateQuestion) -> Dialog {
        let t = strings(self.lang);
        let mut title = String::new();
        let mut text = String::new();
        let (icon, buttons) = match q {
            UpdateQuestion::Restart { version } => {
                let _ = write!(title, "{} {version}?", t.upd_restart_q);
                let yes = (t.upd_restart, Tone::Primary);
                (
                    Icon::Restart,
                    [Some((t.upd_later, Tone::Secondary)), Some(yes), None],
                )
            }
            UpdateQuestion::Install {
                version,
                running,
                older,
            } => {
                let _ = write!(title, "{} {version} {}", t.upd_install_q, t.upd_from_bot);
                let _ = write!(text, "{} {running}", t.upd_running);
                let mut tone = Tone::Primary;
                if *older {
                    let _ = write!(text, " · {}", t.upd_older);
                    tone = Tone::Danger;
                }
                let yes = (t.upd_install, tone);
                (
                    Icon::Download,
                    [Some((t.cancel, Tone::Secondary)), Some(yes), None],
                )
            }
            UpdateQuestion::Notice(what) => {
                // Bold where two lines hold it; small print where they do not.
                if self.lay.narrow() {
                    text.push_str(what);
                } else {
                    title.push_str(what);
                }
                (Icon::Info, [Some((t.ok, Tone::Primary)), None, None])
            }
        };
        truncate(&mut title, 200);
        truncate(&mut text, 200);
        Dialog {
            icon: Some(icon),
            title,
            text,
            buttons,
        }
    }

    fn paint_wake(&self, c: &mut Canvas<'_>, env: &Env, w: &Wake) {
        let th = self.th;
        let t = env.t;
        let (card, bar) = self.wake_rects();
        if !c.visible(card.inset(-4)) {
            return;
        }
        // A clean margin, so the rounded card sits on a known backdrop
        // whatever is underneath.
        c.fill(card.inset(-4), th.bg);
        let fill = th.surface_hi;
        if w.seconds == 0 {
            // Without a countdown the card is all the user gets as the
            // answer to the wake word: an accent border makes it stand out.
            c.round_rect(card, 16, th.accent, th.bg);
            c.round_rect(card.inset(2), 14, fill, th.accent);
        } else {
            c.round_rect(card, 16, fill, th.bg);
        }
        let (x, y) = (card.x + 14, card.y + 12);
        let msg = w.kind == WakeAction::Message;
        let mut title: String = String::new();
        let mut sub: String = String::new();
        if msg {
            c.disc(x, y, 32, th.accent, fill);
            icon(c, x + 4, y + 4, 24, Icon::Mic, th.on_accent, th.accent);
            title.push_str(t.wake_listening);
            let _ = write!(sub, "{} {}", t.wake_msg_for, w.who.name);
        } else {
            avatar::draw(c, x, y, 32, &w.who.face(th), fill);
            let _ = write!(title, "{} {}…", t.wake_calling, w.who.name);
            // The line is being set up; nobody has to wait for it.
            sub.push_str(t.wake_keep);
        }
        label(
            c,
            Rect::new(x + 42, y, card.w - 28 - 42, 32),
            &title,
            &BOLD,
            th.text,
            fill,
            Align::Left,
        );
        let mut line = Rect::new(x, y + 38, card.w - 28, 16);
        if bar.is_empty() && card.h > 80 {
            label(c, line, &sub, &SMALL, th.text, fill, Align::Left);
            line.y += 18;
        }
        label(
            c,
            line,
            t.wake_cancel_touch,
            &SMALL,
            th.text_dim,
            fill,
            Align::Left,
        );
        if !bar.is_empty() {
            // What is left of the countdown.
            let total = (w.seconds as u32 * 1000).max(1);
            let left = match w.until {
                Some(until) => until.wrapping_sub(env.now).min(total),
                None => total,
            };
            progress(c, bar, Some((left * 100 / total) as u8), env, fill);
        }
    }

    /// Who a press of `key` is for right now. System gestures are never
    /// forwarded: a key with a system long press reaches the app as a
    /// click on release (`Click`), only keys without one go edge by edge.
    fn key_use(&self, key: Key) -> KeyUse {
        if self.modal() {
            return KeyUse::System;
        }
        match self.route() {
            // Holding C opens the app menu; A and B are the app's alone.
            Route::App if self.s.app.forwards() => match key {
                Key::C => KeyUse::Click,
                _ => KeyUse::Direct,
            },
            _ => KeyUse::System,
        }
    }

    fn on_model(&mut self, m: Model) -> Option<Action> {
        let env = self.env();
        let cur = self.route();
        let mut scratch = Dirty::new(self.desc.bounds());
        // Hidden screens keep their state up to date without causing repaints.
        macro_rules! dirty_for {
            ($r:pat) => {
                if matches!(cur, $r) && !self.modal() {
                    &mut self.dirty
                } else {
                    &mut scratch
                }
            };
        }
        match m {
            Model::Status(st) => {
                if st != self.status {
                    self.status = st;
                    if self.bar_shown() {
                        self.dirty.add(self.lay.bar());
                    }
                    self.s.home.status(&st, &env, dirty_for!(Route::Home));
                }
            }
            Model::AudioLevel { mic, speaker } => match cur {
                Route::Wifi => self.s.wifi.level(mic, &env, dirty_for!(Route::Wifi)),
                Route::Chat => self.s.chat.level(mic, &env, dirty_for!(Route::Chat)),
                Route::Call => self
                    .s
                    .call
                    .level(mic, speaker, &env, dirty_for!(Route::Call)),
                _ => {}
            },
            Model::Boot(msg) => self.s.boot.set_message(msg, &env, dirty_for!(Route::Boot)),
            Model::Wifi(w) => self.s.wifi.update(w, &env, dirty_for!(Route::Wifi)),
            Model::Sonic(sm) => self.s.wifi.sonic(sm, &env, dirty_for!(Route::Wifi)),
            Model::SignIn(sm) => self.s.signin.update(sm, &env, dirty_for!(Route::SignIn)),
            Model::Skill(st) => {
                self.s.skill.update(st, &env, dirty_for!(Route::Skill));
                self.s
                    .settings
                    .set_skill(st, &env, dirty_for!(Route::Settings));
            }
            Model::Home(h) => {
                let app = h.app.as_ref().map(|a| a.name.clone());
                self.s
                    .settings
                    .set_home_app(app, &env, dirty_for!(Route::Settings));
                self.s.home.update(h, &env, dirty_for!(Route::Home));
                self.expose_app();
            }
            Model::Bots(l) => {
                self.s.bots.update(l, &env, dirty_for!(Route::Bots));
                self.sync_portraits();
            }
            Model::BotAvatar { bot, avatar } => {
                if self.s.bots.set_avatar(bot, avatar) {
                    if cur == Route::Bots && !self.modal() {
                        self.dirty.add(self.lay.body());
                    }
                    self.sync_portraits();
                }
            }
            Model::Sessions(l) => {
                self.s.sessions.update(l, &env, dirty_for!(Route::Sessions));
                self.sync_portraits();
                // A station that answers `OpenBot` with the sessions only:
                // ask for the main one.
                if cur == Route::Chat
                    && !self.s.chat.opened
                    && self.s.chat.bot == self.s.sessions.bot
                {
                    if let Some(session) = self.s.sessions.main_session() {
                        return Some(Action::OpenChat {
                            bot: self.s.chat.bot,
                            session,
                        });
                    }
                }
            }
            Model::Chat(u) => {
                let open = matches!(u, ChatUpdate::Open { .. });
                self.s.chat.update(u, &env, dirty_for!(Route::Chat));
                if open {
                    self.sync_portraits();
                }
                // (nothing navigates by itself under the wake overlay)
                if open
                    && self.wake.is_none()
                    && matches!(cur, Route::Home | Route::Bots | Route::Sessions)
                {
                    // A sessions list that never got its items was only a
                    // loading placeholder for this chat.
                    if cur == Route::Sessions && self.s.sessions.cat.items.is_empty() {
                        self.stack.pop();
                    }
                    self.stack.push(Route::Chat);
                    self.entered();
                }
            }
            Model::ShowToolRows(on) => {
                if self.s.chat.show_tools != on {
                    self.s.chat.show_tools = on;
                    self.s.chat.refresh(&env, dirty_for!(Route::Chat));
                }
            }
            Model::Dictation(dm) => self.s.chat.dictation(dm, &env, dirty_for!(Route::Chat)),
            Model::Call(cm) => self.s.call.update(cm, &env, dirty_for!(Route::Call)),
            Model::Caption(cap) => self.s.call.caption(cap, &env, dirty_for!(Route::Call)),
            // (the caption shows what was heard: nothing marks the cut on this screen)
            Model::CallCut => {}
            Model::Remote(act) => self.on_remote(act),
            Model::Permission(req) => {
                if req != self.perm {
                    self.perm = req.map(|mut r| {
                        truncate(&mut r.detail, 400);
                        r
                    });
                    self.entered();
                    // The prompt wins: a countdown it would hide is over.
                    if self.perm.is_some() && self.wake.take().is_some() {
                        return Some(Action::WakeCallCancel);
                    }
                }
            }
            Model::Settings(sm) => self
                .s
                .settings
                .update(sm, &env, dirty_for!(Route::Settings)),
            Model::Toast(kind, text) => {
                let ic = match kind {
                    ToastKind::Info => Icon::Info,
                    ToastKind::Ok => Icon::CheckCircle,
                    ToastKind::Error => Icon::Error,
                };
                self.set_toast(Some(Toast {
                    icon: ic,
                    kind,
                    text,
                    until: self.now.wrapping_add(TOAST_MS),
                }));
            }
            Model::App(Some(app)) => {
                self.s
                    .settings
                    .set_app(Some(app.name.clone()), &env, dirty_for!(Route::Settings));
                if self.s.app.update(Some(app), &env, dirty_for!(Route::App)) {
                    self.expose_app();
                }
            }
            Model::App(None) => self.forget_app(),
            Model::UtcOffset(minutes) => {
                self.s
                    .settings
                    .set_utc_offset(minutes, &env, dirty_for!(Route::Settings))
            }
            Model::WakeWord(wake) => {
                self.s
                    .settings
                    .set_wake_word(wake, &env, dirty_for!(Route::Settings))
            }
            Model::WakeListening(on) => {
                if on != self.listening {
                    self.listening = on;
                    if self.bar_shown() {
                        self.dirty.add(self.lay.bar());
                    }
                }
            }
            Model::Update(u) => {
                // A download shows as a note in the bar.
                let pct = match u.as_ref().map(|u| &u.state) {
                    Some(UpdateState::Downloading { percent, .. }) => Some(*percent),
                    _ => None,
                };
                if pct != self.updating {
                    self.updating = pct;
                    if self.bar_shown() {
                        self.dirty.add(self.lay.bar());
                    }
                }
                self.s
                    .settings
                    .set_update(u, &env, dirty_for!(Route::Settings));
            }
            Model::UpdateAsk(q) => {
                if q.as_ref() != self.ask.as_ref().map(|a| &a.0) {
                    self.ask = q.map(|q| {
                        let dlg = self.ask_dialog(&q);
                        (q, dlg)
                    });
                    self.entered();
                    // As with a permission prompt: an overlay it would
                    // hide is over.
                    if self.ask.is_some() && self.wake.take().is_some() {
                        return Some(Action::WakeCallCancel);
                    }
                }
            }
            Model::WakeProceed => {
                if let Some(w) = self.wake.take() {
                    self.wake_changed();
                    let live = w.kind == WakeAction::Call;
                    self.wake_open(w);
                    if live {
                        // "You are live": the call screen says so for a
                        // second.
                        self.s.call.go = Some(self.now.wrapping_add(GO_MS));
                    }
                }
            }
            // (push-to-talk is the paper frontend's)
            Model::Talk(_) => {}
            Model::WakeCall(call) => {
                let wake = call.map(|c| Wake {
                    bot: c.bot,
                    who: self.s.bots.portrait(c.bot, &c.name),
                    kind: c.kind,
                    seconds: c.seconds,
                    until: None,
                });
                return self.set_wake(wake);
            }
        }
        None
    }

    fn set_toast(&mut self, t: Option<Toast>) {
        if let Some(old) = &self.toast {
            self.dirty.add(toast_rect(&self.lay, &old.text));
        }
        self.toast = t.map(|mut t| {
            truncate(&mut t.text, 160);
            t
        });
        if let Some(new) = &self.toast {
            self.dirty.add(toast_rect(&self.lay, &new.text));
        }
        self.expose_app();
    }

    /// Whatever was drawn over the app surface is gone or new: the app
    /// repaints.
    fn expose_app(&mut self) {
        if matches!(self.route(), Route::Home | Route::App) {
            self.app_gen = self.app_gen.wrapping_add(1);
        }
    }

    /// The bot's activity on the station: an icon in the status bar for
    /// as long as it lasts, and a banner inside the bar that says what it
    /// is. Nothing is painted outside the bar, so dialogs, sheets, page
    /// content and fullscreen apps are never covered.
    fn on_remote(&mut self, act: RemoteActivity) {
        let t = strings(self.lang);
        let was = self.remote;
        let bar = self.bar_shown();
        let (icon, prefix, detail) = match &act {
            RemoteActivity::Idle => {
                self.remote = false;
                if was && bar {
                    self.dirty.add(self.lay.bar());
                }
                // Let the last message linger briefly.
                if let Some(b) = self.banner.as_mut() {
                    b.until = self.now.wrapping_add(BANNER_LINGER_MS);
                }
                return;
            }
            RemoteActivity::Exec(s) => (Icon::Terminal, t.remote_exec, s.as_str()),
            RemoteActivity::Read(s) => (Icon::Folder, t.remote_read, s.as_str()),
            RemoteActivity::Upload(s) => (Icon::Upload, t.remote_upload, s.as_str()),
            RemoteActivity::Download(s) => (Icon::Download, t.remote_download, s.as_str()),
            RemoteActivity::Screen => (Icon::Touch, t.remote_screen, ""),
        };
        self.remote = true;
        let mut text = String::new();
        let _ = write!(text, "{prefix} {detail}");
        let mut text = String::from(text.trim_end());
        truncate(&mut text, 160);
        let until = self.now.wrapping_add(BANNER_MS);
        // The same news again only keeps the banner up.
        let same = was && self.banner.as_ref().is_some_and(|b| b.text == text);
        self.banner = Some(Banner { icon, text, until });
        if bar && !same {
            self.dirty.add(self.lay.bar());
        }
    }

    // -- rendering ----------------------------------------------------------

    /// Paint everything that changed since the last call into `target` and
    /// return the dirty rectangles (to flush to the panel). The rectangles
    /// are disjoint; an empty set means nothing was drawn.
    pub fn render<D: DrawTarget<Color = Rgb565>>(
        &mut self,
        target: &mut D,
    ) -> Result<Dirty, D::Error> {
        let dirty = core::mem::replace(&mut self.dirty, Dirty::new(self.desc.bounds()));
        if dirty.is_empty() {
            return Ok(dirty);
        }
        self.collect_zones();
        let env = self.env();
        let mut surface = Target::new(target);
        for r in dirty.rects() {
            let mut c = Canvas::new(&mut surface, *r, self.th);
            self.paint(&mut c, &env);
        }
        if let Some((app, _)) = self.app_rect(&env) {
            if dirty.rects().iter().any(|r| r.intersects(&app)) {
                self.app_gen = self.app_gen.wrapping_add(1);
            }
        }
        surface.finish()?;
        Ok(dirty)
    }

    fn paint(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = self.th;
        let (full, safe) = (self.lay.full, self.lay.safe);
        if safe != full {
            // Margins around the safe area (rounded-corner panels).
            c.fill(Rect::new(full.x, full.y, full.w, safe.y - full.y), th.bg);
            c.fill(
                Rect::new(full.x, safe.bottom(), full.w, full.bottom() - safe.bottom()),
                th.bg,
            );
            c.fill(Rect::new(full.x, safe.y, safe.x - full.x, safe.h), th.bg);
            c.fill(
                Rect::new(safe.right(), safe.y, full.right() - safe.right(), safe.h),
                th.bg,
            );
        }
        let (ch, back) = self.chrome(env);
        let mut chip: Buf<8> = Buf::new();
        if let Some(pct) = self.updating {
            let _ = write!(chip, "{pct} %");
        }
        let chip = chip.as_str();
        if let Some(req) = &self.perm {
            let title = if self.perm_compact() {
                perm_kind(env, req.kind)
            } else {
                env.t.perm_title
            };
            let bar = Chrome {
                gear: false,
                ..Chrome::titled(title)
            };
            // No banner here: the bar's title belongs to the prompt.
            status_bar(
                c,
                env,
                &self.status,
                &bar,
                false,
                self.remote,
                None,
                self.listening,
                chip,
            );
            self.paint_permission(c, env, req);
        } else if let Some((_, dlg)) = &self.ask {
            let bar = Chrome::titled(env.t.upd_title);
            status_bar(
                c,
                env,
                &self.status,
                &bar,
                false,
                self.remote,
                None,
                self.listening,
                chip,
            );
            dlg.draw(c, self.lay.body(), env);
        } else {
            if ch.bar {
                let banner = self.banner.as_ref().map(|b| (b.icon, b.text.as_str()));
                status_bar(
                    c,
                    env,
                    &self.status,
                    &ch,
                    back,
                    self.remote,
                    banner,
                    self.listening,
                    chip,
                );
            }
            self.s.get(self.route()).draw(c, env);
            if ch.has_hints() {
                key_hints(c, env, &ch.keys);
            }
            if let Some(w) = &self.wake {
                self.paint_wake(c, env, w);
            }
        }
        if let Some(t) = &self.toast {
            let tint = match t.kind {
                ToastKind::Ok => th.ok,
                ToastKind::Error => th.danger,
                ToastKind::Info => th.accent,
            };
            toast(c, toast_rect(&self.lay, &t.text), t.icon, tint, &t.text);
        }
    }

    /// Small screens: the request kind moves into the status bar so the
    /// detail keeps its room.
    /// Content area and the three answer buttons of the permission card.
    /// Side by side, each button is as wide as its label needs ("Deny" is
    /// short, "Always allow" is long) plus an equal share of what is left.
    fn perm_rects(&self) -> (Rect, [Rect; 3]) {
        let t = strings(self.lang);
        let (content, mut rects) = button_row(self.lay.body(), 3, &self.lay);
        if rects[0].y == rects[1].y {
            let gap = rects[1].x - rects[0].right();
            let total = rects[2].right() - rects[0].x - 2 * gap;
            let want = [t.perm_deny, t.perm_once, t.perm_always].map(|l| measure(&LABEL, l) + 24);
            let spare = total - want.iter().sum::<i32>();
            if spare >= 0 {
                let (mut x, end) = (rects[0].x, rects[2].right());
                for (i, r) in rects.iter_mut().enumerate() {
                    // The last one takes the rounding remainder.
                    let w = if i == 2 { end - x } else { want[i] + spare / 3 };
                    *r = Rect::new(x, r.y, w, r.h);
                    x += w + gap;
                }
            }
        }
        (content, rects)
    }

    fn perm_compact(&self) -> bool {
        button_row(self.lay.body(), 3, &self.lay).0.h < 90
    }

    fn paint_permission(&self, c: &mut Canvas<'_>, env: &Env, req: &PermissionRequest) {
        let th = self.th;
        let t = env.t;
        let body = self.lay.body();
        c.fill(body, th.bg);
        let (content, rects) = self.perm_rects();
        let compact = self.perm_compact();
        // After the app's permission card: a raised card with a small
        // header, the question in bold, the command in a chip, and the
        // answers along the bottom — "Allow once" is the primary one.
        let card = if compact { th.bg } else { th.surface };
        if card != th.bg {
            c.round_rect(body.inset(4), 18, card, th.bg);
        }
        let x = content.x + M + 6;
        let w = content.w - 2 * M - 12;
        let mut y = content.y + 8;
        if !compact {
            icon(c, x, y, 16, Icon::Shield, th.text_dim, card);
            label(
                c,
                Rect::new(x + 22, y, w - 22, 16),
                t.perm_header,
                &SMALL,
                th.text_dim,
                card,
                Align::Left,
            );
            y += 22;
            let q = match req.kind {
                PermissionKind::Exec => t.perm_q_exec,
                PermissionKind::Read => t.perm_q_read,
                PermissionKind::Write => t.perm_q_write,
                PermissionKind::Screen => t.perm_q_screen,
                PermissionKind::Audio => t.perm_q_audio,
            };
            let m = draw_para(
                c,
                x,
                y,
                w,
                &Para::plain(q, &BOLD).lines(title_lines(body.w)),
                &Colors::on(th, th.text, card),
            );
            y += m.h + 8;
        }
        let room = content.bottom() - y - 4;
        if room >= MONO.line_height() + 10 && !req.detail.is_empty() {
            let lines = ((room - 12) / MONO.line_height()).min(8) as u16;
            let para = Para {
                text: &req.detail,
                fonts: Fonts::one(&MONO),
                md: false,
                max_lines: lines,
                align: Align::Left,
                tight: false,
            };
            let h = measure_para(&para, w - 20).h + 12;
            let chip = Rect::new(x, y, w, h);
            let fill = th.surface_hi;
            c.round_rect(chip, 10, fill, card);
            // The app prints the command in green.
            draw_para(
                c,
                x + 10,
                y + 6,
                w - 20,
                &para,
                &Colors::on(th, th.ok, fill),
            );
        } else if room >= SMALL.line_height() {
            label(
                c,
                Rect::new(x, y, w, 16),
                &req.detail,
                &SMALL,
                th.text_dim,
                card,
                Align::Left,
            );
        }
        let labels = [
            (t.perm_deny, Tone::Quiet),
            (t.perm_once, Tone::Primary),
            (t.perm_always, Tone::Secondary),
        ];
        let font = label_font(labels.iter().map(|l| l.0), rects[0].w);
        for (i, (text, tone)) in labels.iter().enumerate() {
            button_in(
                c,
                rects[i],
                text,
                None,
                *tone,
                env.held(Z_PERM + i as u16),
                card,
                Some(font),
            );
        }
    }
}

fn perm_kind(env: &Env, kind: PermissionKind) -> &'static str {
    let t = env.t;
    match kind {
        PermissionKind::Exec => t.perm_exec,
        PermissionKind::Read => t.perm_read,
        PermissionKind::Write => t.perm_write,
        PermissionKind::Screen => t.perm_screen,
        PermissionKind::Audio => t.perm_audio,
    }
}

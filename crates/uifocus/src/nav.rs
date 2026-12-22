//! Navigation: intents move [`Screen`] and emit `uimodel::Action`s; the backend's models and
//! the timers do the rest (the e-paper profile's navigation, for any number of keys, a knob
//! and taps on items).
//!
//! One action per event goes back to the station; more wait in a queue and leave with the
//! next tick, which [`Core::tick_interval_ms`] asks for at once.

use alloc::string::String;

use uimodel::{
    Action, CallPhase, ChatUpdate, CloudState, Event, Key, KeyPhase, Keys, Listing, Model,
    PermissionMode, PermissionReply, Route, SonicModel, TalkModel, ToastKind, UpdateMode,
    UpdateQuestion, WakeAction, WakeSensitivity, WifiModel,
};

use crate::content::{self, Row};
use crate::gesture::{reached, Gesture, LONG_MS};
use crate::input::{self, Intent, Want};
use crate::transcript::Paged;
use crate::{Ask, Call, ChatAt, Core, Dict, Redraw, Screen};

/// A toast stays this long.
pub const TOAST_MS: u32 = 4_000;
/// "Call ended" goes back by itself after this.
pub const ENDED_MS: u32 = 3_000;
/// The call's clock steps this often.
pub const CALL_TICK_MS: u32 = 1_000;
/// Push-to-talk: a hold shorter than this is dropped (≈ 400 ms of recording).
pub const TALK_MIN_HOLD_MS: u32 = 1_000;
/// Push-to-talk: the recording is sent when it is this long, as if released.
pub const TALK_MAX_MS: u32 = 20_000;
/// The answer stays on the glass this long without a press.
pub const TALK_QUIET_MS: u32 = 120_000;
/// "Didn't catch that" / "No connection" stays this long.
pub const TALK_FAILED_MS: u32 = 3_000;

/// Push-to-talk from the frontend's side.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct TalkHold {
    /// An exchange is on the glass: backend updates are shown.
    open: bool,
    /// The key-down of the hold that records.
    down_at: Option<u32>,
}

/// When something happens by time alone (each `None` or a deadline).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Timers {
    toast: Option<u32>,
    call: Option<u32>,
    /// The dictation's clock steps.
    dict: Option<u32>,
    ended: Option<u32>,
    talk_limit: Option<u32>,
    talk_quiet: Option<u32>,
    wake_go: Option<u32>,
}

/// Take a deadline that has come.
fn take_due(slot: &mut Option<u32>, now: u32) -> Option<u32> {
    let at = (*slot).filter(|&at| reached(now, at))?;
    *slot = None;
    Some(at)
}

/// `cur` moved one step over `count` items, wrapping at both ends.
fn step(cur: usize, count: usize, next: bool) -> usize {
    if count == 0 {
        return 0;
    }
    let cur = cur.min(count - 1);
    if next {
        (cur + 1) % count
    } else {
        (cur + count - 1) % count
    }
}

impl Core {
    // ------------------------------------------------------------------ the station's side

    /// Feed one event stamped with the time it happened; at most one action back. Touches are
    /// the profile's: it hands what they mean to [`Core::intent`].
    pub fn handle_at(&mut self, now: u32, ev: Event) -> Option<uimodel::Action> {
        self.advance(now);
        match ev {
            Event::Tick(_) | Event::Touch { .. } => {}
            Event::Key { key, down } => self.key(now, key, down),
            Event::Go(route) => {
                self.go(route);
                self.redraw = Redraw::All;
            }
            Event::Model(m) => self.model(m),
        }
        self.sync();
        self.out.pop_front()
    }

    /// Let time pass.
    pub fn tick(&mut self, now: u32) -> Option<uimodel::Action> {
        self.advance(now);
        self.sync();
        self.out.pop_front()
    }

    /// An intent at `now` (a profile's touch); the action, if one is due.
    pub fn intent_at(&mut self, now: u32, i: Intent) -> Option<uimodel::Action> {
        self.advance(now);
        self.intent(i, now);
        self.sync();
        self.out.pop_front()
    }

    /// Queue an action of the profile's own (a touch for an app).
    pub fn emit(&mut self, a: uimodel::Action) {
        self.out.push_back(a);
    }

    /// When the frontend wants a tick, or `None`.
    pub fn tick_interval_ms(&self) -> Option<u32> {
        if !self.out.is_empty() {
            return Some(0);
        }
        let t = &self.t;
        [
            self.rec.next_deadline(),
            t.toast,
            t.call,
            t.dict,
            t.ended,
            t.talk_limit,
            t.talk_quiet,
            t.wake_go,
        ]
        .into_iter()
        .flatten()
        .map(|at| (at.wrapping_sub(self.now) as i32).max(0) as u32)
        .min()
    }

    /// The screen on top, as the station names it.
    pub fn route(&self) -> Route {
        match self.screen {
            Screen::Boot => Route::Boot,
            Screen::Buttons { .. } if self.stack.is_empty() => Route::Wifi,
            Screen::Wifi { .. } => Route::Wifi,
            Screen::SignIn { .. } => Route::SignIn,
            Screen::Skill { .. } => Route::Skill,
            Screen::Home { .. } | Screen::Talk => Route::Home,
            Screen::Bots { .. } => Route::Bots,
            Screen::Chat(_) => Route::Chat,
            Screen::Call { .. } => Route::Call,
            Screen::App => Route::App,
            Screen::Buttons { .. }
            | Screen::Settings { .. }
            | Screen::Volume
            | Screen::Brightness
            | Screen::TimeZone { .. }
            | Screen::About { .. }
            | Screen::SkillPage { .. }
            | Screen::Account { .. }
            | Screen::Ask { .. } => Route::Settings,
        }
    }

    /// A permission prompt or an update question is up (it takes the input).
    pub fn dialog(&self) -> bool {
        self.data.permission.is_some() || self.data.update_ask.is_some()
    }

    /// The call is over (or there is none).
    pub fn call_over(&self) -> bool {
        self.data
            .call
            .as_ref()
            .is_none_or(|c| matches!(c.model.phase, CallPhase::Ended(_)))
    }

    /// The bot has the call's turn (a press interrupts it).
    fn bot_talks(&self) -> bool {
        matches!(
            self.data.call.as_ref().map(|c| c.model.phase),
            Some(CallPhase::Thinking | CallPhase::Speaking)
        )
    }

    /// Lay the chat out again where it changed.
    pub(crate) fn sync(&mut self) {
        if core::mem::take(&mut self.chat_stale) {
            self.transcript.sync(&self.data.chat, self.data.show_tools);
        }
    }

    // ---------------------------------------------------------------------------- time

    fn advance(&mut self, now: u32) {
        if reached(now, self.now) {
            self.now = now;
        }
        for g in self.rec.tick(now) {
            self.gesture(g, now);
        }
        let now = self.now;
        if take_due(&mut self.t.toast, now).is_some() {
            self.data.toast = None;
            self.redraw = Redraw::All;
        }
        if let Some(at) = take_due(&mut self.t.call, now) {
            if let Some(call) = &mut self.data.call {
                if let Some(since) = call.since {
                    call.secs = now.wrapping_sub(since) / 1000;
                    self.t.call = Some(at.wrapping_add(CALL_TICK_MS));
                    self.redraw = Redraw::All;
                }
            }
        }
        if let Some(at) = take_due(&mut self.t.dict, now) {
            if let Dict::Recording(_) = self.data.dict {
                self.t.dict = Some(at.wrapping_add(CALL_TICK_MS));
                self.redraw = self.redraw.max(Redraw::Meter);
            }
        }
        if take_due(&mut self.t.ended, now).is_some() && matches!(self.screen, Screen::Call { .. })
        {
            self.leave_call();
        }
        if take_due(&mut self.t.talk_limit, now).is_some() && self.talk.down_at.take().is_some() {
            self.talk_end();
        }
        if take_due(&mut self.t.talk_quiet, now).is_some() && self.screen == Screen::Talk {
            self.close_talk();
        }
        if take_due(&mut self.t.wake_go, now).is_some() {
            if let Some(w) = self.data.wake_call.take() {
                self.emit(Action::WakeCallGo);
                if w.kind == WakeAction::Call {
                    self.start_call(w.name, Some(w.bot));
                }
                self.redraw = Redraw::All;
            }
        }
    }

    fn toast(&mut self, kind: ToastKind, text: &str) {
        self.data.toast = Some((kind, text.into()));
        self.t.toast = Some(self.now.wrapping_add(TOAST_MS));
    }

    // ---------------------------------------------------------------------------- keys

    fn key(&mut self, t: u32, key: Key, down: bool) {
        if down && self.data.toast.take().is_some() {
            // (any press dismisses it, and still does what it does)
            self.t.toast = None;
            self.redraw = Redraw::All;
        }
        let bind = input::bind(self.keys, key, self.want());
        for g in self.rec.edge(t, key, down, bind) {
            self.gesture(g, t);
        }
    }

    /// What the screen asks of the keys now.
    fn want(&self) -> Want {
        if self.data.wake_call.is_some() || self.screen == Screen::Talk {
            return Want {
                eager: true,
                back: false,
            };
        }
        if self.dialog() {
            return Want {
                eager: false,
                back: true,
            };
        }
        match &self.screen {
            Screen::Boot | Screen::App | Screen::Home { .. } => Want::default(),
            Screen::Call { .. } if self.bot_talks() => Want {
                eager: true,
                back: true,
            },
            Screen::Wifi { .. } | Screen::Buttons { .. } => Want {
                eager: false,
                back: true,
            },
            _ => Want {
                eager: false,
                back: true,
            },
        }
    }

    fn gesture(&mut self, g: Gesture, t: u32) {
        let key = match g {
            Gesture::Press(k)
            | Gesture::Single(k)
            | Gesture::Double(k)
            | Gesture::Long(k)
            | Gesture::LongUp(k) => k,
        };
        if self.data.wake_call.is_some() && !matches!(g, Gesture::LongUp(_)) {
            // any press cancels the card; the rest of the press is nothing
            self.rec.swallow(key);
        }
        if let Some(i) = input::intent(self.keys, g) {
            self.intent(i, t);
        }
    }

    /// Do what the user asked for.
    pub fn intent(&mut self, i: Intent, t: u32) {
        self.redraw = Redraw::All;
        if i == Intent::HoldUp {
            return self.hold_up(t);
        }
        if self.data.wake_call.take().is_some() {
            self.t.wake_go = None;
            return self.emit(Action::WakeCallCancel);
        }
        if i == Intent::Hold {
            return self.hold();
        }
        if self.dialog() {
            return self.dialog_nav(i);
        }
        self.nav(i);
    }

    /// The focus moved by `i` over `count` items (`Next` / `Prev`); true if it did.
    fn move_focus(&mut self, i: Intent, count: usize) -> bool {
        let next = match i {
            Intent::Next => true,
            Intent::Prev => false,
            _ => return false,
        };
        if let Some(f) = self.screen.focus_mut() {
            *f = step(*f, count, next);
        }
        true
    }

    /// The focus after a `Pick`, or the focused item: the item to act on.
    fn picked(&mut self, i: Intent, count: usize) -> Option<usize> {
        let f = match i {
            Intent::Pick(n) => {
                if let Some(f) = self.screen.focus_mut() {
                    *f = n;
                }
                n
            }
            Intent::Select => self.screen.focus()?,
            _ => return None,
        };
        (f < count).then_some(f)
    }

    // ------------------------------------------------------------------------ screens

    /// Open `s` on top of the current screen.
    fn enter(&mut self, s: Screen) {
        let old = core::mem::replace(&mut self.screen, s);
        self.stack.push(old);
    }

    /// One level up.
    fn back(&mut self) {
        self.screen = match self.stack.pop() {
            Some(Screen::Home { .. }) | None => Screen::Home { focus: 0 },
            Some(s) => s,
        };
    }

    fn home(&mut self) {
        self.stack.clear();
        self.screen = Screen::Home { focus: 0 };
    }

    fn nav(&mut self, i: Intent) {
        let from_below = !self.stack.is_empty();
        match self.screen.clone() {
            Screen::Boot => {}
            Screen::Buttons { page } => match i {
                Intent::Next if self.buttons_pages > 1 => {
                    self.screen = Screen::Buttons {
                        page: (page + 1) % self.buttons_pages,
                    }
                }
                Intent::Prev if self.buttons_pages > 1 => {
                    self.screen = Screen::Buttons {
                        page: (page + self.buttons_pages - 1) % self.buttons_pages,
                    }
                }
                Intent::Select | Intent::Pick(_) | Intent::Back if from_below => self.back(),
                Intent::Select | Intent::Pick(_) => {
                    self.screen = Screen::Wifi {
                        focus: 0,
                        sonic: false,
                    }
                }
                _ => {}
            },
            Screen::Wifi { focus, sonic } => self.wifi_nav(i, focus, sonic, from_below),
            Screen::SignIn { code_page } => {
                let code = matches!(self.data.signin, Some(uimodel::SignInModel::Code { .. }));
                match i {
                    Intent::Next | Intent::Prev if code && self.signin_pages => {
                        self.screen = Screen::SignIn {
                            code_page: !code_page,
                        }
                    }
                    Intent::Back | Intent::Pick(1) => self.open_wifi(),
                    Intent::Select | Intent::Pick(_) => self.emit(Action::SignInStart),
                    _ => {}
                }
            }
            Screen::Skill { .. } => {
                let opts = content::skill_offer_options(&self.data.skill);
                if self.move_focus(i, opts.len()) {
                    return;
                }
                if i == Intent::Back {
                    return self.emit(Action::SkillSkip);
                }
                match self.picked(i, opts.len()).map(|f| opts[f]) {
                    Some("Yes" | "Retry") => self.emit(Action::SkillInstall),
                    Some(_) => self.emit(Action::SkillSkip),
                    None => {}
                }
            }
            Screen::Home { .. } => {
                if self.move_focus(i, content::HOME.len()) {
                    return;
                }
                match self.picked(i, content::HOME.len()) {
                    Some(0) => self.open_list(),
                    Some(1) => self.open_main_chat(),
                    Some(_) => {
                        self.enter(Screen::Settings { focus: 0 });
                        self.emit(Action::LoadSettings);
                    }
                    None => {}
                }
            }
            Screen::Bots { .. } => {
                let entries = content::entries(&self.data);
                if self.move_focus(i, entries.len()) {
                    return;
                }
                if i == Intent::Back {
                    return self.back();
                }
                if !matches!(i, Intent::Select | Intent::Pick(_)) {
                    return;
                }
                match self.picked(i, entries.len()).map(|f| entries[f].clone()) {
                    None => {
                        if !matches!(self.data.bots, Some(Listing::Loading)) {
                            self.emit(Action::LoadBots);
                            self.data.bots = Some(Listing::Loading);
                        }
                    }
                    Some(e) => self.open_chat(e.bot, e.session, e.name),
                }
            }
            Screen::Chat(at) => self.chat_nav(i, at),
            Screen::Call { focus } => self.call_nav(i, focus),
            Screen::Talk => self.talk_nav(),
            Screen::Settings { .. } => {
                let rows = content::settings_rows(&self.data, self.keys);
                if self.move_focus(i, rows.len()) {
                    return;
                }
                if i == Intent::Back {
                    return self.back();
                }
                if let Some(f) = self.picked(i, rows.len()) {
                    self.settings_select(rows[f].0);
                }
            }
            Screen::Volume | Screen::Brightness => {
                let vol = self.screen == Screen::Volume;
                let s = &mut self.data.settings;
                let v = if vol { s.volume } else { s.brightness }.min(100);
                let v = match i {
                    Intent::Next if v >= 100 => 0,
                    Intent::Next => (v / 10 + 1) * 10,
                    Intent::Prev => v.saturating_sub(10).div_ceil(10) * 10,
                    _ => return self.back(),
                };
                let v = v.min(100);
                if vol {
                    s.volume = v;
                    self.emit(Action::SetVolume(v));
                } else {
                    // (the darkest step still shows the screen)
                    let v = v.max(10);
                    s.brightness = v;
                    self.emit(Action::SetBrightness(v));
                }
            }
            Screen::TimeZone { .. } => {
                if self.move_focus(i, content::UTC_OFFSETS.len()) {
                    return;
                }
                if i == Intent::Back {
                    return self.back();
                }
                if let Some(f) = self.picked(i, content::UTC_OFFSETS.len()) {
                    let off = content::UTC_OFFSETS[f];
                    self.data.utc_offset = off;
                    self.emit(Action::SetUtcOffset(off));
                    self.back();
                }
            }
            Screen::About { .. } => {
                let rows = content::about_rows(&self.data);
                if self.move_focus(i, rows.len()) {
                    return;
                }
                if i == Intent::Back {
                    return self.back();
                }
                match self.picked(i, rows.len()).and_then(|f| rows[f].2) {
                    Some("Check") => self.emit(Action::UpdateCheckNow),
                    Some("Restart") => self.emit(Action::UpdateRestart(true)),
                    Some("Install") => self.emit(Action::UpdateReinstall),
                    Some("Change") => {
                        if let Some(u) = &mut self.data.update {
                            u.candidates = !u.candidates;
                            let on = u.candidates;
                            self.emit(Action::SetUpdateCandidates(on));
                        }
                    }
                    // (a row without an action: the last one leads back)
                    _ if self.keys == Keys::One => self.back(),
                    _ => {}
                }
            }
            Screen::SkillPage { .. } => {
                let opts = content::skill_options(&self.data.skill);
                // (one key: a last option leads back)
                let n = opts.len() + usize::from(self.keys == Keys::One);
                if self.move_focus(i, n) {
                    return;
                }
                if i == Intent::Back {
                    return self.back();
                }
                match self.picked(i, n).map(|f| opts.get(f).copied()) {
                    Some(Some("Remove")) => self.emit(Action::SkillRemove),
                    Some(Some(_)) => self.emit(Action::SkillInstall),
                    Some(None) => self.back(),
                    None => {}
                }
            }
            Screen::Account { .. } => match i {
                Intent::Back => self.back(),
                Intent::Select | Intent::Pick(_) => self.enter(Screen::Ask {
                    ask: Ask::SignOut,
                    focus: 0,
                }),
                _ => {}
            },
            Screen::Ask { ask, .. } => {
                let n = content::ask_options(&ask).len();
                if self.move_focus(i, n) {
                    return;
                }
                if i == Intent::Back {
                    return self.back();
                }
                if let Some(f) = self.picked(i, n) {
                    self.ask_select(ask, f);
                }
            }
            Screen::App => {
                let key = match i {
                    Intent::Next | Intent::Prev => Key::A,
                    Intent::Select | Intent::Pick(_) => Key::B,
                    _ => Key::C,
                };
                self.emit(Action::AppKey {
                    key,
                    phase: KeyPhase::Click,
                });
            }
        }
    }

    fn open_wifi(&mut self) {
        self.enter(Screen::Wifi {
            focus: 0,
            sonic: false,
        });
        self.emit(Action::WifiScan);
    }

    fn wifi_nav(&mut self, i: Intent, focus: usize, sonic: bool, from_below: bool) {
        let set = |c: &mut Self, focus: usize, sonic: bool| {
            if sonic {
                // (a new session: the last one's code is no use)
                c.data.sonic_url = None;
                c.data.sonic_qr = None;
                c.data.sonic = None;
            }
            c.screen = Screen::Wifi { focus, sonic }
        };
        if sonic {
            if matches!(i, Intent::Back | Intent::Select | Intent::Pick(_)) {
                self.emit(Action::WifiCancel);
                set(self, focus, false);
            }
            return;
        }
        match self.data.wifi.clone() {
            Some(WifiModel::Networks(nets)) => {
                if self.move_focus(i, nets.len() + 1) {
                    return;
                }
                if i == Intent::Back {
                    if from_below {
                        self.back();
                    }
                    return;
                }
                let Some(f) = self.picked(i, nets.len() + 1) else {
                    return;
                };
                match nets.get(f) {
                    None => self.emit(Action::WifiScan),
                    Some(net) if from_below && (net.saved || net.connected) => {
                        self.enter(Screen::Ask {
                            ask: Ask::SavedNetwork(net.ssid.clone()),
                            focus: 0,
                        });
                    }
                    Some(net) if net.connected || net.saved || !net.secured => {
                        self.emit(Action::WifiConnect {
                            ssid: net.ssid.clone(),
                        });
                    }
                    Some(net) => {
                        self.emit(Action::WifiPasswordBySound {
                            ssid: net.ssid.clone(),
                        });
                        set(self, f, true);
                    }
                }
            }
            Some(
                WifiModel::Failed { ssid, .. }
                | WifiModel::Retrying { ssid, .. }
                | WifiModel::Rejected { ssid },
            ) => {
                let opts = content::wifi_options(self.data.wifi.as_ref());
                if self.move_focus(i, opts.len()) {
                    return;
                }
                let choice = match i {
                    Intent::Back => "Other network",
                    _ => match self.picked(i, opts.len()) {
                        Some(f) => opts[f],
                        None => return,
                    },
                };
                match choice {
                    "Other network" => {
                        self.emit(Action::WifiScan);
                        set(self, 0, false);
                    }
                    // (a stored password is tried again; a wrong new one is asked for again)
                    "Retry"
                        if matches!(
                            self.data.wifi,
                            Some(WifiModel::Failed {
                                reason: uimodel::WifiFail::WrongPassword,
                                ..
                            })
                        ) =>
                    {
                        self.emit(Action::WifiPasswordBySound { ssid });
                        set(self, 0, true);
                    }
                    "Retry" | "Try again" => self.emit(Action::WifiConnect { ssid }),
                    "New password" => {
                        self.emit(Action::WifiPasswordBySound { ssid });
                        set(self, 0, true);
                    }
                    _ => {}
                }
            }
            Some(WifiModel::Connecting { .. }) => {
                if matches!(i, Intent::Back | Intent::Select | Intent::Pick(_)) {
                    self.emit(Action::WifiCancel);
                }
            }
            Some(WifiModel::Connected { .. }) => {}
            Some(WifiModel::Scanning) | None => {
                if i == Intent::Back && from_below {
                    self.back();
                }
            }
        }
    }

    // ---------------------------------------------------------------------------- chat

    /// Paging is its own direction (a knob, a swipe): `Prev` goes up, `Next` down.
    fn pages_both_ways(&self) -> bool {
        self.keys == Keys::Knob || self.touch
    }

    fn chat_nav(&mut self, i: Intent, at: ChatAt) {
        let dict = self.data.dict.clone();
        let opts = content::chat_options(&dict);
        let chat = &self.data.chat;
        if dict == Dict::Idle && (chat.rows.is_empty() && chat.preview.is_none()) {
            // nothing to read or to answer yet: the load is retried, Back leaves
            match i {
                Intent::Back => {
                    self.emit(Action::CloseChat);
                    self.back();
                }
                Intent::Select | Intent::Pick(_) if chat.failed.is_some() => {
                    let (bot, session) = (chat.bot, chat.session);
                    self.data.chat.failed = None;
                    self.data.chat.loading = true;
                    self.emit(if session == 0 {
                        Action::OpenBot { bot }
                    } else {
                        Action::OpenChat { bot, session }
                    });
                }
                _ => {}
            }
            return;
        }
        if dict != Dict::Idle {
            // the dictation's own options
            if self.move_focus(i, opts.len()) {
                return;
            }
            if i == Intent::Back {
                return self.dict_cancel();
            }
            if let Some(f) = self.picked(i, opts.len()) {
                self.dict_option(opts[f].1);
            }
            return;
        }
        let both = self.pages_both_ways();
        match (at.view, i) {
            (_, Intent::Back) => {
                self.emit(Action::CloseChat);
                self.back();
            }
            // reading: up and down the pages, Select back to the newest
            (Some(v), Intent::Next) if !both => self.page_older(Some(v)),
            (Some(v), Intent::Next | Intent::Prev) => {
                if i == Intent::Prev {
                    self.page_older(Some(v));
                } else {
                    match self.transcript.page(Some(v), false) {
                        Paged::At(a) => self.set_chat(at.focus, Some(a)),
                        _ => self.set_chat(opts.len() - 1, None),
                    }
                }
            }
            (Some(_), _) => self.set_chat(0, None),
            // the actions; past the last (or above the first) the pages
            (None, Intent::Next) if at.focus + 1 >= opts.len() && !both => self.page_older(None),
            (None, Intent::Prev) if at.focus == 0 => self.page_older(None),
            (None, Intent::Next | Intent::Prev) => {
                let f = if i == Intent::Next {
                    (at.focus + 1).min(opts.len() - 1)
                } else {
                    at.focus.saturating_sub(1)
                };
                self.set_chat(f, None);
            }
            (None, _) => {
                if let Some(f) = self.picked(i, opts.len()) {
                    self.chat_action(f);
                }
            }
        }
    }

    fn set_chat(&mut self, focus: usize, view: Option<crate::Anchor>) {
        if let Screen::Chat(c) = &mut self.screen {
            c.focus = focus;
            c.view = view;
            if view.is_none() && !self.data.chat.more_newer {
                self.data.chat.unseen = false;
            }
        }
    }

    /// One page up from `view`: loads older rows at the top; past the oldest, back to the
    /// newest end (one key goes round).
    fn page_older(&mut self, view: Option<crate::Anchor>) {
        match self.transcript.page(view, true) {
            Paged::At(a) => self.set_chat(0, Some(a)),
            _ => {
                let chat = &self.data.chat;
                if chat.more_older && !self.older_wanted {
                    if let Some(first) = chat.rows.first() {
                        let before = first.id;
                        self.older_wanted = true;
                        self.emit(Action::ChatLoadOlder { before });
                    }
                } else if !self.older_wanted && !self.pages_both_ways() {
                    self.set_chat(0, None);
                }
            }
        }
    }

    fn chat_action(&mut self, f: usize) {
        if f == 0 {
            self.dict_option("Dictate");
        } else {
            let (bot, session) = (self.data.chat.bot, self.data.chat.session);
            let name = self.bot_name(Some(bot));
            self.emit(Action::CallStart { bot, session });
            self.start_call(name, Some(bot));
        }
    }

    fn dict_option(&mut self, what: &str) {
        let now = self.now;
        match (what, self.data.dict.clone()) {
            ("Dictate" | "Again", _) => {
                self.emit(Action::DictateStart);
                self.data.dict = Dict::Recording(now);
                self.t.dict = Some(now.wrapping_add(CALL_TICK_MS));
                self.data.mic = Default::default();
            }
            ("Done", Dict::Recording(_)) => {
                self.emit(Action::DictateStop);
                self.data.dict = Dict::Recognising;
            }
            ("Send", Dict::Result(text)) => {
                self.emit(Action::SendText(text));
                self.data.dict = Dict::Idle;
            }
            ("Cancel", _) => return self.dict_cancel(),
            _ => return,
        }
        self.set_chat(0, None);
    }

    fn dict_cancel(&mut self) {
        if matches!(self.data.dict, Dict::Recording(_) | Dict::Recognising) {
            self.emit(Action::DictateCancel);
        }
        self.data.dict = Dict::Idle;
        self.set_chat(0, None);
    }

    // ---------------------------------------------------------------------------- call

    fn call_nav(&mut self, i: Intent, focus: usize) {
        if self.call_over() {
            // anything leaves "Call ended"
            return self.leave_call();
        }
        if self.bot_talks() && matches!(i, Intent::Next | Intent::Prev | Intent::Select) {
            // (shown as cut once the station has cut it: `Model::CallCut`)
            return self.emit(Action::CallInterrupt);
        }
        let opts = content::call_options(&self.data);
        if self.move_focus(i, opts.len()) {
            return;
        }
        let what = match i {
            Intent::Back => "Hang up",
            _ => match self.picked(i, opts.len()) {
                Some(f) => opts[f].1,
                None => return,
            },
        };
        let _ = focus;
        match what {
            "Mute" | "Unmute" => {
                if let Some(c) = &mut self.data.call {
                    c.model.muted = !c.model.muted;
                    let m = c.model.muted;
                    self.emit(Action::CallMute(m));
                }
            }
            _ => {
                self.emit(Action::CallHangUp);
                self.leave_call();
            }
        }
    }

    fn leave_call(&mut self) {
        self.t.ended = None;
        self.t.call = None;
        if matches!(self.screen, Screen::Call { .. }) {
            self.back();
        }
    }

    fn settings_select(&mut self, row: Row) {
        match row {
            Row::Wifi => self.open_wifi(),
            Row::Volume => self.enter(Screen::Volume),
            Row::Brightness => self.enter(Screen::Brightness),
            Row::Wake => {
                if let Some(w) = &mut self.data.wake {
                    w.enabled = !w.enabled;
                    let on = w.enabled;
                    self.emit(Action::SetWakeWord(on));
                }
            }
            Row::WakeAction => {
                if let Some(w) = &mut self.data.wake {
                    w.action = match w.action {
                        WakeAction::Call => WakeAction::Message,
                        WakeAction::Message => WakeAction::Call,
                    };
                    let a = w.action;
                    self.emit(Action::SetWakeAction(a));
                }
            }
            Row::Sensitivity => {
                if let Some(w) = &mut self.data.wake {
                    w.sensitivity = match w.sensitivity {
                        WakeSensitivity::Relaxed => WakeSensitivity::Default,
                        WakeSensitivity::Default => WakeSensitivity::Strict,
                        WakeSensitivity::Strict => WakeSensitivity::Relaxed,
                    };
                    let s = w.sensitivity;
                    self.emit(Action::SetWakeSensitivity(s));
                }
            }
            Row::Access => {
                let next = match self.data.settings.permission {
                    // (switching to Always asks first)
                    PermissionMode::Ask => {
                        return self.enter(Screen::Ask {
                            ask: Ask::AllowAlways,
                            focus: 0,
                        })
                    }
                    PermissionMode::Always => PermissionMode::Never,
                    PermissionMode::Never => PermissionMode::Ask,
                };
                self.data.settings.permission = next;
                self.emit(Action::SetPermissionMode(next));
            }
            Row::Skill => self.enter(Screen::SkillPage { focus: 0 }),
            Row::TimeZone => {
                let focus = content::UTC_OFFSETS
                    .iter()
                    .position(|&o| o == self.data.utc_offset)
                    .unwrap_or(14);
                self.enter(Screen::TimeZone { focus });
            }
            Row::Updates => {
                if let Some(u) = &mut self.data.update {
                    u.mode = match u.mode {
                        UpdateMode::Automatic => UpdateMode::Ask,
                        UpdateMode::Ask => UpdateMode::Off,
                        UpdateMode::Off => UpdateMode::Automatic,
                    };
                    let m = u.mode;
                    self.emit(Action::SetUpdateMode(m));
                }
            }
            Row::HomeScreen => self.enter(Screen::Ask {
                ask: Ask::HomeScreen,
                focus: 0,
            }),
            Row::App => self.enter(Screen::Ask {
                ask: Ask::App,
                focus: 0,
            }),
            Row::Account => self.enter(Screen::Account { focus: 0 }),
            Row::Buttons => self.enter(Screen::Buttons { page: 0 }),
            Row::About => {
                let focus = content::about_rows(&self.data)
                    .iter()
                    .position(|r| r.2.is_some())
                    .unwrap_or(0);
                self.enter(Screen::About { focus });
            }
            Row::Restart => self.enter(Screen::Ask {
                ask: Ask::Restart,
                focus: 0,
            }),
        }
    }

    fn ask_select(&mut self, ask: Ask, focus: usize) {
        if focus == 0 {
            // the safe option
            return self.back();
        }
        match ask {
            Ask::SavedNetwork(ssid) => {
                self.emit(if focus == 1 {
                    Action::WifiConnect { ssid }
                } else {
                    Action::WifiForget { ssid }
                });
                self.back();
            }
            Ask::AllowAlways => {
                self.data.settings.permission = PermissionMode::Always;
                self.emit(Action::SetPermissionMode(PermissionMode::Always));
                self.back();
            }
            Ask::SignOut => {
                self.emit(Action::SignOut);
                self.back();
            }
            Ask::Restart => self.emit(Action::Reboot),
            Ask::HomeScreen => {
                self.emit(Action::HomeUseClock);
                self.back();
            }
            Ask::App if focus == 1 => {
                self.back();
                if self.data.app.is_some() {
                    self.enter(Screen::App);
                }
            }
            Ask::App => {
                if let Some(app) = self.data.app.take() {
                    self.emit(Action::AppStop { name: app.name });
                }
                self.back();
            }
        }
    }

    // ------------------------------------------------------------------ backend dialogs

    fn dialog_nav(&mut self, i: Intent) {
        let count = content::backend_dialog(&self.data).map_or(1, |d| d.2.len());
        let f = self.dialog_focus.min(count - 1);
        match i {
            Intent::Next => self.dialog_focus = step(f, count, true),
            Intent::Prev => self.dialog_focus = step(f, count, false),
            Intent::Back => self.dialog_reply(0),
            Intent::Pick(n) => self.dialog_reply(n.min(count - 1)),
            _ => self.dialog_reply(f),
        }
    }

    /// Answer the dialog with option `i` (0 = the safe one).
    fn dialog_reply(&mut self, i: usize) {
        self.dialog_focus = 0;
        if let Some(req) = self.data.permission.take() {
            let reply = [
                PermissionReply::Deny,
                PermissionReply::Once,
                PermissionReply::Always,
            ][i.min(2)];
            return self.emit(Action::PermissionReply { id: req.id, reply });
        }
        if let Some(q) = self.data.update_ask.take() {
            self.emit(match q {
                UpdateQuestion::Restart { .. } => Action::UpdateRestart(i == 1),
                UpdateQuestion::Install { .. } => Action::InstallAnswer(i == 1),
                UpdateQuestion::Notice(_) => Action::UpdateNoticeSeen,
            });
        }
    }

    // ------------------------------------------------------------------------ the hold

    /// The home key held: Home on the way doing the screen's Back; on Home push-to-talk.
    fn hold(&mut self) {
        if self.dialog() {
            self.dialog_reply(0);
            if matches!(self.screen, Screen::Call { .. }) && !self.call_over() {
                self.emit(Action::CallHangUp);
            }
            if self.home_ok {
                self.home();
            }
            return;
        }
        match self.screen.clone() {
            Screen::Boot => {}
            Screen::SignIn { .. } => self.open_wifi(),
            Screen::Skill { .. } => self.emit(Action::SkillSkip),
            Screen::Home { .. } | Screen::Talk => self.talk_start(),
            Screen::Call { .. } => {
                if !self.call_over() {
                    self.emit(Action::CallHangUp);
                }
                self.leave_call();
                self.home();
            }
            Screen::Chat(_) => {
                if matches!(self.data.dict, Dict::Recording(_) | Dict::Recognising) {
                    self.emit(Action::DictateCancel);
                }
                self.data.dict = Dict::Idle;
                self.emit(Action::CloseChat);
                self.home();
            }
            Screen::Wifi { sonic, .. } => {
                if sonic || matches!(self.data.wifi, Some(WifiModel::Connecting { .. })) {
                    self.emit(Action::WifiCancel);
                }
                if self.home_ok {
                    self.home();
                } else if sonic {
                    self.screen = Screen::Wifi {
                        focus: 0,
                        sonic: false,
                    };
                }
            }
            Screen::App => {
                self.emit(Action::AppHide);
                self.home();
            }
            _ if self.home_ok => self.home(),
            _ => {}
        }
    }

    // --------------------------------------------------------------------- push-to-talk

    fn talk_start(&mut self) {
        if self.data.status.cloud != CloudState::Online {
            // nothing is recorded
            return self.toast(ToastKind::Info, "Offline");
        }
        let down = self
            .rec
            .pressed_at(input::home_key(self.keys))
            .unwrap_or(self.now.wrapping_sub(LONG_MS));
        self.emit(Action::TalkStart);
        self.talk.open = true;
        self.talk.down_at = Some(down);
        self.data.talk = Some(TalkModel::Recording);
        self.data.mic = Default::default();
        self.stack.clear();
        self.screen = Screen::Talk;
        self.t.talk_limit = Some(down.wrapping_add(LONG_MS + TALK_MAX_MS));
        self.t.talk_quiet = None;
    }

    /// The home key released after its long press.
    fn hold_up(&mut self, t: u32) {
        // (the hold that records ends it, whatever is on the screen by now)
        let Some(down) = self.talk.down_at.take() else {
            return;
        };
        if t.wrapping_sub(down) >= TALK_MIN_HOLD_MS {
            return self.talk_end();
        }
        self.t.talk_limit = None;
        self.emit(Action::TalkCancel);
        if self.data.talk == Some(TalkModel::Recording) {
            self.close_talk();
            self.toast(ToastKind::Info, "Hold the key as you speak");
        }
    }

    /// The recording is over: it is sent.
    fn talk_end(&mut self) {
        self.t.talk_limit = None;
        self.emit(Action::TalkEnd);
        if self.data.talk == Some(TalkModel::Recording) {
            self.data.talk = Some(TalkModel::Recognising);
        }
        self.redraw = Redraw::All;
    }

    /// The push-to-talk screen goes: a recording that still runs is dropped.
    fn talk_drop(&mut self) {
        if core::mem::take(&mut self.talk).down_at.is_some() {
            self.emit(Action::TalkCancel);
        }
        self.data.talk = None;
        self.t.talk_limit = None;
        self.t.talk_quiet = None;
    }

    /// A press on the push-to-talk screen (eager: at the key-down).
    fn talk_nav(&mut self) {
        match self.data.talk.clone() {
            Some(TalkModel::Answering { heard, reply }) => {
                // the speech stops, the text stays
                self.emit(Action::TalkCancel);
                self.data.talk = Some(TalkModel::Answered { heard, reply });
                self.t.talk_quiet = Some(self.now.wrapping_add(TALK_QUIET_MS));
            }
            Some(TalkModel::Recognising | TalkModel::Thinking { .. }) => {
                self.emit(Action::TalkCancel);
                self.close_talk();
            }
            _ => self.close_talk(),
        }
    }

    fn close_talk(&mut self) {
        self.talk_drop();
        if self.screen == Screen::Talk {
            self.home();
        }
        // (an app came up over it)
        self.stack.retain(|s| *s != Screen::Talk);
        self.redraw = Redraw::All;
    }

    // ------------------------------------------------------------------- calls and lists

    fn bot_name(&self, bot: Option<u32>) -> String {
        let found = match &self.data.bots {
            Some(Listing::Items(bots)) => match bot {
                Some(id) => bots.iter().find(|b| b.id == id),
                None => bots.first(),
            },
            _ => None,
        };
        found.map_or_else(
            || {
                let t = &self.data.chat.title;
                if bot.is_some() && bot == Some(self.data.chat.bot) && !t.is_empty() {
                    t.clone()
                } else {
                    "Grok".into()
                }
            },
            |b| b.name.clone(),
        )
    }

    /// The call screen for a call that is being set up.
    fn start_call(&mut self, name: String, bot: Option<u32>) {
        self.data.call = Some(Call {
            name,
            bot,
            ..Call::default()
        });
        self.data.mic = Default::default();
        self.data.spk = Default::default();
        self.t.call = None;
        self.t.ended = None;
        if !matches!(self.screen, Screen::Call { .. }) {
            self.enter(Screen::Call { focus: 0 });
        }
    }

    fn open_list(&mut self) {
        self.enter(Screen::Bots { focus: 0 });
        self.emit(Action::LoadBots);
        self.sessions_todo.clear();
        self.sessions_asked = false;
        self.ask_threads();
    }

    /// Ask for the threads of every bot, one bot at a time (`Data::sessions_for`).
    fn ask_threads(&mut self) {
        if !self.sessions_asked {
            if let Some(Listing::Items(bots)) = &self.data.bots {
                self.sessions_todo = bots.iter().rev().map(|b| b.id).collect();
                self.sessions_asked = true;
            }
        }
        self.next_threads();
    }

    fn next_threads(&mut self) {
        if self.data.sessions_for.is_some() {
            return;
        }
        if let Some(bot) = self.sessions_todo.pop() {
            self.data.sessions_for = Some(bot);
            self.emit(Action::LoadSessions { bot });
        }
    }

    fn new_chat(&mut self, bot: u32, session: u32, title: String) {
        self.data.chat = crate::Chat {
            bot,
            session,
            title,
            loading: true,
            ..crate::Chat::default()
        };
        self.data.dict = Dict::Idle;
        self.older_wanted = false;
        self.chat_stale = true;
    }

    fn open_chat(&mut self, bot: u32, session: Option<u32>, title: String) {
        self.emit(match session {
            None => Action::OpenBot { bot },
            Some(session) => Action::OpenChat { bot, session },
        });
        self.new_chat(bot, session.unwrap_or(0), title);
        // (the station may answer an `OpenBot` with the bot's sessions)
        self.sessions_todo.clear();
        self.data.sessions_for = Some(bot);
        self.enter(Screen::Chat(ChatAt::default()));
    }

    fn open_main_chat(&mut self) {
        self.emit(Action::OpenMainChat);
        let name = self.bot_name(None);
        let bot = match &self.data.bots {
            Some(Listing::Items(b)) => b.first().map_or(0, |b| b.id),
            _ => 0,
        };
        self.new_chat(bot, 0, name);
        self.enter(Screen::Chat(ChatAt::default()));
    }

    // ----------------------------------------------------------------------- the station

    fn go(&mut self, route: Route) {
        if route == Route::App {
            // (on top of the current screen)
            if self.data.app.is_some() && self.screen != Screen::App {
                self.enter(Screen::App);
            }
            return;
        }
        self.stack.clear();
        self.talk_drop();
        self.t.ended = None;
        self.older_wanted = false;
        self.screen = match route {
            Route::Boot => Screen::Boot,
            Route::Wifi => {
                self.emit(Action::WifiScan);
                if !self.home_ok && !self.buttons_seen && self.keys != Keys::None && !self.touch {
                    // first run: the keys before the Wi-Fi setup
                    self.buttons_seen = true;
                    Screen::Buttons { page: 0 }
                } else {
                    Screen::Wifi {
                        focus: 0,
                        sonic: false,
                    }
                }
            }
            Route::SignIn => {
                self.home_ok = false;
                Screen::SignIn { code_page: false }
            }
            Route::Skill => Screen::Skill { focus: 0 },
            Route::Home => {
                self.home_ok = true;
                Screen::Home { focus: 0 }
            }
            Route::Bots | Route::Sessions => {
                self.screen = Screen::Home { focus: 0 };
                self.open_list();
                return;
            }
            Route::Chat => {
                self.stack.push(Screen::Home { focus: 0 });
                Screen::Chat(ChatAt::default())
            }
            Route::Call => {
                self.stack.push(Screen::Home { focus: 0 });
                Screen::Call { focus: 0 }
            }
            Route::Settings => {
                self.stack.push(Screen::Home { focus: 0 });
                self.emit(Action::LoadSettings);
                Screen::Settings { focus: 0 }
            }
            Route::App => Screen::Home { focus: 0 },
        };
    }

    /// The audio levels show on this screen.
    fn meters(&self) -> bool {
        match &self.screen {
            Screen::Wifi { sonic: true, .. } | Screen::Call { .. } | Screen::Talk => true,
            Screen::Chat(_) => matches!(self.data.dict, Dict::Recording(_)),
            _ => false,
        }
    }

    fn model(&mut self, m: Model) {
        let now = self.now;
        let mut redraw = Redraw::All;
        match m {
            Model::AudioLevel { .. } => {
                self.data.apply(m);
                redraw = if self.meters() {
                    Redraw::Meter
                } else {
                    Redraw::None
                };
            }
            Model::Call(cm) => {
                let before = self.data.call.as_ref().map(|c| c.model.phase);
                self.data.apply(Model::Call(cm));
                let live = matches!(
                    cm.phase,
                    CallPhase::Listening | CallPhase::Thinking | CallPhase::Speaking
                );
                if let Some(call) = &mut self.data.call {
                    if live && call.since.is_none() {
                        call.since = Some(now);
                        self.t.call = Some(now.wrapping_add(CALL_TICK_MS));
                    }
                }
                if let CallPhase::Ended(_) = cm.phase {
                    self.t.call = None;
                    if matches!(self.screen, Screen::Call { .. }) && before != Some(cm.phase) {
                        self.t.ended = Some(now.wrapping_add(ENDED_MS));
                    }
                }
                // (the controls change with the phase: the focus starts over)
                if before.map(|p| core::mem::discriminant(&p))
                    != Some(core::mem::discriminant(&cm.phase))
                {
                    if let Screen::Call { focus } = &mut self.screen {
                        *focus = (*focus).min(content::call_options(&self.data).len() - 1);
                    }
                }
            }
            Model::Talk(tm) => {
                if !self.talk.open {
                    // (an exchange the user closed: what comes of it is not shown)
                    return;
                }
                // While this exchange records and is recognised, the station can only say that
                // it failed: anything else is about the one before, and waited while the
                // panel was busy.
                let before = match self.data.talk {
                    Some(TalkModel::Recording) => !matches!(tm, None | Some(TalkModel::Failed(_))),
                    Some(TalkModel::Recognising) => matches!(
                        tm,
                        Some(TalkModel::Answering { .. } | TalkModel::Answered { .. })
                    ),
                    _ => false,
                };
                if before {
                    return;
                }
                match &tm {
                    None => return self.close_talk(),
                    Some(TalkModel::Failed(_)) => {
                        self.t.talk_quiet = Some(now.wrapping_add(TALK_FAILED_MS))
                    }
                    Some(TalkModel::Recording | TalkModel::Recognising) => {}
                    Some(_) => self.t.talk_quiet = Some(now.wrapping_add(TALK_QUIET_MS)),
                }
                self.data.talk = tm;
            }
            Model::Toast(kind, text) => {
                self.data.toast = Some((kind, text));
                self.t.toast = Some(now.wrapping_add(TOAST_MS));
            }
            Model::WakeCall(w) => {
                if w.is_some() && self.dialog() {
                    // (it cannot be shown under a prompt: the station is told at once)
                    self.data.wake_call = None;
                    return self.emit(Action::WakeCallCancel);
                }
                self.t.wake_go = w
                    .as_ref()
                    .filter(|w| w.seconds > 0)
                    .map(|w| now.wrapping_add(u32::from(w.seconds) * 1000));
                self.data.wake_call = w;
            }
            Model::WakeProceed => {
                if let Some(w) = self.data.wake_call.take() {
                    self.t.wake_go = None;
                    match w.kind {
                        WakeAction::Call => self.start_call(w.name, Some(w.bot)),
                        WakeAction::Message => {
                            if self.data.chat.bot != w.bot {
                                self.new_chat(w.bot, 0, w.name);
                            }
                            if !matches!(self.screen, Screen::Chat(_)) {
                                self.enter(Screen::Chat(ChatAt::default()));
                            }
                        }
                    }
                }
            }
            Model::Permission(p) => {
                let new = p.is_some() && p != self.data.permission;
                self.data.permission = p;
                if new {
                    self.dialog_focus = 0;
                    if self.data.wake_call.take().is_some() {
                        self.emit(Action::WakeCallCancel);
                    }
                }
            }
            Model::UpdateAsk(q) => {
                let new = q.is_some() && q != self.data.update_ask;
                self.data.update_ask = q;
                if new && self.data.permission.is_none() {
                    self.dialog_focus = 0;
                }
                if new && self.data.wake_call.take().is_some() {
                    self.emit(Action::WakeCallCancel);
                }
            }
            Model::App(None) => {
                self.data.app = None;
                if self.screen == Screen::App {
                    self.back();
                }
            }
            Model::Bots(b) => {
                let items = matches!(b, Listing::Items(_));
                self.data.apply(Model::Bots(b));
                if items && matches!(self.screen, Screen::Bots { .. }) {
                    self.ask_threads();
                }
            }
            Model::Sessions(l) => {
                self.data.apply(Model::Sessions(l));
                self.data.sessions_for = None;
                self.next_threads();
            }
            Model::Dictation(dm) => {
                let before = core::mem::discriminant(&self.data.dict);
                self.data.apply(Model::Dictation(dm));
                if self.data.dict == Dict::Recording(0) {
                    // (started by the station: the clock starts now)
                    self.data.dict = Dict::Recording(now);
                    self.t.dict = Some(now.wrapping_add(CALL_TICK_MS));
                }
                if before != core::mem::discriminant(&self.data.dict) {
                    if let Screen::Chat(c) = &mut self.screen {
                        c.focus = 0;
                    }
                }
            }
            Model::Chat(u) => {
                let older = matches!(u, ChatUpdate::Older { .. });
                let open = matches!(u, ChatUpdate::Open { .. });
                let reading = matches!(&self.screen, Screen::Chat(c) if c.view.is_some());
                let new_row = matches!(&u, ChatUpdate::Upsert(r)
                    if !self.data.chat.more_newer
                        && !self.data.chat.rows.iter().any(|x| x.id == r.id));
                self.data.apply(Model::Chat(u));
                self.chat_stale = true;
                self.sync();
                if reading && new_row {
                    self.data.chat.unseen = true;
                }
                if open {
                    self.older_wanted = false;
                    if let Screen::Chat(c) = &mut self.screen {
                        c.view = None;
                    }
                }
                if older && core::mem::take(&mut self.older_wanted) {
                    // the page that was asked for
                    if let Screen::Chat(c) = self.screen {
                        self.page_older(c.view);
                    }
                }
            }
            Model::Wifi(w) => {
                let kind_changed = core::mem::discriminant(&w)
                    != self
                        .data
                        .wifi
                        .as_ref()
                        .map_or(core::mem::discriminant(&WifiModel::Scanning), |o| {
                            core::mem::discriminant(o)
                        });
                let leaves_sonic = !matches!(w, WifiModel::Scanning | WifiModel::Networks(_));
                self.data.apply(Model::Wifi(w));
                if let Screen::Wifi { focus, sonic } = self.screen {
                    self.screen = Screen::Wifi {
                        focus: if kind_changed { 0 } else { focus },
                        sonic: sonic && !leaves_sonic,
                    };
                }
            }
            Model::Sonic(s) => {
                let invite = matches!(s, SonicModel::Invite { .. });
                self.data.apply(Model::Sonic(s));
                if let (true, Screen::Wifi { focus, .. }) = (invite, &self.screen) {
                    self.screen = Screen::Wifi {
                        focus: *focus,
                        sonic: true,
                    };
                }
            }
            Model::ShowToolRows(_) => {
                self.data.apply(m);
                self.chat_stale = true;
            }
            other => self.data.apply(other),
        }
        self.redraw = self.redraw.max(redraw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Style;
    use alloc::vec;
    use alloc::vec::Vec;
    use uimodel::ScreenDesc;

    fn core(keys: Keys) -> Core {
        let desc = ScreenDesc {
            keys,
            touch: false,
            ..ScreenDesc::touch_only(128, 128)
        };
        Core::new(&desc, Style::default(), (120, 120))
    }

    /// Press `key` once (or `n` times quickly); every action that comes of it.
    fn press(c: &mut Core, t: &mut u32, key: Key, n: usize) -> Vec<Action> {
        let mut out = Vec::new();
        for _ in 0..n {
            out.extend(c.handle_at(*t, Event::Key { key, down: true }));
            *t += 80;
            out.extend(c.handle_at(*t, Event::Key { key, down: false }));
            *t += 120;
        }
        *t += 400;
        out.extend(c.tick(*t));
        while let Some(a) = c.tick(*t) {
            out.push(a);
        }
        out
    }

    fn online(c: &mut Core) {
        c.handle_at(
            0,
            Event::Model(Model::Status(uimodel::Status {
                cloud: CloudState::Online,
                ..Default::default()
            })),
        );
        c.handle_at(0, Event::Go(Route::Home));
    }

    #[test]
    fn one_key_opens_settings_and_comes_home() {
        let mut c = core(Keys::One);
        let mut t = 1000;
        online(&mut c);
        press(&mut c, &mut t, Key::A, 1);
        press(&mut c, &mut t, Key::A, 1);
        assert_eq!(c.screen, Screen::Home { focus: 2 });
        let a = press(&mut c, &mut t, Key::A, 2);
        assert_eq!(a, vec![Action::LoadSettings]);
        assert_eq!(c.screen, Screen::Settings { focus: 0 });
        // held: home
        c.handle_at(
            t,
            Event::Key {
                key: Key::A,
                down: true,
            },
        );
        t += 700;
        c.tick(t);
        c.handle_at(
            t,
            Event::Key {
                key: Key::A,
                down: false,
            },
        );
        assert_eq!(c.screen, Screen::Home { focus: 0 });
    }

    #[test]
    fn next_turns_the_buttons_cards_pages() {
        let mut c = core(Keys::Three);
        c.buttons_pages = 2;
        let mut t = 1000;
        c.handle_at(0, Event::Go(Route::Wifi));
        assert_eq!(c.screen, Screen::Buttons { page: 0 });
        press(&mut c, &mut t, Key::A, 1);
        assert_eq!(c.screen, Screen::Buttons { page: 1 });
        press(&mut c, &mut t, Key::A, 1);
        assert_eq!(c.screen, Screen::Buttons { page: 0 });
        press(&mut c, &mut t, Key::B, 1);
        assert!(matches!(c.screen, Screen::Wifi { .. }));
    }

    #[test]
    fn three_keys_select_and_back_at_once() {
        let mut c = core(Keys::Three);
        let mut t = 1000;
        online(&mut c);
        let a = press(&mut c, &mut t, Key::B, 1);
        assert!(a.contains(&Action::LoadBots));
        assert_eq!(c.screen, Screen::Bots { focus: 0 });
        press(&mut c, &mut t, Key::C, 1);
        assert_eq!(c.screen, Screen::Home { focus: 0 });
    }

    #[test]
    fn two_keys_dictate_in_a_chat() {
        let mut c = core(Keys::Two);
        let mut t = 1000;
        online(&mut c);
        press(&mut c, &mut t, Key::A, 1);
        let a = press(&mut c, &mut t, Key::B, 1);
        assert_eq!(a, vec![Action::OpenMainChat]);
        c.handle_at(
            t,
            Event::Model(Model::Chat(ChatUpdate::Open {
                bot: 7,
                session: 3,
                title: "Grok".into(),
                rows: vec![uimodel::ChatRow {
                    id: 1,
                    kind: uimodel::RowKind::Bot,
                    text: "Hi".into(),
                    pending: false,
                }],
                more_older: false,
            })),
        );
        let a = press(&mut c, &mut t, Key::B, 1);
        assert_eq!(a, vec![Action::DictateStart]);
        let a = press(&mut c, &mut t, Key::B, 1);
        assert_eq!(a, vec![Action::DictateStop]);
        c.handle_at(
            t,
            Event::Model(Model::Dictation(uimodel::DictationModel::Result(
                "hello".into(),
            ))),
        );
        let a = press(&mut c, &mut t, Key::B, 1);
        assert_eq!(a, vec![Action::SendText("hello".into())]);
        // A twice: back to Home, the chat closed
        let a = press(&mut c, &mut t, Key::A, 2);
        assert_eq!(a, vec![Action::CloseChat]);
        assert!(matches!(c.screen, Screen::Home { .. }));
    }

    /// Everything `ev` gives at `t`: its action and those that waited.
    fn all(c: &mut Core, t: u32, ev: Event) -> Vec<Action> {
        let mut out: Vec<Action> = c.handle_at(t, ev).into_iter().collect();
        while let Some(a) = c.tick(t) {
            out.push(a);
        }
        out
    }

    /// A release ends the recording, with every number of keys: whatever the station still had
    /// to say about the exchange before, and whatever screen came up meanwhile.
    #[test]
    fn a_release_always_ends_the_recording() {
        use uimodel::TalkFail;
        let (heard, reply) = (String::from("a"), String::from("b"));
        let answering = TalkModel::Answering {
            heard: heard.clone(),
            reply: reply.clone(),
        };
        let talk = |t: &TalkModel| Event::Model(Model::Talk(Some(t.clone())));
        let late = [
            talk(&TalkModel::Recognising),
            talk(&TalkModel::Thinking {
                heard: heard.clone(),
            }),
            talk(&answering),
            talk(&TalkModel::Answered { heard, reply }),
            talk(&TalkModel::Failed(TalkFail::NoSpeech)),
            Event::Go(Route::App),
            Event::Model(Model::WakeCall(Some(uimodel::WakeCall {
                bot: 1,
                name: "Grok".into(),
                seconds: 0,
                kind: WakeAction::Call,
            }))),
        ];
        for keys in [Keys::One, Keys::Two, Keys::Three, Keys::Knob] {
            let key = input::home_key(keys);
            for ev in &late {
                for (hold, end) in [(900, Action::TalkCancel), (2000, Action::TalkEnd)] {
                    let mut c = core(keys);
                    online(&mut c);
                    let app = uimodel::AppModel {
                        name: "Snake".into(),
                        fullscreen: false,
                    };
                    all(&mut c, 1000, Event::Model(Model::App(Some(app))));
                    // an exchange, answered
                    all(&mut c, 1000, Event::Key { key, down: true });
                    let mut a = all(&mut c, 3000, Event::Key { key, down: false });
                    assert_eq!(a, [Action::TalkStart, Action::TalkEnd]);
                    all(&mut c, 4000, talk(&answering));
                    // held again: `ev` waited while the panel was busy
                    a = all(&mut c, 5000, Event::Key { key, down: true });
                    assert_eq!(a, [Action::TalkCancel]);
                    a = all(&mut c, 5650, ev.clone());
                    a.extend(all(&mut c, 5000 + hold, Event::Key { key, down: false }));
                    assert_eq!(a, [Action::TalkStart, end], "{keys:?}, {ev:?}, {hold} ms");
                }
            }
            // the station goes elsewhere: dropped at once
            let mut c = core(keys);
            online(&mut c);
            all(&mut c, 1000, Event::Key { key, down: true });
            let mut a = all(&mut c, 2500, Event::Go(Route::SignIn));
            a.extend(all(&mut c, 3000, Event::Key { key, down: false }));
            assert_eq!(a, [Action::TalkStart, Action::TalkCancel], "{keys:?}");
        }
    }

    #[test]
    fn knob_turns_and_pushes() {
        let mut c = core(Keys::Knob);
        let mut t = 1000;
        online(&mut c);
        press(&mut c, &mut t, Key::C, 1);
        press(&mut c, &mut t, Key::C, 1);
        assert_eq!(c.screen, Screen::Home { focus: 2 });
        press(&mut c, &mut t, Key::A, 1);
        assert_eq!(c.screen, Screen::Home { focus: 1 });
    }

    #[test]
    fn a_press_interrupts_the_bot() {
        let mut c = core(Keys::Three);
        let mut t = 1000;
        online(&mut c);
        c.handle_at(t, Event::Go(Route::Call));
        let speaking = uimodel::CallModel {
            phase: CallPhase::Speaking,
            muted: false,
        };
        c.handle_at(t, Event::Model(Model::Call(speaking)));
        let a = press(&mut c, &mut t, Key::A, 1);
        assert_eq!(a, vec![Action::CallInterrupt]);
        let a = press(&mut c, &mut t, Key::C, 1);
        assert_eq!(a, vec![Action::CallHangUp]);
    }
}

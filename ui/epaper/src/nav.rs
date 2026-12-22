//! Navigation: the gestures move [`Screen`] and emit
//! `uimodel::Action`s; the backend's models and the timers do the rest.
//!
//! One action per event goes back to the station; more (a dialog's safe answer and the
//! call's hang-up on the way Home) wait in a queue and leave with the next tick, which
//! [`Paper::tick_interval_ms`] asks for at once.

use alloc::string::String;

use uimodel::{
    Action, CallPhase, CloudState, Event, Key, KeyPhase, Listing, Model, PermissionMode,
    PermissionReply, Route, SonicModel, Speaker, TalkModel, ToastKind, UpdateMode, UpdateQuestion,
    WakeAction, WakeSensitivity, WifiModel,
};

use crate::gesture::{Bind, Gesture, BOOT, LONG_MS};
use crate::screens::settings::{self, Row};
use crate::screens::{chat, lists, setup, UTC_OFFSETS};
use crate::{Ask, Call, Glass, Paper, Screen};

/// A toast stays this long.
pub const TOAST_MS: u32 = 4_000;
/// At most one caption change per this while the bot talks.
pub const CAPTION_MS: u32 = 3_000;
/// An answer comes in pieces of a letter or more: its words are collected this long, and the
/// first of them come in the frame that says the bot speaks (one refresh, not two).
pub const CAPTION_HOLD_MS: u32 = 1_000;
/// "Call ended" goes back by itself after this.
pub const ENDED_MS: u32 = 3_000;
/// Push-to-talk: a hold (key-down to release) shorter than this is dropped (≈ 400 ms of
/// recording after the long press).
pub const TALK_MIN_HOLD_MS: u32 = 1_000;
/// Push-to-talk: the recording is sent when it is this long, as if released.
pub const TALK_MAX_MS: u32 = 20_000;
/// The answer stays on the glass this long without a press.
pub const TALK_QUIET_MS: u32 = 120_000;
/// "Didn't catch that" / "No connection" stays this long.
pub const TALK_FAILED_MS: u32 = 3_000;
/// The call's minutes.
const MINUTE_MS: u32 = 60_000;

/// What a gesture means by position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nav {
    /// Single press, upper key.
    Up,
    /// Single press, lower key.
    Down,
    /// Double press, upper key.
    Back,
    /// Double press, lower key.
    Select,
}

/// `now` is at or after `at` (wrapping clock).
fn reached(now: u32, at: u32) -> bool {
    now.wrapping_sub(at) as i32 >= 0
}

/// The part of an answer still being written that ends with a whole word.
fn whole_words(s: &str) -> &str {
    if s.ends_with(['.', ',', '!', '?', ':', ';', '…']) {
        return s;
    }
    s.rfind(char::is_whitespace).map_or("", |i| &s[..i])
}

/// Take a deadline that has come.
fn take_due(slot: &mut Option<u32>, now: u32) -> Option<u32> {
    let at = (*slot).filter(|&at| reached(now, at))?;
    *slot = None;
    Some(at)
}

impl<G: Glass> Paper<G> {
    // ------------------------------------------------------------------ the station's side

    /// Feed one event stamped with the time it happened; at most one action back.
    pub fn handle_at(&mut self, now: u32, ev: Event) -> Option<Action> {
        self.advance(now);
        match ev {
            Event::Tick(_) | Event::Touch { .. } => {}
            Event::Key { key, down } => self.key(now, key, down),
            Event::Go(route) => {
                self.go(route);
                self.f.dirty = true;
            }
            Event::Model(m) => self.model(m),
        }
        self.out.pop_front()
    }

    /// Let time pass.
    pub fn tick(&mut self, now: u32) -> Option<Action> {
        self.advance(now);
        self.out.pop_front()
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
            t.minute,
            t.caption,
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
            Screen::Buttons if self.stack.is_empty() => Route::Wifi,
            Screen::Wifi { .. } => Route::Wifi,
            Screen::SignIn { .. } => Route::SignIn,
            Screen::Skill { .. } => Route::Skill,
            Screen::Home { .. } | Screen::Talk => Route::Home,
            Screen::Chats { .. } | Screen::Messages { .. } => Route::Bots,
            Screen::Chat { .. } => Route::Chat,
            Screen::Call => Route::Call,
            Screen::App => Route::App,
            Screen::Buttons
            | Screen::Settings { .. }
            | Screen::Volume
            | Screen::TimeZone { .. }
            | Screen::About { .. }
            | Screen::SkillPage { .. }
            | Screen::Account { .. }
            | Screen::Ask { .. } => Route::Settings,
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
            self.f.dirty = true;
        }
        if let Some(at) = take_due(&mut self.t.minute, now) {
            if let Some(call) = &mut self.data.call {
                call.minutes = call.minutes.saturating_add(1);
                self.t.minute = Some(at.wrapping_add(MINUTE_MS));
                self.f.dirty = true;
            }
        }
        if take_due(&mut self.t.caption, now).is_some() {
            self.show_words();
            self.f.dirty = true;
        }
        if take_due(&mut self.t.ended, now).is_some() && self.screen == Screen::Call {
            self.back();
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
                    self.start_call(w.name);
                }
                self.f.dirty = true;
            }
        }
    }

    // ---------------------------------------------------------------------------- keys

    fn key(&mut self, t: u32, key: Key, down: bool) {
        if down && self.data.toast.take().is_some() {
            // (any press dismisses it, and still does what it does)
            self.t.toast = None;
            self.f.dirty = true;
        }
        let bind = self.bind(key);
        for g in self.rec.edge(t, key, down, bind) {
            self.gesture(g, t);
        }
    }

    /// What `key` means here (taken at its key-down).
    fn bind(&self, key: Key) -> Bind {
        let (upper, lower) = self.binds();
        if key == self.upper {
            upper
        } else {
            lower
        }
    }

    /// (upper, lower).
    fn binds(&self) -> (Bind, Bind) {
        if self.data.wake_call.is_some() {
            return (Bind::EAGER, Bind::EAGER);
        }
        if self.dialog() {
            return (Bind::DOUBLE, Bind::DOUBLE);
        }
        match self.screen {
            Screen::Boot | Screen::App => (Bind::PLAIN, Bind::PLAIN),
            // (the upper key has no double binding on Home)
            Screen::Home { .. } => (Bind::PLAIN, Bind::DOUBLE),
            Screen::Talk => (Bind::EAGER, Bind::EAGER),
            Screen::Call if !self.call_over() => (Bind::EAGER_DOUBLE, Bind::EAGER),
            _ => (Bind::DOUBLE, Bind::DOUBLE),
        }
    }

    fn gesture(&mut self, g: Gesture, t: u32) {
        self.f.dirty = true;
        let (n, key) = match g {
            Gesture::Long(_) => return self.hold(),
            Gesture::LongUp(_) => return self.hold_up(t),
            Gesture::Press(k) | Gesture::Single(k) if k == self.upper => (Nav::Up, k),
            Gesture::Press(k) | Gesture::Single(k) => (Nav::Down, k),
            Gesture::Double(k) if k == self.upper => (Nav::Back, k),
            Gesture::Double(k) => (Nav::Select, k),
        };
        if self.data.wake_call.take().is_some() {
            // any press cancels the card; the rest of the press is nothing
            self.t.wake_go = None;
            self.emit(Action::WakeCallCancel);
            self.rec.swallow(key);
            return;
        }
        if self.dialog() {
            return self.dialog_nav(n);
        }
        self.nav(n);
    }

    fn emit(&mut self, a: Action) {
        self.out.push_back(a);
    }

    fn toast(&mut self, kind: ToastKind, text: &str) {
        self.data.toast = Some((kind, text.into()));
        self.t.toast = Some(self.now.wrapping_add(TOAST_MS));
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

    /// The focus of the screen, if it has one.
    fn focus(&mut self) -> Option<&mut usize> {
        match &mut self.screen {
            Screen::Wifi { focus, .. }
            | Screen::Skill { focus }
            | Screen::Home { focus }
            | Screen::Chats { focus }
            | Screen::Messages { focus }
            | Screen::Settings { focus }
            | Screen::TimeZone { focus }
            | Screen::About { focus }
            | Screen::SkillPage { focus }
            | Screen::Account { focus }
            | Screen::Ask { focus, .. } => Some(focus),
            _ => None,
        }
    }

    /// Up / down over `count` items, wrapping at both ends.
    fn step(&mut self, n: Nav, count: usize) {
        let Some(f) = self.focus() else { return };
        if count == 0 {
            *f = 0;
            return;
        }
        let cur = (*f).min(count - 1);
        *f = match n {
            Nav::Up => (cur + count - 1) % count,
            _ => (cur + 1) % count,
        };
    }

    fn nav(&mut self, n: Nav) {
        let from_below = !self.stack.is_empty();
        match self.screen.clone() {
            Screen::Boot => {}
            Screen::Buttons => match n {
                Nav::Select if from_below => self.back(),
                Nav::Select => {
                    self.screen = Screen::Wifi {
                        focus: 0,
                        sonic: false,
                    }
                }
                Nav::Back if from_below => self.back(),
                _ => {}
            },
            Screen::Wifi { focus, sonic } => self.wifi_nav(n, focus, sonic, from_below),
            Screen::SignIn { code_page } => match n {
                Nav::Up | Nav::Down => {
                    if matches!(self.data.signin, Some(uimodel::SignInModel::Code { .. })) {
                        self.screen = Screen::SignIn {
                            code_page: !code_page,
                        };
                    }
                }
                Nav::Back => {
                    self.enter(Screen::Wifi {
                        focus: 0,
                        sonic: false,
                    });
                    self.emit(Action::WifiScan);
                }
                Nav::Select => self.emit(Action::SignInStart),
            },
            Screen::Skill { focus } => {
                let opts = setup::skill_offer_options(&self.data.skill);
                match n {
                    Nav::Up | Nav::Down => self.step(n, opts.len()),
                    Nav::Back => self.emit(Action::SkillSkip),
                    Nav::Select => match opts.get(focus).copied() {
                        Some("Yes" | "Retry") => self.emit(Action::SkillInstall),
                        Some(_) => self.emit(Action::SkillSkip),
                        None => {}
                    },
                }
            }
            Screen::Home { focus } => match n {
                Nav::Up | Nav::Down => self.step(n, 4),
                Nav::Back => {}
                Nav::Select => match focus {
                    0 => self.call_bot(None),
                    1 => self.open_list(false),
                    2 => self.open_list(true),
                    _ => {
                        self.enter(Screen::Settings { focus: 0 });
                        self.emit(Action::LoadSettings);
                    }
                },
            },
            Screen::Chats { focus } | Screen::Messages { focus } => {
                let reading = matches!(self.screen, Screen::Messages { .. });
                let entries = lists::entries(&self.data);
                match n {
                    Nav::Up | Nav::Down => self.step(n, entries.len()),
                    Nav::Back => self.back(),
                    Nav::Select => match entries.get(focus.min(entries.len().max(1) - 1)) {
                        None => self.emit(Action::LoadBots),
                        Some((bot, session, name)) => {
                            let (bot, session, name) = (*bot, *session, name.clone());
                            if reading {
                                self.open_chat(bot, session, name);
                            } else if let Some(session) = session {
                                self.emit(Action::CallStart { bot, session });
                                self.start_call(name);
                            } else {
                                self.call_bot(Some(bot));
                            }
                        }
                    },
                }
            }
            Screen::Chat { page } => self.chat_nav(n, page),
            Screen::Call => self.call_nav(n),
            Screen::Talk => self.talk_nav(),
            Screen::Settings { focus } => match n {
                Nav::Up | Nav::Down => self.step(n, settings::rows(self).len()),
                Nav::Back => self.back(),
                Nav::Select => {
                    let rows = settings::rows(self);
                    if let Some(row) = rows.get(focus.min(rows.len() - 1)).map(|r| r.0) {
                        self.settings_select(row);
                    }
                }
            },
            Screen::Volume => match n {
                Nav::Up | Nav::Down => {
                    let v = self.data.settings.volume.min(100);
                    let v = if n == Nav::Up {
                        (v + 10).min(100)
                    } else {
                        v.saturating_sub(10)
                    };
                    self.data.settings.volume = v;
                    self.emit(Action::SetVolume(v));
                }
                Nav::Back | Nav::Select => self.back(),
            },
            Screen::TimeZone { focus } => match n {
                Nav::Up | Nav::Down => self.step(n, UTC_OFFSETS.len()),
                Nav::Back => self.back(),
                Nav::Select => {
                    let off = UTC_OFFSETS[focus.min(UTC_OFFSETS.len() - 1)];
                    self.data.utc_offset = off;
                    self.emit(Action::SetUtcOffset(off));
                    self.back();
                }
            },
            Screen::About { focus } => {
                let rows = settings::about_rows(self);
                match n {
                    Nav::Up | Nav::Down => self.step(n, rows.len()),
                    Nav::Back => self.back(),
                    Nav::Select => match rows.get(focus).and_then(|r| r.2) {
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
                        _ => {}
                    },
                }
            }
            Screen::SkillPage { focus } => {
                let opts = settings::skill_options(&self.data.skill);
                match n {
                    Nav::Up | Nav::Down => self.step(n, opts.len()),
                    Nav::Back => self.back(),
                    Nav::Select => match opts.get(focus).copied() {
                        Some("Remove") => self.emit(Action::SkillRemove),
                        Some(_) => self.emit(Action::SkillInstall),
                        None => {}
                    },
                }
            }
            Screen::Account { .. } => match n {
                Nav::Select => self.enter(Screen::Ask {
                    ask: Ask::SignOut,
                    focus: 0,
                }),
                Nav::Back => self.back(),
                _ => {}
            },
            Screen::Ask { ask, focus } => match n {
                Nav::Up | Nav::Down => self.step(n, settings::ask_options(&ask).len()),
                Nav::Back => self.back(),
                Nav::Select => self.ask_select(ask, focus),
            },
            Screen::App => match n {
                // A = the upper key, B = the lower one, by position
                Nav::Up => self.emit(Action::AppKey {
                    key: Key::A,
                    phase: KeyPhase::Click,
                }),
                Nav::Down => self.emit(Action::AppKey {
                    key: Key::B,
                    phase: KeyPhase::Click,
                }),
                _ => {}
            },
        }
    }

    fn wifi_nav(&mut self, n: Nav, focus: usize, sonic: bool, from_below: bool) {
        let set = |p: &mut Self, focus: usize, sonic: bool| {
            if sonic {
                // (a new session: the last one's code is no use)
                p.data.sonic_url = None;
                p.data.sonic_qr = None;
                p.data.sonic = None;
            }
            p.screen = Screen::Wifi { focus, sonic }
        };
        if sonic {
            if n == Nav::Back {
                self.emit(Action::WifiCancel);
                set(self, focus, false);
            }
            return;
        }
        match self.data.wifi.clone() {
            Some(WifiModel::Networks(nets)) => match n {
                Nav::Up | Nav::Down => self.step(n, nets.len() + 1),
                Nav::Back if from_below => self.back(),
                Nav::Back => {}
                Nav::Select => match nets.get(focus) {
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
                        set(self, focus, true);
                    }
                },
            },
            Some(
                WifiModel::Failed { ssid, .. }
                | WifiModel::Retrying { ssid, .. }
                | WifiModel::Rejected { ssid },
            ) => {
                let opts = setup::wifi_options(self.data.wifi.as_ref());
                let choice = match n {
                    Nav::Up | Nav::Down => return self.step(n, opts.len()),
                    Nav::Back => "Other network",
                    Nav::Select => opts.get(focus).copied().unwrap_or(""),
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
                if n == Nav::Back {
                    self.emit(Action::WifiCancel);
                }
            }
            Some(WifiModel::Connected { .. }) => {}
            Some(WifiModel::Scanning) | None => {
                if n == Nav::Back && from_below {
                    self.back();
                }
            }
        }
    }

    fn chat_nav(&mut self, n: Nav, page: usize) {
        let chat = &self.data.chat;
        let (bot, session) = (chat.bot, chat.session);
        match n {
            Nav::Up => {
                if page + 1 < chat::pages(self) {
                    self.screen = Screen::Chat { page: page + 1 };
                } else if chat.more_older && !self.older_wanted {
                    if let Some(first) = chat.rows.first() {
                        let before = first.id;
                        self.older_wanted = true;
                        self.emit(Action::ChatLoadOlder { before });
                    }
                }
            }
            Nav::Down => {
                if page > 0 {
                    self.screen = Screen::Chat { page: page - 1 };
                    if page == 1 && !chat.more_newer {
                        self.data.chat.unseen = false;
                    }
                } else if chat.more_newer && !self.newer_wanted {
                    // past the newest row loaded (older pages took its place): the rows after it
                    if let Some(last) = chat.rows.last() {
                        let after = last.id;
                        self.newer_wanted = true;
                        self.emit(Action::ChatLoadNewer { after });
                    }
                }
            }
            Nav::Back => {
                self.emit(Action::CloseChat);
                self.back();
            }
            Nav::Select if chat.rows.is_empty() => {
                if chat.failed.is_some() {
                    self.data.chat.failed = None;
                    self.emit(if session == 0 {
                        Action::OpenBot { bot }
                    } else {
                        Action::OpenChat { bot, session }
                    });
                }
            }
            Nav::Select => {
                let name = self.bot_name(Some(bot));
                self.emit(Action::CallStart { bot, session });
                self.start_call(name);
            }
        }
    }

    fn call_over(&self) -> bool {
        self.data
            .call
            .as_ref()
            .is_none_or(|c| matches!(c.model.phase, CallPhase::Ended(_)))
    }

    fn call_nav(&mut self, n: Nav) {
        if self.call_over() {
            // any gesture leaves "Call ended"
            return self.leave_call();
        }
        let phase = self.data.call.as_ref().map(|c| c.model.phase);
        match n {
            // (at the key-down: a double or a hold that follows ends the call anyway)
            Nav::Up | Nav::Down => {
                if matches!(phase, Some(CallPhase::Thinking | CallPhase::Speaking)) {
                    // (shown as cut once the station has cut it: `Model::CallCut`)
                    self.emit(Action::CallInterrupt);
                }
            }
            Nav::Back => {
                self.emit(Action::CallHangUp);
                self.leave_call();
            }
            Nav::Select => {}
        }
    }

    fn leave_call(&mut self) {
        self.t.ended = None;
        self.t.minute = None;
        self.t.caption = None;
        self.back();
    }

    fn settings_select(&mut self, row: Row) {
        match row {
            Row::Wifi => {
                self.enter(Screen::Wifi {
                    focus: 0,
                    sonic: false,
                });
                self.emit(Action::WifiScan);
            }
            Row::Volume => self.enter(Screen::Volume),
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
                let focus = UTC_OFFSETS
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
            Row::Buttons => self.enter(Screen::Buttons),
            Row::About => {
                let focus = settings::about_rows(self)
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

    /// A permission prompt or an update question is up (it takes the keys).
    pub(crate) fn dialog(&self) -> bool {
        self.data.permission.is_some() || self.data.update_ask.is_some()
    }

    fn dialog_nav(&mut self, n: Nav) {
        let count = match (&self.data.permission, &self.data.update_ask) {
            (Some(_), _) => 3,
            (None, Some(UpdateQuestion::Notice(_))) => 1,
            _ => 2,
        };
        let f = self.dialog_focus.min(count - 1);
        match n {
            Nav::Up => self.dialog_focus = (f + count - 1) % count,
            Nav::Down => self.dialog_focus = (f + 1) % count,
            Nav::Back => self.dialog_reply(0),
            Nav::Select => self.dialog_reply(f),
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

    // ------------------------------------------------------------------------ BOOT hold

    /// BOOT held: Home on the way doing the screen's Back; on Home push-to-talk.
    fn hold(&mut self) {
        self.f.dirty = true;
        if self.data.wake_call.is_some() {
            return;
        }
        if self.dialog() {
            self.dialog_reply(0);
            if self.screen == Screen::Call && !self.call_over() {
                self.emit(Action::CallHangUp);
            }
            if self.home_ok {
                self.home();
            }
            return;
        }
        match self.screen.clone() {
            Screen::Boot | Screen::SignIn { .. } => {}
            Screen::Skill { .. } => self.emit(Action::SkillSkip),
            Screen::Home { .. } | Screen::Talk => self.talk_start(),
            Screen::Call => {
                if !self.call_over() {
                    self.emit(Action::CallHangUp);
                }
                self.leave_call();
                self.home();
            }
            Screen::Chat { .. } => {
                self.emit(Action::CloseChat);
                self.home();
            }
            Screen::Wifi { sonic, .. } => {
                if sonic || matches!(self.data.wifi, Some(WifiModel::Connecting { .. })) {
                    self.emit(Action::WifiCancel);
                }
                if self.home_ok {
                    self.home();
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
            .pressed_at(BOOT)
            .unwrap_or(self.now.wrapping_sub(LONG_MS));
        self.emit(Action::TalkStart);
        self.talk.open = true;
        self.talk.down_at = Some(down);
        self.data.talk = Some(TalkModel::Recording);
        self.stack.clear();
        self.screen = Screen::Talk;
        self.t.talk_limit = Some(down.wrapping_add(LONG_MS + TALK_MAX_MS));
        self.t.talk_quiet = None;
    }

    /// BOOT released after its long press.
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
            let text = alloc::format!("Hold {} as you speak", self.keys.of(BOOT));
            self.toast(ToastKind::Info, &text);
        }
    }

    /// The recording is over: it is sent.
    fn talk_end(&mut self) {
        self.t.talk_limit = None;
        self.emit(Action::TalkEnd);
        if self.data.talk == Some(TalkModel::Recording) {
            self.data.talk = Some(TalkModel::Recognising);
        }
        self.f.dirty = true;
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
        self.f.dirty = true;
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
        found.map_or_else(|| "Grok".into(), |b| b.name.clone())
    }

    fn call_bot(&mut self, bot: Option<u32>) {
        let name = self.bot_name(bot);
        self.emit(Action::CallBot { bot });
        self.start_call(name);
    }

    /// The call screen for a call that is being set up.
    fn start_call(&mut self, name: String) {
        self.data.call = Some(Call {
            name,
            ..Call::default()
        });
        self.call_since = None;
        self.caption = None;
        self.caption_shown = None;
        self.t.minute = None;
        self.t.ended = None;
        self.t.caption = None;
        if self.screen != Screen::Call {
            self.enter(Screen::Call);
        }
    }

    fn open_list(&mut self, reading: bool) {
        self.enter(if reading {
            Screen::Messages { focus: 0 }
        } else {
            Screen::Chats { focus: 0 }
        });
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

    fn open_chat(&mut self, bot: u32, session: Option<u32>, title: String) {
        self.emit(match session {
            None => Action::OpenBot { bot },
            Some(session) => Action::OpenChat { bot, session },
        });
        self.data.chat = crate::Chat {
            bot,
            session: session.unwrap_or(0),
            title,
            loading: true,
            ..crate::Chat::default()
        };
        // (the station may answer an `OpenBot` with the bot's sessions)
        self.sessions_todo.clear();
        self.data.sessions_for = Some(bot);
        self.older_wanted = false;
        self.newer_wanted = false;
        self.enter(Screen::Chat { page: 0 });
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
        self.newer_wanted = false;
        self.screen = match route {
            Route::Boot => Screen::Boot,
            Route::Wifi => {
                self.emit(Action::WifiScan);
                if !self.home_ok && !self.buttons_seen {
                    // first run: the buttons card before the Wi-Fi setup
                    self.buttons_seen = true;
                    Screen::Buttons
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
                self.open_list(false);
                return;
            }
            Route::Chat => {
                self.stack.push(Screen::Home { focus: 0 });
                Screen::Chat { page: 0 }
            }
            Route::Call => {
                self.stack.push(Screen::Home { focus: 0 });
                Screen::Call
            }
            Route::Settings => {
                self.stack.push(Screen::Home { focus: 0 });
                self.emit(Action::LoadSettings);
                Screen::Settings { focus: 0 }
            }
            // (handled above)
            Route::App => Screen::Home { focus: 0 },
        };
    }

    fn model(&mut self, m: Model) {
        let now = self.now;
        match m {
            // (meters, tool rows and pictures of bots: nothing on this glass)
            Model::AudioLevel { .. } | Model::ShowToolRows(_) | Model::BotAvatar { .. } => {
                return self.data.apply(m)
            }
            // (who has the microphone is not drawn: the audio's turn to speak must not bring the
            // frame that waits for the bot's first words)
            Model::Status(s) => {
                let audio = self.data.status.audio;
                let same = uimodel::Status { audio, ..s } == self.data.status;
                self.data.apply(Model::Status(s));
                if same {
                    return;
                }
            }
            Model::Caption(c) => {
                if c.who == Speaker::Bot && self.data.call.is_some() {
                    self.caption = Some(c);
                    if self.t.caption.is_none() {
                        let hold = now.wrapping_add(CAPTION_HOLD_MS);
                        let next = self.caption_shown.map(|at| at.wrapping_add(CAPTION_MS));
                        self.t.caption = next.filter(|&at| !reached(hold, at)).or(Some(hold));
                    }
                }
                return;
            }
            Model::Call(cm) => {
                let before = self.data.call.as_ref().map(|c| c.model.phase);
                self.data.apply(Model::Call(cm));
                let live = matches!(
                    cm.phase,
                    CallPhase::Listening | CallPhase::Thinking | CallPhase::Speaking
                );
                if live && self.call_since.is_none() {
                    self.call_since = Some(now);
                    self.t.minute = Some(now.wrapping_add(MINUTE_MS));
                }
                if before != Some(cm.phase)
                    && (before == Some(CallPhase::Speaking) || cm.phase == CallPhase::Listening)
                {
                    // (one caption at the end of the bot's turn)
                    self.flush_caption();
                }
                if cm.phase == CallPhase::Speaking
                    && matches!(before, Some(CallPhase::Listening | CallPhase::Thinking))
                {
                    let hold = now.wrapping_add(CAPTION_HOLD_MS);
                    self.t.caption = self.t.caption.filter(|&at| reached(hold, at)).or(Some(hold));
                    return;
                }
                if let CallPhase::Ended(_) = cm.phase {
                    self.t.minute = None;
                    self.call_since = None;
                    self.flush_caption();
                    if self.screen == Screen::Call && before != Some(cm.phase) {
                        self.t.ended = Some(now.wrapping_add(ENDED_MS));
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
                        WakeAction::Call => self.start_call(w.name),
                        WakeAction::Message => {
                            if self.data.chat.bot != w.bot {
                                self.data.chat = crate::Chat {
                                    bot: w.bot,
                                    title: w.name,
                                    loading: true,
                                    ..crate::Chat::default()
                                };
                            }
                            if !matches!(self.screen, Screen::Chat { .. }) {
                                self.enter(Screen::Chat { page: 0 });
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
                if items && matches!(self.screen, Screen::Chats { .. } | Screen::Messages { .. }) {
                    self.ask_threads();
                }
            }
            Model::Sessions(l) => {
                self.data.apply(Model::Sessions(l));
                self.data.sessions_for = None;
                self.next_threads();
            }
            Model::Chat(u) => {
                let new_row = matches!(&u, uimodel::ChatUpdate::Upsert(r)
                    if !self.data.chat.more_newer
                        && !self.data.chat.rows.iter().any(|x| x.id == r.id));
                let older = matches!(u, uimodel::ChatUpdate::Older { .. });
                let newer = matches!(u, uimodel::ChatUpdate::Newer { .. });
                let open = matches!(u, uimodel::ChatUpdate::Open { .. });
                // An older page being read stays on the glass when rows come or grow, and so
                // does any page when a load adds rows at either end (or drops them at the other).
                let anchor = match self.screen {
                    Screen::Chat { page } if page > 0 || older || newer => chat::anchor(self, page),
                    _ => None,
                };
                // (a load turns the page only if the user is still where he asked for it)
                let (at_top, at_bottom) = match self.screen {
                    Screen::Chat { page } => (page + 1 >= chat::pages(self), page == 0),
                    _ => (false, false),
                };
                self.data.apply(Model::Chat(u));
                if let Screen::Chat { page } = self.screen {
                    let last = chat::pages(self) - 1;
                    let page = anchor
                        .and_then(|a| chat::page_of(self, a))
                        .unwrap_or(page)
                        .min(last);
                    self.screen = Screen::Chat { page };
                    if new_row && page > 0 {
                        self.data.chat.unseen = true;
                    }
                    // The page asked for: above the one read (older), or below it (newer).
                    if older && core::mem::take(&mut self.older_wanted) && at_top {
                        self.screen = Screen::Chat {
                            page: (page + 1).min(last),
                        };
                    }
                    if newer && core::mem::take(&mut self.newer_wanted) && at_bottom {
                        self.screen = Screen::Chat {
                            page: page.saturating_sub(1),
                        };
                    }
                    if open {
                        self.older_wanted = false;
                        self.newer_wanted = false;
                        self.screen = Screen::Chat { page: 0 };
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
            other => self.data.apply(other),
        }
        self.f.dirty = true;
    }

    fn show_caption(&mut self, c: uimodel::Caption) {
        if let Some(call) = &mut self.data.call {
            call.caption = Some(c);
        }
        self.caption = None;
        self.caption_shown = Some(self.now);
        self.t.caption = None;
        self.f.dirty = true;
    }

    /// The whole words of the newest caption, while more of the answer may come (the rest is
    /// kept for the end of the turn).
    fn show_words(&mut self) {
        let Some(call) = &self.data.call else { return };
        if call.model.phase == CallPhase::Listening {
            return self.flush_caption();
        }
        let Some(c) = &self.caption else { return };
        let words = whole_words(&c.text);
        if words.is_empty() || call.caption.as_ref().is_some_and(|c| c.text == words) {
            return;
        }
        let (who, text, more) = (c.who, String::from(words), words.len() < c.text.len());
        let rest = self.caption.take().filter(|_| more);
        self.show_caption(uimodel::Caption { who, text });
        self.caption = rest;
    }

    fn flush_caption(&mut self) {
        if let Some(c) = self.caption.take() {
            self.show_caption(c);
        }
    }
}

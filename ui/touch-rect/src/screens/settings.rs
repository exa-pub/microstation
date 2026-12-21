//! Settings with the account and about pages.

use alloc::string::String;
use core::fmt::Write;

use uikit::canvas::Canvas;
use uikit::color::Color;
use uikit::font::{BODY, SMALL, TITLE};
use uikit::geom::{Dirty, Rect};
use uikit::icons::{icon, icon_in, Icon};
use uikit::text::{draw_para, label, measure_para, Align, Colors, Para};
use uikit::util::{utc_offset, Buf, UTC_OFFSET_MAX, UTC_OFFSET_MIN};
use uimodel::{
    Action, PermissionMode, Route, SettingsModel, SkillState, UpdateMode, UpdateModel, UpdateState,
    WakeAction, WakeSensitivity, WakeSettings,
};

use crate::layout::{BAR_W, M};
use crate::widgets::{
    button, button_row, placard, placard_labeled, progress, row, Chrome, Env, Inp, Lead, List,
    ListEv, Nav, Out, Placard, Row, Tone, Zones, Z_BACK, Z_ROW,
};

use super::app::app_menu;
use super::{Dialog, Screen, Z_DIALOG};

const Z_VOL_DN: u16 = 1;
const Z_VOL_UP: u16 = 2;
const Z_BRI_DN: u16 = 3;
const Z_BRI_UP: u16 = 4;
const Z_ACCOUNT_BTN: u16 = 5;
/// Time-zone editor: hour −/+ then quarter-hour −/+.
const Z_TZ: [u16; 4] = [6, 7, 8, 9];
/// What each of them adds to the offset (minutes).
const TZ_STEP: [i16; 4] = [-60, 60, -15, 15];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Main,
    Account,
    About,
    TimeZone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Wifi,
    Account,
    Volume,
    Brightness,
    Permissions,
    Skill,
    Home,
    WakeWord,
    WakeAct,
    WakeSens,
    TimeZone,
    Updates,
    App,
    About,
    Reboot,
}

/// Rows of the About page while the station can update itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ab {
    Version,
    Check,
    /// What the updater is doing (activatable when an update is ready).
    State,
    Reinstall,
    /// The switch "Release candidates".
    Candidates,
    /// Row `n` of `Settings::about_rows`.
    Info(usize),
}

const UPDATE_MODES: [UpdateMode; 3] = [UpdateMode::Automatic, UpdateMode::Ask, UpdateMode::Off];

/// Every row, in display order (some are hidden, see `Settings::items`).
const ITEMS: [Item; 15] = [
    Item::Wifi,
    Item::Account,
    Item::Volume,
    Item::Brightness,
    Item::Permissions,
    Item::Skill,
    Item::Home,
    Item::WakeWord,
    Item::WakeAct,
    Item::WakeSens,
    Item::TimeZone,
    Item::Updates,
    Item::App,
    Item::About,
    Item::Reboot,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ask {
    Permissions,
    Home,
    Reboot,
    SignOut,
    App,
    WakeSens,
    /// Switching the wake word on: says what leaves the device.
    WakeOn,
    Updates,
}

pub(crate) struct Settings {
    pub model: SettingsModel,
    skill: SkillState,
    /// Name of the home app, if one is set (otherwise the built-in clock).
    home_app: Option<String>,
    /// Name of the foreground app, if one runs (shown or hidden).
    app: Option<String>,
    /// UTC offset in minutes.
    utc_offset: i16,
    /// Wake word settings; `None` = the station has no wake word.
    wake: Option<WakeSettings>,
    /// Self-update; `None` = the station cannot update itself.
    update: Option<UpdateModel>,
    page: Page,
    list: List,
    /// The About page as a list (only with `update`).
    about: List,
    ask: Option<(Ask, Dialog)>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            model: SettingsModel::default(),
            skill: SkillState::NotInstalled,
            home_app: None,
            app: None,
            utc_offset: 0,
            wake: None,
            update: None,
            page: Page::Main,
            list: List::default(),
            about: List::default(),
            ask: None,
        }
    }
}

impl Settings {
    pub fn enter(&mut self) {
        self.page = Page::Main;
        self.ask = None;
    }

    pub fn update(&mut self, m: SettingsModel, env: &Env, d: &mut Dirty) {
        if m != self.model {
            self.model = m;
            d.add(env.lay.body());
        }
    }

    pub fn set_skill(&mut self, st: SkillState, env: &Env, d: &mut Dirty) {
        if st != self.skill {
            self.skill = st;
            d.add(env.lay.body());
        }
    }

    pub fn set_home_app(&mut self, app: Option<String>, env: &Env, d: &mut Dirty) {
        if app != self.home_app {
            self.home_app = app;
            d.add(env.lay.body());
        }
    }

    pub fn set_utc_offset(&mut self, minutes: i16, env: &Env, d: &mut Dirty) {
        let minutes = minutes.clamp(UTC_OFFSET_MIN, UTC_OFFSET_MAX);
        if minutes != self.utc_offset {
            self.utc_offset = minutes;
            d.add(env.lay.body());
        }
    }

    pub fn set_wake_word(&mut self, wake: Option<WakeSettings>, env: &Env, d: &mut Dirty) {
        if wake != self.wake {
            self.wake = wake;
            if wake.is_none() && matches!(self.ask, Some((Ask::WakeSens, _))) {
                self.ask = None;
            }
            d.add(env.lay.full);
        }
    }

    pub fn set_update(&mut self, u: Option<UpdateModel>, env: &Env, d: &mut Dirty) {
        if u == self.update {
            return;
        }
        // Progress shows on About only: no repaint elsewhere.
        let mode = |u: &Option<UpdateModel>| u.as_ref().map(|u| u.mode);
        if self.page == Page::About || mode(&u) != mode(&self.update) {
            d.add(env.lay.full);
        }
        if u.is_none() && matches!(self.ask, Some((Ask::Updates, _))) {
            self.ask = None;
        }
        self.update = u;
    }

    /// The rows of the About page while the station can update itself.
    fn about_items(&self) -> Option<([Ab; 9], usize)> {
        let u = self.update.as_ref()?;
        let all = [
            Some(Ab::Version),
            Some(Ab::Check),
            (u.state != UpdateState::Idle).then_some(Ab::State),
            u.reinstall.then_some(Ab::Reinstall),
            Some(Ab::Candidates),
            Some(Ab::Info(1)),
            Some(Ab::Info(2)),
            Some(Ab::Info(3)),
            Some(Ab::Info(4)),
        ];
        let mut v = [Ab::Version; 9];
        let mut n = 0;
        for a in all.into_iter().flatten() {
            v[n] = a;
            n += 1;
        }
        Some((v, n))
    }

    fn update_modes(env: &Env) -> [&'static str; 3] {
        [env.t.set_upd_auto, env.t.set_perm_ask, env.t.set_off]
    }

    /// The foreground app came, changed or went.
    pub fn set_app(&mut self, app: Option<String>, env: &Env, d: &mut Dirty) {
        if app != self.app {
            self.app = app;
            // A menu for the app that was says nothing true any more.
            if matches!(self.ask, Some((Ask::App, _))) {
                self.ask = None;
            }
            d.add(env.lay.full);
        }
    }

    fn items(&self) -> ([Item; ITEMS.len()], usize) {
        let mut v = ITEMS;
        let mut n = 0;
        for it in ITEMS {
            let shown = match it {
                Item::WakeWord | Item::WakeAct | Item::WakeSens => self.wake.is_some(),
                Item::Updates => self.update.is_some(),
                Item::App => self.app.is_some(),
                _ => true,
            };
            if shown {
                v[n] = it;
                n += 1;
            }
        }
        (v, n)
    }

    /// The time-zone page: the value on top, below it the hour and the
    /// quarter-hour stepper as (minus, label, plus).
    fn tz_layout(a: Rect, env: &Env) -> (Rect, [(Rect, Rect, Rect); 2]) {
        let rh = env.lay.row_h();
        let bw = if a.w < 260 { 48 } else { 64 };
        let top = a.bottom() - M - 2 * rh - 4;
        let mut rows = [(Rect::EMPTY, Rect::EMPTY, Rect::EMPTY); 2];
        for (i, r) in rows.iter_mut().enumerate() {
            let y = top + i as i32 * (rh + 4);
            let minus = Rect::new(a.x + M, y, bw, rh);
            let plus = Rect::new(a.right() - M - bw, y, bw, rh);
            let mid = Rect::new(minus.right(), y, plus.x - minus.right(), rh);
            *r = (minus, mid, plus);
        }
        (Rect::new(a.x, a.y, a.w, top - a.y), rows)
    }

    /// One step of the time-zone editor: hours keep the minutes, quarter
    /// steps land on the next multiple of 15; both stop at UTC−12 / UTC+14.
    fn tz_step(v: i16, step: i16) -> i16 {
        let next = if step.abs() == 15 && v.rem_euclid(15) != 0 {
            v.div_euclid(15) * 15 + if step > 0 { 15 } else { 0 }
        } else {
            v + step
        };
        next.clamp(UTC_OFFSET_MIN, UTC_OFFSET_MAX)
    }

    /// A square stepper button as in the volume row.
    fn step_button(c: &mut Canvas<'_>, zr: Rect, ic: Icon, held: bool, bg: Color) {
        let th = c.th;
        let b = zr.inset_xy(2, (zr.h - 36).max(0) / 2);
        let fill = if held {
            th.surface_press
        } else {
            th.surface_hi
        };
        c.round_rect(b, 10, fill, bg);
        icon_in(c, b, 24, ic, th.text, fill);
    }

    fn area(&self, env: &Env) -> Rect {
        env.lay.body()
    }

    /// Minus button, bar and plus button of a stepper row. On a bar's width the level goes
    /// under the title, the buttons side by side.
    fn stepper(r: Rect) -> (Rect, Rect, Rect) {
        let bw = if r.w < 260 { 30 } else { 40 };
        let plus = Rect::new(r.right() - 6 - bw, r.y + 2, bw, r.h - 4);
        if r.w < BAR_W {
            let minus = Rect::new(plus.x - 4 - bw, plus.y, bw, plus.h);
            let bar = Rect::new(r.x + 12, r.cy() + 6, minus.x - 12 - (r.x + 12), 6);
            return (minus, bar, plus);
        }
        let bar_w = if r.w < 260 { 20 } else { (r.w / 6).min(64) };
        let bar = Rect::new(plus.x - 4 - bar_w, r.cy() - 3, bar_w, 6);
        let minus = Rect::new(bar.x - 4 - bw, r.y + 2, bw, r.h - 4);
        (minus, bar, plus)
    }

    fn perm_text(&self, env: &Env) -> &'static str {
        match self.model.permission {
            PermissionMode::Ask => env.t.set_perm_ask,
            PermissionMode::Always => env.t.set_perm_always,
            PermissionMode::Never => env.t.set_perm_never,
        }
    }

    fn step(v: u8, up: bool) -> u8 {
        if up {
            (v / 10 * 10 + 10).min(100)
        } else {
            ((v.saturating_sub(1)) / 10 * 10).min(100)
        }
    }

    /// (`dyn`: one copy of this for the table and the list.)
    fn about_rows(&self, env: &Env, f: &mut dyn FnMut(usize, &str, &str)) {
        let t = env.t;
        let mut ram: Buf<24> = Buf::new();
        let _ = write!(ram, "{} {}", self.model.free_ram_kb, t.unit_kb);
        let mut psram: Buf<24> = Buf::new();
        if self.model.psram_kb > 0 {
            let _ = write!(
                psram,
                "{} / {} {}",
                self.model.free_psram_kb, self.model.psram_kb, t.unit_kb
            );
        } else {
            let _ = write!(psram, "{} {}", self.model.free_psram_kb, t.unit_kb);
        }
        f(0, t.about_version, &self.model.version);
        f(1, t.about_ip, self.model.ip.as_deref().unwrap_or("—"));
        f(2, t.about_ram, ram.as_str());
        f(3, t.about_psram, psram.as_str());
        f(
            4,
            t.about_storage,
            if self.model.storage.is_empty() {
                "—"
            } else {
                &self.model.storage
            },
        );
    }
}

impl Screen for Settings {
    fn chrome(&self, env: &Env) -> Chrome<'_> {
        let t = env.t;
        // A dialog keeps the title of the page it belongs to.
        let title = match self.page {
            Page::Main => t.settings,
            Page::Account => t.set_account,
            Page::About => t.set_about,
            Page::TimeZone => t.set_timezone,
        };
        if let Some((_, dlg)) = &self.ask {
            return Chrome {
                back: true,
                keys: dlg.keys(),
                ..Chrome::titled(title)
            };
        }
        Chrome {
            back: true,
            keys: [("", Z_BACK), ("", 0), ("", 0)],
            ..Chrome::titled(title)
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        let a = self.area(env);
        if let Some((_, dlg)) = &self.ask {
            dlg.zones(a, env, z);
            return;
        }
        match self.page {
            Page::Main => {
                let (items, n) = self.items();
                let rh = env.lay.row_h();
                for (i, it) in items.iter().enumerate().take(n) {
                    let r = self.list.row_rect(a, n, rh, i).intersect(&a);
                    match it {
                        Item::Volume | Item::Brightness => {
                            let full = self.list.row_rect(a, n, rh, i);
                            let (minus, _, plus) = Self::stepper(full);
                            let (dn, up) = if *it == Item::Volume {
                                (Z_VOL_DN, Z_VOL_UP)
                            } else {
                                (Z_BRI_DN, Z_BRI_UP)
                            };
                            z.add(dn, minus.intersect(&a));
                            z.add(up, plus.intersect(&a));
                        }
                        _ => z.add_raw(Z_ROW + i as u16, r),
                    }
                }
            }
            Page::Account => z.add(Z_ACCOUNT_BTN, button_row(a, 1, &env.lay).1[0]),
            Page::About => {
                if let Some((_, n)) = self.about_items() {
                    self.about.zones(a, n, env.lay.row_h(), z);
                }
            }
            Page::TimeZone => {
                let (_, rows) = Self::tz_layout(a, env);
                for (i, (minus, _, plus)) in rows.iter().enumerate() {
                    z.add(Z_TZ[2 * i], *minus);
                    z.add(Z_TZ[2 * i + 1], *plus);
                }
            }
        }
    }

    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out {
        let t = env.t;
        // Pages and dialogs change the title too.
        d.add(env.lay.full);
        if let Some((ask, _)) = self.ask.take() {
            let i = id.wrapping_sub(Z_DIALOG);
            return match (ask, i) {
                (Ask::Permissions, 0..=2) => {
                    let mode = [
                        PermissionMode::Ask,
                        PermissionMode::Always,
                        PermissionMode::Never,
                    ][i as usize];
                    self.model.permission = mode;
                    Out::act(Action::SetPermissionMode(mode))
                }
                (Ask::Reboot, 1) => Out::act(Action::Reboot),
                (Ask::Home, 1) => {
                    self.home_app = None;
                    Out::act(Action::HomeUseClock)
                }
                (Ask::SignOut, 1) => {
                    self.model.account = None;
                    Out::act(Action::SignOut)
                }
                (Ask::WakeOn, 1) => {
                    let Some(wake) = self.wake.as_mut() else {
                        return Out::HANDLED;
                    };
                    wake.enabled = true;
                    Out::act(Action::SetWakeWord(true))
                }
                (Ask::WakeSens, 0..=2) => {
                    let Some(wake) = self.wake.as_mut() else {
                        return Out::HANDLED;
                    };
                    wake.sensitivity = [
                        WakeSensitivity::Relaxed,
                        WakeSensitivity::Default,
                        WakeSensitivity::Strict,
                    ][i as usize];
                    Out::act(Action::SetWakeSensitivity(wake.sensitivity))
                }
                (Ask::Updates, 0..=2) => {
                    let Some(u) = self.update.as_mut() else {
                        return Out::HANDLED;
                    };
                    u.mode = UPDATE_MODES[i as usize];
                    Out::act(Action::SetUpdateMode(u.mode))
                }
                (Ask::App, 1) if self.app.is_some() => Out::nav(Nav::Push(Route::App)),
                (Ask::App, 2) => match self.app.take() {
                    Some(name) => Out::act(Action::AppStop { name }),
                    None => Out::HANDLED,
                },
                _ => Out::HANDLED,
            };
        }
        if let Some(i) = Z_TZ.iter().position(|z| *z == id) {
            if self.page != Page::TimeZone {
                return Out::NONE;
            }
            let next = Self::tz_step(self.utc_offset, TZ_STEP[i]);
            if next == self.utc_offset {
                return Out::HANDLED;
            }
            self.utc_offset = next;
            return Out::act(Action::SetUtcOffset(next));
        }
        match id {
            Z_VOL_DN | Z_VOL_UP => {
                self.model.volume = Self::step(self.model.volume, id == Z_VOL_UP);
                Out::act(Action::SetVolume(self.model.volume))
            }
            Z_BRI_DN | Z_BRI_UP => {
                self.model.brightness = Self::step(self.model.brightness, id == Z_BRI_UP).max(10);
                Out::act(Action::SetBrightness(self.model.brightness))
            }
            Z_ACCOUNT_BTN => {
                if self.model.account.is_some() {
                    self.ask = Some((
                        Ask::SignOut,
                        Dialog {
                            icon: Some(Icon::Logout),
                            title: String::from(t.set_sign_out_q),
                            text: String::from(t.set_sign_out_text),
                            buttons: [
                                Some((t.cancel, Tone::Secondary)),
                                Some((t.set_sign_out, Tone::Danger)),
                                None,
                            ],
                        },
                    ));
                    Out::HANDLED
                } else {
                    Out::both(Action::SignInStart, Nav::Push(Route::SignIn))
                }
            }
            id if id >= Z_ROW && self.page == Page::About => {
                let Some((items, n)) = self.about_items() else {
                    return Out::NONE;
                };
                let Some(u) = self.update.as_mut() else {
                    return Out::NONE;
                };
                match items[..n].get((id - Z_ROW) as usize) {
                    Some(Ab::Check) => Out::act(Action::UpdateCheckNow),
                    Some(Ab::Reinstall) => Out::act(Action::UpdateReinstall),
                    Some(Ab::State) if matches!(u.state, UpdateState::Ready { .. }) => {
                        Out::act(Action::UpdateRestart(true))
                    }
                    Some(Ab::Candidates) => {
                        u.candidates = !u.candidates;
                        Out::act(Action::SetUpdateCandidates(u.candidates))
                    }
                    _ => Out::HANDLED,
                }
            }
            id if id >= Z_ROW && self.page == Page::Main => {
                let (items, n) = self.items();
                let i = (id - Z_ROW) as usize;
                if i >= n {
                    return Out::NONE;
                }
                match items[i] {
                    Item::Wifi => Out::nav(Nav::Push(Route::Wifi)),
                    Item::Skill => Out::nav(Nav::Push(Route::Skill)),
                    Item::Account => {
                        self.page = Page::Account;
                        Out::HANDLED
                    }
                    Item::About => {
                        self.page = Page::About;
                        self.about = List::default();
                        Out::HANDLED
                    }
                    Item::WakeAct => {
                        let Some(wake) = self.wake.as_mut() else {
                            return Out::HANDLED;
                        };
                        wake.action = match wake.action {
                            WakeAction::Call => WakeAction::Message,
                            WakeAction::Message => WakeAction::Call,
                        };
                        Out::act(Action::SetWakeAction(wake.action))
                    }
                    Item::Updates => {
                        let Some(u) = &self.update else {
                            return Out::HANDLED;
                        };
                        // The current choice is the highlighted one.
                        let mut buttons = [None; 3];
                        for (i, b) in buttons.iter_mut().enumerate() {
                            let tone = if UPDATE_MODES[i] == u.mode {
                                Tone::Primary
                            } else {
                                Tone::Secondary
                            };
                            *b = Some((Self::update_modes(env)[i], tone));
                        }
                        self.ask = Some((
                            Ask::Updates,
                            Dialog {
                                icon: Some(Icon::Download),
                                title: String::from(t.set_updates),
                                text: String::from(t.set_upd_q),
                                buttons,
                            },
                        ));
                        Out::HANDLED
                    }
                    Item::TimeZone => {
                        self.page = Page::TimeZone;
                        Out::HANDLED
                    }
                    Item::WakeWord => {
                        let Some(wake) = self.wake.as_mut() else {
                            return Out::HANDLED;
                        };
                        if wake.enabled {
                            wake.enabled = false;
                            return Out::act(Action::SetWakeWord(false));
                        }
                        // switching it on means the microphone listens and clips leave the
                        // device: the user is told before, not after
                        self.ask = Some((
                            Ask::WakeOn,
                            Dialog {
                                icon: Some(Icon::Hearing),
                                title: String::from(t.set_wake_q),
                                text: String::from(t.set_wake_text),
                                buttons: [
                                    Some((t.cancel, Tone::Secondary)),
                                    Some((t.set_wake_yes, Tone::Primary)),
                                    None,
                                ],
                            },
                        ));
                        Out::HANDLED
                    }
                    Item::WakeSens => {
                        // The current choice is the highlighted one.
                        let now = self.wake.unwrap_or_default().sensitivity;
                        let tone = |s: WakeSensitivity| {
                            if s == now {
                                Tone::Primary
                            } else {
                                Tone::Secondary
                            }
                        };
                        self.ask = Some((
                            Ask::WakeSens,
                            Dialog {
                                icon: Some(Icon::Hearing),
                                title: String::from(t.set_wake_sens),
                                text: String::from(t.set_wake_sens_q),
                                buttons: [
                                    Some((t.set_wake_relaxed, tone(WakeSensitivity::Relaxed))),
                                    Some((t.set_wake_default, tone(WakeSensitivity::Default))),
                                    Some((t.set_wake_strict, tone(WakeSensitivity::Strict))),
                                ],
                            },
                        ));
                        Out::HANDLED
                    }
                    Item::App => {
                        let Some(app) = &self.app else {
                            return Out::HANDLED;
                        };
                        self.ask = Some((Ask::App, app_menu(app, env, true)));
                        Out::HANDLED
                    }
                    Item::Home => {
                        // Only an app can be switched away from.
                        let Some(app) = &self.home_app else {
                            return Out::HANDLED;
                        };
                        self.ask = Some((
                            Ask::Home,
                            Dialog {
                                icon: Some(Icon::Home),
                                title: app.clone(),
                                text: String::from(t.set_home_q),
                                buttons: [
                                    Some((t.set_home_keep, Tone::Secondary)),
                                    Some((t.set_home_use_clock, Tone::Primary)),
                                    None,
                                ],
                            },
                        ));
                        Out::HANDLED
                    }
                    Item::Permissions => {
                        self.ask = Some((
                            Ask::Permissions,
                            Dialog {
                                icon: Some(Icon::Shield),
                                title: String::from(t.set_permissions),
                                text: String::from(t.set_perm_q),
                                buttons: [
                                    Some((t.set_perm_ask, Tone::Secondary)),
                                    Some((t.set_perm_always, Tone::Secondary)),
                                    Some((t.set_perm_never, Tone::Secondary)),
                                ],
                            },
                        ));
                        Out::HANDLED
                    }
                    Item::Reboot => {
                        self.ask = Some((
                            Ask::Reboot,
                            Dialog {
                                icon: Some(Icon::Restart),
                                title: String::from(t.set_reboot_q),
                                text: String::new(),
                                buttons: [
                                    Some((t.cancel, Tone::Secondary)),
                                    Some((t.set_reboot_yes, Tone::Danger)),
                                    None,
                                ],
                            },
                        ));
                        Out::HANDLED
                    }
                    Item::Volume | Item::Brightness => Out::NONE,
                }
            }
            _ => Out::NONE,
        }
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        let a = self.area(env);
        match inp {
            Inp::Back => {
                d.add(env.lay.full);
                if self.ask.take().is_some() {
                    return Out::HANDLED;
                }
                if self.page != Page::Main {
                    self.page = Page::Main;
                    return Out::HANDLED;
                }
                Out::nav(Nav::Back)
            }
            Inp::Touch { .. } | Inp::Tick if self.ask.is_none() => {
                let main = self.items().1;
                let (list, n) = match (self.page, self.about_items()) {
                    (Page::Main, _) => (&mut self.list, main),
                    (Page::About, Some((_, n))) => (&mut self.about, n),
                    _ => return Out::NONE,
                };
                match list.input(inp, a, n, env.lay.row_h(), false, env, d) {
                    ListEv::Tap(i, _) => self.activate(Z_ROW + i as u16, env, d),
                    _ => Out::NONE,
                }
            }
            _ => Out::NONE,
        }
    }

    fn draw(&self, c: &mut Canvas<'_>, env: &Env) {
        let th = c.th;
        let t = env.t;
        let a = self.area(env);
        if let Some((_, dlg)) = &self.ask {
            dlg.draw(c, a, env);
            return;
        }
        c.fill(a, th.bg);
        match self.page {
            Page::Main => {
                let (items, n) = self.items();
                self.list
                    .draw(c, a, n, env.lay.row_h(), env, |c, i, r, held| {
                        let th = c.th;
                        let chev = Some((Icon::Chevron, th.text_faint));
                        // Narrow screens spend the width on words, not icons.
                        let narrow = r.w < 260;
                        let tz;
                        let mut rw = Row::new("");
                        match items[i] {
                            Item::Wifi => {
                                rw.title = t.wifi;
                                rw.lead = Lead::Icon(Icon::Wifi, th.text_dim);
                                rw.value = self
                                    .model
                                    .wifi_ssid
                                    .as_deref()
                                    .unwrap_or(t.set_not_connected);
                                rw.trail = chev;
                            }
                            Item::Account => {
                                rw.title = t.set_account;
                                rw.lead = Lead::Icon(Icon::Person, th.text_dim);
                                rw.value =
                                    self.model.account.as_deref().unwrap_or(t.set_signed_out);
                                rw.trail = chev;
                            }
                            Item::Volume | Item::Brightness => {
                                let vol = items[i] == Item::Volume;
                                rw.title = if vol { t.set_volume } else { t.set_brightness };
                                rw.lead = Lead::Icon(
                                    if vol { Icon::Speaker } else { Icon::Brightness },
                                    th.text_dim,
                                );
                                let (minus, bar, plus) = Self::stepper(r);
                                let (dn, up, v) = if vol {
                                    (Z_VOL_DN, Z_VOL_UP, self.model.volume)
                                } else {
                                    (Z_BRI_DN, Z_BRI_UP, self.model.brightness)
                                };
                                // The title only gets the room left of the stepper.
                                let old = c.push_clip(Rect::new(r.x, r.y, minus.x - 4 - r.x, r.h));
                                if narrow {
                                    rw.lead = Lead::None;
                                }
                                if r.w < BAR_W {
                                    // (the title over the level)
                                    rw.sub = " ";
                                }
                                row(c, r, &rw, false);
                                c.set_clip(old);
                                for (zr, id, ic) in
                                    [(minus, dn, Icon::Minus), (plus, up, Icon::Plus)]
                                {
                                    Self::step_button(c, zr, ic, env.held(id), th.bg);
                                }
                                progress(c, bar, Some(v), env, th.bg);
                                return;
                            }
                            Item::Permissions => {
                                rw.title = t.set_permissions;
                                rw.lead = Lead::Icon(Icon::Shield, th.text_dim);
                                rw.value = self.perm_text(env);
                                rw.trail = chev;
                            }
                            Item::Skill => {
                                rw.title = t.skill_title;
                                rw.lead = Lead::Icon(Icon::Bot, th.text_dim);
                                rw.value = match self.skill {
                                    SkillState::Installed {
                                        update_available: true,
                                    } => t.skill_outdated,
                                    SkillState::Installed { .. } => t.skill_on,
                                    _ => t.skill_off,
                                };
                                rw.trail = chev;
                            }
                            Item::Home => {
                                rw.title = t.set_home;
                                rw.lead = Lead::Icon(Icon::Home, th.text_dim);
                                rw.value = self.home_app.as_deref().unwrap_or(t.set_home_clock);
                                rw.trail = self
                                    .home_app
                                    .is_some()
                                    .then_some((Icon::Chevron, th.text_faint));
                            }
                            Item::WakeWord => {
                                rw.title = t.set_wake;
                                rw.lead = Lead::Icon(Icon::Hearing, th.text_dim);
                                rw.value = if self.wake.is_some_and(|w| w.enabled) {
                                    t.set_on
                                } else {
                                    t.set_off
                                };
                            }
                            Item::WakeAct => {
                                let msg =
                                    self.wake.unwrap_or_default().action == WakeAction::Message;
                                rw.title = t.set_wake_act;
                                rw.lead = Lead::Icon(
                                    if msg { Icon::Chat } else { Icon::Call },
                                    th.text_dim,
                                );
                                rw.value = if msg { t.set_wake_msg } else { t.chat_call };
                            }
                            Item::Updates => {
                                let mode = self.update.as_ref().map_or(0, |u| u.mode as usize);
                                rw.title = t.set_updates;
                                rw.lead = Lead::Icon(Icon::Download, th.text_dim);
                                rw.value = Self::update_modes(env)[mode];
                                rw.trail = chev;
                            }
                            Item::WakeSens => {
                                rw.title = t.set_wake_sens;
                                rw.lead = Lead::Icon(Icon::Mic, th.text_dim);
                                rw.value = match self.wake.unwrap_or_default().sensitivity {
                                    WakeSensitivity::Relaxed => t.set_wake_relaxed,
                                    WakeSensitivity::Default => t.set_wake_default,
                                    WakeSensitivity::Strict => t.set_wake_strict,
                                };
                                rw.trail = chev;
                            }
                            Item::TimeZone => {
                                tz = utc_offset(self.utc_offset);
                                rw.title = t.set_timezone;
                                rw.lead = Lead::Icon(Icon::Language, th.text_dim);
                                rw.value = tz.as_str();
                                rw.trail = chev;
                            }
                            Item::App => {
                                rw.title = t.set_app;
                                rw.lead = Lead::Icon(Icon::App, th.text_dim);
                                rw.value = self.app.as_deref().unwrap_or("");
                                rw.trail = chev;
                            }
                            Item::About => {
                                rw.title = t.set_about;
                                rw.lead = Lead::Icon(Icon::Info, th.text_dim);
                                rw.trail = chev;
                            }
                            Item::Reboot => {
                                rw.title = t.set_reboot;
                                rw.lead = Lead::Icon(Icon::Restart, th.text_dim);
                            }
                        }
                        if narrow {
                            rw.lead = Lead::None;
                            // A long title leaves no room: the value goes below.
                            if r.w < BAR_W && items[i] != Item::WakeWord
                                || matches!(items[i], Item::WakeAct | Item::Updates)
                            {
                                (rw.sub, rw.value) = (rw.value, "");
                            }
                        }
                        row(c, r, &rw, held);
                    });
            }
            Page::Account => {
                let (content, r) = button_row(a, 1, &env.lay);
                match &self.model.account {
                    Some(acc) => {
                        // The label first, then whom.
                        placard_labeled(
                            c,
                            content,
                            (Icon::Person, th.accent),
                            t.set_signed_in_as,
                            acc,
                        );
                        button(
                            c,
                            r[0],
                            t.set_sign_out,
                            Some(Icon::Logout),
                            Tone::Secondary,
                            env.held(Z_ACCOUNT_BTN),
                            th.bg,
                        );
                    }
                    None => {
                        placard(
                            c,
                            content,
                            &Placard {
                                icon: Some((Icon::Person, th.text_faint)),
                                spinner: false,
                                title: t.set_signed_out,
                                text: "",
                            },
                            env,
                        );
                        button(
                            c,
                            r[0],
                            t.set_sign_in,
                            None,
                            Tone::Primary,
                            env.held(Z_ACCOUNT_BTN),
                            th.bg,
                        );
                    }
                }
            }
            Page::About => {
                if let (Some(u), Some((items, n))) = (&self.update, self.about_items()) {
                    let mut ver = String::new();
                    let _ = write!(ver, "{} {} · {}", t.about_version, u.version, u.slot);
                    let mut again = String::new();
                    let _ = write!(again, "{} {}", t.upd_reinstall, u.version);
                    let mut scratch = String::new();
                    let state: &str = match &u.state {
                        UpdateState::Idle => "",
                        UpdateState::Checking => t.upd_checking,
                        UpdateState::UpToDate => t.upd_current,
                        UpdateState::Downloading { version, percent } => {
                            let _ =
                                write!(scratch, "{} {version} · {percent} %", t.upd_downloading);
                            &scratch
                        }
                        UpdateState::Ready { .. } => t.upd_ready,
                        UpdateState::Verifying => t.upd_verifying,
                        UpdateState::Failed(why) => why,
                    };
                    let ready = matches!(u.state, UpdateState::Ready { .. });
                    self.about
                        .draw(c, a, n, env.lay.row_h(), env, |c, i, r, held| {
                            let th = c.th;
                            let mut rw = Row::new("");
                            match items[i] {
                                // The board's name, the version and slot below it.
                                Ab::Version => (rw.title, rw.sub) = (&u.board, &ver),
                                Ab::Check => {
                                    rw.title = t.upd_check;
                                    rw.trail = Some((Icon::Refresh, th.text_dim));
                                }
                                Ab::State => {
                                    // Up to two lines; with an update ready it is a button.
                                    let bg = if held { th.surface_hi } else { th.bg };
                                    let w = r.w - if ready { 60 } else { 24 };
                                    let font = if ready { &BODY } else { &SMALL };
                                    let para = Para::plain(state, font).lines(2);
                                    let fg = if ready { th.text } else { th.text_dim };
                                    draw_para(
                                        c,
                                        r.x + 12,
                                        r.cy() - measure_para(&para, w).h / 2,
                                        w,
                                        &para,
                                        &Colors::on(th, fg, bg),
                                    );
                                    if ready {
                                        icon(
                                            c,
                                            r.right() - 36,
                                            r.cy() - 12,
                                            24,
                                            Icon::Restart,
                                            fg,
                                            bg,
                                        );
                                    }
                                    return;
                                }
                                Ab::Reinstall => {
                                    rw.title = &again;
                                    rw.trail = Some((Icon::Download, th.text_dim));
                                }
                                Ab::Candidates => {
                                    rw.title = t.upd_candidates;
                                    let on = if u.candidates { t.set_on } else { t.set_off };
                                    if r.w < 260 {
                                        rw.sub = on;
                                    } else {
                                        rw.value = on;
                                    }
                                }
                                Ab::Info(j) => {
                                    self.about_rows(env, &mut |k, name, v| {
                                        if k == j {
                                            let mut rw = Row::new(name);
                                            if r.w < 260 {
                                                rw.sub = v;
                                            } else {
                                                rw.value = v;
                                            }
                                            row(c, r, &rw, held);
                                        }
                                    });
                                    return;
                                }
                            }
                            row(c, r, &rw, held);
                        });
                    return;
                }
                let rh = (a.h / 5).clamp(24, 36);
                self.about_rows(env, &mut |i, k, v| {
                    let r = Rect::new(a.x + 12, a.y + 4 + i as i32 * rh, a.w - 24, rh);
                    let kw = label(c, r, k, &BODY, th.text_dim, th.bg, Align::Left);
                    label(
                        c,
                        Rect::new(r.x + kw + 10, r.y, r.w - kw - 10, r.h),
                        v,
                        &BODY,
                        th.text,
                        th.bg,
                        Align::Right,
                    );
                    if i < 4 {
                        c.fill(Rect::new(r.x, r.bottom() - 1, r.w, 1), th.divider);
                    }
                });
            }
            Page::TimeZone => {
                let (top, rows) = Self::tz_layout(a, env);
                let value = utc_offset(self.utc_offset);
                // The 32 px face has no minus sign; the title face has.
                label(
                    c,
                    top,
                    value.as_str(),
                    &TITLE,
                    th.text,
                    th.bg,
                    Align::Center,
                );
                let names = [t.set_tz_hour, t.set_tz_quarter];
                for (i, (minus, mid, plus)) in rows.iter().enumerate() {
                    Self::step_button(c, *minus, Icon::Minus, env.held(Z_TZ[2 * i]), th.bg);
                    Self::step_button(c, *plus, Icon::Plus, env.held(Z_TZ[2 * i + 1]), th.bg);
                    label(
                        c,
                        mid.inset_xy(4, 0),
                        names[i],
                        &BODY,
                        th.text_dim,
                        th.bg,
                        Align::Center,
                    );
                }
            }
        }
    }

    fn tick_ms(&self, _env: &Env) -> Option<u32> {
        (self.list.animating() || self.about.animating()).then_some(25)
    }
}

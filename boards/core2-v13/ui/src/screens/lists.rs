//! Bots list and the chats (sessions) of one bot.

use alloc::string::String;
use alloc::vec::Vec;

use uikit::avatar::{face, Avatar, Face, Portrait};
use uikit::canvas::Canvas;
use uikit::geom::{Dirty, Rect};
use uikit::icons::Icon;
use uikit::util::age;
use uimodel::MAX_LIST_ITEMS;
use uimodel::{Action, BotItem, Listing, LoadFail, Route, SessionItem, SessionKind};

use crate::widgets::{
    button, button_row, placard, placard_spinner, progress, row, Chrome, Env, Inp, Lead, List,
    ListEv, Nav, Out, Placard, Row, Tone, Zones, SPIN_MS, Z_BACK, Z_GEAR, Z_ROW,
};

use super::{load_fail_text, Screen};

const Z_RELOAD: u16 = 1;

/// Items plus loading/failure state, shared by both lists.
pub(crate) struct Catalog<T> {
    pub items: Vec<T>,
    loading: bool,
    loaded: bool,
    fail: Option<LoadFail>,
    list: List,
}

impl<T> Default for Catalog<T> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            loading: false,
            loaded: false,
            fail: None,
            list: List::default(),
        }
    }
}

enum View {
    Rows,
    Loading,
    Failed(LoadFail),
    Empty,
}

impl<T> Catalog<T> {
    pub fn set(&mut self, l: Listing<T>) {
        match l {
            Listing::Loading => {
                self.loading = true;
                self.fail = None;
            }
            Listing::Items(mut v) => {
                v.truncate(MAX_LIST_ITEMS);
                self.items = v;
                self.loading = false;
                self.loaded = true;
                self.fail = None;
            }
            Listing::Failed(f) => {
                self.loading = false;
                self.fail = Some(f);
            }
        }
    }

    pub fn start_loading(&mut self) {
        self.loading = true;
        self.fail = None;
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn loaded(&self) -> bool {
        self.loaded || self.loading
    }

    fn view(&self) -> View {
        if !self.items.is_empty() {
            View::Rows
        } else if let Some(f) = self.fail {
            View::Failed(f)
        } else if self.loading || !self.loaded {
            View::Loading
        } else {
            View::Empty
        }
    }

    fn zones(&self, a: Rect, env: &Env, z: &mut Zones) {
        match self.view() {
            View::Rows => self.list.zones(a, self.items.len(), env.lay.row_h(), z),
            View::Failed(_) => z.add(Z_RELOAD, button_row(a, 1, &env.lay).1[0]),
            _ => {}
        }
    }

    fn loading_placard(env: &Env) -> Placard<'static> {
        Placard {
            icon: None,
            spinner: true,
            title: env.t.loading,
            text: "",
        }
    }

    /// Scrolling, taps and animation. Returns the list event.
    fn input(&mut self, inp: &Inp, a: Rect, env: &Env, d: &mut Dirty) -> ListEv {
        match self.view() {
            View::Rows => {
                if matches!(inp, Inp::Tick) && self.loading && env.stepped(40) {
                    d.add(Rect::new(a.x, a.y, a.w, 3));
                }
                self.list
                    .input(inp, a, self.items.len(), env.lay.row_h(), true, env, d)
            }
            View::Loading => {
                if matches!(inp, Inp::Tick) && env.stepped(SPIN_MS) {
                    d.add(placard_spinner(a, &Self::loading_placard(env)));
                }
                ListEv::None
            }
            _ => ListEv::None,
        }
    }

    fn draw(
        &self,
        c: &mut Canvas<'_>,
        a: Rect,
        env: &Env,
        empty: (&str, &str),
        mut paint: impl FnMut(&mut Canvas<'_>, &T, Rect, bool),
    ) {
        let th = c.th;
        c.fill(a, th.bg);
        match self.view() {
            View::Rows => {
                self.list.draw(
                    c,
                    a,
                    self.items.len(),
                    env.lay.row_h(),
                    env,
                    |c, i, r, held| paint(c, &self.items[i], r, held),
                );
                if self.loading {
                    progress(c, Rect::new(a.x, a.y, a.w, 3), None, env, th.bg);
                }
            }
            View::Loading => placard(c, a, &Self::loading_placard(env), env),
            View::Failed(f) => {
                let (content, r) = button_row(a, 1, &env.lay);
                placard(
                    c,
                    content,
                    &Placard {
                        icon: Some((Icon::CloudOff, th.text_faint)),
                        spinner: false,
                        title: load_fail_text(env, f),
                        text: "",
                    },
                    env,
                );
                button(
                    c,
                    r[0],
                    env.t.retry,
                    Some(Icon::Refresh),
                    Tone::Secondary,
                    env.held(Z_RELOAD),
                    th.bg,
                );
            }
            View::Empty => {
                placard(
                    c,
                    a,
                    &Placard {
                        icon: Some((Icon::Chat, th.text_faint)),
                        spinner: false,
                        title: empty.0,
                        text: empty.1,
                    },
                    env,
                );
            }
        }
    }

    fn tick_ms(&self, _env: &Env) -> Option<u32> {
        if self.list.animating() {
            Some(25)
        } else if self.loading || (self.items.is_empty() && !self.loaded && self.fail.is_none()) {
            Some(40)
        } else {
            None
        }
    }
}

/// The bots list.
#[derive(Default)]
pub(crate) struct Bots {
    pub cat: Catalog<BotItem>,
    /// What the station said about how bots look, by bot handle.
    avatars: Vec<(u32, Avatar)>,
}

impl Bots {
    pub fn update(&mut self, l: Listing<BotItem>, env: &Env, d: &mut Dirty) {
        self.cat.set(l);
        d.add(env.lay.body());
    }

    pub fn name_of(&self, id: u32) -> &str {
        self.cat
            .items
            .iter()
            .find(|b| b.id == id)
            .map_or("", |b| b.name.as_str())
    }

    /// Remember how a bot is pictured. Returns true if that changed.
    pub fn set_avatar(&mut self, bot: u32, avatar: Avatar) -> bool {
        match self.avatars.iter_mut().find(|a| a.0 == bot) {
            Some(slot) if slot.1 == avatar => false,
            Some(slot) => {
                slot.1 = avatar;
                true
            }
            None => {
                if self.avatars.len() >= MAX_LIST_ITEMS {
                    self.avatars.remove(0);
                }
                self.avatars.push((bot, avatar));
                true
            }
        }
    }

    fn avatar_of(&self, bot: u32) -> Option<&Avatar> {
        self.avatars.iter().find(|a| a.0 == bot).map(|a| &a.1)
    }

    /// Everything needed to picture a bot elsewhere (chat header, call).
    pub fn portrait(&self, bot: u32, fallback_name: &str) -> Portrait {
        let item = self.cat.items.iter().find(|b| b.id == bot);
        Portrait {
            avatar: self.avatar_of(bot).cloned(),
            name: String::from(item.map_or(fallback_name, |b| b.name.as_str())),
            color: item.map_or(0, |b| b.color),
        }
    }
}

impl Screen for Bots {
    fn chrome(&self, env: &Env) -> Chrome<'_> {
        let t = env.t;
        Chrome {
            gear: true,
            keys: [("", Z_BACK), ("", Z_RELOAD), ("", Z_GEAR)],
            ..Chrome::titled(t.bots_title)
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        self.cat.zones(env.lay.body(), env, z);
    }

    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out {
        match id {
            Z_RELOAD => {
                self.cat.start_loading();
                d.add(env.lay.body());
                Out::act(Action::LoadBots)
            }
            id if id >= Z_ROW => match self.cat.items.get((id - Z_ROW) as usize) {
                // Straight into the bot's main chat.
                Some(b) => Out::both(Action::OpenBot { bot: b.id }, Nav::Push(Route::Chat)),
                None => Out::NONE,
            },
            _ => Out::NONE,
        }
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        if matches!(inp, Inp::Back) {
            return Out::nav(Nav::Back);
        }
        match self.cat.input(inp, env.lay.body(), env, d) {
            ListEv::Tap(i, _) => self.activate(Z_ROW + i as u16, env, d),
            ListEv::Refresh => self.activate(Z_RELOAD, env, d),
            ListEv::None => Out::NONE,
        }
    }

    fn draw(&self, c: &mut Canvas<'_>, env: &Env) {
        let t = env.t;
        self.cat.draw(
            c,
            env.lay.body(),
            env,
            (t.bots_empty, t.bots_empty_hint),
            |c, b, r, held| {
                // The app's row: avatar, name, one preview line, unread dot.
                // No time stamp; a working bot shows three dots in its colour
                // in place of its face and keeps its preview.
                let mut rw = Row::new(&b.name);
                rw.bold = true;
                let f = face(self.avatar_of(b.id), &b.name, b.color, c.th);
                rw.lead = match (b.running, &f) {
                    (true, Face::Shape(_, col)) => Lead::Busy(*col),
                    (true, _) => Lead::Busy(c.th.text_dim),
                    _ => Lead::Bot(f),
                };
                rw.sub = &b.preview;
                rw.badge = b.unread;
                row(c, r, &rw, held);
            },
        );
    }

    fn tick_ms(&self, env: &Env) -> Option<u32> {
        self.cat.tick_ms(env)
    }
}

/// The chats of one bot.
#[derive(Default)]
pub(crate) struct Sessions {
    pub cat: Catalog<SessionItem>,
    pub bot: u32,
    pub title: String,
    /// The bot these chats belong to.
    pub who: Portrait,
}

impl Sessions {
    pub fn open(&mut self, bot: u32, title: &str) {
        self.cat.clear();
        self.cat.start_loading();
        self.bot = bot;
        self.title = String::from(title);
    }

    pub fn update(&mut self, l: Listing<SessionItem>, env: &Env, d: &mut Dirty) {
        self.cat.set(l);
        d.add(env.lay.body());
    }

    pub fn loaded(&self) -> bool {
        self.cat.loaded()
    }

    /// The main session of the bot, if listed.
    pub fn main_session(&self) -> Option<u32> {
        self.cat
            .items
            .iter()
            .find(|s| s.kind == SessionKind::Main)
            .map(|s| s.id)
    }

    /// Title for a chat opened from this list.
    pub fn title_of(&self, session: u32) -> String {
        match self.cat.items.iter().find(|s| s.id == session) {
            Some(s) if !s.title.is_empty() => s.title.clone(),
            _ => self.title.clone(),
        }
    }
}

/// Default title of a session without one.
fn kind_title(kind: SessionKind, env: &Env) -> &'static str {
    let t = env.t;
    match kind {
        SessionKind::Main => t.session_main,
        SessionKind::Direct => t.session_direct,
        SessionKind::Group => t.session_group,
        SessionKind::External => t.session_external,
        SessionKind::SlackDm => t.session_slack_dm,
        SessionKind::SlackThread => t.session_slack_thread,
        SessionKind::TeamsDm => t.session_teams_dm,
        SessionKind::TeamsThread => t.session_teams_thread,
        SessionKind::TeamsGroup => t.session_teams_group,
    }
}

/// Where the conversation takes place, in the app's words (shown under the
/// title when there is no message preview).
fn kind_place(kind: SessionKind, env: &Env) -> &'static str {
    let t = env.t;
    match kind {
        SessionKind::Main => "",
        SessionKind::Direct | SessionKind::SlackDm => t.session_in_dm,
        SessionKind::Group => t.session_group,
        SessionKind::External => t.session_external,
        SessionKind::SlackThread => t.session_in_slack,
        SessionKind::TeamsDm | SessionKind::TeamsThread | SessionKind::TeamsGroup => {
            t.session_in_teams
        }
    }
}

fn kind_icon(kind: SessionKind) -> Icon {
    match kind {
        SessionKind::Main => Icon::Bot,
        SessionKind::Direct => Icon::Person,
        SessionKind::Group | SessionKind::TeamsGroup => Icon::Group,
        SessionKind::External => Icon::Language,
        SessionKind::SlackDm | SessionKind::TeamsDm => Icon::At,
        SessionKind::SlackThread | SessionKind::TeamsThread => Icon::Tag,
    }
}

impl Screen for Sessions {
    fn chrome(&self, env: &Env) -> Chrome<'_> {
        let t = env.t;
        Chrome {
            back: true,
            keys: [("", Z_BACK), ("", Z_RELOAD), ("", 0)],
            avatar: Some(self.who.face(env.th)),
            ..Chrome::titled(t.sessions_title)
        }
    }

    fn zones(&self, env: &Env, z: &mut Zones) {
        self.cat.zones(env.lay.body(), env, z);
    }

    fn activate(&mut self, id: u16, env: &Env, d: &mut Dirty) -> Out {
        match id {
            Z_RELOAD => {
                self.cat.start_loading();
                d.add(env.lay.body());
                Out::act(Action::LoadSessions { bot: self.bot })
            }
            id if id >= Z_ROW => match self.cat.items.get((id - Z_ROW) as usize) {
                Some(s) => Out::both(
                    Action::OpenChat {
                        bot: self.bot,
                        session: s.id,
                    },
                    Nav::Push(Route::Chat),
                ),
                None => Out::NONE,
            },
            _ => Out::NONE,
        }
    }

    fn input(&mut self, inp: &Inp, env: &Env, d: &mut Dirty) -> Out {
        if matches!(inp, Inp::Back) {
            return Out::nav(Nav::Back);
        }
        match self.cat.input(inp, env.lay.body(), env, d) {
            ListEv::Tap(i, _) => self.activate(Z_ROW + i as u16, env, d),
            ListEv::Refresh => self.activate(Z_RELOAD, env, d),
            ListEv::None => Out::NONE,
        }
    }

    fn draw(&self, c: &mut Canvas<'_>, env: &Env) {
        let t = env.t;
        self.cat.draw(
            c,
            env.lay.body(),
            env,
            (t.sessions_empty, ""),
            |c, s, r, held| {
                let age_s = s.age_s.map(|x| age(x, t));
                let title = if s.title.is_empty() {
                    kind_title(s.kind, env)
                } else {
                    s.title.as_str()
                };
                let mut rw = Row::new(title);
                rw.bold = true;
                rw.lead = if s.kind == SessionKind::Main {
                    // The main chat is the bot itself.
                    Lead::Bot(self.who.face(c.th))
                } else {
                    Lead::Icon(kind_icon(s.kind), c.th.text_dim)
                };
                rw.sub = if s.preview.is_empty() {
                    kind_place(s.kind, env)
                } else {
                    &s.preview
                };
                rw.right = age_s.as_ref().map_or("", |a| a.as_str());
                rw.badge = s.unread;
                row(c, r, &rw, held);
            },
        );
    }

    fn tick_ms(&self, env: &Env) -> Option<u32> {
        self.cat.tick_ms(env)
    }
}

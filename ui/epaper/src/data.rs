//! What the backend last said: the `uimodel::Model` updates, kept as they came (bounded). The
//! screens draw from this and from [`crate::Screen`] (where the user is); nothing here knows
//! about navigation.

use alloc::string::String;
use alloc::vec::Vec;

use uikit::qr::Qr;
use uimodel::{
    Avatar, BotActivity, BotItem, CallModel, Caption, ChatRow, ChatUpdate, HomeModel, Listing,
    LoadFail, Model, PermissionRequest, RemoteActivity, SessionItem, SettingsModel, SignInModel,
    SkillState, SonicModel, SonicPhase, Status, TalkModel, ToastKind, UpdateModel, UpdateQuestion,
    WakeCall, WakeSettings, WifiModel, WifiNet,
};

/// The chat being read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chat {
    /// Bot handle.
    pub bot: u32,
    /// Session handle.
    pub session: u32,
    /// Title for the status bar.
    pub title: String,
    /// The window, oldest first.
    pub rows: Vec<ChatRow>,
    /// Older rows exist on the server.
    pub more_older: bool,
    /// Newer rows exist on the server: older ones were loaded into a full window and its
    /// newest rows made room for them (the window is not at the live end).
    pub more_newer: bool,
    /// Rows a page starts at, whatever the pages around them: where a load joined rows to
    /// the window ([`ChatUpdate::Older`]: its old first row, [`ChatUpdate::Newer`]: the first
    /// new row). The page turned to after the load ends or starts right at the line the user
    /// read last: nothing is skipped, nothing shown twice.
    pub seams: Vec<u32>,
    /// What the bot is doing.
    pub activity: Option<BotActivity>,
    /// A row arrived while older pages are read ("↓ new" in the title).
    pub unseen: bool,
    /// Loading failed.
    pub failed: Option<LoadFail>,
    /// Still loading (no rows yet).
    pub loading: bool,
}

impl Chat {
    fn seam(&mut self, id: u32) {
        if !self.seams.contains(&id) {
            self.seams.push(id);
        }
    }
}

/// The call: phase from `Model::Call`, the rest kept by the frontend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// Phase and mute.
    pub model: CallModel,
    /// Who is called.
    pub name: String,
    /// Whole minutes since the line came up.
    pub minutes: u16,
    /// The bot's last caption.
    pub caption: Option<Caption>,
    /// The bot was cut off (by voice or key, [`Model::CallCut`]): the caption ends in "…".
    pub interrupted: bool,
}

/// The latest backend state.
#[derive(Debug, Clone, Default)]
pub struct Data {
    /// Status bar.
    pub status: Status,
    /// The wake-word detector is armed (the ear in the status bar).
    pub ear: bool,
    /// What the bot does on the station (replaces the title).
    pub remote: Option<RemoteActivity>,
    /// Boot progress line.
    pub boot: String,
    /// Wi-Fi state.
    pub wifi: Option<WifiModel>,
    /// The last scan, kept while connecting.
    pub networks: Vec<WifiNet>,
    /// Password by sound: the page URL.
    pub sonic_url: Option<String>,
    /// ... and its QR code, encoded once per session: by the sender
    /// ([`uimodel::SonicModel::Invite`]'s `qr`, on the other core), or here. Never per frame:
    /// the UI's task shares its core with the receiver and the audio engine, and an encoding
    /// holds that core for about 0.2 s (`crates/sonic/README.md`).
    pub sonic_qr: Option<Qr>,
    /// The height of the password page's QR box on this glass.
    pub(crate) sonic_qr_px: i32,
    /// Password by sound: the receiver.
    pub sonic: Option<SonicPhase>,
    /// Sign-in.
    pub signin: Option<SignInModel>,
    /// The station's skill.
    pub skill: SkillState,
    /// Home.
    pub home: HomeModel,
    /// Bots.
    pub bots: Option<Listing<BotItem>>,
    /// Avatars by bot handle.
    pub avatars: Vec<(u32, Avatar)>,
    /// Sessions per bot (only bots with more than the main chat get rows).
    pub sessions: Vec<(u32, Vec<SessionItem>)>,
    /// The bot whose sessions `Model::Sessions` answers (the frontend asks one bot at a time).
    pub sessions_for: Option<u32>,
    /// The chat being read.
    pub chat: Chat,
    /// The call.
    pub call: Option<Call>,
    /// Push-to-talk.
    pub talk: Option<TalkModel>,
    /// Permission prompt.
    pub permission: Option<PermissionRequest>,
    /// Settings values.
    pub settings: SettingsModel,
    /// UTC offset in minutes.
    pub utc_offset: i16,
    /// Wake word settings (`None`: no wake word on this station).
    pub wake: Option<WakeSettings>,
    /// The "Hey Grok" overlay.
    pub wake_call: Option<WakeCall>,
    /// Self-update (`None`: the station cannot update itself).
    pub update: Option<UpdateModel>,
    /// The updater's question.
    pub update_ask: Option<UpdateQuestion>,
    /// The foreground app.
    pub app: Option<uimodel::AppModel>,
    /// The toast in the hint bar.
    pub toast: Option<(ToastKind, String)>,
}

impl Default for Call {
    fn default() -> Self {
        Self {
            model: CallModel {
                phase: uimodel::CallPhase::Connecting,
                muted: false,
            },
            name: String::new(),
            minutes: 0,
            caption: None,
            interrupted: false,
        }
    }
}

impl Data {
    /// Take a backend update.
    pub fn apply(&mut self, m: Model) {
        match m {
            Model::Status(s) => self.status = s,
            Model::AudioLevel { .. } | Model::ShowToolRows(_) | Model::WakeProceed => {}
            Model::Boot(s) => self.boot = s,
            Model::Wifi(w) => {
                if let WifiModel::Networks(n) = &w {
                    self.networks = n.clone();
                }
                self.wifi = Some(w);
            }
            Model::Sonic(SonicModel::Invite { url, qr }) => {
                // (the station's: `crate::screens::sonic_qr`; another sender's is taken if
                // its modules are as large here, 3 px)
                let px = self.sonic_qr_px;
                self.sonic_qr = qr
                    .filter(|q| q.fit(px).scale >= 3)
                    .or_else(|| Qr::encode(&url, px));
                self.sonic_url = Some(url);
                self.sonic = Some(SonicPhase::Waiting);
            }
            Model::Sonic(SonicModel::Phase(p)) => self.sonic = Some(p),
            Model::SignIn(s) => self.signin = Some(s),
            Model::Skill(s) => self.skill = s,
            Model::Home(h) => self.home = h,
            Model::Bots(b) => self.bots = Some(b),
            Model::BotAvatar { bot, avatar } => {
                self.avatars.retain(|(b, _)| *b != bot);
                if self.avatars.len() < uimodel::MAX_LIST_ITEMS {
                    self.avatars.push((bot, avatar));
                }
            }
            Model::Sessions(Listing::Items(items)) => {
                if let Some(bot) = self.sessions_for {
                    self.sessions.retain(|(b, _)| *b != bot);
                    self.sessions.push((bot, items));
                }
            }
            Model::Sessions(_) => {}
            Model::Chat(u) => self.chat_update(u),
            Model::Dictation(_) => {}
            Model::Call(model) => {
                let call = self.call.get_or_insert_with(Call::default);
                if model.phase == uimodel::CallPhase::Speaking {
                    // (a new answer: whole until it is cut)
                    call.interrupted = false;
                }
                call.model = model;
            }
            // The bot was cut off, by a key or by voice (barge-in). An answer that ends by
            // itself sends none: `Speaking` → `Listening` alone is a turn that ended.
            Model::CallCut => {
                if let Some(call) = &mut self.call {
                    call.interrupted = true;
                }
            }
            Model::Caption(c) => {
                if let (Some(call), uimodel::Speaker::Bot) = (self.call.as_mut(), c.who) {
                    call.caption = Some(c);
                }
            }
            Model::Remote(RemoteActivity::Idle) => self.remote = None,
            Model::Remote(r) => self.remote = Some(r),
            Model::Permission(p) => self.permission = p,
            Model::Settings(s) => self.settings = s,
            Model::Toast(k, s) => self.toast = Some((k, s)),
            Model::App(a) => self.app = a,
            Model::UtcOffset(o) => self.utc_offset = o,
            Model::WakeWord(w) => self.wake = w,
            Model::WakeListening(on) => self.ear = on,
            Model::WakeCall(w) => self.wake_call = w,
            Model::Update(u) => self.update = u,
            Model::UpdateAsk(q) => self.update_ask = q,
            Model::Talk(t) => self.talk = t,
        }
    }

    fn chat_update(&mut self, u: ChatUpdate) {
        let chat = &mut self.chat;
        match u {
            ChatUpdate::Open {
                bot,
                session,
                title,
                rows,
                more_older,
            } => {
                *chat = Chat {
                    bot,
                    session,
                    title,
                    rows,
                    more_older,
                    ..Chat::default()
                };
            }
            ChatUpdate::Older {
                mut rows,
                more_older,
            } => {
                if let Some(first) = chat.rows.first() {
                    chat.seam(first.id);
                }
                rows.append(&mut chat.rows);
                chat.rows = rows;
                chat.more_older = more_older;
                // A full window gives up its newest rows, as the Core2's does (and as the
                // station expects): the rows just loaded are what the user turned the page for.
                if chat.rows.len() > uimodel::MAX_CHAT_ROWS {
                    chat.rows.truncate(uimodel::MAX_CHAT_ROWS);
                    chat.more_newer = true;
                }
            }
            ChatUpdate::Newer {
                mut rows,
                more_newer,
            } => {
                if let Some(first) = rows.first() {
                    chat.seam(first.id);
                }
                chat.rows.append(&mut rows);
                chat.more_newer = more_newer;
            }
            ChatUpdate::Upsert(row) => match chat.rows.iter_mut().find(|r| r.id == row.id) {
                Some(r) => *r = row,
                // (a new row while older pages are loaded: the station sends none; it is read
                // when the window comes back to the live end)
                None if chat.more_newer => {}
                None => chat.rows.push(row),
            },
            ChatUpdate::Remove(id) => chat.rows.retain(|r| r.id != id),
            ChatUpdate::Preview(_) => {}
            ChatUpdate::Activity(BotActivity::Idle) => chat.activity = None,
            ChatUpdate::Activity(a) => chat.activity = Some(a),
            ChatUpdate::Failed(f) => chat.failed = Some(f),
        }
        // Too many rows at the newest end: the oldest make room (they are loaded again when
        // the user pages up to them).
        let excess = chat.rows.len().saturating_sub(uimodel::MAX_CHAT_ROWS);
        if excess > 0 {
            chat.rows.drain(..excess);
            chat.more_older = true;
        }
        let rows = &chat.rows;
        chat.seams.retain(|s| rows.iter().any(|r| r.id == *s));
    }

    /// The avatar of a bot: the backend's, or one derived from the name.
    pub fn avatar(&self, bot: &BotItem) -> Avatar {
        self.avatars
            .iter()
            .find(|(b, _)| *b == bot.id)
            .map(|(_, a)| a.clone())
            .unwrap_or_else(|| Avatar::generated(&bot.name, "", ""))
    }

    /// The sessions of a bot shown as thread rows (none for a bot with only its main chat).
    pub fn threads(&self, bot: u32) -> &[SessionItem] {
        self.sessions
            .iter()
            .find(|(b, _)| *b == bot)
            .map(|(_, s)| s.as_slice())
            .filter(|s| s.len() > 1)
            .unwrap_or(&[])
    }
}

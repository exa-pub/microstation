//! What the backend last said: the `uimodel::Model` updates, kept as they came (bounded). The
//! screens draw from this and from [`crate::Screen`] (where the user is); nothing here knows
//! about navigation.

use alloc::string::String;
use alloc::vec::Vec;

use uikit::qr::Qr;
use uimodel::{
    Avatar, BotActivity, BotItem, CallModel, Caption, ChatRow, ChatUpdate, DictationFail,
    HomeModel, Listing, LoadFail, Model, PermissionRequest, RemoteActivity, SessionItem,
    SettingsModel, SignInModel, SkillState, SonicModel, SonicPhase, Status, TalkModel, ToastKind,
    UpdateModel, UpdateQuestion, WakeCall, WakeSettings, WifiModel, WifiNet,
};

/// The chat on screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chat {
    /// Bot handle.
    pub bot: u32,
    /// Session handle (0 = the bot's main chat, not known yet).
    pub session: u32,
    /// Title for the status bar.
    pub title: String,
    /// The window, oldest first.
    pub rows: Vec<ChatRow>,
    /// Older rows exist on the server.
    pub more_older: bool,
    /// Newer rows exist on the server (older ones took the newest rows' place in the window).
    pub more_newer: bool,
    /// What the bot is doing.
    pub activity: Option<BotActivity>,
    /// The reply being written, as it streams.
    pub preview: Option<String>,
    /// A row arrived while older pages are read.
    pub unseen: bool,
    /// Loading failed.
    pub failed: Option<LoadFail>,
    /// Still loading (no rows yet).
    pub loading: bool,
}

/// Dictation in the open chat.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Dict {
    /// Not dictating.
    #[default]
    Idle,
    /// Recording since this time.
    Recording(u32),
    /// Waiting for the text.
    Recognising,
    /// The text, to send or to drop.
    Result(String),
    /// Nothing came of it.
    Failed(DictationFail),
}

/// The call: phase from `Model::Call`, the rest kept by the frontend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// Phase and mute.
    pub model: CallModel,
    /// Who is called.
    pub name: String,
    /// The bot (for its avatar), when known.
    pub bot: Option<u32>,
    /// When the line came up.
    pub since: Option<u32>,
    /// Seconds on the line (stepped by the frontend).
    pub secs: u32,
    /// The last caption.
    pub caption: Option<Caption>,
    /// The bot was cut off (by voice or key, [`Model::CallCut`]): the caption ends in "…".
    pub interrupted: bool,
}

impl Default for Call {
    fn default() -> Self {
        Self {
            model: CallModel {
                phase: uimodel::CallPhase::Connecting,
                muted: false,
            },
            name: String::new(),
            bot: None,
            since: None,
            secs: 0,
            caption: None,
            interrupted: false,
        }
    }
}

/// The recent audio levels of one direction, oldest first (a waveform's bars).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Levels(pub [u8; Levels::N]);

impl Default for Levels {
    fn default() -> Self {
        Self([0; Levels::N])
    }
}

impl Levels {
    /// How many are kept.
    pub const N: usize = 48;

    /// Record one (0 ..= 100).
    pub fn push(&mut self, v: u8) {
        self.0.copy_within(1.., 0);
        self.0[Self::N - 1] = v.min(100);
    }

    /// The newest.
    pub fn last(&self) -> u8 {
        self.0[Self::N - 1]
    }

    /// The newest `n`, oldest first.
    pub fn tail(&self, n: usize) -> &[u8] {
        &self.0[Self::N - n.min(Self::N)..]
    }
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
    /// ... and its QR code, encoded once per session (by the sender, or here; never per
    /// frame: the UI's task shares its core with the receiver).
    pub sonic_qr: Option<Qr>,
    /// Password by sound: the receiver.
    pub sonic: Option<SonicPhase>,
    /// Sign-in.
    pub signin: Option<SignInModel>,
    /// The sign-in page's QR code, encoded once per code.
    pub signin_qr: Option<Qr>,
    /// The QR boxes the profile draws in (pixels): what codes are encoded for.
    pub qr_px: (i32, i32),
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
    /// The chat on screen.
    pub chat: Chat,
    /// Draw tool rows in the transcript (a debug switch).
    pub show_tools: bool,
    /// Dictation.
    pub dict: Dict,
    /// The microphone's recent levels.
    pub mic: Levels,
    /// The speaker's recent levels.
    pub spk: Levels,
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
    /// A transient message.
    pub toast: Option<(ToastKind, String)>,
}

impl Data {
    /// Take a backend update.
    pub fn apply(&mut self, m: Model) {
        match m {
            Model::Status(s) => self.status = s,
            Model::AudioLevel { mic, speaker } => {
                self.mic.push(mic);
                self.spk.push(speaker);
            }
            Model::ShowToolRows(on) => self.show_tools = on,
            Model::WakeProceed => {}
            Model::Boot(s) => self.boot = s,
            Model::Wifi(w) => {
                if let WifiModel::Networks(n) = &w {
                    self.networks = n.clone();
                }
                self.wifi = Some(w);
            }
            Model::Sonic(SonicModel::Invite { url, qr }) => {
                // (the sender's code is not encoded again to compare: that takes 0.2 s of the core
                // the receiver listens on, and the microphone gives up)
                let px = self.qr_px.0;
                self.sonic_qr = qr
                    .filter(|q| q.fit(px).scale > 0)
                    .or_else(|| Qr::encode(&url, px));
                self.sonic_url = Some(url);
                self.sonic = Some(SonicPhase::Waiting);
            }
            Model::Sonic(SonicModel::Phase(p)) => self.sonic = Some(p),
            Model::SignIn(s) => {
                if let SignInModel::Code { url, qr, .. } = &s {
                    let same =
                        matches!(&self.signin, Some(SignInModel::Code { url: u, .. }) if u == url);
                    if !same || self.signin_qr.is_none() {
                        let px = self.qr_px.1;
                        self.signin_qr = qr
                            .clone()
                            .filter(|q| q.fit(px).scale > 0)
                            .or_else(|| Qr::encode(url, px));
                    }
                }
                self.signin = Some(s);
            }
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
            Model::Dictation(m) => {
                self.dict = match m {
                    uimodel::DictationModel::Idle => Dict::Idle,
                    // (the frontend set the start time when it asked)
                    uimodel::DictationModel::Recording => match self.dict {
                        Dict::Recording(t) => Dict::Recording(t),
                        _ => Dict::Recording(0),
                    },
                    uimodel::DictationModel::Recognising => Dict::Recognising,
                    uimodel::DictationModel::Result(mut s) => {
                        uikit::util::truncate(&mut s, 1000);
                        Dict::Result(s)
                    }
                    uimodel::DictationModel::Failed(f) => Dict::Failed(f),
                }
            }
            Model::Call(model) => {
                let call = self.call.get_or_insert_with(Call::default);
                if model.phase == uimodel::CallPhase::Speaking {
                    // (a new answer: whole until it is cut)
                    call.interrupted = false;
                }
                call.model = model;
            }
            Model::CallCut => {
                if let Some(call) = &mut self.call {
                    call.interrupted = true;
                }
            }
            Model::Caption(c) => {
                if let Some(call) = self.call.as_mut() {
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
                rows.append(&mut chat.rows);
                chat.rows = rows;
                chat.more_older = more_older;
                // A full window gives up its newest rows, as the station expects: the rows just
                // loaded are what the user paged up for.
                if chat.rows.len() > uimodel::MAX_CHAT_ROWS {
                    chat.rows.truncate(uimodel::MAX_CHAT_ROWS);
                    chat.more_newer = true;
                }
            }
            ChatUpdate::Newer {
                mut rows,
                more_newer,
            } => {
                chat.rows.append(&mut rows);
                chat.more_newer = more_newer;
            }
            ChatUpdate::Upsert(row) => match chat.rows.iter_mut().find(|r| r.id == row.id) {
                Some(r) => *r = row,
                // (a new row while older pages are loaded: read when the window comes back)
                None if chat.more_newer => {}
                None => chat.rows.push(row),
            },
            ChatUpdate::Remove(id) => chat.rows.retain(|r| r.id != id),
            ChatUpdate::Preview(p) => chat.preview = p,
            ChatUpdate::Activity(BotActivity::Idle) => chat.activity = None,
            ChatUpdate::Activity(a) => chat.activity = Some(a),
            ChatUpdate::Failed(f) => {
                chat.failed = Some(f);
                chat.loading = false;
            }
        }
        if !chat.rows.is_empty() {
            chat.loading = false;
        }
        // Too many rows at the newest end: the oldest make room.
        let excess = chat.rows.len().saturating_sub(uimodel::MAX_CHAT_ROWS);
        if excess > 0 {
            chat.rows.drain(..excess);
            chat.more_older = true;
        }
    }

    /// The avatar of a bot: the backend's, or one derived from the name.
    pub fn avatar(&self, bot: &BotItem) -> Avatar {
        self.avatar_of(bot.id, &bot.name)
    }

    /// The avatar of a bot by handle, or one derived from `name`.
    pub fn avatar_of(&self, id: u32, name: &str) -> Avatar {
        self.avatars
            .iter()
            .find(|(b, _)| *b == id)
            .map(|(_, a)| a.clone())
            .unwrap_or_else(|| Avatar::generated(name, "", ""))
    }

    /// A bot of the list by handle.
    pub fn bot(&self, id: u32) -> Option<&BotItem> {
        match &self.bots {
            Some(Listing::Items(b)) => b.iter().find(|b| b.id == id),
            _ => None,
        }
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

    /// Unread messages of all bots.
    pub fn unread(&self) -> u16 {
        match &self.bots {
            Some(Listing::Items(b)) => b.iter().map(|b| b.unread).sum(),
            _ => self.home.unread,
        }
        .max(self.home.unread)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_that_came_encoded_is_shown_as_it_came() {
        // (another text's: encoding the link again would show)
        let sent = Qr::encode("SENT", 200);
        let mut d = Data {
            qr_px: (200, 200),
            ..Data::default()
        };
        d.apply(Model::Sonic(SonicModel::Invite {
            url: "https://example.invalid/s".into(),
            qr: sent.clone(),
        }));
        assert!(sent.is_some() && d.sonic_qr == sent);
    }
}
